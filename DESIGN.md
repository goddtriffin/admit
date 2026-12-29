# Design

What the code cannot tell you: why it is this way, what was tried, and what must not change. Usage is in the README.

## Purpose

Many builds and tests share one machine. Without coordination they either overload it or, with fixed limits, leave it idle
while jobs wait. The goal: the machine stays busy (about 80-90% CPU) while jobs wait, and never overloaded.

## Principles

- Concrete values only. Asks are cores and bytes, never small/medium/large. Real jobs range from tens of MB to tens of GB.
- Learned by default. History sets the ask; flags are not needed.
- Flags are hints, not orders. A user value is evidence that fades as real runs arrive. `--force-*` is the explicit override.
  Rejected: flags as orders (stale or invented values then override learning for ever).
- Recent runs count more than old ones. The memory ask is p90 of the last 10 runs (floor 128 MiB), times 1.25 only under 5 runs, so old high
  peaks leave the window and a solid history is not padded twice. Rejected: a median of 20 runs, and the maximum across commands for the pooled tier; both asked
  6 GB for a 2 GB peak.
- Hard safety limits are never learned, tuned or loosened: critical memory pressure, active swapping, a pinned CPU (98%),
  and the full-disk exit. Forced jobs obey them too. The load average is not one of them (0.17.0, see below).
- Every ask and every wait can be explained (`why`, `status`), and `why` runs the same decision code as a real run.

## Admission: why closed loop

Rejected: reserving each job's learned peak. A learned peak is one 500 ms sample: a lint run peaked at 13 cores and
averaged 1.4, a test run peaked at 16 and averaged 2.4. Reserving peaks leaves the CPU under 80% for most of the time jobs
wait, and bursts still pin it now and then, because nothing admitted before a burst can be taken back. Special cases (ramp
holds, plateaus, projected peaks, floors, a fast lane, short-pass rules) changed little without fixing that. So: a job starts while the measured CPU is under the line (88%, was 92% until 0.13.0 and 80% until 0.11.0), and bursts fill the rest.

Backstops behind the line, each there for a failure of the line alone:
- Settle window. A job's CPU does not show for its first seconds (10 s, or its learned time to peak, at most 60 s; cold
  jobs 15 s; Docker/VM jobs 30 s, since cold builds fetch crates and pull images before they compile). While jobs settle, a
  new one counts their expected size too, so a herd of big builds starts one per settle.
- Size check. Measured busy cores plus the new job's typical cores (median of past mean cores, at most `--cpu`) stay within
  90% of the cores (the ceiling, was 95% until 0.13.0). Without it a job averaging 16 cores starts at 79% busy. It uses typical, not peak: a declared `--cpu 12`
  would hold a 1-core lint at 39% busy.
- Peak cap. Expected peaks of jobs started under a minute ago stay within 2.5x cores. It stops cold jobs that idle on
  downloads or a lock and then compile together. An older job counts only while it uses under a quarter of its typical
  cores, at its typical use (0.17.0): its CPU is still to come, and no measurement shows it yet. An older job that does use its CPU
  counts for nothing: it is in the measured CPU already, and counting every running job's peak reproduced the idle-machine failure above. Since 0.11.0 a young job with history counts for the larger of its live and typical use, never
  above its learned peak; its ask counts only without history (asks of 13.6 cores for jobs that used 2.2 held the Mac at 60%).
- Tiny lane (0.11.0). Short runs (p95 15 s), small peaks (1.5 cores, 512 MiB), 3 or more runs: reserve the measured peak and
  start ahead of the queue, past the peak cap, busy line, size line and settle ramp. The guards (pinned cpu, memory
  floors, critical pressure and swap-in with little memory available) still apply: they never learn.
- Pinned CPU. Nothing starts while a CPU reading in the last 10 s is 98% or more. There is no escape hatch: sustained
  outside load holds all starts, because overload protection comes first.
- CPU is sampled by waiters every 2 s while it blocks them; a 10 s timer caused waits of 25-30 s at about 50% busy.

