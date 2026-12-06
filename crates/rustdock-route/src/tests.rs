use super::*;
use std::os::unix::net::UnixListener;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

struct Fixture {
    path: PathBuf,
    router: Option<Router>,
    config: Arc<Mutex<Value>>,
    reject: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    posts: Arc<std::sync::atomic::AtomicUsize>,
    worker: Option<thread::JoinHandle<()>>,
}
impl Fixture {
    fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let path = std::env::temp_dir().canonicalize().unwrap().join(format!("rd{:x}-{:x}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        std::fs::create_dir(&path).unwrap();
        std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
        let socket = path.join("admin.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let config = Arc::new(Mutex::new(json!({"admin":{"listen":format!("unix/{}", socket.display())}})));
        let reject = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let posts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let post_count = posts.clone();
        let (c, r, s) = (config.clone(), reject.clone(), stop.clone());
        let worker = thread::spawn(move || {
            while !s.load(Ordering::Relaxed) {
                let (mut stream, _) = match listener.accept() {
                    Ok(v) => v,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => { thread::sleep(Duration::from_millis(2)); continue; }
                    Err(e) => panic!("{e}"),
                };
                stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                let mut data = Vec::new();
                let (end, length) = loop {
                    let mut buf = [0; 4096];
                    let n = stream.read(&mut buf).unwrap();
                    if n == 0 { break (0, 0); }
                    data.extend_from_slice(&buf[..n]);
                    if let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                        let headers = String::from_utf8_lossy(&data[..end]);
                        let length = headers.lines().find_map(|l| l.strip_prefix("Content-Length: ")).unwrap().parse::<usize>().unwrap();
                        if data.len() >= end + 4 + length { break (end + 4, length); }
                    }
                };
                if end == 0 { continue; }
                let post = data.starts_with(b"POST ");
                if post { post_count.fetch_add(1, Ordering::SeqCst); }
                let rejected = post && r.swap(false, Ordering::SeqCst);
                if post && !rejected { *c.lock().unwrap() = serde_json::from_slice(&data[end..end+length]).unwrap(); }
                let body = if rejected { b"rejected".to_vec() } else if post { Vec::new() } else { serde_json::to_vec(&*c.lock().unwrap()).unwrap() };
                write!(stream, "HTTP/1.1 {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", if rejected { "400 Bad Request" } else { "200 OK" }, body.len()).unwrap();
                stream.write_all(&body).unwrap();
            }
        });
        let dir = private_dir(&path).unwrap();
        let lock = Router::open_file(&dir, "lock", libc::O_RDWR | libc::O_CREAT, 0o600).unwrap();
        assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }, 0);
        let router = Router { dir, socket, storage: path.join("caddy-data"), managed: false, routes: Routes::new(), _lock: lock, pending_recovery: false };
        Self { path, router: Some(router), config, reject, posts, stop, worker: Some(worker) }
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.router.take();
        self.stop.store(true, Ordering::Relaxed);
        self.worker.take().unwrap().join().unwrap();
        std::fs::remove_dir_all(&self.path).unwrap();
    }
}
#[test]
fn conflict_rejection_and_removal_preserve_routes() {
    let mut f = Fixture::new();
    let router = f.router.as_mut().unwrap();
    router.apply("a", Some("one.example.com"), 3000).unwrap();
    let old = f.config.lock().unwrap().clone();
    assert!(router.preflight("b", Some("ONE.example.com"), 3001).is_err());
    f.reject.store(true, Ordering::SeqCst);
    assert!(router.apply("a", Some("two.example.com"), 3001).is_err());
    assert_eq!(*f.config.lock().unwrap(), old);
    assert!(router.status("a").unwrap().contains("readiness is unknown"));
    router.remove("a").unwrap();
    assert!(router.status("a").unwrap().contains("No route"));
}
#[test]
fn route_snapshots_follow_committed_changes() {
    let mut f = Fixture::new();
    let router = f.router.as_mut().unwrap();
    assert_eq!(router.domain("a"), None);
    assert_eq!(router.route("a"), None);

    router.apply("a", Some("one.example.com"), 3000).unwrap();
    let snapshot = router.route("a");
    assert_eq!(router.domain("a").as_deref(), Some("one.example.com"));
    assert_eq!(snapshot.as_ref().map(|(domain, port)| (domain.as_str(), *port)), Some(("one.example.com", 3000)));
    assert_eq!(router.route("other"), None);

    f.reject.store(true, Ordering::SeqCst);
    assert!(router.apply("a", Some("two.example.com"), 3001).is_err());
    assert_eq!(router.route("a"), snapshot);
    router.apply("a", Some("two.example.com"), 3001).unwrap();
    assert_eq!(router.route("a"), Some(("two.example.com".to_owned(), 3001)));
    assert_eq!(snapshot, Some(("one.example.com".to_owned(), 3000)));

    router.remove("a").unwrap();
    assert_eq!(router.domain("a"), None);
    assert_eq!(router.route("a"), None);
}
#[test]
fn verified_route_checks_live_config_without_mutation() {
    let mut f = Fixture::new();
    let router = f.router.as_mut().unwrap();
    assert_eq!(router.verified_route("missing").unwrap(), None);
    assert_eq!(f.posts.load(Ordering::SeqCst), 0);

    router.apply("a", Some("one.example.com"), 3000).unwrap();
    let posts = f.posts.load(Ordering::SeqCst);
    assert_eq!(router.verified_route("a").unwrap(), Some(("one.example.com".into(), 3000)));
    assert_eq!(router.verified_route("missing").unwrap(), None);

    let committed = f.config.lock().unwrap().clone();
    f.config.lock().unwrap()["apps"]["http"]["servers"]["rustdock"]["routes"][0]["handle"][0]["upstreams"][0]["dial"] = json!("127.0.0.1:3001");
    let wrong = f.config.lock().unwrap().clone();
    assert!(router.verified_route("a").is_err());
    assert!(router.verified_route("missing").is_err());
    assert_eq!(*f.config.lock().unwrap(), wrong);

    *f.config.lock().unwrap() = json!({"admin":{"listen":format!("unix/{}", router.socket.display())}});
    let bootstrap = f.config.lock().unwrap().clone();
    assert!(router.verified_route("a").is_err());
    assert_eq!(*f.config.lock().unwrap(), bootstrap);
    assert_eq!(f.posts.load(Ordering::SeqCst), posts);

    *f.config.lock().unwrap() = committed.clone();
    router.write_json("journal.json", &Journal { previous: router.routes.clone(), config: committed.clone(), pending: committed }).unwrap();
    assert!(router.verified_route("a").is_err());
    assert_eq!(f.posts.load(Ordering::SeqCst), posts);
}
#[test]
fn restores_routes_after_caddy_restarts_with_bootstrap() {
    let mut f = Fixture::new();
    let router = f.router.as_mut().unwrap();
    router.apply("a", Some("one.example.com"), 3000).unwrap();
    *f.config.lock().unwrap() = json!({"admin":{"listen":format!("unix/{}", router.socket.display())}});
    assert!(router.status("a").unwrap().contains("127.0.0.1:3000"));
    assert_eq!(*f.config.lock().unwrap(), router.config(&router.routes));
}
#[test]
fn journal_recovers_previous_configuration() {
    let mut f = Fixture::new();
    let r = f.router.as_mut().unwrap();
    r.apply("a", Some("one.example.com"), 3000).unwrap();
    let old = f.config.lock().unwrap().clone();
    let mut next = r.routes.clone();
    next.insert("a".into(), Route { domain: "two.example.com".into(), port: 3001 });
    let pending = r.config(&next);
    r.write_json("journal.json", &Journal { previous: r.routes.clone(), config: old.clone(), pending: pending.clone() }).unwrap();
    r.load(&pending).unwrap();
    f.router.take();
    let recovered = Router::open_at(f.path.clone(), f.path.join("admin.sock")).unwrap();
    assert!(recovered.routes.contains_key("a"));
    f.router = Some(recovered);
    assert_eq!(*f.config.lock().unwrap(), old);
}
#[test]
fn rejects_non_dedicated_caddy_and_symlink_state() {
    let mut f = Fixture::new();
    f.config.lock().unwrap()["apps"] = json!({"other": {}});
    assert!(f.router.as_mut().unwrap().apply("a", Some("one.example.com"), 3000).is_err());
    let link = f.path.join("link");
    std::os::unix::fs::symlink(&f.path, &link).unwrap();
    assert!(private_dir(&link).is_err());
}

