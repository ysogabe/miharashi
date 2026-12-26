#!/bin/sh
# miharashi-storage-health(SSD / HDD の健全性監視)を導入する(root で実行)。
# バイナリと unit を置いて daemon-reload するだけ。有効化も起動もしない(方法は最後に表示する)。
# 使い方: sudo systemd/install-storage-health.sh
set -eu
cd "$(dirname "$0")/.."
[ "$#" -eq 0 ] || { echo "使い方: $0(引数はありません)" >&2; exit 1; }
[ "$(id -u)" -eq 0 ] || { echo "root で実行してください(sudo $0)" >&2; exit 1; }
[ -x /usr/sbin/smartctl ] || { echo "/usr/sbin/smartctl がありません。smartmontools を先に入れてください(apt install smartmontools)" >&2; exit 1; }
BIN=target/release/miharashi-storage-health
[ -x "$BIN" ] || { echo "$BIN がありません。cargo build --release -p miharashi-storage-health を先に実行してください" >&2; exit 1; }
BINDIR=/usr/local/bin

install -m 0755 "$BIN" "$BINDIR/miharashi-storage-health"
for unit in miharashi-storage-health.service miharashi-storage-health.timer; do
    sed -e "s|@BINDIR@|$BINDIR|" "systemd/$unit" > "/etc/systemd/system/$unit"
    chmod 0644 "/etc/systemd/system/$unit"
done
systemctl daemon-reload
echo "導入しました(有効化も起動もしていません)。"
# dash の echo は \ を解釈するので、コマンドの表示は printf で行う
printf '%s\n' \
    "1. 試す(何も書かず、結果を表示する): sudo $BINDIR/miharashi-storage-health --dry-run" \
    "2. 有効化(5 分ごとに収集する): sudo systemctl enable --now miharashi-storage-health.timer" \
    "3. 確認:" \
    "     systemctl list-timers miharashi-storage-health.timer" \
    "     journalctl -u miharashi-storage-health" \
    "     cat /run/miharashi-storage/storage-health.json" \
    "4. 止める: sudo systemctl disable --now miharashi-storage-health.timer" \
    "   外す(履歴の /var/lib/miharashi-storage は残る):" \
    "     sudo rm /etc/systemd/system/miharashi-storage-health.service /etc/systemd/system/miharashi-storage-health.timer $BINDIR/miharashi-storage-health" \
    "     sudo systemctl daemon-reload" \
    "詳しくは docs/storage-health/USAGE.md"
