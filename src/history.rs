//! `history.jsonl`: one line per finished job; the median of past peaks (whole process tree) is the default weight (the max for the pooled last tier).
//!
//! Lookup goes from the most to the least specific match: the same command in the same cwd; else the same command in
//! the same place of the same repository (any worktree or clone of it: `repo`); else the same program and first
//! argument there (`make ui-check`, `cargo test`). Agents run each task in a fresh worktree, so keyed on the cwd alone
//! 75% of the Mac's jobs on 2026-11-20 were cold and held the whole machine for 10 s each, though their median peak
//! was 2 cores.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::cli::Flags;
use crate::error::Error;
use crate::job::Weights;
use crate::stats::Stats;

const KEEP: usize = 20;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entry {
    pub ts: Timestamp,
    pub cmd: Vec<String>,
    pub cwd: String,
    pub requested: Weights,
    pub measured: Stats,
    pub exit_code: i32,
    /// History version: 0 (absent) before 0.3.2, 1 from 0.3.2 on. On Linux, v0 peaks counted threads as child
    /// processes (about 17x inflated), so learned defaults ignore them there.
    #[serde(default)]
    pub v: u32,
    /// Where in which repository the job ran (`repo_key`): shared by every worktree of a repository. Absent before
    /// 0.4.1 and outside git.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    /// The resources whose ask was forced (`--force-mem`, ...): `cpu`, `mem`, `vram`, `disk`. Absent when none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub forced: Vec<String>,
}

/// Identifies a place in a repository across its worktrees: the repository's common git dir, then the cwd relative
/// to the worktree root (`<common git dir>:<relative path>`). `None` outside git.
#[must_use]
pub fn repo_key(cwd: &Path) -> Option<String> {
    let root = cwd.ancestors().find(|d| d.join(".git").exists())?;
    let git = root.join(".git");
    let common = if git.is_dir() {
        git
    } else {
        // A worktree (or submodule): `.git` is a file naming its own git dir, whose `commondir` names the shared one.
        let text = fs::read_to_string(&git).ok()?;
        let own = root.join(text.trim().strip_prefix("gitdir:")?.trim());
        match fs::read_to_string(own.join("commondir")) {
            Ok(c) => own.join(c.trim()),
            Err(_) => own,
        }
    };
    let common = common.canonicalize().unwrap_or(common);
    let rel = cwd
        .strip_prefix(root)
        .map_or_else(|_| PathBuf::new(), Path::to_path_buf);
    Some(format!("{}:{}", common.display(), rel.display()))
}

/// The version written into new entries.
pub const VERSION: u32 = 1;

/// # Errors
/// Fails on I/O or serialization errors.
pub fn append(path: &Path, entry: &Entry) -> Result<(), Error> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut line = serde_json::to_vec(entry)?;
    line.push(b'\n');
    // One write call on an O_APPEND file: concurrent writers do not interleave.
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?
        .write_all(&line)?;
    Ok(())
}

/// Defaults measured from past runs (successes, and failures that ran `FAILED_RUN_COUNTS_MS`) of the same command in the same cwd.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Defaults {
    pub cpu: u32,
    pub mem: u64,
    pub vram: Option<u64>,
    /// Median time (ms after the start) of the memory peak; `None` when no run recorded it.
    pub mem_peak_at_ms: Option<u64>,
    /// Median time (ms after the start) at which the CPU neared its peak (`Stats::peak_cpu_at_ms`, 0 when a run did
    /// not record it): how long the job settles (`admit::settle_window_ms`).
    pub cpu_peak_at_ms: u64,
    /// Median of past runs' mean cores, rounded up (at least 1): what the job typically uses, for the size check.
    pub typical_cpu: u32,
    /// p90 (nearest rank) of the wall time of the last `MEM_RECENT` runs of the exact command (same cwd or repo place),
    /// in ms. `None` for a pooled fallback (other commands) and with fewer than `MEM_MIN_RUNS` runs.
    pub wall_p90_ms: Option<u64>,
}

/// A learned memory ask looks only at this many most recent runs: an old high peak (a one-off big build, a changed
/// test) leaves the window after 10 runs and the ask falls back to what the command uses now.
pub const MEM_RECENT: usize = 10;
/// The ask is the recent p90 peak times 5/4: room for variance, no more.
const MEM_HEADROOM: (u64, u64) = (5, 4);
/// No learned memory ask is smaller than this (128 MiB).
pub const MEM_FLOOR: u64 = 128 << 20;
/// An exact-command history teaches the recent p90 only from this many runs; fewer use the conservative pick.
const MEM_MIN_RUNS: usize = 3;

/// The memory ask learned from peaks, oldest first: p90 (nearest rank) of the last `MEM_RECENT` times 1.25, at least
/// `MEM_FLOOR`. Before 0.4.13 it was the median of the last 20 (the max across commands for the pooled tier), which kept
/// asking 6.0 GB of `make android_test` (peak 2.2 GB) and 8.0 GB of `make apple-ui-test` (peak 5.3 GB), 2026-11-28.
/// `None` without peaks.
#[must_use]
pub fn learned_mem(peaks: &[u64]) -> Option<u64> {
    let p90 = recent_p90(peaks)?;
    Some((p90.saturating_mul(MEM_HEADROOM.0) / MEM_HEADROOM.1).max(MEM_FLOOR))
}

fn median(mut v: Vec<u64>) -> Option<u64> {
    if v.is_empty() {
        return None;
    }
    v.sort_unstable();
    v.get(v.len() / 2).copied()
}

#[cfg(test)]
#[must_use]
pub fn defaults_from(
    entries: &[Entry],
    cmd: &[String],
    cwd: &str,
    repo: Option<&str>,
) -> Option<Defaults> {
    defaults_with(entries, cmd, cwd, repo, min_version())
}

/// macOS never counted threads as children (sysinfo reports no thread kind there), so old entries stay valid.
const fn min_version() -> u32 {
    if cfg!(target_os = "linux") {
        VERSION
    } else {
        0
    }
}

/// How many leading words of the command the last lookup tier compares (`make ui-check`, `cargo test`).
const PROGRAM_WORDS: usize = 2;

