use super::{Docker, Result, BLUE_GREEN_LABEL, HEALTHCHECK_LABEL, PORT_LABEL};
use rustdock_config::{Deployment, HealthCheck};
use serde_json::Value;
use std::collections::BTreeMap;
use std::io;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Slot { Active, Previous, Candidate, Swap, Old }

impl Slot {
    fn suffix(self) -> &'static str {
        match self { Self::Active => "", Self::Previous => "-previous", Self::Candidate => "-candidate", Self::Swap => "-swap", Self::Old => "-old" }
    }
}

#[derive(Debug)]
pub struct Container {
    pub id: String,
    pub running: bool,
    pub port: Option<u16>,
    pub configured_port: Option<u16>,
    pub volumes: bool,
    pub healthcheck: Option<HealthCheck>,
}

fn binding(value: &Value) -> Result<Option<u16>> {
    if value.is_null() { return Ok(None); }
    let bindings = value.as_array().ok_or_else(|| io::Error::other("invalid port bindings"))?;
    if bindings.len() != 1 || bindings[0]["HostIp"].as_str() != Some("127.0.0.1") {
        return Err(io::Error::other("port binding is not exclusively on localhost").into());
    }
    let port = bindings[0]["HostPort"].as_str().ok_or_else(|| io::Error::other("invalid host port"))?;
    if port.is_empty() || port == "0" { return Ok(None); }
    let port: u16 = port.parse().map_err(|_| io::Error::other("invalid host port"))?;
    Ok(Some(port))
}

pub(super) fn container(inspected: &Value) -> Result<Container> {
    let id = inspected["Id"].as_str().filter(|id| !id.is_empty()).ok_or_else(|| io::Error::other("missing container ID"))?.to_owned();
    let running = inspected["State"]["Running"].as_bool().ok_or_else(|| io::Error::other("missing running state"))?;
    let labels = &inspected["Config"]["Labels"];
    let internal = labels[PORT_LABEL].as_str().map(|s| s.parse::<u16>()).transpose().map_err(|_| io::Error::other("invalid port metadata"))?;
    if internal == Some(0) { return Err(io::Error::other("invalid port metadata").into()); }
    let key = internal.map(|port| format!("{port}/tcp")).or_else(|| {
        let bindings = inspected["HostConfig"]["PortBindings"].as_object()?;
        if bindings.len() != 1 { return None; }
        let key = bindings.keys().next()?;
        if !key.ends_with("/tcp") { return None; }
        Some(key.clone())
    });
    let configured_port = if labels[BLUE_GREEN_LABEL].as_str() == Some("true") { None } else {
        match &key { Some(key) => binding(&inspected["HostConfig"]["PortBindings"][key])?, None => None }
    };
    let port = if running { match &key { Some(key) => binding(&inspected["NetworkSettings"]["Ports"][key])?, None => None } } else { None };
    let healthcheck = labels[HEALTHCHECK_LABEL].as_str().map(serde_json::from_str).transpose()?;
    let volumes = inspected["Mounts"].as_array().is_some_and(|mounts| mounts.iter().any(|mount| mount["Type"].as_str() == Some("volume")));
    Ok(Container { id, running, port, configured_port, volumes, healthcheck })
}

fn get(docker: &Docker, app: &str, slot: Slot) -> Result<Option<Container>> {
    docker.slot(app, slot.suffix())?.map(|(_, inspected)| container(&inspected)).transpose()
}

pub fn slot(app: &str, slot: Slot) -> Result<Option<Container>> { get(&Docker::new(), app, slot) }

fn expected(docker: &Docker, app: &str, slot: Slot, id: &str) -> Result<Container> {
    let found = get(docker, app, slot)?.ok_or_else(|| io::Error::other("container slot is empty"))?;
    if found.id != id { return Err(io::Error::other("container identity changed").into()); }
    Ok(found)
}

pub fn stage(spec: &Deployment, env: &BTreeMap<String, String>, progress: &mut dyn FnMut(&str)) -> Result<Container> {
    stage_with(&Docker::new(), spec, env, progress)
}

