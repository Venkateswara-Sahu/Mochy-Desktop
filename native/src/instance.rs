// keeps a second launch from opening another window (and playing over the first), nudging the running one to the front instead

use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const LOCK_FILE: &str = "instance.lock";
const ADDR_FILE: &str = "instance.addr";
const CONNECT_TIMEOUT: Duration = Duration::from_millis(500);
const IO_TIMEOUT: Duration = Duration::from_millis(500);
// if two launches race at the same millisecond, give the winner a moment to write its port
const ADDR_WAIT: Duration = Duration::from_millis(500);
const ADDR_STEP: Duration = Duration::from_millis(25);
// how long a self-restarted process (profile switch or in-app update) waits for the outgoing one to exit
const HANDOFF_WAIT: Duration = Duration::from_secs(5);
const MAX_LINE_BYTES: usize = 1024;

pub(crate) enum Outcome {
    Primary(Guard),
    Secondary,
}

// holds the instance lock and loopback listener for the life of the app
pub(crate) struct Guard {
    _lock: Option<File>,
    addr_path: Option<PathBuf>,
    listener: Option<TcpListener>,
    port: u16,
    token: String,
    shutdown: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Guard {
    // fails open if the data folder isn't writable, so a broken permission never locks someone out of the app
    fn unlocked() -> Self {
        Self::lock_only(None)
    }

    fn lock_only(lock: Option<File>) -> Self {
        Self {
            _lock: lock,
            addr_path: None,
            listener: None,
            port: 0,
            token: String::new(),
            shutdown: Arc::new(AtomicBool::new(false)),
            thread: None,
        }
    }

    // starts listening for later launches and calls `on_raise` with any wayland activation token they passed along
    pub(crate) fn listen(&mut self, on_raise: impl Fn(Option<String>) + Send + 'static) {
        let Some(listener) = self.listener.take() else {
            return;
        };
        let token = self.token.clone();
        let shutdown = self.shutdown.clone();
        let handle = thread::Builder::new()
            .name("mochy-instance".into())
            .spawn(move || serve(listener, token, shutdown, on_raise))
            .ok();
        self.thread = handle;
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        if self.port != 0 && self.thread.is_some() {
            // nudge blocking accept() so the thread exits promptly before join
            let addr = SocketAddr::from(([127, 0, 0, 1], self.port));
            let _ = TcpStream::connect_timeout(&addr, Duration::from_millis(100));
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        if let Some(path) = self.addr_path.take() {
            let _ = fs::remove_file(path);
        }
    }
}

pub(crate) fn acquire(dir: &Path, wait_for_release: bool) -> Outcome {
    let activation = activation_token();
    acquire_with_options(dir, activation.as_deref(), wait_for_release)
}

fn acquire_with_options(dir: &Path, activation: Option<&str>, wait_for_release: bool) -> Outcome {
    if fs::create_dir_all(dir).is_err() {
        return Outcome::Primary(Guard::unlocked());
    }
    let lock_path = dir.join(LOCK_FILE);
    let addr_path = dir.join(ADDR_FILE);
    let Ok(file) = OpenOptions::new().read(true).write(true).create(true).open(&lock_path) else {
        return Outcome::Primary(Guard::unlocked());
    };
    let deadline = wait_for_release.then(|| Instant::now() + HANDOFF_WAIT);
    loop {
        match file.try_lock() {
            Ok(()) => return Outcome::Primary(bind_primary(file, addr_path)),
            Err(fs::TryLockError::WouldBlock) => {
                if deadline.is_some_and(|until| Instant::now() < until) {
                    thread::sleep(ADDR_STEP);
                    continue;
                }
                let _ = notify_running(&addr_path, activation);
                return Outcome::Secondary;
            }
            Err(fs::TryLockError::Error(_)) => return Outcome::Primary(Guard::unlocked()),
        }
    }
}

// even if loopback binding fails in a restricted sandbox, keep the file lock held so a second copy still can't overlap
fn bind_primary(lock: File, addr_path: PathBuf) -> Guard {
    let Ok(listener) = TcpListener::bind("127.0.0.1:0") else {
        return Guard::lock_only(Some(lock));
    };
    let Ok(addr) = listener.local_addr() else {
        return Guard::lock_only(Some(lock));
    };
    let port = addr.port();
    let token = make_token(port);
    let payload = format!("{port}\n{token}\n{}\n", std::process::id());
    let _ = fs::write(&addr_path, payload);
    Guard {
        _lock: Some(lock),
        addr_path: Some(addr_path),
        listener: Some(listener),
        port,
        token,
        shutdown: Arc::new(AtomicBool::new(false)),
        thread: None,
    }
}

fn notify_running(addr_path: &Path, activation: Option<&str>) -> bool {
    let deadline = Instant::now() + ADDR_WAIT;
    loop {
        if let Some((port, token, pid)) = read_addr(addr_path) {
            if let Some(pid) = pid {
                allow_foreground(pid);
            }
            if send_raise(port, &token, activation) {
                return true;
            }
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(ADDR_STEP);
    }
}

fn read_addr(addr_path: &Path) -> Option<(u16, String, Option<u32>)> {
    let text = fs::read_to_string(addr_path).ok()?;
    let mut lines = text.lines();
    let port = lines.next()?.trim().parse::<u16>().ok()?;
    let token = lines.next()?.trim();
    if port == 0 || token.is_empty() {
        return None;
    }
    let pid = lines.next().and_then(|s| s.trim().parse::<u32>().ok()).filter(|&p| p != 0);
    Some((port, token.to_string(), pid))
}

// windows blocks a background process from taking focus unless the newly launched process hands off permission first
#[cfg(target_os = "windows")]
fn allow_foreground(pid: u32) {
    #[link(name = "user32")]
    extern "system" {
        fn AllowSetForegroundWindow(process_id: u32) -> i32;
    }
    unsafe {
        let _ = AllowSetForegroundWindow(pid);
    }
}

#[cfg(not(target_os = "windows"))]
fn allow_foreground(_pid: u32) {}

fn send_raise(port: u16, token: &str, activation: Option<&str>) -> bool {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
    let line = match activation.and_then(clean_token) {
        Some(act) => format!("RAISE {token} {act}\n"),
        None => format!("RAISE {token}\n"),
    };
    if stream.write_all(line.as_bytes()).is_err() || stream.flush().is_err() {
        return false;
    }
    let mut reply = String::new();
    let mut reader = BufReader::new(stream);
    reader.read_line(&mut reply).is_ok() && reply.trim() == "OK"
}

fn serve(
    listener: TcpListener,
    expected_token: String,
    shutdown: Arc<AtomicBool>,
    on_raise: impl Fn(Option<String>) + Send + 'static,
) {
    for stream in listener.incoming() {
        if shutdown.load(Ordering::Acquire) {
            break;
        }
        let Ok(mut stream) = stream else { continue };
        let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
        let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
        let Some(line) = read_bounded_line(&stream) else { continue };
        if let Some(activation) = parse_raise(&line, &expected_token) {
            on_raise(activation);
            let _ = stream.write_all(b"OK\n");
            let _ = stream.flush();
        }
    }
}

fn read_bounded_line(stream: &TcpStream) -> Option<String> {
    let mut buf = Vec::new();
    let mut reader = BufReader::new(std::io::Read::take(stream, MAX_LINE_BYTES as u64));
    reader.read_until(b'\n', &mut buf).ok()?;
    String::from_utf8(buf).ok()
}

fn parse_raise(line: &str, expected_token: &str) -> Option<Option<String>> {
    let trimmed = line.trim();
    let rest = trimmed.strip_prefix("RAISE ")?;
    let (token, activation) = match rest.split_once(' ') {
        Some((t, a)) => (t, clean_token(a).map(str::to_string)),
        None => (rest, None),
    };
    (token == expected_token).then_some(activation)
}

fn clean_token(raw: &str) -> Option<&str> {
    let t = raw.trim();
    (!t.is_empty() && !t.contains(['\r', '\n', '\0'])).then_some(t)
}

// wayland compositors pass an activation token in the environment so the existing window can take focus
fn activation_token() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        for key in ["XDG_ACTIVATION_TOKEN", "DESKTOP_STARTUP_ID"] {
            if let Ok(val) = std::env::var(key) {
                if let Some(clean) = clean_token(&val) {
                    return Some(clean.to_string());
                }
            }
        }
    }
    None
}

// per-launch nonce so a stale addr file or an unrelated local connection never triggers a raise
fn make_token(port: u16) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id() as u128;
    let mixed = nanos
        .wrapping_mul(0x9e37_79b9_7f4a_7c15_9e37_79b9_7f4a_7c15)
        ^ (pid << 64)
        ^ (port as u128);
    format!("{mixed:032x}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("mochy-instance-{label}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn second_instance_raises_first_and_forwards_activation_token() {
        let dir = temp_dir("raise");
        let Outcome::Primary(mut primary) = acquire_with_options(&dir, None, false) else {
            panic!("first launch should become primary");
        };
        let (tx, rx) = mpsc::channel();
        primary.listen(move |token| {
            let _ = tx.send(token);
        });

        assert!(matches!(acquire_with_options(&dir, Some("tok-123"), false), Outcome::Secondary));
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), Some("tok-123".into()));

