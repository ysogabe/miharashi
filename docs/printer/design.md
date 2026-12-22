# 3D プリンタの印刷状況画面 設計

## 概要

[PRD](prd.md) の R1〜R12 を実装する。プリンタへのつなぎ方は [PoC-009](../poc/POC-009.md) で確かめた案 A(Rust だけで直接つなぐ)。PoC-009 §5 の計画は、この設計書で置き換える(画面構成・アラート・3D・カメラを足した)。PR は 1 本。

パスはリポジトリの root から書く。`app/` は `crates/miharashi-app/src/`、`render/` は `crates/miharashi-render/src/` の略。

2026-11-29: 実装(T1〜T7)と実機の確認(POC-009 付録 B)に合わせて直した。設計から変わったところは、該当の節に「実装で変えた」と添えてある。依存の表(「今の作り」)は調査した時点の値のまま残している。

## 今の作り(調査結果)

| 項目 | 場所 | 要点 |
|---|---|---|
| 画面と取得の契約 | `app/screen.rs:50-61`(`World`)、`:71`(`Provider`)、`:87-164`(`Screen`)、`:163`(`stats`) | Provider は毎周期 `update(&mut World)`(ブロックしない)。画面は `tick` / `render` / `render_composite` / `handle_action` / `key_labels` / `is_empty` / `set_presentation(visible, covered, display_on)`。`stats` は journal の stats 行に出る |
| 取得の前例 | `app/daidai.rs:256`(`Shared`)、`:286-337`(`start`)、`:339-358`(`DaidaiProvider` が `try_lock` で写す) | スレッド名を付けて起動、失敗しても落ちない、ログは理由が変わったときだけ |
| 外部取得と STALE の前例 | `app/aircraft.rs:389-476`、`app/app/screens/aircraft.rs:11,59-80` | 取得時刻を一緒に持ち、古ければ表示を変える |
| 画面の登録 | `app/app.rs:145-236`(`kiosk` の画面)、`:228-240`(Provider)、`:246-253`(巡回) | 登録順が巡回と操作パネルの順。`enabled` で出し分け、テストは `app.rs:368` の形 |
| アラート層 | `app/app/manager.rs:72`(`alert` の 1 枠)、`:501`(`with_alerts`)、`:518`(`alert_active`)、`:534` と `:782`(覆われの判定)、`:615`(キーで閉じる)、`:661`(`show_screen` で閉じる)、`:670-690`(受信は最新の 1 件だけ残す)、`:934`(`wants_screen` = アラートあり)。点灯の判断は `app/runtime.rs:741` | 1 枠・最新が前を置き換える・アラートがあれば点灯 |
| アラートの描画 | `render/alert.rs:274-285`(`AlertView::{Quake, Disaster}` と `overlay`) | 全画面を覆う |
| 巡回 | `app/app/manager.rs:294`(起動時の最初の画面: `rotatable` だけを見て `skip_if_empty` を見ない)、`:215`(`rotatable`)、`:351-406`(`tick_rotation`、`skip_if_empty && is_empty()` で飛ばす、アラート中は時計を止める) | 起動時の選択だけ直す(R4) |
| 画面 id の固定リスト | `app/config.rs:1769`(`START_SCREENS`、巡回の検証 `:1864-1870` でも使う)、`:1818`(`start_screen = daidai` の有効の検査)、`:1821`(`REFRESH_SCREENS`) | `printer` を足し、daidai と同じ有効の検査を足す |
| 3D の前例 | `app/app/screens/cube.rs:37-52`(シェーダ)、`:121-149`(頂点)、`:242-317`(遅延生成・描画・解放)、`:415-441`(`Composite::Gl`)。GL の失敗時は `app/app/manager.rs:234`(以後その画面の GL を止める)、`:879-890`(`base` だけにする) | cube は `needs_gl = true` で CPU では巡回から外れる。printer は `needs_gl = false` にする |
| 描画部品 | `render/canvas.rs`(矩形・線・円・`draw_pixmap`(等倍のみ))、`render/chart.rs:50`(`line_chart_ex`)、`render/text.rs:53,59`、`render/photo_layout.rs:36`(`scale(h)`) | 弧の公開 API は無い。角丸は `render/daidai.rs:286` に非公開の関数(アバターのクリップにも使う) |
| PNG のデコード | `render/daidai.rs:349`(`decode_avatar`: デコードしたあとに 4096px を判定) | 寸法はデコードの前に確かめる別の関数にする |
| 動画 | `crates/miharashi-video/src/lib.rs:459-580`(`CpuDecoder`)、`:279`(最後まで読むと先頭へ戻る)、`app/daidai_video.rs:66-91`(`video` と Linux の両方のときだけ ffmpeg) | ファイル用。URL・オプション・中断・寸法の上限は無い。ffmpeg のログの設定はどこにも無い(既定で stderr に出る) |
| ファイルの安全な開き方 | `app/token_file.rs:70`(`open_regular_nofollow`: `O_NOFOLLOW`・`O_NONBLOCK`・`fstat` で通常のファイルか確かめる)、`:93`(`read_bounded`) | エラーの型が token 用。名前を一般化して使い回す |
| 見本の PNG | `app/main.rs:279-335`(`png` / `png_with`、既定 1920×1080、`--size`)、`:467-486`(daidai の見本) | 同じ形で足す |
| 依存 | Cargo.lock | rustls 0.23.45 + ring、ureq 3.4.2、roxmltree 0.20.0 と flate2 1.1.10(どちらも推移依存)。zip・aes・cbc・md-5・tokio は無い。ureq の既定は環境変数のプロキシを使い、リダイレクトを 10 回たどる |

## 方針

| 決めること | 選んだ案 | 選ばなかった案と理由 |
|---|---|---|
| 取得 | Rust で直接(プリンタ専用の ureq の Agent + rustls + 自前の MQTT 3.1.1) | rumqttc: tokio を連れてくる。案 B(Python の常駐): 外部プロセスが要る |
| 取得の形 | daidai 型(worker → `Shared` → Provider → `World.printer`) | aircraft 型(画面が `Shared` を直接読む): アラートの判定に使う値も manager に渡したいので World に写すほうが揃う |
| エラーの発生の判定 | worker がレポートを合成するときに、エラーごとに発生番号(`occurrence`)を付ける | Provider が周期ごとに集合を比べる: 周期の間の発生と、同じ元のコードの変化を見落とす |
| エラーのアラート | manager に**プリンタ用の 2 つ目の枠**を足し、「いま見えるアラート」を 1 つの関数で決めて、描画・覆われ・巡回・キーのすべてがそれを見る。点灯の判断(`wants_screen`)だけは地震・災害の枠だけを見る | 地震と同じチャンネルに載せる: 1 枠・最新優先なので、地震を消したり消されたりし、点灯の判断にも入ってしまう |
| 3D の読み込み | `zip`(deflate と無圧縮だけ)+ `quick-xml`(DOM を作らないイベントの読み方で、深さ・属性・要素の数を読みながら制限する)。ファイルはメモリの写しから読み、頂点は読み込みのスレッドで作っておく | 自前の ZIP 読み: 手間と穴が増える。roxmltree: 最初の案(DOM を作るので、確保量を読みながら抑えられない)。実装で quick-xml のストリームに変えた |
| 3D の描画 | `needs_gl = false` の画面が、下地(サムネイルか元の案 2)を必ず描き、GL が使えるときだけ 3D を重ねる | cube の形(`needs_gl = true`): CPU の経路で巡回から外れ、GL の失敗で画面が空になる |
| カメラ | `miharashi-video` に生の配信用の `LiveDecoder` を足す(形式を flv に固定、ホワイトリスト、寸法の上限、中断のコールバック、最後まで来たら終わる)。専用スレッドで読み、5 fps に間引いた RGBA を渡す。既定 `camera = "off"` | VA-API の `Decoder`: dmabuf は Canvas に載らない。既存の `CpuDecoder` をそのまま使う: 先頭に戻る・止められない・寸法の上限が無い |
| 秘密 | 解析のときに捨てる。認証情報は worker の中だけ。エラー文は種類だけ | ログで伏せる: 漏れる経路が増える |

## 構成

