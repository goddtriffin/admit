//! Best-effort push of each usage sample to `VictoriaMetrics` (Prometheus text exposition).
//!
//! Off unless `ADMIT_METRICS_PUSH_URL` is set (or `push.json` in the state directory, written by
//! `admit service install`, holds a URL; the environment wins). One POST per sample, a short timeout, never an error for the
//! caller. A failed sample goes into a small bounded buffer (`push-buffer.jsonl` in the state directory) and
//! rides along with the next successful push, so a sleeping laptop back-fills. Only numbers and the host
//! label leave the machine: no commands, paths or process names.

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::report::{IDLE_CPU_PCT, IDLE_MEM_PCT};
use crate::state::{StateDir, env_var};
use crate::store::Raw;

pub const URL_VAR: &str = "ADMIT_METRICS_PUSH_URL";
pub const HOST_VAR: &str = "ADMIT_METRICS_HOST";
const BUFFER: &str = "push-buffer.jsonl";
const SETTINGS: &str = "push.json";
/// Unsent samples kept: 12 h at one per 30 s.
pub const BUFFER_CAP: usize = 1440;
const TIMEOUT: Duration = Duration::from_secs(5);
const MIB: u64 = 1 << 20;

/// One sample as it is pushed. Bytes, not MB, so the metric units are plain.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Point {
    pub t_ms: i64,
    pub cpu_percent: u64,
    pub memory_used_bytes: u64,
    pub memory_total_bytes: u64,
    pub load1: f64,
    pub swap_used_bytes: u64,
    pub jobs_running: u32,
    pub jobs_waiting: u32,
    pub reserved_cpu: u64,
    pub reserved_memory_bytes: u64,
    pub idle_while_waiting: bool,
}

impl Point {
    #[must_use]
    pub fn from_raw(raw: &Raw, memory_total_bytes: u64, swap_used_bytes: u64) -> Self {
        Self {
            t_ms: raw.t,
            cpu_percent: raw.cpu,
            memory_used_bytes: raw.used_mb * MIB,
            memory_total_bytes,
            load1: raw.load1,
            swap_used_bytes,
            jobs_running: raw.run,
            jobs_waiting: raw.wait,
            reserved_cpu: raw.rsv_cpu,
            reserved_memory_bytes: raw.rsv_mb * MIB,
            idle_while_waiting: raw.wait > 0
                && raw.cpu < IDLE_CPU_PCT
                && raw.mem_pct < IDLE_MEM_PCT,
        }
    }
}

/// Where to push.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Config {
    pub url: String,
    pub host: String,
}

/// Writes `path` through a temporary sibling and a rename, only when the content differs. True when written.
fn write_atomic(path: &Path, text: &str) -> bool {
    if fs::read_to_string(path).is_ok_and(|old| old == text) {
        return false;
    }
    let mut tmp: PathBuf = path.into();
    tmp.set_extension(format!(
        "{}.tmp",
        path.extension().and_then(|e| e.to_str()).unwrap_or("")
    ));
    fs::write(&tmp, text).is_ok() && fs::rename(&tmp, path).is_ok()
}

impl Config {
    /// The environment first, then `push.json` in the state directory. `None` when neither names a URL.
    /// `machine_name` is the fallback host label.
    #[must_use]
    pub fn load(state_base: &Path, machine_name: &str) -> Option<Self> {
        Self::resolve(
            env_var(URL_VAR).and_then(|v| v.into_string().ok()),
            env_var(HOST_VAR).and_then(|v| v.into_string().ok()),
            Self::read_saved(state_base),
            machine_name,
        )
    }

    /// The settings `admit service install` saved, if any.
    #[must_use]
    pub fn read_saved(state_base: &Path) -> Option<Self> {
        serde_json::from_str(&fs::read_to_string(state_base.join(SETTINGS)).ok()?).ok()
    }

