//! SSD/HDD の健全性監視。設計は `docs/storage-health/design.md`。
//!
//! - `discover`: `/sys/block` から内蔵の NVMe / SATA ドライブを見つけて識別する
//! - `child`: 子プロセスを、大きさと期限の上限つきで実行する
//! - `smart`: `smartctl` を呼び、`standby` / `read_failed` / 値 に分ける
//! - `journal`: `journalctl` でカーネルログの続きを読み、ドライブごとにまとめる
//! - `judge`: 前の state と今回の観測から、アラートと履歴の行を決める
//! - `state` / `store`: 引き継ぐ値と、ファイルの読み書き
//! - `report`: `storage-health.json`
//! - `collect` / `cli`: 1 回の収集とコマンド

pub mod child;
pub mod cli;
pub mod collect;
pub mod discover;
pub mod journal;
pub mod judge;
pub mod report;
pub mod smart;
pub mod state;
pub mod store;

#[cfg(test)]
mod testutil;
