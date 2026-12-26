//! カーネルログの読み取りと集約。`journalctl _TRANSPORT=kernel` を前回の cursor の続きから読み、
//! ドライブの異常の行を、1 回の収集の中で起動・ドライブ・event ごとにまとめる。
//!
//! カーネルの行にはプロセス名やパスが混じりうるので、照合は行の先頭から固定部分の終わりまで行う。

use crate::child::{self, LinesEnd};
use crate::discover::{Discovery, Drive, Kind, kind_of_name};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::io;
use std::path::Path;
use std::time::Duration;

pub const DEFAULT_JOURNALCTL: &str = "/usr/bin/journalctl";
pub const DEFAULT_BOOT_ID: &str = "/proc/sys/kernel/random/boot_id";
/// 1 回に読む行数と時間の上限。
pub const MAX_LINES: usize = 200_000;
pub const TIMEOUT: Duration = Duration::from_secs(30);
/// これ以上空いた行は、別の件にする。
pub const GROUP_GAP_US: u64 = 10 * 60 * 1_000_000;
/// `detail` に残す長さ。
const MAX_DETAIL_CHARS: usize = 160;

/// 次に読み始める位置。state に保存する。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Position {
    /// 最後に処理した行の `__CURSOR`
    pub cursor: String,
    /// 最後に処理した行の時刻(UNIX マイクロ秒)
    pub last_us: u64,
}

/// カーネルの行に出る名前から分かるドライブ。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriveRef {
    pub serial: String,
    /// `sda`、`nvme1n1` などのディスク名
    pub name: String,
}

/// 鍵はディスク名・ata のポート・nvme のコントローラー名。state に保存する。
pub type DeviceMap = BTreeMap<String, DriveRef>;

/// 今の sysfs の対応表を作る。
pub fn device_map(drives: &[Drive]) -> DeviceMap {
    let mut map = DeviceMap::new();
    for d in drives {
        let r = DriveRef {
            serial: d.serial.clone(),
            name: d.name.clone(),
        };
        for key in [Some(&d.name), d.controller.as_ref(), d.ata_port.as_ref()]
            .into_iter()
            .flatten()
        {
            map.insert(key.clone(), r.clone());
        }
    }
    map
}

/// 1 回の起動の対応表。state に保存する。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootMap {
    /// ハイフン無し
    pub boot_id: String,
    pub devices: DeviceMap,
}

/// 今の起動の表を作る。`saved` は state に残した**同じ起動の**表で、今の sysfs を重ねる
/// (外れたドライブの行も拾う)。同じ鍵は今の表を使う。ただし、その名前を今は対象外の機器
/// (USB など)が使っていれば、残した対応を捨てる。
pub fn merge_device_map(saved: Option<&DeviceMap>, found: &Discovery) -> DeviceMap {
    let mut map = saved.cloned().unwrap_or_default();
    for name in &found.others {
        map.remove(name);
    }
    map.extend(device_map(&found.drives));
    map
}

/// journal の `_BOOT_ID`(ハイフン無し)の形にそろえる。
pub fn normalize_boot_id(id: &str) -> String {
    id.trim()
        .chars()
        .filter(|&c| c != '-')
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// 今の起動の boot id を読む。
pub fn read_boot_id(path: &Path) -> io::Result<String> {
    Ok(normalize_boot_id(&std::fs::read_to_string(path)?))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KernelEventKind {
    IoError,
    FsError,
    LinkReset,
}

impl KernelEventKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::IoError => "kernel_io_error",
            Self::FsError => "kernel_fs_error",
            Self::LinkReset => "kernel_link_reset",
        }
    }
}

/// まとめた 1 件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KernelEvent {
    pub kind: KernelEventKind,
    /// 対応できればディスク名。できなければ行に出た名前(パーティションは親、`ata3.00` は `ata3`)
    pub device: String,
    /// 内蔵ドライブに対応できたときだけ。アラートにするのはこれがある件だけ
    pub drive: Option<DriveRef>,
    /// ハイフン無し
    pub boot_id: String,
    pub count: u64,
    pub first_us: u64,
    pub last_us: u64,
    /// 最初の収集より前の行。履歴だけに入れる
    pub backfill: bool,
    /// 最初の行の原文(制御文字を除いて 160 文字まで)。履歴の `detail` 以外に出さない
    pub detail: String,
}