    /// Saves the settings for the in-run samplers. Only writes when the content differs.
    pub fn save(&self, state_base: &Path) {
        if let Ok(text) = serde_json::to_string_pretty(self) {
            write_atomic(&state_base.join(SETTINGS), &(text + "\n"));
        }
    }

    /// The explicit way to turn the push off.
    pub fn clear_saved(state_base: &Path) {
        let _ = fs::remove_file(state_base.join(SETTINGS));
    }

    #[must_use]
    pub fn resolve(
        url: Option<String>,
        host: Option<String>,
        saved: Option<Self>,
        machine_name: &str,
    ) -> Option<Self> {
        let clean = |v: Option<String>| v.map(|x| x.trim().to_string()).filter(|x| !x.is_empty());
        let url = clean(url).or_else(|| saved.as_ref().map(|c| c.url.clone()))?;
        if url.is_empty() {
            return None;
        }
        let host = clean(host)
            .or_else(|| saved.map(|c| c.host).filter(|h| !h.is_empty()))
            .unwrap_or_else(|| short_host(machine_name));
        Some(Self { url, host })
    }
}

/// `Todds-MacBook.local` becomes `Todds-MacBook`.
#[must_use]
pub fn short_host(name: &str) -> String {
    let short = name.split('.').next().unwrap_or(name).trim();
    if short.is_empty() {
        "unknown".into()
    } else {
        short.into()
    }
}

fn label(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

/// Prometheus text exposition, gauges with explicit millisecond timestamps. Same input, same bytes.
#[must_use]
pub fn exposition(host: &str, points: &[Point]) -> String {
    let host = label(host);
    let mut out = String::new();
    for p in points {
        let rows: [(&str, String); 10] = [
            ("admit_cpu_percent", p.cpu_percent.to_string()),
            ("admit_memory_used_bytes", p.memory_used_bytes.to_string()),
            ("admit_memory_total_bytes", p.memory_total_bytes.to_string()),
            ("admit_load1", p.load1.to_string()),
            ("admit_swap_used_bytes", p.swap_used_bytes.to_string()),
            ("admit_jobs_running", p.jobs_running.to_string()),
            ("admit_jobs_waiting", p.jobs_waiting.to_string()),
            ("admit_reserved_cpu", p.reserved_cpu.to_string()),
            (
                "admit_reserved_memory_bytes",
                p.reserved_memory_bytes.to_string(),
            ),
            (
                "admit_idle_while_waiting",
                u8::from(p.idle_while_waiting).to_string(),
            ),
        ];
        for (name, value) in rows {
            let _ = writeln!(out, "{name}{{host=\"{host}\"}} {value} {}", p.t_ms);
        }
    }
    out
}

fn read_buffer(path: &Path) -> Vec<Point> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

fn write_buffer(path: &Path, points: &[Point]) {
    let keep = &points[points.len().saturating_sub(BUFFER_CAP)..];
    let text: String = keep
        .iter()
        .filter_map(|p| serde_json::to_string(p).ok())
        .map(|l| l + "\n")
        .collect();
    write_atomic(path, &text);
}

/// The unsent samples plus this one, oldest first, at most [`BUFFER_CAP`].
#[must_use]
pub fn pending(buffered: Vec<Point>, current: Point) -> Vec<Point> {
    let mut all = buffered;
    all.push(current);
    let drop = all.len().saturating_sub(BUFFER_CAP);
    all.drain(..drop);
    all
}

fn post(cfg: &Config, body: &str) -> Result<(), String> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(TIMEOUT))
        .build()
        .into();
    agent
        .post(&cfg.url)
        .header("Content-Type", "text/plain; version=0.0.4")
        .send(body)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// Pushes `point` (and anything buffered). Never fails: a failure is logged once per outage and the samples
