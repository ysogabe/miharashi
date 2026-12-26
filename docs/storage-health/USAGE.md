# ストレージ健全性監視(`miharashi-storage-health`)の使い方

内蔵の NVMe / SATA ドライブの SMART とカーネルログを 5 分ごとに読み、最新の状態とアラートをファイルに出して、異常と変化を履歴に残す小さなコマンドです。systemd の timer から root で動かします。ネットワークは使いません。キオスク本体(`miharashi`)は無くても動きます。

**画面と操作パネルへの表示は、まだありません**(Phase 2 の予定)。いまは `storage-health.json`、履歴、journal を自分で見に行きます。要求は [PRD](prd.md)、設計は [設計書](design.md) にあります。

## 導入

`smartmontools`(`/usr/sbin/smartctl`)が必要です。

```sh
sudo apt install smartmontools jq        # jq は、この文書の例で使う
cargo build --release -p miharashi-storage-health
sudo systemd/install-storage-health.sh
```

導入スクリプトはバイナリを `/usr/local/bin` に、unit を `/etc/systemd/system` に置いて `daemon-reload` するだけです。有効化も起動もしません。`smartctl` が無ければ、何も置かずに止まります。

```sh
sudo miharashi-storage-health --dry-run                        # 試す。何も書かず、結果を表示する
sudo systemctl enable --now miharashi-storage-health.timer     # 有効化
```

`--dry-run` は unit の権限の制限を通りません。制限をかけた状態で読めるかは、有効化してから下の「確認」で確かめます。

## 確認

```sh
systemctl list-timers miharashi-storage-health.timer      # 次に動く時刻
sudo systemctl start miharashi-storage-health.service     # いますぐ 1 回収集する
systemctl status miharashi-storage-health.service         # 直前の結果(終わったあとは inactive が正常)
journalctl -u miharashi-storage-health                    # 新しいアラートと、読み書きの失敗
cat /run/miharashi-storage/storage-health.json            # 最新の状態(一般ユーザーで読める)
```

最初の収集では、いまのカウンタの値を覚えるだけで、増加のアラートは出しません。高温や SMART の不合格など、いま続いている異常は最初から出ます。journal に残っている過去のカーネルのエラーは、`backfill` の印を付けて履歴だけに入れます。

次のことを確かめてください。

- `devices` に、内蔵のドライブが全部ある。
- どのドライブの `state` も `read_failed` ではない(停止中の HDD は `standby`)。
- `collector.ok` が `true`。

## ファイル

| ファイル | 内容 | 権限 |
|---|---|---|
| `/run/miharashi-storage/storage-health.json` | 最新の状態と、いま知らせるべきアラート | 0644 |
| `/var/lib/miharashi-storage/storage-events.jsonl` | 異常と変化の履歴(追記のみ) | 0600 |
| `state.json`(上の 2 つのディレクトリ) | 次の収集に引き継ぐ前回値 | 0600 |
| `/run/miharashi-storage/lock` | 二重起動を防ぐロック | 0600 |

## `storage-health.json` の読み方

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

**まず `generated_at` を見ます。** `interval_secs` の 3 倍(15 分)より古ければ、監視が止まっています。ほかの項目がどうであれ、「正常」ではありません。ファイルが無いときも同じです。

`status` の値は次のとおりです。

| 値 | 意味 |
|---|---|
| `ok` | アラートが無く、収集にも失敗していない(停止中の HDD があっても `ok`) |
| `degraded` | アラートは無いが、収集の一部が失敗している。正常かどうか分からない |
| `warning` / `critical` | アラートがある(一番重いもの) |

アラートがあるときも、`collector.ok` は別に確かめます。`false` なら、`collector.errors` に理由が入ります。

| 符号 | 意味と、すること |
|---|---|
| `smart_read_failed` | 読めないドライブがある。`journalctl -u miharashi-storage-health` で理由を見る |
| `discover_failed` | `/sys/block` を読めない |
| `no_devices` | 監視対象のドライブが 1 台も見つからない |
| `journal_failed` | カーネルログを読めない |
| `journal_truncated` | ログが多く、1 回で読み切れなかった。残りは次の収集で読む |
| `history_write_failed` | 履歴に書けない。次の収集で書き直す。`/var/lib` の空きと、ルートが読み取り専用になっていないかを確かめる |
| `state_write_failed` | 前回値を保存できない。`/var/lib` と `/run` の空きを確かめる |
| `pending_dropped` | 履歴に書けない状態が続き、古い行を捨てた |

`devices` の `state` の値は次のとおりです。

| 値 | 意味 |
|---|---|
| `ok` | 今回読めた |
| `standby` | HDD が停止中。起こさず、前回の値を表示している(`read_at` が値を読んだ時刻) |
| `read_failed` | 読めなかった。値は前回のもの |
| `missing` | 以前は見えていたのに、今回は無い |

`serial_tail` はシリアルの末尾 4 文字です(8 文字未満のシリアルなら空)。`name`(`nvme0n1` など)は起動ごとに入れ替わることがあるので、ドライブは `model` と `serial_tail` で見分けます。

