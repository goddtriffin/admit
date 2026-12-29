use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use nix::sys::statvfs::statvfs;
use sysinfo::{Networks, Pid, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

use crate::admit::non_heavy;
use crate::error::Error;
use crate::job::{Capacity, Job, Live, Usage};
use crate::marks::{self, Class, Classes, Marks, Running, Scope};
use crate::sizes::parse_size;

pub fn to_u64<T: TryInto<u64>>(x: T) -> u64 {
    x.try_into().unwrap_or(0)
}

fn overrides(var: &str) -> Result<Vec<(String, String)>, Error> {
    let Some(text) = crate::state::env_var(var).and_then(|v| v.into_string().ok()) else {
        return Ok(Vec::new());
    };
    text.split(',')
        .filter(|s| !s.trim().is_empty())
        .map(|kv| {
            kv.split_once('=')
                .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
                .ok_or_else(|| Error::Usage(format!("{var}: expected key=value, got {kv:?}")))
        })
        .collect()
}

fn get<'a>(list: &'a [(String, String)], key: &str) -> Option<&'a str> {
    list.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

fn disk(path: &Path) -> Result<(u64, u64), Error> {
    let s = statvfs(path)?;
    let unit = to_u64(s.fragment_size());
    Ok((
        to_u64(s.blocks()).saturating_mul(unit),
        to_u64(s.blocks_available()).saturating_mul(unit),
    ))
}

