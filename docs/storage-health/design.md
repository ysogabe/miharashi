# ストレージ健全性監視 設計

## 概要

[PRD](prd.md) の設計。Phase 1(収集)は実装できる細かさで、Phase 2(画面と操作パネル)は方式の決定まで書く。

```
smartctl / journald / sysfs
      │ 5 分ごと(systemd timer → oneshot、root)
      ▼
miharashi-storage-health
      ├─ /run/miharashi-storage/storage-health.json   最新の状態とアラート(0644)
      ├─ /var/lib/miharashi-storage/storage-events.jsonl  異常と変化(追記、0600)
      └─ state.json(前回値。/var/lib と /run の両方、0600)
      ▼
miharashi(一般ユーザー)は storage-health.json を読むだけ
```

## 今の作りと、実機で確かめたこと

| 項目 | 内容 |
|---|---|
| 権限分離の前例 | `systemd/miharashi-rapl.service`: root が `/run` に一時ファイル → `rename` で出し、本体は読むだけ |
| `StateDirectory=miharashi` | `/var/lib/miharashi` は本体のユーザーの所有。root の unit で共有すると所有者が書き換わる。root が、一般ユーザーの書けるディレクトリに書くのも危険。**使わない** |
| NVMe の温度 | `crates/miharashi-linux/src/metrics.rs:699` が hwmon から読んでいる。表示用としてそのまま残す |
| 全画面のアラート | `crates/miharashi-app/src/app/manager.rs`: 地震・災害の 1 枠(`alert`)と、プリンタの枠(`printer_alerts`)。`pick_visible` が前者を優先。消灯中に画面を点けるのは前者だけ(`alert_active`) |
| パネルの通知 | `notices.rs` の `NoticeBoard`。`[daidai] enabled` のときだけ作られ、`observe` は `DaidaiSnapshot` を受ける。優先度は normal / low だけ。5 件まで出す |
| `smartctl -a` | 2 台の NVMe は、自己診断ログが未対応なので常に終了コード 4(`0x2002` と `0x4002`)。`-i -H -A` なら 0。**`-i -H -A` を使う** |
| `journalctl -k` | `-b`(今回の起動だけ)を含む。再起動の直前の行を落とすので、`_TRANSPORT=kernel` で読む |
| 必要な権限 | 制限をかけた一時 unit で実測。NVMe は `CAP_SYS_ADMIN`、SATA は `CAP_SYS_RAWIO`。デバイスは読み取り(`r`)だけで足りる |
| 権限が足りない SATA | **終了コード 0 のまま** `smart_status.passed: true` が出ない。終了コードだけで正常と判断しない |

## 方針

| 決めること | 選んだ案 | 選ばなかった案と理由 |
|---|---|---|
| 実装 | Rust の新しいクレート `miharashi-storage-health` | シェル: 差分の判定・JSON・テストが複雑になる |
| 起動 | timer + oneshot、5 分ごと | 常駐: 常駐の理由がない |
| `storage-health.json` の場所 | `/run/miharashi-storage`(tmpfs) | `/var/lib`: OS の SSD が壊れてルートが読み取り専用になると、いちばん大事なときに更新できない |
| 監視対象 | `/sys/block` から自動 | 設定に並べる: 書き漏れが今回の発端 |
| smartd との関係 | 併用。smartd の設定と状態は読まない・変えない | smartd の `-M exec` に任せる: 差分の履歴とカーネルログが扱えない |

## 収集(Phase 1)

### 対象の発見と識別

`/sys/block` の次のもの。ほかは見ない。

| 種類 | 選び方 | 識別子(シリアル) |
|---|---|---|
| NVMe | `nvme<数字>n<数字>` で、`device/transport` が `pcie`(無ければ可) | `device/serial` |
| SATA | `sd<英字>` で、実体のパスに `/ata<数字>/` があり `/usb` が無い | `device/vpd_pg80`(先頭 4 バイトを除く) |

- 識別子は sysfs から取る。smartctl が失敗しても、HDD が停止中でも、どのドライブか分かる(sysfs から読めることは実機で確認。停止中の HDD では未確認)。空なら `noserial:<名前>`。前後の空白は除き、印字できる ASCII 64 文字まで。
- 「在るか」は sysfs だけで決め、SMART の可否とは別に扱う。`/sys/block` 自体を読めない周期は、欠落の回数に数えない。
- NVMe のコントローラー名(`nvme1`)は `device` の実体の末尾、SATA のポート(`ata3`)は実体のパスから取る。`queue/rotational` で HDD と SSD を分ける。

