//! `smartctl` の読み取り。引数はコードで固定し、デバイス名は `discover` の形だけを通す
//! (root で `CAP_SYS_ADMIN` / `CAP_SYS_RAWIO` を持つため、外からコマンドを変えられないようにする)。

use crate::child::{self, ChildError};
use crate::discover::{Drive, Kind, kind_of_name};
use serde_json::Value;
use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

pub const DEFAULT_SMARTCTL: &str = "/usr/sbin/smartctl";
/// 出力の大きさの上限。
pub const MAX_OUTPUT: usize = 1024 * 1024;
/// 1 台の期限。
pub const DRIVE_TIMEOUT: Duration = Duration::from_secs(20);
/// 全台の期限。超えたら残りは `read_failed`。
pub const TOTAL_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SmartResult {
    /// HDD が停止中(起こしていない)。前回の値を残し、何も判定しない
    Standby,
    ReadFailed(ReadFailure),
    Values(SmartValues),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadFailure {
    /// デバイス名の形が違う(実行していない)
    BadName,
    Spawn(io::ErrorKind),
    Timeout,
    TooLarge,
    Io(io::ErrorKind),
    /// 全体の期限が切れた(実行していない)
    Deadline,
    /// シグナルで終わった
    Signal,
    /// 終了コードの bit 0〜2 が立っている
    ExitStatus(i32),
    BadJson,
    /// `smart_status.passed` か必須の値が無い
    MissingField(&'static str),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SmartValues {
    pub smart_passed: bool,
    pub temperature_c: Option<i64>,
    pub metrics: Metrics,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Metrics {
    Nvme(NvmeMetrics),
    Sata(SataMetrics),
}

/// `nvme_smart_health_information_log`。必須でない値は欠けてよい。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NvmeMetrics {
    pub media_errors: u64,
    pub critical_warning: u64,
    pub available_spare: Option<u64>,
    pub available_spare_threshold: Option<u64>,
    pub percentage_used: Option<u64>,
    /// 判定には使わない(未対応のコマンドでも増える)
    pub num_err_log_entries: Option<u64>,
    pub warning_temp_time: Option<u64>,
    pub critical_comp_time: Option<u64>,
}

/// SMART の属性の生の値。属性を持たないドライブは `None`。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SataMetrics {
    /// 属性 5
    pub reallocated: Option<u64>,
    /// 属性 197
    pub pending: Option<u64>,
    /// 属性 198
    pub uncorrectable: Option<u64>,
    /// 属性 199
    pub crc_errors: Option<u64>,
}

/// `smartctl` の引数。名前の形が種類に合わなければ `None`。
pub fn args(kind: Kind, name: &str) -> Option<Vec<String>> {
    if kind_of_name(name) != Some(kind) {
        return None;
    }
    let fixed: &[&str] = match kind {
        Kind::Nvme => &["-j", "-i", "-H", "-A"],
        // -d ata は、種別の自動判定で HDD を起こさないため。5 は電源の状態を確かめられないとき
        Kind::Sata => &["-d", "ata", "-j", "-i", "-H", "-A", "-n", "standby,3,5"],
    };
    let mut out: Vec<String> = fixed.iter().map(|s| s.to_string()).collect();
    out.push(format!("/dev/{name}"));
    Some(out)
}

/// 終了コードと出力を分類する。
pub fn classify(kind: Kind, code: Option<i32>, stdout: &[u8]) -> SmartResult {
    use SmartResult::ReadFailed;
    let Some(code) = code else {
        return ReadFailed(ReadFailure::Signal);
    };
    let json: Option<Value> = serde_json::from_slice(stdout).ok().filter(Value::is_object);
    if kind == Kind::Sata
        && code == 3
        && json
            .as_ref()
            .is_some_and(|j| j.get("smart_status").is_none())
    {
        return SmartResult::Standby;
    }
    // bit 0〜2 は読み取りの失敗。bit 3〜7 は判定の結果なので失敗にしない
    if code & 0b111 != 0 {
        return ReadFailed(ReadFailure::ExitStatus(code));
    }
    let Some(json) = json else {
        return ReadFailed(ReadFailure::BadJson);
    };
    match values(kind, &json) {
        Ok(v) => SmartResult::Values(v),
        Err(field) => ReadFailed(ReadFailure::MissingField(field)),
    }
}

fn values(kind: Kind, json: &Value) -> Result<SmartValues, &'static str> {
    let smart_passed = json["smart_status"]["passed"]
        .as_bool()
        .ok_or("smart_status.passed")?;
    let metrics = match kind {
        Kind::Nvme => {
            let log = &json["nvme_smart_health_information_log"];
            let get = |key: &str| log[key].as_u64();
            Metrics::Nvme(NvmeMetrics {
                media_errors: get("media_errors").ok_or("media_errors")?,
                critical_warning: get("critical_warning").ok_or("critical_warning")?,
                available_spare: get("available_spare"),
                available_spare_threshold: get("available_spare_threshold"),
                percentage_used: get("percentage_used"),
                num_err_log_entries: get("num_err_log_entries"),
                warning_temp_time: get("warning_temp_time"),
                critical_comp_time: get("critical_comp_time"),
            })
        }
        Kind::Sata => {
            let table = json["ata_smart_attributes"]["table"]
                .as_array()
                .filter(|t| !t.is_empty())
                .ok_or("ata_smart_attributes.table")?;
            let raw = |id: u64| {
                table
                    .iter()
                    .find(|a| a["id"].as_u64() == Some(id))
                    .and_then(|a| a["raw"]["value"].as_u64())
            };
            Metrics::Sata(SataMetrics {
                reallocated: raw(5),
                pending: raw(197),
                uncorrectable: raw(198),
                crc_errors: raw(199),
            })
        }
    };
    Ok(SmartValues {
        smart_passed,
        temperature_c: json["temperature"]["current"].as_i64(),
        metrics,
    })
}

