//! OBS（libobs）での取り込みと録画
//!
//! OBS の呼び出しは、すべて main のスレッドから行う（このモジュールの値は別のスレッドに渡さない）。
//! ゲームキャプチャは、ゲームのウィンドウが出てから作る（それまでは WaitingForGame）。
//! 録画の出力とエンコーダは録画のたびに新しく作り、停止後に破棄する（NVENC 再利用時の終了クラッシュを避けるため）。
//! 停止にはタイムアウトを設け、出力が終了しない場合は異常状態として呼び出し側にプロセス再起動を委ねる。
//! OBS などが動いている間は、ゲームキャプチャの代わりにウィンドウキャプチャ（WGC）で録る（obs_detect.rs）。
//! 録画の途中でも、取り込みの方式だけを差し替える（録画は続く）。

use anyhow::{Context, Result, anyhow, bail};
use libobs_simple::output::simple::{
    HardwareCodec, HardwarePreset, ObsContextSimpleExt, X264Preset,
};
use libobs_simple::sources::ObsSourceBuilder;
use libobs_simple::sources::windows::{
    GameCaptureSourceBuilder, MonitorCaptureSourceBuilder, ObsGameCaptureMode, ObsHookRate,
    ObsHookableSourceTrait, ObsWindowCaptureMethod, ObsWindowPriority, WindowCaptureSourceBuilder,
};
use libobs_window_helper::{WindowSearchMode, get_all_windows};
use libobs_wrapper::context::ObsContext;
use libobs_wrapper::data::ObsDataSetters;
use libobs_wrapper::data::object::ObsObjectTrait;
use libobs_wrapper::data::output::{ObsOutputRef, ObsOutputTrait};
use libobs_wrapper::data::video::ObsVideoInfoBuilder;
use libobs_wrapper::enums::ObsLogLevel;
use libobs_wrapper::logger::ObsLogger;
use libobs_wrapper::scenes::{ObsSceneRef, SceneItemTrait};
use libobs_wrapper::utils::{ObsPath, StartupInfo, StartupPaths};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// ゲームキャプチャがこの秒数つながらなければ、ウィンドウキャプチャに切り替える
/// （OBS が落ちたあとなど、ゲームの部品が前の相手のまま応えないことがある。2026-11-20 に OBS を強制終了したあとで起きた）
const HOOK_TIMEOUT: Duration = Duration::from_secs(10);
/// つながらずにウィンドウキャプチャにしたあと、録画していないときに、ゲームキャプチャを試し直すまでの秒数
const HOOK_RETRY: Duration = Duration::from_secs(120);
/// 録画の停止（Hybrid MP4 の書き出し完了とエンコーダ解放）を待つ上限
/// （通常は数ミリ秒。NVENC が終了時にクラッシュして停止通知が返らなくなってもゾンビ化させないため）
const STOP_TIMEOUT: Duration = Duration::from_secs(15);

use crate::protocol::StartSettings;

pub struct Capture {
    settings: StartSettings,
    ctx: ObsContext,
    scene: ObsSceneRef,
    /// 現在の録画に紐づく出力（録画開始ごとに新しく作り、停止後に破棄する）
    output: Option<ObsOutputRef>,
    /// 録画出力名の通し番号（前回の出力名と衝突しないように）
    output_serial: u32,
    /// libobs / NVENC が異常停止などで復旧不能な状態になったか（true ならプロセスを終了して再起動させる）
    unhealthy: bool,
    /// ゲームキャプチャを作って取り込みを始めたか
    started: bool,
    /// いまの取り込み（"game" のときに、方式を差し替えるため）
    item: Option<Arc<dyn SceneItemTrait>>,
    /// いまの取り込みの方式: "game"（ゲームキャプチャ）/ "window"（ウィンドウキャプチャ）/ "monitor"
    mode: &'static str,
    /// 取り込みの部品の名前の通し番号（差し替えたとき、名前が重ならないように）
    serial: u32,
    /// ゲームキャプチャがつながったかを調べる（つながったという知らせが届いていれば true）
    hook_check: Option<Box<dyn Fn() -> bool>>,
    /// ゲームキャプチャを置いた時刻と、つながったか
    game_added_at: Instant,
    hooked: bool,
    /// ゲームキャプチャがつながらなかったので、ウィンドウキャプチャにした時刻
    hook_failed_at: Option<Instant>,
    /// 録画中のファイル
    recording: Option<PathBuf>,
}

