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
    #[serde(default)]
    pub v: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub forced: Vec<String>,
}

#[must_use]
pub fn repo_key(cwd: &Path) -> Option<String> {
    let root = cwd.ancestors().find(|d| d.join(".git").exists())?;
    let git = root.join(".git");
    let common = if git.is_dir() {
        git
    } else {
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

pub const VERSION: u32 = 1;

pub fn append(path: &Path, entry: &Entry) -> Result<(), Error> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut line = serde_json::to_vec(entry)?;
    line.push(b'\n');
    let _lock = crate::store::lock_history(path)?;
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?
        .write_all(&line)?;
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Defaults {
    pub cpu: u32,
    pub mem: u64,
    pub vram: Option<u64>,
    pub mem_peak_at_ms: Option<u64>,
    pub mem_peak: Option<u64>,
    pub cpu_peak_at_ms: u64,
    pub typical_cpu: u32,
    pub wall_p90_ms: Option<u64>,
    /// The p90 of the recent runs' peak cpu (hundredths of a core); only for runs of the exact command.
    pub cpu_peak_centi: Option<u64>,
    /// Short runs with small peaks and enough of them (`is_tiny`).
    pub tiny: bool,
    /// The ask comes from other arguments' runs whose process trees stayed small, so their memory may have been in
    /// processes outside the tree. The job starts with the cold reserve (`admit::job_mem_hold`).
    pub mem_unseen: bool,
}

/// A tiny command: from at least this many runs, the p95 of the recent runs' wall time is at most `TINY_WALL_MS`, of
/// their peak cpu at most `TINY_CPU_CENTI` (1.5 cores) and of their peak memory at most `TINY_MEM`. It then starts at
/// once, sized by its measured peaks (`admit::tiny_blocker`). The safety guards still apply to it.
pub const TINY_MIN_RUNS: usize = 3;
pub const TINY_WALL_MS: u64 = 15_000;
pub const TINY_CPU_CENTI: u64 = 150;
pub const TINY_MEM: u64 = 512 << 20;

/// Nearest-rank percentile of the last `MEM_RECENT` values.
fn recent_rank(values: &[u64], pct: usize) -> Option<u64> {
    let mut recent = values[values.len().saturating_sub(MEM_RECENT)..].to_vec();
    if recent.is_empty() {
        return None;
    }
    recent.sort_unstable();
    let rank = (recent.len() * pct).div_ceil(100).max(1);
    Some(recent[rank - 1])
}

/// Whether the recent runs (wall ms, peak centi-cores, peak memory) of one command make it tiny.
#[must_use]
pub fn is_tiny(walls: &[u64], cpu_peaks: &[u64], mem_peaks: &[u64]) -> bool {
    let within = |v: &[u64], max: u64| {
        v.len() >= TINY_MIN_RUNS && recent_rank(v, 95).is_some_and(|p| p <= max)
    };
    within(walls, TINY_WALL_MS) && within(cpu_peaks, TINY_CPU_CENTI) && within(mem_peaks, TINY_MEM)
}

pub const MEM_RECENT: usize = 10;
const MEM_HEADROOM: (u64, u64) = (5, 4);
pub const MEM_FLOOR: u64 = 128 << 20;
const MEM_MIN_RUNS: usize = 3;
/// From this many runs the p90 is the ask as it stands; fewer runs keep the x1.25 headroom.
const MEM_UNPADDED_RUNS: usize = 5;

#[cfg(test)]
#[must_use]
pub fn learned_mem(peaks: &[u64]) -> Option<u64> {
    learned_mem_from(peaks, peaks.len())
}

/// `real` counts the measured runs; a hint blended in is not evidence enough to drop the headroom.
fn learned_mem_from(peaks: &[u64], real: usize) -> Option<u64> {
    let p90 = recent_p90(peaks)?;
    let padded = if real >= MEM_UNPADDED_RUNS {
        p90
    } else {
        p90.saturating_mul(MEM_HEADROOM.0) / MEM_HEADROOM.1
    };
    Some(padded.max(MEM_FLOOR))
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

pub(crate) const fn min_version() -> u32 {
    if cfg!(target_os = "linux") {
        VERSION
    } else {
        0
    }
}

const PROGRAM_WORDS: usize = 2;
/// A learned memory ask never exceeds this multiple (13/10) of the largest recent measured peak of its runs: a caller's
/// `--mem` hint (once there are enough runs) or an outlier older than the last 10 runs cannot lift it further.
const MEM_CAP: (u64, u64) = (13, 10);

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pool {
    Cwd,
    Repo,
    Program,
    /// Same program, flags and action with other flag values (`shape_key`).
    Shape,
}

impl Pool {
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Cwd => "same command, same cwd",
            Self::Repo => "same command, same repo",
            Self::Program => "same program and subcommand, same repo (other commands)",
            Self::Shape => "same program and flags, same repo (other arguments)",
        }
    }

    /// The short name the event log records.
    #[must_use]
    pub const fn key(self) -> &'static str {
        match self {
            Self::Cwd => "cwd",
            Self::Repo => "repo",
            Self::Program => "program",
            Self::Shape => "shape",
        }
    }

    /// Runs of the very same command, not of its relatives.
    const fn exact(self) -> bool {
        matches!(self, Self::Cwd | Self::Repo)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Forced,
    Learned,
    Pooled,
    Hint,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sample {
    pub ts: Timestamp,
    pub value: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ask {
    pub value: u64,
    pub source: Source,
    pub pool: Option<Pool>,
    pub samples: Vec<Sample>,
    pub hint: Option<u64>,
    pub forced: Option<u64>,
    pub hint_used: Option<u64>,
    pub recent_peak: Option<u64>,
    pub method: &'static str,
}

impl Ask {
    /// Where the ask came from, for the event log: the pool of a learned ask, else its source.
    #[must_use]
    pub const fn origin(&self) -> &'static str {
        match (self.source, self.pool) {
            (Source::Learned | Source::Pooled, Some(p)) => p.key(),
            (Source::Forced, _) => "forced",
            (Source::Hint, _) => "hint",
            _ => "cold",
        }
    }
}

const MIN_BOUND_RUNS: usize = 3;

#[must_use]
pub fn blend(runs: &[u64], hint: Option<u64>) -> Vec<u64> {
    let mut v = Vec::with_capacity(runs.len() + 1);
    v.extend(hint.map(|h| bound_hint(runs, h)));
    v.extend_from_slice(runs);
    v.split_off(v.len().saturating_sub(KEEP))
}

fn bound_hint(runs: &[u64], hint: u64) -> u64 {
    match (runs.iter().min(), runs.iter().max()) {
        (Some(&lo), Some(&hi)) if runs.len() >= MIN_BOUND_RUNS => hint.clamp(lo, hi),
        _ => hint,
    }
}

fn recent_p90(values: &[u64]) -> Option<u64> {
    recent_rank(values, 90)
}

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    pub cpu: Ask,
    pub mem: Ask,
    pub vram: Ask,
    pub disk: Ask,
    pub timing: Option<Defaults>,
    /// The runs used a daemon that outlives them, measured apart from their process trees.
    pub daemon: Option<DaemonAsk>,
}

/// The memory of a daemon the command starts or reuses (Gradle). The first run after it stopped pays for it; a run that
/// finds it alive does not, because its memory is already in use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonAsk {
    /// The p90 of its size in the recent runs that had one.
    pub size: u64,
    /// How many runs measured it.
    pub runs: usize,
    /// Whose daemon to look for (`family`). `None` when the command's program cannot be told.
    pub family: Option<String>,
    /// What a look at the machine found (`Decision::settle_daemon`).
    pub seen: DaemonSeen,
    /// How much of `size` is in the ask now.
    pub asked: u64,
    /// Whether the command is tiny when a daemon is alive.
    warm_tiny: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DaemonSeen {
    /// Not looked for, or the processes could not be listed.
    Unknown,
    /// Another job of the family comes first (it runs, or it has waited longer), so a daemon that is there is its.
    Taken,
    /// What such daemons hold now, with no other job of the family to use them. 0: none is running.
    Free(u64),
}

impl Decision {
    /// Settle a daemon's part of the ask with what was seen: memory that a free daemon holds is in use already, so only
    /// the rest of the learned size stays in. In any doubt the whole stays in. May be called again as things change.
    pub fn settle_daemon(&mut self, seen: DaemonSeen) {
        let Some(d) = &mut self.daemon else { return };
        let asked = match seen {
            DaemonSeen::Unknown | DaemonSeen::Taken => d.size,
            DaemonSeen::Free(held) => d.size.saturating_sub(held),
        };
        let before = std::mem::replace(&mut d.asked, asked);
        d.seen = seen;
        let moved = |v: &mut u64| *v = v.saturating_sub(before).saturating_add(asked);
        moved(&mut self.mem.value);
        self.mem.recent_peak.iter_mut().for_each(moved);
        if let Some(t) = &mut self.timing {
            t.mem = self.mem.value;
            t.mem_peak.iter_mut().for_each(moved);
            t.tiny = d.tiny(t.mem_peak);
        }
    }
}

impl DaemonAsk {
    /// Tiny, unless what is left to ask for the daemon makes it big.
    fn tiny(&self, mem_peak: Option<u64>) -> bool {
        self.warm_tiny && (self.asked == 0 || mem_peak.is_some_and(|p| p <= TINY_MEM))
    }
}

/// The daemon's size as the last `KEEP` runs that had one measured it, whether they started it or found it alive, and
/// their number. `None` under `MEM_MIN_RUNS` such runs, or when no run at all is known to have left one behind: a daemon
/// that was only ever there at the same time may belong to another command of the program (`make dev` beside `make test`).
/// That proof may be older than the `KEEP` runs, because a daemon can live through many.
fn daemon_size(runs: &[&Entry]) -> Option<(u64, usize)> {
    if runs.iter().all(|e| e.measured.left_mem == 0) {
        return None;
    }
    let sizes: Vec<u64> = runs[runs.len().saturating_sub(KEEP)..]
        .iter()
        .map(|e| e.measured.left_mem.max(e.measured.peak_daemon_mem))
        .filter(|v| *v > 0)
        .collect();
    (sizes.len() >= MEM_MIN_RUNS)
        .then(|| recent_p90(&sizes))
        .flatten()
        .map(|size| (size, sizes.len()))
}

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
    if cmd.len() > PROGRAM_WORDS
        && let Some(program) = program_key(cmd)
    {
        let runs = pick(&|e| same_repo(e) && program_key(&e.cmd) == Some(program));
        if !runs.is_empty() {
            return Some(Selection {
                pool: Pool::Program,
                runs,
            });
        }
    }
    let shape = shape_key(cmd)?;
    let runs = pick(&|e| same_repo(e) && shape_key(&e.cmd).as_ref() == Some(&shape));
    (runs.len() >= SHAPE_MIN_RUNS).then_some(Selection {
        pool: Pool::Shape,
        runs,
    })
}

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
    let exact = pool.is_some_and(Pool::exact);
    let mine: Vec<&Entry> = sel.as_ref().map_or_else(Vec::new, |s| {
        s.runs[s.runs.len().saturating_sub(KEEP)..].to_vec()
    });
    let series = |f: &dyn Fn(&Entry) -> Option<u64>| -> Vec<Sample> {
        mine.iter()
            .filter_map(|e| f(e).map(|value| Sample { ts: e.ts, value }))
            .collect()
    };
    let cpu_runs = series(&|e| {
        Some(if e.measured.peak_centi_cores > 0 {
            e.measured.peak_centi_cores
        } else {
            e.measured.centi_cores
        })
    });
    // A daemon measured often enough is asked for apart from the job's own processes. A forced ask reads the whole.
    let daemon = daemon_size(sel.as_ref().map_or(&[], |s| &s.runs))
        .filter(|_| (exact || pool == Some(Pool::Shape)) && flags.force_mem.is_none());
    let mem_runs = series(&|e| {
        let left = daemon.map_or(0, |_| e.measured.left_at_peak_mem);
        let tree = e.measured.peak_tree_rss.saturating_sub(left);
        // The largest process admit waited for is never one that was left behind.
        Some(tree.max(e.measured.peak_rss))
    });
    let vram_runs = series(&|e| e.measured.vram_rise);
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
    // Trees say little about the memory of other arguments: a build daemon or a simulator holds it outside the tree,
    // however big the tree is. A caller who gives a figure answers for that memory too.
    let mem_unseen = pool == Some(Pool::Shape) && flags.mem.is_none() && flags.force_mem.is_none();
    // Small trees say nothing at all: the caller's own figure is then the ask, as it is without history, and with no
    // figure the job has no learned peak and is a cold one.
    let small_trees = pool == Some(Pool::Shape)
        && recent_p90(&mem_runs.iter().map(|s| s.value).collect::<Vec<_>>())
            .is_some_and(|p| p < cold.mem);
    let hint_only = small_trees && flags.mem.is_some();
    let mut mem = ask(
        if hint_only { &[] } else { &mem_runs },
        flags.mem,
        flags.force_mem,
        (1, pool, cold.mem),
        |v, real| {
            if exact && real >= MEM_MIN_RUNS {
                let method = if real >= MEM_UNPADDED_RUNS {
                    "p90 of the last 10 runs, at least 128 MiB"
                } else {
                    "p90 of the last 10 runs x 1.25 (under 5 runs), at least 128 MiB"
                };
                learned_mem_from(v, real).map(|m| (m, method))
            } else if exact {
                pick(v).map(|m| (m.max(MEM_FLOOR), pick_name))
            } else if pool == Some(Pool::Shape) {
                // Other arguments of the same command: the recent p90, always with the headroom.
                learned_mem_from(v, 0)
                    .map(|m| (m, "p90 of the last 10 pooled runs x 1.25, at least 128 MiB"))
            } else {
                // Other commands' runs: a guess, so the typical one, not the largest (one big run of another command
                // must not become every sibling's ask). But never below the cold default unless the whole pool is
                // smaller than it: a heavy run pooled with light ones must not shrink the ask to the light ones.
                let pool_max = mem_runs.iter().map(|s| s.value).max().unwrap_or(0);
                median(v.to_vec()).map(|m| {
                    (
                        m.max(pool_max.min(cold.mem)).max(MEM_FLOOR),
                        "median of the pooled runs",
                    )
                })
            }
        },
    );
    if matches!(mem.source, Source::Learned | Source::Pooled) {
        let recent = &mem_runs[mem_runs.len().saturating_sub(MEM_RECENT)..];
        if let Some(top) = recent.iter().map(|s| s.value).max() {
            let mut cap = (top.saturating_mul(MEM_CAP.0) / MEM_CAP.1).max(MEM_FLOOR);
            if let Some(h) = flags.mem.filter(|_| mem_runs.len() < MEM_MIN_RUNS) {
                // Thin evidence: the caller's hint counts, though never above the cold default.
                cap = cap.max(h.min(cold.mem));
            }
            mem.value = mem.value.min(cap);
        }
    }
    // All of it, until `settle_daemon` finds one free. A hint that is the whole ask answers for the daemon too.
    let mut daemon = daemon
        .filter(|_| matches!(mem.source, Source::Learned | Source::Pooled))
        .map(|(size, runs)| DaemonAsk {
            size,
            runs,
            family: family(cmd),
            seen: DaemonSeen::Unknown,
            asked: size,
            warm_tiny: false,
        });
    let daemon_mem = daemon.as_ref().map_or(0, |d| d.size);
    mem.value = mem.value.saturating_add(daemon_mem);
    mem.recent_peak = mem.recent_peak.map(|p| p.saturating_add(daemon_mem));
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
        // The learned peak: what the runs really reached (no headroom), the p90 of the recent ones, or the median when
        // the runs are pooled across commands. Floored like the ask.
        let peaks: Vec<u64> = mem_runs.iter().map(|s| s.value).collect();
        let mem_peak = if exact || pool == Some(Pool::Shape) {
            recent_p90(&peaks)
        } else {
            median(peaks.clone())
        }
        .map(|m| m.max(MEM_FLOOR).saturating_add(daemon_mem));
        let cpu_peak_at_ms = pick(
            &mine
                .iter()
                .map(|e| e.measured.peak_cpu_at_ms)
                .collect::<Vec<_>>(),
        )
        .unwrap_or(0);
        // The typical is the median use, also across other commands of the program: a guess for the size gate, where the
        // largest run of the pool would be the worst case, not the typical one.
        let typical = median(
            mine.iter()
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
        let cpu_values: Vec<u64> = cpu_runs.iter().map(|s| s.value).collect();
        let warm_tiny = exact && is_tiny(&walls, &cpu_values, &peaks);
        let tiny = daemon.as_mut().map_or(warm_tiny, |d| {
            d.warm_tiny = warm_tiny;
            d.tiny(mem_peak)
        });
        Defaults {
            // One run is no peak: below the tiny minimum the ask stands.
            cpu_peak_centi: if exact && cpu_values.len() >= TINY_MIN_RUNS {
                recent_p90(&cpu_values)
            } else {
                None
            },
            tiny,
            cpu: u32::try_from(cpu.value).unwrap_or(u32::MAX),
            mem: mem.value,
            vram: (!vram.samples.is_empty() || vram.hint.is_some()).then_some(vram.value),
            mem_peak_at_ms: mem_peak_at_ms.filter(|_| !small_trees),
            mem_peak: mem_peak.filter(|_| !small_trees),
            mem_unseen,
            cpu_peak_at_ms,
            typical_cpu: typical_whole(typical, exact && cpu_values.len() >= TINY_MIN_RUNS)
                .unwrap_or_else(|| whole(peak_cores))
                .min(whole(peak_cores)),
            wall_p90_ms,
        }
    });
    Decision {
        cpu,
        mem,
        vram,
        disk,
        timing,
        daemon,
    }
}

