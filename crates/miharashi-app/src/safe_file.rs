//! ファイルを安全に開いて、上限つきで読む(用途を問わない部品)。
//!
//! - 最後の要素がシンボリックリンクなら開かない(`O_NOFOLLOW`)。リンクの差し替えで別のファイルの中身を
//!   読んでしまうのを防ぐ。
//! - FIFO・デバイスを開いて固まらない(`O_NONBLOCK` で開き、開いた FD の `fstat` で通常ファイルだけを通す)。
//!   検査も読み込みも同じ FD で行うので、検査のあとのファイル差し替え(TOCTOU)の影響を受けない。
//! - 読む大きさは呼び出し側が上限で決める(`read_bounded`)。超えたら全部は読まずに `TooLarge`。
//!
//! 返すエラーはファイルの種類だけで、パスや中身を含めない。token ファイルの規則(所有者・権限・1 行の形式)は
//! `token_file` に残してあり、そちらはここのエラーを `TokenFileError` に写して使う。
//! 親ディレクトリのリンクは追跡する(OS の `open` と同じ)。

use std::fs::{File, Metadata, OpenOptions};
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;

/// ファイルを開けない・読めない理由。パスや中身は含まない。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SafeFileError {
    /// ファイルが無い(空のパス・NUL を含むパスも)
    Missing,
    /// 最後の要素がシンボリックリンク
    Symlink,
    /// 通常のファイルではない(FIFO・デバイス・ディレクトリ)
    NotRegular,
    /// 開く・読むのに失敗した(権限など)
    Unreadable,
    /// 上限を超える
    TooLarge,
}

/// リンクを追跡せずに開く。FIFO などで固まらないよう `O_NONBLOCK` を付ける(通常のファイルには影響しない)。
/// 戻りは開いた FD と、その `fstat`。通常のファイルでなければエラー。
pub fn open_regular_nofollow(path: &str) -> Result<(File, Metadata), SafeFileError> {
    if path.is_empty() || path.contains('\0') {
        return Err(SafeFileError::Missing);
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC | libc::O_NOCTTY)
        .open(path)
        .map_err(|e| match e.raw_os_error() {
            Some(libc::ENOENT) | Some(libc::ENOTDIR) => SafeFileError::Missing,
            Some(libc::ELOOP) => SafeFileError::Symlink,
            // O_NOFOLLOW で開けないリンクを ENXIO / EMLINK で返す OS もある
            Some(libc::EMLINK) => SafeFileError::Symlink,
            _ => SafeFileError::Unreadable,
        })?;
    let meta = file.metadata().map_err(|_| SafeFileError::Unreadable)?;
    if !meta.file_type().is_file() {
        return Err(SafeFileError::NotRegular);
    }
    Ok((file, meta))
}

/// 開いた FD から `max_bytes` まで読む。超えたら `TooLarge`(読むのは `max_bytes + 1` バイトまで。
/// `max_bytes + 1` が u64 にあふれる上限も `TooLarge`)。
pub fn read_bounded(source: impl Read, max_bytes: usize) -> Result<Vec<u8>, SafeFileError> {
    // 読むのは `max_bytes + 1` バイトまで。足し算があふれる(上限なしになりうる)ときは、読まずにエラー
    let read_limit = u64::try_from(max_bytes)
        .ok()
        .and_then(|n| n.checked_add(1))
        .ok_or(SafeFileError::TooLarge)?;
    let mut buf = Vec::new();
    source
        .take(read_limit)
        .read_to_end(&mut buf)
        .map_err(|_| SafeFileError::Unreadable)?;
    if buf.len() > max_bytes {
        return Err(SafeFileError::TooLarge);
    }
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;

    struct Dir(PathBuf);
    impl Dir {
        fn new(name: &str) -> Self {
            let p = std::env::temp_dir()
                .join(format!("miharashi-safefile-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        fn path(&self, n: &str) -> String {
            self.0.join(n).to_str().unwrap().to_string()
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn opens_a_regular_file_and_rejects_links_and_missing() {
        let d = Dir::new("open");
        let real = d.path("real");
        std::fs::write(&real, b"abc").unwrap();
        let (f, meta) = open_regular_nofollow(&real).unwrap();
        assert_eq!(meta.len(), 3);
        assert_eq!(read_bounded(&f, 3).unwrap(), b"abc");

        let link = d.path("link");
        symlink(&real, &link).unwrap();
        assert_eq!(
            open_regular_nofollow(&link).unwrap_err(),
            SafeFileError::Symlink
        );
        let dangling = d.path("dangling");
        symlink(d.path("nowhere"), &dangling).unwrap();
        assert_eq!(
            open_regular_nofollow(&dangling).unwrap_err(),
            SafeFileError::Symlink
        );
        assert_eq!(
            open_regular_nofollow(&d.path("none")).unwrap_err(),
            SafeFileError::Missing
        );
        assert_eq!(
            open_regular_nofollow("").unwrap_err(),
            SafeFileError::Missing
        );
        assert_eq!(
            open_regular_nofollow("a\0b").unwrap_err(),
            SafeFileError::Missing
        );
        assert_eq!(
            open_regular_nofollow(d.0.to_str().unwrap()).unwrap_err(),
            SafeFileError::NotRegular
        );
    }

    #[test]
    fn fifo_does_not_block() {
        let d = Dir::new("fifo");
        let fifo = d.path("fifo");
        let c = std::ffi::CString::new(fifo.clone()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || tx.send(open_regular_nofollow(&fifo).map(|_| ())).unwrap());
        let got = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("FIFO で固まった");
        assert_eq!(got, Err(SafeFileError::NotRegular));
    }

    #[test]
    fn read_bounded_takes_the_limit_as_an_argument() {
        assert_eq!(read_bounded(&[1u8; 10][..], 10).unwrap().len(), 10);
        // 上限ちょうどは通り、上限 + 1 バイトは落ちる(100 と 101 を直接比べる)
        assert_eq!(read_bounded(&[2u8; 100][..], 100).unwrap().len(), 100);
        assert_eq!(
            read_bounded(&[2u8; 101][..], 100).unwrap_err(),
            SafeFileError::TooLarge
        );
        assert_eq!(
            read_bounded(&[1u8; 11][..], 10).unwrap_err(),
            SafeFileError::TooLarge
        );
        assert_eq!(read_bounded(&b""[..], 0).unwrap(), Vec::<u8>::new());
        assert_eq!(
            read_bounded(&[1u8; 1][..], 0).unwrap_err(),
            SafeFileError::TooLarge
        );
        // 巨大な入力でも、読むのは上限 + 1 バイトまで
        struct Endless(usize);
        impl Read for Endless {
            fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
                self.0 += b.len();
                b.fill(7);
                Ok(b.len())
            }
        }
        let mut e = Endless(0);
        assert_eq!(
            read_bounded(&mut e, 100).unwrap_err(),
            SafeFileError::TooLarge
        );
        assert!(e.0 <= 8192 + 101, "読みすぎ: {}", e.0);
    }

    /// `limit + 1` があふれる上限は、上限なしで読まずにエラー(入力は読まない)。`usize::MAX + 1` が
    /// `u64` からあふれるのは、`usize` が 64 ビットのときだけ。
    #[cfg(target_pointer_width = "64")]
    #[test]
    fn read_bounded_with_an_overflowing_limit_does_not_read() {
        struct Never;
        impl Read for Never {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                panic!("上限があふれるときは読まない");
            }
        }
        assert_eq!(
            read_bounded(Never, usize::MAX).unwrap_err(),
            SafeFileError::TooLarge
        );
    }
}