The load average never decides (0.17.0, #57); it is only shown and recorded. It counts threads that wait for a disk or the
network, lags by a minute, and does not predict a pinned CPU. Until 0.16.0 it blocked from 2x cores with a confirming CPU
or PSI reading, and from 4x (macOS) or 6x cores without one. In 7 days of samples of a 16-core Mac it blocked waiters for 9.0 h,
7.1 h of that under 50% CPU. A reading of 95% CPU or more followed within 2 minutes in 31% of the samples with load at 4x
cores or more and under 50% CPU, in 22% at 6x, and in 27% with load under 2x: no signal.

What the load rules did stop, by accident, was a herd of idle jobs that all wake at once. The peak cap's idle part does that
from a measurement. Simulated (`src/overload.rs`, 16 cores, jobs that never end), as jobs started / most CPU wanted in % of the cores:

| Herd | Load rules (0.15.0) | No load rules, old peak cap | 0.17.0 |
|---|---|---|---|
| cold builds, CPU at once | 1 / 100% | 1 / 100% | 1 / 100% |
| cold builds, 20 s download first | 2 / 200% | 2 / 200% | 2 / 200% |
| cold builds, 90 s download first (64G, 512G) | 3 / 300%, 4 / 400% | the same | the same |
| cold builds (512G), all wake at 300 s | 10 / 1000% | 10 / 1000% | 7 / 700% |
| typical 4, peak 8 cores, 4 waiting threads each, all wake at 300 s | 22 / 1100% | 30 / 1500% | 10 / 500% |
| the same, wake at 900 s | 22 / 1100% | 90 / 4500% | 10 / 500% |
| typical 1, peak 2 cores, 4 waiting threads each, all wake at 300 s | 40 / 500% | 166 / 2075% | 40 / 500% |
| the same without waiting threads (no load), wake at 600 s | 166 / 2075% | 166 / 2075% | 40 / 500% |
| typical 8, peak 16 cores, all wake at 300 s | 21 / 2100% | 25 / 2500% | 5 / 500% |

In every case no job started after the CPU crossed the start line. Known limit: the jobs started before the wake cannot be taken
back, so a herd that wakes together still wants up to 2.5x the cores of typical use, more when peaks are above typical, until
jobs end. A job that trickles along above a quarter of its typical use is not counted.

Two more simulated herds, with small idle use and jobs that end (jobs started / ended, most running at once, most CPU wanted, last end):

| Herd | 0.15.0 | No load rules, old peak cap | 0.17.0 |
|---|---|---|---|
| 40 jobs of typical 1, 2, 4 and 8 cores, the large half wakes at 300 s | 40 / 40, 11, 550%, 1126 s | the same | 40 / 40, 10, 475%, 1192 s |
| 300 tiny jobs (1 core, 6 s) at once | 300 / 300, 14, 87%, 178 s | the same | the same |

Known limit of the quiet part: it has no time limit, so many quiet jobs can hold back large jobs on an idle machine for as long as they
stay quiet (ten quiet jobs of 4 typical cores fill the 40 cores of a 16-core machine). `why` and the waiting line then say how much of the sum they
make up. After the release, watch `cpu_peaks` waits at low CPU. Quietness is also judged on the latest reading alone (about 250 ms), so a
job that works in bursts goes in and out of the sum; admit keeps no per-job CPU history that could smooth it.

CPU pressure (PSI) does not block either (0.17.0), and is no longer read. `/proc/pressure/cpu` covers the whole host and counts
throttled cgroups: on a 10-CPU Linux VM a container with a 1-CPU quota and 3 busy threads gave `some avg10` 43 with the host 10%
busy, and still 43 for an idle container started next; 10 busy threads on the 10 CPUs gave only 5. It blocks an idle host and misses a
busy one. A quota is measured instead: `/proc/stat` shows the host, so a container that uses up its quota looked 10% busy. CPU
busy is now the largest of the host's and the share used of each cgroup v2 quota from the process up to the root (`cpu.max`, `cpu.stat`;
a roomy parent can be used up by siblings while the tighter quota is idle), so the 88%,
90% and 98% lines hold inside it. It is read over whole quota periods (300 ms for the usual 100 ms), because a used-up quota runs in bursts. cgroup v1 quotas are not seen.

