//! `admit report`: how busy the machine was against idle, where the waste was, and what to change.
//!
//! Reads the finest data that covers the window (raw samples, 5-minute rollups, hourly rollups, see `Tier`),
//! turns every tier into the same `Slice`s, and computes one `Report`. Nothing here reads the clock: `now`
//! is the caller's, and every list is sorted, so the same files give byte-identical output.
//! Missing data is never guessed: the coverage figures say how much of the window has samples.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;
use std::path::Path;

use jiff::Timestamp;
use serde_json::{Value, json};

use crate::log::{self, Event};
use crate::report::fmt_dur;
use crate::sizes::fmt_size;
use crate::store::{self, Raw, RollKind, Rollup};

pub const SCHEMA: &str = "admit.report/1";

/// The CPU target is 85-90%; 90% is the ceiling.
const TARGET_LOW_PCT: u64 = 85;
const TARGET_HIGH_PCT: u64 = 90;
/// Under this CPU the machine counts as lulled.
const LOW_USE_PCT: u64 = 20;
const MIN_LULL_MS: u64 = 900_000;
const MAX_GAP_MS: i64 = 60_000;
const DEFAULT_GAP_MS: i64 = 30_000;
/// Samples further apart than this do not join a lull.
const JOIN_GAP_MS: i64 = 120_000;
const FAST_FAIL_MS: u64 = 30_000;
const TOP_COMMANDS: usize = 10;
const TEXT_COMMANDS: usize = 5;
const TOP_LULLS: usize = 5;

const HINT_MEM_BLOCKED_MS: u64 = 300_000;
const HINT_ASK_RATIO: f64 = 1.5;
const HINT_ASK_MIN_RUNS: u64 = 5;
const HINT_FAIL_FAST_MIN_RUNS: u64 = 5;
const HINT_ASK_MIN_EXCESS: u64 = 512 << 20;
const HINT_OUTSIDE_PCT: u64 = 40;
const HINT_EMPTY_LULL_MS: u64 = 3_600_000;
const HINT_FAIL_FAST_PCT: u64 = 30;
const HINT_IDLE_WAIT_PCT: u64 = 25;
const HINT_IDLE_WAIT_MIN_MS: u64 = 600_000;
const HINT_SWAP_MS: u64 = 300_000;
const HINT_PER_KIND: usize = 3;
const HINT_COVERAGE_PCT: u64 = 90;

/// Which data a window reads: up to 24 h raw samples, up to 30 d 5-minute rollups, longer hourly rollups.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    Raw,
    Five,
    Hour,
}

impl Tier {
    #[must_use]
    pub const fn for_window(window_ms: i64) -> Self {
        if window_ms <= store::DAY_MS {
            Self::Raw
        } else if window_ms <= 30 * store::DAY_MS {
            Self::Five
        } else {
            Self::Hour
        }
    }

    const fn name(self) -> &'static str {
        match self {
            Self::Raw => "raw",
            Self::Five => "5m",
            Self::Hour => "1h",
        }
    }

    const fn bucket_s(self) -> u64 {
        match self {
            Self::Raw => 0,
            Self::Five => 300,
            Self::Hour => 3600,
        }
    }

    /// Rollup families to try for a day, finest first; days with none fall back to raw samples.
    const fn chain(self) -> &'static [RollKind] {
        match self {
            Self::Raw => &[],
            Self::Five => &[RollKind::Five],
            Self::Hour => &[RollKind::Hour, RollKind::Five],
        }
    }
}

/// One span of time, from one raw sample or one rollup bucket. Times are milliseconds.
#[derive(Debug, Clone)]
struct Slice {
    /// Where the slice came from.
    src: Tier,
    t: i64,
    span: u64,
    cpu_mean: u64,
    cpu_hi: u64,
    /// Percent of RAM in use: the mean, and the worst the bucket reached.
    mem_mean: Option<u64>,
    mem_hi: Option<u64>,
    ram_mb: Option<u64>,
    wait: u64,
    idle: u64,
    swap: u64,
    press: u64,
    mem_blocked: u64,
    blocked: BTreeMap<String, u64>,
    outside: Vec<(String, u64)>,
}

fn pct_of(part: u64, whole: u64) -> u64 {
    (part * 100 + whole / 2).checked_div(whole).unwrap_or(0)
}

fn is_mem(key: &str) -> bool {
    key.starts_with("mem")
}

fn raw_slice(s: &Raw, span: u64) -> Slice {
    let waiting = s.wait > 0;
    let on = |c: bool| if c { span } else { 0 };
    let ram_mb = (s.used_mb > 0 && s.mem_pct > 0).then(|| s.used_mb * 100 / s.mem_pct);
    Slice {
        src: Tier::Raw,
        t: s.t,
        span,
        cpu_mean: s.cpu.min(100),
        cpu_hi: s.cpu.min(100),
        mem_mean: Some(s.mem_pct.min(100)),
        mem_hi: Some(s.mem_pct.min(100)),
        ram_mb,
        wait: on(waiting),
        idle: on(waiting && s.cpu < TARGET_HIGH_PCT),
        swap: on(s.swap),
        press: on(s.press > 0),
        mem_blocked: on(waiting && s.blocked.iter().any(|(k, c)| *c > 0 && is_mem(k))),
        blocked: if waiting {
            s.blocked
                .iter()
                .filter(|(_, c)| **c > 0)
                .map(|(k, _)| (k.clone(), span))
                .collect()
        } else {
            BTreeMap::new()
        },
        outside: s.top_outside.clone(),
    }
}

fn roll_slice(r: &Rollup, kind: RollKind) -> Slice {
    let src = match kind {
        RollKind::Five => Tier::Five,
        RollKind::Hour => Tier::Hour,
    };
    let span = u64::try_from(kind.bucket_ms()).unwrap_or(0);
    let ms = |v: Option<u64>| v.unwrap_or(0) * 1000;
    let known = r.avail_mb != [0; 3];
    let share = |avail: u64| pct_of(r.used_mb, r.used_mb + avail);
    // The worst the bucket reached: RAM minus the lowest available memory. RAM is estimated from the means.
    let ram = r.used_mb + r.avail_mb[1];
    let worst = pct_of(ram.saturating_sub(r.avail_mb[0]), ram);
    let blocked: BTreeMap<String, u64> = r
        .blocked_s
        .iter()
        .map(|(k, s)| (k.clone(), s * 1000))
        .collect();
    Slice {
        src,
        t: r.t,
        span,
        cpu_mean: r.cpu_pct[1].min(100),
        cpu_hi: r.cpu_pct[2].min(100),
        mem_mean: known.then(|| share(r.avail_mb[1])),
        mem_hi: known.then_some(worst.min(100)),
        ram_mb: known.then_some(ram),
        wait: ms(r.wait_s),
        idle: ms(r.idle_s),
        swap: ms(r.swap_s),
        press: ms(r.press_s),
        mem_blocked: blocked
            .iter()
            .filter(|(k, _)| is_mem(k))
            .map(|(_, v)| *v)
            .max()
            .unwrap_or(0),
        blocked,
        outside: r.top_outside.clone(),
    }
}

/// A sample the pre-0.6 versions wrote into the monthly history file, as far as it can fill a `Raw`.
fn legacy_raw(e: &Event) -> Option<Raw> {
    let Event::Sample {
        ts,
        cpu_pct,
        mem_pct,
        load1,
        running,
        waiting,
        blocked,
        mem_avail,
        pressure,
        ..
    } = e
    else {
        return None;
    };
    Some(Raw {
        t: ts.as_millisecond(),
        cpu: *cpu_pct,
        mem_pct: *mem_pct,
        used_mb: 0,
        avail_mb: mem_avail.map(|b| b >> 20),
        swap: false,
        press: match pressure.as_deref() {
            Some("critical") => 2,
            Some("warn") => 1,
            _ => 0,
        },
        load1: *load1,
        run: *running,
        wait: *waiting,
        blocked: blocked.clone(),
        rsv_cpu: 0,
        rsv_mb: 0,
        hold_mb: None,
        job_cpu_pct: 0,
        job_mb: 0,
        daemon_mb: None,
        top_outside: Vec::new(),
    })
}