#[must_use]
pub fn vram() -> Option<(u64, u64)> {
    let out = Command::new("nvidia-smi")
        .args([
            "--query-gpu=memory.total,memory.used",
            "--format=csv,noheader,nounits",
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let (mut total, mut used) = (0_u64, 0_u64);
    for line in text.lines() {
        let (t, u) = line.split_once(',')?;
        total += t.trim().parse::<u64>().ok()? << 20;
        used += u.trim().parse::<u64>().ok()? << 20;
    }
    (total > 0).then_some((total, used))
}

pub fn capacity(cwd: &Path) -> Result<Capacity, Error> {
    let o = overrides("ADMIT_CAPACITY")?;
    let mut sys = System::new()?;
    sys.refresh_memory();
    let (disk_total, _) = disk(cwd)?;
    let on_mac = cfg!(target_os = "macos");
    let probed_cpu = std::thread::available_parallelism()
        .map_or(1, |n| u32::try_from(n.get()).unwrap_or(u32::MAX));
    let cpu = match get(&o, "cpu") {
        Some(v) => v
            .parse()
            .map_err(|_| Error::Usage(format!("ADMIT_CAPACITY cpu: {v:?}")))?,
        None => probed_cpu,
    };
    let mem = get(&o, "mem")
        .map(parse_size)
        .transpose()?
        .unwrap_or_else(|| sys.total_memory());
    let vram = match get(&o, "vram") {
        Some(v) => parse_size(v)?,
        None if on_mac => 0,
        None => vram().map_or(0, |(t, _)| t),
    };
    let disk_total = get(&o, "disk")
        .map(parse_size)
        .transpose()?
        .unwrap_or(disk_total);
    Ok(Capacity {
        cpu,
        mem,
        vram,
        disk_total,
        vram_is_ram: on_mac,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CpuTimes {
    pub busy: u64,
    pub total: u64,
    pub steal: u64,
}

#[must_use]
pub fn parse_cpu_line(line: &str) -> Option<CpuTimes> {
    let mut parts = line.split_whitespace();
    if parts.next()? != "cpu" {
        return None;
    }
    let f: Vec<u64> = parts.map(|p| p.parse().unwrap_or(0)).collect();
    let at = |i: usize| f.get(i).copied().unwrap_or(0);
    if f.len() < 4 {
        return None;
    }
    let idle = at(3) + at(4);
    let steal = at(7);
    let busy = at(0) + at(1) + at(2) + at(5) + at(6) + steal;
    Some(CpuTimes {
        busy,
        total: busy + idle,
        steal,
    })
}

#[must_use]
pub fn busy_pct(a: CpuTimes, b: CpuTimes) -> u64 {
    let total = b.total.saturating_sub(a.total);
    (b.busy.saturating_sub(a.busy) * 100)
        .checked_div(total)
        .unwrap_or(0)
}

#[must_use]
pub fn cpu_times() -> Option<CpuTimes> {
    let text = std::fs::read_to_string("/proc/stat").ok()?;
    parse_cpu_line(text.lines().next()?)
}

fn vram_by_pid() -> Vec<(u32, u64)> {
    let Ok(out) = Command::new("nvidia-smi")
        .args([
            "--query-compute-apps=pid,used_memory",
            "--format=csv,noheader,nounits",
        ])
        .output()
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| {
            let (p, m) = l.split_once(',')?;
            Some((p.trim().parse().ok()?, m.trim().parse::<u64>().ok()? << 20))
        })
        .collect()
}

fn whole(x: f32) -> u64 {
    format!("{:.0}", x.max(0.0)).parse().unwrap_or(0)
}

/// What the processes chosen by `keep` use together.
fn usage_of(
    sys: &System,
    classes: &Classes,
    gpu: &[(u32, u64)],
    keep: impl Fn(Class) -> bool,
) -> Usage {
    let mut total = Usage::default();
    for (pid, _) in classes.iter().filter(|(_, c)| keep(**c)) {
        if let Some(p) = sys.process(*pid) {
            total.cpu += whole(p.cpu_usage());
            total.mem += p.memory();
            total.vram += gpu
                .iter()
                .filter(|(g, _)| *g == pid.as_u32())
                .map(|(_, m)| m)
                .sum::<u64>();
        }
    }
    total
}

fn machine_used(sys: &System) -> u64 {
    if cfg!(target_os = "macos")
        && let Some(used) = Command::new("vm_stat")
            .output()
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| mac_used_from_vm_stat(&String::from_utf8_lossy(&o.stdout)))
    {
        return used.min(sys.total_memory());
    }
    sys.total_memory().saturating_sub(sys.available_memory())
}

#[must_use]
pub fn mac_used_memory(
    page_size: u64,
    anonymous: u64,
    purgeable: u64,
    wired: u64,
    compressor: u64,
) -> u64 {
    anonymous
        .saturating_sub(purgeable)
        .saturating_add(wired)
        .saturating_add(compressor)
        .saturating_mul(page_size)
}

#[must_use]
pub fn mac_used_from_vm_stat(text: &str) -> Option<u64> {
    let page_size = text
        .lines()
        .next()?
        .split("page size of ")
        .nth(1)?
        .split_whitespace()
        .next()?
        .parse::<u64>()
        .ok()?;
    let pages = |key: &str| -> Option<u64> {
        text.lines()
            .find_map(|l| l.strip_prefix(key))?
            .trim()
            .trim_end_matches('.')
            .parse()
            .ok()
    };
    Some(mac_used_memory(
        page_size,
        pages("Anonymous pages:")?,
        pages("Pages purgeable:")?,
        pages("Pages wired down:")?,
        pages("Pages occupied by compressor:")?,
    ))
}

fn vm_stat_pages(text: &str, key: &str) -> Option<u64> {
    text.lines()
        .find_map(|l| l.strip_prefix(key))?
        .trim()
        .trim_end_matches('.')
        .parse()
        .ok()
}

#[must_use]
pub fn mac_available_from_vm_stat(text: &str) -> Option<u64> {
    let page_size = text
        .lines()
        .next()?
        .split("page size of ")
        .nth(1)?
        .split_whitespace()
        .next()?
        .parse::<u64>()
        .ok()?;
    let pages = ["Pages free:", "Pages purgeable:", "File-backed pages:"]
        .iter()
        .try_fold(0u64, |sum, k| {
            Some(sum.saturating_add(vm_stat_pages(text, k)?))
        })?;
    Some(pages.saturating_mul(page_size))
}

fn swap_pages() -> Option<u64> {
    if cfg!(target_os = "macos") {
        let o = Command::new("vm_stat")
            .output()
            .ok()
            .filter(|o| o.status.success())?;
        let t = String::from_utf8_lossy(&o.stdout);
        // Only swap-in counts: swapping out cold pages is benign, reading them back in is thrash.
        return vm_stat_pages(&t, "Swapins:");
    }
    vmstat_swap_in(&std::fs::read_to_string("/proc/vmstat").ok()?)
}

/// Pages swapped in (`pswpin`) from `/proc/vmstat`. Swap-out (`pswpout`) is left out: the kernel pushes cold pages to
/// swap while plenty of memory is free, which is benign; reading them back is what stalls a machine.
#[must_use]
pub fn vmstat_swap_in(text: &str) -> Option<u64> {
    text.lines()
        .find_map(|l| l.strip_prefix("pswpin "))
        .and_then(|v| v.trim().parse::<u64>().ok())
}

#[must_use]
pub fn swap_active(pages_before: u64, pages_after: u64, elapsed_ms: u64) -> bool {
    let moved = pages_after.saturating_sub(pages_before);
    elapsed_ms > 0
        && moved.saturating_mul(1_000) >= SWAP_ACTIVE_PAGES_PER_S.saturating_mul(elapsed_ms)
}

pub const SWAP_ACTIVE_PAGES_PER_S: u64 = 500;

fn machine_available(sys: &System) -> Option<u64> {
    if cfg!(target_os = "macos") {
        let o = Command::new("vm_stat")
            .output()
            .ok()
            .filter(|o| o.status.success())?;
        return mac_available_from_vm_stat(&String::from_utf8_lossy(&o.stdout))
            .map(|a| a.min(sys.total_memory()));
    }
    Some(sys.available_memory())
}

#[must_use]
pub fn cap_tree_mem(tree_rss: u64, machine_used: u64) -> u64 {
    tree_rss.min(machine_used)
}

#[must_use]
pub fn cap_trees_mem(trees: &[u64], machine_used: u64) -> Vec<u64> {
    let sum: u128 = trees.iter().map(|t| u128::from(*t)).sum();
    if sum <= u128::from(machine_used) {
        return trees.to_vec();
    }
    trees
        .iter()
        .map(|t| u64::try_from(u128::from(*t) * u128::from(machine_used) / sum).unwrap_or(0))
        .collect()
}

/// One reading of a running job and what surrounds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TreeSample {
    /// The job's own processes: its process tree plus what detached from it.
    pub usage: Usage,
    /// Memory of processes that ended jobs of the same family left behind (an idle or shared daemon).
    pub daemon_mem: u64,
    /// Memory of this user's processes that started during the job and carry no marker, so nothing ties them to it.
    pub born_outside: u64,
}

pub struct TreeSampler {
    sys: System,
    marks: Marks,
    own: Running,
    family: Option<String>,
    /// When sampling began (whole seconds since the epoch).
    since: u64,
    /// The largest reading of the job's memory, and what each of its processes held then (by pid and start time).
    peak: (u64, HashMap<(Pid, u64), u64>),
    /// The jobs running now, read at each sample.
    running: Box<dyn Fn() -> Vec<Running> + Send>,
}

impl TreeSampler {
    pub fn new(
        own: Running,
        family: Option<String>,
        running: impl Fn() -> Vec<Running> + Send + 'static,
    ) -> Result<Self, Error> {
        let since = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(u64::MAX, |d| d.as_secs());
        Ok(Self {
            sys: System::new()?,
            marks: Marks::default(),
            own,
            family,
            since,
            peak: Default::default(),
            running: Box::new(running),
        })
    }

    pub fn sample(&mut self) -> TreeSample {
        self.sys.refresh_memory();
        self.sys.refresh_processes(ProcessesToUpdate::All, true);
        let used = machine_used(&self.sys);
        self.capped(used)
    }

    /// The running jobs with this one first, whether or not its file was read.
    fn jobs(&self) -> Vec<Running> {
        let others = (self.running)().into_iter().filter(|j| j.id != self.own.id);
        std::iter::once(self.own.clone()).chain(others).collect()
    }

    fn capped(&mut self, machine_used: u64) -> TreeSample {
        let jobs = self.jobs();
        let classes = self.marks.classify(&self.sys, &jobs, Scope::All);
        let mut usage = usage_of(&self.sys, &classes, &[], |c| c == Class::Job(0));
        usage.mem = cap_tree_mem(usage.mem, machine_used);
        if usage.mem > self.peak.0 {
            let own = classes.iter().filter(|(_, c)| **c == Class::Job(0));
            let held = own.filter_map(|(pid, _)| {
                let p = self.sys.process(*pid)?;
                Some(((*pid, p.start_time()), p.memory()))
            });
            self.peak = (usage.mem, held.collect());
        }
        let daemon_mem = family_mem(&self.sys, &self.marks, &classes, self.family.as_deref());
        let born_outside = classes
            .iter()
            .filter(|(_, c)| **c == Class::Outside)
            .filter_map(|(pid, _)| Some((*pid, self.sys.process(*pid)?)))
            .filter(|(pid, p)| p.start_time() >= self.since && self.marks.own(*pid, p.start_time()))
            .map(|(_, p)| p.memory())
            .sum();
        TreeSample {
            usage,
            daemon_mem: cap_tree_mem(daemon_mem, machine_used),
            born_outside: cap_tree_mem(born_outside, machine_used),
        }
    }

    /// Memory of the job's processes that outlive it: they detached from its process tree and are not in its process
    /// group `killed`, which has just been killed. Returns what they hold now and what they held at the job's peak.
    /// Nothing is signalled here.
    pub fn left(&mut self, killed: i32) -> (u64, u64) {
        // Nothing of this job is older than the job, so only young processes are looked at: a short job ends at once.
        let kind = ProcessRefreshKind::nothing().with_memory().without_tasks();
        self.sys
            .refresh_processes_specifics(ProcessesToUpdate::All, true, kind);
        let own = std::slice::from_ref(&self.own);
        let classes = self.marks.classify(&self.sys, own, Scope::Young);
        let tree = marks::trees(&marks::table(&self.sys), own);
        classes
            .iter()
            .filter(|(pid, c)| {
                **c == Class::Job(0) && !tree.contains_key(pid) && outlives(**pid, killed)
            })
            .filter_map(|(pid, _)| Some((*pid, self.sys.process(*pid)?)))
            .fold((0, 0), |(now, then), (pid, p)| {
                let at_peak = self.peak.1.get(&(pid, p.start_time()));
                (now + p.memory(), then + at_peak.copied().unwrap_or(0))
            })
    }
}

/// Whether the process still exists outside the process group `killed`.
fn outlives(pid: Pid, killed: i32) -> bool {
    i32::try_from(pid.as_u32())
        .ok()
        .and_then(|p| nix::unistd::getpgid(Some(nix::unistd::Pid::from_raw(p))).ok())
        .is_some_and(|group| group.as_raw() != killed)
}

/// Memory of the processes that ended jobs of `family` left behind.
fn family_mem(sys: &System, marks: &Marks, classes: &Classes, family: Option<&str>) -> u64 {
    let Some(family) = family else {
        return 0;
    };
    let ours = |marked: Pid| {
        sys.process(marked)
            .and_then(|p| marks.mark(marked, p.start_time()))
            .is_some_and(|m| m.family.as_deref() == Some(family))
    };
    usage_of(
        sys,
        classes,
        &[],
        |c| matches!(c, Class::Left(m) if ours(m)),
    )
    .mem
}

/// Memory of the daemons that ended jobs of `family` left behind, now. `None` when the processes cannot be listed.
#[must_use]
pub fn family_daemons(family: &str, running: &[Job]) -> Option<u64> {
    let mut sys = System::new().ok()?;
    let kind = ProcessRefreshKind::nothing().with_memory().without_tasks();
    if sys.refresh_processes_specifics(ProcessesToUpdate::All, true, kind) == 0 {
        return None;
    }
    let mut marks = Marks::default();
    let classes = marks.classify(&sys, &marks::running(running), Scope::All);
    Some(family_mem(&sys, &marks, &classes, Some(family)))
}

#[must_use]
pub fn mac_pressure(sysctl_out: &str) -> (bool, bool) {
    sysctl_out
        .trim()
        .parse::<u32>()
        .map_or((false, false), |l| (l >= 2, l >= 4))
}

#[must_use]
pub fn psi_pressure(text: &str) -> bool {
    let avg10 = |line: &str| {
        line.split_whitespace()
            .find_map(|w| w.strip_prefix("avg10="))
            .and_then(|v| v.parse::<f64>().ok())
            .unwrap_or(0.0)
    };
    text.lines().any(|l| {
        (l.starts_with("some ") && avg10(l) >= 25.0) || (l.starts_with("full ") && avg10(l) >= 5.0)
    })
}

#[must_use]
pub fn psi_warn(text: &str) -> bool {
    text.lines().any(|l| {
        l.starts_with("some ")
            && l.split_whitespace()
                .find_map(|w| w.strip_prefix("avg10="))
                .and_then(|v| v.parse::<f64>().ok())
                .unwrap_or(0.0)
                >= 10.0
    })
}

/// How long one cpu reading looks.
const CPU_WINDOW: Duration = Duration::from_millis(250);

/// A cpu quota this process runs under (a container's `--cpus`) and the cgroup that sets it.
struct Quota {
    dir: PathBuf,
    /// Hundredths of a core.
    centi: u64,
    period_us: u64,
}

impl Quota {
    /// Whole periods, at least the normal window: a used-up quota runs in bursts, one per period, so a window that cuts a
    /// period reads anything from 80% on.
    fn window(&self) -> Duration {
        Duration::from_micros(to_u64(CPU_WINDOW.as_micros()).next_multiple_of(self.period_us))
    }

    fn used_us(&self) -> Option<u64> {
        parse_usage_usec(&std::fs::read_to_string(self.dir.join("cpu.stat")).ok()?)
    }
}

/// Every cgroup v2 quota from this process's cgroup up to the root; empty without one (and on macOS).
fn cpu_quotas() -> Vec<Quota> {
    let own = std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
    quotas_in(Path::new("/sys/fs/cgroup"), &own)
}

/// `own` is the text of `/proc/self/cgroup`.
fn quotas_in(root: &Path, own: &str) -> Vec<Quota> {
    let Some(path) = own.lines().find_map(|l| l.strip_prefix("0::/")) else {
        return Vec::new();
    };
    root.join(path)
        .ancestors()
        .take_while(|d| d.starts_with(root))
        .filter_map(|d| {
            let max = std::fs::read_to_string(d.join("cpu.max")).ok()?;
            let (centi, period_us) = parse_cpu_max(&max)?;
            Some(Quota {
                dir: d.to_path_buf(),
                centi,
                period_us,
            })
        })
        .collect()
}

/// The highest use of any of the quotas over a time span, in percent. A roomy parent can be used up by its other children
/// while a tighter quota below it is idle, so each one counts. `before` holds each quota's use at the start; one that
/// cannot be read is left out.
fn quotas_pct(quotas: &[Quota], before: &[Option<u64>], elapsed_us: u64) -> u64 {
    quotas
        .iter()
        .zip(before)
        .filter_map(|(q, before)| {
            let used = q.used_us()?.saturating_sub((*before)?);
            Some(quota_pct(used, elapsed_us, q.centi))
        })
        .max()
        .unwrap_or(0)
}

/// `cpu.max` ("200000 100000", quota and period in microseconds) as hundredths of a core and the period; `None` for "max",
/// no quota.
fn parse_cpu_max(text: &str) -> Option<(u64, u64)> {
    let mut parts = text.split_whitespace();
    let quota: u64 = parts.next()?.parse().ok()?;
    let period: u64 = parts.next()?.parse().ok()?;
    let centi = (quota * 100).checked_div(period).filter(|c| *c > 0)?;
    Some((centi, period))
}

fn parse_usage_usec(text: &str) -> Option<u64> {
    text.lines()
        .find_map(|l| l.strip_prefix("usage_usec "))?
        .trim()
        .parse()
        .ok()
}

/// How much of a quota was used over a time span, in percent (at most 100).
fn quota_pct(used_us: u64, elapsed_us: u64, quota_centi: u64) -> u64 {
    (used_us * 10_000)
        .checked_div(elapsed_us * quota_centi)
        .unwrap_or(0)
        .min(100)
}

fn memory_pressure() -> (bool, bool) {
    if cfg!(target_os = "macos") {
        return Command::new("sysctl")
            .args(["-n", "kern.memorystatus_vm_pressure_level"])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map_or((false, false), |o| {
                mac_pressure(&String::from_utf8_lossy(&o.stdout))
            });
    }
    let text = std::fs::read_to_string("/proc/pressure/memory").unwrap_or_default();
    let p = psi_pressure(&text);
    (p || psi_warn(&text), p)
}

fn mem_availability(
    o: &[(String, String)],
    swap_before: Option<(Option<u64>, std::time::Instant)>,
) -> Result<(Option<u64>, bool), Error> {
    let mut available = match get(o, "mem_avail") {
        Some(v) => Some(parse_size(v)?),
        None if o.is_empty() => System::new().ok().and_then(|mut sys| {
            sys.refresh_memory();
            machine_available(&sys)
        }),
        None => None,
    };
    let swapping = match get(o, "mem_swap") {
        Some(v) => v == "1",
        None => match swap_before {
            Some((before, t0)) => {
                if let (Some(before), Some(after)) = (before, swap_pages()) {
                    swap_active(
                        before,
                        after,
                        u64::try_from(t0.elapsed().as_millis()).unwrap_or(u64::MAX),
                    )
                } else {
                    available = None;
                    false
                }
            }
            None => false,
        },
    };
    Ok((available, swapping))
}

pub struct OtherSampler {
    sys: System,
    marks: Marks,
    cores: u64,
}

impl OtherSampler {
    pub fn new(cores: u32) -> Result<Self, Error> {
        Ok(Self {
            sys: System::new()?,
            marks: Marks::default(),
            cores: u64::from(cores),
        })
    }

    pub fn sample(&mut self, running: &[Running]) -> Usage {
        self.sys.refresh_cpu_usage();
        self.sys.refresh_memory();
        self.sys.refresh_processes(ProcessesToUpdate::All, true);
        let machine = Usage {
            cpu: whole(self.sys.global_cpu_usage()) * self.cores,
            mem: machine_used(&self.sys),
            vram: 0,
        };
        let classes = self.marks.classify(&self.sys, running, Scope::Young);
        let trees = usage_of(&self.sys, &classes, &[], |c| matches!(c, Class::Job(_)));
        machine.saturating_sub(trees)
    }
}

#[must_use]
pub fn effective_mem_peak(tree_peak: u64, other_rise: u64, machine_mem: u64) -> u64 {
    tree_peak.max(other_rise).min(machine_mem)
}

#[must_use]
pub fn effective_peak(tree_peak: u64, other_peak: u64, baseline: u64, cores: u32) -> u64 {
    tree_peak
        .max(other_peak.saturating_sub(baseline))
        .min(u64::from(cores) * 100)
}

/// Processes outside the running jobs, from one scan.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Outside {
    /// The three largest by resident memory, as (name, bytes).
    pub top: Vec<(String, u64)>,
    /// Memory of processes left behind by ended jobs (part of the outside memory). `None` when it was not looked for.
    pub daemon_mem: Option<u64>,
}

/// The scheduler can park cores while a job waits. Use the same mask for both
/// sides of the busy fraction, and always start with the original capacity.
#[derive(Clone, Copy)]
struct Cores {
    total: u32,
    mask: Option<u64>,
}

impl Cores {
    fn current(total: u32) -> Result<Self, Error> {
        let mask =
            if cfg!(target_os = "macos") && get(&overrides("ADMIT_CAPACITY")?, "cpu").is_none() {
                Command::new("sysctl")
                    .args(["-n", "kern.sched_recommended_cores"])
                    .output()
                    .ok()
                    .filter(|o| o.status.success())
                    .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse().ok())
            } else {
                None
            };
        Ok(Self::new(total, mask))
    }

    fn new(total: u32, mask: Option<u64>) -> Self {
        let mask = mask.filter(|m| {
            total <= u64::BITS && *m != 0 && m.ilog2() < total && m.count_ones() < total
        });
        Self { total, mask }
    }

    fn count(self) -> u32 {
        self.mask.map_or(self.total, u64::count_ones)
    }

    /// sysinfo's global percentage averages in the parked cores. Sum the
    /// selected logical CPUs instead, rounding once to hundredths of a core.
    fn busy(self, global_pct: u64, usage: impl ExactSizeIterator<Item = f32>) -> u64 {
        let all = global_pct * u64::from(self.total);
        let Some(mask) = self.mask else { return all };
        let ceiling = 100 * u64::from(self.count());
        if to_u64(usage.len()) != u64::from(self.total) {
            return all.min(ceiling);
        }
        let sum = usage
            .enumerate()
            .filter(|(i, _)| mask & (1 << i) != 0)
            .map(|(_, pct)| pct)
            .sum();
        whole(sum).min(ceiling)
    }
}

