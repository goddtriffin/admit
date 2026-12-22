use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::admit::Block;
use crate::error::Error;
use crate::job::Weights;
use crate::store;

pub const KEEP_FILES: usize = 5;
const MAX_LINE: usize = 4000;
const MAX_COMMAND: usize = 80;
const MAX_CWD: usize = 512;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobInfo {
    pub id: String,
    pub pid: u32,
    pub cwd: String,
    pub repo: Option<String>,
    pub command: String,
    pub cpu: u32,
    pub mem: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub forced: Vec<String>,
    /// Where the memory ask came from: a history pool (`history::Pool::key`), "hint", "forced" or "cold".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool: Option<String>,
}

impl JobInfo {
    #[must_use]
    pub fn new(id: &str, pid: u32, cwd: &str, cmd: &[String], w: Weights) -> Self {
        Self {
            id: id.into(),
            pid,
            cwd: cwd.chars().take(MAX_CWD).collect(),
            repo: repo_of(Path::new(cwd)),
            command: short_command(cmd),
            cpu: w.cpu,
            mem: w.mem,
            forced: Vec::new(),
            pool: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReasonTime {
    pub reason: Block,
    pub ms: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "lowercase")]
pub enum Event {
    Queued {
        ts: Timestamp,
        #[serde(flatten)]
        job: JobInfo,
    },
    Started {
        ts: Timestamp,
        #[serde(flatten)]
        job: JobInfo,
        wait_ms: u64,
        reasons: Vec<ReasonTime>,
        #[serde(default)]
        reserved_cpu: u32,
        #[serde(default)]
        reserved_mem: u64,
    },
    Finished {
        ts: Timestamp,
        #[serde(flatten)]
        job: JobInfo,
        exit: i32,
        wall_ms: u64,
        cpu_ms: u64,
        peak_rss: u64,
    },
    Sample {
        ts: Timestamp,
        cpu_pct: u64,
        mem_pct: u64,
        load1: f64,
        load5: f64,
        ncpu: u32,
        running: u32,
        waiting: u32,
        blocked: BTreeMap<String, u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mem_avail: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pressure: Option<String>,
    },
}

impl Event {
    #[must_use]
    pub const fn ts(&self) -> Timestamp {
        match self {
            Self::Queued { ts, .. }
            | Self::Started { ts, .. }
            | Self::Finished { ts, .. }
            | Self::Sample { ts, .. } => *ts,
        }
    }
}

#[must_use]
pub fn short_command(cmd: &[String]) -> String {
    cmd.iter()
        .take(2)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(MAX_COMMAND)
        .collect()
}

#[must_use]
pub fn repo_of(cwd: &Path) -> Option<String> {
    cwd.ancestors()
        .find(|d| d.join(".git").exists())
        .and_then(|d| d.file_name())
        .map(|n| n.to_string_lossy().into_owned())
}

#[must_use]
pub fn file_name(ts: Timestamp) -> String {
    format!("history-{}.jsonl", ts.strftime("%Y-%m"))
}

pub fn append(dir: &Path, event: &Event) -> Result<(), Error> {
    fs::create_dir_all(dir)?;
    let mut line = serde_json::to_vec(event)?;
    if line.len() >= MAX_LINE {
        return Err(Error::Probe("history line too long".into()));
    }
    line.push(b'\n');
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(file_name(event.ts())))?
        .write_all(&line)?;
    Ok(())
}

pub fn record(dir: &Path, event: &Event) {
    if let Err(e) = append(dir, event) {
        eprintln!("admit: could not write history: {e}");
    }
}

fn monthly_files(dir: &Path) -> Vec<PathBuf> {
    let Ok(rd) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = rd
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                n.starts_with("history-") && Path::new(n).extension().is_some_and(|x| x == "jsonl")
            })
        })
        .collect();
    files.sort();
    // A symlinked name for the same file (a renamed state directory left a link) must not count its runs twice.
    let mut seen = std::collections::BTreeSet::new();
    files.retain(|p| seen.insert(fs::canonicalize(p).unwrap_or_else(|_| p.clone())));
    files
}