/// wait in the buffer. The buffer is read and written under the state lock; the POST is outside every lock.
pub fn push(state: &StateDir, cfg: &Config, point: Point) {
    let path = state.base().join(BUFFER);
    let locked = |f: &dyn Fn() -> Vec<Point>| {
        let _lock = state.lock().ok();
        f()
    };
    let buffered = locked(&|| read_buffer(&path));
    let was_failing = !buffered.is_empty();
    let all = pending(buffered, point);
    let sent = post(cfg, &exposition(&cfg.host, &all));
    if let Err(e) = &sent
        && !was_failing
    {
        eprintln!("admit: metrics push failed (will retry with the next sample): {e}");
    }
    // Merge with whatever another process buffered meanwhile.
    locked(&|| {
        let mut now = read_buffer(&path);
        now.retain(|p| !all.iter().any(|a| a.t_ms == p.t_ms));
        if sent.is_ok() {
            if now.is_empty() {
                let _ = fs::remove_file(&path);
            } else {
                write_buffer(&path, &now);
            }
        } else {
            now.extend(all.iter().cloned());
            now.sort_by_key(|p| p.t_ms);
            write_buffer(&path, &now);
        }
        Vec::new()
    });
}

/// Reads the machine totals and pushes. Does nothing without a configured URL.
pub fn push_sample(state: &StateDir, raw: &Raw) {
    let name = sysinfo::System::host_name().unwrap_or_default();
    let Some(cfg) = Config::load(state.base(), &name) else {
        return;
    };
    let Ok(mut sys) = sysinfo::System::new() else {
        return;
    };
    sys.refresh_memory();
    push(
        state,
        &cfg,
        Point::from_raw(raw, sys.total_memory(), sys.used_swap()),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn raw() -> Raw {
        Raw {
            t: 1_700_000_000_000,
            cpu: 40,
            mem_pct: 50,
            used_mb: 1024,
            avail_mb: None,
            swap: false,
            press: 0,
            load1: 2.5,
            run: 1,
            wait: 2,
            blocked: BTreeMap::new(),
            rsv_cpu: 800,
            rsv_mb: 2048,
            hold_mb: None,
            job_cpu_pct: 10,
            job_mb: 5,
            daemon_mb: None,
            top_outside: vec![],
        }
    }

    fn point(t: i64) -> Point {
        Point {
            t_ms: t,
            ..Point::from_raw(&raw(), 16 << 30, 1 << 20)
        }
    }

    #[test]
    fn the_exposition_is_gauges_with_a_host_label_and_the_sample_time() {
        let text = exposition(
            "admit-pr-test",
            &[Point::from_raw(&raw(), 16 << 30, 1 << 20)],
        );
        let want = "\
admit_cpu_percent{host=\"admit-pr-test\"} 40 1700000000000
admit_memory_used_bytes{host=\"admit-pr-test\"} 1073741824 1700000000000
admit_memory_total_bytes{host=\"admit-pr-test\"} 17179869184 1700000000000
admit_load1{host=\"admit-pr-test\"} 2.5 1700000000000
admit_swap_used_bytes{host=\"admit-pr-test\"} 1048576 1700000000000
admit_jobs_running{host=\"admit-pr-test\"} 1 1700000000000
admit_jobs_waiting{host=\"admit-pr-test\"} 2 1700000000000
admit_reserved_cpu{host=\"admit-pr-test\"} 800 1700000000000
admit_reserved_memory_bytes{host=\"admit-pr-test\"} 2147483648 1700000000000
admit_idle_while_waiting{host=\"admit-pr-test\"} 1 1700000000000
";
        assert_eq!(text, want);
        assert_eq!(
            text,
            exposition("admit-pr-test", &[point(1_700_000_000_000)])
        );
    }

    #[test]
    fn several_samples_are_one_body_oldest_first_and_labels_are_escaped() {
        let text = exposition("a\"b", &[point(1), point(2)]);
        assert_eq!(text.lines().count(), 20);
        assert!(text.lines().next().unwrap().ends_with(" 1"));
        assert!(text.lines().last().unwrap().ends_with(" 2"));
        assert!(text.contains("{host=\"a\\\"b\"}"));
    }

    #[test]
    fn idle_while_waiting_needs_a_waiter_and_a_machine_with_room() {
        let mut r = raw();
        assert!(Point::from_raw(&r, 1, 0).idle_while_waiting);
        r.wait = 0;
        assert!(!Point::from_raw(&r, 1, 0).idle_while_waiting);
        r.wait = 1;
        r.cpu = 95;
        assert!(!Point::from_raw(&r, 1, 0).idle_while_waiting);
    }

    #[test]
    fn unset_or_empty_url_means_no_push() {
        assert_eq!(Config::resolve(None, None, None, "m"), None);
        assert_eq!(Config::resolve(Some("  ".into()), None, None, "m"), None);
    }

    #[test]
    fn host_defaults_to_the_short_machine_name_and_can_be_overridden() {
        let url = Some("https://x/api".to_string());
        let c = Config::resolve(url.clone(), None, None, "Todds-MacBook.local").unwrap();
        assert_eq!(
            (c.url.as_str(), c.host.as_str()),
            ("https://x/api", "Todds-MacBook")
        );
        let c = Config::resolve(url.clone(), Some("rig".into()), None, "other").unwrap();
        assert_eq!(c.host, "rig");
        let c = Config::resolve(url, Some(" ".into()), None, "").unwrap();
        assert_eq!(c.host, "unknown");
    }

    #[test]
    fn the_buffer_is_bounded_and_keeps_the_newest() {
        let old: Vec<Point> = (0..i64::try_from(BUFFER_CAP).unwrap() + 5)
            .map(point)
            .collect();
        let all = pending(old, point(9_999));
        assert_eq!(all.len(), BUFFER_CAP);
        assert_eq!(all.last().unwrap().t_ms, 9_999);
        assert_eq!(all[0].t_ms, 6);
    }

    #[test]
    fn a_failed_push_is_buffered_and_never_panics() {
        let t = tempfile::tempdir().unwrap();
        // Port 1 on loopback refuses at once: no real network is used.
        let cfg = Config {
            url: "http://127.0.0.1:1/api/v1/import/prometheus".into(),
            host: "h".into(),
        };
        let state = StateDir::at(t.path().to_path_buf());
        push(&state, &cfg, point(1));
        push(&state, &cfg, point(2));
        let buffered = read_buffer(&t.path().join(BUFFER));
        assert_eq!(buffered.iter().map(|p| p.t_ms).collect::<Vec<_>>(), [1, 2]);
    }

    #[test]
    fn saved_settings_apply_when_the_environment_is_silent_and_the_environment_wins() {
        let saved = Config {
            url: "https://saved/x".into(),
            host: "rig".into(),
        };
        let c = Config::resolve(None, None, Some(saved.clone()), "m").unwrap();
        assert_eq!(c, saved);
        let c =
            Config::resolve(Some("https://env/x".into()), None, Some(saved.clone()), "m").unwrap();
        assert_eq!((c.url.as_str(), c.host.as_str()), ("https://env/x", "rig"));
        let c = Config::resolve(None, Some("other".into()), Some(saved), "m").unwrap();
        assert_eq!(
            (c.url.as_str(), c.host.as_str()),
            ("https://saved/x", "other")
        );
    }

    #[test]
    fn settings_are_saved_atomically_once_and_can_be_cleared() {
        let t = tempfile::tempdir().unwrap();
        assert_eq!(Config::read_saved(t.path()), None);
        let cfg = Config {
            url: "https://h/x".into(),
            host: "h".into(),
        };
        cfg.save(t.path());
        assert_eq!(Config::read_saved(t.path()), Some(cfg.clone()));
        let path = t.path().join(SETTINGS);
        assert!(!write_atomic(&path, &fs::read_to_string(&path).unwrap()));
        assert!(!t.path().join("push.json.tmp").exists());
        Config::clear_saved(t.path());
        assert_eq!(Config::read_saved(t.path()), None);
    }
}
