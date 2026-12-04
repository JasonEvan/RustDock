use rustdock_config::Deployment;
use serde_json::Value;
use std::error::Error;
use std::ffi::{OsStr, OsString};
use std::io;
use std::process::Command;

type Result<T, E = Box<dyn Error + Send + Sync>> = std::result::Result<T, E>;

const OWNER_LABEL: &str = "rustdock.owner";
const APP_LABEL: &str = "rustdock.app";
const OWNER: &str = "rustdock";

struct Docker {
    executable: OsString,
}

impl Docker {
    fn new() -> Self {
        Self { executable: "docker".into() }
    }

    fn command<I, S>(&self, args: I) -> Result<String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let args: Vec<OsString> = args.into_iter().map(|arg| arg.as_ref().to_owned()).collect();
        let output = Command::new(&self.executable).args(&args).output()?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stdout = String::from_utf8_lossy(&output.stdout);
            let detail = if stderr.trim().is_empty() { stdout.trim() } else { stderr.trim() };
            return Err(io::Error::other(format!("docker {} failed ({}): {}", args.iter().map(|arg| arg.to_string_lossy()).collect::<Vec<_>>().join(" "), output.status, detail)).into());
        }
        Ok(String::from_utf8(output.stdout)?)
    }

    fn containers(&self, managed_only: bool) -> Result<Vec<Value>> {
        let mut args = vec!["ps", "-a"];
        if managed_only {
            args.extend(["--filter", "label=rustdock.owner=rustdock"]);
        }
        args.extend(["--no-trunc", "--format", "{{json .}}"]);
        let output = self.command(args)?;
        output.lines().map(|line| serde_json::from_str(line).map_err(Into::into)).collect()
    }

    fn inspect(&self, id: &str) -> Result<Value> {
        let output = self.command(["inspect", "--format", "{{json .}}", id])?;
        Ok(serde_json::from_str(&output)?)
    }

    fn deploy(&self, spec: &Deployment) -> Result<String> {
        // Pull before changing a running deployment, including when the image is already cached.
        self.command(["pull", &spec.image])?;
        let name = format!("rustdock-{}", spec.name);
        let containers = self.containers(false)?;
        let mut removed = false;
        for container in &containers {
            let names = field(container, "Names")?;
            if !names.split(',').any(|candidate| candidate == name) {
                continue;
            }
            let id = field(container, "ID")?;
            let inspected = self.inspect(id)?;
            let labels = &inspected["Config"]["Labels"];
            if labels[OWNER_LABEL].as_str() != Some(OWNER) || labels[APP_LABEL].as_str() != Some(&spec.name) {
                return Err(io::Error::other(format!("container name {name} is already in use by a different container")).into());
            }
            self.command(["rm", "-f", id])?;
            removed = true;
        }

        let mut args = vec!["run".to_owned(), "-d".into(), "--name".into(), name,
            "--label".into(), format!("{OWNER_LABEL}={OWNER}"),
            "--label".into(), format!("{APP_LABEL}={}", spec.name),
            "-p".into(), format!("127.0.0.1:{0}:{0}", spec.port)];
        if let Some(memory) = &spec.memory {
            args.extend(["--memory".into(), memory.clone()]);
        }
        if let Some(cpu) = spec.cpu {
            args.extend(["--cpus".into(), cpu.to_string()]);
        }
        args.push(spec.image.clone());
        let start = || -> Result<String> {
            let id = self.command(&args)?;
            let id = id.trim();
            if id.is_empty() {
                return Err(io::Error::other("docker run returned an empty container ID").into());
            }
            let inspected = self.inspect(id)?;
            match inspected["State"]["Running"].as_bool() {
                Some(true) => Ok(format!("Deployed {} ({id})", spec.name)),
                Some(false) => Err(io::Error::other(format!("container {id} is not running after deployment")).into()),
                None => Err(io::Error::other(format!("docker inspect did not report running state for {id}")).into()),
            }
        };
        start().map_err(|err| {
            if removed {
                io::Error::other(format!("{err}; previous container was removed and the application may be offline")).into()
            } else {
                err
            }
        })
    }

    fn list(&self) -> Result<String> {
        let containers = self.containers(true)?;
        let mut output = String::from("NAME\tIMAGE\tSTATUS\tPORTS\n");
        for container in &containers {
            output.push_str(&format!("{}\t{}\t{}\t{}\n", field(container, "Names")?, field(container, "Image")?, field(container, "Status")?, field(container, "Ports")?));
        }
        Ok(output)
    }
}

