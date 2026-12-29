//! Shared helpers for Rust unit tests (not compiled into the binary).

use crate::config::Config;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(1);

pub fn temp_dir(prefix: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let d = std::env::temp_dir().join(format!("{}{}-{}", prefix, std::process::id(), n));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).expect("create temp dir");
    d
}

pub fn write_file(path: &Path, content: &str) {
    fs::write(path, content).expect("write temp file");
}

pub fn cfg_for(dir: &Path) -> Config {
    Config {
        cmux_bin: "cmux".to_string(),
        state_dir: dir.join("state"),
        cs_timeout: 5.0,
        ack_timeout: 15.0,
        turn_timeout: 1800.0,
        hookless_poll: 2.0,
        dedup_window: 30.0,
        read_default: 5,
        reply_tag: "off".to_string(),
        spawn_cwd: None,
        spawn_name: "新会话".to_string(),
        spawn_command: "claude --dangerously-skip-permissions".to_string(),
        spawn_timeout: 2.0,
        spawn_poll: 0.05,
        config_file: None,
        self_path: None,
        cmux_socket: None,
        progress: "tools".to_string(),
        location_ttl: 120.0,
        claim_ttl: 300.0,
        cc_sessions_dir: dir.join("cc-sessions"),
    }
}
