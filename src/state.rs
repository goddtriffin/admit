use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use nix::fcntl::{Flock, FlockArg};
use nix::sys::signal::kill;
use nix::unistd::Pid;

use crate::error::Error;
use crate::job::{Job, START_UNKNOWN};
use crate::machine::{ProcessProbe, process_probe};

/// Reads the environment variable `name`. Empty counts as unset.
#[must_use]
pub fn env_var(name: &str) -> Option<std::ffi::OsString> {
    std::env::var_os(name).filter(|v| !v.is_empty())
}

#[derive(Debug, Clone)]
pub struct StateDir {
    base: PathBuf,
}

impl StateDir {
    pub fn from_env() -> Result<Self, Error> {
        if let Some(dir) = env_var("ADMIT_STATE_DIR") {
            return Ok(Self { base: dir.into() });
        }
        let home =
            std::env::var_os("HOME").ok_or_else(|| Error::Usage("HOME is not set".into()))?;
        Ok(Self {
            base: PathBuf::from(home).join(".local/state/admit"),
        })
    }

    #[cfg(test)]
    #[must_use]
    pub const fn at(base: PathBuf) -> Self {
        Self { base }
    }

    #[must_use]
    pub fn jobs_dir(&self) -> PathBuf {
        self.base.join("jobs")
    }

    #[must_use]
    pub fn base(&self) -> &Path {
        &self.base
    }

    #[must_use]
    pub fn last_sample_ms(&self) -> i64 {
        fs::read_to_string(self.base.join("last_sample"))
            .ok()
            .and_then(|t| t.trim().parse().ok())
            .unwrap_or(0)
    }

    pub fn set_last_sample_ms(&self, ms: i64) {
        let _ = fs::write(self.base.join("last_sample"), ms.to_string());
    }

    #[must_use]
    pub fn busy_readings(&self) -> Vec<(i64, u64)> {
        let text = fs::read_to_string(self.base.join("busy")).unwrap_or_default();
        text.lines()
            .filter_map(|l| {
                let (ts, pct) = l.split_once(' ')?;
                Some((ts.parse().ok()?, pct.parse().ok()?))
            })
            .collect()
    }

    pub fn push_busy(&self, now_ms: i64, pct: u64, keep_ms: i64) {
        let mut all = self.busy_readings();
        all.push((now_ms, pct));
        all.retain(|(ts, _)| *ts <= now_ms && now_ms - *ts <= keep_ms);
        all.sort_unstable();
        let text = all
            .iter()
            .map(|(ts, pct)| format!("{ts} {pct}"))
            .collect::<Vec<_>>()
            .join("\n");
        let tmp = self.base.join(".busy.tmp");
        if fs::write(&tmp, text).is_ok() {
            let _ = fs::rename(tmp, self.base.join("busy"));
        }
    }

    #[must_use]
    pub fn history_path(&self) -> PathBuf {
        self.base.join("history.jsonl")
    }

    pub fn ensure(&self) -> Result<(), Error> {
        fs::create_dir_all(self.jobs_dir())?;
        Ok(())
    }