/// Like `defaults_from`, using only entries whose version is at least `min_v`. Tries the same command in the same
/// cwd, then the same command in the same repository place, then the same program and first argument there.
#[cfg(test)]
#[must_use]
pub fn defaults_with(
    entries: &[Entry],
    cmd: &[String],
    cwd: &str,
    repo: Option<&str>,
    min_v: u32,
) -> Option<Defaults> {
    decide_with(
        entries,
        cmd,
        cwd,
        repo,
        min_v,
        &Flags::default(),
        Weights::default(),
    )
    .timing
}

/// Which lookup tier the runs behind an ask came from, most to least specific.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pool {
    /// The same command in the same cwd.
    Cwd,
    /// The same command in the same place of the same repository (any worktree or clone).
    Repo,
    /// The same program and first argument in the repository (`make ui-check`, `cargo test`): other commands.
    Program,
}

impl Pool {
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Cwd => "same command, same cwd",
            Self::Repo => "same command, same repo",
            Self::Program => "same program and subcommand, same repo (other commands)",
        }
    }
}

/// Where an ask came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// `--force-*`: exactly that, whatever history says.
    Forced,
    /// Measured from the exact command's runs (a `--*` hint counts as one more run).
    Learned,
    /// Measured from other commands of the same program and subcommand (a hint counts as one more run).
    Pooled,
    /// No runs: the `--*` hint is the ask.
    Hint,
    /// No runs and no hint: the default.
    Cold,
}

impl Source {
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Forced => "forced",
            Self::Learned => "learned",
            Self::Pooled => "pooled fallback",
            Self::Hint => "hint",
            Self::Cold => "cold default",
        }
    }
}

/// One past run's value for a resource (`Ask::samples`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sample {
    pub ts: Timestamp,
    pub value: u64,
}

/// One resource's ask and how it came about. CPU samples are in hundredths of a core, the others in bytes; `value`,
/// `hint` and `forced` are in cores and bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ask {
    pub value: u64,
    pub source: Source,
    /// The tier the runs came from; `None` without runs.
    pub pool: Option<Pool>,
    /// The runs behind it, oldest first (the lookup window, `KEEP` at most; the ask looks at the last
    /// `MEM_RECENT` of them for memory).
    pub samples: Vec<Sample>,
    pub hint: Option<u64>,
    pub forced: Option<u64>,
    /// The hint as it entered the sample (in sample units): a hint outside the runs' range is clamped to it once
    /// there are `MIN_BOUND_RUNS` runs.
    pub hint_used: Option<u64>,
    /// p90 of the last `MEM_RECENT` runs (sample units): the recent measured peak, what a forced value is judged by.
    pub recent_peak: Option<u64>,
    /// How the learned value is taken from the runs (empty when nothing was learned).
    pub method: &'static str,
}

/// With this many runs, a hint is held inside their range: a wild one cannot move the ask past what the runs show.
const MIN_BOUND_RUNS: usize = 3;

/// The values the learned ask is computed from: the hint counts as one run, the oldest (so it fades out of the
/// window as real runs arrive), and with `MIN_BOUND_RUNS` or more real runs it is first held inside their range.
#[must_use]
pub fn blend(runs: &[u64], hint: Option<u64>) -> Vec<u64> {
    let mut v = Vec::with_capacity(runs.len() + 1);
    v.extend(hint.map(|h| bound_hint(runs, h)));
    v.extend_from_slice(runs);
    v.split_off(v.len().saturating_sub(KEEP))
}

/// The hint as it enters the sample: held inside the range of the runs once there are `MIN_BOUND_RUNS` of them.
fn bound_hint(runs: &[u64], hint: u64) -> u64 {
    match (runs.iter().min(), runs.iter().max()) {
        (Some(&lo), Some(&hi)) if runs.len() >= MIN_BOUND_RUNS => hint.clamp(lo, hi),
        _ => hint,
    }
}

/// p90 (nearest rank) of the last `MEM_RECENT` values.
fn recent_p90(values: &[u64]) -> Option<u64> {
    let mut recent = values[values.len().saturating_sub(MEM_RECENT)..].to_vec();
    if recent.is_empty() {
        return None;
    }
    recent.sort_unstable();
    let rank = (recent.len() * 9).div_ceil(10).max(1);
    Some(recent[rank - 1])
}

/// A warning when a forced value is more than 2x or less than 0.5x the recent measured peak (exactly 2x is fine).
#[must_use]
pub fn force_warning(
    name: &str,
    forced: u64,
    recent_peak: Option<u64>,
    show: fn(u64) -> String,
) -> Option<String> {
    let peak = recent_peak.filter(|p| *p > 0)?;
    let (f, p) = (u128::from(forced), u128::from(peak));
    (f > 2 * p || f * 2 < p).then(|| {
        format!(
            "--force-{name} {} is {} the recent measured peak {} (p90 of the last {MEM_RECENT} runs); history says otherwise",
            show(forced),
            if f > p { "more than 2x" } else { "under half of" },
            show(peak)
        )
    })
}

/// Everything admission decides about a command's size, from its history and the flags: the asks (value, source,
/// pool, runs) and the timing learned from the same runs. `run` admits with it and `why` prints it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    pub cpu: Ask,
    pub mem: Ask,
    pub vram: Ask,
    pub disk: Ask,
    /// The learned sizes and timing; `None` without runs.
    pub timing: Option<Defaults>,
}

/// The lookup tier's runs.
struct Selection<'a> {
    pool: Pool,
    runs: Vec<&'a Entry>,
}

