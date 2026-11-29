//! The run: enqueue, wait for admission (event-driven), run the child in its own process group, report.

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
use crate::history::{self, Entry};
use crate::job::{Capacity, Job, START_UNKNOWN, State, Usage, Weights};
use crate::log::{self, Event, JobInfo, WaitTally};
use crate::machine::{
    self, OtherSampler, TreeSampler, cpu_times, effective_mem_peak, effective_peak, net_bytes,
    process_start, vram,
};
use crate::sample;
use crate::sizes::fmt_size;
use crate::state::StateDir;
use crate::stats::{Stats, children_usage, compute, format_stats};
use crate::tty::{Terminal, TerminalGuard};

const DEFAULT_MEM: u64 = 4 << 30;
/// Re-sample live data this often while live data is what blocks a job (monitoring).
const LIVE_RESAMPLE: Duration = Duration::from_secs(10);
/// Re-sample this often while the CPU (its line, the load or the pinned guard) blocks a job (0.4.12). CPU bursts last
/// seconds: a 10 s timer noticed a dip up to 10 s late and fed the sustained mean one reading per 10 s, so waits of
/// 23-30 s happened at 47-54% busy (2026-11-25, Mac and rig). Each look costs a 250 ms measurement.
const CPU_RESAMPLE: Duration = Duration::from_secs(2);
/// A safety sweep for jobs killed with SIGKILL, which leave a file but cause no event.
const SWEEP: Duration = Duration::from_secs(30);
/// A waiter never sleeps less than this between looks.
const RAMP_MIN_SLEEP_MS: u64 = 20;
const DEFAULT_GRACE_MS: u64 = 10_000;
const TIMEOUT_EXIT: u8 = 124;
/// `EX_TEMPFAIL`: the disk is full, retry after cleaning up.
const DISK_FULL_EXIT: u8 = 75;
/// How often the process tree's peak CPU and RSS are sampled while a job runs (monitoring).
const TREE_SAMPLE: Duration = Duration::from_millis(500);
/// How often the machine-wide CPU of other programs is sampled while a job runs (monitoring).
const OTHER_SAMPLE: Duration = Duration::from_secs(1);

enum WaitEvent {
    Fs,
    Signal(i32),
    /// Ctrl-Z while waiting in the queue.
    Stop,
}

/// Shared with the signal thread so a signal reaches the child's group at any moment.
#[derive(Default)]
struct Sig {
    pgid: AtomicI32,
    last: AtomicI32,
    /// True while this heavy waits in the queue: Ctrl-Z is then handled here (see `park`), not by the default stop.
    waiting: AtomicBool,
}

/// Sends `sig` to the group, then SIGCONT so a stopped group can act on it.
fn forward(pgid: i32, sig: i32) {
    if let Ok(s) = Signal::try_from(sig) {
        let _ = killpg(Pid::from_raw(pgid), s);
        if s != Signal::SIGKILL {
            let _ = killpg(Pid::from_raw(pgid), Signal::SIGCONT);
        }
    }
}

/// Because the child runs in its own process group (so Ctrl-C does not hit it twice), this thread
/// forwards INT, TERM and HUP to that group.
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
                    eprintln!("stokehold: cannot stop: {e}");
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

/// Removes the job file on every exit path, panics included.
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

/// The CPU ask of a job with no history: the whole machine. A whole-machine settle is never released early, so cold
/// jobs start at least `admit::SETTLE_COLD_MS` apart; after one run, history gives the real peak.
fn default_cpu(_cmd: &[String], cap: &Capacity) -> u32 {
    cap.cpu
}

/// What `resolve_weights` decided: the weights and, for a learned memory size, when (ms after the start) past runs
/// peaked in memory.
pub(crate) struct Resolved {
    pub(crate) weights: Weights,
    pub(crate) decision: history::Decision,
    mem_peak_at_ms: Option<i64>,
    settle_ms: i64,
    typical_cpu: Option<u32>,
    wall_p90_ms: Option<i64>,
}

