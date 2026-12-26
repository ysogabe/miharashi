//! 対象の発見と識別。`/sys/block` のうち、内蔵の NVMe と SATA だけを選ぶ。
//! 在るかどうかは sysfs だけで決め、SMART を読めるかとは別に扱う。

use std::fmt;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

pub const DEFAULT_SYS_BLOCK: &str = "/sys/block";
/// シリアルと型番の長さの上限。
const MAX_TEXT: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Nvme,
    Sata,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Drive {
    /// `nvme0n1`、`sda` など。起動ごとに入れ替わりうる
    pub name: String,
    pub kind: Kind,
    /// 前回値を持つ鍵。読めなければ `noserial:<名前>`
    pub serial: String,
    /// 読めなければ空
    pub model: String,
    /// HDD なら true
    pub rotational: bool,
    /// NVMe のコントローラー名(`nvme1`)
    pub controller: Option<String>,
    /// SATA のポート名(`ata3`)
    pub ata_port: Option<String>,
    /// SATA の `device/power/runtime_status` の場所。smartctl を起動する直前に読む
    pub power_status: Option<PathBuf>,
}

/// `/sys/block` の列挙の結果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Discovery {
    /// 監視対象(名前の順)
    pub drives: Vec<Drive>,
    /// 今あるが監視対象でない名前(USB など)。保存した対応表から、この名前の対応を捨てる
    pub others: Vec<String>,
}

/// 列挙に失敗した(「ドライブが 0 台」とは違う)。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoverError {
    pub path: PathBuf,
    pub kind: io::ErrorKind,
}

impl fmt::Display for DiscoverError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} を読めない: {}", self.path.display(), self.kind)
    }
}

impl std::error::Error for DiscoverError {}

fn digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// `<prefix><数字>` の形か。
fn numbered(s: &str, prefix: &str) -> bool {
    s.strip_prefix(prefix).is_some_and(digits)
}

/// 対象になりうるディスク名の種類。`nvme<数字>n<数字>` か `sd<英字>` だけを通す
/// (パーティション名は通さない)。`/dev/<名前>` を組み立てる前の検査にも使う。
pub fn kind_of_name(name: &str) -> Option<Kind> {
    if let Some(rest) = name.strip_prefix("nvme") {
        let (ctrl, ns) = rest.split_once('n')?;
        return (digits(ctrl) && digits(ns)).then_some(Kind::Nvme);
    }
    let rest = name.strip_prefix("sd")?;
    (!rest.is_empty() && rest.bytes().all(|b| b.is_ascii_lowercase())).then_some(Kind::Sata)
}

/// 印字できる ASCII だけを残し、前後の空白を除いて 64 文字まで。
fn clean(bytes: &[u8]) -> String {
    let printable: String = bytes
        .iter()
        .filter(|b| (0x20..=0x7e).contains(*b))
        .map(|&b| b as char)
        .collect();
    let mut out: String = printable.trim().chars().take(MAX_TEXT).collect();
    out.truncate(out.trim_end().len());
    out
}

fn read_clean(path: &Path, skip: usize) -> String {
    fs::read(path)
        .ok()
        .and_then(|b| b.get(skip..).map(clean))
        .unwrap_or_default()
}

/// SATA なら `ata<数字>` を返す。実体のパスに `/usb` があるものは対象外。
fn ata_port(real: &Path) -> Option<String> {
    if real.to_string_lossy().contains("/usb") {
        return None;
    }
    real.components().find_map(|c| match c {
        Component::Normal(s) => s.to_str().filter(|s| numbered(s, "ata")).map(String::from),
        _ => None,
    })
}

