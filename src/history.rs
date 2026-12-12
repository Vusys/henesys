use std::collections::BTreeMap;
use std::env;
use std::ffi::OsString;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use lexopt::prelude::*;
use serde::{Deserialize, Serialize};

use crate::feedback::fmt_age;

// The live log rotates to history.jsonl.1 past this size, so at most twice this is kept.
const CAP: u64 = 4 << 20;
// Text output lists only the newest jobs; --json lists all of them.
const SHOWN: usize = 20;

/// One finished job, one line of history.jsonl. Times are Unix seconds.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Record {
    pub label: String,
    pub command: String,
    pub weight: u32,
    pub priority: bool,
    pub queued_at: u64,
    /// None when the job gave up waiting and never ran.
    pub started_at: Option<u64>,
    pub ended_at: u64,
    pub wait_s: f64,
    pub run_s: f64,
    /// henesys's own exit code: the child's, 128 + signal, 75, 126 or 127.
    pub exit: i32,
    /// The signal that killed the child, if one did.
    pub signal: Option<i32>,
    pub pid: u32,
    /// Started ahead of an older waiter. Defaulted so rc.2 records still parse.
    #[serde(default)]
    pub backfilled: bool,
}

pub fn path() -> Option<PathBuf> {
    resolve_path(env::var_os("XDG_STATE_HOME"), env::var_os("HOME"))
}

fn resolve_path(xdg_state: Option<OsString>, home: Option<OsString>) -> Option<PathBuf> {
    let base = match (xdg_state.filter(|s| !s.is_empty()), home) {
        (Some(d), _) => PathBuf::from(d),
        (None, Some(h)) if !h.is_empty() => PathBuf::from(h).join(".local").join("state"),
        _ => return None,
    };
    Some(base.join("henesys").join("history.jsonl"))
}

/// Appends `rec` to the history. Never fails the job: a write error is one warning on stderr.
pub fn log(rec: &Record) {
    let Some(path) = path() else {
        return;
    };
    if let Err(e) = append(&path, rec, CAP) {
        eprintln!(
            "henesys: warning: cannot write job history to {}: {e}",
            path.display()
        );
    }
}

fn append(path: &Path, rec: &Record, cap: u64) -> io::Result<()> {
    let mut line = serde_json::to_string(rec)?;
    line.push('\n');
    let file = match open_append(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => {
            if let Some(dir) = path.parent() {
                DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
            }
            open_append(path)?
        }
        other => other?,
    };
    // One write per record: with O_APPEND it lands whole at the end, even with many writers.
    let n = (&file).write(line.as_bytes())?;
    if n != line.len() {
        return Err(io::Error::other("short write"));
    }
    if file.metadata()?.len() > cap {
        rotate(path, &file)?;
    }
    Ok(())
}

fn open_append(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(path)
}

// Only a writer that gets the lock, and whose file is still the live one, renames it; so
// two writers over the cap at once never rotate twice and drop the older file.
fn rotate(path: &Path, file: &File) -> io::Result<()> {
    if file.try_lock().is_err() {
        return Ok(());
    }
    let mine = file.metadata()?;
    let live = match fs::metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if (live.dev(), live.ino()) == (mine.dev(), mine.ino()) {
        fs::rename(path, old_path(path))?;
    }
    Ok(())
}

fn old_path(path: &Path) -> PathBuf {
    let mut p = path.as_os_str().to_owned();
    p.push(".1");
    p.into()
}