type Measured = (Usage, Vec<(String, Usage)>, Outside);

fn measure(jobs: &[Job], cores: Cores, want_vram: bool, scope: Scope) -> Result<Measured, Error> {
    let mut sys = System::new()?;
    sys.refresh_memory();
    sys.refresh_processes(ProcessesToUpdate::All, true);
    sys.refresh_cpu_usage();
    let before = cpu_times();
    let quotas = cpu_quotas();
    let quotas_before: Vec<Option<u64>> = quotas.iter().map(Quota::used_us).collect();
    let quotas_at = Instant::now();
    std::thread::sleep(quotas.iter().map(Quota::window).max().unwrap_or(CPU_WINDOW));
    sys.refresh_processes(ProcessesToUpdate::All, true);
    sys.refresh_cpu_usage();
    sys.refresh_memory();
    let pct = match (before, cpu_times()) {
        (Some(a), Some(b)) => busy_pct(a, b),
        _ => whole(sys.global_cpu_usage()).min(100),
    };
    // `/proc/stat` shows the whole host: a container that uses all of its quota on a bigger host looks idle there.
    let elapsed_us = to_u64(quotas_at.elapsed().as_micros());
    let pct = pct.max(quotas_pct(&quotas, &quotas_before, elapsed_us));
    let gpu = if want_vram { vram_by_pid() } else { Vec::new() };
    let machine = Usage {
        cpu: cores.busy(pct, sys.cpus().iter().map(sysinfo::Cpu::usage)),
        mem: machine_used(&sys),
        vram: if want_vram {
            vram().map_or(0, |(_, used)| used)
        } else {
            0
        },
    };
    let classes = Marks::default().classify(&sys, &marks::running(jobs), scope);
    let mut per_job: Vec<(String, Usage)> = jobs
        .iter()
        .enumerate()
        .map(|(i, j)| {
            let usage = usage_of(&sys, &classes, &gpu, |c| c == Class::Job(i));
            (j.id.clone(), usage)
        })
        .collect();
    cap_jobs_mem(&mut per_job, machine.mem);
    let left = || usage_of(&sys, &classes, &[], |c| matches!(c, Class::Left(_))).mem;
    let outside = Outside {
        top: outside_of(&sys, &classes),
        daemon_mem: (scope == Scope::All).then(left),
    };
    Ok((machine, per_job, outside))
}

