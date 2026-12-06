//! 録画した MP4 の前の部分を切り落とす（試合のクリップを、ALPHA の側の紹介の少し前から始めるため）
//!
//! 圧縮をやり直さずに、ファイルの中身（サンプル）をそのまま写す。映像はキーフレームでしか切れないので、
//! 指定した秒数より前で、いちばん近いキーフレームから始める（録画はキーフレームを 1 秒ごとに打つので、指定の 0〜1 秒前）。
//! 映像・音声の圧縮の方式に関係なく使えるよう、索引（moov）の表だけを作り直し、サンプルの説明（stsd）はそのまま使う。
//! 書き出すファイルは ftyp・moov・mdat の順（索引が先なので、すぐ再生を始められる）。

use anyhow::{Context, Result, anyhow, bail};
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

/// 箱（box）。入れ物の箱は中身を読んで children に、それ以外は中身をそのまま data に持つ
#[derive(Clone, Debug)]
struct Atom {
    kind: [u8; 4],
    data: Vec<u8>,
    children: Option<Vec<Atom>>,
}

const CONTAINERS: &[&[u8; 4]] = &[b"moov", b"trak", b"mdia", b"minf", b"stbl", b"edts"];

impl Atom {
    fn is(&self, k: &[u8; 4]) -> bool {
        &self.kind == k
    }
    fn child(&self, k: &[u8; 4]) -> Option<&Atom> {
        self.children.as_ref()?.iter().find(|a| a.is(k))
    }
    fn child_mut(&mut self, k: &[u8; 4]) -> Option<&mut Atom> {
        self.children.as_mut()?.iter_mut().find(|a| a.is(k))
    }
    fn size(&self) -> u64 {
        8 + match &self.children {
            Some(c) => c.iter().map(Atom::size).sum(),
            None => self.data.len() as u64,
        }
    }
    fn write(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&(self.size() as u32).to_be_bytes());
        out.extend_from_slice(&self.kind);
        match &self.children {
            Some(c) => c.iter().for_each(|a| a.write(out)),
            None => out.extend_from_slice(&self.data),
        }
    }
    fn leaf(kind: &[u8; 4], data: Vec<u8>) -> Atom {
        Atom { kind: *kind, data, children: None }
    }
}

fn parse_atoms(buf: &[u8]) -> Result<Vec<Atom>> {
    let mut atoms = Vec::new();
    let mut pos = 0usize;
    while pos + 8 <= buf.len() {
        let mut size = u32::from_be_bytes(buf[pos..pos + 4].try_into()?) as u64;
        let kind: [u8; 4] = buf[pos + 4..pos + 8].try_into()?;
        let mut header = 8u64;
        if size == 1 {
            size = u64::from_be_bytes(buf.get(pos + 8..pos + 16).ok_or_else(|| anyhow!("箱が途中で切れています"))?.try_into()?);
            header = 16;
        } else if size == 0 {
            size = (buf.len() - pos) as u64;
        }
        let end = pos + size as usize;
        if size < header || end > buf.len() {
            bail!("箱の大きさがおかしいです");
        }
        let body = &buf[pos + header as usize..end];
        let atom = if CONTAINERS.contains(&&kind) {
            Atom { kind, data: Vec::new(), children: Some(parse_atoms(body)?) }
        } else {
            Atom::leaf(&kind, body.to_vec())
        };
        atoms.push(atom);
        pos = end;
    }
    Ok(atoms)
}

fn be32(b: &[u8], at: usize) -> Result<u32> {
    Ok(u32::from_be_bytes(b.get(at..at + 4).ok_or_else(|| anyhow!("表が途中で切れています"))?.try_into()?))
}
fn be64(b: &[u8], at: usize) -> Result<u64> {
    Ok(u64::from_be_bytes(b.get(at..at + 8).ok_or_else(|| anyhow!("表が途中で切れています"))?.try_into()?))
}