/// `sys_block` の下を、内蔵ドライブとそれ以外に分ける。
pub fn discover(sys_block: &Path) -> Result<Discovery, DiscoverError> {
    let fail = |path: &Path, e: io::Error| DiscoverError {
        path: path.to_path_buf(),
        kind: e.kind(),
    };
    let mut drives = Vec::new();
    let mut others = Vec::new();
    for entry in fs::read_dir(sys_block).map_err(|e| fail(sys_block, e))? {
        let entry = entry.map_err(|e| fail(sys_block, e))?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let Some(kind) = kind_of_name(&name) else {
            others.push(name);
            continue;
        };
        let dir = entry.path();
        let real = match fs::canonicalize(&dir) {
            Ok(p) => p,
            // 列挙の直後に外れた
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(fail(&dir, e)),
        };
        let (serial, controller, port) = match kind {
            Kind::Nvme => {
                // ネットワーク越しの NVMe(`tcp` など)は対象外。ファイルが無ければ対象
                if !matches!(
                    read_clean(&dir.join("device/transport"), 0).as_str(),
                    "" | "pcie"
                ) {
                    others.push(name);
                    continue;
                }
                let controller = fs::canonicalize(dir.join("device"))
                    .ok()
                    .and_then(|p| p.file_name()?.to_str().map(String::from))
                    .filter(|c| numbered(c, "nvme"));
                (read_clean(&dir.join("device/serial"), 0), controller, None)
            }
            Kind::Sata => {
                let Some(port) = ata_port(&real) else {
                    others.push(name);
                    continue;
                };
                (
                    read_clean(&dir.join("device/vpd_pg80"), 4),
                    None,
                    Some(port),
                )
            }
        };
        let serial = if serial.is_empty() {
            format!("noserial:{name}")
        } else {
            serial
        };
        drives.push(Drive {
            serial,
            model: read_clean(&dir.join("device/model"), 0),
            rotational: read_clean(&dir.join("queue/rotational"), 0) == "1",
            controller,
            ata_port: port,
            power_status: (kind == Kind::Sata).then(|| dir.join("device/power/runtime_status")),
            kind,
            name,
        });
    }
    drives.sort_by(|a, b| a.name.cmp(&b.name));
    others.sort();
    Ok(Discovery { drives, others })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil;
    use std::os::unix::fs::symlink;

    /// 見本の `/sys`。`real`(実体)を作り、`block/<名前>` からリンクする。
    fn add(root: &Path, name: &str, real: &str) -> PathBuf {
        let real = root.join(real);
        fs::create_dir_all(real.join("queue")).unwrap();
        fs::create_dir_all(root.join("block")).unwrap();
        symlink(&real, root.join("block").join(name)).unwrap();
        real
    }

    fn add_sata(root: &Path, name: &str, ata: u32, serial: &[u8], rotational: &str) {
        let target = format!("devices/pci0000:00/0000:00:17.0/ata{ata}/host2/target2:0:0/2:0:0:0");
        let real = add(root, name, &format!("{target}/block/{name}"));
        symlink("../../../2:0:0:0", real.join("device")).unwrap();
        let mut page = vec![0x00, 0x80, 0x00, serial.len() as u8];
        page.extend_from_slice(serial);
        fs::write(real.join("device/vpd_pg80"), page).unwrap();
        fs::write(real.join("device/model"), "EXAMPLE HDD     \n").unwrap();
        fs::write(real.join("queue/rotational"), format!("{rotational}\n")).unwrap();
    }

    fn add_nvme(root: &Path, name: &str, ctrl: &str, serial: &str) {
        let parent = format!("devices/pci0000:00/0000:00:1d.0/0000:03:00.0/nvme/{ctrl}");
        let real = add(root, name, &format!("{parent}/{name}"));
        symlink(format!("../../{ctrl}"), real.join("device")).unwrap();
        fs::write(real.join("device/serial"), serial).unwrap();
        fs::write(real.join("device/model"), "EXAMPLE SSD\n").unwrap();
        fs::write(real.join("queue/rotational"), "0\n").unwrap();
    }

    #[test]
    fn picks_only_internal_nvme_and_sata() {
        let root = testutil::dir("discover");
        add_nvme(&root, "nvme1n1", "nvme1", "  FAKENVME0001     \n");
        add_nvme(&root, "nvme0n1", "nvme0", "FAKENVME0002\n");
        add_sata(&root, "sda", 3, b"        FAKESATA0001", "1");
        // 対象外: loop・device mapper・仮想ディスク・光学ドライブ・USB
        for v in ["loop0", "dm-0", "zram0", "md0"] {
            add(&root, v, &format!("devices/virtual/block/{v}"));
        }
        add(&root, "vda", "devices/pci0000:00/virtio1/block/vda");
        add(
            &root,
            "sr0",
            "devices/pci0000:00/ata1/host0/target0:0:0/0:0:0:0/block/sr0",
        );
        add(
            &root,
            "sdb",
            "devices/pci0000:00/0000:00:14.0/usb2/2-1/2-1:1.0/host6/target6:0:0/6:0:0:0/block/sdb",
        );
        // ata でも usb でもない SCSI(仮想マシンのディスクなど)
        add(
            &root,
            "sdc",
            "devices/pci0000:00/virtio2/host7/target7:0:0/7:0:0:0/block/sdc",
        );

        let found = discover(&root.join("block")).unwrap();
        assert_eq!(
            found.others,
            ["dm-0", "loop0", "md0", "sdb", "sdc", "sr0", "vda", "zram0"]
        );
        assert_eq!(
            found.drives,
            vec![
                Drive {
                    name: "nvme0n1".into(),
                    kind: Kind::Nvme,
                    serial: "FAKENVME0002".into(),
                    model: "EXAMPLE SSD".into(),
                    rotational: false,
                    controller: Some("nvme0".into()),
                    ata_port: None,
                    power_status: None,
                },
                Drive {
                    name: "nvme1n1".into(),
                    kind: Kind::Nvme,
                    serial: "FAKENVME0001".into(),
                    model: "EXAMPLE SSD".into(),
                    rotational: false,
                    controller: Some("nvme1".into()),
                    ata_port: None,
                    power_status: None,
                },
                Drive {
                    name: "sda".into(),
                    kind: Kind::Sata,
                    serial: "FAKESATA0001".into(),
                    model: "EXAMPLE HDD".into(),
                    rotational: true,
                    controller: None,
                    ata_port: Some("ata3".into()),
                    power_status: Some(root.join("block/sda/device/power/runtime_status")),
                },
            ]
        );
    }

    #[test]
    fn missing_or_odd_serial() {
        let root = testutil::dir("serial");
        add_sata(&root, "sda", 1, b"    ", "0");
        add_nvme(
            &root,
            "nvme0n1",
            "nvme0",
            &format!("A\u{1}B{}", "x".repeat(100)),
        );
        add(&root, "nvme2n1", "devices/pci0000:00/nvme/nvme2/nvme2n1");
        let drives = discover(&root.join("block")).unwrap().drives;
        assert_eq!(drives[0].serial, format!("AB{}", "x".repeat(62)));
        assert_eq!(drives[1].serial, "noserial:nvme2n1");
        assert_eq!(drives[1].controller, None);
        assert_eq!(drives[2].serial, "noserial:sda");
        assert!(!drives[2].rotational);
    }

    #[test]
    fn unreadable_sys_block_is_not_zero_drives() {
        let root = testutil::dir("nosys");
        let err = discover(&root.join("missing")).unwrap_err();
        assert_eq!(err.kind, io::ErrorKind::NotFound);
        assert_eq!(discover(&root).unwrap(), Discovery::default());
    }

    #[test]
    fn nvme_over_the_network_is_not_a_target() {
        let root = testutil::dir("transport");
        for (name, ctrl, transport) in [("nvme0n1", "nvme0", "pcie"), ("nvme1n1", "nvme1", "tcp")] {
            add_nvme(&root, name, ctrl, "FAKENVME0001");
            let file = root.join("block").join(name).join("device/transport");
            fs::write(file, format!("{transport}\n")).unwrap();
        }
        let found = discover(&root.join("block")).unwrap();
        assert_eq!(found.drives.len(), 1);
        assert_eq!(found.drives[0].name, "nvme0n1");
        assert_eq!(found.others, ["nvme1n1"]);
    }

    #[test]
    fn name_shapes() {
        assert_eq!(kind_of_name("nvme10n2"), Some(Kind::Nvme));
        assert_eq!(kind_of_name("sdaa"), Some(Kind::Sata));
        for bad in [
            "nvme0",
            "nvme0n1p1",
            "nvme0c0n1",
            "sd",
            "sda1",
            "sda/..",
            "sdA",
            "nvmen1",
            "mmcblk0",
        ] {
            assert_eq!(kind_of_name(bad), None, "{bad}");
        }
    }
}
