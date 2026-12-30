//! A single, descriptor-bound mise invocation. The service owns the outer watchdog.
mod group;

use group::{run, Limits, Stop};
use nix::unistd::{getuid, User};
use rustix::fs::{self, FileType, Mode, OFlags};
use std::{
    env, io,
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::process::CommandExt,
    },
    path::PathBuf,
    process::{Command, ExitCode},
    time::Duration,
};

const MISE: &str = "/usr/bin/mise";
const USAGE: u8 = 2;
const UNTRUSTED: u8 = 126;

fn allowed(args: &[&str]) -> bool {
    match args {
        ["--version"]
        | ["ls", "--json", "--current"]
        | ["outdated", "--bump", "--json"]
        | ["upgrade", "--bump"] => true,
        ["upgrade", "--bump", name] => {
            name.len() <= 128
                && !name.contains("..")
                && name
                    .as_bytes()
                    .first()
                    .is_some_and(u8::is_ascii_alphanumeric)
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._+:/@-".contains(&b))
        }
        _ => false,
    }
}

fn parse(args: &[&str]) -> Result<Limits, u8> {
    let [timeout, capacity, grace, path, "--", command @ ..] = args else {
        return Err(USAGE);
    };
    let seconds = |value: &str, min, max| {
        value
            .parse::<f64>()
            .ok()
            .filter(|v| (min..=max).contains(v))
            .map(Duration::from_secs_f64)
            .ok_or(USAGE)
    };
    let limits = Limits {
        timeout: seconds(timeout, 0.001, 300.0)?,
        cap: capacity
            .parse()
            .ok()
            .filter(|v| (1..=1048576).contains(v))
            .ok_or(USAGE)?,
        grace: seconds(grace, 0.05, 30.0)?,
    };
    if command.is_empty() {
        return Err(USAGE);
    }
    if *path != MISE {
        return Err(UNTRUSTED);
    }
    if !allowed(command) {
        return Err(USAGE);
    }
    Ok(limits)
}

