//! 偽の smartctl / journalctl と、見本の `/sys/block` で通しのテスト。

use super::*;
use crate::testutil::{self, add, add_nvme, add_sata};
use serde_json::json;
use std::fs;
use std::os::unix::fs::PermissionsExt;

const BOOT: &str = "0123456789abcdef0123456789abcdef";
const BOOT2: &str = "11111111111111111111111111111111";
const T0: i64 = 1_767_290_645;
const NVME: &str = "FAKENVME0001";
const SATA: &str = "FAKESATA0001";

fn at(secs: i64) -> DateTime<FixedOffset> {
    DateTime::from_timestamp(secs, 0)
        .unwrap()
        .with_timezone(&FixedOffset::east_opt(9 * 3600).unwrap())
}

fn nvme_json(media_errors: u64) -> Value {
    json!({
        "smart_status": {"passed": true},
        "temperature": {"current": 41},
        "nvme_smart_health_information_log": {
            "critical_warning": 0, "available_spare": 99, "available_spare_threshold": 10,
            "percentage_used": 3, "media_errors": media_errors
        }
    })
}

fn sata_json() -> Value {
    json!({
        "smart_status": {"passed": true},
        "temperature": {"current": 33},
        "ata_smart_attributes": {"table": [{"id": 5, "raw": {"value": 0}}]}
    })
}

/// 見本の機械。NVMe 1 台(nvme0n1)と HDD 1 台(sda、ata3)。
struct Machine {
    root: PathBuf,
    config: Config,
    secs: i64,
}

impl Machine {
    fn new(name: &str) -> Self {
        let root = testutil::dir(name);
        for dir in ["state", "run", "smart"] {
            fs::create_dir(root.join(dir)).unwrap();
        }
        add_nvme(&root, "nvme0n1", "nvme0", NVME);
        add_sata(&root, "sda", 3, SATA.as_bytes(), "1");
        // smart/<名前> の 1 行目が終了コード、残りが出力。smart/<名前>.sh があればそれを実行する
        let smartctl = testutil::script(
            &root,
            "smartctl",
            &format!(
                "for a in \"$@\"; do dev=$a; done\n\
                 f={}/smart/${{dev#/dev/}}\n\
                 [ -f $f.sh ] && . $f.sh\n\
                 /usr/bin/tail -n +2 $f\n\
                 exit $(/usr/bin/head -n 1 $f)",
                root.display()
            ),
        );
        let journalctl = testutil::script(
            &root,
            "journalctl",
            &format!("/bin/cat {}/journal", root.display()),
        );
        fs::write(root.join("journal"), "").unwrap();
        fs::write(root.join("boot_id"), format!("{BOOT}\n")).unwrap();
        let mut config = Config::new(root.join("state"), root.join("run"));
        config.sys_block = root.join("block");
        config.smartctl = smartctl;
        config.journalctl = journalctl;
        config.boot_id = root.join("boot_id");
        let machine = Self {
            root,
            config,
            secs: T0,
        };
        machine.smart("nvme0n1", 0, &nvme_json(3));
        machine.smart("sda", 0, &sata_json());
        machine
    }

    fn smart(&self, name: &str, code: i32, out: &Value) {
        fs::write(
            self.root.join("smart").join(name),
            format!("{code}\n{out}\n"),
        )
        .unwrap();
    }

    fn standby(&self, name: &str) {
        self.smart(name, 3, &json!({"smartctl": {"exit_status": 3}}));
    }

    /// `(cursor, 秒, boot, 行)` を journal に置く。
    fn journal(&self, lines: &[(&str, i64, &str, &str)]) {
        let text: String = lines
            .iter()
            .map(|(cursor, secs, boot, message)| {
                let entry = json!({
                    "__CURSOR": cursor,
                    "__REALTIME_TIMESTAMP": (secs * 1_000_000).to_string(),
                    "_BOOT_ID": boot,
                    "MESSAGE": message,
                });
                format!("{entry}\n")
            })
            .collect();
        fs::write(self.root.join("journal"), text).unwrap();
    }

    /// `<dir>` の state だけを書けなくする(一時ファイルの場所にディレクトリを置く)。
    fn block_state(&self, dir: &str) {
        fs::create_dir(self.root.join(dir).join("state.json.tmp")).unwrap();
    }

