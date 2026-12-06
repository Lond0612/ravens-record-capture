//! 配信・録画のアプリ（OBS Studio など）が動いているかを調べる
//!
//! OBS のゲームキャプチャは、ゲームに入れる部品（graphics-hook）が 1 つの相手にしか映像を渡さない。
//! rrcap が先につなぐと、あとから起動した OBS のゲームキャプチャは最後まで真っ黒になる（2026-11-20 に確かめた）。
//! そのため、これらのアプリが動いている間は、rrcap はゲームキャプチャを使わず、ウィンドウキャプチャ（WGC。ゲームに何も入れない）で録る。

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};

/// ゲームキャプチャを譲る相手（実行ファイル名。大文字・小文字は区別しない）
const OBS_EXES: &[&str] = &["obs64.exe", "obs32.exe", "obs.exe", "streamlabs obs.exe", "streamlabs desktop.exe"];

/// OBS などが動いていれば true（調べられなかったときは false: これまでどおりゲームキャプチャを使う）
/// 2 秒ごとに呼ばれるので、プロセスごとに文字列を作らず、UTF-16 の名前のまま比べる
pub fn obs_running() -> bool {
    any_process(|name| OBS_EXES.iter().any(|o| eq_ignore_ascii_case_utf16(name, o)))
}

/// UTF-16 の名前と ASCII の名前を、大文字・小文字を区別せずに比べる（ASCII 以外の文字は、そのままの値で比べる）
fn eq_ignore_ascii_case_utf16(name: &[u16], ascii: &str) -> bool {
    let ascii = ascii.as_bytes();
    name.len() == ascii.len()
        && name.iter().zip(ascii).all(|(&c, &a)| u8::try_from(c).is_ok_and(|c| c.eq_ignore_ascii_case(&a)))
}

/// スナップショットのハンドル（抜けるときに必ず閉じる）
struct Snapshot(HANDLE);

impl Drop for Snapshot {
    fn drop(&mut self) {
        // SAFETY: CreateToolhelp32Snapshot が返した有効なハンドルだけを持つ。閉じるのはここの 1 回だけ
        unsafe {
            CloseHandle(self.0);
        }
    }
}

/// 動いているプロセスの実行ファイル名（NUL まで）を順に f に渡し、f が true を返したらそこでやめて true を返す
fn any_process(mut f: impl FnMut(&[u16]) -> bool) -> bool {
    // SAFETY: スナップショットは Snapshot が閉じる。PROCESSENTRY32W は dwSize を入れてから渡す
    unsafe {
        let handle = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if handle == INVALID_HANDLE_VALUE || handle.is_null() {
            return false;
        }
        let snap = Snapshot(handle);
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut ok = Process32FirstW(snap.0, &mut entry) != 0;
        while ok {
            let len = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
            if f(&entry.szExeFile[..len]) {
                return true;
            }
            ok = Process32NextW(snap.0, &mut entry) != 0;
        }
        false
    }
}

#[cfg(test)]
fn process_names() -> Vec<String> {
    let mut names = Vec::new();
    any_process(|n| {
        names.push(String::from_utf16_lossy(n));
        false
    });
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utf16(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    #[test]
    fn lists_own_process() {
        let me = std::env::current_exe().unwrap();
        let me = me.file_name().unwrap().to_string_lossy().to_string();
        assert!(process_names().iter().any(|n| n.eq_ignore_ascii_case(&me)));
    }

    #[test]
    fn finds_own_process_in_place() {
        let me = std::env::current_exe().unwrap();
        let me = me.file_name().unwrap().to_string_lossy().to_string();
        assert!(me.is_ascii());
        assert!(any_process(|n| eq_ignore_ascii_case_utf16(n, &me)));
        assert!(!any_process(|n| eq_ignore_ascii_case_utf16(n, "no-such-process-rrcap-test.exe")));
    }

    #[test]
    fn compares_ignoring_ascii_case() {
        assert!(eq_ignore_ascii_case_utf16(&utf16("OBS64.EXE"), "obs64.exe"));
        assert!(eq_ignore_ascii_case_utf16(&utf16("Streamlabs Desktop.exe"), "streamlabs desktop.exe"));
        assert!(!eq_ignore_ascii_case_utf16(&utf16("obs64.exe"), "obs32.exe"));
        assert!(!eq_ignore_ascii_case_utf16(&utf16("obs64.ex"), "obs64.exe"));
        assert!(!eq_ignore_ascii_case_utf16(&utf16("obs64.exe "), "obs64.exe"));
        assert!(!eq_ignore_ascii_case_utf16(&utf16(""), "obs.exe"));
        // 上の位に値がある UTF-16 は、下の位が ASCII と同じでも一致しない（U+016F の下の位は 'o'）
        assert!(!eq_ignore_ascii_case_utf16(&[0x016F, b'b' as u16, b's' as u16], "obs"));
        assert!(!eq_ignore_ascii_case_utf16(&utf16("ｏｂｓ.exe"), "obs.exe"));
    }
}