/// Raw samples in the window, oldest first: the daily files, plus older samples from the monthly history
/// files for the time before the first daily sample.
fn raw_samples(base: &Path, hist: &[Event], from_ms: i64, until_ms: i64) -> Vec<Raw> {
    let daily = store::read_raw_since(base, from_ms);
    let first = daily.first().map_or(i64::MAX, |s| s.t);
    let mut all: Vec<Raw> = hist
        .iter()
        .filter_map(legacy_raw)
        .filter(|s| s.t < first)
        .chain(daily)
        .filter(|s| s.t >= from_ms && s.t <= until_ms)
        .collect();
    all.sort_by_key(|s| s.t);
    all
}

fn raw_slices(raw: &[Raw]) -> Vec<Slice> {
    raw.iter()
        .enumerate()
        .map(|(i, s)| {
            let gap = raw
                .get(i + 1)
                .map_or(DEFAULT_GAP_MS, |n| (n.t - s.t).clamp(0, MAX_GAP_MS));
            raw_slice(s, u64::try_from(gap).unwrap_or(0))
        })
        .collect()
}

/// The rollup rows of the window, read once per report.
struct Rolls {
    five: Vec<Rollup>,
    hour: Vec<Rollup>,
}

impl Rolls {
    fn of(&self, kind: RollKind) -> &[Rollup] {
        match kind {
            RollKind::Five => &self.five,
            RollKind::Hour => &self.hour,
        }
    }
}

/// The slices a tier reads: rollups per UTC day (the finest family that has the day), raw samples for days
/// without rollups (today, and days from before the rollups existed).
fn slices_for(rolls: &Rolls, tier: Tier, raw: &[Raw], until_ms: i64) -> Vec<Slice> {
    let mut filled: BTreeSet<String> = BTreeSet::new();
    let mut out: Vec<Slice> = Vec::new();
    for kind in tier.chain() {
        let mut by_day: BTreeMap<String, Vec<Slice>> = BTreeMap::new();
        for r in rolls.of(*kind) {
            by_day
                .entry(store::day_of(r.t))
                .or_default()
                .push(roll_slice(r, *kind));
        }
        for (day, slices) in by_day {
            if filled.insert(day) {
                out.extend(slices);
            }
        }
    }
    out.extend(
        raw_slices(raw)
            .into_iter()
            .filter(|s| s.t < until_ms && !filled.contains(&store::day_of(s.t))),
    );
    out.sort_by_key(|s| s.t);
    out
}

/// Nearest-rank percentile of `(value, weight)` pairs.
fn weighted(mut v: Vec<(u64, u64)>, pct: u64) -> Option<u64> {
    v.sort_unstable();
    let total: u64 = v.iter().map(|(_, w)| w).sum();
    if total == 0 {
        return None;
    }
    let need = (total * pct).div_ceil(100).max(1);
    let mut cum = 0;
    for (value, w) in &v {
        cum += w;
        if cum >= need {
            return Some(*value);
        }
    }
    v.last().map(|(value, _)| *value)
}

#[derive(Debug, Clone, Default)]
pub struct Cmd {
    pub command: String,
    pub runs: u64,
    pub run_ms: u64,
    pub starts: u64,
    pub wait_ms: u64,
    pub ask_sum: u64,
    pub peak_sum: u64,
    pub peak_runs: u64,
    pub fails: u64,
    pub fast_fails: u64,
}

impl Cmd {
    #[expect(clippy::cast_precision_loss)]
    fn ask_peak(&self) -> Option<f64> {
        (self.peak_sum > 0).then(|| self.ask_sum as f64 / self.peak_sum as f64)
    }
}

#[derive(Debug, Clone)]
pub struct Lull {
    pub start_ms: i64,
    pub ms: u64,
    pub queued_ms: u64,
    pub cpu_mean_pct: u64,
}

impl Lull {
    const fn queued(&self) -> bool {
        self.queued_ms * 2 >= self.ms
    }
}

#[derive(Debug, Clone)]
pub struct Hint {
    pub id: String,
    pub severity: &'static str,
    pub message: String,
    pub evidence: Value,
}

/// One tier of data actually read, and how much of the window it covers.
#[derive(Debug, Clone)]
pub struct Used {
    pub tier: Tier,
    pub slices: usize,
    pub ms: u64,
}

#[derive(Debug, Clone)]
pub struct Report {
    pub from_ms: i64,
    pub until_ms: i64,
    /// The tier the window asked for.
    pub tier: Tier,
    /// The tiers actually read, sorted by name.
    pub used: Vec<Used>,
    pub slices: usize,
    pub covered_ms: u64,
    pub mem_covered_ms: u64,
    pub jobs_pct: u64,
    pub cpu_mean: u64,
    pub cpu_p50: u64,
    pub cpu_p95: u64,
    pub mem_p50: u64,
    pub mem_p95: u64,
    pub at_target_ms: u64,
    pub busy_ms: u64,
    pub idle_ms: u64,
    pub wait_ms: u64,
    pub idle_wait_ms: u64,
    pub empty_lull_ms: u64,
    pub swap_ms: u64,
    pub press_ms: u64,
    pub mem_blocked_ms: u64,
    pub blockers: BTreeMap<String, u64>,
    pub jobs: u64,
    pub job_wait_ms: u64,
    pub job_wait_p50: u64,
    pub job_wait_p95: u64,
    pub job_reasons: BTreeMap<String, u64>,
    pub by_run: Vec<Cmd>,
    pub by_wait: Vec<Cmd>,
    pub ask_sum: u64,
    pub peak_sum: u64,
    pub ask_runs: u64,
    pub outside_top: Vec<(String, u64)>,
    pub outside_p50: Option<u64>,
    pub outside_p95: Option<u64>,
    pub lulls: Vec<Lull>,
    pub hints: Vec<Hint>,
}

fn overlap(s: &Slice, from_ms: i64, until_ms: i64) -> u64 {
    let end = s.t + i64::try_from(s.span).unwrap_or(0);
    u64::try_from((end.min(until_ms) - s.t.max(from_ms)).max(0)).unwrap_or(0)
}

/// The slice cut to the window: its time-based totals scale with the part inside, so edge buckets and the
/// last sample's default span never put more waiting than covered time into the report.
fn clipped(s: &Slice, from_ms: i64, until_ms: i64) -> Slice {
    let ov = overlap(s, from_ms, until_ms);
    if ov >= s.span {
        return s.clone();
    }
    let scale = |v: u64| (v * ov + s.span / 2).checked_div(s.span).unwrap_or(0);
    Slice {
        t: s.t.max(from_ms),
        span: ov,
        wait: scale(s.wait),
        idle: scale(s.idle),
        swap: scale(s.swap),
        press: scale(s.press),
        mem_blocked: scale(s.mem_blocked),
        blocked: s
            .blocked
            .iter()
            .map(|(k, v)| (k.clone(), scale(*v)))
            .collect(),
        ..s.clone()
    }
}

