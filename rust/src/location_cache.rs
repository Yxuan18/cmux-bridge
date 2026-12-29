//! Short-lived cache of resolved cmux session locations.
//!
//! `session/list` already ran `cmux sessions list` and has just resolved every
//! live session; cc-connect's follow-up `session/resume` (possibly in a fresh
//! ACP child) can reuse that result instead of spawning `cmux sessions list`
//! again. A cache entry is used only after re-validating all of:
//!   - the process is alive, its command is still claude, and its kernel
//!     start time (sec + usec) matches what was recorded;
//!   - `surface.input_state` for the recorded surface answers for that exact
//!     surface (and the RPC works now);
//!   - the entry is within `location_ttl` (default 120 s; 0 disables cache).
//!
//! Any mismatch falls back to the full `discovery::find_live` path.

use crate::config::Config;
use crate::discovery::{self, compute_state, CmuxError, LiveSession};
use crate::state;
use crate::util::{local_iso, now_secs};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

const CACHE_FILE: &str = "locations.json";
const CACHE_LOCK: &str = "location-cache";

#[derive(Debug, Clone, PartialEq)]
pub struct LocationEntry {
    pub session_id: String,
    pub surface_id: String,
    pub workspace_id: String,
    pub cwd: String,
    pub name: String,
    pub pid: i64,
    pub start_sec: u64,
    pub start_usec: u64,
    pub updated_at: f64,
    pub updated_at_iso: String,
    pub transcript_path: String,
    pub hook_lifecycle: String,
    pub cached_at: f64,
}

/// Kernel process start time on macOS, used as a PID-reuse guard.
#[cfg(target_os = "macos")]
pub fn proc_start(pid: i64) -> Option<(u64, u64)> {
    if pid <= 0 || pid > i32::MAX as i64 {
        return None;
    }
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let n = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDTBSDINFO,
            0,
            &mut info as *mut libc::proc_bsdinfo as *mut libc::c_void,
            size,
        )
    };
    if n != size || info.pbi_pid != pid as u32 || info.pbi_start_tvsec == 0 {
        return None;
    }
    Some((info.pbi_start_tvsec, info.pbi_start_tvusec))
}

#[cfg(not(target_os = "macos"))]
pub fn proc_start(_pid: i64) -> Option<(u64, u64)> {
    None
}

fn cache_path(cfg: &Config) -> PathBuf {
    cfg.state_dir.join(CACHE_FILE)
}

fn entry_from_live(live: &LiveSession, start: (u64, u64), now: f64) -> LocationEntry {
    LocationEntry {
        session_id: live.session_id.clone(),
        surface_id: live.surface_id.clone(),
        workspace_id: live.workspace_id.clone(),
        cwd: live.cwd.clone(),
        name: live.name.clone(),
        pid: live.pid,
        start_sec: start.0,
        start_usec: start.1,
        updated_at: live.updated_at,
        updated_at_iso: live.updated_at_iso.clone(),
        transcript_path: live.transcript_path.clone(),
        hook_lifecycle: live.hook_lifecycle.clone(),
        cached_at: now,
    }
}

fn entry_to_value(e: &LocationEntry) -> Value {
    let mut m = Map::new();
    m.insert("session_id".into(), Value::String(e.session_id.clone()));
    m.insert("surface_id".into(), Value::String(e.surface_id.clone()));
    m.insert("workspace_id".into(), Value::String(e.workspace_id.clone()));
    m.insert("cwd".into(), Value::String(e.cwd.clone()));
    m.insert("name".into(), Value::String(e.name.clone()));
    m.insert("pid".into(), Value::from(e.pid));
    m.insert("start_sec".into(), Value::from(e.start_sec));
    m.insert("start_usec".into(), Value::from(e.start_usec));
    m.insert("updated_at".into(), Value::from(e.updated_at));
    m.insert(
        "updated_at_iso".into(),
        Value::String(e.updated_at_iso.clone()),
    );
    m.insert(
        "transcript_path".into(),
        Value::String(e.transcript_path.clone()),
    );
    m.insert(
        "hook_lifecycle".into(),
        Value::String(e.hook_lifecycle.clone()),
    );
    m.insert("cached_at".into(), Value::from(e.cached_at));
    Value::Object(m)
}