    fn unblock_state(&self, dir: &str) {
        fs::remove_dir(self.root.join(dir).join("state.json.tmp")).unwrap();
    }

    fn run(&mut self) -> Outcome {
        let outcome = collect(&self.config, at(self.secs));
        self.secs += 300;
        outcome
    }

    fn health(&self) -> Value {
        let text = fs::read(self.root.join("run/storage-health.json")).unwrap();
        serde_json::from_slice(&text).unwrap()
    }

    /// 履歴のうち、JSON として読める行。
    fn events(&self) -> Vec<Value> {
        fs::read_to_string(self.root.join("state/storage-events.jsonl"))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect()
    }

    fn event(&self, event: &str) -> Vec<Value> {
        let mut found = self.events();
        found.retain(|e| e["event"] == event);
        found
    }

    fn state(&self, dir: &str) -> State {
        let text = fs::read(self.root.join(dir).join("state.json")).unwrap();
        State::from_json(&serde_json::from_slice(&text).unwrap()).unwrap()
    }

    /// 再起動。`/run` は消える。
    fn reboot(&self) {
        fs::remove_dir_all(self.root.join("run")).unwrap();
        fs::create_dir(self.root.join("run")).unwrap();
        fs::write(self.root.join("boot_id"), BOOT2).unwrap();
    }
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn device<'a>(health: &'a Value, name: &str) -> &'a Value {
    let devices = health["devices"].as_array().unwrap();
    devices.iter().find(|d| d["name"] == name).unwrap()
}

#[test]
fn files_permissions_and_contents() {
    let mut m = Machine::new("e2e-basic");
    let raw = "I/O error, dev sda, sector 1 FAKEPATH";
    m.journal(&[("c1", T0 - 3600, BOOT, "ata3: hard resetting link")]);
    assert_eq!(m.run().code, 0);
    for (file, want) in [
        ("run/storage-health.json", 0o644),
        ("run/state.json", 0o600),
        ("run/lock", 0o600),
        ("state/state.json", 0o600),
        ("state/storage-events.jsonl", 0o600),
    ] {
        assert_eq!(mode(&m.root.join(file)), want, "{file}");
    }
    let health = m.health();
    assert_eq!(health["schema_version"], 1);
    assert_eq!(health["interval_secs"], 300);
    assert_eq!(health["status"], "ok");
    assert_eq!(health["collector"]["ok"], true);
    assert_eq!(health["generated_at"], "2026-01-02T03:04:05+09:00");
    assert_eq!(health["alerts"], json!([]));
    let nvme = device(&health, "nvme0n1");
    assert_eq!(nvme["serial_tail"], "0001");
    assert_eq!(nvme["state"], "ok");
    assert_eq!(nvme["metrics"]["media_errors"], 3);
    // 導入前の行は backfill の info
    let old = m.event("kernel_link_reset");
    assert_eq!(
        (&old[0]["backfill"], &old[0]["severity"]),
        (&json!(true), &json!("info"))
    );
    assert_eq!(old[0]["serial"], SATA);
    assert_eq!(m.event("baseline_created").len(), 2);
    assert_eq!(m.state("state").pending, Vec::<Value>::new());

    m.smart("nvme0n1", 0, &nvme_json(4));
    m.journal(&[
        ("c1", T0 - 3600, BOOT, "ata3: hard resetting link"),
        ("c2", T0 + 100, BOOT, raw),
    ]);
    assert_eq!(m.run().code, 0);
    let health = m.health();
    assert_eq!(health["status"], "critical");
    let alerts = health["alerts"].as_array().unwrap();
    assert_eq!(alerts.len(), 2);
    assert_eq!(alerts[0]["event"], "media_errors_increased");
    assert_eq!(alerts[0]["title"], "nvme0n1 のメディアエラーが増えました");
    assert_eq!(
        (&alerts[0]["from"], &alerts[0]["to"]),
        (&json!(3), &json!(4))
    );
    assert_eq!(alerts[0]["detail"], "3 → 4");
    assert_eq!(alerts[1]["event"], "kernel_io_error");
    let text = health.to_string();
    for secret in [NVME, SATA, "FAKEPATH"] {
        assert!(!text.contains(secret), "{secret}");
    }
    assert_eq!(m.event("kernel_io_error")[0]["detail"], raw);

    // 次の周期も同じ id。7 日で消える
    let id = alerts[0]["id"].clone();
    m.run();
    assert_eq!(m.health()["alerts"][0]["id"], id);
    m.secs += 7 * 86_400;
    m.run();
    assert_eq!(m.health()["alerts"], json!([]));
    assert_eq!(m.health()["status"], "ok");
}