fn lulls(slices: &[Slice]) -> Vec<Lull> {
    let mut out: Vec<Lull> = Vec::new();
    let mut cur: Option<(i64, i64, u64, u64)> = None;
    let mut close = |c: &mut Option<(i64, i64, u64, u64)>| {
        if let Some((start, end, queued, cpu_ms)) = c.take() {
            let ms = u64::try_from(end - start).unwrap_or(0);
            if ms >= MIN_LULL_MS {
                out.push(Lull {
                    start_ms: start,
                    ms,
                    queued_ms: queued,
                    cpu_mean_pct: cpu_ms / ms.max(1),
                });
            }
        }
    };
    for s in slices {
        let end = s.t + i64::try_from(s.span).unwrap_or(0);
        if s.cpu_mean >= LOW_USE_PCT {
            close(&mut cur);
            continue;
        }
        match &mut cur {
            Some((_, e, queued, cpu_ms)) if s.t - *e <= JOIN_GAP_MS => {
                *e = end;
                *queued += s.wait;
                *cpu_ms += s.cpu_mean * s.span;
            }
            _ => {
                close(&mut cur);
                cur = Some((s.t, end, s.wait, s.cpu_mean * s.span));
            }
        }
    }
    close(&mut cur);
    out.sort_by(|a, b| b.ms.cmp(&a.ms).then(a.start_ms.cmp(&b.start_ms)));
    out.truncate(TOP_LULLS);
    out
}

struct JobStats {
    cmds: BTreeMap<String, Cmd>,
    waits: Vec<(u64, u64)>,
    reasons: BTreeMap<String, u64>,
}

fn job_stats(hist: &[Event], from_ms: i64, until_ms: i64) -> JobStats {
    let mut st = JobStats {
        cmds: BTreeMap::new(),
        waits: Vec::new(),
        reasons: BTreeMap::new(),
    };
    for e in hist {
        let ts = e.ts().as_millisecond();
        if ts < from_ms || ts > until_ms {
            continue;
        }
        match e {
            Event::Started {
                job,
                wait_ms,
                reasons,
                ..
            } => {
                let c = st.cmds.entry(job.command.clone()).or_default();
                c.starts += 1;
                c.wait_ms += wait_ms;
                st.waits.push((*wait_ms, 1));
                for r in reasons {
                    *st.reasons.entry(r.reason.name().to_string()).or_default() += r.ms;
                }
            }
            Event::Finished {
                job,
                exit,
                wall_ms,
                peak_rss,
                ..
            } => {
                let c = st.cmds.entry(job.command.clone()).or_default();
                c.runs += 1;
                c.run_ms += wall_ms;
                if *peak_rss > 0 {
                    c.ask_sum += job.mem;
                    c.peak_sum += peak_rss;
                    c.peak_runs += 1;
                }
                if *exit != 0 {
                    c.fails += 1;
                    if *wall_ms < FAST_FAIL_MS {
                        c.fast_fails += 1;
                    }
                }
            }
            Event::Queued { .. } | Event::Sample { .. } => {}
        }
    }
    for (name, c) in &mut st.cmds {
        c.command.clone_from(name);
    }
    st
}

fn top(cmds: &BTreeMap<String, Cmd>, key: fn(&Cmd) -> u64) -> Vec<Cmd> {
    let mut v: Vec<Cmd> = cmds.values().filter(|c| key(c) > 0).cloned().collect();
    v.sort_by(|a, b| key(b).cmp(&key(a)).then_with(|| a.command.cmp(&b.command)));
    v.truncate(TOP_COMMANDS);
    v
}

fn outside_summary(slices: &[Slice]) -> (Vec<(String, u64)>, Option<u64>, Option<u64>) {
    let mut peak: BTreeMap<String, u64> = BTreeMap::new();
    let mut shares: Vec<(u64, u64)> = Vec::new();
    for s in slices {
        for (name, mb) in &s.outside {
            let p = peak.entry(name.clone()).or_default();
            *p = (*p).max(*mb);
        }
        if let (Some(ram), false) = (s.ram_mb, s.outside.is_empty()) {
            let held: u64 = s.outside.iter().map(|(_, mb)| mb).sum();
            shares.push((pct_of(held, ram).min(100), s.span));
        }
    }
    let mut top: Vec<(String, u64)> = peak.into_iter().collect();
    top.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    top.truncate(3);
    (top, weighted(shares.clone(), 50), weighted(shares, 95))
}

#[must_use]
pub fn build(base: &Path, from_ms: i64, until_ms: i64) -> Report {
    let tier = Tier::for_window(until_ms - from_ms);
    let since_ts = Timestamp::from_millisecond(from_ms).unwrap_or_default();
    let hist = log::read_history_since(base, since_ts);
    let raw = raw_samples(base, &hist, from_ms, until_ms);
    let rolls = if tier == Tier::Raw {
        Rolls {
            five: Vec::new(),
            hour: Vec::new(),
        }
    } else {
        Rolls {
            five: store::read_rollups(base, RollKind::Five, from_ms, until_ms),
            hour: store::read_rollups(base, RollKind::Hour, from_ms, until_ms),
        }
    };
    let cut =
        |v: Vec<Slice>| -> Vec<Slice> { v.iter().map(|s| clipped(s, from_ms, until_ms)).collect() };
    let slices = cut(slices_for(&rolls, tier, &raw, until_ms));
    let outside_src = if tier == Tier::Raw {
        slices.clone()
    } else {
        cut(slices_for(&rolls, Tier::Hour, &raw, until_ms))
    };
    let jobs_pct = log::oldest_event_ms(base).map_or(0, |oldest| {
        let window = u64::try_from(until_ms - from_ms).unwrap_or(1).max(1);
        pct_of(
            u64::try_from(until_ms - oldest.max(from_ms)).unwrap_or(0),
            window,
        )
        .min(100)
    });
    let js = job_stats(&hist, from_ms, until_ms);
    compute(
        tier,
        from_ms,
        until_ms,
        &slices,
        &outside_src,
        jobs_pct,
        &js,
    )
}

