//! Ties processes back to the job that started them through the inherited `ADMIT_JOB` and `ADMIT_FAMILY` variables.
//! A process that detaches (a Gradle daemon) leaves its job's process tree but keeps its environment.
//!
//! Privacy: only the values of those two variables are kept from another process's environment. The rest is dropped
//! with the short-lived `System` that read it, and is never stored, printed, logged or pushed.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::time::{SystemTime, UNIX_EPOCH};

use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

use crate::job::{Job, START_UNKNOWN};

/// The job a process belongs to (its id).
pub const JOB_VAR: &str = "ADMIT_JOB";
/// The program that job ran (`history::family`), so a daemon can be named after the job is gone.
pub const FAMILY_VAR: &str = "ADMIT_FAMILY";

/// An unmarked process younger than this is looked at again: it may be between fork and exec.
const YOUNG_S: u64 = 2;
/// Start times are whole seconds, so a process may seem to start slightly before the job that started it.
const START_SLACK_S: u64 = 2;
/// Longest accepted marker value.
const MARK_LEN: usize = 64;
/// Longest walk up the process tree (guards against a cycle in a torn process table).
const MAX_DEPTH: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mark {
    pub job: String,
    pub family: Option<String>,
}

/// What one look at a process's environment found.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Looked {
    pub mark: Option<Mark>,
    /// Runs as the same user as admit.
    pub own: bool,
}

/// A process as the classification reads it. Threads are left out of a `Table`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Row {
    pub parent: Option<Pid>,
    /// Start time in whole seconds since the epoch.
    pub start: u64,
}

pub type Table = HashMap<Pid, Row>;

/// A job holding a slot: its admit process, id and start time (seconds).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Running {
    pub pid: u32,
    pub id: String,
    pub start: u64,
}

impl From<&Job> for Running {
    fn from(j: &Job) -> Self {
        Self {
            pid: j.pid,
            id: j.id.clone(),
            start: j.start_time,
        }
    }
}

#[must_use]
pub fn running(jobs: &[Job]) -> Vec<Running> {
    jobs.iter().map(Running::from).collect()
}

/// Where a process belongs. Each process has exactly one class, so nothing is counted twice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    /// Part of the running job at this index: in its process tree, or detached but carrying its marker.
    Job(usize),
    /// Left behind by a job that has ended. The value is the process that carries the marker.
    Left(Pid),
    /// Neither: not started through admit, or it cannot be told.
    Outside,
}

/// Which processes are worth a look at their environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// Those that may belong to a running job: started since the oldest one did.
    Young,
    /// All, so processes left by ended jobs are recognised too.
    All,
}

pub type Classes = HashMap<Pid, Class>;

/// The markers read so far, by pid and start time, so a reused pid is a new process.
#[derive(Debug, Default)]
pub struct Marks {
    seen: HashMap<(Pid, u64), Looked>,
}

#[must_use]
pub fn table(sys: &System) -> Table {
    sys.processes()
        .iter()
        .filter(|(_, p)| p.thread_kind().is_none())
        .map(|(pid, p)| {
            let row = Row {
                parent: p.parent(),
                start: p.start_time(),
            };
            (*pid, row)
        })
        .collect()
}

/// Keep a marker value only if it is a short plain word: `admit status` prints it.
fn plain(v: &str) -> Option<String> {
    let ok = !v.is_empty()
        && v.len() <= MARK_LEN
        && v.chars()
            .all(|c| c.is_ascii_alphanumeric() || "._+-".contains(c));
    ok.then(|| v.to_owned())
}

/// The marker in an environment. Looks at nothing but the two marker variables.
fn mark_in(environ: &[OsString]) -> Option<Mark> {
    let value = |name: &str| {
        environ.iter().find_map(|kv| {
            kv.to_str()?
                .strip_prefix(name)?
                .strip_prefix('=')
                .and_then(plain)
        })
    };
    Some(Mark {
        job: value(JOB_VAR)?,
        family: value(FAMILY_VAR),
    })
}

