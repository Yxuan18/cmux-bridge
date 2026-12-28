//! Submit prompts to existing cmux Claude Code surfaces, wait for the turn, cancel.

use crate::config::Config;
use crate::discovery::{self, LiveSession};
use crate::events::{self, EventStream, Wake};
use crate::messages;
use crate::state::{self, LockError, SessionLock};
use crate::transcript;
use crate::util::{log_event, run, truncate_chars, tail_chars, RunError};
use serde_json::{json, Value};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const EV_FILE: &str = "__file_changed__";
const EV_CANCEL: &str = "__cancel__";

#[derive(Clone, Debug)]
pub struct Outcome {
    pub ok: bool,
    pub code: &'static str,
    pub text: String,
    pub stop_reason: &'static str,
}

impl Outcome {
    fn new(ok: bool, code: &'static str, text: String) -> Outcome {
        Outcome { ok, code, text, stop_reason: "end_turn" }
    }
    fn with_stop(ok: bool, code: &'static str, text: String, stop_reason: &'static str) -> Outcome {
        Outcome { ok, code, text, stop_reason }
    }
}

struct CancelInner {
    set: bool,
    waker: Option<Sender<Wake>>,
}

/// Per-prompt cancel flag + wake channel registration (threading.Event + queue
/// put in the Python implementation, without leaking a waiter thread per prompt).
pub struct CancelToken {
    inner: Mutex<CancelInner>,
}

impl CancelToken {
    pub fn new() -> Arc<CancelToken> {
        Arc::new(CancelToken { inner: Mutex::new(CancelInner { set: false, waker: None }) })
    }

    pub fn set(&self) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.set = true;
        if let Some(tx) = g.waker.take() {
            let _ = tx.send(Wake::Cancel);
        }
    }

    pub fn is_set(&self) -> bool {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).set
    }

    pub fn register(&self, tx: Sender<Wake>) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.set {
            drop(g);
            let _ = tx.send(Wake::Cancel);
        } else {
            g.waker = Some(tx);
        }
    }
}

fn paste(cfg: &Config, surface_id: &str, text: &str) -> Result<crate::util::CmdOutput, RunError> {
    // argv list, shell=false. "--submit -" makes cmux read the prompt from
    // stdin: the text stays out of the process table (ps) and is not bounded
    // by ARG_MAX.
    let argv = vec![
        cfg.cmux_bin.clone(),
        "paste".to_string(),
        "--surface".to_string(),
        surface_id.to_string(),
        "--submit".to_string(),
        "-".to_string(),
    ];
    run(&argv, Some(cfg.cs_timeout), Some(text))
}

fn first_line(s: &str) -> String {
    for ln in s.split('\n') {
        let t = ln.trim();
        if !t.is_empty() {
            return truncate_chars(t, 300);
        }
    }
    String::new()
}

/// cmux's own draft/dialog guard refused the write. Observed stderr text:
/// '... is waiting on a question or dialog, so nothing was sent ...'
fn guard_reason(detail: &str) -> Option<&'static str> {
    let d = detail.to_lowercase();
    if d.contains("draft") {
        return Some("DRAFT_PRESENT");
    }
    if d.contains("dialog") || d.contains("question") || d.contains("waiting on") {
        return Some("DIALOG_OPEN");
    }
    None
}

/// Subscribe to cmux events BEFORE the paste so no event can be missed.
///
/// Preferred: subscribe from "now" — the ack frame carries next_seq (~15 ms,
/// no separate `events --snapshot` call). Fallback when the ack does not
/// arrive: the old snapshot + --after path.
fn open_stream(cfg: &Config, tx: &Sender<Wake>) -> Option<EventStream> {
    let gen = events::next_gen();
    let mut s = match EventStream::open(cfg, None, gen, tx.clone()) {
        Ok(s) => s,
        Err(_) => return None,
    };
    if s.wait_ack(Duration::from_millis(1500)) {
        return Some(s);
    }
    s.exit();
    let seq = match events::snapshot_latest_seq(cfg) {
        Ok(Some(n)) => n,
        _ => return None,
    };
    let gen2 = events::next_gen();
    match EventStream::open(cfg, Some(seq), gen2, tx.clone()) {
        Ok(s2) => Some(s2),
        Err(_) => None,
    }
}

