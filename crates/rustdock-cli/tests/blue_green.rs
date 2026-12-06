#![cfg(unix)]

use serde_json::{Value, json};
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex, atomic::{AtomicBool, AtomicU64, Ordering}};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

static NEXT: AtomicU64 = AtomicU64::new(0);

// The fake keeps immutable IDs and models separate published ports for containers
// exposing the same internal port. Name collisions and unknown IDs are errors.
const DOCKER: &str = r##"#!/bin/sh
set -eu
cd "$FAKE_DOCKER"
printf '%s\n' "$*" >> commands
case "$1" in
  pull) ;;
  ps)
    for d in id-*; do
      [ -d "$d" ] || continue
      printf '{"ID":"%s","Names":"%s","Image":"%s","Status":"running","Ports":""}\n' "$d" "$(cat "$d/name")" "$(cat "$d/image")"
    done ;;
  inspect)
    id=$4
    [ -d "$id" ] || exit 1
    running=$(cat "$id/running")
    port=$(cat "$id/port")
    if [ "$running" = true ]; then ports="[{\"HostIp\":\"127.0.0.1\",\"HostPort\":\"$port\"}]"; else ports=null; fi
    printf '{"Id":"%s","Image":"%s","State":{"Running":%s},"Config":{"Labels":{"rustdock.owner":"rustdock","rustdock.app":"app","rustdock.port":"8080","rustdock.healthcheck":"{\\"path\\":\\"/health\\",\\"interval_ms\\":10,\\"timeout_ms\\":5000,\\"retries\\":1}"}},"HostConfig":{"PortBindings":{"8080/tcp":[{"HostIp":"127.0.0.1","HostPort":""}]}},"NetworkSettings":{"Ports":{"8080/tcp":%s}},"Mounts":[]}\n' "$id" "$(cat "$id/image")" "$running" "$ports" ;;
  run)
    name= image= publish=
    while [ "$#" -gt 0 ]; do
      case "$1" in --name) name=$2; shift ;; -p|--publish) publish=$2; shift ;; esac
      image=$1; shift
    done
    [ "$publish" = '127.0.0.1::8080' ] || { echo "unexpected publish $publish" >&2; exit 1; }
    id="id-$image"
    [ ! -d "$id" ] || exit 1
    for d in id-*; do [ ! -d "$d" ] || [ "$(cat "$d/name")" != "$name" ] || exit 1; done
    case "$image" in v1) port=$PORT1 ;; v2) port=$PORT2 ;; v3) port=$PORT3 ;; *) exit 1 ;; esac
    mkdir "$id"; printf %s "$name" > "$id/name"; printf %s "$image" > "$id/image"; printf %s "$port" > "$id/port"; printf true > "$id/running"
    echo "$id" ;;
  stop|start)
    [ -d "$2" ] || exit 1
    if [ "$1" = stop ]; then printf false > "$2/running"; else printf true > "$2/running"; fi ;;
  rename)
    [ ! -f fail-rename ] || exit 1
    [ -d "$2" ] || exit 1
    for d in id-*; do [ ! -d "$d" ] || [ "$(cat "$d/name")" != "$3" ] || exit 1; done
    printf %s "$3" > "$2/name" ;;
  rm) [ -d "$2" ] || exit 1; rm -r "$2" ;;
  logs) [ -d "$4" ] || exit 1; printf '%s\n' "$4" ;;
  *) echo "unexpected docker command: $*" >&2; exit 1 ;;
esac
"##;

struct Fixture {
    dir: PathBuf,
    ports: [u16; 3],
    config: Arc<Mutex<Value>>,
    release: Arc<AtomicBool>,
    probing: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    workers: Vec<JoinHandle<()>>,
    daemon: Child,
}

