use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Command, ExitStatus};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};

use jiff::Timestamp;
use nix::errno::Errno;
use nix::sys::signal::{Signal, kill, killpg};
use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
use nix::unistd::Pid;
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM, SIGTSTP};
use signal_hook::iterator::Signals;

use crate::admit::{Block, Decision, Smoother, evaluate_noted};
use crate::cli::Flags;
use crate::error::Error;
use crate::history::{self, DaemonSeen, Entry};
use crate::job::{Capacity, Job, START_UNKNOWN, State, Usage, Weights};
use crate::log::{self, Event, JobInfo, WaitTally};
use crate::machine::{
    self, OtherSampler, TreeSampler, cpu_times, effective_mem_peak, effective_peak, net_bytes,
    process_start, vram,
};
use crate::marks::{self, FAMILY_VAR, JOB_VAR, Running};
use crate::sample;
use crate::sizes::fmt_size;
use crate::state::StateDir;
use crate::stats::{Stats, children_usage, compute, format_stats};
use crate::tty::{Terminal, TerminalGuard};

pub(crate) const DEFAULT_MEM: u64 = 2 << 30;
const LIVE_RESAMPLE: Duration = Duration::from_secs(10);
const CPU_RESAMPLE: Duration = Duration::from_secs(2);
const SWEEP: Duration = Duration::from_secs(30);
const RAMP_MIN_SLEEP_MS: u64 = 20;
const DEFAULT_GRACE_MS: u64 = 10_000;
const TIMEOUT_EXIT: u8 = 124;
const DISK_FULL_EXIT: u8 = 75;
const TREE_SAMPLE: Duration = Duration::from_millis(500);
const OTHER_SAMPLE: Duration = Duration::from_secs(1);

enum WaitEvent {
    Fs,
    Signal(i32),
    Stop,
}

#[derive(Default)]
struct Sig {
    pgid: AtomicI32,
    last: AtomicI32,
    waiting: AtomicBool,
}

fn forward(pgid: i32, sig: i32) {
    if let Ok(s) = Signal::try_from(sig) {
        let _ = killpg(Pid::from_raw(pgid), s);
        if s != Signal::SIGKILL {
            let _ = killpg(Pid::from_raw(pgid), Signal::SIGCONT);
        }
    }
}

fn spawn_signal_thread(tx: Sender<WaitEvent>) -> Result<Arc<Sig>, Error> {
    let sig = Arc::new(Sig::default());
    let mut signals = Signals::new([SIGINT, SIGTERM, SIGHUP, SIGTSTP])?;
    let shared = sig.clone();
    std::thread::spawn(move || {
        for s in signals.forever() {
            if s == SIGTSTP {
                if shared.waiting.load(Ordering::SeqCst) {
                    let _ = tx.send(WaitEvent::Stop);
                } else if let Err(e) = signal_hook::low_level::emulate_default_handler(s) {
                    eprintln!("admit: cannot stop: {e}");
                }
                continue;
            }
            shared.last.store(s, Ordering::SeqCst);
            let pg = shared.pgid.load(Ordering::SeqCst);
            if pg > 0 {
                forward(pg, s);
            }
            let _ = tx.send(WaitEvent::Signal(s));
        }
    });
    Ok(sig)
}

struct JobGuard<'a> {
    state: &'a StateDir,
    id: String,
}

impl Drop for JobGuard<'_> {
    fn drop(&mut self) {
        self.state.remove_job(&self.id);
    }
}

pub fn now_ms() -> i64 {
    Timestamp::now().as_millisecond()
}

fn default_cpu(_cmd: &[String], cap: &Capacity) -> u32 {
    cap.cpu
}

pub(crate) struct Resolved {
    pub(crate) weights: Weights,
    pub(crate) decision: history::Decision,
    mem_peak_at_ms: Option<i64>,
    mem_peak: Option<u64>,
    settle_ms: i64,
    typical_cpu: Option<u32>,
    wall_p90_ms: Option<i64>,
    cpu_peak: Option<u32>,
    tiny: bool,
    mem_unseen: bool,
}

pub(crate) fn admit_shape(
    cmd: &[String],
    hist: Option<history::Defaults>,
    cpu_flag: Option<u32>,
    cap: &Capacity,
) -> (i64, Option<u32>) {
    let settle = crate::admit::settle_window_ms(hosts_vm_work(cmd), hist.map(|d| d.cpu_peak_at_ms));
    let typical = match (cpu_flag, hist.map(|d| d.typical_cpu)) {
        (Some(f), Some(h)) if !hosts_vm_work(cmd) => Some(f.min(h)),
        (Some(f), Some(_)) => Some(f),
        (f, h) => f.or(h),
    }
    .map(|c| c.min(cap.cpu));
    (settle, typical)
}

pub(crate) fn cold_weights(cmd: &[String], cap: &Capacity) -> Weights {
    Weights {
        cpu: default_cpu(cmd, cap),
        mem: DEFAULT_MEM,
        vram: 0,
        disk: 0,
    }
}