/// mvhd / mdhd: (timescale, duration) の位置。version 0 と 1 で位置が違う
fn time_fields(data: &[u8]) -> Result<(u32, u64, bool)> {
    let v1 = data.first() == Some(&1);
    Ok(if v1 { (be32(data, 20)?, be64(data, 24)?, true) } else { (be32(data, 12)?, be32(data, 16)? as u64, false) })
}
fn set_duration(data: &mut [u8], duration: u64) {
    if data.first() == Some(&1) {
        data[24..32].copy_from_slice(&duration.to_be_bytes());
    } else {
        data[16..20].copy_from_slice(&(duration.min(u32::MAX as u64) as u32).to_be_bytes());
    }
}
fn set_tkhd_duration(data: &mut [u8], duration: u64) {
    if data.first() == Some(&1) {
        data[28..36].copy_from_slice(&duration.to_be_bytes());
    } else {
        data[20..24].copy_from_slice(&(duration.min(u32::MAX as u64) as u32).to_be_bytes());
    }
}

/// トラックの全サンプル
struct Track {
    handler: [u8; 4],
    timescale: u32,
    sizes: Vec<u32>,
    offsets: Vec<u64>,
    durations: Vec<u32>,
    ctts: Option<(u8, Vec<i64>)>,
    sync: Option<Vec<bool>>,
    desc_index: u32,
    media_time: Option<i64>, // edts/elst の最後の空でない区間の media_time
}

impl Track {
    fn decode_times(&self) -> Vec<u64> {
        let mut t = 0u64;
        self.durations.iter().map(|d| { let s = t; t += *d as u64; s }).collect()
    }
}

/// stsc の表（first_chunk, samples_per_chunk, sample_description_index）から、チャンクごとの（サンプルの数, 説明の番号）を出す。
/// チャンクの番号は 1 から順に増えるので、表を前から 1 回なめるだけで済む（first_chunk は増える順に並んでいる）
fn chunk_layout(entries: &[(u32, u32, u32)], chunk_count: usize) -> Result<Vec<(u32, u32)>> {
    let mut out = Vec::with_capacity(chunk_count);
    let mut ei = 0usize;
    for ci in 0..chunk_count {
        let chunk_no = ci as u32 + 1;
        while ei + 1 < entries.len() && entries[ei + 1].0 <= chunk_no {
            ei += 1;
        }
        match entries.get(ei) {
            Some(&(first, per, desc)) if first <= chunk_no => out.push((per, desc)),
            _ => bail!("stsc がおかしいです"),
        }
    }
    Ok(out)
}