impl Capture {
    /// OBS を起動し、エンコーダが利用可能か検証する（取り込み・録画はまだ始めない）
    pub fn new(settings: StartSettings) -> Result<Self> {
        let video = ObsVideoInfoBuilder::new()
            .base_width(settings.width)
            .base_height(settings.height)
            .output_width(settings.width)
            .output_height(settings.height)
            .fps_num(settings.fps)
            .fps_den(1)
            .build();
        let paths = StartupPaths::new(
            ObsPath::from_relative("data/libobs"),
            ObsPath::new(&prepare_plugins()?.display().to_string()),
            ObsPath::from_relative("data/obs-plugins/%module%"),
        );
        // プラグインの設定ファイルの置き場（指定しないと、起動したときのフォルダに書かれる）
        let config_dir = exe_dir()?.join("rrcap-config");
        std::fs::create_dir_all(&config_dir)?;
        let mut ctx = StartupInfo::new()
            .set_startup_paths(paths)
            .set_module_config_path(ObsPath::new(&config_dir.display().to_string()))
            .set_video_info(video)
            .set_logger(Box::new(StderrLogger))
            .start()
            .context("OBS を起動できませんでした")?;

        std::fs::create_dir_all(&settings.dir)
            .with_context(|| format!("保存先を作れませんでした: {}", settings.dir))?;
        // 起動時点でエンコーダが構築できるか 1 回だけ確認し、すぐ破棄する（実際の録画ごとに新しく作る）
        let placeholder = Path::new(&settings.dir).join("rrcap_probe.mp4");
        let probe = build_output(&mut ctx, &settings, "rrcap_probe", &placeholder)?;
        drop(probe);
        let scene = ctx.scene("rrcap_scene", Some(0))?;
        Ok(Self {
            settings,
            ctx,
            scene,
            output: None,
            output_serial: 0,
            unhealthy: false,
            started: false,
            item: None,
            mode: "",
            serial: 0,
            hook_check: None,
            game_added_at: Instant::now(),
            hooked: false,
            hook_failed_at: None,
            recording: None,
        })
    }

    pub fn is_started(&self) -> bool {
        self.started
    }

    /// まだ取り込みを始めていなければ、ゲームのウィンドウを探して始める。始めたらウィンドウの名前を返す
    pub fn try_start(&mut self) -> Result<Option<String>> {
        if self.started {
            return Ok(None);
        }
        let label = match self.settings.source.as_str() {
            "monitor" => {
                let monitors = MonitorCaptureSourceBuilder::get_monitors()?;
                let monitor = monitors
                    .first()
                    .ok_or_else(|| anyhow!("画面が見つかりません"))?;
                let item = self
                    .ctx
                    .source_builder::<MonitorCaptureSourceBuilder, _>("rrcap_monitor")?
                    .set_monitor(monitor)
                    .add_to_scene(&mut self.scene)?;
                item.fit_source_to_screen()?;
                self.mode = "monitor";
                "monitor".to_string()
            }
            "game" => {
                let Some(window) = find_window(&self.settings.exe, None)? else {
                    return Ok(None);
                };
                let mode = self.desired_mode();
                self.add_game_source(mode, &window)?;
                window
                    .title
                    .clone()
                    .unwrap_or_else(|| self.settings.exe.clone())
            }
            "window" => {
                let Some(window) =
                    find_window(&self.settings.exe, self.settings.window_title.as_deref())?
                else {
                    return Ok(None);
                };
                self.add_game_source("window", &window)?;
                window
                    .title
                    .clone()
                    .unwrap_or_else(|| self.settings.exe.clone())
            }
            other => bail!("知らない取り込みの方式です: {other}"),
        };
        self.started = true;
        Ok(Some(label))
    }

