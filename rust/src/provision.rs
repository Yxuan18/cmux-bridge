//! Port of `scripts/enable_production.py`: provision a cc-connect config for
//! cmux-bridge, check whether a config is wired, and handshake the bridge.
//!
//! Never prints `app_secret`; refuses on surprises instead of guessing.

use serde_json::Value as JsonValue;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{CStr, CString};
use std::fs::{self, OpenOptions};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

// cc-connect builtin command ids (core/engine.go builtinCommands, checked
// against v1.5.8-beta.1). Everything not in BASE_COMMANDS is disabled unless
// an optional capability below is explicitly enabled. New cc-connect IDs must
// be added here so default-deny stays complete; `wired_warnings` reports old
// configs that miss them.
pub const BASE_COMMANDS: &[&str] = &[
    "new", "list", "switch", "current", "status", "stop", "help", "version",
];

pub struct Capability {
    pub name: &'static str,
    pub commands: &'static [&'static str],
    pub summary: &'static str,
}

pub const OPTIONAL_CAPABILITIES: &[Capability] = &[
    Capability {
        name: "lang",
        commands: &["lang"],
        summary: "cc-connect 界面语言（/lang），本地切换，不改 Claude 会话",
    },
    Capability {
        name: "quiet",
        commands: &["quiet"],
        summary: "cc-connect 回复详略（/quiet），只改本地显示配置",
    },
    Capability {
        name: "name",
        commands: &["name"],
        summary: "给 cc-connect 会话改标签（/name），只改本地会话元数据",
    },
    Capability {
        name: "whoami",
        commands: &["whoami"],
        summary: "查看自己的平台用户信息（/whoami），只读",
    },
    Capability {
        name: "skills",
        commands: &["skills"],
        summary: "列出 cc-connect 可用 skills（/skills），只读",
    },
];

pub const ALL_BUILTINS: &[&str] = &[
    "new",
    "list",
    "switch",
    "name",
    "current",
    "status",
    "usage",
    "history",
    "allow",
    "model",
    "reasoning",
    "mode",
    "lang",
    "quiet",
    "provider",
    "memory",
    "cron",
    "timer",
    "heartbeat",
    "compress",
    "goal",
    "retry",
    "stop",
    "cancel",
    "help",
    "start",
    "version",
    "commands",
    "skills",
    "config",
    "doctor",
    "upgrade",
    "restart",
    "alias",
    "delete",
    "bind",
    "search",
    "shell",
    "show",
    "dir",
    "tts",
    "workspace",
    "whoami",
    "web",
    "diff",
    "ps",
    // cc-connect 1.5.8: canonical ids for /background,/bg and /foreground,/fg
    "bg",
    "fg",
];

// ---------------------------------------------------------------------------
// Focused TOML parser (subset sufficient for cc-connect's config.toml)
// ---------------------------------------------------------------------------

type Table = BTreeMap<String, TomlValue>;

#[derive(Debug, Clone, PartialEq)]
enum TomlValue {
    String(String),
    Bool(bool),
    Int(i64),
    Float(f64),
    Array(Vec<TomlValue>),
    Table(Table),
}

struct TomlParser<'a> {
    src: &'a str,
    pos: usize,
    line: usize,
}

impl<'a> TomlParser<'a> {
    fn new(src: &'a str) -> Self {
        TomlParser {
            src,
            pos: 0,
            line: 1,
        }
    }

    fn rest(&self) -> &'a str {
        &self.src[self.pos..]
    }

    fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.pos += c.len_utf8();
        if c == '\n' {
            self.line += 1;
        }
        Some(c)
    }

    fn err<T>(&self, msg: impl AsRef<str>) -> Result<T, String> {
        Err(format!("第 {} 行: {}", self.line, msg.as_ref()))
    }

    fn skip_inline_ws(&mut self) {
        while matches!(self.peek(), Some(' ' | '\t')) {
            self.bump();
        }
    }

    fn skip_comment(&mut self) {
        while let Some(c) = self.peek() {
            if c == '\n' || c == '\r' {
                break;
            }
            self.bump();
        }
    }

    fn skip_ws_comments_newlines(&mut self) {
        loop {
            match self.peek() {
                Some(' ' | '\t' | '\r' | '\n') => {
                    self.bump();
                }
                Some('#') => self.skip_comment(),
                _ => break,
            }
        }
    }

    fn expect_char(&mut self, want: char) -> Result<(), String> {
        match self.peek() {
            Some(c) if c == want => {
                self.bump();
                Ok(())
            }
            _ => self.err(format!("expected '{}'", want)),
        }
    }

    fn expect_line_end(&mut self) -> Result<(), String> {
        self.skip_inline_ws();
        if self.peek() == Some('#') {
            self.skip_comment();
        }
        match self.peek() {
            None => Ok(()),
            Some('\n') => {
                self.bump();
                Ok(())
            }
            Some('\r') => {
                self.bump();
                if self.peek() == Some('\n') {
                    self.bump();
                }
                Ok(())
            }
            _ => self.err("unexpected trailing characters"),
        }
    }

    fn parse_key_segment(&mut self) -> Result<String, String> {
        match self.peek() {
            Some('"') => {
                if self.rest().starts_with("\"\"\"") {
                    return self.err("multiline strings are not supported");
                }
                self.parse_basic_string()
            }
            Some('\'') => {
                if self.rest().starts_with("'''") {
                    return self.err("multiline strings are not supported");
                }
                self.parse_literal_string()
            }
            Some(c) if c.is_ascii_alphanumeric() || c == '_' || c == '-' => {
                let mut s = String::new();
                while let Some(c) = self.peek() {
                    if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                        s.push(c);
                        self.bump();
                    } else {
                        break;
                    }
                }
                Ok(s)
            }
            _ => self.err("invalid or empty key"),
        }
    }

    fn parse_key_path(&mut self) -> Result<Vec<String>, String> {
        let mut segs = vec![self.parse_key_segment()?];
        loop {
            self.skip_inline_ws();
            if self.peek() == Some('.') {
                self.bump();
                self.skip_inline_ws();
                segs.push(self.parse_key_segment()?);
            } else {
                break;
            }
        }
        Ok(segs)
    }

    fn parse_unicode_escape(&mut self, n: usize) -> Result<char, String> {
        let mut v: u32 = 0;
        for _ in 0..n {
            match self.bump() {
                Some(c) => match c.to_digit(16) {
                    Some(d) => v = v * 16 + d,
                    None => return self.err("invalid unicode escape"),
                },
                None => return self.err("unterminated unicode escape"),
            }
        }
        char::from_u32(v).ok_or_else(|| format!("第 {} 行: invalid unicode scalar", self.line))
    }

    fn parse_basic_string(&mut self) -> Result<String, String> {
        self.expect_char('"')?;
        let mut out = String::new();
        loop {
            match self.peek() {
                None | Some('\n' | '\r') => return self.err("unterminated string"),
                Some('"') => {
                    self.bump();
                    return Ok(out);
                }
                Some('\\') => {
                    self.bump();
                    match self.peek() {
                        Some('b') => {
                            self.bump();
                            out.push('\u{0008}');
                        }
                        Some('t') => {
                            self.bump();
                            out.push('\t');
                        }
                        Some('n') => {
                            self.bump();
                            out.push('\n');
                        }
                        Some('f') => {
                            self.bump();
                            out.push('\u{000C}');
                        }
                        Some('r') => {
                            self.bump();
                            out.push('\r');
                        }
                        Some('"') => {
                            self.bump();
                            out.push('"');
                        }
                        Some('\\') => {
                            self.bump();
                            out.push('\\');
                        }
                        Some('u') => {
                            self.bump();
                            out.push(self.parse_unicode_escape(4)?);
                        }
                        Some('U') => {
                            self.bump();
                            out.push(self.parse_unicode_escape(8)?);
                        }
                        Some(_) => return self.err("unsupported string escape"),
                        None => return self.err("unterminated string escape"),
                    }
                }
                Some(c) => {
                    self.bump();
                    out.push(c);
                }
            }
        }
    }

    fn parse_literal_string(&mut self) -> Result<String, String> {
        self.expect_char('\'')?;
        let mut out = String::new();
        loop {
            match self.peek() {
                None | Some('\n' | '\r') => return self.err("unterminated literal string"),
                Some('\'') => {
                    self.bump();
                    return Ok(out);
                }
                Some(c) => {
                    self.bump();
                    out.push(c);
                }
            }
        }
    }

    fn read_token(&mut self) -> String {
        let mut s = String::new();
        while let Some(c) = self.peek() {
            if c.is_whitespace() || matches!(c, ',' | ']' | '}' | '#') {
                break;
            }
            s.push(c);
            self.bump();
        }
        s
    }

    fn parse_inline_table(&mut self) -> Result<TomlValue, String> {
        self.expect_char('{')?;
        let mut table = Table::new();
        loop {
            self.skip_inline_ws();
            if self.peek() == Some('}') {
                self.bump();
                return Ok(TomlValue::Table(table));
            }
            if self.peek().is_none() {
                return self.err("unterminated inline table");
            }
            let path = self.parse_key_path()?;
            self.skip_inline_ws();
            self.expect_char('=')?;
            self.skip_inline_ws();
            let val = self.parse_value()?;
            set_key_value(&mut table, &path, val)?;
            self.skip_inline_ws();
            match self.peek() {
                Some(',') => {
                    self.bump();
                    self.skip_inline_ws();
                    if self.peek() == Some('}') {
                        return self.err("trailing comma in inline table");
                    }
                }
                Some('}') => {
                    self.bump();
                    return Ok(TomlValue::Table(table));
                }
                None => return self.err("unterminated inline table"),
                _ => return self.err("expected ',' or '}' in inline table"),
            }
        }
    }

    fn parse_number(&mut self) -> Result<TomlValue, String> {
        let line = self.line;
        let raw = self.read_token();
        if looks_like_datetime(&raw) {
            // RFC3339 allows a space between date and time.
            if raw.len() == 10 && self.peek() == Some(' ') {
                let save_pos = self.pos;
                let save_line = self.line;
                self.bump();
                let time_tok = self.read_token();
                if looks_like_time(&time_tok) {
                    return Ok(TomlValue::String(format!("{} {}", raw, time_tok)));
                }
                self.pos = save_pos;
                self.line = save_line;
            }
            return Ok(TomlValue::String(raw));
        }
        if raw.is_empty() || raw.starts_with('_') || raw.ends_with('_') || raw.contains("__") {
            return Err(format!("第 {} 行: invalid number", line));
        }
        let tok = raw.replace('_', "");
        if tok.contains('.') || tok.contains('e') || tok.contains('E') {
            let f: f64 = tok
                .parse()
                .map_err(|_| format!("第 {} 行: invalid number", line))?;
            if !f.is_finite() {
                return Err(format!("第 {} 行: invalid number", line));
            }
            Ok(TomlValue::Float(f))
        } else {
            let i: i64 = tok
                .parse()
                .map_err(|_| format!("第 {} 行: invalid integer", line))?;
            Ok(TomlValue::Int(i))
        }
    }

    fn parse_array(&mut self) -> Result<TomlValue, String> {
        self.expect_char('[')?;
        let mut items = Vec::new();
        loop {
            self.skip_ws_comments_newlines();
            if self.peek() == Some(']') {
                self.bump();
                return Ok(TomlValue::Array(items));
            }
            if self.peek().is_none() {
                return self.err("unterminated array");
            }
            let v = self.parse_value()?;
            items.push(v);
            self.skip_ws_comments_newlines();
            match self.peek() {
                Some(',') => {
                    self.bump();
                }
                Some(']') => {
                    self.bump();
                    return Ok(TomlValue::Array(items));
                }
                None => return self.err("unterminated array"),
                _ => return self.err("expected ',' or ']' in array"),
            }
        }
    }

    fn parse_value(&mut self) -> Result<TomlValue, String> {
        let c = match self.peek() {
            Some(c) => c,
            None => return self.err("missing value"),
        };
        match c {
            '"' => {
                if self.rest().starts_with("\"\"\"") {
                    return self.err("multiline strings are not supported");
                }
                Ok(TomlValue::String(self.parse_basic_string()?))
            }
            '\'' => {
                if self.rest().starts_with("'''") {
                    return self.err("multiline strings are not supported");
                }
                Ok(TomlValue::String(self.parse_literal_string()?))
            }
            '[' => self.parse_array(),
            '{' => self.parse_inline_table(),
            't' | 'f' => {
                let tok = self.read_token();
                match tok.as_str() {
                    "true" => Ok(TomlValue::Bool(true)),
                    "false" => Ok(TomlValue::Bool(false)),
                    _ => self.err("invalid value"),
                }
            }
            '+' | '-' | '0'..='9' => self.parse_number(),
            _ => self.err("unsupported value"),
        }
    }
}

/// TOML datetimes are accepted as opaque strings: we only read known
/// string/bool/int fields, and refusing a valid config over an unrelated
/// timestamp field would block provisioning.
fn looks_like_datetime(tok: &str) -> bool {
    let b = tok.as_bytes();
    let all_digits = |slice: &[u8]| !slice.is_empty() && slice.iter().all(|c| c.is_ascii_digit());
    if b.len() >= 10 && b[4] == b'-' && b[7] == b'-' {
        if !(all_digits(&b[0..4]) && all_digits(&b[5..7]) && all_digits(&b[8..10])) {
            return false;
        }
        let rest = &tok[10..];
        if rest.is_empty() {
            return true;
        }
        if rest.starts_with('T') || rest.starts_with('t') || rest.starts_with(' ') {
            return looks_like_time(&rest[1..]);
        }
        return false;
    }
    looks_like_time(tok)
}

fn looks_like_time(tok: &str) -> bool {
    let b = tok.as_bytes();
    let all_digits = |slice: &[u8]| !slice.is_empty() && slice.iter().all(|c| c.is_ascii_digit());
    if b.len() < 8 || b[2] != b':' || b[5] != b':' {
        return false;
    }
    if !(all_digits(&b[0..2]) && all_digits(&b[3..5]) && all_digits(&b[6..8])) {
        return false;
    }
    let mut rest = &tok[8..];
    if let Some(frac) = rest.strip_prefix('.') {
        let n = frac.bytes().take_while(|c| c.is_ascii_digit()).count();
        if n == 0 {
            return false;
        }
        rest = &frac[n..];
    }
    if rest.is_empty() || rest == "Z" || rest == "z" {
        return true;
    }
    if let Some(off) = rest.strip_prefix('+').or_else(|| rest.strip_prefix('-')) {
        let ob = off.as_bytes();
        return ob.len() == 5 && ob[2] == b':' && all_digits(&ob[0..2]) && all_digits(&ob[3..5]);
    }
    false
}

fn navigate_parent_mut<'a>(
    root: &'a mut Table,
    parents: &[String],
) -> Result<&'a mut Table, String> {
    let mut cur = root;
    for seg in parents {
        let entry = cur
            .entry(seg.clone())
            .or_insert_with(|| TomlValue::Table(Table::new()));
        cur = match entry {
            TomlValue::Table(t) => t,
            TomlValue::Array(arr) => match arr.last_mut() {
                Some(TomlValue::Table(t)) => t,
                _ => return Err(format!("key {} 不是可写入的 table", seg)),
            },
            _ => return Err(format!("key {} 不是 table", seg)),
        };
    }
    Ok(cur)
}

fn apply_header(root: &mut Table, path: &[String], is_array: bool) -> Result<(), String> {
    let (last, parents) = match path.split_last() {
        Some(x) => x,
        None => return Err("empty table header".to_string()),
    };
    let parent = navigate_parent_mut(root, parents)?;
    if is_array {
        let entry = parent
            .entry(last.clone())
            .or_insert_with(|| TomlValue::Array(Vec::new()));
        match entry {
            TomlValue::Array(arr) => {
                arr.push(TomlValue::Table(Table::new()));
                Ok(())
            }
            _ => Err(format!("key {} 已存在且不是数组 table", last)),
        }
    } else {
        match parent.get(last) {
            Some(TomlValue::Table(_)) => Ok(()),
            Some(_) => Err(format!("key {} 已存在且不是 table", last)),
            None => {
                parent.insert(last.clone(), TomlValue::Table(Table::new()));
                Ok(())
            }
        }
    }
}

fn set_key_value(root: &mut Table, path: &[String], val: TomlValue) -> Result<(), String> {
    let (last, parents) = match path.split_last() {
        Some(x) => x,
        None => return Err("empty key".to_string()),
    };
    let cur = navigate_parent_mut(root, parents)?;
    if cur.contains_key(last) {
        return Err(format!("duplicate key: {}", last));
    }
    cur.insert(last.clone(), val);
    Ok(())
}

