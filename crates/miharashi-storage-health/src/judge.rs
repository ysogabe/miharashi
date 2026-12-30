//! 判定。前の state・今回の観測・今の時刻を受けて、次の state を返す純粋な関数。
//! 設計の「判定」と「アラートの寿命と id」。

use crate::discover::{Drive, Kind};
use crate::journal::{KernelEvent, KernelEventKind};
use crate::smart::{Metrics, SmartResult, SmartValues};
use crate::state::{Alert, DriveRecord, DriveState, Severity, State};
use chrono::{DateTime, FixedOffset, SecondsFormat};
use serde_json::{Map, Value};

/// 「増加」のアラートが残る時間。検知した時刻から数える。
pub const ALERT_LIFETIME_SECS: i64 = 7 * 24 * 60 * 60;
/// 高温の累計の知らせを抑える時間。
const TEMP_TIME_INTERVAL_SECS: i64 = 6 * 60 * 60;
/// 温度の段を下げるときの幅。
const TEMP_HYSTERESIS_C: i64 = 5;
/// 続けて無かったら `device_missing`。
const MISSING_CYCLES: u64 = 2;
/// 続けて読めなかったら `smart_read_failed`。
const FAILED_CYCLES: u64 = 3;
/// 履歴に書けていない行の上限。
pub const MAX_PENDING: usize = 1000;

/// 今回の観測。
#[derive(Debug, Clone, Copy)]
pub struct Observation<'a> {
    /// ドライブと SMART の結果。`None` は sysfs の列挙の失敗(欠落に数えない)
    pub drives: Option<&'a [(Drive, SmartResult)]>,
    pub kernel: &'a [KernelEvent],
    pub journal_gap: bool,
    /// 前回値が壊れていた
    pub state_lost: bool,
}

#[derive(Debug)]
pub struct Judged {
    pub state: State,
    /// この周期に新しい id が付いたアラート
    pub new_alerts: Vec<Alert>,
    /// 上限を超えて捨てた、履歴に書けていない行の数
    pub dropped: usize,
}

/// カウンタの比べ方。
struct Counter {
    metric: &'static str,
    event: &'static str,
    severity: Severity,
    /// 減るのが異常(予備領域)
    falling: bool,
    /// 知らせる間隔をあける
    throttled: bool,
}

const fn counter(metric: &'static str, event: &'static str, severity: Severity) -> Counter {
    Counter {
        metric,
        event,
        severity,
        falling: false,
        throttled: false,
    }
}

const COUNTERS: [Counter; 8] = [
    counter("media_errors", "media_errors_increased", Severity::Critical),
    Counter {
        falling: true,
        ..counter("available_spare", "spare_decreased", Severity::Warning)
    },
    Counter {
        throttled: true,
        ..counter(
            "warning_temp_time",
            "warning_temp_time_increased",
            Severity::Warning,
        )
    },
    Counter {
        throttled: true,
        ..counter(
            "critical_comp_time",
            "critical_temp_time_increased",
            Severity::Warning,
        )
    },
    counter("reallocated", "reallocated_increased", Severity::Critical),
    counter("pending", "pending_increased", Severity::Critical),
    counter(
        "uncorrectable",
        "uncorrectable_increased",
        Severity::Critical,
    ),
    counter("crc_errors", "crc_errors_increased", Severity::Warning),
];

pub fn rfc3339(secs: i64, offset: FixedOffset) -> String {
    DateTime::from_timestamp(secs, 0)
        .unwrap_or_default()
        .with_timezone(&offset)
        .to_rfc3339_opts(SecondsFormat::Secs, false)
}