fn field<'a>(value: &'a Value, name: &str) -> Result<&'a str> {
    value[name].as_str().ok_or_else(|| io::Error::other(format!("docker output missing {name}")).into())
}

/// Pull and deploy an application, replacing only its RustDock-owned container.
pub fn deploy(spec: &Deployment) -> Result<String> {
    Docker::new().deploy(spec)
}

/// List RustDock-owned containers, including stopped containers.
pub fn list() -> Result<String> {
    Docker::new().list()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    struct Fake { dir: PathBuf, docker: Docker }
    impl Fake {
        fn new(body: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("rustdock-deploy-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
            fs::create_dir(&dir).unwrap();
            let executable = dir.join("docker");
            let log = dir.join("args");
            let script = format!("#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n{}\n", log.display(), body);
            fs::write(&executable, script).unwrap();
            fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
            Self { dir, docker: Docker { executable: executable.into_os_string() } }
        }
        fn calls(&self) -> String { fs::read_to_string(self.dir.join("args")).unwrap() }
    }
    impl Drop for Fake { fn drop(&mut self) { let _ = fs::remove_dir_all(&self.dir); } }
    fn spec() -> Deployment { Deployment { name: "app".into(), image: "image:latest".into(), port: 8080, memory: Some("128m".into()), cpu: Some(0.5) } }

    #[test]
    fn deploy_pulls_then_replaces_owned_container_and_checks_running() {
        let fake = Fake::new(r#"case "$1" in
pull|rm) ;;
ps) echo '{"ID":"old","Names":"rustdock-app"}' ;;
inspect) if [ "$4" = old ]; then echo '{"Config":{"Labels":{"rustdock.owner":"rustdock","rustdock.app":"app"}}}'; else echo '{"State":{"Running":true}}'; fi ;;
run) echo new ;;
*) exit 1 ;;
esac"#);
        assert!(fake.docker.deploy(&spec()).unwrap().contains("new"));
        let calls = fake.calls();
        let lines: Vec<_> = calls.lines().collect();
        assert_eq!(lines[0], "pull image:latest");
        assert!(lines[1].starts_with("ps -a"));
        assert_eq!(lines[2], "inspect --format {{json .}} old");
        assert_eq!(lines[3], "rm -f old");
        assert!(lines[4].contains("-p 127.0.0.1:8080:8080 --memory 128m --cpus 0.5 image:latest"));
        assert_eq!(lines[5], "inspect --format {{json .}} new");
    }

    #[test]
    fn refuses_foreign_container() {
        let fake = Fake::new(r#"case "$1" in
pull) ;;
ps) echo '{"ID":"foreign","Names":"rustdock-app"}' ;;
inspect) echo '{"Config":{"Labels":{}}}' ;;
*) exit 1 ;;
esac"#);
        assert!(fake.docker.deploy(&spec()).unwrap_err().to_string().contains("different container"));
        assert!(!fake.calls().contains("rm -f"));
    }

    #[test]
    fn reports_offline_if_replacement_does_not_start() {
        let fake = Fake::new(r#"case "$1" in
pull|rm) ;;
ps) echo '{"ID":"old","Names":"rustdock-app"}' ;;
inspect) if [ "$4" = old ]; then echo '{"Config":{"Labels":{"rustdock.owner":"rustdock","rustdock.app":"app"}}}'; else echo '{"State":{"Running":false}}'; fi ;;
run) echo new ;;
esac"#);
        let error = fake.docker.deploy(&spec()).unwrap_err().to_string();
        assert!(error.contains("not running"));
        assert!(error.contains("may be offline"));
    }

    #[test]
    fn pull_failure_leaves_existing_container_untouched() {
        let fake = Fake::new("echo 'registry unavailable' >&2; exit 1");
        let error = fake.docker.deploy(&spec()).unwrap_err().to_string();
        assert!(error.contains("registry unavailable"));
        assert_eq!(fake.calls().lines().collect::<Vec<_>>(), ["pull image:latest"]);
    }

    #[test]
    fn list_includes_stopped_containers() {
        let fake = Fake::new(r#"echo '{"Names":"rustdock-app","Image":"image:latest","Status":"Exited (1) 2 minutes ago","Ports":""}'"#);
        let output = fake.docker.list().unwrap();
        assert!(output.contains("rustdock-app\timage:latest\tExited (1)"));
        assert!(fake.calls().contains("ps -a --filter label=rustdock.owner=rustdock"));
    }
}
