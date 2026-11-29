# 3D プリンタの印刷状況画面 タスク

- PRD: [prd.md](prd.md) / 設計: [design.md](design.md)
- ブランチ: t3/issue105-rust-printer-poc
- PR は 1 本(途中で分けない)。タスクはコミット

| ID | 内容 | AC | 依存 | 種類 | 状態 | 開始 SHA | コミット | メモ |
|---|---|---|---|---|---|---|---|---|
| T1 | 取得の土台: `printer/handshake.rs`・`mqtt.rs`(`Framer`・符号化・TLS の verifier)・`report.rs`(解析・範囲・掃除と伏せ・合成・エラーの開閉と発生番号)、`token_file` の一般化(`safe_file.rs`)、依存の追加 | AC1, AC2, AC3, AC12(取り込み時の伏せ) | - | full | 完了 | 128636f | 8613121..c23a5ef | 修正 4 回(4 回目はユーザーの判断で追加、最後の 1 件はオーケストレータが直した)。見送った推奨: IPv4 が重なり途中に除去文字がある場合(`10.0.0.1\n42.\u200b168.0.1` で `***.168.0.1` が残る)→ 全体の最終レビューで再確認。broker の port 省略は 9883(資料 §3.5) |
| T2 | worker(接続・再接続・待ち・`catch_unwind`・panic の hook)、`Connector`、`PrinterProvider`・`World.printer`、設定 `[printer]`、`printer-check`。実機の確認(オーケストレータ) | AC4, AC5(単体), AC12, AC14(設定), AC15 | T1 | full | 実装中 | 8262d57 | b7b3f87..95300ed | 修正 3 回で上限、ユーザーの判断で 4 回目へ。残りの必須 1 件: printer-check の期限の確定中に、封印で拒否した受信が `Offline(Internal)` として公開され、理由が timeout でなく internal になる競合(worker.rs:384・834・1223)。推奨: 切断の公開をログより先に、`--seconds` と確定の待ち(最大 2 秒)を設計と CLI の説明に。実機の printer-check は 95300ed で 3 回 ok |
| T3 | 描画: `canvas.rs` の弧・角丸の塗り、`render/printer.rs`(`PrinterView`・状態ごとの描き分け・枠の計算・エラーのカード)、PNG の見本 | AC6 | T2 | full | 未着手 | | | |
| T4 | 画面 `PrinterScreen`(中央の候補は `Plain` だけ)、`kiosk` への登録、起動時の巡回の直し、`start_screen` の検査、1 周期の順番 | AC7, AC11(Plain) | T2, T3 | full | 未着手 | | | |
| T5 | アラート: `AlertView::Printer`、manager のプリンタ用の枠(発生ごとの状態・抑え)、`visible_alert`、画面の中のカードと `5` キー | AC8, AC11(カード) | T4 | full | 未着手 | | | |
| T6 | 3D: `model3mf.rs`(上限つき)、`PrinterModelScene`、候補 `Model`、下地とサムネイル | AC9, AC11(Model) | T4 | full | 未着手 | | | |
| T7 | カメラ: `miharashi-video` の `LiveDecoder` と ffmpeg のログ、`camera.rs`(状態の分け方)、カメラのコマンド、候補 `Camera` | AC10, AC11(Camera), AC12(カメラ) | T4 | full | 未着手 | | | |
| T8 | 文書(`config/example.toml`・`docs/USAGE.md`・`docs/DESIGN-screens.md`)、PNG の見本の出し直し、実機の確認と回帰確認 | AC13, AC14(文書) | T1〜T7 | quick | 未着手 | | | |
