//! Local foreground daemon and its status client.

use std::ffi::{CString, OsStr};
use std::fs::{DirBuilder, File};
use std::io::{self, Read, Write};
use std::mem::{self, MaybeUninit};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const SOCKET: &str = "daemon.sock";
const LOCK: &str = "daemon.lock";
const REQUEST: &[u8] = b"PING\n";
const RESPONSE: &[u8] = b"PONG\n";
const MAX_MESSAGE: usize = 64;
const TIMEOUT: Duration = Duration::from_secs(2);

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
    ids: Vec<signal_hook::SigId>,
}

impl Signals {
    fn new() -> io::Result<Self> {
        let (read, write) = UnixStream::pair()?;
        read.set_nonblocking(true)?;
        write.set_nonblocking(true)?;
        let mut signals = Self { read, ids: Vec::new() };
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

fn read_message(stream: &mut UnixStream, buf: &mut [u8; MAX_MESSAGE], signal: Option<RawFd>, deadline: Instant) -> io::Result<usize> {
    let mut len = 0;
    loop {
        wait_ready(stream.as_raw_fd(), libc::POLLIN, signal, Some(deadline))?;
        match stream.read(&mut buf[len..]) {
            Ok(0) => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "daemon socket closed before a complete message")),
            Ok(n) => {
                len += n;
                if buf[..len].contains(&b'\n') { return Ok(len); }
                if len == MAX_MESSAGE {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "daemon message exceeds the size limit"));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}

fn serve(listener: &UnixListener, signal: RawFd) -> io::Result<()> {
    loop {
        match wait_ready(listener.as_raw_fd(), libc::POLLIN, Some(signal), None) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => return Ok(()),
            Err(e) => return Err(context("waiting for daemon connections", e)),
            Ok(()) => {}
        }
        let (mut stream, _) = match listener.accept() {
            Ok(connection) => connection,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(context("accepting daemon connection", e)),
        };
        stream.set_nonblocking(true)?;
        let deadline = Instant::now() + TIMEOUT;
        let mut message = [0u8; MAX_MESSAGE];
        let result = read_message(&mut stream, &mut message, Some(signal), deadline).and_then(|len| {
            if &message[..len] != REQUEST {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid daemon request"));
            }
            write_message(&mut stream, RESPONSE, Some(signal), deadline)
        });
        match result {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => return Ok(()),
            Err(e) => eprintln!("daemon client error: {e}"),
            Ok(()) => {}
        }
    }
}

/// Run the daemon in the foreground until SIGINT or SIGTERM.
pub fn start(runtime_dir: Option<&Path>) -> Result<(), Box<dyn std::error::Error>> {
    let runtime = Runtime::open(runtime_dir, true)?;
    let _lock = runtime.lock()?;
    let signals = Signals::new().map_err(|e| context("installing signal handlers", e))?;
    if runtime.socket_stat()?.is_some() {
        runtime.remove_socket().map_err(|e| context("removing stale daemon socket", e))?;
    }
    let listener = UnixListener::bind(runtime.path.join(SOCKET))
        .map_err(|e| context("binding daemon socket", e))?;
    let stat = runtime.socket_stat()?.ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "bound daemon socket disappeared"))?;
    let _socket = SocketGuard { runtime: &runtime, dev: stat.st_dev, ino: stat.st_ino };
    listener.set_nonblocking(true)?;
    println!("RustDock daemon started");
    let result = serve(&listener, signals.read.as_raw_fd());
    println!("RustDock daemon stopped");
    result.map_err(Into::into)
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

/// Check that the daemon responds to a status request.
pub fn status(runtime_dir: Option<&Path>) -> Result<(), Box<dyn std::error::Error>> {
    let runtime = Runtime::open(runtime_dir, false)?;
    if runtime.socket_stat()?.is_none() {
        return Err(io::Error::new(io::ErrorKind::NotFound, "daemon socket not found").into());
    }
    let deadline = Instant::now() + TIMEOUT;
    let mut stream = connect(&runtime.path.join(SOCKET), deadline).map_err(|e| context("connecting to daemon", e))?;
    write_message(&mut stream, REQUEST, None, deadline).map_err(|e| context("sending daemon status request", e))?;
    let mut response = [0u8; MAX_MESSAGE];
    let len = read_message(&mut stream, &mut response, None, deadline).map_err(|e| context("reading daemon status response", e))?;
    if &response[..len] != RESPONSE {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid daemon status response").into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_request_is_rejected() {
        let (mut client, mut server) = UnixStream::pair().unwrap();
        server.set_nonblocking(true).unwrap();
        client.write_all(&[b'x'; MAX_MESSAGE]).unwrap();
        let mut message = [0; MAX_MESSAGE];
        let err = read_message(&mut server, &mut message, None, Instant::now() + TIMEOUT).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn shutdown_interrupts_stalled_client() {
        let (_client, mut server) = UnixStream::pair().unwrap();
        server.set_nonblocking(true).unwrap();
        let (signal_read, mut signal_write) = UnixStream::pair().unwrap();
        signal_write.write_all(b"x").unwrap();
        let mut message = [0; MAX_MESSAGE];
        let err = read_message(&mut server, &mut message, Some(signal_read.as_raw_fd()), Instant::now() + TIMEOUT).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Interrupted);
    }
}
