//! Native cmux Unix-socket transport (spike-verified protocol v2).
//!
//! cmux normally exposes its control API through the `cmux` CLI, which costs
//! one process spawn per call (~9-11 ms). The same control socket accepts
//! newline-delimited JSON RPC requests directly:
//!
//!   {"id":"<echoed>","method":"surface.input_state","params":{...}}\n
//!   {"id":"<echoed>","ok":true,"result":{...}}\n
//!
//! or `{"id":"...","ok":false,"error":{"code":"not_found","message":"..."}}`.
//! `system.capabilities` reports `version: 2` and the available methods; a
//! version/method mismatch disables this transport and callers fall back to
//! the CLI. Nothing here reads or logs the socket capability token.
//!
//! The protocol is undocumented and may change between cmux releases; every
//! operation therefore has a CLI fallback in the caller, and transport errors
//! are never turned into user-visible failures by themselves.

use crate::config::Config;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub enum SocketError {
    Unavailable,
    Io(String),
    Protocol(String),
    Server { code: String, message: String },
}

impl SocketError {
    pub fn is_transport(&self) -> bool {
        matches!(
            self,
            SocketError::Unavailable | SocketError::Io(_) | SocketError::Protocol(_)
        )
    }

    pub fn server_code(&self) -> Option<&str> {
        match self {
            SocketError::Server { code, .. } => Some(code.as_str()),
            _ => None,
        }
    }

    pub fn describe(&self) -> String {
        match self {
            SocketError::Unavailable => "unavailable".to_string(),
            SocketError::Io(e) => format!("io: {}", e),
            SocketError::Protocol(e) => format!("protocol: {}", e),
            SocketError::Server { code, message } => {
                let mut s = code.clone();
                if !message.is_empty() {
                    s.push_str(": ");
                    s.push_str(message);
                }
                s
            }
        }
    }

    /// True when the caller should retry the operation with the cmux CLI.
    /// Normal method errors (not_found, draft/dialog guards) are definitive.
    pub fn is_fallback(&self) -> bool {
        self.is_transport() || self.server_code().map(fatal_server_error).unwrap_or(false)
    }
}

struct Capability {
    checked: Instant,
    ok: bool,
}

fn cache() -> &'static Mutex<HashMap<PathBuf, Capability>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, Capability>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn events_blocked_cache() -> &'static Mutex<HashMap<PathBuf, Instant>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, Instant>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn events_blocked(path: &Path) -> bool {
    let mut guard = events_blocked_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    match guard.get(path) {
        Some(until) if Instant::now() < *until => true,
        Some(_) => {
            guard.remove(path);
            false
        }
        None => false,
    }
}

fn block_events(path: &Path, duration: Duration) {
    let mut guard = events_blocked_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    guard.insert(path.to_path_buf(), Instant::now() + duration);
}

fn unblock_events(path: &Path) {
    let mut guard = events_blocked_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    guard.remove(path);
}

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn next_id() -> String {
    let n = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    format!("cmux-bridge-{}-{}", std::process::id(), n)
}

fn timeout_dur(seconds: f64) -> Duration {
    Duration::from_secs_f64(seconds.max(0.001))
}

/// Send one request and read one response line. Connection-per-call: measured
/// Unix socket connect+close is <0.05 ms, and it avoids shared-state races.
fn call_raw(path: &Path, method: &str, params: Value, timeout: f64) -> Result<Value, SocketError> {
    let mut stream = UnixStream::connect(path)
        .map_err(|e| SocketError::Io(format!("connect {}: {}", path.display(), e)))?;
    let td = timeout_dur(timeout);
    stream
        .set_read_timeout(Some(td))
        .map_err(|e| SocketError::Io(format!("read timeout: {}", e)))?;
    stream
        .set_write_timeout(Some(td))
        .map_err(|e| SocketError::Io(format!("write timeout: {}", e)))?;

    let id = next_id();
    let req = json!({"id": id, "method": method, "params": params});
    let mut line = serde_json::to_vec(&req)
        .map_err(|e| SocketError::Protocol(format!("encode request: {}", e)))?;
    line.push(b'\n');
    stream
        .write_all(&line)
        .map_err(|e| SocketError::Io(format!("write: {}", e)))?;

    let mut reader = BufReader::new(stream);
    let mut resp_line = String::new();
    let n = reader
        .read_line(&mut resp_line)
        .map_err(|e| SocketError::Io(format!("read: {}", e)))?;
    if n == 0 {
        return Err(SocketError::Io("socket closed before reply".to_string()));
    }
    let resp: Value = serde_json::from_str(resp_line.trim())
        .map_err(|e| SocketError::Protocol(format!("invalid JSON: {}", e)))?;
    if resp.get("id").and_then(Value::as_str) != Some(id.as_str()) {
        return Err(SocketError::Protocol("mismatched response id".to_string()));
    }
    if resp.get("ok").and_then(Value::as_bool) == Some(true) {
        return Ok(resp.get("result").cloned().unwrap_or(Value::Null));
    }
    if let Some(err) = resp.get("error") {
        let code = err
            .get("code")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let message = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        return Err(SocketError::Server { code, message });
    }
    Err(SocketError::Protocol(
        "response missing ok/error".to_string(),
    ))
}

