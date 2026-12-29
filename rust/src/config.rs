//! Paths, timeouts, and tunables. Everything overridable by environment for tests.

use std::collections::HashSet;
use std::env;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq)]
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
    /// When to append a one-line session identity to a successful reply:
    /// changed (after switch/resume) | always | off.
    pub reply_tag: String,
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
    /// Optional bridge-owned config file (hot-read; never contains secrets).
    pub config_file: Option<PathBuf>,
    /// The executable to watch for a new build (production: current_exe).
    pub self_path: Option<PathBuf>,
    /// Native cmux Unix socket. None disables the native transport (tests / fallback).
    pub cmux_socket: Option<PathBuf>,
    /// Stream tool progress from the transcript to ACP session/update while a
    /// turn runs ("tools" or "off"; default off, opt in with
    /// CMUX_BRIDGE_ENABLE_PROGRESS=1 or `progress = "tools"`). Only tool name
    /// + projected non-sensitive input is sent; tool output is never forwarded.
    pub progress: String,
    /// How long a cached live-session location may be reused after `cmux
    /// sessions list` (seconds; 0 disables the cache). Revalidated against
    /// process start time + input_state before use.
    pub location_ttl: f64,
    /// How long a pending `/cmux claim` stays valid for the next session/new.
    pub claim_ttl: f64,
    /// cc-connect's session store directory (read-only, for ownership checks).
    pub cc_sessions_dir: PathBuf,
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
            reply_tag: env_reply_tag(),
            spawn_cwd: env_nonempty("CMUX_BRIDGE_SPAWN_CWD"),
            spawn_name: env_nonempty("CMUX_BRIDGE_SPAWN_NAME")
                .unwrap_or_else(|| "新会话".to_string()),
            spawn_command: env_nonempty("CMUX_BRIDGE_SPAWN_COMMAND")
                .unwrap_or_else(|| "claude --dangerously-skip-permissions".to_string()),
            spawn_timeout: env_f64("CMUX_BRIDGE_SPAWN_TIMEOUT", 25.0),
            spawn_poll: env_f64("CMUX_BRIDGE_SPAWN_POLL", 0.25),
            config_file: config_file_path(),
            self_path: env::current_exe().ok(),
            cmux_socket: cmux_socket_path(),
            progress: env_progress(),
            location_ttl: env_f64("CMUX_BRIDGE_LOCATION_TTL", 120.0),
            claim_ttl: env_f64("CMUX_BRIDGE_CLAIM_TTL", 300.0),
            cc_sessions_dir: cc_sessions_dir_from_env(),
        }
    }
}

/// Resolve the native cmux control socket. An explicitly empty
/// CMUX_BRIDGE_CMUX_SOCKET disables the native transport (used by tests and
/// as an operator escape hatch); otherwise CMUX_SOCKET_PATH / CMUX_SOCKET,
/// cmux's last-socket-path file, and the default path are tried in order.
fn cmux_socket_path() -> Option<PathBuf> {
    if let Ok(v) = env::var("CMUX_BRIDGE_CMUX_SOCKET") {
        let t = v.trim();
        return if t.is_empty() {
            None
        } else {
            Some(PathBuf::from(t))
        };
    }
    for name in ["CMUX_SOCKET_PATH", "CMUX_SOCKET"] {
        if let Ok(v) = env::var(name) {
            let t = v.trim();
            if !t.is_empty() {
                return Some(PathBuf::from(t));
            }
        }
    }
    let base = home_dir().join(".local/state/cmux");
    if let Ok(s) = fs::read_to_string(base.join("last-socket-path")) {
        let t = s.trim();
        if !t.is_empty() {
            return Some(PathBuf::from(t));
        }
    }
    Some(base.join("cmux.sock"))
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
            let s = std::ffi::CStr::from_ptr((*pw).pw_dir)
                .to_string_lossy()
                .into_owned();
            if !s.is_empty() {
                return PathBuf::from(s);
            }
        }
    }
    PathBuf::from(".")
}

