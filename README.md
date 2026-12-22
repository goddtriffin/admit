# admit

admit runs heavy commands (builds, tests, GPU jobs) on a machine shared by several people or agents. It learns what
each command needs, starts it as soon as the machine has room and queues it otherwise, so nobody polls or guesses flags.

## Install

```
cargo install --locked admit
```

To keep it out of the global cargo root, add `--root <dir>` and symlink `<dir>/bin/admit` into a directory on your `PATH`.

## Use

Put `admit` in front of any finite heavy command. The exit code is the command's.

```
admit cargo test
admit npm run build
```

Do not wrap long-running servers, dev servers or watchers: a job holds its reservation until it exits.

## Admit the heavy step, not the gate

Wrap each heavy command (build, test, lint), not a whole `make` target. `admit make test` holds one reservation for the
entire target, including its light steps, so other jobs wait behind it. On 2026-11-29 a gate waited 2h19m behind
whole-gate admits.

Where a Makefile has several steps, let the Makefile admit its own heavy commands and run the target directly:

```make
ADMIT := $(shell command -v admit 2>/dev/null)

test:
	$(ADMIT) cargo test

lint:
	$(ADMIT) cargo clippy --all-targets
```

`make test` then admits only `cargo test`. Without admit installed, `$(ADMIT)` is empty and the command runs as before.
Where there is no such Makefile, wrap each bare command: `admit cargo test`.

Nesting is safe. A command started by admit gets `ADMIT_JOB` in its environment. If `admit` runs inside it while that job
is still running, admit starts the inner command at once under the outer job's reservation and queues nothing. So an
outer `admit make test` over a Makefile that also uses `$(ADMIT)` works, but it still holds the whole gate; avoid it.

## Commands

| Command | Does |
| --- | --- |
| `admit [flags] [--] cmd args...` | run: start now or wait in the queue |
| `admit status` | running and queued jobs, why each waiter waits (with numbers), live CPU, memory and load |
| `admit history [--since 2h\|1d\|7d] [--html PATH]` | how well the machine was used; default 1d |
| `admit report [--since 1h\|24h\|7d\|30d\|1y] [--json]` | busy against idle, the waste (idle while jobs waited), waits by reason, top commands, ask accuracy, outside memory, the longest lulls and hints on what to change; any duration works, default 24h; `--json` is schema `admit.report/1` for agents |
| `admit sample` | writes one usage sample (also while idle) unless one was written in the last 30 s; for the service below, never needed by hand |
| `admit service install\|uninstall` | installs or removes the agent that runs `admit sample` every 60 s: a launchd agent on macOS, a `systemd --user` timer on Linux. No resident daemon |
| `admit why [flags] cmd args...` | where each ask comes from and what admission would say now; starts nothing |

Exit codes: the command's own, `124` timed out (SIGTERM, 10 s grace, then SIGKILL), `75` the disk is too full to ever run it.
When the command exits, its whole process group is killed.

## Flags

Values are exact: cores as a number, memory, VRAM and disk as bytes with a suffix (`512M`, `4G`), timeouts as `90s`, `30m`, `2h`.

| Flag | Meaning |
| --- | --- |
| `--cpu N`, `--mem SIZE`, `--vram SIZE`, `--disk SIZE` | hints: one extra (oldest) run in what admit learned; a learned memory ask never exceeds 1.3x the largest of the last 10 measured peaks (with fewer than 3 runs the hint counts, up to the cold default) |
| `--force-cpu N`, `--force-mem SIZE`, `--force-vram SIZE`, `--force-disk SIZE` | the exact value, whatever history says, clamped to the machine |
| `--timeout DURATION` | kill the job after this long (default 60m, or `ADMIT_TIMEOUT`) |

Each ask comes from, in order: `--force-*`; the peak of past runs of the same command in the same directory, then in the same
repository (any worktree), then of the same program and subcommand, then of at least 3 runs in the repository with the
same program, flag names and action but other values (`xcodebuild -scheme A -only-testing:X test`); else the whole machine's cores and 2G. Hints fade as real
runs arrive. A daemon the command leaves running (Gradle) is learned apart: the ask leaves it out when one
is running that no other job of the program may be using.
Safety limits (memory pressure, swapping, a pinned CPU, disk) apply to forced jobs too.

