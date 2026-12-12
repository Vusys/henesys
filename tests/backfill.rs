use std::fs;
use std::path::Path;
use std::process::{Command, Output};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::Value;

// A henesys command with an isolated state dir and history, and no user config or leaked env.
fn henesys(dir: &Path, slots: u32) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_henesys"));
    c.env("HENESYS_DIR", dir.join("state"))
        .env("HENESYS_SLOTS", slots.to_string())
        .env("HENESYS_CONFIG", dir.join("none.toml"))
        .env("XDG_STATE_HOME", dir.join("xdg-state"))
        .env_remove("HENESYS_HELD")
        .env_remove("HENESYS_DISABLE")
        .env_remove("HENESYS_MAX_WAIT")
        .env_remove("HENESYS_BACKFILL_WAIT");
    c
}

fn job(dir: &Path, slots: u32, args: &[&str]) -> JoinHandle<Output> {
    let mut c = henesys(dir, slots);
    c.arg("run").args(args);
    thread::spawn(move || c.output().unwrap())
}

fn count(dir: &Path, sub: &str) -> usize {
    fs::read_dir(dir.join("state").join(sub)).map_or(0, |d| d.count())
}

// Waits until the state dir shows `held` admitted and `waiting` queued.
fn settle(dir: &Path, held: usize, waiting: usize) {
    let start = Instant::now();
    while (count(dir, "held"), count(dir, "wait")) != (held, waiting) {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "state never reached held={held} wait={waiting}, is {:?}",
            (count(dir, "held"), count(dir, "wait"))
        );
        thread::sleep(Duration::from_millis(10));
    }
}

// The state must stay at held/waiting for `for_ms`: nobody else gets in.
fn stays(dir: &Path, held: usize, waiting: usize, for_ms: u64) {
    let start = Instant::now();
    while start.elapsed() < Duration::from_millis(for_ms) {
        assert_eq!((count(dir, "held"), count(dir, "wait")), (held, waiting));
        thread::sleep(Duration::from_millis(20));
    }
}

fn status(dir: &Path, slots: u32, json: bool) -> String {
    let mut c = henesys(dir, slots);
    c.arg("status");
    if json {
        c.arg("--json");
    }
    String::from_utf8(c.output().unwrap().stdout).unwrap()
}

fn records(dir: &Path) -> Vec<Value> {
    let path = dir.join("xdg-state").join("henesys").join("history.jsonl");
    fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn record<'a>(recs: &'a [Value], label: &str) -> &'a Value {
    recs.iter().find(|r| r["label"] == label).unwrap()
}

fn finish(handles: Vec<JoinHandle<Output>>) {
    for h in handles {
        let out = h.join().unwrap();
        assert_eq!(
            out.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn small_jobs_start_past_a_blocked_head() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let mut hs = vec![job(d, 5, &["-w", "3", "-l", "holder", "--", "sleep", "3"])];
    settle(d, 1, 0);
    hs.push(job(d, 5, &["-w", "3", "-l", "head", "--", "true"]));
    settle(d, 1, 1);
    hs.push(job(d, 5, &["-l", "small a", "--", "sleep", "1"]));
    hs.push(job(d, 5, &["-l", "small b", "--", "sleep", "1"]));
    // Both fit in the 2 free slots and start while the head still waits.
    settle(d, 3, 1);
    let v: Value = serde_json::from_str(&status(d, 5, true)).unwrap();
    let backfilled: Vec<&Value> = v["holders"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|h| h["backfilled"] == true)
        .collect();
    assert_eq!(backfilled.len(), 2, "{v}");
    assert_eq!(v["waiters"][0]["starving"], false);
    assert!(status(d, 5, false).contains("(backfilled)"));
    finish(hs);
    let r = records(d);
    assert_eq!(record(&r, "small a")["backfilled"], true);
    assert_eq!(record(&r, "small b")["backfilled"], true);
    assert_eq!(record(&r, "head")["backfilled"], false);
    assert!(record(&r, "small a")["wait_s"].as_f64().unwrap() < 2.0);
}

#[test]
fn starving_head_pauses_backfill_until_it_starts() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let with_cap = |args: &[&str]| {
        let mut c = henesys(d, 5);
        c.env("HENESYS_BACKFILL_WAIT", "1").arg("run").args(args);
        thread::spawn(move || c.output().unwrap())
    };
    let mut hs = vec![with_cap(&["-w", "3", "-l", "holder", "--", "sleep", "4"])];
    settle(d, 1, 0);
    hs.push(with_cap(&["-w", "3", "-l", "head", "--", "true"]));
    settle(d, 1, 1);
    // Past the 1 s cap, the head reserves the free slots.
    thread::sleep(Duration::from_millis(1500));
    hs.push(with_cap(&["-l", "small", "--", "true"]));
    settle(d, 1, 2);
    stays(d, 1, 2, 1000);
    let mut c = henesys(d, 5);
    c.env("HENESYS_BACKFILL_WAIT", "1")
        .args(["status", "--json"]);
    let v: Value = serde_json::from_slice(&c.output().unwrap().stdout).unwrap();
    assert_eq!(v["waiters"][0]["starving"], true, "{v}");
    assert_eq!(v["waiters"][1]["starving"], false);
    let mut c = henesys(d, 5);
    c.env("HENESYS_BACKFILL_WAIT", "1").arg("status");
    let text = String::from_utf8(c.output().unwrap().stdout).unwrap();
    assert!(text.contains("backfill paused: wait#1"), "{text}");
    finish(hs);
    let r = records(d);
    let (head, small) = (record(&r, "head"), record(&r, "small"));
    assert!(small["started_at"].as_u64() >= head["started_at"].as_u64());
    assert_eq!(small["backfilled"], false);
}

#[test]
fn normal_job_does_not_pass_a_priority_waiter() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let mut hs = vec![job(d, 5, &["-w", "3", "-l", "holder", "--", "sleep", "3"])];
    settle(d, 1, 0);
    hs.push(job(
        d,
        5,
        &["-p", "-w", "3", "-l", "prio big", "--", "true"],
    ));
    settle(d, 1, 1);
    hs.push(job(d, 5, &["-l", "normal", "--", "true"]));
    settle(d, 1, 2);
    stays(d, 1, 2, 1000);
    // A priority job may pass the bigger priority one.
    hs.push(job(d, 5, &["-p", "-l", "prio small", "--", "sleep", "1"]));
    settle(d, 2, 2);
    finish(hs);
    let r = records(d);
    assert_eq!(record(&r, "prio small")["backfilled"], true);
    assert_eq!(record(&r, "normal")["backfilled"], false);
    assert!(
        record(&r, "normal")["started_at"].as_u64()
            >= record(&r, "prio big")["started_at"].as_u64()
    );
}

#[test]
fn many_concurrent_waiters_never_overcommit() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let budget = 4;
    let hs: Vec<_> = (0..16)
        .map(|i| {
            let w = (1 + i % 3).to_string();
            let label = format!("job {i}");
            job(d, budget, &["-w", &w, "-l", &label, "--", "sleep", "0.3"])
        })
        .collect();
    let mut peak = 0;
    while !hs.iter().all(|h| h.is_finished()) {
        if let Ok(v) = serde_json::from_str::<Value>(&status(d, budget, true)) {
            let busy = v["busy"].as_u64().unwrap();
            assert!(busy <= u64::from(budget), "{v}");
            peak = peak.max(busy);
        }
        thread::sleep(Duration::from_millis(30));
    }
    finish(hs);
    assert!(peak > 0);
    assert_eq!(records(d).len(), 16);
}
