use std::path::PathBuf;
use std::time::Duration;

use crate::error::Error;
use crate::sizes::parse_size;

pub const USAGE: &str = "usage: admit [--cpu N] [--mem SIZE] [--vram SIZE] [--disk SIZE] [--timeout DURATION] [--] cmd [args...]\n       --cpu/--mem/--vram/--disk are hints (one extra run in what admit learned); --force-cpu/--force-mem/--force-vram/--force-disk override\n       admit why [flags] cmd [args...]\n       admit status\n       admit history [--since 2h|1d|7d] [--html PATH]\n       admit report [--since 1h|24h|7d|30d|1y] [--json]\n       admit sample\n       admit service install|uninstall";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Flags {
    pub cpu: Option<u32>,
    pub mem: Option<u64>,
    pub vram: Option<u64>,
    pub disk: Option<u64>,
    pub force_cpu: Option<u32>,
    pub force_mem: Option<u64>,
    pub force_vram: Option<u64>,
    pub force_disk: Option<u64>,
    pub timeout: Option<Duration>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    Status,
    Sample,
    Service {
        install: bool,
    },
    History {
        since: Duration,
        html: Option<PathBuf>,
    },
    Report {
        since: Duration,
        json: bool,
    },
    Help,
    Version,
    Why {
        flags: Flags,
        cmd: Vec<String>,
    },
    Run {
        flags: Flags,
        cmd: Vec<String>,
    },
}

pub const DEFAULT_TIMEOUT: Duration = Duration::from_hours(1);

pub const DEFAULT_SINCE: Duration = Duration::from_hours(24);

pub fn parse_duration(text: &str) -> Result<Duration, Error> {
    let t = text.trim();
    let split = t.find(|c: char| !c.is_ascii_digit()).unwrap_or(t.len());
    let (num, unit) = t.split_at(split);
    let n: u64 = num
        .parse()
        .map_err(|_| Error::Usage(format!("not a duration: {text:?} (try 90s, 10m, 2h)")))?;
    match unit {
        "" | "s" => Ok(Duration::from_secs(n)),
        "ms" => Ok(Duration::from_millis(n)),
        "m" => Ok(Duration::from_secs(n * 60)),
        "h" => Ok(Duration::from_secs(n * 3600)),
        "d" => Ok(Duration::from_secs(n * 86_400)),
        "w" => Ok(Duration::from_secs(n * 7 * 86_400)),
        "y" => Ok(Duration::from_secs(n * 365 * 86_400)),
        _ => Err(Error::Usage(format!(
            "not a duration: {text:?} (try 90s, 10m, 2h)"
        ))),
    }
}

impl Flags {
    #[must_use]
    pub fn timeout(&self) -> Duration {
        self.timeout
            .or_else(|| {
                parse_duration(&crate::state::env_var("ADMIT_TIMEOUT")?.into_string().ok()?).ok()
            })
            .unwrap_or(DEFAULT_TIMEOUT)
    }
}

fn parse_history(args: &[String]) -> Result<Command, Error> {
    let (mut since, mut html) = (DEFAULT_SINCE, None);
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let (name, inline) = arg
            .split_once('=')
            .map_or((arg.as_str(), None), |(n, v)| (n, Some(v.to_string())));
        let mut value = || {
            inline
                .clone()
                .or_else(|| it.next().cloned())
                .ok_or_else(|| Error::Usage(format!("{name} needs a value")))
        };
        match name {
            "--since" => since = parse_duration(&value()?)?,
            "--html" => html = Some(PathBuf::from(value()?)),
            _ => {
                return Err(Error::Usage(format!(
                    "admit history: unknown argument {arg:?}\n{USAGE}"
                )));
            }
        }
    }
    Ok(Command::History { since, html })
}

fn parse_report(args: &[String]) -> Result<Command, Error> {
    let (mut since, mut json) = (DEFAULT_SINCE, false);
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let (name, inline) = arg
            .split_once('=')
            .map_or((arg.as_str(), None), |(n, v)| (n, Some(v.to_string())));
        match name {
            "--since" => {
                let v = inline
                    .or_else(|| it.next().cloned())
                    .ok_or_else(|| Error::Usage("--since needs a value".into()))?;
                since = parse_duration(&v)?;
            }
            "--json" if inline.is_none() => json = true,
            _ => {
                return Err(Error::Usage(format!(
                    "admit report: unknown argument {arg:?}\n{USAGE}"
                )));
            }
        }
    }
    if since.is_zero() {
        return Err(Error::Usage("admit report: --since must be over 0".into()));
    }
    Ok(Command::Report { since, json })
}

