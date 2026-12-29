//! Ownership-safe adoption of existing cmux sessions under cc-connect >= 1.5.8.
//!
//! cc-connect 1.5.8 filters ACP sessions fail-closed: only agent session IDs
//! tracked in its own session store are visible to /list, /switch, /delete and
//! the session picker. The bridge cannot invent ownership, but cc-connect's own
//! `session/new` path records whatever session ID the ACP agent returns. So an
//! existing untracked cmux session can be adopted through the sanctioned path:
//!
//!   /cmux claim <short-id>   (in a currently bound cc-connect conversation)
//!   /new + first message     (cc-connect calls ACP session/new)
//!
//! `session/new` consumes the one-shot pending claim, re-validates that the
//! target is still live/idle and still untracked, then returns that existing
//! session UUID. cc-connect records it as the new conversation's agent session
//! ID, making it genuinely owned (not an alias). Any validation failure fails
//! closed: no new workspace is spawned and no message is sent.

use crate::config::Config;
use crate::discovery::{self, LiveSession};
use crate::state;
use crate::util::now_secs;
use serde_json::Value;
use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;

const PENDING_FILE: &str = "pending_claim.json";
const PENDING_LOCK: &str = "pending-claim";

#[derive(Debug, Clone, PartialEq)]
pub struct PendingClaim {
    pub session_id: String,
    pub surface_id: String,
    pub created_at: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectError {
    Invalid,
    None,
    Ambiguous,
}

/// Lowercase hex prefix of a session UUID (8 chars), shown to the phone as a
/// stable short code. Never used as a target without re-resolving live.
pub fn short_code(session_id: &str) -> String {
    let s: String = session_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(8)
        .collect();
    s.to_ascii_lowercase()
}

fn pending_path(cfg: &Config) -> PathBuf {
    cfg.state_dir.join(PENDING_FILE)
}

fn collect_ids(session: &Value, out: &mut HashSet<String>) {
    let Some(obj) = session.as_object() else {
        return;
    };
    if let Some(id) = obj.get("agent_session_id").and_then(Value::as_str) {
        let id = id.trim();
        if !id.is_empty() {
            out.insert(id.to_ascii_lowercase());
        }
    }
    if let Some(arr) = obj.get("past_agent_session_ids").and_then(Value::as_array) {
        for v in arr {
            if let Some(id) = v.as_str() {
                let id = id.trim();
                if !id.is_empty() {
                    out.insert(id.to_ascii_lowercase());
                }
            }
        }
    }
}

/// Read cc-connect's session store(s) read-only and return every tracked agent
/// session ID (current + past, all projects/users). Only IDs are extracted;
/// message text, names, and user metadata are never used or logged.
pub fn tracked_session_ids(cfg: &Config) -> Result<HashSet<String>, String> {
    let dir = &cfg.cc_sessions_dir;
    let md = match fs::metadata(dir) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(HashSet::new()),
        Err(e) => return Err(format!("读不到 cc-connect 的会话记录：{}", e)),
    };
    if !md.is_dir() {
        return Err("cc-connect 的会话记录路径不是目录".to_string());
    }
    let rd = fs::read_dir(dir).map_err(|e| format!("读不到 cc-connect 的会话记录：{}", e))?;
    let mut files: Vec<PathBuf> = Vec::new();
    for ent in rd {
        let ent = ent.map_err(|e| format!("读不到 cc-connect 的会话记录：{}", e))?;
        let path = ent.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        // cc-connect writes per-session-store auxiliary JSON files next to the
        // store: `<store>-task-status.json` (a JSON array) and
        // `<store>-replay-claims.json` (a map without `sessions`). Neither
        // carries agent session ownership; skip them by their fixed suffixes.
        let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
        if name.ends_with("-task-status.json") || name.ends_with("-replay-claims.json") {
            continue;
        }
        match fs::metadata(&path) {
            Ok(m) if m.is_file() => files.push(path),
            _ => {}
        }
    }
    files.sort();
    let mut ids = HashSet::new();
    for path in files {
        let txt = fs::read_to_string(&path)
            .map_err(|e| format!("读不到 cc-connect 的会话记录：{}", e))?;
        let v: Value = serde_json::from_str(&txt)
            .map_err(|_| "cc-connect 的会话记录不是有效 JSON，暂时无法确认归属".to_string())?;
        let Some(obj) = v.as_object() else {
            return Err("cc-connect 的会话记录格式不认识，暂时无法确认归属".to_string());
        };
        match obj.get("sessions") {
            Some(Value::Object(map)) => {
                for s in map.values() {
                    collect_ids(s, &mut ids);
                }
            }
            Some(Value::Array(arr)) => {
                for s in arr {
                    collect_ids(s, &mut ids);
                }
            }
            _ => {}
        }
    }
    Ok(ids)
}