/// Read the markers of `pids`. The environments live only as long as this function's own `System`. A process that is
/// gone, or whose environment cannot be read (another user, a protected system binary), has no marker.
fn read_marks(pids: &[Pid]) -> HashMap<Pid, Looked> {
    let Ok(mut sys) = System::new() else {
        return HashMap::new();
    };
    let kind = ProcessRefreshKind::nothing()
        .without_tasks()
        .with_environ(UpdateKind::Always)
        .with_user(UpdateKind::Always);
    sys.refresh_processes_specifics(ProcessesToUpdate::Some(pids), true, kind);
    let me = nix::unistd::getuid().as_raw();
    pids.iter()
        .filter_map(|pid| {
            let p = sys.process(*pid)?;
            let looked = Looked {
                mark: mark_in(p.environ()),
                own: p.user_id().is_some_and(|u| **u == me),
            };
            Some((*pid, looked))
        })
        .collect()
}

/// The process trees of the running jobs, by parent links. A tree stops at another job's admit process.
#[must_use]
pub fn trees(table: &Table, jobs: &[Running]) -> Classes {
    let mut children: HashMap<Pid, Vec<Pid>> = HashMap::new();
    for (pid, row) in table {
        if let Some(parent) = row.parent {
            children.entry(parent).or_default().push(*pid);
        }
    }
    let roots: HashSet<Pid> = jobs.iter().map(|j| Pid::from_u32(j.pid)).collect();
    let mut classes = Classes::new();
    for (i, j) in jobs.iter().enumerate() {
        let mut stack = vec![Pid::from_u32(j.pid)];
        while let Some(pid) = stack.pop() {
            if !table.contains_key(&pid) || classes.contains_key(&pid) {
                continue;
            }
            classes.insert(pid, Class::Job(i));
            stack.extend(
                children
                    .get(&pid)
                    .into_iter()
                    .flatten()
                    .filter(|c| !roots.contains(c)),
            );
        }
    }
    classes
}

impl Marks {
    /// Classify every process of `sys`, which must be freshly refreshed.
    pub fn classify(&mut self, sys: &System, jobs: &[Running], scope: Scope) -> Classes {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        self.classify_with(&table(sys), jobs, scope, now, read_marks)
    }

    /// The process's own marker, if one was read.
    #[must_use]
    pub fn mark(&self, pid: Pid, start: u64) -> Option<&Mark> {
        self.seen.get(&(pid, start))?.mark.as_ref()
    }

    /// Whether the process runs as this user. False when it was never looked at.
    #[must_use]
    pub fn own(&self, pid: Pid, start: u64) -> bool {
        self.seen.get(&(pid, start)).is_some_and(|l| l.own)
    }

    fn classify_with(
        &mut self,
        table: &Table,
        jobs: &[Running],
        scope: Scope,
        now: u64,
        mut read: impl FnMut(&[Pid]) -> HashMap<Pid, Looked>,
    ) -> Classes {
        if self.seen.len() > table.len() * 2 {
            self.seen
                .retain(|(pid, start), _| table.get(pid).is_some_and(|r| r.start == *start));
        }
        let mut classes = trees(table, jobs);
        let bound = match scope {
            Scope::All => 0,
            Scope::Young => jobs
                .iter()
                .map(|j| if j.start == START_UNKNOWN { 0 } else { j.start })
                .min()
                .map_or(u64::MAX, |s| s.saturating_sub(START_SLACK_S)),
        };
        let mut unseen: Vec<Pid> = table
            .iter()
            .filter(|(pid, row)| {
                row.start >= bound
                    && !classes.contains_key(pid)
                    && self
                        .seen
                        .get(&(**pid, row.start))
                        .is_none_or(|l| l.mark.is_none() && now.saturating_sub(row.start) < YOUNG_S)
            })
            .map(|(pid, _)| *pid)
            .collect();
        if !unseen.is_empty() {
            unseen.sort_unstable();
            let mut found = read(&unseen);
            for pid in unseen {
                if let Some(row) = table.get(&pid) {
                    let looked = found.remove(&pid).unwrap_or_default();
                    self.seen.insert((pid, row.start), looked);
                }
            }
        }
        let by_id: HashMap<&str, usize> = jobs
            .iter()
            .enumerate()
            .map(|(i, j)| (j.id.as_str(), i))
            .collect();
        for pid in table.keys() {
            if !classes.contains_key(pid) {
                let class = self.nearest(table, &by_id, *pid);
                classes.insert(*pid, class);
            }
        }
        classes
    }

