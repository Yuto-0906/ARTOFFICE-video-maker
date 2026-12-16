# ARTOFFICE広報動画作成ソフト v0.6.1

v0.6.0 の Windows 環境における画面表示の互換性を改善した修正版。

## 変更点

- GUI（Graphical User Interface）の描画エンジンを OpenGL（WGL：Windows OpenGL）依存の `femtovg` から，Windows 標準の Direct3D 12（macOS では Metal）を用いる `femtovg-wgpu`＋ソフトウェア描画自動フォールバック構成へ切り替えた。これにより，一部 PC（Personal Computer）や内蔵 GPU（Graphics Processing Unit）環境で起動直後にウィンドウ内が真っ白のまま表示されない問題を解消した。
- 互換性検証やトラブルシューティング用の起動オプション `--software`（または環境変数 `AOV_SOFTWARE_RENDER=1`／`SLINT_BACKEND=winit-software`）および起動時エラーダイアログ表示を追加した。

## ダウンロード

Release の「Assets」から，自分のパソコンに合うファイルを選ぶ。

| パソコン | ファイル |
|---|---|
| Windows 10・11の64ビット版 | `ARTOFFICE-video-maker-v0.6.1-windows-x64-setup.exe` |
| macOS 15以降，Apple Silicon（Mシリーズ） | `ARTOFFICE-video-maker-v0.6.1-macos-arm64.dmg` |
| macOS 15以降，Intel | `ARTOFFICE-video-maker-v0.6.1-macos-x64.dmg` |

Windows はインストーラー（`.exe`）を実行して画面の案内に従って導入する（WebView2 の追加導入や事前展開は不要）。Mac は DMG（Apple Disk Image）を開き，アプリを Applications へコピーする。必要なフォントと動画処理用ツールは同梱されている。

`macos-sources.tar.gz` は Mac 版のソース配布用。各配布ファイルには SHA-256（Secure Hash Algorithm 256-bit）のチェックサムが付き，Mac 版には署名・公証などの検証結果 `macos-*-verification.json` も付く。

## プロジェクトの互換性

v0.1.0～v0.6.0 で保存した `.aovproj` は，そのまま開ける。