/// Reads the rotated file, then the live one. Lines that do not parse (a crash mid-write) are skipped.
fn read(path: &Path) -> io::Result<Vec<Record>> {
    let mut out = Vec::new();
    for p in [old_path(path), path.to_path_buf()] {
        let text = match fs::read_to_string(&p) {
            Ok(t) => t,
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        out.extend(text.lines().filter_map(|l| serde_json::from_str(l).ok()));
    }
    out.sort_by_key(|r: &Record| r.ended_at);
    Ok(out)
}

#[derive(Debug, PartialEq, Serialize)]
struct Dist {
    total_s: f64,
    median_s: f64,
    p95_s: f64,
}

#[derive(Debug, PartialEq, Serialize)]
struct Stats {
    count: usize,
    gave_up: usize,
    wait: Dist,
    /// Over the jobs that ran; a job that gave up has no run time.
    run: Dist,
    /// Total wait over total wait plus run.
    wait_share: f64,
}

#[derive(Serialize)]
struct Group {
    prefix: String,
    #[serde(flatten)]
    stats: Stats,
}

#[derive(Serialize)]
struct Summary {
    #[serde(flatten)]
    all: Stats,
    by_label: Vec<Group>,
}

fn dist(mut v: Vec<f64>) -> Dist {
    v.sort_by(f64::total_cmp);
    let n = v.len();
    let median = match n {
        0 => 0.0,
        _ if n % 2 == 1 => v[n / 2],
        _ => (v[n / 2 - 1] + v[n / 2]) / 2.0,
    };
    // Nearest rank: the smallest value with at least 95% of values at or below it.
    let p95 = if n == 0 {
        0.0
    } else {
        v[(n * 95).div_ceil(100) - 1]
    };
    Dist {
        // f64's sum of nothing is -0.0, which prints as "-0.0s".
        total_s: v.iter().fold(0.0, |a, b| a + b),
        median_s: median,
        p95_s: p95,
    }
}

fn stats(recs: &[&Record]) -> Stats {
    let wait = dist(recs.iter().map(|r| r.wait_s).collect());
    let run = dist(
        recs.iter()
            .filter(|r| r.started_at.is_some())
            .map(|r| r.run_s)
            .collect(),
    );
    let wall = wait.total_s + run.total_s;
    Stats {
        count: recs.len(),
        gave_up: recs.iter().filter(|r| r.started_at.is_none()).count(),
        wait_share: if wall > 0.0 { wait.total_s / wall } else { 0.0 },
        wait,
        run,
    }
}

// The first `words` words of the label, without a trailing ':' ("web: npm test" is "web").
fn prefix(label: &str, words: usize) -> String {
    let p = label.split_whitespace().take(words).collect::<Vec<_>>();
    p.join(" ").trim_end_matches(':').to_string()
}

fn summary(recs: &[&Record], words: usize) -> Summary {
    let mut groups: BTreeMap<String, Vec<&Record>> = BTreeMap::new();
    for r in recs {
        groups.entry(prefix(&r.label, words)).or_default().push(r);
    }
    Summary {
        all: stats(recs),
        by_label: groups
            .into_iter()
            .map(|(prefix, rs)| Group {
                prefix,
                stats: stats(&rs),
            })
            .collect(),
    }
}

// `2h`, `30m`, `90s`, `1d`, or a local date `YYYY-MM-DD[ HH:MM[:SS]]` (`T` also separates).
fn parse_since(s: &str, now: u64) -> Result<u64, String> {
    let bad = || format!("--since must be like 2h, 30m, 1d or 2026-01-31 14:00, got '{s}'");
    let unit = match s.chars().last() {
        Some('s') => Some(1),
        Some('m') => Some(60),
        Some('h') => Some(3600),
        Some('d') => Some(86400),
        _ => None,
    };
    if let Some(unit) = unit
        && let Ok(n) = s[..s.len() - 1].parse::<u64>()
    {
        return Ok(now.saturating_sub(n.saturating_mul(unit)));
    }
    let (date, time) = s.split_once(['T', ' ']).unwrap_or((s, "00:00"));
    let num = |p: &str| p.parse::<i32>().ok();
    let d: Vec<_> = date.split('-').map(num).collect();
    let t: Vec<_> = time.split(':').map(num).collect();
    let (&[Some(y), Some(mo), Some(day)], [Some(h), Some(mi), sec @ ..]) = (&d[..], &t[..]) else {
        return Err(bad());
    };
    let sec = match sec {
        [] => 0,
        [Some(s)] => *s,
        _ => return Err(bad()),
    };
    let valid = (1..=12).contains(&mo)
        && (1..=31).contains(&day)
        && (0..24).contains(h)
        && (0..60).contains(mi)
        && (0..60).contains(&sec);
    if !valid {
        return Err(bad());
    }
    local_time(y, mo, day, *h, *mi, sec).ok_or_else(bad)
}

fn local_time(y: i32, mo: i32, d: i32, h: i32, mi: i32, s: i32) -> Option<u64> {
    // SAFETY: a zeroed tm is valid, and mktime only reads and normalizes it.
    let t = unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        tm.tm_year = y - 1900;
        tm.tm_mon = mo - 1;
        tm.tm_mday = d;
        tm.tm_hour = h;
        tm.tm_min = mi;
        tm.tm_sec = s;
        tm.tm_isdst = -1;
        libc::mktime(&mut tm)
    };
    u64::try_from(t).ok()
}

struct Opts {
    since: Option<String>,
    label: Option<String>,
    words: usize,
    json: bool,
}

