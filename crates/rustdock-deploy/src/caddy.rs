use super::{Docker, Result};
use std::io;
use std::path::Path;

const NAME: &str = "rustdock_caddy";
const IMAGE: &str = "caddy:2-alpine";
const OWNER_LABEL: &str = "rustdock.caddy.owner";
const DIR_LABEL: &str = "rustdock.caddy.dir";

/// Ensure the private managed Caddy container is running. The caller prepares
/// the canonical directory and bootstrap.json, and checks admin API readiness.
pub fn ensure(dir: &Path, progress: &mut dyn FnMut(&str)) -> Result<()> {
    ensure_with(&Docker::new(), dir, progress)
}

fn ensure_with(docker: &Docker, dir: &Path, progress: &mut dyn FnMut(&str)) -> Result<()> {
    let path = dir.to_str().ok_or_else(|| io::Error::other("Caddy directory is not UTF-8"))?;
    // Docker's --mount syntax is CSV; reject metacharacters rather than allowing
    // a path to change the meaning of the mount specification.
    if !dir.is_absolute() || path.contains([',', '"', '\n', '\r']) {
        return Err(io::Error::other("Caddy directory cannot be represented safely in a Docker bind mount").into());
    }
    progress("Checking managed Caddy container...\n");
    let output = docker.command(["container", "ls", "-a", "--no-trunc", "--filter", "name=^/rustdock_caddy$", "--format", "{{json .}}"])?;
    let mut found = None;
    for line in output.lines() {
        let entry: serde_json::Value = serde_json::from_str(line)?;
        let names = super::field(&entry, "Names")?;
        if !names.split(',').any(|name| name == NAME) { continue; }
        let id = super::field(&entry, "ID")?;
        if id.is_empty() || id.starts_with('-') || found.is_some() {
            return Err(io::Error::other("invalid or duplicate managed Caddy container identity").into());
        }
        found = Some(id.to_owned());
    }
    if let Some(id) = found {
        let inspected = docker.inspect(&id)?;
        let labels = &inspected["Config"]["Labels"];
        if inspected["Id"].as_str() != Some(&id)
            || inspected["Name"].as_str() != Some("/rustdock_caddy")
            || labels[OWNER_LABEL].as_str() != Some("rustdock")
            || labels[DIR_LABEL].as_str() != Some(path)
        {
            return Err(io::Error::other("Caddy container name is occupied by a container not owned by this state directory").into());
        }
        let running = inspected["State"]["Running"].as_bool()
            .ok_or_else(|| io::Error::other("docker inspect missing Caddy running state"))?;
        if !running {
            progress("Starting managed Caddy container...\n");
            docker.command(["start", &id])?;
            let started = docker.inspect(&id)?;
            if started["Id"].as_str() != Some(&id) || started["State"]["Running"].as_bool() != Some(true) {
                return Err(io::Error::other("managed Caddy container did not start").into());
            }
        }
        return Ok(());
    }

    progress("Checking Caddy image...\n");
    let images = docker.command(["image", "ls", "--format", "{{.Repository}}:{{.Tag}}", IMAGE])?;
    if !images.lines().any(|line| line == IMAGE) {
        progress("Pulling Caddy image...\n");
        docker.pull(IMAGE, progress)?;
    }
    let uid = unsafe { libc::geteuid() };
    let gid = unsafe { libc::getegid() };
    let user = format!("{uid}:{gid}");
    let owner = format!("{OWNER_LABEL}=rustdock");
    let directory = format!("{DIR_LABEL}={path}");
    let mount = format!("type=bind,source={path},target={path}");
    let data = format!("XDG_DATA_HOME={path}/data");
    let config = format!("XDG_CONFIG_HOME={path}/config");
    let bootstrap = format!("{path}/bootstrap.json");
    progress("Creating managed Caddy container...\n");
    let id = docker.command(["run", "-d", "--name", NAME, "--label", &owner, "--label", &directory,
        "--network", "host", "--user", &user, "--mount", &mount, "--env", &data, "--env", &config,
        "--entrypoint", "caddy", IMAGE, "run", "--resume", "--config", &bootstrap])?;
    let id = id.trim();
    if id.is_empty() || id.starts_with('-') || id.contains(char::is_whitespace) {
        return Err(io::Error::other("docker run returned an invalid Caddy container ID").into());
    }
    let inspected = docker.inspect(id)?;
    if inspected["Id"].as_str() != Some(id) || inspected["State"]["Running"].as_bool() != Some(true) {
        return Err(io::Error::other("new managed Caddy container is not running").into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    struct Fake { dir: std::path::PathBuf, docker: Docker }
    impl Fake {
        fn new(body: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("rustdock-caddy-test-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
            fs::create_dir(&dir).unwrap();
            let exe = dir.join("docker");
            fs::write(&exe, format!("#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n{}\n", dir.join("calls").display(), body)).unwrap();
            fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();
            Self { dir, docker: Docker { executable: exe.into_os_string() } }
        }
        fn calls(&self) -> String { fs::read_to_string(self.dir.join("calls")).unwrap_or_default() }
    }
    impl Drop for Fake { fn drop(&mut self) { let _ = fs::remove_dir_all(&self.dir); } }

    #[test]
    fn docker_lookup_failure_never_creates_container() {
        let fake = Fake::new("exit 1");
        assert!(ensure_with(&fake.docker, Path::new("/state/caddy"), &mut |_| {}).is_err());
        assert!(!fake.calls().contains("run "));
    }

    #[test]
    fn foreign_container_is_not_started() {
        let fake = Fake::new(r#"case "$1" in
container) echo '{"ID":"abc","Names":"rustdock_caddy"}' ;;
inspect) echo '{"Id":"abc","Name":"/rustdock_caddy","Config":{"Labels":{}},"State":{"Running":false}}' ;;
esac"#);
        assert!(ensure_with(&fake.docker, Path::new("/state/caddy"), &mut |_| {}).is_err());
        assert!(!fake.calls().lines().any(|line| line.starts_with("start ") || line.starts_with("run ")));
    }

    #[test]
    fn image_lookup_failure_is_not_a_cache_miss() {
        let fake = Fake::new("[ \"$1\" = container ] && exit 0\nexit 1");
        assert!(ensure_with(&fake.docker, Path::new("/state/caddy"), &mut |_| {}).is_err());
        assert!(!fake.calls().lines().any(|line| line.starts_with("pull ") || line.starts_with("run ")));
    }

    #[test]
    fn pull_failure_reports_docker_error_without_creating_a_proxy() {
        let fake = Fake::new(r#"case "$1" in
container|image) exit 0 ;;
pull) echo 'registry unreachable' >&2; exit 1 ;;
*) exit 2 ;;
esac"#);
        let error = ensure_with(&fake.docker, Path::new("/state/caddy"), &mut |_| {}).unwrap_err();
        assert!(error.to_string().contains("registry unreachable"));
        assert!(fake.calls().lines().any(|line| line == "pull caddy:2-alpine"));
        assert!(!fake.calls().lines().any(|line| line.starts_with("run ")));
    }

    #[test]
    fn mount_metacharacters_are_rejected_before_docker() {
        let fake = Fake::new("exit 0");
        assert!(ensure_with(&fake.docker, Path::new("/state,caddy"), &mut |_| {}).is_err());
        assert!(fake.calls().is_empty());
    }
}