```mermaid
flowchart LR
    subgraph worker["printer スレッド"]
        HS[handshake: GET /info → POST ctrl → AES 復号] --> MQ[Mqtt: rustls の上の MQTT 3.1.1]
        MQ --> PA[parse_report → PrinterState に合成・エラーの発生番号]
    end
    PA --> SH[(Shared: 世代つきの Arc&lt;PrinterSnapshot&gt;)]
    CAMWANT[(CameraWant: 最新の希望 1 つ)] --> worker
    subgraph model["printer-model スレッド"]
        ML[model_dir の .gcode.3mf を読む] --> MS[(ModelShared: 頂点 + サムネイル)]
    end
    subgraph cam["printer-camera スレッド(必要なときだけ)"]
        CV[LiveDecoder で :18088/flv] --> CF[(CameraFrame: 最新 1 枚)]
    end
    SH --> PP[PrinterProvider] --> W[World.printer]
    W --> MGR[ScreenManager のプリンタ用アラート枠]
    W --> PS[PrinterScreen]
    MS --> PS
    CF --> PS
    PS -- 中央がカメラで見えている --> CAMWANT
    PS -- ファイル名の変化 --> ML
```

### モジュール

| ファイル | 中身 |
|---|---|
| `app/printer/mod.rs` | `start(cfg) -> Option<Started>`、`PrinterProvider`、`PrinterSnapshot`、`Shared`、`LinkError` |
| `app/printer/worker.rs` | 取得の本体(つなぐ・待つ・やり直す。`catch_unwind` で包む)、`Wiring`(本番と試験の差し替え口)、panic の hook |
| `app/printer/check.rs` | サブコマンド `printer-check`(同じ worker の部品を 1 回だけ回す) |
| `app/printer/view.rs` | `PrinterSnapshot` から描画用の `PrinterView` を作る(時刻・「n 分前」・エラーのカードの内容)。秘密は元の状態に無いので、ここにも入らない |
| `app/printer/sample.rs` | `png` の見本(偽のデータを本番と同じ `view_of` に通して描く) |
| `app/printer/handshake.rs` | 探索の文書の検証(要る 4 つの鍵だけを持つ struct で受ける)、署名、AES-128-CBC の復号、宛先の照合、`BrokerCredentials`(`Debug` は伏せる) |
| `app/printer/mqtt.rs` | MQTT 3.1.1 の符号化と、受けたバイトを溜めて 1 パケットずつ取り出す `Framer`。トピックは `Outgoing` から作る関数だけが組み立て、生の publish はこのモジュールの外から呼べない。rustls の接続(証明書は検証しない verifier はこのモジュールの中で非公開) |
| `app/printer/report.rs` | レポートの解析(範囲の検査つき)と `PrinterState` への合成。エラーの開閉と発生番号 |
| `app/printer/model3mf.rs` | .gcode.3mf の読み込み(上限つき)と、読み込みのスレッド。照合用の名前 `ModelName` |
| `app/printer/camera.rs` | カメラの希望の受け渡し、カメラのスレッドの起動・停止、最新のフレーム。`video` feature の無いビルドでは「使えない」を返すだけ |
| `app/app/screens/printer.rs` | `PrinterScreen`、中央の候補(`CenterMode`) |
| `app/app/screens/printer_model.rs` | `PrinterModelScene`(GlScene) |
| `app/app/printer_alerts.rs` | manager のプリンタ用の枠(発生ごとの状態・抑え) |
| `render/printer.rs` | `PrinterView`(描画に要る値だけ)、`printer_screen(c, t, &view)`、`printer_alert_card` |
| `render/canvas.rs` | `stroke_arc`(弧)と `fill_round_rect`(角丸の塗り)を足す。daidai のクリップ用の角丸は今のまま残す |
| `render/alert.rs` | `AlertView::Printer(PrinterAlertView)` を足し、`overlay` で振り分ける |
| `crates/miharashi-video/src/live.rs` | `LiveDecoder`(下の「カメラ」)と、ffmpeg のログを止める関数 `silence_logs` |
| `app/token_file.rs` → `app/safe_file.rs` | `open_regular_nofollow` / `read_bounded` を、用途を問わない名前とエラーの型にして移す。`read_bounded` は上限を引数にする(token 側は今の 8192 を渡す)。token 側の `check_owner_and_mode` とエラーの文言(`TokenFileError::message`)は変えない |

### 取得の流れ(worker)

1. 名前解決: 設定の `host` を 1 周期に 1 回だけ IPv4 に解決し、その周期の `:18910`・`:9883`・`:18088` はすべてその IP につなぐ
2. `handshake`: プリンタ専用の ureq の Agent(プロキシなし、リダイレクト 0、`timeout_global` 10 秒、本文は `with_config().limit(65536)` で 64 KiB まで。ほかの取得と共有しない)で `GET http://<IP>:18910/info` → 検証
   - `ctrlType = "lan"`、`token` は 32 文字の ASCII 英数字、`modelId` は数字 1〜10 桁(文字列でも数値でも)
   - `ctrlInfoUrl` はパースして、scheme が `http`、host が同じ IP、port が 18910、userinfo なしのときだけ使う
   - 署名付き `POST` → `code = 200` → 復号 → `broker` をパースし、host が同じ IP、port が 9883 のときだけ受ける。`deviceId` は 16 進 32 文字、`username`・`password` は 1〜256 文字で制御文字なし。違えば `Unsupported`
3. TCP の接続(5 秒)→ TLS(rustls、`builder_with_provider(ring)`、`install_default` は呼ばない、ハンドシェイク 10 秒)→ CONNECT(client id は `miharashi-` + 12 桁の乱数、keepalive 60 秒)→ CONNACK を 15 秒待つ → SUBSCRIBE `…/printer/public/<modelId>/<deviceId>/#`(パケット ID 1、QoS 0)→ SUBACK のパケット ID が 1、戻り値が 1 つで `0x00` のときだけ**購読できた**とする。**状態が取れた**(`Online`)のは、その後に有効な `info` を受けたとき
4. つながっている間: `poll_secs` ごとに `info`・`tempature`・`multiColorBox`(`getInfo`)を問い合わせ、30 秒ごとに PINGREQ。つながった直後だけ `peripherie` も問い合わせる。ソケットの読み取りのタイムアウトは 1 秒、書き込みは 5 秒
5. 受けたバイトは `Framer` に溜め(256 KiB + 5 バイトで打ち止め)、そろったパケットを取り出す。QoS 0 の PUBLISH だけを使い、QoS 1・2 と CONNACK の前の PUBLISH は捨てる。トピックが購読の下でないものは捨てる
6. 切断の条件: 読み書きの失敗、CONNACK・SUBACK の拒否・無応答、パケットの不正、**有効な `info` が `max(poll_secs × 6, 30, stale_secs + 30)` 秒届かない**(STALE の表示が先に出て、30 秒以上見えてから OFFLINE になる。既定は 90 秒)(ack と PINGRESP だけでは生きているとみなさない)。切断したら認証情報と CONNECT のバッファを捨て、待ってからハンドシェイクからやり直す。待ちは 5 秒から倍にして最大 60 秒。5 秒に戻すのは**有効な `info` を受けたとき**だけ(購読できただけでは戻さない)
7. worker は状態が変わるたびに世代を 1 つ進めた `Arc<PrinterSnapshot>` を `Shared` に置き、Provider は `try_lock` して世代が変わったときだけ `World.printer` の `Arc` を差し替える(中身を複製しない)。ロックを持つのは `Arc` を差し替える一瞬だけ。`Poisoned` は `into_inner` で取り出して使い続ける
8. worker の本体は `catch_unwind` で包み、panic したら `Offline { reason: Internal }` にして、ふつうの切断と同じ待ち(5〜60 秒)を通してやり直す。エラーの発生番号のカウンタと待ちの状態は `catch_unwind` の外(`AtomicU64` など)に置き、やり直しで 1 に戻さない
9. panic のメッセージ: 名前が `printer` で始まるスレッドの panic は、場所(ファイルと行)だけを出してメッセージを捨てる hook を入れる(元の hook を包み、ほかのスレッドは今のまま)。printer のモジュールでは値を含む `unwrap` / `expect` を使わない(モジュールで `#![deny(clippy::unwrap_used, clippy::expect_used)]`、テストを除く)

送ってよいものは型で絞る: `enum Outgoing { Query(QueryKind), CameraStart, CameraStop }`。`QueryKind` は `info` / `tempature` / `multiColorBox` / `peripherie` だけ。任意の JSON や任意のトピックを送る関数は作らない。テストは、ローカルの TCP サーバー(TLS の代わりに平文の `Stream` を差し込む `Connector`)で、本番と同じ worker と `Framer` を通す。

### 状態の型