fn parse(parser: &mut lexopt::Parser) -> Result<Opts, String> {
    let mut o = Opts {
        since: None,
        label: None,
        words: 1,
        json: false,
    };
    let text = |p: &mut lexopt::Parser| -> Result<String, String> {
        Ok(p.value()
            .map_err(|e| e.to_string())?
            .to_string_lossy()
            .into_owned())
    };
    while let Some(arg) = parser.next().map_err(|e| e.to_string())? {
        match arg {
            Long("since") => o.since = Some(text(parser)?),
            Long("label") => o.label = Some(text(parser)?),
            Long("words") => {
                let v = text(parser)?;
                o.words = v
                    .parse()
                    .ok()
                    .filter(|&n| n > 0)
                    .ok_or_else(|| format!("words must be a positive integer, got '{v}'"))?;
            }
            Long("json") => o.json = true,
            other => return Err(other.unexpected().to_string()),
        }
    }
    Ok(o)
}

pub const USAGE: &str =
    "usage: henesys history [--since 2h|DATE] [--label PREFIX] [--words N] [--json]\n";

// Usage and henesys errors exit 125 (#1).
pub fn run(parser: &mut lexopt::Parser) -> i32 {
    let opts = match parse(parser) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("henesys: {e}");
            eprint!("{USAGE}");
            return 125;
        }
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let since = match opts.since.as_deref().map(|s| parse_since(s, now)) {
        Some(Err(e)) => {
            eprintln!("henesys: {e}");
            return 125;
        }
        Some(Ok(t)) => t,
        None => 0,
    };
    let Some(path) = path() else {
        eprintln!("henesys: neither XDG_STATE_HOME nor HOME is set; no history to read");
        return 125;
    };
    let all = match read(&path) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("henesys: {}: {e}", path.display());
            return 125;
        }
    };
    let recs: Vec<&Record> = all
        .iter()
        .filter(|r| r.ended_at >= since)
        .filter(|r| opts.label.as_ref().is_none_or(|p| r.label.starts_with(p)))
        .collect();
    let sum = summary(&recs, opts.words);
    let out = if opts.json {
        let report = serde_json::json!({
            "version": 1,
            "path": path.display().to_string(),
            "jobs": recs,
            "summary": sum,
        });
        serde_json::to_string_pretty(&report).expect("plain structs always serialize")
    } else {
        text(&recs, &sum, &path, now)
    };
    // Ignore write errors: a closed pipe (`| head`) must not panic.
    let _ = writeln!(io::stdout(), "{out}");
    0
}

fn text(recs: &[&Record], sum: &Summary, path: &Path, now: u64) -> String {
    let mut lines = Vec::new();
    if recs.len() > SHOWN {
        lines.push(format!(
            "({} earlier jobs not shown; --json lists all)",
            recs.len() - SHOWN
        ));
    }
    for r in &recs[recs.len().saturating_sub(SHOWN)..] {
        let exit = match r.signal {
            Some(s) => format!("sig {s}"),
            None if r.started_at.is_none() => "gave up".to_string(),
            None => format!("exit {}", r.exit),
        };
        lines.push(format!(
            "{:<9}wait {:<7}run {:<7}{:<9}{:<9}{}",
            format!("{} ago", fmt_age(now.saturating_sub(r.ended_at))),
            secs(r.wait_s),
            secs(r.run_s),
            if r.weight == 1 {
                "1 slot".to_string()
            } else {
                format!("{} slots", r.weight)
            },
            exit,
            // Labels come from argv; keep escape codes out of the terminal.
            r.label.replace(|c: char| c.is_control(), "?")
        ));
    }
    let gave_up = match sum.all.gave_up {
        0 => String::new(),
        n => format!(", {n} gave up"),
    };
    lines.push(format!(
        "{}{gave_up}  ({})",
        jobs(sum.all.count),
        path.display()
    ));
    lines.push(format!("  all: {}", stats_line(&sum.all)));
    for g in &sum.by_label {
        let name = g.prefix.replace(|c: char| c.is_control(), "?");
        lines.push(format!(
            "  {name}: {}, {}",
            jobs(g.stats.count),
            stats_line(&g.stats)
        ));
    }
    lines.join("\n")
}

fn jobs(n: usize) -> String {
    if n == 1 {
        "1 job".to_string()
    } else {
        format!("{n} jobs")
    }
}

fn stats_line(s: &Stats) -> String {
    let d = |d: &Dist| {
        format!(
            "{} (median {}, p95 {})",
            secs(d.total_s),
            secs(d.median_s),
            secs(d.p95_s)
        )
    };
    format!(
        "wait {}, run {}, {:.0}% of wall time waiting",
        d(&s.wait),
        d(&s.run),
        s.wait_share * 100.0
    )
}

