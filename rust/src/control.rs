//! Submit prompts to existing cmux Claude Code surfaces, wait for the turn, cancel.

use crate::config::Config;
use crate::discovery::{self, cmux_socket, LiveSession};
use crate::events::{self, EventStream, Wake};
use crate::messages;
use crate::state::{self, LockError, SessionLock};
use crate::transcript;
use crate::util::{log_event, run, tail_chars, truncate_chars, CmdOutput, RunError};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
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
    /// The session resolved during this operation, when available. Carrying it
    /// avoids a second lookup solely to render the reply identity tag.
    pub live: Option<LiveSession>,
}

/// Live progress emitted while a turn runs (tool name + sanitized input, or
/// failure status). Tool output text is never included.
#[derive(Debug, Clone, PartialEq)]
pub enum ProgressEvent {
    ToolCall {
        id: String,
        name: String,
        input: Value,
    },
    ToolFailed {
        id: String,
        name: String,
    },
}

impl Outcome {
    fn new(ok: bool, code: &'static str, text: String) -> Outcome {
        Outcome {
            ok,
            code,
            text,
            stop_reason: "end_turn",
            live: None,
        }
    }
    fn with_stop(ok: bool, code: &'static str, text: String, stop_reason: &'static str) -> Outcome {
        Outcome {
            ok,
            code,
            text,
            stop_reason,
            live: None,
        }
    }
    fn carrying_live(mut self, live: &LiveSession) -> Outcome {
        if self.live.is_none() {
            self.live = Some(live.clone());
        }
        self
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
        Arc::new(CancelToken {
            inner: Mutex::new(CancelInner {
                set: false,
                waker: None,
            }),
        })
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

fn failed_cmd(stderr: String) -> Result<CmdOutput, RunError> {
    Ok(CmdOutput {
        returncode: 1,
        stdout: String::new(),
        stderr,
    })
}

fn paste(cfg: &Config, surface_id: &str, text: &str) -> Result<CmdOutput, RunError> {
    // Prefer the native v2 socket (no process spawn). Before pasting, re-read
    // input_state as the CLI's own guard does, so a draft/dialog that appeared
    // after the caller's earlier check still blocks the write. Transport or
    // protocol mismatches fall back to the CLI; a definitive server decision
    // (draft/dialog/not_found) is returned as a failed command result.
    let mut native_ok = true;
    match cmux_socket::input_state(cfg, surface_id) {
        Ok(v) => {
            let st = v.get("state").and_then(Value::as_str);
            let lc = v.get("lifecycle").and_then(Value::as_str);
            if st == Some("draft") {
                return failed_cmd("draft_present".to_string());
            }
            if st == Some("dialog") || lc == Some("needsInput") {
                return failed_cmd("dialog_open".to_string());
            }
            if st != Some("empty") {
                return failed_cmd(format!("state_{}", st.unwrap_or("unknown")));
            }
        }
        Err(e) if !e.is_fallback() => return failed_cmd(e.describe()),
        Err(_) => native_ok = false,
    }
    if native_ok {
        match cmux_socket::paste(cfg, surface_id, text) {
            Ok(_) => {
                return Ok(CmdOutput {
                    returncode: 0,
                    stdout: "OK".to_string(),
                    stderr: String::new(),
                })
            }
            Err(e) if !e.is_fallback() => return failed_cmd(e.describe()),
            Err(_) => {}
        }
    }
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

fn send_key(cfg: &Config, surface_id: &str, key: &str) -> Result<CmdOutput, RunError> {
    match cmux_socket::send_key(cfg, surface_id, key) {
        Ok(_) => {
            return Ok(CmdOutput {
                returncode: 0,
                stdout: "OK".to_string(),
                stderr: String::new(),
            })
        }
        Err(e) if !e.is_fallback() => {
            return Ok(CmdOutput {
                returncode: 1,
                stdout: String::new(),
                stderr: e.describe(),
            })
        }
        Err(_) => {}
    }
    let argv = vec![
        cfg.cmux_bin.clone(),
        "send-key".to_string(),
        "--surface".to_string(),
        surface_id.to_string(),
        key.to_string(),
    ];
    run(&argv, Some(cfg.cs_timeout), None)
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
    EventStream::open(cfg, Some(seq), gen2, tx.clone()).ok()
}

#[allow(dead_code)]
pub fn submit(
    cfg: &Config,
    session_id: &str,
    text: &str,
    cancel: Option<&Arc<CancelToken>>,
    hint: Option<&LiveSession>,
) -> Outcome {
    submit_with_progress(cfg, session_id, text, cancel, hint, None)
}

pub fn submit_with_progress(
    cfg: &Config,
    session_id: &str,
    text: &str,
    cancel: Option<&Arc<CancelToken>>,
    hint: Option<&LiveSession>,
    progress: Option<&mut dyn FnMut(ProgressEvent)>,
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
            return Outcome::new(
                false,
                "INTERNAL",
                messages::internal(&format!("OSError: {}", e)),
            )
        }
    };
    let result = submit_locked(cfg, session_id, text, cancel, hint, progress);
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
    mut progress: Option<&mut dyn FnMut(ProgressEvent)>,
) -> Result<Outcome, RunError> {
    let lk = match discovery::lookup(cfg, session_id, hint, true) {
        Ok(l) => l,
        Err(e) => {
            log_event(
                cfg,
                "submit_cmux_error",
                json!({"detail": truncate_chars(&e.0, 200)}),
            );
            return Ok(Outcome::new(
                false,
                "CMUX_SOCKET_DOWN",
                messages::cmux_down(),
            ));
        }
    };
    let Some(live) = lk.live else {
        return Ok(Outcome::new(
            false,
            "SESSION_GONE",
            messages::session_gone(""),
        ));
    };
    let Some(ist) = lk.ist else {
        // input_state unreadable (timeout / bad JSON); never guess.
        return Ok(Outcome::new(
            false,
            "STATE_UNKNOWN",
            messages::state_unknown(&live.name),
        ));
    };

    let st = ist.get("state").and_then(Value::as_str);
    let lc = ist.get("lifecycle").and_then(Value::as_str);
    if st == Some("dialog") || lc == Some("needsInput") {
        return Ok(Outcome::new(
            false,
            "DIALOG_OPEN",
            messages::dialog_open(&live.name),
        ));
    }
    if st == Some("draft") {
        return Ok(Outcome::new(
            false,
            "DRAFT_PRESENT",
            messages::draft_present(&live.name),
        ));
    }
    if st != Some("empty") {
        // Plain shells and unrecognised screens report state=unknown.
        return Ok(Outcome::new(
            false,
            "STATE_UNKNOWN",
            messages::state_unknown(&live.name),
        ));
    }
    if lc == Some("running") && live.hook_lifecycle == "running" {
        return Ok(Outcome::new(
            false,
            "BUSY",
            messages::busy_running(&live.name),
        ));
    }

    let h = state::prompt_hash(session_id, text);
    if state::is_duplicate(cfg, &h) {
        return Ok(Outcome::new(
            false,
            "DUPLICATE",
            messages::duplicate(cfg.dedup_window),
        ));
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
            // `live` is attached below on every returned Outcome so the reply
            // identity tag never needs a second session lookup.
            match guard_reason(&detail) {
                Some("DRAFT_PRESENT") => {
                    return Ok(Outcome::new(
                        false,
                        "DRAFT_PRESENT",
                        messages::draft_present(&live.name),
                    ))
                }
                Some("DIALOG_OPEN") => {
                    return Ok(Outcome::new(
                        false,
                        "DIALOG_OPEN",
                        messages::dialog_open(&live.name),
                    ))
                }
                _ => {
                    return Ok(Outcome::new(
                        false,
                        "CMD_FAILED",
                        messages::cmd_failed(&detail),
                    ))
                }
            }
        }
        state::remember(cfg, &h);
        log_event(
            cfg,
            "submit_pasted",
            json!({"session": truncate_chars(session_id, 8), "surface": live.surface_id, "chars": text.chars().count()}),
        );
        Ok(wait_turn(
            cfg,
            &live,
            baseline,
            Some(&ist),
            stream.as_ref(),
            &tx,
            rx,
            cancel,
            text,
            progress.take(),
        ))
    })();
    drop(stream);
    result.map(|o| o.carrying_live(&live))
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