/// How long a job settles (`admit::settle_window_ms`, from its learned time to CPU peak; cold and Docker/VM jobs at
/// least 15 s, Docker 30 s) and the cores it typically uses (the learned typical, at most `--cpu`; `--cpu` alone when cold or for a Docker/VM job,
/// whose learned mean misses the VM's work; `None` when no data).
pub(crate) fn admit_shape(
    cmd: &[String],
    hist: Option<history::Defaults>,
    cpu_flag: Option<u32>,
    cap: &Capacity,
) -> (i64, Option<u32>) {
    let settle = crate::admit::settle_window_ms(hosts_vm_work(cmd), hist.map(|d| d.cpu_peak_at_ms));
    // `--cpu` is a ceiling (peak) the caller declares, not what the job typically uses: a `--cpu 12` lint that averages
    // 1 core held jobs back at 39% busy (size check) on 2026-11-24. With history the smaller of the two is the typical
    // size; a cold job with only `--cpu` has nothing better than the declaration.
    // A Docker/VM job is the exception: its learned mean is only the client's rusage (the work runs in the VM), so
    // it learns about 1 core and would pass the size check at 70% busy; `--cpu` stays its typical size.
    let typical = match (cpu_flag, hist.map(|d| d.typical_cpu)) {
        (Some(f), Some(h)) if !hosts_vm_work(cmd) => Some(f.min(h)),
        (Some(f), Some(_)) => Some(f),
        (f, h) => f.or(h),
    }
    .map(|c| c.min(cap.cpu));
    (settle, typical)
}

/// What a job with no runs and no hint asks for (the whole machine's cores, `DEFAULT_MEM`).
pub(crate) fn cold_weights(cmd: &[String], cap: &Capacity) -> Weights {
    Weights {
        cpu: default_cpu(cmd, cap),
        mem: DEFAULT_MEM,
        vram: 0,
        disk: 0,
    }
}

/// The asks: `history::decide` (the one decision `stokehold why` prints too), clamped to the machine.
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
    let weights = cap.clamp(Weights {
        cpu: u32::try_from(d.cpu.value).unwrap_or(u32::MAX),
        mem: d.mem.value,
        vram: d.vram.value,
        disk: d.disk.value,
    });
    // A hint is only a prior: the learned typical size stands unless there is none (cold) or the job is a Docker/VM
    // one (whose learned mean misses the VM's work). A forced size is a ceiling as `--cpu` was.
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
        decision: d,
    }
}

/// Whether an ask is a human's number (forced, or a hint with no runs): its unused part is held for the whole run.
fn mem_declared(ask: &history::Ask) -> bool {
    matches!(ask.source, history::Source::Forced | history::Source::Hint)
}

fn show_cores(centi: u64) -> String {
    format!("{}.{:02} cores", centi / 100, centi % 100)
}

/// Says on stderr which asks are forced and warns when one is far from the recent measured peak. Returns the forced
/// resources' names (for the history).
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
            "stokehold: forcing {name} to {} (history and hints ignored)",
            show(f.saturating_mul(scale))
        );
        if let Some(w) =
            history::force_warning(name, f.saturating_mul(scale), ask.recent_peak, show)
        {
            eprintln!("stokehold: warning: {w}");
        }
    }
    names
}

/// The niceness admitted jobs run at (`STOKEHOLD_NICE`, 0 to 19; 0 turns it off): the desktop, the shells and
/// stokehold itself stay responsive while builds fill the CPU, so admission can run the machine fuller.
pub const DEFAULT_NICE: u8 = 10;

fn nice_level() -> u8 {
    crate::state::env_var("STOKEHOLD_NICE")
        .and_then(|v| v.into_string().ok())
        .and_then(|v| v.trim().parse::<u8>().ok())
        .map_or(DEFAULT_NICE, |n| n.min(19))
}