fn compute(
    tier: Tier,
    from_ms: i64,
    until_ms: i64,
    slices: &[Slice],
    outside_src: &[Slice],
    jobs_pct: u64,
    js: &JobStats,
) -> Report {
    let w = |s: &Slice| overlap(s, from_ms, until_ms);
    let covered_ms: u64 = slices.iter().map(w).sum();
    let mem_covered_ms: u64 = slices.iter().filter(|s| s.mem_mean.is_some()).map(w).sum();
    let weighted_of = |f: fn(&Slice) -> Option<u64>, pct: u64| {
        weighted(
            slices
                .iter()
                .filter_map(|s| f(s).map(|v| (v, w(s))))
                .collect(),
            pct,
        )
        .unwrap_or(0)
    };
    let cpu_mean = slices.iter().map(|s| s.cpu_mean * w(s)).sum::<u64>() / covered_ms.max(1);
    let busy_ms = slices.iter().map(|s| s.cpu_mean * w(s)).sum::<u64>() / 100;
    let mut blockers: BTreeMap<String, u64> = BTreeMap::new();
    for s in slices {
        for (k, ms) in &s.blocked {
            *blockers.entry(k.clone()).or_default() += ms;
        }
    }
    let lull_list = lulls(slices);
    let empty_lull_ms = lull_list.iter().filter(|l| !l.queued()).map(|l| l.ms).sum();
    let (outside_top, outside_p50, outside_p95) = outside_summary(outside_src);
    let mut waits = js.waits.clone();
    waits.sort_unstable();
    let by_run = top(&js.cmds, |c| c.run_ms);
    let by_wait = top(&js.cmds, |c| c.wait_ms);
    let mut used: BTreeMap<&'static str, Used> = BTreeMap::new();
    for s in slices {
        let u = used.entry(s.src.name()).or_insert(Used {
            tier: s.src,
            slices: 0,
            ms: 0,
        });
        u.slices += 1;
        u.ms += s.span;
    }
    let mut r = Report {
        from_ms,
        until_ms,
        tier,
        used: used.into_values().collect(),
        slices: slices.len(),
        covered_ms,
        mem_covered_ms,
        jobs_pct,
        cpu_mean,
        cpu_p50: weighted_of(|s| Some(s.cpu_mean), 50),
        cpu_p95: weighted_of(|s| Some(s.cpu_hi), 95),
        mem_p50: weighted_of(|s| s.mem_mean, 50),
        mem_p95: weighted_of(|s| s.mem_hi, 95),
        at_target_ms: slices
            .iter()
            .filter(|s| s.cpu_mean >= TARGET_LOW_PCT)
            .map(w)
            .sum(),
        busy_ms,
        idle_ms: covered_ms.saturating_sub(busy_ms),
        wait_ms: slices.iter().map(|s| s.wait).sum(),
        idle_wait_ms: slices.iter().map(|s| s.idle).sum(),
        empty_lull_ms,
        swap_ms: slices.iter().map(|s| s.swap).sum(),
        press_ms: slices.iter().map(|s| s.press).sum(),
        mem_blocked_ms: slices.iter().map(|s| s.mem_blocked).sum(),
        blockers,
        jobs: u64::try_from(js.waits.len()).unwrap_or(0),
        job_wait_ms: js.waits.iter().map(|(v, _)| v).sum(),
        job_wait_p50: weighted(js.waits.clone(), 50).unwrap_or(0),
        job_wait_p95: weighted(js.waits.clone(), 95).unwrap_or(0),
        job_reasons: js.reasons.clone(),
        by_run,
        by_wait,
        ask_sum: js.cmds.values().map(|c| c.ask_sum).sum(),
        peak_sum: js.cmds.values().map(|c| c.peak_sum).sum(),
        ask_runs: js.cmds.values().map(|c| c.peak_runs).sum(),
        outside_top,
        outside_p50,
        outside_p95,
        lulls: lull_list,
        hints: Vec::new(),
    };
    r.hints = hints(&r, &js.cmds);
    r
}

fn round2(x: f64) -> f64 {
    (x * 100.0).round() / 100.0
}

fn secs(ms: u64) -> u64 {
    (ms + 500) / 1000
}

/// The worst few per kind, by their weight (most first, then by id), each told how many were flagged.
fn worst(mut v: Vec<(u64, Hint)>) -> Vec<Hint> {
    v.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.id.cmp(&b.1.id)));
    let total = v.len();
    v.into_iter()
        .take(HINT_PER_KIND)
        .map(|(_, mut h)| {
            if let Some(o) = h.evidence.as_object_mut() {
                o.insert("flagged_commands".into(), json!(total));
            }
            h
        })
        .collect()
}

/// Order in the report: what wastes the most first.
fn hint_rank(id: &str) -> usize {
    let kind = id.split(':').next().unwrap_or(id);
    [
        "idle-while-waiting",
        "mem-blocked-below-target",
        "ask-over-peak",
        "outside-memory-high",
        "fails-fast",
        "swapping",
        "idle-empty-queue",
        "coverage-low",
    ]
    .iter()
    .position(|k| *k == kind)
    .unwrap_or(usize::MAX)
}

fn hint(id: &str, severity: &'static str, message: String, evidence: Value) -> Hint {
    Hint {
        id: id.to_string(),
        severity,
        message,
        evidence,
    }
}

fn mb_of(bytes: u64) -> u64 {
    bytes >> 20
}

fn mb_text(mb: u64) -> String {
    fmt_size(mb << 20)
}

#[expect(clippy::too_many_lines)]
fn hints(r: &Report, cmds: &BTreeMap<String, Cmd>) -> Vec<Hint> {
    let mut v: Vec<Hint> = Vec::new();
    let window_ms = u64::try_from(r.until_ms - r.from_ms).unwrap_or(1).max(1);
    let coverage = pct_of(r.covered_ms, window_ms).min(100);
    if coverage < HINT_COVERAGE_PCT {
        v.push(hint(
            "coverage-low",
            "info",
            format!(
                "Samples cover {coverage}% of the window, so every figure describes only that part. Run `admit service install` so idle time is sampled too."
            ),
            json!({"sample_pct": coverage, "sample_s": secs(r.covered_ms)}),
        ));
    }
    if r.mem_blocked_ms >= HINT_MEM_BLOCKED_MS && r.mem_covered_ms > 0 && r.mem_p95 < TARGET_LOW_PCT
    {
        v.push(hint(
            "mem-blocked-below-target",
            "warn",
            format!(
                "Memory checks held jobs for {} while RAM p95 was only {}% (target {TARGET_LOW_PCT}-{TARGET_HIGH_PCT}%). Asks are probably too large: check `admit why` for the top waiting commands.",
                fmt_dur(r.mem_blocked_ms),
                r.mem_p95
            ),
            json!({"mem_blocked_s": secs(r.mem_blocked_ms), "mem_p95_pct": r.mem_p95, "target_low_pct": TARGET_LOW_PCT}),
        ));
    }
    if r.wait_ms >= HINT_IDLE_WAIT_MIN_MS && pct_of(r.idle_wait_ms, r.wait_ms) > HINT_IDLE_WAIT_PCT
    {
        let worst = r
            .blockers
            .iter()
            .max_by(|a, b| a.1.cmp(b.1).then_with(|| b.0.cmp(a.0)))
            .map_or_else(String::new, |(k, _)| format!(" Most common blocker: {k}."));
        v.push(hint(
            "idle-while-waiting",
            "warn",
            format!(
                "CPU was under {TARGET_HIGH_PCT}% for {} of the {} that jobs waited ({}%).{worst}",
                fmt_dur(r.idle_wait_ms),
                fmt_dur(r.wait_ms),
                pct_of(r.idle_wait_ms, r.wait_ms)
            ),
            json!({"idle_while_waiting_s": secs(r.idle_wait_ms), "waiting_s": secs(r.wait_ms), "idle_pct": pct_of(r.idle_wait_ms, r.wait_ms)}),
        ));
    }
    let mut asks: Vec<(u64, Hint)> = Vec::new();
    let mut fails: Vec<(u64, Hint)> = Vec::new();
    for c in cmds.values() {
        if let Some(ratio) = c.ask_peak() {
            let excess = c.ask_sum.saturating_sub(c.peak_sum) / c.peak_runs.max(1);
            if ratio > HINT_ASK_RATIO
                && c.peak_runs >= HINT_ASK_MIN_RUNS
                && excess >= HINT_ASK_MIN_EXCESS
            {
                asks.push((c.ask_sum.saturating_sub(c.peak_sum), hint(
                    &format!("ask-over-peak:{}", c.command),
                    "warn",
                    format!(
                        "`{}` asks {} of memory on average but peaks at {} ({:.1}x over {} runs). Run `admit why {}` to see where the ask comes from.",
                        c.command,
                        fmt_size(c.ask_sum / c.peak_runs),
                        fmt_size(c.peak_sum / c.peak_runs),
                        ratio,
                        c.peak_runs,
                        c.command
                    ),
                    json!({"ask_over_peak": round2(ratio), "runs": c.peak_runs, "mean_ask_mb": mb_of(c.ask_sum / c.peak_runs), "mean_peak_mb": mb_of(c.peak_sum / c.peak_runs)}),
                )));
            }
        }
        if c.runs >= HINT_FAIL_FAST_MIN_RUNS && pct_of(c.fast_fails, c.runs) > HINT_FAIL_FAST_PCT {
            fails.push((c.fast_fails, hint(
                &format!("fails-fast:{}", c.command),
                "warn",
                format!(
                    "`{}` failed in under {} in {} of {} runs ({}%): its quick failures teach admit nothing and may hide a broken setup.",
                    c.command,
                    fmt_dur(FAST_FAIL_MS),
                    c.fast_fails,
                    c.runs,
                    pct_of(c.fast_fails, c.runs)
                ),
                json!({"fast_fails": c.fast_fails, "runs": c.runs, "fast_fail_pct": pct_of(c.fast_fails, c.runs)}),
            )));
        }
    }
    v.extend(worst(asks));
    v.extend(worst(fails));
    if let Some(p50) = r.outside_p50.filter(|p| *p > HINT_OUTSIDE_PCT) {
        let names: Vec<String> = r
            .outside_top
            .iter()
            .map(|(n, mb)| format!("{n} {}", mb_text(*mb)))
            .collect();
        v.push(hint(
            "outside-memory-high",
            "warn",
            format!(
                "Programs outside admit held {p50}% of RAM (median) and up to {}% (p95): {}. Quit them or run fewer jobs at once.",
                r.outside_p95.unwrap_or(p50),
                names.join(", ")
            ),
            json!({"outside_p50_pct": p50, "outside_p95_pct": r.outside_p95.unwrap_or(p50)}),
        ));
    }
    if let Some(l) = r
        .lulls
        .iter()
        .filter(|l| !l.queued())
        .find(|l| l.ms >= HINT_EMPTY_LULL_MS)
    {
        v.push(hint(
            "idle-empty-queue",
            "info",
            format!(
                "The machine idled for {} with nothing queued ({} in empty lulls overall). Work could be scheduled there.",
                fmt_dur(l.ms),
                fmt_dur(r.empty_lull_ms)
            ),
            json!({"longest_lull_s": secs(l.ms), "empty_lull_s": secs(r.empty_lull_ms), "lull_cpu_pct": l.cpu_mean_pct}),
        ));
    }
    if r.swap_ms >= HINT_SWAP_MS {
        v.push(hint(
            "swapping",
            "warn",
            format!(
                "The machine swapped for {} (pressure for {}). Less memory in use at once would help.",
                fmt_dur(r.swap_ms),
                fmt_dur(r.press_ms)
            ),
            json!({"swap_s": secs(r.swap_ms), "pressure_s": secs(r.press_ms)}),
        ));
    }
    v.sort_by_key(|h| hint_rank(&h.id));
    v
}

