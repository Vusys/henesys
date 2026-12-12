use std::env;
use std::ffi::{CStr, OsStr, OsString};
use std::io::{self, IsTerminal};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Command, ExitStatus};
use std::sync::atomic::{AtomicI32, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use lexopt::prelude::*;
use rustix::process::{Pid, Signal, getpgrp, getpid, kill_process_group};
use rustix::termios::{tcgetpgrp, tcsetpgrp};

use crate::config;
use crate::feedback::{self, Notifier};
use crate::history;
use crate::queue::{self, Decision, Entry};
use crate::state::State;

pub const USAGE: &str =
    "usage: henesys run [-w N] [-l TEXT] [-p] [--max-wait SECS] [--] <cmd> [args...]\n";

pub struct RunOpts {
    pub weight: u32,
    pub label: Option<String>,
    pub priority: bool,
    pub max_wait: Option<Duration>,
    pub program: OsString,
    pub args: Vec<OsString>,
    pub arg0: Option<OsString>,
}

// Parses the arguments after `run`. Errors are usage errors.
pub fn parse(parser: &mut lexopt::Parser) -> Result<RunOpts, String> {
    let mut weight = 1;
    let mut label = None;
    let mut priority = false;
    let mut max_wait = None;
    let mut cmd = Vec::new();
    loop {
        let arg = parser.next().map_err(|e| e.to_string())?;
        match arg {
            Some(Short('w') | Long("weight")) => {
                let v = parser.value().map_err(|e| e.to_string())?;
                weight = v
                    .to_str()
                    .and_then(|s| s.parse::<u32>().ok())
                    .filter(|&n| n > 0)
                    .ok_or_else(|| {
                        format!(
                            "weight must be a positive integer, got '{}'",
                            v.to_string_lossy()
                        )
                    })?;
            }
            Some(Short('l') | Long("label")) => {
                label = Some(
                    parser
                        .value()
                        .map_err(|e| e.to_string())?
                        .to_string_lossy()
                        .into_owned(),
                );
            }
            Some(Short('p') | Long("priority")) => priority = true,
            Some(Long("max-wait")) => {
                let v = parser.value().map_err(|e| e.to_string())?;
                let secs = v
                    .to_str()
                    .and_then(|s| s.parse::<u64>().ok())
                    .ok_or_else(|| {
                        format!(
                            "max-wait must be a non-negative integer, got '{}'",
                            v.to_string_lossy()
                        )
                    })?;
                max_wait = Some(Duration::from_secs(secs));
            }
            Some(Value(v)) => {
                cmd.push(v);
                cmd.extend(parser.raw_args().map_err(|e| e.to_string())?);
                break;
            }
            None => return Err("missing command".to_string()),
            Some(other) => return Err(other.unexpected().to_string()),
        }
    }
    let program = cmd.remove(0);
    Ok(RunOpts {
        weight,
        label,
        priority,
        max_wait,
        program,
        args: cmd,
        arg0: None,
    })
}

pub fn run(opts: RunOpts) -> i32 {
    // Nested or disabled: run at once, never wait.
    if config::env_flag("HENESYS_DISABLE") || config::env_flag("HENESYS_HELD") {
        let err = command(&opts).exec();
        return spawn_failed(&opts.program, &err);
    }
    queue_and_run(opts).unwrap_or_else(|e| {
        eprintln!("{e}");
        125
    })
}

fn queue_and_run(opts: RunOpts) -> Result<i32, String> {
    let file = config::load_config().map_err(|e| format!("henesys: {e}"))?;
    let budget = config::slots(&file).map_err(|e| format!("henesys: {e}"))?;
    let cap = config::backfill_wait(&file).map_err(|e| format!("henesys: {e}"))?;
    let state = State::open(config::state_dir())?;
    let max_wait = match opts.max_wait {
        Some(d) => Some(d),
        None => config::max_wait().map_err(|e| format!("henesys: {e}"))?,
    };

    let cwd = env::current_dir().unwrap_or_default();
    let label = match &opts.label {
        Some(l) => feedback::truncate(l, 80),
        None => {
            let argv: Vec<OsString> = std::iter::once(opts.program.clone())
                .chain(opts.args.iter().cloned())
                .collect();
            feedback::default_label(&cwd, &argv)
        }
    };
    let now = unix_now();
    let slots = queue::clamp(opts.weight, budget);
    let entry = Entry {
        pid: std::process::id(),
        slots,
        priority: opts.priority,
        arrival_ns: now.as_nanos(),
        since: now.as_secs(),
        label,
        cwd: cwd.to_string_lossy().into_owned(),
        backfilled: false,
    };

    let argv: Vec<_> = std::iter::once(&opts.program)
        .chain(&opts.args)
        .map(|a| a.to_string_lossy())
        .collect();
    let mut job = Job {
        label: entry.label.clone(),
        command: feedback::truncate(&argv.join(" "), 200),
        weight: slots,
        priority: opts.priority,
        queued_at: entry.since,
        backfilled: false,
    };
    let mut ticket = state.enqueue(entry)?;
    set_name(c"henesys-wait");
    let started = Instant::now();
    let mut notifier = Notifier::new();
    let mut waited = false;
    loop {
        let (decision, snap) = state.try_admit(&mut ticket, budget, cap)?;
        let Decision::Wait { position, busy } = decision else {
            break;
        };
        waited = true;
        let waited_s = started.elapsed().as_secs();
        let line = feedback::waiting_line(
            waited_s,
            slots,
            budget,
            busy,
            position,
            &snap.holders,
            unix_now().as_secs(),
        );
        notifier.waiting(&line, Instant::now());
        if max_wait.is_some_and(|m| started.elapsed() >= m) {
            notifier.done();
            eprintln!("{}", feedback::gave_up_line(waited_s));
            state.release(ticket);
            history::log(&job.record(started.elapsed(), None, 75, None));
            return Ok(75);
        }
        thread::sleep(Duration::from_secs(1));
    }
    notifier.done();
    set_name(c"henesys");
    job.backfilled = ticket.entry.backfilled;
    if waited {
        let line = feedback::got_line(slots, started.elapsed().as_secs(), &ticket.entry.label);
        eprintln!("{line}");
    }

    let wait = started.elapsed();
    let started_at = unix_now().as_secs();
    let run_start = Instant::now();
    let result = spawn_and_wait(command(&opts).env("HENESYS_HELD", "1"));
    let run = run_start.elapsed();
    state.release(ticket);
    let (code, signal) = match result {
        Ok(status) => (exit_code(status), status.signal()),
        Err(e) => (spawn_failed(&opts.program, &e), None),
    };
    history::log(&job.record(wait, Some((started_at, run)), code, signal));
    Ok(code)
}

// The parts of a history record known before the job starts, plus how it was admitted.
struct Job {
    label: String,
    command: String,
    weight: u32,
    priority: bool,
    queued_at: u64,
    backfilled: bool,
}

impl Job {
    // `ran` is the start time and run time; None when the job gave up waiting.
    fn record(
        &self,
        wait: Duration,
        ran: Option<(u64, Duration)>,
        exit: i32,
        signal: Option<i32>,
    ) -> history::Record {
        history::Record {
            label: self.label.clone(),
            command: self.command.clone(),
            weight: self.weight,
            priority: self.priority,
            queued_at: self.queued_at,
            started_at: ran.map(|(at, _)| at),
            ended_at: unix_now().as_secs(),
            wait_s: round_ms(wait),
            run_s: ran.map_or(0.0, |(_, run)| round_ms(run)),
            exit,
            signal,
            pid: std::process::id(),
            backfilled: self.backfilled,
        }
    }
}

fn round_ms(d: Duration) -> f64 {
    (d.as_secs_f64() * 1000.0).round() / 1000.0
}

fn command(opts: &RunOpts) -> Command {
    let mut cmd = Command::new(&opts.program);
    cmd.args(&opts.args);
    if let Some(a0) = &opts.arg0 {
        cmd.arg0(a0);
    }
    cmd
}

// The child's process group that `forward` signals; 0 means no child is running.
static CHILD_PGID: AtomicI32 = AtomicI32::new(0);

// Runs the child in its own process group so a signal to henesys can reach the whole tree.
fn spawn_and_wait(cmd: &mut Command) -> io::Result<ExitStatus> {
    let tty = std::io::stdin().is_terminal()
        && tcgetpgrp(rustix::stdio::stdin()).is_ok_and(|g| g == getpgrp());
    cmd.process_group(0);
    if tty {
        // SAFETY: give_tty only calls async-signal-safe functions.
        unsafe {
            cmd.pre_exec(|| {
                give_tty(getpid());
                Ok(())
            })
        };
    }
    let saved = forward_signals();
    let result = cmd.spawn().and_then(|mut child| {
        let pid = Pid::from_child(&child);
        CHILD_PGID.store(pid.as_raw_nonzero().get(), Ordering::Relaxed);
        if tty {
            give_tty(pid);
        }
        let status = child.wait();
        if tty {
            give_tty(getpgrp());
        }
        status
    });
    CHILD_PGID.store(0, Ordering::Relaxed);
    restore_signals(&saved);
    result
}

extern "C" fn forward(sig: libc::c_int) {
    // A zero CHILD_PGID is no child, and Pid::from_raw turns it into None.
    if let (Some(pgid), Some(sig)) = (
        Pid::from_raw(CHILD_PGID.load(Ordering::Relaxed)),
        Signal::from_named_raw(sig),
    ) {
        let _ = kill_process_group(pgid, sig);
    }
}

// Installs `forward` on each forwarded signal the caller did not ignore. Returns the old actions.
fn forward_signals() -> Vec<(libc::c_int, libc::sigaction)> {
    let mut saved = Vec::new();
    for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT] {
        let old = swap_action(sig, None);
        if old.sa_sigaction == libc::SIG_IGN {
            continue;
        }
        let mut act = old;
        act.sa_sigaction = forward as *const () as libc::sighandler_t;
        act.sa_flags = libc::SA_RESTART;
        swap_action(sig, Some(&act));
        saved.push((sig, old));
    }
    saved
}

