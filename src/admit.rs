use std::collections::VecDeque;

use crate::job::{Capacity, JOB_VERSION, Job, Live, State, Usage, Weights};

/// The resource ceiling: nothing is planned or admitted past this percent, which leaves a 10% buffer for jobs that grow
/// beyond what was expected. The memory used-percent block and the cpu size line sit on it; the cpu start line and the
/// load guards sit a little below it.
pub const CEILING_PCT: u64 = 90;
const MEM_PCT: u64 = CEILING_PCT;
const VRAM_PCT: u64 = 90;
const WARN_MEM_PCT: u64 = 85;
const MEM_FAST_DIV: u64 = 4;
/// The express lane: an ask up to this size that is also within a quarter of what is left after holds starts at normal
/// pressure and under warn (never under critical pressure or swapping).
const MEM_FAST_MAX: u64 = 2 << 30;
/// Under warn, express starts go one per this long, so their peaks do not coincide.
pub const EXPRESS_STAGGER_MS: i64 = 2_000;
const MEM_BIG_DIV: u64 = 4;
/// A start is sizeable for the stagger when its ask is over this fraction of available memory (or it has no history).
const MEM_SIZEABLE_DIV: u64 = 8;
/// How long a job with no learned time to peak is fresh: its memory is still ramping.
const MEM_RAMP_DEFAULT_MS: i64 = 60_000;
/// A cold job (no history, no `--mem`) reserves at least this fraction of the machine's memory (capped at
/// `MEM_COLD_RESERVE_MAX`) until it exits or its live use reaches the reserve. The 2G cold default is a guess, and a cold
/// cargo build peaks at ten times that, minutes in at link, so five of them started apart would each look small (#49).
const MEM_COLD_DIV: u64 = 4;
/// The most a cold job reserves beyond its ask: a concrete bound so big machines do not stall on tiny cold commands.
const MEM_COLD_RESERVE_MAX: u64 = 12 << 30;
const MEM_SLACK_PCT: u64 = 100 - CEILING_PCT;
const MEM_HARD_FLOOR_PCT: u64 = 3;
const MEM_WARN_FLOOR_PCT: u64 = 15;
pub const BUSY_WINDOW_MS: i64 = 20_000;
pub const CPU_PINNED_PCT: u64 = 98;
pub const PINNED_WINDOW_MS: i64 = 10_000;
const LOAD_SOFT: f64 = 2.0;
const LOAD_BUSY_CPU_PCT: u64 = CPU_ADMIT_PCT;
const LOAD_RISING_CPU_PCT: u64 = 75;
const LOAD_HARD: f64 = 4.0;
const LOAD_HARD_CPU_PCT: u64 = 50;
const LOAD_EXTREME: f64 = 6.0;
const CPU_PSI_PCT: u64 = 25;
/// Jobs start while the machine is under this busy percent (the ceiling is 90; the 98% pinned guard stays above it, and
/// the size line sits on the ceiling). A small, short job (`is_small_short`) starts up to the ceiling itself.
pub const CPU_ADMIT_PCT: u64 = 88;
/// Memory pressure (PSI or the macOS level) and swap-in count as a shortage only when the memory available is also
/// below this percent of RAM (or below the ask, whichever is larger). A guest with a big page cache reports pressure
/// while most of its RAM is available.
const MEM_PRESSURE_FLOOR_PCT: u64 = 15;
pub const SETTLE_MS: i64 = 10_000;
pub const SETTLE_COLD_MS: i64 = 15_000;
pub const SETTLE_VM_MS: i64 = 30_000;
pub const SETTLE_MAX_MS: i64 = 60_000;
/// A small, short job (`is_small_short`) is settling for this long at most, and for this long at all: its start barely
/// moves the machine, so the next job need not wait the full settle time for it.
pub const SETTLE_SMALL_MS: i64 = 3_000;
pub const SETTLE_SMALL_MAX_MS: i64 = 8_000;
/// Small and short: the learned p90 wall time is at most this, the learned cpu peak at most `SMALL_CPU_CENTI` and the
/// learned memory peak at most `SMALL_MEM`. Not tiny (those take the lane), not vm work, never a cold job.
pub const SMALL_WALL_MS: i64 = 60_000;
const SMALL_CPU_CENTI: u32 = 200;
const SMALL_MEM: u64 = 1 << 30;
const PEAK_SUM_CAP: (u64, u64) = (5, 2);
const SIZE_PCT: u64 = CEILING_PCT;
pub const QUEUE_PASS_MS: i64 = 5 * 60_000;
pub const BACKFILL_STARVE_MS: i64 = 30 * 60_000;
pub const VRAM_HOLD_MS: i64 = 120_000;
pub const MEM_FALLBACK_HOLD_MS: i64 = 60_000;
pub const MEM_DECAY_MS: i64 = 60_000;
const MEM_HELD_CAP: (u64, u64) = (3, 4);
/// How long a job whose memory may be outside its process tree (`Job::mem_unseen`) keeps `MEM_UNSEEN_RESERVE`. Measured on
/// UI test runs with nothing else running: available memory fell by 8G (median) after 30 to 60 s and stopped falling by
/// 90 s. From then on the available memory already counts it, and the reserve would count it twice.
pub const MEM_SHOWS_MS: i64 = 90_000;
/// What such a job reserves meanwhile (at most a cold job's reserve). A UI test takes 13G when over 20G are available,
/// but that much is then there. Where this number decides (9 to 15G available on a 64G Mac) the p90 fall was 3 to 7G for UI
/// tests and 1 to 3G for Gradle, and the p95 stayed within this plus the 5% slack. Counted: runs over 10 s with trees under
/// 2G and no other such job under 90 s old, for 120 s or until the run ended, net of the job trees. Counting the full 120 s
/// also after the run ended gives Gradle (median run 19 s) 2 to 5G.
const MEM_UNSEEN_RESERVE: u64 = 6 << 30;
pub const SMOOTH_WINDOW: usize = 3;
pub const SUSTAINED_WINDOW_MS: u64 = 10_000;

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum Block {
    Cpu,
    Mem,
    Vram,
    Load1,
    Load5,
    Queue,
    Ramp,
    /// The cpu sub-checks, so `admit report` can break the cpu waits down: the running jobs' peaks, the machine's busy
    /// percent, and the size line (busy plus this job's typical).
    #[serde(rename = "cpu_peaks")]
    CpuPeaks,
    #[serde(rename = "cpu_pct")]
    CpuPct,
    #[serde(rename = "cpu_size")]
    CpuSize,
    /// A label a newer admit wrote that this one does not know: a reader keeps the event instead of dropping it.
    #[serde(other)]
    Unknown,
}

impl Block {
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Cpu => "cpu",
            Self::Mem => "mem",
            Self::Vram => "vram",
            Self::Load1 => "load1",
            Self::Load5 => "load5",
            Self::Queue => "queue",
            Self::Ramp => "ramp",
            Self::CpuPeaks => "cpu_peaks",
            Self::CpuPct => "cpu_pct",
            Self::CpuSize => "cpu_size",
            Self::Unknown => "unknown",
        }
    }

    /// Whether this block is a cpu wait (the pinned guard or one of the cpu sub-checks).
    #[must_use]
    pub const fn is_cpu(self) -> bool {
        matches!(
            self,
            Self::Cpu | Self::CpuPeaks | Self::CpuPct | Self::CpuSize
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Start,
    Fail(String),
    Wait {
        reason: String,
        live: bool,
        block: Block,
        ramp_end_ms: Option<i64>,
    },
}

#[derive(Debug, PartialEq)]
struct Blocked {
    reason: String,
    live: bool,
    block: Block,
    ramp_end_ms: Option<i64>,
    by_size: bool,
}

fn blocked(reason: impl Into<String>, live: bool, block: Block) -> Blocked {
    Blocked {
        reason: reason.into(),
        live,
        block,
        ramp_end_ms: None,
        by_size: false,
    }
}

impl Blocked {
    fn sized(self) -> Self {
        Self {
            by_size: true,
            ..self
        }
    }
}

fn wait(reason: impl Into<String>, block: Block) -> Decision {
    Decision::Wait {
        reason: reason.into(),
        live: false,
        block,
        ramp_end_ms: None,
    }
}

#[derive(Debug, Default)]
pub struct Smoother {
    window: VecDeque<Usage>,
}

impl Smoother {
    pub fn push(&mut self, sample: Usage) -> Usage {
        self.window.push_back(sample);
        while self.window.len() > SMOOTH_WINDOW {
            self.window.pop_front();
        }
        let n = u64::try_from(self.window.len().max(1)).unwrap_or(1);
        let sum = self.window.iter().fold(Usage::default(), |a, b| Usage {
            cpu: a.cpu + b.cpu,
            mem: a.mem + b.mem,
            vram: a.vram + b.vram,
        });
        Usage {
            cpu: (sum.cpu / n).max(sample.cpu),
            mem: (sum.mem / n).max(sample.mem),
            vram: (sum.vram / n).max(sample.vram),
        }
    }
}

#[must_use]
pub fn non_heavy(machine: Usage, admit_trees: Usage) -> Usage {
    machine.saturating_sub(admit_trees)
}

fn centi(cores: u32) -> u64 {
    u64::from(cores) * 100
}

fn cores(centi: u64) -> String {
    format!("{}.{:02}", centi / 100, centi % 100)
}

fn ceiling(cap: &Capacity) -> Usage {
    Usage {
        cpu: centi(cap.cpu),
        mem: cap.mem / 100 * MEM_PCT,
        vram: cap.vram / 100 * VRAM_PCT,
    }
}

#[must_use]
pub fn fits_reservations(
    req: Weights,
    running: &[&Job],
    cap: &Capacity,
    live: &Live,
    now_ms: i64,
) -> bool {
    req.vram
        <= ceiling(cap)
            .vram
            .saturating_sub(vram_reserved(running, live, now_ms))
}

#[must_use]
pub fn vram_reserved(running: &[&Job], live: &Live, now_ms: i64) -> u64 {
    running
        .iter()
        .map(|j| {
            let l = live
                .per_job
                .iter()
                .find(|(id, _)| *id == j.id)
                .map_or(0, |(_, u)| u.vram);
            let open = j.started_ms.map_or_else(
                || j.weights.vram.saturating_sub(l),
                |t| {
                    mem_unmet(
                        j.weights.vram,
                        l,
                        now_ms.saturating_sub(t).max(0),
                        j.vram_declared,
                        Some(VRAM_HOLD_MS),
                    )
                },
            );
            l + open
        })
        .sum()
}

#[must_use]
pub fn mem_unmet(
    reserved: u64,
    live: u64,
    elapsed_ms: i64,
    declared: bool,
    peak_at_ms: Option<i64>,
) -> u64 {
    let (full, tail) = mem_unmet_split(reserved, live, elapsed_ms, declared, peak_at_ms);
    full + tail
}

#[must_use]
pub fn mem_unmet_split(
    reserved: u64,
    live: u64,
    elapsed_ms: i64,
    declared: bool,
    peak_at_ms: Option<i64>,
) -> (u64, u64) {
    let unmet = reserved.saturating_sub(live);
    if declared {
        return (unmet, 0);
    }
    let hold = peak_at_ms.unwrap_or(MEM_FALLBACK_HOLD_MS).max(SETTLE_MS);
    if elapsed_ms <= hold {
        (unmet, 0)
    } else if elapsed_ms >= hold + MEM_DECAY_MS {
        (0, 0)
    } else {
        (
            0,
            unmet * u64::try_from(hold + MEM_DECAY_MS - elapsed_ms).unwrap_or(0)
                / u64::try_from(MEM_DECAY_MS).unwrap_or(1),
        )
    }
}

/// The memory a started job still holds back from others: `(full, decaying)`. A job with history holds
/// `max(learned peak - live, 0)` (never the ask, which carries the p90 and headroom margins) until its learned
/// time to peak, then that decays over `MEM_DECAY_MS`. A job without history has only its ask, a default: it holds
/// `ask - live` through the ramp window (`ramp_ms`, at most `SETTLE_MAX_MS`) and nothing after. (A fully cold job, with
/// no peak time either, is held until it exits by `job_mem_hold`.)
#[must_use]
pub fn mem_hold_split(
    reserved: u64,
    live: u64,
    elapsed_ms: i64,
    learned_peak: Option<u64>,
    peak_at_ms: Option<i64>,
    ramp_ms: i64,
) -> (u64, u64) {
    if let Some(peak) = learned_peak {
        return mem_unmet_split(peak.min(reserved), live, elapsed_ms, false, peak_at_ms);
    }
    let unmet = reserved.saturating_sub(live);
    if elapsed_ms <= ramp_ms.min(SETTLE_MAX_MS) {
        (unmet, 0)
    } else {
        (0, 0)
    }
}

/// What a job reserves in the memory gate: its ask, and for a cold job at least `total / MEM_COLD_DIV` (at most 12G).
#[must_use]
pub fn mem_reserve(ask: u64, cold: bool, total: u64) -> u64 {
    if cold {
        ask.max((total / MEM_COLD_DIV).min(MEM_COLD_RESERVE_MAX))
    } else {
        ask
    }
}

/// What a job whose memory may be outside its process tree reserves while that memory builds up: its ask, and at least
/// `MEM_UNSEEN_RESERVE` or a cold job's reserve, whichever is smaller.
#[must_use]
pub fn unseen_reserve(ask: u64, total: u64) -> u64 {
    ask.max(mem_reserve(0, true, total).min(MEM_UNSEEN_RESERVE))
}

/// The ask a job brings to the memory gate, and whether it is cold there.
fn gate_ask(j: &Job, total: u64) -> (u64, bool) {
    if j.mem_unseen {
        (unseen_reserve(j.weights.mem, total), false)
    } else {
        (j.weights.mem, is_cold(j))
    }
}

/// What a job reserves when it starts.
#[must_use]
pub fn job_reserve(j: &Job, total: u64) -> u64 {
    let (ask, cold) = gate_ask(j, total);
    mem_reserve(ask, cold, total)
}

fn job_mem_hold(j: &Job, live_mem: u64, now_ms: i64, total: u64) -> (u64, u64) {
    let reserve = job_reserve(j, total);
    let shown = j.started_ms.is_some_and(|t| now_ms - t >= MEM_SHOWS_MS);
    if j.mem_unseen && !shown {
        return (reserve.saturating_sub(live_mem), 0);
    }
    if is_cold(j) {
        if j.mem_unseen {
            return (j.weights.mem.saturating_sub(live_mem), 0);
        }
        // No peak, no time to peak: it may peak minutes in (a cargo link), so it holds until it exits or reaches the reserve.
        return (reserve.saturating_sub(live_mem), 0);
    }
    mem_hold_split(
        if j.mem_unseen { j.weights.mem } else { reserve },
        live_mem,
        now_ms.saturating_sub(j.started_ms.unwrap_or(now_ms)).max(0),
        j.mem_peak,
        j.mem_peak_at_ms,
        mem_ramp_ms(j),
    )
}

#[must_use]
pub fn sustained_pct(latest: u64, readings: &[(i64, u64)], now_ms: i64) -> u64 {
    let recent: Vec<u64> = readings
        .iter()
        .filter(|(ts, _)| *ts <= now_ms && now_ms - *ts <= BUSY_WINDOW_MS)
        .map(|(_, pct)| *pct)
        .collect();
    let n = u64::try_from(recent.len()).unwrap_or(u64::MAX);
    recent
        .iter()
        .sum::<u64>()
        .checked_div(n)
        .unwrap_or(0)
        .max(latest)
}

#[must_use]
pub fn recent_peak_pct(readings: &[(i64, u64)], now_ms: i64) -> u64 {
    readings
        .iter()
        .filter(|(ts, _)| *ts <= now_ms && now_ms - *ts <= PINNED_WINDOW_MS)
        .map(|(_, pct)| *pct)
        .max()
        .unwrap_or(0)
}

/// The disk gate keeps this much free (10 GiB) on top of a job's own disk request, whatever the size of the disk.
pub const DISK_FLOOR: u64 = 10 << 30;

#[must_use]
pub fn disk_full(req: Weights, _cap: &Capacity, live: &Live) -> Option<String> {
    let need = u128::from(req.disk) + u128::from(DISK_FLOOR);
    (u128::from(live.disk_free) < need).then(|| {
        format!(
            "the disk is full: {} free, need {} (the request plus a 10G floor). Clean up and retry",
            crate::sizes::fmt_size(live.disk_free),
            crate::sizes::fmt_size(u64::try_from(need).unwrap_or(u64::MAX))
        )
    })
}

const RISING_MARGIN: f64 = 1.1;

#[must_use]
pub fn guard_block(cap: &Capacity, live: &Live) -> Option<(String, Block)> {
    let cores = f64::from(cap.cpu);
    let (soft, hard) = (LOAD_SOFT * cores, LOAD_HARD * cores);
    let cpu = live.cpu_pct.max(live.cpu_sustained_pct);
    let peak = live.cpu_pct.max(live.cpu_recent_peak_pct);
    if peak >= CPU_PINNED_PCT {
        return Some((
            format!(
                "cpu pinned: {peak}% busy in the last {} s",
                PINNED_WINDOW_MS / 1_000
            ),
            Block::Cpu,
        ));
    }
    let psi = live.cpu_pressure.filter(|p| *p >= CPU_PSI_PCT);
    let psi_note = psi.map_or_else(String::new, |p| format!(", cpu pressure {p}%"));
    if live.load1 >= LOAD_EXTREME * cores {
        return Some((
            format!(
                "1-minute load {:.1} >= {:.0} (6 x {} cores)",
                live.load1,
                LOAD_EXTREME * cores,
                cap.cpu
            ),
            Block::Load1,
        ));
    }
    let unconfirmed = live.cpu_pressure.is_none();
    if live.load1 >= hard && (unconfirmed || cpu >= LOAD_HARD_CPU_PCT || psi.is_some()) {
        return Some((
            format!(
                "1-minute load {:.1} >= {hard:.0} (4 x {} cores), cpu {cpu}% busy{psi_note}",
                live.load1, cap.cpu
            ),
            Block::Load1,
        ));
    }
    if live.mem_pressure && (cap.vram_is_ram || pressure_is_shortage(cap, live, 0)) {
        return Some((pressure_reason(cap, live), Block::Mem));
    }
    if live.load1 >= soft {
        if live.load1 > live.load5 * RISING_MARGIN && cpu >= LOAD_RISING_CPU_PCT {
            return Some((
                format!(
                    "1-minute load {:.1} >= {soft:.0} (2 x {} cores) and still rising (5-minute {:.1}), cpu {cpu}% busy",
                    live.load1, cap.cpu, live.load5
                ),
                Block::Load1,
            ));
        }
        if cpu >= LOAD_BUSY_CPU_PCT || psi.is_some() {
            return Some((
                format!(
                    "1-minute load {:.1} >= {soft:.0} (2 x {} cores) and cpu {cpu}% busy{psi_note}",
                    live.load1, cap.cpu
                ),
                Block::Load1,
            ));
        }
    }
    if let Some(avail) = live.mem_available {
        if live.mem_swapping && pressure_is_shortage(cap, live, 0) {
            return Some((swap_reason(cap, live), Block::Mem));
        }
        let total = cap.mem.max(1);
        let pct = avail.min(total) * 100 / total;
        if pct < MEM_HARD_FLOOR_PCT {
            return Some((
                format!("only {pct}% of RAM available < {MEM_HARD_FLOOR_PCT}%"),
                Block::Mem,
            ));
        }
        if live.mem_pressure_warn && pct < MEM_WARN_FLOOR_PCT {
            return Some((
                format!(
                    "memory pressure warn with only {pct}% of RAM available < {MEM_WARN_FLOOR_PCT}%"
                ),
                Block::Mem,
            ));
        }
        return None;
    }
    if live.mem_used_pct >= MEM_PCT {
        return Some((
            format!("memory {}% used >= {MEM_PCT}%", live.mem_used_pct),
            Block::Mem,
        ));
    }
    if live.mem_pressure_warn && live.mem_used_pct >= WARN_MEM_PCT {
        return Some((
            format!(
                "memory pressure warn with memory {}% used >= {WARN_MEM_PCT}%",
                live.mem_used_pct
            ),
            Block::Mem,
        ));
    }
    None
}

/// Whether the memory available is below the pressure floor (`MEM_PRESSURE_FLOOR_PCT` of RAM, or `ask` when larger).
/// Without a reading of available memory the pressure signal stands alone, as before.
fn pressure_is_shortage(cap: &Capacity, live: &Live, ask: u64) -> bool {
    let Some(avail) = live.mem_available else {
        return true;
    };
    avail < pressure_floor(cap, ask)
}

fn pressure_floor(cap: &Capacity, ask: u64) -> u64 {
    (cap.mem / 100 * MEM_PRESSURE_FLOOR_PCT).max(ask)
}

fn avail_pct(cap: &Capacity, live: &Live) -> u64 {
    live.mem_available
        .map_or(0, |a| a.min(cap.mem) * 100 / cap.mem.max(1))
}

fn pressure_reason(cap: &Capacity, live: &Live) -> String {
    if live.mem_available.is_some() && !cap.vram_is_ram {
        format!(
            "critical memory pressure with only {}% of RAM available < {MEM_PRESSURE_FLOOR_PCT}%",
            avail_pct(cap, live)
        )
    } else {
        "critical memory pressure".into()
    }
}

fn swap_reason(cap: &Capacity, live: &Live) -> String {
    format!(
        "memory is swapping in with only {}% of RAM available < {MEM_PRESSURE_FLOOR_PCT}%",
        avail_pct(cap, live)
    )
}

/// Which memory check produced a wait reason: `mem_pressure` (critical pressure with little memory available), `swap`
/// (swap-in with little memory available), `mem_floor` (the 3% and 15% floors, the used-percent fallback), `mem_warn`
/// (the warn-pressure stagger of sizeable starts) or `mem_room` (the room check against available memory, holds and
/// slack).
#[must_use]
pub fn mem_check(reason: &str) -> &'static str {
    if reason.starts_with("memory pressure warn: ") {
        "mem_warn"
    } else if reason.contains("critical") {
        "mem_pressure"
    } else if reason.contains("swapping") {
        "swap"
    } else if reason.contains("of RAM available <") || reason.contains("% used") {
        "mem_floor"
    } else {
        "mem_room"
    }
}

