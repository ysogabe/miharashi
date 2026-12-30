# Miharashi — 使い方

ビルド、実行、常駐、設定の手順です。プロダクトの紹介は [README](../README.md) と [LP](https://ysogabe.github.io/miharashi/) を見てください。

リポジトリ名・実行ファイル名は `miharashi`、systemd ユニット名は `miharashi.service` に統一しています。CPU/GPU の型番、搭載メモリ容量、デバイス番号を特定の利用環境に固定しません。

## 1. ビルド

```sh
# Linux。libseat のために pkg-config と libseat-dev が必要(Debian: apt install pkg-config libseat-dev)
cargo build --release
cargo test
```

## 2. 実行

```sh
./target/release/miharashi png --live --out work/out           # ヘッドレス: 画面を PNG に出力する
./target/release/miharashi agents-demo --size 1920x1080 --seconds 15 --fps 15 --out work/agents-demo # T3画面のオフライン連番
./target/release/miharashi demo-video --screen status --seconds 10 --out work/status.mp4   # 画面の見本を動画に(仮データ)
./target/release/miharashi intro-video --version 30 --out-dir work/intro                  # 紹介動画(10 / 30 / 60 / all)
./target/release/miharashi agents-intro-video --version all --out-dir work/agents-intro   # Agent 専用(15 / 30 / all)
./target/release/miharashi kms-info                            # DRM カード・コネクターの一覧と、設定で選ばれる表示先
./target/release/miharashi run --config config/example.toml    # 実機表示(直接オープンは video・input グループが必要)
./target/release/miharashi bench                               # CPU 描画のベースライン(PoC-005)
./target/release/miharashi bench-scene                         # キューブの GPU 時間(Issue #74 T4。1280x720・1920x1080・2560x1080、`--size WxH` で 1 つだけ)
./target/release/miharashi printer-check --config /etc/miharashi/config.toml   # 3D プリンタへの疎通確認(読み取りだけ。「3D プリンタの印刷状況」を参照)
```

`png` の主なオプション:

| オプション | 内容 |
|---|---|
| `--live --seconds N` | N 秒間、1 秒ごとに実測してグラフを貯めてから描く |
| `--live`(室内環境と天気) | 実際の HA と気象庁から取った室内環境と天気の画面を `room-live.png` に出す(最大 40 秒待つ) |
| `--size WxH` | 出力の大きさ(既定 1920x1080) |
| `--photo FILE --caption TEXT` | 写真サーバーの代わりに 1 枚のファイルを表示する |
| `--config FILE` | 設定ファイル |

T3 Agent 画面の静止 PNG fixture は `png` コマンドから出力できます。写真サーバーへの接続を避けるため、ローカル写真を明示してください。

```sh
./target/release/miharashi png --config config/example.toml \
  --photo docs/poc/assets/poc-001-photo-frame.png --size 1920x1080 --out work/agent-fixtures
```

3D プリンタの画面の見本(`printer*.png` と、全画面のアラートの `alert-printer*.png`)も `png` が出します。偽のデータで描くので、プリンタにはつなぎません。`printer-long-*-1920.png` と `alert-printer-long-1920.png` は、長い日本語のファイル名とエラー文の見本で、`--size` に関係なく 1920x1080 です。

`agents-demo` は実接続せず、`AgentScreen` に仮データと仮時刻を流して連番 PNG を作ります。作成した連番は例えば次のように動画へ変換できます。

```sh
ffmpeg -framerate 15 -i work/agents-demo/frame-%06d.png -pix_fmt yuv420p work/agents-demo.mp4
```

### 見本の動画(`demo-video` / `intro-video` / `agents-intro-video`)

いずれも設定ファイルを探さず、通信もしません。各画面の描画処理(CPU)に仮データを渡し、フレームごとに進める仮想の時刻(壁時計は 2026-10-16 14:35:00 から)で描いて、`ffmpeg`(libx264)に流します。`ffmpeg` が PATH に要ります。同じ環境(OS、フォント、ffmpeg のビルド)で同じ引数なら、毎回同じ動画(バイト列)になります。文字は Noto Sans CJK JP(日本語)と Noto Sans Mono(英数字の等幅)をシステムから読むので、どちらも入れておいてください(再配布はしません)。出力先のディレクトリは無ければ作ります。途中で止めた(Ctrl-C、SIGTERM)ときは、書き出し中の動画を残さず、エラーで終わります。

```sh
# 1 画面の見本。--screen は status / photo / trip(旅の地図カード)/ room / aircraft / agents
./target/release/miharashi demo-video --screen aircraft --seconds 10 --fps 30 --size 2560x1080 --out work/aircraft.mp4 [--overwrite]

# 紹介動画。構成と文言は docs/intro-video/edit.json(--edit <file> で別のファイルも使える)
./target/release/miharashi intro-video --version all --out-dir work/intro [--overwrite]   # miharashi-{10,30,60}s.mp4

# Agent 専用。独立した編集原本で、連携図 → 連続する AgentScreen → 案内を合成
TZ=Asia/Tokyo ./target/release/miharashi agents-intro-video --version all --out-dir work/agents-intro \
  --edit docs/agents-intro-video/edit.json [--overwrite]  # miharashi-agents-{15,30}s.mp4
```

| オプション | 内容 |
|---|---|
| `--screen` | `demo-video` の画面。写真は合成した風景を 3 秒ごとに替え、Agents は新しく検出 → 実行中から応答完了の筋書き |
| `--seconds` `--fps` `--size` | `demo-video` の長さ(秒)、フレームレート(既定 30)、大きさ(既定 2560x1080) |
| `--out` / `--out-dir` | 出力ファイル(`demo-video`)/ 出力先ディレクトリ(`intro-video` / `agents-intro-video`)。出力は一時ファイルに書き、成功したときだけ移す |
| `--version` | `intro-video`: 10 / 30 / 60 / all(既定)、300 / 900 / 1800 フレーム。`agents-intro-video`: 15 / 30 / all(既定)、450 / 900 フレーム。いずれも 1920x1080・30fps・音声なし |
| `--edit` | 紹介動画の編集 JSON。Agent 専用は `docs/agents-intro-video/edit.json`。省略時はビルドに埋め込んだ原本。構成・文言・通知時刻・見出し切替を編集できる |
| `--overwrite` | 既にあるファイルを上書きする |

Agent 専用動画は読み取りの連携図と、公開用の仮データによる一覧・新着通知・同じスレッドの応答完了を描きます。見出しが替わっても実画面の時計・状態をリセットしません。LP 掲載用の軽量化、ポスター、再現条件は [LP 構成書 §8](LP.md#8-agent-専用紹介動画の再生成)を参照してください。

写真は、プログラムで作った架空の風景(家族の写真や実在の写真は使いません)、場所は東京駅のあたりの見本です。映像の数値・予報・機体・作業名はすべて仮データです。

設定を変更したら、表示を起動せずに構文と設定値を確認できます。トークンファイルの権限や接続先の疎通まで確認するコマンドではありません。

```sh
./target/release/miharashi check-config --config config/example.toml
```

### キー操作

テンキー、キーボードの数字列と矢印キー、操作パネルは共通の操作に変換されます。NumLock OFF の対応表は単体テスト済みですが、物理テンキーの 0 と NumLock OFF は実機未確認です。

| キー | 動き |
|---|---|
| 4 / 6(← / →) | 前 / 次の画面(状況 → 写真 → 室内環境と天気 → 航空機 → T3 Agent → だいだい → 3D プリンタ。有効な画面だけ)。端で折り返す |
| 5 | 画面の中の決定。状況画面・T3 Agent は OVERVIEW ↔ DETAILS、写真画面は写真の情報(撮影地・日付)の表示切替、航空機の画面はいちばん近い機体に戻す、3D プリンタの画面はエラーのカードを畳む / 中央の表示(3D・カメラ)を切り替える |
| 8 / 2(↑ / ↓) | 画面の中の前後。写真画面は前 / 次の写真、航空機の画面は注目する機体(近い順) |
| 0(Insert) | 画面の一覧(メニュー)を開く・閉じる。メニュー中は 8/2(4/6)で選び、5 で移る |
| Esc / q | 終了(開発用) |

室内環境と天気では、画面内の操作はありません。T3 Agent では 5(操作パネルの ○)で OVERVIEW ↔ DETAILS を切り替えられます(OVERVIEW は片付け済みスレッドや片付け済み親の下の終了済み子スレッドを隠し、DETAILS はそれらを「対応済み」として再表示します。未完了や異常の子孫が残る片付け済み祖先は OVERVIEW でも表示されます)。T3 Agent に 8 / 2 や個別のカード選択・操作はありません。

アラート(地震・災害)が出ているときは、通常の 6 種類の操作キーはアラートを閉じるだけです。Esc / q は終了します。消灯中の通常キーは点灯だけに使います(手動の「常に消灯」では点灯しません)。

自動巡回(`[rotation] enabled = true`)のときは、キーや操作パネルの操作で巡回が `pause_after_input_secs`(既定 5 分)止まり、
最後の操作から時間がたつと次の手順の画面から巡回に戻ります。API の `POST /api/v1/rotation` に `{"mode":"off"}` を送ると、再開するまで止められます。`{"mode":"on"}` で次の手順から再開します。停止状態は再起動すると戻ります。状態ログは `rotation=on` / `paused` / `off` です。

航空機の画面を 5 分続けて出していると、焼き付き対策に約 1.6 秒の演出(グリッチ → 暗転 → 再表示)が入り、そのたびに画面全体が数 px ずれます(9 か所を順に回る)。間隔と対象の画面は `[ui] refresh_minutes` / `refresh_screens` で変えられます。T3 Agent 画面はこの焼き付き対策演出に未対応です。

## 3. 常駐(systemd)

```sh
sudo systemd/install.sh <実行ユーザー>     # root では動かさない。起動はしない
sudo systemctl start miharashi
sudo systemctl enable miharashi             # ブート時も起動する場合(任意。現在の版での実機確認は未完了)
journalctl -t miharashi -f                  # ログ。PAM セッションに入るので -u ではなく -t で見る
```

`systemd/install.sh` は、バイナリを `/usr/local/bin` に、設定を `/etc/miharashi/config.toml` に置きます(既存の設定は変えません)。5 分以内に 5 回落ちると systemd は再起動をあきらめます。戻すときは `sudo systemctl reset-failed miharashi && sudo systemctl start miharashi`。

運用手順と復旧方法の詳細は [PoC-002 の検証記録](poc/POC-002.md) にあります。

### ストレージの健全性監視(任意)

内蔵の SSD / HDD の SMART とカーネルログを 5 分ごとに読み、異常を `/run/miharashi-storage/storage-health.json` と履歴に残します。キオスク本体とは別の unit で、root で動きます。**画面と操作パネルへの表示はまだありません**(Phase 2 の予定)。

```sh
cargo build --release -p miharashi-storage-health
sudo systemd/install-storage-health.sh                          # smartmontools が必要。有効化はしない
sudo systemctl enable --now miharashi-storage-health.timer
sudo systemctl start miharashi-storage-health.service          # 1 回収集して、終わるまで待つ
cat /run/miharashi-storage/storage-health.json
```

読み方、履歴、アラートが出たときにすること、外し方は [ストレージ健全性監視の使い方](storage-health/USAGE.md) にあります。

## 4. 設定

設定は TOML です。項目と既定値は [`config/example.toml`](../config/example.toml) にあります。未知のキーは typo として起動時に拒否します。

| 節 | 内容 |
|---|---|
| `[runtime]` | seat の取り方、状態ログの間隔、試験用の自動終了 |
| `[display]` | 表示先のカード・コネクター・解像度、描画方式(auto / cpu / gles) |
| `[input]` | 使うキーボード(名前の一部)。空なら 4/6 か矢印キーを持つ全キーボード |
| `[geoframe]` | 写真サーバー(GEOFRAME)の URL、切替間隔、旅と判定する距離 |
| `[metrics]` | 監視する GPU、取得間隔 |
| `[power]` | 電気代の単価など |
| `[home_assistant]` | Home Assistant の URL とトークンのファイル |
| `[screen_power]` | 在宅判定のエンティティ、手動オーバーライドの input_select、消灯までの分 |
| `[alerts]` | 地震・災害アラート、取得間隔、半径、表示時間 |
| `[aircraft]` | ADS-B 受信機(readsb / tar1090)の aircraft.json |
| `[room]` | Home Assistant の室内センサー、履歴、気象庁の予報地域 |
| `[rotation]` | 自動巡回の有効化、画面と表示秒数、操作後の休止時間 |
| `[agents]` | T3 Code の閲覧用 Agent 一覧(既定は無効) |
| `[printer]` | 3D プリンタ(Anycubic Kobra 3 + ACE Pro)の印刷状況の画面(プリンタのアドレス、問い合わせの間隔、3D モデルを置くフォルダ、カメラ。既定は無効) |
| `[cube]` | 3D のキューブ画面(全面 / 中央 1/3 幅、fps の上限。上限はリフレッシュレートの整数分の 1 に切り上げて守る。既定は無効) |
| `[vrm]` | 写真・Agent 画面の脇に VRM のキャラクターを載せる(GLES のときだけ。モデルのパス、載せる画面、領域、fps の上限。既定は無効。GL なしや読めないモデルでは元の画面のまま) |
| `[gl_check]` | GL の状態を汚す試験画面(実機の確認用。既定は無効) |
| `[ui]` | フォント、起動時の画面 |
| `[panel]` | 操作パネル向けの API(既定は無効) |

### Home Assistant で画面を消す

`[home_assistant]` と `[screen_power]` を埋め、長期アクセストークンを `token_file` に置きます。手動オーバーライドには、選択肢が `auto` / `force_on` / `force_off` の input_select を使います。HA と通信できないときは点灯させておきます。

### 室内環境と天気

室内センサーは `[home_assistant]` の接続情報と `[room] tiles` で指定します。天気だけなら `forecast_area` を指定すれば表示できます。両方の接続先がなく、地域も指定していなければ、室内環境と天気の画面は登録されません。

```toml
[room]
enabled = true
forecast_area = "130010" # 気象庁の予報地域。例は東京地方
# HA のセンサーを表示する場合。entity は自分の環境に合わせる
# tiles = [{ label = "温度", entity = "sensor.living_temperature" }]
```

### VRM のキャラクターを載せる

既定は無効です。GLES のときだけ、写真・Agent 画面の脇に VRM 1.0 のキャラクターを載せます。モデルはリポジトリに入れず、利用条件を確かめたものを自分で置いてください。

```toml
[vrm]
enabled = true
model = "/var/lib/miharashi/vrm/model.vrm"   # 有効にするなら必須
screens = ["photo", "agents"]
region = "left"   # left / center / right。既定の left のまま使うのを勧めます
fps = 30
```

- 画面の id・操作・巡回は変わりません。モデルは、その画面が最初に表示されたときに読み始めます。
- `renderer = cpu` のときや、`auto` で GLES を開けなかったとき、モデルが無い・壊れているときは、3D なしで元の画面のまま動きます(理由は journal に 1 回出ます)。
- アラート・メニューが出ているあいだは、キャラクターの動きを止めます(体は最後の姿勢のままアラート・メニューの奥に見え、閉じると動きが戻ります)。覆われているあいだの CPU は 4.5% ほどです。
- 写真と Agent の両方に載せると、モデルを 2 回読むので、RSS は約 +230 MB、VRAM+GTT は約 +150 MiB 増えます。測定結果は [POC-008](poc/POC-008.md)。

### 画面を自動で巡回する

既定は無効です。`steps` に画面の id と表示秒数を並べます。有効にすると、起動時は `ui.start_screen` より最初の巡回手順が優先されます。登録されていない画面は飛ばします。

```toml
[rotation]
enabled = true
steps = [
  { screen = "photo", secs = 600 },
  { screen = "room", secs = 60 },
  { screen = "aircraft", secs = 60, skip_if_empty = true },
  { screen = "status", secs = 30 },
]
pause_after_input_secs = 300
```

T3 Agent も巡回させるなら、`[agents]` を有効にしたうえで `steps` に `{ screen = "agents", secs = 60 }` などを足してください。

### T3 Agent 一覧

`[agents]` はT3の bearer tokenを専用ファイルから読みます。Bearer tokenは `GET /api/orchestration/shell` にだけ使い、環境表示用には認証なしの `GET /.well-known/t3/environment` も行います。更新系APIは呼び出しません。既存ブラウザーのcookieやMCP tokenは使いません。tokenファイルは実行ユーザーの `0600`、またはroot所有で実行ユーザーのprimary groupに属する `0640` にします。平文HTTPはIPアドレスかlocalhostの接続先だけを受け付け、別ホストへ移るredirectは追いません。

T3 の bearer は 30 日で切れ、延長の仕組みがありません。T3 と同じマシン・同じユーザーで動かしているなら、`miharashi-t3-token.timer` が週 1 回、**読み取りだけ(`orchestration:read`)のトークン**を作り直して `token_file` を置き換えます(仕組みは [DESIGN-t3-token.md](DESIGN-t3-token.md))。

```toml
[agents]
enabled = true
url = "http://192.0.2.10:3773"
# 自動更新のスクリプトが書き換えるので、実行ユーザーが書ける場所に置く
token_file = "/var/lib/miharashi/t3-agent.token"
```

```sh
sudo systemd/install.sh <実行ユーザー>             # miharashi-t3-token とユニットも入る
sudo systemctl start miharashi-t3-token            # 最初の 1 回(トークンを作って置く。1 分ほどかかる)
sudo journalctl -u miharashi-t3-token -n 5         # 「新しいトークンを … に置きました(権限 orchestration:read、有効 30 日)」
sudo systemctl enable --now miharashi-t3-token.timer
t3 auth session list                               # ラベル miharashi-agent-monitor・権限 orchestration:read が 1 つ
```

- miharashi は `token_file` を 30 秒ごとに読み直すので、置き換えても再起動は要りません。
- 古いセッション(同じラベル)は、置き換えてから 60 秒後にスクリプトが失効させます。
- 失敗すると `miharashi-t3-token.service` が failed になり、状況画面の DETAILS の failed ユニットに出ます。原因は `journalctl -u miharashi-t3-token` で見ます。
- 自動更新のスクリプトには T3 v0.1.0 以降が要ります(`t3 auth session issue --scope` を使うため)。
- スクリプトは T3 の URL と `token_file` を `miharashi config-get agents.url` などで取ります(管理ページで変えた URL が、次回起動の値として反映されます。[管理ページ](#管理ページブラウザ)を参照)。`/usr/local/bin/miharashi` が無いときは、警告を出して設定ファイルを直接読みます。関数のテストは `bash systemd/test-miharashi-t3-token.sh`(T3 にはつながず、`cargo test` からも呼びません)。
- T3 を別のマシンで動かしているときは自動更新を使えません。T3 のマシンで `t3 auth session issue --scope orchestration:read --ttl 30d --label miharashi-agent-monitor --token-only` を実行し、出たトークンを `token_file` に 0600(実行ユーザー)で置き、30 日以内に同じことを繰り返します。古いセッションは `t3 auth session list` で探し、`t3 auth session revoke <ID>` で失効させます。

#### 複数の T3 Server を登録する(`[[agents.extra_servers]]`)

T3 Server が複数あるときは、既存の `url` / `token_file`(server_id は `primary`)を変えずに、`[[agents.extra_servers]]` を足します。省略するか `extra_servers = []` なら今までどおり 1 台です。`primary` を含めて合計 4 台(追加は 3 台)までです。追加先は設定ファイルだけで書き、管理ページからは変えられません。

```toml
[agents]
enabled = true
url = "http://192.0.2.10:3773"
token_file = "/var/lib/miharashi/t3-agent.token"

[[agents.extra_servers]]
id = "container"
label = "コンテナ"
url = "http://192.0.2.11:3773"
token_file = "/var/lib/miharashi/t3-container.token"
```

| キー | 規則 |
|---|---|
| `id` | 1〜64 文字の ASCII 英数字・`-`・`_`。大文字小文字を区別せず一意。`primary` は使えません |
| `label` | 省略すると `id`。指定するなら前後の空白を除いて 1〜32 文字。制御文字・双方向制御文字は不可。接続間(`primary` の表示名 `primary` を含む)で、大文字小文字を区別せず一意です(`label` どうしだけを比べます。別の接続の `id` と同じでも構いません) |
| `url` | `[agents] url` と同じ規則(origin だけ。平文 HTTP は IP アドレスか localhost)。`primary` や他の追加先と同じ接続先(scheme・host・port)は不可 |
| `token_file` | 絶対パス(書いたとおりに使います。`..` やシンボリックリンクの意味は変えません)。`primary`・他の追加先・`[panel]`・`[admin]`・`[home_assistant]` の `token_file` と同じファイルは不可です。比べるときは OS と同じようにリンクをたどってから `..` を解き(既存側の相対パスはプロセスの作業ディレクトリ基準)、ハードリンクも同じファイルとして扱います。まだ無いファイルは、親ディレクトリの実体と名前で比べます |

設定が規則に合わないと、起動時と `miharashi check-config` が理由を出して失敗します(`agents.enabled = false` でも追加先は検査します)。戻すときは `[[agents.extra_servers]]` を外して再起動します。

- `miharashi config-get agents.url` / `agents.token_file` は従来どおり `primary` の値を返します。`miharashi-t3-token.timer` が更新するのは `primary` の `token_file` だけで、追加先の token は更新しません。追加先の token は、その T3 Server で `orchestration:read` だけの token を発行し、`token_file` に 0600 で置いてください。ホストの専用ディレクトリへ検査して置く受取ツール(`miharashi t3-token-receive`)と、新しい token を確かめてから古い token を失効させる手順は [T3 token の配送と更新](t3-agent-multi-server/token-delivery.md) にあります(配送経路・UID/GID・実機の確認は実機の試験で決めます)。
- T3 の token ファイルは、どの接続でも、シンボリックリンクではない通常のファイルで、実行ユーザーの 0600(または root:実行グループの 0640)、8192 バイト以下、token だけの 1 行である必要があります。リンクにしていた場合は通常のファイルに置き直してください(取得元は「認証が必要」になり、管理ページの tokens に `symlink` と出ます)。
- 各追加先は自分の `url` と `token_file` だけを使います。別の接続先へ token は送りません。
- 追加先は primary と同じ Agent 画面(画面 ID は `agents` のまま。画面は増えません)に、同時に表示されます。接続ごとに取得・認証・再接続・stale の判定が独立していて、1 台が遅れたり 401 になったり止まったりしても、ほかの接続の表示と通知は止まりません。
  - 2 台以上のときだけ、プロジェクトの枠の見出しが「接続名 / プロジェクト名」になり、各カードと変更の通知にも接続名が付きます(接続名は設定の `label`。`primary` は「primary」)。1 台だけの設定では、今までと同じ見た目です。
  - 画面上部に、接続ごとの状態(LIVE / 接続中 / 認証要 / 権限なし / API異常 / STALE / 再接続)・スレッド数・「未表示 N」と最終取得の時刻を並べます。カードが盤面に入りきらないときは、承認待ち・入力待ち・異常を先に残し、重要でない単独のスレッドから外して、接続ごとの「未表示」の件数に数えます。
  - 取得が `stale_secs` を超えて止まった接続のカードは薄くなり「前回取得時」と付き、その接続の通知だけが止まります(復帰したときの変更は静かに受け入れます)。
  - 別の接続で同じ thread / project の ID があっても別のスレッドとして扱い、親子・通知・表示の履歴を混ぜません。再接続したときに取り直した `environmentId` が変わった接続は、その接続の履歴とカードを捨てます。2 つの接続が同じ `environmentId` を返したときは、重複接続としてログと画面に警告します(統合はしません)。
  - 管理ページの `feeds` には接続ごとに 1 件(primary は従来の `agents`、追加先は `agents:<id>`)が出ます。管理ページの `tokens` の表も接続ごとに 1 行(primary は `agents`、追加先は `agents:<id>`)で、取得の結果とは別に token ファイルの状態(正常・無い・リンク・形式が不正など)と更新時刻が出ます。追加先の登録・編集は設定ファイルだけです。
- 追加先の token の更新は、まだ決まっていません(`miharashi-t3-token.timer` は `primary` だけ。上の手動配置のみ)。コンテナ内の T3 Server への接続、画面表示、片方の停止・復帰は、実機ではまだ確認していません(この版の確認はモック 2 台とテストまでです)。実機で確かめるまでは、本番対応済みとして扱わないでください。

取得は専用 worker が `GET /api/orchestration/shell` を 5 秒ごとに行い、接続時に環境情報を `GET /.well-known/t3/environment` で取得します。画面は一覧の状態だけを表示し、会話本文や承認内容は取得しません。認証が失効した場合は 401 / 403 を区別して表示し、token ファイルが変更されたときに再試行します。

### 3D プリンタ(Anycubic Kobra 3)の印刷状況

LAN の中の Anycubic Kobra 3(ACE Pro つき)の印刷状況を、画面 `printer`(題名 PRINTER)で出します。印刷中は進捗と終わる時刻、待機中は前回の結果を出し、エラーが起きたらほかの画面を見ていても全画面で知らせます。プリンタには**状態を読みにいくだけ**で、印刷の操作はしません(下の「プリンタへの操作」)。設計は [3D プリンタの印刷状況画面の設計](printer/design.md)、実機で確かめた内容は [PoC-009](poc/POC-009.md) にあります。他の機種では確かめていません。

プリンタ側では LAN モードを有効にしておきます。プリンタの探索用のポート(`:18910`)に token が平文の HTTP で流れるため、盗聴やなりすましを防げません。信頼できる LAN の中だけで使ってください。

#### 設定

```toml
[printer]
enabled = true
host = "192.0.2.10"          # プリンタのアドレス(例の値)
# poll_secs = 5              # 状態を問い合わせる間隔(2〜60)
# stale_secs = 60            # 最後の状態の受信からこの秒数で STALE(poll_secs × 2 以上、3600 以下)
# model_dir = "/var/lib/miharashi/printer-models"   # 3D モデル(.gcode.3mf)を置くフォルダ。空なら 3D を出さない
# camera = "off"             # off / auto(試験的)
```

| 項目 | 既定 | 内容 |
|---|---|---|
| `enabled` | `false` | `false` なら、取得のスレッドも画面も作りません。`ui.start_screen = "printer"` もエラーになります |
| `host` | なし | プリンタのアドレス(IPv4 かホスト名)。有効にするなら必須です。探索用のポート・MQTT・カメラは、この名前を解決した IP だけにつなぎます |
| `poll_secs` | `5` | 状態(`info`・温度・ACE)を問い合わせる間隔(秒、2〜60) |
| `stale_secs` | `60` | 最後の状態の受信からこの秒数がたったら STALE にします(`poll_secs` × 2 以上、3600 以下) |
| `model_dir` | `""` | `.gcode.3mf` を置くフォルダ。空なら 3D を出しません(下の「3D モデル」) |
| `camera` | `"off"` | `off` は映像を出さず、カメラのコマンドも送りません。`auto` は試験的です(下の「カメラ」) |

- 値の検査は `enabled = true` のときだけ行います。`check-config` と起動時のエラー文に `host` と `model_dir` の値は入れません。
- `host` と `model_dir` は管理ページからは変えられません(設定ファイルだけ)。
- 画面の id は `printer` で、登録順は `daidai` の次です。`[rotation]` の `steps` に書けます。待機中や接続できないときに出さないなら `skip_if_empty = true` にします(印刷中・確かめられたエラー中だけ出ます)。

```toml
[rotation]
enabled = true
steps = [
  { screen = "photo", secs = 600 },
  { screen = "printer", secs = 20, skip_if_empty = true },
]
```

起動した直後の最初の画面でも `skip_if_empty` を見ます。巡回の先頭が `printer` でまだつながっていなければ飛ばし、あとで印刷が始まれば巡回に出ます。

#### 画面の見え方

2560x1080 を基準に、左 24%・中央 46%・右 30% の 3 カラムです(1920x1080 でも崩れません)。

- ヘッダ: 題名、状態(`PRINTING` / `PAUSED` / `RESUMING` / `ERROR` / `IDLE` / `STALE n 秒前` / `OFFLINE`)、機種名、日付と時刻。
- 左: 進捗のリング(% を大きく)、レイヤー、残り時間と終了予定の時刻。待機中は `IDLE` と前回の結果です。
- 中央: 上から、ジョブ名のカード、ノズル・ベッドの温度(現在 / 目標)、直近 30 分の温度グラフ。中央を 3D かカメラにしているときは、上 62% にその映像、下にジョブ名と温度を 1 行に詰めた帯、その下に小さな温度グラフが入ります。
- 右: ACE の 1 箱の 4 スロット(色見本・材質・使用中の印)、箱の温度、乾燥中なら残り時間。フィラメントが切れたスロットは「切れ」(赤)、抜いたスロットは「空」と出ます。

状態ごとの表示です。巡回の `skip_if_empty = true` で飛ばすかどうかも合わせて示します。

| 状態 | 表示 | `skip_if_empty` |
|---|---|---|
| 起動直後(まだ一度もつながっていない) | 「プリンタに接続しています」。つながらなければ「接続できません(種類)」 | 飛ばす |
| つながったが最初の状態を待っている | 「状態を待っています」 | 飛ばす |
| 印刷中(一時停止・再開の途中を含む) | 3 カラム | 出す |
| 待機中 | `IDLE` と前回のジョブ(完了・停止・失敗、かかった時間) | 飛ばす |
| 確かめられたエラーがある(印刷中でも待機中でも) | 中央にエラーのカード、ヘッダは `ERROR` | 出す |
| STALE(つながっているのに `stale_secs` のあいだ状態が来ない) | 最後の値を薄く、ヘッダに `STALE 45秒前`(1 分以上は `n分前`) | 飛ばす |
| 切断(一度取れたあとにつながらなくなった) | 最後の値を薄く、「プリンタに接続できません(種類)」と最後に取れた時刻、ヘッダは `OFFLINE` | 飛ばす |

つながらない理由の種類(`種類`)は、journal の `printer_link` にも出ます。プリンタの宛先や受けた値は含めません。

| 種類 | 意味 |
|---|---|
| `unreachable` | プリンタの探索用のポートにつながらない(電源が切れている・アドレスが違う・届かない) |
| `lan_mode_off` | プリンタが LAN モードではない |
| `unsupported` | 想定と違う形・宛先の応答(使わずに捨てます) |
| `rejected` | 認証や購読を断られた |
| `bad_response` | 応答の形が不正 |
| `tls` / `mqtt` | TLS や MQTT の失敗 |
| `timeout` | 期限内に応答が無い |
| `internal` | 内部の失敗 |

プリンタの電源が切れても、つながらなくなっても、miharashi は落ちず、ほかの画面にも影響しません。プリンタが戻れば、自動でつなぎ直します(5 秒から倍にして最大 60 秒おき)。

状態ログの行の末尾に `printer_link=`(つながりの状態)と `printer_center=`(中央の表示。`plain` / `model` / `camera`)が出ます。

#### 中央の表示と 5 キー

中央の表示の候補は前から `Camera`(カメラ。`camera = "auto"` で使えるとき)、`Model`(3D かサムネイルが読めたとき)、`Plain`(ジョブ名・温度・グラフ。いつも)です。カメラと 3D は印刷中だけ出ます。いちばん前の候補が既定で、使えなくなったら次の候補に移ります。操作パネルの `page` の値は `CAMERA` / `MODEL` / `PLAIN` です。

5 キー(操作パネルの ○)は次の順に働きます。

1. 全画面のアラートが見えていれば、どのキーもアラートを閉じます。
2. 画面の中のエラーのカードを開いていれば、上端の赤い帯に畳みます(ラベル「たたむ」)。
3. 候補が 2 つ以上あれば、次の候補に切り替えます(ラベル「切替」)。手で選んだ表示は、そのジョブの間は守ります(候補から消えたときだけ移ります)。
4. それ以外はラベルも出ず、何もしません。

STALE のときは、直前に 3D を出していてサムネイルがあれば、サムネイルで止めて残します(切替は出ません)。カメラは止めます。

#### エラーのアラート

プリンタがエラーを出したら、どの画面を見ていても全画面のアラートを重ねます。見出しは次の 4 種類で、コード、プリンタの原文(秘密に見える部分は伏せたもの)、発生時刻、そのときのファイル名・進捗・レイヤー・温度が出ます。

| 見出し | 元 |
|---|---|
| プリンタのエラー | プリンタのレポートの `code` が 0・200 以外 |
| ACE のエラー | ACE の給紙のエラー |
| 印刷に失敗しました | ジョブが失敗した |
| フィラメント切れ | `print` の `code` 10107(「フィラメントが切れました。交換して再開してください」と案内が付きます) |

- 地震・災害のアラートが優先です。地震・災害のアラート中は上書きせず、閉じたあとにプリンタのエラーが続いていて表示期限内なら、プリンタのアラートに戻ります。プリンタのアラートだけでは消えているモニターを点けません。
- モニターが消えているあいだは、全画面に出しません。点いたときにまだ続いていれば、そこで出します。消灯中に解消したエラーは出しません。
- 同じエラーが続くあいだは 1 回だけ出します。キーで閉じたエラーは何分たっても出し直しません。
- 同じ元・同じコードのエラーが、前のものが終わってから 5 分以内に起き直しても出しません。全画面に出すのは、同じ元から 5 分に 1 回、プリンタ全体で 1 時間に 6 回までです。抑えた分は `printer` 画面の中のカードにだけ出ます。
- 接続が切れているあいだは、エラーが続いているか確かめられないので、全画面のアラートを消します。つなぎ直しても、一度出したものは出し直しません(画面の中のカードだけが続きます)。切断中にカードを見ると、灰色の「未確認」で出ます。
- キー、操作パネルからの画面の選択、`[alerts] show_minutes`(既定 5 分)の期限でアラートを閉じます。表示中のエラーが解消したら消え、まだ出していない別のエラーがあれば、そちらに替わります。
- 手で一時停止したときにプリンタが一時停止の理由として送る `code` 10401(中国語の `用户发起`)は、エラーとして扱いません。フィラメント切れ(10107)の直後にも届きますが、10107 のアラートは再開(`resume` の 200)まで残ります。

`printer` 画面の中では、確かめられたエラーが解消するまで、中央に同じカードを重ね続けます。5 キーで上端の赤い帯に畳めます(ヘッダが赤くなります)。新しいエラーが起きたら開き直します。カードを開いているあいだは、3D を止めてカードが読めるようにします。

#### 3D モデル(`model_dir`)

`model_dir` に、印刷中のファイルと同じ名前の `.gcode.3mf` を置くと、中央に 3D で出せます(Anycubic Slicer Next の出力の形を想定しています。実機の本物のファイルでは、まだ確かめていません)。プリンタからファイルを取ってくる手段は無いので、スライサーの出力を自分で置きます。

- 探す名前は、プリンタが報告したファイル名の最後の要素です。同じ名前が無ければ、拡張子を `.gcode.3mf` か `.3mf` に替えた名前を探します(報告された名前が `.gcode` でも、`.gcode` そのものは開きません)。
- `model_dir` の直下だけを見ます(下の階層は見ません)。リンクはたどらず、通常のファイルだけを開きます。英数字・空白・`. _ ( ) + -` と日本語以外の文字を含む名前、先頭が `.` の名前、`..` を含む名前は探しません。
- GL(`renderer = gles`、または GLES を開けた `auto`)が使えるときは、ゆっくり回る 3D を 10 fps で出します。今のレイヤーまでを使用中のスロットの色、その上を半透明の灰色で出します(高さは「今の層 ÷ 全層」で近似するので、可変レイヤーではずれます)。GL が使えないときは、ファイルの中のサムネイルを出します。
- 読めないときの戻り先: ファイルが無い・名前が規則に合わない・開けない・ZIP が壊れている・項目が多すぎる → ふつうの表示(`Plain`)。3D の形だけ読めない(三角形が多すぎる・形が壊れている)→ サムネイルがあればサムネイル、無ければふつうの表示。サムネイルだけ壊れている → 3D だけ(GL が無ければふつうの表示)。GL が失敗したときも、下地のサムネイルが残ります。
- ファイルの上限: 大きさ 200 MiB、ZIP の項目 1 万、XML の項目 1 つ 64 MiB(合計 256 MiB)、サムネイルの PNG 8 MiB・2048×2048 以下、三角形 30 万。読み込みは別のスレッドで、ジョブごとに 1 回だけ行います(読めたファイル・壊れたファイルは読み直しません)。ファイルが無かったときだけ、同じジョブの間 30 秒おきに探し直すので、印刷が始まってから置いたファイルも、しばらくすると出ます。読むあいだはファイルの写しをメモリに持つので、上限に近い大きなファイルでは一時的に約 300〜350 MiB 使います(見積もり。実測ではありません)。

#### カメラ(試験的)

既定は `camera = "off"` で、映像を出さず、カメラのコマンドも送りません。**試験的な機能で、実機のカメラでは確かめていません。カメラの開始・停止のコマンドの形も公開資料に無く、確かめていません。** カメラをつないだら、`camera = "auto"` にして印刷中に手元の画面で映るかを確かめてから使ってください。`printer-check` はカメラのコマンドを送らず、カメラの映像は確かめられません。

`camera = "auto"` にすると、次の条件がそろっている間だけ映像を受けます。

- `video` つきのビルドです(`cargo build --release --features video`)。
- プリンタがカメラありと報告しています。
- 印刷中で、`printer` 画面の中央をカメラにしています(5 キーで切り替え)。
- モニターが点灯していて、アラートやメニューに覆われていません。

条件がそろって 2 秒たつと、プリンタに開始のコマンドを送って映像(`http://<プリンタ>:18088/flv`)を受けます。条件が崩れたら映像をすぐ止め、停止のコマンドを送ります(コマンドの間は 10 秒以上あけます)。映像は 5 fps で、最大 1280×720 に縮めて出します。映像が来なければ、候補から外れて 30 秒は開き直しません。プリンタが 1 クライアントにしか映像を渡せない場合、見ている間は公式アプリで見られなくなるかもしれません。

映像を読むときはリダイレクトを追わず、環境変数のプロキシも使いません。ffmpeg のログは捨てます(プロセス全体に効くので、だいだい画面の動画のログも出ません。接続先の IP が journal に出ないようにするためです)。

#### `printer-check`(疎通確認)

```sh
miharashi printer-check [--config FILE] [--seconds N]
```

設定の `host` につなぎ、受けたレポートの要約を出します。短い疎通確認で、長く見張るものではありません。`enabled = false` のままでも使えます(`host` などの値は検査します)。

- `--seconds N`(1〜3600、既定 40)は、状態を待つ最長の時間です。最初の状態を受けたあと、温度・ACE・周辺機器の返事がそろうか 3 秒たつか、つなぐのに失敗したら、`--seconds` を待たずに終わります。期限が来たあと、受けた分の処理が終わるのを最大 2 秒待つので、終了は `--seconds` から最大 2 秒強あとになります。
- 成功は期限までに状態を受けたことです(購読できただけでは成功にしません)。終了コードは、成功が 0、つながらない・期限内に状態が来ないが 1、引数や設定の誤りが 2 です。
- カメラのコマンドは送りません。

出力の例(値は作り物です)です。

```text
printer-check: ok
printer-check: connected=yes subscribed=yes elapsed_ms=812
printer-check: model="Kobra 3" firmware="2.4.6" state="busy"
printer-check: job="printing" progress=42 layer=123/456 remain_min=83 filename_len=24
printer-check: nozzle=215/220 bed=60/60
printer-check: ace box=0 temp=27 loaded_slot=1 [slot=0 material="PLA" color=#FF0000] [slot=1 material="PETG" color=#FFFFFF] [slot=2 material=- color=-] [slot=3 material=- color=-]
printer-check: reports info=3 tempature=1 multiColorBox=1 peripherie=1
printer-check: errors=0
```

| 行 | 意味 |
|---|---|
| `connected` `subscribed` `elapsed_ms` | つながったか、購読できたか、最初の状態を受けるまでの時間(ミリ秒) |
| `model` `firmware` `state` | 機種・ファームウェア・プリンタの状態(`free` は待機中、`busy` は印刷中)。読めなければ `-`(ファームウェアは形によって `-` になります) |
| `job` | ジョブの状態・進捗・レイヤー・残り時間(分)と、ファイル名の**長さだけ**。待機中は `job=none` |
| `nozzle` `bed` | 温度(現在/目標) |
| `ace` | ACE の箱ごとの温度、使用中のスロット、スロットの材質と色 |
| `reports` | 届いたレポートの種類ごとの数 |
| `errors` と `error` | 開いているエラーの数と、元(`info`・`tempature`・`multiColorBox`・`print`・`ace_feed`・`job_failed`)・コード・確かめられているか。原文は出しません |

失敗したときは `printer-check: failed reason=<種類>`(種類は上の表の語。期限内に状態が来なければ `timeout`)と、購読までたどり着いたかを出します。出力は公開の Issue に貼れるよう、token・認証情報・識別子・IP・ファイル名は出しません。

#### プリンタへの操作と、出さないもの

- プリンタに送るのは状態の問い合わせ(`info`・温度・ACE・周辺機器の 4 種類)だけです。印刷の開始・一時停止・停止、照明、ACE の乾燥・給紙は送れません。例外は `camera = "auto"` のときのカメラの開始・停止のコマンドだけです。
- token・MQTT の認証情報・識別子・シリアル・MAC・プリンタの IP は、ログ・エラー文・操作パネル・管理ページ・PNG の見本に出しません。プリンタから来た文字列(エラーの原文・ファイル名など)は、取り込むときに、IP・MAC・URL・長い英数字に見える部分を `***` に伏せます。journal に出るのは「printer: つながった / 切れた(種類)」だけです。

### ローカル LLM の状態(`llm` 画面)

本体ホストの `llm-manager` が集めた状態(`GET /status`)を表示するだけの画面です。起動・停止の操作も、モデルへの推論もしません。

```toml
[llm]
enabled = true                               # 既定は false
# url = "http://127.0.0.1:8096/status"       # loopback への http だけ
# poll_secs = 5                              # 1〜300
```

- 常駐モデルごとに、状態・用途(音声・画像・判定・埋め込み)・モデル名・直近の推論の確認にかかった時間と GPU / CPU を出します。右側は GPU メモリと使用率、動いているオンデマンドのモデル(または GPU を専有しているもの)、最後に推論を確かめた時刻です。
- 常駐が lease なしで停止・失敗している、推論の確認が遅い・失敗した、は異常です。lease やオンデマンドのモデルのために止めてある常駐は「一時停止中」で、異常にしません。戻す予定の時刻から 3 分たっても戻らなければ異常にします。
- 3 回分ほど取得できなければ最後の値に経過時間を添えて出し、5 分(`poll_secs` が長いときは 20 回分)取れなければ「状態を取得できません」にします。`llm-manager` の `generated_at` が古いときも同じ扱いです。
- 画面の id は `llm` で、登録順は `printer` の次です。`[rotation]` の `steps` と `ui.start_screen` に書けます。`skip_if_empty = true` は「取得できません」の間だけ飛ばします。
- 他の画面の上に重ねる知らせはありません。操作パネルの `/api/v1/status` には `llm` ブロックが加わります([操作パネルの設計](panel/DESIGN.md))。

### 操作パネル(Echo Show 5)をつなぐ

1. トークンを作る: `head -c 24 /dev/urandom | base64 | sudo install -o root -g <実行ユーザー> -m 640 /dev/stdin /etc/miharashi/panel.token`
2. 設定に足す。待ち受けは LAN のインターフェースの IP にする(`0.0.0.0` は不可)。
   ```toml
   [panel]
   enabled = true
   listen = "192.168.0.132:8790"
   ```
3. 再起動して、別の端末から確かめる。
   ```sh
   curl -H "Authorization: Bearer <token>" http://192.168.0.132:8790/api/v1/status
   curl -H "Authorization: Bearer <token>" -d '{"key":"next"}' http://192.168.0.132:8790/api/v1/input
   ```
4. Echo Show 5 にアプリを入れる: [miharashi-panel](https://github.com/ysogabe/miharashi-panel) の README を参照。

パネルが有効なら、キーボードが無くても起動します(あとから挿したキーボードも 10 秒以内に使い始めます)。API の仕様は [操作パネルの設計](panel/DESIGN.md) §5.2 にあります。

### 管理ページ(ブラウザ)

SSH で設定ファイルを直さなくても、ブラウザから画面の有効/無効・接続先・室内センサータイル・自動巡回・表示/アラート・電源タイマーなどを変え、キオスクを再起動できます。設計は [管理ページの設計](admin-web/design.md) にあります。

できること:

- 画面設定: `geoframe`(URL・切替間隔・カード時間・自宅半径・再接続間隔)、`room`(有効/無効・予報地域・履歴時間・**センサータイル最大 6 枚の編集と HA センサー一覧からの選択**・取得間隔)、`aircraft`(有効/無効・URL・半径・間隔)、`agents`(有効/無効・URL(`allowed_hosts` の範囲)・表示/取得間隔)、`daidai`(有効/無効・動画 fps・間隔)、`printer`(有効/無効・取得/stale 秒数)、`llm`(有効/無効・取得間隔)、`cube`(有効/無効・レイアウト・fps)、`vrm`(有効/無効・対象画面・領域・fps)。
- 自動巡回(`rotation`): 有効/無効、操作後の停止秒数、巡回ステップ(追加・削除・並替・秒数プリセット・`skip_if_empty`・1 周プレビュー)。
- 表示・アラート(`ui`・`alerts`): 起動時の画面、焼き付き対策(間隔・対象画面)、地震・災害アラート(有効/無効・半径・表示時間・取得間隔)。
- 電源・電力(`screen_power`・`power`): 不在消灯・オーバーライド減衰・問い合わせ間隔、電気代単価(`price_per_kwh`)。
- Home Assistant の `sensor.*` 一覧の取得(`GET /api/v1/admin/ha/sensors`。読み取り専用。トークン値や `sensor.*` 以外のエンティティは返しません)。
- 保存した値を反映するキオスクの再起動。ファイル値と違う項目を自動で上書き扱いにして差分を確認でき、保存しただけでは今の表示は変わらず、再起動すると効きます。

できないこと:

- Home Assistant の接続先(`home_assistant.url`)は**表示だけ**です。変えるには SSH で設定ファイルを直します。
- `printer.host`・`printer.model_dir`・`printer.camera`、`screen_power.presence_entity`・`mode_entity`、`vrm.model`、`daidai.feed_path`・`avatar_dir`・`notice_state_path`、`llm.url`、`agents.extra_servers`、`ui.font`、`power.state_file` などの秘密・ローカルパス・接続制御項目は設定ファイル専用です。
- トークンは入力できません。各トークンのファイルは、置いてあるか・権限が合っているかだけを表示します。
- 設定ファイル全体は編集しません。管理ページが書くのは、下の上書きファイルだけです。

有効にする手順:

1. 管理トークンを作る。`panel.token` とは別のファイル・別の値にします(同じ値だと管理ページだけ無効になります)。
   ```sh
   head -c 24 /dev/urandom | base64 | sudo install -o root -g <実行ユーザー> -m 640 /dev/stdin /etc/miharashi/admin.token
   ```
2. 設定に足す。`[panel]` が有効で、管理ページはパネルと同じ `listen` で配信されます(`admin.enabled = true` には `panel.enabled = true` が要ります)。
   ```toml
   [panel]
   enabled = true
   listen = "192.0.2.20:8790"

   [admin]
   enabled = true
   # token_file = "/etc/miharashi/admin.token"
   # T3 の接続先を、設定ファイルに書いた agents.url 以外にも変えたいときだけ
   allowed_hosts = ["192.0.2.30:3773", "t3.example.test"]
   ```
3. 再起動して(`sudo systemctl restart miharashi`)、ブラウザで `http://192.0.2.20:8790/admin` を開き、管理トークンを入力します。トークンはそのタブの `sessionStorage` に置かれ、タブを閉じると消えます。

`allowed_hosts`:

- 管理ページから `agents.url` に入れてよい接続先です。`host` か `host:port` を書きます。port を書かなければ 80 / 443 だけが通ります(「同じホストの別のポート」は `host:port` で書かないと通りません)。
- 設定ファイルに書いた `agents.url` の接続先(scheme・ホスト・ポートが同じもの)は、書かなくても常に使えます。
- 設定ファイルの `agents.url` が `https` なら、管理ページからは `https` だけです(`allowed_hosts` に書いても `http` には変えられません)。設定ファイルが `http` のときの平文の `http` は IP アドレスか `localhost` だけです。上の例の `t3.example.test` のようにホスト名で書く接続先は `https` が要ります。T3 の URL は接続先だけで、パスは書けません。

上書きファイル(`/var/lib/miharashi/admin.toml`):

- 管理ページで保存した値は、設定ファイルではなくこのファイルに書かれます。**設定ファイルより優先**します。`[admin]` が無効でもファイルがあれば読みます。
- 上書きが効いているかは `miharashi check-config` と起動ログ(`journalctl -t miharashi`)に件数と値が出るので、SSH で設定ファイルを直しても効かないときはここを見ます。
- 元に戻すには、ページの「ファイルの値に戻す」か、ファイルを消して再起動します。保存のたびに、直前の内容が `admin.toml.prev` に残ります。
- 壊れている・検証に通らない・許されない接続先を含む上書きは、**ファイル全体を無視**して設定ファイルだけで起動します。理由は起動ログと管理ページに出ます。

起動の印(`/var/lib/miharashi/admin.boot`):

- 上書きで起動すると、この印のファイルを書き、起動してしばらく問題なく動いたら消します。上書きで起動した直後に落ちた(印が残ったまま次の起動になった)ときは、**次の起動で上書きを外して**設定ファイルだけで起動します(原因が上書きとは限りません)。管理ページにその旨が出て、落ちたときの上書きのままの再起動は断ります。

管理トークンの重み:

- 管理トークンを持つ人は、画面を無効にする・キオスクを再起動する・GEOFRAME と tar1090 の接続先を変える・T3 の接続先を `allowed_hosts` の範囲で変える、ことができます。Home Assistant のトークンの送り先には届きません。
- 通信は平文の HTTP で、パネルと同じく LAN の中だけの前提です。LAN のインターフェースの IP で待ち受け、Tailscale や公開は想定しません。トークンは `panel.token` と同じように扱います。

外のスクリプトから設定の値を取るには `miharashi config-get <key> [--config FILE]` を使います。設定ファイルと上書きを起動時と同じ規則で重ねた値(次回起動の値)を 1 行で出します(`agents.url`・`agents.token_file`・`geoframe.url`・`aircraft.enabled` など)。知らないキーは終了コード 1、設定が読めないときは 2 です。

```sh
miharashi config-get agents.url --config /etc/miharashi/config.toml
```
