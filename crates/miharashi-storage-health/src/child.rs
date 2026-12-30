//! 子プロセスの実行。シェルを通さず、環境変数は `LC_ALL=C` だけ、標準入力と標準エラーは `/dev/null`。
//!
//! 標準出力は `poll` で期限を見ながら読む。上限を超えたら `kill` し、**子の終了もパイプの終わりも
//! 待たない**(D 状態の子は `kill` しても残る)。そのため `wait` は呼ばない。

use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::path::Path;
use std::process::{Child, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

/// 行ごとの読み取りで、1 行に許す長さ。超えた行は捨てる。
const MAX_LINE_BYTES: usize = 1024 * 1024;
const CHUNK: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChildError {
    Spawn(io::ErrorKind),
    Timeout,
    TooLarge,
    Io(io::ErrorKind),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Output {
    /// シグナルで終わったときは `None`
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
}

/// 行ごとの読み取りの終わり方。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinesEnd {
    /// 最後まで読んだ(終了コード。シグナルなら `None`)
    Exited(Option<i32>),
    /// 行数か期限の上限で打ち切った。渡した行は、どれも最後まで読めた行
    Truncated,
}

struct Running {
    child: Child,
    stdout: ChildStdout,
    deadline: Instant,
}

impl Running {
    fn start(program: &Path, args: &[&str], timeout: Duration) -> Result<Self, ChildError> {
        let deadline = Instant::now() + timeout;
        let mut child = Command::new(program)
            .args(args)
            .env_clear()
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| ChildError::Spawn(e.kind()))?;
        let Some(stdout) = child.stdout.take() else {
            let _ = child.kill();
            return Err(ChildError::Io(io::ErrorKind::BrokenPipe));
        };
        Ok(Self {
            child,
            stdout,
            deadline,
        })
    }

    /// 次の塊を読む。0 は終わり。
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, ChildError> {
        loop {
            let left = self.deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(ChildError::Timeout);
            }
            let mut fd = libc::pollfd {
                fd: self.stdout.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let ms = i32::try_from(left.as_millis() + 1).unwrap_or(i32::MAX);
            // SAFETY: fd は 1 個の pollfd で、呼び出しの間生きている
            let r = unsafe { libc::poll(&mut fd, 1, ms) };
            if r == 0 {
                continue;
            }
            if r < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(ChildError::Io(e.kind()));
            }
            // 読み手はここだけなので、poll が知らせたあとの read は止まらない
            match self.stdout.read(buf) {
                Ok(n) => return Ok(n),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(ChildError::Io(e.kind())),
            }
        }
    }

    /// 出力を読み終えたあと、期限まで終了を待つ。
    fn finish(&mut self) -> Result<Option<i32>, ChildError> {
        let mut pause = Duration::from_micros(100);
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => return Ok(status.code()),
                Ok(None) => {}
                Err(e) => return Err(ChildError::Io(e.kind())),
            }
            if Instant::now() >= self.deadline {
                return Err(ChildError::Timeout);
            }
            std::thread::sleep(pause);
            pause = (pause * 2).min(Duration::from_millis(10));
        }
    }

    /// `kill` だけして戻る。すでに終わっていれば回収する(どちらも止まらない)。
    fn abandon(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.try_wait();
    }
}

/// 出力をまとめて受け取る。`max_bytes` か `timeout` を超えたら失敗。
pub fn capture(
    program: &Path,
    args: &[&str],
    max_bytes: usize,
    timeout: Duration,
) -> Result<Output, ChildError> {
    let mut run = Running::start(program, args, timeout)?;
    let result = (|| {
        let mut stdout = Vec::new();
        let mut buf = vec![0; CHUNK];
        loop {
            let n = run.read(&mut buf)?;
            if n == 0 {
                break;
            }
            if stdout.len() + n > max_bytes {
                return Err(ChildError::TooLarge);
            }
            stdout.extend_from_slice(&buf[..n]);
        }
        let code = run.finish()?;
        Ok(Output { code, stdout })
    })();
    if result.is_err() {
        run.abandon();
    }
    result
}