/// The label stored with a waiter: the block name, with memory split into its three checks.
#[must_use]
pub fn blocked_label(block: Block, reason: &str) -> String {
    if block == Block::Mem {
        mem_check(reason).to_string()
    } else {
        block.name().to_string()
    }
}

#[must_use]
pub fn sustained_level(samples: &[(u64, u64)]) -> u64 {
    let Some(&(last, _)) = samples.last() else {
        return 0;
    };
    let mean = |w: &[(u64, u64)]| {
        w.iter().map(|s| s.1).sum::<u64>() / u64::try_from(w.len().max(1)).unwrap_or(1)
    };
    if last < SUSTAINED_WINDOW_MS {
        return mean(samples);
    }
    let mut best = 0;
    let mut from = 0;
    for (i, &(at, _)) in samples.iter().enumerate() {
        while samples[from].0 + SUSTAINED_WINDOW_MS <= at {
            from += 1;
        }
        if at >= SUSTAINED_WINDOW_MS {
            best = best.max(mean(&samples[from..=i]));
        }
    }
    best
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pressure {
    Normal,
    Warn,
    Critical,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemSnapshot {
    pub total: u64,
    pub available: u64,
    pub pressure: Pressure,
    pub swapping: bool,
    pub hold_full: u64,
    pub hold_tail: u64,
    /// macOS: the memorystatus critical level is trusted on its own, without the `MemAvailable` floor (that is for Linux PSI).
    pub unified: bool,
    /// Sum of the asks of sizeable jobs whose memory is still ramping (cold jobs count as big).
    pub fresh_ask: u64,
    /// The time of this reading, and the start of the newest running job (for the express stagger).
    pub now_ms: i64,
    pub last_start_ms: Option<i64>,
}

/// Under warn an express start waits until this time when a job started less than `EXPRESS_STAGGER_MS` ago.
#[must_use]
pub fn express_wait_until(snap: &MemSnapshot) -> Option<i64> {
    if snap.pressure != Pressure::Warn {
        return None;
    }
    let until = snap.last_start_ms?.saturating_add(EXPRESS_STAGGER_MS);
    (until > snap.now_ms).then_some(until)
}

fn snap_room(snap: &MemSnapshot) -> u64 {
    let free = snap
        .available
        .saturating_sub(snap.total / 100 * MEM_SLACK_PCT)
        .saturating_sub(snap.hold_full);
    free.saturating_sub(snap.hold_tail.min(free / MEM_HELD_CAP.1 * MEM_HELD_CAP.0))
}

pub fn mem_admit(snap: &MemSnapshot, ask: u64, cold: bool) -> Result<(), String> {
    use crate::sizes::fmt_size;
    let raw_ask = ask;
    let ask = mem_reserve(ask, cold, snap.total);
    // Pressure and swap-in block only with the memory available below the floor (15% of RAM or this ask).
    let short = snap.available < (snap.total / 100 * MEM_PRESSURE_FLOOR_PCT).max(raw_ask);
    if snap.pressure == Pressure::Critical && (short || snap.unified) {
        return Err(format!(
            "critical memory pressure with only {} available, under the {MEM_PRESSURE_FLOOR_PCT}% floor or this ask",
            fmt_size(snap.available)
        ));
    }
    if snap.swapping && short {
        return Err(format!(
            "memory is swapping in with only {} available, under the {MEM_PRESSURE_FLOOR_PCT}% floor or this ask",
            fmt_size(snap.available)
        ));
    }
    // A cold job's ask is a default, not a measurement: it never takes the express lane.
    if ask <= MEM_FAST_MAX && !cold {
        let after_holds = snap
            .available
            .saturating_sub(snap.total / 100 * MEM_SLACK_PCT)
            .saturating_sub(snap.hold_full);
        let after_holds = after_holds.saturating_sub(
            snap.hold_tail
                .min(after_holds / MEM_HELD_CAP.1 * MEM_HELD_CAP.0),
        );
        if ask <= after_holds / MEM_FAST_DIV {
            if express_wait_until(snap).is_some() {
                return Err(format!(
                    "memory pressure warn: express start staggered, one per {} s",
                    EXPRESS_STAGGER_MS / 1_000
                ));
            }
            return Ok(());
        }
    }
    // Below the 15% floor under warn, `guard_block` already blocks every start, so only the stagger remains here.
    if snap.pressure == Pressure::Warn {
        let quarter = snap.available / MEM_BIG_DIV;
        let sizeable = cold || ask > snap.available / MEM_SIZEABLE_DIV;
        let eff = if cold { ask.max(quarter + 1) } else { ask };
        if sizeable && snap.fresh_ask > 0 && snap.fresh_ask.saturating_add(eff) > quarter {
            return Err(format!(
                "memory pressure warn: needs {}{}, and {} of sizeable jobs are still ramping; together over 1/{MEM_BIG_DIV} of the {} available",
                fmt_size(ask),
                if cold { " (no history)" } else { "" },
                fmt_size(snap.fresh_ask),
                fmt_size(snap.available)
            ));
        }
    }
    let room = snap_room(snap);
    if ask > room {
        return Err(format!(
            "mem: needs {}, {} available after running jobs' holds and {MEM_SLACK_PCT}% slack",
            fmt_size(ask),
            fmt_size(room)
        ));
    }
    Ok(())
}

#[must_use]
pub fn mem_snapshot(
    running: &[&Job],
    cap: &Capacity,
    live: &Live,
    now_ms: i64,
) -> Option<MemSnapshot> {
    let available = live.mem_available?;
    let (hold_full, hold_tail) = running.iter().fold((0u64, 0u64), |(full, tail), j| {
        let l = live_use(j, live).mem;
        match j.started_ms {
            Some(_) if !j.mem_declared => {
                let (f, d) = job_mem_hold(j, l, now_ms, cap.mem);
                (full + f, tail + d)
            }
            _ => (full + j.weights.mem.saturating_sub(l), tail),
        }
    });
    let pressure = if live.mem_pressure {
        Pressure::Critical
    } else if live.mem_pressure_warn {
        Pressure::Warn
    } else {
        Pressure::Normal
    };
    let quarter = available / MEM_BIG_DIV;
    let fresh_ask = running
        .iter()
        .filter(|j| {
            j.started_ms.is_some_and(|t| now_ms - t < mem_ramp_ms(j))
                && live_use(j, live).mem < j.weights.mem
        })
        .map(|j| {
            if is_cold(j) {
                j.weights.mem.max(quarter + 1)
            } else if j.weights.mem > available / MEM_SIZEABLE_DIV {
                j.weights.mem
            } else {
                0
            }
        })
        .fold(0u64, u64::saturating_add);
    Some(MemSnapshot {
        total: cap.mem,
        available,
        pressure,
        swapping: live.mem_swapping,
        hold_full,
        hold_tail,
        unified: cap.vram_is_ram,
        fresh_ask,
        now_ms,
        last_start_ms: running.iter().filter_map(|j| j.started_ms).max(),
    })
}

#[must_use]
pub fn mem_room(running: &[&Job], cap: &Capacity, live: &Live, now_ms: i64) -> u64 {
    let (held, pre_peak, tail) = running
        .iter()
        .fold((0u64, 0u64, 0u64), |(held, pre, tail), j| {
            let l = live_use(j, live).mem;
            match j.started_ms {
                Some(_) if !j.mem_declared => {
                    let (full, decaying) = job_mem_hold(j, l, now_ms, cap.mem);
                    (held + l, pre + full, tail + decaying)
                }
                _ => (held + l.max(j.weights.mem), pre, tail),
            }
        });
    let free = ceiling(cap)
        .mem
        .saturating_sub(live.non_heavy.mem)
        .saturating_sub(held)
        .saturating_sub(pre_peak);
    free.saturating_sub(tail.min(free / MEM_HELD_CAP.1 * MEM_HELD_CAP.0))
}

fn live_use(j: &Job, live: &Live) -> Usage {
    live.per_job
        .iter()
        .find(|(id, _)| *id == j.id)
        .map_or_else(Usage::default, |(_, u)| *u)
}

fn measured_pct(live: &Live) -> u64 {
    live.cpu_pct.max(live.cpu_sustained_pct)
}

#[must_use]
pub fn settle_window_ms(vm: bool, peak_at_ms: Option<u64>) -> i64 {
    let base = if vm {
        SETTLE_VM_MS
    } else if peak_at_ms.is_none() {
        SETTLE_COLD_MS
    } else {
        SETTLE_MS
    };
    let learned = peak_at_ms.map_or(0, |ms| i64::try_from(ms).unwrap_or(i64::MAX));
    base.max(learned).min(SETTLE_MAX_MS)
}

/// A job with no history and no declared memory: its ask is the cold default, not a measurement. So is a job whose
/// pooled runs may have used memory outside their process trees (`Job::mem_unseen`).
#[must_use]
pub fn is_cold(j: &Job) -> bool {
    j.mem_peak_at_ms.is_none() && j.mem_peak.is_none() && !j.mem_declared
}

/// How long a started job's memory is still ramping: its learned time to peak (at least the settle time), or a fixed
/// window without one; at most `SETTLE_MAX_MS`. It ends early once the job's RSS reaches its ask (`mem_snapshot`).
fn mem_ramp_ms(j: &Job) -> i64 {
    j.mem_peak_at_ms
        .map_or(MEM_RAMP_DEFAULT_MS, |ms| ms.max(settle_of(j)))
        .min(SETTLE_MAX_MS)
}

fn settle_of(j: &Job) -> i64 {
    j.settle_ms.unwrap_or(SETTLE_MS)
}

#[must_use]
pub fn typical_centi(j: &Job, cap: &Capacity) -> u64 {
    centi(
        j.typical_cpu
            .unwrap_or_else(|| cap.cpu.div_ceil(4))
            .min(j.weights.cpu)
            .min(cap.cpu),
    )
}

/// A job's cpu ceiling in hundredths of a core: its learned peak (measured history), and only without history its ask.
fn job_peak_centi(j: &Job, cap: &Capacity) -> u64 {
    j.cpu_peak
        .map_or_else(|| centi(j.weights.cpu), u64::from)
        .min(centi(cap.cpu))
}

/// What a job counts for in the peak gate: with measured history, the larger of what it uses now and what it typically
/// uses, never above its learned peak unless it really uses more; without history (no typical), its ask. The ask of a cold or inflated job is not
/// what it will use, and the machine's busy percent (`CPU_ADMIT_PCT`) still guards a burst.
fn job_gate_centi(j: &Job, cap: &Capacity, live: &Live) -> u64 {
    let ceiling = job_peak_centi(j, cap);
    // The typical is capped by the learned peak, but live use never is: a job recompiling past its history counts in full.
    j.typical_cpu.map_or(ceiling, |t| {
        centi(t).min(ceiling).max(live_use(j, live).cpu)
    })
}

fn peak_sum(running: &[&Job], cap: &Capacity, live: &Live, now_ms: i64) -> u64 {
    running
        .iter()
        .filter(|j| j.started_ms.is_none_or(|t| now_ms - t < SETTLE_MAX_MS))
        .map(|j| job_gate_centi(j, cap, live))
        .sum()
}

/// A job with measured history that is small and short: p90 wall within `SMALL_WALL_MS`, cpu peak within 2 cores, memory
/// peak within 1 GiB, and not a vm job (its settle window is the long one). History decides, never the ask.
#[must_use]
pub fn is_small_short(j: &Job) -> bool {
    j.wall_p90_ms.is_some_and(|w| w <= SMALL_WALL_MS)
        && j.cpu_peak.is_some_and(|c| c <= SMALL_CPU_CENTI)
        && j.mem_peak.is_some_and(|m| m <= SMALL_MEM)
        && j.settle_ms.is_none_or(|s| s < SETTLE_VM_MS)
}

/// The hard part of a job's settle window (always settling) and the soft part (settling until its cpu reaches typical).
fn settle_window(j: &Job) -> (i64, i64) {
    if is_small_short(j) {
        (SETTLE_SMALL_MS, settle_of(j).min(SETTLE_SMALL_MAX_MS))
    } else {
        (SETTLE_MS, settle_of(j))
    }
}

fn is_settling(j: &Job, cap: &Capacity, live: &Live, now_ms: i64) -> bool {
    let (hard, soft) = settle_window(j);
    j.started_ms.is_none_or(|t| {
        let age = now_ms - t;
        age < hard || (age < soft && live_use(j, live).cpu < typical_centi(j, cap).max(100))
    })
}

fn settling(running: &[&Job], cap: &Capacity, live: &Live, now_ms: i64) -> (u64, Option<i64>) {
    running
        .iter()
        .filter(|j| is_settling(j, cap, live, now_ms))
        .fold((0, None), |(cpu, first), j| {
            let size = job_peak_centi(j, cap);
            let window = settle_window(j).1.max(settle_window(j).0);
            let end = j.started_ms.map_or(now_ms + window, |t| t + window);
            (
                cpu + size.saturating_sub(live_use(j, live).cpu),
                Some(first.map_or(end, |f: i64| f.min(end))),
            )
        })
}

#[expect(clippy::too_many_lines, reason = "one gate per resource")]
fn blocker(
    want: &Job,
    running: &[&Job],
    cap: &Capacity,
    live: &Live,
    now_ms: i64,
) -> Option<Blocked> {
    let w = want.weights;
    if want.tiny && tiny_lane_open(want, running, cap, live, now_ms) {
        return tiny_blocker(want, running, cap, live, now_ms);
    }
    if !running.is_empty() {
        if !fits_reservations(w, running, cap, live, now_ms) {
            return Some(blocked("vram reservations full", false, Block::Vram));
        }
        if let Some(snap) = mem_snapshot(running, cap, live, now_ms) {
            let (ask, cold) = gate_ask(want, cap.mem);
            if let Err(reason) = mem_admit(&snap, ask, cold) {
                let mut b = blocked(reason, true, Block::Mem);
                if w.mem <= MEM_FAST_MAX && b.reason.contains("express start staggered") {
                    // A stagger is a short wait for the newest job to ramp, not a memory shortage.
                    b.block = Block::Ramp;
                    b.ramp_end_ms = express_wait_until(&snap);
                }
                return Some(b);
            }
        } else {
            let room = mem_room(running, cap, live, now_ms);
            if w.mem > room {
                return Some(blocked(
                    format!(
                        "mem: needs {}, {} free under {MEM_PCT}% of RAM after running jobs' holds",
                        crate::sizes::fmt_size(w.mem),
                        crate::sizes::fmt_size(room)
                    ),
                    true,
                    Block::Mem,
                ));
            }
        }
        let total = centi(cap.cpu);
        let peaks = peak_sum(running, cap, live, now_ms) + job_gate_centi(want, cap, live);
        let peak_cap = total * PEAK_SUM_CAP.0 / PEAK_SUM_CAP.1;
        if peaks > peak_cap {
            return Some(blocked(
                format!(
                    "cpu: running jobs' peaks with this one's are {} cores, over {} (2.5 x cores)",
                    cores(peaks),
                    cores(peak_cap)
                ),
                true,
                Block::CpuPeaks,
            ));
        }
        let pct = measured_pct(live);
        let start_pct = if is_small_short(want) {
            CEILING_PCT
        } else {
            CPU_ADMIT_PCT
        };
        if pct >= start_pct {
            return Some(blocked(
                format!("cpu: machine {pct}% busy, jobs start under {start_pct}%"),
                true,
                Block::CpuPct,
            ));
        }
        let busy = pct * total / 100;
        let typical = typical_centi(want, cap);
        let size_line = total * SIZE_PCT / 100;
        if busy + typical > size_line {
            return Some(blocked(
                format!(
                    "cpu: machine {} cores busy plus this job's typical {} is over {} ({SIZE_PCT}%)",
                    cores(busy),
                    cores(typical),
                    cores(size_line)
                ),
                true,
                Block::CpuSize,
            )
            .sized());
        }
        let (unshown, settled_at) = settling(running, cap, live, now_ms);
        if settled_at.is_none() && is_small_short(want) {
            // Small jobs count no typical use, so their peak must still fit under the ceiling.
            let peak_line = total * CEILING_PCT / 100;
            let need = busy + unshown + job_peak_centi(want, cap);
            if need > peak_line {
                return Some(blocked(
                    format!(
                        "cpu: {} cores busy plus this small job's peak is over {} ({CEILING_PCT}%)",
                        cores(need),
                        cores(peak_line)
                    ),
                    true,
                    Block::CpuPct,
                ));
            }
        }
        if let Some(at) = settled_at {
            let cpu_line = centi(cap.cpu) * start_pct / 100;
            let need = pct * centi(cap.cpu) / 100 + unshown + job_peak_centi(want, cap);
            if need > cpu_line {
                return Some(Blocked {
                    reason: format!(
                        "cpu: jobs that just started are settling; {} cores with theirs, {} under the {start_pct}% line",
                        cores(need),
                        cores(cpu_line)
                    ),
                    live: true,
                    block: Block::Ramp,
                    ramp_end_ms: Some(at),
                    by_size: false,
                });
            }
        }
    }
    guard_block(cap, live).map(|(why, block)| blocked(why, true, block))
}

/// The lane for a tiny job (short runs, small peaks; `history::is_tiny`). It skips the queue, the cpu peak gates and the
/// settle ramp, which exist to keep big jobs from stacking up, and is sized by its learned peaks, not the cold defaults.
/// What never learns still applies: `guard_block` (pinned cpu, load, critical pressure and swap-in with little memory
/// available, the memory floors), and the learned memory peak must fit the memory available beyond the slack.
/// The tiny lane is bounded: the running tiny jobs' learned cpu peaks stay within `cores / TINY_LANE_CPU_DIV`, and their
/// count within `cores / TINY_LANE_COUNT_DIV`. Past either cap a tiny job takes the normal path (queue, peak gates).
const TINY_LANE_CPU_DIV: u64 = 4;
const TINY_LANE_COUNT_DIV: u64 = 2;

/// Whether a running job still holds a tiny-lane slot. A job admitted through the lane leaves it once its wall time
/// passes `TINY_WALL_MS`: from then on it counts as a normal job (the peak gate and the memory holds weigh it by its live
/// use). A job that outgrows its learned cpu peak keeps its slot but weighs its live cpu there (`tiny_lane_open`).
fn in_tiny_lane(j: &Job, now_ms: i64) -> bool {
    j.tiny
        && j.started_ms.is_none_or(|started| {
            u64::try_from(now_ms - started).unwrap_or(0) <= crate::history::TINY_WALL_MS
        })
}

fn tiny_lane_open(want: &Job, running: &[&Job], cap: &Capacity, live: &Live, now_ms: i64) -> bool {
    if !want.tiny {
        return false;
    }
    let tiny: Vec<&&Job> = running.iter().filter(|j| in_tiny_lane(j, now_ms)).collect();
    // A tiny job running past its learned peak counts at its live cpu, so it closes the lane until it finishes.
    let peaks: u64 = tiny
        .iter()
        .map(|j| job_peak_centi(j, cap).max(live_use(j, live).cpu))
        .sum();
    let count = u64::try_from(tiny.len()).unwrap_or(u64::MAX);
    count < u64::from(cap.cpu) / TINY_LANE_COUNT_DIV
        && peaks + job_peak_centi(want, cap) <= centi(cap.cpu) / TINY_LANE_CPU_DIV
}

fn tiny_blocker(
    want: &Job,
    running: &[&Job],
    cap: &Capacity,
    live: &Live,
    now_ms: i64,
) -> Option<Blocked> {
    if let Some((why, block)) = guard_block(cap, live) {
        return Some(blocked(why, true, block));
    }
    if let Some(snap) = mem_snapshot(running, cap, live, now_ms) {
        let room = snap
            .available
            .saturating_sub(snap.total / 100 * MEM_SLACK_PCT);
        if want.weights.mem > room {
            return Some(blocked(
                format!(
                    "mem: tiny job needs {}, {} available after {MEM_SLACK_PCT}% slack",
                    crate::sizes::fmt_size(want.weights.mem),
                    crate::sizes::fmt_size(room)
                ),
                true,
                Block::Mem,
            ));
        }
    }
    None
}

fn predicted_start(
    head: &Job,
    running: &[&Job],
    cap: &Capacity,
    live: &Live,
    now_ms: i64,
) -> Option<i64> {
    let snap = mem_snapshot(running, cap, live, now_ms)?;
    let mut short = head.weights.mem.saturating_sub(snap_room(&snap));
    if short == 0 {
        return Some(now_ms);
    }
    let mut ends: Vec<(i64, u64)> = running
        .iter()
        .filter_map(|j| {
            let end = j.started_ms?.saturating_add(j.wall_p90_ms?);
            Some((end.max(now_ms), j.weights.mem))
        })
        .collect();
    ends.sort_unstable();
    for (end, mem) in ends {
        short = short.saturating_sub(mem);
        if short == 0 {
            return Some(end);
        }
    }
    None
}

/// Whether the head would fit its memory ask even with every running admit job finished: the room then is the
/// available memory plus those jobs' live use, less the slack. When it does not, programs outside admit hold the
/// memory, so holding the queue drains the machine without making room for it.
fn head_fits_when_empty(
    head: &Job,
    running: &[&Job],
    cap: &Capacity,
    live: &Live,
    now_ms: i64,
) -> bool {
    let freed: u64 = running.iter().map(|j| live_use(j, live).mem).sum();
    let after = Live {
        mem_available: live.mem_available.map(|a| a.saturating_add(freed)),
        ..live.clone()
    };
    mem_snapshot(&[], cap, &after, now_ms).is_none_or(|snap| head.weights.mem <= snap_room(&snap))
}

fn backfill(
    head: &Job,
    cand: &Job,
    running: &[&Job],
    cap: &Capacity,
    live: &Live,
    now_ms: i64,
) -> Result<String, String> {
    let starved = now_ms - head.enqueued_ms >= BACKFILL_STARVE_MS;
    // Rule 0 (aging-bounded): a head that outside programs keep from fitting even when admit is idle gains little from
    // a drained queue, so short followers go first until the head has waited 30 minutes. After that the queue drains
    // for it: with nothing running, a job always starts. `head_fits_when_empty` adds every running job's live use back
    // to the available memory, so it is true unless the programs outside admit alone leave too little room; on real
    // data that is rare, which keeps rule 0 mostly idle (it errs toward holding the queue).
    // The pass is bounded: only a follower whose expected run (its p90) ends by the head's 30 minute mark goes ahead;
    // one with no duration history counts as not fitting, so the head's wait never grows by a long follower.
    if !starved && !head_fits_when_empty(head, running, cap, live, now_ms) {
        let bound = head.enqueued_ms.saturating_add(BACKFILL_STARVE_MS);
        if cand
            .wall_p90_ms
            .is_some_and(|p90| now_ms.saturating_add(p90) <= bound)
        {
            return Ok(format!(
                "passed {}: it would not fit even with every admit job finished (programs outside admit hold the memory), and this one ends before the head's {} min mark",
                head.id,
                BACKFILL_STARVE_MS / 60_000
            ));
        }
    }
    let by_time = if starved {
        Err(format!(
            "the head waited over {} min",
            BACKFILL_STARVE_MS / 60_000
        ))
    } else if let Some(p90) = cand.wall_p90_ms {
        match predicted_start(head, running, cap, live, now_ms) {
            Some(start) if now_ms.saturating_add(p90) <= start => Ok(()),
            Some(_) => Err("it would end after the head can start".to_string()),
            None => Err("the head's start is not predictable".to_string()),
        }
    } else {
        Err("no duration history".to_string())
    };
    if by_time.is_ok() {
        return Ok(format!(
            "backfilled ahead of {}: ends before it can start",
            head.id
        ));
    }
    // Exact: the room once every job older than the head has finished (its live use is back in `available`, its
    // holds gone), through the same snapshot and room function normal admission uses. Only the earlier backfills
    // (younger running jobs) still hold memory then, and the head must fit beside the candidate.
    let is_older = |j: &&Job| (j.enqueued_ms, &j.id) <= (head.enqueued_ms, &head.id);
    let younger: Vec<&Job> = running.iter().copied().filter(|j| !is_older(j)).collect();
    let freed: u64 = running
        .iter()
        .filter(|j| is_older(j))
        .map(|j| live_use(j, live).mem)
        .sum();
    let after = Live {
        mem_available: live.mem_available.map(|a| a.saturating_add(freed)),
        ..live.clone()
    };
    let need = cand.weights.mem.saturating_add(head.weights.mem);
    let Some(snap) = mem_snapshot(&younger, cap, &after, now_ms) else {
        return Err(format!(
            "backfill denied: {}, and memory is not known",
            by_time.err().unwrap_or_default()
        ));
    };
    let room = snap_room(&snap);
    if need <= room {
        return Ok(format!(
            "backfilled ahead of {}: small enough that it never blocks it",
            head.id
        ));
    }
    Err(format!(
        "backfill denied: {}, and with the head's ask and the younger jobs running it needs {} of the {} that is free once the older jobs end",
        by_time.err().unwrap_or_default(),
        crate::sizes::fmt_size(need),
        crate::sizes::fmt_size(room)
    ))
}

#[cfg(test)]
#[must_use]
pub fn evaluate(job: &Job, jobs: &[Job], cap: &Capacity, live: &Live, now_ms: i64) -> Decision {
    evaluate_noted(job, jobs, cap, live, now_ms).0
}

#[must_use]
pub fn evaluate_noted(
    job: &Job,
    jobs: &[Job],
    cap: &Capacity,
    live: &Live,
    now_ms: i64,
) -> (Decision, Option<String>) {
    let mut notes: Vec<String> = Vec::new();
    let d = decide_queue(job, jobs, cap, live, now_ms, &mut notes);
    let note = (d == Decision::Start && !notes.is_empty()).then(|| notes.join("; "));
    (d, note)
}

/// Whether `head` waits only because running jobs hold memory back: with those holds taken away its memory check
/// passes and no safety floor (`guard_block`) blocks. The real free memory and the floors are not touched.
fn blocked_by_holds_only(
    head: &Job,
    running: &[&Job],
    cap: &Capacity,
    live: &Live,
    now_ms: i64,
) -> bool {
    if guard_block(cap, live).is_some() {
        return false;
    }
    let Some(mut snap) = mem_snapshot(running, cap, live, now_ms) else {
        return false;
    };
    snap.hold_full = 0;
    snap.hold_tail = 0;
    let (ask, cold) = gate_ask(head, cap.mem);
    mem_admit(&snap, ask, cold).is_ok()
}

fn decide_queue(
    job: &Job,
    jobs: &[Job],
    cap: &Capacity,
    live: &Live,
    now_ms: i64,
    notes: &mut Vec<String>,
) -> Decision {
    if let Some(why) = disk_full(job.weights, cap, live) {
        return Decision::Fail(why);
    }
    let running: Vec<&Job> = jobs.iter().filter(|j| j.state == State::Running).collect();
    // A waiter that is stopped (Ctrl-Z) cannot start, so it never holds back the ones behind it. Nor does one with a lower
    // `Job::v`: it decides by its own rules, which may block it while these would start it, so waiting behind it would
    // idle the machine until it starts by its own rules.
    let mut older: Vec<&Job> = jobs
        .iter()
        .filter(|j| {
            j.state == State::Queued
                && j.v >= JOB_VERSION
                && j.id != job.id
                && !live.stopped.contains(&j.id)
                && (j.enqueued_ms, &j.id) < (job.enqueued_ms, &job.id)
        })
        .collect();
    older.sort_by(|a, b| (a.enqueued_ms, &a.id).cmp(&(b.enqueued_ms, &b.id)));
    // A tiny job never queues behind the others; its own checks (`tiny_blocker`) are the guards alone.
    let running_refs: &[&Job] = &running;
    if tiny_lane_open(job, running_refs, cap, live, now_ms) {
        older.clear();
    }
    for o in older {
        match blocker(o, &running, cap, live, now_ms) {
            None => {
                return Decision::Wait {
                    reason: format!("queued behind {}, which can start now", o.id),
                    live: true,
                    block: Block::Queue,
                    ramp_end_ms: None,
                };
            }
            Some(b) if b.block == Block::Ramp => {
                return Decision::Wait {
                    reason: format!(
                        "queued behind {}, which starts once the new jobs settle",
                        o.id
                    ),
                    live: true,
                    block: Block::Queue,
                    ramp_end_ms: b.ramp_end_ms,
                };
            }
            // A head blocked only by other jobs' memory holds (it would fit the real free memory and pass every floor)
            // does not hold the queue: followers decide by their own checks, which count those holds. Until the head
            // has waited the starvation bound; after that the queue drains for it as before.
            Some(b)
                if b.block == Block::Mem
                    && !b.by_size
                    && now_ms - o.enqueued_ms < BACKFILL_STARVE_MS
                    && blocked_by_holds_only(o, &running, cap, live, now_ms) => {}
            Some(b)
                if (b.by_size || matches!(b.block, Block::Mem | Block::Vram))
                    && now_ms - o.enqueued_ms >= QUEUE_PASS_MS =>
            {
                let mut denied = String::new();
                if b.block == Block::Mem && !b.by_size {
                    match backfill(o, job, &running, cap, live, now_ms) {
                        Ok(note) => {
                            notes.push(note);
                            continue;
                        }
                        Err(why) => denied = format!("; {why}"),
                    }
                }
                return wait(
                    format!(
                        "queued behind {} (waited over {} min for {})",
                        o.id,
                        QUEUE_PASS_MS / 60_000,
                        if b.by_size {
                            "room for its size"
                        } else {
                            b.block.name()
                        }
                    ) + &denied,
                    Block::Queue,
                );
            }
            Some(_) => {}
        }
    }
    match blocker(job, &running, cap, live, now_ms) {
        Some(b) => Decision::Wait {
            reason: b.reason,
            live: b.live,
            block: b.block,
            ramp_end_ms: b.ramp_end_ms,
        },
        None => Decision::Start,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const G: u64 = 1 << 30;

    fn cap() -> Capacity {
        Capacity {
            cpu: 10,
            mem: 100 * G,
            vram: 0,
            disk_total: 1000 * G,
            vram_is_ram: false,
        }
    }
    fn calm() -> Live {
        Live {
            load1: 0.5,
            mem_used_pct: 10,
            disk_free: 900 * G,
            ..Live::default()
        }
    }
    fn job(id: &str, cpu: u32, mem_g: u64, state: State, enq: i64) -> Job {
        Job {
            id: id.into(),
            pid: 1,
            start_time: 0,
            weights: Weights {
                cpu,
                mem: mem_g * G,
                vram: 0,
                disk: 0,
            },
            cmd: vec!["x".into()],
            cwd: "/".into(),
            state,
            enqueued_ms: enq,
            started_ms: None,
            blocked_by: None,
            mem_declared: false,
            mem_peak_at_ms: None,
            mem_peak: None,
            vram_declared: false,
            v: JOB_VERSION,
            settle_ms: None,
            typical_cpu: Some(cpu),
            wall_p90_ms: None,
            cpu_peak: None,
            tiny: false,
            mem_unseen: false,
        }
    }
    fn waits(d: &Decision) -> bool {
        matches!(d, Decision::Wait { .. })
    }

    #[test]
    fn alone_always_runs() {
        let me = job("a", 10, 100, State::Queued, 0);
        let busy = Live {
            non_heavy: Usage {
                cpu: 900,
                mem: 90 * G,
                vram: 0,
            },
            ..calm()
        };
        assert_eq!(
            evaluate(&me, std::slice::from_ref(&me), &cap(), &busy, 0),
            Decision::Start
        );
    }

    #[test]
    fn ninety_percent_vram_reservation_ceiling() {
        let c = Capacity {
            vram: 100 * G,
            ..cap()
        };
        let with_vram = |id: &str, g: u64, state| {
            let j = job(id, 1, 1, state, 0);
            Job {
                weights: Weights {
                    vram: g * G,
                    ..j.weights
                },
                ..j
            }
        };
        let run = with_vram("r", 50, State::Running);
        let fits = with_vram("a", 40, State::Queued);
        let over = with_vram("b", 41, State::Queued);
        assert_eq!(
            evaluate(&fits, &[run.clone(), fits.clone()], &c, &calm(), 2),
            Decision::Start
        );
        let d = evaluate(&over, &[run, over.clone()], &c, &calm(), 2);
        assert!(
            matches!(
                d,
                Decision::Wait {
                    live: false,
                    block: Block::Vram,
                    ..
                }
            ),
            "{d:?}"
        );
    }

    #[test]
    fn declared_reservations_over_the_ceiling_admit_when_measured_use_is_low() {
        let c = cap();
        let live = Live {
            mem_used_pct: 43,
            non_heavy: Usage {
                cpu: 0,
                mem: 20 * G,
                vram: 0,
            },
            per_job: vec![
                (
                    "r1".into(),
                    Usage {
                        cpu: 100,
                        mem: 12 * G,
                        vram: 0,
                    },
                ),
                (
                    "r2".into(),
                    Usage {
                        cpu: 100,
                        mem: 11 * G,
                        vram: 0,
                    },
                ),
            ],
            ..calm()
        };
        let old = |id: &str| Job {
            started_ms: Some(0),
            mem_peak_at_ms: Some(1_000), // has history: a cold job would hold its reserve until it exits
            ..job(id, 2, 44, State::Running, 0)
        };
        let me = job("w", 2, 20, State::Queued, 1);
        let jobs = [old("r1"), old("r2"), me.clone()];
        assert_eq!(
            evaluate(&me, &jobs, &c, &live, 100_000),
            Decision::Start,
            "reservations 88G + 20G > 90G, measured 43G"
        );
        let d = evaluate(&me, &jobs, &c, &live, 1_000);
        assert!(
            matches!(
                d,
                Decision::Wait {
                    block: Block::Mem,
                    live: true,
                    ..
                }
            ),
            "{d:?}"
        );
        let full = Live {
            non_heavy: Usage {
                cpu: 0,
                mem: 60 * G,
                vram: 0,
            },
            ..live.clone()
        };
        let d = evaluate(&me, &jobs, &c, &full, 100_000);
        assert!(
            matches!(
                d,
                Decision::Wait {
                    block: Block::Mem,
                    live: true,
                    ..
                }
            ),
            "{d:?}"
        );
    }

    fn snap(available_g: u64) -> MemSnapshot {
        MemSnapshot {
            total: 64 * G,
            available: available_g * G,
            pressure: Pressure::Normal,
            swapping: false,
            hold_full: 0,
            hold_tail: 0,
            unified: false,
            fresh_ask: 0,
            now_ms: 100_000,
            last_start_ms: None,
        }
    }

    #[test]
    fn a_small_ask_never_waits_on_memory_at_normal_pressure() {
        let held = MemSnapshot {
            hold_full: G,
            hold_tail: G,
            ..snap(10)
        };
        assert_eq!(mem_admit(&held, G / 8, false), Ok(()));
        let all = MemSnapshot {
            hold_full: 40 * G,
            ..snap(10)
        };
        assert!(mem_admit(&all, G / 8, false).is_err());
    }

    #[test]
    fn the_fast_path_is_capped_at_two_gib_and_counts_holds() {
        assert_eq!(mem_admit(&snap(24), G, false), Ok(()));
        let big = snap(24);
        assert_eq!(mem_admit(&big, 6 * G, false), Ok(()), "fits the room check");
        let held = MemSnapshot {
            hold_full: 2 * G,
            ..snap(24)
        };
        assert_eq!(mem_admit(&held, G, false), Ok(()));
        let heavy = MemSnapshot {
            hold_full: 23 * G + G / 2,
            ..snap(24)
        };
        assert!(mem_admit(&heavy, G, false).is_err(), "1G > 0.5G/4");
        let tight = MemSnapshot {
            hold_full: 6 * G,
            ..snap(20)
        };
        assert_eq!(
            mem_admit(&tight, 3 * G / 2, false),
            Ok(()),
            "1.5G <= 7.6G/4"
        );
        let tight = MemSnapshot {
            hold_full: 4 * G,
            ..snap(20)
        };
        assert_eq!(
            mem_admit(&tight, 2 * G, false),
            Ok(()),
            "2G is the cap and 9.6G/4 allows it"
        );
    }

    #[test]
    fn the_express_lane_runs_under_warn_but_never_under_critical_or_swapping() {
        // 15G available, 4G of sizeable jobs still ramping: a 1.9G ask is sizeable (> 15G/8), and the warn stagger
        // (4G + 1.9G over a quarter of 15G) refuses it. The express lane skips that stagger.
        let warn = MemSnapshot {
            pressure: Pressure::Warn,
            fresh_ask: 4 * G,
            ..snap(15)
        };
        assert_eq!(mem_admit(&warn, 19 * G / 10, false), Ok(()));
        assert!(
            mem_admit(&warn, 19 * G / 10, true).is_err(),
            "a cold ask is a default, not a measurement"
        );
        let e = mem_admit(&warn, 3 * G, false).unwrap_err();
        assert_eq!(mem_check(&e), "mem_warn", "over the cap: {e}");
        let crit = MemSnapshot {
            pressure: Pressure::Critical,
            available: 5 * G,
            ..warn
        };
        assert!(mem_admit(&crit, G / 8, false).is_err());
        let swap = MemSnapshot {
            swapping: true,
            available: 5 * G,
            ..warn
        };
        assert!(mem_admit(&swap, G / 8, false).is_err());
        let holds = MemSnapshot {
            hold_full: 10 * G,
            ..warn
        };
        assert!(
            mem_admit(&holds, 19 * G / 10, false).is_err(),
            "still within a quarter of what is left after holds"
        );
    }

    #[test]
    fn express_starts_under_warn_go_one_per_two_seconds() {
        let warn = MemSnapshot {
            pressure: Pressure::Warn,
            last_start_ms: Some(99_500),
            ..snap(40)
        };
        let e = mem_admit(&warn, G, false).unwrap_err();
        assert_eq!(mem_check(&e), "mem_warn", "{e}");
        assert_eq!(express_wait_until(&warn), Some(101_500));
        let later = MemSnapshot {
            now_ms: 101_500,
            ..warn
        };
        assert_eq!(mem_admit(&later, G, false), Ok(()));
        assert_eq!(express_wait_until(&later), None);
        let normal = MemSnapshot {
            pressure: Pressure::Normal,
            ..warn
        };
        assert_eq!(mem_admit(&normal, G, false), Ok(()), "no stagger at normal");
    }

    #[test]
    fn a_staggered_express_waiter_wakes_when_the_stagger_ends() {
        let c = mac();
        let mut live = calm();
        live.mem_available = Some(40 * G);
        live.mem_pressure_warn = true;
        let mut running = started("r", 1, 99_500);
        running.weights.mem = G;
        running.mem_peak_at_ms = Some(1_000);
        let mut me = job("me", 1, 1, State::Queued, 99_900);
        me.mem_peak_at_ms = Some(1_000);
        let d = evaluate(&me, &[running.clone(), me.clone()], &c, &live, 100_000);
        let Decision::Wait {
            block: Block::Ramp,
            ramp_end_ms: Some(end),
            ..
        } = d
        else {
            panic!("{d:?}");
        };
        assert_eq!(end, 101_500);
        let d = evaluate(&me, &[running, me.clone()], &c, &live, 101_500);
        assert!(
            !matches!(
                d,
                Decision::Wait {
                    block: Block::Mem,
                    ..
                }
            ),
            "{d:?}"
        );
    }

    #[test]
    fn five_six_gib_jobs_on_24_gib_do_not_all_start() {
        let mut admitted = 0u64;
        let mut waited = 0;
        for _ in 0..5 {
            let s = MemSnapshot {
                hold_full: admitted * 6 * G,
                ..snap(24)
            };
            if mem_admit(&s, 6 * G, false).is_ok() {
                admitted += 1;
            } else {
                waited += 1;
            }
        }
        assert_eq!((admitted, waited), (2, 3), "17.6G room after the 10% slack");
    }

    #[test]
    fn a_big_ask_must_fit_the_available_memory_after_holds_and_slack() {
        assert_eq!(mem_admit(&snap(14), 7 * G, false), Ok(()));
        assert!(mem_admit(&snap(14), 8 * G, false).is_err());
        let held = MemSnapshot {
            hold_full: 5 * G,
            ..snap(14)
        };
        assert!(mem_admit(&held, 3 * G, false).is_err(), "3G > 2.6G room");
        let tails = MemSnapshot {
            hold_tail: 50 * G,
            ..snap(14)
        };
        assert_eq!(
            mem_admit(&snap(14), 3 * G, false),
            Ok(()),
            "7.6G room without tails"
        );
        assert!(
            mem_admit(&tails, 3 * G, false).is_err(),
            "room is 1/4 of 7.6G with them"
        );
    }

    #[test]
    fn pressure_and_swapping_still_block() {
        let crit = MemSnapshot {
            pressure: Pressure::Critical,
            ..snap(5)
        };
        let e = mem_admit(&crit, 1, false).unwrap_err();
        assert_eq!(mem_check(&e), "mem_pressure", "{e}");
        let swap = MemSnapshot {
            swapping: true,
            ..snap(5)
        };
        let e = mem_admit(&swap, 1, false).unwrap_err();
        assert_eq!(mem_check(&e), "swap", "{e}");
        let warn = MemSnapshot {
            pressure: Pressure::Warn,
            ..snap(40)
        };
        assert_eq!(mem_admit(&warn, 4 * G, false), Ok(()));
        assert_eq!(
            mem_admit(&warn, 5 * G, false),
            Ok(()),
            "warn above the 15% floor is not a tenth cap"
        );
    }

    #[test]
    fn warn_has_no_tenth_cap_and_the_floor_label_is_mem_floor() {
        let live = Live {
            mem_available: Some(9 * G),
            mem_pressure_warn: true,
            ..calm()
        };
        let (reason, block) = guard_block(&mac(), &live).expect("blocked under the 15% floor");
        assert_eq!(block, Block::Mem);
        assert_eq!(mem_check(&reason), "mem_floor", "{reason}");
        let above = MemSnapshot {
            pressure: Pressure::Warn,
            ..snap(20)
        };
        assert_eq!(mem_admit(&above, 4 * G, false), Ok(()));
        assert_eq!(mem_admit(&above, 9 * G, false), Ok(()));
        let e = mem_admit(&above, 14 * G, false).unwrap_err();
        assert_eq!(mem_check(&e), "mem_room", "{e}");
    }

    fn warn(fresh_ask: u64) -> MemSnapshot {
        MemSnapshot {
            pressure: Pressure::Warn,
            fresh_ask,
            ..snap(40)
        }
    }

    #[test]
    fn under_warn_sizeable_starts_are_staggered_by_their_summed_asks() {
        let e = mem_admit(&warn(9 * G), 9 * G, false).unwrap_err();
        assert_eq!(mem_check(&e), "mem_warn", "{e}");
        assert_eq!(mem_admit(&warn(0), 9 * G, false), Ok(()), "nothing ramping");
        assert_eq!(
            mem_admit(&warn(9 * G), 4 * G, false),
            Ok(()),
            "under 1/8 of 40G is not sizeable"
        );
        assert_eq!(
            mem_admit(&warn(4 * G), 5 * G, false),
            Ok(()),
            "9G is within a quarter of 40G"
        );
        assert!(mem_admit(&warn(4 * G), 7 * G, false).is_err());
        let normal = MemSnapshot {
            pressure: Pressure::Normal,
            ..warn(9 * G)
        };
        assert_eq!(
            mem_admit(&normal, 9 * G, false),
            Ok(()),
            "stagger is warn only"
        );
    }

    #[test]
    fn a_cold_start_counts_as_big_for_the_stagger() {
        let e = mem_admit(&warn(6 * G), 2 * G, true).unwrap_err();
        assert_eq!(mem_check(&e), "mem_warn", "{e}");
        assert_eq!(
            mem_admit(&warn(6 * G), 2 * G, false),
            Ok(()),
            "a learned 2G ask is small"
        );
        assert_eq!(mem_admit(&warn(0), 2 * G, true), Ok(()), "alone it starts");
    }

    #[test]
    fn the_stagger_sees_fresh_jobs_until_their_memory_has_ramped() {
        let cap = cap();
        let live = |rss: u64| Live {
            mem_available: Some(40 * G),
            mem_pressure_warn: true,
            per_job: vec![(
                "a".into(),
                Usage {
                    cpu: 0,
                    mem: rss,
                    vram: 0,
                },
            )],
            ..Live::default()
        };
        let mut j = job("a", 4, 10, State::Running, 0);
        j.mem_peak_at_ms = Some(30_000);
        j.started_ms = Some(1_000);
        let at = |ms: i64, rss: u64| {
            mem_snapshot(&[&j], &cap, &live(rss), 1_000 + ms)
                .unwrap()
                .fresh_ask
        };
        assert_eq!(at(SETTLE_MS, 0), 10 * G, "lasts past the CPU settle time");
        assert_eq!(at(29_999, 0), 10 * G, "learned time to peak");
        assert_eq!(at(30_000, 0), 0);
        assert_eq!(at(5_000, 10 * G), 0, "RSS reached the ask");
        let mut c = job("a", 4, 10, State::Running, 0);
        c.started_ms = Some(1_000);
        let cold_at = |ms: i64| {
            mem_snapshot(&[&c], &cap, &live(0), 1_000 + ms)
                .unwrap()
                .fresh_ask
        };
        assert_eq!(cold_at(59_999), 10 * G + 1, "no history: fixed 60 s window");
        assert_eq!(cold_at(60_000), 0);
        let mut cold_small = job("a", 4, 2, State::Running, 0);
        cold_small.started_ms = Some(1_000);
        let s = mem_snapshot(&[&cold_small], &cap, &live(0), 2_000).unwrap();
        assert_eq!(
            s.fresh_ask,
            40 * G / MEM_BIG_DIV + 1,
            "a cold job counts as big"
        );
        let mut small = job("a", 4, 1, State::Running, 0);
        small.mem_peak_at_ms = Some(5_000);
        small.started_ms = Some(1_000);
        assert_eq!(
            mem_snapshot(&[&small], &cap, &live(0), 2_000)
                .unwrap()
                .fresh_ask,
            0
        );
    }

    #[test]
    fn a_herd_of_big_asks_under_warn_starts_one_at_a_time() {
        let learned = |id: &str, enq: i64| Job {
            mem_peak_at_ms: Some(30_000),
            mem_peak: None,
            typical_cpu: Some(1),
            ..job(id, 1, 9, State::Queued, enq)
        };
        let mut jobs: Vec<Job> = (0..3).map(|i| learned(&format!("m{i}"), i)).collect();
        let live = Live {
            mem_available: Some(60 * G),
            mem_pressure_warn: true,
            ..calm()
        };
        let mut starts = Vec::new();
        for now in (0..200_000).step_by(1_000) {
            for i in 0..jobs.len() {
                if jobs[i].state == State::Queued
                    && evaluate(&jobs[i], &jobs, &mac(), &live, now) == Decision::Start
                {
                    jobs[i].state = State::Running;
                    jobs[i].started_ms = Some(now);
                    starts.push(now);
                }
            }
        }
        assert_eq!(starts.len(), 3, "{starts:?}");
        assert!(
            starts.windows(2).all(|w| w[1] - w[0] >= 30_000),
            "{starts:?}"
        );
    }

    #[test]
    fn blocked_labels_split_memory_into_three_checks() {
        for r in [
            "only 2% of RAM available < 3%",
            "memory pressure warn with only 10% of RAM available < 15%",
            "memory 96% used >= 90%",
            "memory pressure warn with memory 90% used >= 85%",
        ] {
            assert_eq!(mem_check(r), "mem_floor", "{r}");
        }
        assert_eq!(
            mem_check("mem: needs 4.0G, 1.0G available after running jobs' holds and 5% slack"),
            "mem_room"
        );
        assert_eq!(
            mem_check("mem: needs 4.0G, 1.0G free under 90% of RAM after running jobs' holds"),
            "mem_room"
        );
        assert_eq!(mem_check("critical memory pressure"), "mem_pressure");
        assert_eq!(
            mem_check("critical memory pressure with only 5% of RAM available < 15%"),
            "mem_pressure"
        );
        assert_eq!(
            mem_check("memory is swapping in with only 5% of RAM available < 15%"),
            "swap"
        );
        assert_eq!(blocked_label(Block::Cpu, "x"), "cpu");
        assert_eq!(blocked_label(Block::CpuPeaks, "x"), "cpu_peaks");
        assert_eq!(blocked_label(Block::Mem, "memory is swapping in"), "swap");
    }

    #[test]
    fn the_guard_uses_available_memory_when_known() {
        let cap = Capacity {
            mem: 64 * G,
            ..cap()
        };
        let live = |avail_g: u64| Live {
            mem_available: Some(avail_g * G),
            mem_used_pct: 99,
            ..calm()
        };
        assert_eq!(guard_block(&cap, &live(10)), None);
        assert!(guard_block(&cap, &live(1)).is_some(), "under 3% of RAM");
        let warn = Live {
            mem_pressure_warn: true,
            ..live(6)
        };
        assert!(
            guard_block(&cap, &warn).is_some(),
            "warn under 15% available"
        );
        assert_eq!(
            guard_block(
                &cap,
                &Live {
                    mem_pressure_warn: true,
                    ..live(20)
                }
            ),
            None
        );
        let swap = Live {
            mem_swapping: true,
            ..live(5)
        };
        let (why, block) = guard_block(&cap, &swap).unwrap();
        assert_eq!((mem_check(&why), block), ("swap", Block::Mem));
    }

    #[test]
    fn pressure_and_swap_in_block_only_with_little_memory_available() {
        // WSL2: a guest with a big page cache reports PSI while most of its RAM is available (#42).
        let cap = Capacity {
            mem: 64 * G,
            ..cap()
        };
        let crit = |avail_g: u64| Live {
            mem_available: Some(avail_g * G),
            mem_pressure: true,
            mem_pressure_warn: true,
            mem_swapping: true,
            ..calm()
        };
        assert_eq!(guard_block(&cap, &crit(58)), None, "90% available");
        assert_eq!(guard_block(&cap, &crit(10)), None, "15.6% available");
        let (why, block) = guard_block(&cap, &crit(8)).unwrap();
        assert_eq!(block, Block::Mem);
        assert_eq!(mem_check(&why), "mem_pressure", "{why}");
        let swap_only = Live {
            mem_pressure: false,
            mem_pressure_warn: false,
            ..crit(8)
        };
        let (why, _) = guard_block(&cap, &swap_only).unwrap();
        assert_eq!(mem_check(&why), "swap", "{why}");
        // The same through the admission check, where the job's own ask raises the floor.
        let snap = |avail_g: u64| MemSnapshot {
            pressure: Pressure::Critical,
            swapping: true,
            ..snap(avail_g)
        };
        assert_eq!(mem_admit(&snap(40), G, false), Ok(()));
        assert!(mem_admit(&snap(40), 41 * G, false).is_err());
        assert!(mem_admit(&snap(5), G, false).is_err());
    }

    #[test]
    fn a_waiter_waits_beside_a_running_job_that_holds_everything() {
        let mut run = job("r", 1, 60, State::Running, 0);
        run.started_ms = Some(0);
        run.mem_declared = true;
        let live = Live {
            mem_available: Some(10 * G),
            ..calm()
        };
        let small = job("w", 1, 1, State::Queued, 1);
        assert!(blocker(&small, &[&run], &cap(), &live, 1_000).is_some());
    }

    #[test]
    fn mem_unmet_is_held_to_the_learned_peak_then_decays() {
        let unmet = |at: i64, declared, peak| mem_unmet(10 * G, 3 * G, at, declared, peak);
        assert_eq!(
            mem_unmet(10 * G, 12 * G, 0, false, None),
            0,
            "live use over the reservation leaves nothing unmet"
        );
        assert_eq!(unmet(SETTLE_MS, false, Some(90_000)), 7 * G);
        assert_eq!(unmet(90_000, false, Some(90_000)), 7 * G);
        assert_eq!(
            unmet(90_000 + MEM_DECAY_MS / 2, false, Some(90_000)),
            7 * G / 2
        );
        assert_eq!(unmet(90_000 + MEM_DECAY_MS, false, Some(90_000)), 0);
        assert_eq!(unmet(SETTLE_MS, false, Some(2_000)), 7 * G);
        assert_eq!(unmet(MEM_FALLBACK_HOLD_MS, false, None), 7 * G);
        assert_eq!(unmet(MEM_FALLBACK_HOLD_MS + MEM_DECAY_MS, false, None), 0);
        assert_eq!(unmet(10_000_000, true, None), 7 * G);
    }

    fn big_mac() -> Capacity {
        Capacity {
            cpu: 16,
            mem: 64 * G,
            vram: 0,
            disk_total: 1000 * G,
            vram_is_ram: false,
        }
    }

    fn admitted_of_twelve(declared: bool, now: impl Fn(usize) -> i64) -> usize {
        let cap = big_mac();
        let mut running: Vec<Job> = vec![];
        for i in 0..12_i64 {
            let w = Job {
                mem_declared: declared,
                mem_peak_at_ms: Some(120_000),
                mem_peak: None,
                ..job(&format!("w{i:02}"), 1, 12, State::Queued, i)
            };
            let live = Live {
                non_heavy: Usage {
                    cpu: 0,
                    mem: 10 * G,
                    vram: 0,
                },
                per_job: running
                    .iter()
                    .map(|j: &Job| {
                        (
                            j.id.clone(),
                            Usage {
                                cpu: 50,
                                mem: G,
                                vram: 0,
                            },
                        )
                    })
                    .collect(),
                ..calm()
            };
            let mut all = running.clone();
            all.push(w.clone());
            if evaluate(&w, &all, &cap, &live, now(usize::try_from(i).unwrap_or(0)))
                == Decision::Start
            {
                running.push(Job {
                    state: State::Running,
                    started_ms: Some(0),
                    ..w
                });
            }
        }
        running.len()
    }

    #[test]
    fn twelve_late_peaking_jobs_do_not_all_start_on_a_64g_mac() {
        assert_eq!(admitted_of_twelve(false, |_| 30_000), 3);
        assert_eq!(admitted_of_twelve(false, |_| 180_000), 12);
        assert_eq!(admitted_of_twelve(true, |_| 3_600_000), 3);
    }

    #[test]
    fn the_free_memory_cap_binds_only_the_decaying_tail_not_the_hold_before_the_peak() {
        let cap = big_mac();
        let live = Live {
            non_heavy: Usage {
                cpu: 0,
                mem: 10 * G,
                vram: 0,
            },
            per_job: vec![(
                "r".into(),
                Usage {
                    cpu: 50,
                    mem: 0,
                    vram: 0,
                },
            )],
            ..calm()
        };
        let r = Job {
            started_ms: Some(0),
            mem_peak_at_ms: Some(120_000),
            mem_peak: Some(40 * G),
            ..job("r", 1, 40, State::Running, 0)
        };
        let usable = ceiling(&cap).mem;
        let at = |ms| mem_room(&[&r], &cap, &live, ms);
        assert_eq!(at(30_000), usable - 50 * G);
        assert_eq!(at(120_000), usable - 50 * G);
        assert_eq!(at(150_000), usable - 30 * G);
        let big = Job {
            weights: Weights {
                mem: 80 * G,
                ..r.weights
            },
            mem_peak: Some(80 * G),
            ..r.clone()
        };
        let free = usable - 10 * G;
        let tail = 80 * G / 2;
        assert!(tail > free / 4 * 3);
        assert_eq!(mem_room(&[&big], &cap, &live, 150_000), free - free / 4 * 3);
    }

    #[test]
    fn a_job_with_history_holds_its_learned_peak_not_its_ask() {
        // Asks 14G (p90 and headroom), really peaks at 8G, 1G in use now.
        let hold = |at: i64| mem_hold_split(14 * G, G, at, Some(8 * G), Some(300_000), 60_000);
        assert_eq!(
            hold(SETTLE_MS),
            (7 * G, 0),
            "peak minus live, not ask minus live"
        );
        assert_eq!(hold(300_000), (7 * G, 0));
        assert_eq!(hold(300_000 + MEM_DECAY_MS), (0, 0));
        // Live use over the learned peak leaves nothing to hold.
        assert_eq!(
            mem_hold_split(14 * G, 9 * G, 100_000, Some(8 * G), Some(300_000), 60_000),
            (0, 0)
        );
        // A learned peak above the ask never holds more than the ask.
        assert_eq!(
            mem_hold_split(4 * G, G, 100_000, Some(8 * G), Some(300_000), 60_000),
            (3 * G, 0)
        );
        // Through the snapshot the room counts only the learned peak.
        let run = Job {
            started_ms: Some(0),
            mem_peak_at_ms: Some(300_000),
            mem_peak: Some(8 * G),
            ..job("r", 1, 14, State::Running, 0)
        };
        let live = Live {
            mem_available: Some(50 * G),
            per_job: vec![(
                "r".into(),
                Usage {
                    cpu: 100,
                    mem: G,
                    vram: 0,
                },
            )],
            ..calm()
        };
        let snap = mem_snapshot(&[&run], &cap(), &live, 100_000).unwrap();
        assert_eq!(snap.hold_full, 7 * G);
    }

    #[test]
    fn a_job_without_history_holds_its_ask_only_through_the_ramp_window() {
        let hold = |at: i64, ramp: i64| mem_hold_split(10 * G, G, at, None, None, ramp);
        assert_eq!(hold(30_000, 60_000), (9 * G, 0));
        assert_eq!(hold(60_001, 60_000), (0, 0), "no hold after the ramp");
        assert_eq!(
            hold(70_000, 600_000),
            (0, 0),
            "the ramp window is at most 60 s"
        );
        let cold = Job {
            started_ms: Some(0),
            ..job("c", 1, 10, State::Running, 0)
        };
        let live = Live {
            mem_available: Some(50 * G),
            ..calm()
        };
        assert_eq!(
            mem_snapshot(&[&cold], &cap(), &live, 30_000)
                .unwrap()
                .hold_full,
            mem_reserve(10 * G, true, cap().mem),
            "a cold job reserves at least a quarter of the machine"
        );
        let snap = mem_snapshot(&[&cold], &cap(), &live, 600_000).unwrap();
        assert_eq!(
            snap.hold_full,
            mem_reserve(10 * G, true, cap().mem),
            "a fully cold job holds until it exits, however long it runs"
        );
        let reached = Live {
            per_job: vec![(
                "c".into(),
                Usage {
                    cpu: 0,
                    mem: 12 * G,
                    vram: 0,
                },
            )],
            ..live
        };
        let snap = mem_snapshot(&[&cold], &cap(), &reached, 600_000).unwrap();
        assert_eq!(
            snap.hold_full, 0,
            "released once live use reaches the reserve"
        );
    }

    /// A running job with a 14G ask and an 8G learned peak (7G still held), a 44G head, and 50G really available.
    fn hold_only_head(avail_g: u64, warn: bool) -> (Live, Vec<Job>) {
        let run = Job {
            started_ms: Some(0),
            mem_peak_at_ms: Some(900_000),
            mem_peak: Some(8 * G),
            ..job("r", 1, 14, State::Running, -1)
        };
        let head = job("h", 1, 44, State::Queued, 0);
        let live = Live {
            mem_available: Some(avail_g * G),
            mem_pressure_warn: warn,
            per_job: vec![(
                "r".into(),
                Usage {
                    cpu: 100,
                    mem: G,
                    vram: 0,
                },
            )],
            ..calm()
        };
        (live, vec![run, head])
    }

    #[test]
    fn a_follower_is_not_queued_behind_a_head_blocked_only_by_holds() {
        let (live, mut jobs) = hold_only_head(55, false);
        let now = 10 * 60_000;
        let running: Vec<&Job> = jobs.iter().filter(|j| j.state == State::Running).collect();
        let head_block = blocker(&jobs[1], &running, &cap(), &live, now).unwrap();
        assert_eq!(head_block.block, Block::Mem, "the holds block the head");
        assert!(blocked_by_holds_only(
            &jobs[1],
            &running,
            &cap(),
            &live,
            now
        ));
        let f = job("f", 1, 2, State::Queued, 1);
        jobs.push(f.clone());
        let d = evaluate(&f, &jobs, &cap(), &live, now);
        assert_eq!(d, Decision::Start, "fits by real memory and by the holds");
        // A follower too big for the holds still waits, by its own check.
        let big = job("b", 1, 40, State::Queued, 2);
        jobs.push(big.clone());
        assert!(waits(&evaluate(&big, &jobs, &cap(), &live, now)));
        // After the starvation bound the queue drains for the head again.
        let d = evaluate(&f, &jobs, &cap(), &live, BACKFILL_STARVE_MS + 1);
        assert!(waits(&d), "{d:?}");
    }

    #[test]
    fn the_floors_still_block_when_the_holds_are_not_the_reason() {
        // 2% of RAM available: the hard floor blocks, so the head is not "held only by holds" and followers queue.
        let (live, mut jobs) = hold_only_head(2, false);
        let now = 10 * 60_000;
        let running: Vec<&Job> = jobs.iter().filter(|j| j.state == State::Running).collect();
        assert!(!blocked_by_holds_only(
            &jobs[1],
            &running,
            &cap(),
            &live,
            now
        ));
        let f = job("f", 1, 1, State::Queued, 1);
        jobs.push(f.clone());
        assert!(waits(&evaluate(&f, &jobs, &cap(), &live, now)));
        // Warn pressure with 10% available is under the 15% floor.
        let (live, mut jobs) = hold_only_head(10, true);
        let running: Vec<&Job> = jobs.iter().filter(|j| j.state == State::Running).collect();
        assert!(!blocked_by_holds_only(
            &jobs[1],
            &running,
            &cap(),
            &live,
            now
        ));
        jobs.push(f.clone());
        assert!(waits(&evaluate(&f, &jobs, &cap(), &live, now)));
        // Real free memory short of the head's ask is not hold-only either.
        let (live, jobs) = hold_only_head(40, false);
        let running: Vec<&Job> = jobs.iter().filter(|j| j.state == State::Running).collect();
        assert!(!blocked_by_holds_only(
            &jobs[1],
            &running,
            &cap(),
            &live,
            now
        ));
    }

    #[test]
    fn a_declared_mem_is_held_for_the_whole_run() {
        let cap = big_mac();
        let live = Live {
            per_job: vec![(
                "r".into(),
                Usage {
                    cpu: 100,
                    mem: 2 * G,
                    vram: 0,
                },
            )],
            ..calm()
        };
        let me = job("w", 1, 30, State::Queued, 1);
        let held = |declared: bool, now: i64| {
            let r = Job {
                started_ms: Some(0),
                mem_declared: declared,
                mem_peak_at_ms: Some(5_000),
                mem_peak: None,
                ..job("r", 1, 40, State::Running, 0)
            };
            evaluate(&me, &[r, me.clone()], &cap, &live, now)
        };
        assert!(
            matches!(
                held(true, 3_600_000),
                Decision::Wait {
                    block: Block::Mem,
                    ..
                }
            ),
            "{:?}",
            held(true, 3_600_000)
        );
        assert_eq!(held(false, 3_600_000), Decision::Start);
    }

    #[test]
    fn headroom_math_with_fake_non_heavy_usage() {
        let run = job("r", 2, 10, State::Running, 0);
        let live = Live {
            non_heavy: Usage {
                cpu: 200,
                mem: 30 * G,
                vram: 0,
            },
            per_job: vec![(
                "r".into(),
                Usage {
                    cpu: 300,
                    mem: 20 * G,
                    vram: 0,
                },
            )],
            ..calm()
        };
        let room = mem_room(&[&run], &cap(), &live, 100_000);
        assert_eq!(room, 90 * G - 30 * G - 20 * G);
        let edge = job("e", 4, 40, State::Queued, 1);
        assert_eq!(
            evaluate(&edge, &[run.clone(), edge.clone()], &cap(), &live, 2),
            Decision::Start
        );
        let over = job("o", 5, 41, State::Queued, 1);
        let d = evaluate(&over, &[run.clone(), over.clone()], &cap(), &live, 2);
        assert!(matches!(d, Decision::Wait { live: true, .. }), "{d:?}");
        let idle = Live {
            per_job: vec![("r".into(), Usage::default())],
            non_heavy: Usage::default(),
            ..calm()
        };
        let run = Job {
            started_ms: Some(0),
            ..run
        };
        assert_eq!(
            mem_room(&[&run], &cap(), &idle, 200_000),
            90 * G - mem_reserve(10 * G, true, cap().mem),
            "a cold job holds its reserve minutes in too, until it exits"
        );
        let learned = Job {
            mem_peak_at_ms: Some(1_000),
            ..run.clone()
        };
        assert_eq!(mem_room(&[&learned], &cap(), &idle, 200_000), 90 * G);
        assert_eq!(
            mem_room(&[&run], &cap(), &idle, 1_000),
            90 * G - mem_reserve(10 * G, true, cap().mem),
            "a cold job holds at least a quarter of the machine through its ramp"
        );
    }

    #[test]
    fn non_heavy_is_machine_minus_admit_trees() {
        let machine = Usage {
            cpu: 800,
            mem: 50 * G,
            vram: 2 * G,
        };
        let trees = Usage {
            cpu: 600,
            mem: 20 * G,
            vram: 5 * G,
        };
        assert_eq!(
            non_heavy(machine, trees),
            Usage {
                cpu: 200,
                mem: 30 * G,
                vram: 0
            }
        );
    }

    #[test]
    fn smoother_is_fast_to_rise_and_slow_to_fall() {
        let mut s = Smoother::default();
        let low = Usage {
            cpu: 100,
            mem: 2 * G,
            vram: 0,
        };
        let hi = Usage {
            cpu: 900,
            mem: 12 * G,
            vram: 0,
        };
        assert_eq!(s.push(low), low);
        assert_eq!(s.push(low), low);
        assert_eq!(s.push(hi), hi, "a rise is not averaged away");
        assert_eq!(
            s.push(low),
            Usage {
                cpu: 366,
                mem: 16 * G / 3,
                vram: 0
            },
            "a fall is released slowly"
        );
        assert_eq!(
            s.push(low),
            Usage {
                cpu: 366,
                mem: 16 * G / 3,
                vram: 0
            }
        );
        for _ in 0..SMOOTH_WINDOW {
            s.push(Usage::default());
        }
        assert_eq!(
            s.push(Usage::default()),
            Usage::default(),
            "old peaks age out"
        );
    }

    #[test]
    fn a_fresh_waiter_sees_a_jump_at_once() {
        let mut s = Smoother::default();
        let hot = Usage {
            cpu: 1500,
            mem: 30 * G,
            vram: 0,
        };
        assert_eq!(s.push(hot), hot);
    }

    #[test]
    fn many_tiny_jobs_run_together() {
        let mut all: Vec<Job> = (0..50)
            .map(|i| job(&format!("r{i:02}"), 0, 0, State::Running, 0))
            .collect();
        let me = job("a", 0, 0, State::Queued, 1);
        all.push(me.clone());
        assert_eq!(
            evaluate(&me, &all, &cap(), &calm(), 2),
            Decision::Start,
            "no cap on the number of jobs"
        );
    }

    #[test]
    fn guards_veto() {
        let me = job("a", 1, 1, State::Queued, 0);
        let one = std::slice::from_ref(&me);
        let busy = Live {
            load1: 21.0,
            load5: 22.0,
            cpu_pct: 95,
            ..calm()
        };
        assert!(matches!(
            evaluate(&me, one, &cap(), &busy, 0),
            Decision::Wait {
                live: true,
                block: Block::Load1,
                ..
            }
        ));
        let calm_1m = Live {
            load1: 19.0,
            load5: 5.0,
            cpu_pct: 95,
            ..calm()
        };
        assert_eq!(
            evaluate(&me, one, &cap(), &calm_1m, 0),
            Decision::Start,
            "macOS load reads high: 2 x cores"
        );
        let io_bound = Live {
            load1: 35.0,
            load5: 36.0,
            cpu_pct: 40,
            ..calm()
        };
        assert_eq!(
            evaluate(&me, one, &cap(), &io_bound, 0),
            Decision::Start,
            "high, falling load with a calm CPU is threads waiting on I/O"
        );
        let runaway = Live {
            load1: 40.0,
            cpu_pct: 50,
            ..calm()
        };
        assert!(
            matches!(
                evaluate(&me, one, &cap(), &runaway, 0),
                Decision::Wait {
                    block: Block::Load1,
                    ..
                }
            ),
            "4 x cores blocks with the CPU half busy"
        );
        let io_storm = Live {
            cpu_pct: 10,
            cpu_pressure: Some(0),
            ..runaway.clone()
        };
        assert_eq!(
            evaluate(&me, one, &cap(), &io_storm, 0),
            Decision::Start,
            "0.4.8: 4 x cores at 10% CPU with PSI showing no CPU pressure is I/O wait"
        );
        let no_psi = Live {
            cpu_pressure: None,
            ..io_storm
        };
        assert!(
            waits(&evaluate(&me, one, &cap(), &no_psi, 0)),
            "without PSI (macOS) 4 x cores blocks whatever the CPU says"
        );
        let mem = Live {
            mem_used_pct: 95,
            ..calm()
        };
        let run = job("r", 1, 1, State::Running, 0);
        assert!(waits(&evaluate(&me, &[run, me.clone()], &cap(), &mem, 0)));
        assert!(waits(&evaluate(&me, one, &cap(), &mem, 0)), "even alone");
        let thrash = Live {
            mem_used_pct: 97,
            mem_pressure_warn: true,
            ..calm()
        };
        let big = job("b", 1, 8, State::Queued, 0);
        assert!(waits(&evaluate(
            &big,
            std::slice::from_ref(&big),
            &cap(),
            &thrash,
            0
        )));
    }

    #[test]
    fn rising_load_blocks_at_two_times_cores_but_falling_load_admits() {
        let me = job("a", 1, 1, State::Queued, 0);
        let one = std::slice::from_ref(&me);
        let rising = Live {
            load1: 30.0,
            load5: 22.0,
            cpu_pct: 80,
            ..calm()
        };
        let d = evaluate(&me, one, &cap(), &rising, 0);
        assert!(
            matches!(&d, Decision::Wait { block: Block::Load1, live: true, reason, .. } if reason.contains("rising")),
            "{d:?}"
        );
        let rising_io = Live {
            cpu_pct: 30,
            ..rising.clone()
        };
        assert_eq!(evaluate(&me, one, &cap(), &rising_io, 0), Decision::Start);
        let falling = Live {
            load1: 30.0,
            load5: 38.0,
            cpu_pct: 30,
            ..calm()
        };
        assert_eq!(
            evaluate(&me, one, &cap(), &falling, 0),
            Decision::Start,
            "falling and CPU under 90%"
        );
        let level = Live {
            load1: 30.0,
            load5: 30.0,
            cpu_pct: 30,
            ..calm()
        };
        assert_eq!(
            evaluate(&me, one, &cap(), &level, 0),
            Decision::Start,
            "load1 <= load5 is not rising"
        );
        let jitter = Live {
            load1: 31.5,
            load5: 30.0,
            cpu_pct: 30,
            ..calm()
        };
        assert_eq!(
            evaluate(&me, one, &cap(), &jitter, 0),
            Decision::Start,
            "load1 = load5 x 1.05 is jitter, not rising"
        );
        let falling_busy = Live {
            cpu_pct: 92,
            ..falling.clone()
        };
        assert!(waits(&evaluate(&me, one, &cap(), &falling_busy, 0)));
        let ramping_up = Live {
            load1: 15.0,
            load5: 5.0,
            cpu_pct: 30,
            ..calm()
        };
        assert_eq!(evaluate(&me, one, &cap(), &ramping_up, 0), Decision::Start);
        let hard = Live {
            load1: 41.0,
            load5: 80.0,
            cpu_pct: 55,
            ..calm()
        };
        assert!(waits(&evaluate(&me, one, &cap(), &hard, 0)));
    }

    #[test]
    fn memory_pressure_blocks() {
        let me = job("a", 1, 1, State::Queued, 0);
        let one = std::slice::from_ref(&me);
        let pressured = Live {
            mem_pressure: true,
            ..calm()
        };
        assert!(matches!(
            evaluate(&me, one, &cap(), &pressured, 0),
            Decision::Wait {
                block: Block::Mem,
                live: true,
                ..
            }
        ));
        assert_eq!(evaluate(&me, one, &cap(), &calm(), 0), Decision::Start);
    }

    #[test]
    fn disk_guard() {
        let mut me = job("a", 1, 1, State::Queued, 0);
        me.weights.disk = 500 * G;
        let low = Live {
            disk_free: 505 * G,
            ..calm()
        };
        assert!(
            matches!(evaluate(&me, std::slice::from_ref(&me), &cap(), &low, 0), Decision::Fail(m) if m.contains("disk is full"))
        );
        let ok = Live {
            disk_free: 520 * G,
            ..calm()
        };
        assert_eq!(
            evaluate(&me, std::slice::from_ref(&me), &cap(), &ok, 0),
            Decision::Start
        );
    }

    #[test]
    fn disk_floor_is_fixed_10g_not_a_tenth_of_the_disk() {
        let mut me = job("a", 1, 1, State::Queued, 0);
        me.weights.disk = 5 * G;
        let roomy = Live {
            disk_free: 20 * G,
            ..calm()
        };
        assert_eq!(
            evaluate(&me, std::slice::from_ref(&me), &cap(), &roomy, 0),
            Decision::Start,
            "20G free, 5G asked: 15G needed on a 1000G disk"
        );
        let tight = Live {
            disk_free: 12 * G,
            ..calm()
        };
        assert!(
            matches!(evaluate(&me, std::slice::from_ref(&me), &cap(), &tight, 0), Decision::Fail(m) if m.contains("disk is full") && m.contains("10G floor")),
            "12G free, 5G asked: 15G needed"
        );
    }

    #[test]
    fn stopped_waiter_file_does_not_block_the_next_waiter() {
        let run = job("r", 1, 50, State::Running, 0);
        let head = job("h", 1, 30, State::Queued, 1);
        let next = job("n", 1, 40, State::Queued, 2);
        let t = 3 + QUEUE_PASS_MS;
        assert!(waits(&evaluate(
            &next,
            &[run.clone(), head.clone(), next.clone()],
            &cap(),
            &calm(),
            t
        )));
        let stopped = Job {
            state: State::Stopped,
            ..head
        };
        assert_eq!(
            evaluate(&next, &[run, stopped, next.clone()], &cap(), &calm(), t),
            Decision::Start
        );
    }

    #[test]
    fn stopped_head_does_not_block_the_next_waiter() {
        let run = job("r", 1, 50, State::Running, 0);
        let head = job("h", 1, 30, State::Queued, 1);
        let next = job("n", 1, 40, State::Queued, 2);
        let all = [run, head, next.clone()];
        assert!(
            waits(&evaluate(&next, &all, &cap(), &calm(), 3 + QUEUE_PASS_MS)),
            "a live head that fits goes first"
        );
        let live = Live {
            stopped: vec!["h".into()],
            ..calm()
        };
        assert_eq!(
            evaluate(&next, &all, &cap(), &live, 3 + QUEUE_PASS_MS),
            Decision::Start
        );
    }

    fn mac() -> Capacity {
        Capacity {
            cpu: 16,
            mem: 64 * G,
            vram: 0,
            disk_total: 1000 * G,
            vram_is_ram: true,
        }
    }

    #[test]
    fn a_lagging_five_minute_load_never_blocks_an_idle_machine() {
        let me = job("a", 4, 4, State::Queued, 0);
        let live = Live {
            load1: 22.6,
            load5: 34.2,
            cpu_pct: 12,
            mem_used_pct: 46,
            non_heavy: Usage {
                cpu: 192,
                mem: 29 * G,
                vram: 0,
            },
            ..calm()
        };
        assert_eq!(
            evaluate(&me, std::slice::from_ref(&me), &mac(), &live, 0),
            Decision::Start
        );
        let run = Job {
            started_ms: Some(0),
            ..job("r", 4, 4, State::Running, 0)
        };
        let live = Live {
            load1: 21.3,
            load5: 32.9,
            cpu_pct: 16,
            per_job: vec![(
                "r".into(),
                Usage {
                    cpu: 100,
                    mem: 2 * G,
                    vram: 0,
                },
            )],
            non_heavy: Usage {
                cpu: 156,
                mem: 24 * G,
                vram: 0,
            },
            ..live
        };
        assert_eq!(
            evaluate(&me, &[run, me.clone()], &mac(), &live, 100_000),
            Decision::Start
        );
    }

    #[test]
    fn rising_load_with_idle_cpu_is_io_wait_not_overload() {
        let me = job("a", 4, 4, State::Queued, 0);
        let one = std::slice::from_ref(&me);
        for (load1, load5, cpu_pct) in [(57.85, 24.18, 26), (53.44, 24.32, 28), (46.16, 25.83, 16)]
        {
            let live = Live {
                load1,
                load5,
                cpu_pct,
                mem_used_pct: 36,
                non_heavy: Usage {
                    cpu: cpu_pct * 16,
                    mem: 23 * G,
                    vram: 0,
                },
                ..calm()
            };
            assert_eq!(
                evaluate(&me, one, &mac(), &live, 0),
                Decision::Start,
                "load1 {load1} cpu {cpu_pct}%"
            );
            let busy = Live {
                cpu_pct: 80,
                ..live.clone()
            };
            assert!(
                matches!(
                    evaluate(&me, one, &mac(), &busy, 0),
                    Decision::Wait {
                        block: Block::Load1,
                        ..
                    }
                ),
                "load1 {load1} busy"
            );
        }
        let hard = Live {
            load1: 64.0,
            load5: 24.0,
            cpu_pct: 16,
            ..calm()
        };
        assert!(matches!(
            evaluate(&me, one, &mac(), &hard, 0),
            Decision::Wait {
                block: Block::Load1,
                ..
            }
        ));
        let hard = Live {
            cpu_pressure: Some(0),
            ..hard
        };
        assert_eq!(evaluate(&me, one, &mac(), &hard, 0), Decision::Start);
        let hard = Live {
            cpu_pressure: Some(30),
            ..hard
        };
        assert!(matches!(
            evaluate(&me, one, &mac(), &hard, 0),
            Decision::Wait {
                block: Block::Load1,
                ..
            }
        ));
        let pressured = Live {
            load1: 50.0,
            load5: 24.0,
            cpu_pct: 16,
            mem_pressure: true,
            ..calm()
        };
        assert!(matches!(
            evaluate(&me, one, &mac(), &pressured, 0),
            Decision::Wait {
                block: Block::Mem,
                ..
            }
        ));
    }

    #[test]
    fn nothing_starts_while_the_cpu_reads_pinned() {
        let me = job("a", 1, 0, State::Queued, 0);
        let dip = Live {
            cpu_pct: 40,
            cpu_sustained_pct: 70,
            cpu_recent_peak_pct: CPU_PINNED_PCT,
            ..calm()
        };
        assert!(matches!(
            evaluate(&me, std::slice::from_ref(&me), &mac(), &dip, 0),
            Decision::Wait {
                block: Block::Cpu,
                ..
            }
        ));
        let calm_again = Live {
            cpu_recent_peak_pct: CPU_PINNED_PCT - 1,
            ..dip
        };
        assert_eq!(
            evaluate(&me, std::slice::from_ref(&me), &mac(), &calm_again, 0),
            Decision::Start
        );
        assert_eq!(
            recent_peak_pct(&[(0, 100), (5_000, 60), (12_000, 50)], 12_000),
            60,
            "only the last 10 s count"
        );
        assert_eq!(recent_peak_pct(&[], 0), 0);
    }

    #[test]
    fn a_saturated_machine_still_blocks() {
        let me = job("a", 4, 4, State::Queued, 0);
        let live = Live {
            load1: 55.3,
            load5: 39.6,
            cpu_pct: 100,
            ..calm()
        };
        assert!(matches!(
            evaluate(&me, std::slice::from_ref(&me), &mac(), &live, 0),
            Decision::Wait {
                block: Block::Cpu,
                ..
            }
        ));
        let loaded = Live {
            cpu_pct: 90,
            ..live
        };
        assert!(matches!(
            evaluate(&me, std::slice::from_ref(&me), &mac(), &loaded, 0),
            Decision::Wait {
                block: Block::Load1,
                ..
            }
        ));
        let storm = Live {
            load1: 120.0,
            cpu_pct: 5,
            ..calm()
        };
        assert!(matches!(
            evaluate(&me, std::slice::from_ref(&me), &mac(), &storm, 0),
            Decision::Wait {
                block: Block::Load1,
                ..
            }
        ));
    }

    #[test]
    fn clamp_to_machine_and_fold_vram() {
        let c = cap();
        let w = c.clamp(Weights {
            cpu: 64,
            mem: 999 * G,
            vram: 5 * G,
            disk: 9999 * G,
        });
        assert_eq!(
            w,
            Weights {
                cpu: 10,
                mem: 100 * G,
                vram: 0,
                disk: 1000 * G
            }
        );
        let mac = Capacity {
            vram_is_ram: true,
            ..c
        };
        assert_eq!(
            mac.clamp(Weights {
                cpu: 1,
                mem: 4 * G,
                vram: 2 * G,
                disk: 0
            })
            .mem,
            6 * G
        );
    }

    #[test]
    fn sustained_cpu_rises_at_once_and_falls_slowly() {
        assert_eq!(sustained_pct(70, &[], 0), 70, "no readings: the latest");
        assert_eq!(
            sustained_pct(10, &[(0, 10), (90_000, 100)], 5_000),
            10,
            "a reading from the future (clock skew) is dropped"
        );
        assert_eq!(
            sustained_pct(100, &[(0, 40), (5_000, 40)], 5_000),
            100,
            "a rise counts at once"
        );
        assert_eq!(
            sustained_pct(40, &[(0, 100), (10_000, 100), (20_000, 40)], 20_000),
            80,
            "a fall is averaged"
        );
        assert_eq!(
            sustained_pct(40, &[(0, 100), (25_000, 40)], 25_000),
            40,
            "readings over 20 s old are dropped"
        );
    }

    #[test]
    fn a_burst_that_ended_releases_the_sustained_cpu_within_seconds_at_two_second_readings() {
        let mut readings: Vec<(i64, u64)> = (0..5).map(|i| (i * 2_000, 100)).collect();
        let at =
            |readings: &[(i64, u64)], now: i64, latest: u64| sustained_pct(latest, readings, now);
        assert!(at(&readings, 8_000, 100) >= CPU_ADMIT_PCT, "busy: blocked");
        let mut admitted = None;
        for now in (10..=30).step_by(2).map(|s| s * 1_000) {
            readings.push((now, 50));
            if at(&readings, now, 50) < CPU_ADMIT_PCT {
                admitted = Some(now);
                break;
            }
        }
        assert_eq!(admitted, Some(12_000));
    }

    #[test]
    fn sustained_overload_is_blocked_by_the_two_times_cores_rule() {
        let c = mac();
        let over = Live {
            load1: 49.0,
            load5: 60.0,
            cpu_pct: 96,
            cpu_sustained_pct: 97,
            ..calm()
        };
        let (why, block) = guard_block(&c, &over).unwrap();
        assert_eq!(block, Block::Load1);
        assert!(
            why.contains("2 x 16 cores") && why.contains("cpu 97% busy"),
            "{why}"
        );
        let me = job("a", 1, 1, State::Queued, 0);
        assert!(waits(&evaluate(
            &me,
            std::slice::from_ref(&me),
            &c,
            &over,
            0
        )));
        let io = Live {
            cpu_pct: 30,
            cpu_sustained_pct: 30,
            ..over
        };
        assert_eq!(guard_block(&c, &io), None);
    }

    #[test]
    fn warn_pressure_blocks_only_with_memory_nearly_used_up() {
        let me = job("a", 1, 1, State::Queued, 1);
        let run = Job {
            started_ms: Some(0),
            ..job("r", 1, 1, State::Running, 0)
        };
        let both = [run, me.clone()];
        let warn = |mem_used_pct| Live {
            mem_pressure_warn: true,
            mem_used_pct,
            ..calm()
        };
        assert_eq!(
            evaluate(&me, &both, &cap(), &warn(84), 100_000),
            Decision::Start
        );
        assert!(matches!(
            evaluate(&me, &both, &cap(), &warn(85), 100_000),
            Decision::Wait {
                block: Block::Mem,
                ..
            }
        ));
        let used = |mem_used_pct| Live {
            mem_used_pct,
            ..calm()
        };
        assert_eq!(
            evaluate(&me, &both, &cap(), &used(89), 100_000),
            Decision::Start
        );
        assert!(waits(&evaluate(&me, &both, &cap(), &used(90), 100_000)));
    }

    #[test]
    fn a_lone_job_is_held_by_the_memory_and_runaway_guards_but_not_by_warn_alone() {
        let me = job("a", 16, 8, State::Queued, 0);
        let one = std::slice::from_ref(&me);
        let c = mac();
        let warn = Live {
            mem_used_pct: 49,
            mem_pressure_warn: true,
            cpu_pct: 27,
            ..calm()
        };
        assert_eq!(evaluate(&me, one, &c, &warn, 0), Decision::Start);
        for warn_on in [false, true] {
            let full = Live {
                mem_used_pct: 97,
                mem_pressure_warn: warn_on,
                ..calm()
            };
            assert!(matches!(
                evaluate(&me, one, &c, &full, 0),
                Decision::Wait {
                    block: Block::Mem,
                    ..
                }
            ));
        }
        let critical = Live {
            mem_pressure: true,
            ..warn.clone()
        };
        assert!(waits(&evaluate(&me, one, &c, &critical, 0)));
        let runaway = Live {
            load1: 64.0,
            load5: 30.0,
            cpu_pct: 55,
            ..warn
        };
        assert!(matches!(
            evaluate(&me, one, &c, &runaway, 0),
            Decision::Wait {
                block: Block::Load1,
                ..
            }
        ));
    }

    #[test]
    fn a_blocked_waiter_says_why_with_the_numbers() {
        let run = Job {
            started_ms: Some(0),
            ..job("r", 1, 1, State::Running, 0)
        };
        let me = job("w", 2, 1, State::Queued, 1);
        let busy = Live {
            cpu_pct: 90,
            ..calm()
        };
        let Decision::Wait { reason, block, .. } =
            evaluate(&me, &[run, me.clone()], &cap(), &busy, 60_000)
        else {
            panic!()
        };
        assert_eq!(reason, "cpu: machine 90% busy, jobs start under 88%");
        assert_eq!(block, Block::CpuPct);
    }

    #[test]
    fn a_high_load_blocks_only_when_the_cpu_or_cpu_pressure_confirms_it() {
        let c = Capacity { cpu: 16, ..cap() };
        let me = job("a", 1, 1, State::Queued, 0);
        let one = std::slice::from_ref(&me);
        let rig = Live {
            load1: 35.4,
            load5: 30.0,
            cpu_pct: 15,
            cpu_pressure: Some(0),
            ..calm()
        };
        assert_eq!(evaluate(&me, one, &c, &rig, 0), Decision::Start);
        let storm = Live {
            load1: 70.0,
            load5: 60.0,
            ..rig.clone()
        };
        assert_eq!(evaluate(&me, one, &c, &storm, 0), Decision::Start);
        for confirmed in [
            Live {
                cpu_pressure: Some(CPU_PSI_PCT),
                ..storm.clone()
            },
            Live {
                cpu_pct: LOAD_HARD_CPU_PCT,
                ..storm.clone()
            },
        ] {
            let (why, block) = guard_block(&c, &confirmed).expect("blocked");
            assert_eq!(block, Block::Load1);
            assert!(why.contains("4 x 16 cores"), "{why}");
        }
        let queued = Live {
            cpu_pressure: Some(40),
            ..rig.clone()
        };
        let (why, _) = guard_block(&c, &queued).expect("blocked");
        assert!(why.contains("cpu pressure 40%"), "{why}");
        assert_eq!(
            guard_block(
                &c,
                &Live {
                    load1: 20.0,
                    ..queued
                }
            ),
            None,
            "under 2 x cores PSI alone never blocks"
        );
        let mac_meltdown = Live {
            load1: 120.0,
            load5: 90.0,
            cpu_pct: 100,
            ..calm()
        };
        assert!(guard_block(&c, &mac_meltdown).is_some());
    }

    #[test]
    fn a_learned_vram_reservation_is_netted_against_live_use() {
        let c = Capacity {
            vram: 10 * G,
            ..mac()
        };
        let run = |declared: bool| {
            let j = job("r", 1, 1, State::Running, 0);
            Job {
                weights: Weights {
                    vram: 5 * G,
                    ..j.weights
                },
                started_ms: Some(0),
                mem_peak_at_ms: Some(10_000),
                mem_peak: None,
                vram_declared: declared,
                ..j
            }
        };
        let w = job("w", 1, 1, State::Queued, 1);
        let want = Job {
            weights: Weights {
                vram: 5 * G,
                ..w.weights
            },
            ..w
        };
        let live = Live {
            per_job: vec![(
                "r".into(),
                Usage {
                    cpu: 0,
                    mem: G,
                    vram: G,
                },
            )],
            ..calm()
        };
        let late = VRAM_HOLD_MS + MEM_DECAY_MS;
        assert_eq!(vram_reserved(&[&run(false)], &live, late), G);
        assert_eq!(vram_reserved(&[&run(true)], &live, late), 5 * G);
        assert_eq!(vram_reserved(&[&run(false)], &live, 5_000), 5 * G);
        assert_eq!(
            vram_reserved(&[&run(false)], &live, 10_000 + MEM_DECAY_MS),
            5 * G
        );
        assert_eq!(
            evaluate(&want, &[run(false), want.clone()], &c, &live, late),
            Decision::Start
        );
        assert!(matches!(
            evaluate(&want, &[run(true), want.clone()], &c, &live, late),
            Decision::Wait {
                block: Block::Vram,
                ..
            }
        ));
    }

    #[test]
    fn the_sustained_level_is_the_best_ten_second_mean() {
        assert_eq!(sustained_level(&[]), 0);
        let mut spike: Vec<(u64, u64)> = (0..60).map(|i| (i * 500, 100)).collect();
        spike[30].1 = 1_000;
        assert_eq!(sustained_level(&spike), 145);
        let burst: Vec<(u64, u64)> = (0..80)
            .map(|i| (i * 500, if i < 30 { 800 } else { 100 }))
            .collect();
        assert_eq!(sustained_level(&burst), 800);
        assert_eq!(sustained_level(&[(0, 100), (500, 300)]), 200);
    }

    fn started(id: &str, cpu: u32, at: i64) -> Job {
        Job {
            started_ms: Some(at),
            ..job(id, cpu, 1, State::Running, at)
        }
    }

    fn on_mac(pct: u64) -> Live {
        Live {
            cpu_pct: pct,
            cpu_sustained_pct: pct,
            ..calm()
        }
    }

    #[test]
    fn jobs_start_while_the_machine_reads_under_the_cpu_line() {
        let run = started("r", 16, 0);
        let me = Job {
            typical_cpu: Some(0),
            ..job("w", 16, 1, State::Queued, 1)
        };
        let jobs = [run, me.clone()];
        let at = |pct| evaluate(&me, &jobs, &mac(), &on_mac(pct), 60_000);
        assert_eq!(at(CPU_ADMIT_PCT - 1), Decision::Start);
        assert!(matches!(
            at(CPU_ADMIT_PCT),
            Decision::Wait {
                block: Block::CpuPct,
                live: true,
                ..
            }
        ));
        let dip = Live {
            cpu_pct: 20,
            cpu_sustained_pct: 95,
            ..calm()
        };
        assert!(waits(&evaluate(&me, &jobs, &mac(), &dip, 60_000)));
    }

    #[test]
    fn a_new_job_settles_before_its_size_is_trusted_to_the_measured_cpu() {
        let run = started("r", 16, 0);
        let live = Live {
            per_job: vec![(
                "r".into(),
                Usage {
                    cpu: 100,
                    mem: G,
                    vram: 0,
                },
            )],
            ..on_mac(10)
        };
        let me = job("w", 8, 1, State::Queued, 1);
        let jobs = [run, me.clone()];
        assert_eq!(
            evaluate(&me, &jobs, &mac(), &live, 2_000),
            Decision::Wait {
                reason: "cpu: jobs that just started are settling; 24.60 cores with theirs, 14.08 under the 88% line"
                    .into(),
                live: true,
                block: Block::Ramp,
                ramp_end_ms: Some(SETTLE_MS),
            }
        );
        assert_eq!(
            evaluate(&me, &jobs, &mac(), &live, SETTLE_MS),
            Decision::Start
        );
    }

    #[test]
    fn small_jobs_fit_beside_settling_ones() {
        let jobs = [
            started("a", 2, 0),
            started("b", 2, 0),
            job("w", 2, 1, State::Queued, 1),
        ];
        assert_eq!(
            evaluate(&jobs[2], &jobs, &mac(), &on_mac(10), 1_000),
            Decision::Start
        );
        let unstamped = Job {
            started_ms: None,
            ..started("c", 12, 0)
        };
        let jobs = [unstamped, job("w", 2, 1, State::Queued, 1)];
        let d = evaluate(&jobs[1], &jobs, &mac(), &on_mac(10), 1_000);
        assert!(
            matches!(d, Decision::Wait { block: Block::Ramp, ramp_end_ms: Some(t), .. } if t == 1_000 + SETTLE_MS),
            "{d:?}"
        );
    }

    #[test]
    fn the_oldest_waiter_that_can_start_goes_first() {
        let run = started("r", 1, 0);
        let head = job("h", 4, 1, State::Queued, 1);
        let next = job("n", 1, 1, State::Queued, 2);
        let jobs = [run, head.clone(), next.clone()];
        let d = evaluate(&next, &jobs, &mac(), &on_mac(10), 60_000);
        assert!(
            matches!(
                d,
                Decision::Wait {
                    block: Block::Queue,
                    ..
                }
            ),
            "{d:?}"
        );
        assert_eq!(
            evaluate(&head, &jobs, &mac(), &on_mac(10), 60_000),
            Decision::Start
        );
    }

    #[test]
    fn a_settle_blocked_head_holds_the_ones_behind_it_until_the_settle_ends() {
        let run = started("r", 8, 50_000);
        let head = job("h", 8, 1, State::Queued, 1);
        let next = job("n", 1, 1, State::Queued, 2);
        let jobs = [run, head, next.clone()];
        let d = evaluate(&next, &jobs, &mac(), &on_mac(10), 52_000);
        assert!(
            matches!(d, Decision::Wait { block: Block::Queue, ramp_end_ms: Some(t), .. } if t == 50_000 + SETTLE_MS),
            "{d:?}"
        );
    }

    #[test]
    fn a_cpu_blocked_head_does_not_hold_the_queue_but_a_long_memory_wait_does() {
        let run = Job {
            started_ms: Some(0),
            ..job("r", 1, 40, State::Running, 0)
        };
        let live = Live {
            per_job: vec![(
                "r".into(),
                Usage {
                    cpu: 100,
                    mem: 40 * G,
                    vram: 0,
                },
            )],
            ..on_mac(93)
        };
        let head = job("h", 1, 1, State::Queued, 1);
        let next = job("n", 1, 1, State::Queued, 2);
        let d = evaluate(
            &next,
            &[run.clone(), head, next.clone()],
            &mac(),
            &live,
            60_000,
        );
        assert!(
            matches!(
                d,
                Decision::Wait {
                    block: Block::CpuPct,
                    ..
                }
            ),
            "{d:?}"
        );
        let calm_cpu = Live {
            cpu_pct: 10,
            cpu_sustained_pct: 10,
            ..live
        };
        let big = job("h", 1, 60, State::Queued, 1);
        let jobs = [run, big, next.clone()];
        assert_eq!(
            evaluate(&next, &jobs, &mac(), &calm_cpu, 60_000),
            Decision::Start
        );
        assert!(matches!(
            evaluate(&next, &jobs, &mac(), &calm_cpu, 1 + QUEUE_PASS_MS),
            Decision::Wait {
                block: Block::Queue,
                ..
            }
        ));
    }

    fn small_mac() -> Capacity {
        Capacity {
            cpu: 16,
            mem: 24 * G,
            vram: 0,
            disk_total: 1000 * G,
            vram_is_ram: true,
        }
    }

    fn pinned_down(extra_g: u64) -> (Live, Job, Job) {
        let mut run = started("r", 1, 0);
        run.weights.mem = 12 * G;
        run.mem_peak = Some(12 * G);
        run.mem_peak_at_ms = Some(0);
        run.wall_p90_ms = Some(3_600_000);
        run.enqueued_ms = -1;
        let live = Live {
            mem_available: Some(10 * G + 3 * G / 10 + extra_g * G),
            cpu_pct: 38,
            cpu_sustained_pct: 38,
            per_job: vec![(
                "r".into(),
                Usage {
                    cpu: 100,
                    mem: 11 * G,
                    vram: 0,
                },
            )],
            ..calm()
        };
        let mut head = job("h", 4, 0, State::Queued, 0);
        head.weights.mem = 139 * G / 10;
        head.mem_declared = true;
        (live, run, head)
    }

    fn follower(id: &str, mem_g: u64, wall: Option<i64>, enq: i64) -> Job {
        let mut j = job(id, 1, mem_g, State::Queued, enq);
        j.mem_declared = true;
        j.wall_p90_ms = wall;
        j
    }

    #[test]
    fn small_short_jobs_backfill_ahead_of_a_memory_blocked_head_the_live_scenario() {
        let (live, run, head) = pinned_down(0);
        let now = 10 * 60_000;
        let followers = [
            follower("a", 2, Some(60_000), 1),
            follower("b", 3, Some(120_000), 2),
            follower("c", 4, Some(300_000), 3),
            follower("d", 2, Some(90_000), 4),
            follower("e", 3, Some(60_000), 5),
        ];
        let jobs = [run, head.clone()];
        assert!(waits(&evaluate(&head, &jobs, &small_mac(), &live, now)));
        for f in &followers {
            let mut with = jobs.to_vec();
            with.push(f.clone());
            let (d, note) = evaluate_noted(f, &with, &small_mac(), &live, now);
            assert_eq!(d, Decision::Start, "{}", f.id);
            assert_eq!(
                note.as_deref(),
                Some("backfilled ahead of h: ends before it can start")
            );
        }
        assert_eq!(
            crate::status::why_waiting(
                &Decision::Start,
                Some("backfilled ahead of h: ends before it can start")
            ),
            "fits now (starts at its next look); backfilled ahead of h: ends before it can start"
        );
    }

    fn cold_follower(id: &str, mem_g: u64, wall: Option<i64>, enq: i64) -> Job {
        Job {
            mem_declared: false,
            ..follower(id, mem_g, wall, enq)
        }
    }

    #[test]
    fn a_cold_follower_backfills_only_if_its_quarter_reserve_fits_the_room() {
        // small_mac is 24G, so a cold job reserves 6G whatever its 2G default ask.
        let now = 10 * 60_000;
        let (live, run, head) = pinned_down(0);
        let f = cold_follower("c", 2, Some(60_000), 1);
        let jobs = [run, head, f.clone()];
        // Room beside the running job is about 6.9G: the 6G reserve fits and the backfill rule passes it.
        let (d, note) = evaluate_noted(&f, &jobs, &small_mac(), &live, now);
        assert_eq!(d, Decision::Start, "{note:?}");
        // With the machine 2G tighter the same cold job (2G ask) no longer fits, though a declared 2G follower still does.
        let (tight, run, head) = {
            let (mut live, run, head) = pinned_down(0);
            live.mem_available = live.mem_available.map(|m| m - 2 * G);
            (live, run, head)
        };
        let jobs = [run, head, f.clone()];
        assert!(waits(&evaluate(&f, &jobs, &small_mac(), &tight, now)));
        let declared = follower("d", 2, Some(60_000), 2);
        let mut with = jobs.to_vec();
        with.push(declared.clone());
        assert_eq!(
            evaluate(&declared, &with, &small_mac(), &tight, now),
            Decision::Start
        );
    }

    #[test]
    fn a_cold_head_blocked_only_by_its_reserve_does_not_hold_back_followers_that_end_first() {
        let now = 10 * 60_000;
        let (live, run, mut head) = pinned_down(0);
        // A cold 2G head reserves 6G; make the room too tight for that but ample for a declared 2G follower.
        head.weights.mem = 2 * G;
        head.mem_declared = false;
        let tight = Live {
            mem_available: live.mem_available.map(|m| m - 2 * G),
            ..live
        };
        let jobs = [run.clone(), head.clone()];
        assert!(waits(&evaluate(&head, &jobs, &small_mac(), &tight, now)));
        let f = follower("f", 2, Some(60_000), 1);
        let mut with = jobs.to_vec();
        with.push(f.clone());
        let (d, note) = evaluate_noted(&f, &with, &small_mac(), &tight, now);
        assert_eq!(d, Decision::Start, "{note:?}");
        // A cold follower needs its own 6G reserve, so it waits behind the same head.
        let c = cold_follower("c", 2, Some(60_000), 2);
        let mut with = jobs.to_vec();
        with.push(c.clone());
        assert!(waits(&evaluate(&c, &with, &small_mac(), &tight, now)));
    }

    /// The head asks for more than the machine has once admit is idle: outside programs hold the memory.
    fn outside_bound() -> (Live, Job, Job) {
        let (live, run, mut head) = pinned_down(0);
        head.weights.mem = 21 * G;
        (live, run, head)
    }

    #[test]
    fn a_head_outside_memory_keeps_from_fitting_passes_only_followers_that_end_before_its_30_min_mark()
     {
        let (live, run, head) = outside_bound();
        // Rules 1 and 2 would both refuse this one: it runs two hours and needs 9G beside a 21G head.
        let long = follower("l", 2, Some(2 * 3_600_000), 1);
        let jobs = [run.clone(), head.clone(), long.clone()];
        for now in [10 * 60_000, BACKFILL_STARVE_MS - 1] {
            let d = evaluate(&long, &jobs, &small_mac(), &live, now);
            assert!(waits(&d), "a 2 h follower is refused at {now}: {d:?}");
        }
        // A follower with no duration history counts as not fitting.
        let unknown = follower("u", 2, None, 2);
        let jobs = [run.clone(), head.clone(), unknown.clone()];
        assert!(waits(&evaluate(
            &unknown,
            &jobs,
            &small_mac(),
            &live,
            10 * 60_000
        )));
        // One that ends by the head's 30 min mark passes.
        let short = follower("s", 2, Some(15 * 60_000), 3);
        let jobs = [run.clone(), head.clone(), short.clone()];
        let (d, note) = evaluate_noted(&short, &jobs, &small_mac(), &live, 10 * 60_000);
        assert_eq!(d, Decision::Start, "{note:?}");
        assert!(
            note.is_some_and(|n| n.contains("would not fit even with every admit job finished")),
            "the note says why"
        );
        // The same one, 20 min in, would end at minute 35: rule 0 refuses it (rule 1 needs the running job's end).
        let mut unknown_run = run;
        unknown_run.wall_p90_ms = None;
        let jobs = [unknown_run, head, short.clone()];
        let d = evaluate(&short, &jobs, &small_mac(), &live, 20 * 60_000);
        assert!(waits(&d), "{d:?}");
    }

    #[test]
    fn an_aged_head_drains_the_queue_and_then_starts_so_it_never_starves() {
        let (live, run, head) = outside_bound();
        let long = follower("l", 2, Some(2 * 3_600_000), 1);
        let jobs = [run.clone(), head.clone(), long.clone()];
        let aged = BACKFILL_STARVE_MS;
        match evaluate(&long, &jobs, &small_mac(), &live, aged) {
            Decision::Wait { reason, block, .. } => {
                assert_eq!(block, Block::Queue);
                assert!(reason.contains("the head waited over 30 min"), "{reason}");
            }
            other => panic!("{other:?}"),
        }
        // Once the running job is gone the head starts, whatever the outside programs hold.
        let drained = Live {
            per_job: Vec::new(),
            mem_available: Some(2 * G),
            ..live
        };
        assert_eq!(
            evaluate(
                &head,
                std::slice::from_ref(&head),
                &small_mac(),
                &drained,
                aged + 1
            ),
            Decision::Start
        );
    }

    #[test]
    fn a_follower_that_does_not_pass_its_own_checks_gets_no_pass_past_an_outside_bound_head() {
        let (live, run, head) = outside_bound();
        // 11G does not fit the 8.1G room beside the running job: the pass is only past the head, not past the guards.
        let big = follower("b", 11, Some(60_000), 1);
        let jobs = [run, head, big.clone()];
        assert!(waits(&evaluate(
            &big,
            &jobs,
            &small_mac(),
            &live,
            10 * 60_000
        )));
    }

    #[test]
    fn a_backfill_that_would_delay_the_head_is_denied() {
        let (live, run, head) = pinned_down(0);
        let long = follower("l", 9, Some(2 * 3_600_000), 1);
        let jobs = [run, head, long.clone()];
        let d = evaluate(&long, &jobs, &small_mac(), &live, 10 * 60_000);
        match d {
            Decision::Wait { reason, block, .. } => {
                assert_eq!(block, Block::Queue);
                assert!(reason.contains("backfill denied"), "{reason}");
                assert!(
                    reason.contains("it would end after the head can start"),
                    "{reason}"
                );
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn backfill_by_duration_stops_after_the_head_has_waited_the_bound() {
        let (live, run, head) = pinned_down(2);
        let quick = follower("q", 9, Some(60_000), 1);
        let jobs = [run, head, quick.clone()];
        assert_eq!(
            evaluate(&quick, &jobs, &small_mac(), &live, BACKFILL_STARVE_MS - 1),
            Decision::Start
        );
        let d = evaluate(&quick, &jobs, &small_mac(), &live, BACKFILL_STARVE_MS);
        match d {
            Decision::Wait { reason, block, .. } => {
                assert_eq!(block, Block::Queue);
                assert!(reason.contains("the head waited over 30 min"), "{reason}");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_job_with_no_duration_history_backfills_only_when_it_never_blocks_the_head() {
        let (live, run, head) = pinned_down(0);
        let now = 10 * 60_000;
        let small = follower("s", 2, None, 1);
        let big = follower("b", 9, None, 2);
        let jobs = [run.clone(), head.clone(), small.clone()];
        let (d, note) = evaluate_noted(&small, &jobs, &small_mac(), &live, now);
        assert_eq!(d, Decision::Start);
        assert_eq!(
            note.as_deref(),
            Some("backfilled ahead of h: small enough that it never blocks it")
        );
        match evaluate(&big, &[run, head, big.clone()], &small_mac(), &live, now) {
            Decision::Wait { reason, .. } => {
                assert!(reason.contains("no duration history"), "{reason}");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(
            evaluate(&small, &jobs, &small_mac(), &live, BACKFILL_STARVE_MS + 1),
            Decision::Start
        );
    }

    #[test]
    fn backfills_already_running_count_against_the_never_blocks_rule() {
        let (live, run, head) = pinned_down(0);
        let mut r2 = started("r2", 1, 1);
        r2.weights.mem = 3 * G;
        let mut r3 = started("r3", 1, 2);
        r3.weights.mem = 4 * G;
        r2.mem_declared = true;
        r3.mem_declared = true;
        let third = follower("t", 3, None, 3);
        let jobs = [run, head, r2, r3, third.clone()];
        assert!(waits(&evaluate(
            &third,
            &jobs,
            &small_mac(),
            &live,
            10 * 60_000
        )));
    }

    // `pinned_down` on a 64G machine: older `r` (12G ask, 11G used), head `h` 13.9G, 10.3G available.
    // Once `r` ends the room is 10.3 + 11 - 3.2 (slack) = 18.1G, so the head plus followers must fit in that.
    fn ask(id: &str, mem_tenths_g: u64, enq: i64) -> Job {
        let mut j = follower(id, 0, None, enq);
        j.weights.mem = mem_tenths_g * G / 10;
        j
    }

    fn head_starts_after_older_end(live: &Live, head: &Job, others: &[Job], now: i64) -> bool {
        // The older job `r` has ended: its use is back in `available` and it no longer runs.
        let r_use = live
            .per_job
            .iter()
            .find(|(id, _)| id == "r")
            .map_or(0, |(_, u)| u.mem);
        let freed = Live {
            mem_available: live.mem_available.map(|a| a + r_use),
            per_job: live
                .per_job
                .iter()
                .filter(|(id, _)| id != "r")
                .cloned()
                .collect(),
            ..live.clone()
        };
        let mut jobs = vec![head.clone()];
        jobs.extend(others.iter().cloned());
        evaluate(head, &jobs, &big_mac(), &freed, now) == Decision::Start
    }

    #[test]
    fn rule_two_followers_on_a_64g_machine_each_shrink_the_room_and_the_head_still_starts() {
        let (mut live, mut run, head) = pinned_down(0);
        // The older job holds and uses 24G, so 10.3G is available and the head is blocked; once it ends
        // 34.3G - 3.2G slack is free: room for the head (13.9G) and 17.2G of followers. Each admitted follower
        // takes room from the next one (7.1G is free now, after the slack).
        run.weights.mem = 24 * G;
        live.per_job[0].1.mem = 24 * G;
        // 3.2G more is available, so the room after the 10% slack matches the 5% numbers above.
        live.mem_available = live.mem_available.map(|a| a + 32 * G / 10);
        let now = 10 * 60_000;
        let mut running = vec![run];
        let mut admitted = Vec::new();
        let mut denied = 0;
        for (i, tenths) in [15u64, 15, 10, 12, 14, 15, 15].into_iter().enumerate() {
            let f = ask(&format!("f{i}"), tenths, 1 + i64::try_from(i).unwrap());
            let mut jobs = running.clone();
            jobs.push(head.clone());
            jobs.push(f.clone());
            let (d, note) = evaluate_noted(&f, &jobs, &big_mac(), &live, now);
            if d == Decision::Start {
                assert_eq!(
                    note.as_deref(),
                    Some("backfilled ahead of h: small enough that it never blocks it")
                );
                let mut r = f.clone();
                r.state = State::Running;
                r.mem_declared = true;
                // Long enough ago that it has settled: the head's own checks are not the thing under test.
                r.started_ms = Some(now - 120_000);
                running.push(r.clone());
                admitted.push(r);
            } else {
                denied += 1;
            }
        }
        assert!(admitted.len() >= 5, "{}", admitted.len());
        assert!(denied >= 1, "later followers lose room to the earlier ones");
        let total: u64 = admitted.iter().map(|j| j.weights.mem).sum();
        assert!(
            total + head.weights.mem <= 172 * G / 10 + head.weights.mem,
            "{total}"
        );
        assert!(head_starts_after_older_end(&live, &head, &admitted, now));
    }

    #[test]
    fn a_running_job_that_overruns_its_p90_gets_no_duration_backfill_and_never_starves_the_head() {
        let (live, mut run, head) = pinned_down(1);
        // Predicted to end after 1 min, still running at 10 min: the head's predicted start is now.
        run.wall_p90_ms = Some(60_000);
        let now = 10 * 60_000;
        let quick = follower("q", 2, Some(60_000), 1);
        let jobs = [run.clone(), head.clone(), quick.clone()];
        let (d, note) = evaluate_noted(&quick, &jobs, &big_mac(), &live, now);
        // Rule 1 refuses (it would end after "now"); rule 2 admits it only because it fits beside the head.
        assert_eq!(d, Decision::Start);
        assert_eq!(
            note.as_deref(),
            Some("backfilled ahead of h: small enough that it never blocks it")
        );
        let big = follower("b", 9, Some(60_000), 2);
        match evaluate(
            &big,
            &[run.clone(), head.clone(), big.clone()],
            &big_mac(),
            &live,
            now,
        ) {
            Decision::Wait { reason, .. } => {
                assert!(reason.contains("backfill denied"), "{reason}");
                assert!(reason.contains("end after the head"), "{reason}");
            }
            other => panic!("{other:?}"),
        }
        let mut q = quick;
        q.state = State::Running;
        q.mem_declared = true;
        q.started_ms = Some(now);
        assert!(head_starts_after_older_end(&live, &head, &[q], now));
    }

    #[test]
    fn a_stream_of_rule_two_followers_never_pushes_the_head_past_its_start() {
        let (mut live, run, head) = pinned_down(0);
        live.mem_available = live.mem_available.map(|a| a + 32 * G / 10);
        let now = 10 * 60_000;
        let mut running = vec![run];
        for i in 0..40 {
            let f = ask(
                &format!("s{i}"),
                10 + (i % 4) * 5,
                1 + i64::from(i32::try_from(i).unwrap()),
            );
            let mut jobs = running.clone();
            jobs.push(head.clone());
            jobs.push(f.clone());
            if evaluate(&f, &jobs, &big_mac(), &live, now) == Decision::Start {
                // Admitted: it fills its ask at once, the worst case for the head.
                let used = f.weights.mem;
                live.mem_available = live.mem_available.map(|a| a.saturating_sub(used));
                live.per_job.push((
                    f.id.clone(),
                    Usage {
                        cpu: 100,
                        mem: used,
                        vram: 0,
                    },
                ));
                let mut r = f;
                r.state = State::Running;
                r.mem_declared = true;
                r.started_ms = Some(now);
                running.push(r);
            }
            assert!(
                head_starts_after_older_end(&live, &head, &running[1..], now),
                "after {i}"
            );
        }
        assert!(running.len() > 3);
    }

    #[test]
    fn an_older_job_file_without_a_duration_reads_as_unknown() {
        let mut v: serde_json::Value =
            serde_json::to_value(job("x", 1, 1, State::Queued, 0)).unwrap();
        v.as_object_mut().unwrap().remove("wall_p90_ms");
        let j: Job = serde_json::from_value(v).unwrap();
        assert_eq!(j.wall_p90_ms, None);
    }

    #[test]
    fn the_settle_window_follows_the_learned_peak_and_covers_cold_and_docker_jobs() {
        assert_eq!(settle_window_ms(false, Some(0)), SETTLE_MS);
        assert_eq!(settle_window_ms(false, Some(45_000)), 45_000);
        assert_eq!(settle_window_ms(false, Some(600_000)), SETTLE_MAX_MS);
        assert_eq!(settle_window_ms(false, None), SETTLE_COLD_MS);
        assert_eq!(settle_window_ms(true, Some(0)), SETTLE_VM_MS);
        assert_eq!(settle_window_ms(true, None), SETTLE_VM_MS);
        assert_eq!(settle_window_ms(true, Some(50_000)), 50_000);
    }

    fn cold(id: &str, enq: i64) -> Job {
        Job {
            typical_cpu: None,
            settle_ms: Some(settle_window_ms(false, None)),
            ..job(id, 16, 1, State::Queued, enq)
        }
    }

    #[test]
    fn a_herd_of_cold_builds_cannot_all_start_while_memory_is_still_free() {
        // The rig, 2026-12-06 (#49): 47G, five cold builds with no --mem, none has used memory yet, so `available` stays
        // full through each start. Each must reserve a quarter of the machine until its ramp ends.
        let rig = Capacity {
            mem: 47 * G,
            ..mac()
        };
        let live = Live {
            mem_available: Some(47 * G),
            ..on_mac(10)
        };
        let mut jobs: Vec<Job> = (0..5)
            .map(|i| Job {
                typical_cpu: Some(1),
                ..cold(&format!("c{i}"), i)
            })
            .map(|mut j| {
                j.weights.cpu = 1;
                j
            })
            .collect();
        let mut started = 0;
        for now in (0..45_000).step_by(1_000) {
            for i in 0..jobs.len() {
                if jobs[i].state == State::Queued
                    && evaluate(&jobs[i], &jobs, &rig, &live, now) == Decision::Start
                {
                    jobs[i].state = State::Running;
                    jobs[i].started_ms = Some(now);
                    started += 1;
                }
            }
        }
        assert_eq!(
            started, 3,
            "three quarters of 47G is as many as the 90% line allows"
        );
        let next = &jobs
            .iter()
            .find(|j| j.state == State::Queued)
            .unwrap()
            .clone();
        let d = evaluate(next, &jobs, &rig, &live, 45_000);
        assert!(
            matches!(
                d,
                Decision::Wait {
                    block: Block::Mem,
                    ..
                }
            ),
            "{d:?}"
        );
        // Minutes later no job has peaked yet (live use is still zero): jobs 4 and 5 keep waiting.
        for now in [120_000, 600_000] {
            for j in jobs.iter().filter(|j| j.state == State::Queued) {
                let d = evaluate(j, &jobs, &rig, &live, now);
                assert!(
                    matches!(
                        d,
                        Decision::Wait {
                            block: Block::Mem,
                            ..
                        }
                    ),
                    "{d:?}"
                );
            }
        }
        // A running build whose live use reaches its reserve releases that hold: one more may start.
        let reserve = mem_reserve(G, true, rig.mem);
        let reached = Live {
            per_job: vec![(
                "c0".into(),
                Usage {
                    cpu: 0,
                    mem: reserve,
                    vram: 0,
                },
            )],
            ..live.clone()
        };
        assert_eq!(
            evaluate(next, &jobs, &rig, &reached, 600_000),
            Decision::Start
        );
        // So does an exit.
        jobs[0].state = State::Stopped;
        assert_eq!(evaluate(next, &jobs, &rig, &live, 600_000), Decision::Start);
    }

    #[test]
    fn a_cold_ask_reserves_a_quarter_of_the_machine_and_a_declared_or_learned_ask_is_untouched() {
        assert_eq!(mem_reserve(2 * G, true, 48 * G), 12 * G);
        assert_eq!(
            mem_reserve(2 * G, true, 128 * G),
            12 * G,
            "capped at a concrete 12G on big machines"
        );
        assert_eq!(mem_reserve(2 * G, true, 32 * G), 8 * G);
        assert_eq!(
            mem_reserve(20 * G, true, 48 * G),
            20 * G,
            "never below its ask"
        );
        assert_eq!(
            mem_reserve(2 * G, false, 48 * G),
            2 * G,
            "--mem and history are exact"
        );
    }

    #[test]
    fn a_herd_of_cold_builds_starts_one_per_settle_window_within_the_peak_cap() {
        let mut jobs: Vec<Job> = (0..6).map(|i| cold(&format!("c{i}"), i)).collect();
        let mut starts = Vec::new();
        for now in (0..600_000).step_by(1_000) {
            for i in 0..jobs.len() {
                if jobs[i].state != State::Queued {
                    continue;
                }
                if evaluate(&jobs[i], &jobs, &mac(), &on_mac(20), now) == Decision::Start {
                    jobs[i].state = State::Running;
                    jobs[i].started_ms = Some(now);
                    starts.push(now);
                }
            }
            let running: Vec<&Job> = jobs.iter().filter(|j| j.state == State::Running).collect();
            assert!(
                peak_sum(&running, &mac(), &on_mac(20), now) * PEAK_SUM_CAP.1
                    <= centi(16) * PEAK_SUM_CAP.0,
                "peak cap broken at {now}"
            );
        }
        assert!(
            starts.windows(2).all(|w| w[1] - w[0] >= SETTLE_COLD_MS),
            "{starts:?}"
        );
        assert_eq!(&starts[..3], &[0, SETTLE_COLD_MS, SETTLE_MAX_MS]);
        let busy = |id: &str, at: i64| Job {
            state: State::Running,
            ..started(id, 16, at)
        };
        let shown = Live {
            per_job: ["a", "b"]
                .iter()
                .map(|id| {
                    (
                        (*id).to_string(),
                        Usage {
                            cpu: 400,
                            mem: G,
                            vram: 0,
                        },
                    )
                })
                .collect(),
            ..on_mac(50)
        };
        let third = cold("t", 11);
        let small = job("s", 1, 1, State::Queued, 12);
        let jobs = [
            busy("a", 0),
            busy("b", 30_000),
            third.clone(),
            small.clone(),
        ];
        let d = evaluate(&third, &jobs, &mac(), &shown, 40_000);
        assert!(
            matches!(d, Decision::Wait { block: Block::CpuPeaks, live: true, ref reason, .. } if reason.contains("peaks")),
            "{d:?}"
        );
        assert_eq!(
            evaluate(&small, &jobs, &mac(), &shown, 40_000),
            Decision::Start
        );
        assert_eq!(
            evaluate(&third, &jobs, &mac(), &shown, SETTLE_MAX_MS),
            Decision::Start
        );
    }

    #[test]
    fn a_docker_build_keeps_the_machine_settled_until_its_window_ends() {
        let docker = Job {
            cmd: vec!["docker".into(), "build".into(), ".".into()],
            settle_ms: Some(settle_window_ms(true, Some(0))),
            ..started("d", 16, 0)
        };
        let me = job("w", 4, 1, State::Queued, 1);
        let jobs = [docker, me.clone()];
        let live = Live {
            per_job: vec![("d".into(), Usage::default())],
            ..on_mac(10)
        };
        for now in [SETTLE_MS, 20_000, SETTLE_VM_MS - 1] {
            let d = evaluate(&me, &jobs, &mac(), &live, now);
            assert!(
                matches!(d, Decision::Wait { block: Block::Ramp, ramp_end_ms: Some(t), .. } if t == SETTLE_VM_MS),
                "{now}: {d:?}"
            );
        }
        assert_eq!(
            evaluate(&me, &jobs, &mac(), &live, SETTLE_VM_MS),
            Decision::Start
        );
    }

    #[test]
    fn the_size_check_weighs_the_learned_typical_not_the_cpu_ceiling() {
        let run = started("r", 1, 0);
        let learned = Job {
            typical_cpu: Some(1),
            ..job("l", 12, 1, State::Queued, 1)
        };
        let vm = Job {
            typical_cpu: Some(12),
            ..job("v", 12, 1, State::Queued, 2)
        };
        let live = on_mac(38);
        let at = |w: &Job| blocker(w, &[&run], &mac(), &live, 60_000);
        assert!(at(&learned).is_none());
        let held = at(&vm).expect("held");
        assert_eq!(held.block, Block::CpuSize);
        assert!(held.by_size);
    }

    #[test]
    fn the_size_check_holds_with_no_job_settling() {
        let run = started("r", 16, 0);
        let at =
            |w: &Job, pct| evaluate(w, &[run.clone(), w.clone()], &mac(), &on_mac(pct), 60_000);
        let big = job("b", 12, 1, State::Queued, 1);
        assert!(matches!(
            at(&big, 75),
            Decision::Wait {
                block: Block::CpuSize,
                live: true,
                ..
            }
        ));
        assert_eq!(at(&big, 10), Decision::Start);
        let small = job("s", 1, 1, State::Queued, 2);
        let jobs = [run.clone(), big, small.clone()];
        assert_eq!(
            evaluate(&small, &jobs, &mac(), &on_mac(75), 60_000),
            Decision::Start
        );
        assert!(matches!(
            evaluate(&small, &jobs, &mac(), &on_mac(75), 1 + QUEUE_PASS_MS),
            Decision::Wait {
                block: Block::Queue,
                ..
            }
        ));
        assert_eq!(at(&job("s", 2, 1, State::Queued, 1), 75), Decision::Start);
        let bursty = Job {
            typical_cpu: Some(2),
            ..job("t", 16, 1, State::Queued, 1)
        };
        assert_eq!(at(&bursty, 75), Decision::Start);
        let c = cold("c", 1);
        assert!(waits(&at(&c, 75)));
        assert_eq!(at(&c, 40), Decision::Start);
    }

    #[test]
    fn a_waiter_from_an_older_release_never_holds_the_queue() {
        let run = started("r", 1, 0);
        let old = Job {
            v: 0,
            ..job("h", 4, 1, State::Queued, 1)
        };
        let next = job("n", 1, 1, State::Queued, 2);
        assert_eq!(
            evaluate(
                &next,
                &[run, old, next.clone()],
                &mac(),
                &on_mac(10),
                60_000
            ),
            Decision::Start
        );
    }

    #[test]
    fn the_peak_gate_sums_learned_peaks_not_the_asks_of_young_jobs() {
        // Three jobs under 60 s old ask 16 cores each (2.5 x 16 = 40 cores is the cap) but measured 1 core.
        let young = |id: &str, peak: Option<u32>| Job {
            cpu_peak: peak,
            ..started(id, 16, 30_000)
        };
        let me = |peak: Option<u32>| Job {
            cpu_peak: peak,
            typical_cpu: Some(0),
            ..job("w", 16, 1, State::Queued, 40_000)
        };
        let at = |peak: Option<u32>| {
            let jobs = [
                young("a", peak),
                young("b", peak),
                young("c", peak),
                me(peak),
            ];
            let run: Vec<&Job> = jobs.iter().take(3).collect();
            blocker(&jobs[3], &run, &mac(), &on_mac(50), 45_000)
        };
        let held = at(None).expect("without history the asks sum to 64 cores");
        assert_eq!(held.block, Block::CpuPeaks);
        assert!(at(Some(100)).is_none(), "measured peaks of 1 core each");
    }

    #[test]
    fn the_peak_gate_counts_a_measured_job_by_its_typical_use_not_its_ceiling() {
        // Each of three young jobs peaks at 16 cores in some runs, typically uses 2 and uses 1 now.
        let young = |id: &str, typical: Option<u32>| Job {
            cpu_peak: Some(1_600),
            typical_cpu: typical,
            ..started(id, 16, 30_000)
        };
        let live = Live {
            per_job: ["a", "b", "c"]
                .iter()
                .map(|id| {
                    (
                        (*id).to_string(),
                        Usage {
                            cpu: 100,
                            mem: G,
                            vram: 0,
                        },
                    )
                })
                .collect(),
            ..on_mac(50)
        };
        let me = Job {
            cpu_peak: Some(1_600),
            typical_cpu: Some(2),
            ..job("w", 16, 1, State::Queued, 40_000)
        };
        let at = |typical: Option<u32>| {
            let run = [
                young("a", typical),
                young("b", typical),
                young("c", typical),
            ];
            let run: Vec<&Job> = run.iter().collect();
            peak_sum(&run, &mac(), &live, 45_000)
        };
        assert_eq!(at(Some(2)), 600, "the typical 2 cores each");
        assert_eq!(at(None), 4_800, "no typical: the 16-core ceiling each");
        assert_eq!(job_gate_centi(&me, &mac(), &live), 200);
    }

    #[test]
    fn cpu_waits_name_the_sub_check() {
        let run = started("r", 1, 0);
        let me = Job {
            typical_cpu: Some(0),
            ..job("w", 1, 1, State::Queued, 1)
        };
        let at = |live: &Live| blocker(&me, &[&run], &mac(), live, 60_000).map(|b| b.block);
        assert_eq!(at(&on_mac(93)), Some(Block::CpuPct));
        assert_eq!(at(&on_mac(87)), None, "87% is under the 88% line");
        let big = Job {
            typical_cpu: Some(8),
            weights: Weights {
                cpu: 8,
                ..me.weights
            },
            ..me.clone()
        };
        assert_eq!(
            blocker(&big, &[&run], &mac(), &on_mac(60), 60_000).map(|b| b.block),
            Some(Block::CpuSize)
        );
    }

    fn tiny_job(id: &str, enq: i64) -> Job {
        Job {
            tiny: true,
            mem_unseen: false,
            cpu_peak: Some(100),
            mem_peak: Some(64 << 20),
            mem_peak_at_ms: Some(0),
            typical_cpu: Some(1),
            ..job(id, 1, 0, State::Queued, enq)
        }
    }

    #[test]
    fn a_tiny_job_starts_at_once_behind_big_waiters_and_busy_cpu() {
        let run = started("r", 16, 59_000);
        let head = job("h", 16, 8, State::Queued, 1);
        let mut me = tiny_job("t", 2);
        me.weights.mem = 64 << 20;
        let jobs = [run, head, me.clone()];
        let busy = on_mac(95);
        assert_eq!(evaluate(&me, &jobs, &mac(), &busy, 60_000), Decision::Start);
        let plain = Job {
            tiny: false,
            mem_unseen: false,
            ..me.clone()
        };
        let jobs = [jobs[0].clone(), jobs[1].clone(), plain.clone()];
        assert!(waits(&evaluate(&plain, &jobs, &mac(), &busy, 60_000)));
    }

    #[test]
    fn a_tiny_job_still_stops_at_the_safety_limits() {
        let run = started("r", 4, 0);
        let mut me = tiny_job("t", 2);
        me.weights.mem = 64 << 20;
        let jobs = [run, me.clone()];
        let at = |live: &Live| evaluate(&me, &jobs, &mac(), live, 60_000);
        let low = |extra: Live| Live {
            mem_available: Some(4 * G),
            ..extra
        };
        assert!(waits(&at(&low(Live {
            mem_pressure: true,
            ..calm()
        }))));
        assert!(waits(&at(&low(Live {
            mem_swapping: true,
            ..calm()
        }))));
        assert!(waits(&at(&Live {
            cpu_pct: 99,
            cpu_recent_peak_pct: 99,
            ..calm()
        })));
        let big = Job {
            weights: Weights {
                mem: 20 * G,
                ..me.weights
            },
            ..me.clone()
        };
        let jobs = [jobs[0].clone(), big.clone()];
        assert!(waits(&evaluate(&big, &jobs, &mac(), &low(calm()), 60_000)));
    }

    #[test]
    fn live_use_above_the_learned_peak_counts_in_full() {
        // A job whose history was cheap (peak 1 core) now uses 16: it counts 16, not 1.
        let me = Job {
            cpu_peak: Some(100),
            typical_cpu: Some(1),
            ..started("r", 16, 0)
        };
        let live = Live {
            per_job: vec![(
                "r".into(),
                Usage {
                    cpu: 1_600,
                    mem: 0,
                    vram: 0,
                },
            )],
            ..calm()
        };
        assert_eq!(job_gate_centi(&me, &mac(), &live), 1_600);
        assert_eq!(
            job_gate_centi(&me, &mac(), &calm()),
            100,
            "idle: the typical"
        );
    }

    #[test]
    fn many_tiny_jobs_at_once_hit_the_lane_caps() {
        let running_tiny = |n: usize, peak: u32| -> Vec<Job> {
            (0..n)
                .map(|i| Job {
                    state: State::Running,
                    started_ms: Some(59_000),
                    cpu_peak: Some(peak),
                    ..tiny_job(&format!("r{i}"), 0)
                })
                .collect()
        };
        let open = |run: &[Job]| {
            let refs: Vec<&Job> = run.iter().collect();
            tiny_lane_open(&tiny_job("t", 1), &refs, &mac(), &calm(), 60_000)
        };
        // 16 cores: the summed peaks stay within 4 cores (400 centi), so 3 one-core jobs fit and a 4th does not.
        assert!(open(&running_tiny(3, 100)));
        assert!(!open(&running_tiny(4, 100)), "cpu sum cap");
        // Tiny peaks: the count stays under 8 (cores / 2).
        let small = Job {
            cpu_peak: Some(10),
            ..tiny_job("t", 1)
        };
        let at = |n: usize| {
            let run = running_tiny(n, 10);
            let refs: Vec<&Job> = run.iter().collect();
            tiny_lane_open(&small, &refs, &mac(), &calm(), 60_000)
        };
        assert!(at(7));
        assert!(!at(8), "count cap");
        // Past the cap the job takes the normal path: a busy machine makes it wait.
        let mut jobs = running_tiny(4, 100);
        let me = tiny_job("t", 1);
        jobs.push(me.clone());
        assert!(waits(&evaluate(&me, &jobs, &mac(), &on_mac(95), 60_000)));
    }

    #[test]
    fn an_over_peak_running_tiny_job_keeps_the_lane_closed() {
        // One tiny job, learned peak 1 core, started at 0. The lane holds 4 of 16 cores.
        let run = Job {
            state: State::Running,
            started_ms: Some(0),
            ..tiny_job("r", 0)
        };
        let open = |cpu: u64, now_ms: i64| {
            let live = Live {
                per_job: vec![(
                    "r".into(),
                    Usage {
                        cpu,
                        mem: 0,
                        vram: 0,
                    },
                )],
                ..calm()
            };
            tiny_lane_open(&tiny_job("t", 1), &[&run], &mac(), &live, now_ms)
        };
        assert!(open(50, 10_000), "within its peak: room for the next");
        assert!(!open(450, 10_000), "live cpu past its peak fills the lane");
    }

    #[test]
    fn a_tiny_job_past_its_wall_time_leaves_the_lane() {
        let run: Vec<Job> = (0..4)
            .map(|i| Job {
                state: State::Running,
                started_ms: Some(0),
                ..tiny_job(&format!("r{i}"), 0)
            })
            .collect();
        let refs: Vec<&Job> = run.iter().collect();
        let open = |now_ms: i64| tiny_lane_open(&tiny_job("t", 1), &refs, &mac(), &calm(), now_ms);
        assert!(!open(10_000), "four one-core jobs fill the lane");
        assert!(open(15_001), "past the wall limit they are normal jobs");
    }

    #[test]
    fn macos_critical_pressure_blocks_with_plenty_available() {
        let snap = MemSnapshot {
            pressure: Pressure::Critical,
            unified: true,
            ..snap(50)
        };
        assert!(mem_admit(&snap, G, false).is_err());
        let linux = MemSnapshot {
            unified: false,
            ..snap
        };
        assert_eq!(
            mem_admit(&linux, G, false),
            Ok(()),
            "Linux PSI keeps the floor"
        );
        let live = Live {
            mem_pressure: true,
            mem_available: Some(50 * G),
            ..calm()
        };
        assert!(
            guard_block(&mac(), &live).is_some(),
            "macOS critical blocks"
        );
        let (why, _) = guard_block(&mac(), &live).unwrap();
        assert_eq!(mem_check(&why), "mem_pressure", "{why}");
        let linux_cap = Capacity {
            vram_is_ram: false,
            ..mac()
        };
        assert_eq!(guard_block(&linux_cap, &live), None);
    }

    #[test]
    fn an_unknown_block_label_still_reads() {
        let b: Block = serde_json::from_str("\"from_the_future\"").unwrap();
        assert_eq!(b, Block::Unknown);
    }

    fn small(j: Job) -> Job {
        Job {
            wall_p90_ms: Some(20_000),
            cpu_peak: Some(100),
            mem_peak: Some(100 << 20),
            typical_cpu: Some(0),
            settle_ms: Some(SETTLE_MS),
            ..j
        }
    }

    #[test]
    fn the_ceiling_is_ninety_with_the_start_line_below_it() {
        assert_eq!(CEILING_PCT, 90);
        assert_eq!(MEM_PCT, 90);
        assert_eq!(SIZE_PCT, 90);
        const { assert!(CPU_ADMIT_PCT < CEILING_PCT) };
        const { assert!(CPU_PINNED_PCT > CEILING_PCT) };
        let used = |mem_used_pct| Live {
            mem_used_pct,
            ..calm()
        };
        let me = job("a", 1, 1, State::Queued, 0);
        let run = started("r", 1, 0);
        let jobs = [run, me.clone()];
        assert_eq!(
            evaluate(&me, &jobs, &mac(), &used(89), 60_000),
            Decision::Start
        );
        assert!(waits(&evaluate(&me, &jobs, &mac(), &used(90), 60_000)));
    }

    #[test]
    fn small_short_needs_measured_history_on_all_three_axes() {
        let base = job("s", 1, 1, State::Queued, 0);
        assert!(!is_small_short(&base), "no history is never small");
        assert!(is_small_short(&small(base.clone())));
        let t = |f: fn(&mut Job)| {
            let mut j = small(base.clone());
            f(&mut j);
            is_small_short(&j)
        };
        assert!(!t(|j| j.wall_p90_ms = Some(SMALL_WALL_MS + 1)));
        assert!(!t(|j| j.cpu_peak = Some(201)));
        assert!(!t(|j| j.mem_peak = Some((1 << 30) + 1)));
        assert!(!t(|j| j.wall_p90_ms = None));
        assert!(
            !t(|j| j.settle_ms = Some(SETTLE_VM_MS)),
            "vm work is never small"
        );
    }

    #[test]
    fn a_small_short_runner_settles_in_seconds_not_ten() {
        let me = small(job("w", 1, 1, State::Queued, 1));
        let heavy_run = started("r", 8, 0);
        let small_run = small(started("r", 1, 0));
        let at =
            |run: &Job, now| evaluate(&me, &[run.clone(), me.clone()], &mac(), &on_mac(60), now);
        assert!(matches!(
            at(&heavy_run, 4_000),
            Decision::Wait {
                block: Block::Ramp,
                ..
            }
        ));
        assert_eq!(at(&small_run, 4_000), Decision::Start, "past 3 s");
        assert_eq!(
            settle_window(&small_run),
            (SETTLE_SMALL_MS, SETTLE_SMALL_MAX_MS)
        );
        assert_eq!(settle_window(&heavy_run), (SETTLE_MS, SETTLE_MS));
    }

    #[test]
    fn a_small_short_job_starts_up_to_the_ceiling_a_big_one_waits_at_the_start_line() {
        let run = started("r", 16, 0);
        let small_me = Job {
            cpu_peak: Some(10),
            ..small(job("w", 1, 1, State::Queued, 1))
        };
        let big_me = Job {
            typical_cpu: Some(0),
            ..job("b", 1, 1, State::Queued, 1)
        };
        let live = on_mac(CPU_ADMIT_PCT + 1);
        let go = |me: &Job| evaluate(me, &[run.clone(), me.clone()], &mac(), &live, 60_000);
        assert_eq!(go(&small_me), Decision::Start);
        assert!(matches!(
            go(&big_me),
            Decision::Wait {
                block: Block::CpuPct,
                ..
            }
        ));
        let at_ceiling = on_mac(CEILING_PCT);
        assert!(matches!(
            evaluate(
                &small_me,
                &[run, small_me.clone()],
                &mac(),
                &at_ceiling,
                60_000
            ),
            Decision::Wait {
                block: Block::CpuPct,
                ..
            }
        ));
    }

    #[test]
    fn cold_and_vm_jobs_keep_the_long_settle_window() {
        assert_eq!(settle_window_ms(false, None), SETTLE_COLD_MS);
        assert_eq!(settle_window_ms(true, Some(0)), SETTLE_VM_MS);
        let cold = job("c", 4, 1, State::Running, 0);
        assert_eq!(settle_window(&cold), (SETTLE_MS, SETTLE_MS));
    }

    fn hundred(used_pct: u64) -> MemSnapshot {
        MemSnapshot {
            total: 100 * G,
            available: (100 - used_pct) * G,
            ..snap(0)
        }
    }

    #[test]
    fn memory_with_mem_available_set_admits_at_89_percent_and_blocks_at_90() {
        let live = |used_pct: u64| Live {
            mem_used_pct: used_pct,
            mem_available: Some((100 - used_pct) * G),
            ..calm()
        };
        let cap = Capacity {
            mem: 100 * G,
            ..mac()
        };
        // The guard lets both through (more than the hard floor is available); the room gate decides.
        assert!(guard_block(&cap, &live(89)).is_none());
        assert!(guard_block(&cap, &live(90)).is_none());
        assert_eq!(mem_admit(&hundred(89), G / 2, false), Ok(()));
        assert_eq!(mem_admit(&hundred(89), G, false), Ok(()));
        assert!(mem_admit(&hundred(89), 2 * G, false).is_err());
        assert!(mem_admit(&hundred(90), G / 2, false).is_err());
        assert!(mem_admit(&hundred(90), 1, false).is_err());
    }

    #[test]
    fn express_lane_stacking_stops_at_the_ninety_percent_ceiling() {
        let mut snap = hundred(80);
        let mut started = 0;
        while mem_admit(&snap, G / 4, false).is_ok() {
            snap.hold_full += G / 4;
            snap.available -= G / 4;
            started += 1;
            assert!(started < 1_000, "never stops");
        }
        assert!(started > 0);
        let used = 100 * G - snap.available;
        assert!(used <= 90 * G, "projected {used} past 90%");
        assert!(used > 80 * G, "stopped early at {used}");
    }

    #[test]
    fn twenty_small_jobs_in_one_settle_window_stay_under_the_ceiling() {
        let cap = mac();
        let live = on_mac(0);
        let mut jobs: Vec<Job> = Vec::new();
        for i in 0..20 {
            jobs.push(small(job(&format!("s{i}"), 1, 1, State::Queued, i)));
        }
        let mut now = 1_000;
        for i in 0..20 {
            let me = jobs[i].clone();
            if matches!(evaluate(&me, &jobs, &cap, &live, now), Decision::Start) {
                jobs[i].state = State::Running;
                jobs[i].started_ms = Some(now);
            }
            now += 10;
        }
        let running: Vec<&Job> = jobs.iter().filter(|j| j.state == State::Running).collect();
        assert_ne!(running.len(), 0);
        let cpu: u64 = running.iter().map(|j| job_peak_centi(j, &cap)).sum();
        assert!(
            cpu <= centi(cap.cpu) * CEILING_PCT / 100,
            "projected {cpu} centi-cores past the ceiling"
        );
        let mem: u64 = running.iter().map(|j| j.mem_peak.unwrap_or(0)).sum();
        assert!(mem <= cap.mem / 100 * CEILING_PCT);
        assert!(running.len() < 20, "all 20 started in one window");
    }

    fn unseen(id: &str, enq: i64) -> Job {
        Job {
            mem_unseen: true,
            typical_cpu: Some(1),
            ..job(id, 1, 1, State::Queued, enq)
        }
    }

    #[test]
    fn unseen_memory_holds_a_reserve_until_it_had_time_to_show() {
        let j = Job {
            state: State::Running,
            started_ms: Some(1_000),
            ..unseen("u", 0)
        };
        assert!(is_cold(&j));
        let hold = |j: &Job, live, now| job_mem_hold(j, live, now, 48 * G);
        assert_eq!(hold(&j, 0, 1_000), (6 * G, 0));
        assert_eq!(
            hold(&j, G / 4, 1_000 + MEM_SHOWS_MS - 1),
            (6 * G - G / 4, 0)
        );
        assert_eq!(
            hold(&j, G / 4, 1_000 + MEM_SHOWS_MS),
            (G - G / 4, 0),
            "the learned ask"
        );
        assert_eq!(hold(&j, 3 * G, 1_000 + MEM_SHOWS_MS), (0, 0));
        let plain = Job {
            mem_unseen: false,
            ..j.clone()
        };
        assert_eq!(hold(&plain, 0, 600_000), (12 * G, 0), "a cold job keeps it");
        // Trees just over the cold default show a peak, but not the memory outside: same reserve, then the learned hold.
        for (ask, want) in [
            (2 * G, 6 * G),
            (3 * G, 6 * G),
            (6 * G, 6 * G),
            (8 * G, 8 * G),
        ] {
            let seen = Job {
                weights: Weights {
                    mem: ask,
                    ..j.weights
                },
                mem_peak: Some(ask),
                mem_peak_at_ms: Some(10_000),
                ..j.clone()
            };
            assert!(!is_cold(&seen));
            assert_eq!(job_reserve(&seen, 48 * G), want, "{ask}");
            assert_eq!(hold(&seen, G, 1_000 + MEM_SHOWS_MS - 1), (want - G, 0));
            let learned = Job {
                mem_unseen: false,
                ..seen.clone()
            };
            let after = 1_000 + MEM_SHOWS_MS;
            assert_eq!(hold(&seen, G, after), hold(&learned, G, after), "{ask}");
        }
        assert_eq!(unseen_reserve(8 * G, 64 * G), 8 * G, "never under the ask");
        assert_eq!(unseen_reserve(G, 16 * G), 4 * G, "nor over a cold job's");
    }

    #[test]
    fn jobs_with_unseen_memory_start_one_by_one_as_the_memory_shows() {
        // 14G available less the slack (2.4G) is room for one reserve of 6G, not for two.
        let rig = Capacity {
            mem: 48 * G,
            ..mac()
        };
        let live = |avail: u64| Live {
            mem_available: Some(avail * G),
            ..on_mac(10)
        };
        let first = Job {
            state: State::Running,
            started_ms: Some(0),
            ..unseen("a", 0)
        };
        let next = unseen("b", 1);
        let jobs = [first, next.clone()];
        let blocked = |avail, now| {
            matches!(
                evaluate(&next, &jobs, &rig, &live(avail), now),
                Decision::Wait {
                    block: Block::Mem,
                    ..
                }
            )
        };
        assert!(blocked(14, MEM_SHOWS_MS - 1), "nothing shows yet");
        assert!(!blocked(14, MEM_SHOWS_MS), "it never used more");
        assert!(
            blocked(8, MEM_SHOWS_MS),
            "it did: the available memory says so"
        );
    }
}
