# ravens-record-capture (rrcap)

ゲームの映像と音を [libobs](https://github.com/obsproject/obs-studio)（[libobs-rs](https://github.com/libobs-rs/libobs-rs)）で取り込み、呼び出し側の合図で録画するプログラムです。
[RAVEN'S RECORD](https://ravens-record.com) のデスクトップアプリの「試合のクリップ」で使っています（RAVEN'S RECORD とは別のプロセスとして動き、標準入出力だけでやり取りします）。
呼び出し側とは、標準入出力の JSON Lines（1 行 1 件の JSON）でやり取りします。

## 命令（標準入力）

| 命令 | 内容 |
|---|---|
| `{"cmd":"status"}` | OBS の部品があるか・取り込み中か |
| `{"cmd":"bootstrap"}` | OBS の部品を OBS 公式のリリースからダウンロードする（exe と同じフォルダ） |
| `{"cmd":"start", ...設定}` | ゲームのウィンドウを待って、取り込みを始める |
| `{"cmd":"record","path":"..."}` | 録画を始める（Hybrid MP4） |
| `{"cmd":"record_stop"}` | 録画を止めて、ファイルを書き終える |
| `{"cmd":"record_cancel"}` | 録画を止めて、ファイルを消す |
| `{"cmd":"stop"}` / `{"cmd":"quit"}` | 止める / 終了する |

`start` の設定（すべて省略できます）: `exe`（既定 `armoredcore6.exe`）・`window_title`（ウィンドウのタイトルの一部。指定すると、実行ファイル名に加えてタイトルでも絞る）・`source`（`game` = ゲームキャプチャ / `window` = ウィンドウキャプチャ / `monitor` = 画面全体、動作確認用）・`dir`・`width`・`height`・`fps`・`bitrate_kbps`・`codec`（`h264` / `hevc` / `av1` は GPU の圧縮、`x264` は CPU）・`audio`（ゲームの音）

## イベント（標準出力）

`hello`・`status`・`bootstrapped`・`waiting_for_game`・`capturing`（`mode`: `game` / `window` / `monitor`）・`source_changed`（`mode`）・`recording`・`recorded`（`path`）・`record_cancelled`・`stopped`・`error`。録画中に終了したときは、書きかけのファイルを消します。OBS のログは標準エラーに出ます。

## ビルド

Windows・Rust（MSVC）で `cargo build --release`（できあがり: `target\release\rrcap.exe`）。

C のソースを含む依存があるので、C のコンパイラ（`cl.exe`）も使います。Visual Studio を複数入れていて、リンカーや `cl.exe` が意図しない版になるときは、`CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER`（`link.exe`）・`CC`（`cl.exe`）・`LIB`・`INCLUDE` で、同じ版の Build Tools と Windows SDK を指定してください（Build Tools 2022 の MSVC 14.44 と Windows SDK 10.0.26100 で確認しています）。

## 前の部分を切り落とす

`rrcap.exe --trim <元の MP4> <書き出す MP4> <秒>` で、録画の前の部分を切り落とします（OBS は起動しません）。圧縮はやり直さず、指定した秒数以前のいちばん近いキーフレームから残します（録画はキーフレームを 1 秒ごとに打ちます）。索引（moov）の表だけを作り直すので、映像・音声の圧縮の方式は問いません。結果は標準出力に 1 行の JSON（`{"ok":true,"cut_sec":..}`）で返します。

## OBS との同時利用

OBS のゲームキャプチャは、ゲームに入れる部品が 1 つの相手にしか映像を渡さないため、rrcap と OBS が同時にゲームキャプチャを使うと、あとからつないだ方が真っ黒になります。
そのため `source` が `game` のとき、OBS など（`obs64.exe` など）が動いている間は、ゲームキャプチャの代わりにウィンドウキャプチャ（Windows Graphics Capture。ゲームに何も入れない）で取り込みます。
起動・終了は 2 秒ごとに調べ、録画を止めずに取り込みの方式だけを差し替えます（`source_changed`）。録画中に OBS などが終わったときは、その録画が終わるまでウィンドウキャプチャのままにします。
ゲームキャプチャが 10 秒つながらないとき（OBS が落ちたあとなど）も、ウィンドウキャプチャに切り替え、録画していないときに 2 分ごとに試し直します。

## ライセンス

GPL-3.0-or-later（libobs-rs に合わせています）。OBS Studio は GPL-2.0-or-later です。
