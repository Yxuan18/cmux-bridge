//! Black-box ACP tests for the built binary, using only public stdio/CLI
//! interfaces and a fake cmux executable. Python's tests/test_rust_acp.py
//! remains the broader differential oracle; these tests keep a Rust-native
//! smoke/regression layer in `cargo test`.

use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const SID: &str = "11111111-2222-3333-4444-555555555555";
const SFACE: &str = "AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE";

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_cmux-bridge")
}

fn temp_dir(prefix: &str) -> PathBuf {
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let d = std::env::temp_dir().join(format!("{}{}-{}", prefix, std::process::id(), n));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

fn write_file(path: &Path, content: &str) {
    fs::write(path, content).unwrap();
}

struct World {
    dir: PathBuf,
    cmux: PathBuf,
    child: Child,
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn make_world() -> World {
    let dir = temp_dir("cmux-bridge-rs-blackbox-");
    let link = dir.join("claude");
    std::os::unix::fs::symlink("/bin/sleep", &link).unwrap();
    let child = Command::new(&link)
        .arg("30")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let pid = child.id() as i64;

    let cmux = dir.join("cmux");
    let body = format!(
        r#"#!/bin/sh
d="{}"
printf '%s\n' "$*" >> "$d/log"
case "$1" in
  sessions) cat "$d/sessions.json" ;;
  rpc)
    sid=$(printf '%s' "$3" | sed -n 's/.*"surface_id"[ ]*:[ ]*"\([^"]*\)".*/\1/p')
    if [ -f "$d/state_$sid.json" ]; then cat "$d/state_$sid.json"; else printf 'Error: not_found: gone\n' >&2; exit 1; fi ;;
  paste) cat > "$d/paste_stdin"; cat "$d/paste_lines.jsonl" >> "$d/transcript.jsonl" ;;
  events) printf '%s\n' '{{"type":"ack","resume":{{"next_seq":100}}}}'; exec sleep 30 ;;
  send-key) exit 0 ;;
esac
"#,
        dir.display()
    );
    write_file(&cmux, &body);
    fs::set_permissions(&cmux, fs::Permissions::from_mode(0o755)).unwrap();

    let transcript = dir.join("transcript.jsonl");
    write_file(&transcript, "");
    let sessions = json!({"sessions": [{
        "agent": "claude", "active_for_surface": true,
        "session_id": SID, "surface_id": SFACE, "workspace_id": "W",
        "cwd": "/Users/xuan/SEC/chat", "pid": pid, "agent_lifecycle": "idle",
        "updated_at_unix": 1798350000.0, "transcript_path": transcript
    }]});
    write_file(&dir.join("sessions.json"), &sessions.to_string());
    write_file(
        &dir.join(format!("state_{}.json", SFACE)),
        &json!({"surface_id": SFACE, "state": "empty", "lifecycle": "idle", "agent": true})
            .to_string(),
    );
    let reply = [
        json!({"type": "user", "uuid": "u1", "message": {"role": "user", "content": "hello"}}),
        json!({"type": "assistant", "uuid": "a1", "message": {"role": "assistant", "stop_reason": "end_turn", "content": [{"type": "text", "text": "PONG"}]}}),
    ];
    write_file(
        &dir.join("paste_lines.jsonl"),
        &format!("{}\n{}\n", reply[0], reply[1]),
    );
    World { dir, cmux, child }
}

fn apply_env(cmd: &mut Command, w: &World) {
    cmd.env("CMUX_BRIDGE_CMUX_BIN", &w.cmux)
        .env("CMUX_BRIDGE_CMUX_SOCKET", "")
        .env("CMUX_BRIDGE_STATE_DIR", w.dir.join("state"))
        .env("CMUX_BRIDGE_CONFIG", "")
        .env("CMUX_BRIDGE_REPLY_TAG", "off");
}

struct AcpProc {
    child: Child,
    stdin: ChildStdin,
    rx: mpsc::Receiver<Value>,
    seen: Vec<Value>,
}