/// The typical use in whole cores. Measured from `TINY_MIN_RUNS` runs of the exact command it is rounded to the nearest
/// core (it is a measurement; live use is never capped by it); on thinner evidence it rounds up, as a guess should.
fn typical_whole(centi: Option<u64>, measured: bool) -> Option<u32> {
    let c = centi?;
    let cores = if measured {
        (c + 50) / 100
    } else {
        c.div_ceil(100)
    };
    Some(u32::try_from(cores.max(1)).unwrap_or(u32::MAX))
}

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
            if pool.is_some_and(Pool::exact) {
                Source::Learned
            } else {
                Source::Pooled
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

pub const FAILED_RUN_COUNTS_MS: u64 = 30_000;

/// Whether learning reads this entry: current enough and not a quick failure.
#[must_use]
pub fn learns(e: &Entry) -> bool {
    e.v >= min_version() && counts(e)
}

fn counts(e: &Entry) -> bool {
    e.exit_code == 0 || e.measured.run_ms >= FAILED_RUN_COUNTS_MS
}

const WRAPPERS: [&str; 10] = [
    "env", "bash", "sh", "zsh", "sudo", "nice", "time", "nohup", "xargs", "admit",
];

/// Longest family name.
const FAMILY_LEN: usize = 64;

/// The program a command runs, as its processes carry it in `ADMIT_FAMILY`: the first word behind any wrappers and
/// `NAME=value` settings, without its path. `None` when it cannot be told: the word after a wrapper's bare flag may be
/// the flag's value (`bash -c "..."`, `sudo -u user`), and script text or a user name must not reach an environment.
#[must_use]
pub fn family(cmd: &[String]) -> Option<String> {
    let mut after_bare_flag = false;
    for w in cmd {
        if w == "--" {
            after_bare_flag = false;
            continue;
        }
        if w.starts_with('-') {
            after_bare_flag = !w.contains('=');
            continue;
        }
        if after_bare_flag {
            return None;
        }
        let base = w.rsplit('/').next().unwrap_or(w);
        if w.contains('=') || WRAPPERS.contains(&base) {
            continue;
        }
        let plain = !base.is_empty()
            && base.len() <= FAMILY_LEN
            && base
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "._+-".contains(c));
        return plain.then(|| base.to_owned());
    }
    None
}