pub(crate) fn resolve_weights(
    state: &StateDir,
    flags: &Flags,
    cmd: &[String],
    cwd: &str,
    cap: &Capacity,
) -> Resolved {
    let d = history::decide(
        &state.history_path(),
        cmd,
        cwd,
        history::repo_key(Path::new(cwd)).as_deref(),
        flags,
        cold_weights(cmd, cap),
    );
    let (weights, tiny) = weigh(&d, cap);
    let shape_cpu = flags.force_cpu.or(flags
        .cpu
        .filter(|_| d.timing.is_none() || hosts_vm_work(cmd)));
    let (settle_ms, typical_cpu) = admit_shape(cmd, d.timing, shape_cpu, cap);
    Resolved {
        weights,
        settle_ms,
        typical_cpu,
        wall_p90_ms: d
            .timing
            .and_then(|t| t.wall_p90_ms)
            .and_then(|ms| i64::try_from(ms).ok()),
        mem_peak_at_ms: d
            .timing
            .and_then(|t| t.mem_peak_at_ms)
            .and_then(|ms| i64::try_from(ms).ok()),
        mem_peak: d.timing.and_then(|t| t.mem_peak),
        cpu_peak: d
            .timing
            .and_then(|t| t.cpu_peak_centi)
            .filter(|_| d.cpu.forced.is_none())
            .and_then(|c| u32::try_from(c).ok()),
        tiny,
        mem_unseen: d.timing.is_some_and(|t| t.mem_unseen) && !mem_declared(&d.mem),
        decision: d,
    }
}

/// What a decision reserves, and whether the job is a tiny one.
fn weigh(d: &history::Decision, cap: &Capacity) -> (Weights, bool) {
    let mut weights = cap.clamp(Weights {
        cpu: u32::try_from(d.cpu.value).unwrap_or(u32::MAX),
        mem: d.mem.value,
        vram: d.vram.value,
        disk: d.disk.value,
    });
    // A forced or declared ask stands; learned peaks only describe the runs, never override what the caller said.
    let learned = d.cpu.forced.is_none() && !mem_declared(&d.mem) && d.vram.forced.is_none();
    let tiny = learned && d.timing.is_some_and(|t| t.tiny);
    if tiny && let Some(t) = d.timing {
        // Reserve the measured peak, not the padded ask: a tiny job holds what it uses.
        if let Some(peak) = t.mem_peak {
            weights.mem = weights.mem.min(peak);
        }
        if let Some(c) = t.cpu_peak_centi {
            weights.cpu = weights
                .cpu
                .min(u32::try_from(c.div_ceil(100).max(1)).unwrap_or(u32::MAX));
        }
    }
    (weights, tiny)
}

/// What the daemons of the job's family hold now. `None` when it asks for none, or when it cannot be told.
pub(crate) fn daemons_now(r: &Resolved, running: &[Job]) -> Option<u64> {
    let family = r.decision.daemon.as_ref()?.family.as_deref()?;
    machine::family_daemons(family, running)
}

/// Whether another live job of `family` comes before `job` for a daemon: it runs, or it has waited longer. A daemon may
/// serve one job at a time (Gradle's does), so of several jobs only the first counts on it.
fn daemon_taken(family: &str, job: &Job, jobs: &[Job]) -> bool {
    jobs.iter().any(|j| {
        j.id != job.id
            && (j.state == State::Running || (j.enqueued_ms, &j.id) < (job.enqueued_ms, &job.id))
            && history::family(&j.cmd).as_deref() == Some(family)
    })
}

/// Settle the daemon's part of the job's ask with what its family's daemons hold (`daemons_now`) and the live `jobs`.
/// Read `jobs` and start the job under one hold of the state lock: then no two jobs count on the same daemon.
pub(crate) fn settle_daemon(
    r: &mut Resolved,
    job: &mut Job,
    jobs: &[Job],
    held: Option<u64>,
    cap: &Capacity,
) {
    let Some(daemon) = &r.decision.daemon else {
        return;
    };
    let taken = daemon
        .family
        .as_deref()
        .is_some_and(|f| daemon_taken(f, job, jobs));
    r.decision.settle_daemon(if taken {
        DaemonSeen::Taken
    } else {
        held.map_or(DaemonSeen::Unknown, DaemonSeen::Free)
    });
    (r.weights, r.tiny) = weigh(&r.decision, cap);
    r.mem_peak = r.decision.timing.and_then(|t| t.mem_peak);
    // A learned daemon means a learned ask, so nothing here was declared by the caller (`make_job`).
    job.weights = r.weights;
    job.tiny = r.tiny;
    job.mem_peak = r.mem_peak;
}

fn mem_declared(ask: &history::Ask) -> bool {
    matches!(ask.source, history::Source::Forced | history::Source::Hint)
}

fn show_cores(centi: u64) -> String {
    format!("{}.{:02} cores", centi / 100, centi % 100)
}

fn announce_forced(d: &history::Decision) -> Vec<String> {
    type Row<'a> = (&'a str, &'a history::Ask, u64, fn(u64) -> String);
    let rows: [Row; 4] = [
        ("cpu", &d.cpu, 100, show_cores),
        ("mem", &d.mem, 1, fmt_size),
        ("vram", &d.vram, 1, fmt_size),
        ("disk", &d.disk, 1, fmt_size),
    ];
    let mut names = Vec::new();
    for (name, ask, scale, show) in rows {
        let Some(f) = ask.forced else { continue };
        names.push(name.to_string());
        eprintln!(
            "admit: forcing {name} to {} (history and hints ignored)",
            show(f.saturating_mul(scale))
        );
        if let Some(w) =
            history::force_warning(name, f.saturating_mul(scale), ask.recent_peak, show)
        {
            eprintln!("admit: warning: {w}");
        }
    }
    names
}

pub const DEFAULT_NICE: u8 = 10;

fn nice_level() -> u8 {
    crate::state::env_var("ADMIT_NICE")
        .and_then(|v| v.into_string().ok())
        .and_then(|v| v.trim().parse::<u8>().ok())
        .map_or(DEFAULT_NICE, |n| n.min(19))
}

