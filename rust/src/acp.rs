//! ACP (Agent Client Protocol) server over stdio NDJSON JSON-RPC 2.0.
//!
//! cc-connect runs this as `type = "acp"` agent. It exposes live cmux Claude Code
//! sessions via session/list and drives an existing session via session/prompt,
//! session/cancel. session/new creates a new workspace in cmux running Claude
//! Code; the bridge never spawns claude directly outside cmux.

use crate::config::{Config, ConfigStore};
use crate::control::{self, CancelToken, Outcome};
use crate::discovery::{self, LiveSession};
use crate::messages;
use crate::util::{ensure_state_dir, log_event, truncate_chars};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::io::{self, BufRead, Write};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

pub const UNBOUND_SID: &str = "cmux-unbound";
pub const VERSION: &str = "0.1.0";

/// If spawning a new session fails, cc-connect would only show
/// "启动 Agent 会话失败" in the chat. Return this placeholder id instead and
/// keep the failure text for the next prompt, which is shown to the user.
pub struct AcpServer {
    base: Arc<Config>,
    cfg_store: Mutex<ConfigStore>,
    bin_baseline: Option<BinaryStamp>,
    bin_failed: Mutex<Option<BinaryStamp>>,
    out: Mutex<Box<dyn Write + Send>>,
    session_id: Mutex<String>,
    inflight: Mutex<HashMap<String, Arc<CancelToken>>>,
    hints: Mutex<HashMap<String, LiveSession>>,
    spawn_error: Mutex<Option<String>>,
    last_tagged_sid: Mutex<Option<String>>,
    stop: AtomicBool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct BinaryStamp {
    dev: u64,
    ino: u64,
    mtime_sec: i64,
    mtime_nsec: i64,
    len: u64,
}

fn binary_stamp(path: Option<&Path>) -> Option<BinaryStamp> {
    let p = path?;
    let md = fs::metadata(p).ok()?;
    if !md.is_file() {
        return None;
    }
    Some(BinaryStamp {
        dev: md.dev(),
        ino: md.ino(),
        mtime_sec: md.mtime(),
        mtime_nsec: md.mtime_nsec(),
        len: md.len(),
    })
}

fn preflight_binary(path: &Path) -> Result<(), String> {
    let argv = vec![path.to_string_lossy().into_owned(), "version".to_string()];
    match crate::util::run(&argv, Some(5.0), None) {
        Ok(cp) if cp.returncode == 0 => {
            let v = cp.stdout.trim();
            if v.is_empty() {
                Err("新版本没有输出版本号".to_string())
            } else {
                Ok(())
            }
        }
        Ok(cp) => {
            let detail: String = cp.stderr.trim().chars().take(120).collect();
            Err(format!("退出码 {}: {}", cp.returncode, detail))
        }
        Err(e) => Err(e.to_string()),
    }
}

impl AcpServer {
    pub fn new(cfg: Arc<Config>) -> AcpServer {
        AcpServer::with_writer(cfg, Box::new(io::stdout()))
    }

    pub fn with_writer(cfg: Arc<Config>, out: Box<dyn Write + Send>) -> AcpServer {
        let mut store = ConfigStore::new((*cfg).clone());
        if let Some(e) = store.take_error() {
            log_event(
                &cfg,
                "config_file_invalid",
                json!({"detail": truncate_chars(&e, 200)}),
            );
        }
        let first = store.current().clone();
        let bin_baseline = binary_stamp(first.self_path.as_deref());
        AcpServer {
            base: cfg,
            cfg_store: Mutex::new(store),
            bin_baseline,
            bin_failed: Mutex::new(None),
            out: Mutex::new(out),
            session_id: Mutex::new(String::new()),
            inflight: Mutex::new(HashMap::new()),
            hints: Mutex::new(HashMap::new()),
            spawn_error: Mutex::new(None),
            last_tagged_sid: Mutex::new(None),
            stop: AtomicBool::new(false),
        }
    }

    /// Refresh the bridge-owned config file and return (current, changed, error).
    fn cfg_info(&self) -> (Arc<Config>, bool, Option<String>) {
        let mut store = self.cfg_store.lock().unwrap_or_else(|e| e.into_inner());
        let r = store.refresh();
        if let Some(e) = &r.error {
            log_event(
                &self.base,
                "config_reload_failed",
                json!({"detail": truncate_chars(e, 200)}),
            );
        }
        (Arc::new(store.current().clone()), r.changed, r.error)
    }

    fn cfg(&self) -> Arc<Config> {
        self.cfg_info().0
    }

    fn binary_reload_ready(&self, cfg: &Config) -> Result<bool, String> {
        let Some(path) = cfg.self_path.as_deref() else {
            return Ok(false);
        };
        let Some(stamp) = binary_stamp(Some(path)) else {
            return Ok(false);
        };
        if self.bin_baseline.as_ref() == Some(&stamp) {
            return Ok(false);
        }
        {
            let failed = self.bin_failed.lock().unwrap_or_else(|e| e.into_inner());
            if failed.as_ref() == Some(&stamp) {
                return Ok(false);
            }
        }
        match preflight_binary(path) {
            Ok(()) => Ok(true),
            Err(e) => {
                *self.bin_failed.lock().unwrap_or_else(|e| e.into_inner()) = Some(stamp);
                log_event(
                    &self.base,
                    "reload_preflight_failed",
                    json!({"path": path.to_string_lossy(), "detail": truncate_chars(&e, 200)}),
                );
                Err(e)
            }
        }
    }

    fn request_exit(&self, reason: &str) {
        if !self.stop.swap(true, Ordering::SeqCst) {
            log_event(
                &self.base,
                "acp_reload_exit",
                json!({"reason": reason, "pid": std::process::id()}),
            );
        }
    }