/// 行を解釈するのに要る、収集側の情報。
#[derive(Debug, Clone, Copy)]
pub struct Context<'a> {
    /// 起動ごとの対応表。今の起動の分は `merge_device_map` の結果。表の無い起動の行は対応させない
    pub boots: &'a [BootMap],
    /// 最初に収集した時刻。これより前の行は backfill
    pub backfill_before_us: u64,
}

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub max_lines: usize,
    pub timeout: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_lines: MAX_LINES,
            timeout: TIMEOUT,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Journal {
    pub events: Vec<KernelEvent>,
    /// 次に読み始める位置。何も読めなければ前回のまま
    pub position: Option<Position>,
    /// 前回の続きの行が消えていた(`journal_gap`)
    pub gap: bool,
    /// 上限で打ち切った(`journal_truncated`)。残りは次の周期に読む
    pub truncated: bool,
    /// journalctl が失敗した(`journal_failed`)。読めた行の分は `events` と `position` に入っている
    pub failed: bool,
}

/// 行に出た名前をディスク名の形にする(パーティション → 親)。
fn parent(token: &str) -> &str {
    let trimmed = token.trim_end_matches(|c: char| c.is_ascii_digit());
    let candidate = match kind_of_name(trimmed) {
        // sda1 → sda
        Some(Kind::Sata) => Some(trimmed),
        // nvme1n1p2 → nvme1n1
        _ => trimmed.strip_suffix('p'),
    };
    match candidate {
        Some(c) if c != token && kind_of_name(c).is_some() => c,
        _ => token,
    }
}

/// 行に出たデバイス名として扱えるか。`loop`・`dm-`・`sr` は捨てる。
fn device_token(token: &str) -> Option<&str> {
    let shaped = !token.is_empty()
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    let ignored = token.starts_with("loop")
        || token.starts_with("dm-")
        || token
            .strip_prefix("sr")
            .is_some_and(|r| r.starts_with(|c: char| c.is_ascii_digit()));
    (shaped && !ignored).then_some(token)
}

/// `<デバイス><sep><数字>` の形なら、デバイス名。
fn before_number<'a>(rest: &'a str, sep: &str) -> Option<&'a str> {
    let (dev, after) = rest.split_once(sep)?;
    after
        .starts_with(|c: char| c.is_ascii_digit())
        .then(|| device_token(dev))
        .flatten()
}

fn leading_digits(s: &str) -> usize {
    s.bytes().take_while(u8::is_ascii_digit).count()
}

/// 1 行目を照合して、event と名前を返す。
fn match_line(message: &str) -> Option<(KernelEventKind, &str)> {
    use KernelEventKind::{FsError, IoError, LinkReset};
    let line = message.split('\n').next().unwrap_or_default();

    for prefix in ["I/O error, dev ", "critical medium error, dev "] {
        if let Some(rest) = line.strip_prefix(prefix) {
            return before_number(rest, ", sector ").map(|d| (IoError, d));
        }
    }
    if let Some(rest) = line.strip_prefix("Buffer I/O error on dev ") {
        return before_number(rest, ", logical block ").map(|d| (IoError, d));
    }
    if let Some(rest) = line.strip_prefix("EXT4-fs error (device ") {
        let (dev, after) = rest.split_once(')')?;
        if !after.starts_with(": ") && !after.starts_with(" in ") {
            return None;
        }
        return device_token(dev).map(|d| (FsError, d));
    }
    if let Some(rest) = line.strip_prefix("EXT4-fs (") {
        let (dev, after) = rest.split_once("): ")?;
        if !after.starts_with("Remounting filesystem read-only") {
            return None;
        }
        return device_token(dev).map(|d| (FsError, d));
    }
    if let Some(rest) = line.strip_prefix("nvme nvme") {
        let n = leading_digits(rest);
        let after = rest[n..].strip_prefix(": ")?;
        // "]: " は `<プロセス名>[pid]: segfault …` の形。ドライバの行には無い
        if n == 0 || after.contains("]: ") {
            return None;
        }
        let hit = (after.starts_with("I/O ") && after.contains(" timeout"))
            || after.contains("resetting controller")
            || after.contains("reset controller")
            || after.starts_with("controller is down")
            || after.starts_with("Device not ready");
        return hit.then(|| (LinkReset, &line["nvme ".len().."nvme nvme".len() + n]));
    }
    if let Some(rest) = line.strip_prefix("ata") {
        let n = leading_digits(rest);
        if n == 0 {
            return None;
        }
        let port = &line[.."ata".len() + n];
        let mut after = &rest[n..];
        if let Some(sub) = after.strip_prefix('.') {
            let m = leading_digits(sub);
            if m == 0 {
                return None;
            }
            after = &sub[m..];
        }
        let after = after.strip_prefix(": ")?;
        let hit = after.starts_with("exception Emask 0x")
            || after.starts_with("failed command: ")
            || after.starts_with("hard resetting link");
        return hit.then_some((LinkReset, port));
    }
    None
}