    /// ゲームを取り込む部品を作って、場面に置く（mode: "game" / "window"）
    fn add_game_source(&mut self, mode: &'static str, window: &libobs_window_helper::WindowInfo) -> Result<()> {
        self.serial += 1;
        let item: Arc<dyn SceneItemTrait> = if mode == "window" {
            // ゲームに何も入れない取り込み（OBS のゲームキャプチャと同時に使える）。最小化している間は映らない
            let priority = if self.settings.window_title.as_deref().is_some_and(|t| !t.trim().is_empty()) {
                ObsWindowPriority::Title
            } else {
                ObsWindowPriority::Executable
            };
            let builder = self
                .ctx
                .source_builder::<WindowCaptureSourceBuilder, _>(format!("rrcap_window_{}", self.serial))?
                .set_window(window)
                .set_priority(priority)
                .set_capture_method(ObsWindowCaptureMethod::MethodWgc)
                .set_cursor(false)
                .set_client_area(true);
            let builder = if self.settings.audio {
                builder.set_capture_audio(true)?
            } else {
                builder
            };
            let item = builder.add_to_scene(&mut self.scene)?;
            item.fit_source_to_screen()?;
            Arc::new(item)
        } else {
            let builder = self
                .ctx
                .source_builder::<GameCaptureSourceBuilder, _>(format!("rrcap_game_{}", self.serial))?
                .set_capture_mode(ObsGameCaptureMode::CaptureSpecificWindow)
                .set_window(window)
                .set_capture_cursor(false)
                .set_capture_overlays(false)
                .set_anti_cheat_hook(true) // アンチチートのあるゲーム向けの方式（OBS の既定と同じ）
                // ゲームが描画の仕組みを作り直したとき（試合の開始・ロード）に、すぐつなぎ直す（遅いと、その間が真っ黒になる）
                .set_hook_rate(ObsHookRate::Fastest);
            let builder = if self.settings.audio {
                builder.set_capture_audio(true)?
            } else {
                builder
            };
            let item = builder.add_to_scene(&mut self.scene)?;
            item.fit_source_to_screen()?;
            // つながったら届く知らせ（hooked）を受け取る
            let rx = item.inner_source().source_specific_signals().on_hooked()?;
            self.hook_check = Some(Box::new(move || rx.try_recv().is_ok()));
            self.game_added_at = Instant::now();
            self.hooked = false;
            Arc::new(item)
        };
        if mode != "game" {
            self.hook_check = None;
        }
        self.item = Some(item);
        self.mode = mode;
        Ok(())
    }

