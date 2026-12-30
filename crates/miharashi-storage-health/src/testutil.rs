//! 単体テストで使う一時ディレクトリと、偽のコマンドと、見本の `/sys`。

use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

pub fn dir(name: &str) -> PathBuf {
    static N: AtomicU32 = AtomicU32::new(0);
    let d = std::env::temp_dir().join(format!(
        "storage-health-{name}-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// `#!/bin/sh` の偽のコマンドを作る。試験のプロセスが書き込み用の FD を持つと、並行するテストの
/// fork で実行時に ETXTBSY になるので、書き込みは別のプロセスにさせる。
pub fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    let status = std::process::Command::new("/bin/sh")
        .args([
            "-c",
            "printf '#!/bin/sh\\n%s\\n' \"$1\" > \"$0\" && chmod 755 \"$0\"",
        ])
        .arg(&path)
        .arg(body)
        .status()
        .unwrap();
    assert!(status.success());
    path
}

/// 見本の `/sys`。`real`(実体)を作り、`block/<名前>` からリンクする。
pub fn add(root: &Path, name: &str, real: &str) -> PathBuf {
    let real = root.join(real);
    fs::create_dir_all(real.join("queue")).unwrap();
    fs::create_dir_all(root.join("block")).unwrap();
    symlink(&real, root.join("block").join(name)).unwrap();
    real
}

pub fn add_sata(root: &Path, name: &str, ata: u32, serial: &[u8], rotational: &str) {
    let target = format!("devices/pci0000:00/0000:00:17.0/ata{ata}/host2/target2:0:0/2:0:0:0");
    let real = add(root, name, &format!("{target}/block/{name}"));
    symlink("../../../2:0:0:0", real.join("device")).unwrap();
    let mut page = vec![0x00, 0x80, 0x00, serial.len() as u8];
    page.extend_from_slice(serial);
    fs::write(real.join("device/vpd_pg80"), page).unwrap();
    fs::write(real.join("device/model"), "EXAMPLE HDD     \n").unwrap();
    fs::write(real.join("queue/rotational"), format!("{rotational}\n")).unwrap();
}

pub fn add_nvme(root: &Path, name: &str, ctrl: &str, serial: &str) {
    let parent = format!("devices/pci0000:00/0000:00:1d.0/0000:03:00.0/nvme/{ctrl}");
    let real = add(root, name, &format!("{parent}/{name}"));
    symlink(format!("../../{ctrl}"), real.join("device")).unwrap();
    fs::write(real.join("device/serial"), serial).unwrap();
    fs::write(real.join("device/model"), "EXAMPLE SSD\n").unwrap();
    fs::write(real.join("queue/rotational"), "0\n").unwrap();
}
