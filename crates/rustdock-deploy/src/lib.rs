use rustdock_config::Deployment;
use serde_json::Value;
use std::collections::BTreeMap;
use std::error::Error;
use std::ffi::{OsStr, OsString};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;

type Result<T, E = Box<dyn Error + Send + Sync>> = std::result::Result<T, E>;

const OWNER_LABEL: &str = "rustdock.owner";
const APP_LABEL: &str = "rustdock.app";
const OWNER: &str = "rustdock";
const VOLUME_LABEL: &str = "rustdock.volume";
const HEALTHCHECK_LABEL: &str = "rustdock.healthcheck";
const PORT_LABEL: &str = "rustdock.port";

/// Information about an owned application container.
#[derive(Debug)]
pub struct ContainerInfo {
    pub name: String,
    pub image: String,
    pub status: String,
    pub ports: String,
    pub running: bool,
    pub port: Option<u16>,
    pub healthcheck: Option<rustdock_config::HealthCheck>,
}

struct EnvFile(PathBuf);

impl EnvFile {
    fn new(environment: &BTreeMap<String, String>) -> Result<Self> {
        for (key, value) in environment {
            if key.contains(['\0', '\r', '\n', '=']) || value.contains(['\0', '\r', '\n']) {
                return Err(io::Error::other(format!("invalid environment entry {key:?}")).into());
            }
        }
        let mut random = fs::File::open("/dev/urandom")?;
        loop {
            let mut bytes = [0u8; 16];
            random.read_exact(&mut bytes)?;
            let suffix: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
            let path = std::env::temp_dir().join(format!("rustdock-env-{suffix}"));
            match OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path) {
                Ok(mut file) => {
                    let guard = Self(path);
                    for (key, value) in environment {
                        writeln!(file, "{key}={value}")?;
                    }
                    return Ok(guard);
                }
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err.into()),
            }
        }
    }
}