fn detail_of(message: &str) -> String {
    message
        .split('\n')
        .next()
        .unwrap_or_default()
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_DETAIL_CHARS)
        .collect()
}

/// まとめる鍵: boot id・ドライブ(対応できたか、シリアルか名前)・event・backfill。
type GroupKey = (String, bool, String, KernelEventKind, bool);

/// 行を 1 つずつ受け取る。
struct Collector<'a> {
    ctx: Context<'a>,
    /// 最初の行が、この cursor なら続き
    expect: Option<&'a str>,
    /// この時刻以前の行は処理済みとして捨てる(続きの行が消えていたとき)
    drop_until: Option<u64>,
    previous_us: u64,
    position: Option<Position>,
    gap: bool,
    seen: bool,
    events: Vec<KernelEvent>,
    latest: HashMap<GroupKey, usize>,
}

impl<'a> Collector<'a> {
    fn new(ctx: Context<'a>, previous: Option<&'a Position>, with_cursor: bool) -> Self {
        Self {
            ctx,
            expect: previous.filter(|_| with_cursor).map(|p| p.cursor.as_str()),
            drop_until: previous.filter(|_| !with_cursor).map(|p| p.last_us),
            previous_us: previous.map_or(0, |p| p.last_us),
            position: previous.cloned(),
            gap: false,
            seen: false,
            events: Vec::new(),
            latest: HashMap::new(),
        }
    }

    fn line(&mut self, line: &[u8]) {
        let Ok(json) = serde_json::from_slice::<Value>(line) else {
            return;
        };
        let (Some(cursor), Some(ts)) = (
            json["__CURSOR"].as_str(),
            json["__REALTIME_TIMESTAMP"]
                .as_str()
                .and_then(|s| s.parse::<u64>().ok()),
        ) else {
            return;
        };
        self.seen = true;
        if let Some(expect) = self.expect.take() {
            if cursor == expect {
                return;
            }
            self.gap = true;
            self.drop_until = Some(self.previous_us);
        }
        let dropped = self.drop_until.is_some_and(|t| ts <= t);
        self.position = Some(Position {
            cursor: cursor.to_string(),
            // 捨てた行で時刻を戻さない
            last_us: if dropped { self.previous_us } else { ts },
        });
        if dropped {
            return;
        }
        // 長すぎる行は null、印字できない文字があるとバイトの配列になる。飛ばす
        let Some(message) = json["MESSAGE"].as_str() else {
            return;
        };
        let Some((kind, token)) = match_line(message) else {
            return;
        };
        let boot_id = normalize_boot_id(json["_BOOT_ID"].as_str().unwrap_or_default());
        self.add(kind, parent(token), boot_id, ts, message);
    }

    fn add(&mut self, kind: KernelEventKind, key: &str, boot_id: String, ts: u64, message: &str) {
        // 起動ごとに名前の割り当てが違いうるので、その起動の表で対応させる
        let drive = self
            .ctx
            .boots
            .iter()
            .find(|b| !boot_id.is_empty() && b.boot_id == boot_id)
            .and_then(|b| b.devices.get(key).cloned());
        let device = drive.as_ref().map_or(key, |d| &d.name).to_string();
        let backfill = ts < self.ctx.backfill_before_us;
        let group = (
            boot_id.clone(),
            drive.is_some(),
            drive.as_ref().map_or(&device, |d| &d.serial).clone(),
            kind,
            backfill,
        );
        if let Some(&i) = self.latest.get(&group) {
            let e = &mut self.events[i];
            if ts.saturating_sub(e.last_us) < GROUP_GAP_US {
                e.count += 1;
                e.first_us = e.first_us.min(ts);
                e.last_us = e.last_us.max(ts);
                return;
            }
        }
        self.latest.insert(group, self.events.len());
        self.events.push(KernelEvent {
            kind,
            device,
            drive,
            boot_id,
            count: 1,
            first_us: ts,
            last_us: ts,
            backfill,
            detail: detail_of(message),
        });
    }
}