fn parse_document(src: &str) -> Result<Table, String> {
    let mut p = TomlParser::new(src);
    let mut root = Table::new();
    let mut cur_path: Vec<String> = Vec::new();
    loop {
        p.skip_ws_comments_newlines();
        if p.peek().is_none() {
            break;
        }
        if p.peek() == Some('[') {
            let is_array = p.rest().starts_with("[[");
            p.bump();
            if is_array {
                p.bump();
            }
            let path = p.parse_key_path()?;
            p.skip_inline_ws();
            p.expect_char(']')?;
            if is_array {
                p.expect_char(']')?;
            }
            p.expect_line_end()?;
            apply_header(&mut root, &path, is_array)?;
            cur_path = path;
        } else {
            let path = p.parse_key_path()?;
            p.skip_inline_ws();
            p.expect_char('=')?;
            p.skip_inline_ws();
            let val = p.parse_value()?;
            p.expect_line_end()?;
            let mut full = cur_path.clone();
            full.extend(path);
            set_key_value(&mut root, &full, val)?;
        }
    }
    Ok(root)
}

// ---------------------------------------------------------------------------
// Paths and small formatting helpers
// ---------------------------------------------------------------------------

pub fn project_root() -> PathBuf {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    manifest
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| manifest.to_path_buf())
}

pub fn rust_bin() -> PathBuf {
    clean_path(&project_root().join("bin").join("cmux-bridge"))
}

pub fn venv_py() -> PathBuf {
    clean_path(&project_root().join(".venv").join("bin").join("python"))
}

fn home_dir() -> PathBuf {
    if let Ok(h) = std::env::var("HOME") {
        if !h.is_empty() {
            return PathBuf::from(h);
        }
    }
    unsafe {
        let pw = libc::getpwuid(libc::getuid());
        if !pw.is_null() && !(*pw).pw_dir.is_null() {
            let s = CStr::from_ptr((*pw).pw_dir).to_string_lossy().into_owned();
            if !s.is_empty() {
                return PathBuf::from(s);
            }
        }
    }
    PathBuf::from(".")
}

fn default_config() -> PathBuf {
    home_dir().join(".cc-connect").join("config.toml")
}

fn default_sessions_dir() -> PathBuf {
    home_dir().join(".cc-connect").join("sessions")
}

fn default_work_dir() -> PathBuf {
    home_dir().join("SEC")
}

/// Mimic Python `Path(...)` normalization: drop redundant separators, `.` components,
/// and trailing slashes; keep `..` components; empty path becomes `.`.
fn clean_path(raw: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    let mut had = false;
    for comp in raw.components() {
        match comp {
            Component::CurDir => {}
            Component::RootDir => {
                out.push("/");
                had = true;
            }
            Component::Prefix(p) => {
                out.push(p.as_os_str());
                had = true;
            }
            Component::ParentDir => {
                out.push("..");
                had = true;
            }
            Component::Normal(x) => {
                out.push(x);
                had = true;
            }
        }
    }
    if !had {
        PathBuf::from(".")
    } else {
        out
    }
}

fn passwd_home(user: &str) -> Option<PathBuf> {
    if user.is_empty() {
        return None;
    }
    let c = CString::new(user).ok()?;
    unsafe {
        let pw = libc::getpwnam(c.as_ptr());
        if pw.is_null() || (*pw).pw_dir.is_null() {
            return None;
        }
        let dir = CStr::from_ptr((*pw).pw_dir).to_string_lossy().into_owned();
        if dir.is_empty() {
            None
        } else {
            Some(PathBuf::from(dir))
        }
    }
}

/// Mimic `Path.expanduser()`.
fn expand_user(raw: &Path) -> PathBuf {
    let s = raw.to_string_lossy();
    if s == "~" {
        return clean_path(&home_dir());
    }
    if let Some(rest) = s.strip_prefix("~/") {
        return clean_path(&home_dir().join(rest));
    }
    if let Some(rest) = s.strip_prefix('~') {
        let (user, tail) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i + 1..]),
            None => (rest, ""),
        };
        if let Some(home) = passwd_home(user) {
            let joined = if tail.is_empty() {
                home
            } else {
                home.join(tail)
            };
            return clean_path(&joined);
        }
    }
    clean_path(raw)
}

fn path_to_string(p: &Path) -> Result<String, String> {
    p.to_str()
        .map(|s| s.to_string())
        .ok_or_else(|| format!("path is not valid UTF-8: {:?}", p))
}

/// JSON string escaping is valid TOML basic-string escaping for our values.
fn toml_str(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string())
}

fn toml_array(items: &[&str]) -> String {
    let parts: Vec<String> = items.iter().map(|i| toml_str(i)).collect();
    format!("[{}]", parts.join(", "))
}

fn py_repr_str(s: &str) -> String {
    let mut out = String::from("'");
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            _ => out.push(c),
        }
    }
    out.push('\'');
    out
}

fn py_repr_toml(v: Option<&TomlValue>) -> String {
    match v {
        None => "None".to_string(),
        Some(TomlValue::String(s)) => py_repr_str(s),
        Some(TomlValue::Bool(true)) => "True".to_string(),
        Some(TomlValue::Bool(false)) => "False".to_string(),
        Some(TomlValue::Int(i)) => i.to_string(),
        Some(TomlValue::Float(f)) => format!("{}", f),
        Some(TomlValue::Array(_)) => "[...]".to_string(),
        Some(TomlValue::Table(_)) => "{...}".to_string(),
    }
}

fn py_str_toml(v: &TomlValue) -> String {
    match v {
        TomlValue::String(s) => s.clone(),
        TomlValue::Bool(true) => "True".to_string(),
        TomlValue::Bool(false) => "False".to_string(),
        TomlValue::Int(i) => i.to_string(),
        TomlValue::Float(f) => py_float_str(*f),
        _ => String::new(),
    }
}

fn py_float_str(f: f64) -> String {
    if f.fract() == 0.0 {
        format!("{:.1}", f)
    } else {
        format!("{}", f)
    }
}

fn py_str_json(v: Option<&JsonValue>) -> String {
    match v {
        None | Some(JsonValue::Null) => String::new(),
        Some(JsonValue::String(s)) => s.clone(),
        Some(JsonValue::Bool(false)) => String::new(),
        Some(JsonValue::Bool(true)) => "True".to_string(),
        Some(JsonValue::Number(n)) => {
            if let Some(i) = n.as_i64() {
                if i == 0 {
                    String::new()
                } else {
                    n.to_string()
                }
            } else if let Some(u) = n.as_u64() {
                if u == 0 {
                    String::new()
                } else {
                    n.to_string()
                }
            } else if let Some(f) = n.as_f64() {
                if f == 0.0 {
                    String::new()
                } else {
                    py_float_str(f)
                }
            } else {
                n.to_string()
            }
        }
        _ => String::new(),
    }
}

// ---------------------------------------------------------------------------
// Config loading, capability normalization, session store
// ---------------------------------------------------------------------------

pub fn normalize_enabled(raw: &[String]) -> Result<Vec<String>, String> {
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    let mut wanted: BTreeSet<String> = BTreeSet::new();
    for r in raw {
        for part in r.split(',') {
            let name = part.trim().to_lowercase();
            if !name.is_empty() {
                wanted.insert(name);
            }
        }
    }
    let unknown: Vec<String> = wanted
        .iter()
        .filter(|n| !OPTIONAL_CAPABILITIES.iter().any(|c| c.name == n.as_str()))
        .cloned()
        .collect();
    if !unknown.is_empty() {
        let available = OPTIONAL_CAPABILITIES
            .iter()
            .map(|c| c.name)
            .collect::<Vec<_>>()
            .join(", ");
        return Err(format!(
            "unknown capability {}; available: {}",
            unknown.join(", "),
            available
        ));
    }
    Ok(OPTIONAL_CAPABILITIES
        .iter()
        .filter(|c| wanted.contains(c.name))
        .map(|c| c.name.to_string())
        .collect())
}

fn load_current(path: &Path) -> Result<Table, String> {
    let text =
        fs::read_to_string(path).map_err(|e| format!("cannot read {}: {}", path.display(), e))?;
    parse_document(&text).map_err(|e| format!("current config is not valid TOML: {}", e))
}

/// Emulate Python `str(value or "")` for scalar TOML values. Non-empty arrays
/// and tables are refused instead of stringifying them into a config value.
fn py_or_empty_str(v: &TomlValue) -> Result<String, String> {
    match v {
        TomlValue::String(s) => Ok(s.clone()),
        TomlValue::Bool(false) => Ok(String::new()),
        TomlValue::Bool(true) => Ok("True".to_string()),
        TomlValue::Int(0) => Ok(String::new()),
        TomlValue::Int(i) => Ok(i.to_string()),
        TomlValue::Float(f) if *f == 0.0 => Ok(String::new()),
        TomlValue::Float(f) => Ok(py_float_str(*f)),
        TomlValue::Array(a) if a.is_empty() => Ok(String::new()),
        TomlValue::Table(t) if t.is_empty() => Ok(String::new()),
        _ => Err("expected a string".to_string()),
    }
}

fn string_field(opts: &Table, key: &str) -> Result<String, String> {
    match opts.get(key) {
        None => Ok(String::new()),
        Some(v) => py_or_empty_str(v).map_err(|e| format!("feishu {} {}", key, e)),
    }
}

fn user_ids_from_store(sessions_dir: &Path, project: &str) -> Result<(String, String), String> {
    let no_store = || {
        format!(
            "no session store {project}_*.json in {}",
            sessions_dir.display()
        )
    };
    let rd = match fs::read_dir(sessions_dir) {
        Ok(rd) => rd,
        Err(_) => return Err(no_store()),
    };
    let prefix = format!("{}_", project);
    let mut files: Vec<PathBuf> = Vec::new();
    for entry in rd {
        let entry = match entry {
            Ok(e) => e,
            Err(_) => return Err(no_store()),
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(rest) = name.strip_prefix(prefix.as_str()) {
            if rest.ends_with(".json")
                && !name.ends_with("-task-status.json")
                && !name.ends_with("-replay-claims.json")
            {
                files.push(entry.path());
            }
        }
    }
    files.sort();
    if files.is_empty() {
        return Err(no_store());
    }
    let mut found: BTreeSet<(String, String)> = BTreeSet::new();
    for f in files {
        let text =
            fs::read_to_string(&f).map_err(|e| format!("cannot read {}: {}", f.display(), e))?;
        let data: JsonValue = serde_json::from_str(&text)
            .map_err(|e| format!("cannot read {}: {}", f.display(), e))?;
        let obj = data.as_object().ok_or_else(|| {
            format!(
                "cannot read {}: session store is not a JSON object",
                f.display()
            )
        })?;
        let user_meta = match obj.get("user_meta") {
            None | Some(JsonValue::Null) => None,
            Some(JsonValue::Object(m)) if m.is_empty() => None,
            Some(JsonValue::Object(m)) => Some(m),
            Some(_) => {
                return Err(format!(
                    "cannot read {}: user_meta is not an object",
                    f.display()
                ))
            }
        };
        let Some(meta_map) = user_meta else { continue };
        for (key, meta) in meta_map {
            if !key.starts_with("feishu:") {
                continue;
            }
            let Some(meta_obj) = meta.as_object() else {
                continue;
            };
            let uid = py_str_json(meta_obj.get("user_name"));
            let chat = py_str_json(meta_obj.get("chat_name"));
            if uid.starts_with("ou_") {
                found.insert((uid, chat));
            }
        }
    }
    if found.is_empty() {
        return Err(
            "no feishu open_id (ou_...) in session store — send a message to the bot once first"
                .to_string(),
        );
    }
    let unique_users: BTreeSet<&str> = found.iter().map(|(u, _)| u.as_str()).collect();
    if unique_users.len() > 1 {
        return Err(format!(
            "session store has {} feishu users; refusing to pick one",
            found.len()
        ));
    }
    Ok(found.into_iter().next().unwrap())
}

// ---------------------------------------------------------------------------
// build_config
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct BuildInfo {
    pub open_id: String,
    pub chat_id: String,
    pub spawn_cwd: String,
    pub capabilities: Vec<String>,
}

fn table_array<'a>(root: &'a Table, key: &str, what: &str) -> Result<Vec<&'a Table>, String> {
    match root.get(key) {
        None => Ok(Vec::new()),
        Some(TomlValue::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for v in items {
                match v {
                    TomlValue::Table(t) => out.push(t),
                    _ => return Err(format!("config 中 {} 元素不是 table", what)),
                }
            }
            Ok(out)
        }
        Some(_) => Err(format!("config 中 {} 不是数组", what)),
    }
}

pub fn build_config(
    config_path: &Path,
    sessions_dir: &Path,
    project: &str,
    work_dir: &Path,
    runtime: &str,
    spawn_cwd: Option<&Path>,
    enabled_capabilities: &[String],
) -> Result<(String, BuildInfo), String> {
    if runtime != "rust" && runtime != "python" {
        return Err(format!(
            "unknown runtime {:?}; expected rust or python",
            runtime
        ));
    }
    let config_path = clean_path(config_path);
    let sessions_dir = clean_path(sessions_dir);
    let work_dir = clean_path(work_dir);
    let enabled = normalize_enabled(enabled_capabilities)?;

    let mut keep: BTreeSet<String> = BASE_COMMANDS.iter().map(|s| s.to_string()).collect();
    for cap_name in &enabled {
        let cap = OPTIONAL_CAPABILITIES
            .iter()
            .find(|c| c.name == cap_name)
            .expect("normalized capability exists");
        for c in cap.commands {
            keep.insert((*c).to_string());
        }
    }
    let disabled: Vec<&str> = ALL_BUILTINS
        .iter()
        .copied()
        .filter(|c| !keep.contains(*c))
        .collect();

    let root = load_current(&config_path)?;
    let projects = table_array(&root, "projects", "projects")?;
    if projects.len() != 1 {
        return Err(format!(
            "config has {} [[projects]]; this script only rewrites a single-project file",
            projects.len()
        ));
    }
    let proj = projects[0];
    let name_ok = matches!(proj.get("name"), Some(TomlValue::String(s)) if s == project);
    if !name_ok {
        return Err(format!(
            "project name is {}, expected {}",
            py_repr_toml(proj.get("name")),
            py_repr_str(project)
        ));
    }

    let platforms = table_array(proj, "platforms", "projects.platforms")?;
    let mut feishu_opts: Option<&Table> = None;
    for plat in platforms {
        if let Some(TomlValue::String(t)) = plat.get("type") {
            if t == "feishu" {
                feishu_opts = match plat.get("options") {
                    None => None,
                    Some(TomlValue::Table(t)) if t.is_empty() => None,
                    Some(TomlValue::Table(t)) => Some(t),
                    Some(_) => return Err("config 中 feishu options 不是 table".to_string()),
                };
                break;
            }
        }
    }
    let Some(opts) = feishu_opts else {
        return Err("no feishu platform in project".to_string());
    };
    let app_id = string_field(opts, "app_id")?;
    let app_secret = string_field(opts, "app_secret")?;
    if app_id.is_empty() || app_secret.is_empty() {
        return Err("feishu app_id/app_secret missing".to_string());
    }
    let allowed = ["app_id", "app_secret", "allow_from", "allow_chat"];
    let extra: Vec<&String> = opts
        .keys()
        .filter(|k| !allowed.contains(&k.as_str()))
        .collect();
    if !extra.is_empty() {
        let list = extra
            .iter()
            .map(|k| py_repr_str(k))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(format!(
            "unexpected feishu options [{}]; merge them by hand",
            list
        ));
    }

    let (open_id, chat_id) = user_ids_from_store(&sessions_dir, project)?;

    let lang = match root.get("language") {
        None => "zh".to_string(),
        Some(TomlValue::String(s)) if !s.is_empty() => s.clone(),
        Some(TomlValue::String(_)) => "zh".to_string(),
        Some(_) => return Err("config 中 language 不是字符串".to_string()),
    };
    let log_level = match root.get("log") {
        None => "info".to_string(),
        Some(v) => match v {
            TomlValue::Table(t) => match t.get("level") {
                None => "info".to_string(),
                Some(TomlValue::String(s)) if !s.is_empty() => s.clone(),
                Some(TomlValue::String(_)) => "info".to_string(),
                Some(_) => return Err("config 中 log.level 不是字符串".to_string()),
            },
            _ => return Err("config 中 log 不是 table".to_string()),
        },
    };

    let spawn_cwd_path: PathBuf = match spawn_cwd {
        Some(p) => expand_user(p),
        None => {
            let default_spawn = clean_path(&work_dir.join("chat"));
            if default_spawn.is_dir() {
                default_spawn
            } else {
                work_dir.clone()
            }
        }
    };
    if !spawn_cwd_path.is_absolute() || !spawn_cwd_path.is_dir() {
        return Err(format!(
            "spawn cwd must be an existing absolute directory: {}",
            spawn_cwd_path.display()
        ));
    }

    let root_dir = project_root();
    let root_str = path_to_string(&root_dir)?;
    let rust_bin_str = path_to_string(&rust_bin())?;
    let venv_py_str = path_to_string(&venv_py())?;
    let work_dir_str = path_to_string(&work_dir)?;
    let spawn_cwd_str = path_to_string(&spawn_cwd_path)?;
    let (cmd_str, args_line) = if runtime == "rust" {
        (rust_bin_str, "args = []".to_string())
    } else {
        (
            venv_py_str,
            "args = [\"-m\", \"cmux_bridge.acp_server\"]".to_string(),
        )
    };

    let caps_header = if enabled.is_empty() {
        "none (all default-off)".to_string()
    } else {
        enabled.join(", ")
    };

    let mut lines: Vec<String> = vec![
        "# cc-connect configuration — project sec drives existing cmux Claude Code sessions"
            .to_string(),
        "# via cmux-bridge (ACP), and starts a new Claude Code session in cmux on /new."
            .to_string(),
        format!("# optional capabilities enabled: {}", caps_header),
        "# Generated by cmux-bridge/scripts/enable_production.py; the previous file is kept as"
            .to_string(),
        "# config.toml.bak-<timestamp> next to this one.".to_string(),
        String::new(),
        format!("language = {}", toml_str(&lang)),
        String::new(),
        "[log]".to_string(),
        format!("level = {}", toml_str(&log_level)),
        String::new(),
        "# /read 是 cmux-bridge 的读取命令（读 transcript 摘要，不发给 Claude）。".to_string(),
        "# 注册成自定义命令后，cc-connect 不会先回一句“不是 cc-connect 命令，已转发给 Agent 处理”。"
            .to_string(),
        "[[commands]]".to_string(),
        "name = \"read\"".to_string(),
        "description = \"看这个会话最近的几条对话\"".to_string(),
        "prompt = \"/read {{args}}\"".to_string(),
        String::new(),
        "# /reload 是 cmux-bridge 的热重载命令（不发给 Claude）。".to_string(),
        "[[commands]]".to_string(),
        "name = \"reload\"".to_string(),
        "description = \"重载桥配置或新版本（下一条消息生效）\"".to_string(),
        "prompt = \"/reload {{args}}\"".to_string(),
        String::new(),
    ];
    if runtime == "rust" {
        lines.extend([
            "# /cmux 列出全部会话并接管 cc-connect 1.5.8+ 未跟踪的会话（不发给 Claude）。"
                .to_string(),
            "[[commands]]".to_string(),
            "name = \"cmux\"".to_string(),
            "description = \"列出全部 cmux 会话并接管未跟踪的会话\"".to_string(),
            "prompt = \"/cmux {{args}}\"".to_string(),
            String::new(),
        ]);
    }
    lines.extend([
        "[[projects]]".to_string(),
        format!("name = {}", toml_str(project)),
        "inject_sender = false".to_string(),
        format!("disabled_commands = {}", toml_array(&disabled)),
        String::new(),
        "[projects.agent]".to_string(),
        "type = \"acp\"".to_string(),
        String::new(),
        "[projects.agent.options]".to_string(),
        format!("cmd = {}", toml_str(&cmd_str)),
        args_line,
        format!("work_dir = {}", toml_str(&work_dir_str)),
        String::new(),
        "[projects.agent.options.env]".to_string(),
        format!("CMUX_BRIDGE_SPAWN_CWD = {}", toml_str(&spawn_cwd_str)),
    ]);
    if runtime != "rust" {
        lines.push(format!("PYTHONPATH = {}", toml_str(&root_str)));
    }
    lines.push(String::new());
    lines.extend([
        "[projects.history_bootstrap]".to_string(),
        "enabled = false".to_string(),
        String::new(),
        "[[projects.platforms]]".to_string(),
        "type = \"feishu\"".to_string(),
        String::new(),
        "[projects.platforms.options]".to_string(),
        format!("app_id = {}", toml_str(&app_id)),
        format!("app_secret = {}", toml_str(&app_secret)),
        format!("allow_from = {}", toml_str(&open_id)),
    ]);
    if chat_id.starts_with("oc_") {
        lines.push(format!("allow_chat = {}", toml_str(&chat_id)));
    }
    lines.push(String::new());
    let text = lines.join("\n");
    let info = BuildInfo {
        open_id,
        chat_id,
        spawn_cwd: spawn_cwd_str,
        capabilities: enabled,
    };
    Ok((text, info))
}