impl Drop for EnvFile {
    fn drop(&mut self) { let _ = fs::remove_file(&self.0); }
}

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

    fn pull(&self, image: &str, progress: &mut dyn FnMut(&str)) -> Result<()> {
        let mut child = Command::new(&self.executable)
            .args(["pull", image])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        let (tx, rx) = mpsc::sync_channel(8);
        let readers: Vec<_> = [Box::new(stdout) as Box<dyn Read + Send>, Box::new(stderr)]
            .into_iter()
            .enumerate()
            .map(|(stream, mut reader)| {
                let tx = tx.clone();
                thread::spawn(move || {
                    loop {
                        let mut buf = vec![0; 4096];
                        match reader.read(&mut buf) {
                            Ok(0) => break,
                            Ok(n) => {
                                buf.truncate(n);
                                if tx.send((stream, Ok(buf))).is_err() { break; }
                            }
                            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                            Err(err) => { let _ = tx.send((stream, Err(err))); break; }
                        }
                    }
                })
            })
            .collect();
        drop(tx);
        let mut pending = [Vec::new(), Vec::new()];
        let mut details = [String::new(), String::new()];
        let mut read_error = None;
        for (stream, data) in rx {
            match data {
                Ok(data) => {
                    pending[stream].extend_from_slice(&data);
                    emit_utf8(&mut pending[stream], false, &mut details[stream], progress);
                }
                Err(err) => read_error = Some(err),
            }
        }
        for stream in 0..2 {
            emit_utf8(&mut pending[stream], true, &mut details[stream], progress);
        }
        for reader in readers {
            if reader.join().is_err() && read_error.is_none() {
                read_error = Some(io::Error::other("docker pull output reader panicked"));
            }
        }
        let status = child.wait()?;
        if !status.success() {
            let detail = if details[1].trim().is_empty() { &details[0] } else { &details[1] };
            return Err(io::Error::other(format!("docker pull {image} failed ({status}): {}", detail.trim())).into());
        }
        if let Some(err) = read_error { return Err(err.into()); }
        Ok(())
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

    fn volume_exists(&self, name: &str) -> Result<bool> {
        let output = self.command(["volume", "ls", "--format", "{{.Name}}"])?;
        Ok(output.lines().any(|line| line == name))
    }

    fn verify_volume(&self, spec: &Deployment, volume: &rustdock_config::VolumeSpec) -> Result<()> {
        let name = format!("rustdock-{}-{}", spec.name, volume.name);
        let output = self.command(["volume", "inspect", "--format", "{{json .}}", &name])?;
        let inspected: Value = serde_json::from_str(&output)?;
        let labels = &inspected["Labels"];
        if inspected["Name"].as_str() != Some(&name)
            || labels[OWNER_LABEL].as_str() != Some(OWNER)
            || labels[APP_LABEL].as_str() != Some(&spec.name)
            || labels[VOLUME_LABEL].as_str() != Some(&volume.name)
        {
            return Err(io::Error::other(format!("volume {name} is not owned by RustDock for this app and volume")).into());
        }
        Ok(())
    }

    fn preflight(&self, spec: &Deployment) -> Result<()> {
        for volume in &spec.volumes {
            let name = format!("rustdock-{}-{}", spec.name, volume.name);
            if self.volume_exists(&name)? {
                self.verify_volume(spec, volume)?;
            }
        }
        Ok(())
    }

    fn prepare_volumes(&self, spec: &Deployment) -> Result<()> {
        for volume in &spec.volumes {
            let name = format!("rustdock-{}-{}", spec.name, volume.name);
            if !self.volume_exists(&name)? {
                let output = self.command(["volume", "create",
                    "--label", &format!("{OWNER_LABEL}={OWNER}"),
                    "--label", &format!("{APP_LABEL}={}", spec.name),
                    "--label", &format!("{VOLUME_LABEL}={}", volume.name), &name])?;
                if output.trim() != name {
                    return Err(io::Error::other(format!("docker volume create returned a different name for {name}")).into());
                }
            }
            self.verify_volume(spec, volume)?;
        }
        Ok(())
    }
    fn owned_container(&self, app: &str) -> Result<(String, Value)> {
        rustdock_config::validate_app_name(app).map_err(|err| io::Error::other(err.to_string()))?;
        let name = format!("rustdock-{app}");
        let containers = self.containers(false)?;
        let mut matches = containers.iter().filter(|container| {
            container["Names"].as_str().is_some_and(|names| names.split(',').any(|candidate| candidate == name))
        });
        let container = matches.next().ok_or_else(|| io::Error::other(format!("container {name} not found")))?;
        if matches.next().is_some() {
            return Err(io::Error::other(format!("multiple containers named {name}")).into());
        }
        let id = field(container, "ID")?;
        if id.is_empty() || id.starts_with('-') {
            return Err(io::Error::other("docker output contains an invalid container ID").into());
        }
        let inspected = self.inspect(id)?;
        if inspected["Id"].as_str() != Some(id) {
            return Err(io::Error::other(format!("docker inspect returned a different container ID for {name}")).into());
        }
        let labels = &inspected["Config"]["Labels"];
        if labels[OWNER_LABEL].as_str() != Some(OWNER) || labels[APP_LABEL].as_str() != Some(app) {
            return Err(io::Error::other(format!("container {name} is not owned by RustDock for app {app}")).into());
        }
        Ok((id.to_owned(), inspected))
    }

    fn lifecycle(&self, action: &str, name: &str) -> Result<String> {
        if !matches!(action, "stop" | "restart" | "remove") {
            return Err(io::Error::other(format!("unknown lifecycle action {action}")).into());
        }
        let (id, inspected) = self.owned_container(name)?;
        let running = inspected["State"]["Running"].as_bool()
            .ok_or_else(|| io::Error::other(format!("docker inspect did not report running state for {id}")))?;
        match action {
            "stop" if !running => return Ok(format!("Stopped {name}")),
            "remove" if running => return Err(io::Error::other(format!("container {name} is running; stop it before removing")).into()),
            "remove" => { self.command(["rm", &id])?; }
            _ => { self.command([action, &id])?; }
        }
        Ok(format!("{} {name}", match action { "stop" => "Stopped", "restart" => "Restarted", _ => "Removed" }))
    }

    fn logs(&self, name: &str, tail: u64, follow: bool, progress: &mut dyn FnMut(&[u8]) -> bool, cancelled: &dyn Fn() -> bool) -> Result<()> {
        let (id, _) = self.owned_container(name)?;
        if cancelled() { return Ok(()); }
        let mut command = Command::new(&self.executable);
        command.args(["logs", "--tail", &tail.to_string()]);
        if follow { command.arg("--follow"); }
        let mut child = command.arg(&id).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        let mut fds = [
            libc::pollfd { fd: stdout.as_raw_fd(), events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: stderr.as_raw_fd(), events: libc::POLLIN, revents: 0 },
        ];
        let mut pipes: [Box<dyn Read>; 2] = [Box::new(stdout), Box::new(stderr)];
        let mut detail = Vec::new();
        let result = (|| -> Result<bool> {
            while fds.iter().any(|fd| fd.fd >= 0) {
                if cancelled() { return Ok(false); }
                let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, 100) };
                if ready < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::Interrupted { continue; }
                    return Err(err.into());
                }
                for i in 0..2 {
                    if fds[i].fd < 0 || fds[i].revents == 0 { continue; }
                    let mut buf = [0; 4096];
                    match pipes[i].read(&mut buf) {
                        Ok(0) => fds[i].fd = -1,
                        Ok(n) => {
                            if i == 1 {
                                if detail.len() + n > 8192 {
                                    let excess = detail.len() + n - 8192;
                                    detail.drain(..excess);
                                }
                                detail.extend_from_slice(&buf[..n]);
                            }
                            if !progress(&buf[..n]) { return Ok(false); }
                        }
                        Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                        Err(err) => return Err(err.into()),
                    }
                }
            }
            loop {
                if cancelled() { return Ok(false); }
                if child.try_wait()?.is_some() { return Ok(true); }
                thread::sleep(std::time::Duration::from_millis(100));
            }
        })();
        if !matches!(result, Ok(true)) { let _ = child.kill(); }
        let status = child.wait()?;
        if !result? { return Ok(()); }
        if !status.success() {
            return Err(io::Error::other(format!("docker logs {id} failed ({status}): {}", String::from_utf8_lossy(&detail).trim())).into());
        }
        Ok(())
    }


    fn deploy(&self, spec: &Deployment, environment: &BTreeMap<String, String>, progress: &mut dyn FnMut(&str)) -> Result<String> {
        let result = self.deploy_inner(spec, environment, progress);
        let sanitize = |mut text: String| {
            for value in environment.values().filter(|value| !value.is_empty()) {
                text = text.replace(value, "[redacted]");
            }
            text
        };
        result.map(sanitize).map_err(|err| {
            let mut message = sanitize(err.to_string());
            if !spec.volumes.is_empty() {
                message.push_str("; created volumes may remain");
            }
            io::Error::other(message).into()
        })
    }

    fn deploy_inner(&self, spec: &Deployment, environment: &BTreeMap<String, String>, progress: &mut dyn FnMut(&str)) -> Result<String> {
        // Validate and create the private file before changing a running deployment.
        let env_file = if environment.is_empty() { None } else { Some(EnvFile::new(environment)?) };
        progress("Pulling image...\n");
        if environment.is_empty() {
            self.pull(&spec.image, progress)?;
        } else {
            // Docker output may contain secrets split across chunks.
            self.pull(&spec.image, &mut |_| {}).map_err(|_| io::Error::other("docker pull failed"))?;
        }
        self.prepare_volumes(spec)?;
        let name = format!("rustdock-{}", spec.name);
        progress("Checking existing containers for replacement...\n");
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
            progress("Stopping and removing the previous container...\n");
            self.command(["rm", "-f", id])?;
            removed = true;
        }

        let mut args = vec!["run".to_owned(), "-d".into(), "--name".into(), name,
            "--label".into(), format!("{OWNER_LABEL}={OWNER}"),
            "--label".into(), format!("{APP_LABEL}={}", spec.name),
            "-p".into(), format!("127.0.0.1:{0}:{0}", spec.port)];
        if let Some(healthcheck) = &spec.healthcheck {
            args.extend([
                "--label".into(), format!("{HEALTHCHECK_LABEL}={}", serde_json::to_string(healthcheck)?),
                "--label".into(), format!("{PORT_LABEL}={}", spec.port),
            ]);
        }
        if let Some(memory) = &spec.memory {
            args.extend(["--memory".into(), memory.clone()]);
        }
        if let Some(cpu) = spec.cpu {
            args.extend(["--cpus".into(), cpu.to_string()]);
        }
        if let Some(file) = &env_file {
            args.extend(["--env-file".into(), file.0.to_string_lossy().into_owned()]);
        }
        for volume in &spec.volumes {
            args.extend(["--mount".into(), format!("type=volume,source=rustdock-{}-{},target={}", spec.name, volume.name, volume.mount)]);
        }
        args.push(spec.image.clone());
        let start = || -> Result<String> {
            progress("Starting the new container...\n");
            // Docker may echo env-file contents on failure; never propagate its output.
            let output = Command::new(&self.executable).args(&args).output()?;
            drop(env_file);
            if !output.status.success() {
                return Err(io::Error::other(format!("docker run failed ({})", output.status)).into());
            }
            let id = String::from_utf8(output.stdout).map_err(|_| io::Error::other("docker run returned invalid output"))?;
            let id = id.trim();
            if id.is_empty() {
                return Err(io::Error::other("docker run returned an empty container ID").into());
            }
            progress("Verifying the new container is running...\n");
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

    fn list_info(&self) -> Result<Vec<ContainerInfo>> {
        self.containers(true)?.iter().map(|container| {
            let id = field(container, "ID")?;
            if id.is_empty() || id.starts_with('-') {
                return Err(io::Error::other("docker output contains an invalid container ID").into());
            }
            let inspected = self.inspect(id)?;
            if inspected["Id"].as_str() != Some(id) {
                return Err(io::Error::other("docker inspect returned a different container ID").into());
            }
            let labels = &inspected["Config"]["Labels"];
            if labels[OWNER_LABEL].as_str() != Some(OWNER) {
                return Err(io::Error::other("docker inspect returned a container not owned by RustDock").into());
            }
            let name = labels[APP_LABEL].as_str()
                .ok_or_else(|| io::Error::other("docker inspect missing app label"))?;
            rustdock_config::validate_app_name(name).map_err(|_| io::Error::other("docker inspect contains an invalid app label"))?;
            let running = inspected["State"]["Running"].as_bool()
                .ok_or_else(|| io::Error::other("docker inspect missing running state"))?;
            let (healthcheck, port) = match (labels.get(HEALTHCHECK_LABEL), labels.get(PORT_LABEL)) {
                (None, None) => (None, None),
                (Some(health), Some(port)) => {
                    let invalid = || io::Error::other("docker inspect contains invalid healthcheck metadata");
                    let health: rustdock_config::HealthCheck = serde_json::from_str(health.as_str().ok_or_else(invalid)?)
                        .map_err(|_| invalid())?;
                    let port: u16 = port.as_str().ok_or_else(invalid)?.parse().map_err(|_| invalid())?;
                    let path = health.path.as_bytes();
                    let total = u64::from(health.retries).checked_mul(health.timeout_ms)
                        .and_then(|value| value.checked_add(u64::from(health.retries.saturating_sub(1)).checked_mul(health.interval_ms)?));
                    if port == 0 || !path.starts_with(b"/")
                        || path.iter().any(|b| !b.is_ascii() || b.is_ascii_control() || b.is_ascii_whitespace() || *b == b'#')
                        || !(1..=60_000).contains(&health.interval_ms)
                        || !(1..=5_000).contains(&health.timeout_ms)
                        || !(1..=60).contains(&health.retries)
                        || total.is_none_or(|value| value > 300_000)
                    {
                        return Err(invalid().into());
                    }
                    (Some(health), Some(port))
                }
                _ => return Err(io::Error::other("docker inspect contains incomplete healthcheck metadata").into()),
            };
            Ok(ContainerInfo {
                name: name.to_owned(),
                image: field(container, "Image")?.to_owned(),
                status: field(container, "Status")?.to_owned(),
                ports: field(container, "Ports")?.to_owned(),
                running, port, healthcheck,
            })
        }).collect()
    }

    fn is_running(&self, name: &str) -> Result<bool> {
        let (_, inspected) = self.owned_container(name)?;
        inspected["State"]["Running"].as_bool()
            .ok_or_else(|| io::Error::other("docker inspect missing running state").into())
    }
}

