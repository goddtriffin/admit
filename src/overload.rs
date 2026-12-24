//! Simulated herds: many jobs queued at once on a machine with fixed inputs, run through the real decision code. They
//! measure how far starts overshoot the cores when the jobs' cpu use shows late. No real work runs and no clock is read.

use crate::admit::{
    BUSY_WINDOW_MS, Decision, SETTLE_COLD_MS, SETTLE_MS, evaluate, recent_peak_pct, sustained_pct,
};
use crate::job::{Capacity, JOB_VERSION, Job, Live, State, Usage, Weights};

const G: u64 = 1 << 30;
const CORES: u32 = 16;
const FULL: u64 = CORES as u64 * 100;
/// Waiters sample the cpu this often, and every waiter of a round decides on the same reading.
const TICK_MS: i64 = 2_000;
/// Well past the last start of every herd here.
const END_MS: i64 = 30 * 60_000;

#[derive(Clone, Copy)]
enum Wake {
    /// Seconds after its own start.
    AfterStart(i64),
    /// Seconds into the simulation, the same moment for every job (a shared lock, download or server).
    Together(i64),
}

#[derive(Clone, Copy)]
struct Herd {
    jobs: usize,
    /// Learned typical and peak cores; `None` is a cold job.
    learned: Option<(u32, u32)>,
    /// Hundredths of a core each job wants from its wake on; before that it wants none.
    burst: u64,
    /// Threads per idle job that count in the load average without using cpu.
    io_threads: u32,
    mem: u64,
    wake: Wake,
    machine_mem: u64,
}

#[derive(Debug)]
struct Outcome {
    /// Jobs started when the machine first wants its start line, and in all.
    started_before: usize,
    started: usize,
    /// The most cpu wanted, in percent of the cores.
    peak_demand_pct: u64,
    /// From the first moment over the line to the last start.
    stop_s: i64,
    /// The highest 1-minute load before the wake.
    idle_load: f64,
}

fn job(i: usize, h: &Herd) -> Job {
    Job {
        id: format!("{i:04}"),
        pid: 0,
        start_time: 0,
        weights: Weights {
            cpu: h.learned.map_or(CORES, |(_, peak)| peak),
            mem: if h.learned.is_some() {
                h.mem
            } else {
                crate::run::DEFAULT_MEM
            },
            ..Weights::default()
        },
        cmd: vec!["build".into(), i.to_string()],
        cwd: "/w".into(),
        state: State::Queued,
        enqueued_ms: 0,
        started_ms: None,
        blocked_by: None,
        mem_declared: false,
        mem_peak_at_ms: h.learned.map(|_| 5_000),
        mem_peak: h.learned.map(|_| h.mem),
        vram_declared: false,
        v: JOB_VERSION,
        settle_ms: Some(h.learned.map_or(SETTLE_COLD_MS, |_| SETTLE_MS)),
        typical_cpu: h.learned.map(|(typical, _)| typical),
        wall_p90_ms: h.learned.map(|_| 20 * 60_000),
        cpu_peak: h.learned.map(|(_, peak)| peak * 100),
        tiny: false,
        mem_unseen: false,
    }
}

/// Runs the herd until long after its last start. The jobs never finish, so starts stop for good once a rule holds them.
fn run(h: &Herd) -> Outcome {
    let cap = Capacity {
        cpu: CORES,
        mem: h.machine_mem,
        vram: 0,
        disk_total: 1000 * G,
        vram_is_ram: true,
    };
    let mut jobs: Vec<Job> = (0..h.jobs).map(|i| job(i, h)).collect();
    let awake = |j: &Job, now: i64| match h.wake {
        Wake::AfterStart(s) => j.started_ms.is_some_and(|t| now - t >= s * 1_000),
        Wake::Together(s) => now >= s * 1_000,
    };
    let mut readings: Vec<(i64, u64)> = Vec::new();
    let mut load = 0.0f64;
    let mut out = Outcome {
        started_before: 0,
        started: 0,
        peak_demand_pct: 0,
        stop_s: 0,
        idle_load: 0.0,
    };
    let mut over_at = None;
    let mut now = 0;
    while now < END_MS {
        let running: Vec<&Job> = jobs.iter().filter(|j| j.started_ms.is_some()).collect();
        let want: u64 = running
            .iter()
            .map(|j| u64::from(awake(j, now)) * h.burst)
            .sum();
        let idle: f64 = running
            .iter()
            .filter(|j| !awake(j, now))
            .map(|_| f64::from(h.io_threads))
            .sum();
        let used = |j: &Job| u64::from(awake(j, now)) * h.burst * FULL / want.max(FULL);
        let pct = want.min(FULL) * 100 / FULL;
        let runnable = f64::from(u32::try_from(want).unwrap_or(u32::MAX)) / 100.0 + idle;
        load += (runnable - load) * (1.0 - (-2.0f64 / 60.0).exp());
        out.peak_demand_pct = out.peak_demand_pct.max(want * 100 / FULL);
        if pct >= 88 && over_at.is_none() {
            over_at = Some(now);
            out.started_before = running.len();
        }
        if over_at.is_none() {
            out.idle_load = out.idle_load.max(load);
        }
        readings.push((now, pct));
        readings.retain(|(t, _)| now - t <= BUSY_WINDOW_MS);
        let mem_used = h.machine_mem / 4 + h.mem * running.len() as u64;
        let live = Live {
            load1: load,
            load5: load,
            mem_used_pct: mem_used * 100 / h.machine_mem,
            mem_available: Some(h.machine_mem.saturating_sub(mem_used)),
            cpu_pct: pct,
            cpu_sustained_pct: sustained_pct(pct, &readings, now),
            cpu_recent_peak_pct: recent_peak_pct(&readings, now),
            disk_free: 900 * G,
            per_job: running
                .iter()
                .map(|j| {
                    let u = Usage {
                        cpu: used(j),
                        mem: h.mem,
                        vram: 0,
                    };
                    (j.id.clone(), u)
                })
                .collect(),
            ..Live::default()
        };
        for i in 0..jobs.len() {
            if jobs[i].started_ms.is_some() {
                continue;
            }
            if evaluate(&jobs[i], &jobs, &cap, &live, now) != Decision::Start {
                // The waiters are alike and start in order: when the first waits, the rest do too.
                break;
            }
            jobs[i].state = State::Running;
            jobs[i].started_ms = Some(now);
            out.started += 1;
            out.stop_s = over_at.map_or(0, |t| (now - t) / 1_000);
        }
        now += TICK_MS;
    }
    out
}