fn read_track(trak: &Atom) -> Result<Track> {
    let mdia = trak.child(b"mdia").ok_or_else(|| anyhow!("mdia がありません"))?;
    let (timescale, _, _) = time_fields(&mdia.child(b"mdhd").ok_or_else(|| anyhow!("mdhd がありません"))?.data)?;
    let hdlr = &mdia.child(b"hdlr").ok_or_else(|| anyhow!("hdlr がありません"))?.data;
    let handler: [u8; 4] = hdlr.get(8..12).ok_or_else(|| anyhow!("hdlr が短すぎます"))?.try_into()?;
    let stbl = mdia.child(b"minf").and_then(|m| m.child(b"stbl")).ok_or_else(|| anyhow!("stbl がありません"))?;

    // 大きさ
    let stsz = &stbl.child(b"stsz").ok_or_else(|| anyhow!("stsz がありません"))?.data;
    let fixed = be32(stsz, 4)?;
    let count = be32(stsz, 8)? as usize;
    let sizes: Vec<u32> = if fixed != 0 { vec![fixed; count] } else { (0..count).map(|i| be32(stsz, 12 + i * 4)).collect::<Result<_>>()? };

    // 長さ
    let stts = &stbl.child(b"stts").ok_or_else(|| anyhow!("stts がありません"))?.data;
    let mut durations = Vec::with_capacity(count);
    for i in 0..be32(stts, 4)? as usize {
        let (n, d) = (be32(stts, 8 + i * 8)?, be32(stts, 12 + i * 8)?);
        durations.extend(std::iter::repeat_n(d, n as usize));
    }
    if durations.len() != count {
        bail!("サンプルの数が合いません（stts）");
    }

    // 表示のずれ
    let ctts = match stbl.child(b"ctts") {
        Some(a) => {
            let version = a.data[0];
            let mut v = Vec::with_capacity(count);
            for i in 0..be32(&a.data, 4)? as usize {
                let n = be32(&a.data, 8 + i * 8)?;
                let raw = be32(&a.data, 12 + i * 8)?;
                let off = if version == 1 { raw as i32 as i64 } else { raw as i64 };
                v.extend(std::iter::repeat_n(off, n as usize));
            }
            if v.len() != count {
                bail!("サンプルの数が合いません（ctts）");
            }
            Some((version, v))
        }
        None => None,
    };

    // キーフレーム
    let sync = match stbl.child(b"stss") {
        Some(a) => {
            let mut v = vec![false; count];
            for i in 0..be32(&a.data, 4)? as usize {
                let n = be32(&a.data, 8 + i * 4)? as usize;
                if (1..=count).contains(&n) {
                    v[n - 1] = true;
                }
            }
            Some(v)
        }
        None => None,
    };

    // 場所（チャンク → サンプル）
    let chunk_offsets: Vec<u64> = if let Some(a) = stbl.child(b"stco") {
        (0..be32(&a.data, 4)? as usize).map(|i| be32(&a.data, 8 + i * 4).map(u64::from)).collect::<Result<_>>()?
    } else if let Some(a) = stbl.child(b"co64") {
        (0..be32(&a.data, 4)? as usize).map(|i| be64(&a.data, 8 + i * 8)).collect::<Result<_>>()?
    } else {
        bail!("stco / co64 がありません");
    };
    let stsc = &stbl.child(b"stsc").ok_or_else(|| anyhow!("stsc がありません"))?.data;
    let entries: Vec<(u32, u32, u32)> = (0..be32(stsc, 4)? as usize)
        .map(|i| Ok((be32(stsc, 8 + i * 12)?, be32(stsc, 12 + i * 12)?, be32(stsc, 16 + i * 12)?)))
        .collect::<Result<_>>()?;
    let per_chunk = chunk_layout(&entries, chunk_offsets.len())?;
    let mut offsets = Vec::with_capacity(count);
    let mut sample = 0usize;
    let mut desc_index = 1;
    for (ci, (&chunk_start, &(per, desc))) in chunk_offsets.iter().zip(&per_chunk).enumerate() {
        if ci == 0 {
            desc_index = desc;
        }
        let mut at = chunk_start;
        for _ in 0..per {
            if sample >= count {
                break;
            }
            offsets.push(at);
            at += sizes[sample] as u64;
            sample += 1;
        }
    }
    if offsets.len() != count {
        bail!("サンプルの数が合いません（stsc / stco）");
    }

    let media_time = trak.child(b"edts").and_then(|e| e.child(b"elst")).and_then(|elst| {
        let d = &elst.data;
        let v1 = d.first() == Some(&1);
        let n = be32(d, 4).ok()? as usize;
        let mut last = None;
        for i in 0..n {
            let mt = if v1 { be64(d, 8 + i * 20 + 8).ok()? as i64 } else { be32(d, 8 + i * 12 + 4).ok()? as i32 as i64 };
            if mt >= 0 {
                last = Some(mt);
            }
        }
        last
    });

    Ok(Track { handler, timescale, sizes, offsets, durations, ctts, sync, desc_index, media_time })
}

fn full_box(version: u8, body: impl FnOnce(&mut Vec<u8>)) -> Vec<u8> {
    let mut v = vec![version, 0, 0, 0];
    body(&mut v);
    v
}