fn entry_from_value(v: &Value) -> Option<LocationEntry> {
    let o = v.as_object()?;
    let s = |k: &str| o.get(k).and_then(Value::as_str).map(str::to_string);
    let session_id = s("session_id")?;
    let surface_id = s("surface_id")?;
    if !discovery::valid_uuid(&session_id) || !discovery::valid_uuid(&surface_id) {
        return None;
    }
    Some(LocationEntry {
        session_id,
        surface_id,
        workspace_id: s("workspace_id")?,
        cwd: s("cwd")?,
        name: s("name")?,
        pid: o.get("pid").and_then(Value::as_i64)?,
        start_sec: o.get("start_sec").and_then(Value::as_u64)?,
        start_usec: o.get("start_usec").and_then(Value::as_u64)?,
        updated_at: o.get("updated_at").and_then(Value::as_f64).unwrap_or(0.0),
        updated_at_iso: s("updated_at_iso")?,
        transcript_path: s("transcript_path")?,
        hook_lifecycle: s("hook_lifecycle")?,
        cached_at: o.get("cached_at").and_then(Value::as_f64)?,
    })
}

fn load_all(cfg: &Config) -> BTreeMap<String, LocationEntry> {
    let mut out = BTreeMap::new();
    let Ok(txt) = fs::read_to_string(cache_path(cfg)) else {
        return out;
    };
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&txt) else {
        return out;
    };
    for (k, v) in map {
        if let Some(e) = entry_from_value(&v) {
            if e.session_id.eq_ignore_ascii_case(&k) {
                out.insert(k.to_ascii_lowercase(), e);
            }
        }
    }
    out
}

/// Store resolved live sessions. Best-effort: callers log failures but never
/// fail the request because the cache could not be written.
pub fn remember_many(cfg: &Config, live: &[LiveSession]) -> Result<(), String> {
    if cfg.location_ttl <= 0.0 || live.is_empty() {
        return Ok(());
    }
    let now = now_secs();
    let mut fresh: Vec<LocationEntry> = Vec::new();
    for l in live {
        let Some(start) = proc_start(l.pid) else {
            continue;
        };
        if l.session_id.is_empty() || l.surface_id.is_empty() {
            continue;
        }
        fresh.push(entry_from_live(l, start, now));
    }
    if fresh.is_empty() {
        return Ok(());
    }
    let dir = crate::util::ensure_state_dir(cfg)
        .map_err(|e| format!("location cache state dir: {}", e))?;
    state::with_flock(cfg, CACHE_LOCK, || -> Result<(), String> {
        let mut map = load_all(cfg);
        for e in fresh {
            map.insert(e.session_id.to_ascii_lowercase(), e);
        }
        // Keep only recent entries; this file is a hint, never authoritative.
        let cutoff = now - 3600.0;
        map.retain(|_, e| e.cached_at >= cutoff);
        while map.len() > 128 {
            let oldest = map
                .iter()
                .min_by(|a, b| a.1.cached_at.total_cmp(&b.1.cached_at))
                .map(|(k, _)| k.clone());
            match oldest {
                Some(k) => {
                    map.remove(&k);
                }
                None => break,
            }
        }
        let mut obj = Map::new();
        for (k, e) in &map {
            obj.insert(k.clone(), entry_to_value(e));
        }
        let text = serde_json::to_string(&Value::Object(obj))
            .map_err(|e| format!("location cache encode: {}", e))?;
        let tmp = dir.join("locations.tmp");
        fs::write(&tmp, text).map_err(|e| format!("location cache write: {}", e))?;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
        fs::rename(&tmp, cache_path(cfg)).map_err(|e| format!("location cache rename: {}", e))?;
        Ok(())
    })
    .map_err(|e| format!("location cache lock: {}", e))?
}

pub fn remember(cfg: &Config, live: &LiveSession) -> Result<(), String> {
    remember_many(cfg, std::slice::from_ref(live))
}

fn get_fresh(cfg: &Config, session_id: &str) -> Option<LocationEntry> {
    if cfg.location_ttl <= 0.0 {
        return None;
    }
    let e = load_all(cfg).remove(&session_id.to_ascii_lowercase())?;
    if !e.session_id.eq_ignore_ascii_case(session_id) {
        return None;
    }
    let age = now_secs() - e.cached_at;
    if age < -60.0 || age > cfg.location_ttl {
        return None;
    }
    Some(e)
}