fn niced(first: &str, rest: &[String]) -> Command {
    let level = nice_level();
    let nice = Path::new("/usr/bin/nice");
    let vm = std::iter::once(first)
        .chain(rest.iter().map(String::as_str))
        .any(|a| a.contains("docker"));
    if level == 0 || vm || !nice.exists() {
        let mut c = Command::new(first);
        c.args(rest);
        return c;
    }
    let mut c = Command::new(nice);
    c.arg("-n")
        .arg(level.to_string())
        .arg("--")
        .arg(first)
        .args(rest);
    c
}

fn exec_nested(state: &StateDir, cmd: &[String]) -> Option<Error> {
    let id = crate::state::env_var(JOB_VAR)?.into_string().ok()?;
    let job = state.read_job(&id)?;
    if job.state != State::Running || !state.job_alive(&job) {
        return None;
    }
    let (first, rest) = cmd.split_first()?;
    Some(Error::Io(Command::new(first).args(rest).exec()))
}

pub fn run(state: &StateDir, flags: &Flags, cmd: &[String]) -> Result<u8, Error> {
    if let Some(e) = exec_nested(state, cmd) {
        eprintln!(
            "admit: cannot run {}: {e}",
            cmd.first().map_or("", String::as_str)
        );
        return Ok(127);
    }
    state.ensure()?;
    let cwd = std::env::current_dir()?;
    let cwd_str = cwd.to_string_lossy().into_owned();
    let cap = machine::capacity(&cwd)?;
    let mut r = resolve_weights(state, flags, cmd, &cwd_str, &cap);
    let weights = r.weights;
    let forced = announce_forced(&r.decision);

    let (tx, rx) = channel();
    let sig = spawn_signal_thread(tx.clone())?;
    let _watcher = watch(&state.jobs_dir(), tx)?;

    let pid = std::process::id();
    let enqueued_ms = now_ms();
    let mut job = make_job(&r, cmd, cwd_str, pid, probe_start(pid), enqueued_ms);
    let _guard = JobGuard {
        state,
        id: job.id.clone(),
    };
    let _job_lock = {
        let _lock = state.lock()?;
        let held = state.hold_job_lock(&job.id)?;
        state.write_job(&job)?;
        held
    };
    let mut info = JobInfo::new(&job.id, pid, &job.cwd, cmd, weights);
    info.forced = forced;
    info.pool = Some(r.decision.mem.origin().into());
    log::prune(state.base());
    log::record(
        state.base(),
        &Event::Queued {
            ts: Timestamp::now(),
            job: info.clone(),
        },
    );
    sample::spawn(state, cwd.clone(), cap);
    sig.waiting.store(true, Ordering::SeqCst);
    let mut tally = WaitTally::default();
    let acquired = acquire(state, &cwd, &cap, &mut r, &mut job, &rx, &mut tally);
    sig.waiting.store(false, Ordering::SeqCst);
    let reserved_cpu = match acquired {
        Ok(cores) => cores,
        Err(Error::Interrupted(s)) => return Ok(u8::try_from(128 + s).unwrap_or(130)),
        Err(Error::DiskFull(why)) => {
            eprintln!("admit: {why}");
            return Ok(DISK_FULL_EXIT);
        }
        Err(e) => return Err(e),
    };
    // The daemon's part of the ask is settled while the job waits.
    (info.cpu, info.mem) = (job.weights.cpu, job.weights.mem);
    let queued_ms = u64::try_from(now_ms() - enqueued_ms).unwrap_or(0);
    log::record(
        state.base(),
        &Event::Started {
            ts: Timestamp::now(),
            job: info.clone(),
            wait_ms: queued_ms,
            reasons: tally.reasons(),
            reserved_cpu,
            reserved_mem: crate::admit::job_reserve(&job, cap.mem),
        },
    );
    execute(state, &cap, &job, &info, &sig, flags.timeout(), queued_ms)
}

pub(crate) fn make_job(
    r: &Resolved,
    cmd: &[String],
    cwd: String,
    pid: u32,
    start_time: u64,
    enqueued_ms: i64,
) -> Job {
    Job {
        id: format!("{enqueued_ms:013}-{pid}"),
        pid,
        start_time,
        weights: r.weights,
        cmd: cmd.to_vec(),
        cwd,
        state: State::Queued,
        enqueued_ms,
        started_ms: None,
        blocked_by: None,
        mem_declared: mem_declared(&r.decision.mem),
        mem_peak_at_ms: r.mem_peak_at_ms.filter(|_| !mem_declared(&r.decision.mem)),
        mem_peak: r.mem_peak.filter(|_| !mem_declared(&r.decision.mem)),
        vram_declared: mem_declared(&r.decision.vram),
        v: crate::job::JOB_VERSION,
        settle_ms: Some(r.settle_ms),
        typical_cpu: r.typical_cpu,
        wall_p90_ms: r.wall_p90_ms,
        cpu_peak: r.cpu_peak,
        tiny: r.tiny,
        mem_unseen: r.mem_unseen,
    }
}

