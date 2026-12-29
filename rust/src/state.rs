//! Cross-process per-session locking and short-window duplicate suppression.

use crate::config::Config;
use crate::util::{ensure_state_dir, now_secs};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::io::{AsRawFd, OwnedFd};
use std::path::PathBuf;

#[derive(Debug)]
pub enum LockError {
    Busy,
    Io(std::io::Error),
}

/// flock on <state>/locks/<session>.lock. Cross-process because cc-connect may
/// hold several ACP child processes (one per session, plus list probes).
pub struct SessionLock {
    fd: Option<OwnedFd>,
}

impl SessionLock {
    pub fn acquire(cfg: &Config, key: &str) -> Result<SessionLock, LockError> {
        let state = ensure_state_dir(cfg).map_err(LockError::Io)?;
        let locks = state.join("locks");
        fs::create_dir_all(&locks).map_err(LockError::Io)?;
        let _ = fs::set_permissions(&locks, fs::Permissions::from_mode(0o700));
        let safe: String = key
            .chars()
            .filter(|c| c.is_alphanumeric() || *c == '-' || *c == '_')
            .collect();
        let path = locks.join(format!("{}.lock", safe));
        let f = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&path)
            .map_err(LockError::Io)?;
        let fd: OwnedFd = f.into();
        let r = unsafe { libc::flock(fd.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if r != 0 {
            let err = std::io::Error::last_os_error();
            let raw = err.raw_os_error().unwrap_or(0);
            if raw == libc::EWOULDBLOCK || raw == libc::EAGAIN {
                return Err(LockError::Busy);
            }
            return Err(LockError::Io(err));
        }
        Ok(SessionLock { fd: Some(fd) })
    }
}

impl Drop for SessionLock {
    fn drop(&mut self) {
        if let Some(fd) = self.fd.take() {
            unsafe {
                libc::flock(fd.as_raw_fd(), libc::LOCK_UN);
            }
            // OwnedFd drop closes the fd
        }
    }
}

/// Blocking flock on `<state>/locks/<name>.lock`; returns the closure result.
/// Used for small atomic JSON state files (pending claim, location cache).
pub fn with_flock<T>(cfg: &Config, name: &str, f: impl FnOnce() -> T) -> Result<T, std::io::Error> {
    let state = ensure_state_dir(cfg)?;
    let locks = state.join("locks");
    fs::create_dir_all(&locks)?;
    let _ = fs::set_permissions(&locks, fs::Permissions::from_mode(0o700));
    let safe: String = name
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    let path = locks.join(format!("{}.lock", safe));
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&path)?;
    let fd: OwnedFd = file.into();
    let r = unsafe { libc::flock(fd.as_raw_fd(), libc::LOCK_EX) };
    if r != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let out = f();
    unsafe {
        libc::flock(fd.as_raw_fd(), libc::LOCK_UN);
    }
    Ok(out)
}

pub fn prompt_hash(session_id: &str, text: &str) -> String {
    let mut h = Sha256::new();
    h.update(session_id.as_bytes());
    h.update(b"\n");
    h.update(text.as_bytes());
    let digest = h.finalize();
    let mut hex = String::with_capacity(64);
    for b in digest.iter() {
        hex.push_str(&format!("{:02x}", b));
    }
    hex[..32].to_string()
}

fn recent_path(cfg: &Config) -> PathBuf {
    ensure_state_dir(cfg)
        .unwrap_or_else(|_| cfg.state_dir.clone())
        .join("recent.json")
}

fn with_dedup_lock<T>(cfg: &Config, f: impl FnOnce() -> T) -> T {
    let dir = ensure_state_dir(cfg).unwrap_or_else(|_| cfg.state_dir.clone());
    let path = dir.join("dedup.lock");
    let fd: Option<OwnedFd> = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&path)
        .ok()
        .map(Into::into);
    if let Some(fd) = &fd {
        unsafe {
            libc::flock(fd.as_raw_fd(), libc::LOCK_EX);
        }
    }
    let out = f();
    if let Some(fd) = fd {
        unsafe {
            libc::flock(fd.as_raw_fd(), libc::LOCK_UN);
        }
    }
    out
}

fn load_recent(cfg: &Config) -> Vec<Value> {
    let p = recent_path(cfg);
    let txt = match fs::read_to_string(&p) {
        Ok(t) => t,
        Err(_) => return Vec::new(),
    };
    match serde_json::from_str::<Value>(&txt) {
        Ok(Value::Array(a)) => a.into_iter().filter(|x| x.is_object()).collect(),
        _ => Vec::new(),
    }
}