/// サンプル first.. だけの表に作り直す（stbl の中身。stsd は元のまま）。co64 の値は、あとで書き込む位置で埋める
fn rebuild_stbl(stbl: &mut Atom, t: &Track, first: usize) {
    let n = t.sizes.len() - first;
    let keep = |a: &Atom| a.is(b"stsd");
    let mut children: Vec<Atom> = stbl.children.take().unwrap_or_default().into_iter().filter(keep).collect();

    // stts（連続する同じ長さをまとめる）
    let mut runs: Vec<(u32, u32)> = Vec::new();
    for &d in &t.durations[first..] {
        match runs.last_mut() {
            Some((c, dd)) if *dd == d => *c += 1,
            _ => runs.push((1, d)),
        }
    }
    children.push(Atom::leaf(b"stts", full_box(0, |v| {
        v.extend_from_slice(&(runs.len() as u32).to_be_bytes());
        for (c, d) in &runs {
            v.extend_from_slice(&c.to_be_bytes());
            v.extend_from_slice(&d.to_be_bytes());
        }
    })));
    if let Some((version, offs)) = &t.ctts {
        let mut runs: Vec<(u32, i64)> = Vec::new();
        for &o in &offs[first..] {
            match runs.last_mut() {
                Some((c, oo)) if *oo == o => *c += 1,
                _ => runs.push((1, o)),
            }
        }
        children.push(Atom::leaf(b"ctts", full_box(*version, |v| {
            v.extend_from_slice(&(runs.len() as u32).to_be_bytes());
            for (c, o) in &runs {
                v.extend_from_slice(&c.to_be_bytes());
                v.extend_from_slice(&(*o as i32 as u32).to_be_bytes());
            }
        })));
    }
    if let Some(sync) = &t.sync {
        let idx: Vec<u32> = sync[first..].iter().enumerate().filter(|(_, s)| **s).map(|(i, _)| i as u32 + 1).collect();
        children.push(Atom::leaf(b"stss", full_box(0, |v| {
            v.extend_from_slice(&(idx.len() as u32).to_be_bytes());
            idx.iter().for_each(|i| v.extend_from_slice(&i.to_be_bytes()));
        })));
    }
    // 1 チャンクに 1 サンプル
    children.push(Atom::leaf(b"stsc", full_box(0, |v| {
        v.extend_from_slice(&1u32.to_be_bytes());
        v.extend_from_slice(&1u32.to_be_bytes());
        v.extend_from_slice(&1u32.to_be_bytes());
        v.extend_from_slice(&t.desc_index.to_be_bytes());
    })));
    children.push(Atom::leaf(b"stsz", full_box(0, |v| {
        v.extend_from_slice(&0u32.to_be_bytes());
        v.extend_from_slice(&(n as u32).to_be_bytes());
        t.sizes[first..].iter().for_each(|s| v.extend_from_slice(&s.to_be_bytes()));
    })));
    children.push(Atom::leaf(b"co64", full_box(0, |v| {
        v.extend_from_slice(&(n as u32).to_be_bytes());
        v.extend(std::iter::repeat_n(0u8, n * 8));
    })));
    stbl.children = Some(children);
}

