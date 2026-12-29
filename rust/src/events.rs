//! Blocking subscriptions: the `cmux events` stream and a transcript file watch.

use crate::config::Config;
use crate::discovery::cmux_socket;
use crate::util::{run, RunError};
use serde_json::Value;
use std::ffi::CString;
use std::io::{BufRead, BufReader, Read};
use std::net::Shutdown;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Messages that wake the turn-wait loop from any of its sources.
#[derive(Debug, Clone)]
pub enum Wake {
    Event { gen: u64, ev: Value },
    StreamClosed { gen: u64 },
    File,
    Cancel,
}

static GEN: AtomicU64 = AtomicU64::new(1);
pub fn next_gen() -> u64 {
    GEN.fetch_add(1, Ordering::Relaxed)
}

pub fn snapshot_latest_seq(cfg: &Config) -> Result<Option<i64>, RunError> {
    let argv = vec![
        cfg.cmux_bin.clone(),
        "events".to_string(),
        "--snapshot".to_string(),
    ];
    let cp = run(&argv, Some(cfg.cs_timeout), None)?;
    if cp.returncode != 0 {
        return Ok(None);
    }
    let d: Value = {
        let src = if cp.stdout.is_empty() {
            "null"
        } else {
            cp.stdout.as_str()
        };
        match serde_json::from_str(src) {
            Ok(v) => v,
            Err(_) => return Ok(None),
        }
    };
    Ok(d.get("resume")
        .and_then(|r| r.get("latest_seq"))
        .and_then(Value::as_i64))
}

fn spawn_reader<R: Read + Send + 'static>(
    input: R,
    gen: u64,
    tx: Sender<Wake>,
    ack: Arc<Mutex<Option<Value>>>,
    ack_ready: Arc<(Mutex<bool>, Condvar)>,
) -> JoinHandle<()> {
    thread::spawn(move || {
        let rdr = BufReader::new(input);
        for line in rdr.lines() {
            let Ok(line) = line else { break };
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let Ok(ev) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            if !ev.is_object() {
                continue;
            }
            match ev.get("type").and_then(Value::as_str) {
                Some("ack") => {
                    *ack.lock().unwrap_or_else(|e| e.into_inner()) = Some(ev);
                    let (l, cv) = &*ack_ready;
                    *l.lock().unwrap_or_else(|e| e.into_inner()) = true;
                    cv.notify_all();
                }
                Some("event") => {
                    let _ = tx.send(Wake::Event { gen, ev });
                }
                // heartbeats and unknown frames are intentionally ignored.
                _ => {}
            }
        }
        {
            // unblock a waiter even if the stream never acks
            let (l, cv) = &*ack_ready;
            *l.lock().unwrap_or_else(|e| e.into_inner()) = true;
            cv.notify_all();
        }
        let _ = tx.send(Wake::StreamClosed { gen }); // EOF sentinel: stream closed
    })
}

/// `cmux events` read line by line in a thread.
///
/// after_seq=None subscribes from "now": the server's ack frame (first frame,
/// ~15 ms; ~1 ms natively) carries `resume.next_seq`; wait_ack() blocks until
/// it is parsed. after_seq=<n> replays retained events after n first.
///
/// Native v2 socket first (no process spawn); any failure falls back to the
/// `cmux events` CLI, preserving the old behavior/version compatibility.
pub struct EventStream {
    pub gen: u64,
    child: Option<Child>,
    shutdown: Option<UnixStream>,
    reader: Option<JoinHandle<()>>,
    ack: Arc<Mutex<Option<Value>>>,
    ack_ready: Arc<(Mutex<bool>, Condvar)>,
    exited: bool,
}