// Keep incomplete UTF-8 sequences between reads, but never retain the whole output.
fn emit_utf8(pending: &mut Vec<u8>, eof: bool, detail: &mut String, progress: &mut dyn FnMut(&str)) {
    let mut consumed = 0;
    while consumed < pending.len() {
        match std::str::from_utf8(&pending[consumed..]) {
            Ok(text) => {
                record_progress(text, detail, progress);
                consumed = pending.len();
            }
            Err(err) => {
                let valid = err.valid_up_to();
                if valid > 0 {
                    let text = std::str::from_utf8(&pending[consumed..consumed + valid]).unwrap();
                    record_progress(text, detail, progress);
                    consumed += valid;
                }
                match err.error_len() {
                    Some(len) => {
                        record_progress("\u{fffd}", detail, progress);
                        consumed += len;
                    }
                    None if eof => {
                        record_progress("\u{fffd}", detail, progress);
                        consumed = pending.len();
                    }
                    None => break,
                }
            }
        }
    }
    pending.drain(..consumed);
}

fn record_progress(text: &str, detail: &mut String, progress: &mut dyn FnMut(&str)) {
    progress(text);
    detail.push_str(text);
    if detail.len() > 8192 {
        let mut start = detail.len() - 8192;
        while !detail.is_char_boundary(start) { start += 1; }
        detail.drain(..start);
    }
}