    /// OBS などが動いていれば、ウィンドウキャプチャ。ゲームキャプチャがつながらなかったあとも、しばらく（録画中はずっと）ウィンドウキャプチャ。
    /// 録画中に OBS などが終わっても、その録画（試合）が終わるまではウィンドウキャプチャのまま（試合の途中で方式を変えない。
    /// OBS が落ちたときは、ゲームキャプチャに戻すと、つながらずに黒くなることがあるため）
    fn desired_mode(&self) -> &'static str {
        // 録画中のウィンドウキャプチャは変えないので、プロセスの一覧を取る前に決める
        if self.mode == "window" && self.recording.is_some() {
            return "window";
        }
        if crate::obs_detect::obs_running() {
            return "window";
        }
        match self.hook_failed_at {
            Some(at) if self.recording.is_some() || at.elapsed() < HOOK_RETRY => "window",
            _ => "game",
        }
    }

    /// ゲームキャプチャがつながったかを確かめ、HOOK_TIMEOUT を過ぎてもつながらなければ、つながらなかったことにする
    fn check_hook(&mut self) {
        if self.mode != "game" || self.hooked {
            return;
        }
        if self.hook_check.as_ref().is_some_and(|f| f()) {
            self.hooked = true;
            self.hook_failed_at = None;
            return;
        }
        if self.game_added_at.elapsed() >= HOOK_TIMEOUT {
            eprintln!("[rrcap] ゲームキャプチャが {} 秒つながらないため、ウィンドウキャプチャにします", HOOK_TIMEOUT.as_secs());
            self.hook_failed_at = Some(Instant::now());
        }
    }

    /// OBS などの起動・終了に合わせて、取り込みの方式を差し替える（録画は止めない）。差し替えたら新しい方式を返す
    pub fn sync_mode(&mut self) -> Result<Option<&'static str>> {
        if !self.started || self.settings.source != "game" {
            return Ok(None);
        }
        self.check_hook();
        let mode = self.desired_mode();
        if mode == self.mode {
            return Ok(None);
        }
        let Some(window) = find_window(&self.settings.exe, None)? else {
            return Ok(None); // ゲームのウィンドウが無い（閉じた）: いまのままにする
        };
        // 先に今の取り込みを外す（ゲームキャプチャを外すと、ゲームの部品が OBS に映像を渡せるようになる）
        if let Some(old) = self.item.take() {
            self.scene.remove_item(old.as_ref())?;
        }
        self.add_game_source(mode, &window)?;
        Ok(Some(mode))
    }

    pub fn mode(&self) -> &'static str {
        self.mode
    }

    /// 録画を始める（path に書く）。録画中なら、いまの録画を捨ててから始める
    pub fn record(&mut self, path: &str) -> Result<()> {
        if !self.started {
            bail!("まだ取り込みを始めていません");
        }
        if self.recording.is_some() {
            self.cancel()?;
        }
        // 前回の出力が残っていれば確実に解放してから新しく作る
        self.output = None;

        let path = PathBuf::from(path);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        self.output_serial = self.output_serial.wrapping_add(1);
        let output_name = format!("rrcap_recording_{}", self.output_serial);
        let output = build_output(&mut self.ctx, &self.settings, &output_name, &path)?;
        if let Err(err) = output.start() {
            let err_text = format!("{err:#}");
            let still_active = output.is_active().unwrap_or(false);
            if still_active || is_already_active_error(&err_text) {
                self.unhealthy = true;
                std::mem::forget(output);
                eprintln!(
                    "[rrcap] 録画出力が異常状態（active={still_active}）のため、プロセスを終了して再起動させます: {err_text}"
                );
            }
            return Err(err).context("録画を始められませんでした");
        }
        self.output = Some(output);
        self.recording = Some(path);
        Ok(())
    }

    /// 録画を止めて（ファイルを書き終えるまで待つ）、ファイルの場所を返す
    pub fn finish(&mut self) -> Result<String> {
        let path = self
            .recording
            .take()
            .ok_or_else(|| anyhow!("録画していません"))?;
        let output = self
            .output
            .take()
            .ok_or_else(|| anyhow!("録画の出力がありません"))?;
        let stop_res = output.stop_with_timeout(STOP_TIMEOUT);
        let still_active = output.is_active().unwrap_or(true);
        if stop_res.is_ok() && !still_active {
            // 正常停止: エンコーダを含めて解放し、次の録画は新しい出力で始める
            drop(output);
            return Ok(path.display().to_string());
        }

        // NVENC 終了時クラッシュ等で libobs の停止完了が返らず、output が active のまま残ったケース
        self.unhealthy = true;
        eprintln!(
            "[rrcap] 録画の停止が完了しませんでした (res={stop_res:?}, active={still_active})。ゾンビ化を防ぐためプロセスを終了します"
        );
        // active なまま drop すると obs_output_release 内で固まる恐れがあるため、即時 exit に任せる
        std::mem::forget(output);

        // Hybrid MP4 はエンコーダ解放より前にファイナライズ完了している場合があるため、書き出し済みファイルを救済する
        if is_non_empty_file(&path) {
            eprintln!(
                "[rrcap] 書き出し済みの録画ファイルを救済します: {}",
                path.display()
            );
            return Ok(path.display().to_string());
        }
        match stop_res {
            Err(e) => Err(e).context("録画を止められませんでした"),
            Ok(()) => bail!("録画出力が停止状態になりませんでした"),
        }
    }

    /// 録画を止めて、ファイルを消す
    pub fn cancel(&mut self) -> Result<()> {
        let Some(path) = self.recording.take() else {
            self.output = None;
            return Ok(());
        };
        let Some(output) = self.output.take() else {
            let _ = std::fs::remove_file(&path);
            return Ok(());
        };
        let stop_res = output.stop_with_timeout(STOP_TIMEOUT);
        let still_active = output.is_active().unwrap_or(true);
        if stop_res.is_ok() && !still_active {
            drop(output);
            let _ = std::fs::remove_file(&path); // 書きかけのファイル。消せなくても、次の録画は始められる
            return Ok(());
        }

        self.unhealthy = true;
        eprintln!(
            "[rrcap] 録画のキャンセル停止が完了しませんでした (res={stop_res:?}, active={still_active})。プロセスを終了します"
        );
        std::mem::forget(output);
        let _ = std::fs::remove_file(&path);
        match stop_res {
            Err(e) => Err(e).context("録画を止められませんでした"),
            Ok(()) => bail!("録画出力が停止状態になりませんでした"),
        }
    }

    pub fn is_recording(&self) -> bool {
        self.recording.is_some()
    }

    pub fn is_unhealthy(&self) -> bool {
        self.unhealthy
    }

    pub fn encoder_name(&self) -> String {
        self.settings.codec.clone()
    }

    /// 終わる: 録画中なら、書きかけのファイルは消す（試合の途中で終わった録画は使わない）
    pub fn stop(mut self) -> Result<()> {
        self.cancel()
    }
}