/// The process start time, retried; when it cannot be read, the marker that makes liveness check the pid only
/// (never 0 or a wrong time, which would let other processes delete a live job's file).
fn probe_start(pid: u32) -> u64 {
    for _ in 0..5 {
        if let Some(t) = process_start(pid) {
            return t;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    START_UNKNOWN
}

fn watch(dir: &Path, tx: Sender<WaitEvent>) -> Result<notify::RecommendedWatcher, Error> {
    use notify::Watcher;
    let mut w = notify::recommended_watcher(move |_res: notify::Result<notify::Event>| {
        let _ = tx.send(WaitEvent::Fs);
    })?;
    w.watch(dir, notify::RecursiveMode::NonRecursive)?;
    Ok(w)
}

fn wait_timeout(
    live_blocked: bool,
    block: Block,
    ramp_end_ms: Option<i64>,
    now_ms: i64,
) -> Duration {
    let resample = if block.is_cpu() || block == Block::Ramp {
        CPU_RESAMPLE
    } else {
        LIVE_RESAMPLE
    };
    if let Some(end) = ramp_end_ms {
        let left = u64::try_from(end - now_ms + 1).unwrap_or(0);
        return Duration::from_millis(left.max(RAMP_MIN_SLEEP_MS)).min(resample);
    }
    if live_blocked { resample } else { SWEEP }
}

/// Waits until the job may start. Returns the cores it reserves at that moment, within the cores macOS recommends.
fn acquire(
    state: &StateDir,
    cwd: &Path,
    cap: &Capacity,
    r: &mut Resolved,
    job: &mut Job,
    rx: &Receiver<WaitEvent>,
    tally: &mut WaitTally,
) -> Result<u32, Error> {
    let mut smoother = Smoother::default();
    let mut said = String::new();
    let mut written = job.weights;
    loop {
        let running: Vec<Job> = state
            .read_jobs()
            .into_iter()
            .filter(|j| j.state == State::Running)
            .collect();
        let (current, mut live) = machine::live(cwd, cap, &running)?;
        live.non_heavy = smoother.push(live.non_heavy);
        let daemons = daemons_now(r, &running);
        let (decision, reserved_cpu) = {
            let _lock = state.lock()?;
            let jobs = state.live_jobs();
            settle_daemon(r, job, &jobs, daemons, cap);
            // Clamp the original ask anew so the reservation can grow again.
            job.weights.cpu = r.weights.cpu.min(current.cpu);
            live.stopped = machine::stopped_ids(&jobs);
            let now = now_ms();
            state.push_busy(now, live.cpu_pct, crate::admit::BUSY_WINDOW_MS);
            let readings = state.busy_readings();
            live.cpu_sustained_pct = crate::admit::sustained_pct(live.cpu_pct, &readings, now);
            live.cpu_recent_peak_pct = crate::admit::recent_peak_pct(&readings, now);
            let (d, note) = evaluate_noted(job, &jobs, &current, &live, now);
            if let Some(note) = note {
                eprintln!("admit: {note}");
            }
            let by = match &d {
                Decision::Wait { block, reason, .. } => {
                    Some(crate::admit::blocked_label(*block, reason))
                }
                _ => None,
            };
            // Every write wakes all waiters, so a daemon's small ups and downs are not worth one.
            let moved = job.weights.cpu != written.cpu
                || job.weights.mem.abs_diff(written.mem) > written.mem / 8;
            if d != Decision::Start && (job.blocked_by != by || moved) {
                job.blocked_by = by;
                written = job.weights;
                state.write_job(job)?;
            }
            let reserved_cpu = job.weights.cpu;
            if d == Decision::Start {
                // Nothing rewrites a running job's file, so it holds the full ask: every reader clamps it to the
                // cores of the moment, and it counts in full once a limit lifts.
                job.weights.cpu = r.weights.cpu;
                job.blocked_by = None;
                job.state = State::Running;
                job.started_ms = Some(now_ms());
                state.write_job(job)?;
            }
            (d, reserved_cpu)
        };
        let (reason, live_blocked, block, ramp_end_ms) = match decision {
            Decision::Start => {
                tally.note(now_ms(), None);
                return Ok(reserved_cpu);
            }
            Decision::Fail(why) => return Err(Error::DiskFull(why)),
            Decision::Wait {
                reason,
                live,
                block,
                ramp_end_ms,
            } => (reason, live, block, ramp_end_ms),
        };
        tally.note(now_ms(), Some(block));
        if said != reason {
            eprintln!("admit: waiting ({reason})");
            said = reason;
        }
        let mut event = rx.recv_timeout(wait_timeout(live_blocked, block, ramp_end_ms, now_ms()));
        while matches!(event, Ok(WaitEvent::Fs)) {
            match rx.try_recv() {
                Ok(next) => event = Ok(next),
                Err(_) => break,
            }
        }
        match event {
            Ok(WaitEvent::Signal(s)) => return Err(Error::Interrupted(s)),
            Ok(WaitEvent::Stop) => park(state, job)?,
            Ok(WaitEvent::Fs) | Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                return Err(Error::Probe("event channel closed".into()));
            }
        }
    }
}

fn park(state: &StateDir, job: &mut Job) -> Result<(), Error> {
    set_state(state, job, State::Stopped)?;
    kill(Pid::this(), Signal::SIGSTOP)?;
    set_state(state, job, State::Queued)
}

fn set_state(state: &StateDir, job: &mut Job, to: State) -> Result<(), Error> {
    let _lock = state.lock()?;
    job.state = to;
    state.write_job(job)
}

fn exit_code(status: ExitStatus) -> i32 {
    status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(0))
}

pub const VRAM_NOISE: u64 = 256 << 20;

#[must_use]
pub fn vram_rise(baseline: u64, peak: u64) -> u64 {
    Some(peak.saturating_sub(baseline))
        .filter(|r| *r >= VRAM_NOISE)
        .unwrap_or(0)
}