#[test]
fn crash_at_each_step_resends_with_the_same_id() {
    for step in [
        Step::RunState,
        Step::Health,
        Step::VarState,
        Step::Append,
        Step::ClearedRunState,
    ] {
        let mut m = Machine::new("e2e-crash");
        m.run();
        m.smart("nvme0n1", 0, &nvme_json(4));
        m.config.crash_after = Some(step);
        let secs = m.secs;
        m.run();
        let saved = m.state("run");
        let id = saved.alerts[0].id.clone();
        assert!(id.starts_with(&format!("sh-{secs}-")), "{step:?}");

        // 次の周期には、観測値が変わっている
        m.config.crash_after = None;
        m.smart("nvme0n1", 0, &nvme_json(6));
        assert_eq!(m.run().code, 0);
        let lines = m.event("media_errors_increased");
        let first: Vec<_> = lines.iter().filter(|l| l["id"] == id.as_str()).collect();
        assert!(!first.is_empty(), "{step:?}");
        assert_eq!((&first[0]["from"], &first[0]["to"]), (&json!(3), &json!(4)));
        let next: Vec<_> = lines.iter().filter(|l| l["id"] != id.as_str()).collect();
        assert_eq!((&next[0]["from"], &next[0]["to"]), (&json!(4), &json!(6)));
        assert!(m.state("state").pending.is_empty(), "{step:?}");
        let alert = &m.health()["alerts"][0];
        assert_eq!((&alert["from"], &alert["to"]), (&json!(3), &json!(6)));
    }
}

#[test]
fn published_id_survives_a_crash_when_run_state_is_unwritable() {
    let mut m = Machine::new("e2e-norunstate");
    m.run();
    m.smart("nvme0n1", 0, &nvme_json(4));
    m.block_state("run");
    m.config.crash_after = Some(Step::Health);
    m.run();
    let id = m.health()["alerts"][0]["id"].clone();

    m.unblock_state("run");
    m.config.crash_after = None;
    m.smart("nvme0n1", 0, &nvme_json(6));
    assert_eq!(m.run().code, 0);
    let lines = m.event("media_errors_increased");
    let first = lines.iter().find(|l| l["id"] == id).unwrap();
    assert_eq!((&first["from"], &first["to"]), (&json!(3), &json!(4)));
}

#[test]
fn no_history_when_neither_state_is_writable() {
    let mut m = Machine::new("e2e-nostate");
    m.run();
    let lines = m.events().len();
    m.smart("nvme0n1", 0, &nvme_json(4));
    m.block_state("run");
    m.block_state("state");
    assert_eq!(m.run().code, 1);
    let health = m.health();
    assert_eq!(health["alerts"][0]["event"], "media_errors_increased");
    assert_eq!(health["collector"]["errors"], json!(["state_write_failed"]));
    assert_eq!(m.events().len(), lines);

    // 書けるようになった周期に、1 件だけ入る
    m.unblock_state("run");
    m.unblock_state("state");
    assert_eq!(m.run().code, 0);
    assert_eq!(m.event("media_errors_increased").len(), 1);
}

#[test]
fn counters_at_the_limit_do_not_overflow() {
    let mut m = Machine::new("e2e-limit");
    m.run();
    let mut state = m.state("run");
    (state.seq, state.last_id) = (u64::MAX, u64::MAX);
    for dir in ["run", "state"] {
        let file = m.root.join(dir).join("state.json");
        fs::write(file, state.to_json().to_string()).unwrap();
    }
    m.smart("nvme0n1", 0, &nvme_json(4));
    assert_eq!(m.run().code, 0);
    let saved = m.state("run");
    assert_eq!((saved.seq, saved.last_id), (u64::MAX, u64::MAX));
    assert_eq!(forget(&m.config, SATA), 0);
}

