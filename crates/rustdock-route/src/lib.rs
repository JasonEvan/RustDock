use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::error::Error;
use std::ffi::CString;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

type Result<T, E = Box<dyn Error + Send + Sync>> = std::result::Result<T, E>;
const LIMIT: usize = 1024 * 1024;

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
struct Route { domain: String, port: u16 }
type Routes = BTreeMap<String, Route>;
#[derive(Serialize, Deserialize)]
struct Journal { previous: Routes, config: Value, pending: Value }

pub struct Router {
    dir: File,
    socket: PathBuf,
    storage: PathBuf,
    managed: bool,
    pending_recovery: bool,
    routes: Routes,
    _lock: File,
}

fn error(message: impl Into<String>) -> Box<dyn Error + Send + Sync> {
    std::io::Error::other(message.into()).into()
}

// Traverse from the filesystem root using directory descriptors; never follow symlinks.
fn private_dir(path: &Path) -> Result<File> {
    if !path.is_absolute() { return Err(error("RustDock state directory must be absolute")); }
    let mut dir = File::open("/")?;
    for component in path.components() {
        let name = match component { Component::RootDir => continue, Component::Normal(n) => n, _ => return Err(error("invalid state directory path")) };
        let name = CString::new(name.as_bytes())?;
        let mut fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
        if fd < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::NotFound {
            if unsafe { libc::mkdirat(dir.as_raw_fd(), name.as_ptr(), 0o700) } < 0 {
                let e = std::io::Error::last_os_error();
                if e.kind() != std::io::ErrorKind::AlreadyExists { return Err(e.into()); }
            }
            fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
        }
        if fd < 0 { return Err(std::io::Error::last_os_error().into()); }
        dir = unsafe { File::from_raw_fd(fd) };
    }
    let meta = dir.metadata()?;
    if meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o077 != 0 {
        return Err(error("RustDock state directory must be owned by the current user and private (mode 0700)"));
    }
    Ok(dir)
}

impl Router {
    fn state_path() -> Result<PathBuf> {
        Ok(match std::env::var_os("RUSTDOCK_STATE_DIR") {
            Some(p) => PathBuf::from(p),
            None => PathBuf::from(std::env::var_os("HOME").ok_or_else(|| error("HOME is not set"))?).join(".local/share/rustdock"),
        })
    }

    pub fn external_socket() -> Result<PathBuf> {
        match std::env::var_os("RUSTDOCK_CADDY_ADMIN_SOCKET") {
            Some(path) => Ok(PathBuf::from(path)),
            None => Ok(Self::state_path()?.join("caddy-admin.sock")),
        }
    }