fn suspended(runtime_status: &Path) -> bool {
    std::fs::read_to_string(runtime_status).is_ok_and(|s| s.trim() == "suspended")
}

/// 1 台を読む。
pub fn read(smartctl: &Path, drive: &Drive, timeout: Duration) -> SmartResult {
    use SmartResult::ReadFailed;
    // 電源の確認だけでも、カーネルの省電力で止まった HDD が回り始めるので、smartctl を起動しない
    if drive.power_status.as_deref().is_some_and(suspended) {
        return SmartResult::Standby;
    }
    let Some(args) = args(drive.kind, &drive.name) else {
        return ReadFailed(ReadFailure::BadName);
    };
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match child::capture(smartctl, &args, MAX_OUTPUT, timeout) {
        Ok(out) => classify(drive.kind, out.code, &out.stdout),
        Err(e) => ReadFailed(match e {
            ChildError::Spawn(k) => ReadFailure::Spawn(k),
            ChildError::Timeout => ReadFailure::Timeout,
            ChildError::TooLarge => ReadFailure::TooLarge,
            ChildError::Io(k) => ReadFailure::Io(k),
        }),
    }
}

/// 全台を順に読む。結果は `drives` と同じ並び。`total` を超えたら、残りは `Deadline`。
pub fn read_all(
    smartctl: &Path,
    drives: &[Drive],
    per_drive: Duration,
    total: Duration,
) -> Vec<SmartResult> {
    let start = Instant::now();
    drives
        .iter()
        .map(|d| {
            let left = total.saturating_sub(start.elapsed());
            if left.is_zero() {
                SmartResult::ReadFailed(ReadFailure::Deadline)
            } else {
                read(smartctl, d, per_drive.min(left))
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil;
    use serde_json::json;

    fn nvme_json() -> Value {
        json!({
            "smartctl": {"exit_status": 0},
            "smart_status": {"passed": true},
            "temperature": {"current": 41},
            "nvme_smart_health_information_log": {
                "critical_warning": 0, "temperature": 41, "available_spare": 100,
                "available_spare_threshold": 10, "percentage_used": 3, "media_errors": 4,
                "num_err_log_entries": 7, "warning_temp_time": 1, "critical_comp_time": 0
            }
        })
    }

    fn sata_json() -> Value {
        let attr = |id: u64, name: &str, value: u64| json!({"id": id, "name": name, "raw": {"value": value, "string": value.to_string()}});
        json!({
            "smartctl": {"exit_status": 0},
            "smart_status": {"passed": true},
            "temperature": {"current": 33},
            "ata_smart_attributes": {"table": [
                attr(5, "Reallocated_Sector_Ct", 1),
                attr(197, "Current_Pending_Sector", 2),
                attr(198, "Offline_Uncorrectable", 3),
                attr(199, "UDMA_CRC_Error_Count", 4),
            ]}
        })
    }

    fn standby_json() -> Value {
        json!({"smartctl": {"exit_status": 3, "messages": [
            {"string": "Device is in STANDBY mode, exit(3)", "severity": "information"}
        ]}})
    }

    fn run(kind: Kind, code: i32, json: &Value) -> SmartResult {
        classify(kind, Some(code), json.to_string().as_bytes())
    }

    fn failed(f: ReadFailure) -> SmartResult {
        SmartResult::ReadFailed(f)
    }

    #[test]
    fn nvme_values() {
        let want = SmartResult::Values(SmartValues {
            smart_passed: true,
            temperature_c: Some(41),
            metrics: Metrics::Nvme(NvmeMetrics {
                media_errors: 4,
                critical_warning: 0,
                available_spare: Some(100),
                available_spare_threshold: Some(10),
                percentage_used: Some(3),
                num_err_log_entries: Some(7),
                warning_temp_time: Some(1),
                critical_comp_time: Some(0),
            }),
        });
        assert_eq!(run(Kind::Nvme, 0, &nvme_json()), want);
        // bit 3〜7 は判定の結果なので、値を使う
        for code in [8, 64, 0xf8] {
            assert_eq!(run(Kind::Nvme, code, &nvme_json()), want);
        }
    }

    #[test]
    fn sata_values() {
        assert_eq!(
            run(Kind::Sata, 0, &sata_json()),
            SmartResult::Values(SmartValues {
                smart_passed: true,
                temperature_c: Some(33),
                metrics: Metrics::Sata(SataMetrics {
                    reallocated: Some(1),
                    pending: Some(2),
                    uncorrectable: Some(3),
                    crc_errors: Some(4),
                }),
            })
        );
    }

    #[test]
    fn standby_is_only_sata_exit_3_without_status() {
        assert_eq!(run(Kind::Sata, 3, &standby_json()), SmartResult::Standby);
        assert_eq!(
            run(Kind::Sata, 3, &sata_json()),
            failed(ReadFailure::ExitStatus(3))
        );
        assert_eq!(
            run(Kind::Nvme, 3, &standby_json()),
            failed(ReadFailure::ExitStatus(3))
        );
        assert_eq!(
            classify(Kind::Sata, Some(3), b"garbage"),
            failed(ReadFailure::ExitStatus(3))
        );
        for code in [1, 2, 4, 5, 7, 11] {
            assert_eq!(
                run(Kind::Sata, code, &standby_json()),
                failed(ReadFailure::ExitStatus(code))
            );
        }
    }

    #[test]
    fn exit_zero_without_required_values_is_a_failure() {
        // 権限が足りない SATA は、終了コード 0 のまま passed が出ない
        let mut j = sata_json();
        j.as_object_mut().unwrap().remove("smart_status");
        assert_eq!(
            run(Kind::Sata, 0, &j),
            failed(ReadFailure::MissingField("smart_status.passed"))
        );
        let mut j = sata_json();
        j["ata_smart_attributes"]["table"] = json!([]);
        assert_eq!(
            run(Kind::Sata, 0, &j),
            failed(ReadFailure::MissingField("ata_smart_attributes.table"))
        );
        for key in ["media_errors", "critical_warning"] {
            let mut j = nvme_json();
            j["nvme_smart_health_information_log"]
                .as_object_mut()
                .unwrap()
                .remove(key);
            assert_eq!(
                run(Kind::Nvme, 0, &j),
                failed(ReadFailure::MissingField(key))
            );
        }
        assert_eq!(
            classify(Kind::Nvme, Some(0), b"{\"smart_status\":"),
            failed(ReadFailure::BadJson)
        );
        assert_eq!(
            classify(Kind::Nvme, None, b"{}"),
            failed(ReadFailure::Signal)
        );
    }

    #[test]
    fn optional_values_may_be_missing() {
        let j = json!({
            "smart_status": {"passed": false},
            "nvme_smart_health_information_log": {"media_errors": 0, "critical_warning": 1}
        });
        assert_eq!(
            run(Kind::Nvme, 8, &j),
            SmartResult::Values(SmartValues {
                smart_passed: false,
                temperature_c: None,
                metrics: Metrics::Nvme(NvmeMetrics {
                    critical_warning: 1,
                    ..Default::default()
                }),
            })
        );
    }

    fn drive(kind: Kind, name: &str) -> Drive {
        Drive {
            name: name.into(),
            kind,
            serial: "FAKE0001".into(),
            model: String::new(),
            rotational: kind == Kind::Sata,
            controller: None,
            ata_port: None,
            power_status: None,
        }
    }

    #[test]
    fn arguments_are_fixed() {
        assert_eq!(
            args(Kind::Nvme, "nvme0n1").unwrap().join(" "),
            "-j -i -H -A /dev/nvme0n1"
        );
        assert_eq!(
            args(Kind::Sata, "sda").unwrap().join(" "),
            "-d ata -j -i -H -A -n standby,3,5 /dev/sda"
        );
        assert_eq!(args(Kind::Sata, "sda --set=x"), None);
        assert_eq!(args(Kind::Sata, "nvme0n1"), None);
        let got = read(
            Path::new("/nonexistent"),
            &drive(Kind::Sata, "../x"),
            DRIVE_TIMEOUT,
        );
        assert_eq!(got, failed(ReadFailure::BadName));
    }

    #[test]
    fn suspended_sata_does_not_run_smartctl() {
        let dir = testutil::dir("suspended");
        let ran = dir.join("ran");
        let fake = testutil::script(
            &dir,
            "smartctl",
            &format!("echo x >> {}; echo '{}'", ran.display(), sata_json()),
        );
        let status = dir.join("runtime_status");
        let mut d = drive(Kind::Sata, "sda");
        d.power_status = Some(status.clone());
        std::fs::write(&status, "suspended\n").unwrap();
        assert_eq!(read(&fake, &d, DRIVE_TIMEOUT), SmartResult::Standby);
        assert!(!ran.exists());
        // 動いていれば読む
        std::fs::write(&status, "active\n").unwrap();
        assert!(matches!(
            read(&fake, &d, DRIVE_TIMEOUT),
            SmartResult::Values(_)
        ));
        assert!(ran.exists());
    }

    #[test]
    fn one_hung_drive_does_not_stop_the_next() {
        let dir = testutil::dir("smart");
        let fake = testutil::script(
            &dir,
            "smartctl",
            &format!(
                "case \"$*\" in\n\
                 *nvme0n1) exec /bin/sleep 5 ;;\n\
                 *sda) echo '{}'; exit 3 ;;\n\
                 *) echo '{}' ;;\n\
                 esac",
                standby_json(),
                nvme_json()
            ),
        );
        let drives = [
            drive(Kind::Nvme, "nvme0n1"),
            drive(Kind::Nvme, "nvme1n1"),
            drive(Kind::Sata, "sda"),
        ];
        let got = read_all(&fake, &drives, Duration::from_secs(2), TOTAL_TIMEOUT);
        assert_eq!(got[0], failed(ReadFailure::Timeout));
        assert!(matches!(got[1], SmartResult::Values(_)));
        assert_eq!(got[2], SmartResult::Standby);

        // 全体の期限が切れたら、残りは実行しない
        let got = read_all(&fake, &drives, DRIVE_TIMEOUT, Duration::from_millis(300));
        assert_eq!(got[0], failed(ReadFailure::Timeout));
        assert_eq!(got[1], failed(ReadFailure::Deadline));
        assert_eq!(got[2], failed(ReadFailure::Deadline));
    }
}