#[test]
fn truncated_last_line_and_leftover_temporary_files() {
    let mut m = Machine::new("e2e-leftover");
    let history = m.root.join("state/storage-events.jsonl");
    fs::write(&history, "{\"id\":\"old\"}\n{\"id\":\"cut").unwrap();
    for file in [
        "run/state.json.tmp",
        "run/storage-health.json.tmp",
        "state/state.json.tmp",
    ] {
        fs::write(m.root.join(file), "partial").unwrap();
    }
    let out = m.run();
    assert_eq!(out.code, 0);
    assert_eq!(m.health()["collector"]["errors"], json!([]));
    let text = fs::read_to_string(&history).unwrap();
    assert!(text.starts_with("{\"id\":\"old\"}\n{\"id\":\"cut\n{"));
    assert_eq!(m.event("baseline_created").len(), 2);
    assert!(!m.root.join("run/state.json.tmp").exists());
}

#[test]
fn partial_failure_and_all_standby() {
    let mut m = Machine::new("e2e-partial");
    // 終了コード 0 でも判定が欠けていれば、読めていない
    m.smart(
        "sda",
        0,
        &json!({"ata_smart_attributes": sata_json()["ata_smart_attributes"]}),
    );
    assert_eq!(m.run().code, 0);
    let health = m.health();
    assert_eq!(health["status"], "degraded");
    assert_eq!(health["collector"]["ok"], false);
    assert_eq!(health["collector"]["errors"], json!(["smart_read_failed"]));
    assert_eq!(device(&health, "sda")["state"], "read_failed");
    assert_eq!(device(&health, "nvme0n1")["state"], "ok");

    // 全台が停止中(HDD だけの機械にする)
    m.standby("sda");
    fs::remove_file(m.root.join("block/nvme0n1")).unwrap();
    let state = m.root.join("state/state.json");
    fs::remove_file(&state).unwrap();
    fs::remove_file(m.root.join("run/state.json")).unwrap();
    m.run();
    let health = m.health();
    assert_eq!(health["status"], "ok");
    assert_eq!(health["devices"].as_array().unwrap().len(), 1);
    assert_eq!(device(&health, "sda")["state"], "standby");
}

#[test]
fn standby_keeps_the_previous_values() {
    let mut m = Machine::new("e2e-standby");
    m.run();
    m.standby("sda");
    m.run();
    let health = m.health();
    let sda = device(&health, "sda");
    assert_eq!(sda["state"], "standby");
    assert_eq!(sda["temperature_c"], 33);
    assert_eq!(sda["metrics"]["reallocated"], 0);
    assert_eq!(sda["read_at"], "2026-01-02T03:04:05+09:00");
    assert_eq!(health["status"], "ok");
}

#[test]
fn unwritable_state_dir_still_updates_health() {
    let mut m = Machine::new("e2e-readonly");
    fs::write(m.root.join("not-a-dir"), "").unwrap();
    m.config.state_dir = m.root.join("not-a-dir");
    assert_eq!(m.run().code, 0);
    let health = m.health();
    assert_eq!(
        health["collector"]["errors"],
        json!(["state_write_failed", "history_write_failed"])
    );
    assert_eq!(health["status"], "degraded");
    let pending = m.state("run").pending;
    assert_eq!(pending.len(), 2);

    // /run の state で続け、アラートも出る
    m.smart("nvme0n1", 0, &nvme_json(4));
    m.run();
    assert_eq!(m.health()["status"], "critical");
    assert_eq!(m.state("run").pending.len(), 3);

    // 書けるようになったら、同じ id で書く
    m.config.state_dir = m.root.join("state");
    m.run();
    assert_eq!(m.events()[0]["id"], pending[0]["id"]);
    assert_eq!(m.events().len(), 3);
    assert_eq!(m.health()["collector"]["errors"], json!([]));
}

#[test]
fn unwritable_history_is_reported_and_full_pending_is_cut() {
    let mut m = Machine::new("e2e-history");
    fs::create_dir(m.root.join("state/storage-events.jsonl")).unwrap();
    m.run();
    assert_eq!(
        m.health()["collector"]["errors"],
        json!(["history_write_failed"])
    );
    let mut state = m.state("run");
    state.seq += 1;
    state.pending = (0..judge::MAX_PENDING).map(|i| json!({"n": i})).collect();
    fs::write(m.root.join("run/state.json"), state.to_json().to_string()).unwrap();
    m.smart("nvme0n1", 0, &nvme_json(4));
    m.run();
    assert_eq!(
        m.health()["collector"]["errors"],
        json!(["pending_dropped", "history_write_failed"])
    );
    let pending = m.state("state").pending;
    assert_eq!(pending.len(), judge::MAX_PENDING);
    assert_eq!(pending[0]["n"], 1);
}