Warn-level memory pressure alone queued
jobs for 40 minutes with nothing running, so it blocks only
with under 15% of RAM available; below that floor `guard_block` blocks every start (there is no tenth-of-available
exception: it could never admit anything). At 15% or more available, warn is treated as normal except that the fast path
is off and sizeable starts are staggered. A start is sizeable when its ask is over 1/8 of available memory or it has no
history (cold jobs count as big, whatever their 2G default). Under warn it waits while the asks of the sizeable jobs still
ramping, plus its own, exceed a quarter of available memory. A started job is ramping from its start until its learned
time to peak (at least the 10 s settle time; 60 s without history), or until its RSS reaches its ask, whichever is first;
never over 60 s. So three 9G asks with 40G free start one per window, and the compressor and swap show each one's effect
before the next. The check runs under the state lock, so it sees every start. `JOB_VERSION` is 2: a 0.5.1 waiter does not
queue behind a 0.5.0 one, which still decides by the old tenth rule.

There is no cap on the number of jobs; the measurements are the cap.

Known limit: guards only veto new starts. Running jobs are never killed, so if all of them outgrow their learned peaks,
memory can still run out. The memory holds below exist for that.

### Memory

Judged by pressure and available memory, not by percent of RAM used. Percent used counts reclaimable cache, so a
nearly idle machine looked full: 4h45m of 12h of waits were on memory while the CPU was idle and RAM sat at 84%.
- An ask of at most a quarter of available memory never waits on memory at normal pressure; a 0.12 GB lint queued
  98 s behind a 14 GB job. Bigger asks must fit available memory minus a 5% slack and the running jobs' unused
  reservations.