/// One job event per (kind, job id, time): the same line read through two paths (or copied by a migration) counts once.
/// `monthly_files` already drops a second name for one file; this also covers a reader that globs both a state directory
/// and a symlinked old one, and lines copied between files.
fn dedup_job_events(events: &mut Vec<Event>) {
    let mut seen = std::collections::BTreeSet::new();
    events.retain(|e| {
        let key = match e {
            Event::Queued { job, .. } => (0u8, job.id.clone(), e.ts()),
            Event::Started { job, .. } => (1, job.id.clone(), e.ts()),
            Event::Finished { job, .. } => (2, job.id.clone(), e.ts()),
            Event::Sample { .. } => return true,
        };
        seen.insert(key)
    });
}

pub fn prune(dir: &Path) {
    crate::store::maintain(dir, Timestamp::now().as_millisecond());
    let files = monthly_files(dir);
    for old in files.iter().take(files.len().saturating_sub(KEEP_FILES)) {
        let _ = fs::remove_file(old);
    }
}

/// Time of the first event in the oldest monthly history file that has one: the earliest time job events
/// are known to exist for. (The file name only says the month; the file can start much later.)
#[must_use]
pub fn oldest_event_ms(dir: &Path) -> Option<i64> {
    monthly_files(dir).into_iter().find_map(|p| {
        fs::read_to_string(p)
            .ok()?
            .lines()
            .filter_map(|l| serde_json::from_str::<Event>(l).ok())
            .map(|e| e.ts().as_millisecond())
            .min()
    })
}

/// Whether a monthly file can hold events at or after `since` (judged by its `history-YYYY-MM` name).
fn month_file_reaches(path: &Path, since: Timestamp) -> bool {
    let from = since.strftime("%Y-%m").to_string();
    path.file_stem()
        .and_then(|s| s.to_str())
        .and_then(|s| s.strip_prefix("history-"))
        .is_none_or(|m| m >= from.as_str())
}

/// Events from the monthly history files only (jobs, and the samples older versions wrote there).
#[must_use]
pub fn read_history_since(dir: &Path, since: Timestamp) -> Vec<Event> {
    let mut events: Vec<Event> = monthly_files(dir)
        .iter()
        .filter(|p| month_file_reaches(p, since))
        .filter_map(|p| fs::read_to_string(p).ok())
        .flat_map(|t| {
            t.lines()
                .filter_map(|l| serde_json::from_str::<Event>(l).ok())
                .collect::<Vec<_>>()
        })
        .filter(|e| e.ts() >= since)
        .collect();
    events.sort_by_key(Event::ts);
    dedup_job_events(&mut events);
    events
}

#[must_use]
pub fn read_since(dir: &Path, since: Timestamp) -> Vec<Event> {
    let mut events: Vec<Event> = monthly_files(dir)
        .iter()
        .filter(|p| month_file_reaches(p, since))
        .filter_map(|p| fs::read_to_string(p).ok())
        .flat_map(|t| {
            t.lines()
                .filter_map(|l| serde_json::from_str::<Event>(l).ok())
                .collect::<Vec<_>>()
        })
        .filter(|e| e.ts() >= since)
        .collect();
    events.extend(
        store::read_raw_since(dir, since.as_millisecond())
            .iter()
            .map(sample_event),
    );
    events.sort_by_key(Event::ts);
    dedup_job_events(&mut events);
    events
}

/// The raw sample as the report's sample event.
fn sample_event(r: &store::Raw) -> Event {
    Event::Sample {
        ts: Timestamp::from_millisecond(r.t).unwrap_or_default(),
        cpu_pct: r.cpu,
        mem_pct: r.mem_pct,
        load1: r.load1,
        load5: r.load1,
        ncpu: 0,
        running: r.run,
        waiting: r.wait,
        blocked: r.blocked.clone(),
        mem_avail: r.avail_mb.map(|mb| mb << 20),
        pressure: Some(["normal", "warn", "critical"][usize::from(r.press.min(2))].into()),
    }
}

