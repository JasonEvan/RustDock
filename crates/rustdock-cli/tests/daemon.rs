#![cfg(unix)]

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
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
    let mut daemon = Process(Command::new(env!("CARGO_BIN_EXE_rustdock"))
        .args(["daemon", "start", "--foreground", "--runtime-dir"])
        .arg(runtime)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("cannot spawn rustdock"));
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
    assert!(daemon.0.try_wait().unwrap().is_none(), "foreground daemon exited while active");
    assert!(!Process::spawn("start", &runtime).wait(WAIT).success());
    assert!(status(&runtime).success());
    daemon.signal(libc::SIGTERM);
    assert!(daemon.wait(WAIT).success());
    assert!(!status(&runtime).success());
}

struct Background(PathBuf);

impl Drop for Background {
    fn drop(&mut self) {
        let _ = Process::spawn("stop", &self.0).wait(WAIT);
    }
}

#[test]
fn background_start_stop_and_restart() {
    let dir = TestDir::new();
    let runtime = dir.0.join("run");
    let _cleanup = Background(runtime.clone());
    assert!(!status(&runtime).success());
    assert!(Process::spawn("start", &runtime).wait(WAIT).success());
    assert!(status(&runtime).success(), "start returned before the daemon was ready");
    assert!(!Process::spawn("start", &runtime).wait(WAIT).success());
    assert!(status(&runtime).success());
    assert!(Process::spawn("stop", &runtime).wait(WAIT).success());
    assert!(!status(&runtime).success());
    assert!(!Process::spawn("stop", &runtime).wait(WAIT).success());
    assert!(Process::spawn("start", &runtime).wait(WAIT).success());
    assert!(status(&runtime).success());
    assert!(Process::spawn("stop", &runtime).wait(WAIT).success());
    assert!(!status(&runtime).success());
}

#[test]
fn background_accepts_relative_runtime_path() {
    let dir = TestDir::new();
    let runtime = dir.0.join("run");
    let _cleanup = Background(runtime.clone());
    let mut start = Process(Command::new(env!("CARGO_BIN_EXE_rustdock"))
        .current_dir(&dir.0)
        .args(["daemon", "start", "--runtime-dir", "run"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("cannot spawn rustdock"));
    assert!(start.wait(WAIT).success());
    assert!(status(&runtime).success());
    assert!(Process::spawn("stop", &runtime).wait(WAIT).success());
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

fn mock_request(runtime: &Path, args: &[&str], response: &str) -> (std::process::Output, serde_json::Value) {
    let listener = UnixListener::bind(runtime.join("daemon.sock")).unwrap();
    listener.set_nonblocking(true).unwrap();
    let response = response.to_owned();
    let server = thread::spawn(move || {
        let deadline = Instant::now() + WAIT;
        let (mut stream, _) = loop {
            match listener.accept() {
                Ok(connection) => break connection,
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "CLI did not connect");
                    thread::sleep(Duration::from_millis(10));
                }
                Err(err) => panic!("accept failed: {err}"),
            }
        };
        stream.set_read_timeout(Some(WAIT)).unwrap();
        let mut request = String::new();
        BufReader::new(stream.try_clone().unwrap()).read_line(&mut request).unwrap();
        stream.write_all(response.as_bytes()).unwrap();
        serde_json::from_str(&request).unwrap()
    });
    let mut child = Process(Command::new(env!("CARGO_BIN_EXE_rustdock"))
        .current_dir(runtime)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap());
    let status = child.wait(WAIT);
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    child.0.stdout.take().unwrap().read_to_end(&mut stdout).unwrap();
    child.0.stderr.take().unwrap().read_to_end(&mut stderr).unwrap();
    let output = std::process::Output { status, stdout, stderr };
    let request = server.join().unwrap();
    fs::remove_file(runtime.join("daemon.sock")).unwrap();
    (output, request)
}

#[test]
fn deployment_commands_send_raw_yaml_and_print_daemon_results() {
    let dir = TestDir::new();
    let runtime = dir.0.to_str().unwrap();
    let yaml = "# retained comment\nversion: 1\napp:\n  name: app\n  image: example/app:latest\n  port: 3000\n";
    fs::write(dir.0.join("custom.yaml"), yaml).unwrap();
    fs::write(dir.0.join("rustdock.yaml"), yaml).unwrap();
    for args in [
        vec!["deploy", "--file", "custom.yaml", "--runtime-dir", runtime],
        vec!["deploy", "--runtime-dir", runtime, "--file", "custom.yaml"],
        vec!["deploy", "--runtime-dir", runtime],
    ] {
        let (output, request) = mock_request(&dir.0, &args, "{\"version\":1,\"result\":{\"Ok\":\"deployed\"}}\n");
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        assert_eq!(String::from_utf8(output.stdout).unwrap().trim(), "deployed");
        assert_eq!(request["version"], 1);
        assert_eq!(request["operation"]["type"], "deploy");
        assert_eq!(request["operation"]["yaml"]["yaml"], yaml);
        assert_eq!(request["operation"]["yaml"]["dotenv"], serde_json::json!({}));
    }
    let routed_yaml = format!("{yaml}route:\n  domain: api.example.com\n  tls: automatic\n");
    fs::write(dir.0.join("rustdock.yaml"), &routed_yaml).unwrap();
    let (output, request) = mock_request(&dir.0, &["deploy", "--runtime-dir", runtime], "{\"version\":1,\"result\":{\"Ok\":\"deployed\"}}\n");
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    assert_eq!(request["operation"]["yaml"]["yaml"], routed_yaml);
    let (output, request) = mock_request(&dir.0, &["ps", "--runtime-dir", runtime], "{\"version\":1,\"result\":{\"Ok\":\"app running\"}}\n");
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    assert_eq!(String::from_utf8(output.stdout).unwrap().trim(), "app running");
    assert_eq!(request["operation"]["type"], "list");

    let (output, _) = mock_request(&dir.0, &["ps", "--runtime-dir", runtime], "{\"version\":1,\"result\":{\"Err\":\"docker failed\"}}\n");
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("docker failed"));
}

