use std::fmt::Write as _;

use jiff::Timestamp;

use crate::admit;
use crate::cli::Flags;
use crate::error::Error;
use crate::history::{Ask, DaemonAsk, DaemonSeen, Decision as Asks, MEM_RECENT, Source};
use crate::job::{Capacity, State};
use crate::machine;
use crate::sizes::fmt_size;
use crate::state::StateDir;

const LIST_RUNS: usize = 10;

fn cores(centi: u64) -> String {
    format!("{}.{:02}", centi / 100, centi % 100)
}

fn age(now: Timestamp, ts: Timestamp) -> String {
    let s = now.as_second().saturating_sub(ts.as_second()).max(0);
    match s {
        0..=89 => format!("{s}s ago"),
        90..=5_399 => format!("{}m ago", s / 60),
        5_400..=129_599 => format!("{}h ago", s / 3_600),
        _ => format!("{}d ago", s / 86_400),
    }
}

fn describe(name: &str, ask: &Ask, scale: u64, show: fn(u64) -> String, now: Timestamp) -> String {
    let unit = |v: u64| {
        if scale == 100 {
            format!("{} cores", cores(v))
        } else {
            show(v)
        }
    };
    let mut out = format!("{name:<5} {:<10} {}", show(ask.value), ask.source.name());
    match ask.source {
        Source::Forced | Source::Hint | Source::Cold => {}
        Source::Learned | Source::Pooled => {
            if let Some(pool) = ask.pool {
                let _ = write!(out, ": {}", pool.name());
            }
        }
    }
    let _ = writeln!(
        out,
        " ({} run{})",
        ask.samples.len(),
        if ask.samples.len() == 1 { "" } else { "s" }
    );
    match ask.source {
        Source::Forced => {
            let _ = writeln!(
                out,
                "      forced exactly; history and hints are ignored (still clamped to the machine)"
            );
        }
        Source::Hint => {
            let _ = writeln!(out, "      no runs yet: the hint is the ask");
        }
        Source::Cold => {
            let _ = writeln!(out, "      no runs and no hint: the default");
        }
        Source::Learned | Source::Pooled => {
            let _ = writeln!(out, "      {}; every run weighs 1", ask.method);
        }
    }
    if let Some(h) = ask.hint.filter(|_| ask.source != Source::Hint) {
        let shown = if scale == 100 {
            format!("{h} cores")
        } else {
            show(h)
        };
        match ask.hint_used {
            Some(used) if ask.source != Source::Forced => {
                let _ = writeln!(
                    out,
                    "      hint {shown} counts as one more run (as {})",
                    unit(used)
                );
            }
            _ => {
                let _ = writeln!(
                    out,
                    "      hint {shown}{}",
                    if ask.source == Source::Forced {
                        " (ignored: forced)"
                    } else {
                        ""
                    }
                );
            }
        }
    }
    if !ask.samples.is_empty() {
        let from = ask.samples.len().saturating_sub(LIST_RUNS);
        let runs: Vec<String> = ask.samples[from..]
            .iter()
            .map(|s| format!("{} {}", unit(s.value), age(now, s.ts)))
            .collect();
        let _ = writeln!(out, "      peaks, oldest first: {}", runs.join(", "));
    }
    out
}

/// How a measured daemon enters the ask.
fn daemon_line(a: &DaemonAsk, ask: u64) -> String {
    let size = fmt_size(a.size);
    let from = format!("p90 of the last {} runs with one", a.runs.min(MEM_RECENT));
    let whose = a.family.as_deref().unwrap_or("such");
    let own = fmt_size(ask.saturating_sub(a.asked));
    let found = match a.seen {
        DaemonSeen::Free(held) if a.asked == 0 => {
            return format!(
                "      its daemon ({size}, {from}) is not in the ask: {whose} jobs left one running that holds {} now\n",
                fmt_size(held)
            );
        }
        DaemonSeen::Free(held) if held > 0 => {
            return format!(
                "      own processes {own} + {} for its daemon ({size}, {from}): {whose} jobs left one running that holds {} now, so only the rest is in the ask\n",
                fmt_size(a.asked),
                fmt_size(held)
            );
        }
        DaemonSeen::Free(_) => format!("no daemon left by {whose} jobs is running"),
        DaemonSeen::Taken => {
            format!(
                "another {whose} job is running or waiting and comes first for one that is there"
            )
        }
        DaemonSeen::Unknown => "whether one is running cannot be told".to_owned(),
    };
    format!(
        "      own processes {own} + daemon {size} ({from}): {found}, so this run may start one\n"
    )
}