- The express lane: the fast path is capped at 2 GiB (`MEM_FAST_MAX`; was 1 GiB) and also runs under warn pressure (0.8.0, #23).
  Evidence: jobs peaking under 2 GB waited 41 h for 12.6 h of work, and warn is the normal state on a Mac full of simulators.
  Still required: the ask is within a quarter of the memory left after holds, pressure is not critical, no swapping, and the
  15% available floor of `guard_block` (which runs after). Under warn, express starts go one per `EXPRESS_STAGGER_MS` (2 s):
  a start waits while any job started less than 2 s ago, so peaks do not coincide; the waiter wakes when the stagger ends.
- With nothing running, a job always passes the resource checks, so a busy desktop cannot starve it; the guards still apply.
- When available memory is unreadable, memory used at 90% blocks even a lone job: a lone 8 GB job at 97% used thrashes.
- Reservations: a declared size is held for the whole run. A learned size (a command with history) holds
  `max(learned peak - live use, 0)` until the job's learned time to peak, then that decays over a minute, because a job that
  allocates after its peak time would otherwise lose its reservation before it used it. The learned peak is the p90 of the
  recent runs' peaks, without the headroom the ask carries (`Defaults::mem_peak`, `Job::mem_peak`), and never exceeds the ask.
  A command with no history holds `ask - live` only through the ramp window (at most 60 s) and nothing after. Before 0.8.0
  the hold was `ask - live` until the learned peak time: `make lint` asks 13.6-14.4G but peaks at 7.6-10G, samples showed
  22-51 GB reserved against 0.6-3 GB used, and on one day 8.4 h of idle-while-waiting time had a head that fit real free
  memory but not the holds. The floors in `guard_block` (3%, warn 15%, swapping, critical pressure) stay the
  safety net when a job overshoots its peak. The decaying tails together are capped at three quarters of free memory.
- A tree's memory is capped at what the machine really uses. Summed RSS counts shared file mappings once per process:
  one build "used" 17-19 GB on a machine that never used 8 GB. Docker and WSL VM memory lives outside the tree, so for
  those jobs the machine-wide rise also counts.
- VRAM is reservation based (90% of capacity), learned only from the job's own rise over its start. Learning the
  machine-wide peak made every job learn the desktop's 1.9 GB, and a 1 s job waited 204 s.
- Outside holders (#25): `status` and `why` name the apps holding memory outside the jobs when a job is memory blocked
  (grouped by outermost `.app` bundle, simulator runtimes together; top 5 with RSS, age, CPU). One scan (about 250 ms) per
  call, only when blocked; nothing is signalled. Sizes are summed per-process RSS, so pages shared between processes
  (Simulator, Chrome helpers) count once per process and the totals can exceed used memory: approximate.

### Processes that detach (0.16.0, #54)

A daemon leaves the process tree of the job that started it, but keeps the environment it inherited. Classes, in order:

1. In the tree of a running job: that job's. The tree wins over a marker.
2. Otherwise the nearest marker, the process's own first, then its ancestors'. It names a running job: that job's. So a
   worker that a daemon starts keeps the daemon's class.
3. The marker's job has ended: left by that family. Outside memory, shown with its origin.
4. No marker: outside.

A marker is read once per process (pid and start time, so a reused pid is read again); unmarked processes are looked at
again in their first seconds, because a fork shows its parent's environment until it execs. The last look, after the job's
process group is killed, measures what outlived it (`left_mem`) and what that held when the job's memory
peaked (`left_at_peak_mem`).

Not covered: processes that launchd starts (simulators, apps under test), cleared environments, other users' processes, and
on macOS the environment of protected system binaries (`/bin/sh`), whose children still count by their own marker.
Jobs of another state directory look ended, because each directory knows only its own jobs (one per machine is the norm).
`born_outside_mem` records the user's unmarked processes that started during a run. Other programs are in it, so it is an
upper bound and never part of an ask.

Cost, with about 1,600 to 1,900 processes on an M-series Mac: a 20 s job took 7.6% more instructions
than 0.15.0 (mean of 7 pairs, 3 to 16%), most of it the one marker read per process at the start and the last look at the end.
Those are about 40 ms of CPU per job, so a job that ends at once takes 60 ms instead of 20.

### Queue

Oldest first, without head-of-line blocking: a younger waiter goes first if the older one cannot start now; it waits if
the older one only waits for a settle (it would take that room); the queue holds for an older waiter that has waited 5
minutes on memory, VRAM or the size check, so small jobs cannot starve a big one. A waiter blocked by CPU or a guard holds
nobody, since the same checks block the younger one.

### Backfill

The 5-minute hold has a cost. A job needing 14 GB holds back five 1.5-4 GB jobs for 25 to 50 minutes with the CPU at 38%.
So a held head blocks only jobs that could delay it. A younger job that passes every normal check starts ahead if
- it ends before the head can start: p90 wall time of the last 10 runs of the exact command (at least 3 runs) against
  the head's predicted start (the first running job end, by start plus p90 wall time, that frees the memory it lacks); or
- it never blocks the head: its ask plus the head's fit in the room left once every job older than the head has
  finished (available memory plus those jobs' live use, less the younger jobs' holds and the slack; the same room
  function as normal admission). An older job growing moves memory from available to its use, so the sum holds. This
  is the only rule for a command with no duration history.

Rule 0, for a head that admit cannot unblock (0.8.0, #24): when the head's ask exceeds the room it would have with every
admit job finished (available memory plus those jobs' live use, less the slack; `head_fits_when_empty`), programs outside
admit hold the memory, so draining the queue frees little for it. A follower that passes every normal check then starts
ahead only if its expected run (the p90 wall time) ends by the head's 30 minute mark (`BACKFILL_STARVE_MS`); a follower with
no duration history counts as not fitting. This keeps the bound: after the 30 minutes the queue drains behind the head, and
with nothing running the head starts (a lone job always passes the resource checks), so draining is what lets a big head
start, and the head waits at most 30 minutes plus the drain of jobs that were already running. Rule 0 relaxes only the
hold: the follower's own checks run as always. In practice rule 0 rarely fires on real data: `head_fits_when_empty` adds
every admit job's live use back, so with about 40 GB used outside admit and a 13.6 GB head it still returns true; it errs
toward holding. The bigger gain is the hold change above together with the next rule.

Holds-only head (0.8.0): a head that waits on memory only because running jobs' holds take the room (its ask fits the real
available memory less the slack, and no `guard_block` floor blocks) does not hold the queue behind it for the 5-minute
rule, until it has waited 30 minutes. Followers decide by their own checks, which count the holds. After 30 minutes the
queue drains for the head as before.

After 30 minutes only the second rule applies, so a wrong prediction cannot starve the head for long; the second rule is
exact and needs no cutoff. Rejected: RAM minus 5% for the second rule (ignores memory used outside admit and by
older jobs, so the head starves), killing overrunning backfilled jobs (unsafe) and trusting fewer than 3 runs.

### Learning rules

- History keys: exact command and directory, then the same place in the same repository (any worktree, so a new
  worktree is not cold), then program and subcommand (the largest peak, never the median, and only for a real subcommand),
  then the command's shape.
- Shape (0.15.0, #53): program, flag names and action words, same repository, at least 3 runs. A flag-first command
  (`xcodebuild -scheme ...`) has no subcommand, so each new value was cold and reserved 12G. The memory ask is the p90 of
  the last 10 peaks x 1.25, because the arguments differ in size; the CPU ask is the largest, as in any pool.
  The key drops the text after `=` or `:`, and the word after a bare flag unless it is a known action (`-quiet test`).
  When that word may itself be the action (`cargo --locked fmt`) and no known action follows, or `--` comes before any
  action, there is no shape and the job is cold. Wrappers and interpreters have none either: their flags say nothing about
  the program inside. Limits: a value glued to a single-dash flag (`-pVALUE`) cannot be told from a flag name (`-scheme`),
  so it stays in the key (in memory only, never written) and such commands do not pool; a dropped word before a known
  action is taken for a value, so `cargo --locked a build` and `cargo --locked b build` share a shape.
- Memory outside the tree (0.15.0): the trees of a shape's runs prove little, whatever their size. UI tests run alone
  recorded 0.3G (median) while available memory fell 8.7G, 13.3G at p90, most of it 30 to 90 s after the start; a Gradle
  daemon's memory hides the same way. So such a job (`mem_unseen`) reserves its ask and at least 6G (`MEM_UNSEEN_RESERVE`,
  at most a cold job's reserve) for its first 90 s (`MEM_SHOWS_MS`): by then available memory shows the use, and holding it too counts it
  twice. Why 6G and not 13G: the fall depends on the room. With over 20G available UI tests took 13G at p90 and at least 9G
  were left. With 9 to 15G available, where the number decides, the p90 fall was 2.9 to 6.7G (p95 at most 8.5G; Gradle p90
  at most 2.5G) in 500 UI and 117 Gradle starts, against 6G plus the 5% slack (3.2G). Few starts had another such job
  under 90 s old (75 UI, 41 Gradle in that range; p90 at most 5.6G). Measured on one 64G Mac from 30 s samples.
  Counted: runs over 10 s with trees under 2G and no other such job under 90 s old, for 120 s or until the run ended, net of
  the job trees. The end matters for Gradle (median run 19 s): counting the full 120 s, which includes whatever ran next,
  its p90 is 2.3 to 5.0G at 9 to 15G and 11.6G over 20G instead of 4.4G.
  Limit of the 90 s: longer runs can keep growing. In 22 UI runs over 180 s that started with 9 to 15G available, the fall
  grew a further 2.0G (p90, at most 5.7G) from 90 to 300 s, and its total was 4.7G (p90), within the reserve. Over 20G it
  grew a further 7.4G (p90 of 56), partly from other jobs. A job that starts late in that growth is not protected from it.
  Rejected: trusting the small peak (several start before any memory shows), the full 12G until the exit (needless waits
  once the memory shows) and a list of program names. Kept in 0.16.0 although daemons are now measured: simulators and apps
  under test are not, and no data yet supports a smaller figure. It is a maximum with the ask, so a daemon in the ask is
  not counted twice. The same command run again still uses its own small peak, as before.
- Daemons (0.16.0, #54): a run's daemon is the larger of what it left behind and what earlier jobs of its family had left.
  With 3 or more such runs (same command, or shape) the job's own memory is learned as the peak without what the left
  processes held at that peak, and the daemon as the p90 of the last 10 sizes. At least one of the runs, however old, must
  have left something behind: a daemon that was only there at the same time may belong to another command of the program
  (a dev server of `make dev` beside `make test`).
  The ask includes the daemon's size less what the family's left processes hold now, so the run that must start one pays,
  and a warm run does not pay for memory that is in use already. A daemon may serve one job at a time (Gradle's does), so
  only the first live job of a family counts on one: any running job comes first, then the oldest waiting one. The others
  ask for a whole daemon, also when several are idle, because which one is busy is not known. When processes cannot be
  listed it is added whole. The job settles this at every look while it waits and again under the state lock that starts
  it, so two jobs never count on one daemon and a daemon that ended meanwhile is back in the ask. No job waits for another
  one here; only the size of the ask changes. Forced asks and hints that are the whole ask do not change.
  Limits: a live daemon of another version or project that cannot serve the job still counts; the family's left processes
  count together, daemon or not; a wrapper (`make`) is its own family; a daemon that a running job started belongs to that
  job until it ends, so a second job then asks for its own. A warm daemon's growth is only recorded (`daemon_rise_mem`).
  Checked with Gradle 9.9.1: the daemon is tied to the build that started it and found by the next ones; a second build
  beside a running one asks for a daemon, and Gradle does start one.
- Failed or killed runs of at least 30 s count; a long-running test target that usually fails late otherwise teaches
  tiny asks from instant no-ops, and several "tiny" jobs ran at once on a busy machine. Faster failures teach nothing.
- CPU peak is the larger of the process tree's and the machine-wide rise over a pre-start baseline, so work in Docker's VM
  also teaches a real peak. Threads are not counted as processes on Linux (a 16-thread compiler once counted 17 times).
- Hints: with no runs the hint is the ask. With 1-2 runs it is one of the values the pick (median, or largest for a pooled
  tier) takes. With 3 or more it is first held inside the range of real peaks, so a wildly wrong hint cannot move the ask.
  Disk is not learned (no per-run figure), so its hint is the ask.
- Cold jobs: unknown commands get the whole machine's cores and 2G (the first run teaches the real peak; 4G was 6-8x the peak of cargo test and clippy), and start at least 15 s apart.

## Invariants

- Hard safety limits are constants, not tunables. A self-tuning loop for the soft thresholds is possible later, but never
  for these.
- Several versions can run against the same state directory (`jobs/` and the history files). New job-file and history
  fields are optional and default to "unknown", never to "short" or "zero"; unknown fields are ignored; a waiter whose job
  file carries a lower job version `v` never holds the queue for a newer one, because it decides by its own rules.
  History entries without a version are ignored for defaults on Linux, where they counted threads as processes.
- Liveness comes from the kernel. Decisions are made under one `flock`, and every job also holds a `flock` on its own
  lock file, opened close-on-exec so a server the job leaves behind never inherits it. A job whose lock can be taken is
  dead, however it died, whatever process now has its pid. PID plus start time (a fallback for files without a lock) can be
  fooled by pid reuse; if the start time cannot be read, a marker is stored and only the pid is checked.
  A start time of 0 or a wrong one would let other processes delete a live job's file, so it is probed until stable.
- History lines are one `write()` on an `O_APPEND` file, under 4 KB, so concurrent writers never interleave. Logging must
  never fail a job.
- `why` never takes the admission lock, writes no job file and no history.
- Processes known only by their marker are never signalled. Only the job's own process group is.
- From another process's environment only `ADMIT_JOB` and `ADMIT_FAMILY` are read out, and only plain values are accepted.
  The rest is dropped at once: never stored, logged, shown or sent.
- Every process has exactly one class, so one daemon used by several jobs is counted once.
- A job run inside another (`ADMIT_JOB` names a live running job) execs directly, so nesting never deadlocks.
- A waiter reacts to file events (kqueue, inotify) on the job directory. Timers exist only for live measurements that
  change without an event (CPU, memory) and as a 30 s sweep for jobs killed with SIGKILL. No general polling.
- Jobs run at nice 10 so the desktop and shells stay responsive. Nice is inherited: daemons a job starts (build-tool
  daemons, a compiler cache server) stay niced after the job. Docker work runs in a VM outside nice's reach, so jobs whose
  command contains `docker` run un-niced.

## Platform notes

- On macOS, each admission and background sample reads the recommended CPU mask from
  `kern.sched_recommended_cores`. A reduced mask limits reservations and the busy percentage uses only the selected
  cores. For example, four busy cores out of four recommended on a 16-core Mac give 100%. A missing, empty or invalid
  mask keeps the full CPU count. An explicit `ADMIT_CAPACITY` CPU count takes precedence. A waiting job's file holds the
  clamped ask. A running job's file holds the full ask, because nothing rewrites it when the limit changes: every reader
  of its cores must clamp to the current count.
- macOS: available memory is free + speculative + purgeable + file-backed pages from `vm_stat`. Inactive anonymous pages
  are heap that must be compressed or swapped first, so they are not available; sysinfo's "available" counted them
  and read 20 GB off. Used memory is app + wired + compressor for the same reason. Pressure is
  `kern.memorystatus_vm_pressure_level` (2 warn, 4 critical); warn is common and sticky on macOS, which is why warn alone does not block. Swapping (0.11.0: swap-in only) is the swap-in rate between two `vm_stat`
  readings (500 pages/s or more blocks). VRAM counts as RAM (unified memory).
- Linux: available memory is `MemAvailable`; pressure is PSI (`/proc/pressure/memory`: `some avg10` at 25 or more, or `full
  avg10` at 5 or more is critical; `some avg10` at 10 is warn); CPU pressure is not used. CPU
  includes steal time. Swapping comes from `/proc/vmstat`. Per-process tree accounting counts processes, not threads.
- Critical pressure and swap-in block only with available memory also under 15% of RAM (or the ask, when larger): WSL2 guests with a large page cache report PSI at 90% available (0.11.0).
- Without a readable PSI file or pressure level, that source never blocks. Without a readable available-memory figure, a
  used-percent rule applies (90% of RAM minus non-job use, live use and holds; 90% used blocks).
- WSL and Docker: GPU queries (`nvidia-smi`) are slow, and their CPU cost and zombies show under WSL.
- Tests override capacity and live readings through `ADMIT_CAPACITY`, `ADMIT_LIVE`
  (`load`, `load5`, `mem_pct`, `mem_pressure`, `mem_avail`, `mem_swap`, `disk_free`) and `ADMIT_KILL_GRACE_MS`.
  An unreadable swap rate is never read as "not swapping": the used-percent rule runs instead.

## Usage data (0.6.0)

Part 1 of the long-range report (#22). Lulls were invisible because samples only came from inside a job.

- A raw sample every 30 s: cpu, memory used and available, swapping, pressure (0 none, 1 warn, 2 critical), load, running
  and waiting counts, blockers, reserved cores and bytes, bytes held beyond live use (`hold_mb`), what the jobs actually used, what ended jobs left running (`left`, MB, only when there is any), and the three biggest processes
  outside the jobs (name, RSS; local files only). About 255 B per sample (measured).
- `admit sample` is one sample and exits (about 30 ms CPU). It reuses `last_sample`, so it never writes within 30 s of the
  last one, and while jobs are live it leaves sampling to the in-job thread unless that has been quiet for 45 s. A launchd
  agent or systemd timer runs it every 60 s; there is no daemon.
- Once per UTC day (marker file `maintained`) the first sampler or run rolls up every closed day, then prunes by count
  (35 raw days, 13 monthly 5-minute files, 5 yearly hourly files), then compacts `history.jsonl` to the last 20 runs per
  command and directory (original lines kept byte for byte). Count-based, so the same files always give the same result;
  a rollup for a day is written once and never rewritten. The size test bounds the whole set under 60 MB (59.9 MB for a machine sampled all day with a daemon alive and waiting 6 h a day, 56.8 MB with no waiting).
- A sample counts for the gap to the next one (at most 60 s), so waiting, idle-while-waiting, lull, swap and pressure
  times are time, not sample counts. Idle while waiting is time with a waiter and CPU under the 90% target.
- `started` events carry the reserved cores and bytes (a cold job's reserve, not its ask) and `pool`, the memory ask's origin.
- Two files per run, on purpose (#31): `history.jsonl` is the learning store (old schema, compacted to 20 runs per key) and
  `history-YYYY-MM.jsonl` is the audit log (events). Summing both counts every run twice. Event readers (`log::read_since`,
  `read_history_since`) read only the monthly files, skip a file already read through another name (canonical path), and count
  each job event once per (kind, job id, time). A second name for a file (a link left by the stokehold rename) therefore cannot double anything.
  Rejected: one schema for both. The learner needs the compaction and the audit log needs every line, and a migration
  risks the asks.
- Not yet: the VictoriaMetrics push (phase 6 of #22).

## The report (0.7.0)

Phases 4 and 5 of #22: `admit report` (src/usage.rs). `admit history` stays as it was (per-sample, `--html`); the report is the
long-range view.

- Every tier becomes the same `Slice`s (a raw sample with its gap as span, or a rollup bucket), so one set of functions computes
  every figure. The tier is chosen by window: up to 24 h raw, up to 30 d 5-minute, beyond hourly. Per UTC day the finest family
  that has the day wins (hourly, then 5-minute for the hourly tier); days without rollups (today, or before 0.6.0) are read from
  raw samples. Samples older versions wrote into the monthly history files count as raw before the first daily sample.
- Percentiles over slices are weighted by span. From rollups, CPU p50 is over bucket means and p95 over bucket p95s; memory share
  is used / (used + mean available) for p50, and (RAM - minimum available) / RAM for p95, the worst the bucket reached (RAM is
  estimated from the bucket means). That is an approximation: the JSON `source.approximate` is true and the text says so whenever a
  rollup was read. Slices at the window edges are cut to the window and their time totals scaled to the part inside. Raw slices
  report memory from `mem_pct`. Files wholly outside the window (by `roll5m-YYYY-MM`, `roll1h-YYYY`, `history-YYYY-MM` name) are
  not read. `source` reports the tiers actually read (`tiers`, each with slices and seconds) next to the `requested_tier`; days
  without rollups mix raw in. Outside-program shares differ by tier (3 names raw, 2 hourly; per-bucket maxima).
- Outside-program memory comes from raw samples (3 names) or hourly rollups (2 names); 5-minute buckets keep none, so 7 d and 30 d
  reports read the hourly data for it.
- Honesty over guessing: `coverage.sample_pct` is covered time over window time, `memory_s` is time with a memory reading,
  `jobs_pct` is the share of the window after the first event in the oldest monthly history file. A report with no data prints zeros plus a
  `coverage-low` hint. Rejected: scaling figures up to the whole window.
- "Waste" is waiting time at CPU under 90%. A lull is a stretch of at least 15 minutes under 20% CPU; it is `queued` when at
  least half of it had a waiter. Memory-blocked time is the time a waiter was blocked by any `mem*` check (the largest single check
  from rollups, which keep only per-check totals).
- JSON: built as `serde_json::Value` (sorted keys), whole numbers and two-decimal ratios, durations in seconds, no clock. Same
  files and window give the same bytes (golden file `tests/golden/report-7d.json`; regenerate with `ADMIT_UPDATE_GOLDEN=1 cargo test`).
  Hints are derived from the data with fixed thresholds in `usage.rs`, sorted by how much waste the kind causes (`hint_rank`), then by id; each carries its evidence.

## Incidents that shaped this

- Many concurrent builds on one machine, each reserving only its own estimate, drove load to about 8x cores, pinned the
  CPU and killed background processes including the container runtime. Result: the pinned-CPU
  rule and the peak cap for cold herds (and load guards, until 0.17.0).
- A reservation model based on learned peaks idled the CPU for most of the time jobs waited (about half the CPU on
  average) while still being overrun by bursts. Result: closed-loop admission.
- Percent-of-RAM-used admission queued tiny jobs for minutes on a machine with free cache. Result: pressure and
  available-memory admission with a fast path for small asks.
- A large memory-blocked job held up small jobs for 25 to 50 minutes while the CPU sat idle. Result: the 5-minute hold
  was kept, but backfill now lets jobs that cannot delay it go first.
- A GPU job's learned VRAM was the desktop's own; asks inflated and short jobs waited minutes. Result: VRAM is
  learned only from a job's rise over its own start.

## Rejected or deferred

- Per-command priorities and a job-count cap: the measurements already govern, and a count cap either idles or overloads.
- Killing running jobs on pressure: surprising, loses work; only starts are vetoed.
- Fixed small/medium/large sizes: wrong on every machine.
- Not done yet: recency weighting by age and run count, change detection on peak drift, learning from OOM kills, command
  normalization (ports, temp paths), per-host history with CPU normalized by core count, slow bounded self-tuning of
  the soft thresholds, machine-relative constants instead of fixed byte sizes. Each is an open issue.