pub fn mask(text: &str) -> String {
    text.lines()
        .map(|line| {
            if line.trim().starts_with("app_secret") {
                "app_secret = \"***MASKED***\"".to_string()
            } else {
                line.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

// ---------------------------------------------------------------------------
// check_wired
// ---------------------------------------------------------------------------

pub fn check_wired(config_path: &Path, project: &str) -> Result<String, String> {
    let config_path = clean_path(config_path);
    let root = load_current(&config_path)?;
    let projects = table_array(&root, "projects", "projects")?;
    let proj = projects
        .iter()
        .find(|p| matches!(p.get("name"), Some(TomlValue::String(s)) if s == project));
    let Some(proj) = proj else {
        return Ok(format!("找不到 project {}", py_repr_str(project)));
    };
    let empty = Table::new();
    let agent: &Table = match proj.get("agent") {
        None => &empty,
        Some(TomlValue::Table(t)) => t,
        Some(_) => return Err("config 中 projects.agent 不是 table".to_string()),
    };
    let opts: &Table = match agent.get("options") {
        None => &empty,
        Some(TomlValue::Table(t)) => t,
        Some(_) => return Err("config 中 projects.agent.options 不是 table".to_string()),
    };
    let cmd = match opts.get("cmd") {
        None => String::new(),
        Some(v) => py_str_toml(v),
    };
    let args = match opts.get("args") {
        None => String::new(),
        Some(TomlValue::Array(items)) => {
            items.iter().map(py_str_toml).collect::<Vec<_>>().join(" ")
        }
        Some(_) => return Err("config 中 projects.agent.options.args 不是数组".to_string()),
    };
    let mut disabled: BTreeSet<String> = BTreeSet::new();
    match proj.get("disabled_commands") {
        None => {}
        Some(TomlValue::Array(items)) => {
            for item in items {
                disabled.insert(py_str_toml(item));
            }
        }
        Some(_) => return Err("config 中 disabled_commands 不是数组".to_string()),
    }
    let enabled_opts: Vec<&str> = OPTIONAL_CAPABILITIES
        .iter()
        .filter(|c| {
            !c.commands.is_empty()
                && c.commands
                    .iter()
                    .all(|cmd_name| !disabled.contains(*cmd_name))
        })
        .map(|c| c.name)
        .collect();
    let caps = if enabled_opts.is_empty() {
        "；可选能力均未开启".to_string()
    } else {
        format!("；可选能力已开启：{}", enabled_opts.join(", "))
    };
    let agent_type = match agent.get("type") {
        Some(TomlValue::String(s)) => s.clone(),
        _ => String::new(),
    };
    let rust_bin_str = path_to_string(&rust_bin())?;
    if agent_type == "acp"
        && (cmd == rust_bin_str
            || (!cmd.is_empty()
                && Path::new(&cmd)
                    .file_name()
                    .map(|n| n == "cmux-bridge")
                    .unwrap_or(false)))
    {
        return Ok(format!(
            "已指向 cmux-bridge（Rust 二进制，agent=acp，cmd={}）{}",
            cmd, caps
        ));
    }
    if agent_type == "acp" && args.contains("cmux_bridge.acp_server") {
        return Ok(format!(
            "已指向 cmux-bridge（Python 版，agent=acp，cmd={}）{}",
            cmd, caps
        ));
    }
    let agent_type_repr = py_repr_toml(agent.get("type"));
    Ok(format!(
        "还没有指向 cmux-bridge（现在是 agent={}）→ 运行 --apply{}",
        agent_type_repr, caps
    ))
}

/// Warning lines for configs generated by an older baseline: list any known
/// builtin that is neither a base command, an optional-capability command nor
/// disabled, and whether the /cmux custom command is registered.
pub fn wired_warnings(config_path: &Path, project: &str) -> Vec<String> {
    let mut warnings = Vec::new();
    let Ok(root) = load_current(&clean_path(config_path)) else {
        return warnings;
    };
    let Ok(projects) = table_array(&root, "projects", "projects") else {
        return warnings;
    };
    let Some(proj) = projects
        .iter()
        .find(|p| matches!(p.get("name"), Some(TomlValue::String(s)) if s == project))
    else {
        return warnings;
    };
    let mut disabled: BTreeSet<String> = BTreeSet::new();
    match proj.get("disabled_commands") {
        None => {}
        Some(TomlValue::Array(items)) => {
            for item in items {
                disabled.insert(py_str_toml(item));
            }
        }
        Some(_) => return warnings,
    }
    let mut optional_cmds: BTreeSet<&str> = BTreeSet::new();
    for cap in OPTIONAL_CAPABILITIES {
        for c in cap.commands {
            optional_cmds.insert(*c);
        }
    }
    let unowned: Vec<&str> = ALL_BUILTINS
        .iter()
        .copied()
        .filter(|c| {
            !BASE_COMMANDS.contains(c) && !optional_cmds.contains(c) && !disabled.contains(*c)
        })
        .collect();
    if !unowned.is_empty() {
        warnings.push(format!(
            "未禁用/未归类的新内置命令：{}（建议重新运行 install --apply 并重启 cc-connect）",
            unowned.join(", ")
        ));
    }
    let is_python = match proj.get("agent") {
        Some(TomlValue::Table(agent)) => match agent.get("options") {
            Some(TomlValue::Table(opts)) => match opts.get("args") {
                Some(TomlValue::Array(items)) => items
                    .iter()
                    .any(|v| matches!(v, TomlValue::String(s) if s == "cmux_bridge.acp_server")),
                _ => false,
            },
            _ => false,
        },
        _ => false,
    };
    let has_cmux = table_array(&root, "commands", "commands")
        .map(|cmds| {
            cmds.iter()
                .any(|c| matches!(c.get("name"), Some(TomlValue::String(s)) if s == "cmux"))
        })
        .unwrap_or(false);
    if !has_cmux && !is_python {
        warnings.push(
            "缺少自定义命令注册：cmux（/cmux 仍可用，但 cc-connect 会先提示“不是 cc-connect 命令”；重新运行 install --apply 可补上）"
                .to_string(),
        );
    }
    warnings
}

// ---------------------------------------------------------------------------
// preflight
// ---------------------------------------------------------------------------

#[derive(Debug)]
enum RunErr {
    Timeout,
    Io(String),
}

fn run_capture(
    argv: &[String],
    cwd: &Path,
    envs: &[(String, String)],
    input: &str,
    timeout_secs: u64,
) -> Result<(String, String), RunErr> {
    use std::io::Write;
    if argv.is_empty() {
        return Err(RunErr::Io("empty argv".to_string()));
    }
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..]);
    cmd.current_dir(cwd);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| RunErr::Io(e.to_string()))?;
    let pid = child.id();
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| RunErr::Io("stdin pipe unavailable".to_string()))?;
    let bytes = input.as_bytes().to_vec();
    let writer = thread::spawn(move || {
        let _ = stdin.write_all(&bytes);
    });
    let (tx, rx) = mpsc::channel();
    let waiter = thread::spawn(move || {
        let res = child.wait_with_output();
        let _ = tx.send(res);
    });
    let outcome = match rx.recv_timeout(Duration::from_secs(timeout_secs)) {
        Ok(Ok(out)) => Ok(out),
        Ok(Err(e)) => Err(RunErr::Io(e.to_string())),
        Err(mpsc::RecvTimeoutError::Timeout) => {
            unsafe {
                libc::kill(pid as libc::pid_t, libc::SIGKILL);
            }
            let _ = rx.recv();
            Err(RunErr::Timeout)
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            Err(RunErr::Io("waiter channel closed".to_string()))
        }
    };
    let _ = writer.join();
    let _ = waiter.join();
    let out = outcome?;
    Ok((
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    ))
}

fn response_id_key(v: &JsonValue) -> String {
    serde_json::to_string(v).unwrap_or_default()
}

fn preflight_with(runtime: &str, root: &Path) -> Result<String, String> {
    if runtime != "rust" && runtime != "python" {
        return Err(format!(
            "unknown runtime {:?}; expected rust or python",
            runtime
        ));
    }
    let root = clean_path(root);
    let root_str = path_to_string(&root)?;
    let rust_bin_path = clean_path(&root.join("bin").join("cmux-bridge"));
    let venv_py_path = clean_path(&root.join(".venv").join("bin").join("python"));
    let mut envs: Vec<(String, String)> = Vec::new();
    let (cmd, label): (Vec<String>, &str) = if runtime == "rust" {
        let exists = fs::metadata(&rust_bin_path).is_ok();
        let executable = fs::metadata(&rust_bin_path)
            .map(|m| m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false);
        if !exists || !executable {
            return Err(format!(
                "missing Rust binary {} (build with: cargo build --release --manifest-path {}/rust/Cargo.toml && cp {}/rust/target/release/cmux-bridge {})",
                rust_bin_path.display(),
                root_str,
                root_str,
                rust_bin_path.display()
            ));
        }
        (vec![path_to_string(&rust_bin_path)?], "Rust 二进制")
    } else {
        if fs::metadata(&venv_py_path).is_err() {
            return Err(format!(
                "missing venv python {} (run `uv sync` in {})",
                venv_py_path.display(),
                root_str
            ));
        }
        envs.push(("PYTHONPATH".to_string(), root_str.clone()));
        (
            vec![
                path_to_string(&venv_py_path)?,
                "-m".to_string(),
                "cmux_bridge.acp_server".to_string(),
            ],
            "Python",
        )
    };
    let init = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": 1,
            "clientInfo": {"name": "preflight", "version": "0"}
        }
    });
    let lst = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "session/list",
        "params": {}
    });
    let payload = format!(
        "{}\n{}\n",
        serde_json::to_string(&init).unwrap_or_default(),
        serde_json::to_string(&lst).unwrap_or_default()
    );
    let (stdout, stderr) = match run_capture(&cmd, &root, &envs, &payload, 30) {
        Ok(x) => x,
        Err(RunErr::Timeout) => return Err("preflight timed out after 30s".to_string()),
        Err(RunErr::Io(e)) => return Err(format!("preflight failed to start {}: {}", cmd[0], e)),
    };
    let mut responses: BTreeMap<String, JsonValue> = BTreeMap::new();
    for line in stdout.lines() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<JsonValue>(t) else {
            continue;
        };
        if let Some(obj) = msg.as_object() {
            if let Some(id) = obj.get("id") {
                responses.insert(response_id_key(id), msg);
            }
        }
    }
    let init_failed = || {
        format!(
            "initialize failed: stdout={:?} stderr={:?}",
            truncate_chars(&stdout, 300),
            truncate_chars(&stderr, 300)
        )
    };
    let Some(r1) = responses.get("1") else {
        return Err(init_failed());
    };
    let Some(result1) = r1.get("result") else {
        return Err(init_failed());
    };
    let caps = match result1.get("agentCapabilities") {
        None => &JsonValue::Null,
        Some(v) => v,
    };
    let caps_obj = caps.as_object();
    let sc = caps_obj
        .and_then(|c| c.get("sessionCapabilities"))
        .and_then(|v| v.as_object());
    let has_caps = sc
        .map(|s| s.contains_key("list") && s.contains_key("resume"))
        .unwrap_or(false);
    if !has_caps {
        let caps_display = match caps {
            JsonValue::Null => "{}".to_string(),
            other => serde_json::to_string(other).unwrap_or_else(|_| "{}".to_string()),
        };
        return Err(format!(
            "bridge did not advertise list/resume capabilities: {}",
            caps_display
        ));
    }
    let Some(r2) = responses.get("2") else {
        return Err("session/list failed: no response".to_string());
    };
    let Some(result2) = r2.get("result") else {
        let detail = match r2.get("error") {
            Some(e) => e.to_string(),
            None => "no response".to_string(),
        };
        return Err(format!("session/list failed: {}", detail));
    };
    let n = match result2.get("sessions") {
        None => 0,
        Some(JsonValue::Array(a)) => a.len(),
        Some(_) => return Err("session/list returned invalid sessions".to_string()),
    };
    Ok(format!(
        "preflight 通过（{}）：initialize + session/list → 现在有 {} 个可接管的 cmux 会话",
        label, n
    ))
}

fn truncate_chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

pub fn preflight(runtime: &str) -> Result<String, String> {
    preflight_with(runtime, &project_root())
}

// ---------------------------------------------------------------------------
// apply (backup + atomic replace)
// ---------------------------------------------------------------------------

pub fn now_stamp() -> String {
    unsafe {
        let t = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        let r = libc::localtime_r(&t, &mut tm);
        if r.is_null() {
            return format!("{:010}", if t > 0 { t } else { 0 });
        }
        format!(
            "{:04}{:02}{:02}-{:02}{:02}{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec
        )
    }
}