#[test]
fn hung_and_noisy_drives_do_not_stop_the_others() {
    let mut m = Machine::new("e2e-hung");
    fs::write(m.root.join("smart/nvme0n1.sh"), "exec /bin/sleep 5\n").unwrap();
    m.config.drive_timeout = Duration::from_secs(2);
    assert_eq!(m.run().code, 0);
    let health = m.health();
    assert_eq!(device(&health, "nvme0n1")["state"], "read_failed");
    assert_eq!(device(&health, "sda")["state"], "ok");

    fs::write(
        m.root.join("smart/nvme0n1.sh"),
        "exec /usr/bin/head -c 2000000 /dev/zero\n",
    )
    .unwrap();
    m.run();
    let health = m.health();
    assert_eq!(device(&health, "nvme0n1")["state"], "read_failed");
    assert_eq!(device(&health, "sda")["state"], "ok");
    // 3 周期続いたら警告
    m.run();
    assert_eq!(m.health()["status"], "warning");
    assert_eq!(m.health()["alerts"][0]["event"], "smart_read_failed");
}

#[test]
fn journal_failure_is_reported() {
    let mut m = Machine::new("e2e-journal");
    m.config.journalctl = m.root.join("missing");
    m.run();
    assert_eq!(m.health()["collector"]["errors"], json!(["journal_failed"]));
    assert_eq!(m.health()["status"], "degraded");
}

#[test]
fn standby_after_reboot_is_not_missing_but_absence_is() {
    let mut m = Machine::new("e2e-reboot");
    m.run();
    m.reboot();
    m.standby("sda");
    m.run();
    m.run();
    assert_eq!(m.health()["alerts"], json!([]));
    assert_eq!(device(&m.health(), "sda")["state"], "standby");

    fs::remove_file(m.root.join("block/sda")).unwrap();
    m.run();
    assert_eq!(m.health()["alerts"], json!([]));
    assert_eq!(device(&m.health(), "sda")["state"], "missing");
    m.run();
    let health = m.health();
    assert_eq!(health["alerts"][0]["event"], "device_missing");
    assert_eq!(health["alerts"][0]["title"], "sda が見つかりません");
    assert_eq!(health["status"], "critical");
}

#[test]
fn previous_boot_lines_and_usb_reusing_a_name() {
    let mut m = Machine::new("e2e-boots");
    m.run();
    let before = ("c1", T0 + 100, BOOT, "ata3: hard resetting link");
    m.reboot();
    // 再起動の直前の行と、sda を使い回した USB メモリの行
    fs::remove_file(m.root.join("block/sda")).unwrap();
    add(
        &m.root,
        "sda",
        "devices/pci0000:00/0000:00:14.0/usb2/2-1/host6/target6:0:0/6:0:0:0/block/sda",
    );
    m.journal(&[
        before,
        ("c2", T0 + 200, BOOT2, "I/O error, dev sda, sector 1"),
    ]);
    m.run();
    let reset = m.event("kernel_link_reset");
    assert_eq!(reset[0]["serial"], SATA);
    assert_eq!(reset[0]["severity"], "warning");
    let usb = m.event("kernel_io_error");
    assert_eq!(usb[0]["severity"], "info");
    assert_eq!(usb[0].get("serial"), None);
    let alerts = m.health()["alerts"].clone();
    assert_eq!(alerts.as_array().unwrap().len(), 1);
    let boots: Vec<_> = m
        .state("run")
        .boots
        .into_iter()
        .map(|b| b.boot_id)
        .collect();
    assert_eq!(boots, [BOOT, BOOT2]);
}

#[test]
fn broken_state_starts_over() {
    let mut m = Machine::new("e2e-broken");
    fs::write(m.root.join("state/state.json"), "{").unwrap();
    m.smart("nvme0n1", 0, &nvme_json(40));
    m.run();
    let health = m.health();
    assert_eq!(health["alerts"][0]["event"], "state_lost");
    assert_eq!(health["status"], "warning");
    assert_eq!(health["alerts"].as_array().unwrap().len(), 1);
    assert_eq!(
        fs::read_to_string(m.root.join("state/state.json.broken")).unwrap(),
        "{"
    );
    // 片方が壊れていても、もう片方が読めれば使う
    fs::write(m.root.join("state/state.json"), "{").unwrap();
    m.run();
    assert_eq!(m.health()["alerts"].as_array().unwrap().len(), 1);
    assert_eq!(m.event("state_lost").len(), 1);
}