fn env_f64(name: &str, default: f64) -> f64 {
    env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<f64>().ok())
        .unwrap_or(default)
}

fn env_usize(name: &str, default: usize) -> usize {
    env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(default)
}

fn env_nonempty(name: &str) -> Option<String> {
    env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn env_progress() -> String {
    // Bridge-side capability: default off (CAPABILITIES.md invariant).
    let raw = env::var("CMUX_BRIDGE_ENABLE_PROGRESS").unwrap_or_default();
    let t = raw.trim().to_lowercase();
    if matches!(t.as_str(), "1" | "true" | "yes" | "on" | "tools") {
        "tools".to_string()
    } else {
        "off".to_string()
    }
}

fn cc_sessions_dir_from_env() -> PathBuf {
    if let Some(v) = env_nonempty("CMUX_BRIDGE_CC_SESSIONS_DIR") {
        return PathBuf::from(v);
    }
    home_dir().join(".cc-connect").join("sessions")
}

fn env_reply_tag() -> String {
    let raw = env::var("CMUX_BRIDGE_REPLY_TAG").unwrap_or_default();
    let t = raw.trim().to_lowercase();
    if matches!(t.as_str(), "changed" | "always" | "off") {
        t
    } else {
        "changed".to_string()
    }
}

fn config_file_path() -> Option<PathBuf> {
    if let Ok(v) = env::var("CMUX_BRIDGE_CONFIG") {
        let t = v.trim();
        // An explicitly empty CMUX_BRIDGE_CONFIG disables the file (tests).
        return if t.is_empty() {
            None
        } else {
            Some(PathBuf::from(t))
        };
    }
    let base = match env::var("XDG_CONFIG_HOME") {
        Ok(x) if !x.trim().is_empty() => PathBuf::from(x.trim()),
        _ => home_dir().join(".config"),
    };
    Some(base.join("cmux-bridge").join("config.toml"))
}

/// Result of a config-file refresh. `error` is only set when the file's
/// stamp changed and the new content is invalid, so callers can log once.
pub struct RefreshResult {
    pub changed: bool,
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FileStamp {
    dev: u64,
    ino: u64,
    mtime_sec: i64,
    mtime_nsec: i64,
    len: u64,
}

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let md = fs::metadata(path).ok()?;
    if !md.is_file() {
        return None;
    }
    Some(FileStamp {
        dev: md.dev(),
        ino: md.ino(),
        mtime_sec: md.mtime(),
        mtime_nsec: md.mtime_nsec(),
        len: md.len(),
    })
}

/// Holds the startup/env base config and the last valid file overlay.
pub struct ConfigStore {
    base: Config,
    current: Config,
    stamp: Option<FileStamp>,
    last_error: Option<String>,
}

impl ConfigStore {
    pub fn new(base: Config) -> ConfigStore {
        let mut s = ConfigStore {
            base: base.clone(),
            current: base,
            stamp: None,
            last_error: None,
        };
        let r = s.refresh();
        if let Some(e) = r.error {
            // Caller (AcpServer) logs this with the startup config.
            s.last_error = Some(e);
        }
        s
    }

    pub fn current(&self) -> &Config {
        &self.current
    }

    /// Return (and clear) the startup error so the server can log it once.
    pub fn take_error(&mut self) -> Option<String> {
        self.last_error.take()
    }

    pub fn refresh(&mut self) -> RefreshResult {
        let Some(path) = self.base.config_file.clone() else {
            return RefreshResult {
                changed: false,
                error: None,
            };
        };
        let Some(stamp) = file_stamp(&path) else {
            // Missing/removed file: keep the last valid values (and env base).
            return RefreshResult {
                changed: false,
                error: None,
            };
        };
        if self.stamp.as_ref() == Some(&stamp) {
            return RefreshResult {
                changed: false,
                error: None,
            };
        }
        self.stamp = Some(stamp);
        let parsed = fs::read_to_string(&path)
            .map_err(|e| format!("无法读取配置文件 {}: {}", path.display(), e))
            .and_then(|text| parse_flat_toml(&text))
            .and_then(|pairs| {
                let mut next = self.base.clone();
                apply_file_pairs(&mut next, &pairs)?;
                Ok(next)
            });
        match parsed {
            Ok(next) => {
                let changed = next != self.current;
                self.current = next;
                self.last_error = None;
                RefreshResult {
                    changed,
                    error: None,
                }
            }
            Err(e) => {
                let fresh = self.last_error.as_deref() != Some(e.as_str());
                if fresh {
                    self.last_error = Some(e.clone());
                    RefreshResult {
                        changed: false,
                        error: Some(e),
                    }
                } else {
                    RefreshResult {
                        changed: false,
                        error: None,
                    }
                }
            }
        }
    }
}

fn strip_inline_comment(s: &str) -> &str {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (i, c) in s.char_indices() {
        if in_double {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_double = false;
            }
        } else if in_single {
            if c == '\'' {
                in_single = false;
            }
        } else if c == '"' {
            in_double = true;
        } else if c == '\'' {
            in_single = true;
        } else if c == '#' {
            return s[..i].trim();
        }
    }
    s.trim()
}

