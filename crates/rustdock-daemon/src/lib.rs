//! Local daemon and its IPC client.

mod blue_green;
mod state;
mod watch;

use std::collections::{BTreeMap, VecDeque};
use std::ffi::{CString, OsStr};
use std::fs::{DirBuilder, File};
use std::io::{self, Read, Write};
use std::mem::{self, MaybeUninit};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

const SOCKET: &str = "daemon.sock";
const LOCK: &str = "daemon.lock";
const LOG: &str = "daemon.log";
const READY_FD: &str = "RUSTDOCK_DAEMON_READY_FD";
const VERSION: u8 = 1;
const MAX_MESSAGE: usize = 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(2);
const DEPLOY_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const DASHBOARD_TIMEOUT: Duration = Duration::from_secs(3);
const DASHBOARD_LOG_LIMIT: usize = 256 * 1024;
const MAX_CLIENTS: usize = 64;

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u8,
    operation: Operation,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(tag = "type", content = "yaml", rename_all = "snake_case")]
enum Operation {
    Status,
    Stop,
    Deploy { yaml: String, dotenv: BTreeMap<String, String> },
    Rollback { name: String },
    List,
    Dashboard,
    Lifecycle { action: String, name: String },
    RouteStatus { name: String },
    Logs { name: String, tail: u64, follow: bool },
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Response {
    version: u8,
    result: Result<String, String>,
}

/// A read-only view of one managed application.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct DashboardRow {
    pub name: String,
    pub image: String,
    pub status: String,
    pub activity: Option<String>,
    pub health: String,
    pub last_check_seconds: Option<u64>,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Progress {
    version: u8,
    progress: String,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct LogEvent {
    version: u8,
    bytes: Vec<u8>,
}

#[derive(serde::Deserialize)]
#[serde(untagged)]
enum LogResponse {
    Final(Response),
    Event(LogEvent),
}

#[derive(serde::Deserialize)]
#[serde(untagged)]
enum DeployResponse {
    Final(Response),
    Progress(Progress),
}

fn context(action: &str, err: io::Error) -> io::Error {
    io::Error::new(err.kind(), format!("{action}: {err}"))
}

fn cstring(value: &OsStr) -> io::Result<CString> {
    CString::new(value.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains a NUL byte"))
}

fn runtime_path(path: Option<&Path>) -> io::Result<PathBuf> {
    if let Some(path) = path {
        return Ok(path.to_owned());
    }
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR").filter(|s| !s.is_empty()) {
        return Ok(PathBuf::from(dir).join("rustdock"));
    }
    let home = std::env::var_os("HOME")
        .filter(|s| !s.is_empty())
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "neither XDG_RUNTIME_DIR nor HOME is set"))?;
    Ok(PathBuf::from(home).join(".rustdock/run"))
}

fn stat_fd(fd: RawFd) -> io::Result<libc::stat> {
    let mut stat = MaybeUninit::<libc::stat>::uninit();
    if unsafe { libc::fstat(fd, stat.as_mut_ptr()) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { stat.assume_init() })
}

fn stat_at(dir: RawFd, name: &str) -> io::Result<Option<libc::stat>> {
    let name = CString::new(name).expect("constant filename");
    let mut stat = MaybeUninit::<libc::stat>::uninit();
    if unsafe { libc::fstatat(dir, name.as_ptr(), stat.as_mut_ptr(), libc::AT_SYMLINK_NOFOLLOW) } == -1 {
        let err = io::Error::last_os_error();
        return if err.kind() == io::ErrorKind::NotFound { Ok(None) } else { Err(err) };
    }
    Ok(Some(unsafe { stat.assume_init() }))
}

fn owned(stat: &libc::stat) -> bool {
    stat.st_uid == unsafe { libc::geteuid() }
}

struct Runtime {
    path: PathBuf,
    dir: File,
}

impl Runtime {
    fn open(path: Option<&Path>, create: bool) -> io::Result<Self> {
        // Remove trailing separators and `.` so O_NOFOLLOW also applies when
        // the supplied path ends in `/` or `/.`.
        let path: PathBuf = runtime_path(path)?.components().collect();
        if create {
            let mut builder = DirBuilder::new();
            builder.recursive(true).mode(0o700);
            builder.create(&path).map_err(|e| context("creating runtime directory", e))?;
        }
        let name = cstring(path.as_os_str())?;
        let fd = unsafe { libc::open(name.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
        if fd == -1 {
            return Err(context("opening runtime directory (must not be a symlink)", io::Error::last_os_error()));
        }
        let dir = unsafe { File::from_raw_fd(fd) };
        let stat = stat_fd(fd).map_err(|e| context("checking runtime directory", e))?;
        if !owned(&stat) {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "runtime directory is not owned by the current user"));
        }
        if stat.st_mode & 0o077 != 0 {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "runtime directory is not private"));
        }
        Ok(Self { path, dir })
    }

    fn lock(&self) -> io::Result<File> {
        let name = CString::new(LOCK).expect("constant filename");
        let fd = unsafe { libc::openat(self.dir.as_raw_fd(), name.as_ptr(), libc::O_RDWR | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK, 0o600) };
        if fd == -1 {
            return Err(context("opening daemon lock", io::Error::last_os_error()));
        }
        let file = unsafe { File::from_raw_fd(fd) };
        let stat = stat_fd(fd).map_err(|e| context("checking daemon lock", e))?;
        if !owned(&stat) || stat.st_mode & libc::S_IFMT != libc::S_IFREG || stat.st_nlink != 1 {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "daemon lock must be a regular, singly linked file owned by the current user"));
        }
        if unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) } == -1 {
            let err = io::Error::last_os_error();
            return if err.kind() == io::ErrorKind::WouldBlock {
                Err(io::Error::new(io::ErrorKind::AddrInUse, "a daemon is already running in this runtime directory"))
            } else {
                Err(context("locking daemon lock", err))
            };
        }
        if unsafe { libc::fchmod(fd, 0o600) } == -1 {
            return Err(context("making daemon lock private", io::Error::last_os_error()));
        }
        Ok(file)
    }

    fn log(&self) -> io::Result<File> {
        let name = CString::new(LOG).expect("constant filename");
        let fd = unsafe { libc::openat(self.dir.as_raw_fd(), name.as_ptr(), libc::O_WRONLY | libc::O_APPEND | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK, 0o600) };
        if fd == -1 {
            return Err(context("opening daemon log", io::Error::last_os_error()));
        }
        let file = unsafe { File::from_raw_fd(fd) };
        let stat = stat_fd(fd).map_err(|e| context("checking daemon log", e))?;
        if !owned(&stat) || stat.st_mode & libc::S_IFMT != libc::S_IFREG || stat.st_nlink != 1 {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "daemon log must be a regular, singly linked file owned by the current user"));
        }
        if unsafe { libc::fchmod(fd, 0o600) } == -1 {
            return Err(context("making daemon log private", io::Error::last_os_error()));
        }
        Ok(file)
    }

    fn socket_stat(&self) -> io::Result<Option<libc::stat>> {
        let stat = stat_at(self.dir.as_raw_fd(), SOCKET)?;
        if let Some(stat) = &stat {
            if !owned(stat) || stat.st_mode & libc::S_IFMT != libc::S_IFSOCK {
                return Err(io::Error::new(io::ErrorKind::PermissionDenied, "daemon socket path is not a socket owned by the current user"));
            }
        }
        Ok(stat)
    }

    fn remove_socket(&self) -> io::Result<()> {
        let name = CString::new(SOCKET).expect("constant filename");
        if unsafe { libc::unlinkat(self.dir.as_raw_fd(), name.as_ptr(), 0) } == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

// Keep the lock until after this guard has removed the socket. Never remove a
// replacement socket created by another process.
struct SocketGuard<'a> {
    runtime: &'a Runtime,
    dev: libc::dev_t,
    ino: libc::ino_t,
}

impl Drop for SocketGuard<'_> {
    fn drop(&mut self) {
        if let Ok(Some(stat)) = self.runtime.socket_stat() {
            if stat.st_dev == self.dev && stat.st_ino == self.ino {
                if let Err(err) = self.runtime.remove_socket() {
                    eprintln!("failed to remove daemon socket: {err}");
                }
            }
        }
    }
}

struct Signals {
    read: UnixStream,
    write: UnixStream,
    ids: Vec<signal_hook::SigId>,
}

impl Signals {
    fn new() -> io::Result<Self> {
        let (read, write) = UnixStream::pair()?;
        read.set_nonblocking(true)?;
        write.set_nonblocking(true)?;
        let mut signals = Self { read, write: write.try_clone()?, ids: Vec::new() };
        for signal in [libc::SIGINT, libc::SIGTERM] {
            let id = signal_hook::low_level::pipe::register(signal, write.try_clone()?)?;
            signals.ids.push(id);
        }
        Ok(signals)
    }
}

impl Drop for Signals {
    fn drop(&mut self) {
        for id in self.ids.drain(..) {
            signal_hook::low_level::unregister(id);
        }
    }
}

// The same deadline covers the entire operation, not just each individual read.
// A readable signal pipe always takes priority over client traffic.
fn wait_ready(fd: RawFd, events: libc::c_short, signal: Option<RawFd>, deadline: Option<Instant>) -> io::Result<()> {
    loop {
        let millis = if let Some(deadline) = deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "daemon operation timed out"));
            }
            remaining.as_millis().saturating_add(1).min(i32::MAX as u128) as i32
        } else {
            -1
        };
        let mut fds = [
            libc::pollfd { fd, events, revents: 0 },
            libc::pollfd { fd: signal.unwrap_or(-1), events: libc::POLLIN, revents: 0 },
        ];
        let result = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, millis) };
        if result == -1 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted { continue; }
            return Err(err);
        }
        if fds[1].revents != 0 {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "daemon shutdown requested"));
        }
        if fds[0].revents & libc::POLLNVAL != 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid daemon socket"));
        }
        if fds[0].revents != 0 { return Ok(()); }
    }
}