/// journalctl を 1 回走らせる。`with_cursor` が false で `previous` があれば、前回の時刻以前を捨てる。
fn run<'a>(
    journalctl: &Path,
    previous: Option<&'a Position>,
    with_cursor: bool,
    ctx: Context<'a>,
    limits: Limits,
) -> (Collector<'a>, Option<LinesEnd>) {
    let mut collector = Collector::new(ctx, previous, with_cursor);
    let cursor = previous
        .filter(|_| with_cursor)
        .map(|p| format!("--cursor={}", p.cursor));
    let mut args = vec![
        "_TRANSPORT=kernel",
        "-o",
        "json",
        "--output-fields=MESSAGE,_BOOT_ID",
    ];
    args.extend(cursor.as_deref());
    let end = child::lines(
        journalctl,
        &args,
        limits.max_lines,
        limits.timeout,
        &mut |line| collector.line(line),
    );
    (collector, end.ok())
}

/// 前回の続きを読む。`previous` が無ければ、残っているログを全部読む。
pub fn read(
    journalctl: &Path,
    previous: Option<&Position>,
    ctx: Context<'_>,
    limits: Limits,
) -> Journal {
    let (mut collector, mut end) = run(journalctl, previous, true, ctx, limits);
    let failed = |end: Option<LinesEnd>| {
        !matches!(
            end,
            Some(LinesEnd::Exited(Some(0))) | Some(LinesEnd::Truncated)
        )
    };
    // cursor の形が壊れていると失敗する。cursor なしで読み直して、前回の時刻以前を捨てる
    if previous.is_some()
        && !collector.seen
        && matches!(end, Some(LinesEnd::Exited(_)))
        && failed(end)
    {
        (collector, end) = run(journalctl, previous, false, ctx, limits);
        collector.gap = collector.seen || !failed(end);
    }
    Journal {
        events: collector.events,
        position: collector.position,
        gap: collector.gap,
        truncated: end == Some(LinesEnd::Truncated),
        failed: failed(end),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil;
    use serde_json::json;
    use std::path::PathBuf;

    const BOOT: &str = "0123456789abcdef0123456789abcdef";
    const BOOT_HYPHEN: &str = "01234567-89ab-cdef-0123-456789abcdef";
    const OLD_BOOT: &str = "ffffffffffffffffffffffffffffffff";
    const T0: u64 = 1_700_000_000_000_000;
    const SEC: u64 = 1_000_000;

    fn drive(name: &str, serial: &str, controller: Option<&str>, port: Option<&str>) -> Drive {
        Drive {
            name: name.into(),
            kind: kind_of_name(name).unwrap(),
            serial: serial.into(),
            model: String::new(),
            rotational: false,
            controller: controller.map(String::from),
            ata_port: port.map(String::from),
            power_status: None,
        }
    }

    fn drives() -> Vec<Drive> {
        vec![
            drive("nvme1n1", "FAKENVME0001", Some("nvme1"), None),
            drive("sda", "FAKESATA0001", None, Some("ata3")),
        ]
    }

    fn entry(cursor: u32, ts: u64, boot: &str, message: &str) -> Value {
        json!({
            "__CURSOR": format!("c{cursor}"),
            "__REALTIME_TIMESTAMP": ts.to_string(),
            "_BOOT_ID": boot,
            "MESSAGE": message,
        })
    }

    /// `(時刻の秒, 行)` を今の起動の行にする。cursor は 1 から。
    fn entries(lines: &[(u64, &str)]) -> Vec<Value> {
        lines
            .iter()
            .enumerate()
            .map(|(i, (s, m))| entry(i as u32 + 1, T0 + s * SEC, BOOT, m))
            .collect()
    }

    fn position(cursor: u32, ts: u64) -> Position {
        Position {
            cursor: format!("c{cursor}"),
            last_us: ts,
        }
    }

    /// 偽の journalctl。`--cursor` の有無で出すものを変える。引数は `args` に追記する。
    struct Fake {
        dir: PathBuf,
        program: PathBuf,
    }

    fn fake_with(with_cursor: &str, without: &str) -> Fake {
        let dir = testutil::dir("journal");
        let body = format!(
            "echo \"$*\" >> {d}/args\ncase \"$*\" in\n*--cursor=*) {with_cursor} ;;\n*) {without} ;;\nesac",
            d = dir.display()
        );
        let program = testutil::script(&dir, "journalctl", &body);
        Fake { dir, program }
    }

    fn fake(lines: &[Value]) -> Fake {
        let dir = testutil::dir("journal-data");
        let data = dir.join("lines");
        let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
        std::fs::write(&data, text).unwrap();
        let cat = format!("/bin/cat {}", data.display());
        fake_with(&cat, &cat)
    }

    fn read_with(
        program: &Path,
        previous: Option<&Position>,
        backfill_before_us: u64,
        limits: Limits,
    ) -> Journal {
        let boots = [BootMap {
            boot_id: BOOT.into(),
            devices: device_map(&drives()),
        }];
        let ctx = Context {
            boots: &boots,
            backfill_before_us,
        };
        read(program, previous, ctx, limits)
    }

    fn read_fake(lines: &[Value], previous: Option<&Position>) -> Journal {
        read_with(&fake(lines).program, previous, 0, Limits::default())
    }

    const INCIDENT: [&str; 17] = [
        "ata3.00: exception Emask 0x0 SAct 0x7c000 SErr 0x50000 action 0x6 frozen",
        "ata3: SError: { PHYRdyChg CommWake }",
        "ata3.00: failed command: WRITE FPDMA QUEUED",
        "ata3.00: cmd 61/10:70:00:00:00/00:00:00:00:00/40 tag 14 ncq dma 8192 out",
        "ata3.00: status: { DRDY }",
        "ata3.00: failed command: WRITE FPDMA QUEUED",
        "ata3.00: status: { DRDY }",
        "ata3.00: failed command: WRITE FPDMA QUEUED",
        "ata3.00: status: { DRDY }",
        "ata3.00: failed command: WRITE FPDMA QUEUED",
        "ata3.00: status: { DRDY }",
        "ata3.00: failed command: WRITE FPDMA QUEUED",
        "ata3: hard resetting link",
        "ata3: SATA link up 6.0 Gbps (SStatus 133 SControl 300)",
        "ata3.00: configured for UDMA/133",
        "ata3: EH complete",
        "sd 2:0:0:0: [sda] Synchronizing SCSI cache",
    ];

    #[test]
    fn one_incident_becomes_one_event() {
        let lines: Vec<(u64, &str)> = INCIDENT.iter().map(|m| (0, *m)).collect();
        let got = read_fake(&entries(&lines), None);
        assert_eq!(
            got.events,
            vec![KernelEvent {
                kind: KernelEventKind::LinkReset,
                device: "sda".into(),
                drive: Some(DriveRef {
                    serial: "FAKESATA0001".into(),
                    name: "sda".into()
                }),
                boot_id: BOOT.into(),
                count: 7,
                first_us: T0,
                last_us: T0,
                backfill: false,
                detail: INCIDENT[0].into(),
            }]
        );
        assert_eq!(got.position, Some(position(17, T0)));
        assert!(!got.gap && !got.truncated && !got.failed);
    }

    #[test]
    fn matches_each_form() {
        use KernelEventKind::{FsError, IoError, LinkReset};
        let cases = [
            (
                "I/O error, dev sda, sector 123 op 0x1:(WRITE)",
                IoError,
                "sda",
            ),
            (
                "critical medium error, dev nvme1n1, sector 5",
                IoError,
                "nvme1n1",
            ),
            (
                "Buffer I/O error on dev sda1, logical block 0, async page read",
                IoError,
                "sda1",
            ),
            (
                "Buffer I/O error on device sda1, logical block 0",
                IoError,
                "",
            ),
            (
                "EXT4-fs error (device nvme1n1p2): ext4_find_entry:1: comm x",
                FsError,
                "nvme1n1p2",
            ),
            (
                "EXT4-fs error (device sda1) in ext4_reserve_inode_write:5792: IO failure",
                FsError,
                "sda1",
            ),
            ("EXT4-fs error (device sda1) x", FsError, ""),
            ("ata3.00: hard resetting link", LinkReset, "ata3"),
            (
                "EXT4-fs (sda1): Remounting filesystem read-only",
                FsError,
                "sda1",
            ),
            ("ata3: exception Emask 0x10 SAct 0x0", LinkReset, "ata3"),
            ("ata12.01: failed command: READ DMA", LinkReset, "ata12"),
            (
                "nvme nvme1: I/O tag 1 (1001) QID 3 timeout, aborting",
                LinkReset,
                "nvme1",
            ),
            (
                "nvme nvme1: I/O 5 QID 0 timeout, reset controller",
                LinkReset,
                "nvme1",
            ),
            ("nvme nvme10: resetting controller", LinkReset, "nvme10"),
            (
                "nvme nvme1: controller is down; will reset: CSTS=0xffffffff",
                LinkReset,
                "nvme1",
            ),
            (
                "nvme nvme1: Device not ready; aborting reset, CSTS=0x1",
                LinkReset,
                "nvme1",
            ),
        ];
        for (message, kind, token) in cases {
            let want = (!token.is_empty()).then_some((kind, token));
            assert_eq!(match_line(message), want, "{message}");
        }
    }

    #[test]
    fn user_chosen_names_do_not_match() {
        // 行の先頭は、一般ユーザーが決められるプロセス名(15 文字まで)になりうる
        let segfault = "[123]: segfault at 0 ip 0 sp 0 error 4 in reset controller timeout";
        for name in [
            "I/O error, dev ",
            "nvme nvme0: I/O",
            "nvme nvme0: ",
            "ata3: exception",
            "ata3.00: ",
            "EXT4-fs (sda): ",
            "EXT4-fs error (",
        ] {
            assert!(name.len() <= 15, "{name}");
            assert_eq!(match_line(&format!("{name}{segfault}")), None, "{name}");
        }
        for message in [
            "x: I/O error, dev sda, sector 1",
            "usb 1-1: reset controller",
            "ata3: EH complete",
            "EXT4-fs (sda1): mounted filesystem",
            "harmless\nI/O error, dev sda, sector 1",
        ] {
            assert_eq!(match_line(message), None, "{message}");
        }
    }

    #[test]
    fn partitions_ports_and_controllers_map_to_the_drive() {
        let got = read_fake(
            &entries(&[
                (0, "I/O error, dev sda1, sector 1"),
                (1, "I/O error, dev sda, sector 2"),
                (2, "EXT4-fs (nvme1n1p2): Remounting filesystem read-only"),
                (3, "nvme nvme1: resetting controller"),
            ]),
            None,
        );
        let summary: Vec<_> = got
            .events
            .iter()
            .map(|e| (e.kind.name(), e.device.as_str(), e.drive.is_some(), e.count))
            .collect();
        assert_eq!(
            summary,
            [
                ("kernel_io_error", "sda", true, 2),
                ("kernel_fs_error", "nvme1n1", true, 1),
                ("kernel_link_reset", "nvme1n1", true, 1),
            ]
        );
    }

    #[test]
    fn unknown_and_ignored_devices() {
        let got = read_fake(
            &entries(&[
                // 抜いた USB メモリ(表に無い)
                (0, "I/O error, dev sdb, sector 1"),
                (0, "Buffer I/O error on dev sdb1, logical block 2"),
                (0, "I/O error, dev loop0, sector 1"),
                (0, "Buffer I/O error on dev dm-0, logical block 1"),
                (0, "I/O error, dev sr0, sector 1"),
                (0, "I/O error, dev mmcblk0, sector 1"),
                (0, "ata9: hard resetting link"),
            ]),
            None,
        );
        let summary: Vec<_> = got
            .events
            .iter()
            .map(|e| (e.device.as_str(), e.drive.is_some(), e.count))
            .collect();
        assert_eq!(
            summary,
            [("sdb", false, 2), ("mmcblk0", false, 1), ("ata9", false, 1)]
        );
    }

    #[test]
    fn boot_without_a_map_keeps_only_name_and_boot() {
        let lines = [
            entry(1, T0, OLD_BOOT, "ata3: hard resetting link"),
            entry(2, T0 + SEC, BOOT, "ata3: hard resetting link"),
        ];
        let got = read_fake(&lines, None);
        assert_eq!(got.events.len(), 2);
        assert_eq!(got.events[0].device, "ata3");
        assert_eq!(got.events[0].drive, None);
        assert_eq!(got.events[0].boot_id, OLD_BOOT);
        assert_eq!(got.events[1].device, "sda");
        assert!(got.events[1].drive.is_some());
    }

    #[test]
    fn previous_boot_uses_its_own_map() {
        // 前の起動では ata3 に別のドライブがいた
        let boots = [
            BootMap {
                boot_id: OLD_BOOT.into(),
                devices: device_map(&[drive("sdb", "FAKESATA0009", None, Some("ata3"))]),
            },
            BootMap {
                boot_id: BOOT.into(),
                devices: device_map(&drives()),
            },
        ];
        let ctx = Context {
            boots: &boots,
            backfill_before_us: 0,
        };
        let lines = [
            entry(1, T0, OLD_BOOT, "ata3: hard resetting link"),
            entry(2, T0 + SEC, BOOT, "ata3: hard resetting link"),
        ];
        let got = read(&fake(&lines).program, None, ctx, Limits::default());
        let serials: Vec<_> = got
            .events
            .iter()
            .map(|e| e.drive.as_ref().unwrap().serial.as_str())
            .collect();
        assert_eq!(serials, ["FAKESATA0009", "FAKESATA0001"]);
    }

    fn found(drives: Vec<Drive>, others: &[&str]) -> Discovery {
        Discovery {
            drives,
            others: others.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn saved_map_is_overlaid_with_sysfs() {
        let saved = device_map(&[drive("sdc", "FAKESATA0009", None, Some("ata5"))]);
        let merged = merge_device_map(Some(&saved), &found(drives(), &[]));
        // 外れたドライブの対応は残る
        assert_eq!(merged["ata5"].serial, "FAKESATA0009");
        assert_eq!(merged["sdc"].name, "sdc");
        assert_eq!(merged["ata3"].serial, "FAKESATA0001");
        assert_eq!(merged["nvme1"].name, "nvme1n1");
        assert_eq!(
            merge_device_map(None, &found(drives(), &[])),
            device_map(&drives())
        );
    }

    #[test]
    fn name_reused_by_usb_drops_the_saved_mapping() {
        let saved = device_map(&drives());
        // 内蔵の sda が外れ、USB メモリが sda になった
        let nvme = drives().into_iter().filter(|d| d.kind == Kind::Nvme);
        let merged = merge_device_map(Some(&saved), &found(nvme.collect(), &["loop0", "sda"]));
        assert_eq!(merged.get("sda"), None);
        // ポートの行は、外れたドライブのもののまま
        assert_eq!(merged["ata3"].serial, "FAKESATA0001");

        let boots = [BootMap {
            boot_id: BOOT.into(),
            devices: merged,
        }];
        let ctx = Context {
            boots: &boots,
            backfill_before_us: 0,
        };
        let lines = entries(&[(0, "I/O error, dev sda1, sector 1")]);
        let got = read(&fake(&lines).program, None, ctx, Limits::default());
        assert_eq!(got.events[0].drive, None);
    }

    #[test]
    fn excluded_nvme_controller_drops_the_saved_mapping() {
        let saved = device_map(&drives());
        let sata = drives().into_iter().filter(|d| d.kind == Kind::Sata);
        let merged = merge_device_map(Some(&saved), &found(sata.collect(), &["nvme1", "nvme1n1"]));
        assert!(!merged.contains_key("nvme1") && !merged.contains_key("nvme1n1"));
        assert!(merged.contains_key("ata3"));
    }

    #[test]
    fn groups_split_after_ten_minutes() {
        let reset = "ata3: hard resetting link";
        let got = read_fake(&entries(&[(0, reset), (599, reset), (1199, reset)]), None);
        let counts: Vec<_> = got
            .events
            .iter()
            .map(|e| (e.count, e.first_us, e.last_us))
            .collect();
        assert_eq!(
            counts,
            [
                (2, T0, T0 + 599 * SEC),
                (1, T0 + 1199 * SEC, T0 + 1199 * SEC)
            ]
        );
    }

    #[test]
    fn lines_before_the_first_collection_are_backfill() {
        let reset = "ata3: hard resetting link";
        let f = fake(&entries(&[(0, reset), (10, reset)]));
        let got = read_with(&f.program, None, T0 + 5 * SEC, Limits::default());
        let flags: Vec<_> = got.events.iter().map(|e| (e.backfill, e.count)).collect();
        assert_eq!(flags, [(true, 1), (false, 1)]);
    }

    #[test]
    fn non_string_message_is_skipped_but_advances() {
        let mut long = entry(1, T0, BOOT, "");
        long["MESSAGE"] = Value::Null;
        let mut binary = entry(2, T0 + SEC, BOOT, "");
        binary["MESSAGE"] = json!([97, 116, 97]);
        let got = read_fake(&[long, binary], None);
        assert!(got.events.is_empty());
        assert_eq!(got.position, Some(position(2, T0 + SEC)));
    }

    #[test]
    fn detail_is_bounded() {
        let message = format!(
            "I/O error, dev sda, sector 1\u{7}{}\nsecond",
            "y".repeat(300)
        );
        let got = read_fake(&entries(&[(0, &message)]), None);
        assert_eq!(got.events[0].detail.chars().count(), 160);
        assert!(!got.events[0].detail.contains('\u{7}'));
    }

    #[test]
    fn continues_after_the_cursor() {
        let reset = "ata3: hard resetting link";
        let f = fake(&entries(&[(0, reset), (1, reset)]));
        let got = read_with(&f.program, Some(&position(1, T0)), 0, Limits::default());
        assert!(!got.gap && !got.failed);
        assert_eq!(got.events.len(), 1);
        assert_eq!(got.events[0].count, 1);
        assert_eq!(got.position, Some(position(2, T0 + SEC)));
        assert_eq!(
            std::fs::read_to_string(f.dir.join("args")).unwrap(),
            "_TRANSPORT=kernel -o json --output-fields=MESSAGE,_BOOT_ID --cursor=c1\n"
        );

        // 新しい行が無ければ、位置はそのまま
        let got = read_fake(&entries(&[(0, reset)]), Some(&position(1, T0)));
        assert!(got.events.is_empty() && !got.gap);
        assert_eq!(got.position, Some(position(1, T0)));
    }

    #[test]
    fn lost_cursor_drops_old_lines_and_reports_a_gap() {
        // 消えた cursor を渡すと、エラーにならず残っている一番古い行から返る
        let reset = "ata3: hard resetting link";
        let lines = entries(&[(0, reset), (5, reset), (9, reset)]);
        let got = read_fake(&lines, Some(&position(99, T0 + 5 * SEC)));
        assert!(got.gap && !got.failed);
        assert_eq!(got.events.len(), 1);
        assert_eq!(got.events[0].first_us, T0 + 9 * SEC);
        assert_eq!(got.position, Some(position(3, T0 + 9 * SEC)));

        // 全部が前回より前なら、cursor だけ進めて時刻は戻さない
        let got = read_fake(&lines, Some(&position(99, T0 + 60 * SEC)));
        assert!(got.gap && got.events.is_empty());
        assert_eq!(got.position, Some(position(3, T0 + 60 * SEC)));
    }

    #[test]
    fn broken_cursor_is_read_again_without_it() {
        let dir = testutil::dir("journal-broken");
        let data = dir.join("lines");
        let reset = "ata3: hard resetting link";
        let text: String = entries(&[(0, reset), (9, reset)])
            .iter()
            .map(|l| format!("{l}\n"))
            .collect();
        std::fs::write(&data, text).unwrap();
        let f = fake_with("exit 1", &format!("/bin/cat {}", data.display()));
        let got = read_with(&f.program, Some(&position(99, T0)), 0, Limits::default());
        assert!(got.gap && !got.failed);
        assert_eq!(got.events.len(), 1);
        assert_eq!(got.position, Some(position(2, T0 + 9 * SEC)));
    }

    #[test]
    fn failures_keep_the_position() {
        let previous = position(7, T0);
        let f = fake_with("exit 1", "exit 1");
        for program in [f.program.as_path(), Path::new("/nonexistent/journalctl")] {
            let got = read_with(program, Some(&previous), 0, Limits::default());
            assert!(got.failed && !got.gap && !got.truncated);
            assert_eq!(got.position, Some(previous.clone()));
        }
    }

    #[test]
    fn truncation_keeps_the_last_full_line_and_resumes() {
        let reset = "ata3: hard resetting link";
        let lines = entries(&[(0, reset), (1, reset), (2, reset)]);
        let limits = Limits {
            max_lines: 2,
            ..Limits::default()
        };
        let got = read_with(&fake(&lines).program, None, 0, limits);
        assert!(got.truncated && !got.failed);
        assert_eq!(got.events[0].count, 2);
        assert_eq!(got.position, Some(position(2, T0 + SEC)));

        // 時間切れ。途中の行は処理しない
        let half = format!(
            "printf '%s\\n%s' '{}' '{{\"__CURSOR\"'; exec /bin/sleep 5",
            lines[0]
        );
        let f = fake_with(&half, &half);
        let limits = Limits {
            timeout: Duration::from_secs(2),
            ..Limits::default()
        };
        let got = read_with(&f.program, None, 0, limits);
        assert!(got.truncated && !got.failed);
        assert_eq!(got.position, Some(position(1, T0)));
    }

    #[test]
    fn boot_id_is_normalized() {
        let dir = testutil::dir("boot");
        let path = dir.join("boot_id");
        std::fs::write(&path, format!("{BOOT_HYPHEN}\n")).unwrap();
        assert_eq!(read_boot_id(&path).unwrap(), BOOT);
    }
}