```rust
pub struct PrinterSnapshot {
    pub generation: u64,
    pub link: Link,                    // Connecting / Online / Offline { since, reason: LinkError }
    pub disconnects: u64,              // 切断を公開した回数(manager が、切断をまたいだことを知る)
    pub subscribed: bool,              // この接続で購読できた(「状態を待っています」の表示)
    pub reached_subscribe: bool,       // 直近の試行が購読まで届いた(printer-check が出す)
    pub last_info_at: Option<Instant>, // STALE の判定に使う
    pub first_info_at: Option<Instant>,// 最初の有効な info(printer-check の成否と経過時間)
    pub remain_at: Option<Instant>,    // 残り時間を最後に更新した時刻(終了予定は「この時刻 + 残り」。描く時刻では動かさない)
    pub state: PrinterState,
    pub unconfirmed: BTreeSet<u64>,    // つなぎ直したあと、まだ確かめられていないエラーの発生番号
    pub temps: TempHistory,            // worker が 10 秒ごとに残す 180 点(30 分)。つながらない間は残さない
    pub camera_present: bool,          // peripherie.camera == 1
    pub report_counts: BTreeMap<ReportType, u32>, // 届いたレポートの種類ごとの数(printer-check が出す)
}
pub struct PrinterState {
    pub model_name: Option<String>, pub firmware: Option<String>,
    pub printer_state: Option<String>, // free / busy(原文)
    pub job: Option<Job>, pub last_job: Option<Job>,
    pub nozzle: Temp, pub bed: Temp,   // 現在 / 目標
    pub ace: Vec<AceBox>,              // 箱は 4 つまで、id 順
    pub errors: Vec<PrinterError>,     // 開いているエラー(元ごとに 1 つ)
    pub failed_job: Option<JobIdent>,  // 開いている JobFailed の元のジョブ(次のジョブの開始を確かめる)
}
pub struct Job {
    filename: Option<String>,          // 伏せたあと(表示用)
    model_name: Option<ModelName>,     // 3D の照合専用(伏せる前に検証した最後の要素。Debug は伏せる。表示・ログ・stats に出さない)
    state: Option<String>, state_kind: Option<JobState>, // 原文(掃除したもの)と、判定に使う種類
    task_id: Option<i64>, print_status: Option<u8>, progress: Option<u8>,
    curr_layer: Option<u32>, total_layers: Option<u32>, print_time_min: Option<u32>, remain_time_min: Option<u32>,
    paused: bool, resuming: bool,      // resuming = info.project.pause が 3(再開の途中。paused も立てる)
    end: Option<JobEnd>,               // None なら終わっていない
}
pub struct PrinterError { source: ErrorSource, code: i64, msg: String, occurrence: u64, opened_at: SystemTime,
                          at_open: ErrorContext } // at_open = 開いた時点のファイル名・進捗・層・温度(あとで変わっても、カードは発生時の値)
```

- `LinkError` は種類だけ(`Unreachable` / `LanModeOff` / `Unsupported` / `Rejected` / `BadResponse` / `Tls` / `Mqtt` / `Timeout` / `Internal`)。宛先や受けた値を入れない(serde や ureq のエラー文も入れない)
- 値の範囲(外れたら、その鍵だけ捨てる): 箱は 4 つ・スロットの `index` は 0〜7、`progress` 0〜100、層は 0〜10⁶、時間は 0〜10⁵ 分、温度 −50〜500、色は各 0〜255。時刻の計算は `checked_*`
- 文字列の掃除は `report.rs`(worker の中)で 1 回だけ行い、`PrinterState` には掃除したあとの値だけを入れる。順番は (1) 制御文字・双方向の制御文字・ゼロ幅の文字を除く → (2) 伏せる → (3) 長さで切る(ファイル名 255、`msg` 200、材質 16、ほか 64)
  - 伏せる(`***` に置き換える): worker が知っている実際の値(token・username・password・deviceId・その周期の IP)との一致と、形での一致(IPv4・IPv6・MAC・`://` を含む語・英数字が 16 文字以上続く部分)
  - 機種名・FW・材質は、`[A-Za-z0-9 ._+-]` だけでできているときだけ値として使い、そうでなければ「不明」
  - FW は、欄全体が数字のかたまり 2〜3 個の版の形(`2.4`・`2.4.6`)のときだけ IPv4 の形の検査を外す。対象機種の実機で確認済みの版 `2.4.6.7`(POC-009 付録 A)も、欄全体が完全に一致したときだけ外す(`printer-check` の FW に出る)。ほかの 4 個以上(`2.4.6.8` など)は IPv4 と区別できないことがあるので検査を通し、当たれば「不明」。知っている秘密との照合は、どの版でも通す
- 探索の文書、`info.urls`、`info.ip` は `PrinterState` に入れない
- ジョブの終わりの判定(POC-009 §3.2): `state` が `finished` / `stopped` / `stoped` / `failed` / `canceled` / `cancelled`、または `print_status` が 2 / 3。`project = null` はジョブなし。`print_status` が 0 や不明なら前の値のまま
- 実機で確かめたこと(POC-009 付録 B)
  - 待機中は `info.state = "free"`、`info.project = null`(Kobra 3 で確かめた。待機中の `project` が `null` になるかという未決は、これで決まった)。印刷中は `busy`。印刷の終わりには `print`(`start`)の `state = "finished"` が届く
  - `info.project.pause` は 0 / 1 のほかに **3**(再開の途中)をとる。3 は `Job::resuming` にして、一時停止に準じて出す(札だけ `RESUMING`)。2 は読まない
  - ACE のスロットの `status`: 5 = 装填済み、**4 = 切れた**、**7 = 空**(抜いた直後は材質が空・色が 0,0,0)、2・1 = 給紙の途中(推測)。4 と 7 は画面で「切れ」「空」と出し、ほかは通常として材質・色を出す
  - `status`(`workReport`)という種類のレポートが、問い合わせなしで届く(`state` の `free` / `busy`)。**読み捨てる**(`ReportType::Other` として件数だけ数え、状態には反映しない)。印刷中は `print` の `start`(`printing`、`code` 200)がおよそ 1 分ごとに届く
- 3 つを分けて持つ: **つながり**(`Link`)、**値の鮮度**(最後の `info` からの時間)、**確かめられているエラー**(`Online` で STALE でない間に開いているもの)
- **印刷中** = `Online` で STALE でなく、`job` があって終わっていない
- 新しくつながり直したら、worker は開いているエラーを全部「未確認」にし、つながり直したあとのレポートで発生元ごとに確かめ直す。同じ元・同じコードで届けば、確かめられたエラーとして同じ発生番号のまま戻る。閉じる根拠は発生元ごとに決める
  - `info`・`tempature`・`multiColorBox`・`print` 由来: その種類で `code` を読めたレポートが 0 / 200 なら閉じる
  - ジョブの失敗: `project` を読めた `info`(`null`、または読める項目のあるオブジェクト)で閉じる
  - ACE の給紙: 箱を 1 つ以上読めた `getInfo` の返事だけで閉じる(部分更新では閉じない)。この接続で `feed_status.code` が届いていない箱の古い値では確かめない

### 状態ごとの表示と巡回

| 状態 | 左 | 中央 | 右 | ヘッダ | `is_empty()` | 全画面のアラート | 3D・カメラ |
|---|---|---|---|---|---|---|---|
| 未取得(起動直後、まだ一度もつながっていない・初回の失敗を含む) | 接続中… | 「プリンタに接続しています」(失敗していれば「接続できません(種類)」) | 空 | — | true | なし | なし |
| つながったが最初の `info` を待っている | 接続中… | 「状態を待っています」 | 空 | — | true | なし | なし |
| 印刷中(一時停止・再開の途中を含む) | 進捗リング・残り・終了予定 | 候補の表示(R8) | ACE | PRINTING / PAUSED / RESUMING | false | あり | あり |
| 待機中 | IDLE と前回の結果 | 前回のジョブ | ACE | IDLE | true | あり | なし |
| 確かめられたエラーがある(印刷中・待機中のどちらでも) | (そのまま) | 温度タイルの高さから下にエラーのカード(上のジョブ名のカードは見える) | (そのまま) | ERROR(畳むとヘッダ全体が赤い帯) | false | あり | カードを開いている間は 3D を止める |
| STALE(`Online` のまま最後の `info` から `stale_secs`) | 最後の値を薄く | 最後の値を薄く(3D はサムネイルで止める) | 薄く | `STALE n 秒前`(1 分未満は秒、以上は `n 分前`) | true | 新しくは出さない(見えているものは残す) | カメラは止める |
| 切断(一度取れたあと。STALE になっても同じ) | 最後の値を薄く | 「プリンタに接続できません(種類)」と最後に取れた時刻 | 薄く | OFFLINE | true | 消す(エラーは「未確認」としてカードを灰色で出す) | 止める |