fn write_message(stream: &mut UnixStream, message: &[u8], signal: Option<RawFd>, deadline: Instant) -> io::Result<()> {
    let mut remaining = message;
    while !remaining.is_empty() {
        wait_ready(stream.as_raw_fd(), libc::POLLOUT, signal, Some(deadline))?;
        match stream.write(remaining) {
            Ok(0) => return Err(io::Error::new(io::ErrorKind::WriteZero, "daemon socket closed during write")),
            Ok(n) => remaining = &remaining[n..],
            Err(e) if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn read_frame_until(stream: &mut UnixStream, pending: &mut Vec<u8>, signal: Option<RawFd>, deadline: Option<Instant>) -> io::Result<Vec<u8>> {
    let mut buf = [0u8; 8192];
    loop {
        if let Some(end) = pending.iter().position(|&byte| byte == b'\n') {
            if end >= MAX_MESSAGE {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "daemon message exceeds the size limit"));
            }
            return Ok(pending.drain(..=end).collect());
        }
        if pending.len() >= MAX_MESSAGE {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "daemon message exceeds the size limit"));
        }
        wait_ready(stream.as_raw_fd(), libc::POLLIN, signal, deadline)?;
        match stream.read(&mut buf) {
            Ok(0) => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "daemon socket closed before a complete message")),
            Ok(n) => pending.extend_from_slice(&buf[..n]),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}

fn read_frame(stream: &mut UnixStream, pending: &mut Vec<u8>, signal: Option<RawFd>, deadline: Instant) -> io::Result<Vec<u8>> {
    read_frame_until(stream, pending, signal, Some(deadline))
}

fn read_message(stream: &mut UnixStream, signal: Option<RawFd>, deadline: Instant) -> io::Result<Vec<u8>> {
    read_frame(stream, &mut Vec::new(), signal, deadline)
}

fn send_json<T: serde::Serialize>(stream: &mut UnixStream, value: &T, signal: Option<RawFd>, deadline: Instant) -> io::Result<()> {
    let mut message = serde_json::to_vec(value).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    if message.len() >= MAX_MESSAGE {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "daemon message exceeds the size limit"));
    }
    message.push(b'\n');
    write_message(stream, &message, signal, deadline)
}

// Check both shutdown and peer closure without consuming any client data.
fn session_cancelled(socket: RawFd, signal: RawFd) -> bool {
    let mut fds = [
        libc::pollfd { fd: socket, events: libc::POLLIN, revents: 0 },
        libc::pollfd { fd: signal, events: libc::POLLIN, revents: 0 },
    ];
    let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, 0) };
    if ready < 0 {
        return io::Error::last_os_error().kind() != io::ErrorKind::Interrupted;
    }
    if fds[1].revents != 0 || fds[0].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
        return true;
    }
    if fds[0].revents & libc::POLLIN != 0 {
        let mut byte = 0u8;
        let n = unsafe { libc::recv(socket, &mut byte as *mut u8 as *mut libc::c_void, 1, libc::MSG_PEEK | libc::MSG_DONTWAIT) };
        return n == 0 || (n < 0 && !matches!(io::Error::last_os_error().kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted));
    }
    false
}

type Routing = Mutex<Option<rustdock_route::Router>>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Activity { Starting, Candidate }

type Starting = Mutex<BTreeMap<String, Activity>>;

struct StartingGuard<'a> {
    starting: &'a Starting,
    name: String,
}

impl<'a> StartingGuard<'a> {
    fn new(starting: &'a Starting, name: &str) -> Self {
        Self::register(starting, name, Activity::Starting)
    }

    fn candidate(starting: &'a Starting, name: &str) -> Self {
        Self::register(starting, name, Activity::Candidate)
    }

    fn register(starting: &'a Starting, name: &str, activity: Activity) -> Self {
        starting.lock().unwrap_or_else(|e| e.into_inner()).insert(name.to_owned(), activity);
        Self { starting, name: name.to_owned() }
    }
}

impl Drop for StartingGuard<'_> {
    fn drop(&mut self) {
        self.starting.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.name);
    }
}

fn shutdown_requested(signal: RawFd) -> bool {
    let mut fd = libc::pollfd { fd: signal, events: libc::POLLIN, revents: 0 };
    (unsafe { libc::poll(&mut fd, 1, 0) }) != 0
}

fn wait_for_health(spec: &rustdock_config::Deployment, signal: RawFd, progress: &mut dyn FnMut(&str)) -> Result<(), String> {
    let Some(check) = &spec.healthcheck else { return Ok(()); };
    wait_for_probe(check, spec.port, signal, progress, &|| {
        rustdock_deploy::is_running(&spec.name).map_err(|e| e.to_string())
    })
}

fn wait_for_probe(
    check: &rustdock_config::HealthCheck,
    port: u16,
    signal: RawFd,
    progress: &mut dyn FnMut(&str),
    is_running: &dyn Fn() -> Result<bool, String>,
) -> Result<(), String> {
    for attempt in 1..=check.retries {
        if shutdown_requested(signal) {
            return Err("daemon shutdown requested during health check".into());
        }
        progress(&format!("Health check attempt {attempt}/{}...\n", check.retries));
        match is_running() {
            Ok(true) => {}
            Ok(false) => return Err("container stopped during health check".into()),
            Err(e) => return Err(format!("checking container state failed: {e}")),
        }
        // The probe has its own total deadline. Wait separately so shutdown does
        // not have to wait for a slow HTTP endpoint to reach that deadline.
        let (tx, rx) = mpsc::sync_channel(1);
        let path = check.path.clone();
        let timeout = Duration::from_millis(check.timeout_ms);
        thread::spawn(move || { let _ = tx.send(rustdock_watch::probe(port, &path, timeout)); });
        loop {
            if shutdown_requested(signal) {
                return Err("daemon shutdown requested during health check".into());
            }
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(true) => {
                    progress("Health check succeeded.\n");
                    return Ok(());
                }
                Ok(false) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
        if attempt < check.retries {
            let deadline = Instant::now() + Duration::from_millis(check.interval_ms);
            match wait_ready(signal, libc::POLLIN, Some(signal), Some(deadline)) {
                Err(e) if e.kind() == io::ErrorKind::TimedOut => {}
                _ => return Err("daemon shutdown requested during health check".into()),
            }
        }
    }
    Err("health check failed".into())
}

fn selected_targets(journal: &BTreeMap<String, state::App>) -> BTreeMap<&str, &str> {
    journal.iter().filter_map(|(name, app)| {
        let cutover = app.cutover.as_ref()?;
        (cutover.phase == state::CutoverPhase::Committed).then_some((name.as_str(), cutover.target_id.as_deref()?))
    }).collect()
}

fn watch_port(app: &state::App, container: &rustdock_deploy::ContainerInfo) -> Option<u16> {
    let port = container.port.filter(|_| app.watch_known && app.pending.is_none() && container.running)?;
    let route = if let Some(cutover) = &app.cutover {
        let (id, route) = match cutover.phase {
            state::CutoverPhase::Preparing => (&cutover.source_id, &cutover.before),
            state::CutoverPhase::Committed => (&cutover.target_id, &cutover.after),
            state::CutoverPhase::Switching => return None,
        };
        if id.as_deref() != Some(&container.id) { return None; }
        Some(route.as_ref()?)
    } else {
        app.active.as_ref()
    };
    route.is_none_or(|route| route.port == port).then_some(port)
}

fn resolve_watch() -> Result<Vec<watch::Target>, String> {
    let journal = state::snapshot().map_err(|e| e.to_string())?;
    if !journal.values().any(|app| app.watch_known) { return Ok(Vec::new()); }
    let containers = rustdock_deploy::list_watched(&selected_targets(&journal)).map_err(|e| e.to_string())?;
    Ok(containers.into_iter().filter_map(|container| {
        let app = journal.get(&container.name)?;
        let port = watch_port(app, &container)?;
        let interval = Duration::from_millis(container.watch_interval_ms?);
        let check = container.healthcheck?;
        Some(watch::Target {
            name: container.name, id: container.id, port, path: check.path, interval,
            timeout: Duration::from_millis(check.timeout_ms),
        })
    }).collect())
}

fn dashboard_rows(starting: &Starting, monitor: &watch::Monitor, probe: bool) -> Result<Vec<(DashboardRow, String)>, String> {
    let journal = state::snapshot().map_err(|e| e.to_string())?;
    let containers = rustdock_deploy::list_selected(&selected_targets(&journal)).map_err(|e| e.to_string())?;
    let active = starting.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let on_demand = |container: &rustdock_deploy::ContainerInfo| {
        container.watch_interval_ms.is_none() && container.running && container.healthcheck.is_some()
            && active.get(&container.name) != Some(&Activity::Starting)
    };
    let health: Vec<_> = if probe {
        containers.iter().map(|_| std::sync::atomic::AtomicBool::new(false)).collect()
    } else { Vec::new() };
    let next = AtomicUsize::new(0);
    thread::scope(|scope| {
        for _ in 0..if probe { containers.iter().filter(|container| on_demand(container)).count().min(8) } else { 0 } {
            scope.spawn(|| loop {
                let index = next.fetch_add(1, Ordering::Relaxed);
                let Some(container) = containers.get(index) else { break; };
                if on_demand(container) && let Some(check) = &container.healthcheck {
                    let ok = container.port.is_some_and(|port| rustdock_watch::probe(port, &check.path, Duration::from_millis(check.timeout_ms)));
                    health[index].store(ok, Ordering::Relaxed);
                }
            });
        }
    });
    let mut rows = Vec::with_capacity(containers.len());
    for (index, container) in containers.into_iter().enumerate() {
        let app = journal.get(&container.name);
        let reading = if container.watch_interval_ms.is_some() {
            app.and_then(|app| watch_port(app, &container))
                .and_then(|port| monitor.reading(&container.name, &container.id, port))
        } else { None };
        let health = if active.get(&container.name) == Some(&Activity::Starting) {
            "starting"
        } else if !container.running {
            "stopped"
        } else if container.watch_interval_ms.is_some() {
            reading.as_ref().map_or("pending", |reading| reading.status)
        } else if container.healthcheck.is_none() {
            "not configured"
        } else if !probe { "not monitored" } else if health[index].load(Ordering::Relaxed) { "healthy" } else { "unhealthy" };
        let activity = match app.and_then(|app| app.cutover.as_ref()).map(|tx| tx.phase) {
            Some(state::CutoverPhase::Committed) => Some("last verified target; cleanup pending"),
            Some(state::CutoverPhase::Switching) => Some("cutover pending; route not confirmed"),
            _ if active.get(&container.name) == Some(&Activity::Candidate) => Some("candidate testing"),
            _ if app.is_some_and(|app| app.cutover.is_some()) => Some("candidate interrupted"),
            _ => None,
        };
        rows.push((DashboardRow {
            name: container.name,
            image: container.image,
            status: container.status,
            activity: activity.map(str::to_owned),
            health: health.to_owned(),
            last_check_seconds: reading.map(|reading| reading.age.as_secs()),
        }, container.ports));
    }
    Ok(rows)
}

fn list_with_health(starting: &Starting, monitor: &watch::Monitor) -> Result<String, String> {
    use std::fmt::Write as _;
    let mut output = String::from("NAME\tIMAGE\tSTATUS\tHEALTH\tPORTS\tLAST CHECK\n");
    for (row, ports) in dashboard_rows(starting, monitor, true)? {
        write!(output, "rustdock-{}\t{}\t{}", row.name, row.image, row.status).unwrap();
        if let Some(activity) = row.activity { write!(output, " ({activity})").unwrap(); }
        write!(output, "\t{}\t{}\t", row.health, ports).unwrap();
        match row.last_check_seconds {
            Some(age) => writeln!(output, "{age}s ago").unwrap(),
            None => output.push_str("-\n"),
        }
    }
    Ok(output)
}

// The deployment mutex also protects the router for the daemon's entire lifetime.
fn router_if_needed<'a>(
    router: &'a mut Option<rustdock_route::Router>,
    required: bool,
    progress: Option<&mut dyn FnMut(&str)>,
) -> Result<Option<&'a mut rustdock_route::Router>, String> {
    use rustdock_route::Router;

    if let Some(current) = router.as_mut() {
        if required && let Some(dir) = current.managed_directory() {
            if let Some(notify) = progress && managed_socket_down(dir)? {
                start_managed_caddy(dir, notify)?;
            }
            current.ensure_ready().map_err(|e| e.to_string())?;
        }
        return Ok(router.as_mut());
    }

    let has_state = Router::has_state().map_err(|e| e.to_string())?;
    if !required && !has_state {
        return Ok(None);
    }
    let external = Router::external_socket().map_err(|e| e.to_string())?;
    if !cfg!(target_os = "linux") || std::env::var_os("RUSTDOCK_CADDY_ADMIN_SOCKET").is_some() {
        *router = Some(Router::open().map_err(|e| e.to_string())?);
        return Ok(router.as_mut());
    }
    let external_exists = match std::fs::symlink_metadata(&external) {
        Ok(_) => true,
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        Err(e) => return Err(format!("checking Caddy admin socket {}: {e}", external.display())),
    };
    let candidate = external.parent().ok_or("Caddy admin socket has no parent")?.join("caddy");
    let existing_managed = match std::fs::symlink_metadata(&candidate) {
        Ok(_) => true,
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        Err(e) => return Err(format!("checking managed Caddy state {}: {e}", candidate.display())),
    };
    // Preserve an installation using the original external socket, including
    // its journal. Never create a second Caddy when an external mode was set.
    if !existing_managed && (external_exists || has_state) {
        *router = Some(Router::open().map_err(|e| e.to_string())?);
    } else {
        let dir = if let Some(notify) = progress {
            let dir = Router::managed_dir().map_err(|e| e.to_string())?;
            start_managed_caddy(&dir, notify)?;
            dir
        } else {
            candidate
        };
        *router = Some(Router::open_managed(&dir).map_err(|e| e.to_string())?);
    }
    Ok(router.as_mut())
}