/// The command, started through `nice` when a level is set and `/usr/bin/nice` exists (`nice` execs the command, so
/// the pid, the process group and the tree stay the same). Docker/VM jobs run un-niced: their work runs in the VM,
/// which nice cannot reach, so it would only slow the client.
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
    let id = crate::state::env_var("STOKEHOLD_JOB")?.into_string().ok()?;
    let job = state.read_job(&id)?;
    if job.state != State::Running || !state.job_alive(&job) {
        return None;
    }
    let (first, rest) = cmd.split_first()?;
    Some(Error::Io(Command::new(first).args(rest).exec()))
}

/// # Errors
/// Fails on state-dir, probe or watcher errors. A child that cannot start exits 127.
pub fn run(state: &StateDir, flags: &Flags, cmd: &[String]) -> Result<u8, Error> {
    if let Some(e) = exec_nested(state, cmd) {
        eprintln!(
            "stokehold: cannot run {}: {e}",
            cmd.first().map_or("", String::as_str)
        );
        return Ok(127);
    }
    state.ensure()?;
    let cwd = std::env::current_dir()?;
    let cwd_str = cwd.to_string_lossy().into_owned();
    let cap = machine::capacity(&cwd)?;
    let r = resolve_weights(state, flags, cmd, &cwd_str, &cap);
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
    // The job lock is held by this process until it exits: the kernel drops it when the process dies however it dies
    // (SIGKILL included), which is how every other process tells this job is gone. Taken before the job file appears.
    let _job_lock = {
        let _lock = state.lock()?;
        let held = state.hold_job_lock(&job.id)?;
        state.write_job(&job)?;
        held
    };
    let mut info = JobInfo::new(&job.id, pid, &job.cwd, cmd, weights);
    info.forced = forced;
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
    let acquired = acquire(state, &cwd, &cap, &mut job, &rx, &mut tally);
    sig.waiting.store(false, Ordering::SeqCst);
    match acquired {
        Ok(()) => {}
        Err(Error::Interrupted(s)) => return Ok(u8::try_from(128 + s).unwrap_or(130)),
        Err(Error::DiskFull(why)) => {
            eprintln!("stokehold: {why}");
            return Ok(DISK_FULL_EXIT);
        }
        Err(e) => return Err(e),
    }
    let queued_ms = u64::try_from(now_ms() - enqueued_ms).unwrap_or(0);
    log::record(
        state.base(),
        &Event::Started {
            ts: Timestamp::now(),
            job: info.clone(),
            wait_ms: queued_ms,
            reasons: tally.reasons(),
        },
    );
    execute(state, &cap, &job, &info, &sig, flags.timeout(), queued_ms)
}

/// The job file for a command with these asks, queued at `enqueued_ms`.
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
        // A declared size (a forced one, or a hint with no runs behind it) is held for the whole run; a learned one
        // follows the learned time to peak.
        mem_declared: mem_declared(&r.decision.mem),
        mem_peak_at_ms: r.mem_peak_at_ms.filter(|_| !mem_declared(&r.decision.mem)),
        vram_declared: mem_declared(&r.decision.vram),
        v: crate::job::JOB_VERSION,
        settle_ms: Some(r.settle_ms),
        typical_cpu: r.typical_cpu,
        wall_p90_ms: r.wall_p90_ms,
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