fn check_entries(
    entries: &[Value],
    text: &str,
    acked: &mut bool,
    prog: &mut ToolProgress,
) -> Option<Outcome> {
    if !*acked && ack_in(entries, text) {
        *acked = true;
    }
    // Only progress from the current turn (after the prompt was acknowledged),
    // and before the final answer is returned in this batch.
    if *acked {
        prog.feed(entries);
    }
    final_text(entries).map(|fin| Outcome::new(true, "OK", fin))
}

fn probe_turn(
    cfg: &Config,
    live: &LiveSession,
    offset: &mut u64,
    text: &str,
    acked: &mut bool,
    prog: &mut ToolProgress,
) -> Option<Outcome> {
    let ist2 = discovery::input_state(cfg, &live.surface_id);
    if let Some(i) = &ist2 {
        if i.get("state").and_then(Value::as_str) == Some("dialog")
            || i.get("lifecycle").and_then(Value::as_str) == Some("needsInput")
        {
            return Some(Outcome::new(
                false,
                "DIALOG_OPEN",
                messages::dialog_during_turn(&live.name),
            ));
        }
    }
    let entries = drain_entries(&live.transcript_path, offset);
    check_entries(&entries, text, acked, prog)
}

/// Dedupes tool events within one turn and forwards at most 200 updates.
struct ToolProgress<'a> {
    sink: Option<&'a mut dyn FnMut(ProgressEvent)>,
    names: HashMap<String, String>,
    seen_use: HashSet<String>,
    seen_failed: HashSet<String>,
    emitted: usize,
}