type VramPeak = std::thread::JoinHandle<(u64, u64)>;

fn vram_sampler(cap: &Capacity) -> Option<(Sender<()>, VramPeak)> {
    if cap.vram == 0 || cap.vram_is_ram {
        return None;
    }
    let baseline = vram().map(|(_, used)| used)?;
    let (stop_tx, stop_rx) = channel::<()>();
    let handle = std::thread::spawn(move || {
        let mut peak = baseline;
        loop {
            peak = peak.max(vram().map_or(0, |(_, used)| used));
            if !matches!(
                stop_rx.recv_timeout(Duration::from_secs(2)),
                Err(RecvTimeoutError::Timeout)
            ) {
                return (baseline, peak);
            }
        }
    });
    Some((stop_tx, handle))
}

#[derive(Default)]
struct TreePeak {
    usage: Usage,
    mem_at_ms: u64,
    cpu_at_ms: u64,
    cpu_sustained: u64,
    daemon: u64,
    daemon_rise: u64,
    born_outside: u64,
    left: u64,
    left_at_peak: u64,
}

fn cpu_peak_at(samples: &[(u64, u64)]) -> u64 {
    let peak = samples.iter().map(|(_, c)| *c).max().unwrap_or(0);
    if peak == 0 {
        return 0;
    }
    samples
        .iter()
        .find(|(_, c)| c * 4 >= peak * 3)
        .map_or(0, |(ms, _)| *ms)
}

/// The jobs holding a slot now, always with `own` among them.
fn running_with(dir: &StateDir, own: &Running) -> Vec<Running> {
    let mut jobs = dir.read_jobs();
    jobs.retain(|j| j.state == State::Running);
    let mut r = marks::running(&jobs);
    if !r.iter().any(|j| j.id == own.id) {
        r.push(own.clone());
    }
    r
}

/// Samples the job's processes until it is sent the job's process group (which is dead by then) or the sender is
/// dropped. Only the first takes a last look at what outlived the job.
fn tree_sampler(
    dir: &StateDir,
    job: &Job,
    family: Option<String>,
) -> Option<(Sender<i32>, std::thread::JoinHandle<TreePeak>)> {
    let own = Running::from(job);
    let (dir, me) = (dir.clone(), own.clone());
    let mut sampler = TreeSampler::new(own, family, move || running_with(&dir, &me)).ok()?;
    let (stop_tx, stop_rx) = channel::<i32>();
    let started = Instant::now();
    let handle = std::thread::spawn(move || {
        let mut peak = TreePeak::default();
        let mut cpu = Vec::new();
        let mut daemon_start = None;
        loop {
            let s = sampler.sample();
            let at = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            if s.usage.mem > peak.usage.mem {
                peak.mem_at_ms = at;
            }
            cpu.push((at, s.usage.cpu));
            peak.usage = peak.usage.max(s.usage);
            let base = *daemon_start.get_or_insert(s.daemon_mem);
            peak.daemon = peak.daemon.max(s.daemon_mem);
            peak.daemon_rise = peak.daemon_rise.max(s.daemon_mem.saturating_sub(base));
            peak.born_outside = peak.born_outside.max(s.born_outside);
            let stop = stop_rx.recv_timeout(TREE_SAMPLE);
            if stop == Err(RecvTimeoutError::Timeout) {
                continue;
            }
            if let Ok(pgid) = stop {
                (peak.left, peak.left_at_peak) = sampler.left(pgid);
            }
            peak.cpu_at_ms = cpu_peak_at(&cpu);
            peak.cpu_sustained = crate::admit::sustained_level(&cpu);
            return peak;
        }
    });
    Some((stop_tx, handle))
}

fn other_sampler(dir: &StateDir, job: &Job, cores: u32) -> Option<OtherHandle> {
    let mut sampler = OtherSampler::new(cores).ok()?;
    let own = Running::from(job);
    let running = move |d: &StateDir| running_with(d, &own);
    sampler.sample(&running(dir));
    let mut sum = Usage::default();
    for _ in 0..4 {
        std::thread::sleep(Duration::from_millis(250));
        let s = sampler.sample(&running(dir));
        sum = Usage {
            cpu: sum.cpu + s.cpu,
            mem: sum.mem + s.mem,
            vram: 0,
        };
    }
    let baseline = Usage {
        cpu: sum.cpu / 4,
        mem: sum.mem / 4,
        vram: 0,
    };
    let (stop_tx, stop_rx) = channel::<()>();
    let dir = dir.clone();
    let started = Instant::now();
    let handle = std::thread::spawn(move || {
        let (mut cpu, mut mem) = (vec![], vec![]);
        let mut cpu_timed = vec![];
        let (mut max_mem, mut mem_at_ms) = (0, 0);
        loop {
            let s = sampler.sample(&running(&dir));
            let c = s.cpu.saturating_sub(baseline.cpu);
            cpu_timed.push((
                u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                c,
            ));
            cpu.push(c);
            let rise = s.mem.saturating_sub(baseline.mem);
            if rise > max_mem {
                max_mem = rise;
                mem_at_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            }
            mem.push(rise);
            if !matches!(
                stop_rx.recv_timeout(OTHER_SAMPLE),
                Err(RecvTimeoutError::Timeout)
            ) {
                return OtherPeak {
                    cpu: p90(&mut cpu),
                    mem: p90(&mut mem),
                    mem_at_ms,
                    cpu_at_ms: cpu_peak_at(&cpu_timed),
                };
            }
        }
    });
    Some(OtherHandle {
        stop: stop_tx,
        handle,
    })
}