pub fn backup_and_replace(config_path: &Path, text: &str, stamp: &str) -> Result<PathBuf, String> {
    use std::io::Write;
    let config_path = clean_path(config_path);
    let meta = fs::metadata(&config_path)
        .map_err(|e| format!("cannot stat {}: {}", config_path.display(), e))?;
    let mode = meta.permissions().mode() & 0o777;
    let fname = config_path
        .file_name()
        .ok_or_else(|| format!("config path has no file name: {}", config_path.display()))?;
    let mut backup_name = fname.to_os_string();
    backup_name.push(format!(".bak-{}", stamp));
    let backup = config_path.with_file_name(backup_name);
    fs::copy(&config_path, &backup).map_err(|e| {
        format!(
            "cannot copy {} to {}: {}",
            config_path.display(),
            backup.display(),
            e
        )
    })?;
    fs::set_permissions(&backup, fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("cannot chmod {}: {}", backup.display(), e))?;

    let parent = config_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut tmp_path: Option<PathBuf> = None;
    let mut tmp_file = None;
    for attempt in 0..100u32 {
        let cand = parent.join(format!(".config.{}.{}.tmp", std::process::id(), attempt));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&cand)
        {
            Ok(f) => {
                tmp_path = Some(cand);
                tmp_file = Some(f);
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(format!(
                    "cannot create temporary file in {}: {}",
                    parent.display(),
                    e
                ))
            }
        }
    }
    let tmp_path = match tmp_path {
        Some(p) => p,
        None => {
            return Err(format!(
                "cannot create unique temporary file in {}",
                parent.display()
            ))
        }
    };
    let mut tmp_file = tmp_file.expect("tmp file exists with tmp path");
    let result: Result<(), String> = (|| {
        tmp_file
            .write_all(text.as_bytes())
            .map_err(|e| format!("cannot write {}: {}", tmp_path.display(), e))?;
        tmp_file
            .sync_all()
            .map_err(|e| format!("cannot sync {}: {}", tmp_path.display(), e))?;
        let want_mode = if mode == 0 { 0o600 } else { mode };
        fs::set_permissions(&tmp_path, fs::Permissions::from_mode(want_mode))
            .map_err(|e| format!("cannot chmod {}: {}", tmp_path.display(), e))?;
        fs::rename(&tmp_path, &config_path)
            .map_err(|e| format!("cannot replace {}: {}", config_path.display(), e))?;
        Ok(())
    })();
    drop(tmp_file);
    if let Err(e) = result {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }
    Ok(backup)
}

// ---------------------------------------------------------------------------
// CLI
// ---------------------------------------------------------------------------

fn usage_error(msg: &str) -> i32 {
    eprintln!("error: {}", msg);
    2
}

fn split_flag(arg: &str) -> (&str, Option<&str>) {
    if arg.starts_with("--") {
        if let Some((name, val)) = arg.split_once('=') {
            return (name, Some(val));
        }
    }
    (arg, None)
}

fn next_value(
    args: &[String],
    i: &mut usize,
    inline: Option<&str>,
    flag: &str,
) -> Result<String, String> {
    if let Some(v) = inline {
        return Ok(v.to_string());
    }
    *i += 1;
    if *i >= args.len() {
        return Err(format!("{} requires a value", flag));
    }
    // Match argparse: an option-looking token is not consumed as a value.
    if args[*i].starts_with('-') && args[*i].len() > 1 {
        return Err(format!("{} requires a value", flag));
    }
    Ok(args[*i].clone())
}

fn capabilities_lines() -> Vec<String> {
    OPTIONAL_CAPABILITIES
        .iter()
        .map(|c| {
            format!(
                "{:<10} {}  [commands: {}]",
                c.name,
                c.summary,
                c.commands.join(", ")
            )
        })
        .collect()
}

pub fn cli_check(args: &[String]) -> i32 {
    let mut config = default_config();
    let mut project = "sec".to_string();
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg == "-h" || arg == "--help" {
            println!("usage: cmux-bridge check [--config PATH] [--project NAME]");
            println!("  report whether the cc-connect config is wired to cmux-bridge (no secrets)");
            return 0;
        }
        let (flag, inline) = split_flag(arg);
        match flag {
            "--config" => match next_value(args, &mut i, inline, flag) {
                Ok(v) => config = expand_user(Path::new(&v)),
                Err(e) => return usage_error(&e),
            },
            "--project" => match next_value(args, &mut i, inline, flag) {
                Ok(v) => project = v,
                Err(e) => return usage_error(&e),
            },
            _ => return usage_error(&format!("unrecognized argument: {}", arg)),
        }
        i += 1;
    }
    match check_wired(&config, &project) {
        Ok(line) => {
            println!("{}", line);
            for w in wired_warnings(&config, &project) {
                println!("⚠️ {}", w);
            }
            0
        }
        Err(e) => {
            eprintln!("REFUSED: {}", e);
            1
        }
    }
}

pub fn cli_preflight(args: &[String]) -> i32 {
    let mut runtime = "rust".to_string();
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg == "-h" || arg == "--help" {
            println!("usage: cmux-bridge preflight [--runtime rust|python]");
            println!(
                "  handshake initialize + session/list against the bridge (no prompt is sent)"
            );
            return 0;
        }
        let (flag, inline) = split_flag(arg);
        match flag {
            "--runtime" => match next_value(args, &mut i, inline, flag) {
                Ok(v) => {
                    if v != "rust" && v != "python" {
                        return usage_error(&format!(
                            "invalid --runtime {:?}: expected rust or python",
                            v
                        ));
                    }
                    runtime = v;
                }
                Err(e) => return usage_error(&e),
            },
            _ => return usage_error(&format!("unrecognized argument: {}", arg)),
        }
        i += 1;
    }
    match preflight(&runtime) {
        Ok(line) => {
            println!("{}", line);
            0
        }
        Err(e) => {
            eprintln!("REFUSED: {}", e);
            1
        }
    }
}

pub fn cli_install(args: &[String]) -> i32 {
    let mut config = default_config();
    let mut sessions = default_sessions_dir();
    let mut project = "sec".to_string();
    let mut work_dir = default_work_dir();
    let mut spawn_cwd_raw: Option<String> = None;
    let mut runtime = "rust".to_string();
    let mut enables: Vec<String> = Vec::new();
    let mut list_caps = false;
    let mut check_only = false;
    let mut apply = false;
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg == "-h" || arg == "--help" {
            println!("usage: cmux-bridge install [options]   (alias: enable)");
            println!("  preview a masked cc-connect config and run a handshake preflight;");
            println!("  with --apply back up the current config and replace it atomically");
            println!("  --config PATH          config file (default: ~/.cc-connect/config.toml)");
            println!("  --sessions-dir PATH    cc-connect session store dir (default: ~/.cc-connect/sessions)");
            println!("  --project NAME         project name (default: sec)");
            println!("  --work-dir PATH        work_dir for the project (default: ~/SEC)");
            println!("  --spawn-cwd PATH       CMUX_BRIDGE_SPAWN_CWD (default: <work-dir>/chat if it exists)");
            println!(
                "  --runtime rust|python  which bridge runtime the project runs (default: rust)"
            );
            println!("  --enable CAPABILITY    enable optional capability (repeatable or comma-separated):");
            for cap in OPTIONAL_CAPABILITIES {
                println!("      {:<10} {}", cap.name, cap.summary);
            }
            println!("  --list-capabilities    list default-off optional capabilities and exit");
            println!("  --check                only report whether the config is already wired (same as `check`)");
            println!(
                "  --apply                back up and write the new config (default: dry run)"
            );
            return 0;
        }
        let (flag, inline) = split_flag(arg);
        match flag {
            "--config" => match next_value(args, &mut i, inline, flag) {
                Ok(v) => config = expand_user(Path::new(&v)),
                Err(e) => return usage_error(&e),
            },
            "--sessions-dir" => match next_value(args, &mut i, inline, flag) {
                Ok(v) => sessions = expand_user(Path::new(&v)),
                Err(e) => return usage_error(&e),
            },
            "--project" => match next_value(args, &mut i, inline, flag) {
                Ok(v) => project = v,
                Err(e) => return usage_error(&e),
            },
            "--work-dir" => match next_value(args, &mut i, inline, flag) {
                Ok(v) => work_dir = expand_user(Path::new(&v)),
                Err(e) => return usage_error(&e),
            },
            "--spawn-cwd" => match next_value(args, &mut i, inline, flag) {
                Ok(v) => spawn_cwd_raw = Some(v),
                Err(e) => return usage_error(&e),
            },
            "--runtime" => match next_value(args, &mut i, inline, flag) {
                Ok(v) => {
                    if v != "rust" && v != "python" {
                        return usage_error(&format!(
                            "invalid --runtime {:?}: expected rust or python",
                            v
                        ));
                    }
                    runtime = v;
                }
                Err(e) => return usage_error(&e),
            },
            "--enable" => match next_value(args, &mut i, inline, flag) {
                Ok(v) => enables.push(v),
                Err(e) => return usage_error(&e),
            },
            "--list-capabilities" => {
                if inline.is_some() {
                    return usage_error("--list-capabilities takes no value");
                }
                list_caps = true;
            }
            "--check" => {
                if inline.is_some() {
                    return usage_error("--check takes no value");
                }
                check_only = true;
            }
            "--apply" => {
                if inline.is_some() {
                    return usage_error("--apply takes no value");
                }
                apply = true;
            }
            _ => return usage_error(&format!("unrecognized argument: {}", arg)),
        }
        i += 1;
    }
    if list_caps {
        for line in capabilities_lines() {
            println!("{}", line);
        }
        return 0;
    }
    if check_only {
        return match check_wired(&config, &project) {
            Ok(line) => {
                println!("{}", line);
                for w in wired_warnings(&config, &project) {
                    println!("⚠️ {}", w);
                }
                0
            }
            Err(e) => {
                eprintln!("REFUSED: {}", e);
                1
            }
        };
    }
    let spawn_cwd = match spawn_cwd_raw.as_deref() {
        Some("") | None => None,
        Some(raw) => Some(expand_user(Path::new(raw))),
    };
    let (text, info) = match build_config(
        &config,
        &sessions,
        &project,
        &work_dir,
        &runtime,
        spawn_cwd.as_deref(),
        &enables,
    ) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("REFUSED: {}", e);
            return 1;
        }
    };
    println!("{}", mask(&text));
    let chat = if info.chat_id.is_empty() {
        "-".to_string()
    } else {
        info.chat_id.clone()
    };
    println!("# feishu allow_from = {} (chat {})", info.open_id, chat);
    println!(
        "# /new spawns Claude Code via cmux new-workspace in {}",
        info.spawn_cwd
    );
    let caps_display = if info.capabilities.is_empty() {
        "none".to_string()
    } else {
        info.capabilities.join(", ")
    };
    println!("# optional capabilities: {}", caps_display);
    match preflight(&runtime) {
        Ok(line) => println!("# {}", line),
        Err(e) => {
            eprintln!("REFUSED: {}", e);
            return 1;
        }
    }
    if !apply {
        eprintln!("# 这是预览：没有改动任何文件。要让配置生效，运行：");
        eprintln!("#   cmux-bridge install --apply");
        eprintln!("# 然后启动 cc-connect，在飞书发 /list。");
        return 0;
    }
    let stamp = now_stamp();
    let backup = match backup_and_replace(&config, &text, &stamp) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("error: {}", e);
            return 1;
        }
    };
    eprintln!("# 已写入 {}", config.display());
    eprintln!("# 旧配置备份在 {}", backup.display());
    if info.capabilities.is_empty() {
        eprintln!("# 可选能力：均未开启（默认）");
    } else {
        eprintln!("# 可选能力：{}", info.capabilities.join(", "));
    }
    eprintln!(
        "# 下一步：启动 cc-connect，然后在飞书发 /list；第一次用先 /switch <编号> 再发消息。"
    );
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::temp_dir;

    // ------------------------------------------------------------------
    // Test helpers
    // ------------------------------------------------------------------

    const BASE_CONFIG: &str = r#"language = "zh"

[log]
level = "info"

[[projects]]
name = "sec"
disabled_commands = []

[projects.agent]
type = "acp"

[projects.agent.options]
cmd = "/old/path"
args = []

[[projects.platforms]]
type = "feishu"

