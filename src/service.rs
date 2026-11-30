//! `admit service install|uninstall`: runs `admit sample` every 60 s from a launchd agent (macOS) or a
//! systemd user timer (Linux). No resident daemon. Rendering and file writes are separate from the
//! `launchctl`/`systemctl` calls so they can be tested.

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::error::Error;
use crate::state::StateDir;

pub const LABEL: &str = "com.goddtriffin.admit.sample";
pub const INTERVAL_S: u32 = 60;
const UNIT: &str = "admit-sample";
const BOOTSTRAP_TRIES: u32 = 5;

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

/// The variables the installed job carries: `ADMIT_STATE_DIR` when it is not the default, and the metrics
/// push settings when they are set in the installing shell. Sorted by name.
#[must_use]
pub fn job_env(
    state_dir: Option<&Path>,
    metrics: Option<&crate::push::Config>,
) -> Vec<(String, String)> {
    let mut v: Vec<(String, String)> = [
        (
            state_dir.map(|d| d.display().to_string()),
            "ADMIT_STATE_DIR",
        ),
        (metrics.map(|m| m.url.clone()), crate::push::URL_VAR),
        (metrics.map(|m| m.host.clone()), crate::push::HOST_VAR),
    ]
    .into_iter()
    .filter_map(|(val, name)| val.filter(|x| !x.is_empty()).map(|x| (name.to_string(), x)))
    .collect();
    v.sort();
    v
}

/// The push settings an install carries and saves to the state directory (`push.json`, read by in-run samplers
/// whose shells lack the variables). The installing shell wins; when it sets nothing the saved value stays, and
/// `ADMIT_METRICS_PUSH_URL=` (set, empty) is the explicit way to turn the push off. Uninstall leaves it alone.
fn metrics_settings(state: &StateDir, install: bool) -> Option<crate::push::Config> {
    if !install {
        return crate::push::Config::read_saved(state.base());
    }
    settings_for_install(
        state.base(),
        std::env::var_os(crate::push::URL_VAR).and_then(|v| v.into_string().ok()),
        crate::state::env_var(crate::push::HOST_VAR).and_then(|v| v.into_string().ok()),
        &sysinfo::System::host_name().unwrap_or_default(),
    )
}

/// `url_env` is the raw variable: `Some("")` disables, `None` keeps what is saved.
fn settings_for_install(
    base: &Path,
    url_env: Option<String>,
    host_env: Option<String>,
    machine_name: &str,
) -> Option<crate::push::Config> {
    use crate::push::Config;
    if url_env.as_deref().is_some_and(|u| u.trim().is_empty()) {
        Config::clear_saved(base);
        return None;
    }
    let cfg = Config::resolve(url_env, host_env, Config::read_saved(base), machine_name)?;
    cfg.save(base);
    Some(cfg)
}