/// 切り落とす。start_sec より前で、いちばん近いキーフレームから始める。
/// 切り落とした秒数（映像のトラックで。0 なら切らずにそのまま写した）を返す
pub fn trim(input: &Path, output: &Path, start_sec: f64) -> Result<f64> {
    let mut f = File::open(input).with_context(|| format!("開けませんでした: {}", input.display()))?;
    let len = f.metadata()?.len();

    // 一番上の箱の位置（mdat の中身は読まない）
    let mut top: Vec<([u8; 4], u64, u64, u64)> = Vec::new(); // (種類, 始まり, ヘッダーの長さ, 全体の長さ)
    let mut pos = 0u64;
    while pos + 8 <= len {
        f.seek(SeekFrom::Start(pos))?;
        let mut h = [0u8; 16];
        let got = f.read(&mut h)?;
        let mut size = u32::from_be_bytes(h[0..4].try_into()?) as u64;
        let kind: [u8; 4] = h[4..8].try_into()?;
        let mut header = 8;
        if size == 1 && got >= 16 {
            size = u64::from_be_bytes(h[8..16].try_into()?);
            header = 16;
        } else if size == 0 {
            size = len - pos;
        }
        if size < header {
            bail!("ファイルの形がおかしいです");
        }
        top.push((kind, pos, header, size));
        pos += size;
    }
    let read_box = |f: &mut File, kind: &[u8; 4]| -> Result<Vec<u8>> {
        let &(_, start, header, size) = top.iter().find(|b| &b.0 == kind).ok_or_else(|| anyhow!("{} がありません", String::from_utf8_lossy(kind)))?;
        let mut buf = vec![0u8; (size - header) as usize];
        f.seek(SeekFrom::Start(start + header))?;
        f.read_exact(&mut buf)?;
        Ok(buf)
    };
    let ftyp = read_box(&mut f, b"ftyp")?;
    let moov_body = read_box(&mut f, b"moov")?;
    let mut moov = Atom { kind: *b"moov", data: Vec::new(), children: Some(parse_atoms(&moov_body)?) };

    let (movie_ts, _, _) = time_fields(&moov.child(b"mvhd").ok_or_else(|| anyhow!("mvhd がありません"))?.data)?;
    let tracks: Vec<Track> = moov.children.as_ref().unwrap().iter().filter(|a| a.is(b"trak")).map(read_track).collect::<Result<_>>()?;
    let video = tracks.iter().position(|t| &t.handler == b"vide").ok_or_else(|| anyhow!("映像のトラックがありません"))?;

    // 映像: start_sec 以前で、いちばん近いキーフレーム
    let v = &tracks[video];
    let vt = v.decode_times();
    let target = (start_sec * v.timescale as f64) as u64;
    let first_v = (0..vt.len())
        .filter(|&i| vt[i] <= target && v.sync.as_ref().is_none_or(|s| s[i]))
        .next_back()
        .unwrap_or(0);
    let cut_sec = vt[first_v] as f64 / v.timescale as f64;
    if first_v == 0 || cut_sec <= 0.0 {
        std::fs::copy(input, output)?;
        return Ok(0.0);
    }
    // ほかのトラック: 切った時刻から
    let firsts: Vec<usize> = tracks
        .iter()
        .enumerate()
        .map(|(i, t)| {
            if i == video {
                return first_v;
            }
            let cut = (cut_sec * t.timescale as f64).round() as u64;
            t.decode_times().iter().position(|&d| d >= cut).unwrap_or(t.sizes.len())
        })
        .collect();

    // 索引を作り直す
    let mut max_movie_duration = 0u64;
    let mut ti = 0usize;
    for trak in moov.children.as_mut().unwrap().iter_mut().filter(|a| a.is(b"trak")) {
        let t = &tracks[ti];
        let first = firsts[ti];
        let media_duration: u64 = t.durations[first..].iter().map(|&d| d as u64).sum();
        let movie_duration = media_duration * movie_ts as u64 / t.timescale.max(1) as u64;
        max_movie_duration = max_movie_duration.max(movie_duration);
        if let Some(tkhd) = trak.child_mut(b"tkhd") {
            set_tkhd_duration(&mut tkhd.data, movie_duration);
        }
        if let Some(edts) = trak.child_mut(b"edts") {
            // 区間は 1 つ（元の media_time のまま。切る前の頭の空白は、もう要らない）
            let mt = t.media_time.unwrap_or(0);
            edts.children = Some(vec![Atom::leaf(b"elst", full_box(1, |v| {
                v.extend_from_slice(&1u32.to_be_bytes());
                v.extend_from_slice(&movie_duration.to_be_bytes());
                v.extend_from_slice(&mt.to_be_bytes());
                v.extend_from_slice(&1u16.to_be_bytes());
                v.extend_from_slice(&0u16.to_be_bytes());
            }))]);
        }
        let mdia = trak.child_mut(b"mdia").unwrap();
        set_duration(&mut mdia.child_mut(b"mdhd").unwrap().data, media_duration);
        let stbl = mdia.child_mut(b"minf").and_then(|m| m.child_mut(b"stbl")).unwrap();
        rebuild_stbl(stbl, t, first);
        ti += 1;
    }
    set_duration(&mut moov.child_mut(b"mvhd").unwrap().data, max_movie_duration);

    // 位置を決める: ftyp, moov, mdat（16 バイトのヘッダー）の順。トラックごとに続けて置く
    let ftyp_atom = Atom::leaf(b"ftyp", ftyp);
    let mut data_at = ftyp_atom.size() + moov.size() + 16;
    let mut ti = 0usize;
    let mut plan: Vec<(u64, u32)> = Vec::new(); // (元の位置, 大きさ) を書き出す順に
    for trak in moov.children.as_mut().unwrap().iter_mut().filter(|a| a.is(b"trak")) {
        let t = &tracks[ti];
        let first = firsts[ti];
        let stbl = trak.child_mut(b"mdia").and_then(|m| m.child_mut(b"minf")).and_then(|m| m.child_mut(b"stbl")).unwrap();
        let co64 = stbl.child_mut(b"co64").unwrap();
        for (k, i) in (first..t.sizes.len()).enumerate() {
            co64.data[8 + k * 8..16 + k * 8].copy_from_slice(&data_at.to_be_bytes());
            plan.push((t.offsets[i], t.sizes[i]));
            data_at += t.sizes[i] as u64;
        }
        ti += 1;
    }
    let mdat_body: u64 = plan.iter().map(|p| p.1 as u64).sum();

    let mut out = BufWriter::with_capacity(1 << 20, File::create(output).with_context(|| format!("書けませんでした: {}", output.display()))?);
    let mut head = Vec::new();
    ftyp_atom.write(&mut head);
    moov.write(&mut head);
    head.extend_from_slice(&1u32.to_be_bytes());
    head.extend_from_slice(b"mdat");
    head.extend_from_slice(&(mdat_body + 16).to_be_bytes());
    out.write_all(&head)?;
    let mut input = BufReader::with_capacity(COPY_BUF, f);
    copy_ranges(&mut input, &merge_ranges(&plan), &mut out)?;
    out.flush()?;
    Ok(cut_sec)
}

