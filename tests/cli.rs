use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use tempfile::TempDir;

fn admit(state: &Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_admit"));
    c.env("ADMIT_STATE_DIR", state)
        .env("ADMIT_CAPACITY", "cpu=8,mem=16G,vram=0,disk=100G")
        .env(
            "ADMIT_LIVE",
            "load=0.1,mem_pct=10,disk_free=90G,nonheavy_cpu=0,nonheavy_mem=0,nonheavy_vram=0",
        )
        .env_remove("ADMIT_JOB")
        .env_remove("ADMIT_FAMILY")
        .env_remove("ADMIT_TIMEOUT");
    c
}

fn run(c: &mut Command) -> Output {
    c.output().unwrap()
}

fn code(o: &Output) -> i32 {
    o.status.code().unwrap_or(-1)
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn kill(child: &Child, sig: &str) {
    assert!(
        Command::new("kill")
            .args([sig, &child.id().to_string()])
            .status()
            .unwrap()
            .success()
    );
}

fn start_ready(
    state: &Path,
    extra: &[&str],
    script: &str,
) -> (Child, BufReader<std::process::ChildStdout>) {
    let mut child = admit(state)
        .args(extra)
        .args(["sh", "-c", script])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    out.read_line(&mut line).unwrap();
    assert_eq!(line.trim(), "ready");
    (child, out)
}

#[test]
fn exit_code_passes_through() {
    let t = TempDir::new().unwrap();
    assert_eq!(code(&run(admit(t.path()).args(["sh", "-c", "exit 7"]))), 7);
    assert_eq!(code(&run(admit(t.path()).args(["true"]))), 0);
    assert_eq!(
        code(&run(admit(t.path()).args(["--", "sh", "-c", "exit 3"]))),
        3
    );
    assert_eq!(
        code(&run(admit(t.path()).args(["definitely-not-a-command-xyz"]))),
        127
    );
}

#[test]
fn stats_go_to_stderr_with_review_prompt() {
    let t = TempDir::new().unwrap();
    let o = run(admit(t.path()).args(["sh", "-c", "echo hi"]));
    assert_eq!(String::from_utf8_lossy(&o.stdout), "hi\n");
    let err = stderr(&o);
    for needle in [
        "admit: ran ",
        "avg ",
        "peak rss",
        "disk blocks read",
        "network (machine-wide)",
        "Review these stats",
    ] {
        assert!(err.contains(needle), "missing {needle:?} in:\n{err}");
    }
    assert!(
        err.trim_end().ends_with("file an issue to fix it."),
        "{err}"
    );
    let history = std::fs::read_to_string(t.path().join("history.jsonl")).unwrap();
    assert_eq!(history.lines().count(), 1);
    assert!(
        history.contains("\"exit_code\":0")
            && history.contains("\"cmd\":[\"sh\",\"-c\",\"echo hi\"]"),
        "{history}"
    );
    assert!(
        std::fs::read_dir(t.path().join("jobs"))
            .unwrap()
            .next()
            .is_none(),
        "job file removed"
    );
}

#[test]
fn history_drives_default_weights() {
    let t = TempDir::new().unwrap();
    for _ in 0..2 {
        assert_eq!(code(&run(admit(t.path()).args(["true"]))), 0);
    }
    let history = std::fs::read_to_string(t.path().join("history.jsonl")).unwrap();
    assert!(
        history.lines().last().unwrap().contains("\"cpu\":1"),
        "second run defaults to the measured 1 core: {history}"
    );
}

#[test]
fn nested_call_execs_directly_under_a_live_job() {
    let t = TempDir::new().unwrap();
    let o = run(admit(t.path())
        .args(["--cpu", "8", "sh", "-c"])
        .arg(format!(
            "{} --cpu 8 echo nested",
            env!("CARGO_BIN_EXE_admit")
        )));
    assert_eq!(code(&o), 0, "{}", stderr(&o));
    assert!(String::from_utf8_lossy(&o.stdout).contains("nested"));
    assert_eq!(
        stderr(&o).matches("Review these stats").count(),
        1,
        "{}",
        stderr(&o)
    );
}

#[test]
fn stale_job_files_are_cleaned_and_do_not_block() {
    let t = TempDir::new().unwrap();
    let jobs = t.path().join("jobs");
    std::fs::create_dir_all(&jobs).unwrap();
    let mut gone = Command::new("true").spawn().unwrap();
    let dead = gone.id();
    gone.wait().unwrap();
    let job = format!(
        r#"{{"id":"0000000000001-{dead}","pid":{dead},"start_time":1,"weights":{{"cpu":8,"mem":17179869184,"vram":0,"disk":0}},"cmd":["x"],"cwd":"/","state":"running","enqueued_ms":1,"started_ms":1}}"#
    );
    std::fs::write(jobs.join(format!("0000000000001-{dead}.json")), job).unwrap();
    let start = Instant::now();
    let o = run(admit(t.path()).args(["--cpu", "8", "true"]));
    assert_eq!(code(&o), 0, "{}", stderr(&o));
    assert!(start.elapsed() < Duration::from_secs(5));
    assert!(!stderr(&o).contains("waiting"), "{}", stderr(&o));
    assert!(std::fs::read_dir(&jobs).unwrap().next().is_none());
}

#[test]
fn second_big_job_waits_for_the_first_fifo() {
    let t = TempDir::new().unwrap();
    let log = t.path().join("order.log");
    let script = |name: &str, sleep: &str| {
        format!(
            "echo start-{name} >> {p}; sleep {sleep}; echo end-{name} >> {p}",
            p = log.display()
        )
    };
    let a = admit(t.path())
        .args(["--mem", "10G", "sh", "-c", &script("a", "1")])
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !log.exists() {
        assert!(Instant::now() < deadline, "a never started");
        std::thread::sleep(Duration::from_millis(20));
    }
    let b = run(admit(t.path()).args(["--mem", "10G", "sh", "-c", &script("b", "0")]));
    assert_eq!(code(&b), 0);
    assert!(stderr(&b).contains("waiting"), "b queued: {}", stderr(&b));
    let _ = a.wait_with_output().unwrap();
    let lines: Vec<String> = std::fs::read_to_string(&log)
        .unwrap()
        .lines()
        .map(String::from)
        .collect();
    assert_eq!(
        lines,
        ["start-a", "end-a", "start-b", "end-b"],
        "never overlapped"
    );
}

#[test]
fn small_jobs_run_together_with_no_job_cap() {
    let t = TempDir::new().unwrap();
    let kids: Vec<Child> = (0..6)
        .map(|_| {
            admit(t.path())
                .args(["--cpu", "1", "--mem", "1M", "sleep", "1"])
                .stderr(Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    let start = Instant::now();
    for k in kids {
        let o = k.wait_with_output().unwrap();
        let err = String::from_utf8_lossy(&o.stderr);
        assert!(
            err.lines()
                .filter(|l| l.contains("waiting"))
                .all(|l| l.contains("which can start now")),
            "{err}"
        );
    }
    assert!(start.elapsed() < Duration::from_secs(4), "ran in parallel");
}

#[test]
fn non_heavy_usage_blocks_a_second_job_but_never_the_first() {
    let t = TempDir::new().unwrap();
    let busy = "load=0.1,mem_pct=10,disk_free=90G,nonheavy_cpu=700";
    let mut a = admit(t.path())
        .env("ADMIT_LIVE", busy)
        .args(["--cpu", "1", "sleep", "3"])
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while std::fs::read_dir(t.path().join("jobs")).map_or(true, |mut d| d.next().is_none()) {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
    }
    let mut b = admit(t.path())
        .env("ADMIT_LIVE", busy)
        .args(["--cpu", "2", "true"])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(1500));
    assert!(
        b.try_wait().unwrap().is_none(),
        "b must still be waiting while a runs"
    );
    a.wait().unwrap();
    let o = b.wait_with_output().unwrap();
    assert!(String::from_utf8_lossy(&o.stderr).contains("waiting"));
    assert_eq!(code(&o), 0);
}

#[test]
fn sigterm_is_forwarded_to_the_process_group() {
    let t = TempDir::new().unwrap();
    let (child, _out) = start_ready(
        t.path(),
        &[],
        "trap 'exit 7' TERM; echo ready; sleep 30 & wait",
    );
    kill(&child, "-TERM");
    let o = child.wait_with_output().unwrap();
    assert_eq!(code(&o), 7, "child saw TERM and exited 7");
}

#[test]
fn ctrl_c_sigint_is_forwarded_and_hup_too() {
    let t = TempDir::new().unwrap();
    let start = Instant::now();
    let (child, _out) = start_ready(
        t.path(),
        &[],
        "trap 'exit 9' INT; echo ready; sleep 30 & wait",
    );
    kill(&child, "-INT");
    assert_eq!(code(&child.wait_with_output().unwrap()), 9);
    let (child, _out) = start_ready(
        t.path(),
        &[],
        "trap 'exit 11' HUP; echo ready; sleep 30 & wait",
    );
    kill(&child, "-HUP");
    assert_eq!(code(&child.wait_with_output().unwrap()), 11);
    assert!(
        start.elapsed() < Duration::from_secs(10),
        "leftovers were not killed: {:?}",
        start.elapsed()
    );
}

fn job_files(state: &std::path::Path) -> usize {
    std::fs::read_dir(state.join("jobs"))
        .unwrap()
        .filter(|e| {
            e.as_ref()
                .is_ok_and(|e| e.path().extension().is_some_and(|x| x == "json"))
        })
        .count()
}

#[test]
fn signal_while_queued_removes_the_job_file() {
    let t = TempDir::new().unwrap();
    let (holder, _out) = start_ready(t.path(), &["--mem", "10G"], "echo ready; sleep 30");
    let mut waiter = admit(t.path())
        .args(["--mem", "10G", "true"])
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while job_files(t.path()) < 2 {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
    }
    kill(&waiter, "-TERM");
    assert_eq!(waiter.wait().unwrap().code(), Some(143));
    assert_eq!(job_files(t.path()), 1, "only the holder's file is left");
    kill(&holder, "-TERM");
    let _ = holder.wait_with_output();
}

#[test]
fn timeout_sends_term_then_exits_124() {
    let t = TempDir::new().unwrap();
    let start = Instant::now();
    let o = run(admit(t.path()).args([
        "--timeout",
        "1s",
        "sh",
        "-c",
        "trap 'exit 0' TERM; sleep 30 & wait",
    ]));
    assert_eq!(code(&o), 124, "{}", stderr(&o));
    assert!(
        start.elapsed() < Duration::from_secs(8),
        "TERM was enough, no grace wait"
    );
    assert!(stderr(&o).contains("TIMED OUT"), "{}", stderr(&o));
}

#[test]
fn timeout_escalates_to_sigkill_after_the_grace_period() {
    let t = TempDir::new().unwrap();
    let start = Instant::now();
    let o = run(admit(t.path()).env("ADMIT_KILL_GRACE_MS", "500").args([
        "--timeout",
        "1s",
        "sh",
        "-c",
        "trap '' TERM; while :; do sleep 1; done",
    ]));
    assert_eq!(code(&o), 124, "{}", stderr(&o));
    let took = start.elapsed();
    assert!(
        took >= Duration::from_millis(1400) && took < Duration::from_secs(10),
        "{took:?}"
    );
    assert!(stderr(&o).contains("TIMED OUT"));
}

#[test]
fn leftover_background_processes_are_killed_when_the_child_exits() {
    let t = TempDir::new().unwrap();
    let start = Instant::now();
    let o = run(admit(t.path()).args(["sh", "-c", "sleep 30 & exit 0"]));
    assert_eq!(code(&o), 0);
    assert!(
        start.elapsed() < Duration::from_secs(10),
        "{:?}",
        start.elapsed()
    );
}

#[test]
fn full_disk_exits_75_at_once() {
    let t = TempDir::new().unwrap();
    let start = Instant::now();
    let o = run(admit(t.path())
        .env(
            "ADMIT_LIVE",
            "load=0.1,mem_pct=10,disk_free=5G,nonheavy_cpu=0",
        )
        .args(["--disk", "20G", "true"]));
    assert_eq!(code(&o), 75, "{}", stderr(&o));
    assert!(
        stderr(&o).contains("disk is full") && stderr(&o).contains("Clean up and retry"),
        "{}",
        stderr(&o)
    );
    assert!(start.elapsed() < Duration::from_secs(5));
    assert!(
        std::fs::read_dir(t.path().join("jobs"))
            .unwrap()
            .next()
            .is_none(),
        "job file removed"
    );
}

#[test]
fn history_records_tree_peaks() {
    let t = TempDir::new().unwrap();
    let o = run(admit(t.path()).args(["sh", "-c", "sleep 1"]));
    assert_eq!(code(&o), 0);
    let history = std::fs::read_to_string(t.path().join("history.jsonl")).unwrap();
    assert!(
        history.contains("\"peak_tree_rss\":") && !history.contains("\"peak_tree_rss\":0,"),
        "{history}"
    );
    assert!(stderr(&o).contains("whole process tree"), "{}", stderr(&o));
}

#[cfg(target_os = "macos")]
#[test]
fn status_and_why_use_the_cores_recommended_by_macos() {
    use std::os::unix::fs::PermissionsExt;
    let total = std::thread::available_parallelism().unwrap().get();
    if total <= 2 {
        return;
    }
    let t = TempDir::new().unwrap();
    let tool = t.path().join("sysctl");
    std::fs::write(
        &tool,
        "#!/bin/sh\n[ \"$2\" = kern.sched_recommended_cores ] && echo 3\n",
    )
    .unwrap();
    std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
    let check = |args: &[&str]| {
        stdout_of(
            admit(t.path())
                .env("PATH", t.path())
                .env("ADMIT_CAPACITY", "mem=16G,vram=0,disk=100G")
                .env(
                    "ADMIT_LIVE",
                    "load=0,mem_pct=10,disk_free=90G,nonheavy_cpu=200",
                )
                .args(args),
        )
    };
    let limit = format!("2 of {total} cores");
    let status = check(&["status"]);
    assert!(
        status.contains(&limit) && status.contains("cpu 100% busy"),
        "{status}"
    );
    let why = check(&["why", "--force-cpu", "8", "true"]);
    assert!(
        why.contains(&limit) && why.contains("cpu pinned: 100%"),
        "{why}"
    );
    assert!(why.contains("clamped to the machine: 2 cores"), "{why}");
    let why = check(&["why", "true"]);
    assert!(
        why.contains("clamped to the machine: 2 cores"),
        "a default ask is the whole machine, then clamped, as in a real run: {why}"
    );
}

/// A Mac whose recommended cores the test changes while jobs wait and run. The jobs run `helper_wait`.
#[cfg(target_os = "macos")]
struct LimitedMac {
    dir: TempDir,
    total: u32,
}

#[cfg(target_os = "macos")]
impl LimitedMac {
    /// Limited to 2 cores; `None` on a machine too small for a limit.
    fn new() -> Option<Self> {
        use std::os::unix::fs::PermissionsExt;
        let total = u32::try_from(std::thread::available_parallelism().unwrap().get()).unwrap();
        if !(3..=64).contains(&total) {
            return None;
        }
        let dir = TempDir::new().unwrap();
        let tool = dir.path().join("sysctl");
        std::fs::write(
            &tool,
            "#!/bin/sh\n[ \"$2\" = kern.sched_recommended_cores ] && read -r m < \"$0.mask\" && echo \"$m\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mac = Self { dir, total };
        mac.recommend(0b11);
        Some(mac)
    }

    fn recommend(&self, mask: u64) {
        std::fs::write(self.dir.path().join("sysctl.mask"), format!("{mask}\n")).unwrap();
    }

    fn lift_limit(&self) {
        self.recommend(u64::MAX >> (64 - self.total));
    }

    fn state(&self) -> std::path::PathBuf {
        self.dir.path().join("state")
    }

    /// `busy` is what other programs use, in hundredths of a core.
    fn admit(&self, busy: u32) -> Command {
        let mut c = admit(&self.state());
        c.env(
            "PATH",
            format!("{}:/usr/bin:/bin", self.dir.path().display()),
        )
        .env("ADMIT_CAPACITY", "mem=16G,vram=0,disk=100G")
        .env(
            "ADMIT_LIVE",
            format!("load=0,mem_pct=10,disk_free=90G,nonheavy_cpu={busy}"),
        );
        c
    }

    fn spawn_job(&self, busy: u32) -> Child {
        self.admit(busy)
            .arg(std::env::current_exe().unwrap())
            .args(WAIT)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    }

    fn job_file(&self) -> Option<serde_json::Value> {
        let file = std::fs::read_dir(self.state().join("jobs"))
            .ok()?
            .map(|e| e.unwrap().path())
            .find(|p| p.extension().is_some_and(|x| x == "json"))?;
        serde_json::from_str(&std::fs::read_to_string(file).ok()?).ok()
    }

    /// The cores of the one running job, as `admit status` shows them.
    fn running_cores(&self) -> Option<u32> {
        let status = stdout_of(self.admit(0).arg("status"));
        let row = status.lines().find(|l| l.starts_with("running"))?;
        row.split_whitespace().nth(2)?.parse().ok()
    }

    fn reserved_at_start(&self) -> u64 {
        let events = event_lines(&self.state());
        let started = events.iter().find(|l| l["event"] == "started").unwrap();
        started["reserved_cpu"].as_u64().unwrap()
    }
}

#[cfg(target_os = "macos")]
#[test]
fn a_waiting_job_reserves_more_once_macos_lifts_the_core_limit() {
    let Some(mac) = LimitedMac::new() else { return };
    // 2 busy cores pin a machine limited to 2, and leave room on the whole one.
    let mut job = mac.spawn_job(200);
    let deadline = Instant::now() + Duration::from_secs(60);
    let waiting = loop {
        if let Some(j) = mac.job_file().filter(|j| j["blocked_by"].is_string()) {
            break j;
        }
        assert!(Instant::now() < deadline, "the job waits");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(waiting["state"], "queued");
    assert_eq!(waiting["weights"]["cpu"], 2, "{waiting}");
    mac.lift_limit();
    let out = until_ready(&mut job);
    assert_eq!(mac.reserved_at_start(), u64::from(mac.total));
    assert_eq!(mac.running_cores(), Some(mac.total));
    finish(job, out);
}

#[cfg(target_os = "macos")]
#[test]
fn a_job_started_under_a_core_limit_counts_in_full_once_it_lifts() {
    let Some(mac) = LimitedMac::new() else { return };
    let mut job = mac.spawn_job(0);
    let out = until_ready(&mut job);
    assert_eq!(mac.reserved_at_start(), 2);
    assert_eq!(mac.running_cores(), Some(2));
    // Make a sample due now. The job's own sampler may take it first; both must clamp.
    std::fs::write(mac.state().join("last_sample"), "0").unwrap();
    stdout_of(mac.admit(0).arg("sample"));
    let sample = raw_samples(&mac.state()).pop().unwrap();
    assert_eq!(
        (sample["run"].as_u64(), sample["rsv_cpu"].as_u64()),
        (Some(1), Some(2)),
        "{sample}"
    );
    mac.lift_limit();
    assert_eq!(mac.running_cores(), Some(mac.total));
    finish(job, out);
}

#[test]
fn status_lists_running_jobs() {
    let t = TempDir::new().unwrap();
    let (holder, _out) = start_ready(t.path(), &["--cpu", "2"], "echo ready; sleep 30");
    let o = run(admit(t.path()).arg("status"));
    assert_eq!(code(&o), 0, "{}", stderr(&o));
    let text = String::from_utf8_lossy(&o.stdout);
    assert!(
        text.contains("running") && text.contains("sleep 30") && text.contains("capacity"),
        "{text}"
    );
    kill(&holder, "-TERM");
    let _ = holder.wait_with_output();
}

#[test]
fn runs_under_a_pty_and_passes_the_exit_code() {
    if Command::new("script").arg("--help").output().is_err() {
        return;
    }
    let t = TempDir::new().unwrap();
    let admit_bin = env!("CARGO_BIN_EXE_admit");
    let inner = "echo on-a-tty; test -t 0 && echo stdin-is-tty; exit 5";
    let mut c = if cfg!(target_os = "macos") {
        let mut c = Command::new("script");
        c.args(["-q", "/dev/null", admit_bin, "sh", "-c", inner]);
        c
    } else {
        let mut c = Command::new("script");
        c.args(["-qec", &format!("{admit_bin} sh -c '{inner}'"), "/dev/null"]);
        c
    };
    c.env("ADMIT_STATE_DIR", t.path())
        .env("ADMIT_CAPACITY", "cpu=8,mem=16G,vram=0,disk=100G")
        .env(
            "ADMIT_LIVE",
            "load=0.1,mem_pct=10,disk_free=90G,nonheavy_cpu=0,nonheavy_mem=0,nonheavy_vram=0",
        )
        .env_remove("ADMIT_JOB")
        .stdin(Stdio::null());
    let o = c.output().unwrap();
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(
        out.contains("on-a-tty") && out.contains("stdin-is-tty"),
        "{out}"
    );
    assert_eq!(code(&o), 5, "{out}");
}

#[test]
fn stopped_waiting_head_wakes_the_follower_at_once() {
    let t = TempDir::new().unwrap();
    let (holder, _out) = start_ready(
        t.path(),
        &["--cpu", "6", "--mem", "1G"],
        "echo ready; sleep 60",
    );
    let spawn = |extra: &[&str]| {
        admit(t.path())
            .args(extra)
            .args(["true"])
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let mut head = spawn(&["--cpu", "2", "--mem", "1G"]);
    let mut head_err = BufReader::new(head.stderr.take().unwrap());
    let mut line = String::new();
    head_err.read_line(&mut line).unwrap();
    assert!(line.contains("waiting"), "{line}");
    let mut follower = spawn(&["--cpu", "1", "--mem", "1G"]);
    let mut follower_err = BufReader::new(follower.stderr.take().unwrap());
    line.clear();
    follower_err.read_line(&mut line).unwrap();
    assert!(line.contains("waiting"), "{line}");
    let start = Instant::now();
    kill(&head, "-TSTP");
    let status = follower.wait().unwrap();
    let elapsed = start.elapsed();
    let mut rest = String::new();
    let _ = follower_err.read_to_string(&mut rest);
    assert!(status.success(), "{line}{rest}");
    assert!(
        elapsed < Duration::from_secs(10),
        "follower stalled for {elapsed:?}: {line}{rest}"
    );
    kill(&head, "-CONT");
    kill(&head, "-TERM");
    let _ = head.wait();
    kill(&holder, "-TERM");
    let _ = holder.wait_with_output();
}

fn event_lines(state: &Path) -> Vec<serde_json::Value> {
    let mut lines = Vec::new();
    for e in std::fs::read_dir(state).unwrap().map(Result::unwrap) {
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with("history-")
            && Path::new(&name).extension().is_some_and(|x| x == "jsonl")
        {
            lines.extend(
                std::fs::read_to_string(e.path())
                    .unwrap()
                    .lines()
                    .map(|l| serde_json::from_str(l).unwrap()),
            );
        }
    }
    lines
}

#[test]
fn status_flag_is_an_alias_of_status() {
    let t = TempDir::new().unwrap();
    let a = run(admit(t.path()).arg("status"));
    let b = run(admit(t.path()).arg("--status"));
    assert_eq!(code(&b), 0, "{}", stderr(&b));
    assert!(String::from_utf8_lossy(&b.stdout).starts_with("capacity"));
    assert_eq!(code(&a), 0);
}

fn raw_samples(state: &Path) -> Vec<serde_json::Value> {
    let Ok(rd) = std::fs::read_dir(state.join("raw")) else {
        return Vec::new();
    };
    let mut files: Vec<_> = rd.map(|e| e.unwrap().path()).collect();
    files.sort();
    files
        .iter()
        .flat_map(|p| {
            std::fs::read_to_string(p)
                .unwrap()
                .lines()
                .map(|l| serde_json::from_str(l).unwrap())
                .collect::<Vec<serde_json::Value>>()
        })
        .collect()
}

#[test]
fn sample_writes_an_idle_sample_once_per_30_seconds_and_service_needs_an_action() {
    let t = TempDir::new().unwrap();
    let o = run(admit(t.path()).arg("sample"));
    assert_eq!(code(&o), 0, "{}", stderr(&o));
    let first = raw_samples(t.path());
    assert_eq!(first.len(), 1, "an idle machine is sampled too");
    assert_eq!(
        (first[0]["run"].as_u64(), first[0]["wait"].as_u64()),
        (Some(0), Some(0))
    );
    assert!(first[0]["t"].is_i64() && first[0]["cpu"].is_u64() && first[0]["used_mb"].is_u64());
    let o = run(admit(t.path()).arg("sample"));
    assert_eq!(code(&o), 0);
    assert_eq!(raw_samples(t.path()).len(), 1, "never twice within 30 s");
    let o = run(admit(t.path()).args(["service", "restart"]));
    assert_eq!(code(&o), 2, "{}", stderr(&o));
}

#[test]
fn events_and_a_sample_are_recorded_and_history_reads_them() {
    let t = TempDir::new().unwrap();

    let o = run(admit(t.path()).args(["sh", "-c", "sleep 1.5; exit 3"]));
    assert_eq!(code(&o), 3);
    let lines = event_lines(t.path());
    let of = |k: &str| lines.iter().filter(|l| l["event"] == k).collect::<Vec<_>>();
    let (queued, started, finished) = (of("queued"), of("started"), of("finished"));
    assert_eq!(
        (queued.len(), started.len(), finished.len()),
        (1, 1, 1),
        "{lines:?}"
    );
    assert_eq!(queued[0]["id"], finished[0]["id"]);
    assert_eq!(queued[0]["command"], "sh -c");
    assert!(
        queued[0]["cwd"].is_string()
            && queued[0]["pid"].is_u64()
            && queued[0]["cpu"].is_u64()
            && queued[0]["mem"].is_u64()
    );
    assert!(started[0]["wait_ms"].is_u64() && started[0]["reasons"].is_array());
    assert_eq!(finished[0]["exit"], 3);
    assert!(
        finished[0]["wall_ms"].as_u64().unwrap() >= 1400
            && finished[0]["cpu_ms"].is_u64()
            && finished[0]["peak_rss"].is_u64()
    );
    assert_eq!(
        started[0]["reserved_cpu"].as_u64(),
        queued[0]["cpu"].as_u64(),
        "the started event carries what the job reserved"
    );
    assert!(
        started[0]["reserved_mem"].as_u64() >= queued[0]["mem"].as_u64(),
        "a cold job reserves more than its ask on a big machine"
    );
    assert_eq!(started[0]["pool"], "cold");
    assert!(
        !raw_samples(t.path()).is_empty(),
        "a job that runs for a while is sampled"
    );
    let o = run(admit(t.path()).args(["history", "--since", "1h"]));
    assert_eq!(code(&o), 0, "{}", stderr(&o));
    let text = String::from_utf8_lossy(&o.stdout).into_owned();
    assert!(
        text.contains("jobs 1,")
            && text.contains("idle while waiting")
            && text.contains("cpu-hours"),
        "{text}"
    );
    let html = t.path().join("h.html");
    let o = run(admit(t.path()).args(["history", "--html"]).arg(&html));
    assert_eq!(code(&o), 0);
    assert!(
        String::from_utf8_lossy(&o.stdout)
            .trim()
            .ends_with("h.html")
    );
    let page = std::fs::read_to_string(&html).unwrap();
    assert!(
        page.contains("<svg") && !page.contains("<script") && !page.contains("http"),
        "no external anything"
    );
}

#[test]
fn a_waiter_records_why_it_waited() {
    let t = TempDir::new().unwrap();
    let mut first = admit(t.path());
    first.env(
        "ADMIT_LIVE",
        "load=0.1,mem_pct=10,disk_free=90G,nonheavy_cpu=700,nonheavy_mem=0,nonheavy_vram=0",
    );
    let mut a = first
        .args(["--cpu", "1", "sleep", "2"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(500));
    let mut second = admit(t.path());
    second.env(
        "ADMIT_LIVE",
        "load=0.1,mem_pct=10,disk_free=90G,nonheavy_cpu=700,nonheavy_mem=0,nonheavy_vram=0",
    );
    let o = run(second.args(["--cpu", "1", "true"]));
    assert_eq!(code(&o), 0, "{}", stderr(&o));
    a.wait().unwrap();
    let lines = event_lines(t.path());
    let waited: Vec<_> = lines
        .iter()
        .filter(|l| l["event"] == "started" && l["wait_ms"].as_u64().unwrap() > 500)
        .collect();
    assert_eq!(waited.len(), 1, "{lines:?}");
    assert!(
        !waited[0]["reasons"].as_array().unwrap().is_empty(),
        "{waited:?}"
    );
}

fn seed_history(state: &Path, cmd: &[&str], cwd: &Path, n: usize, rss: u64, centi: u64) {
    std::fs::create_dir_all(state).unwrap();
    let mut text = std::fs::read_to_string(state.join("history.jsonl")).unwrap_or_default();
    for i in 0..n {
        let line = serde_json::json!({
            "ts": format!("2026-11-{:02}T12:00:00Z", 1 + i % 27),
            "cmd": cmd,
            "cwd": cwd.to_string_lossy(),
            "requested": {"cpu": 1, "mem": 0, "vram": 0, "disk": 0},
            "measured": {"queued_ms": 0, "run_ms": 60_000, "cpu_user_ms": 0, "cpu_sys_ms": 0, "centi_cores": centi, "peak_rss": rss, "peak_tree_rss": rss, "peak_centi_cores": centi, "blocks_in": 0, "blocks_out": 0, "net_in": 0, "net_out": 0, "timed_out": false},
            "exit_code": 0,
            "v": 1,
        });
        text.push_str(&line.to_string());
        text.push('\n');
    }
    std::fs::write(state.join("history.jsonl"), text).unwrap();
}

fn last_history_entry(state: &Path) -> serde_json::Value {
    let text = std::fs::read_to_string(state.join("history.jsonl")).unwrap();
    serde_json::from_str(text.lines().last().unwrap()).unwrap()
}

#[test]
fn a_bad_hint_converges_to_the_measured_peak() {
    let t = TempDir::new().unwrap();
    let cwd = TempDir::new().unwrap();
    let cwd_path = cwd.path().canonicalize().unwrap();
    let ask = |t: &Path| {
        let mut c = admit(t);
        c.current_dir(&cwd_path)
            .args(["--mem", "12G", "--cpu", "8", "true"]);
        let o = run(&mut c);
        assert_eq!(code(&o), 0, "{}", stderr(&o));
        last_history_entry(t)["requested"].clone()
    };
    let first = ask(t.path());
    assert_eq!(first["mem"], 12u64 << 30);
    assert_eq!(first["cpu"], 8);
    for _ in 0..11 {
        ask(t.path());
    }
    let last = ask(t.path());
    assert!(
        last["mem"].as_u64().unwrap() <= 1 << 30,
        "the ask converged to the measured peak: {last}"
    );
    assert_eq!(last["cpu"], 1);
}

#[test]
fn force_mem_reserves_exactly_that_logs_it_and_warns_when_far_from_the_peak() {
    let t = TempDir::new().unwrap();
    let cwd = TempDir::new().unwrap();
    let cwd_path = cwd.path().canonicalize().unwrap();
    seed_history(t.path(), &["true"], &cwd_path, 5, 1 << 30, 100);
    let mut c = admit(t.path());
    c.current_dir(&cwd_path).args(["--force-mem", "4G", "true"]);
    let o = run(&mut c);
    assert_eq!(code(&o), 0, "{}", stderr(&o));
    let err = stderr(&o);
    assert!(err.contains("forcing mem to 4.0G"), "{err}");
    assert!(
        err.contains("warning: --force-mem 4.0G is more than 2x"),
        "{err}"
    );
    let entry = last_history_entry(t.path());
    assert_eq!(
        entry["requested"]["mem"],
        4u64 << 30,
        "exactly the forced value"
    );
    assert_eq!(entry["forced"], serde_json::json!(["mem"]));
    let mut c = admit(t.path());
    c.current_dir(&cwd_path).args(["--force-mem", "2G", "true"]);
    let o = run(&mut c);
    assert!(stderr(&o).contains("forcing mem to 2.0G"));
    assert!(!stderr(&o).contains("warning"), "{}", stderr(&o));
}

#[test]
fn why_explains_each_source_and_changes_nothing() {
    let t = TempDir::new().unwrap();
    let cwd = TempDir::new().unwrap();
    let cwd_path = cwd.path().canonicalize().unwrap();
    let why = |args: &[&str]| {
        let mut c = admit(t.path());
        c.current_dir(&cwd_path).arg("why").args(args);
        let o = run(&mut c);
        assert_eq!(code(&o), 0, "{}", stderr(&o));
        String::from_utf8_lossy(&o.stdout).into_owned()
    };
    let out = why(&["make", "test"]);
    assert!(out.contains("cold default (0 runs)"), "{out}");
    assert!(out.contains("admission now: fits now"), "{out}");
    assert!(!t.path().join("jobs").exists(), "why created the jobs dir");
    assert!(!t.path().join("history.jsonl").exists());
    seed_history(t.path(), &["make", "test"], &cwd_path, 3, 2 << 30, 300);
    let out = why(&["--cpu", "2", "make", "test"]);
    assert!(
        out.contains("learned: same command, same cwd (3 runs)"),
        "{out}"
    );
    assert!(out.contains("hint 2 cores counts as one more run"), "{out}");
    let out = why(&["--force-mem", "1G", "make", "test"]);
    assert!(out.contains("mem   1.0G       forced"), "{out}");
    let out = why(&["--disk", "5G", "make", "test"]);
    assert!(out.contains("disk  5.0G       hint"), "{out}");
    let before = std::fs::read(t.path().join("history.jsonl")).unwrap();
    why(&["--mem", "1G", "make", "test"]);
    assert_eq!(
        std::fs::read(t.path().join("history.jsonl")).unwrap(),
        before
    );
    assert!(!t.path().join("jobs").exists());
    assert!(
        !std::fs::read_dir(t.path()).unwrap().any(|e| e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("history-")),
        "why wrote the event log"
    );
}

#[test]
fn report_json_on_an_empty_state_dir_says_nothing_is_covered() {
    let t = TempDir::new().unwrap();
    for since in ["1h", "7d", "1y"] {
        let o = run(admit(t.path()).args(["report", "--since", since, "--json"]));
        assert_eq!(code(&o), 0, "{}", stderr(&o));
        let v: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
        assert_eq!(v["schema"], "admit.report/1");
        assert_eq!(v["coverage"]["sample_pct"], 0);
    }
    let o = run(admit(t.path()).args(["report"]));
    assert!(String::from_utf8_lossy(&o.stdout).contains("no machine samples"));
}

#[test]
fn a_command_with_new_flag_values_learns_from_its_shape() {
    use std::os::unix::fs::PermissionsExt;
    let t = TempDir::new().unwrap();
    let work = TempDir::new().unwrap();
    std::fs::create_dir(work.path().join(".git")).unwrap();
    let tool = work.path().join("tool");
    std::fs::write(&tool, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
    for value in ["one", "two", "three", "four"] {
        let o = run(admit(t.path())
            .current_dir(work.path())
            .args(["./tool", "--only", value, "run"]));
        assert_eq!(code(&o), 0, "{}", stderr(&o));
    }
    let lines = event_lines(t.path());
    let started: Vec<_> = lines.iter().filter(|l| l["event"] == "started").collect();
    let pools: Vec<_> = started
        .iter()
        .map(|l| l["pool"].as_str().unwrap())
        .collect();
    assert_eq!(pools, ["cold", "cold", "cold", "shape"]);
    // A small tree: the learned ask is small, the job still starts with a bigger reserve.
    assert_eq!(started[3]["mem"].as_u64(), Some(128 << 20));
    assert!(started[3]["reserved_mem"].as_u64() > Some(1 << 30));
}

const DAEMON_MB: u64 = 96;
const MB: u64 = 1 << 20;

/// Not a test: a small daemon, which `helper_launcher` starts from a copy of this binary. It ends by itself after two
/// minutes if its test could not stop it.
#[test]
#[ignore = "helper process of the daemon tests"]
fn helper_daemon() {
    let size = usize::try_from(DAEMON_MB * MB).unwrap();
    let mut held: Vec<u8> = (0..size).map(|i| u8::try_from(i % 251).unwrap()).collect();
    let mut out = std::io::stdout();
    writeln!(out, "\ndaemon {}", std::process::id()).unwrap();
    out.flush().unwrap();
    // Use every page all the time: memory that nobody touches gets compressed on a busy machine and then counts for less.
    let end = Instant::now() + Duration::from_secs(120);
    while Instant::now() < end {
        for page in held.iter_mut().step_by(4096) {
            *page = page.wrapping_add(1);
        }
        std::hint::black_box(&held);
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Not a test: starts `helper_daemon` in its own process group, as Gradle does, and leaves it behind.
/// `HELPER_CLEAR_ENV` starts it with an empty environment.
#[test]
#[ignore = "helper process of the daemon tests"]
#[expect(
    clippy::zombie_processes,
    reason = "leaving the child behind is the point; init reaps it"
)]
fn helper_launcher() {
    let mut c = Command::new(std::env::current_exe().unwrap());
    if std::env::var_os("HELPER_CLEAR_ENV").is_some() {
        c.env_clear();
    }
    let mut child = c
        .args(["--ignored", "--exact", "helper_daemon", "--nocapture"])
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let pid = BufReader::new(child.stdout.take().unwrap())
        .lines()
        .map_while(Result::ok)
        .find_map(|l| l.strip_prefix("daemon ").map(str::to_owned))
        .expect("the daemon started");
    std::fs::write(std::env::var_os("HELPER_PID_FILE").unwrap(), pid).unwrap();
    // Long enough for admit to sample it as part of the job's tree.
    std::thread::sleep(Duration::from_millis(1500));
}

/// The daemon a test started. Dropping it stops that one process.
struct Daemon(String);

impl Daemon {
    fn signal(&self, sig: &str) -> bool {
        Command::new("kill")
            .args([sig, &self.0])
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success()
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        self.signal("-KILL");
    }
}

/// Run a job that starts a daemon and ends. Its program is a copy of this binary called `name`, which each test must
/// choose for itself: a family is found on the whole machine.
fn job_with_daemon(
    name: &str,
    dir: &Path,
    state: &Path,
    clear_env: bool,
) -> (Daemon, serde_json::Value) {
    let tool = dir.join(name);
    std::fs::copy(std::env::current_exe().unwrap(), &tool).unwrap();
    let pid_file = dir.join("pid");
    let mut c = admit(state);
    c.current_dir(dir)
        .env("HELPER_PID_FILE", &pid_file)
        .env("ADMIT_TEST_CANARY", "canary-5f1c")
        .arg(&tool)
        .args(["--ignored", "--exact", "helper_launcher"]);
    if clear_env {
        c.env("HELPER_CLEAR_ENV", "1");
    }
    let o = run(&mut c);
    let daemon = Daemon(std::fs::read_to_string(&pid_file).unwrap());
    assert_eq!(code(&o), 0, "{}", stderr(&o));
    (daemon, last_history_entry(state)["measured"].clone())
}

fn stdout_of(c: &mut Command) -> String {
    let o = run(c);
    assert_eq!(code(&o), 0, "{}", stderr(&o));
    String::from_utf8_lossy(&o.stdout).into_owned()
}

/// Every file under `dir`, read as text.
fn all_text(dir: &Path) -> String {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .map(|p| {
            if p.is_dir() {
                all_text(&p)
            } else {
                String::from_utf8_lossy(&std::fs::read(&p).unwrap()).into_owned()
            }
        })
        .collect()
}

#[test]
fn a_daemon_is_tied_to_the_job_that_started_it_and_then_to_its_family() {
    let t = TempDir::new().unwrap();
    let dir = t.path().canonicalize().unwrap();
    let state = dir.join("state");
    let (daemon, first) = job_with_daemon("tiedw", &dir, &state, false);
    // The jobs themselves hold a few MB, the daemon 96: half tells them apart whatever the machine does.
    let at_least = DAEMON_MB * MB / 2;
    let get = |m: &serde_json::Value, k: &str| m[k].as_u64().unwrap();
    assert!(get(&first, "peak_tree_rss") >= at_least, "{first}");
    assert!(get(&first, "left_mem") >= at_least, "{first}");
    assert!(get(&first, "left_at_peak_mem") >= at_least, "{first}");
    assert_eq!(get(&first, "peak_daemon_mem"), 0, "{first}");
    assert!(daemon.signal("-0"), "admit left the daemon alone");

    let out = stdout_of(admit(&state).arg("status"));
    // Its own line may be missing here, because the list is the machine's five largest. The unit test
    // `a_left_process_is_listed_with_the_family_of_its_ended_job` looks at all of them.
    assert!(
        out.contains("still running after their jobs ended"),
        "{out}"
    );

    // The next job of the family finds it: recorded apart, never as that job's own memory.
    let tool = dir.join("tiedw");
    let mut c = admit(&state);
    c.current_dir(&dir)
        .arg(&tool)
        .args(["--ignored", "--exact", "helper_nap"]);
    let o = run(&mut c);
    assert_eq!(code(&o), 0, "{}", stderr(&o));
    let second = last_history_entry(&state)["measured"].clone();
    assert!(get(&second, "peak_daemon_mem") >= at_least, "{second}");
    assert!(get(&second, "peak_tree_rss") < at_least, "{second}");
    assert_eq!(get(&second, "left_mem"), 0, "{second}");

    // A job of another program does not take it for its own.
    let other_tool = dir.join("otherw");
    std::fs::copy(&tool, &other_tool).unwrap();
    let mut c = admit(&state);
    c.arg(&other_tool)
        .args(["--ignored", "--exact", "helper_nap"]);
    assert_eq!(code(&run(&mut c)), 0);
    let other = last_history_entry(&state)["measured"].clone();
    assert_eq!(get(&other, "peak_daemon_mem"), 0, "{other}");
    assert!(daemon.signal("-0"), "admit left the daemon alone");

    assert!(
        !all_text(&state).contains("canary-5f1c"),
        "a value from an environment was stored"
    );
}

/// Not a test: a job that does nothing for long enough to be sampled.
#[test]
#[ignore = "helper process of the daemon tests"]
fn helper_nap() {
    std::thread::sleep(Duration::from_millis(1500));
}

#[test]
fn a_daemon_with_a_cleared_environment_stays_outside() {
    let t = TempDir::new().unwrap();
    let dir = t.path().canonicalize().unwrap();
    let state = dir.join("state");
    let (daemon, first) = job_with_daemon("clearw", &dir, &state, true);
    assert!(daemon.signal("-0"));
    assert_eq!(first["left_mem"].as_u64(), Some(0), "{first}");
    let mut c = admit(&state);
    c.arg(dir.join("clearw"))
        .args(["--ignored", "--exact", "helper_nap"]);
    assert_eq!(code(&run(&mut c)), 0);
    let second = last_history_entry(&state)["measured"].clone();
    assert_eq!(second["peak_daemon_mem"].as_u64(), Some(0), "{second}");
    assert!(daemon.signal("-0"));
}

/// Replace the history with five runs of `cmd` that used 200M and left a daemon of `LEARNED_MB`: more than a test's daemon
/// ever holds, so what is left to ask for depends on that one's size.
fn learn_a_daemon(state: &Path, dir: &Path, cmd: &[&str]) {
    let path = state.join("history.jsonl");
    std::fs::remove_file(&path).unwrap();
    seed_history(state, cmd, dir, 5, 200 * MB, 100);
    let text = std::fs::read_to_string(&path).unwrap().replace(
        "\"timed_out\"",
        &format!("\"left_mem\":{},\"timed_out\"", LEARNED_MB * MB),
    );
    std::fs::write(&path, text).unwrap();
}

const LEARNED_MB: u64 = 64;

/// Not a test: a job that says it runs, then runs until its input ends.
#[test]
#[ignore = "helper process of the daemon tests"]
fn helper_wait() {
    println!("\nready");
    std::io::stdout().flush().unwrap();
    std::io::stdin().read_to_end(&mut Vec::new()).unwrap();
}

const WAIT: [&str; 4] = ["--ignored", "--exact", "helper_wait", "--nocapture"];

/// Start a job that runs until the returned child's input is closed.
fn waiting_job(state: &Path, dir: &Path, tool: &str) -> Child {
    admit(state)
        .current_dir(dir)
        .arg(tool)
        .args(WAIT)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

/// Returns the job's output, which must stay open until the job ends.
fn until_ready(child: &mut Child) -> BufReader<std::process::ChildStdout> {
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let ready = out
        .by_ref()
        .lines()
        .map_while(Result::ok)
        .any(|l| l == "ready");
    assert!(ready, "the job started");
    out
}

fn finish(mut child: Child, mut out: impl Read) {
    drop(child.stdin.take());
    out.read_to_end(&mut Vec::new()).unwrap();
    assert!(child.wait().unwrap().success());
}

#[test]
fn a_daemon_that_another_job_may_use_stays_in_the_ask() {
    let t = TempDir::new().unwrap();
    let dir = t.path().canonicalize().unwrap();
    let state = dir.join("state");
    let (_daemon, _) = job_with_daemon("busyw", &dir, &state, false);
    let tool = dir.join("busyw");
    let tool = tool.to_str().unwrap();
    let cmd: Vec<&str> = std::iter::once(tool).chain(WAIT).collect();
    learn_a_daemon(&state, &dir, &cmd);
    let why = || {
        stdout_of(
            admit(&state)
                .current_dir(&dir)
                .args(["why", tool])
                .args(WAIT),
        )
    };
    let free = why();
    assert!(free.contains("mem   200.0M"), "{free}");
    let mut job = waiting_job(&state, &dir, tool);
    let out = until_ready(&mut job);
    let busy = why();
    assert!(busy.contains("mem   264.0M"), "{busy}");
    assert!(
        busy.contains("another busyw job is running or waiting"),
        "{busy}"
    );
    finish(job, out);
    let free = why();
    assert!(free.contains("mem   200.0M"), "{free}");
}

#[test]
fn two_jobs_that_arrive_together_do_not_both_count_on_one_daemon() {
    let t = TempDir::new().unwrap();
    let dir = t.path().canonicalize().unwrap();
    let state = dir.join("state");
    let (_daemon, _) = job_with_daemon("pairw", &dir, &state, false);
    let tool = dir.join("pairw");
    let tool = tool.to_str().unwrap();
    let cmd: Vec<&str> = std::iter::once(tool).chain(WAIT).collect();
    learn_a_daemon(&state, &dir, &cmd);
    let mut jobs = [(); 2].map(|()| waiting_job(&state, &dir, tool));
    let outs = jobs.each_mut().map(until_ready);
    let mut asks: Vec<u64> = std::fs::read_dir(state.join("jobs"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "json"))
        .map(|p| serde_json::from_slice::<serde_json::Value>(&std::fs::read(p).unwrap()).unwrap())
        .map(|j| j["weights"]["mem"].as_u64().unwrap() / MB)
        .collect();
    asks.sort_unstable();
    for (job, out) in jobs.into_iter().zip(outs) {
        finish(job, out);
    }
    // Both ask for a daemon if the younger one starts first: the older one then finds it running.
    assert!(asks == [200, 264] || asks == [264, 264], "{asks:?}");
}

#[test]
fn why_asks_for_the_daemon_only_when_none_is_alive() {
    let t = TempDir::new().unwrap();
    let dir = t.path().canonicalize().unwrap();
    let state = dir.join("state");
    let (daemon, _) = job_with_daemon("whyw", &dir, &state, false);
    let tool = dir.join("whyw");
    let tool = tool.to_str().unwrap();
    learn_a_daemon(&state, &dir, &[tool, "build"]);
    let why = || stdout_of(admit(&state).current_dir(&dir).args(["why", tool, "build"]));
    let warm = why();
    assert!(warm.contains("mem   200.0M"), "{warm}");
    assert!(warm.contains("whyw jobs left one running"), "{warm}");
    drop(daemon);
    let cold = why();
    assert!(cold.contains("mem   264.0M"), "{cold}");
    assert!(
        cold.contains("own processes 200.0M + daemon 64.0M (p90 of the last 5 runs with one)"),
        "{cold}"
    );
}