pub fn parse(args: &[String]) -> Result<Command, Error> {
    if args == ["status"] || args == ["--status"] {
        return Ok(Command::Status);
    }
    if args == ["sample"] {
        return Ok(Command::Sample);
    }
    if args.first().is_some_and(|a| a == "service") {
        return match args.get(1..).unwrap_or_default() {
            [a] if a == "install" => Ok(Command::Service { install: true }),
            [a] if a == "uninstall" => Ok(Command::Service { install: false }),
            _ => Err(Error::Usage(format!(
                "admit service: install or uninstall\n{USAGE}"
            ))),
        };
    }
    if args.first().is_some_and(|a| a == "history") {
        return parse_history(&args[1..]);
    }
    if args.first().is_some_and(|a| a == "report") {
        return parse_report(&args[1..]);
    }
    if args.first().is_some_and(|a| a == "why") {
        return match parse(&args[1..])? {
            Command::Run { flags, cmd } => Ok(Command::Why { flags, cmd }),
            other => Ok(other),
        };
    }
    let mut flags = Flags::default();
    let mut i = 0;
    while let Some(arg) = args.get(i) {
        i += 1;
        if arg == "--" {
            break;
        }
        if arg == "--help" || arg == "-h" {
            return Ok(Command::Help);
        }
        if arg == "--version" || arg == "-V" {
            return Ok(Command::Version);
        }
        let Some(flag) = arg.strip_prefix("--") else {
            i -= 1;
            break;
        };
        let (name, inline) = flag
            .split_once('=')
            .map_or((flag, None), |(n, v)| (n, Some(v.to_string())));
        let value = if let Some(v) = inline {
            v
        } else {
            i += 1;
            args.get(i - 1)
                .cloned()
                .ok_or_else(|| Error::Usage(format!("--{name} needs a value")))?
        };
        let num = |v: &str| {
            v.parse::<u32>()
                .map_err(|_| Error::Usage(format!("--{name}: not a number: {v:?}")))
        };
        match name {
            "cpu" => flags.cpu = Some(num(&value)?),
            "mem" => flags.mem = Some(parse_size(&value)?),
            "vram" => flags.vram = Some(parse_size(&value)?),
            "disk" => flags.disk = Some(parse_size(&value)?),
            "force-cpu" => match num(&value)? {
                0 => return Err(Error::Usage("--force-cpu: must be at least 1".into())),
                n => flags.force_cpu = Some(n),
            },
            "force-mem" => flags.force_mem = Some(parse_size(&value)?),
            "force-vram" => flags.force_vram = Some(parse_size(&value)?),
            "force-disk" => flags.force_disk = Some(parse_size(&value)?),
            "timeout" => flags.timeout = Some(parse_duration(&value)?),
            _ => return Err(Error::Usage(format!("unknown flag --{name}"))),
        }
    }
    let cmd = args.get(i..).unwrap_or_default().to_vec();
    if cmd.is_empty() {
        return Err(Error::Usage(USAGE.to_string()));
    }
    Ok(Command::Run { flags, cmd })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(s: &str) -> Vec<String> {
        s.split_whitespace().map(String::from).collect()
    }

    #[test]
    fn parses_flags_and_command() {
        let Command::Run { flags, cmd } =
            parse(&a("--cpu 8 --mem=2G cargo test --release")).unwrap()
        else {
            panic!()
        };
        assert_eq!((flags.cpu, flags.mem), (Some(8), Some(2 << 30)));
        assert_eq!(cmd, a("cargo test --release"));
    }

    #[test]
    fn force_flags_and_why() {
        let Command::Run { flags, .. } = parse(&a(
            "--mem 1G --force-mem=2G --force-cpu 3 --force-vram 4G --force-disk 5G x",
        ))
        .unwrap() else {
            panic!()
        };
        assert_eq!((flags.mem, flags.force_mem), (Some(1 << 30), Some(2 << 30)));
        assert_eq!(
            (flags.force_cpu, flags.force_vram, flags.force_disk),
            (Some(3), Some(4 << 30), Some(5 << 30))
        );
        let Command::Why { flags, cmd } = parse(&a("why --cpu 2 make test")).unwrap() else {
            panic!()
        };
        assert_eq!((flags.cpu, cmd), (Some(2), a("make test")));
        assert!(parse(&a("why")).is_err());
        assert!(parse(&a("why --force-mem lots x")).is_err());
        assert!(
            parse(&a("--force-cpu 0 x")).is_err(),
            "zero cores is never a valid reservation"
        );
    }

    #[test]
    fn double_dash_ends_flags() {
        let Command::Run { flags, cmd } = parse(&a("-- --cpu 3")).unwrap() else {
            panic!()
        };
        assert_eq!(flags, Flags::default());
        assert_eq!(cmd, a("--cpu 3"));
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("90s").unwrap(), Duration::from_secs(90));
        assert_eq!(parse_duration("10m").unwrap(), Duration::from_secs(600));
        assert_eq!(parse_duration("2h").unwrap(), Duration::from_secs(7200));
        assert_eq!(parse_duration("250ms").unwrap(), Duration::from_millis(250));
        assert!(parse_duration("soon").is_err());
        let Command::Run { flags, .. } = parse(&a("--timeout 5m x")).unwrap() else {
            panic!()
        };
        assert_eq!(flags.timeout(), Duration::from_secs(300));
    }

    #[test]
    fn report_since_and_json() {
        assert_eq!(
            parse(&a("report")).unwrap(),
            Command::Report {
                since: DEFAULT_SINCE,
                json: false
            }
        );
        for (text, secs) in [
            ("1h", 3600),
            ("30d", 30 * 86_400),
            ("1y", 365 * 86_400),
            ("2w", 14 * 86_400),
        ] {
            assert_eq!(
                parse(&a(&format!("report --since {text} --json"))).unwrap(),
                Command::Report {
                    since: Duration::from_secs(secs),
                    json: true
                }
            );
        }
        assert!(parse(&a("report --since=7d")).is_ok());
        assert!(parse(&a("report --since 0s")).is_err());
        assert!(parse(&a("report --since")).is_err());
        assert!(parse(&a("report --bogus")).is_err());
    }

    #[test]
    fn history_since_and_html() {
        assert_eq!(
            parse(&a("history")).unwrap(),
            Command::History {
                since: DEFAULT_SINCE,
                html: None
            }
        );
        assert_eq!(
            parse(&a("history --since 2h")).unwrap(),
            Command::History {
                since: Duration::from_secs(7200),
                html: None
            }
        );
        assert_eq!(
            parse(&a("history --since=1d --html /tmp/x.html")).unwrap(),
            Command::History {
                since: Duration::from_hours(24),
                html: Some("/tmp/x.html".into())
            }
        );
        let Command::History { since, .. } = parse(&a("history --since 7d")).unwrap() else {
            panic!()
        };
        assert_eq!(since, Duration::from_hours(168));
        assert!(parse(&a("history --since soon")).is_err());
        assert!(parse(&a("history --since")).is_err());
        assert!(parse(&a("history --bogus")).is_err());
    }

    #[test]
    fn sample_and_service() {
        assert_eq!(parse(&a("sample")).unwrap(), Command::Sample);
        assert_eq!(
            parse(&a("service install")).unwrap(),
            Command::Service { install: true }
        );
        assert_eq!(
            parse(&a("service uninstall")).unwrap(),
            Command::Service { install: false }
        );
        assert!(parse(&a("service")).is_err());
        assert!(parse(&a("service restart")).is_err());
        assert!(
            parse(&a("sample now")).is_ok(),
            "runs the command `sample now`"
        );
        assert!(matches!(
            parse(&a("-- sample")).unwrap(),
            Command::Run { .. }
        ));
    }

    #[test]
    fn status_and_errors() {
        assert_eq!(parse(&a("status")).unwrap(), Command::Status);
        assert_eq!(parse(&a("--status")).unwrap(), Command::Status);
        assert!(matches!(
            parse(&a("-- status")).unwrap(),
            Command::Run { .. }
        ));
        assert!(parse(&a("--cpu 4")).is_err());
        assert!(parse(&a("--bogus 1 x")).is_err());
        assert!(parse(&a("--mem lots x")).is_err());
    }
}
