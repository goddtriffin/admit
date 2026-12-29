use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use jiff::Timestamp;

use crate::admit::BUSY_WINDOW_MS;
use crate::error::Error;
use crate::job::{Capacity, Job, State};
use crate::machine;
use crate::state::StateDir;
use crate::store::{self, Raw};

pub const SAMPLE_EVERY_MS: i64 = 30_000;
/// The one-shot sampler leaves a busy machine to the in-job sampler unless that one has gone quiet this long.
const ONE_SHOT_BUSY_GRACE_MS: i64 = 45_000;
const CHECK: Duration = Duration::from_secs(10);

fn now_ms() -> i64 {
    Timestamp::now().as_millisecond()
}

/// Who is asking for a sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Caller {
    /// The thread inside every `admit` run: also feeds the admission busy readings.
    InJob,
    /// `admit sample`: writes at most one sample per 30 s, and stays out of the way while jobs are live.
    OneShot,
}

pub fn sample_once(
    state: &StateDir,
    cwd: &std::path::Path,
    cap: &Capacity,
    caller: Caller,
) -> Result<bool, Error> {
    let due = |now: i64| {
        (
            now - state.last_sample_ms() >= SAMPLE_EVERY_MS,
            caller == Caller::InJob && busy_due(state, now),
        )
    };
    if due(now_ms()) == (false, false) {
        return Ok(false);
    }
    let running: Vec<_> = state
        .read_jobs()
        .into_iter()
        .filter(|j| j.state == State::Running)
        .collect();
    let (cap, mut live, outside) = machine::live_and_outside(cwd, cap, &running)?;
    let lock = state.lock()?;
    let now = now_ms();
    let (mut sample_due, reading_due) = due(now);
    let jobs = state.live_jobs();
    if caller == Caller::OneShot
        && !jobs.is_empty()
        && now - state.last_sample_ms() < ONE_SHOT_BUSY_GRACE_MS
    {
        sample_due = false;
    }
    if reading_due && !jobs.is_empty() {
        state.push_busy(now, live.cpu_pct, BUSY_WINDOW_MS);
    }
    if !sample_due {
        return Ok(false);
    }
    live.stopped = machine::stopped_ids(&jobs);
    let (waiting, blocked) = tally(&jobs, &live.stopped);
    let running_jobs: Vec<&Job> = jobs.iter().filter(|j| j.state == State::Running).collect();
    let job_used = live
        .per_job
        .iter()
        .fold((0, 0), |(c, m), (_, u)| (c + u.cpu, m + u.mem));
    let mb = |bytes: u64| bytes >> 20;
    let raw = Raw {
        t: now,
        cpu: live.cpu_pct,
        mem_pct: live.mem_used_pct,
        used_mb: mb(live.non_heavy.mem + job_used.1),
        avail_mb: live.mem_available.map(mb),
        swap: live.mem_swapping,
        press: u8::from(live.mem_pressure_warn) + u8::from(live.mem_pressure),
        load1: round2(live.load1),
        run: u32::try_from(running_jobs.len()).unwrap_or(u32::MAX),
        wait: waiting,
        blocked,
        rsv_cpu: running_jobs
            .iter()
            .map(|j| u64::from(j.weights.cpu.min(cap.cpu)))
            .sum(),
        rsv_mb: running_jobs.iter().map(|j| mb(j.weights.mem)).sum(),
        hold_mb: crate::admit::mem_snapshot(&running_jobs, &cap, &live, now)
            .map(|s| mb(s.hold_full + s.hold_tail)),
        job_cpu_pct: job_used.0,
        job_mb: mb(job_used.1),
        daemon_mb: outside.daemon_mem.map(mb).filter(|v| *v > 0),
        top_outside: outside
            .top
            .into_iter()
            .map(|(name, rss)| (name, mb(rss)))
            .collect(),
    };
    if let Err(e) = store::append_raw(state.base(), &raw) {
        eprintln!("admit: could not write sample: {e}");
    }
    state.set_last_sample_ms(now);
    drop(lock);
    crate::push::push_sample(state, &raw);
    store::maintain(state.base(), now);
    Ok(true)
}

fn round2(x: f64) -> f64 {
    (x * 100.0).round() / 100.0
}

fn busy_due(state: &StateDir, now: i64) -> bool {
    let every = i64::try_from(CHECK.as_millis()).unwrap_or(i64::MAX);
    state
        .busy_readings()
        .last()
        .is_none_or(|(ts, _)| now - ts >= every)
}

fn tally(jobs: &[Job], stopped: &[String]) -> (u32, BTreeMap<String, u32>) {
    let mut blocked: BTreeMap<String, u32> = BTreeMap::new();
    let mut waiting = 0;
    for j in jobs
        .iter()
        .filter(|j| j.state == State::Queued && !stopped.contains(&j.id))
    {
        let Some(b) = &j.blocked_by else { continue };
        waiting += 1;
        *blocked.entry(b.clone()).or_default() += 1;
    }
    (waiting, blocked)
}

pub fn spawn(state: &StateDir, cwd: PathBuf, cap: Capacity) {
    let state = state.clone();
    std::thread::spawn(move || {
        loop {
            let _ = sample_once(&state, &cwd, &cap, Caller::InJob);
            std::thread::sleep(CHECK);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::job::Weights;

    fn job(id: &str, state: State, by: Option<&str>) -> Job {
        Job {
            id: id.into(),
            pid: 1,
            start_time: 0,
            weights: Weights::default(),
            cmd: vec!["x".into()],
            cwd: "/".into(),
            state,
            enqueued_ms: 1,
            started_ms: None,
            mem_declared: false,
            mem_peak_at_ms: None,
            mem_peak: None,
            vram_declared: false,
            v: crate::job::JOB_VERSION,
            settle_ms: None,
            typical_cpu: None,
            wall_p90_ms: None,
            cpu_peak: None,
            tiny: false,
            mem_unseen: false,
            blocked_by: by.map(Into::into),
        }
    }

    #[test]
    fn the_sampler_reads_the_reasons_the_waiters_wrote() {
        let jobs = [
            job("r", State::Running, None),
            job("a", State::Queued, Some("cpu")),
            job("b", State::Queued, Some("ramp")),
            job("c", State::Queued, Some("cpu")),
        ];
        let (waiting, blocked) = tally(&jobs, &[]);
        assert_eq!(waiting, 3);
        assert_eq!(
            blocked,
            BTreeMap::from([("cpu".to_string(), 2), ("ramp".to_string(), 1)])
        );
    }

    #[test]
    fn unevaluated_waiters_are_not_counted() {
        let jobs = [
            job("a", State::Queued, None),
            job("b", State::Queued, Some("cpu")),
        ];
        let (waiting, blocked) = tally(&jobs, &[]);
        assert_eq!(waiting, 1);
        assert_eq!(blocked, BTreeMap::from([("cpu".to_string(), 1)]));
    }

    #[test]
    fn stopped_jobs_do_not_wait() {
        let jobs = [
            job("a", State::Stopped, Some("cpu")),
            job("b", State::Queued, Some("cpu")),
            job("c", State::Queued, Some("ramp")),
        ];
        let (waiting, blocked) = tally(&jobs, &["c".to_string()]);
        assert_eq!(waiting, 1);
        assert_eq!(blocked, BTreeMap::from([("cpu".to_string(), 1)]));
    }
}