/// 1 回の録画（または起動時の検証）に使う出力とエンコーダを新しく構築する
fn build_output(
    ctx: &mut ObsContext,
    settings: &StartSettings,
    name: &str,
    path: &Path,
) -> Result<ObsOutputRef> {
    let builder = ctx
        .simple_output_builder(name, ObsPath::new(&path.display().to_string()))
        .video_bitrate(settings.bitrate_kbps)
        .audio_bitrate(160);
    let builder = match settings.codec.as_str() {
        "h264" => builder.require_hardware_encoder(HardwareCodec::H264, HardwarePreset::Balanced),
        "hevc" => builder.require_hardware_encoder(HardwareCodec::HEVC, HardwarePreset::Balanced),
        "av1" => builder.require_hardware_encoder(HardwareCodec::AV1, HardwarePreset::Balanced),
        "x264" => builder.x264_encoder(X264Preset::VeryFast),
        other => bail!("知らない圧縮の方式です: {other}"),
    };
    let output = builder
        .build()
        .context("録画を用意できませんでした（GPU の圧縮が使えない可能性）")?;
    // キーフレームを 1 秒ごとに打つ（試合のあとで前の部分を切り落とすとき、狙った場面の 1 秒以内から始められるように。trim.rs）
    if let Some(encoder) = output.attached_video_encoder()? {
        let mut data = ctx.data()?;
        data.set_int("keyint_sec", 1)?;
        encoder.update_settings(data)?;
    }
    Ok(output)
}

fn is_non_empty_file(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() > 0)
}

fn is_already_active_error(message: &str) -> bool {
    message.to_ascii_lowercase().contains("already active")
}

/// 実行ファイル名が exe（かつ title_filter 指定時はタイトル部分一致）のウィンドウ（最小化しているものも含む）
fn find_window(exe: &str, title_filter: Option<&str>) -> Result<Option<libobs_window_helper::WindowInfo>> {
    let windows = get_all_windows(WindowSearchMode::IncludeMinimized)
        .map_err(|e| anyhow!("ウィンドウの一覧を取れませんでした: {e:?}"))?;
    let needle = title_filter
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_lowercase());
    Ok(windows.into_iter().find(|w| {
        let exe_ok = Path::new(&w.full_exe)
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case(exe));
        if !exe_ok {
            return false;
        }
        match &needle {
            Some(t) => w
                .title
                .as_deref()
                .is_some_and(|wt| wt.to_lowercase().contains(t)),
            None => true,
        }
    }))
}

fn exe_dir() -> Result<PathBuf> {
    Ok(std::env::current_exe()?
        .parent()
        .ok_or_else(|| anyhow!("exe のフォルダが分かりません"))?
        .to_path_buf())
}

/// 使う OBS のプラグイン。配信の宛先の取得（rtmp-services。起動時にネットへ出る）や、使わない入力・フィルターは読み込まない
const PLUGINS: &[&str] = &[
    "win-capture.dll",
    "win-wasapi.dll",
    "obs-ffmpeg.dll",
    "obs-outputs.dll", // Hybrid MP4（録画中に落ちても途中まで再生できる）の書き出し
    "obs-nvenc.dll",
    "obs-qsv11.dll",
    "obs-x264.dll",
];

/// 使うプラグインだけを、exe と同じフォルダの rrcap-plugins に写す（OBS の部品のフォルダはそのままにする）
fn prepare_plugins() -> Result<PathBuf> {
    let base = exe_dir()?;
    let src = base.join("obs-plugins").join("64bit");
    let dst = base.join("rrcap-plugins");
    std::fs::create_dir_all(&dst)?;
    for name in PLUGINS {
        let from = src.join(name);
        let to = dst.join(name);
        let stale = match (std::fs::metadata(&from), std::fs::metadata(&to)) {
            (Ok(a), Ok(b)) => a.len() != b.len() || a.modified().ok() > b.modified().ok(),
            (Ok(_), Err(_)) => true,
            (Err(_), _) => bail!("OBS のプラグインがありません: {name}"),
        };
        if stale {
            std::fs::copy(&from, &to)
                .with_context(|| format!("プラグインを写せませんでした: {name}"))?;
        }
    }
    Ok(dst)
}

/// OBS のログは標準エラーへ（標準出力はイベントだけにする）
#[derive(Debug)]
struct StderrLogger;

impl ObsLogger for StderrLogger {
    fn log(&mut self, level: ObsLogLevel, msg: String) {
        eprintln!("[obs {level:?}] {msg}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn already_active_error_matches_case_insensitively() {
        assert!(is_already_active_error("OBS Error: Output is already active."));
        assert!(is_already_active_error("OUTPUT ALREADY ACTIVE"));
        assert!(!is_already_active_error("OBS Error: Failed to start output"));
    }

    #[test]
    fn non_empty_file_detects_missing_empty_and_written() {
        let dir = std::env::temp_dir().join(format!("rrcap_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let missing = dir.join("missing.mp4");
        let empty = dir.join("empty.mp4");
        let valid = dir.join("valid.mp4");

        std::fs::write(&empty, b"").unwrap();
        std::fs::write(&valid, b"ftypmp42").unwrap();

        assert!(!is_non_empty_file(&missing));
        assert!(!is_non_empty_file(&empty));
        assert!(is_non_empty_file(&valid));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