        drop(primary);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn wrong_token_is_ignored_by_listener() {
        let dir = temp_dir("bad-token");
        let Outcome::Primary(mut primary) = acquire_with_options(&dir, None, false) else {
            panic!("first launch should become primary");
        };
        let port = primary.port;
        let (tx, rx) = mpsc::channel();
        primary.listen(move |token| {
            let _ = tx.send(token);
        });

        assert!(!send_raise(port, "not-the-right-token", None));
        assert!(rx.recv_timeout(Duration::from_millis(150)).is_err());

        drop(primary);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn releasing_primary_or_stale_addr_allows_next_launch() {
        let dir = temp_dir("reacquire");
        // simulate a leftover addr file from a crashed process with no lock held
        fs::write(dir.join(ADDR_FILE), "1\nstale\n").unwrap();

        let Outcome::Primary(primary) = acquire_with_options(&dir, None, false) else {
            panic!("stale addr without a lock should not block primary");
        };
        drop(primary);
        assert!(!dir.join(ADDR_FILE).exists());

        let Outcome::Primary(second) = acquire_with_options(&dir, None, false) else {
            panic!("launch after primary exits should become primary");
        };
        let (_, _, pid) = read_addr(&dir.join(ADDR_FILE)).expect("primary writes addr with pid");
        assert_eq!(pid, Some(std::process::id()));
        drop(second);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn waiting_relaunch_takes_over_once_primary_exits() {
        let dir = temp_dir("handoff");
        let Outcome::Primary(primary) = acquire_with_options(&dir, None, false) else {
            panic!("first launch should become primary");
        };
        let releaser = thread::spawn(move || {
            thread::sleep(Duration::from_millis(100));
            drop(primary);
        });

        let Outcome::Primary(next) = acquire_with_options(&dir, None, true) else {
            panic!("relaunch waiting for outgoing instance should take over once it exits");
        };
        releaser.join().unwrap();
        drop(next);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn separate_data_dirs_do_not_conflict() {
        let a = temp_dir("dir-a");
        let b = temp_dir("dir-b");
        let Outcome::Primary(ga) = acquire_with_options(&a, None, false) else {
            panic!("first dir should become primary");
        };
        let Outcome::Primary(gb) = acquire_with_options(&b, None, false) else {
            panic!("second dir should stay independent");
        };
        drop(gb);
        drop(ga);
        let _ = fs::remove_dir_all(&a);
        let _ = fs::remove_dir_all(&b);
    }
}