    /// The class from the nearest marker, the process's own first, then its ancestors'. So a worker started for job B by
    /// job A's daemon is B's, and a child with a cleared environment follows its parent.
    fn nearest(&self, table: &Table, by_id: &HashMap<&str, usize>, pid: Pid) -> Class {
        let mut at = Some(pid);
        for _ in 0..MAX_DEPTH {
            let Some((p, row)) = at.and_then(|p| Some((p, table.get(&p)?))) else {
                break;
            };
            if let Some(m) = self.mark(p, row.start) {
                return by_id
                    .get(m.job.as_str())
                    .map_or(Class::Left(p), |i| Class::Job(*i));
            }
            at = row.parent;
        }
        Class::Outside
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(n: u32) -> Pid {
        Pid::from_u32(n)
    }

    fn rows(list: &[(u32, u32, u64)]) -> Table {
        list.iter()
            .map(|(pid, parent, start)| {
                let row = Row {
                    parent: Some(p(*parent)),
                    start: *start,
                };
                (p(*pid), row)
            })
            .collect()
    }

    fn job(pid: u32, id: &str, start: u64) -> Running {
        Running {
            pid,
            id: id.to_owned(),
            start,
        }
    }

    fn reader(marks: &[(u32, &str)]) -> impl Fn(&[Pid]) -> HashMap<Pid, Looked> {
        let marks: HashMap<Pid, Mark> = marks
            .iter()
            .map(|(pid, id)| {
                let mark = Mark {
                    job: (*id).to_owned(),
                    family: Some("gradlew".to_owned()),
                };
                (p(*pid), mark)
            })
            .collect();
        move |pids| {
            pids.iter()
                .map(|pid| {
                    let looked = Looked {
                        mark: marks.get(pid).cloned(),
                        own: true,
                    };
                    (*pid, looked)
                })
                .collect()
        }
    }

    #[test]
    fn a_detached_process_joins_its_job_with_its_children() {
        // 10 is job a's admit; 20 detached from it and started 21, whose environment was cleared.
        let t = rows(&[
            (10, 1, 100),
            (11, 10, 100),
            (20, 1, 101),
            (21, 20, 102),
            (30, 1, 50),
        ]);
        let c = Marks::default().classify_with(
            &t,
            &[job(10, "a", 100)],
            Scope::All,
            1_000,
            reader(&[(20, "a")]),
        );
        for pid in [10, 11, 20, 21] {
            assert_eq!(c[&p(pid)], Class::Job(0), "{pid}");
        }
        assert_eq!(c[&p(30)], Class::Outside);
        assert_eq!(c.len(), t.len(), "every process has one class");
    }

    #[test]
    fn an_ended_jobs_process_belongs_to_no_running_job() {
        let t = rows(&[(10, 1, 100), (20, 1, 50), (21, 20, 51)]);
        let c = Marks::default().classify_with(
            &t,
            &[job(10, "b", 100)],
            Scope::All,
            1_000,
            reader(&[(20, "a")]),
        );
        assert_eq!(c[&p(20)], Class::Left(p(20)));
        assert_eq!(c[&p(21)], Class::Left(p(20)), "follows its parent");
        assert_eq!(c[&p(10)], Class::Job(0));
    }

    #[test]
    fn a_shared_daemon_is_counted_once_and_its_workers_go_to_their_own_job() {
        // Job a's daemon 20 also serves job b: worker 21 carries b's marker.
        let t = rows(&[
            (10, 1, 100),
            (12, 1, 100),
            (20, 1, 101),
            (21, 20, 102),
            (22, 20, 102),
        ]);
        let jobs = [job(10, "a", 100), job(12, "b", 100)];
        let c = Marks::default().classify_with(
            &t,
            &jobs,
            Scope::Young,
            1_000,
            reader(&[(20, "a"), (21, "b")]),
        );
        assert_eq!(c[&p(20)], Class::Job(0));
        assert_eq!(c[&p(22)], Class::Job(0));
        assert_eq!(c[&p(21)], Class::Job(1));
    }

    #[test]
    fn the_process_tree_wins_over_a_foreign_marker() {
        let t = rows(&[(10, 1, 100), (11, 10, 101)]);
        let read = |pids: &[Pid]| -> HashMap<Pid, Looked> {
            assert!(!pids.contains(&p(11)), "a tree member needs no look");
            HashMap::new()
        };
        let c = Marks::default().classify_with(&t, &[job(10, "a", 100)], Scope::All, 1_000, read);
        assert_eq!(c[&p(11)], Class::Job(0));
    }

    #[test]
    fn a_job_inside_another_jobs_tree_is_counted_once() {
        let t = rows(&[(10, 1, 100), (11, 10, 101), (12, 11, 101)]);
        let jobs = [job(10, "a", 100), job(11, "b", 101)];
        let c = Marks::default().classify_with(&t, &jobs, Scope::All, 1_000, reader(&[]));
        assert_eq!(c[&p(10)], Class::Job(0));
        assert_eq!(c[&p(11)], Class::Job(1));
        assert_eq!(c[&p(12)], Class::Job(1));
    }

    #[test]
    fn a_reused_pid_is_looked_at_again_and_a_known_one_is_not() {
        let mut marks = Marks::default();
        let jobs = [job(10, "a", 100)];
        let t = rows(&[(10, 1, 100), (20, 1, 101)]);
        let c = marks.classify_with(&t, &jobs, Scope::All, 1_000, reader(&[(20, "a")]));
        assert_eq!(c[&p(20)], Class::Job(0));
        let c = marks.classify_with(&t, &jobs, Scope::All, 1_000, |_| {
            panic!("nothing new to read")
        });
        assert_eq!(c[&p(20)], Class::Job(0));
        let t = rows(&[(10, 1, 100), (20, 1, 500)]);
        let c = marks.classify_with(&t, &jobs, Scope::All, 1_000, reader(&[]));
        assert_eq!(
            c[&p(20)],
            Class::Outside,
            "another process with the same pid"
        );
    }

    #[test]
    fn a_young_unmarked_process_is_looked_at_again() {
        let mut marks = Marks::default();
        let jobs = [job(10, "a", 100)];
        let t = rows(&[(10, 1, 100), (20, 1, 200)]);
        let c = marks.classify_with(&t, &jobs, Scope::All, 200, reader(&[]));
        assert_eq!(c[&p(20)], Class::Outside);
        let c = marks.classify_with(&t, &jobs, Scope::All, 201, reader(&[(20, "a")]));
        assert_eq!(c[&p(20)], Class::Job(0));
    }

    #[test]
    fn the_young_scope_reads_only_processes_a_running_job_may_have_started() {
        let t = rows(&[(10, 1, 100), (20, 1, 50), (30, 1, 99)]);
        let mut asked = Vec::new();
        let read = |pids: &[Pid]| {
            asked.extend_from_slice(pids);
            HashMap::new()
        };
        Marks::default().classify_with(&t, &[job(10, "a", 100)], Scope::Young, 1_000, read);
        assert_eq!(asked, [p(30)]);
        let none = |_: &[Pid]| -> HashMap<Pid, Looked> { panic!("no job, nothing to read") };
        Marks::default().classify_with(&t, &[], Scope::Young, 1_000, none);
    }

    #[test]
    fn unreadable_processes_and_cycles_end_outside() {
        let t = rows(&[(20, 21, 100), (21, 20, 100)]);
        let c = Marks::default().classify_with(&t, &[], Scope::All, 1_000, |_| HashMap::new());
        assert_eq!(c[&p(20)], Class::Outside);
    }

    #[test]
    fn only_the_two_markers_are_read_and_only_plain_values_are_kept() {
        let env = |list: &[&str]| -> Vec<OsString> { list.iter().map(OsString::from).collect() };
        let m = mark_in(&env(&[
            "SECRET=canary",
            "ADMIT_JOBS=x",
            "ADMIT_JOB=12-ab",
            "ADMIT_FAMILY=gradlew",
        ]));
        let want = Mark {
            job: "12-ab".to_owned(),
            family: Some("gradlew".to_owned()),
        };
        assert_eq!(m, Some(want));
        assert_eq!(mark_in(&env(&["ADMIT_FAMILY=gradlew"])), None);
        assert_eq!(mark_in(&env(&["ADMIT_JOB="])), None);
        let odd = mark_in(&env(&["ADMIT_JOB=1", "ADMIT_FAMILY=a b\u{1b}[31m"]));
        assert_eq!(odd.expect("job").family, None, "never printed");
    }
}