impl EventStream {
    pub fn open(
        cfg: &Config,
        after_seq: Option<i64>,
        gen: u64,
        tx: Sender<Wake>,
    ) -> std::io::Result<EventStream> {
        if let Ok(native) = cmux_socket::open_events(cfg, after_seq) {
            let ack = Arc::new(Mutex::new(Some(native.ack)));
            let ack_ready = Arc::new((Mutex::new(true), Condvar::new()));
            let reader = spawn_reader(native.reader, gen, tx, ack.clone(), ack_ready.clone());
            return Ok(EventStream {
                gen,
                child: None,
                shutdown: Some(native.shutdown),
                reader: Some(reader),
                ack,
                ack_ready,
                exited: false,
            });
        }
        let mut argv: Vec<String> = vec![cfg.cmux_bin.clone(), "events".to_string()];
        if let Some(seq) = after_seq {
            argv.push("--after".to_string());
            argv.push(seq.to_string());
        }
        argv.push("--no-heartbeat".to_string());
        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..]);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = cmd.spawn()?;
        let stdout = child.stdout.take().expect("piped stdout");
        let ack = Arc::new(Mutex::new(None));
        let ack_ready = Arc::new((Mutex::new(false), Condvar::new()));
        let reader = spawn_reader(stdout, gen, tx, ack.clone(), ack_ready.clone());
        Ok(EventStream {
            gen,
            child: Some(child),
            shutdown: None,
            reader: Some(reader),
            ack,
            ack_ready,
            exited: false,
        })
    }

    /// True when the subscription ack was received (next_seq is available).
    pub fn wait_ack(&self, timeout: Duration) -> bool {
        let (lock, cv) = &*self.ack_ready;
        let mut ready = lock.lock().unwrap_or_else(|e| e.into_inner());
        let deadline = Instant::now() + timeout;
        while !*ready {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let (g, res) = cv
                .wait_timeout(ready, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            ready = g;
            if res.timed_out() {
                break;
            }
        }
        if !*ready {
            return false;
        }
        drop(ready);
        self.next_seq().is_some()
    }

    pub fn next_seq(&self) -> Option<i64> {
        let ack = self.ack.lock().unwrap_or_else(|e| e.into_inner());
        ack.as_ref()?.get("resume")?.get("next_seq")?.as_i64()
    }

    pub fn exit(&mut self) {
        if self.exited {
            return;
        }
        self.exited = true;
        if let Some(s) = self.shutdown.take() {
            let _ = s.shutdown(Shutdown::Both);
        }
        if let Some(mut child) = self.child.take() {
            let pid = child.id() as i32;
            unsafe {
                libc::kill(pid, libc::SIGTERM);
            }
            let start = Instant::now();
            let mut delay = Duration::from_micros(500);
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) => {
                        if start.elapsed() >= Duration::from_secs(2) {
                            let _ = child.kill();
                            let _ = child.wait();
                            break;
                        }
                        thread::sleep(delay);
                        delay = (delay * 2).min(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        }
        if let Some(h) = self.reader.take() {
            let _ = h.join();
        }
    }
}

impl Drop for EventStream {
    fn drop(&mut self) {
        self.exit();
    }
}

/// Wake `on_change()` when a file is appended/rewritten, via kqueue (Darwin).
///
/// `FileWatch::start` returns None when kqueue is unavailable or the file
/// cannot be opened; callers then fall back to a timed re-check.
pub struct FileWatch {
    file_fd: Option<OwnedFd>,
    kq: Option<OwnedFd>,
    stop_r: Option<OwnedFd>,
    stop_w: Option<OwnedFd>,
    thread: Option<JoinHandle<()>>,
    stopped: bool,
}

impl FileWatch {
    pub fn start<F: Fn() + Send + 'static>(path: &str, on_change: F) -> Option<FileWatch> {
        let mut fw = FileWatch {
            file_fd: None,
            kq: None,
            stop_r: None,
            stop_w: None,
            thread: None,
            stopped: false,
        };
        let cpath = CString::new(path).ok()?;
        let file_fd = unsafe { libc::open(cpath.as_ptr(), libc::O_RDONLY) };
        if file_fd < 0 {
            return None;
        }
        fw.file_fd = Some(unsafe { OwnedFd::from_raw_fd(file_fd) });
        let kq_fd = unsafe { libc::kqueue() };
        if kq_fd < 0 {
            return None;
        }
        fw.kq = Some(unsafe { OwnedFd::from_raw_fd(kq_fd) });
        let mut pipe_fds = [0 as libc::c_int; 2];
        if unsafe { libc::pipe(pipe_fds.as_mut_ptr()) } != 0 {
            return None;
        }
        fw.stop_r = Some(unsafe { OwnedFd::from_raw_fd(pipe_fds[0]) });
        fw.stop_w = Some(unsafe { OwnedFd::from_raw_fd(pipe_fds[1]) });
        let kq_raw = kq_fd;
        let stop_r_raw = pipe_fds[0];
        let file_raw = file_fd;
        unsafe {
            let mut evs: [libc::kevent; 2] = std::mem::zeroed();
            evs[0].ident = file_raw as libc::uintptr_t;
            evs[0].filter = libc::EVFILT_VNODE;
            evs[0].flags = libc::EV_ADD | libc::EV_CLEAR;
            evs[0].fflags =
                libc::NOTE_WRITE | libc::NOTE_EXTEND | libc::NOTE_RENAME | libc::NOTE_DELETE;
            evs[1].ident = stop_r_raw as libc::uintptr_t;
            evs[1].filter = libc::EVFILT_READ;
            evs[1].flags = libc::EV_ADD | libc::EV_CLEAR;
            evs[1].fflags = 0;
            let r = libc::kevent(
                kq_raw,
                evs.as_ptr(),
                2,
                std::ptr::null_mut(),
                0,
                std::ptr::null(),
            );
            if r < 0 {
                return None;
            }
        }
        let thread = thread::spawn(move || {
            let mut evs: [libc::kevent; 4] = unsafe { std::mem::zeroed() };
            loop {
                let n = unsafe {
                    libc::kevent(
                        kq_raw,
                        std::ptr::null(),
                        0,
                        evs.as_mut_ptr(),
                        4,
                        std::ptr::null(),
                    )
                };
                if n < 0 {
                    let err = std::io::Error::last_os_error();
                    if err.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    return;
                }
                for ev in evs.iter().take(n as usize) {
                    if ev.ident as i32 == stop_r_raw {
                        return;
                    }
                    if ev.filter == libc::EVFILT_VNODE && ev.ident as i32 == file_raw {
                        on_change();
                    }
                }
            }
        });
        fw.thread = Some(thread);
        Some(fw)
    }

    pub fn stop(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        if let Some(w) = &self.stop_w {
            let b = b"x";
            unsafe {
                libc::write(w.as_raw_fd(), b.as_ptr() as *const libc::c_void, 1);
            }
        }
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
        self.kq = None;
        self.file_fd = None;
        self.stop_r = None;
        self.stop_w = None;
    }
}