- 巡回: 起動時の最初の手順の選択でも `skip_if_empty && is_empty()` を見る(`manager.rs:294` の直し)。全部が飛ばす手順なら、巡回の状態を「まだ選んでいない」で作って今の画面のまま待ち、`tick_rotation` で後から巡回に入る(今は `return self` で巡回そのものを作らないので、そこを変える)。起動直後は World がまだ空なので、`aircraft`・`daidai` など取得に頼る画面も先頭なら飛ばされる。試験で押さえる
- 1 周期の順番(`ScreenManager::tick`。実装で、全画面の `observe` を足した): (1) early Provider の更新(`World.printer`。プリンタの Provider だけがここ。今は画面の `tick` のあとなので、printer の取り込みを周期の最初に移した)→ 各画面に GL の可否を渡し(`set_gl_ok`)、**全画面の `observe`**(`is_empty` と中央の候補を、この周期の `World` と `now` で決める。巡回の判定が 1 周期前の値を見ないように、巡回より前に行う)→ (2) 地震・災害の枠の更新と、プリンタのアラートの枠の更新・`visible_alert` → (3) `set_presentation`(見えるアラートが替わったらこの周期で知らせる)→ (4) 実測値と時計・巡回 → (5) 画面の `tick` → 残りの Provider(写真フィード・T3 Agent・だいだい。今の位置のまま動かさない)。`Screen::observe` は既定で何もしないので、ほかの画面の動きは変わらない

### エラーとアラート

- エラーの元(`ErrorSource`): レポートの種類(`info` / `tempature` / `multiColorBox` / `print`)、ACE の `feed_status.code`、ジョブの `failed`
- 開く: その元のレポートの `code` が整数で 0 / 200 以外。閉じる: 同じ元から 0 / 200 が届く(資料 Q4)。ジョブの `failed` は次のジョブが始まるか `project = null` で閉じる。真偽値や整数でない `code` は無いものとして扱う。同じ元でコードが変わったら、閉じて新しい発生として開く(発生番号が進む)
- **実機のフィラメント切れ(POC-009 付録 B)**: 切れは ACE の `feed_status` ではなく、`print` の `code` **10107**(`Filament is runout`、`action = pause`)で届く(`feed_status.code` は 200 のまま)。ふつうの規則で開き(元は `print`)、見出しだけ専用にする(下の「アラートの絵」)。再開の `print` `resume`(`code` 200)が同じ元の 200 として届いて閉じる
  - 10107 の 1 秒後に、`print` の `code` **10401**(`msg` が `用户发起` = 「ユーザーが行った」)が続く。**一時停止の理由**で、手で一時停止したときも届くはずなので、**エラーとして扱わない**: 開かず、開いている 10107 を閉じず(閉じると 10401 を開き直してしまう)、「`print` の `code` を読めた」ことにもしない(つなぎ直しの確かめ直しや解消の根拠に使わない)。10401 を除くのは `print` の元だけで、`info` の 10401 は普通のコードとして扱う
  - スロットの `status` 4(切れた)・7(空)は、エラーではなく右カラムのスロットの表示で出す(「切れ」「空」)
  - `info.project.pause` の 3(再開の途中)は、エラーではない。札だけ `RESUMING`
- 発生番号は worker が 1 から振る(プロセスの中で単調増加、`catch_unwind` でも戻さない)。周期の間に開いて閉じたもの(Provider に一度も写らなかったもの)は出さない(画面に写る前に解消したものは知らせなくてよい、とする)
- manager は、確かめられていて開いている発生ごとに状態を持つ: `printer_occ: BTreeMap<occurrence, OccState>`。`OccState` は `Pending`(まだ出していない)/ `Showing { since }` / `Dismissed`(キー・パネル・期限で閉じた)/ `Suppressed`(抑えたので出さない)。**その発生が開いている間は覚えておき**、閉じたら(`World.printer` から消えたら)捨てる。だから、キーで閉じたエラーが続いていても、何分たっても同じ発生は出ない
- 新しい発生を見つけたら、次のどれかに当たれば `Suppressed`、そうでなければ `Pending` にする(抑えられた発生は、抑える期間が明けても出さない)
  - 同じ(元・コード)の発生が、**前の発生の終わり**(自然な解消でも、キーなどで閉じたのでも)から 5 分以内に始まった。終わりの記録は(元・コード)ごとに 1 つ、最大 32 件、5 分で捨てる
  - 同じ元の全画面のアラートを、5 分以内に出した(コードが変わり続ける場合の歯止め)
  - プリンタ全体で、この 1 時間に全画面のアラートを 6 回出した
  - 抑えた発生も `printer` 画面の中のカードには出る
- 枠に入れるのは `Pending` のうち最新のもの。表示中の発生が閉じたら枠を消し、残りの `Pending` の最新を入れる(先に開いた別のエラーが解消したあとでも、まだ出していないものは出る)
- 消灯中はプリンタのアラートを全画面に出さない。点灯後、地震・災害の枠が空いていれば、確かめられている `Pending` の発生を枠に入れて `Showing` にする。枠に入れてから一度も描かずに消灯した発生は `Pending` に戻し、表示回数の記録も取り消す。一度描いた枠は消灯中も保持し、`Showing` になった時点から `alerts.show_minutes` の期限を数える。点灯時に同じ発生が続いていて期限内なら、その枠を再び表示する。消灯中に解消した発生は捨てる。
- 切断したら(表の「切断」)、全画面のアラートは消す。一度全画面に描いた発生(`Showing`)は `Dismissed` にして同じ発生番号のまま持ち、つながり直して確かめられても全画面には戻さない(出し直さず、期限も延ばさない。画面の中のカードだけが続く。回数も数え直さない)。一度も描いていない発生(地震・災害に隠れていた、描く前に消灯した)は `Pending` に戻し、回数の記録も戻して、確かめられたあとに出せるようにする
- **いま見えるアラート**を `fn visible_alert(&self) -> Option<&AlertView>` の 1 つにまとめる: 地震・災害の枠があればそれ、無ければ点灯中のプリンタの枠。描画(CPU の `layers()` と GPU の `top`)、覆われの判定(`:534`、`:782`)、巡回の停止、キー(最初のキーで閉じるのは見えているもの)、操作パネルのキーの表示、焼き付き対策の打ち切りは、すべてこれを見る。見えるアラートが替わったら GPU の重ね絵を作り直す
  - `wants_screen()` は地震・災害の枠だけを見る(今のまま)
  - 地震・災害が来てもプリンタの枠は消さない。地震・災害が閉じたとき、期限内でエラーが続いていればプリンタの枠が見えるようになる
  - 通常のキーは見えている枠だけを閉じ、操作パネルからの画面の選択は表示中の両方の枠(地震・災害とプリンタ)を閉じる
- アラートの絵(`AlertView::Printer`): 暗幕 + 赤枠のカード。見出し(元ごとの日本語: 「プリンタのエラー」「ACE のエラー」「印刷に失敗しました」。`print` の `code` 10107 は専用の「フィラメント切れ」で、案内文「フィラメントが切れました。交換して再開してください」を付ける)、コード、プリンタの原文(`report.rs` で掃除して伏せたもの。描くときはさらに 120 文字で切る)、発生時刻、そのときのファイル名・進捗・レイヤー、ノズル・ベッドの温度
- `printer` 画面の中: 確かめられたエラーが開いている間は同じカードを中央に重ね続ける(`printer_alert_card` を共有)。カードの位置は、温度タイルの高さから下(ジョブ名のカードの下から、カラムの下端まで。カードの後ろの四角は背景で塗って、下のタイルの縁が丸い角から覗かないようにする)。`5` キーで畳むと、**ヘッダ全体が暗い赤の帯になって**、見出し・コード・原文の 1 行と時計を出す(別の帯を足さない。畳めるのは確かめられたエラーだけで、切断中の「未確認」は灰色のカードのまま)。新しい発生番号で開き直す。カードを開いている間は中央の 3D を止め(`Composite::Gl` を返さず下地だけ)、カードが 3D に隠れないようにする。映像はカードの下の下地に描くので、CPU と GPU のどちらでもカードが上になる

### 画面(`PrinterScreen`)

