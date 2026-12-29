//! Subprocess and logging helpers. No shell, ever: every call is an argv list.

use crate::config::Config;
use serde_json::{Map, Value};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

static LOG_LOCK: Mutex<()> = Mutex::new(());

pub fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn ensure_state_dir(cfg: &Config) -> io::Result<PathBuf> {
    fs::create_dir_all(&cfg.state_dir)?;
    let _ = fs::set_permissions(&cfg.state_dir, fs::Permissions::from_mode(0o700));
    Ok(cfg.state_dir.clone())
}

fn local_tm(ts: i64) -> Option<libc::tm> {
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let t = ts as libc::time_t;
    let r = unsafe { libc::localtime_r(&t, &mut tm) };
    if r.is_null() {
        None
    } else {
        Some(tm)
    }
}

/// Local time with offset, e.g. `2026-12-27T14:17:00+08:00`.
/// cc-connect formats this string as-is (Go Format), so sending UTC ("Z")
/// showed 05:31 on a phone at 13:31 local time.
pub fn local_iso(ts: f64) -> String {
    let secs = ts.floor() as i64;
    match local_tm(secs) {
        None => String::new(),
        Some(tm) => {
            let off = tm.tm_gmtoff;
            let sign = if off < 0 { '-' } else { '+' };
            let a = off.abs();
            format!(
                "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}{}{:02}:{:02}",
                tm.tm_year + 1900,
                tm.tm_mon + 1,
                tm.tm_mday,
                tm.tm_hour,
                tm.tm_min,
                tm.tm_sec,
                sign,
                a / 3600,
                (a % 3600) / 60
            )
        }
    }
}

/// Log timestamp in Python's `%Y-%m-%dT%H:%M:%S%z` shape (offset without colon).
pub fn log_ts() -> String {
    let now = now_secs();
    match local_tm(now as i64) {
        None => String::new(),
        Some(tm) => {
            let off = tm.tm_gmtoff;
            let sign = if off < 0 { '-' } else { '+' };
            let a = off.abs();
            format!(
                "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}{}{:02}{:02}",
                tm.tm_year + 1900,
                tm.tm_mon + 1,
                tm.tm_mday,
                tm.tm_hour,
                tm.tm_min,
                tm.tm_sec,
                sign,
                a / 3600,
                (a % 3600) / 60
            )
        }
    }
}

/// Append one JSON line to bridge.log. Never panics: logging must not break control.
pub fn log_event(cfg: &Config, event: &str, fields: Value) {
    let _ = log_event_inner(cfg, event, fields);
}

fn log_event_inner(cfg: &Config, event: &str, fields: Value) -> io::Result<()> {
    let d = ensure_state_dir(cfg)?;
    let mut map = Map::new();
    map.insert("ts".to_string(), Value::String(log_ts()));
    map.insert("event".to_string(), Value::String(event.to_string()));
    if let Value::Object(o) = fields {
        for (k, v) in o {
            map.insert(k, v);
        }
    }
    let line = serde_json::to_string(&Value::Object(map)).map_err(io::Error::other)?;
    let _guard = LOG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let path = d.join("bridge.log");
    let created = !path.exists();
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&path)?;
    f.write_all(line.as_bytes())?;
    f.write_all(b"\n")?;
    if created {
        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

#[derive(Debug)]
pub enum RunError {
    Timeout(f64),
    Io(io::Error),
}

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RunError::Timeout(t) => write!(f, "timed out after {}s", t),
            RunError::Io(e) => write!(f, "{}", e),
        }
    }
}

#[derive(Debug, Clone)]
pub struct CmdOutput {
    pub returncode: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Run argv with shell=false. Caller handles RunError::Timeout / RunError::Io.
pub fn run(
    argv: &[String],
    timeout: Option<f64>,
    input_text: Option<&str>,
) -> Result<CmdOutput, RunError> {
    if argv.is_empty() {
        return Err(RunError::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            "empty argv",
        )));
    }
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..]);
    cmd.stdin(if input_text.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(RunError::Io)?;
    let pid = child.id();
    let mut writer: Option<thread::JoinHandle<()>> = None;
    if let Some(text) = input_text {
        let mut stdin = child.stdin.take().expect("piped stdin");
        let bytes = text.as_bytes().to_vec();
        writer = Some(thread::spawn(move || {
            let _ = stdin.write_all(&bytes);
            // dropping stdin closes the pipe so the child sees EOF
        }));
    }
    let (tx, rx) = mpsc::channel();
    let waiter = thread::spawn(move || {
        let res = child.wait_with_output();
        let _ = tx.send(res);
    });
    let result: Result<io::Result<std::process::Output>, RunError> = match timeout {
        Some(t) => match rx.recv_timeout(Duration::from_secs_f64(t.max(0.0))) {
            Ok(r) => Ok(r),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                unsafe {
                    libc::kill(pid as i32, libc::SIGKILL);
                }
                let _ = rx.recv(); // reap
                Err(RunError::Timeout(t))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err(RunError::Io(io::Error::other("waiter thread died")))
            }
        },
        None => match rx.recv() {
            Ok(r) => Ok(r),
            Err(_) => Err(RunError::Io(io::Error::other("waiter thread died"))),
        },
    };
    if let Some(w) = writer {
        let _ = w.join();
    }
    let _ = waiter.join();
    match result {
        Ok(Ok(out)) => Ok(CmdOutput {
            returncode: exit_code(&out.status),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        }),
        Ok(Err(e)) => Err(RunError::Io(e)),
        Err(e) => Err(e),
    }
}

fn exit_code(st: &std::process::ExitStatus) -> i32 {
    if let Some(c) = st.code() {
        c
    } else if let Some(s) = st.signal() {
        -s
    } else {
        -1
    }
}

/// First `n` Unicode code points of `s` (Python `s[:n]`).
pub fn truncate_chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// Last `n` Unicode code points of `s` (Python `s[-n:]`).
pub fn tail_chars(s: &str, n: usize) -> String {
    let count = s.chars().count();
    if count <= n {
        s.to_string()
    } else {
        s.chars().skip(count - n).collect()
    }
}

/// Python-style float formatting for error strings ("20.0s", not "20s").
pub fn py_float_str(x: f64) -> String {
    if x.is_finite() && x.fract() == 0.0 {
        format!("{:.1}", x)
    } else {
        format!("{}", x)
    }
}
