# ストレージ健全性監視 設計

## 概要

[PRD](prd.md) の設計。Phase 1(収集)は実装できる細かさで、Phase 2(画面と操作パネル)は方式の決定まで書く。

```
smartctl / journald / sysfs
      │ 5 分ごと(systemd timer → oneshot、root)
      ▼
miharashi-storage-health
      ├─ /run/miharashi-storage/storage-health.json   最新の状態とアラート(0644)
      ├─ /var/lib/miharashi-storage/storage-events.jsonl  異常と変化(追記)
      ├─ /var/lib/miharashi-storage/storage-daily.jsonl   1 日 1 回の値(追記)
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

### 対象の発見

`/sys/block` の `nvme<数字>n<数字>` と `sd<英字>`。実体のパスに `/usb` を含むものは除く。

- NVMe のコントローラー名(`nvme1`)は `/sys/block/<名前>/device` の実体の末尾から取る(`nvme1n1` から推測しない)。
- SATA のポート(`ata3`)は `/sys/block/<名前>` の実体のパスの `ata<数字>` から取る。

### SMART

`smartctl -j -i -H -A -n standby,3 /dev/<名前>` を `LC_ALL=C` で実行する。1 台 20 秒で打ち切り(kill し、終了を待ち続けない。D 状態で固まることがある)、出力は 1 MiB まで。

| 結果 | 扱い |
|---|---|
| 終了コード 3 かつ JSON に SMART の値が無い | `standby`。前回の値を残し、何も判定しない |
| 終了コードの bit 0〜2 が立つ、JSON が読めない、`smart_status.passed` か必須の値が無い | `read_failed`。3 周期続いたら警告 |
| それ以外(bit 3〜7 は判定の結果なので失敗にしない) | 値を判定に使う |

終了コード 3 は bit 0・1 が立った失敗とも読めるので、`-n` による終了だと分かる文言(`messages` か `power_mode`)も確かめる。必須の値は、NVMe が `media_errors` と `critical_warning`、SATA が属性表。ドライブの鍵はシリアル。空なら `noserial:<名前>`。読めなかったドライブは、同じ起動(boot id)の中で前回同じ名前だったドライブとみなす。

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
| `overheat_time_increased` | warning_temp_time / critical_comp_time(分)が増えた。6 時間に 1 回まで。抑えている間は前回値を進めず、次の 1 件にまとめる | 増加 | 警告 |
| `reallocated_increased` / `pending_increased` / `uncorrectable_increased` | SATA の属性 5 / 197 / 198 の生の値が増えた | 増加 | 重大 |
| `crc_errors_increased` | 属性 199 が増えた(配線の疑い) | 増加 | 警告 |
| `temperature_high` | NVMe 70 / 80℃、HDD 45 / 55℃ 以上。下がるのは境目より 5℃ 低くなってから | 状態 | 警告 / 重大 |
| `kernel_io_error` | `I/O error, dev X`、`critical medium error, dev X`、`Buffer I/O error on dev X` | 増加 | 重大 |
| `kernel_fs_error` | `EXT4-fs error (device X)`、`EXT4-fs (X): Remounting filesystem read-only` | 増加 | 重大 |
| `kernel_link_reset` | `ataN` の exception / failed command / hard resetting link、`nvme nvmeN` の timeout / reset / controller is down | 増加 | 警告 |
| `device_missing` | 知っているドライブが 2 周期続けて無い | 状態 | 重大 |
| `smart_read_failed` | 3 周期続けて読めない | 状態 | 警告 |
| `history_write_failed` / `state_lost` | 履歴を書けない / 前回値が壊れていた | 状態 / 増加 | 警告 |

履歴だけに残すもの(info): `baseline_created`、`device_added`、`counter_decreased`、状態の終わり(`*_recovered`)。`num_err_log_entries` は値だけ残し、判定に使わない(未対応コマンドでも増える)。

- **初回と新しいドライブ**: カウンタは前回値として覚えるだけ。`critical_warning` などの「状態」は初回でも知らせる。
- **カウンタが減った**: 前回値を下げ、info を残す。
- **外したドライブ**: `miharashi-storage-health forget <シリアル>` で忘れさせる。

### カーネルログ

`journalctl _TRANSPORT=kernel -o json --output-fields=MESSAGE,_BOOT_ID --after-cursor=<前回>`。最後の行の cursor を state に持つ。

- 行の**先頭から**照合する(`traps: <プロセス名>…` のような、一般ユーザーが中身を選べる行に反応しないため)。
- 1 回の実行の中で(ドライブ、event)ごとに 1 件にまとめ、`count`・`first_at`・`last_at`・最初の行(制御文字を除いて 160 文字まで)を持つ。1 回の障害で数百行出ることがある。
- 初回は残っているログを全部読み、`backfill: true` で履歴に入れる(アラートにしない)。初回だけは 1 回にまとめず、10 分以上空いたら別の件にする。
- 名前からドライブへの対応は、今回の起動の行だけで行う。前の起動の行は名前だけを残す(`serial` は null)。loop や USB の行は無視する。
- cursor が使えないとき(ログの作り直しなど)は、前回の時刻からの `--since` で読み直す。どちらも失敗したら `collector.errors` に出し、SMART の判定は続ける。
- 1 回に読むのは 20 万行まで、30 秒まで。

### アラートの寿命と id

- `storage-health.json` の `alerts` は、「状態」は続いている間、「増加」は 7 日間残る。毎周期上書きしても消えない。本体が止まっている間に起きたことも、後から読める。
- id は `<event>-<ドライブの鍵>-<区別>`。鍵はシリアルのハッシュ(FNV-1a、16 進 12 桁)で、シリアルそのものは入れない。区別は、カウンタなら新しい値、状態なら始まりの UNIX 秒と重さ、カーネルなら最初の行の時刻(マイクロ秒)。文字は `NoticeBoard` の id の決まり(`[A-Za-z0-9_.:-]`、64 文字まで)に合わせる。
- 同じ(ドライブ、event)の「増加」がまた起きたら、古いアラートを新しい id で置き換える。`from` は最初の値のまま。
- 既読は読み手が持つ。root のファイルを一般ユーザーに書かせない。

### 書き込みの順番

1. `flock`(`/run/miharashi-storage/lock`)。取れなければ終わる。
2. state を読む。`/var/lib` と `/run` のうち `seq` の大きいほう。どちらも壊れていれば名前を変えて残し、`state_lost` を知らせて初回から。片方だけ無い・壊れているなら、もう片方で続ける。
3. 判定し、新しい event を state の `pending` に足す。
4. `pending` を `storage-events.jsonl` に追記して `fsync`。最後の文字が改行でなければ、先に改行を入れる。できたら `pending` を空にする。
5. state を `/run`、`/var/lib` の順に書く(一時ファイル → `fsync` → `rename`)。
6. `storage-health.json` を書く。

4 と 5 の間で落ちると同じ event が 2 行になるが、id が同じなので見分けられる(失うよりよい)。`/var/lib` に書けなくても 5 の `/run` と 6 は続け、`history_write_failed` を出す。`pending` は 1,000 件まで。

## インターフェース

### storage-health.json(`schema_version` 1)

```json
{
  "schema_version": 1,
  "generated_at": "2026-01-02T03:04:05+09:00",
  "interval_secs": 300,
  "status": "critical",
  "collector": { "version": "0.1.0", "errors": [] },
  "devices": [
    { "name": "nvme1n1", "kind": "nvme", "model": "EXAMPLE SSD", "serial": "TESTSERIAL01",
      "state": "ok", "read_at": "2026-01-02T03:04:05+09:00", "smart_passed": true, "temperature_c": 41,
      "metrics": { "media_errors": 4, "available_spare": 99, "percentage_used": 3 } }
  ],
  "alerts": [
    { "id": "media_errors_increased-0123456789ab-4", "event": "media_errors_increased", "severity": "critical",
      "device": "nvme1n1", "from": 3, "to": 4, "count": 1,
      "detected_at": "2026-01-02T03:04:05+09:00", "first_at": "2026-01-02T03:04:05+09:00",
      "last_at": "2026-01-02T03:04:05+09:00", "active": false,
      "title": "nvme1n1 のメディアエラーが増えました", "detail": "3 → 4" }
  ]
}
```

- `status`: 有効なアラートの一番重いもの(`critical` / `warning` / `ok`)。1 台も読めなければ `unknown`。
- `state`: `ok` / `standby` / `read_failed` / `missing`。
- 読み手は `generated_at` が `interval_secs` の 3 倍より古ければ「監視が止まっている」とみなす。

### storage-events.jsonl

1 行 1 件。`{"id","ts","detected_at","severity","event","dev","serial","from","to","count","detail","backfill"}`。`ts` は起きた時刻(カーネルの行の時刻、SMART なら検知の時刻)。使わない項目は省く。

### コマンド

`miharashi-storage-health [collect] [--dry-run] [--state-dir D] [--run-dir D] [--sys-block D] [--smartctl P] [--journalctl P] [--interval-secs N]` と `forget <シリアル>`。ディレクトリの既定は、systemd の `STATE_DIRECTORY` / `RUNTIME_DIRECTORY`、無ければ `/var/lib/miharashi-storage` と `/run/miharashi-storage`。`--dry-run` は何も書かず、結果を標準出力に出す。

## systemd

- `miharashi-storage-health.timer`: `OnBootSec=1min`、`OnUnitActiveSec=5min`、`AccuracySec=30s`。
- `miharashi-storage-health.service`: `Type=oneshot`、`TimeoutStartSec=180`、`StateDirectory=miharashi-storage`、`RuntimeDirectory=miharashi-storage`、**`RuntimeDirectoryPreserve=yes`**(oneshot は終わると `/run` のディレクトリごと消えるため)。
- 制限(実機の一時 unit で 3 台とカーネルログを読めた組み合わせ): `CapabilityBoundingSet=CAP_SYS_ADMIN CAP_SYS_RAWIO`、`DevicePolicy=closed` + `DeviceAllow=block-blkext r` / `block-sd r` / `char-nvme r`、`PrivateNetwork`、`ProtectSystem=strict`、`ProtectHome`、`PrivateTmp`、`NoNewPrivileges`、`ProtectKernel*`、`ProtectClock`、`RestrictAddressFamilies=AF_UNIX`、`SystemCallFilter=@system-service`、`MemoryDenyWriteExecute`。
- `systemd/install-storage-health.sh`: バイナリと unit を置いて `daemon-reload` するだけ。有効化はしない。

## 安全面

- root で動く入力は、smartctl の JSON・カーネルのログ・sysfs・自分の state。大きさ・件数・時間の上限を付け、読めなければ失敗として扱う。シェルを通さず、引数は配列で渡し、デバイス名は上の形だけを通す。
- 出力先は root 所有のディレクトリだけ。一時ファイルは `O_CREAT|O_EXCL|O_NOFOLLOW`。
- `CAP_SYS_ADMIN` は強い権限だが、NVMe の管理コマンドに要る。上の制限でデバイスは読み取りだけ、ネットワークは無しにする。
- シリアルは手元のファイルにだけ出し、操作パネルや外部には送らない。

## 画面と操作パネル(Phase 2 の方式)

- **取得**: `crates/miharashi-app/src/storage.rs` が 10 秒ごとにファイルを読む(`safe_file`、上限 256 KiB)。`[storage] enabled`(既定 false)と `path`。
- **全画面**: `AlertView::Storage` を足し、重大だけを出す。枠はプリンタと同じく地震・災害とは別に持ち、優先は 地震・災害 > プリンタ > ストレージ。出した id を `$STATE_DIRECTORY/storage-alerts.json` に覚え、再起動で出し直さない。
- **消灯中**: 画面は点けず、点いたときに出す(案。プリンタと同じ)。消灯中は操作パネルと、Phase 3 のスマホ通知が受け持つ。
- **警告と監視の停止**: 状況画面に 1 行。正常なら何も出さない。
- **操作パネル**(案): 既存の通知(`NoticeBoard`)に載せる。

| 案 | 長所 | 短所 |
|---|---|---|
| **A. `NoticeBoard` に載せる(推奨)** | パネルのアプリを変えずに、未読・既読・自動切替・画面の明るさの扱いが使える | 「重大」の区別が題の文字(`【重大】`)だけ。だいだいの通知と同じ 5 件の枠を分け合う |
| B. `/api/v1/status` に `storage` を足す | 重さや状態を正しく出せる | パネルのアプリの変更と配布が要る |

A では、本体のメモリの中で 2 つの出どころ(だいだい・ストレージ)を合わせる。`NoticeBoard` は、だいだいかストレージのどちらかが有効なら作る。フィードのファイルや登録口(`miharashi-daidai-inbox`)には書かない(root のヘルパーにトークンとネットワークが要り、16 枚の上限にも当たる)。パネルに出す時刻は `detected_at`(自動切替は 30 秒以内の通知だけが対象のため)。足りなければ、あとから B を足せる。

## テスト計画

| 受け入れ条件 | 確かめ方 |
|---|---|
| AC1 | 一時ディレクトリに `/sys/block` の見本(リンク)を作る |
| AC2・3・8・10 | 判定は、前の state・今の観測・時刻を受ける純粋な関数にし、単体テスト。時刻を進めて寿命を確かめる |
| AC4 | 追記だけ成功して state が古いままの状態から再実行。最終行が途中で切れたファイルへの追記 |
| AC5・7 | 見本を返す偽の smartctl / journalctl(スクリプト)で通しのテスト。書けない state-dir でも health が出る |
| AC6 | 実機で、制限をかけた一時 unit から、書き込み先を一時ディレクトリにして実行 |
| AC9 | 実際のカーネルの行の形(ata の 1 回の障害で 12 行など)と、起動をまたぐ行 |

見本の JSON は実機の形に合わせ、シリアル・WWN・EUI は架空の値にする。

## リスクと対策

| リスク | 対策 |
|---|---|
| 5 分ごとの読み取りで HDD が停止しない | `-n standby` で停止中は起こさない。停止前のタイマーを延ばすかはドライブ次第なので、導入後に確かめる |
| ドライブが固まり smartctl が返らない | 1 台ごとの時間の上限、unit 全体の上限。ほかのドライブの結果は出す |
| OS の SSD の全損で履歴も失う | Phase 3 の退避まで残る制約 |

## 実装の順番

1. T1: クレートの骨組み、対象の発見、smartctl の実行と読み取り。
2. T2: 判定・state・アラートの寿命(純粋な関数)。
3. T3: カーネルログの読み取りと集約。
4. T4: 書き込み、コマンド、通しのテスト。
5. T5: systemd の unit・導入スクリプト・使い方の文書(`docs/README.md` と `docs/USAGE.md` からのリンク)、実機での確認。

T1〜T5 を 1 つの PR(`Refs #112`)にする。本番への導入は、マージとは別に確認を取る。