- 2560×1080 の配分: 左 24%(進捗リング)/ 中央 46% / 右 30%(ACE)。上 72px はヘッダ。高さは `photo_layout::scale(h)` で合わせ、幅は `c.width()` から割る。1920×1080 では中央の文字を縮め、ファイル名は末尾を「…」で切る。枠の計算は純粋な関数にして、両方の解像度で重ならないことを単体テストで確かめる
- 中央の候補(`CenterMode`)は `fn candidates(&self) -> Vec<CenterMode>` の 1 か所で作り、描画・`5` キー・ラベル・`page()` が共有する。`observe` が毎周期作り直す。候補は前から `Camera`(`camera = "auto"`、`video` 付きのビルド、`camera_present`、印刷中、30 秒の失敗の待ちでない)、`Model`(3D かサムネイルが読めている、印刷中。**3D だけでサムネイルの無いモデルは、GL が使えないときは候補に入れない**)、`Plain`(いつも)
  - GL の可否は `Screen::set_gl_ok`(manager が周期の最初と、可否が変わったときに渡す)で知る。最初は偽に倒してある(CPU で起動したとき、`Model` の候補が一瞬も立たない)。可否が変わったら、次の `observe` を待たずに候補を作り直す(キー入力は `tick` より先に届くので、`page()`・ラベル・`5` キーに古い候補を残さない)
  - 選んでいるものが候補から消えたら、次の候補に移る。手で選んでいなければ、前の候補が戻ってきたときにそちらへ戻る。手で選んだあとは、そのジョブの間は手の選択を守る(候補から消えたときだけ移る。切断・STALE は同じジョブのまま)
  - STALE のときは印刷中ではないが、直前に `Model` を出していてサムネイルがあれば、サムネイルで止めた `Model` を 1 つだけ候補に残す(切替は出ない)。カメラは止める。サムネイルが無ければ `Plain`
  - `Plain`: ジョブ名のカード(高さ 172)→ 温度 2 タイル(高さ 160)→ **今の状態を大きく出す 1 行(高さ 92。予熱中・自動レベリング中・印刷中・一時停止中・待機中など。左のカラムと同じ文言と色で、`view::job_stage` の 1 か所で決める。確かめられたエラーの間は赤)** → 温度グラフ(残りの高さ)。グラフは `chart::timed_chart` で、横軸が **30 分の時間**(右端が今、左端が 30 分前。worker の点の間が 40 秒を超えて空いたら、そこで線を切る)、ノズルとベッドの 2 本。点は worker が 10 秒ごとに残した 180 点
  - `Camera` / `Model`: 上 62% に映像か 3D(枠の隅に「カメラ」「3D」「サムネイル」)、下に今の状態とジョブ名(2 行)と温度を詰めた帯(高さ 116)、**その下に小さな温度グラフ**(`Plain` と同じ `timed_chart`。残りの高さが小さければ描かない)。映像の最初の 1 枚が届くまでは枠に「カメラに接続しています」
  - 右カラム(ACE): 表示するのは **1 箱**(使用中のスロットがある箱、無ければ最初の箱)の 4 スロットで、箱の温度と乾燥中の残り時間を添える。スロットの `status` 4 は「切れ」(赤)、7 は「空」。乾燥中の判定は `drying.status != 0` で、値の意味は資料に無い推測
- `5` キーの優先順: (1) 全画面のアラートが見えていれば、どのキーも閉じる(manager の今の動き) (2) 画面の中のエラーのカードを開いていれば、畳む(ラベル「たたむ」) (3) 候補が 2 つ以上なら次の候補へ(ラベル「切替」) (4) それ以外はラベルなし・何もしない
- 出すものが無いか(`is_empty`)は `observe` が決める。見えていないときも毎周期決め(STALE は時間で変わるので、世代が同じでも)、巡回の判定がこの周期の値を見る
- `tick` は 1 秒ごとに描き直し(数字と時計)。値を作り直すのは 1 秒ごとと、状態・キーですぐ知らせる変化のとき(鮮度・つながり・エラーの開閉・ジョブの替わり・一時停止・中央の候補・モデルの読み込み・映像の新しい 1 枚)で、前に描いたものと違うときだけ再描画を求める。3D は 10 fps、映像は 5 fps の `frame_interval`。見えていない・覆われている・消灯中は 3D と映像を止める
- `stats`(journal の stats 行): `printer_link`(種類だけ)と `printer_center`。`Screen::stats` ではなく **`Screen::stats_tail`**(行の末尾)に出す。`tools/soak_summary.py` は `photo`・`aircraft`・`feed`・`cpu` の並びを前提にするので、位置に入れると並びが崩れるため。管理ページには出さない
- `page()` は、ほかの画面(`OVERVIEW` / `DETAILS`)と同じ大文字(`CAMERA` / `MODEL` / `PLAIN`)で返す。操作パネルにはそのまま出て、journal の stats 行の `page=` には manager が小文字にして出す

### 3D(`model3mf.rs` と `PrinterModelScene`)

- 探す(`candidate_names`): `job.filename` の最後の `/` より後ろだけを使う。空・NUL を含む・先頭が `.`・`..` を含む・255 バイトを超える・`[A-Za-z0-9 ._()+-]` と日本語(ひらがな・カタカナ・CJK 統合漢字・全角の英数と記号の Unicode の範囲)以外の文字を含むなら探さない。`model_dir` の直下(下の階層は見ない)で、次の順に探す
  - **候補名の規則(実装で変えた)**: 報告された名前が `.gcode.3mf` / `.3mf`(大文字小文字を区別しない)なら、**同じ名前を先に**、もう 1 つの 3MF の名前を後に。`.gcode`(や拡張子なし)なら、**`.gcode` そのものは開かず**、`.gcode.3mf` → `.3mf` の順(`.gcode` が並んで置かれていても、テキストの `.gcode` を ZIP として読まない)
  - **照合用の名前 `ModelName`(実装で変えた)**: 表示・ログ用の `filename` は `report.rs` で `***` に伏せるので、長い実機の名前の照合には使えない。そこで、伏せる前の `filename` から、上の規則を通した最後の要素だけを `ModelName` として `Job::model_name` に残す。`Debug` は中身を出さず、`Display`・`Serialize` を持たず、取り出すのは `ModelLink::request` だけ。表示・ログ・stats・パネルには出ない