#[test]
fn lock_is_exclusive() {
    let mut m = Machine::new("e2e-lock");
    let held = store::lock(&m.root.join("run/lock")).unwrap().unwrap();
    let out = m.run();
    assert_eq!((out.code, out.health), (0, None));
    assert!(!m.root.join("run/storage-health.json").exists());
    assert_eq!(forget(&m.config, SATA), 1);
    drop(held);
    assert_eq!(m.run().code, 0);
}

#[test]
fn unwritable_run_dir_exits_1() {
    let mut m = Machine::new("e2e-norun");
    m.config.run_dir = m.root.join("missing");
    assert_eq!(m.run().code, 1);
    // /run の書き込みだけができないときも 1。履歴は残す
    let mut m = Machine::new("e2e-norun2");
    fs::create_dir(m.root.join("run/storage-health.json")).unwrap();
    assert_eq!(m.run().code, 1);
    assert_eq!(m.event("baseline_created").len(), 2);
}

#[test]
fn dry_run_writes_nothing() {
    let mut m = Machine::new("e2e-dry");
    fs::write(m.root.join("state/state.json"), "{").unwrap();
    m.config.dry_run = true;
    m.config.run_dir = m.root.join("missing");
    let out = m.run();
    assert_eq!(out.code, 0);
    let health = out.health.unwrap();
    assert_eq!(health["devices"].as_array().unwrap().len(), 2);
    let names = |dir: &str| {
        let mut names: Vec<_> = fs::read_dir(m.root.join(dir))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        names.sort();
        names
    };
    assert_eq!(names("state"), ["state.json"]);
    assert!(!m.root.join("missing").exists());
}

#[test]
fn forget_removes_values_and_alerts_but_not_history() {
    let mut m = Machine::new("e2e-forget");
    m.run();
    fs::remove_file(m.root.join("block/sda")).unwrap();
    m.run();
    m.run();
    assert_eq!(m.health()["status"], "critical");
    let lines = m.events().len();
    assert_eq!(forget(&m.config, "FAKESATA9999"), 1);
    assert_eq!(forget(&m.config, SATA), 0);
    assert_eq!(m.events().len(), lines);
    assert!(!m.state("state").drives.contains_key(SATA));
    m.run();
    let health = m.health();
    assert_eq!(health["status"], "ok");
    assert_eq!(health["devices"].as_array().unwrap().len(), 1);
}

#[test]
fn forget_can_be_rerun_after_writing_only_one_state() {
    for (blocked, written) in [("state", "run"), ("run", "state")] {
        let mut m = Machine::new("e2e-forget-half");
        m.run();
        m.block_state(blocked);
        assert_eq!(forget(&m.config, SATA), 1);
        assert!(!m.state(written).drives.contains_key(SATA), "{blocked}");
        assert!(m.state(blocked).drives.contains_key(SATA), "{blocked}");

        m.unblock_state(blocked);
        assert_eq!(forget(&m.config, SATA), 0, "{blocked}");
        for dir in ["run", "state"] {
            assert!(!m.state(dir).drives.contains_key(SATA), "{blocked} {dir}");
        }
        // どちらにも無くなれば、知らないシリアル
        assert_eq!(forget(&m.config, SATA), 1);
    }
}

#[test]
fn command_line_runs_a_collection() {
    let m = Machine::new("e2e-cli");
    let args: Vec<std::ffi::OsString> = [
        ("--state-dir", &m.config.state_dir),
        ("--run-dir", &m.config.run_dir),
        ("--sys-block", &m.config.sys_block),
        ("--smartctl", &m.config.smartctl),
        ("--journalctl", &m.config.journalctl),
    ]
    .iter()
    .flat_map(|(flag, path)| [(*flag).into(), path.as_os_str().to_owned()])
    .collect();
    assert_eq!(crate::cli::run(&args), 0);
    assert_eq!(m.health()["devices"].as_array().unwrap().len(), 2);
}