fn cap_jobs_mem(per_job: &mut [(String, Usage)], machine_used: u64) {
    let capped = cap_trees_mem(
        &per_job.iter().map(|(_, u)| u.mem).collect::<Vec<_>>(),
        machine_used,
    );
    for ((_, u), mem) in per_job.iter_mut().zip(capped) {
        u.mem = mem;
    }
}

pub fn live(cwd: &Path, cap: &Capacity, running: &[Job]) -> Result<(Capacity, Live), Error> {
    scan(cwd, cap, running, Scope::Young).map(|(current, live, _)| (current, live))
}

/// `live`, plus what is outside the jobs, taken from the same single process scan. Reads the markers of every process,
/// so it is for the background sampler, not for each waiter.
pub fn live_and_outside(
    cwd: &Path,
    cap: &Capacity,
    running: &[Job],
) -> Result<(Capacity, Live, Outside), Error> {
    scan(cwd, cap, running, Scope::All)
}

fn scan(
    cwd: &Path,
    cap: &Capacity,
    running: &[Job],
    scope: Scope,
) -> Result<(Capacity, Live, Outside), Error> {
    let cores = Cores::current(cap.cpu)?;
    let cap = Capacity {
        cpu: cores.count(),
        ..*cap
    };
    let o = overrides("ADMIT_LIVE")?;
    let bad = |k: &str, v: &str| Error::Usage(format!("ADMIT_LIVE {k}: {v:?}"));
    let load1 = match get(&o, "load") {
        Some(v) => v.parse().map_err(|_| bad("load", v))?,
        None => System::load_average()?.one,
    };
    let load5 = match get(&o, "load5") {
        Some(v) => v.parse().map_err(|_| bad("load5", v))?,
        None if get(&o, "load").is_some() => load1,
        None => System::load_average()?.five,
    };
    let swap_before = (o.is_empty()).then(|| (swap_pages(), std::time::Instant::now()));
    let mem_used_pct = if let Some(v) = get(&o, "mem_pct") {
        v.parse().map_err(|_| bad("mem_pct", v))?
    } else {
        let mut sys = System::new()?;
        sys.refresh_memory();
        let total = sys.total_memory().max(1);
        machine_used(&sys) * 100 / total
    };
    let disk_free = match get(&o, "disk_free") {
        Some(v) => parse_size(v)?,
        None => disk(cwd)?.1,
    };
    let fake = ["nonheavy_cpu", "nonheavy_mem", "nonheavy_vram"]
        .iter()
        .any(|k| get(&o, k).is_some());
    let (mem_pressure_warn, mem_pressure) = match get(&o, "mem_pressure") {
        Some(v) => {
            let l = v.parse::<u32>().map_err(|_| bad("mem_pressure", v))?;
            (l >= 2, l >= 4)
        }
        None if o.is_empty() => memory_pressure(),
        None => (false, false),
    };
    let (non_heavy, per_job, cpu_pct, outside) = if fake {
        let num = |k: &str| -> Result<u64, Error> {
            get(&o, k).map_or(Ok(0), |v| {
                if k == "nonheavy_cpu" {
                    v.parse().map_err(|_| bad(k, v))
                } else {
                    parse_size(v)
                }
            })
        };
        let nh = Usage {
            cpu: num("nonheavy_cpu")?,
            mem: num("nonheavy_mem")?,
            vram: num("nonheavy_vram")?,
        };
        (
            nh,
            Vec::new(),
            (nh.cpu / u64::from(cap.cpu.max(1))).min(100),
            Outside::default(),
        )
    } else {
        let (machine, per_job, outside) = measure(running, cores, cap.vram > 0, scope)?;
        let trees = per_job.iter().fold(Usage::default(), |a, (_, u)| Usage {
            cpu: a.cpu + u.cpu,
            mem: a.mem + u.mem,
            vram: a.vram + u.vram,
        });
        (
            non_heavy(machine, trees),
            per_job,
            (machine.cpu / u64::from(cap.cpu.max(1))).min(100),
            outside,
        )
    };
    let (mem_available, mem_swapping) = mem_availability(&o, swap_before)?;
    let live = Live {
        mem_available,
        mem_swapping,
        load1,
        load5,
        mem_used_pct,
        cpu_pct,
        cpu_sustained_pct: 0,
        cpu_recent_peak_pct: 0,
        mem_pressure,
        mem_pressure_warn,
        disk_free,
        non_heavy,
        per_job,
        stopped: Vec::new(),
    };
    Ok((cap, live, outside))
}