/// Unique live-session lookup by short code / UUID prefix. At least 6 hex
/// digits are required; ambiguity is an error, never a guess.
pub fn select_by_prefix<'a>(
    live: &'a [LiveSession],
    raw: &str,
) -> Result<&'a LiveSession, SelectError> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(SelectError::Invalid);
    }
    let cleaned = raw.trim_start_matches('#').to_ascii_lowercase();
    if cleaned.is_empty() || !cleaned.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
        return Err(SelectError::Invalid);
    }
    let needle: String = cleaned.chars().filter(|c| *c != '-').collect();
    if !(6..=32).contains(&needle.len()) {
        return Err(SelectError::Invalid);
    }
    let mut hits: Vec<&LiveSession> = live
        .iter()
        .filter(|s| {
            let sid: String = s
                .session_id
                .to_ascii_lowercase()
                .chars()
                .filter(|c| *c != '-')
                .collect();
            sid.starts_with(&needle)
        })
        .collect();
    match hits.len() {
        0 => Err(SelectError::None),
        1 => Ok(hits.remove(0)),
        _ => Err(SelectError::Ambiguous),
    }
}

pub fn write_pending(cfg: &Config, session_id: &str, surface_id: &str) -> Result<(), String> {
    if !discovery::valid_uuid(session_id) || !discovery::valid_uuid(surface_id) {
        return Err("会话标识无效，没接管。".to_string());
    }
    let doc = serde_json::json!({
        "session_id": session_id,
        "surface_id": surface_id,
        "created_at": now_secs(),
    });
    state::with_flock(cfg, PENDING_LOCK, || -> Result<(), String> {
        let dir =
            crate::util::ensure_state_dir(cfg).map_err(|e| format!("状态目录不可写：{}", e))?;
        let path = pending_path(cfg);
        let tmp = dir.join("pending_claim.tmp");
        let text = serde_json::to_string(&doc).map_err(|e| format!("无法保存待接管记录：{}", e))?;
        fs::write(&tmp, text).map_err(|e| format!("无法保存待接管记录：{}", e))?;
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
        fs::rename(&tmp, &path).map_err(|e| format!("无法保存待接管记录：{}", e))?;
        Ok(())
    })
    .map_err(|e| format!("无法保存待接管记录：{}", e))?
}

pub fn clear_pending(cfg: &Config) -> Result<bool, String> {
    state::with_flock(cfg, PENDING_LOCK, || -> Result<bool, String> {
        match fs::remove_file(pending_path(cfg)) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(format!("无法清除待接管记录：{}", e)),
        }
    })
    .map_err(|e| format!("无法清除待接管记录：{}", e))?
}