fn p90(samples: &mut [u64]) -> u64 {
    if samples.is_empty() {
        return 0;
    }
    samples.sort_unstable();
    samples[(samples.len() * 9).div_ceil(10) - 1]
}

pub(crate) fn hosts_vm_work(cmd: &[String]) -> bool {
    cmd.iter().any(|a| a.contains("docker"))
}

struct OtherPeak {
    cpu: u64,
    mem: u64,
    mem_at_ms: u64,
    cpu_at_ms: u64,
}

struct OtherHandle {
    stop: Sender<()>,
    handle: std::thread::JoinHandle<OtherPeak>,
}

fn wait_child(pid: Pid, term: Option<Terminal>) -> Result<ExitStatus, nix::Error> {
    loop {
        match waitpid(pid, Some(WaitPidFlag::WUNTRACED)) {
            Ok(WaitStatus::Exited(_, code)) => return Ok(ExitStatus::from_raw(code << 8)),
            Ok(WaitStatus::Signaled(_, sig, _)) => return Ok(ExitStatus::from_raw(sig as i32)),
            Ok(WaitStatus::Stopped(..)) => {
                if let Some(t) = term {
                    t.take_back();
                }
                let _ = kill(Pid::this(), Signal::SIGSTOP);
                if let Some(t) = term {
                    t.give_to_child();
                }
                let _ = killpg(pid, Signal::SIGCONT);
            }
            Ok(_) | Err(Errno::EINTR) => {}
            Err(e) => return Err(e),
        }
    }
}

fn record_finished(
    dir: &StateDir,
    job: &Job,
    info: &JobInfo,
    stats: Stats,
    exit: ExitStatus,
    timed_out: bool,
) -> i32 {
    let code = if timed_out {
        i32::from(TIMEOUT_EXIT)
    } else {
        exit_code(exit)
    };
    let entry = Entry {
        ts: Timestamp::now(),
        cmd: job.cmd.clone(),
        cwd: job.cwd.clone(),
        requested: job.weights,
        measured: stats,
        exit_code: code,
        v: crate::history::VERSION,
        repo: history::repo_key(Path::new(&job.cwd)),
        forced: info.forced.clone(),
    };
    if let Err(e) = history::append(&dir.history_path(), &entry) {
        eprintln!("admit: could not write history: {e}");
    }
    log::record(
        dir.base(),
        &Event::Finished {
            ts: Timestamp::now(),
            job: info.clone(),
            exit: code,
            wall_ms: stats.run_ms,
            cpu_ms: stats.cpu_user_ms + stats.cpu_sys_ms,
            peak_rss: stats.peak_tree_rss.max(stats.peak_rss),
        },
    );
    code
}