#[derive(Debug, Default)]
pub struct WaitTally {
    current: Option<(Block, i64)>,
    totals: BTreeMap<Block, u64>,
}

impl WaitTally {
    pub fn note(&mut self, now_ms: i64, next: Option<Block>) {
        if let Some((block, since)) = self.current {
            *self.totals.entry(block).or_default() += u64::try_from(now_ms - since).unwrap_or(0);
        }
        self.current = next.map(|b| (b, now_ms));
    }

    #[must_use]
    pub fn reasons(&self) -> Vec<ReasonTime> {
        self.totals
            .iter()
            .map(|(reason, ms)| ReasonTime {
                reason: *reason,
                ms: *ms,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(id: &str) -> JobInfo {
        JobInfo {
            id: id.into(),
            pid: 7,
            cwd: "/w".into(),
            repo: Some("r".into()),
            command: "cargo test".into(),
            cpu: 4,
            mem: 1 << 30,
            forced: Vec::new(),
            pool: None,
        }
    }

    fn ts(s: &str) -> Timestamp {
        s.parse().unwrap()
    }

    #[test]
    fn lines_are_written_and_parsed() {
        let t = tempfile::tempdir().unwrap();
        let when = ts("2026-11-19T10:00:00Z");
        let events = vec![
            Event::Queued {
                ts: when,
                job: info("a"),
            },
            Event::Started {
                ts: when,
                job: info("a"),
                wait_ms: 1500,
                reasons: vec![ReasonTime {
                    reason: Block::Ramp,
                    ms: 1500,
                }],
                reserved_cpu: 4,
                reserved_mem: 1 << 30,
            },
            Event::Finished {
                ts: when,
                job: info("a"),
                exit: 0,
                wall_ms: 9000,
                cpu_ms: 30_000,
                peak_rss: 1 << 20,
            },
            Event::Sample {
                ts: when,
                cpu_pct: 42,
                mem_pct: 50,
                load1: 3.5,
                load5: 2.0,
                ncpu: 16,
                running: 1,
                waiting: 2,
                blocked: BTreeMap::from([("cpu".to_string(), 2)]),
                mem_avail: Some(12 << 30),
                pressure: Some("warn".into()),
            },
        ];
        for e in &events {
            append(t.path(), e).unwrap();
        }
        let text = fs::read_to_string(t.path().join("history-2026-11.jsonl")).unwrap();
        assert_eq!(text.lines().count(), 4);
        let first: serde_json::Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
        assert_eq!(first["event"], "queued");
        assert_eq!(first["repo"], "r");
        assert_eq!(first["command"], "cargo test");
        assert_eq!(read_since(t.path(), ts("2026-11-19T00:00:00Z")), events);
        assert_eq!(read_since(t.path(), ts("2026-11-20T00:00:00Z")).len(), 0);
    }

    #[test]
    fn a_run_is_counted_once_whatever_files_and_paths_it_is_read_through() {
        // #31: every run writes a learning entry to `history.jsonl` and an event to `history-YYYY-MM.jsonl`. Readers
        // of events never see the learning file, and a symlinked name or a copied line must not double the events.
        let t = tempfile::tempdir().unwrap();
        let when = ts("2026-11-19T10:00:00Z");
        let finished = |id: &str| Event::Finished {
            ts: when,
            job: info(id),
            exit: 0,
            wall_ms: 1000,
            cpu_ms: 2000,
            peak_rss: 1 << 20,
        };
        for id in ["a", "b"] {
            append(t.path(), &finished(id)).unwrap();
            // The learning store: same run, old schema, other file.
            let learn = serde_json::json!({"ts": "2026-11-19T10:00:00Z", "cmd": ["x"], "cwd": "/", "id": id});
            let mut f = OpenOptions::new()
                .create(true)
                .append(true)
                .open(t.path().join("history.jsonl"))
                .unwrap();
            writeln!(f, "{learn}").unwrap();
        }
        let count = |dir: &Path| {
            read_since(dir, ts("2026-11-19T00:00:00Z"))
                .iter()
                .filter(|e| matches!(e, Event::Finished { .. }))
                .count()
        };
        assert_eq!(count(t.path()), 2, "the learning file is not an event log");
        // A second name for the same monthly file (a link left by a renamed state dir) adds nothing.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(
                t.path().join("history-2026-11.jsonl"),
                t.path().join("history-2026-11b.jsonl"),
            )
            .unwrap();
            assert_eq!(count(t.path()), 2, "a symlinked file counts once");
        }
        // The same job event copied into another file (a migration) counts once.
        let copy = fs::read_to_string(t.path().join("history-2026-11.jsonl")).unwrap();
        fs::write(t.path().join("history-2026-10.jsonl"), copy).unwrap();
        assert_eq!(count(t.path()), 2, "a copied line counts once");
        assert_eq!(
            read_history_since(t.path(), ts("2026-10-01T00:00:00Z"))
                .iter()
                .filter(|e| matches!(e, Event::Finished { .. }))
                .count(),
            2
        );
    }

    #[test]
    fn command_and_cwd_are_cut_and_lines_stay_small() {
        let long = "x".repeat(500);
        let cmd = vec!["cargo".to_string(), long.clone(), "ignored".to_string()];
        let c = short_command(&cmd);
        assert_eq!(c.chars().count(), 80);
        assert!(c.starts_with("cargo xx"));
        let j = JobInfo::new("id", 1, &"/y".repeat(1000), &cmd, Weights::default());
        let line = serde_json::to_string(&Event::Queued {
            ts: Timestamp::UNIX_EPOCH,
            job: j,
        })
        .unwrap();
        assert!(line.len() < 1000, "{}", line.len());
    }

    #[test]
    fn months_split_by_utc_and_only_five_are_kept() {
        let t = tempfile::tempdir().unwrap();
        assert_eq!(
            file_name(ts("2026-11-30T23:59:59Z")),
            "history-2026-11.jsonl"
        );
        assert_eq!(
            file_name(ts("2026-12-01T00:00:00Z")),
            "history-2026-12.jsonl"
        );
        for m in 1..=7 {
            fs::write(t.path().join(format!("history-2026-{m:02}.jsonl")), "").unwrap();
        }
        fs::write(t.path().join("history.jsonl"), "").unwrap();
        prune(t.path());
        let mut names: Vec<String> = fs::read_dir(t.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(
            names,
            [
                "history-2026-03.jsonl",
                "history-2026-04.jsonl",
                "history-2026-05.jsonl",
                "history-2026-06.jsonl",
                "history-2026-07.jsonl",
                "history.jsonl",
                "history.jsonl.lock",
                "maintain.lock",
                "maintained"
            ]
        );
    }

    #[test]
    fn repo_is_the_git_toplevel_basename() {
        let t = tempfile::tempdir().unwrap();
        let repo = t.path().join("my-repo");
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::create_dir_all(repo.join("a/b")).unwrap();
        assert_eq!(repo_of(&repo.join("a/b")).as_deref(), Some("my-repo"));
    }

    #[test]
    fn wait_tally_attributes_time_to_the_blocking_check() {
        let mut w = WaitTally::default();
        w.note(1000, Some(Block::Queue));
        w.note(1400, Some(Block::Ramp));
        w.note(1500, Some(Block::Queue));
        w.note(2500, None);
        assert_eq!(
            w.reasons(),
            vec![
                ReasonTime {
                    reason: Block::Queue,
                    ms: 1400
                },
                ReasonTime {
                    reason: Block::Ramp,
                    ms: 100
                }
            ]
        );
    }

    #[test]
    fn the_pool_is_optional_in_an_event() {
        let mut job = info("a");
        let old = serde_json::to_string(&job).unwrap();
        assert!(!old.contains("pool"), "{old}");
        assert_eq!(serde_json::from_str::<JobInfo>(&old).unwrap().pool, None);
        job.pool = Some("shape".into());
        let new = serde_json::to_string(&job).unwrap();
        assert!(new.contains(r#""pool":"shape""#), "{new}");
    }
}