/// The three largest processes (by resident memory) that belong to no running job, as (name, rss bytes), largest first;
/// ties by name.
fn outside_of(sys: &System, classes: &Classes) -> Vec<(String, u64)> {
    let mut by_name: std::collections::BTreeMap<String, u64> = std::collections::BTreeMap::new();
    for (pid, class) in classes {
        let Some(p) = sys.process(*pid) else { continue };
        if matches!(class, Class::Job(_)) {
            continue;
        }
        *by_name
            .entry(p.name().to_string_lossy().into_owned())
            .or_default() += p.memory();
    }
    let mut top: Vec<(String, u64)> = by_name.into_iter().collect();
    top.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    top.truncate(3);
    top
}

/// One process outside every job, as the holder report reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcRow {
    pub name: String,
    pub exe: Option<String>,
    pub rss: u64,
    pub run_s: u64,
    pub cpu_centi: u64,
    /// Who left the process behind, when it carries an ended job's marker.
    pub left_by: Option<String>,
}

/// Memory held by one app (all its processes) outside admit's jobs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Holder {
    pub app: String,
    pub rss: u64,
    pub procs: usize,
    /// Run time of the app's oldest process.
    pub age_s: u64,
    pub cpu_centi: u64,
}

/// The app a process belongs to: the outermost `.app` bundle in its path (all of Chrome's helpers are "Google Chrome"),
/// the simulator runtimes together, else the process name.
#[must_use]
pub fn app_of(name: &str, exe: Option<&str>) -> String {
    if let Some(exe) = exe {
        if exe.contains("/CoreSimulator/") {
            return "Simulator (CoreSimulator)".to_string();
        }
        if let Some(app) = exe
            .split('/')
            .find_map(|part| part.strip_suffix(".app").filter(|a| !a.is_empty()))
        {
            return app.to_string();
        }
    }
    name.to_string()
}

/// Group processes by app and return the `top` largest by memory (ties by name). Pure; the scan is `outside_holders`.
#[must_use]
pub fn group_holders(rows: &[ProcRow], top: usize) -> Vec<Holder> {
    let mut by_app: std::collections::BTreeMap<String, Holder> = std::collections::BTreeMap::new();
    for r in rows {
        let app = app_of(&r.name, r.exe.as_deref());
        let app = match &r.left_by {
            Some(by) => format!("{app} (left by {by})"),
            None => app,
        };
        let h = by_app.entry(app.clone()).or_insert(Holder {
            app,
            rss: 0,
            procs: 0,
            age_s: 0,
            cpu_centi: 0,
        });
        h.rss += r.rss;
        h.procs += 1;
        h.age_s = h.age_s.max(r.run_s);
        h.cpu_centi += r.cpu_centi;
    }
    let mut v: Vec<Holder> = by_app.into_values().collect();
    v.sort_by(|a, b| b.rss.cmp(&a.rss).then_with(|| a.app.cmp(&b.app)));
    v.truncate(top);
    v
}

/// Scan the processes outside the running jobs and group them by app. Reports only; nothing is signalled. Costs one
/// 250 ms CPU measurement, so callers run it only when a job is blocked on memory.
#[must_use]
pub fn outside_holders(running: &[Job], top: usize) -> Vec<Holder> {
    let Ok(mut sys) = System::new() else {
        return Vec::new();
    };
    let kind = ProcessRefreshKind::nothing()
        .without_tasks()
        .with_memory()
        .with_cpu()
        .with_exe(UpdateKind::OnlyIfNotSet);
    sys.refresh_processes_specifics(ProcessesToUpdate::All, true, kind);
    std::thread::sleep(Duration::from_millis(250));
    sys.refresh_processes_specifics(ProcessesToUpdate::All, true, kind);
    group_holders(&outside_rows(&sys, running), top)
}

/// The processes that ended jobs left behind, grouped by app and family. Reports only; nothing is signalled.
#[must_use]
pub fn left_holders(running: &[Job], top: usize) -> Vec<Holder> {
    let Ok(mut sys) = System::new() else {
        return Vec::new();
    };
    let kind = ProcessRefreshKind::nothing()
        .without_tasks()
        .with_memory()
        .with_exe(UpdateKind::OnlyIfNotSet);
    sys.refresh_processes_specifics(ProcessesToUpdate::All, true, kind);
    let mut rows = outside_rows(&sys, running);
    rows.retain(|r| r.left_by.is_some());
    group_holders(&rows, top)
}