fn probe(path: &Path, timeout: f64) -> Result<(), SocketError> {
    let result = call_raw(path, "system.capabilities", json!({}), timeout)?;
    let version = result.get("version").and_then(Value::as_i64);
    if version != Some(2) {
        return Err(SocketError::Protocol(format!(
            "unsupported cmux socket version: {:?}",
            version
        )));
    }
    let methods: HashSet<&str> = result
        .get("methods")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    for required in ["surface.input_state", "terminal.paste", "surface.send_key"] {
        if !methods.contains(required) {
            return Err(SocketError::Protocol(format!(
                "missing method {}",
                required
            )));
        }
    }
    Ok(())
}

/// True when the native socket answered a version/capability probe recently.
/// A negative result is retried after 5 s; a positive one after 60 s.
pub fn native_ready(cfg: &Config) -> bool {
    let Some(path) = cfg.cmux_socket.as_ref() else {
        return false;
    };
    {
        let guard = cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(c) = guard.get(path) {
            let ttl = if c.ok {
                Duration::from_secs(60)
            } else {
                Duration::from_secs(5)
            };
            if c.checked.elapsed() < ttl {
                return c.ok;
            }
        }
    }
    let probe_timeout = cfg.cs_timeout.clamp(0.1, 2.0);
    let ok = probe(path, probe_timeout).is_ok();
    let mut guard = cache().lock().unwrap_or_else(|e| e.into_inner());
    guard.insert(
        path.clone(),
        Capability {
            checked: Instant::now(),
            ok,
        },
    );
    ok
}

fn invalidate(path: &Path) {
    let mut guard = cache().lock().unwrap_or_else(|e| e.into_inner());
    guard.remove(path);
}

fn fatal_server_error(code: &str) -> bool {
    let c = code.to_lowercase();
    c.contains("method_not_found")
        || c.contains("unauthorized")
        || c.contains("forbidden")
        || c.contains("accessdenied")
        || c.contains("denied")
        || c.contains("protocol")
        || c.contains("invalid")
}

/// Call a v2 method if the native socket is ready. Transport/protocol errors
/// invalidate the cache and are returned; callers decide whether to fall back.
pub fn call(
    cfg: &Config,
    method: &str,
    params: Value,
    timeout: Option<f64>,
) -> Result<Value, SocketError> {
    let Some(path) = cfg.cmux_socket.as_ref() else {
        return Err(SocketError::Unavailable);
    };
    if !native_ready(cfg) {
        return Err(SocketError::Unavailable);
    }
    let t = timeout.unwrap_or(cfg.cs_timeout);
    match call_raw(path, method, params, t) {
        Ok(v) => Ok(v),
        Err(e) => {
            if e.is_transport() || e.server_code().map(fatal_server_error).unwrap_or(false) {
                invalidate(path);
            }
            Err(e)
        }
    }
}

pub fn input_state(cfg: &Config, surface_id: &str) -> Result<Value, SocketError> {
    call(
        cfg,
        "surface.input_state",
        json!({"surface_id": surface_id}),
        None,
    )
}

pub fn paste(cfg: &Config, surface_id: &str, text: &str) -> Result<Value, SocketError> {
    call(
        cfg,
        "terminal.paste",
        json!({"surface_id": surface_id, "text": text, "submit_key": "return"}),
        None,
    )
}

pub fn send_key(cfg: &Config, surface_id: &str, key: &str) -> Result<Value, SocketError> {
    call(
        cfg,
        "surface.send_key",
        json!({"surface_id": surface_id, "key": key}),
        None,
    )
}