- 開く: `safe_file::open_regular_nofollow`(リンクをたどらない・FIFO で止まらない・通常のファイルだけ)で開き、同じ FD から読む。`fstat` の大きさで 200 MiB までを先に確かめる
- **メモリの写し(実装で変えた)**: その大きさだけを、同じ FD から**1 回で**メモリに読む(確保は大きさちょうど。途中で大きさが変わっていたら拒否)。EOCD・中央ディレクトリの検査も、zip crate への入力(`Cursor<&[u8]>`)も、そのバイト列だけを使う。ファイルはその後読まないので、同じ inode への書き込みで、検査と読み取りの間がずれない
- ZIP の上限: 項目の数 1 万まで(末尾の EOCD を自分で検証して、中央ディレクトリの実際のレコードを数え、件数と一致させる。ZIP64 は拒否。検証した 1 つのディレクトリだけを zip crate に渡す)。ローカルヘッダと中央ディレクトリの整合(名前・方式・大きさ・重複)も確かめる。読むのは無圧縮と deflate だけ(暗号化された項目は読まない)。展開後の大きさは**実際に読んだバイト**で数える(XML の項目 1 つ 64 MiB、合計 256 MiB、PNG 8 MiB)。zip crate の版は固定し(`=9.9.0`)、`cargo audit` を通すことを PR に書く
- **XML は quick-xml のストリーム(実装で変えた。roxmltree はやめた)**: DOM を作らず、イベントを 1 つずつ読む。DOCTYPE は拒否する。深さ(32)・要素の数(合計 200 万)・属性の数(1 つの要素 64、全体 800 万)・読む属性値の長さ(4096。実体と数値文字参照を解決する前と後の両方)・頂点の数(合計 100 万)・参照の数(2 万)を、読みながら制限する。読むのは `3D/3dmodel.model` の `<build><item>`(`transform` は 12 個の数と、余分の有無だけ)と、`<components>` が指す `3D/Objects/*.model` の `<mesh>`。`.model` は 1 つずつ読み、頂点と三角形だけを残して捨てる。`p:path` は ZIP の中の名前として照合するだけ。components の深さは 4 まで、たどったものを集合で持って循環を拒否する。頂点の番号は頂点の数の範囲内、座標と行列は有限の値だけ
- 三角形の上限は、参照を展開した**あとの数**で 30 万まで(位置と法線で約 22 MB)。三角形ごとに必要な頂点だけを変換する(使わない頂点は触らない)。読んでいる途中でも `<triangle>` の数が上限を超えたら打ち切る。超えたら 3D はあきらめる(サムネイルがあればサムネイル、無ければ元の案 2)
- **1 回の読み込みのメモリの見積もり(実装で変えた)**: 約 **300〜350 MiB**。内訳は、ファイルのメモリの写し 200 MiB(上限いっぱいのとき)+ XML の項目 1 つ 64 MiB + 頂点 約 22 MB + サムネイルのデコード(デコーダの確保は 32 MiB まで)と、中央の枠の大きさに縮めたもの(約 16 MB)。XML は DOM を持たないので、roxmltree の Document の分(ノード 200 万で数百 MB になりうる)は無い。読み込みは 1 本だけなので、同時に 2 つは持たない。実測ではなく見積もり。写しは読み終えたら捨てるので、画面に残るのは頂点とサムネイルだけ
- 読めなかったときの戻り先: ファイルが無い・名前が規則に合わない・開けない・ZIP が壊れている・項目の数の上限超え → 元の案 2。3MF の XML だけ読めない・三角形の上限超え・循環・範囲外の番号・NaN → サムネイルが読めればサムネイル、無ければ元の案 2。サムネイルだけ壊れている → 3D だけ(GL が無ければ元の案 2)。STALE のときは、3D を止めてサムネイルだけを出す(サムネイルが無ければ元の案 2)
- サムネイル: `Metadata/plate_1.png`(無ければ `Metadata/thumbnail.png`)。PNG の IHDR を先に読んで、幅・高さ 2048 以下を確かめてからデコードし、中央の枠の大きさに縮めておく
- 読むのは `printer-model` スレッド 1 本。ファイル名が変わったときに要求を置き、待っている要求は最新の 1 件だけ残す。結果が「ファイルが無い」(通常のファイルが見つからない)なら、同じジョブの間は 30 秒おきに同じ名前で要求し直す(印刷が始まってから `model_dir` に置かれたファイルを拾う。見えていない・消灯中でも続ける)。読めた・壊れていたファイルは読み直さない。1 回の読み込みは `catch_unwind` で包み、panic したらその回を「読めない」にしてスレッドは続ける。結果は `Arc<ModelData { vertices: Vec<f32>(位置 + 面の法線), bbox, thumbnail: Option<Pixmap>, id }>`
- 描画: 画面が `PrinterModelScene` を 1 つ持ち、`gl_scene()` から返す。cube と同じ形のシェーダ(位置と法線、陰影つき)。ゆっくり回す(1 周 60 秒)。`cut_z = min_z + 高さ × clamp(curr_layer / total_layers, 0, 1)`(`total_layers = 0` なら全部を薄く)。`cut_z` より下は使用中のスロットの色、上は半透明の灰色
- GL の資源: `ModelData.id` が変わったら、次の `draw` で古いバッファを消してから新しいものを転送する。ジョブが終わってモデルが無くなると `Composite::Gl` を返さなくなり `draw` は呼ばれないので、古いバッファ(最大で約 22 MB)は次のモデルの転送の前か、画面の `release`(終了時)で消す、という契約にする。GL が失敗したら manager がその画面の GL を止める(`manager.rs:234`)ので、下地(サムネイル)だけが残る。manager は GL の可否を `Screen::set_gl_ok` で画面に知らせ、画面は 3D だけのモデル(サムネイルなし)を候補に残すかの判断に使う(描き分け・巡回・重ね絵は今までどおり manager が決める。[Screen Plugin v2 §6.1](../DESIGN-screen-plugin-v2.md))
- 下地: `render_composite` は、いつも下地(サムネイルがあればそれ、無ければ Plain と同じ中身)を描いた Canvas を `base` にして、GL が使えるときだけ `Composite::Gl` で 3D を中央の枠に重ねる。CPU の経路では下地だけ

### カメラ(`camera.rs` と `LiveDecoder`)

- 既定 `camera = "off"`: コマンドもスレッドも作らない
- `camera = "auto"` で、候補 `Camera` を選んでいて、`visible && display_on && !covered` のとき、画面は毎周期 `CameraWant { on: true, at: Instant }` を置く(最新の希望 1 つだけを持つ共有値。描画のスレッドは待たない)。条件が崩れたら `on: false`。`at` から 3 秒更新が無ければ `off` とみなす(画面が描かれなくなった場合)
- 映像の読み取りと MQTT のコマンドは別々の状態で持つ(worker が両方を持つ)
  - **映像**: `Idle` → `Running { session }` → `Stopping { session }` → `Idle`。希望が `off` になったら、すぐに止める印を立て(中断のコールバックで読み取りが戻る)、最新のフレームを捨てる。生きている映像のスレッドは最大 1 本で、前のスレッドが終わった(`is_finished`)のを見てから次を起こす。`join` はしない。セッションの番号で、古いスレッドが渡したフレームは捨てる
  - **コマンド**: 最後に送ったもの(`Nothing` / `Start` / `Stop` / `Unknown`)と時刻を持つ。**`camera_present`(`peripherie.camera == 1`)のときだけ**、そして購読できているときだけ送る(カメラの無いプリンタには、何があってもコマンドを送らない)。希望が `on` のまま 2 秒続き、最後に送ったものが `Start` でなければ `CameraStart` を送り、映像を起こす。希望が `off` になり、最後に送ったものが `Start`(か `Unknown`)なら `CameraStop` を送る。コマンドの間は 10 秒以上あけ、間に希望が変わったら最後のものだけ送る(映像の停止は待たずにすぐ行う)
  - 映像が失敗したら(下)、映像は `Idle`、候補から 30 秒外し、`CameraStop` を送る(上の間隔の決まりに従う)
  - コマンドの書き込みに失敗したら(そのあと接続を切る)、`Start` でも `Stop` でも「わからない」(`Unknown`)にし、書き込みから戻った時刻を次のコマンドまでの 10 秒の起点にする
  - MQTT が切れたら、映像を止める。**`Start` を送ったままで切れたときだけ**、コマンドの状態を「わからない」(`Unknown`)にする(`Nothing` や `Stop` 済みなら、そのまま。カメラの無い・使っていないプリンタに、つなぎ直すたびにコマンドを送らない)。つなぎ直した直後に希望が `on` でなければ、`Unknown` のときだけ `CameraStop` を 1 回送る(プリンタが配信を続けていた場合の後始末)。`on` なら 2 秒のためから始める
- 開始のコマンド: `{"type":"video","action":"startCapture","timestamp":<ms>,"msgid":<uuid>,"data":{}}` を `…/web/printer/<modelId>/<deviceId>/video` へ。停止は `stopCapture`。**この形は公開資料に無く、実機で確かめていない**。応答に URL が入っていても使わない
- `LiveDecoder::open(ip, port, stop, opts)`(実装で変えた。呼び出し側は URL を作らない): 宛先は `(Ipv4Addr, port)` だけを受け、中で `http://<その周期の IP>:<port>/flv`(本番の port は 18088)に組む(`rtspUrl` は使わない)。止める印(`Arc<AtomicBool>`)も渡す
  - 入力の形式を `av_find_input_format("flv")` で固定する。`protocol_whitelist=http,tcp` と `format_whitelist=flv` は `AVFormatContext` の欄に直接入れる
  - http のオプション: `max_redirects=0`(FFmpeg 7.1 にある。リダイレクトを返されたら開けない)、`http_proxy=""`(環境変数のプロキシを使わない)、`rw_timeout` 5 秒、`probesize` 1 MiB・`analyzeduration` 1 秒(実装で決めた。寸法・画素形式は先頭のパケットの設定で分かるので長く探査しない。探査の間は映像が出ない)
  - `avformat_open_input` が返した辞書に、使われなかったオプションが 1 つでも残っていたら失敗にする(綴りの誤りや版の違いで、制限が黙って効かなくなるのを防ぐ)。失敗したら候補に出さない
  - デコーダは `avcodec_find_decoder_by_name("h264")` で名前で選ぶ(ほかのコーデックの映像は読まない)。`max_pixels`(1920×1080)は `avformat_find_stream_info` の各ストリームの辞書と `avcodec_open2` の辞書の両方に渡す。映像以外のストリームは `discard = AVDISCARD_ALL`
  - 中断のコールバック(`AVIOInterruptCB`)は、止める印と期限(フレームが 5 秒来ない、`open` と `find_stream_info` は合わせて 10 秒)の両方を見る。コールバックに渡す共有値は `LiveDecoder` が `Arc` で最後まで持つ。コールバックの中は atomic と時刻の比較だけ(`extern "C"` の中の panic は abort になる)
  - **開けないときのやり直し(実装で変えた)**: 開始のコマンドの直後は、プリンタが配信を始めるまで少しかかる。映像のスレッドは、`open` が開けない・期限・映像が無い・読み取りの失敗で戻ったら、**全体で 10 秒の予算の中で、1 秒おきにやり直す**(止める印が立ったらすぐ戻る)。予算を使い切ってから、失敗として扱う(下の 30 秒の待ち)。形式・寸法の上限・オプションの不一致は、やり直さずに失敗にする
  - 最後まで来たら先頭に戻らず終わる。エラー文は種類だけで URL を含めない
  - 映像のスレッドの 1 回の読み取りは `catch_unwind` で包み、panic したら失敗として扱う
