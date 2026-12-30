//! 次の収集に引き継ぐもの(`state.json`)。JSON との読み書きは手で書く。

use crate::discover::Kind;
use crate::journal::{BootMap, DeviceMap, DriveRef, Position};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;

const VERSION: u64 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    Info,
    Warning,
    Critical,
}

impl Severity {
    pub fn name(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warning => "warning",
            Self::Critical => "critical",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        [Self::Info, Self::Warning, Self::Critical]
            .into_iter()
            .find(|v| v.name() == s)
    }
}

/// `storage-health.json` のドライブの `state`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DriveState {
    #[default]
    Ok,
    Standby,
    ReadFailed,
    Missing,
}

impl DriveState {
    pub fn name(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Standby => "standby",
            Self::ReadFailed => "read_failed",
            Self::Missing => "missing",
        }
    }

    fn parse(s: &str) -> Self {
        [Self::Standby, Self::ReadFailed, Self::Missing]
            .into_iter()
            .find(|v| v.name() == s)
            .unwrap_or_default()
    }
}

/// ドライブごとの前回値と最後の状態。鍵はシリアル。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriveRecord {
    pub name: String,
    pub kind: Kind,
    pub model: String,
    pub rotational: bool,
    pub state: DriveState,
    /// 最後に値を読めた時刻(UNIX 秒)
    pub read_at: Option<i64>,
    pub smart_passed: Option<bool>,
    pub temperature_c: Option<i64>,
    /// 最後に読めた値
    pub metrics: BTreeMap<String, u64>,
    /// 増減を比べる前回値。知らせるのを抑えている間は `metrics` より古い
    pub baseline: BTreeMap<String, u64>,
    /// 高温の累計を最後に知らせた時刻(UNIX 秒)
    pub notified: BTreeMap<String, i64>,
    /// sysfs に続けて無かった回数
    pub missing: u64,
    /// 続けて読めなかった回数
    pub failures: u64,
}

