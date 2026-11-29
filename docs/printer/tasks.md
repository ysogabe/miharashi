# 3D プリンタの印刷状況画面 タスク

- PRD: [prd.md](prd.md) / 設計: [design.md](design.md)
- ブランチ: t3/issue105-rust-printer-poc
- PR は 1 本(途中で分けない)。タスクはコミット

| ID | 内容 | AC | 依存 | 種類 | 状態 | 開始 SHA | コミット | メモ |
|---|---|---|---|---|---|---|---|---|
| T1 | 取得の土台: `printer/handshake.rs`・`mqtt.rs`(`Framer`・符号化・TLS の verifier)・`report.rs`(解析・範囲・掃除と伏せ・合成・エラーの開閉と発生番号)、`token_file` の一般化(`safe_file.rs`)、依存の追加 | AC1, AC2, AC3, AC12(取り込み時の伏せ) | - | full | 実装中 | 128636f | 8613121, 6f79278, bb16958, a988ad1 | 修正 3 回の上限。3 回目のレビューで必須 5 件が残る(範囲外の数を null にする副作用、FW の IPv4 の例外、除去文字が MAC の境界と内部の両方にある場合、task_id が変わったときの print_status の引き継ぎ、伏せた後の state でジョブの有効性を判定)。ユーザーの判断で 4 回目の修正を 1 回だけ追加(残ればメモして T2 へ) |
| T2 | worker(接続・再接続・待ち・`catch_unwind`・panic の hook)、`Connector`、`PrinterProvider`・`World.printer`、設定 `[printer]`、`printer-check`。実機の確認(オーケストレータ) | AC4, AC5(単体), AC12, AC14(設定), AC15 | T1 | full | 未着手 | | | |
| T3 | 描画: `canvas.rs` の弧・角丸の塗り、`render/printer.rs`(`PrinterView`・状態ごとの描き分け・枠の計算・エラーのカード)、PNG の見本 | AC6 | T2 | full | 未着手 | | | |
| T4 | 画面 `PrinterScreen`(中央の候補は `Plain` だけ)、`kiosk` への登録、起動時の巡回の直し、`start_screen` の検査、1 周期の順番 | AC7, AC11(Plain) | T2, T3 | full | 未着手 | | | |
| T5 | アラート: `AlertView::Printer`、manager のプリンタ用の枠(発生ごとの状態・抑え)、`visible_alert`、画面の中のカードと `5` キー | AC8, AC11(カード) | T4 | full | 未着手 | | | |
| T6 | 3D: `model3mf.rs`(上限つき)、`PrinterModelScene`、候補 `Model`、下地とサムネイル | AC9, AC11(Model) | T4 | full | 未着手 | | | |
| T7 | カメラ: `miharashi-video` の `LiveDecoder` と ffmpeg のログ、`camera.rs`(状態の分け方)、カメラのコマンド、候補 `Camera` | AC10, AC11(Camera), AC12(カメラ) | T4 | full | 未着手 | | | |
| T8 | 文書(`config/example.toml`・`docs/USAGE.md`・`docs/DESIGN-screens.md`)、PNG の見本の出し直し、実機の確認と回帰確認 | AC13, AC14(文書) | T1〜T7 | quick | 未着手 | | | |