## 履歴の見方

履歴は root だけが読めます。1 行 1 件の JSON です。書き込みの途中で落ちると壊れた行が残ることがあるので、`jq -R 'fromjson?'` で読める行だけを拾います。

```sh
f=/var/lib/miharashi-storage/storage-events.jsonl

# 最後の 20 件
sudo tail -n 20 $f | jq -Rc 'fromjson? | {ts, severity, event, device, from, to, count}'

# 警告と重大だけ
sudo jq -Rc 'fromjson? | select(.severity != "info") | {ts, severity, event, device, from, to, detail}' $f

# 1 台ぶん(シリアルを指定)
sudo jq -Rc --arg s 'EXAMPLE-SERIAL-0001' 'fromjson? | select(.serial == $s)' $f

# event ごとの件数
sudo jq -R 'fromjson?' $f | jq -s 'unique_by(.id) | group_by(.event) | map({event: .[0].event, count: length})'
```

`ts` は起きた時刻(カーネルの行はその行の時刻)、`detected_at` は見つけた時刻です。書き直した行は同じ `id` で 2 行になることがあります。

info の行には、次のものがあります。

| event | 意味 |
|---|---|
| `baseline_created` / `device_added` | 最初の収集、または新しく見つけたドライブ。値を読めていれば、そのときの値が `metrics` にある |
| `counter_decreased` | カウンタが減った(`detail` が項目名)。次に増えたら、新しい発生として知らせる |
| `<event>_recovered` | 続いていた状態が終わった |
| `journal_gap` | 前回の続きのログが消えていて、読めない区間がある |
| `kernel_*`(info) | 内蔵ドライブに対応できない行(USB メモリを抜いたときなど)と、導入前の行 |

履歴にはシリアルの全体と、カーネルの行の原文(`detail`。プロセス名やパスを含むことがある)があります。公開の場所に、そのまま貼らないでください。

## アラートの種類

「増加」は検知から 7 日で消えます。「状態」は続いている間だけ出ます。同じ異常がまた起きれば、新しい `id` になります。アラートを閉じる(既読にする)方法は、まだありません。

重大が出たら、**まず大事なデータを別のディスクにコピーします**。

| event | 重さ | 種類 | 意味 | すること |
|---|---|---|---|---|
| `media_errors_increased` | 重大 | 増加 | NVMe が、データを正しく読み書きできなかった回数が増えた | バックアップ。続けて増えるなら交換 |
| `spare_decreased` | 警告 | 増加 | NVMe の予備領域が減った | 減り方を履歴で追い、交換を考え始める |
| `spare_low` | 重大 | 状態 | 予備領域がしきい値以下 | バックアップして交換 |
| `critical_warning` | 重大 | 状態 | NVMe 自身が重大な警告を出している | `sudo smartctl -a /dev/<名前>` で内容を確かめる。バックアップ |
| `smart_failed` | 重大 | 状態 | SMART の自己判定が不合格 | バックアップして交換 |
| `wear_high` | 警告(80% 以上)/ 重大(100% 以上) | 状態 | 寿命の消費(使用率)が大きい | 交換を計画する |
| `warning_temp_time_increased` | 警告 | 増加 | 警告温度を超えた時間が増えた(知らせるのは 6 時間に 1 回まで) | 通気とファン、ヒートシンクを見直す |
| `critical_temp_time_increased` | 警告 | 増加 | 危険温度を超えた時間が増えた(同上) | 早めに冷却を見直す |
| `temperature_high` | 警告 / 重大 | 状態 | 温度が高い。NVMe 70 / 80℃、HDD 45 / 55℃、SATA SSD 60 / 70℃ 以上。しきい値より 5℃ 下がると段が下がる | 冷却を見直す |
| `reallocated_increased` | 重大 | 増加 | SATA の代替処理済みのセクタが増えた | バックアップ。増え続けるなら交換 |
| `pending_increased` | 重大 | 増加 | 代替待ち(読めないかもしれない)セクタが増えた | バックアップして交換を考える |
| `uncorrectable_increased` | 重大 | 増加 | 回復できないセクタが増えた | バックアップして交換 |
| `crc_errors_increased` | 警告 | 増加 | SATA の転送エラーが増えた。配線の疑い | ケーブルと接続を確かめる、差し直す |
| `kernel_io_error` | 重大 | 増加 | カーネルが読み書きのエラーを記録した | 履歴の `detail` と SMART の値を確かめる。バックアップ |
| `kernel_fs_error` | 重大 | 増加 | ファイルシステム(ext4)のエラー | バックアップしてから、ファイルシステムを検査する |
| `kernel_link_reset` | 警告 | 増加 | ドライブとの接続がリセットされた | 繰り返すなら、ケーブルと電源を確かめる |
| `device_missing` | 重大 | 状態 | 見えていたドライブが 2 回続けて無い | 電源と接続を確かめる。自分で外したなら `forget` |
| `smart_read_failed` | 警告 | 状態 | 3 回続けて SMART を読めない | `journalctl -u miharashi-storage-health` で理由を見る |
| `state_lost` | 警告 | 増加 | 前回値が壊れていて、最初から取り直した | ディスクの異常が無いか、ほかのアラートとログを確かめる |

