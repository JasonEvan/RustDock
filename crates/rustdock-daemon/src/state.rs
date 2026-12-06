use std::collections::BTreeMap;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Route {
    pub domain: String,
    pub port: u16,
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct App {
    pub active: Option<Route>,
    pub previous: Option<Route>,
    pub pending: Option<Pending>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cutover: Option<Cutover>,
    /// An active or rollback container might carry watch settings.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub watch_known: bool,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Pending {
    pub operation: String,
    pub phase: String,
    pub target: Option<Route>,
    #[serde(default)]
    pub original_id: Option<String>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct Cutover {
    pub phase: CutoverPhase,
    pub rollback: bool,
    pub source_id: Option<String>,
    pub backup_id: Option<String>,
    pub target_id: Option<String>,
    pub before: Option<Route>,
    pub after: Option<Route>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum CutoverPhase {
    Preparing,
    Switching,
    Committed,
}

pub(crate) struct State {
    dir: PathBuf,
    _lock: File,
    pub apps: BTreeMap<String, App>,
}

fn state_dir() -> io::Result<PathBuf> {
    let root = match std::env::var_os("RUSTDOCK_STATE_DIR") {
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from(std::env::var_os("HOME").ok_or_else(|| io::Error::other("HOME is not set"))?).join(".local/share/rustdock"),
    };
    Ok(root.join("deployments"))
}

fn check_dirs(dir: &Path) -> io::Result<()> {
    for path in [dir.parent().ok_or_else(|| io::Error::other("deployment state has no parent"))?, dir] {
        let metadata = fs::symlink_metadata(path)?;
        if !metadata.is_dir() || metadata.uid() != unsafe { libc::geteuid() } || metadata.permissions().mode() & 0o077 != 0 {
            return Err(io::Error::other("deployment state directories must be private and owned by the current user"));
        }
    }
    Ok(())
}

fn read_apps(dir: &Path) -> io::Result<BTreeMap<String, App>> {
    use std::io::Read;

    let journal = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK).open(dir.join("deployments.json"));
    let file = match journal {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => return Err(e),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.uid() != unsafe { libc::geteuid() } || metadata.nlink() > 1 || metadata.permissions().mode() & 0o077 != 0 {
        return Err(io::Error::other("deployment journal must be a private file owned by the current user"));
    }
    let mut bytes = Vec::new();
    file.take(1_048_577).read_to_end(&mut bytes)?;
    if bytes.len() > 1_048_576 { return Err(io::Error::other("deployment journal exceeds size limit")); }
    serde_json::from_slice(&bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("invalid deployment journal: {e}")))
}

/// The journal is atomically renamed, so readers need not wait for a deploy.
pub(crate) fn snapshot() -> io::Result<BTreeMap<String, App>> {
    let dir = state_dir()?;
    match check_dirs(&dir) {
        Ok(()) => read_apps(&dir),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(e) => Err(e),
    }
}

impl State {
    pub fn open() -> io::Result<Self> {
        Self::open_at(&state_dir()?)
    }

    fn open_at(dir: &Path) -> io::Result<Self> {
        DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        check_dirs(dir)?;
        let lock = OpenOptions::new().read(true).write(true).create(true).mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC).open(dir.join("deployment.lock"))?;
        let metadata = lock.metadata()?;
        if !metadata.is_file() || metadata.uid() != unsafe { libc::geteuid() } || metadata.nlink() != 1 || metadata.permissions().mode() & 0o077 != 0 {
            return Err(io::Error::other("deployment lock must be a private file owned by the current user"));
        }
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } != 0 { return Err(io::Error::last_os_error()); }
        let apps = read_apps(dir)?;
        Ok(Self { dir: dir.to_owned(), _lock: lock, apps })
    }

    pub fn save(&self) -> io::Result<()> {
        let bytes = serde_json::to_vec(&self.apps).map_err(io::Error::other)?;
        let path = self.dir.join(format!(".deployments-{}-{:?}-{}", std::process::id(), std::thread::current().id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos()));
        let mut temp = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path)?;
        let result = (|| {
            temp.write_all(&bytes)?;
            temp.sync_all()?;
            fs::rename(&path, self.dir.join("deployments.json"))?;
            File::open(&self.dir)?.sync_all()
        })();
        if result.is_err() { let _ = fs::remove_file(path); }
        result
    }

    pub fn ensure_clean(&self, name: &str) -> Result<(), String> {
        if let Some(cutover) = self.apps.get(name).and_then(|app| app.cutover.as_ref()) {
            return Err(format!("incomplete blue-green cutover for {name} ({:?}); containers were preserved. Check daemon logs, Caddy route and Docker container IDs before making changes", cutover.phase));
        }
        if let Some(pending) = self.apps.get(name).and_then(|app| app.pending.as_ref()) {
            return Err(format!("incomplete {} for {name} at phase {}; containers were preserved. Inspect `docker ps -a --no-trunc`, `docker inspect` and the deployment journal; do not remove or rename containers until their identities and routes are understood", pending.operation, pending.phase));
        }
        Ok(())
    }

    pub fn phase(&mut self, name: &str, phase: &str) -> Result<(), String> {
        self.apps.get_mut(name).and_then(|a| a.pending.as_mut()).ok_or("missing deployment journal")?.phase = phase.to_owned();
        self.save().map_err(|e| format!("saving deployment journal: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn journal_persists_phases_and_only_route_metadata() {
        let root = std::env::temp_dir().join(format!("rustdock-state-{}-{:?}", std::process::id(), std::thread::current().id()));
        fs::create_dir(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        let dir = root.join("deployments");
        let mut state = State::open_at(&dir).unwrap();
        state.apps.insert("app".into(), App { active: Some(Route { domain: "example.com".into(), port: 1234 }), pending: Some(Pending { operation: "deploy".into(), phase: "prepared".into(), target: None, original_id: None }), ..App::default() });
        state.save().unwrap();
        for phase in ["prepared", "deploying", "health check", "routing", "committing"] {
            state.phase("app", phase).unwrap();
            drop(state);
            state = State::open_at(&dir).unwrap();
            assert!(state.ensure_clean("app").unwrap_err().contains(phase));
            assert_eq!(state.apps["app"].active.as_ref().unwrap().port, 1234);
        }
        let json = fs::read_to_string(dir.join("deployments.json")).unwrap();
        assert!(!json.contains("environment"));
        drop(state);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejects_symlinked_journal_and_lock() {
        use std::os::unix::fs::symlink;
        let root = std::env::temp_dir().join(format!("rustdock-state-link-{}-{:?}", std::process::id(), std::thread::current().id()));
        fs::create_dir(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        let dir = root.join("deployments");
        let state = State::open_at(&dir).unwrap();
        drop(state);
        symlink(root.join("missing"), dir.join("deployments.json")).unwrap();
        assert!(State::open_at(&dir).is_err());
        fs::remove_file(dir.join("deployments.json")).unwrap();
        fs::remove_file(dir.join("deployment.lock")).unwrap();
        symlink(root.join("missing"), dir.join("deployment.lock")).unwrap();
        assert!(State::open_at(&dir).is_err());
        fs::remove_dir_all(root).unwrap();
    }
}
