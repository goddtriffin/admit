//! Long-range usage storage: daily raw samples, 5-minute and hourly rollups, count-based pruning and
//! compaction of the learning file. Everything here is deterministic: no wall clock except the `now` passed in,
//! sorted output, and files rewritten only when their content changes.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use jiff::Timestamp;
use nix::errno::Errno;
use nix::fcntl::{Flock, FlockArg};
use serde::{Deserialize, Serialize};

use crate::error::Error;

pub const KEEP_RAW_DAYS: usize = 35;
pub const KEEP_ROLL5M_MONTHS: usize = 13;
pub const KEEP_ROLL1H_YEARS: usize = 5;
pub const KEEP_RUNS_PER_KEY: usize = 20;
pub const FIVE_MIN_MS: i64 = 300_000;
pub const HOUR_MS: i64 = 3_600_000;
pub const DAY_MS: i64 = 86_400_000;
/// Outside processes kept per hourly rollup (the 5-minute ones keep none, to stay small).
const TOP_OUTSIDE_HOURLY: usize = 2;
const MAX_GAP_MS: i64 = 60_000;
const DEFAULT_GAP_MS: i64 = 30_000;
const TARGET_CPU_PCT: u64 = 90;
const MARKER: &str = "maintained";
const ROLLED_THROUGH: &str = "rolled-through";
const ROLL_FAILED: &str = "roll-failed";
const HISTORY_BACKUP: &str = "pre-0.6.0";

/// An outside process: (name, resident MB).
pub type Outside = (String, u64);

/// One raw sample. Units are in the names (memory in MB, CPU in percent, `job_cpu_pct` in percent of one
/// core); `t` is UTC epoch milliseconds; `press` is 0 none, 1 warn, 2 critical.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Raw {
    pub t: i64,
    pub cpu: u64,
    pub mem_pct: u64,
    pub used_mb: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avail_mb: Option<u64>,
    pub swap: bool,
    pub press: u8,
    pub load1: f64,
    pub run: u32,
    pub wait: u32,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub blocked: BTreeMap<String, u32>,
    pub rsv_cpu: u64,
    pub rsv_mb: u64,
    /// What the running jobs hold back beyond their live use (`admit::mem_snapshot`), cold reserves included; `rsv_mb` is
    /// the sum of their asks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hold_mb: Option<u64>,
    pub job_cpu_pct: u64,
    pub job_mb: u64,
    /// Memory of processes that ended jobs left behind (daemons). Part of the outside memory. Absent when there is none,
    /// and in samples from before 0.16.0.
    /// The stored name is short because every byte here costs 0.1 MB over the retention.
    #[serde(rename = "left", default, skip_serializing_if = "Option::is_none")]
    pub daemon_mb: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub top_outside: Vec<Outside>,
}

/// `[min, mean, p95]`.
pub type Triple = [u64; 3];

/// One 5-minute or hourly bucket. Memory is in MB, `*_s` fields are whole seconds (left out when zero), the
/// `*_cpu`/`job_*` fields are the bucket's mean. Only hourly buckets carry `top_outside`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Rollup {
    pub t: i64,
    pub cpu_pct: Triple,
    pub avail_mb: Triple,
    pub load1_x100: Triple,
    pub used_mb: u64,
    pub job_cpu_pct: u64,
    pub job_mb: u64,
    pub rsv_cpu: u64,
    pub rsv_mb: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_s: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_s: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lull_s: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub swap_s: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub press_s: Option<u64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub blocked_s: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub top_outside: Vec<Outside>,
}

#[must_use]
pub fn day_of(ms: i64) -> String {
    Timestamp::from_millisecond(ms)
        .unwrap_or_default()
        .strftime("%Y-%m-%d")
        .to_string()
}

#[must_use]
pub fn day_start_ms(day: &str) -> Option<i64> {
    let ts: Timestamp = format!("{day}T00:00:00Z").parse().ok()?;
    Some(ts.as_millisecond())
}

#[must_use]
pub fn raw_dir(base: &Path) -> PathBuf {
    base.join("raw")
}

pub fn append_raw(base: &Path, s: &Raw) -> Result<(), Error> {
    let dir = raw_dir(base);
    fs::create_dir_all(&dir)?;
    let mut line = serde_json::to_vec(s)?;
    line.push(b'\n');
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(format!("{}.jsonl", day_of(s.t))))?
        .write_all(&line)?;
    Ok(())
}

fn files_with(dir: &Path, prefix: &str) -> Vec<PathBuf> {
    let Ok(rd) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = rd
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                n.starts_with(prefix) && Path::new(n).extension().is_some_and(|x| x == "jsonl")
            })
        })
        .collect();
    files.sort();
    files
}