impl AcpProc {
    fn start(w: &World) -> AcpProc {
        let mut cmd = Command::new(bin());
        apply_env(&mut cmd, w);
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Ok(v) = serde_json::from_str::<Value>(&line) {
                    if tx.send(v).is_err() {
                        break;
                    }
                }
            }
        });
        AcpProc {
            child,
            stdin,
            rx,
            seen: Vec::new(),
        }
    }

    fn request(&mut self, req: Value, timeout: Duration) -> Value {
        self.stdin
            .write_all((serde_json::to_string(&req).unwrap() + "\n").as_bytes())
            .unwrap();
        self.stdin.flush().unwrap();
        let id = req.get("id").cloned().unwrap_or(Value::Null);
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(pos) = self.seen.iter().position(|m| {
                m.get("id") == Some(&id) && (m.get("result").is_some() || m.get("error").is_some())
            }) {
                return self.seen.remove(pos);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "timeout waiting for id={}", id);
            let msg = self
                .rx
                .recv_timeout(left)
                .unwrap_or_else(|_| panic!("stdout closed while waiting for id={}", id));
            self.seen.push(msg);
        }
    }

    fn chunks(&self) -> Vec<String> {
        self.seen
            .iter()
            .filter(|m| m.get("method").and_then(Value::as_str) == Some("session/update"))
            .filter_map(|m| {
                m.pointer("/params/update/content/text")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .collect()
    }

    fn finish(mut self, timeout: Duration) {
        drop(self.stdin);
        let deadline = Instant::now() + timeout;
        loop {
            match self.child.try_wait().unwrap() {
                Some(status) => {
                    assert!(status.success(), "ACP process exited with {:?}", status);
                    return;
                }
                None if Instant::now() >= deadline => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    panic!("ACP process did not exit within {:?}", timeout);
                }
                None => thread::sleep(Duration::from_millis(10)),
            }
        }
    }
}

#[test]
fn acp_initialize_list_resume_prompt_read() {
    let w = make_world();
    let mut p = AcpProc::start(&w);
    let r = p.request(
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}}),
        Duration::from_secs(5),
    );
    assert_eq!(r["result"]["protocolVersion"], 1);
    let r = p.request(
        json!({"jsonrpc":"2.0","id":2,"method":"session/list","params":{}}),
        Duration::from_secs(5),
    );
    assert_eq!(r["result"]["sessions"][0]["sessionId"], SID);
    assert_eq!(r["result"]["sessions"][0]["title"], "chat · 💤 等待输入");
    let r = p.request(
        json!({"jsonrpc":"2.0","id":3,"method":"session/resume","params":{"sessionId":SID}}),
        Duration::from_secs(5),
    );
    assert_eq!(r["result"]["sessionId"], SID);
    let r = p.request(json!({"jsonrpc":"2.0","id":4,"method":"session/prompt","params":{"sessionId":SID,"prompt":[{"type":"text","text":"hello"}]}}), Duration::from_secs(10));
    assert_eq!(r["result"]["stopReason"], "end_turn");
    let r = p.request(json!({"jsonrpc":"2.0","id":5,"method":"session/prompt","params":{"sessionId":SID,"prompt":[{"type":"text","text":"/read 2"}]}}), Duration::from_secs(5));
    assert_eq!(r["result"]["stopReason"], "end_turn");
    let chunks = p.chunks();
    assert!(chunks.iter().any(|c| c == "PONG"), "{:?}", chunks);
    assert!(
        chunks
            .iter()
            .any(|c| c.starts_with("📋 「chat」 · 💤 等待输入 · 最近 2 条：")),
        "{:?}",
        chunks
    );
    p.finish(Duration::from_secs(5));

    assert_eq!(
        fs::read_to_string(w.dir.join("paste_stdin")).unwrap(),
        "hello"
    );
    let log = fs::read_to_string(w.dir.join("log")).unwrap_or_default();
    assert!(log.contains("paste --surface"), "{}", log);
    let sessions_calls = log
        .lines()
        .filter(|l| l.split_whitespace().next() == Some("sessions"))
        .count();
    // Only session/list calls `cmux sessions list`; session/resume reuses the
    // revalidated location cache written by session/list, and prompt/read reuse
    // the in-process resume hint.
    assert_eq!(
        sessions_calls, 1,
        "resume/prompt/read must not list sessions again: {}",
        log
    );
}

#[test]
fn cli_version_and_list_use_fake_cmux() {
    let w = make_world();
    let mut cmd = Command::new(bin());
    apply_env(&mut cmd, &w);
    let out = cmd.arg("version").output().unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "0.1.0");

    let mut cmd = Command::new(bin());
    apply_env(&mut cmd, &w);
    let out = cmd.arg("list").output().unwrap();
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("01. chat · 等待输入"), "{}", text);
    assert!(text.contains("session=11111111"), "{}", text);
}

#[test]
fn binary_rejects_unknown_subcommand() {
    let out = Command::new(bin())
        .arg("definitely-not-a-command")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
}