- ffmpeg のログ: `av_log_set_callback` で捨てる(プロセス全体に効くので、だいだいの動画のログも出なくなる。だいだいはエラーを自分の文で出しているので困らない)。ログを戻す手段は作らない(カメラの URL の IP が journal に出るため)
- 映像はデコードを全部行い、RGBA への変換と受け渡しは 5 fps に間引く。中央の枠の大きさ(最大 1280×720)に縮めて渡す
- 失敗(開けない・5 秒フレームが来ない・デコードの失敗・寸法の上限超え)したら、スレッドを終えて候補から外す。30 秒は開き直さない。止めたら最後のフレームも捨てる
- `video` feature の無いビルドでは `camera.rs` は常に「使えない」を返し、候補にも出さず、コマンドも送らない

## インターフェース

### 設定 `[printer]`

```toml
[printer]
enabled = false          # false なら取得のスレッドも画面も作らない
host = "192.0.2.10"      # プリンタのアドレス(例の値)。enabled なら必須
poll_secs = 5            # 問い合わせの間隔(2〜60)
stale_secs = 60          # 最後の info からこの秒数で STALE(poll_secs × 2 以上、3600 以下)
model_dir = ""           # .gcode.3mf を探すフォルダ。空なら 3D を出さない
camera = "off"           # off = 映像を出さない(既定)/ auto = プリンタがカメラありを報告したら映像を出す(試験的)
```

- `deny_unknown_fields`。検証は `enabled` のときだけ(daidai と同じ)。`host` は `[A-Za-z0-9.-]` のホスト名か IPv4 だけ(1〜253 文字)。検証のエラー文に `host` と `model_dir` の値を入れない(`check-config` の出力も公開の Issue に貼られる前提)
- 画面 id `printer` を `START_SCREENS`(巡回の検証も)に足し、`ui.start_screen = "printer"` は `enabled` のときだけ受ける(`config.rs:1818` の daidai と同じ)。`REFRESH_SCREENS` には足さない
- 管理ページの上書き(`admin.toml`)で変えられるのは `enabled`・`poll_secs`・`stale_secs` だけ。`host`・`model_dir`・`camera` は設定ファイル専用(つなぐ先と読む場所・カメラ制御を変えられないように)
- 巡回の例: `{ screen = "printer", secs = 20, skip_if_empty = true }`

### サブコマンド `printer-check`

`miharashi printer-check [--config FILE] [--seconds N]`: 設定の host につなぎ、受けたレポートの要約を出す**短い疎通確認**(長く見張るものではない)。`[printer] enabled = false` のままでも使える(有効のときだけの検査は行う)。終了コードは、成功 0、つながらない・`info` が来ない 1、引数(`--seconds` は 1〜3600)・設定の誤り 2。`--seconds N` は**受信の期限**で最長の待ち(既定 40。`info` の無応答の切断(既定 90 秒)とは別の、受信の期限)で、次のどれかが早く来たら終わる: 最初の有効な `info` のあと `tempature`・`multiColorBox`・`peripherie` の最初の返事がそろった / 最初の有効な `info` から 3 秒たった / 接続の 1 回が失敗した(再試行も待ちもしない)。成功は**期限までに有効な `info` を受けたこと**(購読できただけでは成功にしない)。成否と経過時間は、worker が記録した最初の有効な `info` の受信時刻で決め、期限の判定と出力は同じスナップショットで行う。期限の検出に最大約 50 ms、そのあと受信済みの処理(合成と公開)の終わりを最大 2 秒待つので、終了は `--seconds` の期限から最大 2 秒強あとになる(上限に達したら、待たずにその時点で公開済みのスナップショットで判定する。期限の確定のあとに受けたものは捨て、そのために接続が終わっても切れた理由は公開しない)。出すのは、つながったかどうか・かかった時間・機種・FW・状態・進捗・温度・ACE の材質と色(どれも `report.rs` で掃除した値)・届いたレポートの種類と数・開いているエラーの元とコード(原文は出さない)。期限内に `info` が来なければ `Timeout`、つながらなければ `LinkError` の種類を出して 1 で終わる。秘密・識別子・IP・ファイル名は出さない(ファイル名は長さだけ)。カメラのコマンドは送らない。出力は公開の Issue に貼られる前提で決める

### 操作パネル

- 画面一覧には登録順で `printer` が出る(既存の仕組み)。`page()` は中央の表示(`CAMERA` / `MODEL` / `PLAIN`。大文字)。キーのラベルは「たたむ」「切替」
- プリンタの値で出すのは状態と表示の種類だけ

## データ

- 保存するものは無い(認証情報・状態・温度の履歴はメモリだけ。認証情報はつなぎ直すたびに作り直して捨てる)
- 依存の追加(`miharashi-app`): `aes` 0.8、`cbc` 0.1、`md-5` 0.10(cipher 0.4 / digest 0.10 の世代。sha2 0.11 とは別の世代だが共有するものは無い。`cargo tree -d` で重複を確かめて PR に書く)、`base64` 0.23(ureq と同じ版)、`rustls` 0.23(`default-features = false`、`ring`・`std`・`tls12`。ureq と同じもの)、`zip` `=9.9.0`(`default-features = false`、`deflate-flate2` だけ)、`quick-xml` `=0.42.0`(既定の機能なし。XML のストリームの読み。当初案の roxmltree 0.20 はやめた)、`png` `=0.18.1`(既定の機能なし。サムネイルのデコード。寸法は先にヘッダで確かめる)

## 安全面

- **脅威モデル**: LAN の中のプリンタを信頼する。token は `:18910` の平文の HTTP で流れ、復号の鍵も token から作るので、LAN の盗聴やなりすましは防げない(証明書を検証しても同じ)。守るのは、(1) 秘密を外に出さない、(2) 設定の host 以外につながない、(3) プリンタを操作しない、(4) おかしな入力でキオスクを落とさない・止めない、の 4 つ
- **外への通信**: 宛先は設定の host を解決した IP だけ(`:18910`・`:9883`・`:18088`)。プリンタ専用の ureq の Agent はプロキシなし・リダイレクト 0・本文 64 KiB。探索の文書・認証情報・カメラの応答に別の宛先が書かれていても使わない。ffmpeg は形式を flv に固定し、ホワイトリスト・`max_redirects=0`・`http_proxy=""` で、中に書かれた URL やリダイレクト先・プロキシを開かない。使われなかったオプションが残れば開かない
- **送るもの**: 問い合わせ 4 種とカメラの開始・停止だけ(`Outgoing` の型で絞り、トピックの組み立てと生の publish は `mqtt.rs` の中に閉じる)。トピックに入る `modelId`・`deviceId` は文字を検査する(`/`・`+`・`#` を入れさせない)。カメラのコマンドは `camera = "auto"` のときだけ、2 秒のためと 10 秒の間隔つき
- **TLS**: 証明書を検証しない verifier は `mqtt.rs` の中で非公開にし、プリンタの接続の `ClientConfig` でだけ使う。provider は明示し、`install_default` は呼ばない(ほかの通信に影響しない)。TLS のハンドシェイクの署名の検証は、相手が鍵を持っていることの確認にしかならない
- **秘密**: token・認証情報・deviceId は worker の中だけ。`BrokerCredentials` と探索の文書の型の `Debug` は伏せる。エラー文は `LinkError` の種類だけ。ログは「printer: つながった / 切れた(種類)」だけ。トピックは deviceId を含むのでログに出さない。ffmpeg のログは捨て、printer のスレッドの panic のメッセージも捨てる。依存のライブラリ(ureq など)のログも出力の経路として扱う(miharashi は `log` の受け手を入れていないので今は出ない。入れるときは printer のモジュールを止める)。プリンタから来た文字列は `report.rs` で 1 回だけ掃除して伏せ、そのあとの値だけを共有する
- **外からの入力**: プリンタの JSON は鍵ごとに型と範囲を確かめ、文字列は掃除して長さを切る。パケットは 256 KiB まで。worker・`printer-model`・`printer-camera` はどれも `catch_unwind`。.gcode.3mf は「3D」の節の上限(ファイル名・開き方・ZIP・XML・三角形・PNG)で守る
- **PNG の見本・テスト**: 偽の秘密は実機に似せない形(`TESTTOKEN…` など)にする。PoC で受けたログから fixture を作らない。見本にカメラの実際の映像を使わない