fn outside_rows(sys: &System, running: &[Job]) -> Vec<ProcRow> {
    let mut marks = Marks::default();
    let classes = marks.classify(sys, &marks::running(running), Scope::All);
    let left_by = |marked: Pid| {
        let family = sys
            .process(marked)
            .and_then(|p| marks.mark(marked, p.start_time()))
            .and_then(|m| m.family.as_deref());
        family.map_or_else(|| "an admit job".to_owned(), |f| format!("{f} jobs"))
    };
    classes
        .iter()
        .filter(|(_, c)| !matches!(c, Class::Job(_)))
        .filter_map(|(pid, c)| Some((sys.process(*pid)?, *c)))
        .map(|(p, class)| ProcRow {
            name: p.name().to_string_lossy().into_owned(),
            exe: p.exe().map(|e| e.to_string_lossy().into_owned()),
            rss: p.memory(),
            run_s: p.run_time(),
            cpu_centi: whole(p.cpu_usage()),
            left_by: match class {
                Class::Left(marked) => Some(left_by(marked)),
                Class::Job(_) | Class::Outside => None,
            },
        })
        .collect()
}

#[must_use]
pub fn stopped_ids(jobs: &[Job]) -> Vec<String> {
    let pids: Vec<Pid> = jobs.iter().map(|j| Pid::from_u32(j.pid)).collect();
    let Ok(mut sys) = System::new() else {
        return Vec::new();
    };
    sys.refresh_processes(ProcessesToUpdate::Some(&pids), true);
    jobs.iter()
        .filter(|j| {
            sys.process(Pid::from_u32(j.pid))
                .is_some_and(|p| matches!(p.status(), sysinfo::ProcessStatus::Stop))
        })
        .map(|j| j.id.clone())
        .collect()
}