/// The launchd agent.
#[must_use]
pub fn plist(exe: &Path, envs: &[(String, String)]) -> String {
    let env = if envs.is_empty() {
        String::new()
    } else {
        let items = envs.iter().fold(String::new(), |mut acc, (k, v)| {
            let _ = writeln!(acc, "\t\t<key>{k}</key>\n\t\t<string>{}</string>", xml(v));
            acc
        });
        format!("\t<key>EnvironmentVariables</key>\n\t<dict>\n{items}\t</dict>\n")
    };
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
pub fn systemd_service(exe: &Path, envs: &[(String, String)]) -> String {
    let env = envs.iter().fold(String::new(), |mut acc, (k, v)| {
        let _ = writeln!(acc, "Environment={}", quote(&format!("{k}={v}")));
        acc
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
    envs: &[(String, String)],
) -> Vec<(PathBuf, String)> {
    let mut v = match platform {
        Platform::Mac => vec![(
            home.join(format!("Library/LaunchAgents/{LABEL}.plist")),
            plist(exe, envs),
        )],
        Platform::Linux => {
            let dir = home.join(".config/systemd/user");
            vec![
                (
                    dir.join(format!("{UNIT}.service")),
                    systemd_service(exe, envs),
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

/// A user timer stops when the last login session ends unless lingering is on. Never enabled from here
/// (it needs sudo): only checked and reported.
fn linger_warning() -> Option<String> {
    let user = Command::new("id").arg("-un").output().ok()?;
    let user = String::from_utf8_lossy(&user.stdout).trim().to_string();
    let out = Command::new("loginctl")
        .args(["show-user", &user, "-p", "Linger"])
        .output()
        .ok()?;
    linger_message(&String::from_utf8_lossy(&out.stdout), &user)
}

#[must_use]
pub fn linger_message(show_user: &str, user: &str) -> Option<String> {
    show_user.trim().eq("Linger=no").then(|| {
        format!(
            "admit: warning: lingering is off, so the timer runs only while {user} is logged in. Run `sudo loginctl enable-linger {user}` once (WSL also needs systemd=true in /etc/wsl.conf)."
        )
    })
}

/// Warns when the agent would point into a build directory that `cargo clean` deletes.
#[must_use]
pub fn build_dir_warning(exe: &Path) -> Option<String> {
    exe.components()
        .any(|c| c.as_os_str() == "target")
        .then(|| {
            format!(
                "admit: warning: {} is inside a build directory; install a release binary elsewhere and rerun `admit service install` from it.",
                exe.display()
            )
        })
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
                // "not loaded" is fine: the goal is only that it is gone before bootstrap.
                sh("launchctl", &["bootout", &target]);
            }
            // bootout can return before the job is gone, so bootstrap is retried briefly.
            let up = (0..BOOTSTRAP_TRIES).any(|i| {
                if i > 0 {
                    std::thread::sleep(std::time::Duration::from_millis(500));
                }
                sh("launchctl", &["bootstrap", &domain, &plist])
            });
            if up {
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
            let timer = format!("{UNIT}.timer");
            if sh("systemctl", &["--user", "enable", "--now", &timer]) {
                if changed {
                    sh("systemctl", &["--user", "restart", &timer]);
                }
                if let Some(w) = linger_warning() {
                    eprintln!("{w}");
                }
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
    if let Some(w) = build_dir_warning(&exe) {
        eprintln!("{w}");
    }
    let custom = crate::state::env_var("ADMIT_STATE_DIR").map(|_| state.base().to_path_buf());
    let envs = job_env(custom.as_deref(), metrics_settings(state, install).as_ref());
    let files = files(platform, &home, &exe, &envs);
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
        let p = plist(Path::new("/opt/a&b/admit"), &[]);
        assert!(p.contains("<key>StartInterval</key>\n\t<integer>60</integer>"));
        assert!(p.contains("<string>/opt/a&amp;b/admit</string>\n\t\t<string>sample</string>"));
        assert!(!p.contains("ADMIT_STATE_DIR"));
        let envs = job_env(Some(Path::new("/s")), None);
        let p = plist(Path::new("/x/admit"), &envs);
        assert!(p.contains("<key>ADMIT_STATE_DIR</key>\n\t\t<string>/s</string>"));
        assert_eq!(p, plist(Path::new("/x/admit"), &envs));
    }

    #[test]
    fn the_metrics_settings_are_carried_into_both_units_when_set() {
        let cfg = crate::push::Config {
            url: "https://h:8447/api/v1/import/prometheus".into(),
            host: "rig".into(),
        };
        let envs = job_env(None, Some(&cfg));
        assert_eq!(envs.len(), 2);
        assert!(envs.is_sorted());
        let p = plist(Path::new("/x/admit"), &envs);
        assert!(p.contains(
            "<key>ADMIT_METRICS_PUSH_URL</key>\n\t\t<string>https://h:8447/api/v1/import/prometheus</string>"
        ));
        assert!(p.contains("<key>ADMIT_METRICS_HOST</key>\n\t\t<string>rig</string>"));
        let s = systemd_service(Path::new("/x/admit"), &envs);
        assert!(s.contains("Environment=\"ADMIT_METRICS_HOST=rig\"\n"));
        assert!(s.contains("Environment=\"ADMIT_METRICS_PUSH_URL=https://h:8447"));
        assert_eq!(p, plist(Path::new("/x/admit"), &envs));
        assert_eq!(job_env(None, None).len(), 0);
        assert!(!plist(Path::new("/x/admit"), &[]).contains("ADMIT_METRICS"));
    }

    #[test]
    fn the_systemd_units_are_a_oneshot_and_a_timer() {
        let s = systemd_service(Path::new("/x/admit"), &[]);
        assert!(s.contains("Type=oneshot") && s.contains("ExecStart=\"/x/admit\" sample"));
        assert!(systemd_timer().contains("OnUnitActiveSec=60s"));
        assert!(systemd_timer().contains("Unit=admit-sample.service"));
    }

    #[test]
    fn warnings_for_lingering_and_build_dirs() {
        assert!(
            linger_message("Linger=no\n", "todd")
                .unwrap()
                .contains("enable-linger todd")
        );
        assert!(linger_message("Linger=yes\n", "todd").is_none());
        assert!(build_dir_warning(Path::new("/r/target/debug/admit")).is_some());
        assert!(build_dir_warning(Path::new("/home/t/.local/bin/admit")).is_none());
    }

    #[test]
    fn files_are_written_once_and_a_second_run_changes_nothing() {
        let t = tempfile::tempdir().unwrap();
        for platform in [Platform::Mac, Platform::Linux] {
            let f = files(platform, t.path(), Path::new("/x/admit"), &[]);
            assert_eq!(write_files(&f).unwrap(), f.len());
            assert_eq!(write_files(&f).unwrap(), 0);
            assert!(f.iter().all(|(p, _)| p.starts_with(t.path()) && p.exists()));
            assert!(f.is_sorted());
            assert_eq!(remove_files(&f), f.len());
            assert_eq!(remove_files(&f), 0);
        }
    }

    #[test]
    fn install_keeps_the_saved_push_url_unless_told_to_disable_it() {
        use crate::push::Config;
        let t = tempfile::tempdir().unwrap();
        let url = Some("https://h/x".to_string());
        let c = settings_for_install(t.path(), url, Some("rig".into()), "m").unwrap();
        assert_eq!(Config::read_saved(t.path()), Some(c.clone()));
        // A shell without the variables does not drop it.
        assert_eq!(settings_for_install(t.path(), None, None, "m"), Some(c));
        // An empty variable is the explicit off switch.
        assert_eq!(
            settings_for_install(t.path(), Some(String::new()), None, "m"),
            None
        );
        assert_eq!(Config::read_saved(t.path()), None);
        assert_eq!(settings_for_install(t.path(), None, None, "m"), None);
    }
}