fn select<'a>(
    entries: &'a [Entry],
    cmd: &[String],
    cwd: &str,
    repo: Option<&str>,
    min_v: u32,
) -> Option<Selection<'a>> {
    let ok: Vec<&Entry> = entries
        .iter()
        .filter(|e| e.v >= min_v && counts(e))
        .collect();
    let same_repo = |e: &Entry| repo.is_some() && e.repo.as_deref() == repo;
    let pick =
        |tier: &dyn Fn(&Entry) -> bool| ok.iter().copied().filter(|e| tier(e)).collect::<Vec<_>>();
    let tiers = [
        (Pool::Cwd, pick(&|e| e.cwd == cwd && e.cmd == cmd)),
        (Pool::Repo, pick(&|e| same_repo(e) && e.cmd == cmd)),
    ];
    for (pool, runs) in tiers {
        if !runs.is_empty() {
            return Some(Selection { pool, runs });
        }
    }
    // Third tier pools different commands, so it takes the largest peak, never the median, and only for a real
    // program with a subcommand: not wrappers, not a bare program, not a flag first argument.
    if !program_pools(cmd) {
        return None;
    }
    let program = &cmd[..PROGRAM_WORDS];
    let runs = pick(&|e| same_repo(e) && e.cmd.starts_with(program));
    (!runs.is_empty()).then_some(Selection {
        pool: Pool::Program,
        runs,
    })
}

/// The decision for `cmd`: `cold` is the ask of a resource with no runs and no hint. Hints (`flags.cpu`, ...) count as
/// one extra run of the sample the ask is learned from; with no runs the hint is the ask; `flags.force_*` is the ask.
#[must_use]
#[expect(
    clippy::too_many_lines,
    reason = "one resource after another, in one place"
)]
pub fn decide_with(
    entries: &[Entry],
    cmd: &[String],
    cwd: &str,
    repo: Option<&str>,
    min_v: u32,
    flags: &Flags,
    cold: Weights,
) -> Decision {
    let sel = select(entries, cmd, cwd, repo, min_v);
    let pool = sel.as_ref().map(|s| s.pool);
    let exact = pool.is_some_and(|p| p != Pool::Program);
    let mine: Vec<&Entry> = sel.as_ref().map_or_else(Vec::new, |s| {
        s.runs[s.runs.len().saturating_sub(KEEP)..].to_vec()
    });
    let series = |f: &dyn Fn(&Entry) -> Option<u64>| -> Vec<Sample> {
        mine.iter()
            .filter_map(|e| f(e).map(|value| Sample { ts: e.ts, value }))
            .collect()
    };
    // Peaks of the whole process tree; runs too short to sample (or old entries) fall back to the average
    // cores and the largest single process.
    let cpu_runs = series(&|e| {
        Some(if e.measured.peak_centi_cores > 0 {
            e.measured.peak_centi_cores
        } else {
            e.measured.centi_cores
        })
    });
    let mem_runs = series(&|e| Some(e.measured.peak_tree_rss.max(e.measured.peak_rss)));
    // Only the job's own VRAM (the rise over its start) teaches a size. Before 0.4.7 the machine-wide peak did, which
    // is mostly other programs' VRAM: on the rig every job learned the desktop's idle 1.8G, so a 1 s `make lint`
    // reserved 1.9G and waited 204 s for "vram" (2026-11-21). Entries without the rise teach no VRAM.
    let vram_runs = series(&|e| e.measured.vram_rise);
    // The conservative pick: the median for one command's own runs, the maximum for a pool of different commands.
    let pick = |v: &[u64]| {
        if exact {
            median(v.to_vec())
        } else {
            v.iter().copied().max()
        }
    };
    let pick_name = if exact {
        "median of the runs"
    } else {
        "largest of the runs"
    };
    let whole = |centi: u64| u32::try_from(centi.div_ceil(100).max(1)).unwrap_or(u32::MAX);
    let cpu = ask(
        &cpu_runs,
        flags.cpu.map(u64::from),
        flags.force_cpu.map(u64::from),
        (100, pool, u64::from(cold.cpu)),
        |v, _| pick(v).map(|c| (u64::from(whole(c)), pick_name)),
    );
    // The recent p90 is for one command's own history; a pooled or unknown command stays conservative (the max).
    let mem = ask(
        &mem_runs,
        flags.mem,
        flags.force_mem,
        (1, pool, cold.mem),
        |v, real| {
            if exact && real >= MEM_MIN_RUNS {
                learned_mem(v).map(|m| (m, "p90 of the last 10 runs x 1.25, at least 128 MiB"))
            } else {
                pick(v).map(|m| (m.max(MEM_FLOOR), pick_name))
            }
        },
    );
    let vram = ask(
        &vram_runs,
        flags.vram,
        flags.force_vram,
        (1, pool, cold.vram),
        |v, _| pick(v).map(|m| (m, pick_name)),
    );
    let disk = ask(
        &[],
        flags.disk,
        flags.force_disk,
        (1, None, cold.disk),
        |_, _| None,
    );

    let timing = sel.as_ref().map(|_| {
        let mem_peak_at_ms = pick(
            &mine
                .iter()
                .map(|e| e.measured.peak_mem_at_ms)
                .filter(|ms| *ms > 0)
                .collect::<Vec<_>>(),
        );
        let cpu_peak_at_ms = pick(
            &mine
                .iter()
                .map(|e| e.measured.peak_cpu_at_ms)
                .collect::<Vec<_>>(),
        )
        .unwrap_or(0);
        let typical = pick(
            &mine
                .iter()
                .map(|e| e.measured.centi_cores)
                .collect::<Vec<_>>(),
        );
        let peak_cores = pick(&cpu_runs.iter().map(|s| s.value).collect::<Vec<_>>()).unwrap_or(0);
        let walls: Vec<u64> = mine
            .iter()
            .map(|e| e.measured.run_ms)
            .filter(|ms| *ms > 0)
            .collect();
        let wall_p90_ms = if exact && walls.len() >= MEM_MIN_RUNS {
            recent_p90(&walls)
        } else {
            None
        };
        Defaults {
            cpu: u32::try_from(cpu.value).unwrap_or(u32::MAX),
            mem: mem.value,
            vram: (!vram.samples.is_empty() || vram.hint.is_some()).then_some(vram.value),
            mem_peak_at_ms,
            cpu_peak_at_ms,
            typical_cpu: whole(typical.unwrap_or(peak_cores)).min(whole(peak_cores)),
            wall_p90_ms,
        }
    });
    Decision {
        cpu,
        mem,
        vram,
        disk,
        timing,
    }
}

