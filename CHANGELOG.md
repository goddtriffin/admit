# Changelog

Earlier releases are described in the git history and the README.

## 0.18.0

macOS: CPU load and reservations are measured against the cores macOS recommends (#61 by @Pybsama, fixes #60).

- macOS can tell programs to use fewer cores for a while. admit reads the recommended cores
  (`kern.sched_recommended_cores`) at every admission check and sample. Busy percent, gates and reservations use only those
  cores: four busy cores of four recommended on a 16-core Mac are 100%, not 25%. A waiting job's reservation shrinks and
  grows with them. A CPU count in `ADMIT_CAPACITY` takes precedence.
- `admit status` and `admit why` say when macOS recommends fewer cores than the machine has.
- A job started under a limit counts with its full ask once the limit lifts. It kept the small reservation, so the peak and
  settle gates counted too little for it. `started` events still carry the cores reserved at the start.
- `admit why` sizes a command from the whole machine and then clamps it, as a real run does.

## 0.17.0

The load average no longer blocks jobs: measured CPU and memory decide (fixes #57).

- The 2x, 4x and 6x cores load rules are gone, on every platform. Load counts threads that wait for a disk or the network: on
  one 16-core Mac it held waiters for 9 h in 7 days, 7 h of that with the CPU under 50%. The 88% start line, the 90%
  ceiling, the 98% pinned stop, the settle ramp and all memory, swap and disk limits are unchanged.
- Load is still shown in `status`, samples, reports and metrics. Old history with the `load1` blocker still reads and reports.
- Peak cap: a job past its first minute that uses under a quarter of its typical cores now counts at its typical use. Idle jobs
  left the sum after a minute, so a long queue could start many that then all turned CPU-heavy together. The wait reason says
  how much of the sum comes from how many such quiet jobs.
- Job files are version 3: a waiter of an older release, held by its own load rule, never holds back newer jobs.
- Linux: CPU pressure (PSI) is no longer read. It covers the whole host, so another container's quota throttling blocked starts.
- Linux containers: CPU busy is also measured against every cgroup v2 quota above the process (`docker run --cpus`). A container using all of its
  quota looked idle, because `/proc/stat` shows the whole host.

## 0.16.0

Processes that detach from a job (a Gradle daemon) are tied back to it (part of #54).

- Every job's command gets `ADMIT_FAMILY` (the name of its program, `gradlew`) next to `ADMIT_JOB`. Child processes inherit
  both, so admit recognizes a process that left the job's process tree. Its memory and CPU count for the job that started
  it, once, however many jobs use it later.
- History records what a job left running (`left_mem`, and `left_at_peak_mem` at the job's peak), the largest
  size of daemons that earlier jobs of the same family had left (`peak_daemon_mem`), how much those grew
  (`daemon_rise_mem`), and what the user's own processes started during the run without a marker held (`born_outside_mem`,
  an upper bound that includes other programs). Samples record `left`.
- The memory ask: after 3 runs with a daemon, at least one of which left it running, its size (p90 of the last 10) is
  learned apart from the job's own processes. What a running daemon holds is left out of the ask, because it is in use
  already. Only the first job of a program counts on it: beside another running or older waiting job of that program the
  ask has a whole daemon, since one daemon may serve one job at a time. This is settled again until the job starts.
  `admit why` shows the parts and the reason. `--force-mem` is still the exact value.
- `admit status` lists what ended jobs left running, and the memory holders name them ("java (left by gradlew jobs)").
  admit never signals them.
- From other processes' environments admit reads only its own two variables. Nothing else is kept, shown or sent.
- Not covered: processes that launchd starts (simulators, apps under test), a cleared environment, other users' processes.
  So a command sized by its shape still reserves at least 6G for its first 90 s.
- 0.15.0 and this version can run side by side. Direct dependencies are pinned to exact versions.

## 0.15.0

New flag values learn from earlier runs of the same command shape (fixes #53).

- Memory: `xcodebuild` or `./gradlew` with a new `-only-testing:`, `-destination` or `-P` value had no history, so every
  such run was cold and reserved 12G until it ended. After the command itself and its program and subcommand, admit now
  looks at runs in the same repository with the same program, the same flag names and the same action words (at least 3
  runs). The memory ask is the p90 of the last 10 peaks x 1.25, the CPU ask the largest of the runs. The key leaves out
  flag values set apart or after `=` or `:`; a value glued to a single-dash flag (`-pVALUE`) looks like a flag name and
  stays in. The key is never written or shown. Programs that only start another one (`env`, `sh`, `node`, `python`) and
  commands whose action is not clear (`cargo --locked fmt`, `dotenv -e .env -- cargo test`) are not pooled this way.
- The memory of such runs may be outside the process tree (a Gradle daemon, a simulator), so a job sized this way reserves
  at least 6G (a quarter of the machine if that is less) for its first 90 s; after that the machine's available memory
  shows what it really took. `--mem` on such a job works as before.
- Events carry `pool` (where the memory ask came from: `cwd`, `repo`, `program`, `shape`, `hint`, `forced` or `cold`), and
  `reserved_mem` in `started` events is now what the job really holds, the cold reserve included. Raw samples carry
  `hold_mb`, the memory held for running jobs beyond their live use. Old files load, and older versions ignore the fields.
- `admit why` names the new pool and that reserve.
- The replay test learned with a cold ask of 0 and simulated one of 4G; it now uses the real rules and defaults.

## 0.14.1

Disk gate is a fixed 10G floor.

- Disk: a job is held back (exit 75 when it could never fit) only when free disk would fall below its `--disk` request plus a
  fixed 10G floor. It was the request plus 10% of the disk, about 92G on a 926G Mac, which blocked builds with 91 to 95G
  free. Nothing else about disk changes.

## 0.14.0

Cold jobs reserve part of the machine (fixes #49).

- Memory: a job with no history and no `--mem` reserves at least a quarter of the machine's memory, at most 12G (its 2G cold
  default is only a guess), in the admission check and in the hold it keeps from the next job. That hold lasts until the job
  exits or its live memory reaches the reserve, because a cold build may peak minutes in at link. Five cold cargo builds
  started seconds apart on a 47G rig were all admitted because free memory had not yet been touched, and peaked at 46G plus
  swap; now at most three start together there and the rest wait for memory. The cost: a long-running cold job holds its
  reserve until its first run teaches admit its peak. `--mem` and learned peaks are exact and unchanged; the 90% ceiling and
  the safety limits (including the critical-pressure floor) are untouched, and the cold default itself stays 2G.

## 0.13.0

Ceiling 90% and faster ramp for small, short jobs.

- Ceiling: the resource ceiling is 90% (was 95%), a 10% buffer for jobs that grow beyond what was expected. Memory used
  blocks at 90% (was 95%) and the cpu size line is 90% of the cores (was 95%). Jobs start under 88% cpu busy (was 92%), and
  the load1 busy test uses the same 88%. The report target is 85 to 90% and idle-while-waiting is cpu under 90% (was 90 to
  95%). The 98% pinned guard, the load multiples and the memory floors are unchanged and stay above the ceiling. Nothing
  learned is clamped above it: the ceilings are constants, learned values only size asks and peaks.
- Ramp: a small, short job (history: p90 wall 60 s or less, cpu peak 2 cores or less, memory peak 1 GiB or less, not vm work,
  never a cold job) counts as settling for 3 s (was 10 s) and for at most 8 s while below its typical cpu, so the next job
  starts sooner. It also starts up to the 90% ceiling (others under 88%); the size line still applies. Big, cold and
  vm/docker jobs keep their 10 s, 15 s and 30 s windows. Motivated by the 12 h review: idle 53% of the time jobs waited, top
  blockers ramp, cpu, queue, cpu_size and load1, mostly short small jobs.
- Replay bands and the golden report use the 90% ceiling.

## 0.12.0

Size gate and tiny lane follow-ups (fixes #45, refs #44).

- cpu_size (refs #44): the typical use that the size line weighs is learned sooner. From 3 runs of the exact command it is the
  median mean use rounded to the nearest core (was always rounded up). A program pool in the same repo now gives the median of
  its runs, not the largest. Asks, the cold default, live use (never capped) and the safety limits are unchanged. Replay of the
  Mac history, 12 h to 2026-12-01 05:32Z, 0.11.0 against this: oldest-waiter cpu_size block 7634 s to 7464 s. Most of it is
  real: the blocked jobs are cargo builds and clippy runs that measure 6 to 8 cores.
- Tiny lane (#45): a running tiny job takes no lane slot once its wall time passes `TINY_WALL_MS`. One that runs past its
  learned cpu peak keeps its slot but counts at its live cpu there, so it closes the lane to the next tiny job until it
  finishes.

## 0.11.0

Utilization on the Mac and the rig (#40, #41, #42).

- Mac cpu gate (#40): the peak gate no longer sums the reserved asks of jobs under 60 s old. Each counts for the larger of its
  live use and its typical use; the typical is capped at the learned cpu peak (the p90 of its recent runs' peaks, new `Job::cpu_peak`,
  set only from 3 runs), but live use is never capped, so a job recompiling past its history counts in full; a job with no
  history counts its ask, as before. The 2.5x cores cap is unchanged. The same learned peak sizes the settle ramp.
  Measured on the Mac history of 2026-11-30 17:00Z to 2026-12-01 05:00Z, a cargo test asked 13.6 cores and used 2.2.
- `CPU_ADMIT_PCT` is 92 (was 80), inside the 90 to 95% target. The margin stays: the 98% pinned guard, the 95% size line (busy
  plus the job's typical), load 2x cores with cpu 90% or rising, load 4x and 6x cores.
- Wait reasons name the cpu sub-check: `cpu_peaks` (the peak gate), `cpu_pct` (the machine busy line), `cpu_size` (the size
  line), beside `ramp`, `load1` and `cpu` (the pinned guard). History `reasons` and samples carry them, so `admit report` and
  Grafana can break cpu waits down. Older readers that do not know the new names skip those lines; wait for them to upgrade.
- Tiny jobs (#41): a command whose last 10 runs (at least 3, exact command) have a p95 wall time of at most 15 s, a p95 peak
  cpu of at most 1.5 cores and a p95 peak memory of at most 512 MiB is tiny (`history::TINY_*`). A tiny job reserves its measured
  peak (the learned memory peak, the whole cores of the cpu peak), does not queue behind other waiters and skips the cpu peak
  gate, the busy line, the size line and the settle ramp. What it keeps: the cpu pinned guard, the load guards, the memory
  floors, critical pressure and swap-in thrash (with little memory available on Linux; on macOS the critical level always blocks), and its memory peak must fit the memory available
  beyond the 5% slack. Forced or declared asks (`--force-*`, `--mem`) are never tiny. The lane is bounded: the running tiny jobs' cpu peaks sum to at
  most cores/4 and their count stays under cores/2; past either cap a tiny job takes the normal path.
- Why the express lane (0.8.0) did not help `cargo run`: it only relaxes the memory check, so the cpu gates and the queue order
  still held a 2 s job for ~51 s; and a run under a second records no time to memory peak, so the job counted as cold, and a cold
  job never takes the express lane. A job with a learned memory peak is no longer cold.
- Pressure and swap on WSL2 and Linux (#42): critical pressure (PSI `some avg10` 25 or `full avg10` 5, or the macOS level) and swap
  now block only when the memory available is also below 15% of RAM (Linux PSI; the macOS critical level still blocks every start, and swap-in follows the floor on both) (for a start, or the job's ask when larger). A guest with 40 GiB
  of page cache and 90% of RAM available no longer blocks every start. Swap counts swap-in only (`pswpin`, and `Swapins:` on
  macOS); swap-out of cold pages is benign. Labels are `mem_pressure` and `swap` (were `mem_floor`); `mem_floor` is now the 3% and
  15% floors and the used-percent fallback. Without a reading of available memory the old behavior stands.
- `Block` gains an `Unknown` label so a reader never drops events carrying a future label.
- The replay tool reads each run's recorded repo (old worktrees are gone from disk) and tallies what blocks the oldest waiter.

## 0.10.0

Metrics push to VictoriaMetrics (#22, phase 6).

- Set `ADMIT_METRICS_PUSH_URL` (a Prometheus text import endpoint, e.g. `.../api/v1/import/prometheus`) and every usage sample
  is also pushed: one POST per sample, 5 s timeout, gauges with the sample time as an explicit millisecond timestamp, label
  `host` (short machine name, or `ADMIT_METRICS_HOST`). Unset or empty means no push, exactly as before.
- Metrics: `admit_cpu_percent`, `admit_memory_used_bytes`, `admit_memory_total_bytes`, `admit_load1`, `admit_swap_used_bytes`,
  `admit_jobs_running`, `admit_jobs_waiting`, `admit_reserved_cpu`, `admit_reserved_memory_bytes`, `admit_idle_while_waiting`.
  Numbers only: no commands, paths or process names.
- Best effort: a failure is logged once per outage and never fails the sample or delays admission. Unsent samples wait in
  `push-buffer.jsonl` (newest 1440, 12 h at one sample per 30 s) and go out with the next successful push, so a sleeping laptop back-fills.
- `admit service install` copies `ADMIT_METRICS_PUSH_URL` and `ADMIT_METRICS_HOST` from the installing shell into the launchd
  plist or systemd unit and save them in `push.json` in the state directory, so samples taken inside `admit` runs push too (the
  environment wins). A rerun without the variables keeps the saved value; `ADMIT_METRICS_PUSH_URL=` (empty) turns the push off.
  The URL must not contain credentials. Files are rewritten only when their content differs.
- New dependency: ureq 3.5.2 (rustls).

## 0.9.0

Learned memory asks over measured peaks (#37).

- A pooled memory ask (same program and subcommand in the repo, other commands) is the median of the pool, not the largest,
  but never below the cold default unless the whole pool is smaller than it: one 7.5 GiB workspace `cargo test` no longer
  becomes the ask of every other `cargo test` in the repo, and it cannot shrink the ask under the cold default either. The
  learned hold peak of a pooled job is the median.
- A learned memory ask (any pool) is capped at 1.3x the largest of the last 10 measured peaks (an outlier inside those 10
  runs still counts), so a `--mem` hint cannot lift it once there are 3 runs (1 run and `--mem 4G` used to ask 4G). With
  fewer than 3 runs the hint still counts, up to the cold default. The 128 MiB floor and every pressure, swap and load limit are unchanged;
  `--force-mem` is still exact.
- The pool key skips leading flags: `./gradlew --console=plain :app:test` pools with `./gradlew :app:test` (it never pooled).
  A bare flag followed by a word (`make -C dir test`) may own that word, so such a command is not pooled.
- Not changed: a command whose cwd and arguments are unique per run (Bellwether's per-build `docker build`) has no history to match.

## 0.8.1

Docs only. The README says to admit the heavy step, not the whole gate: run `make test` where the Makefile prefixes
heavy commands with `$(ADMIT)`, and wrap bare commands (`admit cargo test`) elsewhere. No code changes.

## 0.8.0

Queue throughput (#23, #24, #25) and the double count (#31).

- Express lane (#23): an ask up to 2 GiB (was 1 GiB) that is also within a quarter of the memory left after holds starts
  under memory pressure warn as well as normal, skipping the warn stagger of sizeable starts. Under warn these starts go
  one per 2 s. Critical pressure, swapping and the 15% available floor still block it.
- Head-of-line (#24): a queue head blocked on memory that would not fit even with every admit job finished (programs outside
  admit hold the memory) no longer holds the queue for followers that end by the head's 30 minute mark (p90 wall time; a
  follower with no duration history is not passed). After 30 minutes the queue drains for it, and with nothing running it
  starts. Other heads keep the 5-minute hold and the duration and never-blocks backfill rules. Rule 0 rarely fires on real data.
- Memory holds (the main waste): a running job with history holds `max(learned peak - live, 0)` (was ask minus live, until
  its learned time to peak); a job with no history holds its ask only through the ramp window (at most 60 s). `make lint`
  asked 13.6-14.4G but peaked at 7.6-10G. A queue head that waits only on other jobs' holds (it fits real free memory and the
  floors pass) no longer holds the queue for its first 30 minutes. The `guard_block` floors, swap, pressure and load limits are unchanged.
- The express-lane 2 s stagger is a ramp wait (`ramp` in `status`, `why` and the report), not `mem`/`mem_warn`.
- A cold job (no history) does not get the express lane at normal pressure either (0.7.0 allowed it there); it goes to the room check.
- Outside-holder sizes are summed per-process RSS, so shared pages count once per process: approximate.
- `admit status` and `admit why` (approximate sizes) list the apps outside admit that hold the most memory when a job is blocked on memory (#25).
- Event readers count each job event once: a file reached through two names, or a line copied between monthly files, no
  longer doubles runs (#31). `history.jsonl` is documented as the learning store, the monthly files as the audit log.
- The replay test now models available memory and warn pressure, and prints the waste.

## 0.7.0

Parts 4 and 5 of the usage report (#22): `admit report`.

- New `admit report [--since DURATION] [--json]` (default 24h; durations also take `w` and `y`). It picks the finest data that
  covers the window (raw to 24 h, 5-minute rollups to 30 d, hourly beyond) and shows utilization (CPU and memory p50 and p95
  against the 90-95% target), busy against idle time, idle while jobs waited, waits by reason and by blocker, top commands by
  run time and wait, ask over peak, outside-program memory, the longest lulls, and hints.
- `--json` is schema `admit.report/1`: sorted keys, seconds and whole numbers, a `coverage` block that says how much of the
  window has data (missing data is reported, never guessed), and `hints` as `{id, severity, message, evidence}`.
- `admit history` is unchanged.
- `source` in the JSON and the "data:" line name the tiers actually read (with slices and seconds) and say when rollups make figures approximate; `coverage.jobs_pct` starts at the first job event, not the first day of its month; edge slices are clipped to the window; files outside the window are not read.

## 0.6.0

Part 1 of the usage report (#22): idle sampling, the richer sample, daily files with rollups, pruning.

- New `admit sample`: writes one usage sample (also when no job runs) at most every 30 s, and leaves a busy machine to the
  in-job sampler. New `admit service install|uninstall`: a launchd agent (`StartInterval 60`) or `systemd --user` timer
  that runs it. Nothing installs it automatically.
- The sample now has available and used memory, swapping, pressure, reserved cores and memory, the jobs' real use, and the
  top three outside processes by RSS. Samples go to `raw/YYYY-MM-DD.jsonl` (35 days) instead of the monthly history file.
  `admit history` reads both, so older data still shows.
- Closed UTC days become 5-minute rollups (`roll5m-YYYY-MM.jsonl`, 13 months) and hourly rollups (`roll1h-YYYY.jsonl`,
  5 years). `history.jsonl` is compacted to the last 20 runs per command and directory. Total under about 60 MB.
- `started` events carry `reserved_cpu` and `reserved_mem` (older lines read as 0).

## 0.5.1

Memory admission over-blocked (#21). Hard limits are unchanged: critical pressure, swapping, the 3% floor, the 15% warn
floor, the 5% slack, holds and the stagger.

- Under warn pressure the "ask over a tenth of available memory waits" rule is gone: below the 15% floor `guard_block`
  already blocks every start, so it only relabelled waits. Above the floor a warn ask has to fit the room check, plus a
  stagger: a sizeable start (ask over 1/8 of available memory, or no history) waits while the asks of sizeable jobs still
  ramping plus its own exceed a quarter of available memory, so herds of mid-size and cold starts go one per window. A job
  ramps until its learned time to peak (60 s without history, at most 60 s), or until its RSS reaches its ask.
- `JOB_VERSION` is 2, so mixed 0.5.0 and 0.5.1 waiters do not queue behind each other. All of the changes in this
  release ship together, by decision (#21 had planned two stages).
- The memory ask is p90 of the last 10 runs with no x1.25 once a command has 5 or more runs (about 10.5G instead of 13.1G
  for a `make lint` peaking at 10.5G). Under 5 runs the x1.25 stays; 1-2 runs and the pooled tier still use the largest.
- A command with no history and no hint asks 2G, not 4G (was 8x a 0.5G `cargo clippy` peak, 6x a 0.7G `cargo test`).
  A cross-repo pool for fresh clones stays with #7.
- History samples record `mem_avail` and `pressure` (normal, warn, critical), and the memory wait reason is split into
  `mem_floor`, `mem_warn` and `mem_room`. `admit history` prints free memory, the warn share and waiting time by check;
  `admit why` prints the free memory, the pressure and the check that blocks. Older history lines without the new fields
  still read.

## 0.5.0

Breaking: renamed from `stokehold` to `admit`, and everything left over from the older name `heavy` is gone.

- The command, the crate and the repo are `admit` (`cargo install --locked admit`). Environment variables are `ADMIT_*`
  (was `STOKEHOLD_*`), jobs get `ADMIT_JOB`, and state lives in `~/.local/state/admit` (was `~/.local/state/stokehold`).
  Nothing of the old name is read, migrated or aliased.
- Removed the `HEAVY_*` environment variables (including `HEAVY_JOB`), the `~/.local/state/heavy` migration and its lock
  file, the `heavy` symlink alias, and `heavy` in the history wrapper list.
- The disk-full error no longer names a person: "Clean up and retry".

## 0.4.16

- Duration-aware backfill (#9). A head waiting on memory no longer holds every younger job after 5 minutes (2026-11-28:
  a 13.9G `make lint test-changed` blocked five 1.5G to 4G jobs for 25 to 50 minutes at 38% CPU). A younger job that
  passes every normal check starts ahead of it if it ends before the head can start (p90 wall time of the exact
  command's last 10 runs, at least 3 runs; the head's start is predicted from the running jobs' p90 ends) or if its ask,
  the head's and the younger running jobs' still fit in RAM minus 5% (the only rule for a job with no duration history).
  After the head has waited 30 minutes (`BACKFILL_STARVE_MS`) only the second rule applies.
- `status`, `why` and the waiter's stderr explain it ("backfilled ahead of <id>: ends before it can start"; a held job says
  "backfill denied: <why>"). New optional job-file field `wall_p90_ms`; 0.4.13 and 0.4.15 binaries ignore it and a file
  without it reads as unknown, so mixed fleets keep working.

## 0.4.15

- `--cpu`, `--mem`, `--vram` and `--disk` are hints, not orders: a hint counts as one extra (oldest) run in the sample the
  learned ask is taken from. With no runs it is the ask; with 3 or more runs it is held inside their range first, so a
  wildly wrong hint no longer moves the ask. Memory keeps p90 x 1.25 of the last 10 values, hint included.
- New `--force-cpu`, `--force-mem`, `--force-vram`, `--force-disk`: the exact value, whatever history says (still clamped
  to the machine; the memory, swap and load guards are unchanged). Each use is printed, recorded in `history.jsonl` and
  the event log, and a forced value over 2x or under 0.5x the recent measured peak prints a warning with both numbers.
- New `stokehold why <cmd...>`: per resource the ask, its source (forced, hint, learned, pooled fallback, cold) and pool,
  the runs behind it, and what admission would say now. It runs the same decision code as a real run and starts nothing.

## 0.4.14

- Moved to goddtriffin/stokehold; no behaviour change.

## 0.4.13

- Memory admission follows pressure, not RAM used %. The machine's available memory is macOS free + speculative +
  purgeable + file-backed pages (`vm_stat`; inactive anonymous heap is not counted) or Linux `MemAvailable`. A job whose
  ask is at most 1/4 of it never waits on memory at normal pressure, whatever the running jobs hold (2026-11-28: a
  0.12 GB `make lint` queued 97.7 s, and about 4h45m of 12h waits were on memory with the CPU idle and RAM p95 at 84%).
  Bigger asks must fit available memory minus 5% of RAM, minus the running jobs' unused reservations (decaying tails
  still capped at 3/4 of what is free). `admit::mem_admit` is a pure function over `MemSnapshot`.
- Guards: critical pressure (macOS level 4, Linux PSI) and active swapping (at least 500 pages/s of swap-in plus
  swap-out between two readings, `vm_stat` or `/proc/vmstat`) block every start; so does available memory under 3% of
  RAM. Warn pressure (macOS level 2, Linux PSI `some avg10` of 10 or more) blocks with under 15% of RAM available, and
  admits only asks of at most 1/10 of the available memory. Without a readable available figure the older used-% logic
  runs.
- Learned memory asks track the recent peak: p90 of the last 10 runs times 1.25, at least 128 MiB (was the median of 20,
  and the maximum across commands for the pooled tier, so `make android_test` asked 6.0 GB for a 2.2 GB peak and
  `make apple-ui-test` 8.0 GB for 5.3 GB). Old high peaks leave the window. CPU asks are unchanged.
- `STOKEHOLD_LIVE` accepts `mem_avail=SIZE` and `mem_swap=1`.

## 0.4.12

- Memory: a job's tree memory is capped at what the machine really uses, live and when learned (Linux: total minus
  available; macOS: app + wired + compressor from `vm_stat`, because sysinfo's available counts active anonymous
  memory and left 20 GB out, so total minus available was 31.8 GB against 50.8 GB really used). Summed RSS counts shared file mappings once per process: on the rig a `make lint` learned 17-19 GB while the
  machine never used over 8 of 32 GB, and `c9-timeouts` waited 4m37s on "mem" at 9-22% RAM used (2026-11-25).
- The machine's memory is read at the same moment as the trees (it was read before the 250 ms sleep).
- CPU: waiters blocked by the CPU (line, load, pinned, settle) re-sample every 2 s instead of 10 s. Waits of 23-30 s at
  47-54% busy came from a 10 s timer and one reading per 10 s in the sustained mean.

## 0.4.11

- Size check uses the learned typical cores, at most `--cpu`. A declared `--cpu 12` is a ceiling: a lint that averaged
  1 core was held at 39% busy because 6 busy cores plus the declared 12 passed 95% (2026-11-24: 9m07s of waiting with
  the CPU idle). `--cpu` alone (a cold job) still counts as the typical size.
- A Docker/VM job keeps `--cpu` as its typical size: its learned mean is only the docker client's, not the VM's work.
- History lookups can fall back to a sibling command (same program and first 2 words), so a flagged job may inherit a
  smaller learned typical. Overload stays bounded by the peak cap, the 80% line and the pinned guard.

## 0.4.10

- Closed-loop admission: a job starts while the measured CPU is under 80%. Learned peak and floor reservations are gone.
- A job settles for 10 s, or its learned time to CPU peak (at most 60 s); cold jobs for at least 15 s, Docker/VM jobs 30 s.
  A job that already uses its typical cores stops settling after 10 s.
- Size check: measured busy cores plus the new job's typical cores stay within 95% of the cores.
- Peak cap: the expected peaks of jobs started in the last 60 s stay within 2.5 x cores.
- Jobs run at nice 10 (`STOKEHOLD_NICE`); Docker/VM jobs run un-niced.
- Job files carry a version (`v`). A waiter from 0.4.9 or earlier never holds the queue for a 0.4.10 waiter.
- Upgrade: while 0.4.9 waiters remain (until each one starts or exits), they judge 0.4.10 jobs by the old rules and
  0.4.10 waiters let them pass, so the machine may briefly over-admit. Upgrade when the queue is quiet.