pub(super) fn stage_with(docker: &Docker, spec: &Deployment, env: &BTreeMap<String, String>, progress: &mut dyn FnMut(&str)) -> Result<Container> {
    let result = (|| {
        if get(docker, &spec.name, Slot::Candidate)?.is_some() { return Err(io::Error::other("candidate slot is occupied").into()); }
        let file = docker.prepare_run(spec, env, progress)?;
        let id = docker.run_container(spec, &format!("rustdock-{}-candidate", spec.name), true, file, progress)?;
        let candidate = expected(docker, &spec.name, Slot::Candidate, &id)?;
        if !candidate.running || candidate.port.is_none() { return Err(io::Error::other("candidate has no verified localhost binding").into()); }
        Ok(candidate)
    })();
    result.map_err(|err: Box<dyn std::error::Error + Send + Sync>| {
        let mut message = err.to_string();
        for value in env.values().filter(|value| !value.is_empty()) { message = message.replace(value, "[redacted]"); }
        io::Error::other(message).into()
    })
}

pub fn start(app: &str, slot: Slot, id: &str) -> Result<Container> {
    let docker = Docker::new();
    let found = expected(&docker, app, slot, id)?;
    if !found.running { docker.command(["start", id])?; }
    let found = expected(&docker, app, slot, id)?;
    if !found.running || found.port.is_none() { return Err(io::Error::other("started container has no verified localhost binding").into()); }
    Ok(found)
}

pub fn stop(app: &str, slot: Slot, id: &str) -> Result<()> {
    let docker = Docker::new();
    if expected(&docker, app, slot, id)?.running { docker.command(["stop", id])?; }
    if expected(&docker, app, slot, id)?.running { return Err(io::Error::other("container is still running").into()); }
    Ok(())
}

pub fn rename(app: &str, from: Slot, to: Slot, id: &str) -> Result<()> {
    let docker = Docker::new();
    expected(&docker, app, from, id)?;
    if get(&docker, app, to)?.is_some() { return Err(io::Error::other("target slot is occupied").into()); }
    docker.command(["rename", id, &format!("rustdock-{app}{}", to.suffix())])?;
    expected(&docker, app, to, id)?;
    Ok(())
}

pub fn remove(app: &str, slot: Slot, id: &str) -> Result<()> {
    let docker = Docker::new();
    if expected(&docker, app, slot, id)?.running { return Err(io::Error::other("container is running").into()); }
    docker.command(["rm", id])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn inspect(running: bool) -> Value {
        json!({
            "Id": "abc", "State": {"Running": running},
            "Config": {"Labels": {"rustdock.port": "8080", "rustdock.blue_green": "true"}},
            "HostConfig": {"PortBindings": {"8080/tcp": [{"HostIp": "127.0.0.1", "HostPort": ""}]}},
            "NetworkSettings": {"Ports": {"8080/tcp": [{"HostIp": "127.0.0.1", "HostPort": "49152"}]}},
            "Mounts": []
        })
    }

    #[test]
    fn dynamic_binding_uses_host_port_and_is_unconfigured() {
        let running = container(&inspect(true)).unwrap();
        assert_eq!(running.port, Some(49152));
        assert_eq!(running.configured_port, None);
        let stopped = container(&inspect(false)).unwrap();
        assert_eq!(stopped.port, None);
        assert_eq!(stopped.configured_port, None);
    }

    #[test]
    fn rejects_non_local_or_ambiguous_bindings() {
        let mut value = inspect(true);
        value["NetworkSettings"]["Ports"]["8080/tcp"][0]["HostIp"] = json!("0.0.0.0");
        assert!(container(&value).is_err());
        value["NetworkSettings"]["Ports"]["8080/tcp"] = json!([
            {"HostIp": "127.0.0.1", "HostPort": "49152"},
            {"HostIp": "0.0.0.0", "HostPort": "49152"}
        ]);
        assert!(container(&value).is_err());
    }

    #[test]
    fn fixed_binding_survives_stop() {
        let mut value = inspect(false);
        value["Config"]["Labels"]["rustdock.blue_green"] = json!(null);
        value["HostConfig"]["PortBindings"]["8080/tcp"][0]["HostPort"] = json!("9000");
        let found = container(&value).unwrap();
        assert_eq!(found.port, None);
        assert_eq!(found.configured_port, Some(9000));
    }
}