fn cmd_json(c: &Cmd) -> Value {
    let mut o = json!({
        "command": c.command,
        "runs": c.runs,
        "run_s": secs(c.run_ms),
        "starts": c.starts,
        "wait_s": secs(c.wait_ms),
        "fails": c.fails,
        "fast_fails": c.fast_fails,
    });
    if let (Some(ratio), Some(map)) = (c.ask_peak(), o.as_object_mut()) {
        map.insert("ask_over_peak".into(), json!(round2(ratio)));
        map.insert(
            "mean_ask_mb".into(),
            json!(mb_of(c.ask_sum / c.peak_runs.max(1))),
        );
        map.insert(
            "mean_peak_mb".into(),
            json!(mb_of(c.peak_sum / c.peak_runs.max(1))),
        );
    }
    o
}

fn secs_map(m: &BTreeMap<String, u64>) -> Value {
    Value::Object(
        m.iter()
            .map(|(k, v)| (k.clone(), json!(secs(*v))))
            .collect(),
    )
}

#[must_use]
pub fn to_json(r: &Report) -> Value {
    let window_ms = u64::try_from(r.until_ms - r.from_ms).unwrap_or(0);
    json!({
        "schema": SCHEMA,
        "window": {"from_ms": r.from_ms, "until_ms": r.until_ms, "seconds": secs(window_ms)},
        "source": {
            "approximate": r.used.iter().any(|u| u.tier != Tier::Raw),
            "requested_tier": r.tier.name(),
            "slices": r.slices,
            "tiers": r.used.iter().map(|u| json!({
                "bucket_s": u.tier.bucket_s(),
                "seconds": secs(u.ms),
                "slices": u.slices,
                "tier": u.tier.name(),
            })).collect::<Vec<_>>(),
        },
        "coverage": {
            "sample_s": secs(r.covered_ms),
            "sample_pct": pct_of(r.covered_ms, window_ms).min(100),
            "memory_s": secs(r.mem_covered_ms),
            "jobs_pct": r.jobs_pct,
        },
        "utilization": {
            "target_low_pct": TARGET_LOW_PCT,
            "target_high_pct": TARGET_HIGH_PCT,
            "cpu_mean_pct": r.cpu_mean,
            "cpu_p50_pct": r.cpu_p50,
            "cpu_p95_pct": r.cpu_p95,
            "mem_p50_pct": r.mem_p50,
            "mem_p95_pct": r.mem_p95,
            "at_target_s": secs(r.at_target_ms),
        },
        "time": {
            "busy_s": secs(r.busy_ms),
            "idle_s": secs(r.idle_ms),
            "waiting_s": secs(r.wait_ms),
            "idle_while_waiting_s": secs(r.idle_wait_ms),
            "empty_lull_s": secs(r.empty_lull_ms),
            "swap_s": secs(r.swap_ms),
            "pressure_s": secs(r.press_ms),
            "mem_blocked_s": secs(r.mem_blocked_ms),
        },
        "waits": {
            "jobs": r.jobs,
            "total_s": secs(r.job_wait_ms),
            "p50_s": secs(r.job_wait_p50),
            "p95_s": secs(r.job_wait_p95),
            "by_job_reason_s": secs_map(&r.job_reasons),
            "by_blocker_s": secs_map(&r.blockers),
        },
        "commands": {
            "by_run": r.by_run.iter().map(cmd_json).collect::<Vec<_>>(),
            "by_wait": r.by_wait.iter().map(cmd_json).collect::<Vec<_>>(),
        },
        "ask_accuracy": {
            "runs": r.ask_runs,
            "mem_ask_over_peak": if r.peak_sum == 0 { 0.0 } else { round2(ratio(r.ask_sum, r.peak_sum)) },
        },
        "outside": {
            "top": r.outside_top.iter().map(|(n, mb)| json!({"name": n, "peak_mb": mb})).collect::<Vec<_>>(),
            "share_p50_pct": r.outside_p50.unwrap_or(0),
            "share_p95_pct": r.outside_p95.unwrap_or(0),
        },
        "lulls": r.lulls.iter().map(|l| json!({
            "start_ms": l.start_ms,
            "seconds": secs(l.ms),
            "queued_s": secs(l.queued_ms),
            "kind": if l.queued() { "queued" } else { "empty" },
            "cpu_mean_pct": l.cpu_mean_pct,
        })).collect::<Vec<_>>(),
        "hints": r.hints.iter().map(|h| json!({
            "id": h.id, "severity": h.severity, "message": h.message, "evidence": h.evidence,
        })).collect::<Vec<_>>(),
    })
}

#[expect(clippy::cast_precision_loss)]
fn ratio(a: u64, b: u64) -> f64 {
    a as f64 / b as f64
}

#[must_use]
pub fn render_json(r: &Report) -> String {
    let mut s = serde_json::to_string_pretty(&to_json(r)).unwrap_or_default();
    s.push('\n');
    s
}

fn stamp(ms: i64) -> String {
    Timestamp::from_millisecond(ms)
        .map_or_else(|_| String::new(), |t| t.strftime("%m-%d %H:%M").to_string())
}

