//! Read Claude Code transcript JSONL (structured replies, no TUI parsing).
//!
//! Two access patterns, both bounded by MAX_TAIL_BYTES:
//!   - `read_from(path, offset)`: parse complete lines appended after a captured
//!     size (used while a turn is running; a turn only touches new bytes).
//!   - `ReverseRecords`: yield records newest-first in 64 KB chunks (used for
//!     "last reply" / /read; stops at the first match instead of parsing the
//!     whole tail).

use serde_json::Value;
use std::collections::VecDeque;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};

pub const MAX_TAIL_BYTES: u64 = 2 * 1024 * 1024;
pub const CHUNK: usize = 64 * 1024;
const RECENT_TASK_MAX_BYTES: u64 = 256 * 1024;

pub const EMPTY_SUMMARY: &str = "（最近没有可显示的对话记录）";

pub fn size(path: &str) -> u64 {
    std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

fn is_ws(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
}

fn trim_ascii(mut b: &[u8]) -> &[u8] {
    while let Some((&first, rest)) = b.split_first() {
        if is_ws(first) {
            b = rest;
        } else {
            break;
        }
    }
    while let Some((&last, rest)) = b.split_last() {
        if is_ws(last) {
            b = rest;
        } else {
            break;
        }
    }
    b
}

/// Parse complete JSONL records appended after byte `offset`.
///
/// Returns (entries, new_offset). A trailing partial line (the writer mid-flush)
/// is left unconsumed so the next call sees it whole. A shrunk file (rotated or
/// rewritten) restarts from 0.
pub fn read_from(path: &str, offset: u64) -> (Vec<Value>, u64) {
    let st = match std::fs::metadata(path) {
        Ok(m) => m.len(),
        Err(_) => return (Vec::new(), offset),
    };
    let mut offset = offset;
    if st < offset {
        offset = 0;
    }
    if st == offset {
        return (Vec::new(), offset);
    }
    let mut f = match File::open(path) {
        Ok(f) => f,
        Err(_) => return (Vec::new(), offset),
    };
    if f.seek(SeekFrom::Start(offset)).is_err() {
        return (Vec::new(), offset);
    }
    let mut data = vec![0u8; (st - offset) as usize];
    if f.read_exact(&mut data).is_err() {
        return (Vec::new(), offset);
    }
    let end = match data.iter().rposition(|&b| b == b'\n') {
        Some(i) => i,
        None => return (Vec::new(), offset),
    };
    let complete = &data[..=end];
    let new_offset = offset + complete.len() as u64;
    let mut entries: Vec<Value> = Vec::new();
    for line in complete.split(|&b| b == b'\n') {
        let line = trim_ascii(line);
        if line.is_empty() {
            continue;
        }
        if let Ok(v) = serde_json::from_slice::<Value>(line) {
            if v.is_object() {
                entries.push(v);
            }
        }
    }
    (entries, new_offset)
}

/// Parsed JSON records from the end of the file backwards.
pub struct ReverseRecords {
    file: Option<File>,
    pos: u64,
    end: u64,
    buf: Vec<u8>,
    chunk: usize,
    max_bytes: u64,
    pending: VecDeque<Value>,
    done: bool,
}

impl ReverseRecords {
    pub fn new(path: &str, chunk: usize, max_bytes: u64) -> ReverseRecords {
        let mut r = ReverseRecords {
            file: None,
            pos: 0,
            end: 0,
            buf: Vec::new(),
            chunk: chunk.max(1),
            max_bytes,
            pending: VecDeque::new(),
            done: false,
        };
        match File::open(path) {
            Ok(mut f) => match f.seek(SeekFrom::End(0)) {
                Ok(p) => {
                    r.pos = p;
                    r.end = p;
                    r.file = Some(f);
                }
                Err(_) => r.done = true,
            },
            Err(_) => r.done = true,
        }
        r
    }

    fn fill(&mut self) {
        while self.pending.is_empty() && !self.done {
            if self.pos == 0 {
                self.done = true;
                break;
            }
            let read_so_far = self.end - self.pos;
            if read_so_far >= self.max_bytes {
                self.done = true;
                break;
            }
            let remaining = self.max_bytes - read_so_far;
            let n = (self.chunk as u64).min(self.pos).min(remaining) as usize;
            if n == 0 {
                self.done = true;
                break;
            }
            self.pos -= n as u64;
            let mut chunk_buf = vec![0u8; n];
            let Some(f) = self.file.as_mut() else {
                self.done = true;
                break;
            };
            if f.seek(SeekFrom::Start(self.pos)).is_err() {
                self.done = true;
                break;
            }
            if f.read_exact(&mut chunk_buf).is_err() {
                self.done = true;
                break;
            }
            let mut new_buf = chunk_buf;
            new_buf.extend_from_slice(&self.buf);
            self.buf = new_buf;
            let mut parsed: Vec<Value> = Vec::new();
            let first_len: usize;
            {
                let lines: Vec<&[u8]> = self.buf.split(|&b| b == b'\n').collect();
                first_len = lines[0].len();
                let complete: &[&[u8]] = if self.pos == 0 {
                    &lines[..]
                } else {
                    &lines[1..]
                };
                for ln in complete.iter().rev() {
                    let ln = trim_ascii(ln);
                    if ln.is_empty() {
                        continue;
                    }
                    if let Ok(v) = serde_json::from_slice::<Value>(ln) {
                        if v.is_object() {
                            parsed.push(v);
                        }
                    }
                }
            }
            for v in parsed {
                self.pending.push_back(v);
            }
            if self.pos == 0 {
                self.buf.clear();
            } else {
                self.buf.truncate(first_len);
            }
        }
    }
}

impl Iterator for ReverseRecords {
    type Item = Value;

    fn next(&mut self) -> Option<Value> {
        if self.pending.is_empty() {
            self.fill();
        }
        self.pending.pop_front()
    }
}

#[allow(dead_code)]
pub fn iter_records_reverse(path: &str, chunk: usize, max_bytes: u64) -> ReverseRecords {
    ReverseRecords::new(path, chunk, max_bytes)
}

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().map(|x| x != 0.0).unwrap_or(true),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

fn text_blocks(content: &Value, sep: &str) -> String {
    match content {
        Value::Array(arr) => {
            let mut parts: Vec<String> = Vec::new();
            for block in arr {
                if block.get("type").and_then(Value::as_str) == Some("text") {
                    if let Some(t) = block.get("text").and_then(Value::as_str) {
                        let t = t.trim();
                        if !t.is_empty() {
                            parts.push(t.to_string());
                        }
                    }
                }
            }
            parts.join(sep)
        }
        _ => String::new(),
    }
}

/// Tool progress extracted from transcript records for ACP session/update.
/// We intentionally carry only tool identity, a bounded/redacted input (done
/// at the ACP layer) and failure status — never tool result text.
#[derive(Debug, Clone, PartialEq)]
pub enum ToolEvent {
    Use {
        id: String,
        name: String,
        input: Value,
    },
    Failed {
        id: String,
    },
}

/// Tool uses and failed tool results in one transcript record. Sidechain
/// (subagent) records are skipped, matching final-answer extraction.
pub fn tool_events(entry: &Value) -> Vec<ToolEvent> {
    if truthy(entry.get("isSidechain")) {
        return Vec::new();
    }
    let typ = entry.get("type").and_then(Value::as_str);
    let Some(content) = entry
        .get("message")
        .and_then(|m| m.get("content"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    match typ {
        Some("assistant") => {
            for block in content {
                if block.get("type").and_then(Value::as_str) != Some("tool_use") {
                    continue;
                }
                let id = block
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let name = block
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string();
                if id.is_empty() || name.is_empty() {
                    continue;
                }
                let input = block
                    .get("input")
                    .filter(|v| v.is_object())
                    .cloned()
                    .unwrap_or_else(|| Value::Object(Default::default()));
                out.push(ToolEvent::Use { id, name, input });
            }
        }
        Some("user") => {
            for block in content {
                if block.get("type").and_then(Value::as_str) != Some("tool_result") {
                    continue;
                }
                let id = block
                    .get("tool_use_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string();
                if id.is_empty() {
                    continue;
                }
                if block
                    .get("is_error")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    out.push(ToolEvent::Failed { id });
                }
            }
        }
        _ => {}
    }
    out
}

pub fn assistant_text(msg: &Value) -> String {
    match msg.get("content") {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(v @ Value::Array(_)) => text_blocks(v, "\n\n"),
        _ => String::new(),
    }
}

pub fn user_text(entry: &Value) -> String {
    let Some(msg) = entry.get("message") else {
        return String::new();
    };
    if !msg.is_object() {
        return String::new();
    }
    match msg.get("content") {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(v @ Value::Array(_)) => text_blocks(v, "\n").trim().to_string(),
        _ => String::new(),
    }
}

/// System-injected user-role text (not something a person typed).
pub fn is_injected(text: &str) -> bool {
    text.starts_with('<') || text.starts_with("[Request interrupted")
}

fn uuid_str(entry: &Value) -> String {
    match entry.get("uuid") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => {
            if *b {
                "True".to_string()
            } else {
                String::new()
            }
        }
        _ => String::new(),
    }
}

fn final_of_entry(entry: &Value) -> Option<(String, String)> {
    if entry.get("type").and_then(Value::as_str) != Some("assistant") {
        return None;
    }
    if truthy(entry.get("isSidechain")) {
        return None;
    }
    let msg = entry.get("message")?;
    if !msg.is_object() {
        return None;
    }
    if msg.get("stop_reason").and_then(Value::as_str) != Some("end_turn") {
        return None;
    }
    let text = assistant_text(msg);
    if text.is_empty() {
        return None;
    }
    Some((uuid_str(entry), text))
}

fn user_candidate(entry: &Value) -> Option<String> {
    if entry.get("type").and_then(Value::as_str) != Some("user") {
        return None;
    }
    if truthy(entry.get("isSidechain")) {
        return None;
    }
    let txt = user_text(entry);
    if !txt.is_empty() && !is_injected(&txt) {
        Some(txt)
    } else {
        None
    }
}

/// (uuid, text) of the last completed assistant answer among `entries`.
pub fn last_final(entries: &[Value]) -> (String, String) {
    for entry in entries.iter().rev() {
        if let Some(hit) = final_of_entry(entry) {
            return hit;
        }
    }
    (String::new(), String::new())
}

#[allow(dead_code)]
pub fn last_final_text(path: &str) -> (String, String) {
    for entry in ReverseRecords::new(path, CHUNK, MAX_TAIL_BYTES) {
        if let Some(hit) = final_of_entry(&entry) {
            return hit;
        }
    }
    (String::new(), String::new())
}

/// The last real user prompt in `entries` (skips injected text and tool_result).
pub fn last_user_text_in(entries: &[Value]) -> String {
    for entry in entries.iter().rev() {
        if let Some(txt) = user_candidate(entry) {
            return txt;
        }
    }
    String::new()
}

#[allow(dead_code)]
pub fn last_user_text(path: &str) -> String {
    for entry in ReverseRecords::new(path, CHUNK, MAX_TAIL_BYTES) {
        if let Some(txt) = user_candidate(&entry) {
            return txt;
        }
    }
    String::new()
}

/// Short one-line hint from the last real user prompt, for the session list.
/// Bounded to the transcript tail (256 KiB) so /list stays cheap; returns ""
/// when nothing suitable is found.
pub fn recent_task(path: &str, max_chars: usize) -> String {
    if path.is_empty() || max_chars == 0 {
        return String::new();
    }
    for entry in ReverseRecords::new(path, CHUNK, RECENT_TASK_MAX_BYTES) {
        let Some(txt) = user_candidate(&entry) else {
            continue;
        };
        if txt.starts_with("[Image:") || txt.starts_with("[File:") {
            continue;
        }
        let txt = txt.split_whitespace().collect::<Vec<_>>().join(" ");
        if txt.is_empty() {
            continue;
        }
        if txt.chars().count() > max_chars {
            if max_chars == 1 {
                return "…".to_string();
            }
            let prefix: String = txt.chars().take(max_chars - 1).collect();
            return format!("{}…", prefix.trim_end());
        }
        return txt;
    }
    String::new()
}

/// (item_count, text) — count drives the header, so it must not depend on
/// how many blank lines the assistant text itself contains.
pub fn summary_with_count(path: &str, n: usize, max_chars: usize) -> (usize, String) {
    let mut items: Vec<(&'static str, String)> = Vec::new();
    for entry in ReverseRecords::new(path, CHUNK, MAX_TAIL_BYTES) {
        if truthy(entry.get("isSidechain")) {
            continue;
        }
        match entry.get("type").and_then(Value::as_str) {
            Some("assistant") => {
                if let Some(msg) = entry.get("message") {
                    if msg.is_object() {
                        let txt = assistant_text(msg);
                        if !txt.is_empty() {
                            items.push(("Claude", txt));
                        }
                    }
                }
            }
            Some("user") => {
                let txt = user_text(&entry);
                if !txt.is_empty() && !is_injected(&txt) {
                    items.push(("你", txt));
                }
            }
            _ => {}
        }
        if items.len() >= n {
            break;
        }
    }
    items.reverse();
    if items.is_empty() {
        return (0, EMPTY_SUMMARY.to_string());
    }
    let mut lines: Vec<String> = Vec::with_capacity(items.len());
    for (who, txt) in &items {
        let txt = txt.trim();
        let shown = if txt.chars().count() > max_chars {
            let mut s: String = txt.chars().take(max_chars).collect();
            s.push('…');
            s
        } else {
            txt.to_string()
        };
        lines.push(format!("{}：{}", who, shown));
    }
    (items.len(), lines.join("\n\n"))
}

/// Recent human-visible exchange for /read. Reads the transcript, not the screen.
#[allow(dead_code)]
pub fn summary(path: &str, n: usize, max_chars: usize) -> String {
    summary_with_count(path, n, max_chars).1
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{temp_dir, write_file};
    use serde_json::json;
    use std::fs::OpenOptions;
    use std::io::Write;

    fn user1() -> Value {
        json!({"type": "user", "uuid": "u1", "message": {"role": "user", "content": "请仅回复 PONG，不调用任何工具，不修改任何文件。"}})
    }
    fn think() -> Value {
        json!({"type": "assistant", "uuid": "a0", "message": {"role": "assistant", "stop_reason": "end_turn", "content": [{"type": "thinking", "thinking": "..."}]}})
    }
    fn text() -> Value {
        json!({"type": "assistant", "uuid": "a1", "message": {"role": "assistant", "stop_reason": "end_turn", "content": [{"type": "text", "text": "PONG"}]}})
    }
    fn tooluse() -> Value {
        json!({"type": "assistant", "uuid": "a2", "message": {"role": "assistant", "stop_reason": "tool_use", "content": [{"type": "text", "text": "让我问你"}, {"type": "tool_use", "id": "t1", "name": "AskUserQuestion", "input": {}}]}})
    }
    fn toolresult() -> Value {
        json!({"type": "user", "uuid": "u2", "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": "The user doesn't want to proceed"}]}})
    }
    fn interrupted() -> Value {
        json!({"type": "user", "uuid": "u3", "message": {"role": "user", "content": "[Request interrupted by user for tool use]"}})
    }
    fn hookfeedback() -> Value {
        json!({"type": "user", "uuid": "u4", "message": {"role": "user", "content": "<task-notification>\n<summary>Stop hook feedback</summary>\n</task-notification>"}})
    }
    fn sidechain() -> Value {
        json!({"type": "assistant", "uuid": "a9", "isSidechain": true, "message": {"role": "assistant", "stop_reason": "end_turn", "content": [{"type": "text", "text": "subagent answer"}]}})
    }

    fn write_rows(dir: &std::path::Path, rows: &[Value]) -> String {
        let p = dir.join(format!("t-{}.jsonl", rand_suffix()));
        let mut s = String::new();
        for r in rows {
            s.push_str(&serde_json::to_string(r).unwrap());
            s.push('\n');
        }
        write_file(&p, &s);
        p.to_string_lossy().into_owned()
    }

    fn rand_suffix() -> u64 {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(1);
        N.fetch_add(1, Ordering::Relaxed)
    }

    #[test]
    fn last_final_skips_thinking_only_entry() {
        let dir = temp_dir("cmux-bridge-rs-tr-");
        let p = write_rows(&dir, &[user1(), think(), text()]);
        assert_eq!(last_final_text(&p), ("a1".to_string(), "PONG".to_string()));
    }

    #[test]
    fn last_final_ignores_tool_use_and_sidechain() {
        let dir = temp_dir("cmux-bridge-rs-tr-");
        let p = write_rows(
            &dir,
            &[
                user1(),
                text(),
                tooluse(),
                toolresult(),
                interrupted(),
                sidechain(),
            ],
        );
        assert_eq!(last_final_text(&p), ("a1".to_string(), "PONG".to_string()));
    }

    #[test]
    fn last_final_empty_when_no_end_turn_text() {
        let dir = temp_dir("cmux-bridge-rs-tr-");
        let p = write_rows(&dir, &[user1(), tooluse()]);
        assert_eq!(last_final_text(&p), (String::new(), String::new()));
    }

    #[test]
    fn missing_file_is_empty() {
        assert_eq!(
            last_final_text("/nonexistent/x.jsonl"),
            (String::new(), String::new())
        );
        assert_eq!(size("/nonexistent/x.jsonl"), 0);
        assert_eq!(ReadFromMissingHelper::check(), 0);
    }

    struct ReadFromMissingHelper;
    impl ReadFromMissingHelper {
        fn check() -> usize {
            let (e, off) = read_from("/nonexistent/x.jsonl", 0);
            assert_eq!(off, 0);
            e.len()
        }
    }

    #[test]
    fn summary_skips_injected_and_tool_results() {
        let dir = temp_dir("cmux-bridge-rs-tr-");
        let p = write_rows(
            &dir,
            &[
                user1(),
                text(),
                toolresult(),
                interrupted(),
                hookfeedback(),
                sidechain(),
            ],
        );
        let s = summary(&p, 10, 800);
        assert!(s.contains("你：请仅回复 PONG"));
        assert!(s.contains("Claude：PONG"));
        assert!(!s.contains("Stop hook feedback"));
        assert!(!s.contains("Request interrupted"));
        assert!(!s.contains("subagent answer"));
        assert!(!s.contains("tool_result"));
    }

    #[test]
    fn summary_limit_n() {
        let dir = temp_dir("cmux-bridge-rs-tr-");
        let p = write_rows(&dir, &[user1(), text(), text()]);
        let s = summary(&p, 1, 800);
        assert_eq!(s.matches("Claude：").count(), 1);
    }

    #[test]
    fn summary_count_is_items_not_blank_lines() {
        let dir = temp_dir("cmux-bridge-rs-tr-");
        let multi = json!({"type": "assistant", "uuid": "a2", "message": {"role": "assistant", "stop_reason": "end_turn", "content": [{"type": "text", "text": "第一段\n\n第二段"}]}});
        let p = write_rows(&dir, &[user1(), multi]);
        let (count, s) = summary_with_count(&p, 10, 800);
        assert_eq!(count, 2);
        assert!(s.contains("第一段"));
    }

    #[test]
    fn summary_truncates_by_chars() {
        let dir = temp_dir("cmux-bridge-rs-tr-");
        let long = "汉".repeat(10);
        let a = json!({"type": "assistant", "uuid": "a1", "message": {"role": "assistant", "stop_reason": "end_turn", "content": [{"type": "text", "text": long}]}});
        let p = write_rows(&dir, &[a]);
        let (_, s) = summary_with_count(&p, 10, 4);
        assert_eq!(s, "Claude：汉汉汉汉…");
    }

    #[test]
    fn last_user_text_skips_injected() {
        let dir = temp_dir("cmux-bridge-rs-tr-");
        let p = write_rows(
            &dir,
            &[user1(), text(), toolresult(), interrupted(), hookfeedback()],
        );
        assert_eq!(
            last_user_text(&p),
            "请仅回复 PONG，不调用任何工具，不修改任何文件。"
        );
    }

    #[test]
    fn last_user_text_empty_when_only_injected() {
        let dir = temp_dir("cmux-bridge-rs-tr-");
        let p = write_rows(&dir, &[text(), toolresult(), interrupted(), hookfeedback()]);
        assert_eq!(last_user_text(&p), "");
    }

    #[test]
    fn read_from_waits_for_complete_line() {
        let dir = temp_dir("cmux-bridge-rs-tr-");
        let p = dir.join("inc.jsonl");
        write_file(&p, "");
        let ps = p.to_string_lossy().into_owned();
        let a = json!({"type": "user", "uuid": "u1", "message": {"role": "user", "content": "hi"}});
        let b = json!({"type": "assistant", "uuid": "a1", "message": {"role": "assistant", "stop_reason": "end_turn", "content": [{"type": "text", "text": "PONG"}]}});
        let base = size(&ps);
        let line_a = format!("{}\n", serde_json::to_string(&a).unwrap());
        let line_b = serde_json::to_string(&b).unwrap();
        {
            let mut f = OpenOptions::new().append(true).open(&p).unwrap();
            f.write_all(line_a.as_bytes()).unwrap();
            f.write_all(&line_b.as_bytes()[..10]).unwrap();
        }
        let (got, off) = read_from(&ps, base);
        assert_eq!(
            got.iter()
                .map(|g| g["uuid"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["u1"]
        );
        assert_eq!(off, base + line_a.len() as u64);
        {
            let mut f = OpenOptions::new().append(true).open(&p).unwrap();
            f.write_all(line_b.as_bytes()[10..].as_ref()).unwrap();
            f.write_all(b"\n").unwrap();
        }
        let (got2, off2) = read_from(&ps, off);
        assert_eq!(
            got2.iter()
                .map(|g| g["uuid"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["a1"]
        );
        assert_eq!(off2, size(&ps));
        let (got3, off3) = read_from(&ps, off2);
        assert!(got3.is_empty());
        assert_eq!(off3, off2);
    }

    #[test]
    fn read_from_restarts_after_truncation() {
        let dir = temp_dir("cmux-bridge-rs-tr-");
        let p = dir.join("trunc.jsonl");
        write_file(
            &p,
            &format!(
                "{}\n",
                serde_json::json!({"type": "user", "uuid": "u1", "pad": "x".repeat(50)})
            ),
        );
        let ps = p.to_string_lossy().into_owned();
        let (_, off) = read_from(&ps, 0);
        assert_eq!(off, size(&ps));
        write_file(
            &p,
            &format!("{}\n", serde_json::json!({"type": "user", "uuid": "u2"})),
        );
        let (got, _) = read_from(&ps, off);
        assert_eq!(
            got.iter()
                .map(|g| g["uuid"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["u2"]
        );
    }

    #[test]
    fn reverse_scan_carries_lines_larger_than_chunk() {
        let dir = temp_dir("cmux-bridge-rs-tr-");
        let p = write_rows(
            &dir,
            &[
                json!({"type": "user", "uuid": "u1", "message": {"role": "user", "content": "hi"}}),
                json!({"type": "assistant", "uuid": "big", "message": {"role": "assistant", "stop_reason": "end_turn", "content": [{"type": "text", "text": "x".repeat(5000)}]}}),
                json!({"type": "user", "uuid": "u2", "message": {"role": "user", "content": "bye"}}),
            ],
        );
        let got: Vec<String> = iter_records_reverse(&p, 37, MAX_TAIL_BYTES)
            .map(|g| g["uuid"].as_str().unwrap_or("").to_string())
            .collect();
        assert_eq!(got, vec!["u2", "big", "u1"]);
        let (u, t) = last_final_text(&p);
        assert_eq!(u, "big");
        assert_eq!(t.chars().count(), 5000);
    }

    #[test]
    fn reverse_scan_empty_and_missing() {
        let dir = temp_dir("cmux-bridge-rs-tr-");
        let p = dir.join("empty.jsonl");
        write_file(&p, "");
        let ps = p.to_string_lossy().into_owned();
        assert_eq!(iter_records_reverse(&ps, CHUNK, MAX_TAIL_BYTES).count(), 0);
        assert_eq!(
            iter_records_reverse("/nonexistent/x.jsonl", CHUNK, MAX_TAIL_BYTES).count(),
            0
        );
    }

    #[test]
    fn reverse_scan_respects_max_bytes() {
        let dir = temp_dir("cmux-bridge-rs-tr-");
        let mut rows: Vec<Value> = Vec::new();
        for i in 0..10 {
            rows.push(json!({"type": "user", "uuid": format!("u{}", i), "message": {"role": "user", "content": "x".repeat(200)}}));
        }
        let p = write_rows(&dir, &rows);
        let got: Vec<String> = iter_records_reverse(&p, CHUNK, 600)
            .map(|g| g["uuid"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(got, vec!["u9", "u8"]);
    }
}