/// 出力を 1 行ずつ `on_line` に渡す(改行は除く)。全体はメモリに溜めない。
/// 長すぎる行は捨てる(行数には数える)。
pub fn lines(
    program: &Path,
    args: &[&str],
    max_lines: usize,
    timeout: Duration,
    on_line: &mut dyn FnMut(&[u8]),
) -> Result<LinesEnd, ChildError> {
    let mut run = Running::start(program, args, timeout)?;
    let result = (|| {
        let mut line = Vec::new();
        let mut too_long = false;
        let mut count = 0usize;
        let mut buf = vec![0; CHUNK];
        loop {
            let n = run.read(&mut buf)?;
            if n == 0 {
                break;
            }
            for part in buf[..n].split_inclusive(|&b| b == b'\n') {
                if count >= max_lines {
                    return Ok(LinesEnd::Truncated);
                }
                let (body, end) = match part.strip_suffix(b"\n") {
                    Some(body) => (body, true),
                    None => (part, false),
                };
                if !too_long && line.len() + body.len() <= MAX_LINE_BYTES {
                    line.extend_from_slice(body);
                } else {
                    too_long = true;
                }
                if end {
                    if !too_long {
                        on_line(&line);
                    }
                    count += 1;
                    line.clear();
                    too_long = false;
                }
            }
        }
        let code = run.finish()?;
        // 改行の無い最後の行は、自分で終わったときだけ渡す
        if !line.is_empty() && !too_long && code.is_some() {
            on_line(&line);
        }
        Ok(LinesEnd::Exited(code))
    })();
    match result {
        Ok(LinesEnd::Exited(code)) => Ok(LinesEnd::Exited(code)),
        Ok(LinesEnd::Truncated) | Err(ChildError::Timeout) => {
            run.abandon();
            Ok(LinesEnd::Truncated)
        }
        Err(e) => {
            run.abandon();
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SH: &str = "/bin/sh";
    const LONG: Duration = Duration::from_secs(20);
    const SHORT: Duration = Duration::from_millis(300);

    fn sh(script: &str, max: usize, timeout: Duration) -> Result<Output, ChildError> {
        capture(Path::new(SH), &["-c", script], max, timeout)
    }

    fn sh_lines(script: &str, max: usize, timeout: Duration) -> (LinesEnd, Vec<String>) {
        let mut got = Vec::new();
        let end = lines(Path::new(SH), &["-c", script], max, timeout, &mut |l| {
            got.push(String::from_utf8_lossy(l).into_owned())
        })
        .unwrap();
        (end, got)
    }

    #[test]
    fn output_code_and_environment() {
        let out = sh(
            "printf '%s|%s|' \"$LC_ALL\" \"$HOME\"; /usr/bin/wc -c; exit 3",
            100,
            LONG,
        )
        .unwrap();
        assert_eq!(out.code, Some(3));
        assert_eq!(out.stdout, b"C||0\n");
    }

    #[test]
    fn large_stderr_does_not_block() {
        let out = sh(
            "/usr/bin/head -c 2000000 /dev/zero >&2; echo done",
            100,
            LONG,
        )
        .unwrap();
        assert_eq!(out.stdout, b"done\n");
    }

    #[test]
    fn missing_program_and_too_large() {
        let err = capture(Path::new("/nonexistent/x"), &[], 10, LONG).unwrap_err();
        assert_eq!(err, ChildError::Spawn(io::ErrorKind::NotFound));
        let err = sh("/usr/bin/head -c 100000 /dev/zero", 1000, LONG).unwrap_err();
        assert_eq!(err, ChildError::TooLarge);
    }

    /// 孫プロセスがパイプを持ち続けても、期限で戻る。
    #[test]
    fn does_not_wait_for_the_pipe_or_the_child() {
        for script in [
            "/bin/sleep 5 & wait",
            "/bin/sleep 5 & exit 0",
            "exec >&-; exec /bin/sleep 5",
        ] {
            let start = Instant::now();
            assert_eq!(sh(script, 10, SHORT), Err(ChildError::Timeout), "{script}");
            assert!(start.elapsed() < Duration::from_secs(3), "{script}");
        }
    }

    #[test]
    fn lines_are_split() {
        let (end, got) = sh_lines("printf 'a\\n\\nbb\\nc'", 100, LONG);
        assert_eq!(end, LinesEnd::Exited(Some(0)));
        assert_eq!(got, ["a", "", "bb", "c"]);
    }

    #[test]
    fn lines_stop_at_the_limits() {
        let (end, got) = sh_lines("printf '1\\n2\\n3\\n'", 3, LONG);
        assert_eq!(end, LinesEnd::Exited(Some(0)));
        assert_eq!(got.len(), 3);
        let (end, got) = sh_lines("printf '1\\n2\\n3\\n'", 2, LONG);
        assert_eq!(end, LinesEnd::Truncated);
        assert_eq!(got, ["1", "2"]);
        // 途中の行(改行が来ていない)は、打ち切りでは渡さない
        let (end, got) = sh_lines(
            "printf '1\\nhalf'; exec /bin/sleep 5",
            100,
            Duration::from_secs(2),
        );
        assert_eq!(end, LinesEnd::Truncated);
        assert_eq!(got, ["1"]);
    }

    #[test]
    fn overlong_line_is_dropped() {
        let (_, got) = sh_lines(
            "/usr/bin/head -c 2000000 /dev/zero; printf '\\nnext\\n'",
            100,
            LONG,
        );
        assert_eq!(got, ["next"]);
    }
}