fn by_time(m: &BTreeMap<String, u64>) -> String {
    let mut v: Vec<(&String, &u64)> = m.iter().filter(|(_, ms)| **ms > 0).collect();
    v.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
    if v.is_empty() {
        return "none".into();
    }
    v.iter()
        .map(|(k, ms)| format!("{k} {}", fmt_dur(**ms)))
        .collect::<Vec<_>>()
        .join(", ")
}

fn cmd_rows(o: &mut String, cmds: &[Cmd]) {
    let _ = writeln!(
        o,
        "  {:<28} {:>5} {:>8} {:>8} {:>8} {:>9}",
        "command", "runs", "run", "wait", "avg wait", "ask/peak"
    );
    for c in cmds.iter().take(TEXT_COMMANDS) {
        let avg = c.wait_ms / c.starts.max(1);
        let ap = c
            .ask_peak()
            .map_or_else(|| "-".to_string(), |x| format!("{x:.1}x"));
        let _ = writeln!(
            o,
            "  {:<28} {:>5} {:>8} {:>8} {:>8} {:>9}",
            c.command.chars().take(28).collect::<String>(),
            c.runs,
            fmt_dur(c.run_ms),
            fmt_dur(c.wait_ms),
            fmt_dur(avg),
            ap
        );
    }
}