fn managed_socket_down(dir: &Path) -> Result<bool, String> {
    match UnixStream::connect(dir.join("admin.sock")) {
        Ok(_) => Ok(false),
        Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused) => Ok(true),
        Err(e) => Err(format!("checking managed Caddy admin socket: {e}")),
    }
}

fn start_managed_caddy(dir: &Path, progress: &mut dyn FnMut(&str)) -> Result<(), String> {
    progress("Checking managed Caddy...\n");
    rustdock_deploy::caddy::ensure(dir, progress).map_err(|e| e.to_string())?;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match rustdock_route::Router::probe_managed(dir) {
            Ok(()) => return Ok(()),
            Err(e) if Instant::now() >= deadline => {
                return Err(format!("managed Caddy Admin API did not become ready: {e}. See `docker logs --tail 50 rustdock_caddy`."));
            }
            Err(_) => thread::sleep(Duration::from_millis(100)),
        }
    }
}

fn recovery_candidate(name: &str, pending: &state::Pending) -> Result<bool, String> {
    let Some(original) = pending.original_id.as_deref() else { return Ok(false); };
    let previous = rustdock_deploy::previous_id(name).map_err(|e| e.to_string())?;
    let active = rustdock_deploy::active_id(name).map_err(|e| e.to_string())?;
    Ok(previous.as_deref() == Some(original) && active.as_deref() != Some(original))
}

// Both callers already hold the deployment mutex and the persistent state lock.
fn restore_deployment(
    name: &str,
    recovery: bool,
    state: &mut state::State,
    routing: &mut Option<rustdock_route::Router>,
    (signal, starting): (RawFd, &Starting),
    progress: &mut dyn FnMut(&str),
) -> Result<(), String> {
    let previous = rustdock_deploy::previous(name).map_err(|e| format!("checking rollback candidate: {e}"))?;
    let previous_id = rustdock_deploy::previous_id(name).map_err(|e| e.to_string())?
        .ok_or("rollback candidate disappeared")?;
    if recovery {
        let pending = state.apps[name].pending.as_ref().ok_or("missing deployment journal")?;
        if pending.original_id.as_deref() != Some(&previous_id) || !recovery_candidate(name, pending)? {
            return Err("deployment identities changed; inspect containers and deployment journal before recovery".into());
        }
    }
    let mut target = state.apps.get(name).and_then(|app| {
        if recovery { app.active.clone() } else { app.previous.clone() }
    });
    let routed = target.is_some() || state.apps.get(name).is_some_and(|app| app.active.is_some());
    let mut router = router_if_needed(routing, routed, Some(progress))?;
    if let Some(router) = router.as_deref_mut() {
        router.preflight(name, target.as_ref().map(|r| r.domain.as_str()), target.as_ref().map_or(previous.port, |r| r.port))
            .map_err(|e| format!("checking rollback route: {e}"))?;
    }
    if shutdown_requested(signal) {
        return Err("daemon shutdown requested before switching containers".into());
    }
    let app = state.apps.entry(name.to_owned()).or_default();
    if !recovery {
        app.active = router.as_deref().and_then(|r| r.route(name)).map(|(domain, port)| state::Route { domain, port });
    }
    app.pending = Some(state::Pending {
        operation: if recovery { "recovery" } else { "rollback" }.into(),
        phase: "swapping containers".into(),
        target: target.clone(),
        original_id: Some(previous_id.clone()),
    });
    state.save().map_err(|e| format!("saving rollback journal: {e}"))?;
    let _starting = previous.healthcheck.as_ref().map(|_| StartingGuard::new(starting, name));
    let mut restored = if recovery {
        rustdock_deploy::recover(name, &previous_id, progress)
    } else {
        rustdock_deploy::rollback(name, progress)
    }.map_err(|e| format!("switching containers: {e}"))?;

    if restored.blue_green {
        use rustdock_deploy::blue_green::{self as docker, Slot};
        restored.port = docker::slot(name, Slot::Active).map_err(|e| e.to_string())?
            .filter(|container| container.id == previous_id)
            .and_then(|container| container.port).ok_or("restored container has no verified loopback port")?;
        if let Some(route) = &mut target {
            route.port = restored.port;
        }
        state.apps.get_mut(name).unwrap().pending.as_mut().unwrap().target = target.clone();
    }
    state.phase(name, "health check")?;
    wait_for_health(&restored, signal, progress).map_err(|e| format!("checking restored container health: {e}"))?;
    if rustdock_deploy::active_id(name).map_err(|e| e.to_string())?.as_deref() != Some(&previous_id)
        || !rustdock_deploy::is_running(name).map_err(|e| e.to_string())?
    {
        return Err("restored container changed or is no longer running".into());
    }
    if shutdown_requested(signal) {
        return Err("daemon shutdown requested before restoring route".into());
    }
    state.phase(name, "routing")?;
    if let Some(router) = router {
        router.apply(name, target.as_ref().map(|r| r.domain.as_str()), target.as_ref().map_or(restored.port, |r| r.port))
            .map_err(|e| format!("restoring route: {e}"))?;
    }
    state.phase(name, "committing")?;
    rustdock_deploy::commit(name).map_err(|e| format!("committing rollback: {e}"))?;
    let app = state.apps.get_mut(name).unwrap();
    if !recovery { app.previous = app.active.take(); }
    app.active = target;
    app.pending = None;
    state.save().map_err(|e| format!("saving rollback outcome: {e}"))
}