pub fn submit(
    cfg: &Config,
    session_id: &str,
    text: &str,
    cancel: Option<&Arc<CancelToken>>,
    hint: Option<&LiveSession>,
) -> Outcome {
    let text = text.trim();
    if text.is_empty() {
        return Outcome::new(false, "EMPTY", messages::empty());
    }
    let lock = match SessionLock::acquire(cfg, session_id) {
        Ok(l) => l,
        Err(LockError::Busy) => {
            let name = match discovery::find_live(cfg, session_id) {
                Ok(Some(live)) => live.name,
                _ => String::new(),
            };
            return Outcome::new(false, "BUSY", messages::busy_lock(&name));
        }
        Err(LockError::Io(e)) => {
            return Outcome::new(false, "INTERNAL", messages::internal(&format!("OSError: {}", e)))
        }
    };
    let result = submit_locked(cfg, session_id, text, cancel, hint);
    drop(lock);
    match result {
        Ok(o) => o,
        Err(RunError::Timeout(_)) => Outcome::new(false, "CMUX_TIMEOUT", messages::cmux_timeout()),
        Err(RunError::Io(_)) => Outcome::new(false, "CMUX_SOCKET_DOWN", messages::cmux_down()),
    }
}

fn submit_locked(
    cfg: &Config,
    session_id: &str,
    text: &str,
    cancel: Option<&Arc<CancelToken>>,
    hint: Option<&LiveSession>,
) -> Result<Outcome, RunError> {
    let lk = match discovery::lookup(cfg, session_id, hint, true) {
        Ok(l) => l,
        Err(e) => {
            log_event(cfg, "submit_cmux_error", json!({"detail": truncate_chars(&e.0, 200)}));
            return Ok(Outcome::new(false, "CMUX_SOCKET_DOWN", messages::cmux_down()));
        }
    };
    let Some(live) = lk.live else {
        return Ok(Outcome::new(false, "SESSION_GONE", messages::session_gone("")));
    };
    let Some(ist) = lk.ist else {
        // input_state unreadable (timeout / bad JSON); never guess.
        return Ok(Outcome::new(false, "STATE_UNKNOWN", messages::state_unknown(&live.name)));
    };

    let st = ist.get("state").and_then(Value::as_str);
    let lc = ist.get("lifecycle").and_then(Value::as_str);
    if st == Some("dialog") || lc == Some("needsInput") {
        return Ok(Outcome::new(false, "DIALOG_OPEN", messages::dialog_open(&live.name)));
    }
    if st == Some("draft") {
        return Ok(Outcome::new(false, "DRAFT_PRESENT", messages::draft_present(&live.name)));
    }
    if st != Some("empty") {
        // Plain shells and unrecognised screens report state=unknown.
        return Ok(Outcome::new(false, "STATE_UNKNOWN", messages::state_unknown(&live.name)));
    }
    if lc == Some("running") && live.hook_lifecycle == "running" {
        return Ok(Outcome::new(false, "BUSY", messages::busy_running(&live.name)));
    }

    let h = state::prompt_hash(session_id, text);
    if state::is_duplicate(cfg, &h) {
        return Ok(Outcome::new(false, "DUPLICATE", messages::duplicate()));
    }

    let baseline = transcript::size(&live.transcript_path);
    let (tx, rx) = mpsc::channel::<Wake>();
    let stream = open_stream(cfg, &tx);
    let result = (|| -> Result<Outcome, RunError> {
        state::journal_write(
            cfg,
            json!({
                "action": "submit",
                "session": truncate_chars(session_id, 8),
                "surface": live.surface_id,
                "chars": text.chars().count(),
                "hash": truncate_chars(&h, 8),
            }),
        );
        let cp = paste(cfg, &live.surface_id, text)?;
        if cp.returncode != 0 {
            let a = first_line(&cp.stderr);
            let detail = if !a.is_empty() {
                a
            } else {
                let b = first_line(&cp.stdout);
                if !b.is_empty() {
                    b
                } else {
                    format!("cmux paste rc={}", cp.returncode)
                }
            };
            log_event(
                cfg,
                "submit_paste_failed",
                json!({"session": truncate_chars(session_id, 8), "rc": cp.returncode}),
            );
            match guard_reason(&detail) {
                Some("DRAFT_PRESENT") => {
                    return Ok(Outcome::new(false, "DRAFT_PRESENT", messages::draft_present(&live.name)))
                }
                Some("DIALOG_OPEN") => {
                    return Ok(Outcome::new(false, "DIALOG_OPEN", messages::dialog_open(&live.name)))
                }
                _ => return Ok(Outcome::new(false, "CMD_FAILED", messages::cmd_failed(&detail))),
            }
        }
        state::remember(cfg, &h);
        log_event(
            cfg,
            "submit_pasted",
            json!({"session": truncate_chars(session_id, 8), "surface": live.surface_id, "chars": text.chars().count()}),
        );
        Ok(wait_turn(cfg, &live, baseline, Some(&ist), stream.as_ref(), &tx, rx, cancel, text))
    })();
    drop(stream);
    result
}

