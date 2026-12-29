use std::fmt::Write as _;

use crate::admit::{self, Decision};
use crate::error::Error;
use crate::job::{Capacity, State};
use crate::machine;
use crate::sizes::fmt_size;
use crate::state::StateDir;

pub fn print_cpu_limit(current: u32, total: u32) {
    if current < total {
        println!("cpu limit  macOS recommends {current} of {total} cores");
    }
}

fn print_capacity(cap: &Capacity, total: u32) {
    println!(
        "capacity   {} cores, {} ram, {} vram, {} disk here",
        cap.cpu,
        fmt_size(cap.mem),
        fmt_size(cap.vram),
        fmt_size(cap.disk_total)
    );
    print_cpu_limit(cap.cpu, total);
}

pub fn print(state: &StateDir) -> Result<(), Error> {
    state.ensure()?;
    let cwd = std::env::current_dir()?;
    let full = machine::capacity(&cwd)?;
    let (jobs, busy) = {
        let _lock = state.lock()?;
        (state.live_jobs(), state.busy_readings())
    };
    let running: Vec<_> = jobs
        .iter()
        .filter(|j| j.state == State::Running)
        .cloned()
        .collect();
    let (cap, mut live) = machine::live(&cwd, &full, &running)?;
    live.stopped = machine::stopped_ids(&jobs);
    let now = crate::run::now_ms();
    live.cpu_sustained_pct = admit::sustained_pct(live.cpu_pct, &busy, now);
    live.cpu_recent_peak_pct = admit::recent_peak_pct(&busy, now);
    print_capacity(&cap, full.cpu);
    println!(
        "live       cpu {}% busy ({}% sustained), load {:.1}, memory {}% used{}, {} disk free, other programs use {}.{:02} cores / {} ram / {} vram",
        live.cpu_pct,
        live.cpu_sustained_pct,
        live.load1,
        live.mem_used_pct,
        if live.mem_pressure {
            ", critical memory pressure"
        } else if live.mem_pressure_warn {
            ", memory pressure warn"
        } else {
            ""
        },
        fmt_size(live.disk_free),
        live.non_heavy.cpu / 100,
        live.non_heavy.cpu % 100,
        fmt_size(live.non_heavy.mem),
        fmt_size(live.non_heavy.vram)
    );
    if jobs.is_empty() {
        println!("no jobs");
        print_left(&running);
        return Ok(());
    }
    let mut mem_blocked = false;
    println!(
        "{:<8} {:>7} {:>5} {:>8} {:>8} {:>8}  command (live use)",
        "state", "pid", "cpu", "mem", "vram", "disk"
    );
    for j in &jobs {
        let u = live
            .per_job
            .iter()
            .find(|(id, _)| *id == j.id)
            .map(|(_, u)| *u);
        let state = match j.state {
            State::Running => "running",
            State::Stopped => "stopped",
            State::Queued => "queued",
        };
        let used = u.map_or(String::new(), |u| {
            format!(
                " ({}.{:02} cores, {})",
                u.cpu / 100,
                u.cpu % 100,
                fmt_size(u.mem)
            )
        });
        println!(
            "{:<8} {:>7} {:>5} {:>8} {:>8} {:>8}  {}{used}",
            state,
            j.pid,
            j.weights.cpu.min(cap.cpu),
            fmt_size(j.weights.mem),
            fmt_size(j.weights.vram),
            fmt_size(j.weights.disk),
            j.cmd.join(" ")
        );
        if j.state == State::Queued {
            let (d, note) = admit::evaluate_noted(j, &jobs, &cap, &live, now);
            let why = why_waiting(&d, note.as_deref());
            println!("{:<8} blocked: {why}", "");
            mem_blocked |= matches!(
                d,
                Decision::Wait {
                    block: admit::Block::Mem,
                    ..
                }
            );
        }
    }
    if mem_blocked && let Some(report) = holders_report(&running) {
        print!("{report}");
    }
    print_left(&running);
    Ok(())
}

/// What ended jobs left running (a Gradle daemon), so that memory has a name. Report only.
fn print_left(running: &[crate::job::Job]) {
    let left = machine::left_holders(running, HOLDERS_SHOWN);
    if !left.is_empty() {
        print!("{}", render_left(&left));
    }
}