impl Fixture {
    fn new() -> Self {
        let dir = PathBuf::from("/tmp").canonicalize().unwrap().join(format!("rd-bg-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        let docker = dir.join("docker");
        fs::write(&docker, DOCKER).unwrap();
        fs::set_permissions(docker, fs::Permissions::from_mode(0o700)).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));
        let probing = Arc::new(AtomicBool::new(false));
        let mut workers = Vec::new();
        let mut ports = [0; 3];
        for (index, port) in ports.iter_mut().enumerate() {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            *port = listener.local_addr().unwrap().port();
            listener.set_nonblocking(true).unwrap();
            let (stop, release, probing) = (stop.clone(), release.clone(), probing.clone());
            workers.push(thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let mut request = [0; 1024];
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                            let _ = stream.read(&mut request);
                            if index == 1 {
                                probing.store(true, Ordering::SeqCst);
                                while !release.load(Ordering::SeqCst) && !stop.load(Ordering::SeqCst) { thread::sleep(Duration::from_millis(2)); }
                            }
                            let status = if index == 2 { "503 Service Unavailable" } else { "200 OK" };
                            let _ = write!(stream, "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(2)),
                        Err(e) => panic!("health listener: {e}"),
                    }
                }
            }));
        }
        let socket = dir.join("admin.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let config = Arc::new(Mutex::new(json!({"admin":{"listen":format!("unix/{}", socket.display())}})));
        let (state, done) = (config.clone(), stop.clone());
        let reject = dir.join("reject-route-update");
        workers.push(thread::spawn(move || {
            while !done.load(Ordering::SeqCst) {
                let (mut stream, _) = match listener.accept() {
                    Ok(pair) => pair,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => { thread::sleep(Duration::from_millis(2)); continue; }
                    Err(e) => panic!("admin listener: {e}"),
                };
                stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                let mut data = Vec::new();
                let (body_start, length) = loop {
                    let mut buf = [0; 4096];
                    let n = stream.read(&mut buf).unwrap();
                    if n == 0 { break (0, 0); }
                    data.extend_from_slice(&buf[..n]);
                    if let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                        let headers = String::from_utf8_lossy(&data[..end]);
                        let length = headers.lines().find_map(|line| line.strip_prefix("Content-Length: ")).unwrap().parse::<usize>().unwrap();
                        if data.len() >= end + 4 + length { break (end + 4, length); }
                    }
                };
                if body_start == 0 { continue; }
                let post = data.starts_with(b"POST ");
                if post && fs::remove_file(&reject).is_ok() {
                    stream.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
                    continue;
                }
                if post { *state.lock().unwrap() = serde_json::from_slice(&data[body_start..body_start + length]).unwrap(); }
                let body = if post { Vec::new() } else { serde_json::to_vec(&*state.lock().unwrap()).unwrap() };
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).unwrap();
                stream.write_all(&body).unwrap();
            }
        }));
        let daemon = Self::spawn_daemon(&dir, ports);
        let mut fixture = Self { dir, ports, config, release, probing, stop, workers, daemon };
        fixture.wait_ready();
        fixture
    }

    fn spawn_daemon(dir: &std::path::Path, ports: [u16; 3]) -> Child {
        let path = format!("{}:{}", dir.display(), std::env::var("PATH").unwrap_or_default());
        Command::new(env!("CARGO_BIN_EXE_rustdock"))
            .args(["daemon", "start", "--foreground", "--runtime-dir"]).arg(dir.join("runtime"))
            .env("PATH", path).env("FAKE_DOCKER", dir).env("RUSTDOCK_STATE_DIR", dir)
            .env("RUSTDOCK_CADDY_ADMIN_SOCKET", dir.join("admin.sock"))
            .env("PORT1", ports[0].to_string()).env("PORT2", ports[1].to_string()).env("PORT3", ports[2].to_string())
            .stdin(Stdio::null()).stdout(Stdio::null()).stderr(fs::File::create(dir.join("daemon.log")).unwrap()).spawn().unwrap()
    }

    fn restart(&mut self) {
        self.daemon.kill().unwrap();
        self.daemon.wait().unwrap();
        self.daemon = Self::spawn_daemon(&self.dir, self.ports);
        self.wait_ready();
    }

    fn wait_ready(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            if self.command(&["daemon", "status"]).status.success() { break; }
            assert!(self.daemon.try_wait().unwrap().is_none(), "daemon exited: {}", fs::read_to_string(self.dir.join("daemon.log")).unwrap());
            assert!(Instant::now() < deadline, "daemon did not become ready");
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn command(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_rustdock")).args(args).arg("--runtime-dir").arg(self.dir.join("runtime"))
            .stdin(Stdio::null()).output().unwrap()
    }

    fn deploy_start(&self, image: &str) -> Child {
        let file = self.dir.join(format!("{image}.yaml"));
        fs::write(&file, format!("version: 1\napp:\n  name: app\n  image: {image}\n  port: 8080\n  healthcheck:\n    path: /health\n    interval: 10ms\n    timeout: 5s\n    retries: 1\ndeploy:\n  strategy: blue-green\nroute:\n  domain: app.example.com\n  tls: automatic\n")).unwrap();
        Command::new(env!("CARGO_BIN_EXE_rustdock")).args(["deploy", "--file"]).arg(file).arg("--runtime-dir").arg(self.dir.join("runtime"))
            .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap()
    }

    fn route_port(&self) -> u16 {
        let config = self.config.lock().unwrap();
        let dial = config.pointer("/apps/http/servers/rustdock/routes/0/handle/0/upstreams/0/dial").and_then(Value::as_str).unwrap();
        dial.strip_prefix("127.0.0.1:").unwrap().parse().unwrap()
    }

    fn container(&self, id: &str, name: &str, running: bool) {
        assert_eq!(fs::read_to_string(self.dir.join(id).join("name")).unwrap(), name);
        assert_eq!(fs::read_to_string(self.dir.join(id).join("running")).unwrap(), running.to_string());
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
        self.stop.store(true, Ordering::SeqCst);
        for worker in self.workers.drain(..) { let _ = worker.join(); }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn success(output: Output) {
    assert!(output.status.success(), "stdout: {}\nstderr: {}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
}

#[test]
fn staging_preserves_old_route_until_health_then_cutover_and_rollback() {
    let f = Fixture::new();
    success(f.deploy_start("v1").wait_with_output().unwrap());
    assert_eq!(f.route_port(), f.ports[0]);
    let candidate = f.deploy_start("v2");
    let deadline = Instant::now() + Duration::from_secs(4);
    while !f.probing.load(Ordering::SeqCst) {
        assert!(Instant::now() < deadline, "candidate health check did not start");
        thread::sleep(Duration::from_millis(5));
    }
    f.container("id-v1", "rustdock-app", true);
    f.container("id-v2", "rustdock-app-candidate", true);
    assert_ne!(f.ports[0], f.ports[1]);
    assert_eq!(f.route_port(), f.ports[0]);
    let ps = f.command(&["ps"]);
    assert!(ps.status.success());
    let ps = String::from_utf8(ps.stdout).unwrap();
    assert!(ps.contains("v1\trunning (candidate testing)\thealthy") && !ps.contains("v2"), "{ps}");
    f.release.store(true, Ordering::SeqCst);
    success(candidate.wait_with_output().unwrap());
    assert_eq!(f.route_port(), f.ports[1]);
    f.container("id-v2", "rustdock-app", true);
    f.container("id-v1", "rustdock-app-previous", false);

    let failed = f.deploy_start("v3").wait_with_output().unwrap();
    assert!(!failed.status.success(), "unhealthy candidate must fail");
    assert_eq!(f.route_port(), f.ports[1]);
    f.container("id-v2", "rustdock-app", true);
    f.container("id-v3", "rustdock-app-candidate", false);
    f.container("id-v1", "rustdock-app-previous", false);
    success(f.command(&["rollback", "app"]));
    assert_eq!(f.route_port(), f.ports[0]);
    f.container("id-v1", "rustdock-app", true);
}

#[test]
fn restart_abandons_candidate_when_route_still_points_to_original() {
    let mut f = Fixture::new();
    success(f.deploy_start("v1").wait_with_output().unwrap());
    let deployment = f.deploy_start("v2");
    let deadline = Instant::now() + Duration::from_secs(4);
    while !f.probing.load(Ordering::SeqCst) {
        assert!(Instant::now() < deadline, "candidate probe never started");
        thread::sleep(Duration::from_millis(5));
    }
    f.restart();
    assert!(!deployment.wait_with_output().unwrap().status.success());
    assert_eq!(f.route_port(), f.ports[0]);
    f.container("id-v1", "rustdock-app", true);
    f.container("id-v2", "rustdock-app-candidate", false);
}

#[test]
fn restart_finishes_cleanup_when_candidate_route_is_verified() {
    let mut f = Fixture::new();
    success(f.deploy_start("v1").wait_with_output().unwrap());
    fs::write(f.dir.join("fail-rename"), "").unwrap();
    f.release.store(true, Ordering::SeqCst);
    let deployment = f.deploy_start("v2").wait_with_output().unwrap();
    assert!(!deployment.status.success());
    assert!(String::from_utf8_lossy(&deployment.stderr).contains("traffic switched"));
    assert_eq!(f.route_port(), f.ports[1]);
    f.container("id-v1", "rustdock-app", true);
    f.container("id-v2", "rustdock-app-candidate", true);
    let ps = f.command(&["ps"]);
    assert!(ps.status.success() && String::from_utf8_lossy(&ps.stdout).contains("v2\trunning (last verified target; cleanup pending)"));
    let logs = f.command(&["logs", "app"]);
    assert!(logs.status.success(), "{}", String::from_utf8_lossy(&logs.stderr));
    assert_eq!(logs.stdout, b"id-v2\n");
    fs::remove_file(f.dir.join("fail-rename")).unwrap();
    let live_config = f.config.lock().unwrap().clone();
    f.config.lock().unwrap()["apps"]["http"]["servers"]["rustdock"]["routes"][0]["handle"][0]["upstreams"][0]["dial"] = json!("127.0.0.1:1");
    f.restart();
    assert_eq!(f.route_port(), 1);
    f.container("id-v1", "rustdock-app", true);
    f.container("id-v2", "rustdock-app-candidate", true);
    *f.config.lock().unwrap() = live_config;
    f.restart();
    assert_eq!(f.route_port(), f.ports[1]);
    f.container("id-v2", "rustdock-app", true);
    f.container("id-v1", "rustdock-app-previous", false);
}

#[test]
fn rejected_caddy_update_keeps_original_container_and_route() {
    let f = Fixture::new();
    success(f.deploy_start("v1").wait_with_output().unwrap());
    fs::write(f.dir.join("reject-route-update"), "").unwrap();
    f.release.store(true, Ordering::SeqCst);
    let output = f.deploy_start("v2").wait_with_output().unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("route was not switched"));
    assert_eq!(f.route_port(), f.ports[0]);
    f.container("id-v1", "rustdock-app", true);
    f.container("id-v2", "rustdock-app-candidate", false);
}