[projects.platforms.options]
app_id = "cli_test"
app_secret = "s3cr3t"
allow_from = "ou_old"
"#;

    fn store_json(uid: &str, chat: &str) -> String {
        format!(
            "{{\"user_meta\": {{\"feishu:u1\": {{\"user_name\": \"{}\", \"chat_name\": \"{}\"}}}}}}",
            uid, chat
        )
    }

    struct Fixture {
        dir: PathBuf,
        config: PathBuf,
        sessions: PathBuf,
        work: PathBuf,
    }

    impl Fixture {
        fn new() -> Fixture {
            let dir = temp_dir("prov-");
            let work = dir.join("work");
            fs::create_dir_all(work.join("chat")).unwrap();
            let sessions = dir.join("sessions");
            fs::create_dir_all(&sessions).unwrap();
            let config = dir.join("config.toml");
            fs::write(&config, BASE_CONFIG).unwrap();
            fs::write(
                sessions.join("sec_1.json"),
                store_json("ou_1234567890abcdef", "oc_chat123"),
            )
            .unwrap();
            Fixture {
                dir,
                config,
                sessions,
                work,
            }
        }

        fn build(&self) -> Result<(String, BuildInfo), String> {
            build_config(
                &self.config,
                &self.sessions,
                "sec",
                &self.work,
                "rust",
                None,
                &[],
            )
        }
    }

    fn tstr<'a>(t: &'a Table, k: &str) -> &'a str {
        match t.get(k) {
            Some(TomlValue::String(s)) => s,
            other => panic!("key {} is not a string: {:?}", k, other),
        }
    }

    fn ttab<'a>(t: &'a Table, k: &str) -> &'a Table {
        match t.get(k) {
            Some(TomlValue::Table(x)) => x,
            other => panic!("key {} is not a table: {:?}", k, other),
        }
    }

    fn tarr_str(t: &Table, k: &str) -> Vec<String> {
        match t.get(k) {
            Some(TomlValue::Array(a)) => a
                .iter()
                .map(|v| match v {
                    TomlValue::String(s) => s.clone(),
                    other => panic!("non-string array item in {}: {:?}", k, other),
                })
                .collect(),
            other => panic!("key {} is not an array: {:?}", k, other),
        }
    }

    fn tarr_tables<'a>(t: &'a Table, k: &str) -> Vec<&'a Table> {
        match t.get(k) {
            Some(TomlValue::Array(a)) => a
                .iter()
                .map(|v| match v {
                    TomlValue::Table(x) => x,
                    other => panic!("non-table array item in {}: {:?}", k, other),
                })
                .collect(),
            other => panic!("key {} is not an array: {:?}", k, other),
        }
    }

    fn base_disabled() -> Vec<String> {
        ALL_BUILTINS
            .iter()
            .filter(|c| !BASE_COMMANDS.contains(c))
            .map(|s| s.to_string())
            .collect()
    }

    fn write_exec(path: &Path, content: &str) {
        if let Some(p) = path.parent() {
            fs::create_dir_all(p).unwrap();
        }
        fs::write(path, content).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    // ------------------------------------------------------------------
    // TOML parser
    // ------------------------------------------------------------------

    #[test]
    fn toml_parser_accepts_config_subset() {
        let src = r#"# leading comment
language = 'zh'   # literal string
empty = ""
n = 42
neg = -7
f = 1.5
b = true
b2 = false
arr = ["a", "b",]
nested = [["x"], []]

[log]
level = "debug"

[[commands]]
name = "read"
prompt = "/read {{args}}"

# second command
[[commands]]
name = "reload"
prompt = "/reload {{args}}"

[projects.agent.options.env]
CMUX_BRIDGE_SPAWN_CWD = "/tmp/with space"
"#;
        let root = parse_document(src).unwrap();
        assert_eq!(tstr(&root, "language"), "zh");
        assert_eq!(tstr(&root, "empty"), "");
        assert_eq!(root.get("n"), Some(&TomlValue::Int(42)));
        assert_eq!(root.get("neg"), Some(&TomlValue::Int(-7)));
        assert_eq!(root.get("f"), Some(&TomlValue::Float(1.5)));
        assert_eq!(root.get("b"), Some(&TomlValue::Bool(true)));
        assert_eq!(root.get("b2"), Some(&TomlValue::Bool(false)));
        assert_eq!(
            tarr_str(&root, "arr"),
            vec!["a".to_string(), "b".to_string()]
        );
        let nested = match root.get("nested") {
            Some(TomlValue::Array(a)) => a,
            _ => panic!("nested missing"),
        };
        assert_eq!(nested.len(), 2);
        let log = ttab(&root, "log");
        assert_eq!(tstr(log, "level"), "debug");
        let cmds = tarr_tables(&root, "commands");
        assert_eq!(cmds.len(), 2);
        assert_eq!(tstr(cmds[0], "name"), "read");
        assert_eq!(tstr(cmds[0], "prompt"), "/read {{args}}");
        assert_eq!(tstr(cmds[1], "name"), "reload");
        let env = ttab(ttab(ttab(&root, "projects"), "agent"), "options");
        let env = ttab(env, "env");
        assert_eq!(tstr(env, "CMUX_BRIDGE_SPAWN_CWD"), "/tmp/with space");
    }

    #[test]
    fn toml_parser_strings_and_escapes() {
        let root =
            parse_document("a = \"line1\\nline2\\t\\\"q\\\"\\\\ \\u4e2d\\u6587\"\n").unwrap();
        assert_eq!(tstr(&root, "a"), "line1\nline2\t\"q\"\\ 中文");
        // dotted keys and quoted keys
        let root = parse_document("\"a.b\" = 1\n[c]\nd.e = 2\n").unwrap();
        assert_eq!(root.get("a.b"), Some(&TomlValue::Int(1)));
        let c = ttab(&root, "c");
        assert_eq!(ttab(c, "d").get("e"), Some(&TomlValue::Int(2)));
    }

    #[test]
    fn toml_parser_reports_errors() {
        let bad_inputs = [
            "a = \"unterminated\n",
            "a = 'unterminated\n",
            "a = \"bad \\q escape\"\n",
            "a = \"\"\"multiline\"\"\"\n",
            "a = '''multiline'''\n",
            "a = { b = 1\n",
            "a = { b = 1 c = 2 }\n",
            "a = { b = 1, b = 2 }\n",
            "a = { = 1 }\n",
            "a = { b = 1, }\n",
            "a = yes\n",
            "a = [1, 2\n",
            "a = [1 2]\n",
            "a = \n",
            "a\n",
            "= 1\n",
            "a = 1\nb = 2\nextra\n",
            "a = 1_000_\n",
            "a = __1\n",
            "a = 1.2.3\n",
            "a = 1\na = 2\n",
            "[bad\n",
        ];
        for src in bad_inputs {
            let res = parse_document(src);
            assert!(res.is_err(), "expected parse error for {:?}", src);
        }
    }

    #[test]
    fn toml_parser_inline_tables_and_datetimes() {
        let src = r#"inline = { a = 1, b = "x", c = [1, 2], d = { e = true }, n.m = 2 }
platforms = [{ type = "feishu", options = { app_id = "a", app_secret = "s" } }]
created = 2024-01-02
ts = 2024-01-02T03:04:05Z
ts2 = 2024-01-02 03:04:05.123+08:00
t = 03:04:05
"#;
        let root = parse_document(src).unwrap();
        let inline = ttab(&root, "inline");
        assert_eq!(inline.get("a"), Some(&TomlValue::Int(1)));
        assert_eq!(tstr(inline, "b"), "x");
        assert_eq!(
            inline.get("c"),
            Some(&TomlValue::Array(vec![
                TomlValue::Int(1),
                TomlValue::Int(2)
            ]))
        );
        let d = ttab(inline, "d");
        assert_eq!(d.get("e"), Some(&TomlValue::Bool(true)));
        assert_eq!(ttab(inline, "n").get("m"), Some(&TomlValue::Int(2)));
        let plats = tarr_tables(&root, "platforms");
        assert_eq!(plats.len(), 1);
        assert_eq!(tstr(plats[0], "type"), "feishu");
        let opts = ttab(plats[0], "options");
        assert_eq!(tstr(opts, "app_id"), "a");
        assert_eq!(tstr(opts, "app_secret"), "s");
        assert_eq!(tstr(&root, "created"), "2024-01-02");
        assert_eq!(tstr(&root, "ts"), "2024-01-02T03:04:05Z");
        assert_eq!(tstr(&root, "ts2"), "2024-01-02 03:04:05.123+08:00");
        assert_eq!(tstr(&root, "t"), "03:04:05");
        // invalid datetime-ish tokens still fail
        assert!(parse_document("d = 2024-13\n").is_err());
        assert!(parse_document("d = 03:04\n").is_err());
        assert!(parse_document("d = 2024-01-02X03:04:05\n").is_err());
    }

    #[test]
    fn toml_parser_array_table_and_nested_tables() {
        let src = r#"[[projects]]
name = "sec"
[projects.agent]
type = "acp"
[projects.agent.options.env]
X = "y"
[projects.platforms]
type = "feishu"
"#;
        let root = parse_document(src).unwrap();
        let projs = tarr_tables(&root, "projects");
        assert_eq!(projs.len(), 1);
        assert_eq!(tstr(projs[0], "name"), "sec");
        let agent = ttab(projs[0], "agent");
        assert_eq!(tstr(agent, "type"), "acp");
        assert_eq!(tstr(ttab(ttab(agent, "options"), "env"), "X"), "y");
        assert_eq!(tstr(ttab(projs[0], "platforms"), "type"), "feishu");
    }

    // ------------------------------------------------------------------
    // Capabilities
    // ------------------------------------------------------------------

    #[test]
    fn capability_constants_are_consistent() {
        let mut seen = BTreeSet::new();
        for b in ALL_BUILTINS {
            assert!(seen.insert(*b), "duplicate builtin {}", b);
        }
        for b in BASE_COMMANDS {
            assert!(ALL_BUILTINS.contains(b), "base command {} missing", b);
        }
        let mut names = BTreeSet::new();
        for cap in OPTIONAL_CAPABILITIES {
            assert!(names.insert(cap.name), "duplicate capability {}", cap.name);
            assert!(!cap.commands.is_empty());
            for c in cap.commands {
                assert!(ALL_BUILTINS.contains(c), "capability command {} missing", c);
                assert!(!BASE_COMMANDS.contains(c), "{} overlaps base commands", c);
            }
        }
        let lines = capabilities_lines();
        assert_eq!(lines.len(), OPTIONAL_CAPABILITIES.len());
        for (line, cap) in lines.iter().zip(OPTIONAL_CAPABILITIES.iter()) {
            assert!(line.contains(cap.name));
            assert!(line.contains(cap.summary));
            assert!(line.contains(&cap.commands.join(", ")));
        }
    }

    #[test]
    fn baseline_covers_cc_connect_158_builtin_ids() {
        for c in ["goal", "retry", "start", "bg", "fg"] {
            assert!(ALL_BUILTINS.contains(&c), "missing new builtin {}", c);
        }
        for c in ["goal", "retry", "start", "bg", "fg"] {
            assert!(
                !BASE_COMMANDS.contains(&c),
                "new builtin {} must stay disabled by default",
                c
            );
        }
        let fx = Fixture::new();
        let (text, _) = fx.build().unwrap();
        let root = parse_document(&text).unwrap();
        let proj = tarr_tables(&root, "projects")[0];
        let disabled = tarr_str(proj, "disabled_commands");
        for c in ["goal", "retry", "start", "bg", "fg"] {
            assert!(disabled.contains(&c.to_string()), "{} not disabled", c);
        }
    }

    #[test]
    fn wired_warnings_report_old_baseline_and_missing_cmux_command() {
        let fx = Fixture::new();
        let (text, _) = fx.build().unwrap();
        fs::write(&fx.config, &text).unwrap();
        assert!(wired_warnings(&fx.config, "sec").is_empty());

        let mut old = text.clone();
        for c in ["goal", "retry", "start", "bg", "fg"] {
            old = old.replace(&format!("\"{}\"", c), "\"__removed__\"");
        }
        old = old.replace("name = \"cmux\"", "name = \"other\"");
        fs::write(&fx.config, &old).unwrap();
        let w = wired_warnings(&fx.config, "sec");
        assert_eq!(w.len(), 2, "{:?}", w);
        assert!(w[0].contains("goal") && w[0].contains("fg"), "{:?}", w);
        assert!(w[1].contains("cmux"), "{:?}", w);
    }

    #[test]
    fn normalize_enabled_canonical_order_and_split() {
        assert!(normalize_enabled(&[]).unwrap().is_empty());
        assert!(normalize_enabled(&["".to_string(), " , ".to_string()])
            .unwrap()
            .is_empty());
        let got = normalize_enabled(&[
            "quiet,lang".to_string(),
            " LANG ".to_string(),
            "whoami".to_string(),
        ])
        .unwrap();
        assert_eq!(got, vec!["lang", "quiet", "whoami"]);
        // canonical order is OPTIONAL_CAPABILITIES order, not input order
        let got = normalize_enabled(&["skills,name".to_string()]).unwrap();
        assert_eq!(got, vec!["name", "skills"]);
    }

    #[test]
    fn normalize_enabled_refuses_unknown() {
        let err = normalize_enabled(&["bogus".to_string()]).unwrap_err();
        assert_eq!(
            err,
            "unknown capability bogus; available: lang, quiet, name, whoami, skills"
        );
        let err = normalize_enabled(&["lang,Bad,also".to_string()]).unwrap_err();
        assert_eq!(
            err,
            "unknown capability also, bad; available: lang, quiet, name, whoami, skills"
        );
    }

    // ------------------------------------------------------------------
    // build_config
    // ------------------------------------------------------------------

    #[test]
    fn build_config_generates_expected_config() {
        let fx = Fixture::new();
        let (text, info) = fx.build().unwrap();
        assert!(text.ends_with('\n'));
        assert!(text.contains("# optional capabilities enabled: none (all default-off)"));
        assert!(text.contains("language = \"zh\"\n"));
        assert!(text.contains("[log]\nlevel = \"info\"\n"));
        assert!(text.contains(
            "[[commands]]\nname = \"read\"\ndescription = \"看这个会话最近的几条对话\"\nprompt = \"/read {{args}}\"\n"
        ));
        assert!(text.contains(
            "[[commands]]\nname = \"reload\"\ndescription = \"重载桥配置或新版本（下一条消息生效）\"\nprompt = \"/reload {{args}}\"\n"
        ));
        assert!(text.contains("[[projects]]\nname = \"sec\"\ninject_sender = false\n"));
        let base_dis = base_disabled();
        let disabled: Vec<&str> = base_dis.iter().map(|s| s.as_str()).collect();
        assert!(text.contains(&format!("disabled_commands = {}\n", toml_array(&disabled))));
        assert!(text.contains("[projects.agent]\ntype = \"acp\"\n"));
        let rust_bin_str = path_to_string(&rust_bin()).unwrap();
        assert!(text.contains(&format!("cmd = {}\n", toml_str(&rust_bin_str))));
        assert!(text.contains("\nargs = []\n"));
        let work_str = path_to_string(&clean_path(&fx.work)).unwrap();
        assert!(text.contains(&format!("work_dir = {}\n", toml_str(&work_str))));
        let spawn = path_to_string(&clean_path(&fx.work.join("chat"))).unwrap();
        assert!(text.contains(&format!(
            "[projects.agent.options.env]\nCMUX_BRIDGE_SPAWN_CWD = {}\n",
            toml_str(&spawn)
        )));
        assert!(text.contains("[projects.history_bootstrap]\nenabled = false\n"));
        assert!(text.contains("[[projects.platforms]]\ntype = \"feishu\"\n"));
        assert!(text.contains("app_id = \"cli_test\"\n"));
        assert!(text.contains("app_secret = \"s3cr3t\"\n"));
        assert!(text.contains("allow_from = \"ou_1234567890abcdef\"\n"));
        assert!(text.contains("allow_chat = \"oc_chat123\"\n"));
        // rust runtime must not emit PYTHONPATH
        assert!(!text.contains("PYTHONPATH"));
        assert_eq!(info.open_id, "ou_1234567890abcdef");
        assert_eq!(info.chat_id, "oc_chat123");
        assert_eq!(info.spawn_cwd, spawn);
        assert!(info.capabilities.is_empty());
    }

    #[test]
    fn build_config_round_trips_read_and_reload_commands() {
        let fx = Fixture::new();
        let (text, _info) = fx.build().unwrap();
        let root = parse_document(&text).unwrap();
        let projs = tarr_tables(&root, "projects");
        assert_eq!(projs.len(), 1);
        let proj = projs[0];
        assert_eq!(tstr(proj, "name"), "sec");
        assert!(matches!(
            proj.get("inject_sender"),
            Some(TomlValue::Bool(false))
        ));
        assert_eq!(tarr_str(proj, "disabled_commands"), base_disabled());
        let agent = ttab(proj, "agent");
        assert_eq!(tstr(agent, "type"), "acp");
        let opts = ttab(agent, "options");
        assert_eq!(tstr(opts, "cmd"), path_to_string(&rust_bin()).unwrap());
        assert_eq!(opts.get("args"), Some(&TomlValue::Array(vec![])));
        assert_eq!(
            tstr(opts, "work_dir"),
            path_to_string(&clean_path(&fx.work)).unwrap()
        );
        let env = ttab(opts, "env");
        assert_eq!(
            tstr(env, "CMUX_BRIDGE_SPAWN_CWD"),
            path_to_string(&clean_path(&fx.work.join("chat"))).unwrap()
        );
        assert!(env.get("PYTHONPATH").is_none());
        let bootstrap = ttab(proj, "history_bootstrap");
        assert_eq!(bootstrap.get("enabled"), Some(&TomlValue::Bool(false)));
        let platforms = tarr_tables(proj, "platforms");
        assert_eq!(platforms.len(), 1);
        assert_eq!(tstr(platforms[0], "type"), "feishu");
        let fopts = ttab(platforms[0], "options");
        assert_eq!(tstr(fopts, "app_id"), "cli_test");
        assert_eq!(tstr(fopts, "app_secret"), "s3cr3t");
        assert_eq!(tstr(fopts, "allow_from"), "ou_1234567890abcdef");
        assert_eq!(tstr(fopts, "allow_chat"), "oc_chat123");
        // top-level commands: read, reload, cmux
        let cmds = tarr_tables(&root, "commands");
        assert_eq!(cmds.len(), 3);
        assert_eq!(tstr(cmds[0], "name"), "read");
        assert_eq!(tstr(cmds[0], "description"), "看这个会话最近的几条对话");
        assert_eq!(tstr(cmds[0], "prompt"), "/read {{args}}");
        assert_eq!(tstr(cmds[1], "name"), "reload");
        assert_eq!(tstr(cmds[1], "prompt"), "/reload {{args}}");
        assert_eq!(tstr(cmds[2], "name"), "cmux");
        assert_eq!(tstr(cmds[2], "prompt"), "/cmux {{args}}");
        assert_eq!(tstr(&root, "language"), "zh");
        assert_eq!(tstr(ttab(&root, "log"), "level"), "info");
    }

    #[test]
    fn build_config_is_idempotent_on_its_own_output() {
        let fx = Fixture::new();
        let (first, _) = fx.build().unwrap();
        fs::write(&fx.config, &first).unwrap();
        let (second, _) = fx.build().unwrap();
        assert_eq!(first, second);
    }

    #[test]
    fn build_config_enables_optional_capabilities() {
        let fx = Fixture::new();
        let (text, info) = build_config(
            &fx.config,
            &fx.sessions,
            "sec",
            &fx.work,
            "rust",
            None,
            &["quiet,lang".to_string()],
        )
        .unwrap();
        assert!(text.contains("# optional capabilities enabled: lang, quiet"));
        assert_eq!(info.capabilities, vec!["lang", "quiet"]);
        let root = parse_document(&text).unwrap();
        let proj = tarr_tables(&root, "projects")[0];
        let disabled = tarr_str(proj, "disabled_commands");
        assert!(!disabled.contains(&"lang".to_string()));
        assert!(!disabled.contains(&"quiet".to_string()));
        for still_off in ["name", "whoami", "skills", "model", "shell"] {
            assert!(
                disabled.contains(&still_off.to_string()),
                "{} should stay disabled",
                still_off
            );
        }
        for base in BASE_COMMANDS {
            assert!(
                !disabled.contains(&base.to_string()),
                "{} should stay enabled",
                base
            );
        }
        let expected: Vec<String> = ALL_BUILTINS
            .iter()
            .filter(|c| !BASE_COMMANDS.contains(c) && **c != "lang" && **c != "quiet")
            .map(|s| s.to_string())
            .collect();
        assert_eq!(disabled, expected);
    }

    #[test]
    fn build_config_enabling_every_capability_only_disables_non_capability_commands() {
        let fx = Fixture::new();
        let all_caps: Vec<String> = OPTIONAL_CAPABILITIES
            .iter()
            .map(|c| c.name.to_string())
            .collect();
        let (text, info) = build_config(
            &fx.config,
            &fx.sessions,
            "sec",
            &fx.work,
            "rust",
            None,
            &all_caps,
        )
        .unwrap();
        assert_eq!(info.capabilities, all_caps);
        let root = parse_document(&text).unwrap();
        let disabled = tarr_str(tarr_tables(&root, "projects")[0], "disabled_commands");
        for cap in OPTIONAL_CAPABILITIES {
            for c in cap.commands {
                assert!(!disabled.contains(&c.to_string()));
            }
            assert!(text.contains(&format!(
                "# optional capabilities enabled: {}",
                all_caps.join(", ")
            )));
        }
        assert!(disabled.contains(&"model".to_string()));
        assert!(disabled.contains(&"shell".to_string()));
        assert_eq!(disabled.len(), ALL_BUILTINS.len() - BASE_COMMANDS.len() - 5);
    }

    #[test]
    fn build_config_python_runtime() {
        let fx = Fixture::new();
        let (text, _info) = build_config(
            &fx.config,
            &fx.sessions,
            "sec",
            &fx.work,
            "python",
            None,
            &[],
        )
        .unwrap();
        let py = path_to_string(&venv_py()).unwrap();
        assert!(text.contains(&format!("cmd = {}\n", toml_str(&py))));
        assert!(text.contains("args = [\"-m\", \"cmux_bridge.acp_server\"]\n"));
        let root_str = path_to_string(&project_root()).unwrap();
        assert!(text.contains(&format!("PYTHONPATH = {}\n", toml_str(&root_str))));
        assert!(!text.contains(&format!(
            "cmd = {}\n",
            toml_str(&path_to_string(&rust_bin()).unwrap())
        )));
        let root = parse_document(&text).unwrap();
        let opts = ttab(ttab(tarr_tables(&root, "projects")[0], "agent"), "options");
        assert_eq!(tarr_str(opts, "args"), vec!["-m", "cmux_bridge.acp_server"]);
        assert_eq!(tstr(ttab(opts, "env"), "PYTHONPATH"), root_str);
        // Python fallback runtime does not implement /cmux claim, so do not
        // advertise a bridge-local command it would forward to Claude.
        assert!(!text.contains("name = \"cmux\""));
    }

    #[test]
    fn build_config_refuses_unknown_runtime() {
        let fx = Fixture::new();
        let err =
            build_config(&fx.config, &fx.sessions, "sec", &fx.work, "node", None, &[]).unwrap_err();
        assert!(err.contains("unknown runtime"));
    }

    #[test]
    fn build_config_spawn_cwd_handling() {
        // default: <work>/chat when it exists
        let fx = Fixture::new();
        let (_, info) = fx.build().unwrap();
        assert_eq!(
            info.spawn_cwd,
            path_to_string(&clean_path(&fx.work.join("chat"))).unwrap()
        );

        // no chat subdir -> work dir itself
        let dir = temp_dir("prov-spawn-");
        let work = dir.join("work");
        fs::create_dir_all(&work).unwrap();
        let sessions = dir.join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        let cfg = dir.join("config.toml");
        fs::write(&cfg, BASE_CONFIG).unwrap();
        fs::write(sessions.join("sec_1.json"), store_json("ou_a", "oc_b")).unwrap();
        let (_, info) = build_config(&cfg, &sessions, "sec", &work, "rust", None, &[]).unwrap();
        assert_eq!(info.spawn_cwd, path_to_string(&clean_path(&work)).unwrap());

        // explicit spawn cwd
        let explicit = dir.join("elsewhere");
        fs::create_dir_all(&explicit).unwrap();
        let (_, info) =
            build_config(&cfg, &sessions, "sec", &work, "rust", Some(&explicit), &[]).unwrap();
        assert_eq!(
            info.spawn_cwd,
            path_to_string(&clean_path(&explicit)).unwrap()
        );

        // nonexistent spawn cwd refused
        let err = build_config(
            &cfg,
            &sessions,
            "sec",
            &work,
            "rust",
            Some(&dir.join("missing")),
            &[],
        )
        .unwrap_err();
        assert!(err.starts_with("spawn cwd must be an existing absolute directory:"));

        // relative spawn cwd refused (even if it exists)
        let err = build_config(
            &cfg,
            &sessions,
            "sec",
            &work,
            "rust",
            Some(Path::new("relative")),
            &[],
        )
        .unwrap_err();
        assert!(err.starts_with("spawn cwd must be an existing absolute directory:"));
    }

    #[test]
    fn build_config_preserves_language_and_log_level() {
        let fx = Fixture::new();
        fs::write(
            &fx.config,
            BASE_CONFIG
                .replace("language = \"zh\"", "language = \"en\"")
                .replace("level = \"info\"", "level = \"warn\""),
        )
        .unwrap();
        let (text, _) = fx.build().unwrap();
        assert!(text.contains("language = \"en\"\n"));
        assert!(text.contains("[log]\nlevel = \"warn\"\n"));

        // empty strings and missing keys fall back to defaults
        fs::write(&fx.config, BASE_CONFIG.replace("language = \"zh\"\n", "")).unwrap();
        let (text, _) = fx.build().unwrap();
        assert!(text.contains("language = \"zh\"\n"));
        assert!(text.contains("[log]\nlevel = \"info\"\n"));

        fs::write(
            &fx.config,
            BASE_CONFIG.replace("language = \"zh\"", "language = \"\""),
        )
        .unwrap();
        let (text, _) = fx.build().unwrap();
        assert!(text.contains("language = \"zh\"\n"));

        fs::write(
            &fx.config,
            BASE_CONFIG.replace("level = \"info\"", "level = \"\""),
        )
        .unwrap();
        let (text, _) = fx.build().unwrap();
        assert!(text.contains("[log]\nlevel = \"info\"\n"));

        fs::write(
            &fx.config,
            BASE_CONFIG.replace("language = \"zh\"", "language = 5"),
        )
        .unwrap();
        let err = fx.build().unwrap_err();
        assert!(err.contains("language"));

        fs::write(
            &fx.config,
            BASE_CONFIG.replace("level = \"info\"", "level = 5"),
        )
        .unwrap();
        let err = fx.build().unwrap_err();
        assert!(err.contains("log.level"));

        fs::write(
            &fx.config,
            BASE_CONFIG.replace("[log]\nlevel = \"info\"", "log = \"x\""),
        )
        .unwrap();
        let err = fx.build().unwrap_err();
        assert!(err.contains("log"));
    }

    #[test]
    fn build_config_ignores_existing_allow_options_and_uses_store() {
        let fx = Fixture::new();
        let cfg_text = format!("{}allow_chat = \"oc_old\"\n", BASE_CONFIG);
        fs::write(&fx.config, cfg_text).unwrap();
        let (text, info) = fx.build().unwrap();
        assert_eq!(info.open_id, "ou_1234567890abcdef");
        assert_eq!(info.chat_id, "oc_chat123");
        assert!(text.contains("allow_from = \"ou_1234567890abcdef\"\n"));
        assert!(text.contains("allow_chat = \"oc_chat123\"\n"));
        assert!(!text.contains("oc_old"));
    }

    #[test]
    fn build_config_unexpected_feishu_options_refused() {
        let fx = Fixture::new();
        let cfg_text = format!("{}verbose = true\nmode = \"x\"\n", BASE_CONFIG);
        fs::write(&fx.config, cfg_text).unwrap();
        let err = fx.build().unwrap_err();
        assert_eq!(
            err,
            "unexpected feishu options ['mode', 'verbose']; merge them by hand"
        );
    }

    #[test]
    fn build_config_refuses_project_and_platform_surprises() {
        let fx = Fixture::new();

        fs::write(
            &fx.config,
            BASE_CONFIG.replace("name = \"sec\"", "name = \"other\""),
        )
        .unwrap();
        let err = fx.build().unwrap_err();
        assert_eq!(err, "project name is 'other', expected 'sec'");
        let err =
            build_config(&fx.config, &fx.sessions, "sec", &fx.work, "rust", None, &[]).unwrap_err();
        assert_eq!(err, "project name is 'other', expected 'sec'");

        // two projects
        let two = format!(
            "{}[[projects]]\nname = \"sec\"\n[projects.agent]\ntype = \"acp\"\n[[projects.platforms]]\ntype = \"feishu\"\n[projects.platforms.options]\napp_id = \"a\"\napp_secret = \"s\"\n",
            BASE_CONFIG
        );
        fs::write(&fx.config, two).unwrap();
        let err = fx.build().unwrap_err();
        assert_eq!(
            err,
            "config has 2 [[projects]]; this script only rewrites a single-project file"
        );

        // no projects key at all
        fs::write(&fx.config, "language = \"zh\"\n").unwrap();
        let err = fx.build().unwrap_err();
        assert_eq!(
            err,
            "config has 0 [[projects]]; this script only rewrites a single-project file"
        );

        // projects not an array
        fs::write(&fx.config, "projects = 3\n").unwrap();
        assert!(fx.build().is_err());

        // no feishu platform
        fs::write(
            &fx.config,
            BASE_CONFIG.replace("type = \"feishu\"", "type = \"slack\""),
        )
        .unwrap();
        assert_eq!(fx.build().unwrap_err(), "no feishu platform in project");

        // feishu platform with no options table
        fs::write(
            &fx.config,
            BASE_CONFIG.replace(
                "[projects.platforms.options]\napp_id = \"cli_test\"\napp_secret = \"s3cr3t\"\nallow_from = \"ou_old\"\n",
                "",
            ),
        )
        .unwrap();
        assert_eq!(fx.build().unwrap_err(), "no feishu platform in project");

        // empty options table behaves like missing
        fs::write(
            &fx.config,
            BASE_CONFIG.replace(
                "app_id = \"cli_test\"\napp_secret = \"s3cr3t\"\nallow_from = \"ou_old\"\n",
                "",
            ),
        )
        .unwrap();
        assert_eq!(fx.build().unwrap_err(), "no feishu platform in project");

        // missing secret
        fs::write(
            &fx.config,
            BASE_CONFIG.replace("app_secret = \"s3cr3t\"\n", ""),
        )
        .unwrap();
        assert_eq!(fx.build().unwrap_err(), "feishu app_id/app_secret missing");

        // missing app_id
        fs::write(
            &fx.config,
            BASE_CONFIG.replace("app_id = \"cli_test\"\n", ""),
        )
        .unwrap();
        assert_eq!(fx.build().unwrap_err(), "feishu app_id/app_secret missing");

        // invalid TOML
        fs::write(&fx.config, "language = \"zh\n").unwrap();
        let err = fx.build().unwrap_err();
        assert!(err.starts_with("current config is not valid TOML:"));

        // missing file
        let err = build_config(
            &fx.dir.join("nope.toml"),
            &fx.sessions,
            "sec",
            &fx.work,
            "rust",
            None,
            &[],
        )
        .unwrap_err();
        assert!(err.starts_with("cannot read "));
    }

    #[test]
    fn build_config_refuses_unknown_capability() {
        let fx = Fixture::new();
        let err = build_config(
            &fx.config,
            &fx.sessions,
            "sec",
            &fx.work,
            "rust",
            None,
            &["bogus".to_string()],
        )
        .unwrap_err();
        assert_eq!(
            err,
            "unknown capability bogus; available: lang, quiet, name, whoami, skills"
        );
    }

    #[test]
    fn build_config_omits_allow_chat_when_chat_is_not_oc() {
        let fx = Fixture::new();
        fs::write(
            fx.sessions.join("sec_1.json"),
            store_json("ou_abc", "chat_nope"),
        )
        .unwrap();
        let (text, info) = fx.build().unwrap();
        assert_eq!(info.chat_id, "chat_nope");
        assert!(text.contains("allow_from = \"ou_abc\"\n"));
        assert!(!text.contains("allow_chat"));
    }

    #[test]
    fn build_config_coerces_scalar_feishu_fields_like_python() {
        let fx = Fixture::new();
        fs::write(
            &fx.config,
            BASE_CONFIG.replace("app_id = \"cli_test\"", "app_id = 123"),
        )
        .unwrap();
        let (text, _) = fx.build().unwrap();
        assert!(text.contains("app_id = \"123\"\n"));

        // falsey scalar is treated as missing
        fs::write(
            &fx.config,
            BASE_CONFIG.replace("app_id = \"cli_test\"", "app_id = 0"),
        )
        .unwrap();
        assert_eq!(fx.build().unwrap_err(), "feishu app_id/app_secret missing");

        // non-empty array is refused rather than stringified
        fs::write(
            &fx.config,
            BASE_CONFIG.replace("app_id = \"cli_test\"", "app_id = [\"a\"]"),
        )
        .unwrap();
        let err = fx.build().unwrap_err();
        assert!(err.contains("feishu app_id"));
    }

    #[test]
    fn build_config_escapes_secrets_and_mask_hides_them() {
        let fx = Fixture::new();
        // TOML value: a"b\c  (written with TOML escapes)
        fs::write(
            &fx.config,
            BASE_CONFIG.replace("app_secret = \"s3cr3t\"", "app_secret = \"a\\\"b\\\\c\""),
        )
        .unwrap();
        let (text, _) = fx.build().unwrap();
        assert!(!text.contains("s3cr3t"));
        let root = parse_document(&text).unwrap();
        let fopts = ttab(
            tarr_tables(tarr_tables(&root, "projects")[0], "platforms")[0],
            "options",
        );
        assert_eq!(tstr(fopts, "app_secret"), "a\"b\\c");
        let masked = mask(&text);
        assert!(masked.contains("app_secret = \"***MASKED***\""));
        assert!(!masked.contains("a\\\"b\\\\c"));
        assert_eq!(masked.lines().count(), text.lines().count());
        assert!(masked.contains("app_id = \"cli_test\"\n"));
    }

    #[test]
    fn mask_replaces_only_app_secret_lines() {
        let src = "app_id = \"x\"\napp_secret = \"hunter2\"\n  app_secret = \"hunter3\"\nother = \"app_secret\"\n";
        let masked = mask(src);
        let lines: Vec<&str> = masked.lines().collect();
        assert_eq!(lines[0], "app_id = \"x\"");
        assert_eq!(lines[1], "app_secret = \"***MASKED***\"");
        assert_eq!(lines[2], "app_secret = \"***MASKED***\"");
        assert_eq!(lines[3], "other = \"app_secret\"");
        assert!(!masked.contains("hunter"));
    }

    #[test]
    fn build_config_accepts_existing_commands_array() {
        let fx = Fixture::new();
        let cfg_text = format!(
            "[[commands]]\nname = \"old\"\nprompt = \"/old\"\n\n{}",
            BASE_CONFIG
        );
        fs::write(&fx.config, cfg_text).unwrap();
        let (text, _) = fx.build().unwrap();
        assert!(!text.contains("\"old\""));
        assert!(text.contains("name = \"read\""));
        assert!(text.contains("name = \"reload\""));
    }

    // ------------------------------------------------------------------
    // Session store
    // ------------------------------------------------------------------

    fn store_dir(name: &str) -> PathBuf {
        let d = temp_dir("prov-store-");
        let _ = name;
        d
    }

    #[test]
    fn store_parses_open_id_and_chat_id() {
        let fx = Fixture::new();
        let (uid, chat) = user_ids_from_store(&fx.sessions, "sec").unwrap();
        assert_eq!(uid, "ou_1234567890abcdef");
        assert_eq!(chat, "oc_chat123");
    }

    #[test]
    fn store_skips_cc_connect_158_auxiliary_files() {
        let d = store_dir("x");
        fs::write(
            d.join("sec_abc.json"),
            r#"{"user_meta": {"feishu:a": {"user_name": "ou_ok", "chat_name": "oc_c"}}}"#,
        )
        .unwrap();
        // cc-connect 1.5.8 writes these next to the store; task-status is a
        // JSON array and replay-claims is a map without user_meta.
        fs::write(
            d.join("sec_abc-task-status.json"),
            r#"[{"session_key": "feishu:ou_ok", "phase": "completed"}]"#,
        )
        .unwrap();
        fs::write(
            d.join("sec_abc-replay-claims.json"),
            r#"{"k": {"scope": "s", "actor": "a"}}"#,
        )
        .unwrap();
        let (uid, chat) = user_ids_from_store(&d, "sec").unwrap();
        assert_eq!(uid, "ou_ok");
        assert_eq!(chat, "oc_c");
    }

    #[test]
    fn store_ignores_non_feishu_and_non_dict_entries() {
        let d = store_dir("x");
        fs::write(
            d.join("sec_1.json"),
            r#"{"user_meta": {
                "slack:1": {"user_name": "ou_slack"},
                "feishu:1": "notadict",
                "feishu:2": {"user_name": "ou_ok", "chat_name": "oc_c"}
            }}"#,
        )
        .unwrap();
        let (uid, chat) = user_ids_from_store(&d, "sec").unwrap();
        assert_eq!(uid, "ou_ok");
        assert_eq!(chat, "oc_c");
    }

    #[test]
    fn store_coerces_json_scalars_like_python() {
        let d = store_dir("x");
        fs::write(
            d.join("sec_1.json"),
            r#"{"user_meta": {
                "feishu:a": {"user_name": null, "chat_name": 123},
                "feishu:b": {"user_name": 0},
                "feishu:c": {"user_name": false},
                "feishu:d": {"user_name": "ou_ok", "chat_name": 456}
            }}"#,
        )
        .unwrap();
        let (uid, chat) = user_ids_from_store(&d, "sec").unwrap();
        assert_eq!(uid, "ou_ok");
        assert_eq!(chat, "456");
    }

    #[test]
    fn store_dedupes_same_pair_across_files() {
        let d = store_dir("x");
        fs::write(
            d.join("sec_1.json"),
            r#"{"user_meta": {"feishu:a": {"user_name": "ou_1", "chat_name": "oc_1"}}}"#,
        )
        .unwrap();
        fs::write(
            d.join("sec_2.json"),
            r#"{"user_meta": {"feishu:b": {"user_name": "ou_1", "chat_name": "oc_1"}}}"#,
        )
        .unwrap();
        assert_eq!(
            user_ids_from_store(&d, "sec").unwrap(),
            ("ou_1".to_string(), "oc_1".to_string())
        );
    }

    #[test]
    fn store_refuses_multiple_users() {
        let d = store_dir("x");
        fs::write(
            d.join("sec_1.json"),
            r#"{"user_meta": {"feishu:a": {"user_name": "ou_1", "chat_name": "oc_1"}, "feishu:b": {"user_name": "ou_2", "chat_name": "oc_1"}}}"#,
        )
        .unwrap();
        let err = user_ids_from_store(&d, "sec").unwrap_err();
        assert_eq!(
            err,
            "session store has 2 feishu users; refusing to pick one"
        );

        fs::write(
            d.join("sec_2.json"),
            r#"{"user_meta": {"feishu:c": {"user_name": "ou_1", "chat_name": "oc_9"}}}"#,
        )
        .unwrap();
        let err = user_ids_from_store(&d, "sec").unwrap_err();
        assert_eq!(
            err,
            "session store has 3 feishu users; refusing to pick one"
        );
    }

    #[test]
    fn store_picks_deterministically_from_sorted_files() {
        let d = store_dir("x");
        fs::write(
            d.join("sec_2.json"),
            r#"{"user_meta": {"feishu:a": {"user_name": "ou_1", "chat_name": "oc_2"}}}"#,
        )
        .unwrap();
        fs::write(
            d.join("sec_1.json"),
            r#"{"user_meta": {"feishu:a": {"user_name": "ou_1", "chat_name": "oc_1"}}}"#,
        )
        .unwrap();
        let (uid, chat) = user_ids_from_store(&d, "sec").unwrap();
        assert_eq!(uid, "ou_1");
        assert_eq!(chat, "oc_1");
    }

    #[test]
    fn store_refuses_missing_store() {
        let d = store_dir("x");
        let err = user_ids_from_store(&d, "sec").unwrap_err();
        assert!(err.starts_with("no session store sec_*.json in "));
        // files of other projects or different prefixes do not count
        fs::write(
            d.join("other_1.json"),
            r#"{"user_meta": {"feishu:a": {"user_name": "ou_1"}}}"#,
        )
        .unwrap();
        fs::write(
            d.join("secx_1.json"),
            r#"{"user_meta": {"feishu:a": {"user_name": "ou_1"}}}"#,
        )
        .unwrap();
        assert!(user_ids_from_store(&d, "sec")
            .unwrap_err()
            .starts_with("no session store sec_*.json in "));
        // nonexistent directory
        assert!(user_ids_from_store(&d.join("nope"), "sec")
            .unwrap_err()
            .starts_with("no session store sec_*.json in "));
    }

    #[test]
    fn store_refuses_no_open_id() {
        for content in [
            r#"{}"#,
            r#"{"user_meta": {}}"#,
            r#"{"user_meta": {"feishu:a": {"user_name": "not_an_open_id"}}}"#,
            r#"{"user_meta": {"slack:a": {"user_name": "ou_1"}}}"#,
        ] {
            let d = store_dir("x");
            fs::write(d.join("sec_1.json"), content).unwrap();
            let err = user_ids_from_store(&d, "sec").unwrap_err();
            assert_eq!(
                err,
                "no feishu open_id (ou_...) in session store — send a message to the bot once first",
                "input {}",
                content
            );
        }
    }

    #[test]
    fn store_refuses_bad_json() {
        let d = store_dir("x");
        let f = d.join("sec_1.json");
        fs::write(&f, "not json").unwrap();
        let err = user_ids_from_store(&d, "sec").unwrap_err();
        assert!(err.starts_with("cannot read "));
        assert!(err.contains("sec_1.json"));

        fs::write(&f, "[1,2]").unwrap();
        let err = user_ids_from_store(&d, "sec").unwrap_err();
        assert!(err.contains("session store is not a JSON object"));

        fs::write(&f, r#"{"user_meta": [1]}"#).unwrap();
        let err = user_ids_from_store(&d, "sec").unwrap_err();
        assert!(err.contains("user_meta is not an object"));
    }

    #[test]
    fn store_refuses_when_any_matching_file_is_unreadable() {
        let d = store_dir("x");
        fs::write(
            d.join("sec_1.json"),
            r#"{"user_meta": {"feishu:a": {"user_name": "ou_1"}}}"#,
        )
        .unwrap();
        fs::write(d.join("sec_2.json"), "{broken").unwrap();
        assert!(user_ids_from_store(&d, "sec")
            .unwrap_err()
            .starts_with("cannot read "));
    }

    // ------------------------------------------------------------------
    // check_wired
    // ------------------------------------------------------------------

    fn write_cfg(dir: &Path, name: &str, content: &str) -> PathBuf {
        let p = dir.join(name);
        fs::write(&p, content).unwrap();
        p
    }

    const ALL_CAPS_DISABLED: &str =
        "disabled_commands = [\"lang\", \"quiet\", \"name\", \"whoami\", \"skills\"]";

    #[test]
    fn check_wired_recognizes_rust_binary_path_and_name() {
        let d = temp_dir("prov-chk-");
        let rb = path_to_string(&rust_bin()).unwrap();
        let by_path = format!(
            "[[projects]]\nname = \"sec\"\n{}\n\n[projects.agent]\ntype = \"acp\"\n\n[projects.agent.options]\ncmd = {}\nargs = []\n",
            ALL_CAPS_DISABLED,
            toml_str(&rb)
        );
        let p = write_cfg(&d, "a.toml", &by_path);
        let msg = check_wired(&p, "sec").unwrap();
        assert_eq!(
            msg,
            format!(
                "已指向 cmux-bridge（Rust 二进制，agent=acp，cmd={}）；可选能力均未开启",
                rb
            )
        );

        let by_name = format!(
            "[[projects]]\nname = \"sec\"\n{}\n\n[projects.agent]\ntype = \"acp\"\n\n[projects.agent.options]\ncmd = \"/opt/bin/cmux-bridge\"\nargs = []\n",
            ALL_CAPS_DISABLED
        );
        let p = write_cfg(&d, "b.toml", &by_name);
        assert_eq!(
            check_wired(&p, "sec").unwrap(),
            "已指向 cmux-bridge（Rust 二进制，agent=acp，cmd=/opt/bin/cmux-bridge）；可选能力均未开启"
        );
    }

    #[test]
    fn check_wired_recognizes_python_runtime() {
        let d = temp_dir("prov-chk-");
        let cfg = format!(
            "[[projects]]\nname = \"sec\"\n{}\n\n[projects.agent]\ntype = \"acp\"\n\n[projects.agent.options]\ncmd = \"/x/py\"\nargs = [\"-m\", \"cmux_bridge.acp_server\"]\n",
            ALL_CAPS_DISABLED
        );
        let p = write_cfg(&d, "py.toml", &cfg);
        assert_eq!(
            check_wired(&p, "sec").unwrap(),
            "已指向 cmux-bridge（Python 版，agent=acp，cmd=/x/py）；可选能力均未开启"
        );
    }

    #[test]
    fn check_wired_reports_unwired_and_capabilities() {
        let d = temp_dir("prov-chk-");

        let claude = format!(
            "[[projects]]\nname = \"sec\"\n{}\n\n[projects.agent]\ntype = \"claude\"\n\n[projects.agent.options]\ncmd = \"/x/claude\"\n",
            ALL_CAPS_DISABLED
        );
        let p = write_cfg(&d, "c.toml", &claude);
        assert_eq!(
            check_wired(&p, "sec").unwrap(),
            "还没有指向 cmux-bridge（现在是 agent='claude'）→ 运行 --apply；可选能力均未开启"
        );

        // acp but not cmux-bridge
        let other_acp = format!(
            "[[projects]]\nname = \"sec\"\n{}\n\n[projects.agent]\ntype = \"acp\"\n\n[projects.agent.options]\ncmd = \"/x/python3\"\nargs = []\n",
            ALL_CAPS_DISABLED
        );
        let p = write_cfg(&d, "d.toml", &other_acp);
        assert_eq!(
            check_wired(&p, "sec").unwrap(),
            "还没有指向 cmux-bridge（现在是 agent='acp'）→ 运行 --apply；可选能力均未开启"
        );

        // missing agent table -> agent=None, no disabled_commands -> all caps enabled
        let no_agent = "[[projects]]\nname = \"sec\"\n";
        let p = write_cfg(&d, "e.toml", no_agent);
        assert_eq!(
            check_wired(&p, "sec").unwrap(),
            "还没有指向 cmux-bridge（现在是 agent=None）→ 运行 --apply；可选能力已开启：lang, quiet, name, whoami, skills"
        );

        // subset disabled -> only enabled capabilities are listed, in canonical order
        let subset = "[[projects]]\nname = \"sec\"\ndisabled_commands = [\"lang\", \"skills\"]\n\n[projects.agent]\ntype = \"acp\"\n\n[projects.agent.options]\ncmd = \"/opt/bin/cmux-bridge\"\nargs = []\n";
        let p = write_cfg(&d, "f.toml", subset);
        assert_eq!(
            check_wired(&p, "sec").unwrap(),
            "已指向 cmux-bridge（Rust 二进制，agent=acp，cmd=/opt/bin/cmux-bridge）；可选能力已开启：quiet, name, whoami"
        );
    }

    #[test]
    fn check_wired_missing_project() {
        let d = temp_dir("prov-chk-");
        let p = write_cfg(&d, "cfg.toml", BASE_CONFIG);
        assert_eq!(check_wired(&p, "other").unwrap(), "找不到 project 'other'");
    }

    #[test]
    fn check_wired_on_generated_config_integration() {
        let fx = Fixture::new();
        let (text, _) = fx.build().unwrap();
        fs::write(&fx.config, &text).unwrap();
        let msg = check_wired(&fx.config, "sec").unwrap();
        assert!(msg.starts_with("已指向 cmux-bridge（Rust 二进制，agent=acp，cmd="));
        assert!(msg.ends_with("；可选能力均未开启"));

        let (text2, _) = build_config(
            &fx.config,
            &fx.sessions,
            "sec",
            &fx.work,
            "rust",
            None,
            &["lang".to_string()],
        )
        .unwrap();
        fs::write(&fx.config, &text2).unwrap();
        let msg = check_wired(&fx.config, "sec").unwrap();
        assert!(msg.ends_with("；可选能力已开启：lang"), "got {}", msg);
    }

    #[test]
    fn check_wired_refuses_malformed_configs() {
        let d = temp_dir("prov-chk-");
        let p = write_cfg(&d, "bad.toml", "language = \"zh\n");
        assert!(check_wired(&p, "sec")
            .unwrap_err()
            .starts_with("current config is not valid TOML:"));
        assert!(check_wired(&d.join("missing.toml"), "sec")
            .unwrap_err()
            .starts_with("cannot read "));

        let p = write_cfg(
            &d,
            "agent.toml",
            "[[projects]]\nname = \"sec\"\nagent = \"x\"\n",
        );
        assert!(check_wired(&p, "sec")
            .unwrap_err()
            .contains("projects.agent"));

        let p = write_cfg(
            &d,
            "opts.toml",
            "[[projects]]\nname = \"sec\"\n[projects.agent]\ntype = \"acp\"\noptions = \"x\"\n",
        );
        assert!(check_wired(&p, "sec")
            .unwrap_err()
            .contains("projects.agent.options"));

        let p = write_cfg(
            &d,
            "dis.toml",
            "[[projects]]\nname = \"sec\"\ndisabled_commands = \"x\"\n",
        );
        assert!(check_wired(&p, "sec")
            .unwrap_err()
            .contains("disabled_commands"));

        let p = write_cfg(
            &d,
            "args.toml",
            "[[projects]]\nname = \"sec\"\n[projects.agent]\ntype = \"acp\"\n[projects.agent.options]\ncmd = \"/x\"\nargs = \"x\"\n",
        );
        assert!(check_wired(&p, "sec").unwrap_err().contains("args"));
    }

    // ------------------------------------------------------------------
    // Path helpers
    // ------------------------------------------------------------------

    #[test]
    fn clean_path_matches_python_path_normalization() {
        assert_eq!(clean_path(Path::new("/a/./b/")), PathBuf::from("/a/b"));
        assert_eq!(clean_path(Path::new("")), PathBuf::from("."));
        assert_eq!(clean_path(Path::new(".")), PathBuf::from("."));
        assert_eq!(clean_path(Path::new("./a")), PathBuf::from("a"));
        assert_eq!(clean_path(Path::new("a//b")), PathBuf::from("a/b"));
        assert_eq!(clean_path(Path::new("../a/./b")), PathBuf::from("../a/b"));
        assert_eq!(clean_path(Path::new("/")), PathBuf::from("/"));
    }

    #[test]
    fn expand_user_expands_tilde_and_normalizes() {
        assert_eq!(expand_user(Path::new("~")), clean_path(&home_dir()));
        assert_eq!(
            expand_user(Path::new("~/foo/./bar/")),
            clean_path(&home_dir().join("foo/bar"))
        );
        assert_eq!(expand_user(Path::new("/a/./b/")), PathBuf::from("/a/b"));
        assert_eq!(expand_user(Path::new("rel/./x")), PathBuf::from("rel/x"));
        assert!(home_dir().is_absolute());
    }

    // ------------------------------------------------------------------
    // run_capture / preflight
    // ------------------------------------------------------------------

    #[test]
    fn run_capture_captures_stdout_and_stderr() {
        let d = temp_dir("prov-run-");
        let argv = vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            "printf out; printf err >&2".to_string(),
        ];
        let (out, err) = run_capture(&argv, &d, &[], "", 5).unwrap();
        assert_eq!(out, "out");
        assert_eq!(err, "err");
        assert!(matches!(
            run_capture(&[], &d, &[], "", 5),
            Err(RunErr::Io(_))
        ));
        let missing = vec!["/nonexistent/binary-for-prov-test".to_string()];
        assert!(matches!(
            run_capture(&missing, &d, &[], "", 5),
            Err(RunErr::Io(_))
        ));
    }

    #[test]
    fn run_capture_zero_input_is_passed_to_stdin() {
        let d = temp_dir("prov-run-");
        let argv = vec!["/bin/sh".to_string(), "-c".to_string(), "cat".to_string()];
        let (out, _err) = run_capture(&argv, &d, &[], "hello\n", 5).unwrap();
        assert_eq!(out, "hello\n");
    }

    #[test]
    fn run_capture_times_out_and_kills_child() {
        let d = temp_dir("prov-run-");
        let argv = vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            "exec sleep 5".to_string(),
        ];
        let start = std::time::Instant::now();
        let res = run_capture(&argv, &d, &[], "", 1);
        assert!(matches!(res, Err(RunErr::Timeout)));
        assert!(
            start.elapsed() < Duration::from_secs(4),
            "timeout path took too long: {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn preflight_refuses_missing_binaries_and_bad_runtime() {
        let root = temp_dir("prov-pf-");
        let err = preflight_with("rust", &root).unwrap_err();
        assert!(err.starts_with("missing Rust binary "));
        let root_s = path_to_string(&clean_path(&root)).unwrap();
        assert!(err.contains(&format!("{}/rust/Cargo.toml", root_s)));
        assert!(err.contains(&format!("{}/rust/target/release/cmux-bridge", root_s)));

        let err = preflight_with("python", &root).unwrap_err();
        assert!(err.starts_with("missing venv python "));
        assert!(err.contains("uv sync"));

        let err = preflight_with("node", &root).unwrap_err();
        assert!(err.contains("unknown runtime"));

        // non-executable rust binary is refused
        let bin = root.join("bin").join("cmux-bridge");
        fs::create_dir_all(bin.parent().unwrap()).unwrap();
        fs::write(&bin, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o644)).unwrap();
        let err = preflight_with("rust", &root).unwrap_err();
        assert!(err.starts_with("missing Rust binary "));
    }

    #[test]
    fn preflight_handshakes_fake_rust_bridge() {
        let root = temp_dir("prov-pf-");
        let dump = root.join("stdin.txt");
        let mut script = String::from("#!/bin/sh\n");
        script.push_str(&format!("cat > '{}'\n", dump.display()));
        script.push_str(
            r#"printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"agentCapabilities":{"loadSession":true,"sessionCapabilities":{"list":{},"resume":{}}}}}'"#,
        );
        script.push('\n');
        script.push_str(r#"printf '%s\n' 'garbage that is not json'"#);
        script.push('\n');
        script.push_str(r#"printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"sessions":[{"sessionId":"a"},{"sessionId":"b"}]}}'"#);
        script.push('\n');
        write_exec(&root.join("bin").join("cmux-bridge"), &script);

        let msg = preflight_with("rust", &root).unwrap();
        assert_eq!(
            msg,
            "preflight 通过（Rust 二进制）：initialize + session/list → 现在有 2 个可接管的 cmux 会话"
        );
        let seen = fs::read_to_string(&dump).unwrap();
        assert!(seen.contains("\"method\":\"initialize\""));
        assert!(seen.contains("\"method\":\"session/list\""));
        assert!(seen.contains("\"protocolVersion\":1"));
        assert!(seen.contains("\"name\":\"preflight\""));
        assert_eq!(seen.lines().count(), 2);
    }

    #[test]
    fn preflight_handshakes_fake_python_bridge() {
        let root = temp_dir("prov-pf-");
        let stdin_dump = root.join("stdin.txt");
        let args_dump = root.join("args.txt");
        let pp_dump = root.join("pp.txt");
        let mut script = String::from("#!/bin/sh\n");
        script.push_str(&format!(
            "printf '%s\\n' \"$@\" > '{}'\n",
            args_dump.display()
        ));
        script.push_str(&format!(
            "printf '%s\\n' \"$PYTHONPATH\" > '{}'\n",
            pp_dump.display()
        ));
        script.push_str(&format!("cat > '{}'\n", stdin_dump.display()));
        script.push_str(
            r#"printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"agentCapabilities":{"sessionCapabilities":{"list":{},"resume":{}}}}}'"#,
        );
        script.push('\n');
        script.push_str(
            r#"printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"sessions":[{"sessionId":"x"}]}}'"#,
        );
        script.push('\n');
        write_exec(&root.join(".venv").join("bin").join("python"), &script);

        let msg = preflight_with("python", &root).unwrap();
        assert_eq!(
            msg,
            "preflight 通过（Python）：initialize + session/list → 现在有 1 个可接管的 cmux 会话"
        );
        let args = fs::read_to_string(&args_dump).unwrap();
        assert_eq!(
            args.lines().collect::<Vec<_>>(),
            vec!["-m", "cmux_bridge.acp_server"]
        );
        let root_s = path_to_string(&clean_path(&root)).unwrap();
        assert_eq!(fs::read_to_string(&pp_dump).unwrap().trim_end(), root_s);
        let seen = fs::read_to_string(&stdin_dump).unwrap();
        assert!(seen.contains("\"method\":\"initialize\""));
        assert!(seen.contains("\"method\":\"session/list\""));
    }

    #[test]
    fn preflight_refuses_bad_bridge_responses() {
        let root = temp_dir("prov-pf-");

        // no response at all
        write_exec(
            &root.join("bin").join("cmux-bridge"),
            "#!/bin/sh\ncat >/dev/null\n",
        );
        let err = preflight_with("rust", &root).unwrap_err();
        assert!(err.starts_with("initialize failed:"));

        // initialize error response
        let script = "#!/bin/sh\ncat >/dev/null\nprintf '%s\\n' '{\"jsonrpc\":\"2.0\",\"id\":1,\"error\":{\"code\":-1,\"message\":\"nope\"}}'\n";
        write_exec(&root.join("bin").join("cmux-bridge"), script);
        assert!(preflight_with("rust", &root)
            .unwrap_err()
            .starts_with("initialize failed:"));

        // missing sessionCapabilities
        let script = "#!/bin/sh\ncat >/dev/null\nprintf '%s\\n' '{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"agentCapabilities\":{}}}'\n";
        write_exec(&root.join("bin").join("cmux-bridge"), script);
        assert_eq!(
            preflight_with("rust", &root).unwrap_err(),
            "bridge did not advertise list/resume capabilities: {}"
        );

        // only list, missing resume
        let script = "#!/bin/sh\ncat >/dev/null\nprintf '%s\\n' '{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"agentCapabilities\":{\"sessionCapabilities\":{\"list\":{}}}}}'\n";
        write_exec(&root.join("bin").join("cmux-bridge"), script);
        assert!(preflight_with("rust", &root)
            .unwrap_err()
            .starts_with("bridge did not advertise list/resume capabilities:"));

        // session/list error
        let mut script = String::from("#!/bin/sh\ncat >/dev/null\n");
        script.push_str(r#"printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"agentCapabilities":{"sessionCapabilities":{"list":{},"resume":{}}}}}'"#);
        script.push('\n');
        script.push_str(
            r#"printf '%s\n' '{"jsonrpc":"2.0","id":2,"error":{"code":-1,"message":"boom"}}'"#,
        );
        script.push('\n');
        write_exec(&root.join("bin").join("cmux-bridge"), &script);
        let err = preflight_with("rust", &root).unwrap_err();
        assert!(err.starts_with("session/list failed:"));
        assert!(err.contains("boom"));

        // missing id=2 entirely
        let mut script = String::from("#!/bin/sh\ncat >/dev/null\n");
        script.push_str(r#"printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"agentCapabilities":{"sessionCapabilities":{"list":{},"resume":{}}}}}'"#);
        script.push('\n');
        write_exec(&root.join("bin").join("cmux-bridge"), &script);
        assert_eq!(
            preflight_with("rust", &root).unwrap_err(),
            "session/list failed: no response"
        );

        // malformed sessions field
        let mut script = String::from("#!/bin/sh\ncat >/dev/null\n");
        script.push_str(r#"printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"agentCapabilities":{"sessionCapabilities":{"list":{},"resume":{}}}}}'"#);
        script.push('\n');
        script.push_str(r#"printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"sessions":"nope"}}'"#);
        script.push('\n');
        write_exec(&root.join("bin").join("cmux-bridge"), &script);
        assert_eq!(
            preflight_with("rust", &root).unwrap_err(),
            "session/list returned invalid sessions"
        );
    }

    // ------------------------------------------------------------------
    // apply: backup + atomic replace
    // ------------------------------------------------------------------

    #[test]
    fn now_stamp_has_expected_shape() {
        let s = now_stamp();
        assert_eq!(s.len(), 15, "stamp {}", s);
        assert_eq!(&s[8..9], "-");
        assert!(s
            .chars()
            .enumerate()
            .all(|(i, c)| i == 8 || c.is_ascii_digit()));
    }

    #[test]
    fn backup_and_replace_backs_up_with_0600_and_preserves_mode() {
        let d = temp_dir("prov-apply-");
        let cfg = d.join("config.toml");
        fs::write(&cfg, "old = 1\n").unwrap();
        fs::set_permissions(&cfg, fs::Permissions::from_mode(0o640)).unwrap();
        fs::write(d.join("neighbor.txt"), "keep me").unwrap();

        let backup = backup_and_replace(&cfg, "new = 2\n", "20240102-030405").unwrap();
        assert_eq!(backup, d.join("config.toml.bak-20240102-030405"));
        assert_eq!(fs::read_to_string(&backup).unwrap(), "old = 1\n");
        assert_eq!(
            fs::metadata(&backup).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(fs::read_to_string(&cfg).unwrap(), "new = 2\n");
        assert_eq!(
            fs::metadata(&cfg).unwrap().permissions().mode() & 0o777,
            0o640
        );
        // neighbor untouched and no temp files left behind
        assert_eq!(
            fs::read_to_string(d.join("neighbor.txt")).unwrap(),
            "keep me"
        );
        let mut names: Vec<String> = fs::read_dir(&d)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(
            names,
            vec![
                "config.toml".to_string(),
                "config.toml.bak-20240102-030405".to_string(),
                "neighbor.txt".to_string(),
            ]
        );
    }

    #[test]
    fn backup_and_replace_replaces_file_atomically_via_rename() {
        use std::os::unix::fs::MetadataExt;
        let d = temp_dir("prov-apply-");
        let cfg = d.join("config.toml");
        fs::write(&cfg, "old = 1\n").unwrap();
        let old_ino = fs::metadata(&cfg).unwrap().ino();
        let backup = backup_and_replace(&cfg, "new = 2\n", "20240102-030406").unwrap();
        let new_ino = fs::metadata(&cfg).unwrap().ino();
        let backup_ino = fs::metadata(&backup).unwrap().ino();
        assert_ne!(
            old_ino, new_ino,
            "config should be replaced, not rewritten in place"
        );
        assert_ne!(old_ino, backup_ino, "backup must be a separate copy");
        assert_ne!(new_ino, backup_ino);
        assert_eq!(fs::read_to_string(&backup).unwrap(), "old = 1\n");
        assert_eq!(fs::read_to_string(&cfg).unwrap(), "new = 2\n");
    }

    #[test]
    fn backup_and_replace_refuses_missing_config() {
        let d = temp_dir("prov-apply-");
        let err = backup_and_replace(&d.join("nope.toml"), "x", "20240102-030405").unwrap_err();
        assert!(err.starts_with("cannot stat "));
        assert!(fs::read_dir(&d).unwrap().next().is_none());
    }

    #[test]
    fn backup_and_replace_failure_leaves_no_temp_files() {
        let d = temp_dir("prov-apply-");
        // config path is a directory: fs::copy fails before temp creation
        let cfg = d.join("config.toml");
        fs::create_dir_all(&cfg).unwrap();
        let err = backup_and_replace(&cfg, "x", "20240102-030405").unwrap_err();
        assert!(err.starts_with("cannot copy "), "err={}", err);
        let leftovers: Vec<String> = fs::read_dir(&d)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with(".config."))
            .collect();
        assert!(leftovers.is_empty(), "leftovers: {:?}", leftovers);
        // the directory path must still exist (not replaced by a file)
        assert!(cfg.is_dir());
    }

    // ------------------------------------------------------------------
    // CLI parsing (only paths that never invoke a real preflight)
    // ------------------------------------------------------------------

    #[test]
    fn split_flag_and_next_value_behavior() {
        assert_eq!(split_flag("--config=/x"), ("--config", Some("/x")));
        assert_eq!(split_flag("--config="), ("--config", Some("")));
        assert_eq!(split_flag("--config"), ("--config", None));
        assert_eq!(split_flag("--x=y=z"), ("--x", Some("y=z")));
        assert_eq!(split_flag("-h"), ("-h", None));
        assert_eq!(split_flag("file"), ("file", None));

        let args: Vec<String> = vec!["--config".into(), "/tmp/cfg".into()];
        let mut i = 0;
        assert_eq!(
            next_value(&args, &mut i, None, "--config").unwrap(),
            "/tmp/cfg"
        );
        assert_eq!(i, 1);
        let mut i = 0;
        assert_eq!(
            next_value(&args, &mut i, Some("/inline"), "--config").unwrap(),
            "/inline"
        );
        assert_eq!(i, 0);

        let args: Vec<String> = vec!["--config".into()];
        let mut i = 0;
        assert!(next_value(&args, &mut i, None, "--config").is_err());

        // an option-looking token is not swallowed as a value
        let args: Vec<String> = vec!["--config".into(), "--apply".into()];
        let mut i = 0;
        assert!(next_value(&args, &mut i, None, "--config").is_err());
        let args: Vec<String> = vec!["--config".into(), "-x".into()];
        let mut i = 0;
        assert!(next_value(&args, &mut i, None, "--config").is_err());
        // "-" alone is a plausible value
        let args: Vec<String> = vec!["--project".into(), "-".into()];
        let mut i = 0;
        assert_eq!(next_value(&args, &mut i, None, "--project").unwrap(), "-");
    }

    #[test]
    fn cli_help_flags_return_zero() {
        assert_eq!(cli_check(&["--help".to_string()]), 0);
        assert_eq!(cli_check(&["-h".to_string()]), 0);
        assert_eq!(cli_preflight(&["--help".to_string()]), 0);
        assert_eq!(cli_preflight(&["-h".to_string()]), 0);
        assert_eq!(cli_install(&["--help".to_string()]), 0);
        assert_eq!(cli_install(&["-h".to_string()]), 0);
    }

    #[test]
    fn cli_usage_errors_return_two() {
        assert_eq!(cli_install(&["--bogus".to_string()]), 2);
        assert_eq!(cli_install(&["positional".to_string()]), 2);
        assert_eq!(cli_install(&["--runtime".to_string(), "go".to_string()]), 2);
        assert_eq!(cli_install(&["--runtime=go".to_string()]), 2);
        assert_eq!(cli_install(&["--apply=1".to_string()]), 2);
        assert_eq!(cli_install(&["--check=1".to_string()]), 2);
        assert_eq!(cli_install(&["--list-capabilities=1".to_string()]), 2);
        assert_eq!(cli_install(&["--config".to_string()]), 2);
        assert_eq!(
            cli_install(&["--config".to_string(), "--apply".to_string()]),
            2
        );
        assert_eq!(cli_install(&["--enable".to_string()]), 2);
        assert_eq!(cli_check(&["extra".to_string()]), 2);
        assert_eq!(cli_check(&["--config".to_string()]), 2);
        assert_eq!(cli_check(&["--unknown".to_string()]), 2);
        assert_eq!(
            cli_preflight(&["--runtime".to_string(), "bogus".to_string()]),
            2
        );
        assert_eq!(cli_preflight(&["--unknown".to_string()]), 2);
        assert_eq!(cli_preflight(&["extra".to_string()]), 2);
    }

    #[test]
    fn cli_list_capabilities_and_check_install_short_circuit() {
        // These return before build_config/preflight, so no filesystem or bridge is touched.
        assert_eq!(cli_install(&["--list-capabilities".to_string()]), 0);
        assert_eq!(
            cli_install(&[
                "--list-capabilities".to_string(),
                "--runtime=go".to_string()
            ]),
            2
        );
    }

    #[test]
    fn cli_check_reads_only_the_given_config() {
        let d = temp_dir("prov-cli-");
        let rb = path_to_string(&rust_bin()).unwrap();
        let cfg = format!(
            "[[projects]]\nname = \"sec\"\n{}\n\n[projects.agent]\ntype = \"acp\"\n\n[projects.agent.options]\ncmd = {}\nargs = []\n",
            ALL_CAPS_DISABLED,
            toml_str(&rb)
        );
        let p = write_cfg(&d, "config.toml", &cfg);
        let ps = path_to_string(&p).unwrap();
        assert_eq!(
            cli_check(&[
                "--config".to_string(),
                ps.clone(),
                "--project".to_string(),
                "sec".to_string()
            ]),
            0
        );
        assert_eq!(
            cli_check(&[format!("--config={}", ps), "--project=sec".to_string()]),
            0
        );
        // unknown project still reports (exit 0), matching Python's --check
        assert_eq!(
            cli_check(&[
                "--config".to_string(),
                ps.clone(),
                "--project=nope".to_string()
            ]),
            0
        );
        // missing config refuses with exit 1
        assert_eq!(
            cli_check(&[
                "--config".to_string(),
                path_to_string(&d.join("missing.toml")).unwrap()
            ]),
            1
        );
        // install --check short-circuits to the same behavior (no preflight)
        assert_eq!(
            cli_install(&["--check".to_string(), "--config".to_string(), ps.clone()]),
            0
        );
        assert_eq!(
            cli_install(&[
                "--config".to_string(),
                path_to_string(&d.join("missing.toml")).unwrap(),
                "--check".to_string()
            ]),
            1
        );
    }

    #[test]
    fn main_cli_dispatches_provision_subcommands() {
        let d = temp_dir("prov-cli-");
        let cfg = crate::testutil::cfg_for(&d);
        assert_eq!(crate::cli(&cfg, &["version".to_string()]), 0);
        assert_eq!(
            crate::cli(&cfg, &["check".to_string(), "--help".to_string()]),
            0
        );
        assert_eq!(
            crate::cli(&cfg, &["preflight".to_string(), "--help".to_string()]),
            0
        );
        assert_eq!(
            crate::cli(&cfg, &["install".to_string(), "--help".to_string()]),
            0
        );
        assert_eq!(
            crate::cli(
                &cfg,
                &["enable".to_string(), "--list-capabilities".to_string()]
            ),
            0
        );
        assert_eq!(
            crate::cli(
                &cfg,
                &["install".to_string(), "--list-capabilities".to_string()]
            ),
            0
        );
        assert_eq!(crate::cli(&cfg, &["bogus".to_string()]), 2);
    }
}
