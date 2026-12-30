//! `storage-health.json`(一般ユーザーが読む)を組み立てる。カーネルの行の原文とシリアルの全体は
//! 入れない。

use crate::discover::Kind;
use crate::judge::rfc3339;
use crate::state::{Alert, DriveRecord, DriveState, Severity, State};
use chrono::{DateTime, FixedOffset};
use serde_json::{Value, json};

const SCHEMA_VERSION: u64 = 1;
/// 出すシリアルは末尾の何文字か。
const SERIAL_TAIL: usize = 4;
/// これより短いシリアルは、末尾も出さない(全体が分かってしまうため)。
const SERIAL_MIN: usize = 8;

/// `noserial:<名前>` と短いシリアルは空。
fn serial_tail(serial: &str) -> String {
    let len = serial.chars().count();
    if serial.starts_with("noserial:") || len < SERIAL_MIN {
        return String::new();
    }
    serial.chars().skip(len - SERIAL_TAIL).collect()
}

/// event・デバイス名・数値から作る固定の文。
pub fn title_detail(alert: &Alert, device: &str) -> (String, String) {
    let number = |v: Option<i64>| v.map_or("?".to_string(), |v| v.to_string());
    let (from, to) = (number(alert.from), number(alert.to));
    let change = format!("{from} → {to}");
    let log = format!("カーネルログに {} 件", alert.count);
    let (title, detail) = match alert.event.as_str() {
        "media_errors_increased" => ("のメディアエラーが増えました", change),
        "spare_decreased" => ("の予備領域が減りました", format!("{from}% → {to}%")),
        "spare_low" => ("の予備領域がしきい値以下です", format!("残り {to}%")),
        "critical_warning" => (
            "が重大な警告を出しています",
            format!("critical_warning = {to}"),
        ),
        "smart_failed" => (
            "の SMART の自己判定が不合格です",
            "交換を検討してください".into(),
        ),
        "wear_high" => ("の寿命の消費が大きくなっています", format!("使用率 {to}%")),
        "warning_temp_time_increased" => (
            "が警告温度を超えた時間が増えました",
            format!("累計 {from} 分 → {to} 分"),
        ),
        "critical_temp_time_increased" => (
            "が危険温度を超えた時間が増えました",
            format!("累計 {from} 分 → {to} 分"),
        ),
        "reallocated_increased" => ("の代替処理済みのセクタが増えました", change),
        "pending_increased" => ("の代替待ちのセクタが増えました", change),
        "uncorrectable_increased" => ("の回復できないセクタが増えました", change),
        "crc_errors_increased" => (
            "の転送エラーが増えました",
            format!("{change}(配線を確認してください)"),
        ),
        "temperature_high" => ("の温度が高くなっています", format!("{to}℃")),
        "kernel_io_error" => ("で読み書きのエラーが起きました", log),
        "kernel_fs_error" => ("のファイルシステムでエラーが起きました", log),
        "kernel_link_reset" => ("の接続がリセットされました", log),
        "device_missing" => ("が見つかりません", "接続を確認してください".into()),
        "smart_read_failed" => (
            "の SMART を読めません",
            "続けて読み取りに失敗しています".into(),
        ),
        "state_lost" => {
            return (
                "ストレージの監視の記録が壊れていました".into(),
                "前回値を初回から取り直しました".into(),
            );
        }
        _ => ("で異常がありました", String::new()),
    };
    (format!("{device} {title}"), detail)
}

fn alert_json(state: &State, a: &Alert, offset: FixedOffset) -> Value {
    // 名前は起動ごとに入れ替わりうるので、今の名前を使う
    let device = state.drives.get(&a.serial).map_or(&a.device, |d| &d.name);
    let (title, detail) = title_detail(a, device);
    let mut out = json!({
        "id": a.id,
        "event": a.event,
        "severity": a.severity.name(),
        "device": device,
        "count": a.count,
        "ongoing": a.ongoing,
        "detected_at": rfc3339(a.detected_at, offset),
        "first_at": rfc3339(a.first_at, offset),
        "last_at": rfc3339(a.last_at, offset),
        "title": title,
        "detail": detail,
    });
    for (key, value) in [("from", a.from), ("to", a.to)] {
        if let Some(v) = value {
            out[key] = v.into();
        }
    }
    out
}

fn device_json(serial: &str, d: &DriveRecord, offset: FixedOffset) -> Value {
    let kind = match d.kind {
        Kind::Nvme => "nvme",
        Kind::Sata => "sata",
    };
    json!({
        "name": d.name,
        "kind": kind,
        "model": d.model,
        "serial_tail": serial_tail(serial),
        "state": d.state.name(),
        "read_at": d.read_at.map(|t| rfc3339(t, offset)),
        "smart_passed": d.smart_passed,
        "temperature_c": d.temperature_c,
        "metrics": d.metrics,
    })
}

pub fn health(
    state: &State,
    errors: &[&str],
    interval_secs: u64,
    now: DateTime<FixedOffset>,
) -> Value {
    let offset = *now.offset();
    let worst = state.alerts.iter().map(|a| a.severity).max();
    let unread = state
        .drives
        .values()
        .any(|d| d.state == DriveState::ReadFailed);
    let status = match worst {
        Some(s) if s > Severity::Info => s.name(),
        _ if !errors.is_empty() || unread => "degraded",
        _ => "ok",
    };
    let mut devices: Vec<_> = state.drives.iter().collect();
    devices.sort_by(|a, b| a.1.name.cmp(&b.1.name));
    let devices: Vec<Value> = devices
        .into_iter()
        .map(|(serial, d)| device_json(serial, d, offset))
        .collect();
    let alerts: Vec<Value> = state
        .alerts
        .iter()
        .map(|a| alert_json(state, a, offset))
        .collect();
    json!({
        "schema_version": SCHEMA_VERSION,
        "generated_at": rfc3339(now.timestamp(), offset),
        "interval_secs": interval_secs,
        "status": status,
        "collector": {
            "version": env!("CARGO_PKG_VERSION"),
            "ok": errors.is_empty(),
            "errors": errors,
        },
        "devices": devices,
        "alerts": alerts,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serial_tail_is_empty_for_short_serials() {
        assert_eq!(serial_tail("FAKE0001"), "0001");
        assert_eq!(serial_tail("FAKENVME0042"), "0042");
        assert_eq!(serial_tail("FAKE001"), "");
        assert_eq!(serial_tail(""), "");
        assert_eq!(serial_tail("noserial:nvme0n1"), "");
    }
}