impl<'a> ToolProgress<'a> {
    fn new(sink: Option<&'a mut dyn FnMut(ProgressEvent)>) -> Self {
        ToolProgress {
            sink,
            names: HashMap::new(),
            seen_use: HashSet::new(),
            seen_failed: HashSet::new(),
            emitted: 0,
        }
    }

    fn emit(&mut self, ev: ProgressEvent) {
        if self.emitted >= 200 {
            return;
        }
        if let Some(cb) = self.sink.as_mut() {
            self.emitted += 1;
            (**cb)(ev);
        }
    }

    fn feed(&mut self, entries: &[Value]) {
        if self.sink.is_none() || self.emitted >= 200 {
            return;
        }
        for entry in entries {
            for ev in transcript::tool_events(entry) {
                match ev {
                    transcript::ToolEvent::Use { id, name, input } => {
                        if !self.seen_use.insert(id.clone()) {
                            continue;
                        }
                        self.names.insert(id.clone(), name.clone());
                        self.emit(ProgressEvent::ToolCall { id, name, input });
                    }
                    transcript::ToolEvent::Failed { id } => {
                        if !self.seen_failed.insert(id.clone()) {
                            continue;
                        }
                        if let Some(name) = self.names.get(&id).cloned() {
                            self.emit(ProgressEvent::ToolFailed { id, name });
                        }
                    }
                }
            }
        }
    }
}