fn secs(s: f64) -> String {
    if s < 10.0 {
        format!("{s:.1}s")
    } else {
        fmt_age(s.round() as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    fn rec(label: &str, wait_s: f64, run_s: f64) -> Record {
        Record {
            label: label.to_string(),
            command: "true".to_string(),
            weight: 1,
            priority: false,
            queued_at: 100,
            started_at: Some(100),
            ended_at: 100,
            wait_s,
            run_s,
            exit: 0,
            signal: None,
            pid: 1,
            backfilled: false,
        }
    }

    #[test]
    fn path_precedence() {
        let os = |s: &str| Some(OsString::from(s));
        assert_eq!(
            resolve_path(os("/x"), os("/home/u")),
            Some(PathBuf::from("/x/henesys/history.jsonl"))
        );
        assert_eq!(
            resolve_path(os(""), os("/home/u")),
            Some(PathBuf::from("/home/u/.local/state/henesys/history.jsonl"))
        );
        assert_eq!(resolve_path(None, os("")), None);
        assert_eq!(resolve_path(None, None), None);
    }

    #[test]
    fn append_creates_dir_and_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a").join("b").join("history.jsonl");
        let mut gave_up = rec("x", 3.0, 0.0);
        gave_up.started_at = None;
        gave_up.exit = 75;
        let mut killed = rec("y", 0.0, 1.0);
        killed.exit = 137;
        killed.signal = Some(9);
        append(&path, &gave_up, CAP).unwrap();
        append(&path, &killed, CAP).unwrap();
        assert_eq!(read(&path).unwrap(), vec![gave_up, killed]);
        let mode = fs::metadata(&path).unwrap().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn append_to_unwritable_path_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file");
        fs::write(&file, "").unwrap();
        assert!(append(&file.join("history.jsonl"), &rec("x", 0.0, 0.0), CAP).is_err());
    }

    #[test]
    fn rc2_record_without_backfilled_parses() {
        let line = r#"{"label":"a","command":"true","weight":1,"priority":false,"queued_at":1,"started_at":1,"ended_at":1,"wait_s":0.0,"run_s":0.0,"exit":0,"signal":null,"pid":1}"#;
        let r: Record = serde_json::from_str(line).unwrap();
        assert!(!r.backfilled);
    }

    #[test]
    fn read_skips_partial_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.jsonl");
        append(&path, &rec("a", 0.0, 0.0), CAP).unwrap();
        fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"{\"label\":\"cut")
            .unwrap();
        assert_eq!(read(&path).unwrap().len(), 1);
    }

    #[test]
    fn concurrent_appends_never_interleave() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.jsonl");
        let threads: Vec<_> = (0..8)
            .map(|t| {
                let path = path.clone();
                thread::spawn(move || {
                    for i in 0..200 {
                        let mut r = rec(&format!("t{t}"), 0.0, 0.0);
                        // A long command makes a torn write easy to spot.
                        r.command = "x".repeat(500);
                        r.pid = i;
                        append(&path, &r, CAP).unwrap();
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        let text = fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), 1600);
        assert_eq!(read(&path).unwrap().len(), 1600);
    }

    #[test]
    fn rotation_caps_size_and_keeps_newest() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.jsonl");
        let cap = 2000;
        for i in 0..100 {
            let mut r = rec("x", 0.0, 0.0);
            r.pid = i;
            append(&path, &r, cap).unwrap();
        }
        let line = serde_json::to_string(&rec("x", 0.0, 0.0)).unwrap().len() as u64 + 1;
        assert!(fs::metadata(&path).unwrap().len() <= cap + line);
        assert!(fs::metadata(old_path(&path)).unwrap().len() <= cap + line);
        let kept = read(&path).unwrap();
        assert!(kept.len() < 100);
        // Oldest are dropped, newest kept, in order.
        let pids: Vec<u32> = kept.iter().map(|r| r.pid).collect();
        assert_eq!(*pids.last().unwrap(), 99);
        assert!(pids.windows(2).all(|w| w[0] + 1 == w[1]));
    }

    #[test]
    fn concurrent_rotation_loses_nothing_recent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.jsonl");
        let cap = 20_000;
        let threads: Vec<_> = (0..8)
            .map(|t| {
                let path = path.clone();
                thread::spawn(move || {
                    for i in 0..100 {
                        let mut r = rec(&format!("t{t}"), 0.0, 0.0);
                        r.pid = t * 1000 + i;
                        append(&path, &r, cap).unwrap();
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        let line = serde_json::to_string(&rec("t0", 0.0, 0.0)).unwrap().len() as u64 + 1;
        // Both files together hold at least one cap's worth of records, none torn.
        let kept = read(&path).unwrap();
        assert!(kept.len() as u64 >= cap / line, "{}", kept.len());
        let total = fs::read_to_string(&path).unwrap().lines().count()
            + fs::read_to_string(old_path(&path)).unwrap().lines().count();
        assert_eq!(kept.len(), total);
    }

    #[test]
    fn dist_maths() {
        assert_eq!(
            dist(vec![]),
            Dist {
                total_s: 0.0,
                median_s: 0.0,
                p95_s: 0.0
            }
        );
        // -0.0 == 0.0, so check the sign: an empty history must not print "-0.0s".
        assert!(dist(vec![]).total_s.is_sign_positive());
        let empty = summary(&[], 1);
        let out = text(&[], &empty, Path::new("/h"), 0);
        assert!(!out.contains("-0"), "{out}");
        let d = dist(vec![3.0, 1.0, 2.0]);
        assert_eq!((d.total_s, d.median_s, d.p95_s), (6.0, 2.0, 3.0));
        let d = dist(vec![4.0, 1.0, 3.0, 2.0]);
        assert_eq!(d.median_s, 2.5);
        // 1..=100: the 95th value; 1..=20: the 19th.
        assert_eq!(dist((1..=100).map(f64::from).collect()).p95_s, 95.0);
        assert_eq!(dist((1..=20).map(f64::from).collect()).p95_s, 19.0);
        assert_eq!(dist((1..=21).map(f64::from).collect()).p95_s, 20.0);
    }

    #[test]
    fn stats_share_and_gave_up() {
        let mut g = rec("a", 10.0, 0.0);
        g.started_at = None;
        let r = [rec("a", 10.0, 30.0), rec("a", 0.0, 50.0), g];
        let s = stats(&r.iter().collect::<Vec<_>>());
        assert_eq!(s.count, 3);
        assert_eq!(s.gave_up, 1);
        assert_eq!(s.wait.total_s, 20.0);
        // The job that gave up has no run time, so the run median is over 30 and 50.
        assert_eq!(s.run.median_s, 40.0);
        assert_eq!(s.wait_share, 20.0 / 100.0);
        assert_eq!(stats(&[]).wait_share, 0.0);
    }

    #[test]
    fn summary_groups_by_prefix() {
        let r = [
            rec("web: npm test", 1.0, 1.0),
            rec("web: npm run build", 3.0, 1.0),
            rec("api: cargo test", 0.0, 2.0),
        ];
        let refs: Vec<&Record> = r.iter().collect();
        let s = summary(&refs, 1);
        let names: Vec<_> = s.by_label.iter().map(|g| g.prefix.as_str()).collect();
        assert_eq!(names, ["api", "web"]);
        assert_eq!(s.by_label[1].stats.count, 2);
        assert_eq!(s.by_label[1].stats.wait.total_s, 4.0);
        assert_eq!(s.all.count, 3);
        let names: Vec<_> = summary(&refs, 2)
            .by_label
            .into_iter()
            .map(|g| g.prefix)
            .collect();
        assert_eq!(names, ["api: cargo", "web: npm"]);
    }

    #[test]
    fn prefix_words() {
        assert_eq!(prefix("web: npm test", 1), "web");
        assert_eq!(prefix("henesys build", 1), "henesys");
        assert_eq!(prefix("henesys build", 5), "henesys build");
        assert_eq!(prefix("", 1), "");
    }

    #[test]
    fn since_durations_and_dates() {
        let now = 1_000_000;
        assert_eq!(parse_since("2h", now), Ok(now - 7200));
        assert_eq!(parse_since("30m", now), Ok(now - 1800));
        assert_eq!(parse_since("90s", now), Ok(now - 90));
        assert_eq!(parse_since("1d", now), Ok(now - 86400));
        let day = parse_since("2026-01-02", now).unwrap();
        assert_eq!(parse_since("2026-01-02T00:00", now), Ok(day));
        assert_eq!(parse_since("2026-01-02 00:00:01", now), Ok(day + 1));
        assert_eq!(
            parse_since("2026-01-02 14:30", now),
            Ok(day + 14 * 3600 + 1800)
        );
        for bad in ["", "h", "2x", "2026-13-01", "2026-01-02 25:00", "yesterday"] {
            assert!(parse_since(bad, now).is_err(), "{bad}");
        }
    }
}