    fn maybe_auto_reload(&self) {
        if !self
            .inflight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
        {
            return;
        }
        let (cfg, _changed, cfg_err) = self.cfg_info();
        if cfg_err.is_some() {
            return;
        }
        if matches!(self.binary_reload_ready(&cfg), Ok(true)) {
            self.request_exit("binary_changed");
        }
    }

    // ---- transport -------------------------------------------------------
    fn send(&self, obj: &Value) {
        let line = match serde_json::to_string(obj) {
            Ok(s) => s,
            Err(_) => return,
        };
        let mut out = self.out.lock().unwrap_or_else(|e| e.into_inner());
        let res = out
            .write_all(line.as_bytes())
            .and_then(|_| out.write_all(b"\n"))
            .and_then(|_| out.flush());
        if res.is_err() {
            self.stop.store(true, Ordering::Relaxed);
        }
    }

    fn reply_result(&self, mid: &Value, result: Value) {
        self.send(&json!({"jsonrpc": "2.0", "id": mid, "result": result}));
    }

    fn reply_error(&self, mid: &Value, code: i64, message: &str) {
        self.send(
            &json!({"jsonrpc": "2.0", "id": mid, "error": {"code": code, "message": message}}),
        );
    }

    fn notify(&self, method: &str, params: Value) {
        self.send(&json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }

    fn emit_text(&self, session_id: &str, text: &str) {
        self.notify(
            "session/update",
            json!({
                "sessionId": session_id,
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": text}
                }
            }),
        );
    }

    /// Optionally append one session identity line to a successful reply.
    fn decorate_reply(
        &self,
        cfg: &Config,
        sid: &str,
        hint: Option<&LiveSession>,
        out: &Outcome,
    ) -> String {
        if !out.ok || cfg.reply_tag == "off" {
            return out.text.clone();
        }
        if cfg.reply_tag != "always" {
            let last = self
                .last_tagged_sid
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if last.as_deref() == Some(sid) {
                return out.text.clone();
            }
        }
        let live = match &out.live {
            Some(l) => l.clone(),
            None => match discovery::lookup(cfg, sid, hint, true) {
                Ok(lk) => match lk.live {
                    Some(l) => l,
                    None => return out.text.clone(),
                },
                Err(_) => return out.text.clone(),
            },
        };
        let tag = messages::reply_tag(&live.name, &live.state);
        if tag.is_empty() {
            return out.text.clone();
        }
        *self
            .last_tagged_sid
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(sid.to_string());
        if out.text.is_empty() {
            tag
        } else {
            format!("{}\n\n{}", out.text, tag)
        }
    }

    // ---- dispatch --------------------------------------------------------
    pub fn feed_line(self: &Arc<Self>, raw: &str) {
        let raw = raw.trim();
        if raw.is_empty() {
            return;
        }
        let msg: Value = match serde_json::from_str(raw) {
            Ok(m) => m,
            Err(_) => {
                log_event(
                    &self.base,
                    "acp_bad_json",
                    json!({"bytes": raw.chars().count()}),
                );
                return;
            }
        };
        if !msg.is_object() {
            return;
        }
        let Some(method) = msg.get("method").and_then(Value::as_str) else {
            return; // response to a server->client request; we send none
        };
        let method = method.to_string();
        let mid = msg.get("id").filter(|v| !v.is_null()).cloned();
        let params = match msg.get("params") {
            Some(v) if v.is_object() => v.clone(),
            _ => json!({}),
        };
        match mid {
            None => self.on_notification(&method, &params),
            Some(mid) => self.on_request(mid, &method, &params),
        }
    }

    fn sid_or_session(&self, params: &Value) -> String {
        match params.get("sessionId").and_then(Value::as_str) {
            Some(s) if !s.is_empty() => s.to_string(),
            _ => self
                .session_id
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone(),
        }
    }

    fn on_notification(&self, method: &str, params: &Value) {
        if method == "session/cancel" {
            let sid = self.sid_or_session(params);
            self.cancel(&sid);
            return;
        }
        log_event(&self.base, "acp_notification", json!({"method": method}));
    }

    fn cancel(&self, sid: &str) {
        if sid == UNBOUND_SID {
            return;
        }
        let token = self
            .inflight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(sid)
            .cloned();
        if let Some(t) = token {
            t.set();
        }
        let cfg = self.cfg();
        let out = control::cancel(&cfg, sid);
        log_event(
            &cfg,
            "acp_cancel",
            json!({"session": truncate_chars(sid, 8), "ok": out.ok, "code": out.code}),
        );
    }

    fn on_request(self: &Arc<Self>, mid: Value, method: &str, params: &Value) {
        match method {
            "initialize" => {
                self.reply_result(
                    &mid,
                    json!({
                        "protocolVersion": 1,
                        "agentCapabilities": {
                            "loadSession": true,
                            "sessionCapabilities": {"list": {}, "resume": {}}
                        },
                        "agentInfo": {"name": "cmux-bridge", "version": VERSION}
                    }),
                );
            }
            "session/list" => self.handle_list(&mid),
            "session/resume" | "session/load" => self.handle_resume(&mid, params),
            "session/new" => {
                let cwd = params.get("cwd").and_then(Value::as_str).unwrap_or("");
                let cfg = self.cfg();
                match discovery::spawn_session(&cfg, cwd) {
                    Ok(live) => {
                        let sid = live.session_id.clone();
                        *self.session_id.lock().unwrap_or_else(|e| e.into_inner()) = sid.clone();
                        self.hints
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(sid.clone(), live);
                        *self.spawn_error.lock().unwrap_or_else(|e| e.into_inner()) = None;
                        log_event(
                            &cfg,
                            "acp_new_spawned",
                            json!({"session": truncate_chars(&sid, 8)}),
                        );
                        self.reply_result(&mid, json!({"sessionId": sid}));
                    }
                    Err(e) => {
                        log_event(
                            &cfg,
                            "acp_new_failed",
                            json!({"detail": truncate_chars(&e.0, 200)}),
                        );
                        *self.session_id.lock().unwrap_or_else(|e| e.into_inner()) =
                            UNBOUND_SID.to_string();
                        *self.spawn_error.lock().unwrap_or_else(|e| e.into_inner()) =
                            Some(messages::new_session_failed());
                        self.reply_result(&mid, json!({"sessionId": UNBOUND_SID}));
                    }
                }
            }
            "session/prompt" => {
                let srv = self.clone();
                let mid2 = mid.clone();
                let params2 = params.clone();
                thread::spawn(move || srv.handle_prompt(mid2, &params2));
            }
            "session/cancel" => {
                let sid = self.sid_or_session(params);
                self.cancel(&sid);
                self.reply_result(&mid, json!({}));
            }
            _ => self.reply_error(
                &mid,
                -32601,
                &format!("method not supported by cmux-bridge: {}", method),
            ),
        }
    }

