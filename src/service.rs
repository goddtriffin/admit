//! `admit service install|uninstall`: runs `admit sample` every 60 s from a launchd agent (macOS) or a
//! systemd user timer (Linux). No resident daemon. Rendering and file writes are separate from the
//! `launchctl`/`systemctl` calls so they can be tested.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::error::Error;
use crate::state::StateDir;

pub const LABEL: &str = "com.goddtriffin.admit.sample";
pub const INTERVAL_S: u32 = 60;
const UNIT: &str = "admit-sample";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    Mac,
    Linux,
}

impl Platform {
    #[must_use]
    pub const fn current() -> Self {
        if cfg!(target_os = "macos") {
            Self::Mac
        } else {
            Self::Linux
        }
    }
}

fn xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// The launchd agent. `state_dir` is passed on only when it is not the default.
#[must_use]
pub fn plist(exe: &Path, state_dir: Option<&Path>) -> String {
    let env = state_dir.map_or_else(String::new, |d| {
        format!(
            "\t<key>EnvironmentVariables</key>\n\t<dict>\n\t\t<key>ADMIT_STATE_DIR</key>\n\t\t<string>{}</string>\n\t</dict>\n",
            xml(&d.display().to_string())
        )
    });
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
<plist version=\"1.0\">\n<dict>\n\
\t<key>Label</key>\n\t<string>{LABEL}</string>\n\
\t<key>ProgramArguments</key>\n\t<array>\n\t\t<string>{}</string>\n\t\t<string>sample</string>\n\t</array>\n\
{env}\
\t<key>StartInterval</key>\n\t<integer>{INTERVAL_S}</integer>\n\
\t<key>RunAtLoad</key>\n\t<true/>\n\
\t<key>ProcessType</key>\n\t<string>Background</string>\n\
\t<key>LowPriorityIO</key>\n\t<true/>\n\
</dict>\n</plist>\n",
        xml(&exe.display().to_string())
    )
}