/// Wait for the turn to end. Event-driven: the cmux events stream wakes on
/// hook events; a kqueue file watch wakes on transcript appends (covers
/// sessions whose hooks don't report, and gets the reply as soon as it is
/// written). Only sessions without a lifecycle report — no hook events at all
/// — fall back to a timed input_state re-check (dialog detection needs it).
#[allow(clippy::too_many_arguments)]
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
    progress: Option<&mut dyn FnMut(ProgressEvent)>,
) -> Outcome {
    let mut prog = ToolProgress::new(progress);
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
    if let Some(p) = check_entries(&initial, text, &mut acked, &mut prog) {
        if let Some(w) = watch.as_mut() {
            w.stop();
        }
        return p;
    }

    loop {
        let now = Instant::now();
        if let Some(c) = cancel {
            if c.is_set() {
                return Outcome::with_stop(
                    false,
                    "CANCELLED",
                    messages::cancelled(&live.name),
                    "cancelled",
                );
            }
        }
        if now >= deadline {
            return Outcome::new(
                false,
                "TIMEOUT",
                messages::timeout(&live.name, cfg.turn_timeout),
            );
        }
        if !acked && now >= ack_deadline {
            return Outcome::new(
                false,
                "NO_ACK",
                messages::no_ack(&live.name, cfg.ack_timeout),
            );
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
                    if let Some(p) = probe_turn(cfg, live, &mut offset, text, &mut acked, &mut prog)
                    {
                        return p;
                    }
                }
                continue;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => continue,
        };
        match wake {
            Wake::Cancel => {
                return Outcome::with_stop(
                    false,
                    "CANCELLED",
                    messages::cancelled(&live.name),
                    "cancelled",
                )
            }
            Wake::File => {
                let entries = drain_entries(&path, &mut offset);
                if let Some(p) = check_entries(&entries, text, &mut acked, &mut prog) {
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
                    return Outcome::with_stop(
                        false,
                        "CANCELLED",
                        messages::cancelled(&live.name),
                        "cancelled",
                    );
                }
                if name == EV_FILE {
                    let entries = drain_entries(&path, &mut offset);
                    if let Some(p) = check_entries(&entries, text, &mut acked, &mut prog) {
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
                            if let Some(p) = check_entries(&entries, text, &mut acked, &mut prog) {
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
                        if let Some(p) =
                            probe_turn(cfg, live, &mut offset, text, &mut acked, &mut prog)
                        {
                            if p.code == "DIALOG_OPEN" {
                                return p;
                            }
                        }
                    }
                    "agent.hook.SessionEnd" => {
                        return Outcome::new(
                            false,
                            "SESSION_GONE",
                            messages::session_ended(&live.name),
                        )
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
    let cp = match send_key(cfg, &live.surface_id, "esc") {
        Ok(cp) => cp,
        Err(RunError::Timeout(_)) => {
            return Outcome::new(false, "CMUX_TIMEOUT", messages::cmux_timeout())
        }
        Err(RunError::Io(_)) => {
            return Outcome::new(false, "CMUX_SOCKET_DOWN", messages::cmux_down())
        }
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

#[allow(dead_code)]
pub fn read_recent(cfg: &Config, session_id: &str, n: Option<usize>) -> Outcome {
    read_recent_with_hint(cfg, session_id, None, n)
}

pub fn read_recent_with_hint(
    cfg: &Config,
    session_id: &str,
    hint: Option<&LiveSession>,
    n: Option<usize>,
) -> Outcome {
    let lk = match discovery::lookup(cfg, session_id, hint, true) {
        Ok(l) => l,
        Err(_) => return Outcome::new(false, "CMUX_SOCKET_DOWN", messages::cmux_down()),
    };
    let Some(live) = lk.live else {
        return Outcome::new(false, "SESSION_GONE", messages::session_gone(""));
    };
    if live.transcript_path.is_empty() {
        return Outcome::new(false, "STATE_UNKNOWN", messages::read_no_path(&live.name))
            .carrying_live(&live);
    }
    let count = match n {
        Some(v) if v > 0 => v,
        _ => cfg.read_default,
    };
    let (shown, txt) = transcript::summary_with_count(&live.transcript_path, count, 800);
    if shown == 0 || txt == transcript::EMPTY_SUMMARY {
        return Outcome::new(true, "OK", messages::read_empty(&live.name, &live.state))
            .carrying_live(&live);
    }
    let mut out = format!(
        "{}\n{}",
        messages::read_header(&live.name, shown, &live.state),
        txt
    );
    if shown >= count && count <= cfg.read_default {
        out.push_str("\n\n");
        out.push_str(&messages::read_more_hint());
    }
    Outcome::new(true, "OK", out).carrying_live(&live)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{cfg_for, temp_dir, write_file};
    use serde_json::json;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicBool, Ordering};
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
        assert!(ack_in(std::slice::from_ref(&u), "hello world"));
        assert!(ack_in(std::slice::from_ref(&u), "  hello world  "));
        assert!(!ack_in(std::slice::from_ref(&u), "something else"));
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
        json!({"type": "user", "uuid": "u1", "message": {"role": "user", "content": text}})
            .to_string()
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
        write_file(
            &dir.join("paste_line.jsonl"),
            &format!("{}\n{}\n", user_line("hello"), assistant_line(reply)),
        );
        script.to_string_lossy().into_owned()
    }

    struct FakeEnv {
        dir: std::path::PathBuf,
        cfg: Config,
        child: std::process::Child,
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
            &json!({"surface_id": SFACE, "state": ist_state, "lifecycle": ist_lifecycle})
                .to_string(),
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
        FakeEnv {
            dir,
            cfg,
            child,
            live,
        }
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
        let live = out.live.expect("submit carries resolved live session");
        assert_eq!(live.name, "chat");
        let log = std::fs::read_to_string(env.dir.join("log")).unwrap();
        let cmds: Vec<&str> = log
            .lines()
            .map(|l| l.split(' ').next().unwrap_or(""))
            .collect();
        assert!(
            !cmds.contains(&"sessions"),
            "hint should skip sessions list: {:?}",
            cmds
        );
        assert!(!cmds.contains(&"tree"));
        assert!(cmds.contains(&"paste"));
        assert_eq!(
            std::fs::read_to_string(env.dir.join("paste_stdin")).unwrap(),
            "hello"
        );
        assert!(
            !log.contains("hello"),
            "prompt text must not appear in argv: {}",
            log
        );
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
        assert!(
            !env.dir.join("log").exists()
                || !std::fs::read_to_string(env.dir.join("log"))
                    .unwrap()
                    .contains("paste")
        );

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
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap();
            use std::io::Write;
            f.write_all(format!("{}\n{}\n", user_line("hello"), assistant_line("PONG")).as_bytes())
                .unwrap();
        });
        let out = wait_turn(
            &env.cfg,
            &env.live,
            0,
            Some(&ist),
            None,
            &tx,
            rx,
            None,
            "hello",
            None,
        );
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
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap();
            use std::io::Write;
            f.write_all(format!("{}\n", assistant_line("LATE-REPLY")).as_bytes())
                .unwrap();
        });
        let tx2 = tx.clone();
        let ev = json!({"name": "agent.hook.Stop", "surface_id": SFACE});
        thread::spawn(move || {
            let _ = tx2.send(Wake::Event { gen, ev });
        });
        let out = wait_turn(
            &env.cfg,
            &env.live,
            0,
            Some(&ist),
            Some(&stream),
            &tx,
            rx,
            None,
            "hello",
            None,
        );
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
        let out = wait_turn(
            &env.cfg,
            &env.live,
            0,
            Some(&ist),
            Some(&stream),
            &tx,
            rx,
            None,
            "hello",
            None,
        );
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
        let out = wait_turn(
            &env.cfg,
            &env.live,
            0,
            Some(&ist),
            None,
            &tx,
            rx,
            Some(&cancel),
            "hello",
            None,
        );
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
        let out = wait_turn(
            &env.cfg,
            &env.live,
            0,
            Some(&ist),
            None,
            &tx,
            rx,
            None,
            "hello",
            None,
        );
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
        assert!(
            out.text
                .starts_with("📋 「chat」 · 💤 等待输入 · 最近 2 条："),
            "{}",
            out.text
        );
        assert!(out.text.contains("你：hello"));
        assert!(out.text.contains("Claude：PONG"));
    }

    #[test]
    fn cancel_sends_esc_when_idle_and_refuses_dialog() {
        let env = setup("PONG", "idle", "idle", "empty");
        let out = cancel(&env.cfg, SID);
        assert!(out.ok, "{:?}", out);
        let log = std::fs::read_to_string(env.dir.join("log")).unwrap();
        assert!(
            log.contains("send-key --surface AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE esc"),
            "{}",
            log
        );

        let env2 = setup("PONG", "idle", "idle", "dialog");
        let out2 = cancel(&env2.cfg, SID);
        assert!(!out2.ok);
        assert_eq!(out2.code, "DIALOG_OPEN");
        let log2 = std::fs::read_to_string(env2.dir.join("log")).unwrap_or_default();
        assert!(!log2.contains("send-key"), "{}", log2);
    }

    struct SockSrv {
        stop: std::sync::Arc<AtomicBool>,
        handle: Option<thread::JoinHandle<()>>,
        path: std::path::PathBuf,
    }

    impl Drop for SockSrv {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            let _ = std::os::unix::net::UnixStream::connect(&self.path);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    fn start_sock_server(
        sock: std::path::PathBuf,
        version: i64,
        state: &'static str,
        seen: std::sync::Arc<std::sync::Mutex<Vec<Value>>>,
    ) -> SockSrv {
        let listener = UnixListener::bind(&sock).unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let h = thread::spawn(move || {
            while !stop2.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let seen = seen.clone();
                        thread::spawn(move || {
                            let mut rdr = std::io::BufReader::new(stream.try_clone().unwrap());
                            let mut line = String::new();
                            if std::io::BufRead::read_line(&mut rdr, &mut line).is_err() {
                                return;
                            }
                            let req: Value =
                                serde_json::from_str(line.trim()).unwrap_or(Value::Null);
                            let id = req
                                .get("id")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            let method = req
                                .get("method")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            seen.lock().unwrap().push(req.clone());
                            let result = if method == "system.capabilities" {
                                json!({"version": version, "methods": ["surface.input_state", "terminal.paste", "surface.send_key"]})
                            } else if method == "surface.input_state" {
                                let lifecycle = if state == "dialog" {
                                    "needsInput"
                                } else {
                                    "idle"
                                };
                                json!({
                                    "surface_id": req["params"]["surface_id"],
                                    "state": state,
                                    "lifecycle": lifecycle
                                })
                            } else {
                                json!({})
                            };
                            let resp = json!({"id": id, "ok": true, "result": result});
                            use std::io::Write;
                            let _ = stream.write_all(resp.to_string().as_bytes());
                            let _ = stream.write_all(b"\n");
                            let _ = stream.flush();
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        SockSrv {
            stop,
            handle: Some(h),
            path: sock,
        }
    }

    #[test]
    fn paste_and_send_key_prefer_native_socket() {
        let dir = temp_dir("cmux-bridge-rs-ctl-sock-");
        let sock = dir.join("cmux.sock");
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let srv = start_sock_server(sock, 2, "empty", seen.clone());
        let mut cfg = cfg_for(&dir);
        cfg.cmux_bin = "/nonexistent/cmux".to_string();
        cfg.cmux_socket = Some(srv.path.clone());
        let cp = paste(&cfg, SFACE, "hello native").unwrap();
        assert_eq!(cp.returncode, 0);
        let cp2 = send_key(&cfg, SFACE, "esc").unwrap();
        assert_eq!(cp2.returncode, 0);
        let seen = seen.lock().unwrap();
        let paste_req = seen
            .iter()
            .find(|r| r["method"] == "terminal.paste")
            .expect("paste request");
        assert_eq!(paste_req["params"]["text"], "hello native");
        assert_eq!(paste_req["params"]["submit_key"], "return");
        let key_req = seen
            .iter()
            .find(|r| r["method"] == "surface.send_key")
            .expect("send_key request");
        assert_eq!(key_req["params"]["key"], "esc");
    }

    #[test]
    fn paste_refuses_draft_or_dialog_before_native_paste() {
        for (state, expected) in [("draft", "DRAFT_PRESENT"), ("dialog", "DIALOG_OPEN")] {
            let dir = temp_dir("cmux-bridge-rs-ctl-sock3-");
            let sock = dir.join("cmux.sock");
            let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let srv = start_sock_server(sock, 2, state, seen.clone());
            let mut cfg = cfg_for(&dir);
            cfg.cmux_bin = "/nonexistent/cmux".to_string();
            cfg.cmux_socket = Some(srv.path.clone());
            let cp = paste(&cfg, SFACE, "must not land").unwrap();
            assert_eq!(cp.returncode, 1);
            assert_eq!(guard_reason(&cp.stderr), Some(expected));
            let seen = seen.lock().unwrap();
            assert!(
                !seen.iter().any(|r| r["method"] == "terminal.paste"),
                "must not paste over {}: {:?}",
                state,
                *seen
            );
        }
    }

    #[test]
    fn paste_falls_back_to_cli_on_version_mismatch() {
        let dir = temp_dir("cmux-bridge-rs-ctl-sock2-");
        let sock = dir.join("cmux.sock");
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let srv = start_sock_server(sock, 1, "empty", seen);
        let mut cfg = cfg_for(&dir);
        cfg.cmux_bin = fake_cmux(&dir, "PONG");
        cfg.cmux_socket = Some(srv.path.clone());
        let cp = paste(&cfg, SFACE, "hello fallback").unwrap();
        assert_eq!(cp.returncode, 0);
        assert_eq!(
            std::fs::read_to_string(dir.join("paste_stdin")).unwrap(),
            "hello fallback"
        );
        let log = std::fs::read_to_string(dir.join("log")).unwrap();
        assert!(log.contains("paste --surface"), "{}", log);
    }

    #[test]
    fn read_recent_with_hint_skips_sessions_list() {
        let env = setup("PONG", "idle", "idle", "empty");
        write_file(
            &env.dir.join("transcript.jsonl"),
            &format!("{}\n{}\n", user_line("hello"), assistant_line("PONG")),
        );
        let _ = std::fs::remove_file(env.dir.join("log"));
        let out = read_recent_with_hint(&env.cfg, SID, Some(&env.live), Some(2));
        assert!(out.ok);
        assert!(
            out.text
                .starts_with("📋 「chat」 · 💤 等待输入 · 最近 2 条："),
            "{}",
            out.text
        );
        assert!(out.live.is_some());
        let log = std::fs::read_to_string(env.dir.join("log")).unwrap_or_default();
        assert!(
            !log.contains("sessions"),
            "hint must skip sessions list: {}",
            log
        );
        assert!(log.contains("rpc surface.input_state"), "{}", log);
    }

    #[test]
    fn submit_emits_tool_progress_without_tool_output() {
        let env = setup("PONG", "idle", "idle", "empty");
        let tool_use = json!({
            "type": "assistant", "uuid": "a0",
            "message": {"role": "assistant", "stop_reason": "tool_use", "content": [
                {"type": "text", "text": "checking"},
                {"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {"command": "echo hi", "description": "run"}}
            ]}
        });
        let tool_result = json!({
            "type": "user", "uuid": "u2",
            "message": {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_1", "is_error": true, "content": "SECRET-OUTPUT"}
            ]}
        });
        write_file(
            &env.dir.join("paste_line.jsonl"),
            &format!(
                "{}\n{}\n{}\n{}\n",
                user_line("hello"),
                tool_use,
                tool_result,
                assistant_line("PONG")
            ),
        );
        let mut events: Vec<ProgressEvent> = Vec::new();
        let mut cb = |ev: ProgressEvent| events.push(ev);
        let hint = env.live.clone();
        let cancel = CancelToken::new();
        let out = submit_with_progress(
            &env.cfg,
            SID,
            "hello",
            Some(&cancel),
            Some(&hint),
            Some(&mut cb),
        );
        assert!(out.ok, "{:?}", out);
        assert_eq!(out.text, "PONG");
        assert!(
            events.iter().any(|e| matches!(
                e,
                ProgressEvent::ToolCall { id, name, input }
                    if id == "toolu_1" && name == "Bash"
                        && input.get("command").and_then(Value::as_str) == Some("echo hi")
            )),
            "{:?}",
            events
        );
        assert!(
            events.iter().any(|e| matches!(
                e,
                ProgressEvent::ToolFailed { id, name } if id == "toolu_1" && name == "Bash"
            )),
            "{:?}",
            events
        );
        // Tool output text is never carried in ProgressEvent.
        let dbg = format!("{:?}", events);
        assert!(!dbg.contains("SECRET-OUTPUT"), "{}", dbg);
    }
}