/// Consume the one-shot pending claim. Missing or expired → Ok(None); corrupt
/// content → Err (and the corrupt file is removed so the user can retry).
pub fn take_pending(cfg: &Config) -> Result<Option<PendingClaim>, String> {
    state::with_flock(
        cfg,
        PENDING_LOCK,
        || -> Result<Option<PendingClaim>, String> {
            let path = pending_path(cfg);
            let txt = match fs::read_to_string(&path) {
                Ok(t) => t,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(format!("读不到待接管记录：{}", e)),
            };
            let _ = fs::remove_file(&path);
            let v: Value = serde_json::from_str(&txt)
                .map_err(|_| "待接管的记录已损坏，请重新 /cmux claim。".to_string())?;
            let session_id = v
                .get("session_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let surface_id = v
                .get("surface_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let created_at = v.get("created_at").and_then(Value::as_f64).unwrap_or(0.0);
            if !discovery::valid_uuid(&session_id) || !discovery::valid_uuid(&surface_id) {
                return Err("待接管的记录无效，请重新 /cmux claim。".to_string());
            }
            let age = now_secs() - created_at;
            if age > cfg.claim_ttl || age < -60.0 {
                return Ok(None);
            }
            Ok(Some(PendingClaim {
                session_id,
                surface_id,
                created_at,
            }))
        },
    )
    .map_err(|e| format!("读不到待接管记录：{}", e))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{cfg_for, temp_dir, write_file};
    use serde_json::json;
    use std::path::Path;

    const SID: &str = "11111111-2222-3333-4444-555555555555";
    const SFACE: &str = "AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE";
    const OLD: &str = "99999999-8888-7777-6666-555555555555";

    fn store(dir: &Path, name: &str, data: Value) {
        write_file(&dir.join(name), &data.to_string());
    }

    #[test]
    fn scans_current_and_past_ids_across_store_files() {
        let dir = temp_dir("cmux-bridge-claim-store-");
        let cfg = cfg_for(&dir);
        fs::create_dir_all(&cfg.cc_sessions_dir).unwrap();
        store(
            &cfg.cc_sessions_dir,
            "sec_a.json",
            json!({"sessions": {"s1": {"agent_session_id": SID, "past_agent_session_ids": [OLD]}}}),
        );
        store(
            &cfg.cc_sessions_dir,
            "other.json",
            json!({"sessions": [{"agent_session_id": "33333333-3333-3333-3333-333333333333"}]}),
        );
        let ids = tracked_session_ids(&cfg).unwrap();
        assert!(ids.contains(&SID.to_lowercase()));
        assert!(ids.contains(&OLD.to_lowercase()));
        assert!(ids.contains("33333333-3333-3333-3333-333333333333"));
    }

    #[test]
    fn missing_store_dir_is_empty_not_error_but_bad_store_fails_closed() {
        let dir = temp_dir("cmux-bridge-claim-store2-");
        let cfg = cfg_for(&dir);
        assert!(tracked_session_ids(&cfg).unwrap().is_empty());
        fs::create_dir_all(&cfg.cc_sessions_dir).unwrap();
        write_file(&cfg.cc_sessions_dir.join("bad.json"), "{not json");
        assert!(tracked_session_ids(&cfg).is_err());
    }

    #[test]
    fn auxiliary_cc_connect_files_are_ignored_but_unknown_arrays_fail_closed() {
        let dir = temp_dir("cmux-bridge-claim-store3-");
        let cfg = cfg_for(&dir);
        fs::create_dir_all(&cfg.cc_sessions_dir).unwrap();
        store(
            &cfg.cc_sessions_dir,
            "sec_abc.json",
            json!({"sessions": {"s1": {"agent_session_id": SID}}}),
        );
        // Production cc-connect 1.5.8 shapes next to the store.
        store(
            &cfg.cc_sessions_dir,
            "sec_abc-task-status.json",
            json!([{"session_key": "feishu:ou_x", "phase": "completed"}]),
        );
        store(
            &cfg.cc_sessions_dir,
            "sec_abc-replay-claims.json",
            json!({"scope:msg": {"scope": "scope", "actor": "a"}}),
        );
        let ids = tracked_session_ids(&cfg).unwrap();
        assert!(ids.contains(&SID.to_lowercase()));
        assert_eq!(ids.len(), 1);

        // An unknown non-store JSON shape is still fail-closed.
        store(&cfg.cc_sessions_dir, "mystery.json", json!(["x"]));
        assert!(tracked_session_ids(&cfg).is_err());
    }

    #[test]
    fn select_by_prefix_requires_unique_six_plus_hex() {
        let a = LiveSession {
            session_id: SID.to_string(),
            surface_id: SFACE.to_string(),
            workspace_id: "W".to_string(),
            cwd: "/x".to_string(),
            name: "chat".to_string(),
            state: "等待输入".to_string(),
            pid: 1,
            updated_at: 0.0,
            updated_at_iso: String::new(),
            transcript_path: String::new(),
            hook_lifecycle: "idle".to_string(),
        };
        let mut b = a.clone();
        b.session_id = "11111112-2222-3333-4444-555555555555".to_string();
        let live = vec![a.clone(), b.clone()];
        assert!(matches!(
            select_by_prefix(&live, "11111"),
            Err(SelectError::Invalid)
        ));
        assert!(matches!(
            select_by_prefix(&live, "zzzzzz"),
            Err(SelectError::Invalid)
        ));
        assert!(matches!(
            select_by_prefix(&live, "111111"),
            Err(SelectError::Ambiguous)
        ));
        assert_eq!(select_by_prefix(&live, "11111111").unwrap().session_id, SID);
        assert_eq!(
            select_by_prefix(&live, "#1111-1111").unwrap().session_id,
            SID
        );
        assert!(matches!(
            select_by_prefix(&live[..1], "222222"),
            Err(SelectError::None)
        ));
        assert_eq!(short_code(SID), "11111111");
    }

    #[test]
    fn pending_claim_is_one_shot_and_expires() {
        let dir = temp_dir("cmux-bridge-claim-pending-");
        let mut cfg = cfg_for(&dir);
        cfg.claim_ttl = 300.0;
        assert!(take_pending(&cfg).unwrap().is_none());
        write_pending(&cfg, SID, SFACE).unwrap();
        let p = take_pending(&cfg).unwrap().expect("pending");
        assert_eq!(p.session_id, SID);
        assert_eq!(p.surface_id, SFACE);
        // consumed
        assert!(take_pending(&cfg).unwrap().is_none());
        assert!(!clear_pending(&cfg).unwrap());

        // expired entry is ignored
        write_pending(&cfg, SID, SFACE).unwrap();
        cfg.claim_ttl = -0.1;
        assert!(take_pending(&cfg).unwrap().is_none());

        // corrupt entry is an error but is removed
        write_file(&pending_path(&cfg), "not json");
        assert!(take_pending(&cfg).is_err());
        assert!(take_pending(&cfg).unwrap().is_none());
    }
}
