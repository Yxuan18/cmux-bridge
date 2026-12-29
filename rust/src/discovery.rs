//! Discover live Claude Code sessions inside cmux.
//!
//! Liveness is decided by cross-checking, never by a single field:
//!   - cmux sessions list record (agent == claude, active_for_surface)
//!   - OS: kill(pid, 0) and ps comm basename starts with "claude"
//!   - surface.input_state RPC: agent flag + state + lifecycle; a gone surface
//!     answers `not_found` (measured), which also proves the surface exists

use crate::config::Config;
use crate::util::{local_iso, now_secs, py_float_str, run, RunError};
use serde_json::Value;

#[path = "cmux_socket.rs"]
pub mod cmux_socket;
use std::collections::HashSet;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct CmuxError(pub String);

impl std::fmt::Display for CmuxError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for CmuxError {}

// A small badge in front of the state word, so the list is scannable on a phone.
pub fn state_label(state: &str) -> String {
    let badge = match state {
        "正在运行" => "⏳",
        "等待输入" => "💤",
        "等待确认" => "❗",
        "有草稿" => "✏️",
        "未知" => "❔",
        _ => "",
    };
    if badge.is_empty() {
        state.to_string()
    } else {
        format!("{} {}", badge, state)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct LiveSession {
    pub session_id: String,
    pub surface_id: String,
    pub workspace_id: String,
    pub cwd: String,
    pub name: String,
    pub state: String,
    pub pid: i64,
    pub updated_at: f64,
    pub updated_at_iso: String,
    pub transcript_path: String,
    pub hook_lifecycle: String,
}

impl LiveSession {
    fn with_recent(&self, base: String, budget: usize) -> String {
        // cc-connect renders session/list titles in Feishu list cards and
        // truncates them at 40 runes; keep the recent-task hint within that.
        let used = base.chars().count();
        if used + 3 >= budget || self.transcript_path.is_empty() {
            return base;
        }
        let remaining = budget - used - 3;
        if remaining < 4 {
            return base;
        }
        let rec = crate::transcript::recent_task(&self.transcript_path, remaining);
        if rec.is_empty() {
            base
        } else {
            format!("{} · {}", base, rec)
        }
    }

    pub fn title(&self) -> String {
        // cc-connect list cards truncate titles at 40 runes. Keep the state
        // badge inside that budget even when the session name is long, then
        // use whatever remains for the recent-task hint.
        let suffix = format!(" · {}", state_label(&self.state));
        let suffix_len = suffix.chars().count();
        let base = if suffix_len >= 40 {
            truncate_with_ellipsis(&format!("{}{}", self.name, suffix), 40)
        } else {
            let name = truncate_with_ellipsis(&self.name, 40 - suffix_len);
            format!("{}{}", name, suffix)
        };
        self.with_recent(base, 40)
    }

    pub fn label(&self) -> String {
        self.with_recent(truncate_with_ellipsis(&self.name, 32), 32)
    }
}

fn truncate_with_ellipsis(s: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

/// Result of looking up one session by id.
#[derive(Debug, Clone)]
pub struct Lookup {
    pub live: Option<LiveSession>,
    pub ist: Option<Value>,
    /// "ok" | "gone" | "error" (input_state unreadable)
    #[allow(dead_code)]
    pub status: &'static str,
}

impl Lookup {
    fn gone() -> Lookup {
        Lookup {
            live: None,
            ist: None,
            status: "gone",
        }
    }
}

pub fn valid_uuid(v: &str) -> bool {
    let b = v.as_bytes();
    if b.len() != 36 {
        return false;
    }
    for (i, &c) in b.iter().enumerate() {
        let ok = match i {
            8 | 13 | 18 | 23 => c == b'-',
            _ => c.is_ascii_hexdigit(),
        };
        if !ok {
            return false;
        }
    }
    true
}

fn cmux_json(cfg: &Config, args: &[&str], timeout: Option<f64>) -> Result<Value, CmuxError> {
    let mut argv: Vec<String> = Vec::with_capacity(args.len() + 1);
    argv.push(cfg.cmux_bin.clone());
    argv.extend(args.iter().map(|s| s.to_string()));
    let t = timeout.unwrap_or(cfg.cs_timeout);
    let cp = match run(&argv, Some(t), None) {
        Ok(cp) => cp,
        Err(RunError::Timeout(tt)) => {
            return Err(CmuxError(format!(
                "cmux {}: timed out after {}s",
                args[0],
                py_float_str(tt)
            )))
        }
        Err(RunError::Io(e)) => return Err(CmuxError(format!("cmux {}: {}", args[0], e))),
    };
    if cp.returncode != 0 {
        let combined = if !cp.stderr.is_empty() {
            cp.stderr.as_str()
        } else {
            cp.stdout.as_str()
        };
        let trimmed = combined.trim();
        let first = trimmed.lines().next().unwrap_or("");
        return Err(CmuxError(format!(
            "cmux {} rc={}: {}",
            args[0], cp.returncode, first
        )));
    }
    let src = if cp.stdout.is_empty() {
        "null"
    } else {
        cp.stdout.as_str()
    };
    serde_json::from_str::<Value>(src)
        .map_err(|e| CmuxError(format!("cmux {}: invalid JSON: {}", args[0], e)))
}

pub fn pid_alive(pid: i64) -> bool {
    if pid <= 0 || pid > i32::MAX as i64 {
        return false;
    }
    let r = unsafe { libc::kill(pid as i32, 0) };
    if r == 0 {
        return true;
    }
    let err = std::io::Error::last_os_error();
    matches!(err.raw_os_error(), Some(libc::EPERM))
}

pub fn comm_is_claude(comm: &str) -> bool {
    let comm = comm.trim();
    if comm.is_empty() {
        return false;
    }
    let first = comm.split_whitespace().next().unwrap_or("");
    let base = first.rsplit('/').next().unwrap_or(first);
    base.starts_with("claude")
}

/// Native macOS process command path, matching `ps -o comm=` (which reports
/// the path the process was invoked as, e.g. `/Users/xuan/.local/bin/claude`,
/// not the resolved version binary). `KERN_PROCARGS2` returns argc followed
/// by the executable path and argv strings. Returns None on failure so the
/// caller can fall back to `ps`.
#[cfg(target_os = "macos")]
fn native_process_comm(pid: i64) -> Option<String> {
    if pid <= 0 || pid > i32::MAX as i64 {
        return None;
    }
    let mut mib: [libc::c_int; 3] = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid as libc::c_int];
    let mut size: libc::size_t = 0;
    let r = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as libc::c_uint,
            std::ptr::null_mut(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if r != 0 || size < 4 {
        return None;
    }
    let mut buf = vec![0u8; size];
    let r = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as libc::c_uint,
            buf.as_mut_ptr() as *mut libc::c_void,
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if r != 0 || size < 4 {
        return None;
    }
    let data = &buf[..size as usize];
    let argc = i32::from_ne_bytes([data[0], data[1], data[2], data[3]]);
    if argc <= 0 {
        return None;
    }
    let rest = &data[4..];
    let end = rest.iter().position(|&b| b == 0)?;
    let s = String::from_utf8_lossy(&rest[..end]).trim().to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

#[cfg(not(target_os = "macos"))]
fn native_process_comm(_pid: i64) -> Option<String> {
    None
}

pub fn process_comm(pid: i64) -> String {
    if pid <= 0 || pid > i32::MAX as i64 {
        return String::new();
    }
    if let Some(comm) = native_process_comm(pid) {
        return comm;
    }
    // Fallback: ps (also covers processes we lack native permission to inspect
    // and non-macOS builds).
    let argv = vec![
        "ps".to_string(),
        "-o".to_string(),
        "comm=".to_string(),
        "-p".to_string(),
        pid.to_string(),
    ];
    match run(&argv, Some(5.0), None) {
        Ok(cp) => {
            if cp.returncode != 0 {
                String::new()
            } else {
                cp.stdout.trim().to_string()
            }
        }
        Err(_) => String::new(),
    }
}

pub fn is_claude_process(pid: i64) -> bool {
    comm_is_claude(&process_comm(pid))
}

/// Map items in parallel, preserving input order.
pub fn parallel_map<T: Send, R: Send, F>(items: Vec<T>, max_workers: usize, f: F) -> Vec<R>
where
    F: Fn(T) -> R + Sync + Copy + Send,
{
    let n = items.len();
    if n == 0 {
        return Vec::new();
    }
    if n == 1 || max_workers <= 1 {
        return items.into_iter().map(f).collect();
    }
    let workers = max_workers.min(n);
    let chunk_size = n.div_ceil(workers);
    let mut chunks: Vec<Vec<T>> = Vec::new();
    let mut it = items.into_iter();
    loop {
        let c: Vec<T> = it.by_ref().take(chunk_size).collect();
        if c.is_empty() {
            break;
        }
        chunks.push(c);
    }
    let mut out: Vec<R> = Vec::with_capacity(n);
    std::thread::scope(|s| {
        let mut handles = Vec::new();
        for c in chunks {
            handles.push(s.spawn(move || c.into_iter().map(f).collect::<Vec<R>>()));
        }
        for h in handles {
            match h.join() {
                Ok(v) => out.extend(v),
                Err(e) => std::panic::resume_unwind(e),
            }
        }
    });
    out
}

/// Which of `pids` are claude processes.
///
/// Measured on macOS (2026-12-27): `ps -p a,b,c` costs ~57 ms (it walks the
/// whole process table) while `ps -p <pid>` costs ~2.5 ms, and `ps -p` with a
/// missing pid fails the entire call — so ask per pid, in parallel.
pub fn claude_pids(pids: &[i64]) -> HashSet<i64> {
    if pids.is_empty() {
        return HashSet::new();
    }
    if pids.len() == 1 {
        let mut s = HashSet::new();
        if is_claude_process(pids[0]) {
            s.insert(pids[0]);
        }
        return s;
    }
    let items: Vec<i64> = pids.to_vec();
    let f = |pid: i64| is_claude_process(pid);
    let res = parallel_map(items.clone(), 8, f);
    items
        .into_iter()
        .zip(res)
        .filter(|(_, ok)| *ok)
        .map(|(p, _)| p)
        .collect()
}

pub fn list_claude_records(cfg: &Config) -> Result<Vec<Value>, CmuxError> {
    let data = cmux_json(cfg, &["sessions", "list", "--all", "--json"], None)?;
    if !data.is_object() {
        return Err(CmuxError("sessions list: unexpected payload".to_string()));
    }
    match data.get("sessions") {
        Some(Value::Array(arr)) => Ok(arr
            .iter()
            .filter(|r| r.is_object() && r.get("agent").and_then(Value::as_str) == Some("claude"))
            .cloned()
            .collect()),
        _ => Ok(Vec::new()),
    }
}

/// `surface.input_state` RPC → (payload | None, status).
///
/// status: "ok" | "not_found" (surface is gone) | "error" (timeout, bad JSON,
/// socket problem). The parameter MUST be `surface_id`; passing `surface` is
/// silently ignored and answers for the caller's own surface (measured
/// 2026-12-27).
pub fn input_state_detail(cfg: &Config, surface_id: &str) -> (Option<Value>, &'static str) {
    if !valid_uuid(surface_id) {
        return (None, "error");
    }
    // Prefer the native v2 socket (no subprocess). Any transport/protocol or
    // unexpected server error falls through to the CLI path below; a clean
    // not_found is definitive.
    match cmux_socket::input_state(cfg, surface_id) {
        Ok(data) => {
            if data.is_object()
                && data.get("state").is_some()
                && data.get("surface_id").and_then(Value::as_str) == Some(surface_id)
            {
                return (Some(data), "ok");
            }
            // Unexpected payload: fall back to the CLI and re-validate there.
        }
        Err(cmux_socket::SocketError::Server { ref code, .. }) if code == "not_found" => {
            return (None, "not_found");
        }
        Err(_) => {
            // fall back to CLI below
        }
    }
    let payload = serde_json::json!({"surface_id": surface_id}).to_string();
    let data = match cmux_json(cfg, &["rpc", "surface.input_state", &payload], None) {
        Ok(d) => d,
        Err(e) => {
            return (
                None,
                if e.0.contains("not_found") {
                    "not_found"
                } else {
                    "error"
                },
            )
        }
    };
    if data.is_object()
        && data.get("state").is_some()
        && data.get("surface_id").and_then(Value::as_str) == Some(surface_id)
    {
        return (Some(data), "ok");
    }
    (None, "error")
}

/// surface.input_state RPC, or None when it cannot be read.
pub fn input_state(cfg: &Config, surface_id: &str) -> Option<Value> {
    input_state_detail(cfg, surface_id).0
}

/// State shown to the phone. Contradictions are 'unknown', never rounded off.
///
/// `ist` is surface.input_state for the target surface:
///   state: empty | draft | dialog | unknown (screen scan; a plain shell is unknown)
///   lifecycle: running | idle | needsInput | unknown (agent lifecycle report)
/// `hook_lifecycle` is agent_lifecycle from cmux sessions list (hook record).
///
/// Measured quirks (2026-12-27):
///   - after an Esc interrupt the hook record stays needsInput while
///     input_state.lifecycle stays running and the screen is back at the prompt;
///   - a claude launched outside the cmux wrapper has no lifecycle report:
///     input_state.lifecycle=unknown, agent=false, hook record frozen at SessionStart.
pub fn compute_state(hook_lifecycle: &str, ist: Option<&Value>) -> &'static str {
    let Some(ist) = ist else { return "未知" };
    if !ist.is_object() {
        return "未知";
    }
    let st = ist.get("state").and_then(Value::as_str);
    let lc = ist.get("lifecycle").and_then(Value::as_str);
    if st == Some("dialog") || lc == Some("needsInput") {
        return "等待确认";
    }
    if st == Some("draft") {
        return "有草稿";
    }
    if st != Some("empty") {
        return "未知";
    }
    match lc {
        Some("running") => {
            if hook_lifecycle == "needsInput" {
                return "未知"; // post-Esc split-brain
            }
            "正在运行"
        }
        Some("idle") => {
            if hook_lifecycle == "needsInput" {
                return "未知";
            }
            "等待输入"
        }
        Some("unknown") => {
            // no lifecycle report from cmux -> fall back to the hook record
            match hook_lifecycle {
                "idle" => "等待输入",
                "running" => "正在运行",
                _ => "未知",
            }
        }
        _ => "未知",
    }
}

fn updated_unix(rec: &Value) -> f64 {
    match rec.get("updated_at_unix").and_then(Value::as_f64) {
        Some(v) if v > 0.0 => v,
        _ => now_secs(),
    }
}

fn str_field(v: &Value, key: &str) -> String {
    v.get(key).and_then(Value::as_str).unwrap_or("").to_string()
}

fn record_to_live(rec: &Value, ist: Option<&Value>) -> LiveSession {
    let mut cwd = str_field(rec, "cwd");
    if cwd.is_empty() {
        cwd = str_field(rec, "launch_working_directory");
    }
    let hook_lifecycle = str_field(rec, "agent_lifecycle");
    let updated = updated_unix(rec);
    let trimmed = cwd.trim_end_matches('/');
    let base = trimmed.rsplit('/').next().unwrap_or("");
    let name = if !base.is_empty() {
        base.to_string()
    } else if !cwd.is_empty() {
        cwd.clone()
    } else {
        "?".to_string()
    };
    LiveSession {
        session_id: str_field(rec, "session_id"),
        surface_id: str_field(rec, "surface_id"),
        workspace_id: str_field(rec, "workspace_id"),
        cwd,
        name,
        state: compute_state(&hook_lifecycle, ist).to_string(),
        pid: rec.get("pid").and_then(Value::as_i64).unwrap_or(0),
        updated_at: updated,
        updated_at_iso: local_iso(updated),
        transcript_path: str_field(rec, "transcript_path"),
        hook_lifecycle,
    }
}

fn is_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().map(|x| x != 0.0).unwrap_or(true),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

pub fn list_live_sessions(cfg: &Config, with_state: bool) -> Result<Vec<LiveSession>, CmuxError> {
    let records = list_claude_records(cfg)?;
    let mut cands: Vec<Value> = Vec::new();
    for rec in records {
        if !is_truthy(rec.get("active_for_surface")) {
            continue;
        }
        let session_id = str_field(&rec, "session_id");
        let surface_id = str_field(&rec, "surface_id");
        if !valid_uuid(&session_id) || !valid_uuid(&surface_id) {
            continue;
        }
        let Some(pid) = rec.get("pid").and_then(Value::as_i64) else {
            continue;
        };
        if !pid_alive(pid) {
            continue;
        }
        cands.push(rec);
    }
    if cands.is_empty() {
        return Ok(Vec::new());
    }
    let pids: Vec<i64> = cands
        .iter()
        .filter_map(|r| r.get("pid").and_then(Value::as_i64))
        .collect();
    let claude = claude_pids(&pids);
    cands.retain(|r| {
        r.get("pid")
            .and_then(Value::as_i64)
            .map(|p| claude.contains(&p))
            .unwrap_or(false)
    });
    if cands.is_empty() {
        return Ok(Vec::new());
    }
    let results: Vec<(Option<Value>, &'static str)> = if with_state {
        // each input_state is a ~20 ms CLI spawn; run them side by side
        let f = |rec: Value| input_state_detail(cfg, &str_field(&rec, "surface_id"));
        parallel_map(cands.clone(), 8, f)
    } else {
        vec![(None, "ok"); cands.len()]
    };
    let mut out: Vec<LiveSession> = Vec::new();
    for (rec, (ist, st)) in cands.iter().zip(results.iter()) {
        if *st == "not_found" {
            continue; // surface is gone; the sessions record is stale
        }
        out.push(record_to_live(rec, ist.as_ref()));
    }
    out.sort_by(|a, b| {
        (a.cwd.as_str(), a.surface_id.as_str()).cmp(&(b.cwd.as_str(), b.surface_id.as_str()))
    });
    Ok(out)
}

fn resolve_spawn_cwd(cfg: &Config, params_cwd: &str) -> Result<String, CmuxError> {
    let raw = match cfg.spawn_cwd.as_deref() {
        Some(s) if !s.trim().is_empty() => s.trim().to_string(),
        _ => params_cwd.trim().to_string(),
    };
    if raw.is_empty() {
        return Err(CmuxError("new session: cwd is empty".to_string()));
    }
    let p = Path::new(&raw);
    if !p.is_absolute() {
        return Err(CmuxError(format!(
            "new session: cwd must be absolute: {}",
            raw
        )));
    }
    match std::fs::metadata(p) {
        Ok(m) if m.is_dir() => Ok(raw),
        _ => Err(CmuxError(format!(
            "new session: cwd is not a directory: {}",
            raw
        ))),
    }
}

/// Create a new cmux workspace running Claude Code and wait for its session to
/// show up as a live, idle session. Used by ACP session/new (Feishu /new).
pub fn spawn_session(cfg: &Config, params_cwd: &str) -> Result<LiveSession, CmuxError> {
    let cwd = resolve_spawn_cwd(cfg, params_cwd)?;
    let before: HashSet<String> = list_live_sessions(cfg, false)?
        .into_iter()
        .map(|s| s.session_id)
        .collect();
    let argv: Vec<String> = vec![
        cfg.cmux_bin.clone(),
        "new-workspace".to_string(),
        "--name".to_string(),
        cfg.spawn_name.clone(),
        "--cwd".to_string(),
        cwd.clone(),
        "--command".to_string(),
        cfg.spawn_command.clone(),
    ];
    let cp = match run(&argv, Some(cfg.cs_timeout), None) {
        Ok(cp) => cp,
        Err(RunError::Timeout(tt)) => {
            return Err(CmuxError(format!(
                "cmux new-workspace: timed out after {}s",
                py_float_str(tt)
            )))
        }
        Err(RunError::Io(e)) => return Err(CmuxError(format!("cmux new-workspace: {}", e))),
    };
    if cp.returncode != 0 {
        let combined = if !cp.stderr.is_empty() {
            cp.stderr.as_str()
        } else {
            cp.stdout.as_str()
        };
        let first = combined.trim().lines().next().unwrap_or("");
        return Err(CmuxError(format!(
            "cmux new-workspace rc={}: {}",
            cp.returncode, first
        )));
    }
    let deadline = Instant::now() + Duration::from_secs_f64(cfg.spawn_timeout.max(0.0));
    let poll = Duration::from_secs_f64(cfg.spawn_poll.max(0.01));
    let mut found: Option<LiveSession> = None;
    let mut last_err: Option<String> = None;
    loop {
        match list_live_sessions(cfg, true) {
            Ok(live) => {
                let mut new: Vec<LiveSession> = live
                    .into_iter()
                    .filter(|s| !before.contains(&s.session_id))
                    .collect();
                if let Some(pos) = new.iter().position(|s| s.cwd == cwd) {
                    found = Some(new.swap_remove(pos));
                } else if !new.is_empty() {
                    found = Some(new.remove(0));
                }
                if let Some(s) = &found {
                    if s.state == "等待输入" {
                        return Ok(s.clone());
                    }
                }
            }
            Err(e) => last_err = Some(e.0),
        }
        if Instant::now() >= deadline {
            break;
        }
        thread::sleep(poll);
    }
    if let Some(s) = found {
        return Ok(s);
    }
    if let Some(err) = last_err {
        return Err(CmuxError(err));
    }
    Err(CmuxError(format!(
        "new session did not appear within {}s",
        py_float_str(cfg.spawn_timeout)
    )))
}

/// Cheap re-check of an already resolved session. None means "hint stale,
/// run the full lookup" (e.g. pid changed) or session gone.
fn revalidate(cfg: &Config, live: &LiveSession) -> Option<Lookup> {
    if !pid_alive(live.pid) || !is_claude_process(live.pid) {
        return None;
    }
    let (ist, st) = input_state_detail(cfg, &live.surface_id);
    if st == "not_found" {
        return None;
    }
    if st != "ok" {
        return Some(Lookup {
            live: Some(live.clone()),
            ist: None,
            status: "error",
        });
    }
    let mut fresh = live.clone();
    fresh.state = compute_state(&live.hook_lifecycle, ist.as_ref()).to_string();
    Some(Lookup {
        live: Some(fresh),
        ist,
        status: "ok",
    })
}

/// Find one live session by id: one `sessions list`, one `ps`, one RPC.
///
/// `hint` is a recently resolved LiveSession for the same id (from
/// session/resume in the same ACP process). It is re-validated with a fresh
/// input_state; if that no longer holds the full lookup runs.
pub fn lookup(
    cfg: &Config,
    session_id: &str,
    hint: Option<&LiveSession>,
    with_state: bool,
) -> Result<Lookup, CmuxError> {
    if !valid_uuid(session_id) {
        return Ok(Lookup::gone());
    }
    if with_state {
        if let Some(h) = hint {
            if h.session_id == session_id {
                if let Some(res) = revalidate(cfg, h) {
                    return Ok(res);
                }
            }
        }
    }
    let mut matches: Vec<Value> = list_claude_records(cfg)?
        .into_iter()
        .filter(|r| {
            r.get("session_id").and_then(Value::as_str) == Some(session_id)
                && is_truthy(r.get("active_for_surface"))
                && valid_uuid(&str_field(r, "surface_id"))
        })
        .collect();
    if matches.is_empty() {
        return Ok(Lookup::gone());
    }
    matches.sort_by(|a, b| {
        (str_field(a, "cwd"), str_field(a, "surface_id"))
            .cmp(&(str_field(b, "cwd"), str_field(b, "surface_id")))
    });
    let rec = &matches[0];
    let Some(pid) = rec.get("pid").and_then(Value::as_i64) else {
        return Ok(Lookup::gone());
    };
    if !pid_alive(pid) || !is_claude_process(pid) {
        return Ok(Lookup::gone());
    }
    if !with_state {
        return Ok(Lookup {
            live: Some(record_to_live(rec, None)),
            ist: None,
            status: "ok",
        });
    }
    let surface_id = str_field(rec, "surface_id");
    let (ist, st) = input_state_detail(cfg, &surface_id);
    if st == "not_found" {
        return Ok(Lookup::gone());
    }
    if st != "ok" {
        return Ok(Lookup {
            live: Some(record_to_live(rec, None)),
            ist: None,
            status: "error",
        });
    }
    Ok(Lookup {
        live: Some(record_to_live(rec, ist.as_ref())),
        ist,
        status: "ok",
    })
}

pub fn find_live(cfg: &Config, session_id: &str) -> Result<Option<LiveSession>, CmuxError> {
    Ok(lookup(cfg, session_id, None, true)?.live)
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
    fn compute_state_table() {
        let idle = json!({"state": "empty", "lifecycle": "idle", "agent": true});
        let runst = json!({"state": "empty", "lifecycle": "running", "agent": true});
        let dialog = json!({"state": "dialog", "lifecycle": "needsInput", "agent": true});
        let draft = json!({"state": "draft", "lifecycle": "idle", "agent": true});
        let needs = json!({"state": "empty", "lifecycle": "needsInput", "agent": true});
        let nolc = json!({"state": "empty", "lifecycle": "unknown", "agent": false});
        let shell = json!({"state": "unknown", "lifecycle": "unknown", "agent": false});
        assert_eq!(compute_state("running", None), "未知");
        assert_eq!(compute_state("running", Some(&dialog)), "等待确认");
        assert_eq!(compute_state("idle", Some(&dialog)), "等待确认");
        assert_eq!(compute_state("idle", Some(&draft)), "有草稿");
        assert_eq!(compute_state("idle", Some(&idle)), "等待输入");
        assert_eq!(compute_state("running", Some(&runst)), "正在运行");
        assert_eq!(compute_state("needsInput", Some(&runst)), "未知");
        assert_eq!(compute_state("idle", Some(&needs)), "等待确认");
        assert_eq!(compute_state("idle", Some(&nolc)), "等待输入");
        assert_eq!(compute_state("running", Some(&nolc)), "正在运行");
        assert_eq!(compute_state("unknown", Some(&nolc)), "未知");
        assert_eq!(compute_state("needsInput", Some(&nolc)), "未知");
        assert_eq!(compute_state("idle", Some(&shell)), "未知");
        assert_eq!(compute_state("", Some(&shell)), "未知");
    }

    #[test]
    fn uuid_validation() {
        assert!(valid_uuid(SID));
        assert!(valid_uuid("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"));
        assert!(valid_uuid("AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE"));
        assert!(!valid_uuid(""));
        assert!(!valid_uuid("bad"));
        assert!(!valid_uuid("11111111-2222-3333-4444-55555555555g"));
        assert!(!valid_uuid("11111111-2222-3333-4444-5555555555555"));
    }

    #[test]
    fn comm_matching() {
        assert!(comm_is_claude("/usr/local/bin/claude"));
        assert!(comm_is_claude("/tmp/x/claude 2.0"));
        assert!(comm_is_claude("claude-code"));
        assert!(!comm_is_claude(""));
        assert!(!comm_is_claude("/bin/zsh"));
        assert!(!comm_is_claude("/tmp/notclaude"));
    }

    #[test]
    fn state_label_badges() {
        assert_eq!(state_label("等待输入"), "💤 等待输入");
        assert_eq!(state_label("正在运行"), "⏳ 正在运行");
        assert_eq!(state_label("等待确认"), "❗ 等待确认");
        assert_eq!(state_label("别的"), "别的");
    }

    #[test]
    fn local_iso_has_offset() {
        let s = local_iso(1798340000.0);
        assert!(s.len() >= 25, "{}", s);
        let b = s.as_bytes();
        assert_eq!(b[4], b'-');
        assert_eq!(b[7], b'-');
        assert_eq!(b[10], b'T');
        assert!(b[19] == b'+' || b[19] == b'-');
        assert_eq!(b[22], b':');
    }

    fn fake_cmux(dir: &std::path::Path) -> String {
        let script = dir.join("cmux");
        let body = format!(
            r#"#!/bin/sh
d="{}"
if [ "$1" = "sessions" ]; then cat "$d/sessions.json"; exit 0; fi
if [ "$1" = "rpc" ]; then
  sid=$(printf '%s' "$3" | sed -n 's/.*"surface_id"[ ]*:[ ]*"\([^"]*\)".*/\1/p')
  if [ -f "$d/state_$sid.json" ]; then cat "$d/state_$sid.json"; exit 0; fi
  printf 'Error: not_found: 未找到表面\n' >&2; exit 1
fi
exit 0
"#,
            dir.display()
        );
        write_file(&script, &body);
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script.to_string_lossy().into_owned()
    }

    fn spawn_fake_claude(dir: &std::path::Path) -> std::process::Child {
        let link = dir.join("claude");
        let _ = std::os::unix::fs::symlink("/bin/sleep", &link);
        Command::new(&link)
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn fake claude")
    }

    #[test]
    fn lookup_and_list_with_fake_cmux() {
        let dir = temp_dir("cmux-bridge-rs-disc-");
        let mut child = spawn_fake_claude(&dir);
        let pid = child.id() as i64;
        let mut cfg = cfg_for(&dir);
        cfg.cmux_bin = fake_cmux(&dir);
        let sessions = json!({"sessions": [{
            "agent": "claude", "active_for_surface": true,
            "session_id": SID, "surface_id": SFACE, "workspace_id": "W",
            "cwd": "/Users/xuan/SEC/chat", "pid": pid, "agent_lifecycle": "idle",
            "updated_at_unix": 1798350000.0, "transcript_path": "/tmp/t.jsonl"
        }]});
        write_file(&dir.join("sessions.json"), &sessions.to_string());
        write_file(
            &dir.join(format!("state_{}.json", SFACE)),
            &json!({"surface_id": SFACE, "state": "empty", "lifecycle": "idle"}).to_string(),
        );

        let lk = lookup(&cfg, SID, None, true).unwrap();
        let live = lk.live.expect("live");
        assert_eq!(live.state, "等待输入");
        assert_eq!(live.name, "chat");
        assert_eq!(lk.status, "ok");
        assert!(lk.ist.is_some());

        // hint path revalidates with one RPC
        let lk2 = lookup(&cfg, SID, Some(&live), true).unwrap();
        assert_eq!(lk2.live.unwrap().state, "等待输入");

        let list = list_live_sessions(&cfg, true).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].name, "chat");

        // missing surface file -> not_found -> dropped from list, gone from lookup
        std::fs::remove_file(dir.join(format!("state_{}.json", SFACE))).unwrap();
        assert!(list_live_sessions(&cfg, true).unwrap().is_empty());
        let lk3 = lookup(&cfg, SID, None, true).unwrap();
        assert!(lk3.live.is_none());
        assert_eq!(lk3.status, "gone");

        // error surface -> status error, state 未知
        write_file(&dir.join(format!("state_{}.json", SFACE)), "{not json");
        let lk4 = lookup(&cfg, SID, None, true).unwrap();
        assert_eq!(lk4.status, "error");
        assert_eq!(lk4.live.unwrap().state, "未知");

        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn lookup_invalid_or_unknown_uuid_is_gone() {
        let dir = temp_dir("cmux-bridge-rs-disc2-");
        let cfg = cfg_for(&dir);
        let lk = lookup(&cfg, "bad", None, true).unwrap();
        assert!(lk.live.is_none());
        assert_eq!(lk.status, "gone");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn native_process_comm_matches_ps_for_self() {
        let pid = std::process::id() as i64;
        let native = native_process_comm(pid).expect("native KERN_PROCARGS2");
        let argv = vec![
            "ps".to_string(),
            "-o".to_string(),
            "comm=".to_string(),
            "-p".to_string(),
            pid.to_string(),
        ];
        let cp = run(&argv, Some(5.0), None).unwrap();
        assert_eq!(native, cp.stdout.trim());
        assert!(!native.is_empty());
    }

    struct FakeSock {
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
        sock: std::path::PathBuf,
    }

    impl Drop for FakeSock {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
            let _ = std::os::unix::net::UnixStream::connect(&self.sock);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    fn fake_socket_server(
        sock: &std::path::Path,
        caps_version: i64,
        state: &'static str,
    ) -> FakeSock {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::os::unix::net::UnixListener::bind(sock).unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop2 = stop.clone();
        let h = std::thread::spawn(move || {
            while !stop2.load(std::sync::atomic::Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        std::thread::spawn(move || {
                            let mut rdr = BufReader::new(stream.try_clone().unwrap());
                            let mut line = String::new();
                            if rdr.read_line(&mut line).is_err() {
                                return;
                            }
                            let req: Value =
                                serde_json::from_str(line.trim()).unwrap_or(Value::Null);
                            let id = req.get("id").and_then(Value::as_str).unwrap_or("");
                            let method = req.get("method").and_then(Value::as_str).unwrap_or("");
                            let resp = if method == "system.capabilities" {
                                json!({"id": id, "ok": true, "result": {
                                    "version": caps_version,
                                    "methods": ["surface.input_state", "terminal.paste", "surface.send_key"]
                                }})
                            } else {
                                json!({"id": id, "ok": true, "result": {
                                    "surface_id": SFACE, "state": state, "lifecycle": "idle", "agent": true
                                }})
                            };
                            let _ = stream.write_all(resp.to_string().as_bytes());
                            let _ = stream.write_all(b"\n");
                            let _ = stream.flush();
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        FakeSock {
            stop,
            handle: Some(h),
            sock: sock.to_path_buf(),
        }
    }

    #[test]
    fn input_state_prefers_native_socket_without_cli() {
        let dir = temp_dir("cmux-bridge-rs-disc3-");
        let sock = dir.join("cmux.sock");
        let srv = fake_socket_server(&sock, 2, "empty");
        let mut cfg = cfg_for(&dir);
        cfg.cmux_bin = fake_cmux(&dir); // no state file: CLI would answer not_found
        cfg.cmux_socket = Some(srv.sock.clone());
        let (ist, st) = input_state_detail(&cfg, SFACE);
        assert_eq!(st, "ok");
        assert_eq!(ist.unwrap()["state"], "empty");
    }

    #[test]
    fn input_state_falls_back_to_cli_on_version_mismatch() {
        let dir = temp_dir("cmux-bridge-rs-disc4-");
        let sock = dir.join("cmux.sock");
        let srv = fake_socket_server(&sock, 1, "empty");
        let mut cfg = cfg_for(&dir);
        cfg.cmux_bin = fake_cmux(&dir);
        cfg.cmux_socket = Some(srv.sock.clone());
        write_file(
            &dir.join(format!("state_{}.json", SFACE)),
            &json!({"surface_id": SFACE, "state": "draft", "lifecycle": "idle"}).to_string(),
        );
        let (ist, st) = input_state_detail(&cfg, SFACE);
        assert_eq!(st, "ok");
        assert_eq!(ist.unwrap()["state"], "draft");
    }

    #[test]
    fn input_state_native_not_found_is_gone_without_cli() {
        let dir = temp_dir("cmux-bridge-rs-disc5-");
        let sock = dir.join("cmux.sock");
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop2 = stop.clone();
        let h = std::thread::spawn(move || {
            use std::io::{BufRead, BufReader, Write};
            while !stop2.load(std::sync::atomic::Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let mut rdr = BufReader::new(stream.try_clone().unwrap());
                        let mut line = String::new();
                        if rdr.read_line(&mut line).is_err() {
                            continue;
                        }
                        let req: Value = serde_json::from_str(line.trim()).unwrap_or(Value::Null);
                        let id = req.get("id").and_then(Value::as_str).unwrap_or("");
                        let method = req.get("method").and_then(Value::as_str).unwrap_or("");
                        let resp = if method == "system.capabilities" {
                            json!({"id": id, "ok": true, "result": {
                                "version": 2,
                                "methods": ["surface.input_state", "terminal.paste", "surface.send_key"]
                            }})
                        } else {
                            json!({"id": id, "ok": false, "error": {"code": "not_found", "message": "gone"}})
                        };
                        let _ = stream.write_all(resp.to_string().as_bytes());
                        let _ = stream.write_all(b"\n");
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        let mut cfg = cfg_for(&dir);
        cfg.cmux_bin = fake_cmux(&dir);
        cfg.cmux_socket = Some(sock.clone());
        let (ist, st) = input_state_detail(&cfg, SFACE);
        assert_eq!(st, "not_found");
        assert!(ist.is_none());
        debug_assert!(lookup(&cfg, "bad", None, true).unwrap().live.is_none());
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        let _ = std::os::unix::net::UnixStream::connect(&sock);
        let _ = h.join();
    }

    #[test]
    fn title_keeps_state_within_40_runes_for_long_names() {
        let long = "a".repeat(60);
        let s = LiveSession {
            session_id: SID.to_string(),
            surface_id: SFACE.to_string(),
            workspace_id: "W".to_string(),
            cwd: "/x".to_string(),
            name: long,
            state: "正在运行".to_string(),
            pid: 1,
            updated_at: 0.0,
            updated_at_iso: String::new(),
            transcript_path: String::new(),
            hook_lifecycle: "running".to_string(),
        };
        let t = s.title();
        assert!(t.chars().count() <= 40, "{:?} len {}", t, t.chars().count());
        assert!(t.ends_with("⏳ 正在运行"), "{:?}", t);
        assert!(t.contains('…'), "{:?}", t);
        let l = s.label();
        assert!(l.chars().count() <= 32, "{:?} len {}", l, l.chars().count());
        assert!(l.ends_with('…'), "{:?}", l);
    }
}