    pub fn lock(&self) -> Result<Flock<File>, Error> {
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.base.join("lock"))?;
        Flock::lock(file, FlockArg::LockExclusive).map_err(|(_, e)| Error::Sys(e))
    }

    pub fn write_job(&self, job: &Job) -> Result<(), Error> {
        let dir = self.jobs_dir();
        let tmp = dir.join(format!(".{}.tmp", job.id));
        let mut f = File::create(&tmp)?;
        f.write_all(&serde_json::to_vec_pretty(job)?)?;
        fs::rename(tmp, dir.join(format!("{}.json", job.id)))?;
        Ok(())
    }

    pub fn remove_job(&self, id: &str) {
        let _ = fs::remove_file(self.jobs_dir().join(format!("{id}.json")));
        let _ = fs::remove_file(self.job_lock_path(id));
    }

    fn job_lock_path(&self, id: &str) -> PathBuf {
        self.jobs_dir().join(format!("{id}.lock"))
    }

    pub fn hold_job_lock(&self, id: &str) -> Result<Flock<File>, Error> {
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.job_lock_path(id))?;
        Flock::lock(file, FlockArg::LockExclusiveNonblock).map_err(|(_, e)| Error::Sys(e))
    }

    #[must_use]
    pub fn job_alive(&self, job: &Job) -> bool {
        match job_lock_held(&self.job_lock_path(&job.id)) {
            Some(held) => held,
            None => is_alive(job),
        }
    }

    #[must_use]
    pub fn read_job(&self, id: &str) -> Option<Job> {
        serde_json::from_slice(&fs::read(self.jobs_dir().join(format!("{id}.json"))).ok()?).ok()
    }

    #[must_use]
    pub fn read_jobs(&self) -> Vec<Job> {
        let Ok(rd) = fs::read_dir(self.jobs_dir()) else {
            return Vec::new();
        };
        let mut jobs: Vec<Job> = rd
            .filter_map(Result::ok)
            .filter(|e| {
                e.file_name().to_str().is_some_and(|n| {
                    !n.starts_with('.') && Path::new(n).extension().is_some_and(|x| x == "json")
                })
            })
            .filter_map(|e| serde_json::from_slice(&fs::read(e.path()).ok()?).ok())
            .collect();
        jobs.sort_by(|a: &Job, b: &Job| (a.enqueued_ms, &a.id).cmp(&(b.enqueued_ms, &b.id)));
        jobs
    }

    fn sweep_tmp(&self) {
        let Ok(rd) = fs::read_dir(self.jobs_dir()) else {
            return;
        };
        for e in rd.filter_map(Result::ok) {
            if e.file_name().to_str().is_some_and(|n| {
                n.starts_with('.') && Path::new(n).extension().is_some_and(|x| x == "tmp")
            }) {
                let _ = fs::remove_file(e.path());
            }
        }
    }

    fn sweep_locks(&self) {
        let Ok(rd) = fs::read_dir(self.jobs_dir()) else {
            return;
        };
        for e in rd.filter_map(Result::ok) {
            let path = e.path();
            if path.extension().is_some_and(|x| x == "lock")
                && !path.with_extension("json").exists()
                && job_lock_held(&path) == Some(false)
            {
                let _ = fs::remove_file(path);
            }
        }
    }

    #[must_use]
    pub fn live_jobs(&self) -> Vec<Job> {
        self.sweep_tmp();
        let (alive, dead): (Vec<Job>, Vec<Job>) = self
            .read_jobs()
            .into_iter()
            .partition(|j| self.job_alive(j));
        for j in dead {
            self.remove_job(&j.id);
        }
        self.sweep_locks();
        alive
    }
}

fn job_lock_held(path: &Path) -> Option<bool> {
    let file = OpenOptions::new().write(true).open(path).ok()?;
    match Flock::lock(file, FlockArg::LockExclusiveNonblock) {
        Ok(_probe) => Some(false),
        Err((_, nix::errno::Errno::EWOULDBLOCK)) => Some(true),
        Err(_) => None,
    }
}

#[must_use]
pub fn is_alive(job: &Job) -> bool {
    let Ok(pid) = i32::try_from(job.pid) else {
        return false;
    };
    match kill(Pid::from_raw(pid), None) {
        Ok(()) | Err(nix::errno::Errno::EPERM) => {}
        Err(_) => return false,
    }
    match process_probe(job.pid) {
        Some(ProcessProbe { zombie: true, .. }) => false,
        Some(ProcessProbe { start, .. }) => {
            job.start_time == START_UNKNOWN || start == job.start_time
        }
        None => ps_says_alive(job.pid),
    }
}

