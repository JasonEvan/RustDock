#![cfg(unix)]

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, atomic::{AtomicBool, AtomicU64, Ordering}};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

// Each container has an immutable ID and independent name/running state. Commands
// reject unknown IDs so that a rename cannot accidentally act on the wrong slot.
const DOCKER: &str = r##"#!/bin/sh
set -eu
cd "$FAKE_DOCKER"
printf '%s\n' "$*" >> commands
case "$1" in
  pull)
    if [ -f fail-pull ]; then echo 'pull failed' >&2; exit 1; fi
    ;;
  ps)
    for d in id-*; do
      [ -d "$d" ] || continue
      name=$(cat "$d/name")
      printf '{"ID":"%s","Names":"%s","Image":"%s","Status":"running","Ports":""}\n' "$d" "$name" "$(cat "$d/image")"
    done
    ;;
  inspect)
    id=$4
    [ -d "$id" ] || exit 1
    running=$(cat "$id/running")
    image=$(cat "$id/image")
    printf '{"Id":"%s","Image":"%s","State":{"Running":%s},"Config":{"Labels":{"rustdock.owner":"rustdock","rustdock.app":"app","rustdock.port":"%s","rustdock.healthcheck":"{\\"path\\":\\"/health\\",\\"interval_ms\\":10,\\"timeout_ms\\":200,\\"retries\\":1}"}}}\n' "$id" "$image" "$running" "$HEALTH_PORT"
    ;;
  run)
    name=
    image=
    while [ "$#" -gt 0 ]; do
      case "$1" in --name) name=$2; shift ;; esac
      image=$1
      shift
    done
    if [ -f fail-run ]; then exit 1; fi
    id="id-$image"
    [ ! -d "$id" ] || exit 1
    mkdir "$id"
    printf '%s' "$name" > "$id/name"
    printf '%s' "$image" > "$id/image"
    printf true > "$id/running"
    echo "$id"
    ;;
  stop|start)
    id=$2
    [ -d "$id" ] || exit 1
    if [ "$1" = stop ]; then printf false > "$id/running"; else printf true > "$id/running"; fi
    ;;
  rename)
    id=$2
    [ -d "$id" ] || exit 1
    for d in id-*; do
      [ -d "$d" ] || continue
      [ "$(cat "$d/name")" != "$3" ] || exit 1
    done
    printf '%s' "$3" > "$id/name"
    ;;
  rm)
    [ -d "$2" ] || exit 1
    rm -r "$2"
    ;;
  *) echo "unexpected docker command: $*" >&2; exit 1 ;;
esac
"##;

struct Fixture {
    dir: PathBuf,
    port: u16,
    daemon: Child,
    stop_health: Arc<AtomicBool>,
    health: Option<JoinHandle<()>>,
}