#[test]
fn deploy_reads_and_filters_dotenv_from_config_or_explicit_path() {
    let dir = TestDir::new();
    let runtime = dir.0.to_str().unwrap();
    fs::create_dir(dir.0.join("config")).unwrap();
    let yaml = "version: 1\napp:\n  name: app\n  image: example/app:latest\n  port: 3000\n  environment:\n    TOKEN: {from_env: HOST_TOKEN}\n    EMPTY: {from_env: HOST_EMPTY}\n";
    fs::write(dir.0.join("config/app.yaml"), yaml).unwrap();
    fs::write(dir.0.join(".env"), "HOST_TOKEN=wrong\n").unwrap();
    fs::write(dir.0.join("config/.env"), "HOST_TOKEN=default-secret\nHOST_EMPTY=\nUNUSED=private\n").unwrap();
    fs::write(dir.0.join("custom.env"), "HOST_TOKEN=explicit-secret\nUNUSED=private\n").unwrap();
    for (args, expected) in [
        (vec!["deploy", "--file", "config/app.yaml", "--runtime-dir", runtime], serde_json::json!({"HOST_TOKEN":"default-secret","HOST_EMPTY":""})),
        (vec!["deploy", "--env-file", "custom.env", "--runtime-dir", runtime, "--file", "config/app.yaml"], serde_json::json!({"HOST_TOKEN":"explicit-secret"})),
        (vec!["deploy", "--file", "config/app.yaml", "--env-file", "custom.env", "--runtime-dir", runtime], serde_json::json!({"HOST_TOKEN":"explicit-secret"})),
    ] {
        let (output, request) = mock_request(&dir.0, &args, "{\"version\":1,\"result\":{\"Ok\":\"deployed\"}}\n");
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        assert_eq!(request["operation"]["yaml"]["yaml"], yaml);
        assert_eq!(request["operation"]["yaml"]["dotenv"], expected);
        assert!(!String::from_utf8_lossy(&output.stdout).contains("secret"));
        assert!(!String::from_utf8_lossy(&output.stderr).contains("secret"));
    }
    fs::write(dir.0.join("custom.env"), format!("#{}", "x".repeat(1024 * 1024 - 1))).unwrap();
    let (output, request) = mock_request(
        &dir.0,
        &["deploy", "--file", "config/app.yaml", "--env-file", "custom.env", "--runtime-dir", runtime],
        "{\"version\":1,\"result\":{\"Ok\":\"deployed\"}}\n",
    );
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    assert_eq!(request["operation"]["yaml"]["dotenv"], serde_json::json!({}));
}