## テスト計画

| AC | どう確かめるか |
|---|---|
| AC1 | `report.rs` の単体テスト。PoC-009 付録 A の見本(JSON をテスト内に書く)から `Job`・温度・ACE を取り出す。鍵の欠け・型違い・範囲外・`project = null`・`print_status = 0` |
| AC2 | ACE の部分更新の単体テスト(`autoUpdateInfo`・`autoUpdateDryStatus`・`feedFilament` の形) |
| AC3 | `handshake.rs`: 固定の token / ts / nonce の署名、テスト内で暗号化した文の復号、パディング不正・base64 不正、宛先の照合(別の host・port・userinfo)。`mqtt.rs`: 残りの長さの境目(127 / 128 / 16383 / 16384 / 上限超え)、各パケットのバイト列、`Framer` に 1 バイトずつ入れても同じパケットが出る、ack(`{"msgid":""}`)と種類の空のものを捨てる、トピックの文字の検査 |
| AC4 | ローカルの TCP サーバー(平文の `Connector`)に本番の worker をつなぐ: 接続の拒否・途中の切断・CONNACK の拒否・SUBACK の拒否(0x80、パケット ID 違い、戻り値が QoS 1)・無応答・SUBACK は正しいが ack と PINGRESP だけで `info` が来ない。どれも `Offline` になり、次の試行でハンドシェイクが呼ばれる。待ち時間は倍になり(`info` が来ない接続を繰り返しても戻らない)、上限 60 秒。panic を起こすレポートでも、待ちを通してやり直し、発生番号は戻らない |
| AC5 | Provider と画面の単体テスト(時刻を進めて STALE)。PNG `printer-stale`。実機: 電源を切って戻す(取得の土台ができた段で先に確かめる) |
| AC6 | `png` サブコマンドに見本を足し、2560×1080 と 1920×1080 で出す。枠の計算の関数のテスト(カラムが重ならない、長い文字列が `measure` で枠に収まる) |
| AC7 | `app.rs` の登録のテスト(daidai と同じ形、worker が起動しないことも)、`config.rs` の `start_screen` のテスト、状態の表の各行の `is_empty` のテスト、起動時の巡回のテスト(先頭が `printer` で未接続なら飛ばし、印刷中になれば出る。全手順が空の状態から後で巡回に入る。先頭が `daidai` のときも同じ) |
| AC8 | manager の単体テスト(PRD の AC8 の各場面)。描画は CPU の `layers()` と GPU の `top` の両方で見えるアラートが同じこと。1 周期の順番(アラートが出た周期に、画面へ `covered = true` が届く) |
| AC9 | テストの中で小さな .gcode.3mf を zip で作って読む(正常・サムネイルだけ・各上限・循環・範囲外の番号・NaN・名前・リンク・FIFO)。「3D」の節の戻り先の表のとおりになること。実機: GL で 3D、モデルの差し替え、GL の失敗のあと(環境変数などで失敗させる)も下地が出る、エラーのカードを開くと 3D が止まりカードが読める |
| AC10 | `camera.rs` と画面の単体テスト(映像の元・コマンドの送り先・時計を差し替え): 2 秒のため、10 秒の間隔、Start 直後に画面を離れる(映像はすぐ止まり、Stop は間隔の決まりで送る)、Stop を待つ間に MQTT が切れる、つながり直しの後始末の Stop、映像の失敗で候補から外れる、前のスレッドが終わるまで次を起こさない、希望が 3 秒更新されない。`LiveDecoder`(`video` 付きのテスト): ローカルの HTTP サーバーが何も返さない・途中で切る場合に期限内に失敗し、止める印ですぐ戻る。リダイレクトを返すと、リダイレクト先のテスト用サーバーに接続が一度も来ない。環境変数 `http_proxy` をプロキシの役のテスト用サーバーに向けても、そこに接続が来ない。知らないオプションを混ぜると開かない。実機のカメラは無いので確かめられないことを PR に書く |
| AC11 | 候補の組み合わせ 4 通り × エラーのカードの開閉で `5` キーの動き・ラベル・`page()`、`assert_key_labels_match_actions` |
| AC12 | 偽の秘密(`TESTTOKEN…` の形。認証の欄に加えて、`msg`・`filename`・機種名・材質にも token・password・deviceId・IP・MAC・URL を混ぜる)を返すテスト用サーバーで worker を動かし、`PrinterState` の時点で消えていること。ログに書く文(ログの関数を差し替えて集める)・panic の hook の出力・`Debug`・`LinkError`・stats・操作パネルの JSON・`PrinterView`・`printer-check` の出力・`check-config` のエラー文にも含まれないこと。リダイレクト・巨大な本文・不正な JSON・別の宛先の探索の文書も |
| AC13 | 実機: 有効・無効で同じ画面・同じ時間・同じ設定の journal の stats 行を比べる。3D の最初の転送を目で見る。最新の main で全画面の回帰確認 |
| AC14 | `config.rs` のテスト(既定値、無効なら検査しない、有効なら host 必須・文字・範囲・`camera` の値、エラー文に値が入らない)。文書は PR の差分で確かめる |
| AC15 | 実機で `printer-check` を走らせて目で確かめる。つながらない host で 1 で終わること。SUBACK だけで `info` が来ないテスト用サーバーで `Timeout` になること(単体テスト) |

`cargo test`、`cargo clippy --all-targets`、`cargo fmt --check` に加えて、`video` 付き(`cargo test -p miharashi-app --features video`、`cargo build --release --features miharashi-app/video`)も通す。

## リスクと対策

| リスク | 対策 |
|---|---|
| カメラのコマンドの形が違う・映像が来ない | 既定 `off`。`auto` でも、来なければ候補から外れて元の表示に戻る。カメラをつないだら確かめる(PR と USAGE に書く) |
| 1 クライアントしか映像を受けられず、公式アプリで見られなくなる | 中央がカメラで見えている間だけ受け、離れたらすぐ止める |
| 大きな .gcode.3mf で読み込み・転送が重い | 別スレッドで 1 回だけ読み、頂点もそこで作る。三角形 30 万まで。最初の転送の止まりを実機で確かめる |
| 3MF の形が Anycubic Slicer Next と違う | `build` と `components` の両方を読む。読めなければサムネイル、それも無ければ元の案 2 |
| 自前の MQTT の穴 | 使う範囲を QoS 0 に絞り、`Framer` を単体テストで固める。上限を超えるものは切断 |
| エラーのレポートの形が実機で違う | 「レポートの `code`」という一般の規則で拾い、原文(伏せたもの)を出す。実機で見たら日本語の見出しを足す |
| エラーが開閉を繰り返して、アラートで巡回が止まり続ける | 同じ元・コードは終わってから 5 分出さない。同じ元は 5 分に 1 回、全体で 1 時間に 6 回まで。超えた分は画面の中のカードだけ。期限とキーで閉じられる |
| ffmpeg のログを捨てると、だいだいの動画の調べ物がしにくい | だいだいは自分のエラー文を出している。ログを戻す手段は作らない(IP が出るため) |
| 起動時の巡回の直しで、既存の動きが変わる | `aircraft` が先頭で機体がいないときだけ変わる(飛ばすのが本来の意図)。テストで固める |

## 実装の順番

PR は 1 本のまま、次の順でコミットを積む。

1. 取得の土台: `printer/handshake.rs`・`mqtt.rs`・`report.rs`、`safe_file.rs` への移し替え(単体テストまで)
2. worker・Provider・`World.printer`・設定 `[printer]`・`printer-check`(1 に依存)。**ここで実機の確認**: `printer-check`、電源を切って戻す、待機中のレポート
3. 描画の部品(`canvas.rs` の弧・角丸の塗り)と `render/printer.rs`(`PrinterView`・各状態・枠の計算)と見本の PNG
4. 画面: `app/screens/printer.rs`(中央の候補の仕組みは `Plain` だけで先に作る)、`kiosk` への登録、起動時の巡回の直し、`start_screen` の検査(2・3 に依存)
5. アラート: `AlertView::Printer`、manager のプリンタ用の枠と `visible_alert`(2・3 に依存)
6. 3D: `model3mf.rs`・`PrinterModelScene`、候補 `Model`(4 に依存)。実機で 3D を確かめる
7. カメラ: `LiveDecoder`・ffmpeg のログ、`camera.rs`、候補 `Camera`(4 に依存)
8. 文書: `config/example.toml`、`docs/USAGE.md`、`docs/DESIGN-screens.md`、実機の確認と回帰確認(全部に依存)
