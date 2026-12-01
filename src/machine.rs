use std::collections::HashMap;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use nix::sys::statvfs::statvfs;
use sysinfo::{Networks, Pid, ProcessesToUpdate, System};

use crate::admit::non_heavy;
use crate::error::Error;
use crate::job::{Capacity, Job, Live, Usage};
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

fn child_map(sys: &System) -> HashMap<Pid, Vec<Pid>> {
    children_of(
        sys.processes()
            .iter()
            .map(|(pid, p)| (*pid, p.parent(), p.thread_kind().is_some())),
    )
}

fn children_of(procs: impl Iterator<Item = (Pid, Option<Pid>, bool)>) -> HashMap<Pid, Vec<Pid>> {
    let mut children: HashMap<Pid, Vec<Pid>> = HashMap::new();
    for (pid, parent, thread) in procs {
        if let Some(parent) = parent.filter(|_| !thread) {
            children.entry(parent).or_default().push(pid);
        }
    }
    children
}

fn tree_usage(
    sys: &System,
    children: &HashMap<Pid, Vec<Pid>>,
    root: u32,
    gpu: &[(u32, u64)],
) -> Usage {
    let mut total = Usage::default();
    for pid in tree_pids(children, Pid::from_u32(root)) {
        if let Some(p) = sys.process(pid) {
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

fn tree_pids(children: &HashMap<Pid, Vec<Pid>>, root: Pid) -> Vec<Pid> {
    let mut seen = Vec::new();
    let mut stack = vec![root];
    while let Some(pid) = stack.pop() {
        seen.push(pid);
        stack.extend(children.get(&pid).into_iter().flatten().copied());
    }
    seen
}

pub struct TreeSampler {
    sys: System,
    root: u32,
}

impl TreeSampler {
    pub fn new(root: u32) -> Result<Self, Error> {
        Ok(Self {
            sys: System::new()?,
            root,
        })
    }

    pub fn sample(&mut self) -> Usage {
        self.sys.refresh_memory();
        self.sys.refresh_processes(ProcessesToUpdate::All, true);
        let used = machine_used(&self.sys);
        self.tree_capped(used)
    }

    fn tree_capped(&self, machine_used: u64) -> Usage {
        let children = child_map(&self.sys);
        let mut u = tree_usage(&self.sys, &children, self.root, &[]);
        u.mem = cap_tree_mem(u.mem, machine_used);
        u
    }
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

#[must_use]
pub fn psi_cpu_some(text: &str) -> Option<u64> {
    text.lines()
        .find(|l| l.starts_with("some "))?
        .split_whitespace()
        .find_map(|w| w.strip_prefix("avg10="))?
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v >= 0.0)
        .map(|v| {
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "a finite, non-negative percentage"
            )]
            let pct = v.round() as u64;
            pct
        })
}

fn cpu_pressure() -> Option<u64> {
    if cfg!(target_os = "macos") {
        return None;
    }
    std::fs::read_to_string("/proc/pressure/cpu")
        .ok()
        .and_then(|t| psi_cpu_some(&t))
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
    cores: u64,
}

impl OtherSampler {
    pub fn new(cores: u32) -> Result<Self, Error> {
        Ok(Self {
            sys: System::new()?,
            cores: u64::from(cores),
        })
    }

    pub fn sample(&mut self, roots: &[u32]) -> Usage {
        self.sys.refresh_cpu_usage();
        self.sys.refresh_memory();
        self.sys.refresh_processes(ProcessesToUpdate::All, true);
        let machine = Usage {
            cpu: whole(self.sys.global_cpu_usage()) * self.cores,
            mem: machine_used(&self.sys),
            vram: 0,
        };
        let children = child_map(&self.sys);
        let trees = roots.iter().fold(Usage::default(), |a, r| {
            let t = tree_usage(&self.sys, &children, *r, &[]);
            Usage {
                cpu: a.cpu + t.cpu,
                mem: a.mem + t.mem,
                vram: 0,
            }
        });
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

type Measured = (Usage, Vec<(String, Usage)>, Vec<(String, u64)>);

fn measure(jobs: &[Job], cpu_count: u32, want_vram: bool) -> Result<Measured, Error> {
    let mut sys = System::new()?;
    sys.refresh_memory();
    sys.refresh_processes(ProcessesToUpdate::All, true);
    sys.refresh_cpu_usage();
    let before = cpu_times();
    std::thread::sleep(Duration::from_millis(250));
    sys.refresh_processes(ProcessesToUpdate::All, true);
    sys.refresh_cpu_usage();
    sys.refresh_memory();
    let pct = match (before, cpu_times()) {
        (Some(a), Some(b)) => busy_pct(a, b),
        _ => whole(sys.global_cpu_usage()).min(100),
    };
    let gpu = if want_vram { vram_by_pid() } else { Vec::new() };
    let machine = Usage {
        cpu: pct * u64::from(cpu_count),
        mem: machine_used(&sys),
        vram: if want_vram {
            vram().map_or(0, |(_, used)| used)
        } else {
            0
        },
    };
    let children = child_map(&sys);
    let mut per_job: Vec<(String, Usage)> = jobs
        .iter()
        .map(|j| (j.id.clone(), tree_usage(&sys, &children, j.pid, &gpu)))
        .collect();
    cap_jobs_mem(&mut per_job, machine.mem);
    let outside = outside_of(&sys, &children, jobs);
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

pub fn live(cwd: &Path, cap: &Capacity, running: &[Job]) -> Result<Live, Error> {
    live_and_outside(cwd, cap, running).map(|(live, _)| live)
}

/// `live`, plus the largest processes outside the jobs, taken from the same single process scan.
pub fn live_and_outside(
    cwd: &Path,
    cap: &Capacity,
    running: &[Job],
) -> Result<(Live, Vec<(String, u64)>), Error> {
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
    let cpu_pressure = match get(&o, "cpu_psi") {
        Some(v) => Some(v.parse::<u64>().map_err(|_| bad("cpu_psi", v))?),
        None if o.is_empty() => cpu_pressure(),
        None => None,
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
            Vec::new(),
        )
    } else {
        let (machine, per_job, outside) = measure(running, cap.cpu, cap.vram > 0)?;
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
        cpu_pressure,
        disk_free,
        non_heavy,
        per_job,
        stopped: Vec::new(),
    };
    Ok((live, outside))
}

/// The three largest processes (by resident memory) that are not part of any running job's tree, as
/// (name, rss bytes), largest first; ties by name.
fn outside_of(
    sys: &System,
    children: &HashMap<Pid, Vec<Pid>>,
    running: &[Job],
) -> Vec<(String, u64)> {
    let inside: std::collections::HashSet<Pid> = running
        .iter()
        .flat_map(|j| tree_pids(children, Pid::from_u32(j.pid)))
        .collect();
    let mut by_name: std::collections::BTreeMap<String, u64> = std::collections::BTreeMap::new();
    for (pid, p) in sys.processes() {
        if inside.contains(pid) || p.thread_kind().is_some() {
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
    let kind = sysinfo::ProcessRefreshKind::everything();
    sys.refresh_processes_specifics(ProcessesToUpdate::All, true, kind);
    std::thread::sleep(Duration::from_millis(250));
    sys.refresh_processes_specifics(ProcessesToUpdate::All, true, kind);
    let children = child_map(&sys);
    let inside: std::collections::HashSet<Pid> = running
        .iter()
        .flat_map(|j| tree_pids(&children, Pid::from_u32(j.pid)))
        .collect();
    let rows: Vec<ProcRow> = sys
        .processes()
        .iter()
        .filter(|(pid, p)| !inside.contains(pid) && p.thread_kind().is_none())
        .map(|(_, p)| ProcRow {
            name: p.name().to_string_lossy().into_owned(),
            exe: p.exe().map(|e| e.to_string_lossy().into_owned()),
            rss: p.memory(),
            run_s: p.run_time(),
            cpu_centi: whole(p.cpu_usage()),
        })
        .collect();
    group_holders(&rows, top)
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
    fn cpu_psi_some_avg10() {
        let rig = "some avg10=0.19 avg60=2.40 avg300=13.20 total=1\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=0\n";
        assert_eq!(psi_cpu_some(rig), Some(0));
        assert_eq!(
            psi_cpu_some("some avg10=37.62 avg60=20.00 avg300=5.00 total=9"),
            Some(38)
        );
        assert_eq!(psi_cpu_some(""), None, "unreadable is unknown, not zero");
        assert_eq!(psi_cpu_some("some avg10=nan"), None);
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

    #[test]
    fn tree_sampler_applies_the_cap_and_leaves_light_trees_alone() {
        let mut s = TreeSampler::new(std::process::id()).expect("probe");
        s.sys.refresh_memory();
        s.sys.refresh_processes(ProcessesToUpdate::All, true);
        let raw = s.tree_capped(u64::MAX).mem;
        assert!(raw > 0, "this test process has RSS");
        assert_eq!(s.tree_capped(raw + 1).mem, raw, "under the cap: unchanged");
        assert_eq!(s.tree_capped(raw / 2).mem, raw / 2, "over the cap: capped");
        assert_eq!(s.tree_capped(0).mem, 0);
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
    fn threads_are_not_counted_as_child_processes() {
        let p = Pid::from_u32;
        let threads = (11..27).map(|t| (p(t), Some(p(10)), true));
        let procs = std::iter::once((p(10), Some(p(1)), false))
            .chain(threads)
            .chain(std::iter::once((p(30), Some(p(10)), false)));
        let children = children_of(procs);
        assert_eq!(
            children.get(&p(10)),
            Some(&vec![p(30)]),
            "threads are not children"
        );
        let rss = |pid: Pid| if pid == p(30) { 512 } else { 2_600 };
        let total: u64 = tree_pids(&children, p(10)).into_iter().map(rss).sum();
        assert_eq!(
            total, 3_112,
            "MB: the process plus its child, not 17 x 2.6 GB"
        );
    }

    fn row(name: &str, exe: Option<&str>, gb: u64, run_s: u64, cpu: u64) -> ProcRow {
        ProcRow {
            name: name.into(),
            exe: exe.map(Into::into),
            rss: gb << 30,
            run_s,
            cpu_centi: cpu,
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