impl Drop for FileWatch {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Block up to `timeout` for an append to `path` (kqueue one-shot).
///
/// Returns false on timeout or when kqueue is unavailable; the caller treats
/// both as "re-read the file now".
pub fn wait_file_change(path: &str, timeout: f64) -> bool {
    let t = timeout.max(0.0);
    let sleep_for = || thread::sleep(Duration::from_secs_f64(t));
    let cpath = match CString::new(path) {
        Ok(c) => c,
        Err(_) => {
            sleep_for();
            return false;
        }
    };
    let fd = unsafe { libc::open(cpath.as_ptr(), libc::O_RDONLY) };
    if fd < 0 {
        sleep_for(); // no event source yet: bounded wait for the file to appear
        return false;
    }
    let _fd_owned = unsafe { OwnedFd::from_raw_fd(fd) };
    let kq = unsafe { libc::kqueue() };
    if kq < 0 {
        sleep_for();
        return false;
    }
    let _kq_owned = unsafe { OwnedFd::from_raw_fd(kq) };
    let ts = libc::timespec {
        tv_sec: t.trunc() as libc::time_t,
        tv_nsec: (t.fract() * 1e9) as libc::c_long,
    };
    unsafe {
        let mut ev: libc::kevent = std::mem::zeroed();
        ev.ident = fd as libc::uintptr_t;
        ev.filter = libc::EVFILT_VNODE;
        ev.flags = libc::EV_ADD | libc::EV_CLEAR;
        ev.fflags = libc::NOTE_WRITE | libc::NOTE_EXTEND;
        if libc::kevent(kq, &ev, 1, std::ptr::null_mut(), 0, std::ptr::null()) < 0 {
            sleep_for();
            return false;
        }
        let mut out: libc::kevent = std::mem::zeroed();
        let n = libc::kevent(kq, std::ptr::null(), 0, &mut out, 1, &ts);
        if n < 0 {
            sleep_for();
            return false;
        }
        n > 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{cfg_for, temp_dir, write_file};
    use serde_json::json;
    use std::io::{Read, Write};
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use std::sync::Arc;

    fn fake_events_script(dir: &std::path::Path, ack: bool, events_json: &str) -> String {
        let script = dir.join("cmux");
        let ack_line = if ack {
            r#"printf '%s\n' '{"type":"ack","resume":{"next_seq":100}}'"#
        } else {
            "true"
        };
        let body = format!(
            "#!/bin/sh\n{ack_line}\nif [ -n \"{ev}\" ]; then printf '%s\\n' '{ev}'; fi\nexec sleep 30\n",
            ack_line = ack_line,
            ev = events_json
        );
        write_file(&script, &body);
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        script.to_string_lossy().into_owned()
    }

    #[test]
    fn ack_frame_carries_next_seq() {
        let dir = temp_dir("cmux-bridge-rs-ev-");
        let mut cfg = cfg_for(&dir);
        cfg.cmux_bin = fake_events_script(&dir, true, "");
        let (tx, _rx) = mpsc::channel();
        let mut s = EventStream::open(&cfg, None, next_gen(), tx).unwrap();
        assert!(s.wait_ack(Duration::from_secs(2)));
        assert_eq!(s.next_seq(), Some(100));
        s.exit();
    }

    #[test]
    fn no_ack_when_stream_never_acks() {
        let dir = temp_dir("cmux-bridge-rs-ev-");
        let mut cfg = cfg_for(&dir);
        cfg.cmux_bin = fake_events_script(&dir, false, "");
        let (tx, _rx) = mpsc::channel();
        let mut s = EventStream::open(&cfg, None, next_gen(), tx).unwrap();
        assert!(!s.wait_ack(Duration::from_millis(100)));
        s.exit();
    }

    #[test]
    fn event_frames_are_forwarded_and_eof_closes() {
        let dir = temp_dir("cmux-bridge-rs-ev-");
        let mut cfg = cfg_for(&dir);
        cfg.cmux_bin = fake_events_script(
            &dir,
            true,
            r#"{"type":"event","name":"agent.hook.Stop","surface_id":"S"}"#,
        );
        let (tx, rx) = mpsc::channel();
        let gen = next_gen();
        let mut s = EventStream::open(&cfg, None, gen, tx).unwrap();
        assert!(s.wait_ack(Duration::from_secs(2)));
        let first = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        match first {
            Wake::Event { gen: g, ev } => {
                assert_eq!(g, gen);
                assert_eq!(ev["name"], "agent.hook.Stop");
            }
            other => panic!("unexpected {:?}", other),
        }
        s.exit();
        let closed = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        match closed {
            Wake::StreamClosed { gen: g } => assert_eq!(g, gen),
            other => panic!("unexpected {:?}", other),
        }
    }

    #[test]
    fn snapshot_latest_seq_parses() {
        let dir = temp_dir("cmux-bridge-rs-ev-");
        let script = dir.join("cmux");
        write_file(
            &script,
            "#!/bin/sh\nprintf '%s\\n' '{\"type\":\"ack\",\"resume\":{\"latest_seq\":57}}'\n",
        );
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut cfg = cfg_for(&dir);
        cfg.cmux_bin = script.to_string_lossy().into_owned();
        assert_eq!(snapshot_latest_seq(&cfg).unwrap(), Some(57));
    }

    #[test]
    fn file_watch_wakes_on_append() {
        let dir = temp_dir("cmux-bridge-rs-ev-");
        let p = dir.join("transcript.jsonl");
        write_file(&p, "");
        let woke = Arc::new(AtomicBool::new(false));
        let w2 = woke.clone();
        let mut w = match FileWatch::start(&p.to_string_lossy(), move || {
            w2.store(true, Ordering::SeqCst);
        }) {
            Some(w) => w,
            None => panic!("kqueue unavailable"),
        };
        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&p).unwrap();
            f.write_all(b"x\n").unwrap();
        }
        let deadline = Instant::now() + Duration::from_secs(1);
        while !woke.load(Ordering::SeqCst) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(woke.load(Ordering::SeqCst));
        w.stop();
    }

