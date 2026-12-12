use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use lexopt::prelude::*;
use serde::Serialize;

use crate::config;
use crate::feedback::fmt_age;
use crate::queue::{self, Entry};
use crate::state::{Snapshot, State};

// Usage and henesys errors exit 125 (#1).
pub fn run(parser: &mut lexopt::Parser) -> i32 {
    let mut json = false;
    loop {
        match parser.next() {
            Ok(Some(Long("json"))) => json = true,
            Ok(Some(arg)) => {
                eprintln!("henesys: {}", arg.unexpected());
                return 125;
            }
            Ok(None) => break,
            Err(e) => {
                eprintln!("henesys: {e}");
                return 125;
            }
        }
    }
    let (dir, budget, cap, snap) = match load() {
        Ok(loaded) => loaded,
        Err(e) => {
            eprintln!("{e}");
            return 125;
        }
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let paused = queue::paused_for(budget, &snap.holders, &snap.waiters, now, cap);
    let out = if json {
        serde_json::to_string_pretty(&report(&snap, budget, &dir, now, paused))
            .expect("plain structs always serialize")
    } else {
        text(&snap, budget, &dir, now, cap, paused)
    };
    // Ignore write errors: a closed pipe (`| head`) must not panic.
    let _ = writeln!(std::io::stdout(), "{out}");
    0
}

fn load() -> Result<(PathBuf, u32, u64, Snapshot), String> {
    let file = config::load_config()?;
    let budget = config::slots(&file)?;
    let cap = config::backfill_wait(&file)?;
    let dir = config::state_dir();
    // Reporting on an idle box must not create the state dir.
    let snap = if dir.exists() {
        State::open(dir.clone())?.snapshot()?
    } else {
        Snapshot {
            holders: Vec::new(),
            waiters: Vec::new(),
        }
    };
    Ok((dir, budget, cap, snap))
}

fn text(
    snap: &Snapshot,
    budget: u32,
    dir: &Path,
    now: u64,
    cap: u64,
    paused: Option<usize>,
) -> String {
    let mut lines = vec![format!(
        "{}, {} busy, {} waiting  ({})",
        count_slots(budget),
        queue::busy(&snap.holders),
        snap.waiters.len(),
        dir.display()
    )];
    for h in &snap.holders {
        let note = if h.backfilled { "  (backfilled)" } else { "" };
        lines.push(row("held", h, now.saturating_sub(h.since), note));
    }
    for (i, w) in snap.waiters.iter().enumerate() {
        let mut note = String::new();
        if w.priority {
            note.push_str("  (priority)");
        }
        if paused == Some(i) {
            note.push_str("  (starving: backfill paused)");
        }
        let kind = format!("wait#{}", i + 1);
        lines.push(row(&kind, w, now.saturating_sub(w.since), &note));
    }
    if let Some(i) = paused {
        lines.push(format!(
            "backfill paused: wait#{} has waited over {}; jobs behind it wait until it starts",
            i + 1,
            fmt_age(cap)
        ));
    }
    lines.join("\n")
}

fn row(kind: &str, e: &Entry, age_s: u64, note: &str) -> String {
    format!(
        "{kind:<8}{:<9}{:<5}pid {}  {}{note}",
        count_slots(e.slots),
        fmt_age(age_s),
        e.pid,
        // Labels come from other users' argv; keep escape codes out of the terminal.
        e.label.replace(|c: char| c.is_control(), "?")
    )
}

fn count_slots(n: u32) -> String {
    if n == 1 {
        "1 slot".to_string()
    } else {
        format!("{n} slots")
    }
}

// Frozen interface (#9): supervisors parse this, so keep key order and names.
#[derive(Serialize)]
struct Report<'a> {
    version: u32,
    dir: String,
    slots: u32,
    busy: u32,
    holders: Vec<Holder<'a>>,
    waiters: Vec<Waiter<'a>>,
}

#[derive(Serialize)]
struct Holder<'a> {
    pid: u32,
    slots: u32,
    label: &'a str,
    cwd: &'a str,
    since: u64,
    age_s: u64,
    // Added in 1.0.0-rc.3; new keys go last.
    backfilled: bool,
}

#[derive(Serialize)]
struct Waiter<'a> {
    pid: u32,
    slots: u32,
    label: &'a str,
    cwd: &'a str,
    since: u64,
    waited_s: u64,
    position: usize,
    priority: bool,
    // Added in 1.0.0-rc.3: backfill is paused until this waiter starts.
    starving: bool,
}

fn report<'a>(
    snap: &'a Snapshot,
    budget: u32,
    dir: &Path,
    now: u64,
    paused: Option<usize>,
) -> Report<'a> {
    Report {
        version: 1,
        dir: dir.display().to_string(),
        slots: budget,
        busy: queue::busy(&snap.holders),
        holders: snap
            .holders
            .iter()
            .map(|h| Holder {
                pid: h.pid,
                slots: h.slots,
                label: &h.label,
                cwd: &h.cwd,
                since: h.since,
                age_s: now.saturating_sub(h.since),
                backfilled: h.backfilled,
            })
            .collect(),
        waiters: snap
            .waiters
            .iter()
            .enumerate()
            .map(|(i, w)| Waiter {
                pid: w.pid,
                slots: w.slots,
                label: &w.label,
                cwd: &w.cwd,
                since: w.since,
                waited_s: now.saturating_sub(w.since),
                position: i + 1,
                priority: w.priority,
                starving: paused == Some(i),
            })
            .collect(),
    }
}