/// Validate a cached entry against fresh kernel + cmux observations. Returns
/// None on any mismatch so the caller runs the full lookup.
fn validate(cfg: &Config, e: &LocationEntry) -> Option<LiveSession> {
    if !discovery::valid_uuid(&e.session_id) || !discovery::valid_uuid(&e.surface_id) {
        return None;
    }
    if !discovery::pid_alive(e.pid) || !discovery::is_claude_process(e.pid) {
        return None;
    }
    let start = proc_start(e.pid)?;
    if start != (e.start_sec, e.start_usec) {
        return None;
    }
    let (ist, st) = discovery::input_state_detail(cfg, &e.surface_id);
    if st != "ok" {
        return None;
    }
    let ist = ist?;
    // The cached hook_lifecycle can be stale (up to location_ttl). If the
    // current input_state lifecycle contradicts a recorded running/idle hook
    // state, do not trust the cached lifecycle: fall back to a fresh sessions
    // list so the busy/idle decision sees both sources updated together.
    let lc = ist.get("lifecycle").and_then(Value::as_str);
    if matches!(e.hook_lifecycle.as_str(), "running" | "idle")
        && matches!(lc, Some("running" | "idle"))
        && Some(e.hook_lifecycle.as_str()) != lc
    {
        return None;
    }
    let state = compute_state(&e.hook_lifecycle, Some(&ist)).to_string();
    Some(LiveSession {
        session_id: e.session_id.clone(),
        surface_id: e.surface_id.clone(),
        workspace_id: e.workspace_id.clone(),
        cwd: e.cwd.clone(),
        name: e.name.clone(),
        state,
        pid: e.pid,
        updated_at: e.updated_at,
        updated_at_iso: if e.updated_at_iso.is_empty() {
            local_iso(e.updated_at)
        } else {
            e.updated_at_iso.clone()
        },
        transcript_path: e.transcript_path.clone(),
        hook_lifecycle: e.hook_lifecycle.clone(),
    })
}