fn deployment_failure(
    spec: &rustdock_config::Deployment,
    failure: String,
    state: &mut state::State,
    routing: &mut Option<rustdock_route::Router>,
    (signal, starting): (RawFd, &Starting),
    progress: &mut dyn FnMut(&str),
) -> String {
    let name = &spec.name;
    if let Err(e) = state.phase(name, "failed") {
        return format!("{failure}; rollback not attempted: {e}");
    }
    let pending = state.apps[name].pending.as_ref().unwrap();
    if pending.original_id.is_none() {
        return format!("{failure}; no previous deployment is available; inspect the container or use remove");
    }
    if !spec.automatic_rollback {
        return format!("{failure}; containers preserved; use rollback to recover");
    }
    if shutdown_requested(signal) {
        return format!("{failure}; automatic rollback not attempted: daemon shutdown requested");
    }
    match recovery_candidate(name, pending) {
        Ok(true) => {}
        Ok(false) => return format!("{failure}; automatic rollback not attempted: container identities could not be verified; inspect the deployment journal"),
        Err(e) => return format!("{failure}; automatic rollback not attempted: {e}; inspect the deployment journal"),
    }
    progress("Deployment failed; attempting automatic rollback...\n");
    match restore_deployment(name, true, state, routing, (signal, starting), progress) {
        Ok(()) => format!("{failure}; automatic rollback succeeded: previous deployment restored"),
        Err(e) => format!("{failure}; automatic rollback failed: {e}; inspect the deployment journal and containers"),
    }
}

fn handle_client(mut stream: UnixStream, signal: RawFd, mut shutdown: UnixStream, deployment: &Routing, starting: &Starting, monitor: &watch::Monitor) -> io::Result<()> {
    stream.set_nonblocking(true)?;
    let deadline = Instant::now() + TIMEOUT;
    let message = read_message(&mut stream, Some(signal), deadline)?;
    let request: Request = serde_json::from_slice(&message)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid daemon request"))?;
    let stop = request.version == VERSION && matches!(request.operation, Operation::Stop);
    let result = if request.version != VERSION {
        Err(format!("unsupported protocol version: {}", request.version))
    } else {
        match request.operation {
            Operation::Status => Ok(String::new()),
            Operation::Stop => Ok(String::new()),
            Operation::List => list_with_health(starting, monitor),
            Operation::Dashboard => dashboard_rows(starting, monitor, false)
                .and_then(|rows| serde_json::to_string(&rows.into_iter().map(|(row, _)| row).collect::<Vec<_>>()).map_err(|e| e.to_string())),
            Operation::Lifecycle { action, name } => {
                let mut guard = deployment.lock().unwrap_or_else(|e| e.into_inner());
                if session_cancelled(stream.as_raw_fd(), signal) {
                    return Err(io::Error::new(io::ErrorKind::Interrupted, "daemon shutdown or client disconnect"));
                }
                (|| -> Result<String, String> {
                    rustdock_config::validate_app_name(&name).map_err(|e| e.to_string())?;
                    let mut state = state::State::open().map_err(|e| e.to_string())?;
                    if action != "remove" || !state.apps.get(&name).is_some_and(|a|
                        a.cutover.is_none() && a.pending.as_ref().is_some_and(|p| p.operation == "deploy" && p.phase == "failed"))
                    {
                        state.ensure_clean(&name)?;
                    }
                    let _pause = state.apps.get(&name).is_some_and(|app| app.watch_known).then(|| monitor.pause(&name));
                    if action == "remove" {
                        let routed = state.apps.get(&name).is_some_and(|app| app.active.is_some());
                        let router = router_if_needed(&mut guard, routed, Some(&mut |_| {}))?;
                        let app = state.apps.entry(name.clone()).or_default();
                        app.pending = Some(state::Pending { operation: "remove".into(), phase: "prepared".into(), target: None, original_id: None });
                        state.save().map_err(|e| e.to_string())?;
                        let result = rustdock_deploy::lifecycle(&action, &name).map_err(|e| e.to_string())?;
                        state.phase(&name, "containers removed")?;
                        if let Some(router) = router {
                            router.remove(&name).map_err(|e| format!("application removed, but route removal failed: {e}"))?;
                        }
                        state.apps.remove(&name);
                        state.save().map_err(|e| e.to_string())?;
                        Ok(result)
                    } else if action == "restart" {
                        let routed = state.apps.get(&name).is_some_and(|app| app.active.is_some());
                        let router = router_if_needed(&mut guard, routed, Some(&mut |_| {}))?;
                        let provisioned = router.as_deref().and_then(|r| r.route(&name));
                        if let (Some(router), Some((domain, port))) = (router, provisioned) {
                            router.preflight(&name, Some(&domain), port).map_err(|e| e.to_string())?;
                            let result = rustdock_deploy::lifecycle(&action, &name).map_err(|e| e.to_string())?;
                            let live = rustdock_deploy::blue_green::slot(&name, rustdock_deploy::blue_green::Slot::Active)
                                .map_err(|e| format!("container restarted, but port inspection failed: {e}"))?
                                .and_then(|c| c.port).ok_or("container restarted, but no loopback binding was verified")?;
                            if live != port {
                                router.apply(&name, Some(&domain), live).map_err(|e| format!("container restarted, but route update failed: {e}"))?;
                                let app = state.apps.entry(name.clone()).or_default();
                                app.active = Some(state::Route { domain, port: live });
                                state.save().map_err(|e| e.to_string())?;
                            }
                            Ok(result)
                        } else {
                            rustdock_deploy::lifecycle(&action, &name).map_err(|e| e.to_string())
                        }
                    } else {
                        rustdock_deploy::lifecycle(&action, &name).map_err(|e| e.to_string())
                    }
                })()
            }
            Operation::RouteStatus { name } => {
                let mut guard = deployment.lock().unwrap_or_else(|e| e.into_inner());
                match rustdock_config::validate_app_name(&name) {
                    Err(e) => Err(e.to_string()),
                    Ok(()) => match router_if_needed(&mut guard, false, None) {
                        Err(e) => Err(e),
                        Ok(Some(router)) => router.status(&name).map_err(|e| e.to_string()),
                        Ok(None) => Ok("No route configured".to_owned()),
                    },
                }
            }
            Operation::Logs { name, tail, follow } => {
                let socket = stream.as_raw_fd();
                let cancelled = || session_cancelled(socket, signal);
                let mut progress = |bytes: &[u8]| {
                    for chunk in bytes.chunks(4096) {
                        let event = LogEvent { version: VERSION, bytes: chunk.to_vec() };
                        if send_json(&mut stream, &event, Some(signal), Instant::now() + TIMEOUT).is_err() {
                            return false;
                        }
                    }
                    true
                };
                match state::snapshot() {
                    Ok(journal) => {
                        let cutover = journal.get(&name).and_then(|app| app.cutover.as_ref());
                        let result = match cutover {
                            Some(tx) if tx.phase == state::CutoverPhase::Committed => match tx.target_id.as_deref() {
                                Some(id) => rustdock_deploy::logs_for_cutover(&name, id, tail, follow, &mut progress, &cancelled),
                                None => Err(io::Error::other("cutover journal has no verified log target").into()),
                            },
                            Some(tx) if tx.phase == state::CutoverPhase::Switching =>
                                Err(io::Error::other("cutover route is not confirmed; inspect Docker container logs by ID").into()),
                            _ => rustdock_deploy::logs(&name, tail, follow, &mut progress, &cancelled),
                        };
                        result.map(|()| String::new()).map_err(|e| e.to_string())
                    }
                    Err(e) => Err(e.to_string()),
                }
            }
            Operation::Deploy { yaml, dotenv } => match rustdock_config::deployment_from_str(&yaml) {
                Err(e) => Err(e.to_string()),
                Ok(spec) => match rustdock_config::resolve_environment(&spec, &dotenv) {
                    Err(e) => Err(e.to_string()),
                    Ok(environment) => {
                    let mut guard = deployment.lock().unwrap_or_else(|e| e.into_inner());
                    let mut fd = libc::pollfd { fd: signal, events: libc::POLLIN, revents: 0 };
                    if unsafe { libc::poll(&mut fd, 1, 0) } != 0 {
                        return Err(io::Error::new(io::ErrorKind::Interrupted, "daemon shutdown requested"));
                    }
                    let mut connected = true;
                    let mut progress = |text: &str| {
                        let mut remaining = text;
                        while connected && !remaining.is_empty() {
                            let mut end = remaining.len().min(4096);
                            while !remaining.is_char_boundary(end) { end -= 1; }
                            let event = Progress { version: VERSION, progress: remaining[..end].to_owned() };
                            connected = send_json(&mut stream, &event, Some(signal), Instant::now() + TIMEOUT).is_ok();
                            remaining = &remaining[end..];
                        }
                    };
                    (|| -> Result<String, String> {
                        if !spec.volumes.is_empty() {
                            rustdock_deploy::preflight(&spec).map_err(|e| e.to_string())?;
                        }
                        let mut state = state::State::open().map_err(|e| e.to_string())?;
                        state.ensure_clean(&spec.name)?;
                        if spec.blue_green {
                            let router = router_if_needed(&mut guard, true, Some(&mut progress))?.ok_or("blue-green requires Caddy")?;
                            return blue_green::deploy(&spec, &environment, &mut state, router, (signal, starting, &mut progress), monitor);
                        }
                        let routed = spec.route.is_some() || state.apps.get(&spec.name).is_some_and(|app| app.active.is_some());
                        let mut router = router_if_needed(&mut guard, routed, Some(&mut progress))?;
                        if let Some(router) = router.as_deref_mut() {
                            router.preflight(&spec.name, spec.route.as_deref(), spec.port).map_err(|e| e.to_string())?;
                        }
                        let current = router.as_deref().and_then(|r| r.route(&spec.name))
                            .map(|(domain, port)| state::Route { domain, port });
                        let target = spec.route.as_ref().map(|domain| state::Route { domain: domain.clone(), port: spec.port });
                        let original_id = rustdock_deploy::active_id(&spec.name).map_err(|e| e.to_string())?;
                        let original_previous_id = rustdock_deploy::previous_id(&spec.name).map_err(|e| e.to_string())?;
                        let watch_known = spec.watch_interval_ms.is_some() || state.apps.get(&spec.name).is_some_and(|app| app.watch_known);
                        let _pause = watch_known.then(|| monitor.pause(&spec.name));
                        let app = state.apps.entry(spec.name.clone()).or_default();
                        // A previous version can still opt in when this one does not.
                        app.watch_known = watch_known;
                        app.active = current;
                        app.pending = Some(state::Pending { operation: "deploy".into(), phase: "prepared".into(), target: target.clone(), original_id: original_id.clone() });
                        state.save().map_err(|e| e.to_string())?;
                        state.phase(&spec.name, "deploying")?;
                        let starting_guard = spec.healthcheck.as_ref().map(|_| StartingGuard::new(starting, &spec.name));
                        let result = match rustdock_deploy::deploy(&spec, &environment, &mut progress) {
                            Ok(result) => result,
                            Err(e) => {
                                let previous = rustdock_deploy::previous_id(&spec.name).map_err(|e| format!("{e}; deployment state uncertain"))?;
                                let active = rustdock_deploy::active_id(&spec.name).map_err(|e| format!("{e}; deployment state uncertain"))?;
                                if original_id.is_some() && previous == original_id && active != original_id {
                                    drop(starting_guard);
                                    return Err(deployment_failure(&spec, e.to_string(), &mut state, &mut guard, (signal, starting), &mut progress));
                                }
                                if active == original_id && previous == original_previous_id {
                                    state.apps.get_mut(&spec.name).unwrap().pending = None;
                                    state.save().map_err(|e| e.to_string())?;
                                    return Err(e.to_string());
                                }
                                if original_id.is_none() && previous.is_none() {
                                    return Err(deployment_failure(&spec, e.to_string(), &mut state, &mut guard, (signal, starting), &mut progress));
                                }
                                state.phase(&spec.name, "deployment error")?;
                                return Err(format!("{e}; deployment state is uncertain and containers were preserved; inspect the deployment journal and Docker containers"));
                            }
                        };
                        state.phase(&spec.name, "health check")?;
                        if let Err(e) = wait_for_health(&spec, signal, &mut progress) {
                            drop(starting_guard);
                            return Err(deployment_failure(&spec, e, &mut state, &mut guard, (signal, starting), &mut progress));
                        }
                        state.phase(&spec.name, "routing")?;
                        if let Some(router) = router {
                            if let Err(e) = router.apply(&spec.name, spec.route.as_deref(), spec.port) {
                                drop(starting_guard);
                                return Err(deployment_failure(&spec, format!("route update failed: {e}"), &mut state, &mut guard, (signal, starting), &mut progress));
                            }
                        }
                        state.phase(&spec.name, "committing")?;
                        rustdock_deploy::commit(&spec.name).map_err(|e| format!("commit failed: {e}; containers preserved, inspect deployment journal"))?;
                        let app = state.apps.get_mut(&spec.name).unwrap();
                        app.previous = app.active.take();
                        app.active = target;
                        app.pending = None;
                        state.save().map_err(|e| e.to_string())?;
                        Ok(result)
                    })()
                    }
                }
            },
            Operation::Rollback { name } => {
                let mut guard = deployment.lock().unwrap_or_else(|e| e.into_inner());
                if session_cancelled(stream.as_raw_fd(), signal) {
                    return Err(io::Error::new(io::ErrorKind::Interrupted, "daemon shutdown or client disconnect"));
                }
                let mut connected = true;
                let mut progress = |text: &str| {
                    let mut remaining = text;
                    while connected && !remaining.is_empty() {
                        let mut end = remaining.len().min(4096);
                        while !remaining.is_char_boundary(end) { end -= 1; }
                        let event = Progress { version: VERSION, progress: remaining[..end].to_owned() };
                        connected = send_json(&mut stream, &event, Some(signal), Instant::now() + TIMEOUT).is_ok();
                        remaining = &remaining[end..];
                    }
                };
                (|| -> Result<String, String> {
                    rustdock_config::validate_app_name(&name).map_err(|e| e.to_string())?;
                    let mut state = state::State::open().map_err(|e| e.to_string())?;
                    if state.apps.get(&name).is_some_and(|app| app.cutover.is_some()) {
                        let _pause = state.apps[&name].watch_known.then(|| monitor.pause(&name));
                        let router = router_if_needed(&mut guard, true, Some(&mut progress))?.ok_or("cutover recovery requires Caddy")?;
                        blue_green::reconcile(&mut state, router, &name)?;
                        return Ok(format!("Reconciled interrupted cutover for {name}; check route and application status"));
                    }
                    let recovery = match state.apps.get(&name).and_then(|a| a.pending.as_ref()) {
                        Some(p) if p.operation == "deploy" && matches!(p.phase.as_str(), "failed" | "deploying" | "health check" | "routing" | "deployment error") => {
                            if !recovery_candidate(&name, p)? {
                                return Err("deployment identities changed; inspect containers and deployment journal before recovery".into());
                            }
                            true
                        },
                        Some(_) => { state.ensure_clean(&name)?; false },
                        None => false,
                    };
                    if !recovery && state.apps.get(&name).is_some_and(|app| app.previous.is_some()) {
                        let router = router_if_needed(&mut guard, true, Some(&mut progress))?.ok_or("rollback route requires Caddy")?;
                        if blue_green::rollback(&name, &mut state, router, (signal, starting, &mut progress), monitor)? {
                            return Ok(format!("Rolled back {name} using blue-green"));
                        }
                        progress("Using replace rollback; the application may be briefly offline.\n");
                    }
                    let _pause = state.apps.get(&name).is_some_and(|app| app.watch_known).then(|| monitor.pause(&name));
                    restore_deployment(&name, recovery, &mut state, &mut guard, (signal, starting), &mut progress)
                        .map_err(|e| format!("{e}; inspect deployment journal and containers"))?;
                    Ok(format!("Rolled back {name}"))
                })()
            },
        }
    };
    send_json(&mut stream, &Response { version: VERSION, result }, Some(signal), Instant::now() + TIMEOUT)?;
    if stop {
        shutdown.write_all(&[1])?;
    }
    Ok(())
}