admit sets `ADMIT_JOB` and `ADMIT_FAMILY` (the program's name) for the command. Processes inherit them, which is how admit
recognizes one that detached from its job. It reads only these two variables from other processes, and never signals a
process it knows only this way.

Other environment: `ADMIT_NICE` (default 10, `0` turns it off), `ADMIT_STATE_DIR` (default `~/.local/state/admit`).

## Usage data

Samples feed `admit history` and live in `~/.local/state/admit` (about 60 MB at most, pruned by count):

- `raw/YYYY-MM-DD.jsonl`: one sample every 30 s while a job runs, every 60 s idle (once the service runs), the newest 35 days.
- `roll5m-YYYY-MM.jsonl`: min, mean and p95 per 5 minutes, written when a UTC day closes; the newest 13 months.
- `roll1h-YYYY.jsonl`: the same per hour; the newest 5 years.
- `history.jsonl` (what admit learns from) keeps the last 20 runs per command and directory. It is the learning store only: every run also writes an event to `history-YYYY-MM.jsonl` (the audit log), so summing both files counts each run twice. `admit report` and `admit history` read only the events, once per job and file.

On Linux the timer runs only while you are logged in unless lingering is on (`sudo loginctl enable-linger $USER`, once; install warns when it is off). WSL also needs `systemd=true` in `/etc/wsl.conf`. Install warns when the binary sits in a `target/` build directory.

Without `admit service install`, samples are still taken (every 30 s) while any `admit` job runs.

## Metrics push

Set `ADMIT_METRICS_PUSH_URL` to a VictoriaMetrics (or any Prometheus text) import URL and each sample is pushed too, so Grafana
can show every machine over a year. Unset means no push. Set it in the shell before `admit service install`: the launchd
plist or systemd unit carries it, and install also saves it (with the host) in `push.json` in the state directory, so samples
taken inside `admit` runs push too. The environment wins over `push.json`. Rerunning install in a shell without the variables
keeps the saved value; `ADMIT_METRICS_PUSH_URL= admit service install` (set, empty) turns the push off and deletes `push.json`.
The URL must not contain credentials: it lands in the plist or unit, the state directory and error messages.

- Gauges, with the sample time as the timestamp, label `host` (the short machine name; override with `ADMIT_METRICS_HOST`):
  `admit_cpu_percent`, `admit_memory_used_bytes`, `admit_memory_total_bytes`, `admit_load1`, `admit_swap_used_bytes`,
  `admit_jobs_running`, `admit_jobs_waiting`, `admit_reserved_cpu`, `admit_reserved_memory_bytes`, `admit_idle_while_waiting`.
- One POST per sample with a 5 s timeout. A failure is logged once and never affects the sample or admission; unsent samples
  wait in `push-buffer.jsonl` (newest 1440, 12 h at one sample per 30 s) and go out with the next push. Only numbers and the host label are sent.

## The report

`admit report --since 7d` reads the finest data that covers the window: raw samples up to 24 h, 5-minute rollups up to 30 days,
hourly rollups beyond. Days without rollups (today) fall back to raw samples. Percentiles from rollups are weighted over bucket
means (CPU p95: over bucket p95s), so they are close, not exact (`source.approximate`). `source.tiers` lists the data actually read. Job figures (commands, waits by job reason, ask/peak) come from
the monthly history files, which keep about 5 months.

Nothing is guessed. `coverage` says how much of the window has samples (`sample_pct`), memory readings (`memory_s`) and job history
(`jobs_pct`); without `admit service install`, idle time is missing. Time is in seconds, memory in MB, percentages whole numbers.
"Waste" is time with a job waiting and CPU under 90% (the ceiling).

`--json` prints sorted keys and the same bytes for the same data. Top level: `schema`, `window`, `source`, `coverage`, `utilization`,
`time`, `waits`, `commands`, `ask_accuracy`, `outside`, `lulls`, `hints`. Each hint is `{id, severity, message, evidence}`
(`severity` is `warn` or `info`; `evidence` holds the numbers behind it; ids with a command look like `ask-over-peak:cargo test`):
`mem-blocked-below-target`, `idle-while-waiting`, `ask-over-peak:<cmd>` (over 1.5x with at least 5 runs and 512M excess; the 3 worst, `flagged_commands` counts all), `fails-fast:<cmd>`
(over 30% of at least 5 runs fail within 30 s), `outside-memory-high` (over 40% of RAM), `idle-empty-queue` (a lull of 1 h or more), `swapping`, `coverage-low`.
`admit history` stays as the per-sample view.

## Best practices

- Pass no flags. The first run of a new command reserves the whole machine's cores, so cold jobs start at least 15 s apart;
  from the second run the ask is measured.
- Pass a hint (`--mem 8G`) only on the first run of something you know is big. After three runs it no longer matters.
- Use `--force-*` only to override a wrong measurement, for instance after a workload shrank for good. admit prints
  a warning when a forced value is over 2x or under 0.5x the recent peak. Remove the flag afterwards.
- Nesting is detected: an `admit` run inside another `admit` job runs straight away without queueing again.
- A job that waits: `admit status` names the blocker with numbers (`cpu`, `mem`, `vram`, a guard, or an older job it
  queues behind). `admit why <cmd>` shows each ask, its source, and the runs behind it.
- Blocked on memory: `admit status` and `admit why` also list the apps outside admit that hold the most memory (top 5, with size, age and CPU: Simulator, Xcode, Chrome). They only report; nothing is signalled or killed. `admit status` also lists what ended jobs left running ("java (left by gradlew jobs)").
- A small job (ask up to 2 GiB and within a quarter of the memory left after holds) starts even under memory pressure warn, one per 2 s; it never starts under critical pressure or swap-in thrash with little memory available (under 15% of RAM, or under its ask).
- A tiny command (its last 10 runs, at least 3: p95 wall time 15 s or less, p95 peak cpu 1.5 cores or less, p95 peak memory 512 MiB or less) reserves its measured peak and starts at once, ahead of the queue and past the cpu gates; the pinned-cpu, memory-floor, pressure and swap guards still apply. A queue head that cannot start now never delays it. A running tiny job leaves the lane, and counts as a normal job, once it runs past 15 s; past its learned cpu peak it keeps its slot at its live cpu. The size gate weighs a command by its typical use: the median of its runs (rounded to the nearest core from 3 runs, up before that); the cold guess is a quarter of the cores. Live use is never capped.
- Memory pressure (PSI on Linux and WSL2) and swap-in block starts only when the memory available is also under 15% of RAM; a guest with a big page cache and plenty available is not short. Swap counts swap-in only, not swap-out of cold pages. The ceiling is 90% of CPU and memory (a 10% buffer for jobs that grow past what was expected): memory used at 90% blocks, the size line is 90% of the cores, and jobs start while the machine is under 88% cpu busy (a small, short job with history, p90 wall 60 s or less, peak 2 cores or less, 1 GiB or less, starts up to 90% and counts as settling for 3 s, not 10 s); `admit report` and the history name the cpu check that held a job (`cpu_peaks`, `cpu_pct`, `cpu_size`, `ramp`; `load1` only in data from before 0.17.0). `cpu_peaks` on a machine that looks idle comes from quiet jobs: running for over a minute, now under a quarter of their typical cores, and counted at typical use because they may wake together; the reason says how many there are and how many cores they count for. The load average is shown and never blocks. In a container with a cpu quota (cgroup v2), cpu busy is also measured against every quota that applies, its parents' included. A queue head that outside programs keep from fitting even when admit is idle lets followers whose expected run (p90, history needed) ends by its 30 minute mark go first; after that the queue drains for it. A head that waits only on other jobs' memory holds (not real free memory or the floors) does not hold the queue for its first 30 minutes. A running job holds its learned peak minus live use, not its full ask; a job with some history but no learned peak holds its ask for at most 60 s. A cold job (no history, no `--mem`) reserves at least a quarter of the machine's memory, at most 12G, and holds what it has not yet used of that until it exits or its live use reaches it, so a herd of cold builds cannot all start while memory is still free; its first run teaches admit the real peak. A command that is new only in its flag values asks for what the others needed, and reserves at least 6G (a quarter of the machine if that is less) for its first 90 s, because the memory of simulators and apps under test, which launchd starts, cannot be tied to the job. If its action is not clear (`cargo --locked fmt`), it counts as unknown.
- `admit history` reports "idle while waiting": time a job waited although the machine had room. It should be near zero. It also shows free memory, the share of samples under warn pressure, and waiting time by memory check (`mem_pressure`, `swap`, `mem_floor`, `mem_warn`, `mem_room`); `admit why` shows the free memory, the pressure and the check that blocks.

## Troubleshooting

- Waits with the CPU idle: run `admit why <cmd>`. A learned ask far above what the command uses means an old peak;
  run the command a few times, or use `--force-mem`.
- Exit 75: free disk space, or lower `--disk`. The disk gate needs the job's `--disk` plus a fixed 10G floor free, whatever the size of the disk.
- Nothing starts and the machine is busy: outside load at 98% CPU or more holds every start by design.
- A stale `running` job after a crash: it disappears on the next run; a dead process never keeps a reservation.

Why it works this way: [DESIGN.md](DESIGN.md).