/// Programs whose first word is a script or another program. With a flag before it, that word cannot be told from the
/// flag's value, and two scripts are two commands. Version suffixes are ignored (`python3.12`).
const INTERPRETERS: [&str; 13] = [
    "node",
    "python",
    "ruby",
    "perl",
    "php",
    "bun",
    "deno",
    "java",
    "npx",
    "xcrun",
    "caffeinate",
    "timeout",
    "arch",
];

/// Actions recognised after a bare flag (`-quiet test`, `--offline assembleDebug`), where any other word is dropped as
/// the flag's possible value. The key holds the entry of this list, never the word.
const ACTIONS: [&str; 17] = [
    "analyze",
    "archive",
    "assemble",
    "bench",
    "build",
    "bundle",
    "check",
    "clean",
    "compile",
    "connected",
    "doc",
    "install",
    "lint",
    "package",
    "publish",
    "run",
    "test",
];

/// The runs a shape needs before it says anything about other arguments.
const SHAPE_MIN_RUNS: usize = 3;

/// The action a word names: `test`, `testDebug`, `test-without-building`, `:app:test`; not `testing`.
fn action_of(word: &str) -> Option<&'static str> {
    let task = word.rsplit(':').next().unwrap_or(word);
    ACTIONS.into_iter().find(|a| {
        task.strip_prefix(a).is_some_and(|rest| {
            rest.chars()
                .next()
                .is_none_or(|c| c == '-' || c.is_ascii_uppercase())
        })
    })
}