#[test]
fn deploy_streams_progress_before_final_response() {
    let dir = TestDir::new();
    fs::write(dir.0.join("rustdock.yaml"), "version: 1\napp:\n  name: app\n  image: example/app:latest\n  port: 3000\n").unwrap();
    let listener = UnixListener::bind(dir.0.join("daemon.sock")).unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_rustdock"))
        .current_dir(&dir.0)
        .args(["deploy", "--runtime-dir", dir.0.to_str().unwrap()])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + WAIT;
    let (mut stream, _) = loop {
        match listener.accept() {
            Ok(connection) => break connection,
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(Instant::now() < deadline, "CLI did not connect");
                thread::sleep(Duration::from_millis(10));
            }
            Err(err) => panic!("accept failed: {err}"),
        }
    };
    stream.set_read_timeout(Some(WAIT)).unwrap();
    let mut request = String::new();
    BufReader::new(stream.try_clone().unwrap()).read_line(&mut request).unwrap();
    stream.write_all(b"{\"version\":1,\"progress\":\"pulling \"}\n{\"version\":1,\"progress\":\"image\"}\n").unwrap();

    let mut stdout = child.stdout.take().unwrap();
    let (sender, receiver) = mpsc::channel();
    let reader = thread::spawn(move || {
        let mut progress = [0; 13];
        stdout.read_exact(&mut progress).unwrap();
        sender.send(progress).unwrap();
        let mut remaining = Vec::new();
        stdout.read_to_end(&mut remaining).unwrap();
        remaining
    });
    let progress = receiver.recv_timeout(WAIT).expect("progress was not flushed before the final response");
    assert_eq!(&progress, b"pulling image");
    stream.write_all(b"{\"version\":1,\"result\":{\"Ok\":\" deployed\"}}\n").unwrap();
    let remaining = reader.join().unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    assert_eq!(remaining, b" deployed\n");
    assert!(output.stderr.is_empty());
}

#[test]
fn deploy_reports_error_after_progress_without_duplicates() {
    let dir = TestDir::new();
    fs::write(dir.0.join("rustdock.yaml"), "version: 1\napp:\n  name: app\n  image: example/app:latest\n  port: 3000\n").unwrap();
    let runtime = dir.0.to_str().unwrap();
    let (output, _) = mock_request(
        &dir.0,
        &["deploy", "--runtime-dir", runtime],
        "{\"version\":1,\"progress\":\"pulling image\"}\n{\"version\":1,\"result\":{\"Err\":\"docker failed\"}}\n",
    );
    assert!(!output.status.success());
    assert_eq!(output.stdout, b"pulling image");
    assert_eq!(output.stderr, b"Error: docker failed\n");
}