#[must_use]
pub fn process_start(pid: u32) -> Option<u64> {
    process_probe(pid).map(|p| p.start)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessProbe {
    pub start: u64,
    pub zombie: bool,
}

#[must_use]
pub fn process_probe(pid: u32) -> Option<ProcessProbe> {
    let mut sys = System::new().ok()?;
    let p = Pid::from_u32(pid);
    sys.refresh_processes(ProcessesToUpdate::Some(&[p]), true);
    sys.process(p).map(|proc| ProcessProbe {
        start: proc.start_time(),
        zombie: proc.status() == sysinfo::ProcessStatus::Zombie,
    })
}

#[must_use]
pub fn net_bytes() -> (u64, u64) {
    let Ok(nets) = Networks::new_with_refreshed_list() else {
        return (0, 0);
    };
    nets.iter()
        .filter(|(name, _)| !name.to_string_lossy().starts_with("lo"))
        .fold((0, 0), |(i, o), (_, d)| {
            (i + d.total_received(), o + d.total_transmitted())
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parked_cores_do_not_dilute_the_busy_fraction() {
        let usage = [
            100.0, 100.0, 100.0, 100.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0,
        ];
        for (mask, count, pct) in [(65535, 16, 25), (15, 4, 100), (65535, 16, 25)] {
            let cores = Cores::new(16, Some(mask));
            assert_eq!(cores.count(), count);
            assert_eq!(cores.busy(25, usage.into_iter()) / u64::from(count), pct);
        }
        let odd = Cores::new(4, Some(0b1010));
        assert_eq!(odd.busy(75, [100.0, 25.0, 100.0, 75.0].into_iter()), 100);
        assert_eq!(odd.busy(75, [].into_iter()), 200);
    }

    #[test]
    fn an_absent_empty_or_impossible_mask_keeps_the_full_capacity() {
        for mask in [None, Some(0), Some(0x10), Some(0x11), Some(15)] {
            let cores = Cores::new(4, mask);
            assert_eq!(cores.count(), 4);
            assert_eq!(cores.busy(60, [].into_iter()), 240);
        }
    }

    #[test]
    fn mac_available_counts_free_speculative_purgeable_and_file_backed() {
        let text = "Mach Virtual Memory Statistics: (page size of 16384 bytes)\n\
Pages free:                                     7008.\n\
Pages speculative:                               781.\n\
Pages purgeable:                               21497.\n\
File-backed pages:                            645830.\n";
        assert_eq!(
            mac_available_from_vm_stat(text),
            Some((7_008 + 21_497 + 645_830) * 16_384)
        );
        assert_eq!(mac_available_from_vm_stat("garbage"), None);
    }

    #[test]
    fn mem_availability_overrides_and_fails_closed() {
        let ov = |kv: &[(&str, &str)]| -> Vec<(String, String)> {
            kv.iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect()
        };
        let now = std::time::Instant::now();
        assert_eq!(
            mem_availability(&ov(&[("mem_avail", "8G")]), None).unwrap(),
            (Some(8 << 30), false)
        );
        assert_eq!(
            mem_availability(&ov(&[("mem_avail", "8G"), ("mem_swap", "1")]), None).unwrap(),
            (Some(8 << 30), true)
        );
        assert_eq!(
            mem_availability(&ov(&[("mem_swap", "1")]), None).unwrap(),
            (None, true),
            "no mem_avail: the older logic runs"
        );
        assert!(mem_availability(&ov(&[("mem_avail", "bogus")]), None).is_err());
        assert_eq!(
            mem_availability(&[], Some((None, now))).unwrap().0,
            None,
            "unknown swap counters fall back"
        );
    }

    #[test]
    fn swapping_is_a_page_rate_between_two_readings() {
        assert!(!swap_active(100, 100, 1_000));
        assert!(!swap_active(100, 300, 1_000), "200 pages/s");
        assert!(swap_active(100, 700, 1_000), "600 pages/s");
        assert!(swap_active(0, 150, 250), "600 pages/s over 250 ms");
        assert!(!swap_active(5, 1, 1_000), "a counter reset is no swapping");
        assert!(!swap_active(0, 9_999, 0));
    }

    #[test]
    fn psi_warn_is_some_avg10_of_ten() {
        assert!(psi_warn(
            "some avg10=12.00 avg60=1 avg300=0 total=1\nfull avg10=0.00 avg60=0 avg300=0 total=0"
        ));
        assert!(!psi_warn("some avg10=4.00 avg60=1 avg300=0 total=1"));
    }

    #[test]
    fn memory_pressure_levels() {
        assert_eq!(mac_pressure("1\n"), (false, false));
        assert_eq!(
            mac_pressure("2\n"),
            (true, false),
            "warn is not pressure on its own"
        );
        assert_eq!(mac_pressure("4"), (true, true));
        assert_eq!(mac_pressure("garbage"), (false, false), "fails open");
        assert!(!psi_pressure(
            "some avg10=3.00 avg60=1.00 avg300=0.50 total=1\nfull avg10=0.50 avg60=0.0 avg300=0.0 total=0\n"
        ));
        assert!(psi_pressure(
            "some avg10=30.00 avg60=1.00 avg300=0.50 total=1\nfull avg10=0.50 avg60=0.0 avg300=0.0 total=0\n"
        ));
        assert!(psi_pressure(
            "some avg10=3.00 avg60=1.00 avg300=0.50 total=1\nfull avg10=6.00 avg60=0.0 avg300=0.0 total=0\n"
        ));
        assert!(!psi_pressure(""));
    }

    #[test]
    fn a_cgroup_quota_is_read_in_hundredths_of_a_core() {
        assert_eq!(parse_cpu_max("200000 100000\n"), Some((200, 100_000)));
        assert_eq!(parse_cpu_max("50000 100000\n"), Some((50, 100_000)));
        assert_eq!(parse_cpu_max("max 100000\n"), None, "no quota");
        assert_eq!(parse_cpu_max("0 100000"), None);
        assert_eq!(parse_cpu_max("100000 0"), None);
        assert_eq!(parse_cpu_max(""), None);
        assert_eq!(
            parse_usage_usec("usage_usec 11000000\nuser_usec 9\nnr_throttled 110\n"),
            Some(11_000_000)
        );
        assert_eq!(parse_usage_usec("user_usec 9\n"), None);
    }

    #[test]
    fn a_quota_is_measured_over_whole_periods() {
        let ms = |period_us| {
            let q = Quota {
                dir: PathBuf::new(),
                centi: 100,
                period_us,
            };
            q.window().as_millis()
        };
        assert_eq!(ms(100_000), 300);
        assert_eq!(ms(50_000), 250);
        assert_eq!(ms(1_000_000), 1_000);
    }

    #[test]
    fn a_container_that_uses_its_quota_is_busy_however_idle_the_host() {
        // 250 ms of a 1-core quota on a 10-core host: the host reads 10% busy.
        assert_eq!(quota_pct(250_000, 250_000, 100), 100);
        assert_eq!(quota_pct(125_000, 250_000, 100), 50);
        assert_eq!(quota_pct(250_000, 250_000, 400), 25);
        assert_eq!(
            quota_pct(300_000, 250_000, 100),
            100,
            "a burst is still 100%"
        );
        assert_eq!(quota_pct(1, 0, 100), 0);
    }

    #[test]
    fn a_used_up_parent_quota_counts_above_a_tighter_idle_one() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path();
        let own = root.join("shared/mid/own");
        std::fs::create_dir_all(&own).unwrap();
        let write = |dir: &str, file: &str, text: &str| {
            std::fs::write(root.join(dir).join(file), text).unwrap();
        };
        let used = |dir: &str, us: u64| write(dir, "cpu.stat", &format!("usage_usec {us}\n"));
        // 4 cores shared with siblings, "max" between, 1 core of its own. The root has no `cpu.max`.
        write("shared", "cpu.max", "400000 100000\n");
        write("shared/mid", "cpu.max", "max 100000\n");
        write("shared/mid/own", "cpu.max", "100000 100000\n");
        used("shared", 5_000_000);
        used("shared/mid/own", 1_000_000);

        let quotas = quotas_in(root, "1:cpu:/v1\n0::/shared/mid/own\n");
        assert_eq!(
            quotas.iter().map(|q| q.centi).collect::<Vec<_>>(),
            [100, 400]
        );
        let before: Vec<_> = quotas.iter().map(Quota::used_us).collect();
        assert_eq!(quotas_pct(&quotas, &before, 300_000), 0);
        // In 300 ms: 30 ms here, and all 4 cores of the parent.
        used("shared", 6_200_000);
        used("shared/mid/own", 1_030_000);
        assert_eq!(quotas_pct(&quotas, &before, 300_000), 100);
        used("shared", 5_060_000);
        assert_eq!(quotas_pct(&quotas, &before, 300_000), 10);

        std::fs::remove_file(root.join("shared/cpu.stat")).unwrap();
        assert_eq!(
            quotas_pct(&quotas, &before, 300_000),
            10,
            "an unreadable quota is left out"
        );
        std::fs::remove_file(root.join("shared/mid/own/cpu.max")).unwrap();
        assert_eq!(quotas_in(root, "0::/shared/mid/own\n").len(), 1);
        assert!(quotas_in(root, "0::/gone\n").is_empty());
        assert!(quotas_in(root, "").is_empty());
        assert_eq!(quotas_pct(&[], &[], 300_000), 0);
    }

    #[test]
    fn a_vm_hosted_job_learns_the_machine_rise() {
        assert_eq!(effective_peak(100, 1100, 200, 16), 900);
        assert_eq!(effective_peak(800, 300, 200, 16), 800);
        assert_eq!(effective_peak(100, 50, 200, 16), 100);
        assert_eq!(effective_peak(100, 5000, 0, 16), 1600);
    }

    #[test]
    fn a_vm_hosted_job_learns_the_machine_memory_rise() {
        const G: u64 = 1 << 30;
        assert_eq!(effective_mem_peak(100 << 20, 9 * G, 64 * G), 9 * G);
        assert_eq!(effective_mem_peak(8 * G, 3 * G, 64 * G), 8 * G);
        assert_eq!(effective_mem_peak(G, 99 * G, 64 * G), 64 * G);
    }

    #[test]
    fn mac_used_memory_is_app_wired_and_compressor() {
        let vm_stat = "Mach Virtual Memory Statistics: (page size of 16384 bytes)\nPages free: 136986.\nPages wired down: 543602.\nPages purgeable: 15658.\nAnonymous pages: 1312786.\nPages occupied by compressor: 1487084.\n";
        let want = (1_312_786 - 15_658 + 543_602 + 1_487_084) * 16_384;
        assert_eq!(mac_used_from_vm_stat(vm_stat), Some(want));
        assert_eq!(mac_used_memory(16_384, 100, 10, 20, 30), 140 * 16_384);
        assert_eq!(
            mac_used_memory(4096, 5, 9, 1, 1),
            2 * 4096,
            "purgeable cannot go negative"
        );
        assert_eq!(mac_used_from_vm_stat("garbage"), None);
        assert_eq!(
            mac_used_from_vm_stat("Mach Virtual Memory Statistics: (page size of 16384 bytes)\n"),
            None
        );
    }

    fn this_process() -> Running {
        Running {
            pid: std::process::id(),
            id: "own".to_owned(),
            start: 0,
        }
    }

    #[test]
    fn tree_sampler_applies_the_cap_and_leaves_light_trees_alone() {
        let mut s = TreeSampler::new(this_process(), None, Vec::new).expect("probe");
        s.sys.refresh_memory();
        s.sys.refresh_processes(ProcessesToUpdate::All, true);
        let raw = s.capped(u64::MAX).usage.mem;
        assert!(raw > 0, "this test process has RSS");
        assert_eq!(s.capped(raw + 1).usage.mem, raw, "under the cap: unchanged");
        assert_eq!(s.capped(raw / 2).usage.mem, raw / 2, "over the cap: capped");
        assert_eq!(s.capped(0).usage.mem, 0);
    }

    /// Not a test: a process that runs until its input ends.
    #[test]
    #[ignore = "helper process of the next test"]
    fn helper_left_process() {
        println!("\nready");
        std::io::stdin().read_line(&mut String::new()).unwrap();
    }

    #[test]
    fn a_left_process_is_listed_with_the_family_of_its_ended_job() {
        use std::io::{BufRead, Read};
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", "--nocapture"])
            .arg("machine::tests::helper_left_process")
            .env(marks::JOB_VAR, "0000000000001-1")
            .env(marks::FAMILY_VAR, "listedw")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut out = std::io::BufReader::new(child.stdout.take().unwrap());
        let ready = out
            .by_ref()
            .lines()
            .map_while(Result::ok)
            .any(|l| l == "ready");
        // Every one of them: on a busy machine the five largest may be others.
        let all = left_holders(&[], usize::MAX);
        drop(child.stdin.take());
        std::io::copy(&mut out, &mut std::io::sink()).unwrap();
        child.wait().unwrap();
        assert!(ready);
        let ours: Vec<_> = all
            .iter()
            .filter(|h| h.app.ends_with(" (left by listedw jobs)"))
            .collect();
        assert_eq!(ours.len(), 1, "{all:?}");
        assert_eq!(ours[0].procs, 1);
        assert!(ours[0].rss > 0);
    }

    #[test]
    fn measure_cap_scales_jobs_and_keeps_light_ones() {
        const G: u64 = 1 << 30;
        let u = |mem| Usage {
            cpu: 7,
            mem,
            vram: 0,
        };
        let mut jobs = vec![("a".to_owned(), u(12 * G)), ("b".to_owned(), u(6 * G))];
        cap_jobs_mem(&mut jobs, 9 * G);
        assert_eq!((jobs[0].1.mem, jobs[1].1.mem), (6 * G, 3 * G));
        assert_eq!(jobs[0].1.cpu, 7, "only memory changes");
        let mut light = vec![("a".to_owned(), u(G)), ("b".to_owned(), u(2 * G))];
        cap_jobs_mem(&mut light, 9 * G);
        assert_eq!((light[0].1.mem, light[1].1.mem), (G, 2 * G));
    }

    #[test]
    fn shared_pages_do_not_count_once_per_process() {
        const G: u64 = 1 << 30;
        assert_eq!(cap_tree_mem(18 * G, 7 * G), 7 * G);
        assert_eq!(cap_tree_mem(3 * G, 7 * G), 3 * G);
        let capped = cap_trees_mem(&[12 * G, 6 * G], 9 * G);
        assert_eq!(capped, vec![6 * G, 3 * G]);
        assert_eq!(cap_trees_mem(&[G, 2 * G], 9 * G), vec![G, 2 * G]);
        assert_eq!(cap_trees_mem(&[], 9 * G), Vec::<u64>::new());
        assert_eq!(cap_trees_mem(&[G], 0), vec![0]);
    }

    #[test]
    fn steal_counts_as_busy() {
        let a = parse_cpu_line("cpu  100 0 100 700 100 0 0 0 0 0").unwrap();
        let b = parse_cpu_line("cpu  100 0 100 700 100 0 0 800 0 0").unwrap();
        assert_eq!(a.steal, 0);
        assert_eq!(b.steal, 800);
        assert_eq!(busy_pct(a, b), 100);
        assert!(parse_cpu_line("intr 1 2 3").is_none());
    }

    #[test]
    fn idle_machine_is_not_busy() {
        let a = parse_cpu_line("cpu  10 0 10 100 0 0 0 0").unwrap();
        let b = parse_cpu_line("cpu  10 0 10 200 0 0 0 0").unwrap();
        assert_eq!(busy_pct(a, b), 0);
    }

    #[test]
    fn jobs_left_processes_and_the_rest_add_up_to_every_process() {
        let mut sys = System::new().expect("probe");
        sys.refresh_processes(ProcessesToUpdate::All, true);
        let classes = Marks::default().classify(&sys, &[this_process()], Scope::All);
        let sum = |keep: fn(Class) -> bool| usage_of(&sys, &classes, &[], keep).mem;
        let all: u64 = sys
            .processes()
            .values()
            .filter(|p| p.thread_kind().is_none())
            .map(sysinfo::Process::memory)
            .sum();
        let parts = [
            sum(|c| matches!(c, Class::Job(_))),
            sum(|c| matches!(c, Class::Left(_))),
            sum(|c| c == Class::Outside),
        ];
        assert_eq!(parts.iter().sum::<u64>(), all);
        assert!(parts[0] > 0, "this test process is the job");
    }

    #[test]
    fn threads_are_left_out_of_the_process_table() {
        let mut sys = System::new().expect("probe");
        sys.refresh_processes(ProcessesToUpdate::All, true);
        let table = marks::table(&sys);
        assert!(table.contains_key(&Pid::from_u32(std::process::id())));
        let threads = sys
            .processes()
            .iter()
            .filter(|(_, p)| p.thread_kind().is_some());
        for (pid, _) in threads {
            assert!(
                !table.contains_key(pid),
                "thread {pid} counted as a process"
            );
        }
    }

    #[test]
    fn processes_left_by_jobs_are_labelled_apart() {
        let left = ProcRow {
            left_by: Some("gradlew jobs".to_owned()),
            ..row("java", None, 4, 60, 0)
        };
        let v = group_holders(&[left, row("java", None, 1, 60, 0)], 5);
        assert_eq!(v[0].app, "java (left by gradlew jobs)");
        assert_eq!(v[1].app, "java");
    }

    fn row(name: &str, exe: Option<&str>, gb: u64, run_s: u64, cpu: u64) -> ProcRow {
        ProcRow {
            name: name.into(),
            exe: exe.map(Into::into),
            rss: gb << 30,
            run_s,
            cpu_centi: cpu,
            left_by: None,
        }
    }

    #[test]
    fn holders_group_by_app_bundle_and_simulator_and_rank_by_memory() {
        let rows = [
            row(
                "Google Chrome Helper",
                Some("/Applications/Google Chrome.app/Contents/Frameworks/X.framework/Helper"),
                2,
                500,
                10,
            ),
            row(
                "Google Chrome",
                Some("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"),
                3,
                9_000,
                40,
            ),
            row(
                "launchd_sim",
                Some("/Library/Developer/CoreSimulator/Volumes/iOS/RuntimeRoot/sbin/launchd_sim"),
                20,
                7_200,
                0,
            ),
            row(
                "SpringBoard",
                Some(
                    "/Library/Developer/CoreSimulator/Volumes/iOS/RuntimeRoot/System/SpringBoard.app/SpringBoard",
                ),
                8,
                7_100,
                5,
            ),
            row("zsh", None, 0, 1, 0),
            row(
                "Xcode",
                Some("/Applications/Xcode.app/Contents/MacOS/Xcode"),
                6,
                100,
                90,
            ),
        ];
        let top = group_holders(&rows, 3);
        let shown: Vec<(&str, u64, usize, u64, u64)> = top
            .iter()
            .map(|h| (h.app.as_str(), h.rss >> 30, h.procs, h.age_s, h.cpu_centi))
            .collect();
        assert_eq!(
            shown,
            [
                ("Simulator (CoreSimulator)", 28, 2, 7_200, 5),
                ("Xcode", 6, 1, 100, 90),
                ("Google Chrome", 5, 2, 9_000, 50),
            ]
        );
    }

    #[test]
    fn own_process_start_time_is_found() {
        assert!(process_start(std::process::id()).is_some());
    }

    #[test]
    fn only_swap_in_counts_as_thrash() {
        let before = "pswpin 100\npswpout 100\n";
        let after = "pswpin 100\npswpout 90000\n";
        let (b, a) = (
            vmstat_swap_in(before).unwrap(),
            vmstat_swap_in(after).unwrap(),
        );
        assert!(!swap_active(b, a, 1_000), "a swap-out burst of cold pages");
        let thrash = "pswpin 900\npswpout 100\n";
        assert!(swap_active(b, vmstat_swap_in(thrash).unwrap(), 1_000));
        assert_eq!(vmstat_swap_in("nr_free 3\n"), None);
    }
}