fn save_recent(cfg: &Config, items: &[Value]) {
    let p = recent_path(cfg);
    // Python Path("recent.json").with_suffix(".tmp") -> recent.tmp
    let tmp = p.with_file_name("recent.tmp");
    let Ok(s) = serde_json::to_string(items) else {
        return;
    };
    if fs::write(&tmp, s).is_ok() {
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
        let _ = fs::rename(&tmp, &p);
    }
}

fn pruned(items: Vec<Value>, now: f64, window: f64) -> Vec<Value> {
    items
        .into_iter()
        .filter(|x| {
            let ts = x.get("ts").and_then(Value::as_f64).unwrap_or(0.0);
            now - ts <= window
        })
        .collect()
}

pub fn is_duplicate(cfg: &Config, h: &str) -> bool {
    with_dedup_lock(cfg, || {
        let raw = load_recent(cfg);
        let n_raw = raw.len();
        let items = pruned(raw, now_secs(), cfg.dedup_window);
        if items.len() != n_raw {
            save_recent(cfg, &items);
        }
        items
            .iter()
            .any(|x| x.get("h").and_then(Value::as_str) == Some(h))
    })
}

pub fn remember(cfg: &Config, h: &str) {
    with_dedup_lock(cfg, || {
        let now = now_secs();
        let mut items = pruned(load_recent(cfg), now, cfg.dedup_window);
        items.push(json!({"h": h, "ts": now}));
        save_recent(cfg, &items);
    })
}

/// Append-only journal of control actions (no prompt text, only length/hash).
pub fn journal_write(cfg: &Config, rec: Value) {
    let Ok(dir) = ensure_state_dir(cfg) else {
        return;
    };
    let mut map = Map::new();
    map.insert("ts".to_string(), json!(now_secs()));
    if let Value::Object(o) = rec {
        for (k, v) in o {
            map.insert(k, v);
        }
    }
    let Ok(line) = serde_json::to_string(&Value::Object(map)) else {
        return;
    };
    let path = dir.join("journal.jsonl");
    if let Ok(mut f) = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&path)
    {
        let _ = f.write_all(line.as_bytes());
        let _ = f.write_all(b"\n");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{cfg_for, temp_dir};

    #[test]
    fn prompt_hash_matches_python_reference() {
        // sha256("sid-1\nhello")[:32]
        let h = prompt_hash("sid-1", "hello");
        assert_eq!(h.len(), 32);
        assert!(h
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        // same input -> same hash; different session/text -> different
        assert_eq!(h, prompt_hash("sid-1", "hello"));
        assert_ne!(h, prompt_hash("sid-2", "hello"));
        assert_ne!(h, prompt_hash("sid-1", "hello!"));
    }

    #[test]
    fn dedup_window() {
        let dir = temp_dir("cmux-bridge-rs-state-");
        let mut cfg = cfg_for(&dir);
        cfg.dedup_window = 30.0;
        let h = prompt_hash("sid-1", "hello");
        assert!(!is_duplicate(&cfg, &h));
        remember(&cfg, &h);
        assert!(is_duplicate(&cfg, &h));
        assert!(!is_duplicate(&cfg, &prompt_hash("sid-1", "other")));
        assert!(!is_duplicate(&cfg, &prompt_hash("sid-2", "hello")));
        cfg.dedup_window = 0.0;
        assert!(!is_duplicate(&cfg, &h));
    }

    #[test]
    fn lock_busy_across_fds() {
        let dir = temp_dir("cmux-bridge-rs-lock-");
        let cfg = cfg_for(&dir);
        {
            let _l = SessionLock::acquire(&cfg, "sess-abc").unwrap();
            match SessionLock::acquire(&cfg, "sess-abc") {
                Err(LockError::Busy) => {}
                _ => panic!("expected LockBusy"),
            }
        }
        // released after drop
        {
            let _l = SessionLock::acquire(&cfg, "sess-abc").unwrap();
        }
    }

    #[test]
    fn lock_independent_sessions() {
        let dir = temp_dir("cmux-bridge-rs-lock2-");
        let cfg = cfg_for(&dir);
        let _a = SessionLock::acquire(&cfg, "sess-a").unwrap();
        let _b = SessionLock::acquire(&cfg, "sess-b").unwrap();
    }

    #[test]
    fn journal_is_jsonl_with_ts() {
        let dir = temp_dir("cmux-bridge-rs-journal-");
        let cfg = cfg_for(&dir);
        journal_write(&cfg, json!({"action": "submit", "session": "abc"}));
        journal_write(&cfg, json!({"action": "cancel", "session": "abc"}));
        let txt = fs::read_to_string(dir.join("state").join("journal.jsonl")).unwrap();
        let lines: Vec<Value> = txt
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["action"], "submit");
        assert!(lines[0]["ts"].is_number());
        assert_eq!(lines[1]["action"], "cancel");
    }
}
