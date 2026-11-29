# stokehold

stokehold runs heavy commands (builds, tests, GPU jobs) on a machine shared by several people or agents. It learns what
each command needs, starts it as soon as the machine has room and queues it otherwise, so nobody polls or guesses flags.

## Install

```
cargo install --locked stokehold
```

To keep it out of the global cargo root, add `--root <dir>` and symlink `<dir>/bin/stokehold` into a directory on your `PATH`.

## Use

Put `stokehold` in front of any finite heavy command. The exit code is the command's.

```
stokehold cargo test
stokehold make test
stokehold npm run build
```

Do not wrap long-running servers, dev servers or watchers: a job holds its reservation until it exits.

## Commands

| Command | Does |
| --- | --- |
| `stokehold [flags] [--] cmd args...` | run: start now or wait in the queue |
| `stokehold status` | running and queued jobs, why each waiter waits (with numbers), live CPU, memory and load |
| `stokehold history [--since 2h\|1d\|7d] [--html PATH]` | how well the machine was used; default 1d |
| `stokehold why [flags] cmd args...` | where each ask comes from and what admission would say now; starts nothing |

Exit codes: the command's own, `124` timed out (SIGTERM, 10 s grace, then SIGKILL), `75` the disk is too full to ever run it.
When the command exits, its whole process group is killed.

## Flags

Values are exact: cores as a number, memory, VRAM and disk as bytes with a suffix (`512M`, `4G`), timeouts as `90s`, `30m`, `2h`.

| Flag | Meaning |
| --- | --- |
| `--cpu N`, `--mem SIZE`, `--vram SIZE`, `--disk SIZE` | hints: one extra (oldest) run in what stokehold learned |
| `--force-cpu N`, `--force-mem SIZE`, `--force-vram SIZE`, `--force-disk SIZE` | the exact value, whatever history says, clamped to the machine |
| `--timeout DURATION` | kill the job after this long (default 60m, or `STOKEHOLD_TIMEOUT`) |

Each ask comes from, in order: `--force-*`; the peak of past runs of the same command in the same directory, then in the same
repository (any worktree), then of the same program and subcommand; else the whole machine's cores and 4G. Hints fade as real
runs arrive. Safety limits (memory pressure, swapping, load, disk) apply to forced jobs too.

Other environment: `STOKEHOLD_NICE` (default 10, `0` turns it off), `STOKEHOLD_STATE_DIR` (default `~/.local/state/stokehold`).

## Best practices

- Pass no flags. The first run of a new command reserves the whole machine's cores, so cold jobs start at least 15 s apart;
  from the second run the ask is measured.
- Pass a hint (`--mem 8G`) only on the first run of something you know is big. After three runs it no longer matters.
- Use `--force-*` only to override a wrong measurement, for instance after a workload shrank for good. stokehold prints
  a warning when a forced value is over 2x or under 0.5x the recent peak. Remove the flag afterwards.
- Nesting is detected: a `stokehold` run inside another `stokehold` job runs straight away without queueing again.
- A job that waits: `stokehold status` names the blocker with numbers (`cpu`, `mem`, `vram`, a guard, or an older job it
  queues behind). `stokehold why <cmd>` shows each ask, its source, and the runs behind it.
- `stokehold history` reports "idle while waiting": time a job waited although the machine had room. It should be near zero.

## Troubleshooting

- Waits with the CPU idle: run `stokehold why <cmd>`. A learned ask far above what the command uses means an old peak;
  run the command a few times, or use `--force-mem`.
- Exit 75: free disk space, or lower `--disk`.
- Nothing starts and the machine is busy: outside load at 98% CPU or more holds every start by design.
- A stale `running` job after a crash: it disappears on the next run; a dead process never keeps a reservation.

Why it works this way: [DESIGN.md](DESIGN.md).