/// A connected native `events.stream` whose first frame (`ack`) was already
/// validated. The buffered reader is handed to the event reader thread so no
/// bytes read alongside the ack line are lost.
pub struct NativeEventStream {
    pub reader: BufReader<UnixStream>,
    pub shutdown: UnixStream,
    pub ack: Value,
}

/// Open a streaming `events.stream` connection.
///
/// Reads and validates the first `ack` frame here (with a short timeout) so a
/// version/protocol mismatch returns an error and the caller can fall back to
/// the CLI immediately instead of waiting for a missing ack. Failures are
/// negatively cached per socket path (short for connect errors, longer for
/// protocol/timeout errors) to avoid paying the timeout on every prompt.
pub fn open_events(cfg: &Config, after_seq: Option<i64>) -> Result<NativeEventStream, SocketError> {
    let Some(path) = cfg.cmux_socket.as_ref() else {
        return Err(SocketError::Unavailable);
    };
    if events_blocked(path) {
        return Err(SocketError::Unavailable);
    }
    if !native_ready(cfg) {
        return Err(SocketError::Unavailable);
    }
    let mut stream = UnixStream::connect(path).map_err(|e| {
        block_events(path, Duration::from_secs(5));
        SocketError::Io(format!("connect events: {}", e))
    })?;
    let client_fd = stream.as_raw_fd();
    let shutdown = stream
        .try_clone()
        .map_err(|e| SocketError::Io(format!("clone events: {}", e)))?;
    let td = timeout_dur(cfg.cs_timeout.clamp(0.1, 2.0));
    stream
        .set_write_timeout(Some(td))
        .map_err(|e| SocketError::Io(format!("events write timeout: {}", e)))?;
    let mut params = serde_json::Map::new();
    params.insert("include_heartbeats".to_string(), Value::Bool(false));
    if let Some(seq) = after_seq {
        params.insert("after_seq".to_string(), json!(seq));
    }
    let id = next_id();
    let req = json!({"id": id, "method": "events.stream", "params": Value::Object(params)});
    let mut line = serde_json::to_vec(&req)
        .map_err(|e| SocketError::Protocol(format!("encode events request: {}", e)))?;
    line.push(b'\n');
    stream
        .write_all(&line)
        .map_err(|e| SocketError::Io(format!("events write: {}", e)))?;

    // Wait for the ack with poll() instead of SO_RCVTIMEO: the reader must stay
    // blocking with no timeout for the rest of the turn, and macOS rejects
    // clearing SO_RCVTIMEO after a read has already used it.
    let mut pfd = libc::pollfd {
        fd: client_fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let timeout_ms = td.as_millis().min(i32::MAX as u128) as libc::c_int;
    let prc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
    if prc <= 0 {
        block_events(path, Duration::from_secs(if prc == 0 { 60 } else { 5 }));
        let detail = if prc == 0 {
            "events ack timeout".to_string()
        } else {
            format!("events ack poll: {}", std::io::Error::last_os_error())
        };
        return Err(SocketError::Io(detail));
    }

    let mut reader = BufReader::new(stream);
    let mut ack_line = String::new();
    let n = reader.read_line(&mut ack_line).map_err(|e| {
        block_events(path, Duration::from_secs(60));
        SocketError::Io(format!("events ack read: {}", e))
    })?;
    if n == 0 {
        block_events(path, Duration::from_secs(60));
        return Err(SocketError::Io(
            "events stream closed before ack".to_string(),
        ));
    }
    let frame: Value = match serde_json::from_str(ack_line.trim()) {
        Ok(v) => v,
        Err(e) => {
            block_events(path, Duration::from_secs(60));
            return Err(SocketError::Protocol(format!(
                "invalid events ack JSON: {}",
                e
            )));
        }
    };
    if frame.get("type").and_then(Value::as_str) != Some("ack")
        || frame
            .pointer("/resume/next_seq")
            .and_then(Value::as_i64)
            .is_none()
    {
        block_events(path, Duration::from_secs(60));
        if let Some(err) = frame.get("error") {
            let code = err
                .get("code")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let message = err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            return Err(SocketError::Server { code, message });
        }
        return Err(SocketError::Protocol(
            "events stream did not start with ack".to_string(),
        ));
    }
    unblock_events(path);
    Ok(NativeEventStream {
        reader,
        shutdown,
        ack: frame,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::temp_dir;
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;
    use std::thread;

    fn cfg_with(sock: &Path) -> Config {
        let mut c = crate::testutil::cfg_for(sock.parent().unwrap_or(Path::new("/tmp")));
        c.cmux_socket = Some(sock.to_path_buf());
        c
    }

    struct FakeServer {
        stop: Arc<AtomicBool>,
        handle: Option<thread::JoinHandle<()>>,
        sock: PathBuf,
    }

    impl Drop for FakeServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            let _ = UnixStream::connect(&self.sock);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    impl FakeServer {
        fn path(&self) -> PathBuf {
            self.sock.clone()
        }
    }

    fn start_server(
        sock: PathBuf,
        handler: impl Fn(Value) -> Value + Send + Sync + 'static,
    ) -> FakeServer {
        let listener = UnixListener::bind(&sock).unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let handler = Arc::new(handler);
        let h = thread::spawn(move || {
            while !stop2.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let handler = handler.clone();
                        thread::spawn(move || {
                            let mut rdr = BufReader::new(stream.try_clone().unwrap());
                            let mut line = String::new();
                            if rdr.read_line(&mut line).is_err() {
                                return;
                            }
                            let req: Value =
                                serde_json::from_str(line.trim()).unwrap_or(Value::Null);
                            let id = req
                                .get("id")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            let resp = handler(req);
                            let out = json!({"id": id, "ok": true, "result": resp});
                            let _ = stream.write_all(out.to_string().as_bytes());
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
        FakeServer {
            stop,
            handle: Some(h),
            sock,
        }
    }

    fn start_error_server(sock: PathBuf, code: &'static str, message: &'static str) -> FakeServer {
        let listener = UnixListener::bind(&sock).unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let h = thread::spawn(move || {
            while !stop2.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        thread::spawn(move || {
                            let mut rdr = BufReader::new(stream.try_clone().unwrap());
                            let mut line = String::new();
                            if rdr.read_line(&mut line).is_err() {
                                return;
                            }
                            let req: Value =
                                serde_json::from_str(line.trim()).unwrap_or(Value::Null);
                            let mid = req.get("id").and_then(Value::as_str).unwrap_or("");
                            let method = req.get("method").and_then(Value::as_str).unwrap_or("");
                            let resp = if method == "system.capabilities" {
                                let cap = json!({
                                    "version": 2,
                                    "methods": ["surface.input_state", "terminal.paste", "surface.send_key"]
                                });
                                json!({"id": mid, "ok": true, "result": cap})
                            } else {
                                json!({"id": mid, "ok": false, "error": {"code": code, "message": message}})
                            };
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
        FakeServer {
            stop,
            handle: Some(h),
            sock,
        }
    }

    fn caps_server() -> Value {
        json!({"version": 2, "methods": ["surface.input_state", "terminal.paste", "surface.send_key"]})
    }

    #[test]
    fn probe_and_input_state_use_native_socket() {
        let dir = temp_dir("cmux-bridge-rs-sock-");
        let sock = dir.join("cmux.sock");
        let srv = start_server(sock.clone(), |req| {
            if req.get("method").and_then(Value::as_str) == Some("system.capabilities") {
                caps_server()
            } else {
                json!({"surface_id": req["params"]["surface_id"], "state": "empty", "lifecycle": "idle"})
            }
        });
        let cfg = cfg_with(&srv.path());
        let v = input_state(&cfg, "AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE").unwrap();
        assert_eq!(v["state"], "empty");
        assert!(native_ready(&cfg));
    }

    #[test]
    fn paste_and_send_key_use_v2_params() {
        let dir = temp_dir("cmux-bridge-rs-sock2-");
        let sock = dir.join("cmux.sock");
        let seen: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let seen2 = seen.clone();
        let srv = start_server(sock.clone(), move |req| {
            let method = req.get("method").and_then(Value::as_str).unwrap_or("");
            if method == "system.capabilities" {
                return caps_server();
            }
            seen2.lock().unwrap().push(req.clone());
            json!({})
        });
        let cfg = cfg_with(&srv.path());
        paste(&cfg, "S", "hello").unwrap();
        send_key(&cfg, "S", "esc").unwrap();
        let seen = seen.lock().unwrap();
        let paste_req = seen
            .iter()
            .find(|r| r["method"] == "terminal.paste")
            .unwrap();
        assert_eq!(paste_req["params"]["text"], "hello");
        assert_eq!(paste_req["params"]["surface_id"], "S");
        assert_eq!(paste_req["params"]["submit_key"], "return");
        let key_req = seen
            .iter()
            .find(|r| r["method"] == "surface.send_key")
            .unwrap();
        assert_eq!(key_req["params"]["key"], "esc");
    }

    #[test]
    fn server_not_found_is_returned_as_server_error() {
        let dir = temp_dir("cmux-bridge-rs-sock3-");
        let sock = dir.join("cmux.sock");
        let srv = start_error_server(sock.clone(), "not_found", "surface gone");
        let cfg = cfg_with(&srv.path());
        let err = call(
            &cfg,
            "surface.input_state",
            json!({"surface_id": "S"}),
            None,
        )
        .unwrap_err();
        assert_eq!(err.server_code(), Some("not_found"));
        // not_found is a normal per-surface outcome, not a protocol failure.
        assert!(native_ready(&cfg));
    }

    #[test]
    fn unsupported_version_falls_back_to_unavailable() {
        let dir = temp_dir("cmux-bridge-rs-sock4-");
        let sock = dir.join("cmux.sock");
        let _srv = start_server(sock.clone(), |_| json!({"version": 1, "methods": []}));
        let cfg = cfg_with(&sock);
        assert_eq!(
            call(
                &cfg,
                "surface.input_state",
                json!({"surface_id": "S"}),
                Some(0.2)
            )
            .unwrap_err()
            .describe(),
            "unavailable"
        );
    }

    #[test]
    fn unavailable_when_socket_disabled() {
        let dir = temp_dir("cmux-bridge-rs-sock5-");
        let mut cfg = crate::testutil::cfg_for(&dir);
        cfg.cmux_socket = None;
        assert!(matches!(
            input_state(&cfg, "S"),
            Err(SocketError::Unavailable)
        ));
    }

    fn start_ack_server(sock: PathBuf, ack: Value, event: Option<Value>) -> FakeServer {
        use std::io::Read;
        let listener = UnixListener::bind(&sock).unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let h = thread::spawn(move || {
            while !stop2.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let ack = ack.clone();
                        let event = event.clone();
                        thread::spawn(move || {
                            let mut rdr = BufReader::new(stream.try_clone().unwrap());
                            let mut line = String::new();
                            if rdr.read_line(&mut line).is_err() {
                                return;
                            }
                            let req: Value =
                                serde_json::from_str(line.trim()).unwrap_or(Value::Null);
                            let mid = req.get("id").and_then(Value::as_str).unwrap_or("");
                            let method = req.get("method").and_then(Value::as_str).unwrap_or("");
                            let resp = if method == "system.capabilities" {
                                json!({"id": mid, "ok": true, "result": caps_server()})
                            } else {
                                ack
                            };
                            let _ = stream.write_all(resp.to_string().as_bytes());
                            let _ = stream.write_all(b"\n");
                            if let Some(ev) = event {
                                let _ = stream.write_all(ev.to_string().as_bytes());
                                let _ = stream.write_all(b"\n");
                            }
                            let _ = stream.flush();
                            let mut sink = [0u8; 16];
                            let _ = rdr.read(&mut sink);
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        FakeServer {
            stop,
            handle: Some(h),
            sock,
        }
    }

    #[test]
    fn open_events_validates_ack_and_preserves_buffered_event() {
        let dir = temp_dir("cmux-bridge-rs-sock6-");
        let sock = dir.join("cmux.sock");
        let srv = start_ack_server(
            sock.clone(),
            json!({"type": "ack", "resume": {"next_seq": 42}}),
            Some(json!({"type": "event", "name": "agent.hook.Stop", "surface_id": "S"})),
        );
        let cfg = cfg_with(&srv.path());
        let native = open_events(&cfg, Some(42)).unwrap();
        assert_eq!(native.ack["resume"]["next_seq"], 42);
        let mut rdr = native.reader;
        let mut line = String::new();
        rdr.read_line(&mut line).unwrap();
        assert!(line.contains("agent.hook.Stop"), "{}", line);
    }

    #[test]
    fn open_events_error_frame_is_returned_and_cached_negative() {
        let dir = temp_dir("cmux-bridge-rs-sock7-");
        let sock = dir.join("cmux.sock");
        let srv = start_error_server(sock.clone(), "method_not_found", "no events.stream");
        let cfg = cfg_with(&srv.path());
        let err = open_events(&cfg, None).err().unwrap();
        assert_eq!(err.server_code(), Some("method_not_found"));
        // Subsequent calls short-circuit instead of re-waiting on a broken stream.
        let err2 = open_events(&cfg, None).err().unwrap();
        assert!(matches!(err2, SocketError::Unavailable));
    }
}
