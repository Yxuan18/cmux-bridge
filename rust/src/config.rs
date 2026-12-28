//! Paths, timeouts, and tunables. Everything overridable by environment for tests.

use std::env;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub struct Config {
    pub cmux_bin: String,
    pub state_dir: PathBuf,
    /// One cmux CLI call must answer within this; a hung socket should fail loudly.
    pub cs_timeout: f64,
    /// After paste, how long to wait for the UserPromptSubmit hook before calling it unconfirmed.
    pub ack_timeout: f64,
    /// Max wait for one turn to finish.
    pub turn_timeout: f64,
    /// Re-check interval while waiting on a session that reports no hook lifecycle
    /// (launched outside the cmux wrapper): transcript appends still wake us via
    /// kqueue, but a pending confirmation dialog shows only in input_state.
    pub hookless_poll: f64,
    /// Same prompt to the same session inside this window is treated as a duplicate.
    pub dedup_window: f64,
    /// How many recent transcript entries /read returns by default.
    pub read_default: usize,
    /// Working directory for sessions created by ACP session/new (falls back to params.cwd).
    pub spawn_cwd: Option<String>,
    /// Workspace name passed to `cmux new-workspace --name`.
    pub spawn_name: String,
    /// Command passed to `cmux new-workspace --command`.
    pub spawn_command: String,
    /// How long to wait for the new Claude Code session to appear and become idle.
    pub spawn_timeout: f64,
    /// Poll interval while waiting for the new session.
    pub spawn_poll: f64,
}

impl Config {
    pub fn from_env() -> Config {
        Config {
            cmux_bin: find_cmux(),
            state_dir: state_dir_from_env(),
            cs_timeout: env_f64("CMUX_BRIDGE_CS_TIMEOUT", 20.0),
            ack_timeout: env_f64("CMUX_BRIDGE_ACK_TIMEOUT", 15.0),
            turn_timeout: env_f64("CMUX_BRIDGE_TURN_TIMEOUT", 1800.0),
            hookless_poll: env_f64("CMUX_BRIDGE_HOOKLESS_POLL", 2.0),
            dedup_window: env_f64("CMUX_BRIDGE_DEDUP_WINDOW", 30.0),
            read_default: env_usize("CMUX_BRIDGE_READ_DEFAULT", 5),
            spawn_cwd: env_nonempty("CMUX_BRIDGE_SPAWN_CWD"),
            spawn_name: env_nonempty("CMUX_BRIDGE_SPAWN_NAME").unwrap_or_else(|| "新会话".to_string()),
            spawn_command: env_nonempty("CMUX_BRIDGE_SPAWN_COMMAND")
                .unwrap_or_else(|| "claude --dangerously-skip-permissions".to_string()),
            spawn_timeout: env_f64("CMUX_BRIDGE_SPAWN_TIMEOUT", 25.0),
            spawn_poll: env_f64("CMUX_BRIDGE_SPAWN_POLL", 0.25),
        }
    }
}

fn find_cmux() -> String {
    if let Ok(v) = env::var("CMUX_BRIDGE_CMUX_BIN") {
        let t = v.trim();
        if !t.is_empty() {
            return t.to_string();
        }
    }
    // cc-connect may spawn us with a minimal PATH (launchd), so prefer the
    // bundled app binary when present.
    let bundled = "/Applications/cmux.app/Contents/Resources/bin/cmux";
    if Path::new(bundled).exists() {
        return bundled.to_string();
    }
    which("cmux").unwrap_or_else(|| "cmux".to_string())
}

fn which(name: &str) -> Option<String> {
    let path = env::var_os("PATH")?;
    for dir in env::split_paths(&path) {
        let cand = dir.join(name);
        if let Ok(md) = fs::metadata(&cand) {
            if md.is_file() && md.permissions().mode() & 0o111 != 0 {
                return Some(cand.to_string_lossy().into_owned());
            }
        }
    }
    None
}

fn state_dir_from_env() -> PathBuf {
    if let Ok(v) = env::var("CMUX_BRIDGE_STATE_DIR") {
        if !v.is_empty() {
            return PathBuf::from(v);
        }
    }
    home_dir().join(".local/state/cmux-bridge")
}

fn home_dir() -> PathBuf {
    if let Ok(h) = env::var("HOME") {
        if !h.is_empty() {
            return PathBuf::from(h);
        }
    }
    // Fallback for minimal environments (no HOME): ask the password database.
    unsafe {
        let pw = libc::getpwuid(libc::getuid());
        if !pw.is_null() && !(*pw).pw_dir.is_null() {
            let s = std::ffi::CStr::from_ptr((*pw).pw_dir).to_string_lossy().into_owned();
            if !s.is_empty() {
                return PathBuf::from(s);
            }
        }
    }
    PathBuf::from(".")
}

fn env_f64(name: &str, default: f64) -> f64 {
    env::var(name).ok().and_then(|v| v.trim().parse::<f64>().ok()).unwrap_or(default)
}

fn env_usize(name: &str, default: usize) -> usize {
    env::var(name).ok().and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(default)
}

fn env_nonempty(name: &str) -> Option<String> {
    env::var(name).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}