fn decode_double_quoted(inner: &str) -> Result<String, String> {
    let mut out = String::new();
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('"') => out.push('"'),
            Some('\\') => out.push('\\'),
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some(other) => return Err(format!("不支持的转义: \\{}", other)),
            None => return Err("字符串以反斜杠结尾".to_string()),
        }
    }
    Ok(out)
}

fn parse_flat_toml(text: &str) -> Result<Vec<(String, String)>, String> {
    let mut pairs = Vec::new();
    for (idx, raw) in text.lines().enumerate() {
        let line_no = idx + 1;
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            return Err(format!(
                "第 {} 行: 不支持分区表，只能写顶层 key = value",
                line_no
            ));
        }
        let Some(eq) = line.find('=') else {
            return Err(format!("第 {} 行: 缺少 '='", line_no));
        };
        let key = line[..eq].trim();
        if key.is_empty()
            || !key
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            return Err(format!("第 {} 行: 非法 key {:?}", line_no, key));
        }
        let raw_val = strip_inline_comment(line[eq + 1..].trim());
        if raw_val.is_empty() {
            return Err(format!("第 {} 行: key {} 缺少值", line_no, key));
        }
        pairs.push((key.to_string(), raw_val.to_string()));
    }
    Ok(pairs)
}

enum FileVal {
    Str(String),
    Num(f64),
    Int(i64),
}

fn parse_file_value(raw: &str) -> Result<FileVal, String> {
    if raw.starts_with('"') {
        if raw.len() < 2 || !raw.ends_with('"') {
            return Err(format!("字符串未闭合: {}", raw));
        }
        return Ok(FileVal::Str(decode_double_quoted(&raw[1..raw.len() - 1])?));
    }
    if raw.starts_with('\'') {
        if raw.len() < 2 || !raw.ends_with('\'') {
            return Err(format!("字符串未闭合: {}", raw));
        }
        return Ok(FileVal::Str(raw[1..raw.len() - 1].to_string()));
    }
    if let Ok(i) = raw.parse::<i64>() {
        return Ok(FileVal::Int(i));
    }
    if let Ok(f) = raw.parse::<f64>() {
        if f.is_finite() {
            return Ok(FileVal::Num(f));
        }
    }
    Err(format!("无法解析的值: {}", raw))
}