fn trusted(fd: OwnedFd, kind: FileType) -> io::Result<OwnedFd> {
    let s = fs::fstat(&fd)?;
    if s.st_uid != 0 || s.st_mode & 0o022 != 0 || FileType::from_raw_mode(s.st_mode) != kind {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(fd)
}

fn open_mise() -> io::Result<OwnedFd> {
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW;
    let dir = flags | OFlags::DIRECTORY;
    let mut parent = trusted(fs::open("/", dir, Mode::empty())?, FileType::Directory)?;
    for name in ["usr", "bin"] {
        parent = trusted(
            fs::openat(&parent, name, dir, Mode::empty())?,
            FileType::Directory,
        )?;
    }
    let fd = trusted(
        fs::openat(&parent, "mise", flags | OFlags::NONBLOCK, Mode::empty())?,
        FileType::RegularFile,
    )?;
    fs::fcntl_setfl(&fd, OFlags::empty())?;
    Ok(fd)
}

fn command(fd: &OwnedFd, args: &[&str]) -> io::Result<Command> {
    let home = User::from_uid(getuid())?
        .ok_or(io::ErrorKind::NotFound)?
        .dir;
    let mut process = Command::new(format!("/proc/self/fd/{}", fd.as_raw_fd()));
    process
        .arg0("mise")
        .args(args)
        .env_clear()
        .current_dir(&home)
        .env("HOME", home)
        .env("PATH", "/usr/bin:/bin")
        .env("LANG", "C.UTF-8")
        .env("MISE_MINIMUM_RELEASE_AGE", "0");
    for key in [
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_CACHE_HOME",
        "XDG_STATE_HOME",
    ] {
        if let Some(path) = env::var_os(key)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
        {
            process.env(key, path);
        }
    }
    Ok(process)
}

fn version(bytes: &[u8]) -> bool {
    let first = String::from_utf8_lossy(bytes);
    let text = first.trim_start().as_bytes();
    text.starts_with(b"mise")
        || (text.get(4) == Some(&b'.') && text[..4].iter().all(u8::is_ascii_digit))
}

fn execute(args: &[&str]) -> Result<u8, u8> {
    let limits = parse(args)?;
    group::listen().map_err(|_| 1u8)?;
    let fd = open_mise().map_err(|_| UNTRUSTED)?;
    let launch = |args: &[&str], limits, output: &mut dyn io::Write| {
        let program = command(&fd, args).map_err(|_| Stop::Spawn)?;
        run(program, limits, output)
    };
    if args[5] != "--version" {
        let mut probe = Vec::new();
        match launch(
            &["--version"],
            Limits {
                timeout: Duration::from_secs(5),
                cap: 4096,
                ..limits
            },
            &mut probe,
        ) {
            Ok(0) if version(&probe) => (),
            Err(Stop::Interrupted) => return Err(143),
            _ => return Err(UNTRUSTED),
        }
    }
    launch(&args[5..], limits, &mut io::stdout().lock()).map_err(Stop::code)
}

fn main() -> ExitCode {
    let args = env::args().skip(1).collect::<Vec<_>>();
    match execute(&args.iter().map(String::as_str).collect::<Vec<_>>()) {
        Ok(code) => code.into(),
        Err(code) => {
            if code == USAGE {
                eprintln!("invalid mise command or limits")
            }
            if code == UNTRUSTED {
                eprintln!("mise path or version check failed")
            }
            code.into()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_allowed_commands() {
        for tool in ["node", "aqua:owner/repo", "npm:@scope/pkg", "org+pkg"] {
            assert!(allowed(&["upgrade", "--bump", tool]));
        }
        for tool in [
            "",
            "-i",
            "--all",
            "../node",
            "a b",
            "tool\n",
            &"x".repeat(129),
        ] {
            assert!(!allowed(&["upgrade", "--bump", tool]));
        }
        assert!(allowed(&["upgrade", "--bump"]));
        assert!(!allowed(&["upgrade", "--bump", "a", "b"]));
        assert!(!allowed(&["ls", "--json", "--current", "--cd", "/tmp"]));
        assert!(!allowed(&["install", "node"]));
    }
    #[test]
    fn version_guard() {
        assert!(version(b"  2026.8.15 linux-x64"));
        assert!(version(b"mise 2026.8.15"));
        for bad in ["", "bash 5.2", "not-mise", "abcd.1", "123.4"] {
            assert!(!version(bad.as_bytes()))
        }
    }
    #[test]
    fn no_environment_inheritance() {
        let fd = fs::open("/dev/null", OFlags::RDONLY, Mode::empty()).unwrap();
        let process = command(&fd, &["--version"]).unwrap();
        let values = process
            .get_envs()
            .collect::<std::collections::HashMap<_, _>>();
        assert_eq!(
            values[std::ffi::OsStr::new("PATH")].unwrap(),
            "/usr/bin:/bin"
        );
        assert!(values.keys().all(|k| matches!(
            k.to_str().unwrap(),
            "HOME"
                | "LANG"
                | "PATH"
                | "MISE_MINIMUM_RELEASE_AGE"
                | "XDG_CONFIG_HOME"
                | "XDG_DATA_HOME"
                | "XDG_CACHE_HOME"
                | "XDG_STATE_HOME"
        )));
    }
}

#[cfg(test)]
mod descriptor_tests {
    use super::*;
    #[test]
    fn an_open_descriptor_supplies_the_executable_and_its_environment() {
        let fd = trusted(
            fs::open(
                "/usr/bin/bash",
                OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
                Mode::empty(),
            )
            .unwrap(),
            FileType::RegularFile,
        )
        .unwrap();
        let mut output = Vec::new();
        let status = run(
            command(&fd, &["-c", "exec /usr/bin/env"]).unwrap(),
            Limits {
                timeout: Duration::from_secs(3),
                grace: Duration::from_millis(100),
                cap: 16384,
            },
            &mut output,
        )
        .unwrap();
        assert_eq!(status, 0);
        let text = std::str::from_utf8(&output).unwrap();
        assert!(
            text.contains("PATH=/usr/bin:/bin\n") && text.contains("MISE_MINIMUM_RELEASE_AGE=0\n")
        );
        assert!(!text.contains("CARGO_"));
    }
    #[test]
    fn ordinary_files_cannot_pass_as_trusted_directories() {
        let file = tempfile::tempfile().unwrap();
        assert!(trusted(file.into(), FileType::Directory).is_err());
    }
}