fn field<'a>(value: &'a Value, name: &str) -> Result<&'a str> {
    value[name].as_str().ok_or_else(|| io::Error::other(format!("docker output missing {name}")).into())
}

/// Pull and deploy an application, replacing only its RustDock-owned container.
pub fn deploy(spec: &Deployment, environment: &BTreeMap<String, String>, progress: &mut dyn FnMut(&str)) -> Result<String> {
    Docker::new().deploy(spec, environment, progress)
}

/// Check that existing named volumes belong to this deployment before pulling.
pub fn preflight(spec: &Deployment) -> Result<()> {
    Docker::new().preflight(spec)
}

/// List RustDock-owned containers, including stopped containers.
pub fn list() -> Result<String> {
    Docker::new().list()
}

/// List owned containers with inspected state and optional health configuration.
pub fn list_info() -> Result<Vec<ContainerInfo>> {
    Docker::new().list_info()
}

/// Check the running state of an owned application container.
pub fn is_running(name: &str) -> Result<bool> {
    Docker::new().is_running(name)
}

/// Stop, restart, or remove an owned application container.
pub fn lifecycle(action: &str, name: &str) -> Result<String> {
    Docker::new().lifecycle(action, name)
}

/// Stream both Docker log streams until completion or cancellation.
pub fn logs(name: &str, tail: u64, follow: bool, progress: &mut dyn FnMut(&[u8]) -> bool, cancelled: &dyn Fn() -> bool) -> Result<()> {
    Docker::new().logs(name, tail, follow, progress, cancelled)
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
    fn spec() -> Deployment { Deployment { name: "app".into(), image: "image:latest".into(), port: 8080, memory: Some("128m".into()), cpu: Some(0.5), route: None, environment: BTreeMap::new(), volumes: Vec::new(), healthcheck: None } }

    #[test]
    fn deploy_labels_only_configured_healthchecks() {
        let fake = Fake::new(r#"case "$1" in
pull|ps) ;;
run) echo new ;;
inspect) echo '{"State":{"Running":true}}' ;;
esac"#);
        let mut deployment = spec();
        fake.docker.deploy(&deployment, &BTreeMap::new(), &mut |_| {}).unwrap();
        assert!(!fake.calls().contains("rustdock.healthcheck="));
        deployment.healthcheck = Some(rustdock_config::HealthCheck {
            path: "/health".into(), interval_ms: 2000, timeout_ms: 1000, retries: 15,
        });
        fake.docker.deploy(&deployment, &BTreeMap::new(), &mut |_| {}).unwrap();
        let calls = fake.calls();
        assert!(calls.contains(r#"rustdock.healthcheck={"path":"/health","interval_ms":2000,"timeout_ms":1000,"retries":15}"#));
        assert!(calls.contains("rustdock.port=8080"));
    }

    #[test]
    fn list_info_reads_configured_and_legacy_stopped_containers() {
        let fake = Fake::new(r#"case "$1" in
ps)
echo '{"ID":"abc","Names":"rustdock-app","Image":"image","Status":"Up","Ports":"8080"}'
echo '{"ID":"def","Names":"rustdock-old","Image":"old","Status":"Exited","Ports":""}' ;;
inspect)
if [ "$4" = abc ]; then
echo '{"Id":"abc","Config":{"Labels":{"rustdock.owner":"rustdock","rustdock.app":"app","rustdock.port":"8080","rustdock.healthcheck":"{\"path\":\"/health\",\"interval_ms\":2000,\"timeout_ms\":1000,\"retries\":15}"}},"State":{"Running":true}}'
else
echo '{"Id":"def","Config":{"Labels":{"rustdock.owner":"rustdock","rustdock.app":"old"}},"State":{"Running":false}}'
fi ;;
esac"#);
        let info = fake.docker.list_info().unwrap();
        assert_eq!(info.len(), 2);
        assert_eq!(info[0].name, "app");
        assert!(info[0].running);
        assert_eq!(info[0].port, Some(8080));
        assert_eq!(info[0].healthcheck.as_ref().unwrap().path, "/health");
        assert_eq!(info[1].name, "old");
        assert!(!info[1].running);
        assert!(info[1].healthcheck.is_none());
        assert_eq!(info[1].port, None);
    }

    #[test]
    fn list_info_rejects_incomplete_or_malformed_health_metadata() {
        for metadata in [
            r#""rustdock.port":"8080""#,
            r#""rustdock.healthcheck":"secret-invalid""#,
            r#""rustdock.port":"8080","rustdock.healthcheck":"secret-invalid""#,
            r#""rustdock.port":"0","rustdock.healthcheck":"{\"path\":\"/health\",\"interval_ms\":2000,\"timeout_ms\":1000,\"retries\":15}""#,
            r#""rustdock.port":"8080","rustdock.healthcheck":"{\"path\":\"/bad#path\",\"interval_ms\":2000,\"timeout_ms\":1000,\"retries\":15}""#,
        ] {
            let fake = Fake::new(&format!(r#"case "$1" in
ps) echo '{{"ID":"abc","Names":"rustdock-app","Image":"image","Status":"Up","Ports":""}}' ;;
inspect) echo '{{"Id":"abc","Config":{{"Labels":{{"rustdock.owner":"rustdock","rustdock.app":"app",{metadata}}}}},"State":{{"Running":true}}}}' ;;
esac"#));
            let error = fake.docker.list_info().unwrap_err().to_string();
            assert!(error.contains("healthcheck metadata"));
            assert!(!error.contains("secret-invalid"));
        }
    }

    #[test]
    fn is_running_checks_ownership_and_inspected_state() {
        for (owner, running, expected) in [("rustdock", true, Some(true)), ("rustdock", false, Some(false)), ("foreign", true, None)] {
            let fake = Fake::new(&format!(r#"case "$1" in
ps) echo '{{"ID":"abc","Names":"rustdock-app"}}' ;;
inspect) echo '{{"Id":"abc","Config":{{"Labels":{{"rustdock.owner":"{owner}","rustdock.app":"app"}}}},"State":{{"Running":{running}}}}}' ;;
esac"#));
            assert_eq!(fake.docker.is_running("app").ok(), expected);
        }
    }

    #[test]
    fn environment_file_is_private_preserves_values_and_is_removed_after_failure() {
        let fake = Fake::new(r#"case "$1" in
pull) echo 'secret value' ;;
ps) ;;
run)
  while [ "$1" != "--env-file" ]; do shift; done
  file="$2"
  cp "$file" "$(dirname "$0")/contents"
  stat -f '%Lp' "$file" > "$(dirname "$0")/mode" 2>/dev/null || stat -c '%a' "$file" > "$(dirname "$0")/mode"
  printf '%s' "$file" > "$(dirname "$0")/path"
  cat "$file" >&2
  exit 1 ;;