impl Fixture {
    fn new() -> Self {
        let dir = loop {
            let dir = PathBuf::from("/tmp").canonicalize().unwrap()
                .join(format!("rd-auto-{}-{}", std::process::id(), NEXT_DIR.fetch_add(1, Ordering::Relaxed)));
            match fs::create_dir(&dir) {
                Ok(()) => break dir,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("create test directory: {e}"),
            }
        };
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        let docker = dir.join("docker");
        fs::write(&docker, DOCKER).unwrap();
        fs::set_permissions(&docker, fs::Permissions::from_mode(0o700)).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop_health = Arc::new(AtomicBool::new(false));
        let stop = stop_health.clone();
        let state = dir.clone();
        let health = thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
                        let mut request = [0; 1024];
                        let _ = stream.read(&mut request);
                        let v1 = state.join("id-v1");
                        let healthy = fs::read_to_string(v1.join("name")).ok().as_deref() == Some("rustdock-app")
                            && fs::read_to_string(v1.join("running")).ok().as_deref() == Some("true")
                            && !state.join("fail-old-health").exists();
                        let status = if healthy { "200 OK" } else { "503 Service Unavailable" };
                        let _ = write!(stream, "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(2)),
                    Err(e) => panic!("health listener: {e}"),
                }
            }
        });
        let path = format!("{}:{}", dir.display(), std::env::var("PATH").unwrap_or_default());
        let daemon = Command::new(env!("CARGO_BIN_EXE_rustdock"))
            .args(["daemon", "start", "--foreground", "--runtime-dir"])
            .arg(dir.join("runtime"))
            .env("PATH", path).env("FAKE_DOCKER", &dir).env("HEALTH_PORT", port.to_string())
            .env("RUSTDOCK_STATE_DIR", &dir)
            .stdin(Stdio::null()).stdout(Stdio::null())
            .stderr(fs::File::create(dir.join("daemon.log")).unwrap())
            .spawn().unwrap();
        let mut fixture = Self { dir, port, daemon, stop_health, health: Some(health) };
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            if fixture.command(&["daemon", "status"]).status.success() { break; }
            assert!(fixture.daemon.try_wait().unwrap().is_none(), "daemon exited before ready: {}", fs::read_to_string(fixture.dir.join("daemon.log")).unwrap());
            assert!(Instant::now() < deadline, "daemon did not become ready");
            thread::sleep(Duration::from_millis(20));
        }
        fixture
    }

    fn command(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_rustdock"))
            .args(args).arg("--runtime-dir").arg(self.dir.join("runtime"))
            .stdin(Stdio::null()).output().unwrap()
    }

    fn deploy(&self, image: &str, automatic: bool) -> Output {
        let rollback = if automatic { "deploy:\n  rollback: automatic\n" } else { "" };
        let yaml = format!("version: 1\napp:\n  name: app\n  image: {image}\n  port: {}\n  healthcheck:\n    path: /health\n    interval: 10ms\n    timeout: 200ms\n    retries: 1\n{rollback}", self.port);
        let file = self.dir.join("app.yaml");
        fs::write(&file, yaml).unwrap();
        self.command(&["deploy", "--file", file.to_str().unwrap()])
    }

    fn assert_container(&self, id: &str, name: &str, running: bool) {
        let container = self.dir.join(id);
        assert_eq!(fs::read_to_string(container.join("name")).unwrap(), name);
        assert_eq!(fs::read_to_string(container.join("running")).unwrap(), running.to_string());
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
        self.stop_health.store(true, Ordering::Relaxed);
        if let Some(health) = self.health.take() { let _ = health.join(); }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn assert_success(output: &Output) {
    assert!(output.status.success(), "stdout: {}\nstderr: {}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
}

#[test]
fn failed_health_automatically_restores_previous_container() {
    let fixture = Fixture::new();
    assert_success(&fixture.deploy("v1", true));
    let result = fixture.deploy("v2", true);
    assert!(!result.status.success(), "failed deployment must not report success");
    assert!(String::from_utf8_lossy(&result.stderr).contains("automatic rollback succeeded"));
    fixture.assert_container("id-v1", "rustdock-app", true);
}

#[test]
fn failed_health_of_restored_container_is_not_reported_as_success() {
    let fixture = Fixture::new();
    assert_success(&fixture.deploy("v1", true));
    fs::write(fixture.dir.join("fail-old-health"), "").unwrap();
    let result = fixture.deploy("v2", true);
    assert!(!result.status.success());
    fixture.assert_container("id-v1", "rustdock-app", true);
    let output = format!("{}{}", String::from_utf8_lossy(&result.stdout), String::from_utf8_lossy(&result.stderr));
    assert!(!output.contains("Health check succeeded"), "restored container was unhealthy: {output}");
    assert!(output.contains("automatic rollback failed"), "{output}");
    assert!(!output.contains("automatic rollback succeeded"), "{output}");
    fixture.assert_container("id-v2", "rustdock-app-failed", false);
}

#[test]
fn default_failure_preserves_manual_rollback_behavior() {
    let fixture = Fixture::new();
    assert_success(&fixture.deploy("v1", false));
    assert!(!fixture.deploy("v2", false).status.success());
    fixture.assert_container("id-v1", "rustdock-app-previous", false);
    fixture.assert_container("id-v2", "rustdock-app", true);
    assert_success(&fixture.command(&["rollback", "app"]));
    fixture.assert_container("id-v1", "rustdock-app", true);
}

#[test]
fn failed_pull_does_not_replace_active_container() {
    let fixture = Fixture::new();
    assert_success(&fixture.deploy("v1", true));
    fs::write(fixture.dir.join("fail-pull"), "").unwrap();
    assert!(!fixture.deploy("v2", true).status.success());
    fixture.assert_container("id-v1", "rustdock-app", true);
    assert!(!fixture.dir.join("id-v2").exists());
}

#[test]
fn failed_run_with_no_replacement_restores_previous_container() {
    let fixture = Fixture::new();
    assert_success(&fixture.deploy("v1", true));
    fs::write(fixture.dir.join("fail-run"), "").unwrap();
    let result = fixture.deploy("v2", true);
    assert!(!result.status.success());
    let error = String::from_utf8_lossy(&result.stderr);
    assert!(error.contains("docker run failed") && error.contains("automatic rollback succeeded"), "{error}");
    fixture.assert_container("id-v1", "rustdock-app", true);
}

#[test]
fn first_failed_deployment_has_no_previous_container_to_restore() {
    let fixture = Fixture::new();
    assert!(!fixture.deploy("v2", true).status.success());
    fixture.assert_container("id-v2", "rustdock-app", true);
    assert!(!fixture.dir.join("id-v1").exists());
}