fn ps_says_alive(pid: u32) -> bool {
    match std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .output()
    {
        Ok(out) => {
            let stat = String::from_utf8_lossy(&out.stdout);
            let stat = stat.trim();
            !stat.is_empty() && !stat.starts_with('Z')
        }
        Err(_) => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::job::{Capacity, State, Weights};
    use crate::machine::process_start;

    pub fn job(id: &str, pid: u32, start: u64, state: State) -> Job {
        Job {
            id: id.into(),
            pid,
            start_time: start,
            weights: Weights::default(),
            cmd: vec!["x".into()],
            cwd: "/".into(),
            state,
            enqueued_ms: 1,
            started_ms: None,
            blocked_by: None,
            mem_declared: false,
            mem_peak_at_ms: None,
            mem_peak: None,
            vram_declared: false,
            v: crate::job::JOB_VERSION,
            settle_ms: None,
            typical_cpu: None,
            wall_p90_ms: None,
            cpu_peak: None,
            tiny: false,
            mem_unseen: false,
        }
    }

    fn dir() -> (tempfile::TempDir, StateDir) {
        let t = tempfile::tempdir().unwrap();
        let s = StateDir::at(t.path().to_path_buf());
        s.ensure().unwrap();
        (t, s)
    }

    #[test]
    fn busy_readings_keep_only_the_window() {
        let (_t, s) = dir();
        assert_eq!(s.busy_readings(), vec![]);
        s.push_busy(1_000, 100, 20_000);
        s.push_busy(15_000, 98, 20_000);
        s.push_busy(25_000, 60, 20_000);
        assert_eq!(
            s.busy_readings(),
            vec![(15_000, 98), (25_000, 60)],
            "the reading from 24 s ago is dropped"
        );
    }

    #[test]
    fn stale_jobs_are_dropped_live_ones_kept() {
        let (_t, s) = dir();
        let me = std::process::id();
        let start = process_start(me).unwrap();
        s.write_job(&job("alive", me, start, State::Running))
            .unwrap();
        s.write_job(&job("reused-pid", me, start + 10_000, State::Running))
            .unwrap();
        let mut gone = std::process::Command::new("true").spawn().unwrap();
        let dead = gone.id();
        gone.wait().unwrap();
        s.write_job(&job("dead", dead, 1, State::Queued)).unwrap();
        let ids: Vec<String> = s.live_jobs().into_iter().map(|j| j.id).collect();
        assert_eq!(ids, vec!["alive".to_string()]);
        assert_eq!(s.read_jobs().len(), 1, "dead files are deleted from disk");
    }

    #[test]
    fn unknown_start_time_is_alive_while_the_pid_exists_and_tmp_files_are_swept() {
        let (_t, s) = dir();
        s.write_job(&job(
            "unknown",
            std::process::id(),
            START_UNKNOWN,
            State::Running,
        ))
        .unwrap();
        std::fs::write(s.jobs_dir().join(".stale.tmp"), "{").unwrap();
        let ids: Vec<String> = s.live_jobs().into_iter().map(|j| j.id).collect();
        assert_eq!(ids, vec!["unknown".to_string()]);
        assert!(!s.jobs_dir().join(".stale.tmp").exists());
    }

    fn lock_holder(path: &Path) -> std::process::Child {
        let mut child = std::process::Command::new("perl")
            .args([
                "-e",
                "use Fcntl qw(:flock); open(my $f, '>>', $ARGV[0]) or die; flock($f, LOCK_EX) or die; print qq(ok\n); \
                 $| = 1; sleep 600",
            ])
            .arg(path)
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        std::io::BufRead::read_line(
            &mut std::io::BufReader::new(child.stdout.take().unwrap()),
            &mut line,
        )
        .unwrap();
        assert_eq!(line.trim(), "ok", "the holder has the lock");
        child
    }

    fn ids(s: &StateDir) -> Vec<String> {
        s.live_jobs().into_iter().map(|j| j.id).collect()
    }

    #[test]
    fn a_sigkilled_job_is_reaped_at_once_and_its_reservation_released() {
        let (_t, s) = dir();
        let lock = s.job_lock_path("phantom");
        let mut holder = lock_holder(&lock);
        let pid = holder.id();
        let start = process_start(pid).unwrap();
        let phantom = Job {
            weights: Weights {
                cpu: 16,
                mem: 4 << 30,
                ..Weights::default()
            },
            started_ms: Some(1_000),
            ..job("phantom", pid, start, State::Running)
        };
        s.write_job(&phantom).unwrap();
        let waiter = Job {
            weights: Weights {
                cpu: 16,
                ..Weights::default()
            },
            ..job("waiter", std::process::id(), START_UNKNOWN, State::Queued)
        };
        let cap = Capacity {
            cpu: 16,
            mem: 64 << 30,
            vram: 0,
            disk_total: 1 << 40,
            vram_is_ram: true,
        };
        let live = crate::job::Live {
            load1: 1.0,
            disk_free: 1 << 39,
            ..crate::job::Live::default()
        };
        let decide = |jobs: &[Job]| {
            let mut all = jobs.to_vec();
            all.push(waiter.clone());
            crate::admit::evaluate(&waiter, &all, &cap, &live, 2_000)
        };
        assert_eq!(
            ids(&s),
            vec!["phantom".to_string()],
            "alive while its lock is held"
        );
        assert!(matches!(
            decide(&s.live_jobs()),
            crate::admit::Decision::Wait { .. }
        ));
        holder.kill().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !ids(&s).is_empty() {
            assert!(std::time::Instant::now() < deadline, "never reaped");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(
            s.read_jobs().is_empty() && !lock.exists(),
            "job and lock files deleted"
        );
        assert_eq!(
            decide(&s.live_jobs()),
            crate::admit::Decision::Start,
            "reservation released"
        );
        holder.wait().unwrap();
    }

    #[test]
    fn the_job_lock_decides_over_a_reused_pid() {
        let (_t, s) = dir();
        let me = std::process::id();
        let start = process_start(me).unwrap();
        s.write_job(&job("reused", me, start, State::Running))
            .unwrap();
        drop(s.hold_job_lock("reused").unwrap());
        let held = s.hold_job_lock("live").unwrap();
        s.write_job(&job("live", me, start, State::Running))
            .unwrap();
        s.write_job(&job("old-reused", me, start + 10_000, State::Running))
            .unwrap();
        assert_eq!(ids(&s), vec!["live".to_string()]);
        drop(s.hold_job_lock("orphan").unwrap());
        let _ = s.live_jobs();
        assert!(!s.job_lock_path("orphan").exists());
        assert!(s.job_lock_path("live").exists());
        drop(held);
        assert!(ids(&s).is_empty(), "released with its holder");
    }

    #[test]
    fn a_zombie_without_a_lock_file_is_dead() {
        let (_t, s) = dir();
        let mut child = std::process::Command::new("sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();
        let pid = child.id();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while ps_says_alive(pid) {
            assert!(std::time::Instant::now() < deadline, "never exited");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        s.write_job(&job("zombie", pid, START_UNKNOWN, State::Running))
            .unwrap();
        assert!(
            ids(&s).is_empty(),
            "an unreaped exited process is no live job"
        );
        child.wait().unwrap();
    }

    #[test]
    fn lock_is_exclusive_and_released_on_drop() {
        let (_t, s) = dir();
        let a = s.lock().unwrap();
        let s2 = s.clone();
        let h = std::thread::spawn(move || drop(s2.lock().unwrap()));
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(!h.is_finished());
        drop(a);
        h.join().unwrap();
    }

    #[test]
    fn unseen_memory_is_optional_in_a_job_file() {
        let mut j = job("a", 1, 1, State::Queued);
        let old = serde_json::to_string(&j).unwrap();
        assert!(!old.contains("mem_unseen"), "{old}");
        assert!(!serde_json::from_str::<Job>(&old).unwrap().mem_unseen);
        j.mem_unseen = true;
        let new = serde_json::to_string(&j).unwrap();
        assert!(serde_json::from_str::<Job>(&new).unwrap().mem_unseen);
        // 0.14.1 ignores the field. Without a learned peak it takes the job for a cold one: the cautious reading.
        assert!(crate::admit::is_cold(&j));
    }
}