fn day_files(base: &Path) -> Vec<(String, PathBuf)> {
    files_with(&raw_dir(base), "")
        .into_iter()
        .filter_map(|p| {
            let day = p.file_stem()?.to_str()?.to_string();
            day_start_ms(&day).map(|_| (day, p))
        })
        .collect()
}

fn read_raw_file(path: &Path) -> Vec<Raw> {
    let mut v: Vec<Raw> = fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    v.sort_by_key(|s| s.t);
    v
}

/// Raw samples at or after `since_ms`, oldest first.
#[must_use]
pub fn read_raw_since(base: &Path, since_ms: i64) -> Vec<Raw> {
    let from_day = day_of(since_ms);
    let mut all: Vec<Raw> = day_files(base)
        .into_iter()
        .filter(|(d, _)| *d >= from_day)
        .flat_map(|(_, p)| read_raw_file(&p))
        .filter(|s| s.t >= since_ms)
        .collect();
    all.sort_by_key(|s| s.t);
    all
}

/// Which rollup file family to read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RollKind {
    Five,
    Hour,
}

impl RollKind {
    #[must_use]
    pub const fn bucket_ms(self) -> i64 {
        match self {
            Self::Five => FIVE_MIN_MS,
            Self::Hour => HOUR_MS,
        }
    }

    const fn prefix(self) -> &'static str {
        match self {
            Self::Five => "roll5m-",
            Self::Hour => "roll1h-",
        }
    }
}

/// Rollup buckets that overlap `[from_ms, until_ms)`, oldest first. Buckets are whole: the first and last
/// may stick out of the window.
#[must_use]
pub fn read_rollups(base: &Path, kind: RollKind, from_ms: i64, until_ms: i64) -> Vec<Rollup> {
    let width = kind.bucket_ms();
    let lo = day_of(from_ms);
    let hi = day_of(until_ms - 1);
    let mut rows: Vec<Rollup> = files_with(base, kind.prefix())
        .iter()
        .filter(|p| {
            // `roll5m-YYYY-MM` or `roll1h-YYYY`: skip files wholly outside the window.
            let Some(period) = p
                .file_stem()
                .and_then(|s| s.to_str())
                .and_then(|s| s.strip_prefix(kind.prefix()))
            else {
                return true;
            };
            let n = period.len();
            lo.get(..n).is_none_or(|l| period >= l) && hi.get(..n).is_none_or(|h| period <= h)
        })
        .filter_map(|p| fs::read_to_string(p).ok())
        .flat_map(|t| {
            t.lines()
                .filter_map(|l| serde_json::from_str::<Rollup>(l).ok())
                .collect::<Vec<_>>()
        })
        .filter(|r| r.t + width > from_ms && r.t < until_ms)
        .collect();
    rows.sort_by_key(|r| r.t);
    rows
}

fn percentile95(sorted: &[u64]) -> u64 {
    let rank = (sorted.len() * 95).div_ceil(100).max(1);
    sorted.get(rank - 1).copied().unwrap_or(0)
}

fn triple(values: impl Iterator<Item = u64>) -> Triple {
    let mut v: Vec<u64> = values.collect();
    v.sort_unstable();
    let Some((&min, n)) = v.first().zip(u64::try_from(v.len()).ok()) else {
        return [0; 3];
    };
    let mean = (v.iter().sum::<u64>() + n / 2) / n;
    [min, mean, percentile95(&v)]
}

fn centi(x: f64) -> u64 {
    format!("{:.0}", (x * 100.0).max(0.0)).parse().unwrap_or(0)
}

/// Buckets one sorted run of raw samples. A sample counts for the gap to the next sample (at most 60 s;
/// 30 s for the last one), so lulls and waits are measured in time, not samples. `outside` is how many
/// outside processes each bucket keeps.
#[must_use]
pub fn aggregate(samples: &[Raw], bucket_ms: i64, outside: usize) -> Vec<Rollup> {
    let mut groups: BTreeMap<i64, Vec<(usize, &Raw)>> = BTreeMap::new();
    for (i, s) in samples.iter().enumerate() {
        groups
            .entry(s.t.div_euclid(bucket_ms) * bucket_ms)
            .or_default()
            .push((i, s));
    }
    groups
        .into_iter()
        .map(|(t, group)| rollup(t, &group, samples, outside))
        .collect()
}