fn restore_signals(saved: &[(libc::c_int, libc::sigaction)]) {
    for (sig, old) in saved {
        swap_action(*sig, Some(old));
    }
}

// Sets the action for `sig` to `new` when given, and returns the previous action.
fn swap_action(sig: libc::c_int, new: Option<&libc::sigaction>) -> libc::sigaction {
    // SAFETY: a zeroed sigaction is a valid out-param, and the kernel validates `sig`.
    unsafe {
        let mut old: libc::sigaction = std::mem::zeroed();
        libc::sigaction(
            sig,
            new.map_or(std::ptr::null(), |n| n as *const _),
            &mut old,
        );
        old
    }
}

// Makes `pgid` the foreground group of the tty. A background process may not touch the tty
// without SIGTTOU, so it is ignored around the call; both sides call this to avoid a race.
fn give_tty(pgid: Pid) {
    // SAFETY: signal is async-signal-safe, so this is also safe in pre_exec.
    unsafe {
        libc::signal(libc::SIGTTOU, libc::SIG_IGN);
        let _ = tcsetpgrp(rustix::stdio::stdin(), pgid);
        libc::signal(libc::SIGTTOU, libc::SIG_DFL);
    }
}

fn exit_code(status: ExitStatus) -> i32 {
    status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(0))
}

pub fn spawn_failed(program: &OsStr, e: &io::Error) -> i32 {
    let name = program.to_string_lossy();
    if e.kind() == io::ErrorKind::NotFound {
        eprintln!("henesys: {name}: command not found");
        127
    } else {
        eprintln!("henesys: {name}: {e}");
        126
    }
}

fn unix_now() -> Duration {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
}

// Supervisors find waiters with `pgrep -x henesys-wait`.
#[cfg(target_os = "linux")]
fn set_name(name: &CStr) {
    let _ = rustix::thread::set_name(name);
}

#[cfg(not(target_os = "linux"))]
fn set_name(_name: &CStr) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spawn_failed_codes() {
        let nf = io::Error::from(io::ErrorKind::NotFound);
        assert_eq!(spawn_failed(OsStr::new("nope"), &nf), 127);
        let other = io::Error::from(io::ErrorKind::PermissionDenied);
        assert_eq!(spawn_failed(OsStr::new("nope"), &other), 126);
    }
}