fn serve(listener: &UnixListener, signal: RawFd, shutdown: &UnixStream, router: Option<rustdock_route::Router>, watch_known: bool) -> io::Result<()> {
    let deployment = Arc::new(Mutex::new(router));
    let starting = Arc::new(Starting::default());
    let monitor = watch::Monitor::new(watch_known, resolve_watch);
    let mut workers: Vec<thread::JoinHandle<()>> = Vec::new();
    let result = loop {
        match wait_ready(listener.as_raw_fd(), libc::POLLIN, Some(signal), None) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => break Ok(()),
            Err(e) => break Err(context("waiting for daemon connections", e)),
            Ok(()) => {}
        }
        let (stream, _) = match listener.accept() {
            Ok(connection) => connection,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => break Err(context("accepting daemon connection", e)),
        };
        let mut index = 0;
        while index < workers.len() {
            if workers[index].is_finished() {
                let _ = workers.swap_remove(index).join();
            } else {
                index += 1;
            }
        }
        if workers.len() >= MAX_CLIENTS { continue; }
        let deployment = Arc::clone(&deployment);
        let starting = Arc::clone(&starting);
        let monitor = monitor.clone();
        let shutdown = match shutdown.try_clone() {
            Ok(shutdown) => shutdown,
            Err(e) => break Err(context("cloning daemon shutdown channel", e)),
        };
        workers.push(thread::spawn(move || {
            if let Err(e) = handle_client(stream, signal, shutdown, &deployment, &starting, &monitor) {
                if e.kind() != io::ErrorKind::Interrupted {
                    eprintln!("daemon client error: {e}");
                }
            }
        }));
    };
    monitor.shutdown();
    // Wake sessions even if the accept loop exits for an unexpected error.
    let _ = (&*shutdown).write_all(&[1]);
    // Keep the signal pipe, listener and lock alive until all Docker commands
    // have finished and their children have been reaped.
    for worker in workers { let _ = worker.join(); }
    result
}