fn apply_file_pairs(cfg: &mut Config, pairs: &[(String, String)]) -> Result<(), String> {
    let mut seen = HashSet::new();
    for (key, raw) in pairs {
        if !seen.insert(key.clone()) {
            return Err(format!("重复的 key: {}", key));
        }
        let val = parse_file_value(raw)?;
        match key.as_str() {
            "spawn_cwd" => {
                let FileVal::Str(s) = val else {
                    return Err("spawn_cwd 必须是字符串".to_string());
                };
                let t = s.trim();
                if t.is_empty() {
                    cfg.spawn_cwd = None;
                } else {
                    let p = Path::new(t);
                    if !p.is_absolute() {
                        return Err(format!("spawn_cwd 必须是绝对路径: {}", t));
                    }
                    match fs::metadata(p) {
                        Ok(m) if m.is_dir() => cfg.spawn_cwd = Some(t.to_string()),
                        _ => return Err(format!("spawn_cwd 不是已存在的目录: {}", t)),
                    }
                }
            }
            "spawn_name" => {
                let FileVal::Str(s) = val else {
                    return Err("spawn_name 必须是字符串".to_string());
                };
                let t = s.trim();
                if t.is_empty() {
                    return Err("spawn_name 不能为空".to_string());
                }
                cfg.spawn_name = t.to_string();
            }
            "spawn_command" => {
                let FileVal::Str(s) = val else {
                    return Err("spawn_command 必须是字符串".to_string());
                };
                let t = s.trim();
                if t.is_empty() {
                    return Err("spawn_command 不能为空".to_string());
                }
                cfg.spawn_command = t.to_string();
            }
            "spawn_timeout" => cfg.spawn_timeout = num_positive(key, &val)?,
            "spawn_poll" => cfg.spawn_poll = num_positive(key, &val)?,
            "cs_timeout" => cfg.cs_timeout = num_positive(key, &val)?,
            "ack_timeout" => cfg.ack_timeout = num_positive(key, &val)?,
            "turn_timeout" => cfg.turn_timeout = num_positive(key, &val)?,
            "hookless_poll" => cfg.hookless_poll = num_positive(key, &val)?,
            "dedup_window" => {
                let f = num_value(key, &val)?;
                if f < 0.0 {
                    return Err("dedup_window 不能为负".to_string());
                }
                cfg.dedup_window = f;
            }
            "read_default" => {
                let FileVal::Int(i) = val else {
                    return Err("read_default 必须是整数".to_string());
                };
                if !(1..=50).contains(&i) {
                    return Err("read_default 必须在 1..50 之间".to_string());
                }
                cfg.read_default = i as usize;
            }
            "reply_tag" => {
                let FileVal::Str(s) = val else {
                    return Err("reply_tag 必须是字符串".to_string());
                };
                let t = s.trim().to_lowercase();
                if !matches!(t.as_str(), "changed" | "always" | "off") {
                    return Err("reply_tag 必须是 changed/always/off".to_string());
                }
                cfg.reply_tag = t;
            }
            "progress" => {
                let FileVal::Str(s) = val else {
                    return Err("progress 必须是字符串".to_string());
                };
                let t = s.trim().to_lowercase();
                if !matches!(t.as_str(), "tools" | "off") {
                    return Err("progress 必须是 tools/off".to_string());
                }
                cfg.progress = t;
            }
            "location_ttl" => {
                let f = num_value(key, &val)?;
                if f < 0.0 {
                    return Err("location_ttl 不能为负".to_string());
                }
                cfg.location_ttl = f;
            }
            "claim_ttl" => cfg.claim_ttl = num_positive(key, &val)?,
            other => return Err(format!("未知配置项: {}", other)),
        }
    }
    Ok(())
}

fn num_value(key: &str, val: &FileVal) -> Result<f64, String> {
    let f = match val {
        FileVal::Num(f) => *f,
        FileVal::Int(i) => *i as f64,
        FileVal::Str(_) => return Err(format!("{} 必须是数字", key)),
    };
    if !f.is_finite() {
        return Err(format!("{} 必须是有限数字", key));
    }
    Ok(f)
}