### SMART

- NVMe: `smartctl -j -i -H -A /dev/<名前>`
- SATA は先に `device/power/runtime_status` を読み、`suspended` なら smartctl を起動せず `standby` とする(電源の確認だけでも、カーネルの省電力で止まった HDD が回り始めるため)。
- SATA: `smartctl -d ata -j -i -H -A -n standby,3,5 /dev/<名前>`(`-d ata` は、種別の自動判定で HDD を起こさないため。5 は電源の状態を確かめられないとき)

| 結果 | 扱い |
|---|---|
| SATA で終了コードがちょうど 3、かつ `smart_status` が無い | `standby`。前回の値を残し、何も判定しない |
| 終了コードの bit 0〜2 が立つ、時間切れ、JSON が読めない、`smart_status.passed` か必須の値が無い | `read_failed`。3 周期続いたら警告 |
| それ以外(bit 3〜7 は判定の結果なので失敗にしない) | 値を判定に使う |

必須の値は、NVMe が `media_errors` と `critical_warning`、SATA が属性表。温度やほかの値は欠けてもよい(欠けた項目は判定せず、前の状態を保つ)。

### 判定

「増加」は前回値との比較、「状態」は続いている間だけ有効。

| event | 条件 | 種類 | 重さ |
|---|---|---|---|
| `media_errors_increased` | NVMe の media_errors が増えた | 増加 | 重大 |
| `spare_decreased` | available_spare が減った | 増加 | 警告 |
| `spare_low` | available_spare ≤ しきい値 | 状態 | 重大 |
| `critical_warning` | critical_warning ≠ 0 | 状態 | 重大 |
| `smart_failed` | `passed` が false | 状態 | 重大 |
| `wear_high` | percentage_used ≥ 80 / ≥ 100 | 状態 | 警告 / 重大 |
| `warning_temp_time_increased` / `critical_temp_time_increased` | 高温だった累計(分)が増えた。それぞれ 6 時間に 1 回まで。抑えている間は前回値を進めず、次の 1 件にまとめる | 増加 | 警告 |
| `reallocated_increased` / `pending_increased` / `uncorrectable_increased` | SATA の属性 5 / 197 / 198 の生の値が増えた | 増加 | 重大 |
| `crc_errors_increased` | 属性 199 が増えた(配線の疑い) | 増加 | 警告 |
| `temperature_high` | NVMe 70 / 80℃、HDD 45 / 55℃、SATA SSD 60 / 70℃ 以上 | 状態 | 警告 / 重大 |
| `kernel_io_error` / `kernel_fs_error` | 「カーネルログ」の表 | 増加 | 重大 |
| `kernel_link_reset` | 同上 | 増加 | 警告 |
| `device_missing` | 知っているドライブが 2 周期続けて sysfs に無い | 状態 | 重大 |
| `smart_read_failed` | 3 周期続けて読めない | 状態 | 警告 |
| `state_lost` | 前回値が壊れていて初回からやり直した | 増加 | 警告 |

履歴だけに残すもの(info): `baseline_created`、`device_added`、`counter_decreased`、状態の終わり(`<event>_recovered`)、`journal_gap`、対応するドライブが分からないカーネルの行。`num_err_log_entries` は判定に使わない(未対応コマンドでも増える)。

- **初回と新しいドライブ**: カウンタは覚えるだけで知らせない。`baseline_created` / `device_added` の行に、そのときの値(`metrics`)を残す。「状態」は初回でも知らせる。
- **カウンタが減った**: 直近の実測値と比べる(知らせるのを抑えている間も)。前回値を下げ、info を残す。次に増えたときは新しい発生として知らせる。
- **温度**: 上がるときはしきい値で、下がるときは「しきい値 − 5℃」以下で段を変える。重くなったときだけ新しい id で知らせ、軽くなったときは同じ id のまま重さを下げる。測れなかった周期は変えない。例: 70(警告、id1)→ 80(重大、id2)→ 欠測(重大のまま)→ 79(重大)→ 75(警告、id2 のまま)→ 65(終わり)。
- **外したドライブ**: 見えなくなる前の「状態」のアラートは、戻るか `forget` するまで残る。`forget` は前回値と有効なアラートを両方の state から消す(何度実行してもよい。ロックを取れなければ終了コード 1)。履歴は残す。`storage-health.json` には次の収集で反映される。