/// Run the daemon in the foreground until stopped or sent SIGINT or SIGTERM.
pub fn start(runtime_dir: Option<&Path>) -> Result<(), Box<dyn std::error::Error>> {
    let mut ready = match std::env::var_os(READY_FD) {
        Some(value) => {
            // This descriptor is passed only to the internal daemon child.
            unsafe { std::env::remove_var(READY_FD) };
            let fd: RawFd = value.to_string_lossy().parse()
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid daemon readiness descriptor"))?;
            if fd < 3 { return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid daemon readiness descriptor").into()); }
            if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
                return Err(context("securing daemon readiness descriptor", io::Error::last_os_error()).into());
            }
            Some(unsafe { UnixStream::from_raw_fd(fd) })
        }
        None => None,
    };
    let result = (|| -> Result<(), Box<dyn std::error::Error>> {
        let runtime = Runtime::open(runtime_dir, true)?;
        let _lock = runtime.lock()?;
        {
            let state = state::State::open()?;
            for (name, app) in &state.apps {
                if let Some(pending) = &app.pending {
                    let active = rustdock_deploy::active_id(name);
                    let previous = rustdock_deploy::previous_id(name);
                    eprintln!("Incomplete {} for {name} at phase {}. Active container ID: {}; previous container ID: {}.",
                        pending.operation, pending.phase,
                        active.as_ref().map(|id| id.as_deref().unwrap_or("absent")).map_or_else(|e| format!("unavailable ({e})"), str::to_owned),
                        previous.as_ref().map(|id| id.as_deref().unwrap_or("absent")).map_or_else(|e| format!("unavailable ({e})"), str::to_owned));
                    eprintln!("Containers are preserved. Inspect `docker ps -a --no-trunc`, `docker inspect`, route status, and the deployment journal. Do not delete or rename containers while their state is uncertain.");
                    if pending.operation == "deploy"
                        && matches!(pending.phase.as_str(), "failed" | "deploying" | "health check" | "routing" | "deployment error")
                        && let (Some(original), Ok(active), Ok(previous)) = (&pending.original_id, active, previous)
                        && previous.as_ref() == Some(original) && active.as_ref() != Some(original)
                    {
                        eprintln!("Run `rustdock rollback {name}` to attempt identity-checked recovery.");
                    }
                }
            }
        }
        let signals = Signals::new().map_err(|e| context("installing signal handlers", e))?;
        let mut state = state::State::open()?;
        let pending: Vec<_> = state.apps.iter().filter(|(_, app)| app.cutover.is_some()).map(|(name, _)| name.clone()).collect();
        let mut router = None;
        match router_if_needed(&mut router, !pending.is_empty(), Some(&mut |text| eprint!("{text}"))) {
            Ok(Some(router)) => {
                for name in pending {
                    match blue_green::reconcile(&mut state, router, &name) {
                        Ok(()) => eprintln!("Reconciled interrupted blue-green cutover for {name}"),
                        Err(e) => eprintln!("Interrupted blue-green cutover for {name}: {e}. Containers preserved; inspect Docker, Caddy and the deployment journal."),
                    }
                }
            }
            Ok(None) => {}
            Err(e) if pending.is_empty() => return Err(io::Error::other(e).into()),
            Err(e) => eprintln!("Could not reconcile interrupted blue-green cutovers for {}: {e}. Containers preserved; fix Caddy and restart the daemon.", pending.join(", ")),
        }
        let watch_known = state.apps.values().any(|app| app.watch_known);
        drop(state);
        if runtime.socket_stat()?.is_some() {
            runtime.remove_socket().map_err(|e| context("removing stale daemon socket", e))?;
        }
        let listener = UnixListener::bind(runtime.path.join(SOCKET))
            .map_err(|e| context("binding daemon socket", e))?;
        let stat = runtime.socket_stat()?.ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "bound daemon socket disappeared"))?;
        let _socket = SocketGuard { runtime: &runtime, dev: stat.st_dev, ino: stat.st_ino };
        listener.set_nonblocking(true)?;
        if let Some(mut channel) = ready.take() {
            channel.write_all(b"{\"version\":1,\"result\":{\"Ok\":\"\"}}\n")
                .map_err(|e| context("reporting daemon readiness", e))?;
        }
        println!("RustDock daemon started");
        let result = serve(&listener, signals.read.as_raw_fd(), &signals.write, router, watch_known);
        println!("RustDock daemon stopped");
        result.map_err(Into::into)
    })();
    if let (Some(mut channel), Err(err)) = (ready, &result) {
        let response = Response { version: VERSION, result: Err(err.to_string()) };
        if let Ok(mut message) = serde_json::to_vec(&response) {
            message.push(b'\n');
            let _ = channel.write_all(&message);
        }
    }
    result
}

/// Start a detached daemon and wait for this child to acquire the lock and bind its socket.
pub fn start_background(runtime_dir: Option<&Path>) -> Result<(), Box<dyn std::error::Error>> {
    let runtime = Runtime::open(runtime_dir, true)?;
    let log = runtime.log()?;
    let (mut parent, child_channel) = UnixStream::pair()?;
    parent.set_nonblocking(true)?;
    let fd = child_channel.as_raw_fd();
    let mut command = Command::new(std::env::current_exe().map_err(|e| context("locating daemon executable", e))?);
    command.args(["daemon", "__run"]);
    if let Some(path) = runtime_dir {
        command.arg("--runtime-dir").arg(path);
    }
    command.env(READY_FD, fd.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::from(log.try_clone()?))
        .stderr(Stdio::from(log));
    unsafe {
        command.pre_exec(move || {
            if libc::setsid() == -1 { return Err(io::Error::last_os_error()); }
            if libc::fcntl(fd, libc::F_SETFD, 0) == -1 { return Err(io::Error::last_os_error()); }
            Ok(())
        });
    }
    let mut child = command.spawn().map_err(|e| context("spawning daemon", e))?;
    drop(child_channel);
    let outcome = (|| -> Result<(), Box<dyn std::error::Error>> {
        let message = read_message(&mut parent, None, Instant::now() + Duration::from_secs(30))
            .map_err(|e| context("waiting for daemon startup", e))?;
        let response: Response = serde_json::from_slice(&message)?;
        if response.version != VERSION {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid daemon startup response").into());
        }
        response.result.map(|_| ()).map_err(|e| io::Error::other(e).into())
    })();
    if outcome.is_err() {
        // The Child handle identifies our unreaped child, never a PID from a file.
        let _ = child.kill();
        let _ = child.wait();
    }
    outcome
}

fn connect(path: &Path, deadline: Instant) -> io::Result<UnixStream> {
    let bytes = path.as_os_str().as_bytes();
    if bytes.contains(&0) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "socket path contains a NUL byte"));
    }
    let mut address: libc::sockaddr_un = unsafe { mem::zeroed() };
    if bytes.len() >= address.sun_path.len() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "daemon socket path is too long"));
    }
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (dst, src) in address.sun_path.iter_mut().zip(bytes) { *dst = *src as libc::c_char; }
    let len = mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1;
    #[cfg(target_os = "macos")]
    { address.sun_len = len as u8; }
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
    if fd == -1 { return Err(io::Error::last_os_error()); }
    let stream = unsafe { UnixStream::from_raw_fd(fd) };
    if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
        return Err(io::Error::last_os_error());
    }
    stream.set_nonblocking(true)?;
    let result = unsafe { libc::connect(fd, &address as *const _ as *const libc::sockaddr, len as libc::socklen_t) };
    if result == -1 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::EINPROGRESS) && err.kind() != io::ErrorKind::WouldBlock {
            return Err(err);
        }
        wait_ready(fd, libc::POLLOUT, None, Some(deadline))?;
        if let Some(err) = stream.take_error()? { return Err(err); }
    }
    Ok(stream)
}

fn read_response(
    stream: &mut UnixStream,
    deadline: Instant,
    mut progress: Option<&mut dyn FnMut(&str)>,
) -> Result<String, Box<dyn std::error::Error>> {
    let mut pending = Vec::new();
    loop {
        let response = read_frame(stream, &mut pending, None, deadline)
            .map_err(|e| context("reading daemon response", e))?;
        let response: DeployResponse = serde_json::from_slice(&response)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        match response {
            DeployResponse::Final(response) => {
                if response.version != VERSION {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "unsupported daemon protocol version").into());
                }
                return response.result.map_err(|e| io::Error::new(io::ErrorKind::Other, e).into());
            }
            DeployResponse::Progress(event) => {
                if event.version != VERSION {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "unsupported daemon protocol version").into());
                }
                match progress.as_mut() {
                    Some(callback) => callback(&event.progress),
                    None => return Err(io::Error::new(io::ErrorKind::InvalidData, "unexpected daemon progress event").into()),
                }
            }
        }
    }
}

fn request(runtime_dir: Option<&Path>, operation: Operation, response_timeout: Duration, progress: Option<&mut dyn FnMut(&str)>) -> Result<String, Box<dyn std::error::Error>> {
    let runtime = Runtime::open(runtime_dir, false)?;
    if runtime.socket_stat()?.is_none() {
        return Err(io::Error::new(io::ErrorKind::NotFound, "daemon socket not found").into());
    }
    let deadline = Instant::now() + TIMEOUT;
    let mut stream = connect(&runtime.path.join(SOCKET), deadline).map_err(|e| context("connecting to daemon", e))?;
    send_json(&mut stream, &Request { version: VERSION, operation }, None, deadline)
        .map_err(|e| context("sending daemon request", e))?;
    let response_deadline = if response_timeout == TIMEOUT { deadline } else { Instant::now() + response_timeout };
    read_response(&mut stream, response_deadline, progress)
}

/// Check that the daemon responds to a status request.
pub fn status(runtime_dir: Option<&Path>) -> Result<(), Box<dyn std::error::Error>> {
    request(runtime_dir, Operation::Status, TIMEOUT, None).map(|_| ())
}

/// Request shutdown. Active Docker operations may finish before the daemon exits.
pub fn stop(runtime_dir: Option<&Path>) -> Result<(), Box<dyn std::error::Error>> {
    request(runtime_dir, Operation::Stop, TIMEOUT, None).map(|_| ())
}

/// Submit a YAML deployment to the daemon.
pub fn deploy(runtime_dir: Option<&Path>, yaml: &str, dotenv: &BTreeMap<String, String>, progress: &mut dyn FnMut(&str)) -> Result<String, Box<dyn std::error::Error>> {
    request(runtime_dir, Operation::Deploy { yaml: yaml.to_owned(), dotenv: dotenv.clone() }, DEPLOY_TIMEOUT, Some(progress))
}

/// Restore the last successful deployment.
pub fn rollback(runtime: Option<&Path>, name: &str, progress: &mut dyn FnMut(&str)) -> Result<String, Box<dyn std::error::Error>> {
    request(runtime, Operation::Rollback { name: name.to_owned() }, DEPLOY_TIMEOUT, Some(progress))
}

/// List deployments known to Docker.
pub fn list(runtime_dir: Option<&Path>) -> Result<String, Box<dyn std::error::Error>> {
    request(runtime_dir, Operation::List, DEPLOY_TIMEOUT, None)
}

