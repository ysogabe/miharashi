//! SSD/HDD の健全性監視の入力側。設計は `docs/storage-health/design.md`。
//!
//! - `discover`: `/sys/block` から内蔵の NVMe / SATA ドライブを見つけて識別する
//! - `child`: 子プロセスを、大きさと期限の上限つきで実行する
//! - `smart`: `smartctl` を呼び、`standby` / `read_failed` / 値 に分ける
//! - `journal`: `journalctl` でカーネルログの続きを読み、ドライブごとにまとめる

pub mod child;
pub mod discover;
pub mod journal;
pub mod smart;

#[cfg(test)]
mod testutil;