fn final_text(entries: &[Value]) -> Option<String> {
    let (_, text) = transcript::last_final(entries);
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

/// Ack fallback: the prompt is recorded as the last real user entry in the
/// appended records (for sessions whose hooks don't deliver UserPromptSubmit).
fn ack_in(entries: &[Value], text: &str) -> bool {
    let t = text.trim();
    if t.is_empty() {
        return false;
    }
    let last = transcript::last_user_text_in(entries);
    let last = last.trim();
    if last.is_empty() {
        return false;
    }
    last == t || last.ends_with(&tail_chars(t, 200))
}

/// input_state.lifecycle is reported by the cmux wrapper from hook events.
/// 'unknown' means the session runs outside the wrapper: no hook events.
fn has_hook_source(ist: Option<&Value>) -> bool {
    matches!(
        ist.and_then(|i| i.get("lifecycle")).and_then(Value::as_str),
        Some("running") | Some("idle") | Some("needsInput")
    )
}

fn ev_surface(ev: &Value) -> String {
    if let Some(sid) = ev.get("surface_id").and_then(Value::as_str) {
        if !sid.is_empty() {
            return sid.to_string();
        }
    }
    if let Some(payload) = ev.get("payload") {
        if payload.is_object() {
            if let Some(sid) = payload.get("surface_id").and_then(Value::as_str) {
                return sid.to_string();
            }
        }
    }
    String::new()
}

fn drain_entries(path: &str, offset: &mut u64) -> Vec<Value> {
    let (new, off) = transcript::read_from(path, *offset);
    *offset = off;
    new
}

fn check_entries(entries: &[Value], text: &str, acked: &mut bool) -> Option<Outcome> {
    if !*acked && ack_in(entries, text) {
        *acked = true;
    }
    final_text(entries).map(|fin| Outcome::new(true, "OK", fin))
}

fn probe_turn(
    cfg: &Config,
    live: &LiveSession,
    offset: &mut u64,
    text: &str,
    acked: &mut bool,
) -> Option<Outcome> {
    let ist2 = discovery::input_state(cfg, &live.surface_id);
    if let Some(i) = &ist2 {
        if i.get("state").and_then(Value::as_str) == Some("dialog")
            || i.get("lifecycle").and_then(Value::as_str) == Some("needsInput")
        {
            return Some(Outcome::new(false, "DIALOG_OPEN", messages::dialog_during_turn(&live.name)));
        }
    }
    let entries = drain_entries(&live.transcript_path, offset);
    check_entries(&entries, text, acked)
}

/// Wait for the turn to end. Event-driven: the cmux events stream wakes on
/// hook events; a kqueue file watch wakes on transcript appends (covers
/// sessions whose hooks don't report, and gets the reply as soon as it is
/// written). Only sessions without a lifecycle report — no hook events at all
/// — fall back to a timed input_state re-check (dialog detection needs it).
fn wait_turn(
    cfg: &Config,
    live: &LiveSession,
    baseline: u64,
    ist: Option<&Value>,
    stream: Option<&EventStream>,
    tx: &Sender<Wake>,
    rx: Receiver<Wake>,
    cancel: Option<&Arc<CancelToken>>,
    text: &str,
) -> Outcome {
    let start = Instant::now();
    let ack_deadline = start + Duration::from_secs_f64(cfg.ack_timeout.max(0.0));
    let deadline = start + Duration::from_secs_f64(cfg.turn_timeout.max(0.0));
    let mut acked = false;
    let mut offset = baseline;
    let mut active_gen: u64 = stream.map(|s| s.gen).unwrap_or(0);
    let mut hooked = stream.is_some() && has_hook_source(ist);
    let path = live.transcript_path.clone();
    let tx_file = tx.clone();
    let mut watch = events::FileWatch::start(&path, move || {
        let _ = tx_file.send(Wake::File);
    });
    if let Some(c) = cancel {
        c.register(tx.clone());
    }

    let initial = drain_entries(&path, &mut offset);
    if let Some(p) = check_entries(&initial, text, &mut acked) {
        if let Some(w) = watch.as_mut() {
            w.stop();
        }
        return p;
    }

    loop {
        let now = Instant::now();
        if let Some(c) = cancel {
            if c.is_set() {
                return Outcome::with_stop(false, "CANCELLED", messages::cancelled(&live.name), "cancelled");
            }
        }
        if now >= deadline {
            return Outcome::new(false, "TIMEOUT", messages::timeout(&live.name));
        }
        if !acked && now >= ack_deadline {
            return Outcome::new(false, "NO_ACK", messages::no_ack(&live.name));
        }
        let mut wait = deadline.saturating_duration_since(now);
        if !acked {
            wait = wait.min(ack_deadline.saturating_duration_since(now));
        }
        if !hooked {
            // No hook events from this session: file appends wake us, but a
            // pending confirmation dialog shows only in input_state.
            wait = wait.min(Duration::from_secs_f64(cfg.hookless_poll.max(0.0)));
        }
        let wake = match rx.recv_timeout(wait) {
            Ok(w) => w,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if !hooked {
                    if let Some(p) = probe_turn(cfg, live, &mut offset, text, &mut acked) {
                        return p;
                    }
                }
                continue;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => continue,
        };
        match wake {
            Wake::Cancel => {
                return Outcome::with_stop(false, "CANCELLED", messages::cancelled(&live.name), "cancelled")
            }
            Wake::File => {
                let entries = drain_entries(&path, &mut offset);
                if let Some(p) = check_entries(&entries, text, &mut acked) {
                    return p;
                }
            }
            Wake::StreamClosed { gen } => {
                // cmux events stream closed: keep waiting on file events + the
                // timed re-check.
                if active_gen != 0 && gen == active_gen {
                    active_gen = 0;
                    hooked = false;
                }
            }
            Wake::Event { gen, ev } => {
                if gen != active_gen {
                    continue;
                }
                let name = ev.get("name").and_then(Value::as_str).unwrap_or("");
                if name == EV_CANCEL {
                    return Outcome::with_stop(false, "CANCELLED", messages::cancelled(&live.name), "cancelled");
                }
                if name == EV_FILE {
                    let entries = drain_entries(&path, &mut offset);
                    if let Some(p) = check_entries(&entries, text, &mut acked) {
                        return p;
                    }
                    continue;
                }
                if ev_surface(&ev) != live.surface_id {
                    continue;
                }
                match name {
                    "agent.hook.UserPromptSubmit" => {
                        acked = true;
                    }
                    "agent.hook.Stop" => {
                        acked = true;
                        // the Stop hook can fire a hair before the transcript line is flushed
                        for attempt in 0..3 {
                            let entries = drain_entries(&path, &mut offset);
                            if let Some(p) = check_entries(&entries, text, &mut acked) {
                                return p;
                            }
                            if attempt < 2 {
                                events::wait_file_change(&live.transcript_path, 0.5);
                            }
                        }
                        return Outcome::new(false, "NO_TEXT", messages::no_text(&live.name));
                    }
                    "agent.hook.AskUserQuestion"
                    | "agent.hook.PermissionRequest"
                    | "agent.hook.Notification"
                    | "notification.created" => {
                        if let Some(p) = probe_turn(cfg, live, &mut offset, text, &mut acked) {
                            if p.code == "DIALOG_OPEN" {
                                return p;
                            }
                        }
                    }
                    "agent.hook.SessionEnd" => {
                        return Outcome::new(false, "SESSION_GONE", messages::session_ended(&live.name))
                    }
                    _ => {}
                }
            }
        }
    }
}

pub fn cancel(cfg: &Config, session_id: &str) -> Outcome {
    let lk = match discovery::lookup(cfg, session_id, None, true) {
        Ok(l) => l,
        Err(_) => return Outcome::new(false, "CMUX_SOCKET_DOWN", messages::cmux_down()),
    };
    let Some(live) = lk.live else {
        return Outcome::new(false, "SESSION_GONE", messages::session_gone(""));
    };
    let Some(ist) = lk.ist else {
        return Outcome::new(false, "STATE_UNKNOWN", messages::state_unknown(&live.name));
    };
    let lc = ist.get("lifecycle").and_then(Value::as_str);
    if ist.get("state").and_then(Value::as_str) == Some("dialog") || lc == Some("needsInput") {
        return Outcome::new(false, "DIALOG_OPEN", messages::dialog_open(&live.name));
    }
    let argv = vec![
        cfg.cmux_bin.clone(),
        "send-key".to_string(),
        "--surface".to_string(),
        live.surface_id.clone(),
        "esc".to_string(),
    ];
    let cp = match run(&argv, Some(cfg.cs_timeout), None) {
        Ok(cp) => cp,
        Err(RunError::Timeout(_)) => return Outcome::new(false, "CMUX_TIMEOUT", messages::cmux_timeout()),
        Err(RunError::Io(_)) => return Outcome::new(false, "CMUX_SOCKET_DOWN", messages::cmux_down()),
    };
    if cp.returncode != 0 {
        let a = first_line(&cp.stderr);
        let detail = if !a.is_empty() {
            a
        } else {
            let b = first_line(&cp.stdout);
            if !b.is_empty() {
                b
            } else {
                format!("cmux send-key rc={}", cp.returncode)
            }
        };
        match guard_reason(&detail) {
            Some("DIALOG_OPEN") => {
                return Outcome::new(false, "DIALOG_OPEN", messages::dialog_open(&live.name))
            }
            Some("DRAFT_PRESENT") => {
                return Outcome::new(false, "DRAFT_PRESENT", messages::draft_present(&live.name))
            }
            _ => return Outcome::new(false, "CMD_FAILED", messages::cmd_failed(&detail)),
        }
    }
    state::journal_write(
        cfg,
        json!({"action": "cancel", "session": truncate_chars(session_id, 8), "surface": live.surface_id}),
    );
    log_event(
        cfg,
        "cancel_sent",
        json!({"session": truncate_chars(session_id, 8), "surface": live.surface_id}),
    );
    Outcome::new(true, "OK", messages::cancelled(&live.name))
}

pub fn read_recent(cfg: &Config, session_id: &str, n: Option<usize>) -> Outcome {
    let lk = match discovery::lookup(cfg, session_id, None, false) {
        Ok(l) => l,
        Err(_) => return Outcome::new(false, "CMUX_SOCKET_DOWN", messages::cmux_down()),
    };
    let Some(live) = lk.live else {
        return Outcome::new(false, "SESSION_GONE", messages::session_gone(""));
    };
    if live.transcript_path.is_empty() {
        return Outcome::new(false, "STATE_UNKNOWN", messages::read_no_path(&live.name));
    }
    let count = match n {
        Some(v) if v > 0 => v,
        _ => cfg.read_default,
    };
    let (shown, txt) = transcript::summary_with_count(&live.transcript_path, count, 800);
    if shown == 0 || txt == transcript::EMPTY_SUMMARY {
        return Outcome::new(true, "OK", messages::read_empty(&live.name));
    }
    let mut out = format!("{}\n{}", messages::read_header(&live.name, shown), txt);
    if shown >= count && count <= cfg.read_default {
        out.push_str("\n\n");
        out.push_str(&messages::read_more_hint());
    }
    Outcome::new(true, "OK", out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{cfg_for, temp_dir, write_file};
    use serde_json::json;
    use std::os::unix::fs::PermissionsExt;
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread;

    const SID: &str = "11111111-2222-3333-4444-555555555555";
    const SFACE: &str = "AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE";

    #[test]
    fn guard_reason_maps_cmux_texts() {
        let dialog = "Error: send-key: C6915418 is waiting on a question or dialog, so nothing was sent. Retry once it is answered, or pass --force to send anyway.";
        assert_eq!(guard_reason(dialog), Some("DIALOG_OPEN"));
        let draft = "Error: paste: ABC holds text someone is typing (draft), so nothing was sent.";
        assert_eq!(guard_reason(draft), Some("DRAFT_PRESENT"));
        assert_eq!(guard_reason("cmux: socket not found"), None);
    }

    #[test]
    fn ack_in_matches_full_or_tail() {
        let u = json!({"type": "user", "uuid": "u1", "message": {"role": "user", "content": "hello world"}});
        assert!(ack_in(&[u.clone()], "hello world"));
        assert!(ack_in(&[u.clone()], "  hello world  "));
        assert!(!ack_in(&[u.clone()], "something else"));
        assert!(!ack_in(&[u], ""));
        let long = "a".repeat(250);
        let u2 = json!({"type": "user", "uuid": "u1", "message": {"role": "user", "content": format!("prefix {}", long)}});
        assert!(ack_in(&[u2], &long));
    }

    fn assistant_line(text: &str) -> String {
        json!({
            "type": "assistant", "uuid": "a1",
            "message": {"role": "assistant", "stop_reason": "end_turn", "content": [{"type": "text", "text": text}]}
        })
        .to_string()
    }

    fn user_line(text: &str) -> String {
        json!({"type": "user", "uuid": "u1", "message": {"role": "user", "content": text}}).to_string()
    }

    fn fake_cmux(dir: &std::path::Path, reply: &str) -> String {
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
  paste)
    cat > "$d/paste_stdin"
    cat "$d/paste_line.jsonl" >> "$d/transcript.jsonl" ;;
  events)
    printf '%s\n' '{{"type":"ack","resume":{{"next_seq":100}}}}'
    exec sleep 30 ;;
  send-key) exit 0 ;;
esac
"#,
            dir.display()
        );
        write_file(&script, &body);
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        write_file(&dir.join("paste_line.jsonl"), &format!("{}\n{}\n", user_line("hello"), assistant_line(reply)));
        script.to_string_lossy().into_owned()
    }

    struct FakeEnv {
        dir: std::path::PathBuf,
        cfg: Config,
        child: std::process::Child,
        pid: i64,
        live: LiveSession,
    }

    impl Drop for FakeEnv {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    fn setup(reply: &str, hook: &str, ist_lifecycle: &str, ist_state: &str) -> FakeEnv {
        let dir = temp_dir("cmux-bridge-rs-ctl-");
        let link = dir.join("claude");
        let _ = std::os::unix::fs::symlink("/bin/sleep", &link);
        let child = Command::new(&link)
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn fake claude");
        let pid = child.id() as i64;
        let mut cfg = cfg_for(&dir);
        cfg.cmux_bin = fake_cmux(&dir, reply);
        let transcript = dir.join("transcript.jsonl");
        write_file(&transcript, "");
        let sessions = json!({"sessions": [{
            "agent": "claude", "active_for_surface": true,
            "session_id": SID, "surface_id": SFACE, "workspace_id": "W",
            "cwd": "/Users/xuan/SEC/chat", "pid": pid, "agent_lifecycle": hook,
            "updated_at_unix": 1798350000.0, "transcript_path": transcript.to_string_lossy()
        }]});
        write_file(&dir.join("sessions.json"), &sessions.to_string());
        write_file(
            &dir.join(format!("state_{}.json", SFACE)),
            &json!({"surface_id": SFACE, "state": ist_state, "lifecycle": ist_lifecycle}).to_string(),
        );
        let live = LiveSession {
            session_id: SID.to_string(),
            surface_id: SFACE.to_string(),
            workspace_id: "W".to_string(),
            cwd: "/Users/xuan/SEC/chat".to_string(),
            name: "chat".to_string(),
            state: "等待输入".to_string(),
            pid,
            updated_at: 0.0,
            updated_at_iso: String::new(),
            transcript_path: transcript.to_string_lossy().into_owned(),
            hook_lifecycle: hook.to_string(),
        };
        FakeEnv { dir, cfg, child, pid, live }
    }

    fn ist_of(env: &FakeEnv) -> Value {
        discovery::input_state(&env.cfg, SFACE).expect("input_state")
    }

    #[test]
    fn submit_end_to_end_is_event_driven() {
        let env = setup("PONG", "idle", "idle", "empty");
        let cancel = CancelToken::new();
        let hint = env.live.clone();
        let out = submit(&env.cfg, SID, "hello", Some(&cancel), Some(&hint));
        assert!(out.ok, "{:?}", out);
        assert_eq!(out.code, "OK");
        assert_eq!(out.text, "PONG");
        let log = std::fs::read_to_string(env.dir.join("log")).unwrap();
        let cmds: Vec<&str> = log.lines().map(|l| l.split(' ').next().unwrap_or("")).collect();
        assert!(!cmds.contains(&"sessions"), "hint should skip sessions list: {:?}", cmds);
        assert!(!cmds.contains(&"tree"));
        assert!(cmds.contains(&"paste"));
        assert_eq!(std::fs::read_to_string(env.dir.join("paste_stdin")).unwrap(), "hello");
        assert!(!log.contains("hello"), "prompt text must not appear in argv: {}", log);
    }

    #[test]
    fn submit_twice_is_duplicate() {
        let env = setup("PONG", "idle", "idle", "empty");
        let cancel = CancelToken::new();
        let hint = env.live.clone();
        let out1 = submit(&env.cfg, SID, "hello", Some(&cancel), Some(&hint));
        assert!(out1.ok);
        let out2 = submit(&env.cfg, SID, "hello", Some(&cancel), Some(&hint));
        assert!(!out2.ok);
        assert_eq!(out2.code, "DUPLICATE");
    }

    #[test]
    fn submit_draft_and_dialog_are_refused_before_paste() {
        let env = setup("PONG", "idle", "idle", "draft");
        let out = submit(&env.cfg, SID, "hello", None, None);
        assert!(!out.ok);
        assert_eq!(out.code, "DRAFT_PRESENT");
        assert!(!env.dir.join("log").exists() || !std::fs::read_to_string(env.dir.join("log")).unwrap().contains("paste"));

        let env = setup("PONG", "idle", "idle", "dialog");
        let out = submit(&env.cfg, SID, "hello", None, None);
        assert_eq!(out.code, "DIALOG_OPEN");
    }

    #[test]
    fn wait_turn_hookless_file_append_ends_turn_without_probing() {
        let mut env = setup("PONG", "idle", "unknown", "empty");
        env.cfg.hookless_poll = 10.0;
        let ist = ist_of(&env);
        let (tx, rx) = mpsc::channel::<Wake>();
        // remove the fake cmux log so we can assert zero cmux calls while waiting
        let logp = env.dir.join("log");
        let _ = std::fs::remove_file(&logp);
        let path = env.live.transcript_path.clone();
        let t = thread::spawn(move || {
            thread::sleep(Duration::from_millis(100));
            let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
            use std::io::Write;
            f.write_all(format!("{}\n{}\n", user_line("hello"), assistant_line("PONG")).as_bytes()).unwrap();
        });
        let out = wait_turn(&env.cfg, &env.live, 0, Some(&ist), None, &tx, rx, None, "hello");
        t.join().unwrap();
        assert!(out.ok);
        assert_eq!(out.text, "PONG");
        assert!(!logp.exists(), "no cmux calls while waiting");
    }

    #[test]
    fn wait_turn_stop_event_waits_for_transcript_flush() {
        let env = setup("PONG", "idle", "idle", "empty");
        let ist = ist_of(&env);
        let (tx, rx) = mpsc::channel::<Wake>();
        let stream = EventStream::open(&env.cfg, None, events::next_gen(), tx.clone()).unwrap();
        assert!(stream.wait_ack(Duration::from_secs(2)));
        let gen = stream.gen;
        let path = env.live.transcript_path.clone();
        let t = thread::spawn(move || {
            thread::sleep(Duration::from_millis(150));
            let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
            use std::io::Write;
            f.write_all(format!("{}\n", assistant_line("LATE-REPLY")).as_bytes()).unwrap();
        });
        let tx2 = tx.clone();
        let ev = json!({"name": "agent.hook.Stop", "surface_id": SFACE});
        thread::spawn(move || {
            let _ = tx2.send(Wake::Event { gen, ev });
        });
        let out = wait_turn(&env.cfg, &env.live, 0, Some(&ist), Some(&stream), &tx, rx, None, "hello");
        t.join().unwrap();
        assert!(out.ok, "{:?}", out);
        assert_eq!(out.text, "LATE-REPLY");
        drop(stream);
    }

    #[test]
    fn wait_turn_stop_event_without_text_is_no_text() {
        let env = setup("PONG", "idle", "idle", "empty");
        let ist = ist_of(&env);
        let (tx, rx) = mpsc::channel::<Wake>();
        let stream = EventStream::open(&env.cfg, None, events::next_gen(), tx.clone()).unwrap();
        assert!(stream.wait_ack(Duration::from_secs(2)));
        let gen = stream.gen;
        let ev = json!({"name": "agent.hook.Stop", "surface_id": SFACE});
        let tx2 = tx.clone();
        thread::spawn(move || {
            let _ = tx2.send(Wake::Event { gen, ev });
        });
        let out = wait_turn(&env.cfg, &env.live, 0, Some(&ist), Some(&stream), &tx, rx, None, "hello");
        assert!(!out.ok);
        assert_eq!(out.code, "NO_TEXT");
    }

    #[test]
    fn wait_turn_cancel_wakes_immediately() {
        let env = setup("PONG", "idle", "idle", "empty");
        let ist = ist_of(&env);
        let (tx, rx) = mpsc::channel::<Wake>();
        let cancel = CancelToken::new();
        let c2 = cancel.clone();
        let tx2 = tx.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(100));
            c2.set();
            let _ = tx2.send(Wake::Cancel);
        });
        let t0 = Instant::now();
        let out = wait_turn(&env.cfg, &env.live, 0, Some(&ist), None, &tx, rx, Some(&cancel), "hello");
        assert!(!out.ok);
        assert_eq!(out.code, "CANCELLED");
        assert_eq!(out.stop_reason, "cancelled");
        assert!(t0.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn wait_turn_hookless_dialog_detected_by_probe() {
        let mut env = setup("PONG", "idle", "unknown", "empty");
        env.cfg.hookless_poll = 0.05;
        write_file(
            &env.dir.join(format!("state_{}.json", SFACE)),
            &json!({"surface_id": SFACE, "state": "dialog", "lifecycle": "needsInput"}).to_string(),
        );
        let ist = ist_of(&env);
        let (tx, rx) = mpsc::channel::<Wake>();
        let out = wait_turn(&env.cfg, &env.live, 0, Some(&ist), None, &tx, rx, None, "hello");
        assert!(!out.ok);
        assert_eq!(out.code, "DIALOG_OPEN");
    }

    #[test]
    fn read_recent_returns_header_and_summary() {
        let env = setup("PONG", "idle", "idle", "empty");
        write_file(
            &env.dir.join("transcript.jsonl"),
            &format!("{}\n{}\n", user_line("hello"), assistant_line("PONG")),
        );
        let out = read_recent(&env.cfg, SID, Some(2));
        assert!(out.ok);
        assert!(out.text.starts_with("📋 「chat」最近 2 条："), "{}", out.text);
        assert!(out.text.contains("你：hello"));
        assert!(out.text.contains("Claude：PONG"));
    }

    #[test]
    fn cancel_sends_esc_when_idle_and_refuses_dialog() {
        let env = setup("PONG", "idle", "idle", "empty");
        let out = cancel(&env.cfg, SID);
        assert!(out.ok, "{:?}", out);
        let log = std::fs::read_to_string(env.dir.join("log")).unwrap();
        assert!(log.contains("send-key --surface AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE esc"), "{}", log);

        let env2 = setup("PONG", "idle", "idle", "dialog");
        let out2 = cancel(&env2.cfg, SID);
        assert!(!out2.ok);
        assert_eq!(out2.code, "DIALOG_OPEN");
        let log2 = std::fs::read_to_string(env2.dir.join("log")).unwrap_or_default();
        assert!(!log2.contains("send-key"), "{}", log2);
    }
}
