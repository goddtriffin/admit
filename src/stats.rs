use std::fmt::Write;

use nix::sys::resource::{UsageWho, getrusage};
use nix::sys::time::TimeValLike;
use serde::{Deserialize, Serialize};

use crate::error::Error;
use crate::machine::to_u64;
use crate::sizes::fmt_size;

pub const SIGNIFICANT_QUEUE_MS: u64 = 1000;

pub const REVIEW_PROMPT: &str = "Review these stats: do they match what you expected this run to do? If anything looks slow, oversized or wrong, file an issue to fix it.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Stats {
    pub queued_ms: u64,
    pub run_ms: u64,
    pub cpu_user_ms: u64,
    pub cpu_sys_ms: u64,
    pub centi_cores: u64,
    pub peak_rss: u64,
    #[serde(default)]
    pub peak_tree_rss: u64,
    #[serde(default)]
    pub peak_centi_cores: u64,
    #[serde(default)]
    pub peak_other_centi_cores: u64,
    #[serde(default)]
    pub peak_other_mem: u64,
    #[serde(default)]
    pub peak_mem_at_ms: u64,
    #[serde(default)]
    pub peak_cpu_at_ms: u64,
    #[serde(default)]
    pub sustained_centi_cores: u64,
    /// Memory of the job's own processes that were still alive after it: they detached (a daemon it started). Part of
    /// `peak_tree_rss`, not on top of it.
    #[serde(default)]
    pub left_mem: u64,
    /// What those processes held when `peak_tree_rss` was measured: their part of that peak. `left_mem` is read at the end,
    /// when they may hold more or less.
    #[serde(default)]
    pub left_at_peak_mem: u64,
    /// Peak memory of processes that ended jobs of the same family had left behind. Not part of `peak_tree_rss`.
    #[serde(default)]
    pub peak_daemon_mem: u64,
    /// How far `peak_daemon_mem` rose above its level when the job started.
    #[serde(default)]
    pub daemon_rise_mem: u64,
    /// Peak memory of this user's processes that started during the job without a marker (a simulator, or another
    /// session's work). An upper bound that nothing ties to the job, so it is recorded and never used.
    #[serde(default)]
    pub born_outside_mem: u64,
    pub blocks_in: u64,
    pub blocks_out: u64,
    pub net_in: u64,
    pub net_out: u64,
    pub peak_vram: Option<u64>,
    #[serde(default)]
    pub vram_rise: Option<u64>,
    pub steal_ms: Option<u64>,
    pub timed_out: bool,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct ChildUsage {
    pub user_us: u64,
    pub sys_us: u64,
    pub max_rss: u64,
    pub blocks_in: u64,
    pub blocks_out: u64,
}

pub fn children_usage() -> Result<ChildUsage, Error> {
    let u = getrusage(UsageWho::RUSAGE_CHILDREN)?;
    let rss = to_u64(u.max_rss());
    let max_rss = if cfg!(target_os = "macos") {
        rss
    } else {
        rss * 1024
    };
    Ok(ChildUsage {
        user_us: to_u64(u.user_time().num_microseconds()),
        sys_us: to_u64(u.system_time().num_microseconds()),
        max_rss,
        blocks_in: to_u64(u.block_reads()),
        blocks_out: to_u64(u.block_writes()),
    })
}

#[must_use]
pub fn compute(queued_ms: u64, run_ms: u64, before: ChildUsage, after: ChildUsage) -> Stats {
    let user = after.user_us.saturating_sub(before.user_us);
    let sys = after.sys_us.saturating_sub(before.sys_us);
    let cpu_ms = (user + sys) / 1000;
    Stats {
        queued_ms,
        run_ms,
        cpu_user_ms: user / 1000,
        cpu_sys_ms: sys / 1000,
        centi_cores: (cpu_ms * 100).checked_div(run_ms).unwrap_or(0),
        peak_rss: after.max_rss,
        blocks_in: after.blocks_in.saturating_sub(before.blocks_in),
        blocks_out: after.blocks_out.saturating_sub(before.blocks_out),
        ..Stats::default()
    }
}

fn secs(ms: u64) -> String {
    format!("{}.{}s", ms / 1000, ms % 1000 / 100)
}