/// Return the current dashboard state without initiating health probes.
pub fn dashboard_snapshot(runtime_dir: Option<&Path>) -> Result<Vec<DashboardRow>, Box<dyn std::error::Error>> {
    let deadline = Instant::now() + DASHBOARD_TIMEOUT;
    let runtime = Runtime::open(runtime_dir, false)?;
    if runtime.socket_stat()?.is_none() {
        return Err(io::Error::new(io::ErrorKind::NotFound, "daemon socket not found").into());
    }
    let mut stream = connect(&runtime.path.join(SOCKET), deadline).map_err(|e| context("connecting to daemon", e))?;
    send_json(&mut stream, &Request { version: VERSION, operation: Operation::Dashboard }, None, deadline)
        .map_err(|e| context("sending daemon request", e))?;
    let json = read_response(&mut stream, deadline, None)?;
    Ok(serde_json::from_str(&json)?)
}

/// Read up to the newest 100 log lines, bounded to 256 KiB.
pub fn dashboard_logs(runtime_dir: Option<&Path>, name: &str) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    rustdock_config::validate_app_name(name)?;
    let deadline = Instant::now() + DASHBOARD_TIMEOUT;
    let runtime = Runtime::open(runtime_dir, false)?;
    if runtime.socket_stat()?.is_none() {
        return Err(io::Error::new(io::ErrorKind::NotFound, "daemon socket not found").into());
    }
    let mut stream = connect(&runtime.path.join(SOCKET), deadline).map_err(|e| context("connecting to daemon", e))?;
    send_json(&mut stream, &Request { version: VERSION, operation: Operation::Logs { name: name.to_owned(), tail: 100, follow: false } }, None, deadline)
        .map_err(|e| context("sending daemon request", e))?;
    let mut bytes = VecDeque::new();
    read_logs_until(&mut stream, &mut |chunk| {
        retain_log_bytes(&mut bytes, chunk);
        true
    }, Some(deadline))?;
    let mut bytes: Vec<u8> = bytes.into();
    let end = bytes.len().saturating_sub(usize::from(bytes.last() == Some(&b'\n')));
    if let Some(start) = bytes[..end].iter().rposition(|&b| b == b'\n') {
        let mut remaining = 99;
        let mut boundary = Some(start);
        while remaining > 0 {
            boundary = boundary.and_then(|index| bytes[..index].iter().rposition(|&b| b == b'\n'));
            if boundary.is_none() { break; }
            remaining -= 1;
        }
        if let Some(index) = boundary { bytes.drain(..=index); }
    }
    Ok(bytes)
}

fn retain_log_bytes(bytes: &mut VecDeque<u8>, chunk: &[u8]) {
    let chunk = &chunk[chunk.len().saturating_sub(DASHBOARD_LOG_LIMIT)..];
    let excess = (bytes.len() + chunk.len()).saturating_sub(DASHBOARD_LOG_LIMIT);
    bytes.drain(..excess);
    bytes.extend(chunk);
}

/// Apply a lifecycle operation to a managed application.
pub fn lifecycle(runtime: Option<&Path>, action: &str, name: &str) -> Result<String, Box<dyn std::error::Error>> {
    rustdock_config::validate_app_name(name)?;
    request(runtime, Operation::Lifecycle { action: action.to_owned(), name: name.to_owned() }, DEPLOY_TIMEOUT, None)
}

/// Report the routing state for an application.
pub fn route_status(runtime: Option<&Path>, name: &str) -> Result<String, Box<dyn std::error::Error>> {
    rustdock_config::validate_app_name(name)?;
    request(runtime, Operation::RouteStatus { name: name.to_owned() }, DEPLOY_TIMEOUT, None)
}

/// Stream application logs until completion or until the callback returns false.
pub fn logs(runtime: Option<&Path>, name: &str, tail: u64, follow: bool, progress: &mut dyn FnMut(&[u8]) -> bool) -> Result<(), Box<dyn std::error::Error>> {
    rustdock_config::validate_app_name(name)?;
    let runtime = Runtime::open(runtime, false)?;
    if runtime.socket_stat()?.is_none() {
        return Err(io::Error::new(io::ErrorKind::NotFound, "daemon socket not found").into());
    }
    let deadline = Instant::now() + TIMEOUT;
    let mut stream = connect(&runtime.path.join(SOCKET), deadline).map_err(|e| context("connecting to daemon", e))?;
    send_json(&mut stream, &Request { version: VERSION, operation: Operation::Logs { name: name.to_owned(), tail, follow } }, None, deadline)
        .map_err(|e| context("sending daemon request", e))?;
    read_logs(&mut stream, progress)
}

fn read_logs(stream: &mut UnixStream, progress: &mut dyn FnMut(&[u8]) -> bool) -> Result<(), Box<dyn std::error::Error>> {
    read_logs_until(stream, progress, None)
}