fn num_positive(key: &str, val: &FileVal) -> Result<f64, String> {
    let f = num_value(key, val)?;
    if f <= 0.0 {
        return Err(format!("{} 必须大于 0", key));
    }
    Ok(f)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Config {
        Config {
            cmux_bin: "cmux".to_string(),
            state_dir: PathBuf::from("/tmp/state"),
            cs_timeout: 20.0,
            ack_timeout: 15.0,
            turn_timeout: 1800.0,
            hookless_poll: 2.0,
            dedup_window: 30.0,
            read_default: 5,
            reply_tag: "off".to_string(),
            spawn_cwd: None,
            spawn_name: "新会话".to_string(),
            spawn_command: "claude --dangerously-skip-permissions".to_string(),
            spawn_timeout: 25.0,
            spawn_poll: 0.25,
            config_file: None,
            self_path: None,
            cmux_socket: None,
            progress: "off".to_string(),
            location_ttl: 120.0,
            claim_ttl: 300.0,
            cc_sessions_dir: PathBuf::from("/tmp/cc-connect-sessions"),
        }
    }

    #[test]
    fn file_overrides_env_and_rejects_unknown() {
        let dir = std::env::temp_dir().join(format!("cmux-bridge-cfg-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let cwd = dir.join("work");
        fs::create_dir_all(&cwd).unwrap();
        let path = dir.join("config.toml");
        let text = format!(
            "# comment\nspawn_cwd = \"{}\" # inline\nspawn_name = \"新名字\"\nread_default = 7\nspawn_timeout = 12.5\nreply_tag = \"always\"\n",
            cwd.display()
        );
        fs::write(&path, text).unwrap();
        let mut b = base();
        b.config_file = Some(path.clone());
        let mut store = ConfigStore::new(b);
        assert_eq!(
            store.current().spawn_cwd.as_deref(),
            Some(cwd.to_str().unwrap())
        );
        assert_eq!(store.current().spawn_name, "新名字");
        assert_eq!(store.current().read_default, 7);
        assert_eq!(store.current().spawn_timeout, 12.5);
        assert_eq!(store.current().reply_tag, "always");

        // Invalid update is rejected; last valid values stay.
        fs::write(&path, "spawn_cwd = \"relative/path\"\n").unwrap();
        // ensure a different mtime/inode stamp even on coarse filesystems
        let _ = fs::remove_file(&path);
        fs::write(&path, "unknown_key = 1\n").unwrap();
        let r = store.refresh();
        assert!(r.error.is_some());
        assert_eq!(store.current().spawn_name, "新名字");

        fs::write(&path, "spawn_name = \"\"\n").unwrap();
        let _ = fs::remove_file(&path);
        fs::write(&path, "spawn_name = \"\"\n").unwrap();
        let r = store.refresh();
        assert!(r.error.is_some());
        assert_eq!(store.current().spawn_name, "新名字");

        let _ = fs::remove_file(&path);
        fs::write(&path, "reply_tag = \"sometimes\"\n").unwrap();
        let r = store.refresh();
        assert!(r.error.is_some());
        assert_eq!(store.current().reply_tag, "always");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn progress_cache_and_claim_ttl_parse_and_reject_bad_values() {
        let mut cfg = base();
        let pairs =
            parse_flat_toml("progress = \"tools\"\nlocation_ttl = 15\nclaim_ttl = 45.5\n").unwrap();
        apply_file_pairs(&mut cfg, &pairs).unwrap();
        assert_eq!(cfg.progress, "tools");
        assert_eq!(cfg.location_ttl, 15.0);
        assert_eq!(cfg.claim_ttl, 45.5);

        let bad = parse_flat_toml("progress = \"verbose\"\n").unwrap();
        assert!(apply_file_pairs(&mut cfg, &bad).is_err());
        let bad = parse_flat_toml("location_ttl = -1\n").unwrap();
        assert!(apply_file_pairs(&mut cfg, &bad).is_err());
        let bad = parse_flat_toml("claim_ttl = 0\n").unwrap();
        assert!(apply_file_pairs(&mut cfg, &bad).is_err());
        assert_eq!(cfg.progress, "tools");
        assert_eq!(cfg.location_ttl, 15.0);
    }

    #[test]
    fn comments_inside_strings_are_kept() {
        let pairs = parse_flat_toml("spawn_name = \"a # b\" # x\n").unwrap();
        assert_eq!(
            pairs,
            vec![("spawn_name".to_string(), "\"a # b\"".to_string())]
        );
        assert!(!parse_flat_toml("bad = \"x\n").is_err()); // parsed raw; value checked later
    }
}