#[must_use]
pub fn render_asks(d: &Asks, cap: &Capacity, asked: crate::job::Weights, now: Timestamp) -> String {
    let mut out = String::new();
    out += &describe("cpu", &d.cpu, 100, |v| format!("{v} cores"), now);
    out += &describe("mem", &d.mem, 1, fmt_size, now);
    if let Some(a) = &d.daemon {
        out += &daemon_line(a, d.mem.value);
    }
    let reserve = admit::unseen_reserve(d.mem.value, cap.mem);
    if d.timing.is_some_and(|t| t.mem_unseen) && reserve > d.mem.value {
        let _ = writeln!(
            out,
            "      those runs' memory may be outside their process trees (a daemon, a simulator): it reserves {} for its first {} s",
            fmt_size(reserve),
            admit::MEM_SHOWS_MS / 1_000
        );
    }
    out += &describe("vram", &d.vram, 1, fmt_size, now);
    out += &describe("disk", &d.disk, 1, fmt_size, now);
    let clamped = cap.clamp(asked);
    if clamped != asked {
        let _ = writeln!(
            out,
            "clamped to the machine: {} cores, {} mem, {} vram, {} disk",
            clamped.cpu,
            fmt_size(clamped.mem),
            fmt_size(clamped.vram),
            fmt_size(clamped.disk)
        );
    }
    out
}

pub fn print(state: &StateDir, flags: &Flags, cmd: &[String]) -> Result<(), Error> {
    let cwd = std::env::current_dir()?;
    let cwd_str = cwd.to_string_lossy().into_owned();
    let full = machine::capacity(&cwd)?;
    let now = Timestamp::now();
    let jobs: Vec<_> = state
        .read_jobs()
        .into_iter()
        .filter(|j| state.job_alive(j))
        .collect();
    let running: Vec<_> = jobs
        .iter()
        .filter(|j| j.state == State::Running)
        .cloned()
        .collect();
    let (cap, mut live) = machine::live(&cwd, &full, &running)?;
    let mut r = crate::run::resolve_weights(state, flags, cmd, &cwd_str, &full);
    let now_ms = crate::run::now_ms();
    let mut job = crate::run::make_job(&r, cmd, cwd_str, std::process::id(), 0, now_ms);
    let daemons = crate::run::daemons_now(&r, &running);
    crate::run::settle_daemon(&mut r, &mut job, &jobs, daemons, &full);
    // As in a real run: the ask comes from the whole machine and is then clamped to the cores of the moment.
    job.weights.cpu = r.weights.cpu.min(cap.cpu);
    println!("{}", cmd.join(" "));
    print!(
        "{}",
        render_asks(&r.decision, &cap, unclamped(&r.decision), now)
    );
    crate::status::print_cpu_limit(cap.cpu, full.cpu);
    live.stopped = machine::stopped_ids(&jobs);
    let busy = state.busy_readings();
    live.cpu_sustained_pct = admit::sustained_pct(live.cpu_pct, &busy, now_ms);
    live.cpu_recent_peak_pct = admit::recent_peak_pct(&busy, now_ms);
    let (d, note) = admit::evaluate_noted(&job, &jobs, &cap, &live, now_ms);
    let verdict = crate::status::why_waiting(&d, note.as_deref());
    println!("admission now: {verdict}");
    if let Some(line) = memory_line(&cap, &live, &d) {
        println!("{line}");
    }
    if matches!(
        d,
        admit::Decision::Wait {
            block: admit::Block::Mem,
            ..
        }
    ) && let Some(report) = crate::status::holders_report(&running)
    {
        print!("{report}");
    }
    Ok(())
}

fn memory_line(cap: &Capacity, live: &crate::job::Live, d: &admit::Decision) -> Option<String> {
    let avail = live.mem_available?;
    let level = if live.mem_pressure {
        "critical"
    } else if live.mem_pressure_warn {
        "warn"
    } else {
        "normal"
    };
    let pct = avail.min(cap.mem) * 100 / cap.mem.max(1);
    let mut out = format!(
        "memory now: {} available ({pct}% of RAM), pressure {level}",
        fmt_size(avail)
    );
    if let admit::Decision::Wait {
        block: admit::Block::Mem,
        reason,
        ..
    } = d
    {
        let _ = write!(out, ", blocked by {}", admit::mem_check(reason));
    }
    Some(out)
}