fn signed(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

fn metrics_of(values: &SmartValues) -> Vec<(&'static str, Option<u64>)> {
    match &values.metrics {
        Metrics::Nvme(m) => vec![
            ("media_errors", Some(m.media_errors)),
            ("critical_warning", Some(m.critical_warning)),
            ("available_spare", m.available_spare),
            ("available_spare_threshold", m.available_spare_threshold),
            ("percentage_used", m.percentage_used),
            ("num_err_log_entries", m.num_err_log_entries),
            ("warning_temp_time", m.warning_temp_time),
            ("critical_comp_time", m.critical_comp_time),
        ],
        Metrics::Sata(m) => vec![
            ("reallocated", m.reallocated),
            ("pending", m.pending),
            ("uncorrectable", m.uncorrectable),
            ("crc_errors", m.crc_errors),
        ],
    }
}

/// 温度の段。上がるときはしきい値で、下がるときは「しきい値 − 5℃」以下で変える。
fn temperature_level(rec: &DriveRecord, temp: i64, before: Option<Severity>) -> Option<Severity> {
    let (warning, critical) = match (rec.kind, rec.rotational) {
        (Kind::Nvme, _) => (70, 80),
        (Kind::Sata, true) => (45, 55),
        (Kind::Sata, false) => (60, 70),
    };
    let held = |level: Severity, threshold: i64| {
        temp >= threshold || (before >= Some(level) && temp > threshold - TEMP_HYSTERESIS_C)
    };
    if held(Severity::Critical, critical) {
        Some(Severity::Critical)
    } else if held(Severity::Warning, warning) {
        Some(Severity::Warning)
    } else {
        None
    }
}

struct Judge {
    state: State,
    now: i64,
    offset: FixedOffset,
    new_alerts: Vec<Alert>,
}

impl Judge {
    fn next_id(&mut self) -> String {
        self.state.last_id = self.state.last_id.saturating_add(1);
        format!("sh-{}-{}", self.now, self.state.last_id)
    }

    fn time(&self, secs: i64) -> Value {
        rfc3339(secs, self.offset).into()
    }

    /// 履歴の 1 行を作る。空の項目は入れない。
    fn line(
        &self,
        id: &str,
        severity: Severity,
        event: &str,
        device: &str,
        serial: &str,
    ) -> Map<String, Value> {
        let mut line = Map::new();
        line.insert("id".into(), id.into());
        line.insert("ts".into(), self.time(self.now));
        line.insert("detected_at".into(), self.time(self.now));
        line.insert("severity".into(), severity.name().into());
        line.insert("event".into(), event.into());
        for (key, value) in [("device", device), ("serial", serial)] {
            if !value.is_empty() {
                line.insert(key.into(), value.into());
            }
        }
        line
    }

    fn push(&mut self, line: Map<String, Value>) {
        self.state.pending.push(line.into());
    }

    fn info(&mut self, event: &str, device: &str, serial: &str) {
        let id = self.next_id();
        let line = self.line(&id, Severity::Info, event, device, serial);
        self.push(line);
    }

    fn find(&self, serial: &str, event: &str) -> Option<usize> {
        self.state
            .alerts
            .iter()
            .position(|a| a.serial == serial && a.event == event)
    }

    fn alert(&self, id: &str, event: &str, severity: Severity, serial: &str, dev: &str) -> Alert {
        Alert {
            id: id.into(),
            event: event.into(),
            severity,
            serial: serial.into(),
            device: dev.into(),
            from: None,
            to: None,
            count: 1,
            ongoing: false,
            detected_at: self.now,
            first_at: self.now,
            last_at: self.now,
            inherit: true,
        }
    }

    /// 「増加」のアラート。同じドライブ・event のものは置き換え、`from` は引き継ぐ。
    fn raise(&mut self, mut alert: Alert) {
        if let Some(i) = self.find(&alert.serial, &alert.event) {
            let old = self.state.alerts.remove(i);
            if old.inherit {
                alert.from = old.from.or(alert.from);
            }
        }
        self.new_alerts.push(alert.clone());
        self.state.alerts.push(alert);
    }

    /// 「状態」のアラートを、今の観測に合わせる。`now` が `None` なら終わり。
    fn condition(
        &mut self,
        serial: &str,
        device: &str,
        event: &str,
        now: Option<(Severity, Option<i64>)>,
    ) {
        match (self.find(serial, event), now) {
            (None, None) => {}
            (Some(i), None) => {
                self.state.alerts.remove(i);
                self.info(&format!("{event}_recovered"), device, serial);
            }
            (found, Some((severity, value))) => {
                let old = found.map(|i| self.state.alerts[i].clone());
                // 重くなったときだけ新しい id。軽くなったときは同じ id のまま重さを下げる
                let worse = old.as_ref().is_none_or(|a| severity > a.severity);
                let mut alert = if worse {
                    let id = self.next_id();
                    let mut line = self.line(&id, severity, event, device, serial);
                    if let Some(v) = value {
                        line.insert("to".into(), v.into());
                    }
                    self.push(line);
                    let mut alert = self.alert(&id, event, severity, serial, device);
                    alert.ongoing = true;
                    alert.first_at = old.as_ref().map_or(self.now, |a| a.first_at);
                    alert
                } else {
                    old.expect("重くならないのは、前のアラートがあるときだけ")
                };
                alert.severity = severity;
                alert.device = device.into();
                alert.to = value;
                alert.last_at = self.now;
                if worse {
                    self.new_alerts.push(alert.clone());
                }
                match found {
                    Some(i) => self.state.alerts[i] = alert,
                    None => self.state.alerts.push(alert),
                }
            }
        }
    }

    fn counters(&mut self, serial: &str, rec: &mut DriveRecord, values: &SmartValues) {
        for (metric, value) in metrics_of(values) {
            let Some(current) = value else {
                continue;
            };
            let measured = rec.metrics.insert(metric.into(), current);
            let Some(rule) = COUNTERS.iter().find(|c| c.metric == metric) else {
                continue;
            };
            // 初回は覚えるだけ
            let Some(&previous) = rec.baseline.get(metric) else {
                rec.baseline.insert(metric.into(), current);
                continue;
            };
            // 良くなったかは直近の実測値と比べる(知らせるのを抑えている間は、前回値が古い)
            let last = measured.unwrap_or(previous);
            let (worse, better) = if rule.falling {
                (current < previous, current > last)
            } else {
                (current > previous, current < last)
            };
            if better {
                rec.baseline.insert(metric.into(), current);
                if let Some(i) = self.find(serial, rule.event) {
                    self.state.alerts[i].inherit = false;
                }
                if !rule.falling {
                    let id = self.next_id();
                    let mut line =
                        self.line(&id, Severity::Info, "counter_decreased", &rec.name, serial);
                    line.insert("from".into(), last.into());
                    line.insert("to".into(), current.into());
                    line.insert("detail".into(), metric.into());
                    self.push(line);
                }
                continue;
            }
            if !worse {
                continue;
            }
            if rule.throttled {
                // 抑えている間は前回値を進めず、次の 1 件にまとめる
                let last = rec.notified.get(metric);
                if last.is_some_and(|&t| self.now - t < TEMP_TIME_INTERVAL_SECS) {
                    continue;
                }
                rec.notified.insert(metric.into(), self.now);
            }
            rec.baseline.insert(metric.into(), current);
            let id = self.next_id();
            let mut line = self.line(&id, rule.severity, rule.event, &rec.name, serial);
            line.insert("from".into(), previous.into());
            line.insert("to".into(), current.into());
            self.push(line);
            let mut alert = self.alert(&id, rule.event, rule.severity, serial, &rec.name);
            alert.from = Some(signed(previous));
            alert.to = Some(signed(current));
            self.raise(alert);
        }
    }

    fn conditions(&mut self, serial: &str, rec: &DriveRecord, values: &SmartValues) {
        let device = rec.name.as_str();
        let failed = (!values.smart_passed).then_some((Severity::Critical, None));
        self.condition(serial, device, "smart_failed", failed);

        if let Metrics::Nvme(m) = &values.metrics {
            let warning = (m.critical_warning != 0)
                .then_some((Severity::Critical, Some(signed(m.critical_warning))));
            self.condition(serial, device, "critical_warning", warning);

            if let (Some(spare), Some(threshold)) = (m.available_spare, m.available_spare_threshold)
            {
                let low = (spare <= threshold).then_some((Severity::Critical, Some(signed(spare))));
                self.condition(serial, device, "spare_low", low);
            }
            if let Some(used) = m.percentage_used {
                let severity = match used {
                    100.. => Some(Severity::Critical),
                    80.. => Some(Severity::Warning),
                    _ => None,
                };
                let worn = severity.map(|s| (s, Some(signed(used))));
                self.condition(serial, device, "wear_high", worn);
            }
        }

        // 測れなかった周期は変えない
        if let Some(temp) = values.temperature_c {
            let before = self
                .find(serial, "temperature_high")
                .map(|i| self.state.alerts[i].severity);
            let hot = temperature_level(rec, temp, before).map(|s| (s, Some(temp)));
            self.condition(serial, device, "temperature_high", hot);
        }
    }

    fn drives(&mut self, observed: &[(Drive, SmartResult)]) {
        let initial = self.state.drives.is_empty();
        for (drive, result) in observed {
            let serial = drive.serial.as_str();
            let known = self.state.drives.remove(serial);
            if known.is_none() {
                let event = if initial {
                    "baseline_created"
                } else {
                    "device_added"
                };
                let id = self.next_id();
                let mut line = self.line(&id, Severity::Info, event, &drive.name, serial);
                // 覚えただけの値も、履歴からたどれるようにする
                if let SmartResult::Values(values) = result {
                    let metrics: Map<String, Value> = metrics_of(values)
                        .into_iter()
                        .filter_map(|(key, value)| Some((key.to_string(), value?.into())))
                        .collect();
                    line.insert("metrics".into(), metrics.into());
                }
                self.push(line);
            }
            let mut rec = known.unwrap_or_else(|| DriveRecord::new(&drive.name, drive.kind));
            rec.name = drive.name.clone();
            rec.kind = drive.kind;
            rec.model = drive.model.clone();
            rec.rotational = drive.rotational;
            rec.missing = 0;
            self.condition(serial, &rec.name, "device_missing", None);
            match result {
                // 停止中は何も判定しない。読み取りの失敗の回数も、増やしも戻しもしない
                SmartResult::Standby => rec.state = DriveState::Standby,
                SmartResult::ReadFailed(_) => {
                    rec.state = DriveState::ReadFailed;
                    rec.failures = rec.failures.saturating_add(1);
                    if rec.failures >= FAILED_CYCLES {
                        let failed = Some((Severity::Warning, None));
                        self.condition(serial, &rec.name, "smart_read_failed", failed);
                    }
                }
                SmartResult::Values(values) => {
                    rec.state = DriveState::Ok;
                    rec.failures = 0;
                    self.condition(serial, &rec.name, "smart_read_failed", None);
                    rec.read_at = Some(self.now);
                    rec.smart_passed = Some(values.smart_passed);
                    rec.temperature_c = values.temperature_c.or(rec.temperature_c);
                    self.counters(serial, &mut rec, values);
                    self.conditions(serial, &rec, values);
                }
            }
            self.state.drives.insert(serial.into(), rec);
        }

        let absent: Vec<String> = self
            .state
            .drives
            .keys()
            .filter(|serial| !observed.iter().any(|(d, _)| &d.serial == *serial))
            .cloned()
            .collect();
        for serial in absent {
            let Some(rec) = self.state.drives.get_mut(&serial) else {
                continue;
            };
            rec.state = DriveState::Missing;
            rec.missing = rec.missing.saturating_add(1);
            let (name, missing) = (rec.name.clone(), rec.missing);
            if missing >= MISSING_CYCLES {
                let gone = Some((Severity::Critical, None));
                self.condition(&serial, &name, "device_missing", gone);
            }
        }
    }

    /// 内蔵ドライブに対応できて backfill でない件だけをアラートにする。ほかは info の履歴。
    fn kernel(&mut self, event: &KernelEvent) {
        let alerting = event.drive.as_ref().filter(|_| !event.backfill);
        let severity = match (alerting, event.kind) {
            (None, _) => Severity::Info,
            (_, KernelEventKind::LinkReset) => Severity::Warning,
            _ => Severity::Critical,
        };
        let serial = event.drive.as_ref().map_or("", |d| &d.serial);
        let first = signed(event.first_us / 1_000_000);
        let last = signed(event.last_us / 1_000_000);
        let id = self.next_id();
        let name = event.kind.name();
        let mut line = self.line(&id, severity, name, &event.device, serial);
        line.insert("ts".into(), self.time(first));
        line.insert("last_ts".into(), self.time(last));
        line.insert("count".into(), event.count.into());
        line.insert("detail".into(), event.detail.clone().into());
        if !event.boot_id.is_empty() {
            line.insert("boot_id".into(), event.boot_id.clone().into());
        }
        if event.backfill {
            line.insert("backfill".into(), true.into());
        }
        self.push(line);
        if alerting.is_some() {
            let mut alert = self.alert(&id, name, severity, serial, &event.device);
            alert.count = event.count;
            alert.first_at = first;
            alert.last_at = last;
            self.raise(alert);
        }
    }
}

pub fn judge(previous: &State, observed: Observation<'_>, now: DateTime<FixedOffset>) -> Judged {
    let mut judge = Judge {
        state: previous.clone(),
        now: now.timestamp(),
        offset: *now.offset(),
        new_alerts: Vec::new(),
    };
    let now = judge.now;
    judge
        .state
        .alerts
        .retain(|a| a.ongoing || now - a.detected_at < ALERT_LIFETIME_SECS);
    if observed.state_lost {
        let id = judge.next_id();
        let line = judge.line(&id, Severity::Warning, "state_lost", "", "");
        judge.push(line);
        let alert = judge.alert(&id, "state_lost", Severity::Warning, "", "");
        judge.raise(alert);
    }
    if let Some(drives) = observed.drives {
        judge.drives(drives);
    }
    if observed.journal_gap {
        judge.info("journal_gap", "", "");
    }
    for event in observed.kernel {
        judge.kernel(event);
    }
    let dropped = judge.state.pending.len().saturating_sub(MAX_PENDING);
    judge.state.pending.drain(..dropped);
    Judged {
        state: judge.state,
        new_alerts: judge.new_alerts,
        dropped,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::journal::DriveRef;
    use crate::smart::{NvmeMetrics, ReadFailure, SataMetrics};
    use serde_json::json;

    const T0: i64 = 1_767_290_645;
    const DAY: i64 = 86_400;

    fn at(secs: i64) -> DateTime<FixedOffset> {
        DateTime::from_timestamp(secs, 0)
            .unwrap()
            .with_timezone(&FixedOffset::east_opt(9 * 3600).unwrap())
    }

    fn drive(name: &str, serial: &str, rotational: bool) -> Drive {
        Drive {
            name: name.into(),
            kind: crate::discover::kind_of_name(name).unwrap(),
            serial: serial.into(),
            model: "EXAMPLE".into(),
            rotational,
            controller: None,
            ata_port: None,
            power_status: None,
        }
    }

    fn ssd() -> Drive {
        drive("nvme1n1", "FAKENVME0001", false)
    }

    fn hdd() -> Drive {
        drive("sda", "FAKESATA0001", true)
    }

    fn healthy() -> NvmeMetrics {
        NvmeMetrics {
            media_errors: 3,
            critical_warning: 0,
            available_spare: Some(100),
            available_spare_threshold: Some(10),
            percentage_used: Some(3),
            num_err_log_entries: Some(7),
            warning_temp_time: Some(1),
            critical_comp_time: Some(0),
        }
    }

    fn values(passed: bool, temp: Option<i64>, metrics: Metrics) -> SmartResult {
        SmartResult::Values(SmartValues {
            smart_passed: passed,
            temperature_c: temp,
            metrics,
        })
    }

    fn nvme(edit: impl FnOnce(&mut NvmeMetrics)) -> SmartResult {
        let mut m = healthy();
        edit(&mut m);
        values(true, Some(40), Metrics::Nvme(m))
    }

    fn media(n: u64) -> SmartResult {
        nvme(|m| m.media_errors = n)
    }

    fn temp(t: Option<i64>) -> SmartResult {
        values(true, t, Metrics::Nvme(healthy()))
    }

    fn sata(edit: impl FnOnce(&mut SataMetrics)) -> SmartResult {
        let mut m = SataMetrics {
            reallocated: Some(1),
            pending: Some(1),
            uncorrectable: Some(1),
            crc_errors: Some(1),
        };
        edit(&mut m);
        values(true, Some(30), Metrics::Sata(m))
    }

    fn failed() -> SmartResult {
        SmartResult::ReadFailed(ReadFailure::Timeout)
    }

    fn observe(state: &State, secs: i64, drives: &[(Drive, SmartResult)]) -> Judged {
        let observed = Observation {
            drives: Some(drives),
            kernel: &[],
            journal_gap: false,
            state_lost: false,
        };
        judge(state, observed, at(secs))
    }

    /// 1 台を順に観測する。
    struct Run {
        state: State,
        secs: i64,
        drive: Drive,
    }

    impl Run {
        fn new(drive: Drive) -> Self {
            Self {
                state: State::default(),
                secs: T0,
                drive,
            }
        }

        fn step(&mut self, result: SmartResult) -> Judged {
            let judged = observe(&self.state, self.secs, &[(self.drive.clone(), result)]);
            self.state = judged.state.clone();
            self.secs += 300;
            judged
        }

        fn alert(&self, event: &str) -> Option<&Alert> {
            self.state.alerts.iter().find(|a| a.event == event)
        }
    }

    fn events(alerts: &[Alert]) -> Vec<(&str, Severity)> {
        alerts
            .iter()
            .map(|a| (a.event.as_str(), a.severity))
            .collect()
    }

    fn history<'a>(state: &'a State, event: &str) -> Vec<&'a Value> {
        state
            .pending
            .iter()
            .filter(|l| l["event"] == event)
            .collect()
    }

    #[test]
    fn media_errors_alert_only_when_increased() {
        let mut run = Run::new(ssd());
        assert_eq!(run.step(media(3)).new_alerts, []);
        assert_eq!(run.step(media(3)).new_alerts, []);
        let got = run.step(media(4));
        assert_eq!(
            events(&got.new_alerts),
            [("media_errors_increased", Severity::Critical)]
        );
        let a = &got.new_alerts[0];
        assert_eq!((a.from, a.to, a.ongoing), (Some(3), Some(4), false));
        assert_eq!(a.id, format!("sh-{}-{}", T0 + 600, run.state.last_id));
        assert_eq!(history(&run.state, "media_errors_increased").len(), 1);
    }

    #[test]
    fn swapped_names_do_not_look_like_an_increase() {
        let a = |name| drive(name, "FAKENVME0001", false);
        let b = |name| drive(name, "FAKENVME0002", false);
        let first = observe(
            &State::default(),
            T0,
            &[(a("nvme0n1"), media(3)), (b("nvme1n1"), media(9))],
        );
        let got = observe(
            &first.state,
            T0 + 300,
            &[(b("nvme0n1"), media(9)), (a("nvme1n1"), media(3))],
        );
        assert_eq!(got.new_alerts, []);
        assert_eq!(got.state.drives["FAKENVME0001"].name, "nvme1n1");
    }

    #[test]
    fn decrease_then_increase_is_a_new_occurrence() {
        let mut run = Run::new(ssd());
        run.step(media(3));
        let first = run.step(media(4)).new_alerts[0].clone();
        assert_eq!(run.step(media(0)).new_alerts, []);
        assert_eq!(history(&run.state, "counter_decreased").len(), 1);
        assert_eq!(run.alert("media_errors_increased").unwrap().id, first.id);
        let got = run.step(media(4));
        assert_eq!(got.new_alerts.len(), 1);
        let a = &got.new_alerts[0];
        assert_eq!((a.from, a.to), (Some(0), Some(4)));
        assert_ne!(a.id, first.id);
        assert_eq!(run.state.alerts.len(), 1);
        // 間に減っていなければ、最初の値を引き継ぐ
        let a = &run.step(media(6)).new_alerts[0];
        assert_eq!((a.from, a.to), (Some(0), Some(6)));
        assert_eq!(
            history(&run.state, "media_errors_increased")[2]["from"],
            json!(4)
        );
    }

    #[test]
    fn decrease_while_throttled_compares_with_the_last_measured_value() {
        let mut run = Run::new(ssd());
        let warn = |n| nvme(|m| m.warning_temp_time = Some(n));
        run.step(warn(1));
        let sent = run.secs;
        run.step(warn(2));
        assert_eq!(run.step(warn(5)).new_alerts, []);
        // 前回値(2)より大きくても、直近(5)より小さければ減った
        assert_eq!(run.step(warn(3)).new_alerts, []);
        let lines = history(&run.state, "counter_decreased");
        assert_eq!(lines.len(), 1);
        assert_eq!((&lines[0]["from"], &lines[0]["to"]), (&json!(5), &json!(3)));
        assert_eq!(
            run.state.drives["FAKENVME0001"].baseline["warning_temp_time"],
            3
        );
        run.secs = sent + 6 * 3600;
        let got = run.step(warn(4));
        assert_eq!(got.new_alerts.len(), 1);
        assert_eq!(
            (got.new_alerts[0].from, got.new_alerts[0].to),
            (Some(3), Some(4))
        );
    }

    #[test]
    fn first_sight_lines_carry_the_metrics_only_when_read() {
        let first = observe(&State::default(), T0, &[(ssd(), media(3))]);
        let line = history(&first.state, "baseline_created")[0];
        assert_eq!(line["metrics"]["media_errors"], json!(3));
        assert_eq!(line["metrics"]["percentage_used"], json!(3));
        let got = observe(
            &first.state,
            T0 + 300,
            &[
                (ssd(), media(3)),
                (hdd(), SmartResult::Standby),
                (
                    drive("sdb", "FAKESATA0002", true),
                    sata(|m| m.pending = None),
                ),
            ],
        );
        let lines = history(&got.state, "device_added");
        assert_eq!(lines[0].get("metrics"), None);
        assert_eq!(
            lines[1]["metrics"],
            json!({"reallocated": 1, "uncorrectable": 1, "crc_errors": 1})
        );
    }

    #[test]
    fn increase_alert_keeps_its_id_for_seven_days() {
        let mut run = Run::new(ssd());
        run.step(media(3));
        let detected = run.secs;
        let id = run.step(media(4)).new_alerts[0].id.clone();
        assert_eq!(run.step(media(4)).new_alerts, []);
        assert_eq!(run.alert("media_errors_increased").unwrap().id, id);
        run.secs = detected + 7 * DAY - 1;
        run.step(media(4));
        assert_eq!(run.alert("media_errors_increased").unwrap().id, id);
        run.secs = detected + 7 * DAY;
        run.step(media(4));
        assert_eq!(run.state.alerts, []);
    }

    #[test]
    fn known_counters_do_not_alert_at_first_but_conditions_do() {
        let bad = values(
            false,
            Some(81),
            Metrics::Nvme(NvmeMetrics {
                media_errors: 30,
                warning_temp_time: Some(50),
                available_spare: Some(50),
                ..healthy()
            }),
        );
        let got = observe(
            &State::default(),
            T0,
            &[
                (ssd(), bad),
                (hdd(), sata(|m| m.reallocated = Some(8))),
                (drive("sdb", "FAKESATA0002", true), SmartResult::Standby),
            ],
        );
        assert_eq!(
            events(&got.new_alerts),
            [
                ("smart_failed", Severity::Critical),
                ("temperature_high", Severity::Critical)
            ]
        );
        assert_eq!(history(&got.state, "baseline_created").len(), 3);
        assert_eq!(got.state.drives["FAKESATA0002"].state, DriveState::Standby);
    }

    #[test]
    fn added_drive_is_memorized_only() {
        let first = observe(&State::default(), T0, &[(ssd(), media(3))]);
        let got = observe(
            &first.state,
            T0 + 300,
            &[(ssd(), media(3)), (hdd(), sata(|m| m.pending = Some(9)))],
        );
        assert_eq!(got.new_alerts, []);
        assert_eq!(history(&got.state, "device_added").len(), 1);
    }

    #[test]
    fn nvme_events() {
        let mut run = Run::new(ssd());
        run.step(nvme(|_| {}));
        let got = run.step(nvme(|m| {
            m.available_spare = Some(10);
            m.critical_warning = 1;
            m.percentage_used = Some(80);
            m.num_err_log_entries = Some(99);
        }));
        assert_eq!(
            events(&got.new_alerts),
            [
                ("spare_decreased", Severity::Warning),
                ("critical_warning", Severity::Critical),
                ("spare_low", Severity::Critical),
                ("wear_high", Severity::Warning),
            ]
        );
        let wear = run.alert("wear_high").unwrap().id.clone();
        let got = run.step(nvme(|m| {
            m.available_spare = Some(10);
            m.critical_warning = 1;
            m.percentage_used = Some(100);
        }));
        assert_eq!(events(&got.new_alerts), [("wear_high", Severity::Critical)]);
        assert_ne!(run.alert("wear_high").unwrap().id, wear);

        // 値が欠けた周期は、前の状態を保つ
        run.step(nvme(|m| {
            m.available_spare = None;
            m.percentage_used = None;
            m.critical_warning = 1;
        }));
        assert!(run.alert("spare_low").is_some() && run.alert("wear_high").is_some());

        run.step(nvme(|_| {}));
        assert_eq!(
            events(&run.state.alerts),
            [("spare_decreased", Severity::Warning)]
        );
        for event in ["critical_warning", "spare_low", "wear_high"] {
            let ended = history(&run.state, &format!("{event}_recovered"));
            assert_eq!(ended.len(), 1, "{event}");
            assert_eq!(ended[0]["severity"], "info");
        }
    }

    #[test]
    fn smart_failed_ends_when_passed() {
        let mut run = Run::new(ssd());
        let bad = values(false, Some(40), Metrics::Nvme(healthy()));
        run.step(bad.clone());
        let id = run.alert("smart_failed").unwrap().id.clone();
        // 続いている間は、7 日を超えても同じ id で残る
        run.secs += 8 * DAY;
        assert_eq!(run.step(bad).new_alerts, []);
        assert_eq!(run.alert("smart_failed").unwrap().id, id);
        run.step(nvme(|_| {}));
        assert_eq!(run.state.alerts, []);
        assert_eq!(history(&run.state, "smart_failed_recovered").len(), 1);
    }

    #[test]
    fn sata_counters() {
        let mut run = Run::new(hdd());
        run.step(sata(|_| {}));
        let got = run.step(sata(|m| {
            m.reallocated = Some(2);
            m.pending = Some(2);
            m.uncorrectable = Some(2);
            m.crc_errors = Some(2);
        }));
        assert_eq!(
            events(&got.new_alerts),
            [
                ("reallocated_increased", Severity::Critical),
                ("pending_increased", Severity::Critical),
                ("uncorrectable_increased", Severity::Critical),
                ("crc_errors_increased", Severity::Warning),
            ]
        );
    }

    #[test]
    fn temperature_steps_follow_the_design_example() {
        let mut run = Run::new(ssd());
        run.step(temp(Some(40)));
        let mut seen = Vec::new();
        for t in [Some(70), Some(80), None, Some(79), Some(75), Some(65)] {
            let got = run.step(temp(t));
            let a = run.alert("temperature_high");
            seen.push((a.map(|a| (a.severity, a.id.clone())), got.new_alerts.len()));
        }
        let id1 = seen[0].0.clone().unwrap().1;
        let id2 = seen[1].0.clone().unwrap().1;
        assert_ne!(id1, id2);
        let warning = |id: &str| Some((Severity::Warning, id.to_string()));
        let critical = |id: &str| Some((Severity::Critical, id.to_string()));
        assert_eq!(
            seen,
            [
                (warning(&id1), 1),
                (critical(&id2), 1),
                (critical(&id2), 0),
                (critical(&id2), 0),
                (warning(&id2), 0),
                (None, 0),
            ]
        );
        assert_eq!(history(&run.state, "temperature_high_recovered").len(), 1);
    }

    #[test]
    fn crossing_the_threshold_does_not_repeat() {
        for (drive, warning, critical) in [
            (ssd(), 70, 80),
            (hdd(), 45, 55),
            (drive("sdb", "FAKESATA0002", false), 60, 70),
        ] {
            let mut run = Run::new(drive);
            let mut count = 0;
            for t in [
                warning - 1,
                warning,
                warning - 1,
                warning,
                warning - 4,
                warning,
            ] {
                count += run.step(temp(Some(t))).new_alerts.len();
            }
            assert_eq!(count, 1, "{warning}");
            for t in [critical, critical - 4, critical, critical - 1] {
                count += run.step(temp(Some(t))).new_alerts.len();
            }
            assert_eq!(count, 2, "{critical}");
        }
    }

    #[test]
    fn temperature_time_is_reported_at_most_every_six_hours() {
        let mut run = Run::new(ssd());
        let warn = |n| nvme(|m| m.warning_temp_time = Some(n));
        let crit = |n| {
            nvme(|m| {
                m.warning_temp_time = Some(5);
                m.critical_comp_time = Some(n);
            })
        };
        run.step(warn(1));
        let sent = run.secs;
        let got = run.step(warn(2));
        assert_eq!(
            events(&got.new_alerts),
            [("warning_temp_time_increased", Severity::Warning)]
        );
        assert_eq!(run.step(warn(3)).new_alerts, []);
        run.secs = sent + 6 * 3600 - 1;
        assert_eq!(run.step(warn(5)).new_alerts, []);
        run.secs = sent + 6 * 3600;
        let got = run.step(warn(5));
        // 抑えていた分は 1 件にまとまる
        let line = history(&run.state, "warning_temp_time_increased")[1];
        assert_eq!((&line["from"], &line["to"]), (&json!(2), &json!(5)));
        assert_eq!(got.new_alerts.len(), 1);
        // 危険温度の累計は別に数える
        let got = run.step(crit(1));
        assert_eq!(
            events(&got.new_alerts),
            [("critical_temp_time_increased", Severity::Warning)]
        );
    }

    #[test]
    fn missing_after_two_cycles() {
        let both = [(ssd(), media(3)), (hdd(), sata(|_| {}))];
        let only = [(ssd(), media(3))];
        let mut state = observe(&State::default(), T0, &both).state;
        let got = observe(&state, T0 + 300, &only);
        assert_eq!(got.new_alerts, []);
        assert_eq!(got.state.drives["FAKESATA0001"].state, DriveState::Missing);
        state = got.state;
        // 列挙に失敗した周期は数えず、続きも切らない
        let blind = Observation {
            drives: None,
            kernel: &[],
            journal_gap: false,
            state_lost: false,
        };
        let got = judge(&state, blind, at(T0 + 600));
        assert_eq!(got.new_alerts, []);
        assert_eq!(got.state.drives["FAKESATA0001"].missing, 1);
        let got = observe(&got.state, T0 + 900, &only);
        assert_eq!(
            events(&got.new_alerts),
            [("device_missing", Severity::Critical)]
        );
        assert_eq!(got.new_alerts[0].device, "sda");
        let got = observe(&got.state, T0 + 1200, &both);
        assert_eq!(got.state.alerts, []);
        assert_eq!(history(&got.state, "device_missing_recovered").len(), 1);
    }

    #[test]
    fn standby_and_failures_are_not_missing() {
        let mut run = Run::new(hdd());
        run.step(sata(|_| {}));
        for result in [SmartResult::Standby, failed(), SmartResult::Standby] {
            run.step(result);
            assert_eq!(run.state.drives["FAKESATA0001"].missing, 0);
        }
        assert_eq!(run.state.alerts, []);
    }

    #[test]
    fn read_failure_after_three_cycles_skipping_standby() {
        let mut run = Run::new(hdd());
        run.step(sata(|_| {}));
        for result in [failed(), failed(), SmartResult::Standby] {
            assert_eq!(run.step(result).new_alerts, []);
        }
        let got = run.step(failed());
        assert_eq!(
            events(&got.new_alerts),
            [("smart_read_failed", Severity::Warning)]
        );
        run.step(SmartResult::Standby);
        assert!(run.alert("smart_read_failed").is_some());
        // 停止中の前の値は残る
        let rec = &run.state.drives["FAKESATA0001"];
        assert_eq!(rec.metrics["reallocated"], 1);
        assert_eq!(rec.read_at, Some(T0));
        run.step(sata(|_| {}));
        assert_eq!(run.state.alerts, []);
        assert_eq!(history(&run.state, "smart_read_failed_recovered").len(), 1);
        // 成功で数え直す
        run.step(failed());
        run.step(failed());
        assert_eq!(run.state.alerts, []);
    }

    fn kernel(kind: KernelEventKind, drive: Option<&Drive>, backfill: bool) -> KernelEvent {
        KernelEvent {
            kind,
            device: drive.map_or("sdz".into(), |d| d.name.clone()),
            drive: drive.map(|d| DriveRef {
                serial: d.serial.clone(),
                name: d.name.clone(),
            }),
            boot_id: "abc".into(),
            count: 3,
            first_us: (T0 as u64 - 60) * 1_000_000,
            last_us: (T0 as u64 - 30) * 1_000_000,
            backfill,
            detail: "FAKE raw line".into(),
        }
    }

    fn with_kernel(state: &State, secs: i64, lines: &[KernelEvent]) -> Judged {
        let observed = Observation {
            drives: None,
            kernel: lines,
            journal_gap: false,
            state_lost: false,
        };
        judge(state, observed, at(secs))
    }

    #[test]
    fn kernel_events_alert_only_for_internal_drives_after_the_start() {
        use KernelEventKind::{FsError, IoError, LinkReset};
        let got = with_kernel(
            &State::default(),
            T0,
            &[
                kernel(IoError, Some(&hdd()), false),
                kernel(FsError, Some(&ssd()), false),
                kernel(LinkReset, Some(&hdd()), false),
                kernel(IoError, Some(&ssd()), true),
                kernel(IoError, None, false),
            ],
        );
        assert_eq!(
            events(&got.new_alerts),
            [
                ("kernel_io_error", Severity::Critical),
                ("kernel_fs_error", Severity::Critical),
                ("kernel_link_reset", Severity::Warning),
            ]
        );
        let a = &got.new_alerts[0];
        assert_eq!((a.count, a.first_at, a.last_at), (3, T0 - 60, T0 - 30));
        assert_eq!(got.state.pending.len(), 5);
        assert_eq!(got.state.pending[0]["id"], a.id.as_str());
        assert_eq!(
            got.state.pending[0]["ts"],
            rfc3339(T0 - 60, *at(T0).offset())
        );
        assert_eq!(got.state.pending[0]["detail"], "FAKE raw line");
        assert_eq!(got.state.pending[3]["severity"], "info");
        assert_eq!(got.state.pending[3]["backfill"], true);
        assert_eq!(got.state.pending[4]["severity"], "info");
        assert_eq!(got.state.pending[4].get("serial"), None);

        // また起きたら新しい id で置き換える
        let next = with_kernel(
            &got.state,
            T0 + 300,
            &[kernel(IoError, Some(&hdd()), false)],
        );
        assert_eq!(next.state.alerts.len(), 3);
        assert_ne!(next.new_alerts[0].id, a.id);
    }

    #[test]
    fn lost_state_and_journal_gap() {
        let observed = Observation {
            drives: Some(&[]),
            kernel: &[],
            journal_gap: true,
            state_lost: true,
        };
        let got = judge(&State::default(), observed, at(T0));
        assert_eq!(events(&got.new_alerts), [("state_lost", Severity::Warning)]);
        assert_eq!(history(&got.state, "journal_gap").len(), 1);
    }

    #[test]
    fn full_pending_drops_the_oldest() {
        let state = State {
            pending: (0..MAX_PENDING).map(|i| json!({"n": i})).collect(),
            ..State::default()
        };
        let got = observe(&state, T0, &[(ssd(), media(3)), (hdd(), sata(|_| {}))]);
        assert_eq!(got.dropped, 2);
        assert_eq!(got.state.pending.len(), MAX_PENDING);
        assert_eq!(got.state.pending[0]["n"], 2);
        assert_eq!(
            got.state.pending[MAX_PENDING - 1]["event"],
            "baseline_created"
        );
    }
}