### カーネルログ

`journalctl _TRANSPORT=kernel -o json --output-fields=MESSAGE,_BOOT_ID --cursor=<前回の最後の行>`。

- **続きから読めたかの確認**: `--cursor` は指定した行から始まるので、最初の行が前回の cursor と同じなら続き。違えばその行は消えている(journalctl は**エラーにせず、残っている一番古い行から**返す。実機で確認)。その場合は、state に持つ前回の最後の時刻以前の行を捨て、`journal_gap` を残す。cursor の形が壊れていて失敗したら、cursor なしで読み直して同じように捨てる。
- **打ち切り**: 1 回に 20 万行・30 秒まで。超えたら、読み終えた最後の行までを処理済みにし、`collector.errors` に出して、残りは次の周期に読む。
- **初回**: 残っているログを全部読む。どの周期でも、最初に収集した時刻より前の行は `backfill: true` として履歴だけに入れる(読み切るのに何周期かかっても、アラートにならない)。
- MESSAGE が文字列でない行(長すぎると null、印字できない文字があるとバイトの配列)は飛ばし、cursor は進める。

照合は行の先頭から、下の形の固定部分の終わりまで行う。`<プロセス名>[pid]: segfault at …` のように、一般ユーザーが決めた名前(15 文字まで)で始まる行があるため。2 行目以降は見ない。

| event | 形(`X` はデバイスかパーティション) |
|---|---|
| `kernel_io_error` | `I/O error, dev X, sector <数字>`、`critical medium error, dev X, sector <数字>`、`Buffer I/O error on dev X, logical block <数字>` |
| `kernel_fs_error` | `EXT4-fs error (device X): `、`EXT4-fs error (device X) in `、`EXT4-fs (X): Remounting filesystem read-only` |
| `kernel_link_reset` | `ataN[.NN]: exception Emask 0x`、`ataN[.NN]: failed command: `、`ataN[.NN]: hard resetting link`、`nvme nvmeN: ` に続く `I/O … timeout` / `… resetting controller` / `… reset controller` / `controller is down` / `Device not ready` |

- **ドライブへの対応**: パーティション → 親、`ata3.00` → `ata3`、`nvme1` → そのコントローラーのドライブ。対応表は起動(boot id)ごとに持ち、直近の 2 回の起動の分を state に残す。今の起動の表は、残した表に今の sysfs を重ねる(外れたドライブの行も拾える)。ただし、その名前(NVMe はコントローラー名も)を今は対象外の機器(USB など)が使っていれば、残した対応を捨てる。前の起動の行は、その起動の表で対応させる(再起動の直前の障害もアラートにする)。表の無い起動の行は、名前と boot id だけを残す。
- **アラートにするのは、内蔵ドライブに対応できた行だけ**。USB メモリを抜いたときの I/O エラーなどは info の履歴に留める。`loop`・`dm-`・`sr` の行は捨てる。
- **まとめ方**: 1 回の収集の中で、同じ起動・ドライブ・event の行を 1 件にし、件数と最初・最後の時刻を持つ。10 分以上空いたら別の件にする。収集の境目をまたいだ障害は 2 件になる。

### アラートの寿命と id

- 「状態」は続いている間、「増加」は `last_at` ではなく検知(`detected_at`)から 7 日間、`alerts` に残る。毎周期の上書きや、同じ状態の読み直しでは延びない。
- id は発生ごとに付ける `sh-<検知の UNIX 秒>-<state の通し番号>`。シリアルは含まない。`[A-Za-z0-9_.:-]` で 64 文字までという `NoticeBoard` の決まりに合う。
- 同じドライブ・event の「増加」がまた起きたら、新しい id で置き換える。`from` は前のアラートの最初の値を引き継ぐ(間に `counter_decreased` があれば引き継がない)。
- 既読は読み手が持つ。root のファイルを一般ユーザーに書かせない。

### 書き込みの順番