fn render_left(left: &[machine::Holder]) -> String {
    let mut out = String::from(
        "still running after their jobs ended (the next run may use them; admit never touches them):\n",
    );
    for h in left {
        let _ = writeln!(
            out,
            "  {:<36} {:>8}  {} process{}, up {}",
            h.app,
            fmt_size(h.rss),
            h.procs,
            if h.procs == 1 { "" } else { "es" },
            fmt_age(h.age_s)
        );
    }
    out
}

/// The outside-admit memory holders, as lines for `status` and `why`, grouped by app (top 5 with RSS, age and CPU).
/// Report only: nothing is signalled. Empty when none can be read.
pub(crate) fn holders_report(running: &[crate::job::Job]) -> Option<String> {
    render_holders(&machine::outside_holders(running, HOLDERS_SHOWN))
}

const HOLDERS_SHOWN: usize = 5;

fn render_holders(holders: &[machine::Holder]) -> Option<String> {
    if holders.is_empty() {
        return None;
    }
    let mut out = String::from(
        "memory held outside admit (top apps, RSS summed per process so shared pages count twice: approximate; admit never touches them):\n",
    );
    for h in holders {
        let _ = writeln!(
            out,
            "  {:<28} {:>8}  {} process{}, up {}, cpu {}.{:02} cores",
            h.app,
            fmt_size(h.rss),
            h.procs,
            if h.procs == 1 { "" } else { "es" },
            fmt_age(h.age_s),
            h.cpu_centi / 100,
            h.cpu_centi % 100
        );
    }
    Some(out)
}

fn fmt_age(s: u64) -> String {
    match s {
        0..=119 => format!("{s}s"),
        120..=7_199 => format!("{}m", s / 60),
        7_200..=172_799 => format!("{}h", s / 3_600),
        _ => format!("{}d", s / 86_400),
    }
}

pub(crate) fn why_waiting(d: &Decision, note: Option<&str>) -> String {
    match d {
        Decision::Start => note.map_or_else(
            || "fits now (starts at its next look)".to_string(),
            |n| format!("fits now (starts at its next look); {n}"),
        ),
        Decision::Fail(why) => why.clone(),
        Decision::Wait { reason, block, .. } => format!("{}: {reason}", block.name()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admit::Block;

    #[test]
    fn processes_left_by_jobs_are_listed_with_who_left_them() {
        let out = render_left(&[machine::Holder {
            app: "java (left by gradlew jobs)".into(),
            rss: 3 << 30,
            procs: 1,
            age_s: 120,
            cpu_centi: 0,
        }]);
        assert!(out.contains("java (left by gradlew jobs)"), "{out}");
        assert!(out.contains("3.0G  1 process, up"), "{out}");
    }

    #[test]
    fn the_holder_report_lists_apps_with_size_age_and_cpu_and_is_empty_without_any() {
        assert_eq!(render_holders(&[]), None);
        let h = |app: &str, gb: u64, procs: usize, age: u64, cpu: u64| machine::Holder {
            app: app.into(),
            rss: gb << 30,
            procs,
            age_s: age,
            cpu_centi: cpu,
        };
        let out = render_holders(&[
            h("Simulator (CoreSimulator)", 48, 31, 90_000, 125),
            h("Xcode", 6, 1, 45, 0),
        ])
        .unwrap();
        assert!(out.starts_with("memory held outside admit"), "{out}");
        assert!(
            out.contains("Simulator (CoreSimulator)")
                && out.contains("48.0G  31 processes, up 25h, cpu 1.25 cores"),
            "{out}"
        );
        assert!(
            out.contains("6.0G  1 process, up 45s, cpu 0.00 cores"),
            "{out}"
        );
    }

    #[test]
    fn why_waiting_names_the_block_and_the_numbers() {
        assert_eq!(
            why_waiting(
                &Decision::Wait {
                    reason: "mem: needs 30 GB, 5 GB free".into(),
                    live: true,
                    block: Block::Mem,
                    ramp_end_ms: None,
                },
                None
            ),
            "mem: mem: needs 30 GB, 5 GB free"
        );
        assert_eq!(
            why_waiting(&Decision::Start, None),
            "fits now (starts at its next look)"
        );
        assert_eq!(
            why_waiting(&Decision::Fail("disk full".into()), None),
            "disk full"
        );
    }
}