/// How long a waiter sleeps before looking again. A ramp blocks until a known moment: the first time the ramp holds
/// leave room, as admission names it. The waiter sleeps until then, capped at `LIVE_RESAMPLE` and never a busy spin.
/// Other live blockers re-sample every `LIVE_RESAMPLE`; anything else waits for a file event, with the safety sweep as
/// the backstop.
fn wait_timeout(
    live_blocked: bool,
    block: Block,
    ramp_end_ms: Option<i64>,
    now_ms: i64,
) -> Duration {
    let resample = if matches!(block, Block::Cpu | Block::Load1 | Block::Ramp) {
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

/// Waits in the queue. Wakes on job-file changes; re-samples on a timer only when live data blocks.
fn acquire(
    state: &StateDir,
    cwd: &Path,
    cap: &Capacity,
    job: &mut Job,
    rx: &Receiver<WaitEvent>,
    tally: &mut WaitTally,
) -> Result<(), Error> {
    let mut smoother = Smoother::default();
    let mut said = String::new();
    loop {
        let running: Vec<Job> = state
            .read_jobs()
            .into_iter()
            .filter(|j| j.state == State::Running)
            .collect();
        let mut live = machine::live(cwd, cap, &running)?;
        live.non_heavy = smoother.push(live.non_heavy);
        let decision = {
            let _lock = state.lock()?;
            let jobs = state.live_jobs();
            live.stopped = machine::stopped_ids(&jobs);
            let now = now_ms();
            state.push_busy(now, live.cpu_pct, crate::admit::BUSY_WINDOW_MS);
            let readings = state.busy_readings();
            live.cpu_sustained_pct = crate::admit::sustained_pct(live.cpu_pct, &readings, now);
            live.cpu_recent_peak_pct = crate::admit::recent_peak_pct(&readings, now);
            let (d, note) = evaluate_noted(job, &jobs, cap, &live, now);
            if let Some(note) = note {
                eprintln!("stokehold: {note}");
            }
            let by = match &d {
                Decision::Wait { block, .. } => Some(block.name().to_string()),
                _ => None,
            };
            if d != Decision::Start && job.blocked_by != by {
                job.blocked_by = by;
                state.write_job(job)?;
            }
            if d == Decision::Start {
                job.blocked_by = None;
                job.state = State::Running;
                job.started_ms = Some(now_ms());
                state.write_job(job)?;
            }
            d
        };
        let (reason, live_blocked, block, ramp_end_ms) = match decision {
            Decision::Start => {
                tally.note(now_ms(), None);
                return Ok(());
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
            eprintln!("stokehold: waiting ({reason})");
            said = reason;
        }
        let mut event = rx.recv_timeout(wait_timeout(live_blocked, block, ramp_end_ms, now_ms()));
        // A burst of file events needs one re-check; drain it, but never drop a Stop or a signal behind it.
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

/// Ctrl-Z while waiting. The job file says `stopped` first (that file change is the event that wakes the waiters
/// behind this one), then the process stops itself. After SIGCONT it is `queued` again, keeping its place.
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

/// A VRAM rise under this (256 MiB) is noise (the desktop's compositor, a browser tab), not the job's: it teaches 0.
pub const VRAM_NOISE: u64 = 256 << 20;

/// The job's own VRAM from the machine-wide numbers: the peak minus what was in use just before it started, 0 when
/// that is under `VRAM_NOISE`. Other programs that grow while it runs count too (it errs high), but when jobs overlap the peak starts at the baseline, so a rise that began before this job's start is missed (it can err low).
#[must_use]
pub fn vram_rise(baseline: u64, peak: u64) -> u64 {
    Some(peak.saturating_sub(baseline))
        .filter(|r| *r >= VRAM_NOISE)
        .unwrap_or(0)
}

/// The VRAM in use just before the start and the peak while the job ran.
type VramPeak = std::thread::JoinHandle<(u64, u64)>;

/// Samples machine-wide GPU memory every 2 s while the job runs; returns the VRAM in use just before the start and
/// the peak.
fn vram_sampler(cap: &Capacity) -> Option<(Sender<()>, VramPeak)> {
    if cap.vram == 0 || cap.vram_is_ram {
        return None;
    }
    // Taken here, before the child is spawned: what other programs already use is not the job's.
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

/// The peaks of one job's process tree, when (ms after sampling began) its memory peaked, and when its CPU first
/// reached 3/4 of its peak.
#[derive(Default)]
struct TreePeak {
    usage: Usage,
    mem_at_ms: u64,
    cpu_at_ms: u64,
    /// The best 10 s mean of the tree's CPU (`admit::sustained_level`).
    cpu_sustained: u64,
}

/// When (ms) the CPU samples `(ms, centi-cores)` first reached 3/4 of their peak; 0 with no CPU at all.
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

/// Samples the whole process tree (heavy's own pid down) while the job runs; returns the peak CPU and RSS.
/// Uses the same sampler as the live accounting of running jobs.
fn tree_sampler(root: u32) -> Option<(Sender<()>, std::thread::JoinHandle<TreePeak>)> {
    let mut sampler = TreeSampler::new(root).ok()?;
    let (stop_tx, stop_rx) = channel::<()>();
    let started = Instant::now();
    let handle = std::thread::spawn(move || {
        let mut peak = TreePeak::default();
        let mut cpu = Vec::new();
        loop {
            let s = sampler.sample();
            let at = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            if s.mem > peak.usage.mem {
                peak.mem_at_ms = at;
            }
            cpu.push((at, s.cpu));
            peak.usage = peak.usage.max(s);
            if !matches!(
                stop_rx.recv_timeout(TREE_SAMPLE),
                Err(RecvTimeoutError::Timeout)
            ) {
                peak.cpu_at_ms = cpu_peak_at(&cpu);
                peak.cpu_sustained = crate::admit::sustained_level(&cpu);
                return peak;
            }
        }
    });
    Some((stop_tx, handle))
}

/// Samples the other programs' CPU (machine minus every heavy tree) while the job runs. The baseline is taken before
/// the job starts; once stopped, the handle gives the sustained rises over it.
fn other_sampler(dir: &StateDir, own_pid: u32, cores: u32) -> Option<OtherHandle> {
    let mut sampler = OtherSampler::new(cores).ok()?;
    let roots = move |d: &StateDir| {
        let mut r: Vec<u32> = d
            .read_jobs()
            .iter()
            .filter(|j| j.state == State::Running)
            .map(|j| j.pid)
            .collect();
        if !r.contains(&own_pid) {
            r.push(own_pid);
        }
        r
    };
    sampler.sample(&roots(dir));
    // Baseline: the mean of four samples over about 1 s before the job starts.
    let mut sum = Usage::default();
    for _ in 0..4 {
        std::thread::sleep(Duration::from_millis(250));
        let s = sampler.sample(&roots(dir));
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
            let s = sampler.sample(&roots(&dir));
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

/// The 90th percentile (nearest rank) of the samples: a sustained level, not a one-second spike.
fn p90(samples: &mut [u64]) -> u64 {
    if samples.is_empty() {
        return 0;
    }
    samples.sort_unstable();
    samples[(samples.len() * 9).div_ceil(10) - 1]
}

/// Only Docker-style jobs run their work outside the process tree (in a VM), so only they learn from the machine, and they
/// settle at least `admit::SETTLE_VM_MS`.
pub(crate) fn hosts_vm_work(cmd: &[String]) -> bool {
    cmd.iter().any(|a| a.contains("docker"))
}

/// Sustained (p90) CPU and memory rises over the baseline, and when the largest memory rise was seen.
struct OtherPeak {
    cpu: u64,
    mem: u64,
    mem_at_ms: u64,
    /// When the other programs' CPU first reached 3/4 of its peak (a VM job's CPU ramp).
    cpu_at_ms: u64,
}

struct OtherHandle {
    stop: Sender<()>,
    handle: std::thread::JoinHandle<OtherPeak>,
}

/// Waits for the child, also noticing when it stops (Ctrl-Z, SIGTTIN, SIGSTOP). A stopped child stops
/// heavy too (the shell then sees one stopped job and gets the terminal back); when heavy is continued
/// (`fg`), it hands the terminal to the child again and sends it SIGCONT.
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
        eprintln!("stokehold: could not write history: {e}");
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
    command
        .process_group(0)
        .env("STOKEHOLD_JOB", &job.id)
        .env("HEAVY_JOB", &job.id);

    let usage_before = children_usage()?;
    let net_before = net_bytes();
    let steal_before = cpu_times().map(|t| t.steal);
    let sampler = vram_sampler(cap);
    let tree = tree_sampler(job.pid);
    let other = if hosts_vm_work(&job.cmd) {
        other_sampler(dir, job.pid, cap.cpu)
    } else {
        None
    };
    let started = Instant::now();
    let child = match command.spawn() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("stokehold: cannot run {first}: {e}");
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
        crate::state::env_var("STOKEHOLD_KILL_GRACE_MS")
            .and_then(|v| v.into_string().ok())
            .and_then(|v| v.parse().ok())
            .unwrap_or(DEFAULT_GRACE_MS),
    );
    let (result, timed_out) = if let Ok(r) = wrx.recv_timeout(timeout) {
        (r, false)
    } else {
        // Over time: SIGTERM to the group, a grace period, then SIGKILL.
        forward(pgid, SIGTERM);
        let r = wrx.recv_timeout(grace).unwrap_or_else(|_| {
            forward(pgid, 9);
            wrx.recv().unwrap_or_else(|_| Ok(ExitStatus::from_raw(0)))
        });
        (r, true)
    };
    // Whatever way the child ended, nothing it left behind may keep running (or hold our pipes open).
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
        drop(stop);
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
    }
    if let Some(other) = other_peak {
        stats.peak_other_centi_cores = other.cpu;
        if other.cpu > stats.peak_centi_cores {
            stats.peak_cpu_at_ms = other.cpu_at_ms;
            // The work ran outside the tree (Docker's VM): the tree's sustained level is not the job's.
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
            cpu_peak_at_ms: 2_000,
            typical_cpu: 3,
            wall_p90_ms: None,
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
        // A VM job's learned mean misses the VM's work: `--cpu` stays its typical size.
        assert_eq!(
            admit_shape(&docker, Some(learned), Some(12), &cap),
            (30_000, Some(12))
        );
        // Docker jobs run un-niced: nice cannot reach the VM.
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
        // A cargo build: a few cores while it resolves and builds scripts, then all 16 from 24 s on.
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
        // Ramp ends in 1.5 s: sleep 1.5 s (plus a millisecond so the ramp is over when we look).
        assert_eq!(
            wait_timeout(true, Block::Ramp, Some(11_500), 10_000),
            ms(1501)
        );
        // Ramp ends in 3 s: look again after the 2 s CPU re-sample.
        assert_eq!(
            wait_timeout(true, Block::Ramp, Some(13_000), 10_000),
            CPU_RESAMPLE
        );
        // Ramp ends in a minute: capped at the CPU re-sample.
        assert_eq!(
            wait_timeout(true, Block::Ramp, Some(70_000), 10_000),
            CPU_RESAMPLE
        );
        // Already over (or about to be): a short sleep, never a spin.
        assert_eq!(
            wait_timeout(true, Block::Ramp, Some(10_000), 10_000),
            ms(RAMP_MIN_SLEEP_MS)
        );
        assert_eq!(
            wait_timeout(true, Block::Ramp, Some(9_000), 10_000),
            ms(RAMP_MIN_SLEEP_MS)
        );
        // No ramp: a CPU block re-samples every 2 s (0.4.12), other live blockers every 10 s, the rest wait for events.
        assert_eq!(wait_timeout(true, Block::Cpu, None, 0), CPU_RESAMPLE);
        assert_eq!(wait_timeout(true, Block::Load1, None, 0), CPU_RESAMPLE);
        assert_eq!(wait_timeout(true, Block::Mem, None, 0), LIVE_RESAMPLE);
        assert_eq!(wait_timeout(false, Block::Queue, None, 0), SWEEP);
    }

    #[test]
    fn vram_rise_is_the_jobs_own_vram_not_the_desktops() {
        // The rig, 2026-11-21: the desktop held 1.8G while `make lint` ran; the machine-wide peak was 1.7-1.9G.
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