1. `flock`(`/run/miharashi-storage/lock`)。取れなければ終わる。
2. state を読む。`/var/lib` と `/run` のうち、読めて `seq` の大きいほう。ファイルが在るのにどちらも読めなければ、名前を変えて残し、`state_lost` を知らせて初回から。
3. 判定する。前回値・cursor・アラート・id 済みの新しい event(`pending`)を、1 つの state にまとめる。
4. `/run` に state と `storage-health.json` を書く。**`/var/lib` より先に出す**(OS の SSD が固まると `fsync` が返らず、いちばん大事なアラートが出なくなるため)。
5. `/var/lib` に state(`pending` 入り)を書く。
6. `pending` を `storage-events.jsonl` に追記して `fsync`。最後の文字が改行でなければ、先に改行を入れる。
7. `pending` を空にした state を `/run` と `/var/lib` に書く。
8. 4〜7 に失敗したら、理由を `collector.errors` に入れて `storage-health.json` を書き直す。

`/run` の state だけ書けないときは、`/var/lib` の state を先に書いてから `storage-health.json` を出す(公開した id を、落ちても引き継げるように)。どちらの state も書けないときは、アラートは出すが履歴には追記しない(次の周期に別の id で同じ異常が入るため)。

どこで落ちても、次回は保存した `pending` を同じ id で再送する。同じ id の行が 2 つになることはある(失うよりよい)。`/var/lib` に書けない間は `/run` の state で続け、再起動すると失われうる。`pending` は 1,000 件までで、超えた分は古いものから捨てて件数を出す。

一時ファイルは固定の名前で、作る前に `unlink` し、`O_CREAT|O_EXCL|O_NOFOLLOW` で作って `fsync`・`rename`・親ディレクトリの `fsync`。途中で落ちた残骸があっても、次に書ける。state の読み取りの上限は 8 MiB(`pending` が満杯でも収まる)。

### 子プロセス

- 既定は `/usr/sbin/smartctl` と `/usr/bin/journalctl`。シェルを通さず、環境変数は消して `LC_ALL=C` だけ、標準入力は `/dev/null`。
- 出力は読みながら、大きさ(smartctl は 1 MiB)と期限(1 台 20 秒)を見る。超えたら kill し、**終了もパイプの終わりも待たない**(D 状態の子は kill しても残る)。期限が効くのは子が起動したあと。OS の SSD が固まって smartctl の起動自体が止まると、この周期は出力できず、画面には「監視が止まっている」と出る。
- 全体で 120 秒を超えたら、残りのドライブを `read_failed` として書き込みに進む。

## インターフェース

### storage-health.json(`schema_version` 1)

```json
{
  "schema_version": 1,
  "generated_at": "2026-01-02T03:04:05+09:00",
  "interval_secs": 300,
  "status": "critical",
  "collector": { "version": "0.1.0", "ok": true, "errors": [] },
  "devices": [
    { "name": "nvme1n1", "kind": "nvme", "model": "EXAMPLE SSD", "serial_tail": "AL01",
      "state": "ok", "read_at": "2026-01-02T03:04:05+09:00", "smart_passed": true, "temperature_c": 41,
      "metrics": { "media_errors": 4, "available_spare": 99, "percentage_used": 3 } }
  ],
  "alerts": [
    { "id": "sh-1767290645-12", "event": "media_errors_increased", "severity": "critical",
      "device": "nvme1n1", "from": 3, "to": 4, "count": 1, "ongoing": false,
      "detected_at": "2026-01-02T03:04:05+09:00", "first_at": "2026-01-02T03:04:05+09:00",
      "last_at": "2026-01-02T03:04:05+09:00",
      "title": "nvme1n1 のメディアエラーが増えました", "detail": "3 → 4" }
  ]
}
```

- `status`: アラートがあれば一番重いもの(`critical` / `warning`)。無ければ、`collector.ok` が false か `read_failed` のドライブがあるとき `degraded`、それ以外は `ok`(全台 `standby` も `ok`)。
- `collector.ok`: 今回の収集に失敗が無かったか。`errors` は決まった符号(`journal_failed`、`journal_truncated`、`history_write_failed`、`smart_read_failed`、`no_devices`、`discover_failed`、`state_write_failed`、`pending_dropped`)。アラートがあっても必ず出す。
- `state`: `ok` / `standby` / `read_failed` / `missing`。
- `title` と `detail` は、event・デバイス名・数値から作る固定の文。**カーネルの行の原文は入れない**(プロセス名やパスを含みうる)。
- 読み手は、ファイルが無い・読めない・`schema_version` が違う・`generated_at` が `interval_secs` の 3 倍より古い(または大きく未来)とき、「監視が止まっている」とみなす。