#[test]
fn rollback_streams_progress_before_final_response() {
    let dir = TestDir::new();
    let listener = UnixListener::bind(dir.0.join("daemon.sock")).unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_rustdock"))
        .current_dir(&dir.0)
        .args(["rollback", "app", "--runtime-dir", dir.0.to_str().unwrap()])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + WAIT;
    let (mut stream, _) = loop {
        match listener.accept() {
            Ok(connection) => break connection,
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(Instant::now() < deadline, "CLI did not connect");
                thread::sleep(Duration::from_millis(10));
            }
            Err(err) => panic!("accept failed: {err}"),
        }
    };
    stream.set_read_timeout(Some(WAIT)).unwrap();
    let mut request = String::new();
    BufReader::new(stream.try_clone().unwrap()).read_line(&mut request).unwrap();
    let request: serde_json::Value = serde_json::from_str(&request).unwrap();
    assert_eq!(request["version"], 1);
    assert_eq!(request["operation"]["type"], "rollback");
    assert_eq!(request["operation"]["yaml"]["name"], "app");
    stream.write_all(b"{\"version\":1,\"progress\":\"restoring \"}\n{\"version\":1,\"progress\":\"app\"}\n").unwrap();

    let mut stdout = child.stdout.take().unwrap();
    let (sender, receiver) = mpsc::channel();
    let reader = thread::spawn(move || {
        let mut progress = [0; 13];
        stdout.read_exact(&mut progress).unwrap();
        sender.send(progress).unwrap();
        let mut remaining = Vec::new();
        stdout.read_to_end(&mut remaining).unwrap();
        remaining
    });
    assert_eq!(&receiver.recv_timeout(WAIT).expect("progress was not flushed before the final response"), b"restoring app");
    stream.write_all(b"{\"version\":1,\"result\":{\"Ok\":\" done\"}}\n").unwrap();
    let remaining = reader.join().unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    assert_eq!(remaining, b" done\n");
    assert!(output.stderr.is_empty());
}

#[test]
fn rollback_reports_error_after_progress_without_duplicates() {
    let dir = TestDir::new();
    let runtime = dir.0.to_str().unwrap();
    let (output, _) = mock_request(
        &dir.0,
        &["rollback", "app", "--runtime-dir", runtime],
        "{\"version\":1,\"progress\":\"restoring app\"}\n{\"version\":1,\"result\":{\"Err\":\"no previous deployment\"}}\n",
    );
    assert!(!output.status.success());
    assert_eq!(output.stdout, b"restoring app");
    assert_eq!(output.stderr, b"Error: no previous deployment\n");
}

