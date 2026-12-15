# ARTOFFICE広報動画作成ソフト v0.6.0

アプリの基盤を Tauri＋WebView2 から純正の Rust＋Slint 構成へ全面移行し，起動および編集動作を大幅に軽量化するとともに，GPU（Graphics Processing Unit）最適化，動画書き出しの一時停止・再開機能，および Windows 用インストーラーを導入した。

## 変更点

- GUI（Graphical User Interface）を Rust＋Slint へ移行し，WebView2 を不要にした。これまでの画面構成・日本語表現・キーボード操作を維持しつつ，より少ないメモリ消費と高い応答性で動作する。
- カット画面の動画プレビュー再生および音声出力を純正のネイティブ再生クレート（`aov-player`）へ刷新した。
- `ffprobe` の並列解析およびメタデータキャッシュを追加し，複数動画の読み込みを高速化した。
- GPU ハードウェアエンコード（`h264_nvenc` / `h264_qsv` / `h264_amf`）の設定調整，入力前シーク，不要な変換フィルター省略，条件付きの GPU 直接パイプライン（VRAM 上の零コピー処理）と `h264_metadata` BSF（Bitstream Filter）による `bt709` 色空間設定を実装した。
- 書き出し画面の進捗パネルに「一時停止」「再開」ボタンを追加した。OS（Operating System）のプロセス中断機能により出力処理を一時休止でき，経過時間からも一時停止時間を除外して計測する。
- Windows 版の配布形式をポータブル ZIP から Inno Setup によるインストーラー（`.exe`）へ変更し，管理者権限不要のユーザー領域への導入および `.aovproj` プロジェクトファイルの自動関連付けに対応した。
- macOS 版の `.app` バンドルおよび `.dmg` 生成を Rust バイナリ直接構成へ更新し，`Info.plist` に `.aovproj` ファイルの関連付けを追加した。

## ダウンロード

Release の「Assets」から，自分のパソコンに合うファイルを選ぶ。

| パソコン | ファイル |
|---|---|
| Windows 10・11の64ビット版 | `ARTOFFICE-video-maker-v0.6.0-windows-x64-setup.exe` |
| macOS 15以降，Apple Silicon（Mシリーズ） | `ARTOFFICE-video-maker-v0.6.0-macos-arm64.dmg` |
| macOS 15以降，Intel | `ARTOFFICE-video-maker-v0.6.0-macos-x64.dmg` |

Windows はインストーラー（`.exe`）を実行して画面の案内に従って導入する（WebView2 の追加導入や事前展開は不要）。Mac は DMG（Apple Disk Image）を開き，アプリを Applications へコピーする。必要なフォントと動画処理用ツールは同梱されている。

Mac 版は引き続き署名・公証済みだが，実機での画面操作および動画プレビューの詳細確認は[実機確認表](https://github.com/Yuto-0906/ARTOFFICE-video-maker/blob/main/docs/MAC_TEST_CHECKLIST.md)を参照する。

`macos-sources.tar.gz` は Mac 版のソース配布用。各配布ファイルには SHA-256（Secure Hash Algorithm 256-bit）のチェックサムが付き，Mac 版には署名・公証などの検証結果 `macos-*-verification.json` も付く。

## プロジェクトの互換性

v0.1.0～v0.5.0 で保存した `.aovproj` は，これまでどおり開ける。

操作手順は[README](https://github.com/Yuto-0906/ARTOFFICE-video-maker/blob/main/README.md)にまとめている。