    #[test]
    fn wait_file_change_detects_append() {
        let dir = temp_dir("cmux-bridge-rs-ev-");
        let p = dir.join("transcript.jsonl");
        write_file(&p, "");
        let p2 = p.clone();
        let t = thread::spawn(move || {
            thread::sleep(Duration::from_millis(100));
            let mut f = std::fs::OpenOptions::new().append(true).open(&p2).unwrap();
            f.write_all(b"x\n").unwrap();
        });
        assert!(wait_file_change(&p.to_string_lossy(), 1.0));
        t.join().unwrap();
        assert!(!wait_file_change(&p.to_string_lossy(), 0.05));
    }

    #[test]
    fn wait_file_change_missing_file_sleeps_and_false() {
        let t0 = Instant::now();
        assert!(!wait_file_change("/nonexistent/cmux-bridge-x.jsonl", 0.1));
        assert!(t0.elapsed() >= Duration::from_millis(80));
    }

    struct NativeSock {
        stop: Arc<AtomicBool>,
        handle: Option<thread::JoinHandle<()>>,
        path: std::path::PathBuf,
    }

    impl Drop for NativeSock {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            let _ = std::os::unix::net::UnixStream::connect(&self.path);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    fn native_events_server(sock: std::path::PathBuf) -> NativeSock {
        use std::io::{BufRead, BufReader};
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let handle = thread::spawn(move || {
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
                            let id = req.get("id").and_then(Value::as_str).unwrap_or("");
                            let method = req.get("method").and_then(Value::as_str).unwrap_or("");
                            if method == "system.capabilities" {
                                let cap = json!({
                                    "version": 2,
                                    "methods": ["surface.input_state", "terminal.paste", "surface.send_key"]
                                });
                                let resp = json!({"id": id, "ok": true, "result": cap});
                                let _ = stream.write_all(resp.to_string().as_bytes());
                                let _ = stream.write_all(b"\n");
                                let _ = stream.flush();
                            } else {
                                let ack = json!({"type": "ack", "resume": {"next_seq": 55}});
                                let ev = json!({"type": "event", "name": "agent.hook.Stop", "surface_id": "S"});
                                let _ = stream.write_all(ack.to_string().as_bytes());
                                let _ = stream.write_all(b"\n");
                                let _ = stream.write_all(ev.to_string().as_bytes());
                                let _ = stream.write_all(b"\n");
                                let _ = stream.flush();
                                // Keep the connection open until the client shuts it down.
                                let mut sink = [0u8; 64];
                                let _ = rdr.read(&mut sink);
                            }
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        NativeSock {
            stop,
            handle: Some(handle),
            path: sock,
        }
    }

    #[test]
    fn native_events_stream_ack_event_and_exit() {
        let dir = temp_dir("cmux-bridge-rs-ev-native-");
        let sock = dir.join("cmux.sock");
        let srv = native_events_server(sock);
        let mut cfg = cfg_for(&dir);
        cfg.cmux_socket = Some(srv.path.clone());
        cfg.cmux_bin = "/nonexistent/cmux".to_string();
        let (tx, rx) = mpsc::channel();
        let gen = next_gen();
        let mut s = EventStream::open(&cfg, None, gen, tx).unwrap();
        assert!(s.wait_ack(Duration::from_secs(2)));
        assert_eq!(s.next_seq(), Some(55));
        let first = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        match first {
            Wake::Event { gen: g, ev } => {
                assert_eq!(g, gen);
                assert_eq!(ev["name"], "agent.hook.Stop");
            }
            other => panic!("unexpected {:?}", other),
        }
        let t0 = Instant::now();
        s.exit();
        assert!(
            t0.elapsed() < Duration::from_secs(1),
            "native exit should unblock reader"
        );
    }
}