    // ---- handlers --------------------------------------------------------
    fn handle_list(&self, mid: &Value) {
        let cfg = self.cfg();
        match discovery::list_live_sessions(&cfg, true) {
            Err(e) => {
                log_event(
                    &cfg,
                    "acp_list_error",
                    json!({"detail": truncate_chars(&e.0, 200)}),
                );
                self.reply_error(mid, -32000, &messages::list_unavailable(&e.0));
            }
            Ok(live) => {
                let sessions: Vec<Value> = live
                    .iter()
                    .map(|s| {
                        json!({
                            "sessionId": s.session_id,
                            "cwd": "", // empty on purpose: cc-connect skips its work_dir equality filter
                            "title": s.title(),
                            "updatedAt": s.updated_at_iso
                        })
                    })
                    .collect();
                log_event(&cfg, "acp_list", json!({"count": sessions.len()}));
                self.reply_result(mid, json!({"sessions": sessions}));
            }
        }
    }

    fn handle_resume(&self, mid: &Value, params: &Value) {
        let sid = params
            .get("sessionId")
            .and_then(Value::as_str)
            .unwrap_or("");
        if sid == UNBOUND_SID {
            self.reply_result(mid, json!({"sessionId": UNBOUND_SID}));
            return;
        }
        if !discovery::valid_uuid(sid) {
            self.reply_error(mid, -32602, "sessionId 无效");
            return;
        }
        let cfg = self.cfg();
        let live = match discovery::find_live(&cfg, sid) {
            Err(e) => {
                self.reply_error(mid, -32000, &messages::list_unavailable(&e.0));
                return;
            }
            Ok(None) => {
                self.reply_error(mid, -32001, &messages::session_gone(""));
                return;
            }
            Ok(Some(l)) => l,
        };
        *self.session_id.lock().unwrap_or_else(|e| e.into_inner()) = sid.to_string();
        // cc-connect sends resume and prompt in the same ACP process; keep the
        // resolved session so the prompt only has to re-validate it (fresh
        // pid + input_state) instead of listing every session again.
        self.hints
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(sid.to_string(), live.clone());
        log_event(
            &cfg,
            "acp_resume",
            json!({"session": truncate_chars(sid, 8), "surface": live.surface_id}),
        );
        self.reply_result(mid, json!({"sessionId": sid}));
    }

    fn handle_prompt(&self, mid: Value, params: &Value) {
        let sid = self.sid_or_session(params);
        let (cfg, cfg_changed, cfg_err) = self.cfg_info();
        let mut texts: Vec<String> = Vec::new();
        if let Some(Value::Array(arr)) = params.get("prompt") {
            for b in arr {
                let ok = b.is_object()
                    && b.get("type").and_then(Value::as_str) == Some("text")
                    && b.get("text").map(|t| t.is_string()).unwrap_or(false);
                if ok {
                    texts.push(
                        b.get("text")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                    );
                } else {
                    self.reply_error(&mid, -32002, &messages::not_text());
                    return;
                }
            }
        }
        let joined = texts.join("\n");
        let text = strip_sender_prefix(joined.trim());

        if text == "/reload" {
            self.handle_reload(&mid, &sid, &cfg, cfg_changed, cfg_err);
            return;
        }

        if sid == UNBOUND_SID || !discovery::valid_uuid(&sid) {
            // Never falls through to control.submit: no session was chosen.
            let emit_sid = if sid.is_empty() {
                UNBOUND_SID.to_string()
            } else {
                sid.clone()
            };
            let spawn_err = self
                .spawn_error
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            let t = match spawn_err {
                Some(msg) => msg,
                None => onboarding_text(&cfg),
            };
            self.emit_text(&emit_sid, &t);
            self.reply_result(&mid, json!({"stopReason": "end_turn"}));
            return;
        }
        if text == "/read" || text.starts_with("/read ") {
            let rest = text[5..].trim();
            let n: Option<usize> = if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) {
                Some(
                    rest.parse::<u128>()
                        .map(|v| v.clamp(1, 50) as usize)
                        .unwrap_or(50),
                )
            } else {
                None
            };
            let hint = self
                .hints
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&sid)
                .cloned();
            let out = control::read_recent_with_hint(&cfg, &sid, hint.as_ref(), n);
            if let Some(live) = &out.live {
                self.hints
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(sid.clone(), live.clone());
            }
            let msg = if out.ok {
                out.text.clone()
            } else {
                format!("⚠️ {}", out.text)
            };
            self.emit_text(&sid, &msg);
            self.reply_result(&mid, json!({"stopReason": "end_turn"}));
            return;
        }