### storage-events.jsonl

1 行 1 件。`{"id","ts","detected_at","severity","event","device","serial","boot_id","from","to","count","last_ts","detail","backfill"}`。`metrics` は初回の値。`ts` は起きた時刻(カーネルの行の時刻、SMART なら検知の時刻)。使わない項目は省く。カーネルの行の原文は、ここの `detail` にだけ残す(制御文字を除いて 160 文字まで)。

### 権限

`storage-health.json` だけ 0644。`lock`・state・`storage-events.jsonl` は 0600(ロックは読めれば取れてしまうので、一般ユーザーに開かせない)。umask に頼らず、コードで明示する。履歴は `sudo` で見る。

### コマンド

`miharashi-storage-health [collect] [--dry-run] [--state-dir D] [--run-dir D] [--sys-block D] [--smartctl P] [--journalctl P] [--interval-secs N]` と `forget <シリアル>`。ディレクトリの既定は、systemd の `STATE_DIRECTORY` / `RUNTIME_DIRECTORY`、無ければ `/var/lib/miharashi-storage` と `/run/miharashi-storage`。`--dry-run` は何も書かず、結果を標準出力に出す。

## systemd

- `miharashi-storage-health.timer`: `OnBootSec=1min`、`OnUnitActiveSec=5min`、`AccuracySec=30s`。
- `miharashi-storage-health.service`: `Type=oneshot`、`TimeoutStartSec=180`、`TimeoutStopSec=15`、`StateDirectory=miharashi-storage`、`RuntimeDirectory=miharashi-storage`(どちらも 0755)、**`RuntimeDirectoryPreserve=yes`**(oneshot は終わると `/run` のディレクトリごと消えるため)。
- 制限: `CapabilityBoundingSet=CAP_SYS_ADMIN CAP_SYS_RAWIO`、`DevicePolicy=closed` + `DeviceAllow=block-blkext r` / `block-sd r` / `char-nvme r`、`RestrictAddressFamilies=AF_UNIX`、`SystemCallFilter=@system-service`、`UMask=0077`、`MemoryMax=128M`、`TasksMax=32`。ほかは `miharashi-rapl.service` と `miharashi-daidai-inbox.service` の項目にそろえる(`PrivateDevices` と `ProtectKernelLogs` など、SMART とログの読み取りに響くものは実機で確かめて決める)。
- `systemd/install-storage-health.sh`: バイナリと unit を置いて `daemon-reload` するだけ。有効化はしない。

## 安全面

- root で動く入力は、smartctl の JSON・カーネルのログ・sysfs・自分の state。大きさ・件数・時間に上限を付け、読めなければ失敗として扱う。
- 出力先は root 所有のディレクトリだけ。
- `DeviceAllow` の `r` は普通の書き込みを防ぐだけで、`CAP_SYS_ADMIN` と `CAP_SYS_RAWIO` があれば、読み取りで開いたデバイスにも破壊的なコマンドを送れる。そのため smartctl の引数はコードで固定し、設定や外部の入力からは変えられないようにする。デバイス名は上の形だけを通す。
- シリアルの全体は 0600 のファイルにだけ残す。`serial_tail` は末尾 4 文字で、8 文字未満のシリアルなら空にする。操作パネルに送るのは id・題・本文(固定の文)・時刻だけ。

## 画面と操作パネル(Phase 2 の方式)