fn cold(wake: Wake, machine_mem: u64) -> Herd {
    Herd {
        jobs: 40,
        learned: None,
        burst: FULL,
        io_threads: 2,
        mem: 2 * G,
        wake,
        machine_mem,
    }
}

/// Jobs that wait together (on a lock, a server, a slow disk) and all turn cpu-heavy at the same moment.
fn waiting(typical: u32, peak: u32, io_threads: u32, wake_s: i64) -> Herd {
    Herd {
        jobs: 200,
        learned: Some((typical, peak)),
        burst: u64::from(peak) * 100,
        io_threads,
        mem: G / 4,
        wake: Wake::Together(wake_s),
        machine_mem: 64 * G,
    }
}

/// Many cold parallel builds at once (the overload that brought the load rules): each wants every core, after a download.
#[test]
fn a_herd_of_cold_builds_stops_at_the_first_busy_reading() {
    for (wake_s, machine_mem, started) in [
        (0, 64 * G, 1),
        (20, 64 * G, 2),
        (90, 64 * G, 3),
        (20, 512 * G, 2),
        (90, 512 * G, 4),
    ] {
        let out = run(&cold(Wake::AfterStart(wake_s), machine_mem));
        assert_eq!(out.started, started, "{wake_s} s download: {out:?}");
        assert_eq!(out.peak_demand_pct, 100 * started as u64, "{out:?}");
        assert_eq!(out.stop_s, 0, "nothing starts on a busy machine: {out:?}");
    }
}

#[test]
fn cold_builds_that_wait_for_minutes_and_wake_together_stay_bounded() {
    let out = run(&cold(Wake::Together(300), 512 * G));
    assert_eq!(out.started, 7, "10 with the load rules: {out:?}");
    assert_eq!(out.stop_s, 0, "{out:?}");
}

/// The cpu shows nothing until the wake, so only the peak cap can hold the herd: 2.5x the cores of typical use.
#[test]
fn idle_jobs_that_all_turn_cpu_heavy_are_bounded_by_their_typical_use() {
    for (typical, peak, io_threads, wake_s, started) in [
        (4, 8, 4, 60, 6),
        (4, 8, 4, 300, 10),
        (4, 8, 0, 300, 10),
        (4, 8, 4, 900, 10),
        (2, 4, 4, 300, 20),
        (2, 4, 1, 300, 20),
        (1, 2, 4, 300, 40),
        (1, 2, 0, 600, 40),
        (8, 16, 4, 300, 5),
    ] {
        let out = run(&waiting(typical, peak, io_threads, wake_s));
        assert_eq!(out.started, started, "typical {typical}: {out:?}");
        assert_eq!(out.started_before, started, "none after the wake: {out:?}");
        assert!(out.peak_demand_pct <= 500, "{out:?}");
        assert_eq!(out.stop_s, 0, "{out:?}");
    }
}

/// The load the idle jobs make changes nothing: the same herd starts the same jobs with and without it.
#[test]
fn the_load_of_a_herd_does_not_change_what_starts() {
    let (quiet, loud) = (run(&waiting(1, 2, 0, 300)), run(&waiting(1, 2, 4, 300)));
    assert!(loud.idle_load > 6.0 * f64::from(CORES), "{loud:?}");
    assert!(quiet.idle_load < 1.0, "{quiet:?}");
    assert_eq!(quiet.started, loud.started);
}