        let cancel = CancelToken::new();
        self.inflight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(sid.clone(), cancel.clone());
        let hint = self
            .hints
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&sid)
            .cloned();
        let out: Outcome = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            control::submit(&cfg, &sid, &text, Some(&cancel), hint.as_ref())
        })) {
            Ok(o) => o,
            Err(_) => {
                log_event(
                    &cfg,
                    "acp_prompt_exception",
                    json!({"error": "panic", "detail": ""}),
                );
                Outcome {
                    ok: false,
                    code: "INTERNAL",
                    text: messages::internal("panic"),
                    stop_reason: "end_turn",
                    live: None,
                }
            }
        };
        self.inflight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&sid);
        if let Some(live) = &out.live {
            self.hints
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(sid.clone(), live.clone());
        }

        let reply_text = self.decorate_reply(&cfg, &sid, hint.as_ref(), &out);
        if out.ok || out.code == "CANCELLED" {
            self.emit_text(&sid, &reply_text);
        } else {
            self.emit_text(&sid, &format!("⚠️ {}", out.text));
        }
        let stop = if out.ok { out.stop_reason } else { "end_turn" };
        self.reply_result(&mid, json!({"stopReason": stop}));
        log_event(
            &cfg,
            "acp_prompt_done",
            json!({
                "session": truncate_chars(&sid, 8),
                "ok": out.ok,
                "code": out.code,
                "reply_chars": reply_text.chars().count()
            }),
        );
        self.maybe_auto_reload();
    }

    fn handle_reload(
        &self,
        mid: &Value,
        sid: &str,
        cfg: &Config,
        cfg_changed: bool,
        cfg_err: Option<String>,
    ) {
        let emit_sid = if sid.is_empty() { UNBOUND_SID } else { sid };
        if !self
            .inflight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
        {
            self.emit_text(emit_sid, "⚠️ 当前有回合进行中，请结束后再发 /reload。");
            self.reply_result(mid, json!({"stopReason": "end_turn"}));
            return;
        }
        if let Some(e) = cfg_err {
            let msg = format!(
                "⚠️ 配置文件无效，已保留上一份有效配置：{}",
                truncate_chars(&e, 120)
            );
            self.emit_text(emit_sid, &msg);
            self.reply_result(mid, json!({"stopReason": "end_turn"}));
            return;
        }
        let bound = discovery::valid_uuid(sid);
        let bin_ready = if bound {
            match self.binary_reload_ready(cfg) {
                Ok(v) => v,
                Err(e) => {
                    let msg = format!(
                        "⚠️ 新版本自检失败，继续使用当前进程：{}",
                        truncate_chars(&e, 120)
                    );
                    self.emit_text(emit_sid, &msg);
                    self.reply_result(mid, json!({"stopReason": "end_turn"}));
                    return;
                }
            }
        } else {
            false
        };
        let msg = if bin_ready {
            "已准备重载，下一条消息生效。"
        } else if cfg_changed {
            "配置已重载，下一条消息生效。"
        } else if bound {
            "没有需要重载的变更。"
        } else {
            "当前未绑定会话，暂不执行二进制重载。"
        };
        self.emit_text(emit_sid, msg);
        self.reply_result(mid, json!({"stopReason": "end_turn"}));
        if bin_ready {
            self.request_exit("manual_reload");
        }
    }
}

fn strip_sender_prefix(s: &str) -> String {
    let s = s.trim();
    if let Some(rest) = s.strip_prefix("[cc-connect sender_id=") {
        if let Some(pos) = rest.find(']') {
            if rest.as_bytes().get(pos + 1) == Some(&b'\n') {
                return rest[pos + 2..].trim().to_string();
            }
        }
    }
    s.to_string()
}

fn onboarding_text(cfg: &Config) -> String {
    match discovery::list_live_sessions(cfg, true) {
        Ok(live) => {
            let pairs: Vec<(String, String)> =
                live.iter().map(|s| (s.label(), s.state.clone())).collect();
            messages::onboarding(Some(&pairs), "")
        }
        Err(e) => {
            log_event(
                cfg,
                "onboarding_list_error",
                json!({"detail": truncate_chars(&e.0, 200)}),
            );
            messages::onboarding(None, &truncate_chars(&e.0, 120))
        }
    }
}