- **取得**: `crates/miharashi-app/src/storage.rs` が 10 秒ごとにファイルを読む(`safe_file`、上限 256 KiB)。`[storage] enabled`(既定 false)と `path`。一時的に読めない間は、鮮度の期限まで前の値を使う。
- **全画面**: `AlertView::Storage` を足し、重大だけを出す。枠はプリンタと同じく地震・災害とは別に持ち、`pick_visible` で 地震・災害 > プリンタ > ストレージ の順に選ぶ。**キーで閉じた** id を `$STATE_DIRECTORY/storage-alerts.json` に覚え、再起動しても出し直さない(閉じる前に落ちたものは出し直す)。
- **消灯中**: 画面は点けず、点いたときに出す(2026-12-26 に決定。プリンタと同じ)。消灯中は操作パネルと、Phase 3 のスマホ通知が受け持つ。
- **警告と監視の停止**: 状況画面に 1 行。正常なら何も出さない。
- **操作パネル**: 既存の通知(`NoticeBoard`)に載せる A 案にする(2026-12-26 に決定。miharashi-panel は変えない)。

| 案 | 長所 | 短所 |
|---|---|---|
| **A. `NoticeBoard` に載せる(採用)** | パネルのアプリを変えずに、未読・既読・自動切替が使える | 「重大」の区別が題の文字(`【重大】`)だけ。だいだいの通知と 5 件の枠を分け合う |
| B. `/api/v1/status` に `storage` を足す | 重さや状態を正しく出せる | パネルのアプリの変更と配布が要る |

A で直すこと:

- `NoticeBoard` は、だいだいかストレージのどちらかが有効なら作る。`observe` は全部を置き換えるので、出どころごとに最新の値を持ち、合わせてから 1 回だけ反映する。
- 重大なストレージの通知は既読になるまで必ず 5 件の枠に入れる(だいだいの通知が続いても押し出されない)。
- 今の `ack` は、指定した通知とそれより古いものを全部既読にする。重大なストレージの通知は、その id を直接指定したときだけ既読にする。パネルがこの既読の仕方で使えるかは、着手時に確かめる。使えなければ、B に変えるかをユーザーに確かめる。
- 時刻は `detected_at`(パネルの自動切替は、30 秒以内の通知だけが対象のため)。
- フィードのファイルや登録口(`miharashi-daidai-inbox`)には書かない(root のヘルパーにトークンとネットワークが要り、16 枚の上限にも当たる)。

## テスト計画

| 受け入れ条件 | 確かめ方 |
|---|---|
| AC1・10 | 一時ディレクトリに `/sys/block` の見本(リンク)を作る。再起動後に `standby` が 2 周期続いても欠落にならず、実際に無い状態が 2 周期続くと欠落になる |
| AC2・3・8 | 判定は、前の state・今の観測・時刻を受ける純粋な関数にし、単体テスト。3 → 4 → 0 → 4、温度の例の並び、7 日の寿命 |
| AC4 | 手順 4〜7 の各段階で止め、次回は観測値が変わっている状態で再実行。途中で切れた最終行、一時ファイルの残骸、満杯の `pending` |
| AC5・7 | 見本を返す偽の smartctl / journalctl で通しのテスト。一部だけ失敗、全台停止、書けない state-dir、大量の出力、返ってこない子(次のドライブの結果は出る) |
| AC6 | 実機で、制限をかけた一時 unit から、書き込み先を一時ディレクトリにして実行 |
| AC9 | 実際の ata の障害の行の形、パーティション名、起動をまたぐ行、消えた cursor、打ち切り、偽の segfault の行、USB を抜いた行 |

見本の JSON は実機の形に合わせ、シリアル・WWN・EUI は架空の値にする。

## リスクと対策

| リスク | 対策 |
|---|---|
| 5 分ごとの読み取りで HDD が停止しない | 停止中は起こさない。停止までのタイマーを延ばすかはドライブ次第なので、導入後に確かめる |
| OS の SSD の全損で履歴も失う | Phase 3 の退避まで残る制約 |
| ルートが読み取り専用のとき、systemd の準備の段階で unit が起動できないかもしれない | 本番では試せない。起動できなければ `storage-health.json` が古くなり、画面には「監視が止まっている」と出る |

## 実装の順番

1. T1: クレートの骨組み、対象の発見、子プロセス、smartctl の読み取り。
2. T2: 判定・state・アラートの寿命(純粋な関数)。
3. T3: カーネルログの読み取りと集約。
4. T4: 書き込み、コマンド、通しのテスト。
5. T5: systemd の unit・導入スクリプト・使い方の文書(`docs/README.md` と `docs/USAGE.md` からのリンク)、実機での確認。

T1〜T5 を 1 つの PR(`Refs #112`)にする。本番への導入はマージとは別に確認を取る。