#[must_use]
#[expect(clippy::too_many_lines)]
pub fn render_text(r: &Report) -> String {
    let window_ms = u64::try_from(r.until_ms - r.from_ms).unwrap_or(0);
    let cov = pct_of(r.covered_ms, window_ms).min(100);
    let mut o = String::new();
    let _ = writeln!(
        o,
        "admit report, {} to {} UTC ({})",
        stamp(r.from_ms),
        stamp(r.until_ms),
        fmt_dur(window_ms)
    );
    let mut source: Vec<String> = r
        .used
        .iter()
        .map(|u| {
            let name = match u.tier {
                Tier::Raw => "raw samples",
                Tier::Five => "5-minute rollups",
                Tier::Hour => "hourly rollups",
            };
            format!("{name} {}", fmt_dur(u.ms))
        })
        .collect();
    if source.is_empty() {
        source.push("no data".to_string());
    }
    let source = source.join(" + ");
    let approx = if r.used.iter().any(|u| u.tier != Tier::Raw) {
        " (rollup memory and percentiles are approximate)"
    } else {
        ""
    };
    let _ = writeln!(
        o,
        "data: {source}{approx}, {} slices; samples cover {cov}% of the window ({}); job history covers {}%",
        r.slices,
        fmt_dur(r.covered_ms),
        r.jobs_pct
    );
    if r.covered_ms == 0 {
        let _ = writeln!(o, "\nno machine samples in this window");
    } else {
        let mem = if r.mem_covered_ms == 0 {
            "no memory readings".to_string()
        } else {
            format!("memory p50 {}%, p95 {}%", r.mem_p50, r.mem_p95)
        };
        let _ = writeln!(
            o,
            "\nutilization (target {TARGET_LOW_PCT}-{TARGET_HIGH_PCT}% cpu)\n  cpu mean {}%, p50 {}%, p95 {}%; at {TARGET_LOW_PCT}% or more for {}\n  {mem}",
            r.cpu_mean,
            r.cpu_p50,
            r.cpu_p95,
            fmt_dur(r.at_target_ms)
        );
        let _ = writeln!(
            o,
            "\ntime (of {} covered)\n  busy        {} (cpu-equivalent)\n  idle        {}\n  waiting     {} with a job queued\n  WASTE       {} idle while jobs waited ({}% of waiting)\n  empty lulls {} (cpu under {LOW_USE_PCT}%, nothing queued)\n  swapping {}, memory pressure {}",
            fmt_dur(r.covered_ms),
            fmt_dur(r.busy_ms),
            fmt_dur(r.idle_ms),
            fmt_dur(r.wait_ms),
            fmt_dur(r.idle_wait_ms),
            pct_of(r.idle_wait_ms, r.wait_ms),
            fmt_dur(r.empty_lull_ms),
            fmt_dur(r.swap_ms),
            fmt_dur(r.press_ms)
        );
    }
    let _ = writeln!(
        o,
        "\nwaits: {} jobs, total {}, p50 {}, p95 {}\n  by reason (job time): {}\n  by blocker (time with a waiter): {}",
        r.jobs,
        fmt_dur(r.job_wait_ms),
        fmt_dur(r.job_wait_p50),
        fmt_dur(r.job_wait_p95),
        by_time(&r.job_reasons),
        by_time(&r.blockers)
    );
    if !r.by_run.is_empty() {
        let _ = writeln!(o, "\ntop commands by run time");
        cmd_rows(&mut o, &r.by_run);
        let _ = writeln!(o, "top commands by wait");
        cmd_rows(&mut o, &r.by_wait);
        if r.peak_sum > 0 {
            let _ = writeln!(
                o,
                "ask accuracy: memory ask over peak {:.1}x across {} runs (1.0x is exact)",
                ratio(r.ask_sum, r.peak_sum),
                r.ask_runs
            );
        }
    }
    if r.outside_top.is_empty() {
        let _ = writeln!(o, "\noutside admit: no data");
    } else {
        let names: Vec<String> = r
            .outside_top
            .iter()
            .map(|(n, mb)| format!("{n} {}", mb_text(*mb)))
            .collect();
        let share = r.outside_p50.map_or_else(String::new, |p| {
            format!(
                "; holding {p}% of RAM (median), {}% (p95)",
                r.outside_p95.unwrap_or(p)
            )
        });
        let _ = writeln!(o, "\noutside admit: {}{share}", names.join(", "));
    }
    if r.lulls.is_empty() {
        let _ = writeln!(o, "\nlulls: none of {} or longer", fmt_dur(MIN_LULL_MS));
    } else {
        let _ = writeln!(o, "\ntop lulls (cpu under {LOW_USE_PCT}%)");
        for l in &r.lulls {
            let kind = if l.queued() {
                "work queued"
            } else {
                "nothing queued"
            };
            let _ = writeln!(
                o,
                "  {}  {:>8}  {kind}, cpu {}%",
                stamp(l.start_ms),
                fmt_dur(l.ms),
                l.cpu_mean_pct
            );
        }
    }
    if r.hints.is_empty() {
        let _ = writeln!(o, "\nhints: none");
    } else {
        let _ = writeln!(o, "\nhints");
        for h in &r.hints {
            let _ = writeln!(o, "  [{}] {}", h.severity, h.message);
        }
    }
    o
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admit::Block;
    use crate::job::Weights;
    use crate::log::{JobInfo, ReasonTime};
    use std::fs;

    const T0: i64 = 1_780_000_000_000 / store::DAY_MS * store::DAY_MS;
    const NOW: i64 = T0 + 10 * store::DAY_MS;

    fn raw(t: i64, cpu: u64, wait: u32, blocked: &[(&str, u32)]) -> Raw {
        Raw {
            t,
            cpu,
            mem_pct: 70,
            used_mb: 11_264,
            avail_mb: Some(4800),
            swap: false,
            press: 0,
            load1: 2.0,
            run: u32::from(cpu > 50),
            wait,
            blocked: blocked
                .iter()
                .map(|(k, c)| ((*k).to_string(), *c))
                .collect(),
            rsv_cpu: 0,
            rsv_mb: 0,
            hold_mb: None,
            job_cpu_pct: cpu,
            job_mb: 0,
            daemon_mb: None,
            top_outside: vec![("Safari".into(), 4000), ("Xcode".into(), 3000)],
        }
    }

    /// One day of samples every 30 s: hours 0-5 empty and idle, 6-9 waiting on memory at low CPU, the rest busy.
    fn day(start: i64) -> Vec<Raw> {
        (0..2880)
            .map(|i| {
                let t = start + i * 30_000;
                match i / 120 {
                    0..=5 => raw(t, 3, 0, &[]),
                    6..=9 => raw(t, 40, 2, &[("mem_room", 2), ("queue", 1)]),
                    _ => raw(t, 96, 0, &[]),
                }
            })
            .collect()
    }

    fn write_day(base: &Path, start: i64) {
        let dir = store::raw_dir(base);
        fs::create_dir_all(&dir).unwrap();
        let text: String = day(start)
            .iter()
            .map(|s| serde_json::to_string(s).unwrap() + "\n")
            .collect();
        fs::write(dir.join(format!("{}.jsonl", store::day_of(start))), text).unwrap();
    }

    fn info(cmd: &str, mem_gb: u64) -> JobInfo {
        JobInfo::new(
            "j",
            1,
            "/w",
            &[cmd.to_string()],
            Weights {
                cpu: 4,
                mem: mem_gb << 30,
                vram: 0,
                disk: 0,
            },
        )
    }

    fn ts(ms: i64) -> Timestamp {
        Timestamp::from_millisecond(ms).unwrap()
    }

    fn finished(
        base: &Path,
        at: i64,
        cmd: &str,
        ask_gb: u64,
        peak_mb: u64,
        exit: i32,
        wall_ms: u64,
    ) {
        let ev = Event::Finished {
            ts: ts(at),
            job: info(cmd, ask_gb),
            exit,
            wall_ms,
            cpu_ms: 1000,
            peak_rss: peak_mb << 20,
        };
        log::append(base, &ev).unwrap();
    }

    fn started(base: &Path, at: i64, cmd: &str, wait_ms: u64) {
        let ev = Event::Started {
            ts: ts(at),
            job: info(cmd, 4),
            wait_ms,
            reasons: vec![ReasonTime {
                reason: Block::Mem,
                ms: wait_ms,
            }],
            reserved_cpu: 0,
            reserved_mem: 0,
        };
        log::append(base, &ev).unwrap();
    }

    fn fixture() -> tempfile::TempDir {
        let t = tempfile::tempdir().unwrap();
        for d in 5..10 {
            write_day(t.path(), T0 + d * store::DAY_MS);
        }
        for i in 0..6 {
            let at = NOW - 3_600_000 * (i + 2);
            started(t.path(), at, "cargo test", 120_000);
            finished(
                t.path(),
                at + 1,
                "cargo test",
                8,
                2048,
                i32::from(i % 2 == 0),
                20_000 + 1000 * u64::try_from(i).unwrap(),
            );
        }
        finished(t.path(), NOW - 1000, "make lint", 2, 1800, 0, 90_000);
        t
    }

    fn roll_all(base: &Path) {
        for d in 5..9 {
            let day = store::day_of(T0 + d * store::DAY_MS);
            let p = store::raw_dir(base).join(format!("{day}.jsonl"));
            store::roll_day(base, &day, &p).unwrap();
        }
    }

    #[test]
    fn tiers_follow_the_window() {
        let h = 3_600_000;
        assert_eq!(Tier::for_window(h), Tier::Raw);
        assert_eq!(Tier::for_window(24 * h), Tier::Raw);
        assert_eq!(Tier::for_window(7 * 24 * h), Tier::Five);
        assert_eq!(Tier::for_window(30 * 24 * h), Tier::Five);
        assert_eq!(Tier::for_window(365 * 24 * h), Tier::Hour);
    }

    #[test]
    fn raw_tier_reads_samples_exactly() {
        let t = fixture();
        let r = build(t.path(), NOW - 12 * 3_600_000, NOW);
        assert_eq!(r.tier, Tier::Raw);
        assert_eq!(r.covered_ms, 12 * 3_600_000);
        assert_eq!(r.mem_p50, 70);
        assert_eq!(r.cpu_p95, 96);
        assert_eq!(
            r.wait_ms, 0,
            "window is the last 12 h; waiting was before it"
        );
        let r = build(t.path(), NOW - 20 * 3_600_000, NOW);
        assert_eq!(r.wait_ms, 4 * 3_600_000);
        assert_eq!(
            r.idle_wait_ms,
            4 * 3_600_000,
            "waiting at 40% is under the target"
        );
        assert_eq!(r.mem_blocked_ms, 4 * 3_600_000);
        assert_eq!(r.blockers.get("mem_room"), Some(&(4 * 3_600_000)));
    }

    #[test]
    fn five_minute_tier_uses_rollups_and_raw_for_unrolled_days() {
        let t = fixture();
        roll_all(t.path());
        let from = T0 + 5 * store::DAY_MS;
        let rolled = build(t.path(), from, from + 3 * store::DAY_MS);
        assert_eq!(rolled.tier, Tier::Five);
        assert_eq!(rolled.slices, 3 * 288);
        assert_eq!(rolled.covered_ms, 3 * u64::try_from(store::DAY_MS).unwrap());
        assert_eq!(rolled.wait_ms, 3 * 4 * 3_600_000);
        assert_eq!(rolled.mem_blocked_ms, 3 * 4 * 3_600_000);
        // today (day 9) has no rollup: its raw samples are read.
        let all = build(t.path(), NOW - 5 * store::DAY_MS, NOW);
        assert_eq!(all.slices, 4 * 288 + 2880);
        assert_eq!(all.wait_ms, 5 * 4 * 3_600_000);
    }

    #[test]
    fn hourly_tier_covers_a_year_and_reports_missing_data_as_coverage() {
        let t = fixture();
        roll_all(t.path());
        let r = build(t.path(), NOW - 365 * store::DAY_MS, NOW);
        assert_eq!(r.tier, Tier::Hour);
        assert_eq!(
            r.slices,
            4 * 24 + 2880,
            "hourly for rolled days, raw for the unrolled one"
        );
        let json = to_json(&r);
        assert!(json["coverage"]["sample_pct"].as_u64().unwrap() <= 2);
        assert!(r.hints.iter().any(|h| h.id == "coverage-low"));
        assert!(r.outside_p50.is_some());
    }

    #[test]
    fn empty_state_is_honest() {
        let t = tempfile::tempdir().unwrap();
        for ms in [3_600_000, 7 * store::DAY_MS, 365 * store::DAY_MS] {
            let r = build(t.path(), NOW - ms, NOW);
            assert_eq!(r.covered_ms, 0);
            assert_eq!(r.jobs_pct, 0);
            let j = to_json(&r);
            assert_eq!(j["coverage"]["sample_pct"], 0);
            assert_eq!(j["utilization"]["cpu_p95_pct"], 0);
            assert!(render_text(&r).contains("no machine samples in this window"));
            assert_eq!(j["hints"][0]["id"], "coverage-low");
        }
    }

    #[test]
    fn partial_coverage_is_a_percentage_of_the_window() {
        let t = tempfile::tempdir().unwrap();
        for i in 0..120 {
            store::append_raw(t.path(), &raw(NOW - 3_600_000 + i * 30_000, 50, 0, &[])).unwrap();
        }
        let r = build(t.path(), NOW - 3_600_000 * 2, NOW);
        assert_eq!(r.covered_ms, 3_600_000);
        assert_eq!(to_json(&r)["coverage"]["sample_pct"], 50);
    }

    #[test]
    fn hints_fire_on_their_triggers() {
        let t = fixture();
        let r = build(t.path(), NOW - 20 * 3_600_000, NOW);
        let ids: Vec<&str> = r.hints.iter().map(|h| h.id.as_str()).collect();
        assert!(ids.contains(&"mem-blocked-below-target"), "{ids:?}");
        assert!(ids.contains(&"idle-while-waiting"), "{ids:?}");
        assert!(ids.contains(&"ask-over-peak:cargo test"), "{ids:?}");
        assert!(ids.contains(&"fails-fast:cargo test"), "{ids:?}");
        assert!(ids.contains(&"outside-memory-high"), "{ids:?}");
        assert!(
            !ids.contains(&"ask-over-peak:make lint"),
            "one run is not enough"
        );
        let ask = r
            .hints
            .iter()
            .find(|h| h.id == "ask-over-peak:cargo test")
            .unwrap();
        assert_eq!(ask.evidence["ask_over_peak"], 4.0);
        let r = build(t.path(), NOW - 24 * 3_600_000, NOW - 18 * 3_600_000);
        assert!(r.hints.iter().any(|h| h.id == "idle-empty-queue"));
        assert!(
            !r.hints.iter().any(|h| h.id == "mem-blocked-below-target"),
            "no waiting in the first hours"
        );
    }

    #[test]
    fn mem_blocked_hint_needs_ram_under_target() {
        let t = tempfile::tempdir().unwrap();
        for i in 0..240 {
            let mut s = raw(NOW - 7_200_000 + i * 30_000, 60, 1, &[("mem_floor", 1)]);
            s.mem_pct = 96;
            store::append_raw(t.path(), &s).unwrap();
        }
        let r = build(t.path(), NOW - 7_200_000, NOW);
        assert!(r.mem_blocked_ms >= HINT_MEM_BLOCKED_MS);
        assert!(!r.hints.iter().any(|h| h.id == "mem-blocked-below-target"));
    }

    #[test]
    fn lulls_are_ranked_and_tagged() {
        let t = fixture();
        let r = build(t.path(), NOW - 24 * 3_600_000, NOW);
        let l = &r.lulls[0];
        assert_eq!(l.ms, 6 * 3_600_000);
        assert!(!l.queued());
        assert_eq!(l.cpu_mean_pct, 3);
        assert_eq!(
            l.start_ms,
            NOW - 24 * 3_600_000,
            "the day starts with the idle hours"
        );
    }

    #[test]
    fn output_is_byte_identical_and_keys_are_sorted() {
        let t = fixture();
        roll_all(t.path());
        let a = render_json(&build(t.path(), NOW - 7 * store::DAY_MS, NOW));
        let b = render_json(&build(t.path(), NOW - 7 * store::DAY_MS, NOW));
        assert_eq!(a, b);
        let v: Value = serde_json::from_str(&a).unwrap();
        let keys: Vec<&String> = v.as_object().unwrap().keys().collect();
        let mut sorted = keys.clone();
        sorted.sort();
        assert_eq!(keys, sorted);
        assert_eq!(v["schema"], SCHEMA);
        assert_eq!(
            render_text(&build(t.path(), NOW - 7 * store::DAY_MS, NOW)),
            render_text(&build(t.path(), NOW - 7 * store::DAY_MS, NOW))
        );
    }

    #[test]
    fn json_schema_matches_the_golden_file() {
        let t = fixture();
        roll_all(t.path());
        let got = render_json(&build(t.path(), NOW - 7 * store::DAY_MS, NOW));
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/golden/report-7d.json");
        if std::env::var_os("ADMIT_UPDATE_GOLDEN").is_some() {
            fs::create_dir_all(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/golden")).unwrap();
            fs::write(path, &got).unwrap();
        }
        assert_eq!(got, include_str!("../tests/golden/report-7d.json"));
    }

    #[test]
    fn legacy_history_samples_fill_in_before_the_first_daily_sample() {
        let t = tempfile::tempdir().unwrap();
        for i in 0..40 {
            let ev = Event::Sample {
                ts: ts(NOW - 3_600_000 + i * 30_000),
                cpu_pct: 50,
                mem_pct: 60,
                load1: 1.0,
                load5: 1.0,
                ncpu: 8,
                running: 1,
                waiting: 1,
                blocked: BTreeMap::from([("queue".to_string(), 1)]),
                mem_avail: Some(8 << 30),
                pressure: Some("warn".into()),
            };
            log::append(t.path(), &ev).unwrap();
        }
        let r = build(t.path(), NOW - 3_600_000, NOW);
        assert_eq!(r.covered_ms, 40 * 30_000);
        assert_eq!(r.mem_p95, 60);
        assert_eq!(r.press_ms, 40 * 30_000);
        assert_eq!(r.blockers.get("queue"), Some(&(40 * 30_000)));
        assert!(r.jobs_pct > 0);
    }

    #[test]
    fn jobs_coverage_starts_at_the_first_event_not_the_month() {
        let t = tempfile::tempdir().unwrap();
        let from = NOW - 30 * store::DAY_MS;
        // the file's month began before the window; its first event is 10 days before the end.
        let first = NOW - 10 * store::DAY_MS;
        finished(t.path(), first, "cargo test", 4, 1000, 0, 10_000);
        finished(t.path(), NOW - 1000, "cargo test", 4, 1000, 0, 10_000);
        assert_eq!(log::oldest_event_ms(t.path()), Some(first));
        let r = build(t.path(), from, NOW);
        assert_eq!(r.jobs_pct, 33);
    }

    #[test]
    fn source_reports_the_data_read_not_the_tier_asked_for() {
        let t = fixture();
        // 7 d asks for 5m rollups, but nothing is rolled up: only raw samples exist.
        let r = build(t.path(), NOW - 7 * store::DAY_MS, NOW);
        assert_eq!(r.tier, Tier::Five);
        assert_eq!(r.used.len(), 1);
        assert_eq!(r.used[0].tier, Tier::Raw);
        let j = to_json(&r);
        assert_eq!(j["source"]["requested_tier"], "5m");
        assert_eq!(j["source"]["tiers"][0]["tier"], "raw");
        assert_eq!(j["source"]["tiers"][0]["bucket_s"], 0);
        assert_eq!(j["source"]["approximate"], false);
        assert!(render_text(&r).contains("data: raw samples"));
        // rolled days mix with raw today, listed sorted by name.
        roll_all(t.path());
        let r = build(t.path(), NOW - 5 * store::DAY_MS, NOW);
        let names: Vec<&str> = r.used.iter().map(|u| u.tier.name()).collect();
        assert_eq!(names, ["5m", "raw"]);
        assert_eq!(to_json(&r)["source"]["approximate"], true);
        assert!(render_text(&r).contains("5-minute rollups"));
    }

    #[test]
    fn waits_at_the_window_edge_are_clipped() {
        let t = tempfile::tempdir().unwrap();
        // one hour of samples, all waiting, 30 s apart.
        for i in 0..120 {
            store::append_raw(
                t.path(),
                &raw(NOW - 3_600_000 + i * 30_000, 50, 1, &[("queue", 1)]),
            )
            .unwrap();
        }
        // starts 30 min in, and ends 10 s into the last sample's 30 s default span.
        let r = build(t.path(), NOW - 1_800_000, NOW - 30_000 + 10_000);
        assert_eq!(r.covered_ms, 1_800_000 - 20_000);
        assert_eq!(r.wait_ms, r.covered_ms);
        assert_eq!(r.blockers.get("queue"), Some(&r.covered_ms));
    }

    #[test]
    fn text_has_every_section() {
        let t = fixture();
        let text = render_text(&build(t.path(), NOW - 20 * 3_600_000, NOW));
        for part in [
            "utilization",
            "WASTE",
            "waits:",
            "by reason",
            "top commands by run time",
            "top commands by wait",
            "ask accuracy",
            "outside admit",
            "top lulls",
            "hints",
        ] {
            assert!(text.contains(part), "missing {part}:\n{text}");
        }
    }
}