/// The command without its flag values: the program, each flag name once, `NAME=` for a setting, and the other words. So
/// `xcodebuild -scheme A -only-testing:T/a test` and the same line for another scheme and test are one shape, and a
/// `build` is another. A word after a bare flag may be its value: only an action named in `ACTIONS` is kept there.
/// A value glued to a single-dash flag (`-pVALUE`), and one that starts with a dash, look like flag names and are kept.
/// `None` when the action is not clear, because two commands would share the key: a `--` before any action (another
/// program may follow), or a dropped word that may have been the action (`--locked clippy`) with no known action
/// elsewhere. Also `None` for wrappers, an interpreter with a flag before its script, and a command with no flag.
/// It is compared in memory only: never stored, logged or shown.
fn shape_key(cmd: &[String]) -> Option<Vec<&str>> {
    let (program, words) = cmd.split_first()?;
    let base = Path::new(program)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(program);
    let flag_first = words.first().is_some_and(|w| w.starts_with('-'));
    let unversioned = base.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.');
    if WRAPPERS.contains(&base) || (flag_first && INTERPRETERS.contains(&unversioned)) {
        return None;
    }
    let mut key = vec![program.as_str()];
    let mut flags = false;
    let mut action_known = false;
    let mut word_dropped = false;
    let mut after_bare_flag = false;
    for w in words {
        let possible_value = std::mem::take(&mut after_bare_flag);
        if w == "--" {
            if !action_known {
                return None;
            }
            // What follows belongs to another program.
            key.push(w);
            break;
        }
        let flag = w.strip_prefix('-').filter(|rest| {
            let negative_number = rest.starts_with(|c: char| c.is_ascii_digit());
            !rest.is_empty() && (!possible_value || !negative_number)
        });
        if flag.is_some() {
            let name = w.split(['=', ':']).next().unwrap_or(w);
            after_bare_flag = name.len() == w.len();
            flags = true;
            if !key[1..].contains(&name) {
                key.push(name);
            }
        } else if possible_value {
            if let Some(action) = action_of(w) {
                key.push(action);
                action_known = true;
            } else {
                word_dropped = true;
            }
        } else if let Some((name, _)) = w.split_once('=') {
            let name = &w[..=name.len()];
            if !key[1..].contains(&name) {
                key.push(name);
            }
        } else {
            // After a dropped word this may be that word's argument, not the action.
            action_known |= !word_dropped || action_of(w).is_some();
            key.push(w);
        }
    }
    (flags && (action_known || !word_dropped)).then_some(key)
}

