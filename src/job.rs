use serde::{Deserialize, Serialize};

pub const START_UNKNOWN: u64 = u64::MAX;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Weights {
    pub cpu: u32,
    pub mem: u64,
    pub vram: u64,
    pub disk: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Capacity {
    pub cpu: u32,
    pub mem: u64,
    pub vram: u64,
    pub disk_total: u64,
    pub vram_is_ram: bool,
}

impl Capacity {
    #[must_use]
    pub fn clamp(&self, w: Weights) -> Weights {
        let (mem, vram) = if self.vram_is_ram {
            (w.mem.saturating_add(w.vram), 0)
        } else {
            (w.mem, w.vram)
        };
        Weights {
            cpu: w.cpu.min(self.cpu),
            mem: mem.min(self.mem),
            vram: vram.min(self.vram),
            disk: w.disk.min(self.disk_total),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Usage {
    pub cpu: u64,
    pub mem: u64,
    pub vram: u64,
}

impl Usage {
    #[must_use]
    pub fn max(self, o: Self) -> Self {
        Self {
            cpu: self.cpu.max(o.cpu),
            mem: self.mem.max(o.mem),
            vram: self.vram.max(o.vram),
        }
    }

    #[must_use]
    pub fn saturating_sub(self, o: Self) -> Self {
        Self {
            cpu: self.cpu.saturating_sub(o.cpu),
            mem: self.mem.saturating_sub(o.mem),
            vram: self.vram.saturating_sub(o.vram),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Live {
    pub load1: f64,
    pub load5: f64,
    pub mem_used_pct: u64,
    pub cpu_pct: u64,
    pub cpu_sustained_pct: u64,
    pub cpu_recent_peak_pct: u64,
    pub mem_pressure: bool,
    pub mem_pressure_warn: bool,
    pub mem_available: Option<u64>,
    pub mem_swapping: bool,
    pub disk_free: u64,
    pub non_heavy: Usage,
    pub per_job: Vec<(String, Usage)>,
    pub stopped: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Queued,
    Running,
    Stopped,
}

/// Written into every job file. Raise it whenever a change to the start rules lets a job start that the release before
/// would hold: 3 since the load average stopped blocking (0.17.0).
pub const JOB_VERSION: u32 = 3;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "a file format: independent facts about one job"
)]
pub struct Job {
    pub id: String,
    pub pid: u32,
    pub start_time: u64,
    pub weights: Weights,
    pub cmd: Vec<String>,
    pub cwd: String,
    pub state: State,
    pub enqueued_ms: i64,
    pub started_ms: Option<i64>,
    #[serde(default)]
    pub blocked_by: Option<String>,
    #[serde(default)]
    pub mem_declared: bool,
    #[serde(default)]
    pub mem_peak_at_ms: Option<i64>,
    /// The learned peak memory of the command (bytes): the p90 of its recent runs' peaks, without the headroom the ask
    /// carries. `None` without history or with a declared ask. A started job holds `peak - live` (`admit::mem_hold_split`).
    #[serde(default)]
    pub mem_peak: Option<u64>,
    #[serde(default)]
    pub vram_declared: bool,
    /// Job-file version (`JOB_VERSION`); 0 when absent. A waiter with a lower version decides by its own rules, so
    /// it never holds the queue for a newer one (`admit::evaluate`).
    #[serde(default)]
    pub v: u32,
    #[serde(default)]
    pub settle_ms: Option<i64>,
    #[serde(default)]
    pub typical_cpu: Option<u32>,
    /// Predicted wall time (ms): the p90 of the last `history::MEM_RECENT` runs of the exact command. `None` with fewer
    /// than 3 such runs, and in files without the field (a missing value is "unknown", never "short").
    /// `admit::evaluate` backfills with it.
    #[serde(default)]
    pub wall_p90_ms: Option<i64>,
    /// The learned peak cpu of the command in hundredths of a core: the p90 of its recent runs' peaks. `None` without
    /// history, with a forced ask or for pooled runs; then the ask stands in for it (`admit::job_peak_centi`).
    #[serde(default)]
    pub cpu_peak: Option<u32>,
    /// A tiny job: short runs, small peaks, enough of them (`history::is_tiny`). It is admitted at once, sized by its
    /// learned peaks, behind only the safety guards (`admit::tiny_blocker`).
    #[serde(default)]
    pub tiny: bool,
    /// The memory ask comes from other arguments' runs, whose memory may be outside the process tree
    /// (`history::Defaults::mem_unseen`). It reserves at least `admit::unseen_reserve` for `admit::MEM_SHOWS_MS`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub mem_unseen: bool,
}