fn rollup(t: i64, group: &[(usize, &Raw)], all: &[Raw], outside_n: usize) -> Rollup {
    let rows: Vec<&Raw> = group.iter().map(|(_, s)| *s).collect();
    let mean = |f: fn(&Raw) -> u64| triple(rows.iter().map(|s| f(s)))[1];
    let mut r = Rollup {
        t,
        cpu_pct: triple(rows.iter().map(|s| s.cpu)),
        avail_mb: triple(rows.iter().filter_map(|s| s.avail_mb)),
        load1_x100: triple(rows.iter().map(|s| centi(s.load1))),
        used_mb: mean(|s| s.used_mb),
        job_cpu_pct: mean(|s| s.job_cpu_pct),
        job_mb: mean(|s| s.job_mb),
        rsv_cpu: mean(|s| s.rsv_cpu),
        rsv_mb: mean(|s| s.rsv_mb),
        wait_s: None,
        idle_s: None,
        lull_s: None,
        swap_s: None,
        press_s: None,
        blocked_s: BTreeMap::new(),
        top_outside: Vec::new(),
    };
    let (mut wait_ms, mut idle_ms, mut lull_ms, mut swap_ms, mut press_ms) = (0, 0, 0, 0, 0);
    let mut outside: BTreeMap<String, u64> = BTreeMap::new();
    let mut blocked: BTreeMap<String, u64> = BTreeMap::new();
    for (i, s) in group {
        let gap = all
            .get(i + 1)
            .map_or(DEFAULT_GAP_MS, |next| (next.t - s.t).clamp(0, MAX_GAP_MS));
        let ms = u64::try_from(gap).unwrap_or(0);
        if s.wait > 0 {
            wait_ms += ms;
            if s.cpu < TARGET_CPU_PCT {
                idle_ms += ms;
            }
            for (blocker, count) in &s.blocked {
                if *count > 0 {
                    *blocked.entry(blocker.clone()).or_default() += ms;
                }
            }
        }
        if s.run == 0 && s.wait == 0 && s.cpu < 20 {
            lull_ms += ms;
        }
        if s.swap {
            swap_ms += ms;
        }
        if s.press > 0 {
            press_ms += ms;
        }
        for (name, mb) in &s.top_outside {
            let best = outside.entry(name.clone()).or_default();
            *best = (*best).max(*mb);
        }
    }
    let some = |ms: u64| {
        let s = (ms + 500) / 1000;
        (s > 0).then_some(s)
    };
    r.wait_s = some(wait_ms);
    r.idle_s = some(idle_ms);
    r.lull_s = some(lull_ms);
    r.swap_s = some(swap_ms);
    r.press_s = some(press_ms);
    r.blocked_s = blocked
        .into_iter()
        .filter_map(|(k, ms)| some(ms).map(|s| (k, s)))
        .collect();
    let mut top: Vec<Outside> = outside.into_iter().collect();
    top.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    top.truncate(outside_n);
    r.top_outside = top;
    r
}

fn line_t(line: &str) -> Option<i64> {
    serde_json::from_str::<serde_json::Value>(line)
        .ok()?
        .get("t")?
        .as_i64()
}

fn write_if_changed(path: &Path, text: &str) -> Result<bool, Error> {
    if fs::read_to_string(path).is_ok_and(|old| old == text) {
        return Ok(false);
    }
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned());
    let tmp = path.with_file_name(format!(
        ".{}.{}.tmp",
        name.unwrap_or_default(),
        std::process::id()
    ));
    fs::write(&tmp, text)?;
    fs::rename(&tmp, path)?;
    Ok(true)
}

/// Adds `rows` to the rollup file `path`, unless it already holds a bucket inside `[from, to)`.
/// The file stays sorted by `t`.
fn merge_rollups(path: &Path, rows: &[Rollup], from: i64, to: i64) -> Result<bool, Error> {
    let old = fs::read_to_string(path).unwrap_or_default();
    let mut lines: Vec<(i64, String)> = old
        .lines()
        .filter_map(|l| line_t(l).map(|t| (t, l.to_string())))
        .collect();
    if lines.iter().any(|(t, _)| (from..to).contains(t)) {
        return Ok(false);
    }
    for r in rows {
        lines.push((r.t, serde_json::to_string(r)?));
    }
    lines.sort();
    let mut text = lines
        .into_iter()
        .map(|(_, l)| l)
        .collect::<Vec<_>>()
        .join("\n");
    text.push('\n');
    write_if_changed(path, &text)
}

fn roll5m_path(base: &Path, t: i64) -> PathBuf {
    base.join(format!("roll5m-{}.jsonl", &day_of(t)[..7]))
}

fn roll1h_path(base: &Path, t: i64) -> PathBuf {
    base.join(format!("roll1h-{}.jsonl", &day_of(t)[..4]))
}

/// Writes both rollups for one closed day. Days that already have rollups are left alone.
pub fn roll_day(base: &Path, day: &str, path: &Path) -> Result<(), Error> {
    let Some(start) = day_start_ms(day) else {
        return Ok(());
    };
    let samples = read_raw_file(path);
    if samples.is_empty() {
        return Ok(());
    }
    let (end, five, hourly) = (
        start + DAY_MS,
        aggregate(&samples, FIVE_MIN_MS, 0),
        aggregate(&samples, HOUR_MS, TOP_OUTSIDE_HOURLY),
    );
    merge_rollups(&roll5m_path(base, start), &five, start, end)?;
    merge_rollups(&roll1h_path(base, start), &hourly, start, end)?;
    Ok(())
}