/// The program and its subcommand: the first word and the first later word that is not a flag (`./gradlew
/// --console=plain :app:test` is `./gradlew :app:test`). A bare flag directly before that word (`make -C dir test`)
/// may own it as a value, so the command is not pooled. `None` for wrappers, and for a command with no subcommand.
fn program_key(cmd: &[String]) -> Option<(&str, &str)> {
    let program = cmd.first()?;
    let base = Path::new(program)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(program);
    if WRAPPERS.contains(&base) {
        return None;
    }
    let mut rest = cmd[1..].iter();
    let mut after_bare_flag = false;
    loop {
        let w = rest.next()?;
        if w == "--" {
            return rest.next().map(|sub| (program.as_str(), sub.as_str()));
        }
        if w.starts_with('-') {
            // `--flag=value` is one word; a bare flag may take the next word as its value (`-C dir`).
            after_bare_flag = !w.contains('=');
            continue;
        }
        return if after_bare_flag {
            None
        } else {
            Some((program.as_str(), w.as_str()))
        };
    }
}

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

    const G: u64 = 1 << 30;

    /// `./gradlew test` runs, oldest first, as (peak tree, left behind, daemon found alive).
    fn gradle_runs(list: &[(u64, u64, u64)]) -> Vec<Entry> {
        list.iter()
            .map(|(tree, left, found)| {
                let mut e = entry("./gradlew", "/a", 100, 0, 0);
                e.cmd.push("test".to_owned());
                e.measured.peak_tree_rss = *tree;
                e.measured.left_mem = *left;
                e.measured.left_at_peak_mem = *left;
                e.measured.peak_daemon_mem = *found;
                e
            })
            .collect()
    }

    fn gradle_ask(all: &[Entry], flags: &Flags) -> Decision {
        let cmd = ["./gradlew".to_owned(), "test".to_owned()];
        let cold = Weights {
            cpu: 16,
            mem: 4 * G,
            vram: 0,
            disk: 0,
        };
        decide_with(all, &cmd, "/a", None, 0, flags, cold)
    }

    #[test]
    fn a_job_that_finds_no_daemon_asks_for_one_and_a_later_one_does_not() {
        // One run started the daemon (3G of its 4G tree), four found it alive.
        let all = gradle_runs(&[
            (4 * G, 3 * G, 0),
            (G, 0, 3 * G),
            (G, 0, 3 * G),
            (G, 0, 3 * G),
            (G, 0, 3 * G),
        ]);
        let cold = gradle_ask(&all, &Flags::default());
        assert_eq!(cold.mem.value, 4 * G);
        assert_eq!(cold.timing.expect("runs").mem_peak, Some(4 * G));
        let d = cold.daemon.clone().expect("measured");
        assert_eq!((d.size, d.runs, d.asked), (3 * G, 5, 3 * G));
        assert_eq!(d.family.as_deref(), Some("gradlew"));

        let mut warm = cold.clone();
        warm.settle_daemon(DaemonSeen::Free(5 * G));
        assert_eq!(warm.mem.value, G);
        assert_eq!(warm.mem.recent_peak, Some(G));
        let t = warm.timing.expect("runs");
        assert_eq!((t.mem, t.mem_peak), (G, Some(G)));
        let once = warm.clone();
        warm.settle_daemon(DaemonSeen::Free(5 * G));
        assert_eq!(warm.mem, once.mem, "taken out only once");

        // Settled again as things change: a small daemon stands for what it holds, one that is gone, another job's or
        // unknown for nothing.
        for (seen, ask) in [
            (DaemonSeen::Free(G / 8), 4 * G - G / 8),
            (DaemonSeen::Free(0), 4 * G),
            (DaemonSeen::Free(3 * G), G),
            (DaemonSeen::Taken, 4 * G),
            (DaemonSeen::Free(2 * G), 2 * G),
            (DaemonSeen::Unknown, 4 * G),
        ] {
            warm.settle_daemon(seen);
            let t = warm.timing.expect("runs");
            assert_eq!(
                (warm.mem.value, t.mem, t.mem_peak),
                (ask, ask, Some(ask)),
                "{seen:?}"
            );
        }
        assert_eq!(warm, cold, "back to where it began");
    }

    #[test]
    fn fewer_than_three_daemon_runs_change_nothing() {
        let with = gradle_runs(&[(4 * G, 3 * G, 0), (G, 0, 3 * G), (G, 0, 0)]);
        let without = gradle_runs(&[(4 * G, 0, 0), (G, 0, 0), (G, 0, 0)]);
        let d = gradle_ask(&with, &Flags::default());
        assert_eq!(d, gradle_ask(&without, &Flags::default()));
        assert_eq!(d.daemon, None);
    }

    #[test]
    fn a_daemon_no_run_left_behind_is_not_the_commands_own() {
        // Another command of the program left it: it was only there at the same time.
        let mut all = gradle_runs(&[(G, 0, 3 * G); 30]);
        let ask = |all: &[Entry]| gradle_ask(all, &Flags::default());
        assert_eq!(ask(&all).daemon, None);
        assert_eq!(ask(&all).mem.value, G);
        // One run that left it is the proof, also when the daemon has lived through many runs since.
        all[0].measured.left_mem = 3 * G;
        let d = ask(&all);
        assert_eq!(
            (d.mem.value, d.daemon.map(|d| d.size)),
            (4 * G, Some(3 * G))
        );
    }

    #[test]
    fn only_what_the_daemon_held_at_the_peak_comes_out_of_the_jobs_own_memory() {
        // At the peak of 4G the daemon held 1G; it grew to 3G by the end. The job's own part is 3G, not 1G.
        let mut all = gradle_runs(&[(4 * G, 3 * G, 0); 5]);
        for e in &mut all {
            e.measured.left_at_peak_mem = G;
        }
        let mut d = gradle_ask(&all, &Flags::default());
        assert_eq!(d.mem.value, 6 * G);
        d.settle_daemon(DaemonSeen::Free(3 * G));
        assert_eq!(d.mem.value, 3 * G);
        // Not known: nothing comes out.
        for e in &mut all {
            e.measured.left_at_peak_mem = 0;
        }
        assert_eq!(gradle_ask(&all, &Flags::default()).mem.value, 7 * G);
    }

    #[test]
    fn a_forced_ask_ignores_the_daemon() {
        let all = gradle_runs(&[(4 * G, 3 * G, 0); 3]);
        let flags = Flags {
            force_mem: Some(2 * G),
            ..Flags::default()
        };
        let mut d = gradle_ask(&all, &flags);
        assert_eq!((d.mem.value, d.daemon.is_none()), (2 * G, true));
        assert_eq!(d.mem.recent_peak, Some(4 * G), "the warning sees the whole");
        d.settle_daemon(DaemonSeen::Free(3 * G));
        assert_eq!(d.mem.value, 2 * G);
    }

    #[test]
    fn a_job_that_must_start_a_big_daemon_is_not_tiny() {
        let mut all = gradle_runs(&[(G / 4, 0, 2 * G); 4]);
        all[0].measured.left_mem = 2 * G;
        for e in &mut all {
            e.measured.run_ms = 5_000;
        }
        let mut d = gradle_ask(&all, &Flags::default());
        assert!(!d.timing.expect("runs").tiny);
        d.settle_daemon(DaemonSeen::Free(G));
        assert!(!d.timing.expect("runs").tiny, "half of it is still to come");
        d.settle_daemon(DaemonSeen::Free(2 * G));
        assert!(d.timing.expect("runs").tiny);
    }

    #[test]
    fn entries_read_both_ways_with_and_without_the_daemon_fields() {
        let new = gradle_runs(&[(4 * G, 3 * G, G)]).remove(0);
        let mut v = serde_json::to_value(&new).unwrap();
        let m = v["measured"].as_object_mut().unwrap();
        for k in [
            "left_mem",
            "left_at_peak_mem",
            "peak_daemon_mem",
            "daemon_rise_mem",
            "born_outside_mem",
        ] {
            assert!(m.remove(k).is_some(), "{k}");
        }
        let old: Entry = serde_json::from_value(v).expect("an entry of 0.15.0");
        assert_eq!(old.measured.left_mem, 0);
        assert_eq!(old.measured.peak_tree_rss, 4 * G);
    }

    #[test]
    fn a_family_is_the_program_behind_wrappers_and_never_script_text() {
        let f = |c: &[&str]| family(&c.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>());
        assert_eq!(f(&["./gradlew", "test"]).as_deref(), Some("gradlew"));
        assert_eq!(f(&["/a/b/gradlew"]).as_deref(), Some("gradlew"));
        assert_eq!(
            f(&["env", "A=1", "bash", "./gradlew", "test"]).as_deref(),
            Some("gradlew")
        );
        assert_eq!(f(&["env", "-i", "--", "make"]).as_deref(), Some("make"));
        assert_eq!(f(&["bash", "-c", "gradle test"]), None);
        assert_eq!(f(&["sudo", "-u", "someone", "make"]), None);
        assert_eq!(f(&["my tool"]), None);
        assert_eq!(f(&["bash"]), None);
        assert_eq!(f(&[]), None);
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
                mem_peak: Some(134_217_728),
                cpu_peak_at_ms: 0,
                typical_cpu: 3,
                wall_p90_ms: None,
                cpu_peak_centi: Some(350),
                tiny: false,
                mem_unseen: false,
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
        let mut all = vec![run("t", 900_000), run("t", 900_000)];
        all.extend((1..=10).map(|i| run("t", i * 1000)));
        assert_eq!(
            defaults_from(&all, &t, "/a", None).unwrap().wall_p90_ms,
            Some(9000)
        );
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
        assert_eq!(
            learned_mem(&[800 * M; 4]),
            Some(1_000 * M),
            "x1.25 under 5 runs"
        );
        assert_eq!(
            learned_mem(&[800 * M; 5]),
            Some(800 * M),
            "no padding from 5 runs"
        );
        let mut v = vec![2_200 * M; 9];
        v.push(6_000 * M);
        assert_eq!(
            learned_mem(&v),
            Some(2_200 * M),
            "p90 of 10 skips the top run"
        );
        v.push(6_000 * M);
        assert_eq!(
            learned_mem(&v),
            Some(6_000 * M),
            "two high runs in the last 10 are the p90"
        );
    }

    #[test]
    fn an_old_high_ask_decays_as_newer_runs_come_in() {
        const M: u64 = 1 << 20;
        let mut peaks = vec![6_000 * M; 10];
        assert_eq!(learned_mem(&peaks), Some(6_000 * M));
        for n in 1..=10 {
            peaks.push(2_200 * M);
            let ask = learned_mem(&peaks).unwrap();
            if n < 2 {
                assert!(ask >= 6_000 * M, "n={n}: {ask}");
            }
        }
        assert_eq!(
            learned_mem(&peaks),
            Some(2_200 * M),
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
        assert_eq!(d.mem, 2_200 * M);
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
                mem_peak: Some(943_718_400),
                cpu_peak_at_ms: 0,
                typical_cpu: 1,
                wall_p90_ms: None,
                cpu_peak_centi: None,
                tiny: false,
                mem_unseen: false,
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
    fn the_program_pool_typical_is_the_median_not_the_largest() {
        let r = "/r/a/.git:";
        let mk = |sub: &str, centi: u64| {
            let mut e = in_repo(&["cargo", "build", "--package", sub], "/a", r, 1_600);
            e.measured.centi_cores = centi;
            e
        };
        let all = vec![mk("p", 100), mk("q", 150), mk("r", 1_600)];
        let cmd = ["cargo", "build", "--package", "z"].map(String::from);
        let d = defaults_from(&all, &cmd, "/a", Some(r)).unwrap();
        assert_eq!(d.typical_cpu, 2, "median 1.5 cores, not the 16-core run");
        assert_eq!(d.cpu, 16, "the ask is still the largest run");
    }

    #[test]
    fn a_measured_typical_rounds_to_the_nearest_core_and_a_thin_one_rounds_up() {
        let cmd = ["cargo", "clippy", "--all-targets"];
        let runs = |n: usize| -> Vec<Entry> {
            (0..n)
                .map(|_| {
                    let mut e = in_repo(&cmd, "/a", "/r/a/.git:", 200);
                    e.measured.centi_cores = 130;
                    e
                })
                .collect()
        };
        let typical = |n: usize| {
            defaults_from(&runs(n), &cmd.map(String::from), "/a", Some("/r/a/.git:"))
                .unwrap()
                .typical_cpu
        };
        assert_eq!(typical(3), 1, "3 runs: 1.3 cores is 1");
        assert_eq!(typical(2), 2, "2 runs: rounded up");
    }

    #[test]
    fn a_fresh_worktree_learns_from_the_other_worktrees_of_its_repo() {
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
        assert_eq!(
            defaults_from(&all, &s(&["make", "ui-check"]), "/s/wt218/apple", Some(bdg))
                .unwrap()
                .cpu,
            3
        );
        assert_eq!(
            defaults_from(&all, &s(&["make", "ui-check"]), "/s/wt225/apple", Some(bdg))
                .unwrap()
                .cpu,
            3
        );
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
        assert!(
            d(&["make", "-C", "dir", "lint"]).is_none(),
            "a bare flag's value is not the subcommand"
        );
        assert!(d(&["make", "--", "lint"]).is_some(), "-- is skipped");
        assert!(d(&["make", "-j", "lint"]).is_none());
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
        all.truncate(2);
        all.push(run("make lint test-changed", "/a", 50, 50 * M, 2, 2_000));
        let d = defaults_from(&all, &cmd, "/c", Some("r")).unwrap();
        assert_eq!((d.cpu, d.mem), (1, 200 * M), "the pooled tier");
        let tiny = [run("make lint", "/a", 100, 10 * M, 0, 400)];
        let d = defaults_from(&tiny, &cmd, "/c", Some("r")).unwrap();
        assert_eq!(d.mem, MEM_FLOOR, "the floor applies to the pooled tier too");
    }

    #[test]
    fn a_pooled_command_asks_the_median_of_mixed_commands() {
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
        let mut all: Vec<Entry> = (0..9).map(|_| run("make lint", G / 8)).collect();
        all.push(run("make lint all", 8 * G));
        let cmd: Vec<String> = ["make", "lint", "foo"].map(String::from).to_vec();
        let d = defaults_from(&all, &cmd, "/c", Some("r")).unwrap();
        assert_eq!(
            d.mem,
            G / 8,
            "the typical run, not the one big sibling (#37)"
        );
        let own: Vec<Entry> = (0..3).map(|_| run("make lint foo", G)).collect();
        let d = defaults_from(&own, &cmd, "/a", Some("r")).unwrap();
        assert_eq!(d.mem, G * 5 / 4);
    }

    #[test]
    fn machine_wide_vram_teaches_nothing_only_the_rise_does() {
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
        let a = ask(0, Some(64 * GIB));
        assert_eq!(
            (a.value, a.source, a.samples.len()),
            (64 * GIB, Source::Hint, 0)
        );
        assert_eq!(
            (ask(0, None).value, ask(0, None).source),
            (4 * GIB, Source::Cold)
        );
        assert_eq!(
            ask(1, Some(8 * GIB)).value,
            4 * GIB,
            "thin evidence: the hint counts, up to the cold default"
        );
        assert_eq!(ask(1, Some(GIB / 2)).value, GIB);
        let base = ask(3, None).value;
        assert_eq!(base, GIB * 5 / 4);
        assert_eq!(ask(3, Some(64 * GIB)).value, base);
        assert_eq!(ask(3, Some(1)).value, base);
        assert_eq!(ask(3, Some(64 * GIB)).hint_used, Some(GIB));
        assert_eq!(ask(10, Some(64 * GIB)).value, GIB, "no x1.25 from 5 runs");
        assert_eq!(ask(10, Some(1)).value, GIB);
    }

    #[test]
    fn a_hint_inside_the_runs_moves_the_ask_by_one_run() {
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
        let d = decide_for(&all, &["t"], "/a", &flags(64, 64 * GIB));
        assert_eq!((d.cpu.value, d.vram.value), (2, GIB));
        let d = decide_for(&all, &["t"], "/a", &flags(1, 1));
        assert_eq!((d.cpu.value, d.vram.value), (2, GIB));
        let d = decide_for(&all[..1], &["t"], "/a", &flags(8, 4 * GIB));
        assert_eq!((d.cpu.value, d.vram.value), (8, 4 * GIB));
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
        let all = [mem_run("make lint", "/a", GIB, 100, 0)];
        let mut all = all.to_vec();
        all[0].cmd = vec!["make".into(), "lint".into()];
        let d = decide_for(&all, &["make", "lint", "x"], "/c", &Flags::default());
        assert_eq!(
            (d.mem.source, d.mem.pool),
            (Source::Pooled, Some(Pool::Program))
        );
        assert_eq!(d.mem.method, "median of the pooled runs");
        let d = decide_for(&all, &["other"], "/c", &Flags::default());
        assert_eq!((d.mem.source, d.mem.pool), (Source::Cold, None));
    }

    fn flagged(cmd: &str, cwd: &str, rss: u64, secs: i64) -> Entry {
        let mut e = mem_run(cmd, cwd, rss, 100, secs);
        e.cmd = cmd.split(' ').map(String::from).collect();
        e
    }

    #[test]
    fn a_pooled_ask_is_the_median_not_one_big_sibling() {
        // Issue 37: one 7.5 GiB workspace run made every other `cargo test` command in the repo ask 7.5 GiB.
        let mut all = vec![flagged("cargo test --workspace", "/a", 7 * GIB, 0)];
        all.extend((1..=4).map(|i| flagged("cargo test -p x", "/a", 150 << 20, i)));
        let d = decide_for(&all, &["cargo", "test", "-p", "y"], "/a", &Flags::default());
        assert_eq!(
            (d.mem.source, d.mem.pool),
            (Source::Pooled, Some(Pool::Program))
        );
        assert_eq!(
            d.mem.value,
            4 * GIB,
            "never below cold while a pooled run reached it"
        );
        assert_eq!(d.timing.unwrap().mem_peak, Some(150 << 20));
        let light: Vec<Entry> = (1..=4)
            .map(|i| flagged("cargo test -p x", "/a", 125 << 20, i))
            .collect();
        let d = decide_for(
            &light,
            &["cargo", "test", "-p", "y"],
            "/a",
            &Flags::default(),
        );
        assert_eq!(d.mem.source, Source::Pooled);
        assert_eq!(d.mem.value, MEM_FLOOR, "an all-light pool stays light");
        let mid: Vec<Entry> = (1..=4)
            .map(|i| flagged("cargo test -p x", "/a", 500 << 20, i))
            .collect();
        let d = decide_for(&mid, &["cargo", "test", "-p", "y"], "/a", &Flags::default());
        assert_eq!(d.mem.value, 500 << 20);
    }

    #[test]
    fn a_hint_counts_while_evidence_is_thin_up_to_cold() {
        let one = vec![mem_run("t", "/a", 200 << 20, 100, 0)];
        assert_eq!(
            decide_for(&one, &["t"], "/a", &hint_mem(GIB)).mem.value,
            GIB
        );
        assert_eq!(
            decide_for(&one, &["t"], "/a", &hint_mem(8 * GIB)).mem.value,
            4 * GIB,
            "never above the cold default"
        );
    }

    #[test]
    fn a_hint_cannot_lift_a_learned_ask_over_1_3x_the_recent_peak() {
        let all: Vec<Entry> = (0..3)
            .map(|i| mem_run("t", "/a", 200 << 20, 100, i))
            .collect();
        let d = decide_for(&all, &["t"], "/a", &hint_mem(4 * GIB));
        assert_eq!(d.mem.source, Source::Learned);
        assert!(d.mem.value <= (200u64 << 20) * 13 / 10, "{}", d.mem.value);
        let forced = Flags {
            force_mem: Some(4 * GIB),
            ..Flags::default()
        };
        assert_eq!(
            decide_for(&all, &["t"], "/a", &forced).mem.value,
            4 * GIB,
            "force is exact"
        );
        let none = decide_for(&[], &["t"], "/a", &hint_mem(4 * GIB));
        assert_eq!((none.mem.source, none.mem.value), (Source::Hint, 4 * GIB));
    }

    #[test]
    fn leading_flags_do_not_hide_the_subcommand_from_the_pool() {
        let all: Vec<Entry> = (0..3)
            .map(|i| flagged("./gradlew :app:test --tests A", "/a", 130 << 20, i))
            .collect();
        let cmd = ["./gradlew", "--console=plain", ":app:test", "--tests", "B"];
        let d = decide_for(&all, &cmd, "/a", &Flags::default());
        assert_eq!(
            (d.mem.source, d.mem.pool),
            (Source::Pooled, Some(Pool::Program))
        );
        assert!(d.mem.value < GIB);
        let flag_value = ["./gradlew", "-C", "dir", ":app:test", "--tests", "B"];
        assert_eq!(
            decide_for(&all, &flag_value, "/a", &Flags::default())
                .mem
                .source,
            Source::Cold,
            "a bare flag's value is not pooled"
        );
        let wrapped = ["env", "FOO=1", "x", "y"];
        assert_eq!(
            decide_for(&all, &wrapped, "/a", &Flags::default())
                .mem
                .source,
            Source::Cold
        );
    }

    #[test]
    fn tiny_needs_three_short_small_runs() {
        const M: u64 = 1 << 20;
        let w = [2_000, 4_000, 14_000];
        let c = [100, 40, 150];
        let m = [41 * M, 60 * M, 512 * M];
        assert!(is_tiny(&w, &c, &m));
        assert!(
            !is_tiny(&w[..2], &c[..2], &m[..2]),
            "two runs are not enough"
        );
        assert!(
            !is_tiny(&[2_000, 4_000, 16_000], &c, &m),
            "p95 wall over 15 s"
        );
        assert!(!is_tiny(&w, &[100, 40, 151], &m), "peak cpu over 1.5 cores");
        assert!(
            !is_tiny(&w, &c, &[41 * M, 60 * M, 513 * M]),
            "peak mem over 512 MiB"
        );
    }

    #[test]
    fn a_loop_of_short_runs_is_tiny_and_one_slow_run_in_ten_breaks_it() {
        let run = |ms: u64| {
            let mut e = entry("cargo", "/a", 100, 41 << 20, 0);
            e.measured.run_ms = ms;
            e.measured.peak_centi_cores = 100;
            e
        };
        let t = ["cargo".to_string()];
        let mut runs: Vec<Entry> = (0..9).map(|_| run(2_000)).collect();
        runs.push(run(2_500));
        let d = defaults_from(&runs, &t, "/a", None).unwrap();
        assert!(d.tiny);
        assert_eq!(d.cpu_peak_centi, Some(100));
        runs.push(run(82_000));
        assert!(!defaults_from(&runs, &t, "/a", None).unwrap().tiny);
        assert!(!defaults_from(&runs[..2], &t, "/a", None).unwrap().tiny);
        assert_eq!(
            defaults_from(&runs[..1], &t, "/a", None)
                .unwrap()
                .cpu_peak_centi,
            None,
            "one run sets no peak"
        );
    }

    fn shape(cmd: &str) -> Option<String> {
        let cmd: Vec<String> = cmd.split(' ').map(String::from).collect();
        shape_key(&cmd).map(|k| k.join(" "))
    }

    #[test]
    fn a_shape_keeps_flag_names_and_actions_and_drops_values() {
        for (cmd, want) in [
            // Values apart, attached by `=` or `:`; a repeated flag counts once.
            (
                "xcodebuild -scheme A -destination id=1 -only-testing:T/a -only-testing:T/b test",
                "xcodebuild -scheme -destination -only-testing test",
            ),
            (
                "./gradlew --console=plain -Pkey=v :app:test --tests X",
                "./gradlew --console -Pkey :app:test --tests",
            ),
            // A flag that takes no value, right before the action.
            (
                "xcodebuild -scheme A -quiet test",
                "xcodebuild -scheme -quiet test",
            ),
            (
                "xcodebuild -scheme A -quiet build",
                "xcodebuild -scheme -quiet build",
            ),
            (
                "xcodebuild -quiet test-without-building",
                "xcodebuild -quiet test",
            ),
            (
                "./gradlew --offline :app:assembleDebug",
                "./gradlew --offline assemble",
            ),
            // Any other word there may be a value: it is dropped, never kept.
            ("tool --token hunter2 test", "tool --token test"),
            ("tool --token testing run", "tool --token run"),
            // A value that looks like a flag is read as one; a negative number is not.
            ("tool --args -v run", "tool --args -v run"),
            ("tool --offset -5 run", "tool --offset run"),
            ("tool -v -5 run", "tool -v run"),
            // After the action, `--` ends the reading.
            (
                "cargo clippy --locked -- secret words",
                "cargo clippy --locked --",
            ),
            // Settings keep the name, a lone `-` is a word.
            ("make -s KEY=a OTHER=b lint", "make -s OTHER= lint"),
            (
                "make --no-print-directory=1 KEY=a lint",
                "make --no-print-directory KEY= lint",
            ),
            ("tool --in=a - run", "tool --in - run"),
        ] {
            assert_eq!(shape(cmd).as_deref(), Some(want), "{cmd}");
        }
    }

    #[test]
    fn a_shape_drops_every_value_it_can_tell_from_a_flag() {
        for cmd in [
            "curl --header Authorization:hunter2 --user=me:hunter2 run",
            "tool -p hunter2 --password=hunter2 --key:hunter2 run",
            "tool --quiet build-hunter2 --env TOKEN=hunter2",
            "tool --v=1 TOKEN=hunter2",
            "tool --flag \u{e9}hunter2 run",
        ] {
            let key = shape(cmd).unwrap();
            assert!(!key.contains("hunter2"), "{cmd}: {key}");
        }
    }

    #[test]
    fn some_commands_have_no_shape() {
        for cmd in [
            "make lint",
            "make",
            "tool - x",
            "bash -c x",
            "env A=1 xcodebuild -scheme A test",
            "/usr/bin/sudo -n make",
            "admit --cpu 4 make",
            "node --test a.js",
            "/opt/bin/python3 -m tool",
            "caffeinate -i xcodebuild test",
            // Another program follows, or the dropped word may be the action: its siblings would share the key.
            "dotenv -e .env -- cargo test",
            "dotenv -e .env -- cargo fmt",
            "dotenv -e .env cargo fmt",
            "cargo --locked -- secret words",
            "cargo --locked clippy",
            "cargo --locked fmt",
            "cargo --locked clippy src",
            "python3.12 -m X",
            "python3.12 -m Y",
            "python3.12 -m X test",
        ] {
            assert_eq!(shape(cmd), None, "{cmd}");
        }
        assert!(shape_key(&[]).is_none());
        assert!(shape_key(&["tool".into(), String::new()]).is_none());
        // The script comes first, so it is in the key.
        assert_eq!(shape("node a.js --x 1").as_deref(), Some("node a.js --x"));
    }

    #[test]
    fn unclear_actions_do_not_pool() {
        for (runs, new) in [
            (
                "dotenv -e .env -- cargo test",
                "dotenv -e .env -- cargo fmt",
            ),
            ("cargo --locked clippy", "cargo --locked fmt"),
            ("python3.12 -m X", "python3.12 -m Y"),
        ] {
            let all: Vec<Entry> = (0..3).map(|i| flagged(runs, "/a", 5 * GIB, i)).collect();
            let cmd: Vec<&str> = new.split(' ').collect();
            let d = decide_for(&all, &cmd, "/a", &Flags::default());
            assert_eq!(d.mem.source, Source::Cold, "{new}");
        }
    }

    const UI: &str = "xcodebuild -scheme A -only-testing:T/";

    fn ui_runs(peaks: &[u64]) -> Vec<Entry> {
        (0i64..)
            .zip(peaks)
            .map(|(i, p)| flagged(&format!("{UI}{i} test"), "/a", *p, i))
            .collect()
    }

    fn ui(name: &str, action: &str) -> Vec<String> {
        format!("{UI}{name} {action}")
            .split(' ')
            .map(String::from)
            .collect()
    }

    fn ui_ask(all: &[Entry], cmd: &[String], flags: &Flags) -> Decision {
        let cmd: Vec<&str> = cmd.iter().map(String::as_str).collect();
        decide_for(all, &cmd, "/a", flags)
    }

    #[test]
    fn new_arguments_learn_from_other_runs_of_the_shape() {
        // Issue 53: every new `-only-testing:` value was a cold command and reserved a quarter of the machine.
        let all = ui_runs(&[4 * GIB, 5 * GIB, 6 * GIB]);
        let none = Flags::default();
        let d = ui_ask(&all, &ui("new", "test"), &none);
        assert_eq!(
            (d.mem.source, d.mem.pool, d.mem.origin()),
            (Source::Pooled, Some(Pool::Shape), "shape")
        );
        assert_eq!(d.mem.value, 6 * GIB * 5 / 4);
        let t = d.timing.unwrap();
        assert_eq!(t.mem_peak, Some(6 * GIB));
        assert!(t.mem_unseen && !t.tiny);
        assert_eq!((t.wall_p90_ms, t.cpu_peak_centi), (None, None));
        // Another action, another repo or fewer than three runs say nothing.
        assert_eq!(
            ui_ask(&all, &ui("new", "build"), &none).mem.source,
            Source::Cold
        );
        assert_eq!(
            ui_ask(&all[..2], &ui("new", "test"), &none).mem.source,
            Source::Cold
        );
        let mut other = all;
        other[0].repo = Some("elsewhere".into());
        assert_eq!(
            ui_ask(&other, &ui("new", "test"), &none).mem.source,
            Source::Cold
        );
        other[0].repo = None;
        let cmd = ui("new", "test");
        let d = decide_with(&other, &cmd, "/a", None, 0, &none, Weights::default());
        assert_eq!(d.mem.pool, None, "outside a repo nothing is pooled");
    }

    #[test]
    fn the_shape_ask_is_the_recent_p90_with_headroom() {
        let mut peaks = vec![40 * GIB];
        peaks.extend([4 * GIB; 9]);
        peaks.push(9 * GIB);
        let d = ui_ask(&ui_runs(&peaks), &ui("new", "test"), &Flags::default());
        assert_eq!(d.mem.value, 5 * GIB, "one outlier in ten, and an older one");
        peaks.push(9 * GIB);
        let d = ui_ask(&ui_runs(&peaks), &ui("new", "test"), &Flags::default());
        assert_eq!(d.mem.value, 9 * GIB * 5 / 4);
    }

    #[test]
    fn closer_history_wins_over_the_shape() {
        let mut all = ui_runs(&[4 * GIB; 3]);
        all.push(flagged(&format!("{UI}new test"), "/b", GIB, 9));
        let none = Flags::default();
        let d = ui_ask(&all, &ui("new", "test"), &none);
        assert_eq!((d.mem.pool, d.mem.origin()), (Some(Pool::Repo), "repo"));
        all.push(flagged(&format!("{UI}new test"), "/a", GIB, 10));
        let d = ui_ask(&all, &ui("new", "test"), &none);
        assert_eq!((d.mem.pool, d.mem.origin()), (Some(Pool::Cwd), "cwd"));
        let cargo: Vec<Entry> = (0..3)
            .map(|i| flagged("cargo test -p x", "/a", GIB, i))
            .collect();
        let d = decide_for(&cargo, &["cargo", "test", "-p", "y"], "/a", &none);
        assert_eq!(
            (d.mem.pool, d.mem.origin()),
            (Some(Pool::Program), "program")
        );
    }

    #[test]
    fn small_trees_of_a_shape_count_as_unseen_memory() {
        // The simulator and a build daemon hold their memory outside the job's process tree.
        let all = ui_runs(&[300 << 20; 4]);
        let d = ui_ask(&all, &ui("new", "test"), &Flags::default());
        assert_eq!(d.mem.value, 375 << 20);
        let t = d.timing.unwrap();
        assert!(t.mem_unseen);
        assert_eq!(
            (t.mem_peak, t.mem_peak_at_ms),
            (None, None),
            "so the job is cold"
        );
        // The very same command is measured, as before.
        let d = ui_ask(&all, &ui("0", "test"), &Flags::default());
        assert!(!d.timing.unwrap().mem_unseen);
    }

    #[test]
    fn every_shape_pool_may_have_unseen_memory_whatever_its_trees_show() {
        let cold = Weights {
            mem: 2 * GIB,
            ..Weights::default()
        };
        let cmd = ui("new", "test");
        let timing = |peak: u64, flags: &Flags| {
            decide_with(&ui_runs(&[peak; 3]), &cmd, "/a", Some("r"), 0, flags, cold)
                .timing
                .unwrap()
        };
        let none = Flags::default();
        for (peak, learned) in [
            (2 * GIB - 1, None),
            (2 * GIB, Some(2 * GIB)),
            (2 * GIB + 1, Some(2 * GIB + 1)),
            (6 * GIB, Some(6 * GIB)),
        ] {
            let t = timing(peak, &none);
            assert!(t.mem_unseen, "{peak}");
            assert_eq!(t.mem_peak, learned, "{peak}");
        }
        let force = Flags {
            force_mem: Some(GIB),
            ..Flags::default()
        };
        for peak in [GIB, 3 * GIB] {
            assert!(!timing(peak, &hint_mem(GIB)).mem_unseen, "--mem, {peak}");
            assert!(!timing(peak, &force).mem_unseen, "--force-mem, {peak}");
        }
    }

    #[test]
    fn a_hint_or_a_force_still_counts_with_a_shape() {
        let cmd = ui("new", "test");
        let small = ui_runs(&[300 << 20; 4]);
        let d = ui_ask(&small, &cmd, &hint_mem(6 * GIB));
        assert_eq!(
            (d.mem.value, d.mem.source, d.mem.origin()),
            (6 * GIB, Source::Hint, "hint"),
            "small trees do not shrink what the caller said"
        );
        let d = ui_ask(
            &ui_runs(&[4 * GIB, 5 * GIB, 6 * GIB]),
            &cmd,
            &hint_mem(64 * GIB),
        );
        assert_eq!(
            (d.mem.value, d.mem.source),
            (6 * GIB * 5 / 4, Source::Pooled)
        );
        let force = Flags {
            force_mem: Some(GIB),
            ..Flags::default()
        };
        let d = ui_ask(&small, &cmd, &force);
        assert_eq!((d.mem.value, d.mem.origin()), (GIB, "forced"));
        assert_eq!(ui_ask(&[], &cmd, &Flags::default()).mem.origin(), "cold");
    }
}