impl DriveRecord {
    pub fn new(name: &str, kind: Kind) -> Self {
        Self {
            name: name.into(),
            kind,
            model: String::new(),
            rotational: false,
            state: DriveState::Ok,
            read_at: None,
            smart_passed: None,
            temperature_c: None,
            metrics: BTreeMap::new(),
            baseline: BTreeMap::new(),
            notified: BTreeMap::new(),
            missing: 0,
            failures: 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Alert {
    pub id: String,
    pub event: String,
    pub severity: Severity,
    /// ドライブに結びつかないもの(`state_lost`)は空
    pub serial: String,
    /// 検知したときの名前
    pub device: String,
    pub from: Option<i64>,
    pub to: Option<i64>,
    pub count: u64,
    /// 「状態」なら true。続いている間だけ残る
    pub ongoing: bool,
    pub detected_at: i64,
    pub first_at: i64,
    pub last_at: i64,
    /// 次の「増加」が `from` を引き継ぐか(間にカウンタが減ったら引き継がない)
    pub inherit: bool,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct State {
    /// 保存するたびに増える。`/var/lib` と `/run` の新しいほうを選ぶ
    pub seq: u64,
    /// id の通し番号
    pub last_id: u64,
    /// 最初に収集した時刻(UNIX マイクロ秒)。これより前のカーネルの行は backfill
    pub first_collect_us: Option<u64>,
    pub journal: Option<Position>,
    /// 直近 2 回の起動の対応表(古い順)
    pub boots: Vec<BootMap>,
    pub drives: BTreeMap<String, DriveRecord>,
    pub alerts: Vec<Alert>,
    /// まだ履歴に書けていない行
    pub pending: Vec<Value>,
}

impl State {
    /// ドライブの前回値と有効なアラートを消す。知らないシリアルなら false。
    pub fn forget(&mut self, serial: &str) -> bool {
        let known = self.drives.remove(serial).is_some();
        let before = self.alerts.len();
        self.alerts.retain(|a| a.serial != serial);
        for boot in &mut self.boots {
            boot.devices.retain(|_, d| d.serial != serial);
        }
        known || self.alerts.len() != before
    }

    pub fn to_json(&self) -> Value {
        let drives: Map<String, Value> = self
            .drives
            .iter()
            .map(|(serial, d)| (serial.clone(), drive_json(d)))
            .collect();
        let boots: Vec<Value> = self.boots.iter().map(boot_json).collect();
        let alerts: Vec<Value> = self.alerts.iter().map(alert_json).collect();
        json!({
            "version": VERSION,
            "seq": self.seq,
            "last_id": self.last_id,
            "first_collect_us": self.first_collect_us,
            "journal": self.journal.as_ref().map(|p| json!({"cursor": p.cursor, "last_us": p.last_us})),
            "boots": boots,
            "drives": drives,
            "alerts": alerts,
            "pending": self.pending,
        })
    }

    /// 版か通し番号が合わなければ `None`(壊れている)。
    pub fn from_json(v: &Value) -> Option<Self> {
        if v["version"].as_u64() != Some(VERSION) {
            return None;
        }
        let journal = v["journal"]["cursor"].as_str().map(|cursor| Position {
            cursor: cursor.into(),
            last_us: v["journal"]["last_us"].as_u64().unwrap_or(0),
        });
        Some(Self {
            seq: v["seq"].as_u64()?,
            last_id: v["last_id"].as_u64()?,
            first_collect_us: v["first_collect_us"].as_u64(),
            journal,
            boots: array(&v["boots"]).iter().filter_map(boot_from).collect(),
            drives: v["drives"]
                .as_object()?
                .iter()
                .filter_map(|(serial, d)| Some((serial.clone(), drive_from(d)?)))
                .collect(),
            alerts: array(&v["alerts"]).iter().filter_map(alert_from).collect(),
            pending: array(&v["pending"]).to_vec(),
        })
    }
}

fn array(v: &Value) -> &[Value] {
    v.as_array().map_or(&[], Vec::as_slice)
}

fn text(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_string()
}

fn boot_json(b: &BootMap) -> Value {
    let devices: Map<String, Value> = b
        .devices
        .iter()
        .map(|(key, d)| (key.clone(), json!({"serial": d.serial, "name": d.name})))
        .collect();
    json!({"boot_id": b.boot_id, "devices": devices})
}

fn boot_from(v: &Value) -> Option<BootMap> {
    let devices: DeviceMap = v["devices"]
        .as_object()?
        .iter()
        .map(|(key, d)| {
            let drive = DriveRef {
                serial: text(&d["serial"]),
                name: text(&d["name"]),
            };
            (key.clone(), drive)
        })
        .collect();
    Some(BootMap {
        boot_id: v["boot_id"].as_str()?.into(),
        devices,
    })
}

fn drive_json(d: &DriveRecord) -> Value {
    let kind = match d.kind {
        Kind::Nvme => "nvme",
        Kind::Sata => "sata",
    };
    json!({
        "name": d.name,
        "kind": kind,
        "model": d.model,
        "rotational": d.rotational,
        "state": d.state.name(),
        "read_at": d.read_at,
        "smart_passed": d.smart_passed,
        "temperature_c": d.temperature_c,
        "metrics": d.metrics,
        "baseline": d.baseline,
        "notified": d.notified,
        "missing": d.missing,
        "failures": d.failures,
    })
}

fn numbers<T>(v: &Value, get: impl Fn(&Value) -> Option<T>) -> BTreeMap<String, T> {
    v.as_object()
        .into_iter()
        .flatten()
        .filter_map(|(k, v)| Some((k.clone(), get(v)?)))
        .collect()
}

fn drive_from(v: &Value) -> Option<DriveRecord> {
    let kind = match v["kind"].as_str()? {
        "nvme" => Kind::Nvme,
        "sata" => Kind::Sata,
        _ => return None,
    };
    Some(DriveRecord {
        name: text(&v["name"]),
        kind,
        model: text(&v["model"]),
        rotational: v["rotational"].as_bool().unwrap_or(false),
        state: DriveState::parse(v["state"].as_str().unwrap_or_default()),
        read_at: v["read_at"].as_i64(),
        smart_passed: v["smart_passed"].as_bool(),
        temperature_c: v["temperature_c"].as_i64(),
        metrics: numbers(&v["metrics"], Value::as_u64),
        baseline: numbers(&v["baseline"], Value::as_u64),
        notified: numbers(&v["notified"], Value::as_i64),
        missing: v["missing"].as_u64().unwrap_or(0),
        failures: v["failures"].as_u64().unwrap_or(0),
    })
}

fn alert_json(a: &Alert) -> Value {
    json!({
        "id": a.id,
        "event": a.event,
        "severity": a.severity.name(),
        "serial": a.serial,
        "device": a.device,
        "from": a.from,
        "to": a.to,
        "count": a.count,
        "ongoing": a.ongoing,
        "detected_at": a.detected_at,
        "first_at": a.first_at,
        "last_at": a.last_at,
        "inherit": a.inherit,
    })
}

fn alert_from(v: &Value) -> Option<Alert> {
    Some(Alert {
        id: v["id"].as_str()?.into(),
        event: v["event"].as_str()?.into(),
        severity: Severity::parse(v["severity"].as_str()?)?,
        serial: text(&v["serial"]),
        device: text(&v["device"]),
        from: v["from"].as_i64(),
        to: v["to"].as_i64(),
        count: v["count"].as_u64().unwrap_or(1),
        ongoing: v["ongoing"].as_bool()?,
        detected_at: v["detected_at"].as_i64()?,
        first_at: v["first_at"].as_i64().unwrap_or(0),
        last_at: v["last_at"].as_i64().unwrap_or(0),
        inherit: v["inherit"].as_bool().unwrap_or(true),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_through_json() {
        let mut drive = DriveRecord::new("nvme0n1", Kind::Nvme);
        drive.state = DriveState::ReadFailed;
        drive.smart_passed = Some(false);
        drive.temperature_c = Some(-3);
        drive.metrics.insert("media_errors".into(), 4);
        drive.baseline.insert("media_errors".into(), 4);
        drive.notified.insert("warning_temp_time".into(), 100);
        drive.missing = 1;
        drive.failures = 2;
        let state = State {
            seq: 3,
            last_id: 9,
            first_collect_us: Some(5),
            journal: Some(Position {
                cursor: "c1".into(),
                last_us: 7,
            }),
            boots: vec![BootMap {
                boot_id: "abc".into(),
                devices: [(
                    "sda".to_string(),
                    DriveRef {
                        serial: "FAKESATA0001".into(),
                        name: "sda".into(),
                    },
                )]
                .into(),
            }],
            drives: [("FAKENVME0001".to_string(), drive)].into(),
            alerts: vec![Alert {
                id: "sh-1-9".into(),
                event: "wear_high".into(),
                severity: Severity::Warning,
                serial: "FAKENVME0001".into(),
                device: "nvme0n1".into(),
                from: None,
                to: Some(81),
                count: 1,
                ongoing: true,
                detected_at: 1,
                first_at: 1,
                last_at: 2,
                inherit: false,
            }],
            pending: vec![json!({"id": "sh-1-9"})],
        };
        let text = state.to_json().to_string();
        let back = State::from_json(&serde_json::from_str(&text).unwrap()).unwrap();
        assert_eq!(back, state);
        assert_eq!(State::from_json(&json!({"version": 2, "seq": 1})), None);
        assert_eq!(State::from_json(&json!([])), None);
    }
}