fn unclamped(d: &Asks) -> crate::job::Weights {
    crate::job::Weights {
        cpu: u32::try_from(d.cpu.value).unwrap_or(u32::MAX),
        mem: d.mem.value,
        vram: d.vram.value,
        disk: d.disk.value,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::{Entry, VERSION, decide_with};
    use crate::job::Weights;
    use crate::stats::Stats;

    const G: u64 = 1 << 30;
    const T0: i64 = 1_700_000_000;

    fn cap() -> Capacity {
        Capacity {
            cpu: 16,
            mem: 64 * G,
            vram: 0,
            disk_total: 1000 * G,
            vram_is_ram: false,
        }
    }

    fn run(cmd: &[&str], cwd: &str, rss: u64, centi: u64, ago: i64) -> Entry {
        Entry {
            ts: Timestamp::from_second(T0 - ago).unwrap(),
            cmd: cmd.iter().map(ToString::to_string).collect(),
            cwd: cwd.into(),
            requested: Weights::default(),
            measured: Stats {
                peak_tree_rss: rss,
                peak_centi_cores: centi,
                centi_cores: centi,
                ..Stats::default()
            },
            exit_code: 0,
            v: VERSION,
            repo: Some("r".into()),
            forced: Vec::new(),
        }
    }

    fn explain(all: &[Entry], cmd: &[&str], cwd: &str, flags: &Flags) -> String {
        let cmd: Vec<String> = cmd.iter().map(ToString::to_string).collect();
        let cold = Weights {
            cpu: 16,
            mem: 4 * G,
            vram: 0,
            disk: 0,
        };
        let d = decide_with(all, &cmd, cwd, Some("r"), 0, flags, cold);
        render_asks(
            &d,
            &cap(),
            unclamped(&d),
            Timestamp::from_second(T0).unwrap(),
        )
    }

    #[test]
    fn cold_says_so_and_shows_the_default() {
        assert_eq!(
            explain(&[], &["make", "test"], "/a", &Flags::default()),
            "cpu   16 cores   cold default (0 runs)\n      no runs and no hint: the default\n\
             mem   4.0G       cold default (0 runs)\n      no runs and no hint: the default\n\
             vram  0B         cold default (0 runs)\n      no runs and no hint: the default\n\
             disk  0B         cold default (0 runs)\n      no runs and no hint: the default\n"
        );
    }

    #[test]
    fn a_learned_ask_names_the_pool_the_runs_and_the_method() {
        let all: Vec<Entry> = (0..3)
            .map(|i| run(&["make", "test"], "/a", 2 * G, 300, 3600 * (3 - i)))
            .collect();
        let out = explain(&all, &["make", "test"], "/a", &Flags::default());
        assert!(
            out.contains("mem   2.5G       learned: same command, same cwd (3 runs)"),
            "{out}"
        );
        assert!(out.contains("p90 of the last 10 runs x 1.25"), "{out}");
        assert!(
            out.contains("peaks, oldest first: 2.0G 3h ago, 2.0G 2h ago, 2.0G 60m ago"),
            "{out}"
        );
        assert!(out.contains("cpu   3 cores"), "{out}");
        let out = explain(&all, &["make", "test"], "/b", &Flags::default());
        assert!(
            out.contains("learned: same command, same repo (3 runs)"),
            "{out}"
        );
    }

    #[test]
    fn a_daemon_is_explained_with_and_without_one_alive() {
        let mut all: Vec<Entry> = (0..5)
            .map(|i| run(&["./gradlew", "test"], "/a", G, 300, 60 * (6 - i)))
            .collect();
        for e in &mut all {
            e.measured.peak_daemon_mem = 3 * G;
        }
        all[0].measured.left_mem = 3 * G;
        let cmd = ["./gradlew".to_owned(), "test".to_owned()];
        let cold = Weights::default();
        let mut d = decide_with(&all, &cmd, "/a", Some("r"), 0, &Flags::default(), cold);
        let show =
            |d: &Asks| render_asks(d, &cap(), unclamped(d), Timestamp::from_second(T0).unwrap());
        assert!(show(&d).contains("cannot be told"), "{}", show(&d));
        d.settle_daemon(DaemonSeen::Free(0));
        let out = show(&d);
        assert!(out.contains("mem   4.0G"), "{out}");
        assert!(
            out.contains("own processes 1.0G + daemon 3.0G (p90 of the last 5 runs with one): no daemon left by gradlew jobs"),
            "{out}"
        );
        d.settle_daemon(DaemonSeen::Free(2 * G));
        let out = show(&d);
        assert!(out.contains("mem   2.0G"), "{out}");
        assert!(
            out.contains("own processes 1.0G + 1.0G for its daemon (3.0G, p90 of the last 5 runs with one): gradlew jobs left one running that holds 2.0G now"),
            "{out}"
        );
        d.settle_daemon(DaemonSeen::Free(3 * G));
        let out = show(&d);
        assert!(out.contains("mem   1.0G"), "{out}");
        assert!(
            out.contains("is not in the ask: gradlew jobs left one running that holds 3.0G now"),
            "{out}"
        );
        d.settle_daemon(DaemonSeen::Taken);
        let out = show(&d);
        assert!(out.contains("mem   4.0G"), "{out}");
        assert!(
            out.contains("another gradlew job is running or waiting"),
            "{out}"
        );
    }

    #[test]
    fn a_pooled_fallback_names_the_pool() {
        let all = [run(&["make", "lint"], "/a", 2 * G, 300, 60)];
        let out = explain(&all, &["make", "lint", "x"], "/b", &Flags::default());
        assert!(
            out.contains(
                "pooled fallback: same program and subcommand, same repo (other commands) (1 run)"
            ),
            "{out}"
        );
        assert!(out.contains("largest of the runs"), "{out}");
    }

    #[test]
    fn a_hint_with_no_runs_is_the_ask_and_with_runs_one_more_run() {
        let flags = Flags {
            mem: Some(8 * G),
            ..Flags::default()
        };
        let out = explain(&[], &["t"], "/a", &flags);
        assert!(out.contains("mem   8.0G       hint (0 runs)"), "{out}");
        assert!(out.contains("no runs yet: the hint is the ask"), "{out}");
        let all: Vec<Entry> = (0..3)
            .map(|i| run(&["t"], "/a", G, 100, 100 * (i + 1)))
            .collect();
        let flags = Flags {
            mem: Some(64 * G),
            ..Flags::default()
        };
        let out = explain(&all, &["t"], "/a", &flags);
        assert!(out.contains("learned"), "{out}");
        assert!(
            out.contains("hint 64.0G counts as one more run (as 1.0G)"),
            "{out}"
        );
    }

    #[test]
    fn a_forced_ask_says_history_and_hints_are_ignored() {
        let all = [run(&["t"], "/a", G, 100, 60)];
        let flags = Flags {
            mem: Some(2 * G),
            force_mem: Some(8 * G),
            ..Flags::default()
        };
        let out = explain(&all, &["t"], "/a", &flags);
        assert!(out.contains("mem   8.0G       forced (1 run)"), "{out}");
        assert!(
            out.contains("forced exactly; history and hints are ignored"),
            "{out}"
        );
        assert!(out.contains("hint 2.0G (ignored: forced)"), "{out}");
    }

    #[test]
    fn an_ask_over_the_machine_is_reported_clamped() {
        let flags = Flags {
            force_mem: Some(500 * G),
            ..Flags::default()
        };
        let out = explain(&[], &["t"], "/a", &flags);
        assert!(
            out.contains("clamped to the machine: 16 cores, 64.0G mem"),
            "{out}"
        );
    }

    #[test]
    fn a_shape_pool_is_named_and_says_what_it_reserves() {
        let shaped = |rss: u64| -> Vec<Entry> {
            ["-only:a", "-only:b", "-only:c"]
                .iter()
                .map(|f| run(&["xcodebuild", f, "test"], "/a", rss, 300, 60))
                .collect()
        };
        let cmd = ["xcodebuild", "-only:new", "test"];
        let out = explain(&shaped(G), &cmd, "/b", &Flags::default());
        assert!(
            out.contains(
                "mem   1.2G       pooled fallback: same program and flags, same repo (other arguments) (3 runs)"
            ),
            "{out}"
        );
        assert!(out.contains("it reserves 6.0G for its first 90 s"), "{out}");
        let out = explain(&shaped(8 * G), &cmd, "/b", &Flags::default());
        assert!(
            out.contains("mem   10.0G") && !out.contains("it reserves"),
            "{out}"
        );
        let flags = Flags {
            mem: Some(6 * G),
            ..Flags::default()
        };
        let out = explain(&shaped(G), &cmd, "/b", &flags);
        assert!(
            out.contains("mem   6.0G") && !out.contains("it reserves"),
            "{out}"
        );
    }
}
