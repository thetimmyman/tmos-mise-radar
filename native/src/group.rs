//! Keep the leader unreaped until its whole process group is finished.
//! This pins the numeric group identity even if the leader exits first.
use nix::sys::signal::{self, SaFlags, SigAction, SigHandler, SigSet};
use rustix::{
    event::{poll, PollFd, PollFlags},
    process::{kill_process_group, pidfd_open, Pid, PidfdFlags, Signal},
};
use std::{
    fs,
    io::{self, Read, Write},
    os::{
        fd::OwnedFd,
        unix::process::{CommandExt, ExitStatusExt},
    },
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

static STOP: AtomicBool = AtomicBool::new(false);
extern "C" fn stop(_: i32) {
    STOP.store(true, Ordering::Relaxed)
}

pub fn listen() -> nix::Result<()> {
    use signal::Signal::{SIGHUP, SIGINT, SIGTERM};
    let action = SigAction::new(SigHandler::Handler(stop), SaFlags::empty(), SigSet::empty());
    for sig in [SIGTERM, SIGHUP, SIGINT] {
        // SAFETY: the handler only sets a lock-free atomic flag.
        unsafe {
            signal::sigaction(sig, &action)?;
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub struct Limits {
    pub timeout: Duration,
    pub grace: Duration,
    pub cap: usize,
}

#[derive(Debug, PartialEq)]
pub enum Stop {
    Timeout,
    Overflow,
    Interrupted,
    Spawn,
    Fault,
}
impl Stop {
    pub fn code(self) -> u8 {
        match self {
            Self::Timeout => 124,
            Self::Overflow => 125,
            Self::Interrupted => 143,
            Self::Spawn => 126,
            Self::Fault => 1,
        }
    }
}

fn capture(
    child: &mut Child,
    pidfd: &OwnedFd,
    limits: Limits,
    out: &mut dyn Write,
) -> Result<(), Stop> {
    let end = Instant::now() + limits.timeout;
    let mut pipe = child.stdout.take().ok_or(Stop::Fault)?;
    let mut room = limits.cap;
    let mut eof = false;
    let mut block = [0u8; 8192];
    loop {
        if STOP.load(Ordering::Relaxed) {
            return Err(Stop::Interrupted);
        }
        let wait = end
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(100));
        if wait.is_zero() {
            return Err(Stop::Timeout);
        }
        let mut fds = [
            PollFd::new(pidfd, PollFlags::IN),
            PollFd::new(&pipe, PollFlags::IN),
        ];
        let count = if eof { 1 } else { 2 };
        match poll(&mut fds[..count], Some(&wait.try_into().unwrap())) {
            Err(rustix::io::Errno::INTR) => continue,
            Err(_) => return Err(Stop::Fault),
            Ok(_) => (),
        }
        if Instant::now() >= end {
            return Err(Stop::Timeout);
        }
        if !eof && !fds[1].revents().is_empty() {
            let n = (room + 1).min(block.len());
            let got = match pipe.read(&mut block[..n]) {
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return Err(Stop::Fault),
            };
            if got == 0 {
                eof = true;
                continue;
            }
            out.write_all(&block[..got.min(room)])
                .and_then(|_| out.flush())
                .map_err(|_| Stop::Interrupted)?;
            if got > room {
                return Err(Stop::Overflow);
            }
            room -= got;
        } else if fds[0].revents().contains(PollFlags::IN) {
            // Leader exited. A descendant may still hold the write end.
            return Ok(());
        }
    }
}

// Incomplete observation requests conservative cleanup. Ignore zombies.
fn live(group: Pid) -> Option<bool> {
    let end = Instant::now() + Duration::from_millis(200);
    for (n, entry) in fs::read_dir("/proc").ok()?.enumerate() {
        if n >= 65536 || Instant::now() >= end {
            return None;
        }
        let entry = entry.ok()?;
        if !entry
            .file_name()
            .as_encoded_bytes()
            .iter()
            .all(u8::is_ascii_digit)
        {
            continue;
        }
        let raw = match fs::read(entry.path().join("stat")) {
            Ok(bytes) if bytes.len() <= 4096 => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            _ => return None,
        };
        let tail = raw.rsplit(|&b| b == b')').next()?;
        let mut parts = std::str::from_utf8(tail).ok()?.split_whitespace();
        let state = parts.next()?;
        let pgid = parts.nth(1)?.parse::<i32>().ok()?;
        if pgid == group.as_raw_pid() && state != "Z" {
            return Some(true);
        }
    }
    Some(false)
}

fn finish(child: &mut Child, grace: Duration, abort: bool) -> Result<u8, Stop> {
    let group = Pid::from_child(child);
    if abort || live(group) != Some(false) {
        let _ = kill_process_group(group, Signal::TERM);
        let end = Instant::now() + grace;
        while live(group) != Some(false) {
            if Instant::now() >= end {
                let _ = kill_process_group(group, Signal::KILL);
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if let Some(status) = child.try_wait().map_err(|_| Stop::Fault)? {
            let code = status
                .code()
                .unwrap_or_else(|| 128 + status.signal().unwrap_or(1));
            return Ok(code as u8);
        }
        if Instant::now() >= deadline {
            return Err(Stop::Fault);
        }
        thread::sleep(Duration::from_millis(10));
    }
}

pub fn run(mut program: Command, limits: Limits, out: &mut dyn Write) -> Result<u8, Stop> {
    if STOP.load(Ordering::Relaxed) {
        return Err(Stop::Interrupted);
    }
    program
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // SAFETY: setsid is async-signal-safe, and this hook neither allocates nor takes locks.
    unsafe {
        program.pre_exec(|| rustix::process::setsid().map(|_| ()).map_err(Into::into));
    }
    let mut child = program.spawn().map_err(|_| Stop::Spawn)?;
    let capture_result = match pidfd_open(Pid::from_child(&child), PidfdFlags::empty()) {
        Ok(fd) => capture(&mut child, &fd, limits, out),
        Err(_) => Err(Stop::Fault),
    };
    let exit = finish(&mut child, limits.grace, capture_result.is_err())?;
    capture_result?;
    if STOP.load(Ordering::Relaxed) {
        return Err(Stop::Interrupted);
    }
    Ok(exit)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn invoke(script: &str, timeout: u64) -> (Result<u8, Stop>, Vec<u8>) {
        let mut shell = Command::new("/bin/sh");
        shell.args(["-c", script]);
        let mut buf = Vec::new();
        let limits = Limits {
            timeout: Duration::from_millis(timeout),
            grace: Duration::from_millis(100),
            cap: 8,
        };
        (run(shell, limits, &mut buf), buf)
    }
    #[test]
    fn exact_cap_and_one_byte_over() {
        assert_eq!(
            invoke("printf 12345678; exit 7", 2000),
            (Ok(7), b"12345678".to_vec())
        );
        assert_eq!(
            invoke("printf 123456789", 2000),
            (Err(Stop::Overflow), b"12345678".to_vec())
        );
    }
    #[test]
    fn closed_stdout_does_not_disarm_timeout() {
        let now = Instant::now();
        assert_eq!(
            invoke("trap '' TERM; exec 1>&-; exec sleep 30", 150).0,
            Err(Stop::Timeout)
        );
        assert!(now.elapsed() < Duration::from_secs(3));
    }
    #[test]
    fn success_cleans_up_descendants() {
        let (result, output) = invoke("sleep 30 & echo $!", 2000);
        assert_eq!(result, Ok(0));
        let pid = std::str::from_utf8(&output)
            .unwrap()
            .trim()
            .parse::<u32>()
            .unwrap();
        let status = fs::read_to_string(format!("/proc/{pid}/stat"));
        assert!(status.is_err() || status.unwrap().contains(") Z "));
    }
}