## ドライブを外したとき(`forget`)

ドライブを外す、または交換すると、`device_missing` が出続けます。外したドライブのシリアルを調べて、忘れさせます。新しいドライブは自動で見つかります。

```sh
sudo jq -r '.drives | to_entries[] | "\(.value.name) \(.value.state) \(.value.model) \(.key)"' /var/lib/miharashi-storage/state.json
sudo miharashi-storage-health forget 'EXAMPLE-SERIAL-0001'     # state が missing の行のシリアル
sudo systemctl start miharashi-storage-health.service          # storage-health.json に反映する
```

- 前回値と有効なアラートを消します。履歴は残ります。
- 収集が動いている間は終了コード 1 で何もしません。少し待って、もう一度実行します。
- 「片方の state にしか書けなかった」と出たら、空き容量などを直して、もう一度実行します。「知らない」と出たら、間に動いた収集が両方をそろえたあとなので、済んでいます。
- 外したドライブが上の一覧に無いときは、`/var/lib` に書けていないことがあります。`/run/miharashi-storage/state.json` でも同じように調べます。
- 付いたままのドライブを指定すると、次の収集で新しいドライブとして値を覚え直します。

## 一般ユーザーの `--dry-run`

`sudo` を付けずに `--dry-run` を実行すると、SMART を読めません。終了コードは 0 ですが、結果は実際の状態ではありません。

- どのドライブも `read_failed` になり、`collector.errors` に `smart_read_failed` が入ります。
- 導入後は、root しか読めない前回値を「壊れている」とみなすので、`state_lost` のアラートも出ます。実際に壊れているわけではなく、何も書き換えません。
- ユーザーが `adm` や `systemd-journal` のグループに入っていなければ、カーネルログはエラーも出ずに 0 行になります。

動作の確認には `sudo` を付けます。

## HDD の停止への影響の確かめ方

停止中の HDD は収集で起こしません(`-n standby` を付けて読み、カーネルの省電力で止まっているときは `smartctl` を起動しません)。ただし、回っている間に 5 分ごとに読むと、ドライブによっては停止までのタイマーが延びて、止まらなくなることがあります。HDD を自動で止める設定にしている場合は、次の手順で確かめます。

1. timer を止める: `sudo systemctl stop miharashi-storage-health.timer`
2. HDD を使わずに、停止までの時間より長く待つ。
3. 下のコマンドを 2 回続けて実行し、どちらも HDD の `state` が `standby` になることを確かめる(収集で起きていない)。
   ```sh
   sudo systemctl start miharashi-storage-health.service
   jq -c '.devices[] | {name, state, read_at}' /run/miharashi-storage/storage-health.json
   ```
4. timer を戻し(`sudo systemctl start miharashi-storage-health.timer`)、HDD を使っていた状態から、同じ時間より長く放置する。
5. そのあと 5 分以上待ち、`generated_at` が停止するはずの時刻より後の結果になってから見る。`state` が `standby` になれば影響はありません。`ok` のままなら、収集が停止を妨げていると考えられます。

手順 2 のあとで `standby` にならない場合は、もともと停止していないので、ドライブの設定を確かめます。`/sys/block/<名前>/device/power/runtime_status` の `suspended` はカーネルの省電力で止まっている状態です。ドライブ自身のタイマーで止まったときは `active` のままなので、`storage-health.json` の `state` で判断します。`hdparm -C` などの電源の確認は、ドライブを回すことがあるので使いません。

## 止め方と外し方

```sh
sudo systemctl disable --now miharashi-storage-health.timer     # 止める

sudo rm /etc/systemd/system/miharashi-storage-health.service \
        /etc/systemd/system/miharashi-storage-health.timer \
        /usr/local/bin/miharashi-storage-health                 # 外す
sudo systemctl daemon-reload
```

`/var/lib/miharashi-storage`(履歴と前回値)は残ります。要らなければ消します。`/run/miharashi-storage` は、再起動すると消えます。止めたあとに残った `storage-health.json` は古くなっていくので、`generated_at` で見分けます。

## 制約

- 画面と操作パネルへの表示は Phase 2、Home Assistant への送信とスマホ通知は Phase 3 の予定で、まだありません。
- 突然の故障は予知できません。バックアップの代わりにはなりません。
- 対象は内蔵の NVMe と SATA だけです。USB のドライブ、loop、仮想ディスクは見ません。
- 履歴は同じマシンの中にあります。OS の SSD が全損すると失われます。
- ルートが読み取り専用になると、履歴は書けません。unit 自体が起動できない場合は、`storage-health.json` が更新されなくなります。
- `/var/lib` に書けない間の履歴は `/run` に持つので、書けるようになる前に再起動すると失われます。`/var/lib` と `/run` の両方の前回値が書けない収集は、アラートを出しますが履歴に残しません。
- 収集の境目をまたいだカーネルの障害は、2 件になります。
- 履歴は自動で削除も分割もしません。
- smartd とは併用できます。smartd の設定と状態は読まず、変えません。
