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

/// One simulated job: what admit knows about it (`job`) and what it really does.
struct Sim {
    job: Job,
    /// Hundredths of a core it wants before and after its wake.
    idle: u64,
    burst: u64,
    io_threads: u32,
    mem: u64,
    wake: Wake,
    /// Cpu time (ms of one core, times 100) until it ends; `None` never ends.
    work: Option<u64>,
}

impl Sim {
    fn awake(&self, now: i64) -> bool {
        match self.wake {
            Wake::AfterStart(s) => self.job.started_ms.is_some_and(|t| now - t >= s * 1_000),
            Wake::Together(s) => now >= s * 1_000,
        }
    }

    fn wants(&self, now: i64) -> u64 {
        if self.awake(now) {
            self.burst
        } else {
            self.idle
        }
    }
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
    /// Starts on a reading at the 90% ceiling or above.
    busy_starts: usize,
    /// The most jobs running at once.
    most_running: usize,
    /// Jobs that ended, and when the last one did.
    ended: usize,
    last_end_s: i64,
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

/// The herd's jobs are alike and never finish, so starts stop for good once a rule holds them.
fn run(h: &Herd) -> Outcome {
    let sims = (0..h.jobs)
        .map(|i| Sim {
            job: job(i, h),
            idle: 0,
            burst: h.burst,
            io_threads: h.io_threads,
            mem: h.mem,
            wake: h.wake,
            work: None,
        })
        .collect();
    simulate(sims, h.machine_mem, true)
}

/// Runs the jobs until long after the last start. `alike`: when the first waiter waits, the rest do too.
#[expect(clippy::too_many_lines, reason = "one step of the machine, in order")]
fn simulate(mut sims: Vec<Sim>, machine_mem: u64, alike: bool) -> Outcome {
    let cap = Capacity {
        cpu: CORES,
        mem: machine_mem,
        vram: 0,
        disk_total: 1000 * G,
        vram_is_ram: true,
    };
    let mut readings: Vec<(i64, u64)> = Vec::new();
    let mut load = 0.0f64;
    let mut out = Outcome {
        started_before: 0,
        started: 0,
        peak_demand_pct: 0,
        stop_s: 0,
        busy_starts: 0,
        most_running: 0,
        ended: 0,
        last_end_s: 0,
        idle_load: 0.0,
    };
    let mut over_at = None;
    let mut now = 0;
    while now < END_MS {
        let running: Vec<&Sim> = sims.iter().filter(|s| s.job.started_ms.is_some()).collect();
        let want: u64 = running.iter().map(|s| s.wants(now)).sum();
        let idle: f64 = running
            .iter()
            .filter(|s| !s.awake(now))
            .map(|s| f64::from(s.io_threads))
            .sum();
        let used = |s: &Sim| s.wants(now) * FULL / want.max(FULL);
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
        out.most_running = out.most_running.max(running.len());
        let mem_used = machine_mem / 4 + running.iter().map(|s| s.mem).sum::<u64>();
        let live = Live {
            load1: load,
            load5: load,
            mem_used_pct: mem_used * 100 / machine_mem,
            mem_available: Some(machine_mem.saturating_sub(mem_used)),
            cpu_pct: pct,
            cpu_sustained_pct: sustained_pct(pct, &readings, now),
            cpu_recent_peak_pct: recent_peak_pct(&readings, now),
            disk_free: 900 * G,
            per_job: running
                .iter()
                .map(|s| {
                    let u = Usage {
                        cpu: used(s),
                        mem: s.mem,
                        vram: 0,
                    };
                    (s.job.id.clone(), u)
                })
                .collect(),
            ..Live::default()
        };
        let mut jobs: Vec<Job> = sims.iter().map(|s| s.job.clone()).collect();
        for i in 0..jobs.len() {
            if jobs[i].started_ms.is_some() {
                continue;
            }
            if evaluate(&jobs[i], &jobs, &cap, &live, now) != Decision::Start {
                if alike {
                    break;
                }
                continue;
            }
            jobs[i].state = State::Running;
            jobs[i].started_ms = Some(now);
            out.started += 1;
            out.busy_starts += usize::from(pct >= 90);
            out.stop_s = over_at.map_or(0, |t| (now - t) / 1_000);
        }
        // What this step did, on the jobs that were running before its starts.
        for (s, j) in sims.iter_mut().zip(jobs) {
            if s.job.started_ms.is_some() {
                let did = s.wants(now) * FULL / want.max(FULL) * TICK_MS.unsigned_abs();
                s.work = s.work.map(|w| w.saturating_sub(did));
            }
            s.job = j;
        }
        now += TICK_MS;
        let before = sims.len();
        sims.retain(|s| s.work != Some(0));
        if sims.len() < before {
            out.ended += before - sims.len();
            out.last_end_s = now / 1_000;
        }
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

/// 40 jobs of four sizes with 0.1 to 0.4 cores of idle use. The small half works soon after its start, the large half waits
/// for something shared that comes free at 300 s. Each ends after 30 to 60 s of work at its peak: 12,600 core-seconds, 788 s
/// of all 16 cores.
fn mixed() -> Vec<Sim> {
    // Typical and peak cores, idle use, wake, seconds of full use.
    let kinds = [
        (1, 2, 10, Wake::AfterStart(4), 30),
        (2, 4, 20, Wake::AfterStart(20), 60),
        (4, 8, 40, Wake::Together(300), 60),
        (8, 16, 40, Wake::Together(300), 30),
    ];
    (0..40)
        .map(|i| {
            let (typical, peak, idle, wake, secs) = kinds[i % kinds.len()];
            let h = waiting(typical, peak, 2, 0);
            Sim {
                job: job(i, &h),
                idle,
                burst: h.burst,
                io_threads: h.io_threads,
                mem: h.mem,
                wake,
                work: Some(secs * 1_000 * h.burst),
            }
        })
        .collect()
}

/// Tiny jobs with history (1 core, 6 s, 128M), all queued in the same second.
fn tiny_burst(jobs: usize) -> Vec<Sim> {
    let h = Herd {
        mem: G / 8,
        ..waiting(1, 1, 0, 0)
    };
    (0..jobs)
        .map(|i| Sim {
            job: Job {
                tiny: true,
                wall_p90_ms: Some(6_000),
                ..job(i, &h)
            },
            idle: 0,
            burst: h.burst,
            io_threads: 0,
            mem: h.mem,
            wake: h.wake,
            work: Some(6_000 * h.burst),
        })
        .collect()
}

#[test]
fn a_mixed_herd_with_ending_jobs_stays_bounded() {
    let out = simulate(mixed(), 64 * G, false);
    assert_eq!((out.started, out.ended), (40, 40), "{out:?}");
    assert_eq!(out.most_running, 10, "{out:?}");
    assert_eq!(out.peak_demand_pct, 475, "550 without quiet jobs: {out:?}");
    assert_eq!(out.last_end_s, 1_192, "1126 without quiet jobs: {out:?}");
    assert_eq!(out.busy_starts, 0, "{out:?}");
}

#[test]
fn a_burst_of_tiny_jobs_fills_the_machine_and_no_more() {
    let out = simulate(tiny_burst(300), 64 * G, false);
    assert_eq!((out.started, out.ended), (300, 300), "{out:?}");
    assert_eq!(out.most_running, 14, "{out:?}");
    assert_eq!(out.peak_demand_pct, 87, "{out:?}");
    assert_eq!(out.last_end_s, 178, "113 s of all 16 cores: {out:?}");
}