#[test]
fn managed_readiness_reserves_listeners_without_overwriting_foreign_config() {
    let mut f = Fixture::new();
    let router = f.router.as_mut().unwrap();
    router.managed = true;
    router.storage = f.path.join("data");
    Router::probe_managed(&f.path).unwrap();
    assert_eq!(f.posts.load(Ordering::SeqCst), 0);
    f.reject.store(true, Ordering::SeqCst);
    assert!(router.ensure_ready().is_err());
    assert_eq!(*f.config.lock().unwrap(), json!({"admin":{"listen":format!("unix/{}", router.socket.display())}}));
    router.ensure_ready().unwrap();
    let config = f.config.lock().unwrap().clone();
    assert_eq!(config.pointer("/apps/http/servers/rustdock/listen/0"), Some(&json!(":443")));
    assert_eq!(config.pointer("/apps/http/servers/rustdock-http/listen/0"), Some(&json!(":80")));
    assert_eq!(config.pointer("/storage/root"), Some(&json!(f.path.join("data"))));
    let posts = f.posts.load(Ordering::SeqCst);
    router.ensure_ready().unwrap();
    assert_eq!(f.posts.load(Ordering::SeqCst), posts);
    f.config.lock().unwrap()["apps"]["other"] = json!({});
    let foreign = f.config.lock().unwrap().clone();
    assert!(router.ensure_ready().is_err());
    assert_eq!(*f.config.lock().unwrap(), foreign);
    assert_eq!(f.posts.load(Ordering::SeqCst), posts);
}

#[test]
fn managed_recovery_uses_journal_and_managed_storage() {
    let mut f = Fixture::new();
    let r = f.router.as_mut().unwrap();
    r.managed = true;
    r.storage = f.path.join("data");
    r.ensure_ready().unwrap();
    r.apply("a", Some("one.example.com"), 3000).unwrap();
    let old = f.config.lock().unwrap().clone();
    let mut next = r.routes.clone();
    next.insert("a".into(), Route { domain: "two.example.com".into(), port: 3001 });
    let pending = r.config(&next);
    r.write_json("journal.json", &Journal { previous: r.routes.clone(), config: old.clone(), pending: pending.clone() }).unwrap();
    r.load(&pending).unwrap();
    assert!(r.ensure_ready().is_err());
    assert_eq!(*f.config.lock().unwrap(), pending);
    f.router.take();
    let mut recovered = Router::open_with(f.path.clone(), f.path.join("admin.sock"), f.path.join("data"), true).unwrap();
    recovered.ensure_ready().unwrap();
    assert_eq!(*f.config.lock().unwrap(), old);
    assert_eq!(recovered.route("a"), Some(("one.example.com".into(), 3000)));
    f.router = Some(recovered);
}