/// 読み書きの単位（入力の BufReader の大きさと、写すときのバッファの大きさ）
const COPY_BUF: usize = 1 << 20;

/// (位置, 大きさ) の並びのうち、ちょうど続いているもの（前の終わり == 次の始まり）を 1 つの区間にまとめる。並びの順は変えない
fn merge_ranges(plan: &[(u64, u32)]) -> Vec<(u64, u64)> {
    let mut ranges: Vec<(u64, u64)> = Vec::new();
    for &(at, size) in plan {
        match ranges.last_mut() {
            Some((start, len)) if *start + *len == at => *len += size as u64,
            _ => ranges.push((at, size as u64)),
        }
    }
    ranges
}

/// 区間を順に写す。読む位置が続いているときは seek しない（BufReader の中身を捨てないため）
fn copy_ranges<R: Read + Seek, W: Write>(input: &mut R, ranges: &[(u64, u64)], out: &mut W) -> Result<()> {
    let mut buf = vec![0u8; COPY_BUF];
    let mut cur_pos: Option<u64> = None;
    for &(at, len) in ranges {
        if cur_pos != Some(at) {
            input.seek(SeekFrom::Start(at))?;
        }
        let mut left = len;
        while left > 0 {
            let n = left.min(COPY_BUF as u64) as usize;
            input.read_exact(&mut buf[..n])?;
            out.write_all(&buf[..n])?;
            left -= n as u64;
        }
        cur_pos = Some(at + len);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// 以前の探し方（表を後ろから探す）
    fn chunk_layout_reference(entries: &[(u32, u32, u32)], chunk_count: usize) -> Option<Vec<(u32, u32)>> {
        (0..chunk_count)
            .map(|ci| entries.iter().rev().find(|e| e.0 <= ci as u32 + 1).map(|&(_, p, d)| (p, d)))
            .collect()
    }

    #[test]
    fn chunk_layout_matches_reverse_search() {
        let cases: &[&[(u32, u32, u32)]] = &[
            &[(1, 1, 1)],
            &[(1, 2, 1), (3, 1, 1)],
            &[(1, 30, 1), (2, 29, 1), (5, 31, 2), (6, 30, 1), (100, 4, 1)],
            &[(1, 5, 1), (4, 6, 1), (4, 7, 2)], // first_chunk が同じ行が続く（後ろの行が効く）
        ];
        for entries in cases {
            for chunk_count in [0, 1, 2, 3, 4, 5, 6, 7, 50, 120] {
                let got = chunk_layout(entries, chunk_count).unwrap();
                assert_eq!(Some(got), chunk_layout_reference(entries, chunk_count), "{entries:?} {chunk_count}");
            }
        }
    }

    #[test]
    fn chunk_layout_rejects_bad_tables() {
        assert!(chunk_layout(&[], 1).is_err());
        assert!(chunk_layout(&[(2, 1, 1)], 1).is_err()); // 1 番目のチャンクの行が無い
        assert!(chunk_layout(&[], 0).unwrap().is_empty());
    }

    #[test]
    fn merge_ranges_joins_only_contiguous() {
        let plan = [(100, 10), (110, 5), (115, 1), (200, 4), (50, 50), (100, 3), (103, 0), (103, 2)];
        // 50..100 のあとに 100.. が続くのでまとまる（大きさ 0 の区間もまたぐ）。元の並びの順は変えない
        assert_eq!(merge_ranges(&plan), vec![(100, 16), (200, 4), (50, 55)]);
        assert!(merge_ranges(&[]).is_empty());
    }

    #[test]
    fn copy_ranges_matches_per_sample_copy() {
        // 3 MiB 余りの入力（1 MiB の区切りをまたぐ区間も混ぜる）
        let data: Vec<u8> = (0..(3 << 20) + 12345u32).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8).collect();
        let mut plan: Vec<(u64, u32)> = Vec::new();
        let mut at = 7u64;
        for i in 0..400u32 {
            let size = (i * 7919) % 9000 + 1;
            plan.push((at, size));
            at += size as u64;
            if i % 37 == 0 {
                at += 333; // ほかのトラックのサンプルを飛ばす
            }
        }
        plan.push((5, 1 << 20 | 17)); // 戻って読む・1 MiB より大きい
        plan.push((0, 3));

        let mut expected = Vec::new();
        for &(at, size) in &plan {
            expected.extend_from_slice(&data[at as usize..at as usize + size as usize]);
        }
        let mut got = Vec::new();
        let mut input = BufReader::with_capacity(COPY_BUF, Cursor::new(&data));
        copy_ranges(&mut input, &merge_ranges(&plan), &mut got).unwrap();
        assert_eq!(got, expected);
        assert!(merge_ranges(&plan).len() < plan.len());
    }

    fn bx(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut v = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        v.extend_from_slice(kind);
        v.extend_from_slice(body);
        v
    }
    fn u32s(vals: &[u32]) -> Vec<u8> {
        vals.iter().flat_map(|v| v.to_be_bytes()).collect()
    }

    /// サンプルの大きさ・チャンク（stsc の表と、各チャンクの位置）から trak を作る
    fn trak(handler: &[u8; 4], sizes: &[u32], stsc: &[(u32, u32, u32)], chunks: &[u32], keys: Option<&[u32]>) -> Vec<u8> {
        let n = sizes.len() as u32;
        let mut stbl = bx(b"stsd", &u32s(&[0, 0]));
        stbl.extend(bx(b"stts", &u32s(&[0, 1, n, 1000])));
        if let Some(k) = keys {
            let mut b = u32s(&[0, k.len() as u32]);
            b.extend(u32s(k));
            stbl.extend(bx(b"stss", &b));
        }
        let mut b = u32s(&[0, stsc.len() as u32]);
        stsc.iter().for_each(|&(a, p, d)| b.extend(u32s(&[a, p, d])));
        stbl.extend(bx(b"stsc", &b));
        let mut b = u32s(&[0, 0, n]);
        b.extend(u32s(sizes));
        stbl.extend(bx(b"stsz", &b));
        let mut b = u32s(&[0, chunks.len() as u32]);
        b.extend(u32s(chunks));
        stbl.extend(bx(b"stco", &b));

        let mut mdia = bx(b"mdhd", &[u32s(&[0, 0, 0, 1000, n * 1000]), vec![0; 4]].concat());
        mdia.extend(bx(b"hdlr", &[u32s(&[0, 0]), handler.to_vec(), vec![0; 13]].concat()));
        mdia.extend(bx(b"minf", &bx(b"stbl", &stbl)));
        let mut t = bx(b"tkhd", &[0u8; 84]);
        t.extend(bx(b"mdia", &mdia));
        bx(b"trak", &t)
    }

    fn sample(track: u8, i: usize, size: u32) -> Vec<u8> {
        (0..size).map(|k| track.wrapping_mul(97) ^ (i as u8).wrapping_mul(31) ^ k as u8).collect()
    }

    #[test]
    fn trim_keeps_sample_bytes() {
        // 映像 6 サンプル（stsc: 1〜2 番目のチャンクは 2 つずつ、3 番目から 1 つずつ）、音声 6 サンプル（3 つずつ）。チャンクは交互に置く
        let vs = [500u32, 120, 300, 80, 700, 60];
        let au = [40u32, 41, 42, 43, 44, 45];
        let ftyp = bx(b"ftyp", b"isom\0\0\0\0isom");
        let mdat_start = ftyp.len() as u32 + 8;
        let mut body = Vec::new();
        let (mut vchunks, mut achunks) = (Vec::new(), Vec::new());
        let put = |track: u8, idx: std::ops::Range<usize>, sizes: &[u32], chunks: &mut Vec<u32>, body: &mut Vec<u8>| {
            chunks.push(mdat_start + body.len() as u32);
            for i in idx {
                body.extend(sample(track, i, sizes[i]));
            }
        };
        put(0, 0..2, &vs, &mut vchunks, &mut body);
        put(1, 0..3, &au, &mut achunks, &mut body);
        put(0, 2..4, &vs, &mut vchunks, &mut body);
        put(1, 3..6, &au, &mut achunks, &mut body);
        put(0, 4..5, &vs, &mut vchunks, &mut body);
        put(0, 5..6, &vs, &mut vchunks, &mut body);

        let mut moov = bx(b"mvhd", &[u32s(&[0, 0, 0, 1000, 6000]), vec![0; 80]].concat());
        moov.extend(trak(b"vide", &vs, &[(1, 2, 1), (3, 1, 1)], &vchunks, Some(&[1, 3, 5])));
        moov.extend(trak(b"soun", &au, &[(1, 3, 1)], &achunks, None));
        let file = [ftyp, bx(b"mdat", &body), bx(b"moov", &moov)].concat();

        let dir = std::env::temp_dir().join(format!("rrcap-trim-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (input, output) = (dir.join("in.mp4"), dir.join("out.mp4"));
        std::fs::write(&input, &file).unwrap();
        let cut = trim(&input, &output, 2.5).unwrap();
        let out = std::fs::read(&output).unwrap();
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(cut, 2.0); // 2.5 秒より前で、いちばん近いキーフレーム（3 番目のサンプル）

        // 書き出したファイルを読み直し、サンプルの中身が元と同じか確かめる
        let top = parse_atoms(&out).unwrap();
        assert!(top[0].is(b"ftyp") && top[1].is(b"moov"));
        let tracks: Vec<Track> = top[1].children.as_ref().unwrap().iter().filter(|a| a.is(b"trak")).map(|t| read_track(t).unwrap()).collect();
        let mdat_body: usize = vs[2..].iter().chain(&au[2..]).map(|&s| s as usize).sum();
        assert_eq!(out.len(), top[0].size() as usize + top[1].size() as usize + 16 + mdat_body);
        for (ti, (t, sizes)) in tracks.iter().zip([&vs[..], &au[..]]).enumerate() {
            assert_eq!(t.sizes, sizes[2..]);
            for (k, (&at, &size)) in t.offsets.iter().zip(&t.sizes).enumerate() {
                assert_eq!(out[at as usize..at as usize + size as usize], sample(ti as u8, k + 2, size)[..]);
            }
        }
        assert_eq!(tracks[0].sync.as_deref(), Some(&[true, false, true, false][..]));
    }
}
