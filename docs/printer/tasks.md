# 3D プリンタの印刷状況画面 タスク

- PRD: [prd.md](prd.md) / 設計: [design.md](design.md)
- ブランチ: t3/issue105-rust-printer-poc
- PR は 1 本(途中で分けない)。タスクはコミット

| ID | 内容 | AC | 依存 | 種類 | 状態 | 開始 SHA | コミット | メモ |
|---|---|---|---|---|---|---|---|---|
| T1 | 取得の土台: `printer/handshake.rs`・`mqtt.rs`(`Framer`・符号化・TLS の verifier)・`report.rs`(解析・範囲・掃除と伏せ・合成・エラーの開閉と発生番号)、`token_file` の一般化(`safe_file.rs`)、依存の追加 | AC1, AC2, AC3, AC12(取り込み時の伏せ) | - | full | 完了 | 128636f | 8613121..c23a5ef | 修正 4 回(4 回目はユーザーの判断で追加、最後の 1 件はオーケストレータが直した)。見送った推奨: IPv4 が重なり途中に除去文字がある場合(`10.0.0.1\n42.\u200b168.0.1` で `***.168.0.1` が残る)→ 全体の最終レビューで再確認。broker の port 省略は 9883(資料 §3.5) |
| T2 | worker(接続・再接続・待ち・`catch_unwind`・panic の hook)、`Connector`、`PrinterProvider`・`World.printer`、設定 `[printer]`、`printer-check`。実機の確認(オーケストレータ) | AC4, AC5(単体), AC12, AC14(設定), AC15 | T1 | full | 完了 | 8262d57 | b7b3f87..060dd90 | 修正 4 回(4 回目はユーザーの判断で追加)。実機の printer-check は印刷中・待機中とも ok。見送った推奨(全体の最終レビューで再確認): 同じバッチの後続パケットで MQTT エラーのとき「つながった」のログが欠ける(worker.rs:1197)、check.rs 冒頭の封印の時点の説明、競合のテストで拒否の経路を通ったことの確認。電源の切り入れによるつなぎ直しは T8 で |
| T3 | 描画: `canvas.rs` の弧・角丸の塗り、`render/printer.rs`(`PrinterView`・状態ごとの描き分け・枠の計算・エラーのカード)、PNG の見本 | AC6 | T2 | full | 完了 | 060dd90 | d567cb7..2354531 | 修正 5 回(4・5 回目はユーザーの判断で追加。5 回目は STATUS の line_chart_ex を旧版と画素一致にするだけで、旧版の写しとの全画素比較のテストで確認)。設計との違い(T8 で design.md に反映): STALE の 1 分未満は「n 秒前」、温度グラフは 30 分の時間軸の timed_chart、枠+帯の下に小さな温度グラフ、畳んだ帯はヘッダを赤く、ACE は 1 箱、エラーカードは温度タイルの高さから下。見送り: 1280×720 で「42%」が「4…」(対象外の解像度)、乾燥中の判定(drying.status != 0)は推測、PrinterView の AC12 は T4 |
| T4 | 画面 `PrinterScreen`(中央の候補は `Plain` だけ)、`kiosk` への登録、起動時の巡回の直し、`start_screen` の検査、1 周期の順番 | AC7, AC11(Plain) | T2, T3 | full | 完了 | 2354531 | ab34ec6..9dc7fbb | 修正 3 回(3 回目はテストだけ。観測を通さない検査が落ちることを確かめて終了)。設計への追加(T8 で design.md に反映): 1 周期の順番に「early Provider の次に全画面の `observe`」、stats のプリンタの項目は `stats_tail` で行の末尾、`page()` は大文字。見送り(別 Issue 候補): agents 画面の `agents=N` が soak_summary.py に合わない既存の問題 |
| T5 | アラート: `AlertView::Printer`、manager のプリンタ用の枠(発生ごとの状態・抑え)、`visible_alert`、画面の中のカードと `5` キー | AC8, AC11(カード) | T4 | full | 完了 | 9dc7fbb | b6d37ef..83665db | 実機のフィラメント切れ(POC-009 付録 B)を反映する: `print` の code 10107 に日本語の見出し「フィラメント切れ」と案内文、code 10401(`用户发起`、一時停止の理由)はエラーとして開かず、開いている 10107 も閉じない(手で一時停止したときに中国語のアラートを出さない)。`info.project.pause` = 3(再開の途中)の扱い。ACE のスロット status 4(切れた)・7(空)の表示。→ 反映済み。修正 2 回。PRD どおり「つなぎ直しで出し直さない」(切断の通し番号)、10401 は開閉にも確かめ直しにも使わない、上限は枠に入れる直前にも判定、描く前の消灯は Pending に戻す。design.md の切断・消灯中の段落と visible_alert の 1 文を更新済み。見送った推奨: panic 復帰で切断の通し番号が戻らないことのテスト、描いた印を実行ループの表示成功の通知に寄せる案 |
| T6 | 3D: `model3mf.rs`(上限つき)、`PrinterModelScene`、候補 `Model`、下地とサムネイル | AC9, AC11(Model) | T4 | full | 実装中 | 83665db | | |
| T7 | カメラ: `miharashi-video` の `LiveDecoder` と ffmpeg のログ、`camera.rs`(状態の分け方)、カメラのコマンド、候補 `Camera` | AC10, AC11(Camera), AC12(カメラ) | T4 | full | 未着手 | | | |
| T8 | 文書(`config/example.toml`・`docs/USAGE.md`・`docs/DESIGN-screens.md`)、PNG の見本の出し直し、実機の確認と回帰確認 | AC13, AC14(文書) | T1〜T7 | quick | 未着手 | | | |