    pub fn managed_dir() -> Result<PathBuf> {
        let state = Self::state_path()?;
        private_dir(&state)?;
        let path = state.join("caddy");
        let dir = private_dir(&path)?;
        let path = std::fs::canonicalize(path)?;
        let bootstrap = json!({"admin":{"listen":format!("unix/{}", path.join("admin.sock").display())}});
        let data = serde_json::to_vec(&bootstrap)?;
        if let Some(existing) = Self::read_json::<Value>(&dir, "bootstrap.json")? {
            if existing != bootstrap { return Err(error("managed Caddy bootstrap configuration differs from RustDock settings")); }
            return Ok(path);
        }
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let tmp = format!(".bootstrap.{}.{:x}.tmp", std::process::id(), NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
        let mut file = Self::open_file(&dir, &tmp, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL, 0o600)?;
        let result = (|| -> Result<()> {
            file.write_all(&data)?;
            file.sync_all()?;
            let from = CString::new(tmp.as_str())?;
            let to = CString::new("bootstrap.json")?;
            if unsafe { libc::linkat(dir.as_raw_fd(), from.as_ptr(), dir.as_raw_fd(), to.as_ptr(), 0) } != 0 {
                let e = std::io::Error::last_os_error();
                if e.kind() != std::io::ErrorKind::AlreadyExists { return Err(e.into()); }
                if Self::read_json::<Value>(&dir, "bootstrap.json")? != Some(bootstrap) {
                    return Err(error("managed Caddy bootstrap configuration differs from RustDock settings"));
                }
            }
            dir.sync_all()?;
            Ok(())
        })();
        let name = CString::new(tmp)?;
        unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0); }
        result?;
        Ok(path)
    }

    pub fn probe_managed(dir: &Path) -> Result<()> {
        let socket = dir.join("admin.sock");
        let body = Self::request_at(&socket, "GET", "/config/", &[], Duration::from_millis(500))?;
        let config: Value = serde_json::from_slice(&body)?;
        if config.pointer("/admin/listen").and_then(Value::as_str) != Some(format!("unix/{}", socket.display()).as_str()) {
            return Err(error("managed Caddy admin socket has an unexpected configuration"));
        }
        Ok(())
    }

    pub fn open_managed(dir: &Path) -> Result<Self> {
        let mut router = Self::open_with(Self::state_path()?, dir.join("admin.sock"), dir.join("data"), true)?;
        router.ensure_ready()?;
        Ok(router)
    }

    pub fn managed_directory(&self) -> Option<&Path> {
        self.managed.then(|| self.socket.parent().expect("validated socket parent"))
    }

    pub fn ensure_ready(&mut self) -> Result<()> {
        if self.pending_recovery || Self::read_json::<Journal>(&self.dir, "journal.json")?.is_some() {
            return Err(error("routing recovery is required; restart the daemon to recover the journal"));
        }
        let current = self.ensure_dedicated(None)?;
        if self.managed && current != self.config(&self.routes) {
            self.load(&self.config(&self.routes))?;
        }
        Ok(())
    }

    pub fn has_state() -> Result<bool> {
        let path = match std::env::var_os("RUSTDOCK_STATE_DIR") {
            Some(p) => PathBuf::from(p),
            None => PathBuf::from(std::env::var_os("HOME").ok_or_else(|| error("HOME is not set"))?).join(".local/share/rustdock"),
        };
        match std::fs::symlink_metadata(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e.into()),
            Ok(_) => {
                let dir = private_dir(&path)?;
                Ok(Self::read_json::<Routes>(&dir, "routes.json")?.is_some_and(|r| !r.is_empty())
                    || Self::read_json::<Journal>(&dir, "journal.json")?.is_some())
            }
        }
    }

    pub fn open() -> Result<Self> {
        Self::open_at(Self::state_path()?, Self::external_socket()?)
    }

    fn open_at(state_path: PathBuf, socket: PathBuf) -> Result<Self> {
        let storage = state_path.join("caddy-data");
        Self::open_with(state_path, socket, storage, false)
    }

    fn open_with(state_path: PathBuf, socket: PathBuf, storage: PathBuf, managed: bool) -> Result<Self> {
        if !socket.is_absolute() || socket.as_os_str().as_bytes().contains(&b'\n') { return Err(error("Caddy admin socket path must be absolute")); }
        private_dir(socket.parent().ok_or_else(|| error("Caddy admin socket has no parent directory"))?)?;
        let dir = private_dir(&state_path)?;
        let lock = Self::open_file(&dir, "lock", libc::O_RDWR | libc::O_CREAT, 0o600)?;
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 { return Err(error(format!("RustDock routing state is locked: {}", std::io::Error::last_os_error()))); }
        let routes = Self::read_json::<Routes>(&dir, "routes.json")?.unwrap_or_default();
        let mut router = Self { dir, socket, storage, managed, routes, _lock: lock, pending_recovery: false };
        if let Some(journal) = Self::read_json::<Journal>(&router.dir, "journal.json")? {
            router.ensure_dedicated(Some((&journal.config, &journal.pending)))?;
            router.load(&journal.config)?;
            router.write_json("routes.json", &journal.previous)?;
            router.routes = journal.previous;
            router.unlink("journal.json")?;
        } else if !router.routes.is_empty() {
            router.ensure_dedicated(None)?;
            router.load(&router.config(&router.routes))?;
        }
        Ok(router)
    }

    fn open_file(dir: &File, name: &str, flags: i32, mode: libc::mode_t) -> Result<File> {
        let name = CString::new(name)?;
        let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags | libc::O_NOFOLLOW | libc::O_CLOEXEC, mode as libc::c_uint) };
        if fd < 0 { return Err(std::io::Error::last_os_error().into()); }
        let file = unsafe { File::from_raw_fd(fd) };
        let m = file.metadata()?;
        if !m.is_file() || m.uid() != unsafe { libc::geteuid() } || m.mode() & 0o077 != 0 { return Err(error("routing state file is not private and owned by the current user")); }
        Ok(file)
    }
    fn read_json<T: for<'a> Deserialize<'a>>(dir: &File, name: &str) -> Result<Option<T>> {
        let mut f = match Self::open_file(dir, name, libc::O_RDONLY, 0) { Ok(f) => f, Err(e) if e.downcast_ref::<std::io::Error>().is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) => return Ok(None), Err(e) => return Err(e) };
        let mut data = Vec::new();
        Read::by_ref(&mut f).take((LIMIT + 1) as u64).read_to_end(&mut data)?;
        if data.len() > LIMIT { return Err(error("routing state exceeds size limit")); }
        Ok(Some(serde_json::from_slice(&data)?))
    }
    fn write_json<T: Serialize>(&self, name: &str, value: &T) -> Result<()> {
        let data = serde_json::to_vec(value)?;
        if data.len() > LIMIT { return Err(error("routing state exceeds size limit")); }
        let tmp = format!(".{name}.tmp");
        // The directory is private and the lifetime lock serializes writers.
        let _ = self.unlink(&tmp);
        let mut f = Self::open_file(&self.dir, &tmp, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL, 0o600)?;
        f.write_all(&data)?; f.sync_all()?;
        let from = CString::new(tmp)?; let to = CString::new(name)?;
        if unsafe { libc::renameat(self.dir.as_raw_fd(), from.as_ptr(), self.dir.as_raw_fd(), to.as_ptr()) } != 0 { return Err(std::io::Error::last_os_error().into()); }
        self.dir.sync_all()?;
        Ok(())
    }
    fn unlink(&self, name: &str) -> Result<()> {
        let name = CString::new(name)?;
        if unsafe { libc::unlinkat(self.dir.as_raw_fd(), name.as_ptr(), 0) } != 0 {
            let e = std::io::Error::last_os_error(); if e.kind() != std::io::ErrorKind::NotFound { return Err(e.into()); }
        }
        self.dir.sync_all()?; Ok(())
    }
    fn config(&self, routes: &Routes) -> Value {
        let rules: Vec<Value> = routes.values().map(|r| json!({"match":[{"host":[r.domain]}],"handle":[{"handler":"reverse_proxy","upstreams":[{"dial":format!("127.0.0.1:{}", r.port)}]}],"terminal":true})).collect();
        let mut servers = json!({"rustdock":{"listen":[":443"],"routes":rules}});
        if self.managed {
            servers["rustdock-http"] = json!({"listen":[":80"],"automatic_https":{"disable":true}});
        }
        json!({"admin":{"listen":format!("unix/{}", self.socket.display())},"storage":{"module":"file_system","root":self.storage},"apps":{"http":{"servers":servers}}})
    }
    fn request(&self, method: &str, path: &str, body: &[u8]) -> Result<Vec<u8>> {
        Self::request_at(&self.socket, method, path, body, Duration::from_secs(5))
    }
    fn request_at(socket: &Path, method: &str, path: &str, body: &[u8], timeout: Duration) -> Result<Vec<u8>> {
        let mut stream = UnixStream::connect(socket).map_err(|e| error(format!("cannot connect to dedicated Caddy admin socket {}: {e}", socket.display())))?;
        stream.set_read_timeout(Some(timeout))?; stream.set_write_timeout(Some(timeout))?;
        write!(stream, "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n", body.len())?;
        stream.write_all(body)?;
        let mut bytes = Vec::new(); stream.take((LIMIT + 16385) as u64).read_to_end(&mut bytes)?;
        if bytes.len() > LIMIT + 16384 { return Err(error("Caddy response exceeds size limit")); }
        let pos = bytes.windows(4).position(|w| w == b"\r\n\r\n").ok_or_else(|| error("invalid Caddy HTTP response"))?;
        if pos > 16384 { return Err(error("Caddy response headers exceed size limit")); }
        let headers = std::str::from_utf8(&bytes[..pos])?;
        let status: u16 = headers.lines().next().and_then(|s| s.split_whitespace().nth(1)).ok_or_else(|| error("invalid Caddy HTTP status"))?.parse()?;
        let body = &bytes[pos + 4..];
        if !(200..300).contains(&status) { return Err(error(format!("Caddy rejected configuration (HTTP {status}): {}", String::from_utf8_lossy(body)))); }
        if headers.lines().any(|l| l.to_ascii_lowercase().starts_with("transfer-encoding:") && l.to_ascii_lowercase().contains("chunked")) {
            let mut rest = body; let mut decoded = Vec::new();
            loop {
                let end = rest.windows(2).position(|w| w == b"\r\n").ok_or_else(|| error("invalid chunked Caddy response"))?;
                let len = usize::from_str_radix(std::str::from_utf8(&rest[..end])?.split(';').next().unwrap_or(""), 16)?;
                rest = &rest[end+2..]; if len == 0 { break; }
                if len > LIMIT - decoded.len() || rest.len() < len + 2 || &rest[len..len+2] != b"\r\n" { return Err(error("invalid or oversized Caddy response")); }
                decoded.extend_from_slice(&rest[..len]); rest = &rest[len+2..];
            }
            Ok(decoded)
        } else { if body.len() > LIMIT { return Err(error("Caddy response exceeds size limit")); } Ok(body.to_vec()) }
    }
    fn current(&self) -> Result<Value> { Ok(serde_json::from_slice(&self.request("GET", "/config/", &[])?)?) }
    fn ensure_dedicated(&self, recovery: Option<(&Value, &Value)>) -> Result<Value> {
        let current = self.current()?;
        let expected_listen = format!("unix/{}", self.socket.display());
        if current.pointer("/admin/listen").and_then(Value::as_str) != Some(expected_listen.as_str()) { return Err(error("Caddy admin socket is not configured as the dedicated RustDock instance")); }
        let bootstrap = current.as_object().is_some_and(|o| o.keys().all(|k| k == "admin") && o.get("admin").and_then(Value::as_object).is_some_and(|a| a.len() == 1));
        let ours = current == self.config(&self.routes) || recovery.is_some_and(|(old, pending)| current == *old || current == *pending);
        if !bootstrap && !ours { return Err(error("refusing to modify a Caddy instance not dedicated to RustDock")); }
        if bootstrap && recovery.is_none() && !self.routes.is_empty() {
            let desired = self.config(&self.routes);
            self.load(&desired)?;
            return Ok(desired);
        }
        Ok(current)
    }
    fn load(&self, config: &Value) -> Result<()> { self.request("POST", "/load", &serde_json::to_vec(config)?)?; Ok(()) }
    pub fn domain(&self, name: &str) -> Option<String> {
        self.routes.get(name).map(|route| route.domain.clone())
    }
    pub fn route(&self, name: &str) -> Option<(String, u16)> {
        self.routes.get(name).map(|route| (route.domain.clone(), route.port))
    }
    pub fn verified_route(&self, name: &str) -> Result<Option<(String, u16)>> {
        if self.pending_recovery || Self::read_json::<Journal>(&self.dir, "journal.json")?.is_some() {
            return Err(error("routing recovery is required; restart the daemon to recover the journal"));
        }
        let current = self.current()?;
        let bootstrap = json!({"admin":{"listen":format!("unix/{}", self.socket.display())}});
        if current != self.config(&self.routes) && !(self.routes.is_empty() && current == bootstrap) {
            return Err(error("Caddy configuration differs from the committed routing state"));
        }
        Ok(self.route(name))
    }
    pub fn preflight(&mut self, name: &str, domain: Option<&str>, _port: u16) -> Result<()> {
        if self.pending_recovery { return Err(error("routing recovery is required; restart the daemon to recover the journal")); }
        if let Some(domain) = domain {
            if self.routes.iter().any(|(n, r)| n != name && r.domain.eq_ignore_ascii_case(domain)) { return Err(error(format!("domain {domain} is already assigned to another application"))); }
        }
        if domain.is_some() || self.routes.contains_key(name) { self.ensure_dedicated(None)?; }
        Ok(())
    }
    pub fn apply(&mut self, name: &str, domain: Option<&str>, port: u16) -> Result<()> {
        self.preflight(name, domain, port)?;
        let mut next = self.routes.clone();
        match domain { Some(domain) => { next.insert(name.to_owned(), Route { domain: domain.to_owned(), port }); }, None => { next.remove(name); } }
        if next == self.routes { return Ok(()); }
        let previous_config = self.ensure_dedicated(None)?;
        self.write_json("journal.json", &Journal { previous: self.routes.clone(), config: previous_config.clone(), pending: self.config(&next) })?;
        self.pending_recovery = true;
        if let Err(e) = self.load(&self.config(&next)) {
            // A transport error can occur after Caddy accepted the update; restore explicitly.
            if let Err(rollback) = self.load(&previous_config) { return Err(error(format!("route update failed: {e}; rollback failed: {rollback}; recovery journal retained"))); }
            self.unlink("journal.json")?;
            self.pending_recovery = false;
            return Err(e);
        }
        if let Err(e) = self.write_json("routes.json", &next) {
            if let Err(rollback) = self.load(&previous_config) { return Err(error(format!("route state commit failed: {e}; rollback failed: {rollback}; recovery journal retained"))); }
            return Err(error(format!("route state commit failed: {e}; recovery journal retained")));
        }
        self.routes = next;
        self.unlink("journal.json")?;
        self.pending_recovery = false;
        Ok(())
    }
    pub fn remove(&mut self, name: &str) -> Result<()> { self.apply(name, None, 0) }
    pub fn status(&mut self, name: &str) -> Result<String> {
        match self.routes.get(name) {
            None => Ok("No route configured".into()),
            Some(route) => {
                let current = self.ensure_dedicated(None)?;
                if current != self.config(&self.routes) { return Err(error("Caddy configuration differs from the committed routing state")); }
                Ok(format!("Route {} -> 127.0.0.1:{} accepted by Caddy; TLS certificate readiness is unknown", route.domain, route.port))
            }
        }
    }
}

#[cfg(test)]
mod tests;