esac"#);
        let environment = BTreeMap::from([("EMPTY".into(), "".into()), ("TOKEN".into(), "secret value".into())]);
        let mut progress = String::new();
        let error = fake.docker.deploy(&spec(), &environment, &mut |s| progress.push_str(s)).unwrap_err().to_string();
        assert!(!error.contains("secret value"));
        assert!(!progress.contains("secret value"));
        assert!(!fake.calls().contains("secret value"));
        assert_eq!(fs::read_to_string(fake.dir.join("contents")).unwrap(), "EMPTY=\nTOKEN=secret value\n");
        assert_eq!(fs::read_to_string(fake.dir.join("mode")).unwrap().trim(), "600");
        let path = fs::read_to_string(fake.dir.join("path")).unwrap();
        assert!(!PathBuf::from(path).exists());
    }

    #[test]
    fn short_environment_value_does_not_reject_container_id() {
        let fake = Fake::new(r#"case "$1" in
pull|ps) ;;
run) echo abcdef ;;
inspect) echo '{"State":{"Running":true}}' ;;
esac"#);
        let environment = BTreeMap::from([("TOKEN".into(), "a".into())]);
        assert!(fake.docker.deploy(&spec(), &environment, &mut |_| {}).is_ok());
    }

    #[test]
    fn invalid_environment_does_not_invoke_docker() {
        for value in ["a\nb", "a\rb", "a\0b"] {
            let fake = Fake::new("exit 1");
            let environment = BTreeMap::from([("TOKEN".into(), value.into())]);
            let error = fake.docker.deploy(&spec(), &environment, &mut |_| {}).unwrap_err().to_string();
            assert!(!error.contains(value));
            assert!(!fake.dir.join("args").exists());
        }
    }

    #[test]
    fn volume_preflight_refuses_foreign_and_reuses_owned() {
        for (owner, expected) in [("rustdock", true), ("foreign", false)] {
            let fake = Fake::new(&format!(r#"case "$2" in
ls) echo rustdock-app-data ;;
inspect) echo '{{"Name":"rustdock-app-data","Labels":{{"rustdock.owner":"{owner}","rustdock.app":"app","rustdock.volume":"data"}}}}' ;;
*) exit 1 ;;
esac"#));
            let mut deployment = spec();
            deployment.volumes.push(rustdock_config::VolumeSpec { name: "data".into(), mount: "/data".into() });
            assert_eq!(fake.docker.preflight(&deployment).is_ok(), expected);
            assert!(!fake.calls().contains("volume create"));
        }
    }

    #[test]
    fn volume_creation_is_verified_before_container_removal() {
        let fake = Fake::new(r#"case "$1 $2" in
'pull image:latest') ;;
'volume ls') ;;
'volume create') echo rustdock-app-data ;;
'volume inspect') echo '{"Name":"rustdock-app-data","Labels":{"rustdock.owner":"foreign"}}' ;;
*) exit 1 ;;
esac"#);
        let mut deployment = spec();
        deployment.volumes.push(rustdock_config::VolumeSpec { name: "data".into(), mount: "/data".into() });
        fake.docker.preflight(&deployment).unwrap();
        let error = fake.docker.deploy(&deployment, &BTreeMap::new(), &mut |_| {}).unwrap_err().to_string();
        assert!(error.contains("volumes may remain"));
        let calls = fake.calls();
        assert!(calls.contains("volume create --label rustdock.owner=rustdock --label rustdock.app=app --label rustdock.volume=data rustdock-app-data"));
        assert!(!calls.contains("rm -f"));
        assert!(!calls.contains("volume rm"));
    }

    #[test]
    fn owned_volume_is_reused_and_mounted_without_removal() {
        let fake = Fake::new(r#"case "$1 $2" in
'volume ls') echo rustdock-app-data ;;
'volume inspect') echo '{"Name":"rustdock-app-data","Labels":{"rustdock.owner":"rustdock","rustdock.app":"app","rustdock.volume":"data"}}' ;;
'pull image:latest'|'ps -a') ;;
'run -d') echo new ;;
'inspect --format') echo '{"State":{"Running":true}}' ;;
*) exit 1 ;;
esac"#);
        let mut deployment = spec();
        deployment.volumes.push(rustdock_config::VolumeSpec { name: "data".into(), mount: "/data".into() });
        fake.docker.preflight(&deployment).unwrap();
        fake.docker.deploy(&deployment, &BTreeMap::new(), &mut |_| {}).unwrap();
        let calls = fake.calls();
        assert!(calls.contains("--mount type=volume,source=rustdock-app-data,target=/data"));
        assert!(!calls.contains("volume create"));
        assert!(!calls.contains("volume rm"));
    }

    #[test]
    fn deploy_pulls_then_replaces_owned_container_and_checks_running() {
        let fake = Fake::new(r#"case "$1" in
pull|rm) ;;
ps) echo '{"ID":"old","Names":"rustdock-app"}' ;;
inspect) if [ "$4" = old ]; then echo '{"Config":{"Labels":{"rustdock.owner":"rustdock","rustdock.app":"app"}}}'; else echo '{"State":{"Running":true}}'; fi ;;
run) echo new ;;
*) exit 1 ;;
esac"#);
        assert!(fake.docker.deploy(&spec(), &BTreeMap::new(), &mut |_| {}).unwrap().contains("new"));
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
        assert!(fake.docker.deploy(&spec(), &BTreeMap::new(), &mut |_| {}).unwrap_err().to_string().contains("different container"));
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
        let error = fake.docker.deploy(&spec(), &BTreeMap::new(), &mut |_| {}).unwrap_err().to_string();
        assert!(error.contains("not running"));
        assert!(error.contains("may be offline"));
    }

    #[test]
    fn pull_failure_leaves_existing_container_untouched() {
        let fake = Fake::new("echo 'registry unavailable' >&2; exit 1");
        let error = fake.docker.deploy(&spec(), &BTreeMap::new(), &mut |_| {}).unwrap_err().to_string();
        assert!(error.contains("registry unavailable"));
        assert_eq!(fake.calls().lines().collect::<Vec<_>>(), ["pull image:latest"]);
    }

    #[test]
    fn pull_streams_both_pipes_before_exit_without_newlines() {
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        let fake = Fake::new(r#"printf 'stdout-first'
printf 'stderr-first' >&2
while [ ! -f "$(dirname "$0")/release" ]; do sleep 0.02; done
printf 'stdout-last'
printf 'stderr-last' >&2
exit 7"#);
        let gate = fake.dir.join("release");
        let (tx, rx) = mpsc::channel();
        let worker = thread::spawn(move || {
            let mut chunks = Vec::new();
            let result = fake.docker.pull("image", &mut |chunk| {
                tx.send(chunk.to_owned()).unwrap();
                chunks.push(chunk.to_owned());
            });
            (result.unwrap_err().to_string(), chunks)
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut early = String::new();
        while !(early.contains("stdout-first") && early.contains("stderr-first")) {
            match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(chunk) => early.push_str(&chunk),
                Err(_) => break,
            }
        }
        fs::write(gate, "").unwrap();
        let (error, chunks) = worker.join().unwrap();
        assert!(early.contains("stdout-first") && early.contains("stderr-first"), "{early:?}");
        assert!(error.contains("stderr-last"), "{error}");
        let all = chunks.concat();
        assert!(all.contains("stdout-last"));
        assert!(all.contains("stderr-last"));
        assert!(chunks.iter().all(|chunk| chunk.len() <= 4099));
    }

    #[test]
    fn pull_drains_large_stdout_and_stderr() {
        let fake = Fake::new(r#"i=0
while [ "$i" -lt 10000 ]; do
    printf 'abcdefghij'
    printf '0123456789' >&2
    i=$((i+1))
done"#);
        let mut stdout = 0;
        let mut stderr = 0;
        fake.docker.pull("image", &mut |chunk| {
            assert!(chunk.len() <= 4099);
            stdout += chunk.bytes().filter(|b| *b == b'a').count();
            stderr += chunk.bytes().filter(|b| *b == b'0').count();
        }).unwrap();
        assert_eq!((stdout, stderr), (10000, 10000));
    }

    #[test]
    fn utf8_split_across_reads_is_not_lost() {
        let mut pending = Vec::new();
        let mut detail = String::new();
        let mut output = String::new();
        for bytes in [&b"before\xe2"[..], &b"\x82"[..], &b"\xacafter"[..]] {
            pending.extend_from_slice(bytes);
            emit_utf8(&mut pending, false, &mut detail, &mut |s| output.push_str(s));
        }
        emit_utf8(&mut pending, true, &mut detail, &mut |s| output.push_str(s));
        assert_eq!(output, "before€after");
        assert_eq!(detail, output);
    }

    #[test]
    fn list_includes_stopped_containers() {
        let fake = Fake::new(r#"echo '{"Names":"rustdock-app","Image":"image:latest","Status":"Exited (1) 2 minutes ago","Ports":""}'"#);
        let output = fake.docker.list().unwrap();
        assert!(output.contains("rustdock-app\timage:latest\tExited (1)"));
        assert!(fake.calls().contains("ps -a --filter label=rustdock.owner=rustdock"));
    }
    #[test]
    fn lifecycle_checks_identity_and_running_state() {
        let fake = Fake::new(r#"case "$1" in
ps) echo '{"ID":"abc","Names":"rustdock-app"}' ;;
inspect) echo '{"Id":"abc","Config":{"Labels":{"rustdock.owner":"rustdock","rustdock.app":"app"}},"State":{"Running":false}}' ;;
stop|restart|rm) ;;
esac"#);
        fake.docker.lifecycle("stop", "app").unwrap();
        fake.docker.lifecycle("restart", "app").unwrap();
        fake.docker.lifecycle("remove", "app").unwrap();
        let calls = fake.calls();
        assert!(!calls.lines().any(|line| line == "stop abc"));
        assert!(calls.lines().any(|line| line == "restart abc"));
        assert!(calls.lines().any(|line| line == "rm abc"));
    }

    #[test]
    fn lifecycle_refuses_ambiguous_foreign_and_running_containers() {
        for inspect in [
            r#"{"Id":"wrong","Config":{"Labels":{"rustdock.owner":"rustdock","rustdock.app":"app"}},"State":{"Running":false}}"#,
            r#"{"Id":"abc","Config":{"Labels":{"rustdock.owner":"rustdock","rustdock.app":"other"}},"State":{"Running":false}}"#,
            r#"{"Id":"abc","Config":{"Labels":{"rustdock.owner":"other","rustdock.app":"app"}},"State":{"Running":false}}"#,
            r#"{"Id":"abc","Config":{"Labels":{"rustdock.owner":"rustdock","rustdock.app":"app"}},"State":{"Running":true}}"#,
        ] {
            let fake = Fake::new(&format!(r#"case "$1" in
ps) echo '{{"ID":"abc","Names":"rustdock-app"}}' ;;
inspect) echo '{inspect}' ;;
esac"#));
            assert!(fake.docker.lifecycle("remove", "app").is_err());
            assert!(!fake.calls().lines().any(|line| line.starts_with("rm ")));
        }
        let fake = Fake::new(r#"echo '{"ID":"abc","Names":"rustdock-app"}'
echo '{"ID":"def","Names":"rustdock-app"}'"#);
        assert!(fake.docker.lifecycle("stop", "app").unwrap_err().to_string().contains("multiple"));
        assert_eq!(fake.calls().lines().count(), 1);
    }

    #[test]
    fn logs_stream_bytes_and_report_docker_failure() {
        let fake = Fake::new(r#"case "$1" in
ps) echo '{"ID":"abc","Names":"rustdock-app"}' ;;
inspect) echo '{"Id":"abc","Config":{"Labels":{"rustdock.owner":"rustdock","rustdock.app":"app"}}}' ;;
logs) printf '\377stdout'; printf 'docker-error' >&2; exit 7 ;;
esac"#);
        let mut bytes = Vec::new();
        let error = fake.docker.logs("app", 0, true, &mut |chunk| { bytes.extend_from_slice(chunk); true }, &|| false).unwrap_err();
        assert!(bytes.contains(&0xff));
        assert!(bytes.windows(12).any(|b| b == b"docker-error"));
        assert!(error.to_string().contains("docker-error"));
        assert!(fake.calls().lines().any(|line| line == "logs --tail 0 --follow abc"));
    }

    #[test]
    fn logs_cancel_idle_child() {
        use std::time::{Duration, Instant};
        let fake = Fake::new(r#"case "$1" in
ps) echo '{"ID":"abc","Names":"rustdock-app"}' ;;
inspect) echo '{"Id":"abc","Config":{"Labels":{"rustdock.owner":"rustdock","rustdock.app":"app"}}}' ;;
logs) exec sleep 30 ;;
esac"#);
        let start = Instant::now();
        fake.docker.logs("app", 100, true, &mut |_| true, &|| start.elapsed() > Duration::from_millis(200)).unwrap();
        assert!(start.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn logs_disconnect_stops_child() {
        let fake = Fake::new(r#"case "$1" in
ps) echo '{"ID":"abc","Names":"rustdock-app"}' ;;
inspect) echo '{"Id":"abc","Config":{"Labels":{"rustdock.owner":"rustdock","rustdock.app":"app"}}}' ;;
logs) printf x; exec sleep 30 ;;
esac"#);
        let start = std::time::Instant::now();
        fake.docker.logs("app", 100, true, &mut |_| false, &|| false).unwrap();
        assert!(start.elapsed() < std::time::Duration::from_secs(3));
    }

}
