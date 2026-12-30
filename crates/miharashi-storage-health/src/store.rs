//! ファイルの読み書き。権限は umask に頼らず明示する。書き込み先は root 所有のディレクトリだけ。

use crate::state::State;
use serde_json::Value;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

pub const STATE_FILE: &str = "state.json";
pub const HEALTH_FILE: &str = "storage-health.json";
pub const EVENTS_FILE: &str = "storage-events.jsonl";
pub const LOCK_FILE: &str = "lock";
/// 一般ユーザーが読むのは `storage-health.json` だけ。
pub const PUBLIC_MODE: u32 = 0o644;
pub const PRIVATE_MODE: u32 = 0o600;
/// state の読み取りの上限。
const MAX_STATE_BYTES: u64 = 8 * 1024 * 1024;

fn set_mode(file: &File, mode: u32) -> io::Result<()> {
    file.set_permissions(fs::Permissions::from_mode(mode))
}

fn sync_dir(path: &Path) -> io::Result<()> {
    let dir = path.parent().filter(|p| !p.as_os_str().is_empty());
    File::open(dir.unwrap_or(Path::new(".")))?.sync_all()
}

/// 固定の名前の一時ファイルに書いて `rename` する。途中で落ちた残骸があっても、次に書ける。
pub fn write_atomically(path: &Path, bytes: &[u8], mode: u32) -> io::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = Path::new(&tmp);
    match fs::remove_file(tmp) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let result = (|| {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(PRIVATE_MODE)
            .custom_flags(libc::O_NOFOLLOW)
            .open(tmp)?;
        f.write_all(bytes)?;
        set_mode(&f, mode)?;
        f.sync_all()?;
        fs::rename(tmp, path)?;
        sync_dir(path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

/// 1 行 1 件で追記して `fsync` する。前の書き込みが途中で切れていたら、先に改行を入れる。
pub fn append_lines(path: &Path, lines: &[Value]) -> io::Result<()> {
    let mut f = OpenOptions::new()
        .read(true)
        .append(true)
        .create(true)
        .mode(PRIVATE_MODE)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    set_mode(&f, PRIVATE_MODE)?;
    let mut text = Vec::new();
    if f.seek(SeekFrom::End(0))? > 0 {
        let mut last = [0];
        f.seek(SeekFrom::End(-1))?;
        f.read_exact(&mut last)?;
        if last != *b"\n" {
            text.push(b'\n');
        }
    }
    for line in lines {
        serde_json::to_writer(&mut text, line)?;
        text.push(b'\n');
    }
    f.write_all(&text)?;
    f.sync_all()?;
    sync_dir(path)
}

/// 排他。落とすと外れる。
#[derive(Debug)]
pub struct Lock(File);

impl Drop for Lock {
    fn drop(&mut self) {
        // 閉じるだけだと、fork した直後の子が写しを持つ間は外れないので、明示して外す
        // SAFETY: self.0 は開いている
        unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

/// 排他を取る。他が持っていれば `None`。
pub fn lock(path: &Path) -> io::Result<Option<Lock>> {
    let f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(PRIVATE_MODE)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    set_mode(&f, PRIVATE_MODE)?;
    // SAFETY: f は呼び出しの間開いている
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(Some(Lock(f)));
    }
    let e = io::Error::last_os_error();
    match e.kind() {
        io::ErrorKind::WouldBlock => Ok(None),
        _ => Err(e),
    }
}

/// 無ければ `Ok(None)`、在るのに読めなければ `Err`。
fn read_state(path: &Path) -> Result<Option<State>, ()> {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        // ディレクトリでない場所の下は「無い」(書けない state-dir は、書くときに分かる)
        Err(e) if e.kind() == io::ErrorKind::NotADirectory => return Ok(None),
        Err(_) => return Err(()),
    };
    let mut bytes = Vec::new();
    file.take(MAX_STATE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| ())?;
    if bytes.len() as u64 > MAX_STATE_BYTES {
        return Err(());
    }
    let json: Value = serde_json::from_slice(&bytes).map_err(|_| ())?;
    State::from_json(&json).map(Some).ok_or(())
}

/// `dir` の state。無いか読めなければ `None`。
pub fn state_in(dir: &Path) -> Option<State> {
    read_state(&dir.join(STATE_FILE)).ok().flatten()
}

/// `dirs` の state のうち、読めて通し番号が大きいほうを返す。在るのにどれも読めなければ、
/// 2 つ目が true(`rename_broken` なら名前を変えて残す)。
pub fn load_state(dirs: [&Path; 2], rename_broken: bool) -> (State, bool) {
    let mut best: Option<State> = None;
    let mut broken = Vec::new();
    for dir in dirs {
        let path = dir.join(STATE_FILE);
        match read_state(&path) {
            Ok(Some(state)) => {
                if best.as_ref().is_none_or(|b| state.seq > b.seq) {
                    best = Some(state);
                }
            }
            Ok(None) => {}
            Err(()) => broken.push(path),
        }
    }
    if let Some(state) = best {
        return (state, false);
    }
    if rename_broken {
        for path in &broken {
            let _ = fs::rename(path, path.with_extension("json.broken"));
        }
    }
    (State::default(), !broken.is_empty())
}