#[test]
fn deploy_rejects_invalid_and_unsupported_yaml_before_contacting_daemon() {
    let dir = TestDir::new();
    let runtime = dir.0.to_str().unwrap();
    let listener = UnixListener::bind(dir.0.join("daemon.sock")).unwrap();
    listener.set_nonblocking(true).unwrap();
    for yaml in [
        "version: 1\napp: [\n",
        "version: 1\napp:\n  name: app\n  image: example/app:latest\n  port: 3000\ndeploy:\n  strategy: blue-green\n",
    ] {
        fs::write(dir.0.join("rustdock.yaml"), yaml).unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_rustdock"))
            .current_dir(&dir.0)
            .args(["deploy", "--runtime-dir", runtime])
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(!output.stderr.is_empty());
        assert_eq!(listener.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
    }
}

#[test]
fn deployment_commands_report_unavailable_daemon() {
    let dir = TestDir::new();
    let runtime = dir.0.to_str().unwrap();
    fs::write(dir.0.join("rustdock.yaml"), "version: 1\napp:\n  name: app\n  image: example/app:latest\n  port: 3000\n").unwrap();
    for command in ["deploy", "ps"] {
        let output = Command::new(env!("CARGO_BIN_EXE_rustdock"))
            .current_dir(&dir.0)
            .args([command, "--runtime-dir", runtime])
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(!output.stderr.is_empty());
    }
}

#[test]
fn lifecycle_and_logs_requests_and_errors() {
    let dir = TestDir::new();
    let runtime = dir.0.to_str().unwrap();
    for action in ["restart", "stop", "remove"] {
        let (output, request) = mock_request(&dir.0, &[action, "app", "--runtime-dir", runtime], "{\"version\":1,\"result\":{\"Ok\":\"done\"}}\n");
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        assert_eq!(output.stdout, b"done\n");
        assert_eq!(request["operation"]["type"], "lifecycle");
        assert_eq!(request["operation"]["yaml"]["action"], action);
        assert_eq!(request["operation"]["yaml"]["name"], "app");
    }
    for (options, tail, follow) in [
        (vec!["logs", "app", "--runtime-dir", runtime], 100, false),
        (vec!["logs", "app", "--tail", "0", "--follow", "--runtime-dir", runtime], 0, true),
        (vec!["logs", "app", "--tail", "18446744073709551615", "--runtime-dir", runtime], u64::MAX, false),
    ] {
        let (output, request) = mock_request(&dir.0, &options, "{\"version\":1,\"bytes\":[0,255,10]}\n{\"version\":1,\"result\":{\"Ok\":\"\"}}\n");
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        assert_eq!(output.stdout, [0, 255, 10]);
        assert_eq!(request["operation"]["type"], "logs");
        assert_eq!(request["operation"]["yaml"]["name"], "app");
        assert_eq!(request["operation"]["yaml"]["tail"], tail);
        assert_eq!(request["operation"]["yaml"]["follow"], follow);
    }
    let (output, _) = mock_request(&dir.0, &["logs", "app", "--runtime-dir", runtime], "{\"version\":1,\"bytes\":[120]}\n{\"version\":1,\"result\":{\"Err\":\"docker failed\"}}\n");
    assert!(!output.status.success());
    assert_eq!(output.stdout, b"x");
    assert!(String::from_utf8_lossy(&output.stderr).contains("docker failed"));
}

#[test]
fn route_status_requests_and_errors() {
    let dir = TestDir::new();
    let runtime = dir.0.to_str().unwrap();
    let args = ["route", "status", "app", "--runtime-dir", runtime];
    let (output, request) = mock_request(&dir.0, &args, "{\"version\":1,\"result\":{\"Ok\":\"route configured\"}}\n");
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    assert_eq!(output.stdout, b"route configured\n");
    assert_eq!(request["version"], 1);
    assert_eq!(request["operation"]["type"], "route_status");
    assert_eq!(request["operation"]["yaml"]["name"], "app");

    let (output, _) = mock_request(&dir.0, &args, "{\"version\":1,\"result\":{\"Err\":\"route unavailable\"}}\n");
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("route unavailable"));
}

#[test]
fn logs_flush_before_completion() {
    let dir = TestDir::new();
    let listener = UnixListener::bind(dir.0.join("daemon.sock")).unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut child = Process(Command::new(env!("CARGO_BIN_EXE_rustdock"))
        .args(["logs", "app", "--follow", "--runtime-dir", dir.0.to_str().unwrap()])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap());
    let deadline = Instant::now() + WAIT;
    let (mut stream, _) = loop {
        match listener.accept() {
            Ok(connection) => break connection,
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(Instant::now() < deadline, "CLI did not connect");
                thread::sleep(Duration::from_millis(10));
            }
            Err(err) => panic!("accept failed: {err}"),
        }
    };
    stream.set_read_timeout(Some(WAIT)).unwrap();
    let mut request = String::new();
    BufReader::new(stream.try_clone().unwrap()).read_line(&mut request).unwrap();
    stream.write_all(b"{\"version\":1,\"bytes\":[0,255,120]}\n").unwrap();
    let mut stdout = child.0.stdout.take().unwrap();
    let (sender, receiver) = mpsc::channel();
    let reader = thread::spawn(move || {
        let mut chunk = [0; 3];
        stdout.read_exact(&mut chunk).unwrap();
        sender.send(chunk).unwrap();
    });
    assert_eq!(receiver.recv_timeout(WAIT).expect("logs were not flushed"), [0, 255, 120]);
    stream.write_all(b"{\"version\":1,\"result\":{\"Ok\":\"\"}}\n").unwrap();
    reader.join().unwrap();
    let status = child.wait(WAIT);
    let mut stderr = Vec::new();
    child.0.stderr.take().unwrap().read_to_end(&mut stderr).unwrap();
    assert!(status.success(), "{}", String::from_utf8_lossy(&stderr));
}