/// `find_live` with a revalidated short-lived cache. Any cache miss/mismatch
/// runs the full `cmux sessions list` path and refreshes the cache.
pub fn find_live_cached(cfg: &Config, session_id: &str) -> Result<Option<LiveSession>, CmuxError> {
    if !discovery::valid_uuid(session_id) {
        return Ok(None);
    }
    if let Some(e) = get_fresh(cfg, session_id) {
        if let Some(live) = validate(cfg, &e) {
            return Ok(Some(live));
        }
    }
    let found = discovery::find_live(cfg, session_id)?;
    if let Some(live) = &found {
        let _ = remember(cfg, live);
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{cfg_for, temp_dir, write_file};
    use serde_json::json;
    use std::os::unix::fs::PermissionsExt;
    use std::process::{Command, Stdio};

    const SID: &str = "11111111-2222-3333-4444-555555555555";
    const SFACE: &str = "AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE";

    #[test]
    fn proc_start_is_stable_for_current_process() {
        if cfg!(target_os = "macos") {
            let pid = std::process::id() as i64;
            let a = proc_start(pid).expect("proc start");
            let b = proc_start(pid).expect("proc start");
            assert_eq!(a, b);
            assert!(a.0 > 0);
            assert!(proc_start(0).is_none());
        }
    }

    #[test]
    fn cache_entry_round_trip_and_ttl() {
        let dir = temp_dir("cmux-bridge-loc-");
        let mut cfg = cfg_for(&dir);
        cfg.location_ttl = 120.0;
        let live = LiveSession {
            session_id: SID.to_string(),
            surface_id: SFACE.to_string(),
            workspace_id: "W".to_string(),
            cwd: "/x".to_string(),
            name: "chat".to_string(),
            state: "等待输入".to_string(),
            pid: 123,
            updated_at: 1.0,
            updated_at_iso: local_iso(1.0),
            transcript_path: "/tmp/t".to_string(),
            hook_lifecycle: "idle".to_string(),
        };
        // remember_many needs a real process; fake it through the private entry path
        let now = now_secs();
        let e = entry_from_live(&live, (10, 20), now);
        let text =
            serde_json::to_string(&json!({SID.to_ascii_lowercase(): entry_to_value(&e)})).unwrap();
        std::fs::create_dir_all(&cfg.state_dir).unwrap();
        write_file(&cache_path(&cfg), &text);
        let got = get_fresh(&cfg, SID).expect("fresh");
        assert_eq!(got.pid, 123);
        assert_eq!(got.start_sec, 10);
        cfg.location_ttl = 0.0;
        assert!(get_fresh(&cfg, SID).is_none());
        // expired
        cfg.location_ttl = 0.001;
        let old = entry_from_live(&live, (10, 20), now - 5.0);
        let text = serde_json::to_string(&json!({SID.to_ascii_lowercase(): entry_to_value(&old)}))
            .unwrap();
        write_file(&cache_path(&cfg), &text);
        assert!(get_fresh(&cfg, SID).is_none());
    }

    #[test]
    fn find_live_cached_avoids_second_sessions_list_then_falls_back_on_stale_start() {
        let dir = temp_dir("cmux-bridge-loc-e2e-");
        let link = dir.join("claude");
        let _ = std::os::unix::fs::symlink("/bin/sleep", &link);
        let mut child = Command::new(&link)
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn fake claude");
        let pid = child.id() as i64;
        let script = dir.join("cmux");
        let body = format!(
            r#"#!/bin/sh
d="{}"
printf '%s\n' "$*" >> "$d/log"
case "$1" in
  sessions) cat "$d/sessions.json" ;;
  rpc)
    sid=$(printf '%s' "$3" | sed -n 's/.*"surface_id"[ ]*:[ ]*"\([^"]*\)".*/\1/p')
    cat "$d/state_$sid.json" ;;
esac
"#,
            dir.display()
        );
        write_file(&script, &body);
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let transcript = dir.join("t.jsonl");
        write_file(&transcript, "");
        write_file(
            &dir.join("sessions.json"),
            &json!({"sessions": [{
                "agent": "claude", "active_for_surface": true,
                "session_id": SID, "surface_id": SFACE, "workspace_id": "W",
                "cwd": "/x", "pid": pid, "agent_lifecycle": "idle",
                "updated_at_unix": 1798350000.0, "transcript_path": transcript
            }]})
            .to_string(),
        );
        write_file(
            &dir.join(format!("state_{}.json", SFACE)),
            &json!({"surface_id": SFACE, "state": "empty", "lifecycle": "idle", "agent": true})
                .to_string(),
        );
        let mut cfg = cfg_for(&dir);
        cfg.cmux_bin = script.to_string_lossy().into_owned();
        cfg.cmux_socket = None;
        cfg.location_ttl = 120.0;

        let first = find_live_cached(&cfg, SID).unwrap().expect("first");
        assert_eq!(first.session_id, SID);
        let log1 = std::fs::read_to_string(dir.join("log")).unwrap_or_default();
        let n1 = log1
            .lines()
            .filter(|l| l.split_whitespace().next() == Some("sessions"))
            .count();
        assert_eq!(n1, 1, "{}", log1);

        let second = find_live_cached(&cfg, SID).unwrap().expect("second");
        assert_eq!(second.session_id, SID);
        let log2 = std::fs::read_to_string(dir.join("log")).unwrap_or_default();
        let n2 = log2
            .lines()
            .filter(|l| l.split_whitespace().next() == Some("sessions"))
            .count();
        assert_eq!(n2, 1, "cache hit must not list again: {}", log2);

        // Current input_state lifecycle contradicting the cached hook lifecycle
        // must also fall back (prevents a stale busy/idle decision).
        write_file(
            &dir.join(format!("state_{}.json", SFACE)),
            &json!({"surface_id": SFACE, "state": "empty", "lifecycle": "running", "agent": true})
                .to_string(),
        );
        let fourth = find_live_cached(&cfg, SID).unwrap().expect("fourth");
        assert_eq!(fourth.session_id, SID);
        let log4 = std::fs::read_to_string(dir.join("log")).unwrap_or_default();
        let n4 = log4
            .lines()
            .filter(|l| l.split_whitespace().next() == Some("sessions"))
            .count();
        assert_eq!(n4, 2, "stale hook lifecycle must fall back: {}", log4);
        write_file(
            &dir.join(format!("state_{}.json", SFACE)),
            &json!({"surface_id": SFACE, "state": "empty", "lifecycle": "idle", "agent": true})
                .to_string(),
        );

        // Tamper the cached kernel start time: must fall back to sessions list.
        let p = cache_path(&cfg);
        let mut v: Value = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        let key = SID.to_ascii_lowercase();
        v[key]["start_sec"] = Value::from(1u64);
        write_file(&p, &v.to_string());
        let third = find_live_cached(&cfg, SID).unwrap().expect("third");
        assert_eq!(third.session_id, SID);
        let log3 = std::fs::read_to_string(dir.join("log")).unwrap_or_default();
        let n3 = log3
            .lines()
            .filter(|l| l.split_whitespace().next() == Some("sessions"))
            .count();
        assert_eq!(n3, 3, "stale start time must fall back: {}", log3);

        let _ = child.kill();
        let _ = child.wait();
    }
}