#[expect(clippy::too_many_lines, reason = "the run context in one place")]
fn execute(
    dir: &StateDir,
    cap: &Capacity,
    job: &Job,
    info: &JobInfo,
    sig: &Sig,
    timeout: Duration,
    queued_ms: u64,
) -> Result<u8, Error> {
    let (first, rest) = job
        .cmd
        .split_first()
        .ok_or_else(|| Error::Usage("no command".into()))?;
    let mut command = niced(first, rest);
    command.process_group(0).env(JOB_VAR, &job.id);
    let family = history::family(&job.cmd);
    match &family {
        Some(f) => command.env(FAMILY_VAR, f),
        // Never pass on the family of an outer job.
        None => command.env_remove(FAMILY_VAR),
    };

    let usage_before = children_usage()?;
    let net_before = net_bytes();
    let steal_before = cpu_times().map(|t| t.steal);
    let sampler = vram_sampler(cap);
    let tree = tree_sampler(dir, job, family);
    let other = if hosts_vm_work(&job.cmd) {
        other_sampler(dir, job, cap.cpu)
    } else {
        None
    };
    let started = Instant::now();
    let child = match command.spawn() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("admit: cannot run {first}: {e}");
            return Ok(127);
        }
    };
    let pgid = i32::try_from(child.id()).map_err(|_| Error::Probe("pid out of range".into()))?;
    sig.pgid.store(pgid, Ordering::SeqCst);
    let pending = sig.last.load(Ordering::SeqCst);
    if pending != 0 {
        forward(pgid, pending);
    }

    let term = Terminal::claim(Pid::from_raw(pgid));
    let tty = TerminalGuard(term);
    let (wtx, wrx) = channel();
    std::thread::spawn(move || {
        let _ = wtx.send(wait_child(Pid::from_raw(pgid), term));
    });
    let grace = Duration::from_millis(
        crate::state::env_var("ADMIT_KILL_GRACE_MS")
            .and_then(|v| v.into_string().ok())
            .and_then(|v| v.parse().ok())
            .unwrap_or(DEFAULT_GRACE_MS),
    );
    let (result, timed_out) = if let Ok(r) = wrx.recv_timeout(timeout) {
        (r, false)
    } else {
        forward(pgid, SIGTERM);
        let r = wrx.recv_timeout(grace).unwrap_or_else(|_| {
            forward(pgid, 9);
            wrx.recv().unwrap_or_else(|_| Ok(ExitStatus::from_raw(0)))
        });
        (r, true)
    };
    forward(pgid, 9);
    drop(tty);
    let exit = result?;
    let run_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

    let mut stats = compute(queued_ms, run_ms, usage_before, children_usage()?);
    let net_after = net_bytes();
    stats.net_in = net_after.0.saturating_sub(net_before.0);
    stats.net_out = net_after.1.saturating_sub(net_before.1);
    stats.steal_ms = steal_before
        .zip(cpu_times())
        .map(|(a, b)| b.steal.saturating_sub(a) * 10);
    if let Some((baseline, peak)) = sampler.and_then(|(stop, h)| {
        drop(stop);
        h.join().ok()
    }) {
        stats.peak_vram = Some(peak).filter(|v| *v > 0);
        stats.vram_rise = Some(vram_rise(baseline, peak));
    }
    let tree_peak = tree.and_then(|(stop, h)| {
        // The process group is dead by now: what the last look still finds has detached.
        let _ = stop.send(pgid);
        h.join().ok()
    });
    let other_peak = other.and_then(|o| {
        drop(o.stop);
        o.handle.join().ok()
    });
    if let Some(peak) = tree_peak {
        stats.peak_tree_rss = peak.usage.mem;
        stats.peak_centi_cores = peak.usage.cpu;
        stats.peak_mem_at_ms = peak.mem_at_ms;
        stats.peak_cpu_at_ms = peak.cpu_at_ms;
        stats.sustained_centi_cores = peak.cpu_sustained;
        stats.left_mem = peak.left;
        stats.left_at_peak_mem = peak.left_at_peak;
        stats.peak_daemon_mem = peak.daemon;
        stats.daemon_rise_mem = peak.daemon_rise;
        stats.born_outside_mem = peak.born_outside;
    }
    if let Some(other) = other_peak {
        stats.peak_other_centi_cores = other.cpu;
        if other.cpu > stats.peak_centi_cores {
            stats.peak_cpu_at_ms = other.cpu_at_ms;
            stats.sustained_centi_cores = 0;
        }
        stats.peak_centi_cores = effective_peak(stats.peak_centi_cores, other.cpu, 0, cap.cpu);
        stats.peak_other_mem = other.mem;
        if other.mem > stats.peak_tree_rss {
            stats.peak_mem_at_ms = other.mem_at_ms;
        }
        stats.peak_tree_rss = effective_mem_peak(stats.peak_tree_rss, other.mem, cap.mem);
    }
    stats.timed_out = timed_out;
    eprintln!("{}", format_stats(&stats));

    let code = record_finished(dir, job, info, stats, exit, timed_out);
    Ok(u8::try_from(code & 0xff).unwrap_or(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cold_and_docker_jobs_settle_longer_and_declared_cpu_caps_the_learned_typical() {
        let cap = Capacity {
            cpu: 16,
            mem: 64 << 30,
            vram: 0,
            disk_total: 1 << 40,
            vram_is_ram: true,
        };
        let c = |a: &[&str]| a.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
        let learned = history::Defaults {
            cpu: 12,
            mem: 1 << 30,
            vram: None,
            mem_peak_at_ms: None,
            mem_peak: None,
            cpu_peak_at_ms: 2_000,
            typical_cpu: 3,
            wall_p90_ms: None,
            cpu_peak_centi: None,
            tiny: false,
            mem_unseen: false,
        };
        let build = c(&["cargo", "build"]);
        assert_eq!(admit_shape(&build, None, None, &cap), (15_000, None));
        assert_eq!(
            admit_shape(&build, Some(learned), None, &cap),
            (10_000, Some(3))
        );
        assert_eq!(
            admit_shape(&build, Some(learned), Some(6), &cap),
            (10_000, Some(3))
        );
        assert_eq!(
            admit_shape(&build, Some(learned), Some(2), &cap),
            (10_000, Some(2))
        );
        assert_eq!(admit_shape(&build, None, Some(6), &cap), (15_000, Some(6)));
        let late = history::Defaults {
            cpu_peak_at_ms: 45_000,
            ..learned
        };
        assert_eq!(admit_shape(&build, Some(late), None, &cap).0, 45_000);
        let docker = c(&["docker", "build", "."]);
        assert_eq!(admit_shape(&docker, Some(learned), None, &cap).0, 30_000);
        assert_eq!(
            admit_shape(&docker, Some(learned), Some(12), &cap),
            (30_000, Some(12))
        );
        assert_eq!(niced("docker", &c(&["build"])).get_program(), "docker");
    }

    #[test]
    fn cold_and_docker_jobs_ask_for_the_whole_machine() {
        let cap = Capacity {
            cpu: 16,
            mem: 64 << 30,
            vram: 0,
            disk_total: 1 << 40,
            vram_is_ram: true,
        };
        let cold = |c: &[&str]| {
            default_cpu(
                &c.iter().map(|s| (*s).to_string()).collect::<Vec<_>>(),
                &cap,
            )
        };
        assert_eq!(cold(&["cargo", "build"]), 16);
        assert_eq!(cold(&["docker", "build", "."]), 16);
        assert_eq!(cold(&["docker", "compose", "up"]), 16);
        assert_eq!(cold(&["make", "docker-build"]), 16);
    }

    #[test]
    fn p90_is_sustained_not_a_spike_and_only_docker_uses_the_machine() {
        let mut s: Vec<u64> = (1..=10).map(|i| if i == 10 { 1500 } else { 100 }).collect();
        assert_eq!(p90(&mut s), 100);
        assert_eq!(p90(&mut []), 0);
        let c = |v: &[&str]| v.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();
        assert!(hosts_vm_work(&c(&["docker", "build"])));
        assert!(hosts_vm_work(&c(&["make", "docker-build"])));
        assert!(!hosts_vm_work(&c(&["cargo", "test"])));
    }

    #[test]
    fn cpu_time_to_peak_is_when_three_quarters_of_the_peak_first_showed() {
        let samples = [
            (0, 50),
            (8_000, 200),
            (16_000, 400),
            (24_000, 1_300),
            (30_000, 1_600),
        ];
        assert_eq!(cpu_peak_at(&samples), 24_000);
        assert_eq!(cpu_peak_at(&[]), 0);
        assert_eq!(cpu_peak_at(&[(500, 0)]), 0);
    }

    #[test]
    fn a_ramp_sleeps_until_its_end_not_a_fixed_ten_seconds() {
        let ms = Duration::from_millis;
        assert_eq!(
            wait_timeout(true, Block::Ramp, Some(11_500), 10_000),
            ms(1501)
        );
        assert_eq!(
            wait_timeout(true, Block::Ramp, Some(13_000), 10_000),
            CPU_RESAMPLE
        );
        assert_eq!(
            wait_timeout(true, Block::Ramp, Some(70_000), 10_000),
            CPU_RESAMPLE
        );
        assert_eq!(
            wait_timeout(true, Block::Ramp, Some(10_000), 10_000),
            ms(RAMP_MIN_SLEEP_MS)
        );
        assert_eq!(
            wait_timeout(true, Block::Ramp, Some(9_000), 10_000),
            ms(RAMP_MIN_SLEEP_MS)
        );
        assert_eq!(wait_timeout(true, Block::Cpu, None, 0), CPU_RESAMPLE);
        assert_eq!(wait_timeout(true, Block::Mem, None, 0), LIVE_RESAMPLE);
        assert_eq!(wait_timeout(false, Block::Queue, None, 0), SWEEP);
    }

    #[test]
    fn a_cold_command_asks_two_gib_not_four() {
        let cap = Capacity {
            cpu: 16,
            mem: 64 << 30,
            vram: 0,
            disk_total: 1 << 40,
            vram_is_ram: false,
        };
        assert_eq!(cold_weights(&["x".to_string()], &cap).mem, 2 << 30);
    }

    #[test]
    fn of_several_jobs_only_the_first_counts_on_a_daemon() {
        const G: u64 = 1 << 30;
        let cap = Capacity {
            cpu: 16,
            mem: 64 * G,
            vram: 0,
            disk_total: 1 << 40,
            vram_is_ram: false,
        };
        let c = |a: &[&str]| a.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
        let test = c(&["./gradlew", "test"]);
        let runs: Vec<Entry> = (0..3)
            .map(|_| Entry {
                ts: Timestamp::UNIX_EPOCH,
                cmd: test.clone(),
                cwd: "/a".into(),
                requested: Weights::default(),
                measured: Stats {
                    centi_cores: 100,
                    peak_tree_rss: G,
                    left_mem: 3 * G,
                    ..Stats::default()
                },
                exit_code: 0,
                v: history::VERSION,
                repo: None,
                forced: Vec::new(),
            })
            .collect();
        let resolved = || {
            let cold = cold_weights(&test, &cap);
            let d = history::decide_with(&runs, &test, "/a", None, 0, &Flags::default(), cold);
            let (weights, tiny) = weigh(&d, &cap);
            Resolved {
                weights,
                tiny,
                mem_peak: d.timing.and_then(|t| t.mem_peak),
                mem_peak_at_ms: None,
                settle_ms: 0,
                typical_cpu: None,
                wall_p90_ms: None,
                cpu_peak: None,
                mem_unseen: false,
                decision: d,
            }
        };
        let job = |cmd: &[&str], pid: u32, at: i64, state: State| {
            let mut j = make_job(&resolved(), &c(cmd), "/a".into(), pid, 0, at);
            j.state = state;
            j
        };
        // The memory `me` asks for beside `jobs`, with an idle daemon of 3G.
        let ask = |me: &Job, jobs: &[Job]| {
            let (mut r, mut me) = (resolved(), me.clone());
            settle_daemon(&mut r, &mut me, jobs, Some(3 * G), &cap);
            assert_eq!(me.weights, r.weights);
            me.weights.mem
        };
        let gradlew = |pid, at, state| job(&["./gradlew", "build"], pid, at, state);
        let warm = ask(&gradlew(1, 5, State::Queued), &[]);
        let cold = warm + 3 * G;

        // Two that arrive together, even in the same millisecond: each sees the other, one counts on the daemon.
        let pair = [gradlew(1, 5, State::Queued), gradlew(2, 5, State::Queued)];
        assert_eq!((ask(&pair[0], &pair), ask(&pair[1], &pair)), (warm, cold));
        // Whichever starts first, the other one then asks for its own.
        for first in 0..2 {
            let mut pair = pair.clone();
            pair[first].state = State::Running;
            assert_eq!(ask(&pair[1 - first], &pair), cold, "{first} runs");
        }
        // Jobs of other programs do not matter.
        let other = job(&["make", "build"], 3, 1, State::Running);
        assert_eq!(ask(&pair[0], &[other]), warm);
    }

    #[test]
    fn vram_rise_is_the_jobs_own_vram_not_the_desktops() {
        const M: u64 = 1 << 20;
        assert_eq!(vram_rise(1_774 * M, 1_774 * M), 0);
        assert_eq!(vram_rise(1_774 * M, 1_776 * M), 0, "under the noise floor");
        assert_eq!(
            vram_rise(1_776 * M, 1_620 * M),
            0,
            "other programs freed VRAM"
        );
        assert_eq!(vram_rise(1_774 * M, 4_846 * M), 3_072 * M, "a real GPU job");
    }
}