fn keep_newest(files: &[PathBuf], keep: usize) -> usize {
    let extra = files.len().saturating_sub(keep);
    for old in files.iter().take(extra) {
        let _ = fs::remove_file(old);
    }
    extra
}

pub fn prune_rollups(base: &Path) {
    keep_newest(&files_with(base, "roll5m-"), KEEP_ROLL5M_MONTHS);
    keep_newest(&files_with(base, "roll1h-"), KEEP_ROLL1H_YEARS);
}

pub fn prune_raw(base: &Path) {
    keep_newest(
        &day_files(base)
            .into_iter()
            .map(|(_, p)| p)
            .collect::<Vec<_>>(),
        KEEP_RAW_DAYS,
    );
}

/// The lock every writer of the learning file holds: appends and compaction exclude each other.
fn lock_file(path: &Path, wait: bool) -> Result<Option<Flock<File>>, Error> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)?;
    let mode = if wait {
        FlockArg::LockExclusive
    } else {
        FlockArg::LockExclusiveNonblock
    };
    match Flock::lock(file, mode) {
        Ok(l) => Ok(Some(l)),
        Err((_, Errno::EWOULDBLOCK)) => Ok(None),
        Err((_, e)) => Err(Error::Sys(e)),
    }
}

/// Holds the learning file's lock (blocking) until dropped.
pub fn lock_history(path: &Path) -> Result<Flock<File>, Error> {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned());
    let lock = path.with_file_name(format!("{}.lock", name.unwrap_or_default()));
    lock_file(&lock, true).map(|l| l.expect("a blocking lock is held or an error"))
}

