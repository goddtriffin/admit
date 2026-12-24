mod admit;
mod cli;
mod error;
mod history;
mod job;
mod log;
mod machine;
mod marks;
#[cfg(test)]
mod overload;
mod push;
#[cfg(test)]
mod replay;
mod report;
mod run;
mod sample;
mod service;
mod sizes;
mod state;
mod stats;
mod status;
mod store;
mod tty;
mod usage;
mod why;

use std::process::ExitCode;

use crate::cli::Command;
use crate::error::Error;
use crate::state::StateDir;

fn real_main() -> Result<u8, Error> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match cli::parse(&args)? {
        Command::Help => {
            println!("{}", cli::USAGE);
            Ok(0)
        }
        Command::Version => {
            println!("admit {}", env!("CARGO_PKG_VERSION"));
            Ok(0)
        }
        Command::Status => {
            status::print(&StateDir::from_env()?)?;
            Ok(0)
        }
        Command::Sample => sample(&StateDir::from_env()?),
        Command::Service { install } => {
            service::run(&StateDir::from_env()?, install)?;
            Ok(0)
        }
        Command::History { since, html } => history(&StateDir::from_env()?, since, html.as_deref()),
        Command::Report { since, json } => {
            let state = StateDir::from_env()?;
            let now = jiff::Timestamp::now().as_millisecond();
            let ms = i64::try_from(since.as_millis())
                .map_err(|_| Error::Usage("--since is too long".into()))?;
            let report = usage::build(state.base(), now - ms, now);
            if json {
                print!("{}", usage::render_json(&report));
            } else {
                print!("{}", usage::render_text(&report));
            }
            Ok(0)
        }
        Command::Why { flags, cmd } => {
            why::print(&StateDir::from_env()?, &flags, &cmd)?;
            Ok(0)
        }
        Command::Run { flags, cmd } => run::run(&StateDir::from_env()?, &flags, &cmd),
    }
}

fn sample(state: &StateDir) -> Result<u8, Error> {
    state.ensure()?;
    let cwd = std::env::current_dir()?;
    let cap = machine::capacity(&cwd)?;
    sample::sample_once(state, &cwd, &cap, sample::Caller::OneShot)?;
    Ok(0)
}

fn history(
    state: &StateDir,
    since: std::time::Duration,
    html: Option<&std::path::Path>,
) -> Result<u8, Error> {
    let now = jiff::Timestamp::now();
    let from = now
        .checked_sub(since)
        .map_err(|e| Error::Usage(format!("--since: {e}")))?;
    let events = log::read_since(state.base(), from);
    let report = report::compute(&events, from.as_millisecond(), now.as_millisecond());
    if let Some(path) = html {
        std::fs::write(path, report::render_html(&report))?;
        println!("{}", std::fs::canonicalize(path)?.display());
    } else {
        print!("{}", report::render_text(&report));
    }
    Ok(0)
}

fn main() -> ExitCode {
    match real_main() {
        Ok(code) => ExitCode::from(code),
        Err(Error::Usage(msg)) => {
            eprintln!("admit: {msg}");
            ExitCode::from(2)
        }
        Err(e) => {
            eprintln!("admit: {e}");
            ExitCode::from(125)
        }
    }
}