fn read_logs_until(stream: &mut UnixStream, progress: &mut dyn FnMut(&[u8]) -> bool, deadline: Option<Instant>) -> Result<(), Box<dyn std::error::Error>> {
    let mut pending = Vec::new();
    loop {
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "daemon log request timed out").into());
        }
        let frame = read_frame_until(stream, &mut pending, None, deadline)
            .map_err(|e| context("reading daemon logs", e))?;
        let response: LogResponse = serde_json::from_slice(&frame)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        match response {
            LogResponse::Final(response) => {
                if response.version != VERSION {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "unsupported daemon protocol version").into());
                }
                return response.result.map(|_| ()).map_err(|e| io::Error::new(io::ErrorKind::Other, e).into());
            }
            LogResponse::Event(event) => {
                if event.version != VERSION || event.bytes.len() > 4096 {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid daemon log event").into());
                }
                if !progress(&event.bytes) {
                    let _ = stream.shutdown(std::net::Shutdown::Both);
                    return Err(io::Error::new(io::ErrorKind::Interrupted, "log callback stopped the stream").into());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn dashboard_log_buffer_keeps_newest_bytes_across_chunks_and_giant_lines() {
        let mut buffer = VecDeque::new();
        retain_log_bytes(&mut buffer, &vec![b'a'; DASHBOARD_LOG_LIMIT]);
        retain_log_bytes(&mut buffer, b"newest\n");
        assert_eq!(buffer.len(), DASHBOARD_LOG_LIMIT);
        assert_eq!(buffer.iter().rev().take(7).copied().collect::<Vec<_>>(), b"\ntsewen");
        let giant = vec![b'z'; DASHBOARD_LOG_LIMIT + 17];
        retain_log_bytes(&mut buffer, &giant);
        assert_eq!(buffer.len(), DASHBOARD_LOG_LIMIT);
        assert!(buffer.iter().all(|&byte| byte == b'z'));
    }

    #[test]
    fn dashboard_log_deadline_is_absolute_even_with_buffered_events() {
        let (mut client, mut server) = UnixStream::pair().unwrap();
        client.set_nonblocking(true).unwrap();
        server.write_all(b"{\"version\":1,\"bytes\":[42]}\n").unwrap();
        let error = read_logs_until(&mut client, &mut |_| true, Some(Instant::now())).unwrap_err();
        assert_eq!(error.downcast_ref::<io::Error>().unwrap().kind(), io::ErrorKind::TimedOut);
    }

    #[test]
    fn starting_state_is_scoped_to_each_deployment() {
        let starting = Starting::default();
        let first = StartingGuard::new(&starting, "first");
        {
            let _second = StartingGuard::new(&starting, "second");
            let active = starting.lock().unwrap();
            assert!(active.contains_key("first"));
            assert!(active.contains_key("second"));
        }
        assert!(!starting.lock().unwrap().contains_key("second"));
        assert!(starting.lock().unwrap().contains_key("first"));
        drop(first);
        assert!(starting.lock().unwrap().is_empty());
    }


    #[test]
    fn logs_preserve_binary_events_and_report_final_errors() {
        let (mut client, mut server) = UnixStream::pair().unwrap();
        client.set_nonblocking(true).unwrap();
        server.write_all(b"{\"version\":1,\"bytes\":[0,255,10]}\n{\"version\":1,\"result\":{\"Err\":\"docker failed\"}}\n").unwrap();
        let mut bytes = Vec::new();
        let err = read_logs(&mut client, &mut |chunk| { bytes.extend_from_slice(chunk); true }).unwrap_err();
        assert_eq!(bytes, [0, 255, 10]);
        assert_eq!(err.to_string(), "docker failed");
    }

    #[test]
    fn rejected_log_event_closes_connection() {
        let (mut client, mut server) = UnixStream::pair().unwrap();
        client.set_nonblocking(true).unwrap();
        server.write_all(b"{\"version\":1,\"bytes\":[42]}\n").unwrap();
        assert_eq!(read_logs(&mut client, &mut |_| false).unwrap_err().downcast_ref::<io::Error>().unwrap().kind(), io::ErrorKind::Interrupted);
        let mut byte = [0];
        assert_eq!(server.read(&mut byte).unwrap(), 0);
    }

    #[test]
    fn idle_session_detects_disconnect_and_shutdown() {
        let (client, server) = UnixStream::pair().unwrap();
        let (signal, mut signal_write) = UnixStream::pair().unwrap();
        assert!(!session_cancelled(server.as_raw_fd(), signal.as_raw_fd()));
        drop(client);
        assert!(session_cancelled(server.as_raw_fd(), signal.as_raw_fd()));
        let (_client, server) = UnixStream::pair().unwrap();
        signal_write.write_all(b"x").unwrap();
        assert!(session_cancelled(server.as_raw_fd(), signal.as_raw_fd()));
    }

    #[test]
    fn deploy_responses_deliver_coalesced_progress_and_final_result() {
        let (mut client, mut server) = UnixStream::pair().unwrap();
        client.set_nonblocking(true).unwrap();
        server.write_all(b"{\"version\":1,\"progress\":\"first\"}\n{\"version\":1,\"progress\":\" second\"}\n{\"version\":1,\"result\":{\"Ok\":\"done\"}}\n").unwrap();
        let mut chunks = Vec::new();
        let result = read_response(&mut client, Instant::now() + TIMEOUT, Some(&mut |s| chunks.push(s.to_owned()))).unwrap();
        assert_eq!(chunks, ["first", " second"]);
        assert_eq!(result, "done");
    }

    #[test]
    fn response_rejects_progress_for_other_operations() {
        let (mut client, mut server) = UnixStream::pair().unwrap();
        client.set_nonblocking(true).unwrap();
        server.write_all(b"{\"version\":1,\"progress\":\"unexpected\"}\n").unwrap();
        assert!(read_response(&mut client, Instant::now() + TIMEOUT, None).is_err());
    }

    #[test]
    fn deploy_requires_valid_terminated_final_response() {
        for bytes in [
            &b"{\"version\":1,\"progress\":\"working\"}\n"[..],
            &b"{\"version\":1,\"result\":{\"Ok\":\"done\"}}"[..],
            &b"{invalid}\n"[..],
            &b"{\"version\":2,\"progress\":\"wrong version\"}\n"[..],
        ] {
            let (mut client, mut server) = UnixStream::pair().unwrap();
            client.set_nonblocking(true).unwrap();
            server.write_all(bytes).unwrap();
            drop(server);
            assert!(read_response(&mut client, Instant::now() + TIMEOUT, Some(&mut |_| {})).is_err());
        }
    }

    #[test]
    fn deploy_propagates_final_error_after_progress() {
        let (mut client, mut server) = UnixStream::pair().unwrap();
        client.set_nonblocking(true).unwrap();
        server.write_all(b"{\"version\":1,\"progress\":\"working\"}\n{\"version\":1,\"result\":{\"Err\":\"failed\"}}\n").unwrap();
        let mut output = String::new();
        let error = read_response(&mut client, Instant::now() + TIMEOUT, Some(&mut |s| output.push_str(s))).unwrap_err();
        assert_eq!(output, "working");
        assert_eq!(error.to_string(), "failed");
    }
    use super::*;

    fn exchange(request: Request) -> Response {
        let (mut client, server) = UnixStream::pair().unwrap();
        let (signal, _signal_write) = UnixStream::pair().unwrap();
        client.set_nonblocking(true).unwrap();
        let (_shutdown_read, shutdown) = UnixStream::pair().unwrap();
        let worker = thread::spawn(move || handle_client(server, signal.as_raw_fd(), shutdown, &Mutex::new(None), &Starting::default(), &watch::Monitor::new(false, resolve_watch)));
        send_json(&mut client, &request, None, Instant::now() + TIMEOUT).unwrap();
        let bytes = read_message(&mut client, None, Instant::now() + TIMEOUT).unwrap();
        worker.join().unwrap().unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[test]
    fn status_round_trip_and_version_rejection() {
        let response = exchange(Request { version: VERSION, operation: Operation::Status });
        assert_eq!(response.version, VERSION);
        assert_eq!(response.result.unwrap(), "");
        let response = exchange(Request { version: VERSION + 1, operation: Operation::Status });
        assert!(response.result.unwrap_err().contains("version"));
    }

    #[test]
    fn route_status_rejects_invalid_names_over_ipc() {
        let response = exchange(Request {
            version: VERSION,
            operation: Operation::RouteStatus { name: "../invalid".into() },
        });
        assert!(response.result.is_err());
    }

    #[test]
    fn deployment_is_validated_by_server() {
        let response = exchange(Request { version: VERSION, operation: Operation::Deploy { yaml: "not a deployment".into(), dotenv: BTreeMap::new() } });
        assert!(response.result.is_err());
    }

    #[test]
    fn missing_environment_is_rejected_over_ipc_before_preflight() {
        let missing = format!("RUSTDOCK_TEST_MISSING_{}", std::process::id());
        assert!(std::env::var_os(&missing).is_none());
        let yaml = format!(
            "version: 1\napp:\n  name: envtest\n  image: example/app:latest\n  port: 3000\n  environment:\n    SECRET: 'literal-secret-value'\n    REQUIRED: {{from_env: {missing}}}\n  volumes:\n    - name: data\n      mount: /data\nroute:\n  domain: example.com\n  tls: automatic\n"
        );
        let response = exchange(Request { version: VERSION, operation: Operation::Deploy { yaml, dotenv: BTreeMap::new() } });
        let error = response.result.unwrap_err();
        assert!(error.contains(&missing), "{error}");
        assert!(!error.contains("literal-secret-value"));
    }

    #[test]
    fn deploy_protocol_carries_dotenv_in_nested_payload() {
        let request = Request {
            version: VERSION,
            operation: Operation::Deploy {
                yaml: "deployment".into(),
                dotenv: BTreeMap::from([("SECRET".into(), "private".into())]),
            },
        };
        let value = serde_json::to_value(request).unwrap();
        assert_eq!(value["operation"], serde_json::json!({
            "type": "deploy",
            "yaml": { "yaml": "deployment", "dotenv": { "SECRET": "private" } }
        }));
    }

    #[test]
    fn unreferenced_dotenv_is_rejected_over_ipc_without_value() {
        let yaml = "version: 1\napp:\n  name: envtest\n  image: example/app:latest\n  port: 3000\n";
        let response = exchange(Request {
            version: VERSION,
            operation: Operation::Deploy {
                yaml: yaml.into(),
                dotenv: BTreeMap::from([("UNREFERENCED".into(), "private-dotenv-value".into())]),
            },
        });
        let error = response.result.unwrap_err();
        assert!(!error.contains("private-dotenv-value"));
    }

    #[test]
    fn daemon_environment_fallback_and_dotenv_precedence() {
        let name = format!("RUSTDOCK_DAEMON_TEST_ENV_{}", std::process::id());
        // This unique variable is used only by this test.
        unsafe { std::env::set_var(&name, "daemon-value") };
        let yaml = format!("version: 1\napp:\n  name: envtest\n  image: example/app:latest\n  port: 3000\n  environment:\n    REQUIRED: {{from_env: {name}}}\n");
        let spec = rustdock_config::deployment_from_str(&yaml).unwrap();
        let inherited = rustdock_config::resolve_environment(&spec, &BTreeMap::new()).unwrap();
        let supplied = rustdock_config::resolve_environment(&spec, &BTreeMap::from([(name.clone(), String::new())])).unwrap();
        unsafe { std::env::remove_var(&name) };
        assert_eq!(inherited["REQUIRED"], "daemon-value");
        assert_eq!(supplied["REQUIRED"], "");
    }

    #[test]
    fn malformed_request_error_does_not_echo_dotenv_value() {
        let (mut client, server) = UnixStream::pair().unwrap();
        let (signal, _signal_write) = UnixStream::pair().unwrap();
        let (_shutdown_read, shutdown) = UnixStream::pair().unwrap();
        client.write_all(b"{\"version\":1,\"operation\":{\"type\":\"deploy\",\"yaml\":{\"yaml\":\"x\",\"dotenv\":{\"SECRET\":123456789}}}}\n").unwrap();
        let error = handle_client(server, signal.as_raw_fd(), shutdown, &Mutex::new(None), &Starting::default(), &watch::Monitor::new(false, resolve_watch)).unwrap_err();
        assert!(!error.to_string().contains("123456789"));
    }

    #[test]
    fn stalled_client_does_not_block_status() {
        let (_stalled_client, stalled_server) = UnixStream::pair().unwrap();
        let (signal, mut signal_write) = UnixStream::pair().unwrap();
        let (_shutdown_read, shutdown) = UnixStream::pair().unwrap();
        let worker = thread::spawn(move || handle_client(stalled_server, signal.as_raw_fd(), shutdown, &Mutex::new(None), &Starting::default(), &watch::Monitor::new(false, resolve_watch)));
        let response = exchange(Request { version: VERSION, operation: Operation::Status });
        assert!(response.result.is_ok());
        signal_write.write_all(b"x").unwrap();
        assert_eq!(worker.join().unwrap().unwrap_err().kind(), io::ErrorKind::Interrupted);
    }

    #[test]
    fn stop_replies_before_requesting_shutdown() {
        let (mut client, server) = UnixStream::pair().unwrap();
        let (signal, _signal_write) = UnixStream::pair().unwrap();
        let (mut shutdown, shutdown_writer) = UnixStream::pair().unwrap();
        client.set_nonblocking(true).unwrap();
        shutdown.set_nonblocking(true).unwrap();
        let worker = thread::spawn(move || handle_client(server, signal.as_raw_fd(), shutdown_writer, &Mutex::new(None), &Starting::default(), &watch::Monitor::new(false, resolve_watch)));
        send_json(&mut client, &Request { version: VERSION, operation: Operation::Stop }, None, Instant::now() + TIMEOUT).unwrap();
        let response: Response = serde_json::from_slice(&read_message(&mut client, None, Instant::now() + TIMEOUT).unwrap()).unwrap();
        assert!(response.result.is_ok());
        worker.join().unwrap().unwrap();
        let mut byte = [0];
        assert_eq!(shutdown.read(&mut byte).unwrap(), 1);
    }

    #[test]
    fn oversized_request_is_rejected() {
        let (mut client, mut server) = UnixStream::pair().unwrap();
        server.set_nonblocking(true).unwrap();
        let writer = thread::spawn(move || { let _ = client.write_all(&vec![b'x'; MAX_MESSAGE]); });
        let err = read_message(&mut server, None, Instant::now() + TIMEOUT).unwrap_err();
        drop(server);
        writer.join().unwrap();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn shutdown_interrupts_stalled_client() {
        let (_client, mut server) = UnixStream::pair().unwrap();
        server.set_nonblocking(true).unwrap();
        let (signal_read, mut signal_write) = UnixStream::pair().unwrap();
        signal_write.write_all(b"x").unwrap();
        let err = read_message(&mut server, Some(signal_read.as_raw_fd()), Instant::now() + TIMEOUT).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Interrupted);
    }
}