/// One-time copy of the learning file before its first compaction. Never overwritten.
fn backup_once(path: &Path, text: &str) -> Result<(), Error> {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned());
    let backup = path.with_file_name(format!("{}.{HISTORY_BACKUP}", name.unwrap_or_default()));
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&backup)
    {
        Ok(mut f) => Ok(f.write_all(text.as_bytes())?),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Keeps, per (cmd, cwd), the last `keep` lines that learning counts, plus every line newer than the
/// oldest of those (so learning sees the same runs it saw before), in original order and bytes. Lines it
/// cannot read are kept. Returns whether the file changed. Holds the history lock for the whole
/// read-and-replace, so a concurrent `history::append` is never lost.
pub fn compact_history(path: &Path, keep: usize) -> Result<bool, Error> {
    if !path.exists() {
        return Ok(false);
    }
    let _lock = lock_history(path)?;
    let Ok(text) = fs::read_to_string(path) else {
        return Ok(false);
    };
    let lines: Vec<&str> = text.lines().collect();
    let key = |l: &str| -> Option<(String, bool)> {
        let v: serde_json::Value = serde_json::from_str(l).ok()?;
        let key = format!("{}\u{0}{}", v.get("cmd")?, v.get("cwd")?);
        let counted = serde_json::from_value::<crate::history::Entry>(v)
            .map_or(true, |e| crate::history::learns(&e));
        Some((key, counted))
    };
    let keys: Vec<Option<(String, bool)>> = lines.iter().map(|l| key(l)).collect();
    let mut seen: BTreeMap<&str, usize> = BTreeMap::new();
    let mut keep_line = vec![true; lines.len()];
    for (i, k) in keys.iter().enumerate().rev() {
        let Some((k, counted)) = k else { continue };
        let n = seen.entry(k.as_str()).or_default();
        keep_line[i] = *n < keep;
        if *counted {
            *n += 1;
        }
    }
    if keep_line.iter().all(|k| *k) {
        return Ok(false);
    }
    backup_once(path, &text)?;
    let mut out = String::new();
    for (l, k) in lines.iter().zip(&keep_line) {
        if *k {
            out.push_str(l);
            out.push('\n');
        }
    }
    write_if_changed(path, &out)
}

fn read_trim(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok().map(|s| s.trim().to_string())
}

/// Days whose rollup failed: skipped from then on, so one bad file does not hold up the rest.
fn note_failed(base: &Path, day: &str, err: &Error) {
    let path = base.join(ROLL_FAILED);
    let mut days: Vec<String> = fs::read_to_string(&path)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect();
    if days.iter().any(|d| d == day) {
        return;
    }
    eprintln!("admit: could not roll up {day}, skipping it from now on: {err}");
    days.push(day.to_string());
    days.sort();
    let _ = write_if_changed(&path, &(days.join("\n") + "\n"));
}

/// Once per UTC day: roll up the closed days not rolled yet, prune by count, compact the learning file.
/// Only one process maintains at a time; the others skip. Nothing here holds the state lock.
pub fn maintain(base: &Path, now_ms: i64) {
    let today = day_of(now_ms);
    let marker = base.join(MARKER);
    if read_trim(&marker).is_some_and(|m| m == today) {
        return;
    }
    if fs::create_dir_all(base).is_err() {
        return;
    }
    let Ok(Some(_guard)) = lock_file(&base.join("maintain.lock"), false) else {
        return;
    };
    if read_trim(&marker).is_some_and(|m| m == today) {
        return;
    }
    let through = read_trim(&base.join(ROLLED_THROUGH)).unwrap_or_default();
    let mut last = through.clone();
    for (day, path) in day_files(base) {
        if day < today && day > through {
            if let Err(e) = roll_day(base, &day, &path) {
                note_failed(base, &day, &e);
            }
            last = day;
        }
    }
    if last != through {
        let _ = write_if_changed(&base.join(ROLLED_THROUGH), &(last + "\n"));
    }
    prune_raw(base);
    prune_rollups(base);
    let _ = compact_history(&base.join("history.jsonl"), KEEP_RUNS_PER_KEY);
    let _ = write_if_changed(&marker, &today);
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: i64 = 1_780_000_000_000 / DAY_MS * DAY_MS;

    pub fn raw(t: i64, cpu: u64, run: u32, wait: u32) -> Raw {
        Raw {
            t,
            cpu,
            mem_pct: 61,
            used_mb: 20_480,
            avail_mb: Some(9216),
            swap: false,
            press: 0,
            load1: 3.25,
            run,
            wait,
            blocked: if wait > 0 {
                BTreeMap::from([("ramp".to_string(), wait)])
            } else {
                BTreeMap::new()
            },
            rsv_cpu: u64::from(run) * 8,
            rsv_mb: u64::from(run) * 6144,
            hold_mb: Some(u64::from(run) * 3072),
            job_cpu_pct: cpu * 4,
            job_mb: u64::from(run) * 3072,
            daemon_mb: Some(3072),
            top_outside: vec![
                ("Safari".into(), 2194),
                ("Xcode".into(), 1717),
                ("Slack".into(), 858),
            ],
        }
    }

    fn full_day(start: i64, run: u32, wait_midday: i64) -> Vec<Raw> {
        (0..2880)
            .map(|i| {
                let wait = u32::from(wait_midday > 0 && (1080..1800).contains(&i));
                raw(
                    start + i * 30_000,
                    30 + u64::try_from(i % 70).unwrap(),
                    run,
                    wait,
                )
            })
            .collect()
    }

    fn write_day(base: &Path, start: i64, samples: &[Raw]) {
        let dir = raw_dir(base);
        fs::create_dir_all(&dir).unwrap();
        let text: String = samples
            .iter()
            .map(|s| serde_json::to_string(s).unwrap() + "\n")
            .collect();
        fs::write(dir.join(format!("{}.jsonl", day_of(start))), text).unwrap();
    }

    #[test]
    fn raw_samples_go_to_the_utc_day_file_and_read_back() {
        let t = tempfile::tempdir().unwrap();
        let a = raw(T0 + DAY_MS - 30_000, 10, 0, 0);
        let b = raw(T0 + DAY_MS, 20, 1, 0);
        append_raw(t.path(), &a).unwrap();
        append_raw(t.path(), &b).unwrap();
        let names: Vec<String> = day_files(t.path()).into_iter().map(|(d, _)| d).collect();
        assert_eq!(names, [day_of(T0), day_of(T0 + DAY_MS)]);
        assert_eq!(read_raw_since(t.path(), T0), vec![a, b.clone()]);
        assert_eq!(read_raw_since(t.path(), T0 + DAY_MS), vec![b]);
    }

    #[test]
    fn rollups_hold_min_mean_p95_and_time_in_each_state() {
        let mut s: Vec<Raw> = (0..10)
            .map(|i| raw(T0 + i * 30_000, 10 * u64::try_from(i + 1).unwrap(), 0, 0))
            .collect();
        s[0].run = 1;
        s[0].wait = 2;
        s[0].blocked = BTreeMap::from([("ramp".to_string(), 2)]);
        s[0].cpu = 50;
        s[1].swap = true;
        s[1].press = 2;
        s[9].cpu = 5;
        let r = aggregate(&s, FIVE_MIN_MS, 0);
        assert_eq!(r.len(), 1);
        let r = &r[0];
        assert_eq!(r.t, T0);
        assert_eq!(r.cpu_pct, [5, 50, 90]);
        assert_eq!(r.wait_s, Some(30));
        assert_eq!(r.idle_s, Some(30), "waiting at 50% is below the 95% target");
        assert_eq!(r.blocked_s, BTreeMap::from([("ramp".to_string(), 30)]));
        assert_eq!((r.swap_s, r.press_s), (Some(30), Some(30)));
        assert_eq!(
            r.lull_s,
            Some(30),
            "no jobs and cpu under 20%: only the last sample"
        );
        assert!(r.top_outside.is_empty(), "5-minute buckets keep no names");
    }

    #[test]
    fn hourly_buckets_keep_the_two_largest_outside_processes() {
        let r = aggregate(&full_day(T0, 1, 0), HOUR_MS, 2);
        assert_eq!(r.len(), 24);
        assert_eq!(
            r[0].top_outside,
            vec![("Safari".to_string(), 2194), ("Xcode".to_string(), 1717)]
        );
    }

    #[test]
    fn rollups_are_byte_identical_on_every_run_and_sorted() {
        let day = full_day(T0, 1, 1);
        let text = || -> Vec<String> {
            aggregate(&day, HOUR_MS, 2)
                .iter()
                .map(|r| serde_json::to_string(r).unwrap())
                .collect()
        };
        assert_eq!(text(), text());
        let five = aggregate(&day, FIVE_MIN_MS, 0);
        assert_eq!(five.len(), 288);
        assert!(five.iter().map(|r| r.t).is_sorted());
    }

    #[test]
    fn maintenance_rolls_closed_days_once_and_converges() {
        let t = tempfile::tempdir().unwrap();
        let base = t.path();
        write_day(base, T0, &full_day(T0, 1, 0));
        write_day(base, T0 + DAY_MS, &full_day(T0 + DAY_MS, 0, 0));
        let now = T0 + DAY_MS + 5 * HOUR_MS;
        maintain(base, now);
        let m5 = fs::read_to_string(roll5m_path(base, T0)).unwrap();
        assert_eq!(m5.lines().count(), 288, "only the closed day is rolled up");
        let h1 = fs::read_to_string(roll1h_path(base, T0)).unwrap();
        assert_eq!(h1.lines().count(), 24);
        assert_eq!(fs::read_to_string(base.join(MARKER)).unwrap(), day_of(now));
        fs::remove_file(base.join(MARKER)).unwrap();
        maintain(base, now);
        assert_eq!(fs::read_to_string(roll5m_path(base, T0)).unwrap(), m5);
        assert_eq!(fs::read_to_string(roll1h_path(base, T0)).unwrap(), h1);
        maintain(base, T0 + 2 * DAY_MS);
        let m5 = fs::read_to_string(roll5m_path(base, T0)).unwrap();
        assert_eq!(m5.lines().count(), 576);
        assert!(m5.lines().filter_map(line_t).is_sorted());
    }

    #[test]
    fn pruning_is_by_count() {
        let t = tempfile::tempdir().unwrap();
        let base = t.path();
        fs::create_dir_all(raw_dir(base)).unwrap();
        for d in 0..40 {
            fs::write(
                raw_dir(base).join(format!("{}.jsonl", day_of(T0 + d * DAY_MS))),
                "",
            )
            .unwrap();
        }
        for m in 1..=15 {
            fs::write(base.join(format!("roll5m-2025-{m:02}.jsonl")), "").unwrap();
        }
        for y in 2018..=2026 {
            fs::write(base.join(format!("roll1h-{y}.jsonl")), "").unwrap();
        }
        prune_raw(base);
        prune_rollups(base);
        assert_eq!(day_files(base).len(), KEEP_RAW_DAYS);
        assert_eq!(
            day_files(base)[0].0,
            day_of(T0 + 5 * DAY_MS),
            "the oldest go first"
        );
        assert_eq!(files_with(base, "roll5m-").len(), KEEP_ROLL5M_MONTHS);
        assert!(base.join("roll5m-2025-03.jsonl").exists());
        assert!(!base.join("roll5m-2025-02.jsonl").exists());
        let years = files_with(base, "roll1h-");
        assert_eq!(years.len(), KEEP_ROLL1H_YEARS);
        assert!(years[0].ends_with("roll1h-2022.jsonl"));
    }

    #[test]
    fn history_keeps_the_last_20_runs_per_command_and_directory() {
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join("history.jsonl");
        let mut lines = Vec::new();
        for i in 0..30 {
            lines.push(format!(
                r#"{{"ts":"{i}","cmd":["cargo","test"],"cwd":"/a","extra":{i}}}"#
            ));
            if i % 10 == 0 {
                lines.push(format!(r#"{{"cmd":["make"],"cwd":"/a","n":{i}}}"#));
            }
        }
        lines.push("not json".into());
        fs::write(&p, lines.join("\n") + "\n").unwrap();
        assert!(compact_history(&p, 20).unwrap());
        let out = fs::read_to_string(&p).unwrap();
        let cargo: Vec<&str> = out.lines().filter(|l| l.contains("cargo")).collect();
        assert_eq!(cargo.len(), 20);
        assert!(cargo[0].contains(r#""extra":10"#) && cargo[19].contains(r#""extra":29"#));
        assert_eq!(out.lines().filter(|l| l.contains("make")).count(), 3);
        assert!(
            out.contains("not json"),
            "lines it cannot read are not its to drop"
        );
        assert!(
            !compact_history(&p, 20).unwrap(),
            "second run changes nothing"
        );
        assert!(!compact_history(&t.path().join("none"), 20).unwrap());
    }

    fn entry_line(cmd: &str, i: u64, exit_code: i32, run_ms: u64) -> String {
        let e = crate::history::Entry {
            ts: Timestamp::from_second(1_780_000_000 + i64::try_from(i).unwrap()).unwrap(),
            cmd: vec![cmd.to_string()],
            cwd: "/a".into(),
            requested: crate::job::Weights::default(),
            measured: crate::stats::Stats {
                run_ms,
                ..Default::default()
            },
            exit_code,
            v: 9,
            repo: None,
            forced: Vec::new(),
        };
        serde_json::to_string(&e).unwrap()
    }

    #[test]
    fn compaction_keeps_20_counted_runs_even_among_quick_failures() {
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join("history.jsonl");
        let mut lines = Vec::new();
        for i in 0..30 {
            lines.push(entry_line("make", i, 0, 60_000));
            lines.push(entry_line("make", 1000 + i, 2, 10));
            lines.push(entry_line("make", 2000 + i, 2, 10));
        }
        fs::write(&p, lines.join("\n") + "\n").unwrap();
        let before = fs::read_to_string(&p).unwrap();
        assert!(compact_history(&p, 20).unwrap());
        let out = fs::read_to_string(&p).unwrap();
        let counted = out
            .lines()
            .filter(|l| l.contains(r#""exit_code":0"#))
            .count();
        assert_eq!(counted, 20, "20 counted runs survive, not 20 lines");
        assert!(!out.contains(&lines[27]), "older than the 20th counted run");
        assert!(out.contains(&lines[30]), "the 20th counted run");
        assert!(out.contains(&lines[89]), "newest failure kept");
        let backup = t.path().join("history.jsonl.pre-0.6.0");
        assert_eq!(fs::read_to_string(&backup).unwrap(), before);
        fs::write(
            &p,
            before.clone() + &entry_line("make", 5000, 0, 60_000) + "\n",
        )
        .unwrap();
        assert!(compact_history(&p, 20).unwrap());
        assert_eq!(
            fs::read_to_string(&backup).unwrap(),
            before,
            "the backup is never overwritten"
        );
    }

    #[test]
    fn appends_during_compaction_are_not_lost() {
        use crate::history::{self, Entry};
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join("history.jsonl");
        let old = (0..300)
            .map(|i| format!("{{\"cmd\":[\"old\"],\"cwd\":\"/a\",\"exit_code\":0,\"n\":{i}}}"))
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        fs::write(&p, old).unwrap();
        let mk = |n: usize| -> Entry {
            serde_json::from_str(&entry_line(&format!("new{n}"), 1, 0, 60_000)).unwrap()
        };
        let writers: Vec<_> = (0..4)
            .map(|w| {
                let p = p.clone();
                std::thread::spawn(move || {
                    for i in 0..150 {
                        history::append(&p, &mk(w * 1000 + i)).unwrap();
                    }
                })
            })
            .collect();
        let c = {
            let p = p.clone();
            std::thread::spawn(move || {
                for _ in 0..50 {
                    compact_history(&p, 20).unwrap();
                }
            })
        };
        for w in writers {
            w.join().unwrap();
        }
        c.join().unwrap();
        let out = fs::read_to_string(&p).unwrap();
        assert_eq!(out.lines().filter(|l| l.contains("new")).count(), 600);
        assert_eq!(out.lines().filter(|l| l.contains("old")).count(), 20);
    }

    #[test]
    fn month_and_year_boundaries_get_their_own_rollup_files() {
        let t = tempfile::tempdir().unwrap();
        let base = t.path();
        let dec31 = day_start_ms("2025-12-31").unwrap();
        write_day(base, dec31, &full_day(dec31, 1, 0));
        write_day(base, dec31 + DAY_MS, &full_day(dec31 + DAY_MS, 1, 0));
        maintain(base, dec31 + 3 * DAY_MS);
        assert!(base.join("roll5m-2025-12.jsonl").exists());
        assert!(base.join("roll5m-2026-01.jsonl").exists());
        assert!(base.join("roll1h-2025.jsonl").exists());
        assert!(base.join("roll1h-2026.jsonl").exists());
        let jan = fs::read_to_string(base.join("roll1h-2026.jsonl")).unwrap();
        assert_eq!(jan.lines().count(), 24);
    }

    #[test]
    fn a_failed_day_is_skipped_once_and_pruning_still_runs() {
        let t = tempfile::tempdir().unwrap();
        let base = t.path();
        write_day(base, T0, &full_day(T0, 1, 0));
        write_day(base, T0 + DAY_MS, &full_day(T0 + DAY_MS, 1, 0));
        for d in 2..40 {
            fs::write(
                raw_dir(base).join(format!("{}.jsonl", day_of(T0 + d * DAY_MS))),
                "",
            )
            .unwrap();
        }
        fs::create_dir(roll5m_path(base, T0)).unwrap();
        let now = T0 + 41 * DAY_MS;
        maintain(base, now);
        assert_eq!(fs::read_to_string(base.join(MARKER)).unwrap(), day_of(now));
        assert_eq!(day_files(base).len(), KEEP_RAW_DAYS, "pruned anyway");
        let failed = fs::read_to_string(base.join(ROLL_FAILED)).unwrap();
        assert!(failed.contains(&day_of(T0)));
        assert_eq!(
            fs::read_to_string(base.join(ROLLED_THROUGH))
                .unwrap()
                .trim(),
            day_of(T0 + 39 * DAY_MS)
        );
        assert!(roll_day(base, "2026-13-99", Path::new("x")).is_ok());
    }

    #[test]
    fn only_new_days_are_rolled() {
        let t = tempfile::tempdir().unwrap();
        let base = t.path();
        write_day(base, T0, &full_day(T0, 1, 0));
        maintain(base, T0 + DAY_MS + HOUR_MS);
        fs::remove_file(roll5m_path(base, T0)).unwrap();
        write_day(base, T0 + DAY_MS, &full_day(T0 + DAY_MS, 1, 0));
        maintain(base, T0 + 2 * DAY_MS + HOUR_MS);
        let m5 = fs::read_to_string(roll5m_path(base, T0)).unwrap();
        let ts: Vec<i64> = m5.lines().filter_map(line_t).collect();
        assert_eq!(ts.len(), 288, "only the new day was rolled");
        assert!(ts.iter().all(|t| *t >= T0 + DAY_MS));
    }

    fn lens(day: &[Raw]) -> (usize, usize, usize) {
        let sum = |v: Vec<String>| v.iter().map(|l| l.len() + 1).sum::<usize>();
        let one = |s: &Raw| serde_json::to_string(s).unwrap();
        let roll = |r: &Rollup| serde_json::to_string(r).unwrap();
        (
            sum(day.iter().map(one).collect()),
            sum(aggregate(day, FIVE_MIN_MS, 0).iter().map(roll).collect()),
            sum(aggregate(day, HOUR_MS, TOP_OUTSIDE_HOURLY)
                .iter()
                .map(roll)
                .collect()),
        )
    }

    #[test]
    fn a_full_retention_fits_in_about_60_mb() {
        let total = |(raw, five, hour): (usize, usize, usize)| {
            raw * KEEP_RAW_DAYS + five * KEEP_ROLL5M_MONTHS * 31 + hour * KEEP_ROLL1H_YEARS * 366
        };
        let busy = lens(&full_day(T0, 2, 1));
        let calm = lens(&full_day(T0, 1, 0));
        eprintln!(
            "bytes per day, a sample every 30 s all day: raw {}, 5m {}, 1h {}; total {} (waiting 09:00 to 15:00 daily) / {} (never waiting)",
            busy.0,
            busy.1,
            busy.2,
            total(busy),
            total(calm)
        );
        eprintln!("bytes per sample: {}", busy.0 / 2880);
        assert!(total(busy) < 60 * 1_000_000, "{} bytes", total(busy));
    }

    #[test]
    fn a_sample_without_the_hold_still_loads() {
        let mut s = raw(T0, 10, 1, 0);
        assert!(
            serde_json::to_string(&s)
                .unwrap()
                .contains(r#""hold_mb":3072"#)
        );
        s.hold_mb = None;
        let old = serde_json::to_string(&s).unwrap();
        assert!(!old.contains("hold_mb"), "{old}");
        assert_eq!(serde_json::from_str::<Raw>(&old).unwrap(), s);
    }

    #[test]
    fn samples_read_both_ways_with_and_without_the_daemon_memory() {
        let mut s = raw(T0, 10, 1, 0);
        let new = serde_json::to_string(&s).unwrap();
        assert!(new.contains(r#""left":3072"#), "{new}");
        s.daemon_mb = None;
        let old = serde_json::to_string(&s).unwrap();
        assert!(!old.contains("left"), "{old}");
        assert_eq!(serde_json::from_str::<Raw>(&old).unwrap(), s);
    }
}
