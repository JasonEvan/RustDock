#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);
const WAIT: Duration = Duration::from_secs(8);

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> Self {
        loop {
            // Keep the socket path short enough for macOS sockaddr_un.
            let path = PathBuf::from("/tmp").join(format!(
                "rd-cli-{}-{}",
                std::process::id(),
                NEXT_DIR.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::create_dir(&path) {
                Ok(()) => {
                    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
                    return Self(path);
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => panic!("cannot create test directory: {err}"),
            }
        }
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Process(Child);

impl Process {
    fn spawn(action: &str, runtime: &Path) -> Self {
        Self(Command::new(env!("CARGO_BIN_EXE_rustdock"))
            .args(["daemon", action, "--runtime-dir"])
            .arg(runtime)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("cannot spawn rustdock"))
    }

    fn wait(&mut self, timeout: Duration) -> ExitStatus {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.0.try_wait().expect("cannot wait for rustdock") {
                return status;
            }
            assert!(Instant::now() < deadline, "rustdock did not exit within {timeout:?}");
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn signal(&self, signal: libc::c_int) {
        // The child is owned by this guard and has not been reaped.
        assert_eq!(unsafe { libc::kill(self.0.id() as libc::pid_t, signal) }, 0, "cannot signal daemon");
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn status(runtime: &Path) -> ExitStatus {
    Process::spawn("status", runtime).wait(WAIT)
}

fn start(runtime: &Path) -> Process {
    let mut daemon = Process::spawn("start", runtime);
    let deadline = Instant::now() + WAIT;
    loop {
        if status(runtime).success() {
            return daemon;
        }
        assert!(daemon.0.try_wait().unwrap().is_none(), "daemon exited before becoming ready");
        assert!(Instant::now() < deadline, "daemon did not become ready");
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn inactive_start_status_and_second_start() {
    let dir = TestDir::new();
    let runtime = dir.0.join("run");
    assert!(!status(&runtime).success());
    let mut daemon = start(&runtime);
    assert!(status(&runtime).success());
    assert!(!Process::spawn("start", &runtime).wait(WAIT).success());
    assert!(status(&runtime).success());
    daemon.signal(libc::SIGTERM);
    assert!(daemon.wait(WAIT).success());
    assert!(!status(&runtime).success());
}

#[test]
fn independent_runtimes_and_graceful_signals() {
    let dir = TestDir::new();
    let first = dir.0.join("first");
    let second = dir.0.join("second");
    let mut one = start(&first);
    let mut two = start(&second);
    one.signal(libc::SIGINT);
    assert!(one.wait(WAIT).success());
    assert!(!status(&first).success());
    assert!(status(&second).success());
    two.signal(libc::SIGTERM);
    assert!(two.wait(WAIT).success());
    assert!(!status(&second).success());
}

#[test]
fn crash_recovers_stale_socket() {
    let dir = TestDir::new();
    let runtime = dir.0.join("run");
    let mut daemon = start(&runtime);
    daemon.signal(libc::SIGKILL);
    assert!(!daemon.wait(WAIT).success());
    assert!(!status(&runtime).success());
    let mut restarted = start(&runtime);
    assert!(status(&runtime).success());
    restarted.signal(libc::SIGTERM);
    assert!(restarted.wait(WAIT).success());
}

#[test]
fn invalid_runtime_is_rejected() {
    let dir = TestDir::new();
    let runtime = dir.0.join("file");
    fs::write(&runtime, b"not a directory").unwrap();
    assert!(!status(&runtime).success());
    assert!(!Process::spawn("start", &runtime).wait(WAIT).success());
    assert_eq!(fs::read(&runtime).unwrap(), b"not a directory");
    let insecure = dir.0.join("insecure");
    fs::create_dir(&insecure).unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&insecure, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(!Process::spawn("start", &insecure).wait(WAIT).success());
    assert_eq!(fs::metadata(insecure).unwrap().permissions().mode() & 0o777, 0o755);
}

#[test]
fn unresponsive_server_times_out() {
    let dir = TestDir::new();
    let listener = UnixListener::bind(dir.0.join("daemon.sock")).unwrap();
    listener.set_nonblocking(true).unwrap();
    let (release, released) = mpsc::channel::<()>();
    let server = thread::spawn(move || {
        let deadline = Instant::now() + WAIT;
        loop {
            match listener.accept() {
                Ok((connection, _)) => {
                    let _ = released.recv_timeout(WAIT);
                    drop(connection);
                    return true;
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline { return false; }
                    thread::sleep(Duration::from_millis(20));
                }
                Err(err) => panic!("accept failed: {err}"),
            }
        }
    });
    let started = Instant::now();
    assert!(!status(&dir.0).success());
    let elapsed = started.elapsed();
    drop(release);
    assert!(server.join().unwrap(), "status never connected to the server");
    assert!(elapsed >= Duration::from_secs(1), "status did not wait for a response");
}