fn quote(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

#[must_use]
pub fn systemd_service(exe: &Path, state_dir: Option<&Path>) -> String {
    let env = state_dir.map_or_else(String::new, |d| {
        format!(
            "Environment={}\n",
            quote(&format!("ADMIT_STATE_DIR={}", d.display()))
        )
    });
    format!(
        "[Unit]\nDescription=admit usage sample\n\n[Service]\nType=oneshot\n{env}ExecStart={} sample\nNice=10\n",
        quote(&exe.display().to_string())
    )
}

#[must_use]
pub fn systemd_timer() -> String {
    format!(
        "[Unit]\nDescription=admit usage sample every {INTERVAL_S} s\n\n[Timer]\nOnBootSec={INTERVAL_S}s\nOnUnitActiveSec={INTERVAL_S}s\nAccuracySec=1s\nUnit={UNIT}.service\n\n[Install]\nWantedBy=timers.target\n"
    )
}

/// The files for one platform, as (path, content), sorted by path.
#[must_use]
pub fn files(
    platform: Platform,
    home: &Path,
    exe: &Path,
    state_dir: Option<&Path>,
) -> Vec<(PathBuf, String)> {
    let mut v = match platform {
        Platform::Mac => vec![(
            home.join(format!("Library/LaunchAgents/{LABEL}.plist")),
            plist(exe, state_dir),
        )],
        Platform::Linux => {
            let dir = home.join(".config/systemd/user");
            vec![
                (
                    dir.join(format!("{UNIT}.service")),
                    systemd_service(exe, state_dir),
                ),
                (dir.join(format!("{UNIT}.timer")), systemd_timer()),
            ]
        }
    };
    v.sort();
    v
}

/// Writes the files that differ; returns how many changed.
pub fn write_files(files: &[(PathBuf, String)]) -> Result<usize, Error> {
    let mut changed = 0;
    for (path, text) in files {
        if fs::read_to_string(path).is_ok_and(|old| old == *text) {
            continue;
        }
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        fs::write(path, text)?;
        changed += 1;
    }
    Ok(changed)
}

fn remove_files(files: &[(PathBuf, String)]) -> usize {
    files
        .iter()
        .filter(|(p, _)| fs::remove_file(p).is_ok())
        .count()
}

fn sh(program: &str, args: &[&str]) -> bool {
    Command::new(program)
        .args(args)
        .output()
        .is_ok_and(|o| o.status.success())
}

fn uid() -> Option<String> {
    let o = Command::new("id").arg("-u").output().ok()?;
    o.status
        .success()
        .then(|| String::from_utf8_lossy(&o.stdout).trim().to_string())
}

fn load(platform: Platform, files: &[(PathBuf, String)], changed: bool) -> Result<(), Error> {
    match platform {
        Platform::Mac => {
            let domain = format!(
                "gui/{}",
                uid().ok_or_else(|| Error::Probe("id -u failed".into()))?
            );
            let plist = files[0].0.display().to_string();
            let target = format!("{domain}/{LABEL}");
            let loaded = sh("launchctl", &["print", &target]);
            if loaded && !changed {
                return Ok(());
            }
            if loaded {
                sh("launchctl", &["bootout", &target]);
            }
            if sh("launchctl", &["bootstrap", &domain, &plist]) {
                Ok(())
            } else {
                Err(Error::Probe(format!(
                    "launchctl bootstrap {domain} {plist} failed"
                )))
            }
        }
        Platform::Linux => {
            if changed {
                sh("systemctl", &["--user", "daemon-reload"]);
            }
            if sh(
                "systemctl",
                &["--user", "enable", "--now", &format!("{UNIT}.timer")],
            ) {
                Ok(())
            } else {
                Err(Error::Probe("systemctl --user enable --now failed".into()))
            }
        }
    }
}

fn unload(platform: Platform) {
    match platform {
        Platform::Mac => {
            if let Some(uid) = uid() {
                sh("launchctl", &["bootout", &format!("gui/{uid}/{LABEL}")]);
            }
        }
        Platform::Linux => {
            sh(
                "systemctl",
                &["--user", "disable", "--now", &format!("{UNIT}.timer")],
            );
        }
    }
}

pub fn run(state: &StateDir, install: bool) -> Result<(), Error> {
    let platform = Platform::current();
    let home = PathBuf::from(
        std::env::var_os("HOME").ok_or_else(|| Error::Usage("HOME is not set".into()))?,
    );
    let exe = std::env::current_exe()?.canonicalize()?;
    let custom = crate::state::env_var("ADMIT_STATE_DIR").map(|_| state.base().to_path_buf());
    let files = files(platform, &home, &exe, custom.as_deref());
    if install {
        let changed = write_files(&files)?;
        load(platform, &files, changed > 0)?;
        println!("installed: admit sample every {INTERVAL_S} s");
    } else {
        unload(platform);
        let removed = remove_files(&files);
        if platform == Platform::Linux && removed > 0 {
            sh("systemctl", &["--user", "daemon-reload"]);
        }
        println!("uninstalled ({removed} file(s) removed)");
    }
    for (p, _) in &files {
        println!("{}", p.display());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_plist_runs_admit_sample_every_60_seconds() {
        let p = plist(Path::new("/opt/a&b/admit"), None);
        assert!(p.contains("<key>StartInterval</key>\n\t<integer>60</integer>"));
        assert!(p.contains("<string>/opt/a&amp;b/admit</string>\n\t\t<string>sample</string>"));
        assert!(!p.contains("ADMIT_STATE_DIR"));
        let p = plist(Path::new("/x/admit"), Some(Path::new("/s")));
        assert!(p.contains("<key>ADMIT_STATE_DIR</key>\n\t\t<string>/s</string>"));
        assert_eq!(p, plist(Path::new("/x/admit"), Some(Path::new("/s"))));
    }

    #[test]
    fn the_systemd_units_are_a_oneshot_and_a_timer() {
        let s = systemd_service(Path::new("/x/admit"), None);
        assert!(s.contains("Type=oneshot") && s.contains("ExecStart=\"/x/admit\" sample"));
        assert!(systemd_timer().contains("OnUnitActiveSec=60s"));
        assert!(systemd_timer().contains("Unit=admit-sample.service"));
    }

    #[test]
    fn files_are_written_once_and_a_second_run_changes_nothing() {
        let t = tempfile::tempdir().unwrap();
        for platform in [Platform::Mac, Platform::Linux] {
            let f = files(platform, t.path(), Path::new("/x/admit"), None);
            assert_eq!(write_files(&f).unwrap(), f.len());
            assert_eq!(write_files(&f).unwrap(), 0);
            assert!(f.iter().all(|(p, _)| p.starts_with(t.path()) && p.exists()));
            assert!(f.is_sorted());
            assert_eq!(remove_files(&f), f.len());
            assert_eq!(remove_files(&f), 0);
        }
    }
}