/// One resource's ask. `scale` is the sample units per unit of the value (cpu: 100 centi-cores per core).
fn ask(
    runs: &[Sample],
    hint: Option<u64>,
    forced: Option<u64>,
    (scale, pool, cold): (u64, Option<Pool>, u64),
    learn: impl Fn(&[u64], usize) -> Option<(u64, &'static str)>,
) -> Ask {
    let values: Vec<u64> = runs.iter().map(|s| s.value).collect();
    let blended = blend(&values, hint.map(|h| h.saturating_mul(scale)));
    let learned = (!runs.is_empty())
        .then(|| learn(&blended, runs.len()))
        .flatten();
    let method = learned.map_or("", |l| l.1);
    let (value, source) = if let Some(f) = forced {
        (f, Source::Forced)
    } else if let Some(l) = learned {
        (
            l.0,
            if pool == Some(Pool::Program) {
                Source::Pooled
            } else {
                Source::Learned
            },
        )
    } else if let Some(h) = hint {
        (h, Source::Hint)
    } else {
        (cold, Source::Cold)
    };
    Ask {
        value,
        source,
        pool: pool.filter(|_| !runs.is_empty()),
        samples: runs.to_vec(),
        hint,
        forced,
        hint_used: hint
            .filter(|_| !runs.is_empty())
            .map(|h| bound_hint(&values, h.saturating_mul(scale))),
        recent_peak: recent_p90(&values),
        method,
    }
}

/// A failed run counts once it ran this long: it did its real work before it failed.
pub const FAILED_RUN_COUNTS_MS: u64 = 30_000;

/// Whether a run teaches its command's size: every success, and a failure (or kill) that ran at least
/// `FAILED_RUN_COUNTS_MS`. Before 0.4.6 only successes counted, and a command that usually fails late learned nothing
/// of its own: `make lint test-changed` exits 2 after 5-25 minutes on 8-12 cores and 5-9 GB, so it fell through to the
/// pooled `make lint` tier, whose instant no-op runs taught it 1 core and 0.1 GB (2026-11-21). Those "tiny" jobs then
/// passed the queue several at once and took the Mac to 100% CPU with load1 over 100. A quick failure (a typo, a missing
/// file) still teaches nothing.
fn counts(e: &Entry) -> bool {
    e.exit_code == 0 || e.measured.run_ms >= FAILED_RUN_COUNTS_MS
}

/// Wrappers and shells: what they run says nothing about the first argument's weight.
const WRAPPERS: [&str; 11] = [
    "env",
    "bash",
    "sh",
    "zsh",
    "sudo",
    "nice",
    "time",
    "nohup",
    "xargs",
    "stokehold",
    "heavy",
];

/// Whether `cmd` may use the pooled program + first argument tier: more than two words, the program is no wrapper,
/// the first argument is no flag.
fn program_pools(cmd: &[String]) -> bool {
    if cmd.len() <= PROGRAM_WORDS {
        return false;
    }
    let base = Path::new(&cmd[0])
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(&cmd[0]);
    !WRAPPERS.contains(&base) && !cmd[1].starts_with('-')
}

/// Reads the history file (a missing or damaged one just means no runs) and decides the asks for `cmd`. This is the
/// one decision `run` admits with and `why` explains.
#[must_use]
pub fn decide(
    path: &Path,
    cmd: &[String],
    cwd: &str,
    repo: Option<&str>,
    flags: &Flags,
    cold: Weights,
) -> Decision {
    let text = fs::read_to_string(path).unwrap_or_default();
    let entries: Vec<Entry> = text
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    decide_with(&entries, cmd, cwd, repo, min_version(), flags, cold)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(cmd: &str, cwd: &str, centi: u64, rss: u64, code: i32) -> Entry {
        Entry {
            ts: Timestamp::UNIX_EPOCH,
            cmd: vec![cmd.into()],
            cwd: cwd.into(),
            requested: Weights::default(),
            measured: Stats {
                centi_cores: centi,
                peak_rss: rss,
                ..Stats::default()
            },
            exit_code: code,
            v: VERSION,
            repo: None,
            forced: Vec::new(),
        }
    }

    #[test]
    fn median_defaults_for_same_cmd_and_cwd() {
        let all = vec![
            entry("t", "/a", 150, 100, 0),
            entry("t", "/a", 350, 300, 0),
            entry("t", "/a", 250, 200, 0),
            entry("t", "/b", 900, 900, 0),
            entry("t", "/a", 900, 900, 1),
        ];
        let d = defaults_from(&all, &["t".to_string()], "/a", None).unwrap();
        assert_eq!(
            d,
            Defaults {
                cpu: 3,
                mem: learned_mem(&[200]).unwrap(),
                vram: None,
                mem_peak_at_ms: None,
                cpu_peak_at_ms: 0,
                typical_cpu: 3,
                wall_p90_ms: None,
            }
        );
        assert!(defaults_from(&all, &["other".to_string()], "/a", None).is_none());
    }

    #[test]
    fn wall_p90_needs_three_runs_of_the_exact_command_and_follows_the_recent_ones() {
        let run = |cmd: &str, ms: u64| {
            let mut e = entry(cmd, "/a", 100, 100, 0);
            e.measured.run_ms = ms;
            e
        };
        let t = ["t".to_string()];
        let two = vec![run("t", 1000), run("t", 2000)];
        assert_eq!(
            defaults_from(&two, &t, "/a", None).unwrap().wall_p90_ms,
            None
        );
        // 12 runs: the two oldest (huge) fall outside the last 10; p90 of the rest is its 9th smallest.
        let mut all = vec![run("t", 900_000), run("t", 900_000)];
        all.extend((1..=10).map(|i| run("t", i * 1000)));
        assert_eq!(
            defaults_from(&all, &t, "/a", None).unwrap().wall_p90_ms,
            Some(9000)
        );
        // Other commands of the same program teach no duration.
        let pooled = vec![run("t", 1000), run("t", 2000), run("t", 3000)];
        let other = ["t".to_string(), "x".to_string()];
        assert_eq!(
            defaults_from(&pooled, &other, "/a", None).and_then(|d| d.wall_p90_ms),
            None
        );
    }

    #[test]
    fn learned_mem_is_recent_p90_with_headroom_and_a_floor() {
        const M: u64 = 1 << 20;
        assert_eq!(learned_mem(&[]), None);
        assert_eq!(learned_mem(&[1]), Some(MEM_FLOOR), "floor");
        assert_eq!(learned_mem(&[800 * M]), Some(1_000 * M), "x1.25");
        // Nine runs at 2.2G and one 6G outlier: p90 is the 9th of 10, the outlier is ignored.
        let mut v = vec![2_200 * M; 9];
        v.push(6_000 * M);
        assert_eq!(learned_mem(&v), Some(2_750 * M));
    }

    #[test]
    fn an_old_high_ask_decays_as_newer_runs_come_in() {
        const M: u64 = 1 << 20;
        // android_test: old runs peaked at 6G, the recent ones at 2.2G (2026-11-28 asked 6.0G).
        let mut peaks = vec![6_000 * M; 10];
        assert_eq!(learned_mem(&peaks), Some(7_500 * M));
        for n in 1..=10 {
            peaks.push(2_200 * M);
            let ask = learned_mem(&peaks).unwrap();
            if n < 2 {
                assert!(ask > 6_000 * M, "n={n}: {ask}");
            }
        }
        assert_eq!(
            learned_mem(&peaks),
            Some(2_750 * M),
            "the old runs left the window"
        );
    }

    #[test]
    fn defaults_ask_follows_the_recent_peaks_not_the_old_median() {
        const M: u64 = 1 << 20;
        let mut all: Vec<Entry> = (0..12)
            .map(|_| entry("t", "/a", 100, 6_000 * M, 0))
            .collect();
        all.extend((0..10).map(|_| entry("t", "/a", 100, 2_200 * M, 0)));
        let d = defaults_from(&all, &["t".to_string()], "/a", None).unwrap();
        assert_eq!(d.mem, 2_750 * M);
    }

    #[test]
    fn defaults_use_tree_peaks_not_averages() {
        const M: u64 = 1 << 20;
        let mut e = entry("t", "/a", 100, 50 * M, 0);
        e.measured.peak_centi_cores = 650;
        e.measured.peak_tree_rss = 900 * M;
        let d = defaults_from(&[e], &["t".to_string()], "/a", None).unwrap();
        assert_eq!(
            d,
            Defaults {
                cpu: 7,
                mem: 900 * M,
                vram: None,
                mem_peak_at_ms: None,
                cpu_peak_at_ms: 0,
                typical_cpu: 1,
                wall_p90_ms: None,
            }
        );
    }

    #[test]
    fn v0_entries_are_ignored_when_min_version_is_one() {
        const M: u64 = 1 << 20;
        let mut old = entry("t", "/a", 100, 46_000 * M, 0);
        old.v = 0;
        let new = entry("t", "/a", 100, 2_600 * M, 0);
        let c = ["t".to_string()];
        assert_eq!(defaults_with(&[old.clone()], &c, "/a", None, 1), None);
        assert_eq!(
            defaults_with(&[old, new], &c, "/a", None, 1).unwrap().mem,
            2_600 * M
        );
    }

    #[test]
    fn v0_entries_are_used_when_min_version_is_zero() {
        const M: u64 = 1 << 20;
        let mut old = entry("t", "/a", 100, 700 * M, 0);
        old.v = 0;
        assert_eq!(
            defaults_with(&[old], &["t".to_string()], "/a", None, 0)
                .unwrap()
                .mem,
            700 * M
        );
    }

    #[test]
    fn entries_without_a_version_field_parse_as_v0_and_new_ones_write_v1() {
        let mut value = serde_json::to_value(entry("t", "/a", 1, 1, 0)).unwrap();
        value.as_object_mut().unwrap().remove("v");
        assert_eq!(serde_json::from_value::<Entry>(value).unwrap().v, 0);
        let json = serde_json::to_string(&entry("t", "/a", 1, 1, 0)).unwrap();
        assert!(json.contains("\"v\":1"), "{json}");
    }

    #[test]
    fn append_writes_one_json_line() {
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join("sub/history.jsonl");
        append(&p, &entry("t", "/a", 100, 1, 0)).unwrap();
        append(&p, &entry("t", "/a", 100, 1, 0)).unwrap();
        assert_eq!(fs::read_to_string(&p).unwrap().lines().count(), 2);
        assert_eq!(
            decide(
                &p,
                &["t".to_string()],
                "/a",
                None,
                &Flags::default(),
                Weights::default()
            )
            .cpu
            .value,
            1
        );
    }

    fn in_repo(cmd: &[&str], cwd: &str, repo: &str, peak: u64) -> Entry {
        let mut e = entry("x", cwd, peak, 1 << 30, 0);
        e.cmd = cmd.iter().map(|s| (*s).to_string()).collect();
        e.measured.peak_centi_cores = peak;
        e.repo = Some(repo.into());
        e
    }

    #[test]
    fn a_fresh_worktree_learns_from_the_other_worktrees_of_its_repo() {
        // 2026-11-20 on the Mac: every agent task runs in a new worktree (wt216, wt225, ...), so keyed on the cwd 75% of
        // jobs were cold and held all 16 cores for 10 s, though their median peak was 2 cores.
        let s = |v: &[&str]| v.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
        let bdg = "/code/bdg/.git:apple";
        let all = vec![
            in_repo(&["make", "ui-check"], "/s/wt216/apple", bdg, 200),
            in_repo(&["make", "ui-check"], "/s/wt218/apple", bdg, 300),
            in_repo(&["make", "ui-check"], "/s/wt219/apple", bdg, 250),
            in_repo(&["make", "lint"], "/s/wt216/apple", bdg, 900),
            in_repo(
                &["make", "ui-check"],
                "/s/wt9/web",
                "/code/other/.git:web",
                1600,
            ),
        ];
        // Same cwd first.
        assert_eq!(
            defaults_from(&all, &s(&["make", "ui-check"]), "/s/wt218/apple", Some(bdg))
                .unwrap()
                .cpu,
            3
        );
        // A new worktree of the same repo: the median of the same command there.
        assert_eq!(
            defaults_from(&all, &s(&["make", "ui-check"]), "/s/wt225/apple", Some(bdg))
                .unwrap()
                .cpu,
            3
        );
        // A command never run in this repo place, but the same program and first argument: `make ui-check SCREENS=a`.
        assert_eq!(
            defaults_from(
                &all,
                &s(&["make", "ui-check", "SCREENS=a"]),
                "/s/wt225/apple",
                Some(bdg)
            )
            .unwrap()
            .cpu,
            3
        );
        // Another repo, another directory or no repo at all stays cold.
        assert!(
            defaults_from(
                &all,
                &s(&["make", "ui-check"]),
                "/s/wt225/apple",
                Some("/code/bdg/.git:web")
            )
            .is_none()
        );
        assert!(defaults_from(&all, &s(&["make", "ui-check"]), "/s/wt225/apple", None).is_none());
        assert!(defaults_from(&all, &s(&["make", "test"]), "/s/wt225/apple", Some(bdg)).is_none());
    }

    #[test]
    fn pooled_tier_uses_the_max_not_the_median() {
        let s = |v: &[&str]| v.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
        let r = "/c/.git:a";
        let all = vec![
            in_repo(&["cargo", "test", "-p", "a"], "/w1", r, 200),
            in_repo(&["cargo", "test", "-p", "b"], "/w1", r, 300),
            in_repo(&["cargo", "test", "-p", "c"], "/w1", r, 1600),
        ];
        assert_eq!(
            defaults_from(&all, &s(&["cargo", "test", "-p", "d"]), "/w2", Some(r))
                .unwrap()
                .cpu,
            16
        );
    }

    #[test]
    fn pooled_tier_skips_bare_programs_wrappers_and_flags() {
        let s = |v: &[&str]| v.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
        let r = "/c/.git:a";
        let all = vec![
            in_repo(&["make", "lint"], "/w1", r, 100),
            in_repo(&["bash", "-c", "x"], "/w1", r, 100),
            in_repo(&["env", "A=1", "make"], "/w1", r, 100),
            in_repo(&["xcodebuild", "-scheme", "A"], "/w1", r, 100),
        ];
        let d = |c: &[&str]| defaults_from(&all, &s(c), "/w2", Some(r));
        assert!(d(&["make"]).is_none(), "a bare program is not pooled");
        assert!(d(&["make", "other"]).is_none(), "two words is not pooled");
        assert!(d(&["bash", "-c", "y"]).is_none());
        assert!(d(&["env", "A=1", "make", "lint"]).is_none());
        assert!(d(&["xcodebuild", "-scheme", "B"]).is_none());
        assert!(d(&["/usr/bin/sudo", "make", "lint"]).is_none());
        assert!(d(&["make", "lint", "X=1"]).is_some());
    }

    #[test]
    fn repo_key_is_shared_by_worktrees_and_absent_outside_git() {
        let t = tempfile::tempdir().unwrap();
        let main = t.path().join("repo");
        fs::create_dir_all(main.join(".git/worktrees/wt1")).unwrap();
        fs::create_dir_all(main.join("apple")).unwrap();
        fs::write(main.join(".git/worktrees/wt1/commondir"), "../..\n").unwrap();
        let wt = t.path().join("scratch/wt1");
        fs::create_dir_all(wt.join("apple")).unwrap();
        fs::write(
            wt.join(".git"),
            format!("gitdir: {}\n", main.join(".git/worktrees/wt1").display()),
        )
        .unwrap();
        let a = repo_key(&main.join("apple")).unwrap();
        assert_eq!(
            repo_key(&wt.join("apple")).unwrap(),
            a,
            "a worktree shares the main checkout's key"
        );
        assert!(a.ends_with(":apple"), "{a}");
        assert_ne!(
            repo_key(&wt).unwrap(),
            a,
            "the worktree root is another place in the repo"
        );
        assert_eq!(repo_key(t.path()), None);
        // Entries without the field (before 0.4.1) still parse.
        let mut value = serde_json::to_value(entry("t", "/a", 1, 1, 0)).unwrap();
        assert!(value.get("repo").is_none(), "absent repo is not written");
        value
            .as_object_mut()
            .unwrap()
            .insert("repo".into(), a.clone().into());
        assert_eq!(
            serde_json::from_value::<Entry>(value).unwrap().repo,
            Some(a)
        );
    }

    #[test]
    fn a_long_failed_run_teaches_its_size_but_a_quick_failure_does_not() {
        const M: u64 = 1 << 20;
        // 2026-11-21: `make lint test-changed` exits 2 after minutes on 10 cores and 6 GB; the only successes of
        // `make lint` in the repo are instant no-ops. 0.4.5 learned 1 core and 0.1 GB from those (the pooled tier).
        let run = |cmd: &str, cwd: &str, centi: u64, rss: u64, code: i32, run_ms: u64| Entry {
            cmd: cmd.split(' ').map(String::from).collect(),
            measured: Stats {
                peak_centi_cores: centi,
                peak_tree_rss: rss,
                run_ms,
                ..Stats::default()
            },
            repo: Some("r".into()),
            ..entry("x", cwd, 0, 0, code)
        };
        let cmd: Vec<String> = ["make", "lint", "test-changed"].map(String::from).to_vec();
        let mut all = vec![
            run("make lint", "/a", 100, 200 * M, 0, 400),
            run("make lint", "/b", 80, 190 * M, 0, 300),
            run("make lint test-changed", "/a", 1_000, 6_000 * M, 2, 600_000),
            run(
                "make lint test-changed",
                "/b",
                1_100,
                6_500 * M,
                143,
                900_000,
            ),
        ];
        let d = defaults_from(&all, &cmd, "/c", Some("r")).unwrap();
        assert_eq!((d.cpu, d.mem), (11, 6_500 * M));
        // A failure in its first seconds (a typo, a missing file) did no real work: it teaches nothing.
        all.truncate(2);
        all.push(run("make lint test-changed", "/a", 50, 50 * M, 2, 2_000));
        let d = defaults_from(&all, &cmd, "/c", Some("r")).unwrap();
        assert_eq!((d.cpu, d.mem), (1, 200 * M), "the pooled tier");
        // A pooled ask below the floor is raised to it.
        let tiny = [run("make lint", "/a", 100, 10 * M, 0, 400)];
        let d = defaults_from(&tiny, &cmd, "/c", Some("r")).unwrap();
        assert_eq!(d.mem, MEM_FLOOR, "the floor applies to the pooled tier too");
    }

    #[test]
    fn a_pooled_command_keeps_the_max_of_mixed_commands() {
        const G: u64 = 1 << 30;
        let run = |cmd: &str, rss: u64| Entry {
            cmd: cmd.split(' ').map(String::from).collect(),
            measured: Stats {
                peak_tree_rss: rss,
                ..Stats::default()
            },
            repo: Some("r".into()),
            ..entry("x", "/a", 0, 0, 0)
        };
        // Nine `make lint` runs and one 8 GB `make build`: a new `make X` asks 8 GB, not the p90 of the pool.
        let mut all: Vec<Entry> = (0..9).map(|_| run("make lint", G / 8)).collect();
        all.push(run("make lint all", 8 * G));
        let cmd: Vec<String> = ["make", "lint", "foo"].map(String::from).to_vec();
        let d = defaults_from(&all, &cmd, "/c", Some("r")).unwrap();
        assert_eq!(d.mem, 8 * G);
        // An exact history of 3+ runs uses the recent p90 x 1.25.
        let own: Vec<Entry> = (0..3).map(|_| run("make lint foo", G)).collect();
        let d = defaults_from(&own, &cmd, "/a", Some("r")).unwrap();
        assert_eq!(d.mem, G * 5 / 4);
    }

    #[test]
    fn machine_wide_vram_teaches_nothing_only_the_rise_does() {
        // 2026-11-21 on the rig: every entry recorded the desktop's 1.86G as `peak_vram`, and every job learned it.
        let run = |cwd: &str, peak: Option<u64>, rise: Option<u64>| {
            let mut e = entry("make", cwd, 100, 72 << 20, 0);
            e.cmd = vec!["make".into(), "lint".into()];
            e.measured.peak_vram = peak;
            e.measured.vram_rise = rise;
            e
        };
        let cmd: Vec<String> = vec!["make".into(), "lint".into()];
        let desktop = 1_862_270_976;
        let old = [
            run("/a", Some(desktop), None),
            run("/a", Some(desktop), None),
        ];
        assert_eq!(defaults_from(&old, &cmd, "/a", None).unwrap().vram, None);
        let new = [
            run("/a", Some(desktop), Some(0)),
            run("/a", Some(desktop), Some(0)),
        ];
        assert_eq!(defaults_from(&new, &cmd, "/a", None).unwrap().vram, Some(0));
        let gpu = [run("/a", Some(5 << 30), Some(3 << 30))];
        assert_eq!(
            defaults_from(&gpu, &cmd, "/a", None).unwrap().vram,
            Some(3 << 30)
        );
    }

    const GIB: u64 = 1 << 30;

    fn mem_run(cmd: &str, cwd: &str, rss: u64, centi: u64, secs: i64) -> Entry {
        let mut e = entry(cmd, cwd, centi, rss, 0);
        e.measured.peak_tree_rss = rss;
        e.measured.peak_centi_cores = centi;
        e.ts = Timestamp::from_second(1_700_000_000 + secs).unwrap();
        e.repo = Some("r".into());
        e
    }

    fn decide_for(all: &[Entry], cmd: &[&str], cwd: &str, flags: &Flags) -> Decision {
        let cmd: Vec<String> = cmd.iter().map(ToString::to_string).collect();
        let cold = Weights {
            cpu: 16,
            mem: 4 * GIB,
            vram: 0,
            disk: 0,
        };
        decide_with(all, &cmd, cwd, Some("r"), 0, flags, cold)
    }

    fn hint_mem(bytes: u64) -> Flags {
        Flags {
            mem: Some(bytes),
            ..Flags::default()
        }
    }

    #[test]
    fn a_mem_hint_blends_as_one_run_at_0_1_3_and_10_runs() {
        let runs = |n: usize| -> Vec<Entry> {
            (0..n)
                .map(|i| mem_run("t", "/a", GIB, 100, i64::try_from(i).unwrap()))
                .collect()
        };
        let ask = |n: usize, hint: Option<u64>| {
            let flags = Flags {
                mem: hint,
                ..Flags::default()
            };
            decide_for(&runs(n), &["t"], "/a", &flags).mem
        };
        // 0 runs: the hint is the ask, exactly (no headroom, no floor).
        let a = ask(0, Some(64 * GIB));
        assert_eq!(
            (a.value, a.source, a.samples.len()),
            (64 * GIB, Source::Hint, 0)
        );
        // No runs and no hint: the default.
        assert_eq!(
            (ask(0, None).value, ask(0, None).source),
            (4 * GIB, Source::Cold)
        );
        // 1 run: the hint is one of two values and the pick (median, the upper of two) takes the larger.
        assert_eq!(ask(1, Some(8 * GIB)).value, 8 * GIB);
        assert_eq!(ask(1, Some(GIB / 2)).value, GIB);
        // 3 runs: the learned p90 x 1.25. A wild hint is held inside the runs' range and changes nothing.
        let base = ask(3, None).value;
        assert_eq!(base, GIB * 5 / 4);
        assert_eq!(ask(3, Some(64 * GIB)).value, base);
        assert_eq!(ask(3, Some(1)).value, base);
        assert_eq!(ask(3, Some(64 * GIB)).hint_used, Some(GIB));
        // 10 runs: the hint has left the window.
        assert_eq!(ask(10, Some(64 * GIB)).value, base);
        assert_eq!(ask(10, Some(1)).value, base);
    }

    #[test]
    fn a_hint_inside_the_runs_moves_the_ask_by_one_run() {
        // Peaks 1, 1, 1, 2 GiB and a hint of 2 GiB: p90 of five values is the largest, 2 GiB.
        let mut all: Vec<Entry> = (0..3).map(|i| mem_run("t", "/a", GIB, 100, i)).collect();
        all.push(mem_run("t", "/a", 2 * GIB, 100, 3));
        let plain = decide_for(&all, &["t"], "/a", &Flags::default()).mem.value;
        assert_eq!(plain, 2 * GIB * 5 / 4);
        assert_eq!(
            decide_for(&all, &["t"], "/a", &hint_mem(GIB)).mem.value,
            plain
        );
    }

    #[test]
    fn cpu_and_vram_hints_blend_the_same_way() {
        let mut all: Vec<Entry> = (0..3).map(|i| mem_run("t", "/a", GIB, 200, i)).collect();
        for e in &mut all {
            e.measured.vram_rise = Some(GIB);
        }
        let flags = |cpu, vram| Flags {
            cpu: Some(cpu),
            vram: Some(vram),
            ..Flags::default()
        };
        // Three runs: a wild hint is held to their range.
        let d = decide_for(&all, &["t"], "/a", &flags(64, 64 * GIB));
        assert_eq!((d.cpu.value, d.vram.value), (2, GIB));
        let d = decide_for(&all, &["t"], "/a", &flags(1, 1));
        assert_eq!((d.cpu.value, d.vram.value), (2, GIB));
        // One run: the hint is one of two values (the median of two takes the upper).
        let d = decide_for(&all[..1], &["t"], "/a", &flags(8, 4 * GIB));
        assert_eq!((d.cpu.value, d.vram.value), (8, 4 * GIB));
        // No runs: the hint is the ask. No hint: cold cores, no VRAM.
        let d = decide_for(&[], &["t"], "/a", &flags(8, 4 * GIB));
        assert_eq!(
            (d.cpu.value, d.vram.value, d.cpu.source),
            (8, 4 * GIB, Source::Hint)
        );
        let d = decide_for(&[], &["t"], "/a", &Flags::default());
        assert_eq!(
            (d.cpu.value, d.vram.value, d.cpu.source),
            (16, 0, Source::Cold)
        );
        // Runs without a VRAM rise teach none: the hint stays the ask.
        let mut plain = all.clone();
        for e in &mut plain {
            e.measured.vram_rise = None;
        }
        let d = decide_for(&plain, &["t"], "/a", &flags(2, 3 * GIB));
        assert_eq!((d.vram.value, d.vram.source), (3 * GIB, Source::Hint));
    }

    #[test]
    fn disk_is_never_learned_so_its_hint_is_the_ask() {
        let all = [mem_run("t", "/a", GIB, 100, 0)];
        let flags = Flags {
            disk: Some(7 * GIB),
            ..Flags::default()
        };
        let d = decide_for(&all, &["t"], "/a", &flags);
        assert_eq!((d.disk.value, d.disk.source), (7 * GIB, Source::Hint));
        let d = decide_for(&all, &["t"], "/a", &Flags::default());
        assert_eq!((d.disk.value, d.disk.source), (0, Source::Cold));
    }

    #[test]
    fn a_force_ignores_history_and_hints() {
        let all: Vec<Entry> = (0..5)
            .map(|i| mem_run("t", "/a", 4 * GIB, 400, i))
            .collect();
        let flags = Flags {
            mem: Some(64 * GIB),
            force_mem: Some(GIB),
            force_cpu: Some(1),
            force_vram: Some(2 * GIB),
            force_disk: Some(3 * GIB),
            ..Flags::default()
        };
        let d = decide_for(&all, &["t"], "/a", &flags);
        assert_eq!((d.mem.value, d.mem.source), (GIB, Source::Forced));
        assert_eq!((d.cpu.value, d.cpu.source), (1, Source::Forced));
        assert_eq!((d.vram.value, d.disk.value), (2 * GIB, 3 * GIB));
        assert_eq!(d.disk.source, Source::Forced);
        // Same with no history at all.
        let d = decide_for(&[], &["t"], "/a", &flags);
        assert_eq!((d.mem.value, d.mem.source), (GIB, Source::Forced));
    }

    #[test]
    fn the_force_warning_fires_only_beyond_2x_or_under_half() {
        let show = |v: u64| v.to_string();
        let peak = Some(1000);
        assert!(
            force_warning("mem", 2000, peak, show).is_none(),
            "exactly 2x"
        );
        let w = force_warning("mem", 2001, peak, show).unwrap();
        assert!(w.contains("--force-mem 2001") && w.contains("1000"), "{w}");
        assert!(
            force_warning("mem", 500, peak, show).is_none(),
            "exactly 0.5x"
        );
        assert!(force_warning("mem", 499, peak, show).is_some());
        assert!(force_warning("mem", 1000, peak, show).is_none());
        assert!(
            force_warning("mem", 5000, None, show).is_none(),
            "no runs, no warning"
        );
        // The recent peak is the p90 of the last 10 runs: an old spike is outside it.
        let mut all: Vec<Entry> = vec![mem_run("t", "/a", 90 * GIB, 100, 0)];
        all.extend((1..=10).map(|i| mem_run("t", "/a", GIB, 100, i)));
        let d = decide_for(&all, &["t"], "/a", &Flags::default());
        assert_eq!(d.mem.recent_peak, Some(GIB));
    }

    #[test]
    fn the_decision_records_source_pool_and_runs() {
        let own = mem_run("t", "/a", GIB, 100, 0);
        let mut elsewhere = mem_run("t", "/b", GIB, 100, 1);
        elsewhere.cwd = "/b".into();
        let all = [own, elsewhere];
        let d = decide_for(&all, &["t"], "/a", &Flags::default());
        assert_eq!(
            (d.mem.source, d.mem.pool, d.mem.samples.len()),
            (Source::Learned, Some(Pool::Cwd), 1)
        );
        let d = decide_for(&all, &["t"], "/c", &Flags::default());
        assert_eq!(
            (d.mem.source, d.mem.pool, d.mem.samples.len()),
            (Source::Learned, Some(Pool::Repo), 2)
        );
        // Another command of the same program and subcommand: the pooled fallback.
        let all = [mem_run("make lint", "/a", GIB, 100, 0)];
        let mut all = all.to_vec();
        all[0].cmd = vec!["make".into(), "lint".into()];
        let d = decide_for(&all, &["make", "lint", "x"], "/c", &Flags::default());
        assert_eq!(
            (d.mem.source, d.mem.pool),
            (Source::Pooled, Some(Pool::Program))
        );
        assert_eq!(d.mem.method, "largest of the runs");
        // No match at all: cold.
        let d = decide_for(&all, &["other"], "/c", &Flags::default());
        assert_eq!((d.mem.source, d.mem.pool), (Source::Cold, None));
    }
}
