use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

// A henesys command with an isolated state dir, history and no user config or leaked env.
fn henesys(dir: &Path, slots: u32) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_henesys"));
    c.env("HENESYS_DIR", dir.join("state"))
        .env("HENESYS_SLOTS", slots.to_string())
        .env("HENESYS_CONFIG", dir.join("none.toml"))
        .env("XDG_STATE_HOME", dir.join("xdg-state"))
        .env_remove("HENESYS_HELD")
        .env_remove("HENESYS_DISABLE")
        .env_remove("HENESYS_MAX_WAIT");
    c
}

fn log_path(dir: &Path) -> PathBuf {
    dir.join("xdg-state").join("henesys").join("history.jsonl")
}

fn records(dir: &Path) -> Vec<Value> {
    fs::read_to_string(log_path(dir))
        .unwrap_or_default()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn run(dir: &Path, args: &[&str]) -> Output {
    henesys(dir, 2).arg("run").args(args).output().unwrap()
}

#[test]
fn success_writes_one_full_record() {
    let dir = tempfile::tempdir().unwrap();
    let out = run(
        dir.path(),
        &["-w", "2", "-l", "web: npm test", "-p", "--", "true"],
    );
    assert_eq!(out.status.code(), Some(0));
    assert!(
        out.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let r = records(dir.path());
    assert_eq!(r.len(), 1);
    let r = &r[0];
    assert_eq!(r["label"], "web: npm test");
    assert_eq!(r["command"], "true");
    assert_eq!(r["weight"], 2);
    assert_eq!(r["priority"], true);
    assert_eq!(r["exit"], 0);
    assert_eq!(r["signal"], Value::Null);
    assert!(r["started_at"].as_u64().unwrap() >= r["queued_at"].as_u64().unwrap());
    assert!(r["ended_at"].as_u64().unwrap() >= r["started_at"].as_u64().unwrap());
    assert!(r["wait_s"].as_f64().unwrap() >= 0.0);
    assert!(r["pid"].as_u64().unwrap() > 0);
}

#[test]
fn failure_and_signal_are_recorded() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(
        run(dir.path(), &["--", "sh", "-c", "exit 7"]).status.code(),
        Some(7)
    );
    let out = run(dir.path(), &["--", "sh", "-c", "kill -9 $$"]);
    assert_eq!(out.status.code(), Some(137));
    assert_eq!(
        run(dir.path(), &["--", "henesys-no-such-command"])
            .status
            .code(),
        Some(127)
    );
    let r = records(dir.path());
    assert_eq!(r.len(), 3);
    assert_eq!(
        (&r[0]["exit"], &r[0]["signal"]),
        (&Value::from(7), &Value::Null)
    );
    assert_eq!(
        (&r[1]["exit"], &r[1]["signal"]),
        (&Value::from(137), &Value::from(9))
    );
    assert_eq!(r[2]["exit"], 127);
    assert_eq!(r[0]["command"], "sh -c exit 7");
}

#[test]
fn max_wait_timeout_is_recorded_without_start() {
    let dir = tempfile::tempdir().unwrap();
    let mut holder = henesys(dir.path(), 1)
        .args(["run", "-l", "holder", "--", "sleep", "3"])
        .spawn()
        .unwrap();
    let held = dir.path().join("state").join("held");
    let start = Instant::now();
    while fs::read_dir(&held).map_or(0, |d| d.count()) != 1 {
        assert!(start.elapsed() < Duration::from_secs(10));
        thread::sleep(Duration::from_millis(10));
    }
    let out = henesys(dir.path(), 1)
        .args(["run", "-l", "waiter", "--max-wait", "1", "--", "true"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(75));
    holder.wait().unwrap();
    let r = records(dir.path());
    let w = r.iter().find(|r| r["label"] == "waiter").unwrap();
    assert_eq!(w["exit"], 75);
    assert_eq!(w["started_at"], Value::Null);
    assert_eq!(w["run_s"], 0.0);
    assert!(w["wait_s"].as_f64().unwrap() >= 1.0);
    let h = r.iter().find(|r| r["label"] == "holder").unwrap();
    assert!(h["run_s"].as_f64().unwrap() >= 2.5);
}

#[test]
fn concurrent_runs_each_append_one_record() {
    let dir = tempfile::tempdir().unwrap();
    let jobs: Vec<_> = (0..8)
        .map(|i| {
            let mut c = henesys(dir.path(), 4);
            c.args(["run", "-l", &format!("job {i}"), "--", "true"]);
            thread::spawn(move || c.output().unwrap())
        })
        .collect();
    for j in jobs {
        assert_eq!(j.join().unwrap().status.code(), Some(0));
    }
    let mut labels: Vec<String> = records(dir.path())
        .iter()
        .map(|r| r["label"].as_str().unwrap().to_string())
        .collect();
    labels.sort();
    let want: Vec<String> = (0..8).map(|i| format!("job {i}")).collect();
    assert_eq!(labels, want);
}

#[test]
fn unwritable_history_warns_once_and_keeps_exit_code() {
    let dir = tempfile::tempdir().unwrap();
    let blocker = dir.path().join("not-a-dir");
    fs::write(&blocker, "").unwrap();
    let out = henesys(dir.path(), 2)
        .env("XDG_STATE_HOME", &blocker)
        .args(["run", "--", "sh", "-c", "echo hi; exit 3"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "hi\n");
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(err.matches("cannot write job history").count(), 1, "{err}");
}

#[test]
fn disabled_and_nested_runs_write_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let out = henesys(dir.path(), 2)
        .env("HENESYS_DISABLE", "1")
        .args(["run", "--", "true"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert!(!log_path(dir.path()).exists());
    // Only the outer run of a nested pair is a job.
    let inner = env!("CARGO_BIN_EXE_henesys");
    assert_eq!(
        run(dir.path(), &["--", inner, "run", "--", "true"])
            .status
            .code(),
        Some(0)
    );
    assert_eq!(records(dir.path()).len(), 1);
}

#[test]
fn history_command_summarises_and_filters() {
    let dir = tempfile::tempdir().unwrap();
    for label in ["web: npm test", "web: npm run build", "api: cargo test"] {
        assert!(
            run(dir.path(), &["-l", label, "--", "true"])
                .status
                .success()
        );
    }
    let hist = |args: &[&str]| {
        henesys(dir.path(), 2)
            .arg("history")
            .args(args)
            .output()
            .unwrap()
    };

    let out = hist(&["--json"]);
    assert_eq!(out.status.code(), Some(0));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["jobs"].as_array().unwrap().len(), 3);
    assert_eq!(v["summary"]["count"], 3);
    let groups: Vec<&str> = v["summary"]["by_label"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| g["prefix"].as_str().unwrap())
        .collect();
    assert_eq!(groups, ["api", "web"]);

    let v: Value = serde_json::from_slice(&hist(&["--json", "--label", "web"]).stdout).unwrap();
    assert_eq!(v["summary"]["count"], 2);
    let v: Value =
        serde_json::from_slice(&hist(&["--json", "--since", "2000-01-01"]).stdout).unwrap();
    assert_eq!(v["summary"]["count"], 3);

    let text = String::from_utf8_lossy(&hist(&[]).stdout).into_owned();
    assert!(text.contains("3 jobs"), "{text}");
    assert!(text.contains("  web: 2 jobs, wait "), "{text}");
    assert!(text.contains("% of wall time waiting"), "{text}");

    assert_eq!(hist(&["--since", "soon"]).status.code(), Some(125));
    assert_eq!(hist(&["--bogus"]).status.code(), Some(125));
}

#[test]
fn history_with_no_log_is_empty() {
    let dir = tempfile::tempdir().unwrap();
    let out = henesys(dir.path(), 2)
        .args(["history", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["summary"]["count"], 0);
    assert!(!log_path(dir.path()).exists());
}