#[must_use]
pub fn format_stats(s: &Stats) -> String {
    let timing = if s.queued_ms >= SIGNIFICANT_QUEUE_MS {
        format!("queued {}, ran {}", secs(s.queued_ms), secs(s.run_ms))
    } else {
        format!("ran {}", secs(s.run_ms))
    };
    let mut out = format!(
        "admit: {timing}\nadmit: cpu {} user + {} sys, avg {}.{:02} cores, peak {}.{:02} cores\nadmit: peak rss {} (whole process tree) / {} (largest process), disk blocks read {} written {}\nadmit: network (machine-wide) in {} out {}",
        secs(s.cpu_user_ms),
        secs(s.cpu_sys_ms),
        s.centi_cores / 100,
        s.centi_cores % 100,
        s.peak_centi_cores / 100,
        s.peak_centi_cores % 100,
        fmt_size(s.peak_tree_rss),
        fmt_size(s.peak_rss),
        s.blocks_in,
        s.blocks_out,
        fmt_size(s.net_in),
        fmt_size(s.net_out),
    );
    if s.left_mem > 0 {
        let _ = write!(
            out,
            "\nadmit: {} of it detached and is still running",
            fmt_size(s.left_mem)
        );
    }
    if s.peak_daemon_mem > 0 {
        let _ = write!(
            out,
            "\nadmit: daemons left by earlier runs peaked at {}, {} above their start (not in the peak rss)",
            fmt_size(s.peak_daemon_mem),
            fmt_size(s.daemon_rise_mem)
        );
    }
    if s.born_outside_mem > 0 {
        let _ = write!(
            out,
            "\nadmit: processes started meanwhile outside every job peaked at {} (may be unrelated)",
            fmt_size(s.born_outside_mem)
        );
    }
    if let Some(v) = s.peak_vram {
        let _ = write!(out, "\nadmit: peak vram (machine-wide) {}", fmt_size(v));
        if let Some(r) = s.vram_rise {
            let _ = write!(out, ", {} above its start", fmt_size(r));
        }
    }
    if let Some(v) = s.steal_ms {
        let _ = write!(out, "\nadmit: cpu steal (machine-wide) {}", secs(v));
    }
    if s.timed_out {
        let _ = write!(
            out,
            "\nadmit: TIMED OUT after {} (SIGTERM to the process group, SIGKILL after the grace period)",
            secs(s.run_ms)
        );
    }
    out.push_str("\nadmit: ");
    out.push_str(REVIEW_PROMPT);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computes_averages() {
        let before = ChildUsage::default();
        let after = ChildUsage {
            user_us: 6_000_000,
            sys_us: 2_000_000,
            max_rss: 1 << 30,
            blocks_in: 5,
            blocks_out: 7,
        };
        let s = compute(1500, 4000, before, after);
        assert_eq!(s.centi_cores, 200);
        assert_eq!((s.cpu_user_ms, s.cpu_sys_ms, s.blocks_out), (6000, 2000, 7));
    }

    #[test]
    fn formats_report() {
        let s = Stats {
            queued_ms: 1500,
            run_ms: 4000,
            cpu_user_ms: 6000,
            cpu_sys_ms: 2000,
            centi_cores: 250,
            peak_rss: 1 << 30,
            peak_other_centi_cores: 0,
            peak_other_mem: 0,
            peak_mem_at_ms: 0,
            peak_cpu_at_ms: 0,
            sustained_centi_cores: 0,
            left_mem: 512 << 20,
            left_at_peak_mem: 256 << 20,
            peak_daemon_mem: 2 << 30,
            daemon_rise_mem: 1 << 30,
            born_outside_mem: 3 << 30,
            peak_tree_rss: 3 << 30,
            peak_centi_cores: 450,
            blocks_in: 5,
            blocks_out: 7,
            net_in: 2048,
            net_out: 0,
            peak_vram: Some(1 << 30),
            vram_rise: Some(0),
            steal_ms: Some(300),
            timed_out: true,
        };
        let text = format_stats(&s);
        assert!(text.contains("queued 1.5s, ran 4.0s"), "{text}");
        assert!(text.contains("avg 2.50 cores"), "{text}");
        assert!(text.contains("peak 4.50 cores"), "{text}");
        assert!(
            text.contains("peak rss 3.0G (whole process tree) / 1.0G (largest process)"),
            "{text}"
        );
        assert!(
            text.contains("network (machine-wide) in 2.0K out 0B"),
            "{text}"
        );
        assert!(
            text.contains("peak vram (machine-wide) 1.0G, 0B above its start"),
            "{text}"
        );
        assert!(text.contains("steal (machine-wide) 0.3s"), "{text}");
        assert!(text.contains("TIMED OUT"), "{text}");
        assert!(text.contains("512.0M of it detached"), "{text}");
        assert!(text.contains("peaked at 2.0G, 1.0G above"), "{text}");
        assert!(text.contains("outside every job peaked at 3.0G"), "{text}");
        assert!(text.ends_with(REVIEW_PROMPT), "{text}");
        let quick = format_stats(&Stats {
            queued_ms: 200,
            run_ms: 1000,
            ..Stats::default()
        });
        assert!(
            quick.contains("admit: ran 1.0s") && !quick.contains("queued"),
            "{quick}"
        );
        assert!(!quick.contains("detached") && !quick.contains("daemons"));
    }
}
