//! コマンドの引数。

use crate::collect::{self, Config};
use std::ffi::OsString;
use std::path::PathBuf;

const USAGE: &str = "使い方: miharashi-storage-health [collect] [--dry-run] [--state-dir D] \
[--run-dir D] [--sys-block D] [--smartctl P] [--journalctl P] [--interval-secs N]
        miharashi-storage-health forget <シリアル> [--state-dir D] [--run-dir D]";

#[derive(Debug, PartialEq, Eq)]
enum Command {
    Collect,
    Forget(String),
}

/// `systemd` が渡すディレクトリ(複数なら最初)。無ければ `default`。
fn directory(env: Option<OsString>, default: &str) -> PathBuf {
    env.as_ref()
        .and_then(|v| v.to_str()?.split(':').next().map(PathBuf::from))
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| default.into())
}

fn parse(args: &[OsString], mut config: Config) -> Result<(Command, Config), String> {
    let mut command: Option<Command> = None;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let arg = arg.to_str().ok_or("引数が UTF-8 でない")?;
        let mut value = || args.next().ok_or(format!("{arg} に値が無い"));
        match arg {
            "--dry-run" => config.dry_run = true,
            "--state-dir" => config.state_dir = value()?.into(),
            "--run-dir" => config.run_dir = value()?.into(),
            "--sys-block" => config.sys_block = value()?.into(),
            "--smartctl" => config.smartctl = value()?.into(),
            "--journalctl" => config.journalctl = value()?.into(),
            "--interval-secs" => {
                config.interval_secs = value()?
                    .to_str()
                    .and_then(|v| v.parse().ok())
                    .filter(|&n| n > 0)
                    .ok_or("--interval-secs は 1 以上の整数")?;
            }
            "collect" if command.is_none() => command = Some(Command::Collect),
            "forget" if command.is_none() => {
                let serial = args
                    .next()
                    .and_then(|s| s.to_str())
                    .filter(|s| !s.is_empty() && !s.starts_with('-'))
                    .ok_or("forget にシリアルが無い")?;
                command = Some(Command::Forget(serial.into()));
            }
            _ => return Err(format!("知らない引数: {arg}")),
        }
    }
    let command = command.unwrap_or(Command::Collect);
    if config.dry_run && command != Command::Collect {
        return Err("--dry-run は collect だけ".into());
    }
    Ok((command, config))
}

/// 終了コードを返す。`args` はプログラム名を除いた引数。
pub fn run(args: &[OsString]) -> i32 {
    let env = |name| std::env::var_os(name);
    let config = Config::new(
        directory(env("STATE_DIRECTORY"), collect::DEFAULT_STATE_DIR),
        directory(env("RUNTIME_DIRECTORY"), collect::DEFAULT_RUN_DIR),
    );
    let (command, config) = match parse(args, config) {
        Ok(parsed) => parsed,
        Err(e) => {
            eprintln!("miharashi-storage-health: {e}\n{USAGE}");
            return 2;
        }
    };
    let now = chrono::Local::now().fixed_offset();
    match command {
        Command::Forget(serial) => collect::forget(&config, &serial),
        Command::Collect => {
            let outcome = collect::collect(&config, now);
            if let Some(health) = outcome.health.filter(|_| config.dry_run) {
                println!("{health:#}");
            }
            outcome.code
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<OsString> {
        list.iter().map(OsString::from).collect()
    }

    fn parsed(list: &[&str]) -> Result<(Command, Config), String> {
        parse(&args(list), Config::new("/s".into(), "/r".into()))
    }

    #[test]
    fn commands_and_paths() {
        let (command, config) = parsed(&[]).unwrap();
        assert_eq!(command, Command::Collect);
        assert_eq!((config.interval_secs, config.dry_run), (300, false));
        assert_eq!(config.smartctl, PathBuf::from("/usr/sbin/smartctl"));
        assert_eq!(config.journalctl, PathBuf::from("/usr/bin/journalctl"));
        assert_eq!(config.sys_block, PathBuf::from("/sys/block"));
        let (command, config) = parsed(&[
            "collect",
            "--dry-run",
            "--state-dir",
            "a",
            "--run-dir",
            "b",
            "--sys-block",
            "c",
            "--smartctl",
            "d",
            "--journalctl",
            "e",
            "--interval-secs",
            "60",
        ])
        .unwrap();
        assert_eq!(command, Command::Collect);
        assert_eq!((config.interval_secs, config.dry_run), (60, true));
        for (got, want) in [
            (config.state_dir, "a"),
            (config.run_dir, "b"),
            (config.sys_block, "c"),
            (config.smartctl, "d"),
            (config.journalctl, "e"),
        ] {
            assert_eq!(got, PathBuf::from(want));
        }
        let (command, _) = parsed(&["forget", "FAKE0001", "--run-dir", "b"]).unwrap();
        assert_eq!(command, Command::Forget("FAKE0001".into()));
    }

    #[test]
    fn wrong_arguments_exit_2() {
        for bad in [
            &["--unknown"][..],
            &["collect", "collect"],
            &["--state-dir"],
            &["--interval-secs", "0"],
            &["--interval-secs", "x"],
            &["forget"],
            &["forget", "--dry-run"],
            &["forget", "FAKE0001", "--dry-run"],
        ] {
            assert!(parsed(bad).is_err(), "{bad:?}");
            assert_eq!(run(&args(bad)), 2, "{bad:?}");
        }
    }

    #[test]
    fn directories_come_from_systemd() {
        assert_eq!(directory(None, "/d"), PathBuf::from("/d"));
        assert_eq!(directory(Some("".into()), "/d"), PathBuf::from("/d"));
        assert_eq!(directory(Some("/a:/b".into()), "/d"), PathBuf::from("/a"));
    }
}