pub fn run_acp(cfg: &Config) -> i32 {
    let _ = ensure_state_dir(cfg);
    let cfg = Arc::new(cfg.clone());
    let srv = Arc::new(AcpServer::new(cfg.clone()));
    log_event(
        &cfg,
        "acp_start",
        json!({"pid": std::process::id(), "cmux": cfg.cmux_bin}),
    );
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    let reader_cfg = cfg.clone();
    thread::spawn(move || {
        let stdin = io::stdin();
        let mut lock = stdin.lock();
        let mut buf: Vec<u8> = Vec::new();
        loop {
            buf.clear();
            match lock.read_until(b'\n', &mut buf) {
                Ok(0) => break,
                Ok(_) => {
                    if tx.send(buf.clone()).is_err() {
                        break;
                    }
                }
                Err(e) => {
                    log_event(
                        &reader_cfg,
                        "acp_stdin_error",
                        json!({"detail": truncate_chars(&e.to_string(), 200)}),
                    );
                    break;
                }
            }
        }
    });
    loop {
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(buf) => {
                let raw = String::from_utf8_lossy(&buf);
                srv.feed_line(&raw);
                if srv.stop.load(Ordering::Relaxed) {
                    break;
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                if srv.stop.load(Ordering::Relaxed) {
                    break;
                }
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    log_event(&cfg, "acp_exit", json!({}));
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{cfg_for, temp_dir, write_file};
    use serde_json::json;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    const SID: &str = "11111111-2222-3333-4444-555555555555";
    const SFACE: &str = "AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE";

    struct SharedBuf(Arc<Mutex<Vec<u8>>>);
    impl Write for SharedBuf {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct H {
        dir: std::path::PathBuf,
        cfg: Config,
        srv: Arc<AcpServer>,
        buf: Arc<Mutex<Vec<u8>>>,
        child: Option<std::process::Child>,
    }

    impl Drop for H {
        fn drop(&mut self) {
            if let Some(c) = self.child.as_mut() {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }

    fn script(dir: &std::path::Path, paste_reply: Option<&str>) -> String {
        let script = dir.join("cmux");
        let paste_arm = match paste_reply {
            Some(reply) => format!(
                "  paste)\n    cat > \"$d/paste_stdin\"\n    printf '%s\\n' '{}' >> \"$d/transcript.jsonl\"\n    printf '%s\\n' '{}' >> \"$d/transcript.jsonl\" ;;",
                json!({"type": "user", "uuid": "u1", "message": {"role": "user", "content": "hello"}}),
                json!({"type": "assistant", "uuid": "a1", "message": {"role": "assistant", "stop_reason": "end_turn", "content": [{"type": "text", "text": reply}]}}),
            ),
            None => "  paste) cat > \"$d/paste_stdin\" ;;".to_string(),
        };
        let body = format!(
            r#"#!/bin/sh
d="{}"
printf '%s\n' "$*" >> "$d/log"
case "$1" in
  sessions) cat "$d/sessions.json" ;;
  rpc)
    sid=$(printf '%s' "$3" | sed -n 's/.*"surface_id"[ ]*:[ ]*"\([^"]*\)".*/\1/p')
    cat "$d/state_$sid.json" ;;
{paste_arm}
  events)
    printf '%s\n' '{{"type":"ack","resume":{{"next_seq":100}}}}'
    exec sleep 30 ;;
  send-key) exit 0 ;;
esac
"#,
            dir.display(),
            paste_arm = paste_arm
        );
        write_file(&script, &body);
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script.to_string_lossy().into_owned()
    }

    fn harness(with_session: bool, paste_reply: Option<&str>) -> H {
        harness_tag(with_session, paste_reply, "off")
    }

    fn harness_tag(with_session: bool, paste_reply: Option<&str>, reply_tag: &str) -> H {
        let dir = temp_dir("cmux-bridge-rs-acp-");
        let mut child = None;
        let mut sessions: Vec<Value> = Vec::new();
        if with_session || paste_reply.is_some() {
            let link = dir.join("claude");
            let _ = std::os::unix::fs::symlink("/bin/sleep", &link);
            let c = Command::new(&link)
                .arg("30")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn fake claude");
            let pid = c.id() as i64;
            child = Some(c);
            let transcript = dir.join("transcript.jsonl");
            write_file(&transcript, "");
            sessions.push(json!({
                "agent": "claude", "active_for_surface": true,
                "session_id": SID, "surface_id": SFACE, "workspace_id": "W",
                "cwd": "/Users/xuan/SEC/chat", "pid": pid, "agent_lifecycle": "idle",
                "updated_at_unix": 1798350000.0, "transcript_path": transcript.to_string_lossy()
            }));
            write_file(
                &dir.join(format!("state_{}.json", SFACE)),
                &json!({"surface_id": SFACE, "state": "empty", "lifecycle": "idle"}).to_string(),
            );
        }
        write_file(
            &dir.join("sessions.json"),
            &json!({"sessions": sessions}).to_string(),
        );
        let mut cfg = cfg_for(&dir);
        cfg.cmux_bin = script(&dir, paste_reply);
        cfg.reply_tag = reply_tag.to_string();
        let buf = Arc::new(Mutex::new(Vec::new()));
        let srv = Arc::new(AcpServer::with_writer(
            Arc::new(cfg.clone()),
            Box::new(SharedBuf(buf.clone())),
        ));
        H {
            dir,
            cfg,
            srv,
            buf,
            child,
        }
    }

    impl H {
        fn req(&self, mid: i64, method: &str, params: Value) {
            self.srv.feed_line(
                &json!({"jsonrpc": "2.0", "id": mid, "method": method, "params": params})
                    .to_string(),
            );
        }
        fn notif(&self, method: &str, params: Value) {
            self.srv.feed_line(
                &json!({"jsonrpc": "2.0", "method": method, "params": params}).to_string(),
            );
        }
        fn msgs(&self) -> Vec<Value> {
            let b = self.buf.lock().unwrap();
            let s = String::from_utf8_lossy(&b);
            s.lines()
                .filter_map(|l| serde_json::from_str(l).ok())
                .collect()
        }
        fn response(&self, mid: i64, timeout: Duration) -> Value {
            let deadline = Instant::now() + timeout;
            loop {
                for m in self.msgs() {
                    if m.get("id").and_then(Value::as_i64) == Some(mid)
                        && (m.get("result").is_some() || m.get("error").is_some())
                    {
                        return m;
                    }
                }
                if Instant::now() >= deadline {
                    panic!("no response for id={}; got={:?}", mid, self.msgs());
                }
                thread::sleep(Duration::from_millis(10));
            }
        }
        fn chunks(&self) -> Vec<String> {
            self.msgs()
                .iter()
                .filter(|m| m.get("method").and_then(Value::as_str) == Some("session/update"))
                .filter_map(|m| {
                    m.pointer("/params/update/content/text")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .collect()
        }
    }

    #[test]
    fn initialize_advertises_list_and_resume() {
        let h = harness(false, None);
        h.req(1, "initialize", json!({"protocolVersion": 1}));
        let r = h.response(1, Duration::from_secs(2));
        let caps = &r["result"]["agentCapabilities"];
        assert_eq!(caps["loadSession"], true);
        assert!(caps["sessionCapabilities"]["list"].is_object());
        assert!(caps["sessionCapabilities"]["resume"].is_object());
        assert_eq!(r["result"]["protocolVersion"], 1);
    }

    #[test]
    fn session_list_empty_cwd_and_title() {
        let h = harness(true, None);
        h.req(2, "session/list", json!({"cwd": "/Users/xuan/SEC"}));
        let r = h.response(2, Duration::from_secs(2));
        let sessions = r["result"]["sessions"].as_array().unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0]["sessionId"], SID);
        assert_eq!(sessions[0]["cwd"], "");
        let title = sessions[0]["title"].as_str().unwrap();
        assert!(title.contains("chat"));
        assert!(title.contains("等待输入"));
        let updated = sessions[0]["updatedAt"].as_str().unwrap();
        assert!(updated.len() >= 19 && updated.as_bytes()[4] == b'-');
    }

    #[test]
    fn session_list_cmux_error_is_reported() {
        let mut h = harness(false, None);
        h.cfg.cmux_bin = "/nonexistent/cmux".to_string();
        let cfg = Arc::new(h.cfg.clone());
        let buf = Arc::new(Mutex::new(Vec::new()));
        let srv = Arc::new(AcpServer::with_writer(
            cfg,
            Box::new(SharedBuf(buf.clone())),
        ));
        h.srv = srv;
        h.buf = buf;
        h.req(3, "session/list", json!({}));
        let r = h.response(3, Duration::from_secs(2));
        assert!(r.get("error").is_some());
        assert_eq!(r["error"]["code"], -32000);
    }

    #[test]
    fn session_new_failure_returns_unbound_placeholder() {
        let h = harness(false, None);
        h.req(
            4,
            "session/new",
            json!({"cwd": "/nonexistent/cmux-bridge-new-session", "mcpServers": []}),
        );
        let r = h.response(4, Duration::from_secs(2));
        assert!(r.get("error").is_none());
        assert_eq!(r["result"]["sessionId"], UNBOUND_SID);
        h.req(
            40,
            "session/prompt",
            json!({"sessionId": UNBOUND_SID, "prompt": [{"type": "text", "text": "hi"}]}),
        );
        let r = h.response(40, Duration::from_secs(2));
        assert_eq!(r["result"]["stopReason"], "end_turn");
        let chunks = h.chunks();
        assert!(
            chunks.last().unwrap().contains("新会话没有起来"),
            "{:?}",
            chunks
        );
    }

    #[test]
    fn prompt_on_unbound_returns_guidance_without_submit() {
        let h = harness(true, None);
        h.req(
            42,
            "session/prompt",
            json!({"sessionId": UNBOUND_SID, "prompt": [{"type": "text", "text": "hi"}]}),
        );
        let r = h.response(42, Duration::from_secs(2));
        assert_eq!(r["result"]["stopReason"], "end_turn");
        let chunks = h.chunks();
        assert!(chunks.last().unwrap().contains("/switch"), "{:?}", chunks);
        assert!(chunks.last().unwrap().contains("/new"), "{:?}", chunks);
        let log = std::fs::read_to_string(h.dir.join("log")).unwrap_or_default();
        assert!(!log.contains("paste"), "{}", log);
    }

    #[test]
    fn resume_unbound_accepted_and_valid_uuid_ok() {
        let h = harness(true, None);
        h.req(
            43,
            "session/resume",
            json!({"sessionId": UNBOUND_SID, "cwd": ""}),
        );
        let r = h.response(43, Duration::from_secs(2));
        assert_eq!(r["result"]["sessionId"], UNBOUND_SID);

        h.req(
            5,
            "session/resume",
            json!({"sessionId": SID, "cwd": "/Users/xuan/SEC"}),
        );
        let r = h.response(5, Duration::from_secs(2));
        assert_eq!(r["result"]["sessionId"], SID);

        h.req(
            6,
            "session/resume",
            json!({"sessionId": "99999999-2222-3333-4444-555555555555"}),
        );
        let r = h.response(6, Duration::from_secs(2));
        assert_eq!(r["error"]["code"], -32001);

        h.req(7, "session/resume", json!({"sessionId": "bad"}));
        let r = h.response(7, Duration::from_secs(2));
        assert_eq!(r["error"]["code"], -32602);
        assert_eq!(r["error"]["message"], "sessionId 无效");
    }

    #[test]
    fn prompt_text_roundtrip_and_sender_prefix_stripped() {
        let h = harness(true, Some("PONG"));
        h.req(
            8,
            "session/prompt",
            json!({"sessionId": SID, "prompt": [{"type": "text", "text": "hello"}]}),
        );
        let r = h.response(8, Duration::from_secs(5));
        assert_eq!(r["result"]["stopReason"], "end_turn");
        assert_eq!(h.chunks(), vec!["PONG".to_string()]);
        assert_eq!(
            std::fs::read_to_string(h.dir.join("paste_stdin")).unwrap(),
            "hello"
        );

        let h2 = harness(true, Some("OK"));
        let text =
            "[cc-connect sender_id=ou_1 sender_name=\"me\" platform=cloud_web chat_id=c]\nhello";
        h2.req(
            10,
            "session/prompt",
            json!({"sessionId": SID, "prompt": [{"type": "text", "text": text}]}),
        );
        let r = h2.response(10, Duration::from_secs(5));
        assert_eq!(r["result"]["stopReason"], "end_turn");
        assert_eq!(
            std::fs::read_to_string(h2.dir.join("paste_stdin")).unwrap(),
            "hello"
        );
    }

    #[test]
    fn reply_tag_changed_once_and_always_each_reply() {
        let h = harness_tag(true, Some("PONG"), "changed");
        h.req(
            50,
            "session/prompt",
            json!({"sessionId": SID, "prompt": [{"type": "text", "text": "one"}]}),
        );
        let r = h.response(50, Duration::from_secs(5));
        assert_eq!(r["result"]["stopReason"], "end_turn");
        assert_eq!(
            h.chunks().last().unwrap(),
            "PONG\n\n— 「chat」 · 💤 等待输入"
        );
        h.req(
            51,
            "session/prompt",
            json!({"sessionId": SID, "prompt": [{"type": "text", "text": "two"}]}),
        );
        let r = h.response(51, Duration::from_secs(5));
        assert_eq!(r["result"]["stopReason"], "end_turn");
        assert_eq!(h.chunks().last().unwrap(), "PONG");

        let h2 = harness_tag(true, Some("PONG"), "always");
        h2.req(
            52,
            "session/prompt",
            json!({"sessionId": SID, "prompt": [{"type": "text", "text": "one"}]}),
        );
        let r = h2.response(52, Duration::from_secs(5));
        assert_eq!(r["result"]["stopReason"], "end_turn");
        assert!(h2.chunks().last().unwrap().contains("— 「chat」"));
        h2.req(
            53,
            "session/prompt",
            json!({"sessionId": SID, "prompt": [{"type": "text", "text": "two"}]}),
        );
        let r = h2.response(53, Duration::from_secs(5));
        assert_eq!(r["result"]["stopReason"], "end_turn");
        assert!(h2.chunks().last().unwrap().contains("— 「chat」"));
    }

    #[test]
    fn prompt_rejects_image_blocks() {
        let h = harness(true, Some("PONG"));
        h.req(9, "session/prompt", json!({"sessionId": SID, "prompt": [{"type": "text", "text": "hi"}, {"type": "image", "data": "xx"}]}));
        let r = h.response(9, Duration::from_secs(2));
        assert_eq!(r["error"]["code"], -32002);
        assert!(!h.dir.join("log").exists());
    }

    #[test]
    fn prompt_error_becomes_visible_warning_text() {
        let h = harness(true, Some("PONG"));
        // make state draft -> DRAFT_PRESENT
        write_file(
            &h.dir.join(format!("state_{}.json", SFACE)),
            &json!({"surface_id": SFACE, "state": "draft", "lifecycle": "idle"}).to_string(),
        );
        h.req(
            11,
            "session/prompt",
            json!({"sessionId": SID, "prompt": [{"type": "text", "text": "hi"}]}),
        );
        let r = h.response(11, Duration::from_secs(5));
        assert_eq!(r["result"]["stopReason"], "end_turn");
        let chunks = h.chunks();
        assert!(chunks[0].starts_with("⚠️"), "{:?}", chunks);
        assert!(chunks[0].contains("草稿"));
    }

    #[test]
    fn read_intercept_does_not_submit() {
        let h = harness(true, Some("PONG"));
        let transcript = h.dir.join("transcript.jsonl");
        write_file(
            &transcript,
            &format!(
                "{}\n{}\n",
                json!({"type": "user", "uuid": "u1", "message": {"role": "user", "content": "你好"}}),
                json!({"type": "assistant", "uuid": "a1", "message": {"role": "assistant", "stop_reason": "end_turn", "content": [{"type": "text", "text": "PONG"}]}})
            ),
        );
        h.req(
            12,
            "session/prompt",
            json!({"sessionId": SID, "prompt": [{"type": "text", "text": "/read 2"}]}),
        );
        let r = h.response(12, Duration::from_secs(5));
        assert_eq!(r["result"]["stopReason"], "end_turn");
        let chunks = h.chunks();
        assert!(
            chunks[0].starts_with("📋 「chat」 · 💤 等待输入 · 最近 2 条："),
            "{:?}",
            chunks
        );
        assert!(chunks[0].contains("Claude：PONG"));
        let log = std::fs::read_to_string(h.dir.join("log")).unwrap_or_default();
        assert!(!log.contains("paste"), "{}", log);
    }

    #[test]
    fn prompt_without_valid_session_returns_guidance_not_error() {
        let h = harness(false, None);
        h.req(
            1,
            "session/prompt",
            json!({"sessionId": "bad", "prompt": [{"type": "text", "text": "hi"}]}),
        );
        let r = h.response(1, Duration::from_secs(2));
        assert_eq!(r["result"]["stopReason"], "end_turn");
        let chunks = h.chunks();
        assert!(chunks.last().unwrap().contains("/list"));
    }

    #[test]
    fn unknown_method_and_bad_json() {
        let h = harness(false, None);
        h.srv.feed_line("{not json");
        h.req(2, "session/bogus", json!({}));
        let r = h.response(2, Duration::from_secs(2));
        assert_eq!(r["error"]["code"], -32601);
        assert!(r["error"]["message"]
            .as_str()
            .unwrap()
            .contains("session/bogus"));
        assert_eq!(h.msgs().len(), 1);
    }

    #[test]
    fn cancel_notification_wakes_running_prompt() {
        let h = harness(true, None); // paste appends nothing; no Stop event -> waits
        h.req(
            20,
            "session/prompt",
            json!({"sessionId": SID, "prompt": [{"type": "text", "text": "long task"}]}),
        );
        // wait until paste happened
        let deadline = Instant::now() + Duration::from_secs(5);
        while !h.dir.join("paste_stdin").exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(h.dir.join("paste_stdin").exists(), "paste never ran");
        h.notif("session/cancel", json!({"sessionId": SID}));
        let r = h.response(20, Duration::from_secs(5));
        assert_eq!(r["result"]["stopReason"], "end_turn");
        let chunks = h.chunks();
        assert!(chunks[0].contains("中断"), "{:?}", chunks);
        let log = std::fs::read_to_string(h.dir.join("log")).unwrap();
        assert!(log.contains("send-key"), "{}", log);
    }

    fn reload_script(dir: &std::path::Path, name: &str) -> std::path::PathBuf {
        let p = dir.join(name);
        write_file(
            &p,
            "#!/bin/sh\nif [ \"$1\" = version ]; then echo 0.1.0; fi\nexit 0\n",
        );
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    fn wait_for_id(buf: &Arc<Mutex<Vec<u8>>>, id: i64, timeout: Duration) -> Vec<Value> {
        let deadline = Instant::now() + timeout;
        loop {
            let msgs: Vec<Value> = {
                let b = buf.lock().unwrap();
                String::from_utf8_lossy(&b)
                    .lines()
                    .filter_map(|l| serde_json::from_str(l).ok())
                    .collect()
            };
            if msgs
                .iter()
                .any(|m| m.get("id").and_then(Value::as_i64) == Some(id))
            {
                return msgs;
            }
            assert!(Instant::now() < deadline, "timeout waiting for id={}", id);
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn reload_command_intercepted_without_submit() {
        let h = harness(true, Some("PONG"));
        h.req(
            30,
            "session/prompt",
            json!({"sessionId": SID, "prompt": [{"type": "text", "text": "/reload"}]}),
        );
        let r = h.response(30, Duration::from_secs(2));
        assert_eq!(r["result"]["stopReason"], "end_turn");
        let chunks = h.chunks();
        assert!(
            chunks.last().unwrap().contains("没有需要重载的变更"),
            "{:?}",
            chunks
        );
        let log = std::fs::read_to_string(h.dir.join("log")).unwrap_or_default();
        assert!(!log.contains("paste"), "{}", log);
        assert!(!h.srv.stop.load(Ordering::Relaxed));
    }

    #[test]
    fn reload_with_new_binary_requests_exit_and_preflight_blocks_broken_binary() {
        let dir = temp_dir("cmux-bridge-rs-reload-");
        let script = reload_script(&dir, "bridge");
        let mut cfg = cfg_for(&dir);
        cfg.self_path = Some(script.clone());
        let buf = Arc::new(Mutex::new(Vec::new()));
        let srv = Arc::new(AcpServer::with_writer(
            Arc::new(cfg),
            Box::new(SharedBuf(buf.clone())),
        ));
        let newp = reload_script(&dir, "bridge.new");
        std::fs::rename(&newp, &script).unwrap();
        srv.feed_line(
            &json!({"jsonrpc": "2.0", "id": 31, "method": "session/prompt",
            "params": {"sessionId": SID, "prompt": [{"type": "text", "text": "/reload"}]}})
            .to_string(),
        );
        let msgs = wait_for_id(&buf, 31, Duration::from_secs(2));
        let texts: Vec<String> = msgs
            .iter()
            .filter(|m| m.get("method").and_then(Value::as_str) == Some("session/update"))
            .filter_map(|m| {
                m.pointer("/params/update/content/text")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .collect();
        assert!(texts.last().unwrap().contains("已准备重载"), "{:?}", texts);
        assert!(srv.stop.load(Ordering::Relaxed));

        // Broken new binary: preflight fails, no exit, clear warning.
        let dir2 = temp_dir("cmux-bridge-rs-reload-bad-");
        let script2 = reload_script(&dir2, "bridge");
        let mut cfg2 = cfg_for(&dir2);
        cfg2.self_path = Some(script2.clone());
        let buf2 = Arc::new(Mutex::new(Vec::new()));
        let srv2 = Arc::new(AcpServer::with_writer(
            Arc::new(cfg2),
            Box::new(SharedBuf(buf2.clone())),
        ));
        let bad = dir2.join("bridge.bad");
        write_file(&bad, "#!/bin/sh\nexit 1\n");
        std::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::rename(&bad, &script2).unwrap();
        srv2.feed_line(
            &json!({"jsonrpc": "2.0", "id": 32, "method": "session/prompt",
            "params": {"sessionId": SID, "prompt": [{"type": "text", "text": "/reload"}]}})
            .to_string(),
        );
        let msgs2 = wait_for_id(&buf2, 32, Duration::from_secs(2));
        let texts2: Vec<String> = msgs2
            .iter()
            .filter(|m| m.get("method").and_then(Value::as_str) == Some("session/update"))
            .filter_map(|m| {
                m.pointer("/params/update/content/text")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .collect();
        assert!(texts2.last().unwrap().contains("自检失败"), "{:?}", texts2);
        assert!(!srv2.stop.load(Ordering::Relaxed));
    }

    #[test]
    fn reply_tag_always_avoids_second_lookup_and_read_uses_hint() {
        let h = harness_tag(true, Some("PONG"), "always");
        h.req(60, "session/resume", json!({"sessionId": SID}));
        let _ = h.response(60, Duration::from_secs(5));
        h.req(
            61,
            "session/prompt",
            json!({"sessionId": SID, "prompt": [{"type": "text", "text": "one"}]}),
        );
        assert_eq!(
            h.response(61, Duration::from_secs(5))["result"]["stopReason"],
            "end_turn"
        );
        assert!(h.chunks().last().unwrap().contains("— 「chat」"));
        let count_cmd = |log: &str, cmd: &str| {
            log.lines()
                .filter(|l| l.split_whitespace().next() == Some(cmd))
                .count()
        };
        let log = std::fs::read_to_string(h.dir.join("log")).unwrap();
        assert_eq!(
            count_cmd(&log, "sessions"),
            1,
            "resume listed; prompt must use hint: {}",
            log
        );
        assert_eq!(
            count_cmd(&log, "rpc"),
            2,
            "resume + submit revalidate; no tag lookup: {}",
            log
        );

        // /read with the hint kept in AcpServer must not list sessions again.
        h.req(
            62,
            "session/prompt",
            json!({"sessionId": SID, "prompt": [{"type": "text", "text": "/read 2"}]}),
        );
        let _ = h.response(62, Duration::from_secs(5));
        let log2 = std::fs::read_to_string(h.dir.join("log")).unwrap();
        assert_eq!(
            count_cmd(&log2, "sessions"),
            1,
            "/read must reuse hint: {}",
            log2
        );
        assert_eq!(
            count_cmd(&log2, "rpc"),
            3,
            "/read revalidates state with one rpc: {}",
            log2
        );
    }

    #[test]
    fn auto_reload_check_is_silent() {
        let dir = temp_dir("cmux-bridge-rs-auto-reload-");
        let script = reload_script(&dir, "bridge");
        let mut cfg = cfg_for(&dir);
        cfg.self_path = Some(script.clone());
        let buf = Arc::new(Mutex::new(Vec::new()));
        let srv = Arc::new(AcpServer::with_writer(
            Arc::new(cfg),
            Box::new(SharedBuf(buf.clone())),
        ));
        let newp = reload_script(&dir, "bridge.new");
        std::fs::rename(&newp, &script).unwrap();
        srv.maybe_auto_reload();
        assert!(srv.stop.load(Ordering::Relaxed));
        assert!(buf.lock().unwrap().is_empty());
    }
}
