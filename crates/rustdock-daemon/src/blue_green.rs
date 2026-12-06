use std::collections::BTreeMap;
use std::os::fd::RawFd;

use rustdock_config::Deployment;
use rustdock_deploy::blue_green as docker;
use docker::{Container, Slot};
use rustdock_route::Router;

use crate::state::{Cutover, CutoverPhase, Route, State};
use crate::{Starting, StartingGuard, shutdown_requested, wait_for_probe};

type Result<T, E = String> = std::result::Result<T, E>;

fn lookup(name: &str, slot: Slot) -> Result<Option<Container>> {
    docker::slot(name, slot).map_err(|e| e.to_string())
}

fn id(container: &Option<Container>) -> Option<&str> {
    container.as_ref().map(|c| c.id.as_str())
}

fn route(router: &Router, name: &str) -> Result<Option<Route>> {
    router.verified_route(name).map(|route| route.map(|(domain, port)| Route { domain, port }))
        .map_err(|e| e.to_string())
}

fn source_matches(source: &Option<Container>, before: &Option<Route>) -> bool {
    match (source, before) {
        (Some(container), Some(route)) => container.running && container.port == Some(route.port),
        (None, None) => true,
        _ => false,
    }
}

fn check_slots(name: &str) -> Result<()> {
    for slot in [Slot::Swap, Slot::Old] {
        if lookup(name, slot)?.is_some() {
            return Err("unfinished container transaction; inspect Docker slots before deploying".into());
        }
    }
    Ok(())
}

pub(super) fn deploy(
    spec: &Deployment,
    environment: &BTreeMap<String, String>,
    state: &mut State,
    router: &mut Router,
    io: (RawFd, &Starting, &mut dyn FnMut(&str)),
    monitor: &crate::watch::Monitor,
) -> Result<String> {
    let (signal, starting, progress) = io;
    let name = &spec.name;
    let domain = spec.route.as_deref().ok_or("blue-green requires a route")?;
    let before = route(router, name)?;
    let source = lookup(name, Slot::Active)?;
    let backup = lookup(name, Slot::Previous)?;
    if !source_matches(&source, &before) || before.as_ref().is_some_and(|r| r.domain != domain) {
        return Err("blue-green requires an existing active container to be running on its verified Caddy route with the same domain".into());
    }
    if source.as_ref().is_some_and(|c| c.volumes) {
        return Err("blue-green cannot overlap an active container with a Docker volume".into());
    }
    if backup.as_ref().is_some_and(|c| c.running || source.is_none()) {
        return Err("unexpected previous container state; inspect containers before deploying".into());
    }
    check_slots(name)?;
    router.preflight(name, Some(domain), spec.port).map_err(|e| e.to_string())?;
    if let Some(candidate) = lookup(name, Slot::Candidate)? {
        if candidate.running { return Err("candidate is already running; inspect containers before deploying".into()); }
        docker::remove(name, Slot::Candidate, &candidate.id).map_err(|e| e.to_string())?;
    }
    let tx = Cutover {
        phase: CutoverPhase::Preparing,
        rollback: false,
        source_id: source.map(|c| c.id),
        backup_id: backup.map(|c| c.id),
        target_id: None,
        before,
        after: None,
    };
    if spec.watch_interval_ms.is_some() {
        state.apps.entry(name.to_owned()).or_default().watch_known = true;
    }
    begin(state, name, tx)?;
    let _activity = StartingGuard::candidate(starting, name);
    let candidate = match docker::stage(spec, environment, progress) {
        Ok(candidate) => candidate,
        Err(e) => {
            // The candidate slot was empty when this transaction began.
            state.apps.get_mut(name).unwrap().cutover.as_mut().unwrap().target_id = lookup(name, Slot::Candidate)?.map(|c| c.id);
            save(state)?;
            return abort(state, router, name, format!("starting candidate: {e}"));
        }
    };
    switch(state, router, name, domain, candidate, signal, progress, monitor)?;
    Ok(format!("Deployed {name} using blue-green"))
}

/// Try a traffic-preserving rollback when both containers can run concurrently.
/// The caller uses the existing replace rollback if this returns false.
pub(super) fn rollback(
    name: &str,
    state: &mut State,
    router: &mut Router,
    io: (RawFd, &Starting, &mut dyn FnMut(&str)),
    monitor: &crate::watch::Monitor,
) -> Result<bool> {
    let (signal, starting, progress) = io;
    let before = route(router, name)?;
    let source = lookup(name, Slot::Active)?;
    let backup = lookup(name, Slot::Previous)?;
    let Some((source, backup, before, previous)) = source.as_ref().zip(backup.as_ref())
        .zip(before.as_ref()).zip(state.apps.get(name).and_then(|app| app.previous.as_ref()))
        .map(|(((a, b), c), d)| (a, b, c, d)) else { return Ok(false); };
    if !source.running || source.port != Some(before.port) || backup.running
        || source.volumes || backup.volumes || before.domain != previous.domain
        || backup.configured_port.is_some_and(|p| Some(p) == source.port)
    {
        return Ok(false);
    }
    check_slots(name)?;
    let domain = previous.domain.clone();
    router.preflight(name, Some(&domain), before.port).map_err(|e| e.to_string())?;
    if shutdown_requested(signal) { return Err("daemon shutdown requested before rollback".into()); }
    begin(state, name, Cutover {
        phase: CutoverPhase::Preparing,
        rollback: true,
        source_id: Some(source.id.clone()),
        backup_id: None,
        target_id: Some(backup.id.clone()),
        before: Some(before.clone()),
        after: None,
    })?;
    let _activity = StartingGuard::candidate(starting, name);
    progress("Starting previous container on a separate port...\n");
    let candidate = match docker::start(name, Slot::Previous, &backup.id) {
        Ok(candidate) => candidate,
        Err(e) => return abort(state, router, name, format!("starting rollback candidate: {e}")),
    };
    switch(state, router, name, &domain, candidate, signal, progress, monitor)?;
    Ok(true)
}

fn begin(state: &mut State, name: &str, tx: Cutover) -> Result<()> {
    state.ensure_clean(name)?;
    state.apps.entry(name.to_owned()).or_default().cutover = Some(tx);
    save(state)
}

fn save(state: &State) -> Result<()> {
    state.save().map_err(|e| format!("saving blue-green journal: {e}"))
}

fn tx<'a>(state: &'a State, name: &str) -> &'a Cutover {
    state.apps[name].cutover.as_ref().unwrap()
}

fn target_slot(tx: &Cutover) -> Slot {
    if tx.rollback { Slot::Previous } else { Slot::Candidate }
}

fn abort<T>(state: &mut State, router: &Router, name: &str, cause: String) -> Result<T> {
    let candidate_id = tx(state, name).target_id.clone();
    match abandon(state, router, name) {
        Ok(()) => {
            let inspect = candidate_id.map_or_else(String::new, |id| format!("; candidate stopped (inspect with `docker logs {id}`)"));
            Err(format!("{cause}; Caddy route was not switched{inspect}"))
        }
        Err(e) => Err(format!("{cause}; cannot safely abandon cutover: {e}; inspect Caddy, Docker and the deployment journal")),
    }
}

fn abandon(state: &mut State, router: &Router, name: &str) -> Result<()> {
    let tx = tx(state, name);
    if tx.phase == CutoverPhase::Committed || route(router, name)? != tx.before {
        return Err("Caddy route could not be verified as the original route".into());
    }
    if id(&lookup(name, Slot::Active)?) != tx.source_id.as_deref() {
        return Err("active container identity changed".into());
    }
    let slot = target_slot(tx);
    let candidate = lookup(name, slot)?;
    if id(&candidate) != tx.target_id.as_deref() {
        return Err("candidate container identity could not be verified".into());
    }
    if let Some(candidate) = candidate.filter(|c| c.running) {
        docker::stop(name, slot, &candidate.id).map_err(|e| e.to_string())?;
    }
    state.apps.get_mut(name).unwrap().cutover = None;
    save(state)
}

fn switch(state: &mut State, router: &mut Router, name: &str, domain: &str, candidate: Container,
    signal: RawFd, progress: &mut dyn FnMut(&str), monitor: &crate::watch::Monitor) -> Result<()> {
    let slot = target_slot(tx(state, name));
    state.apps.get_mut(name).unwrap().cutover.as_mut().unwrap().target_id = Some(candidate.id.clone());
    save(state)?;
    let Some(port) = candidate.port.filter(|p| tx(state, name).before.as_ref().is_none_or(|r| r.port != *p)) else {
        return abort(state, router, name, "candidate did not acquire a separate loopback port".into());
    };
    let carries_traffic = || -> Result<bool> {
        Ok(lookup(name, slot)?.is_some_and(|c| c.id == candidate.id && c.running && c.port == Some(port)))
    };
    if let Some(check) = &candidate.healthcheck {
        if let Err(e) = wait_for_probe(check, port, signal, progress, &carries_traffic) {
            return abort(state, router, name, e);
        }
    }
    if shutdown_requested(signal) || !carries_traffic()? {
        return abort(state, router, name, "candidate stopped or daemon shutdown requested before cutover".into());
    }
    let _pause = state.apps[name].watch_known.then(|| monitor.pause(name));
    let after = Route { domain: domain.to_owned(), port };
    let pending = state.apps.get_mut(name).unwrap().cutover.as_mut().unwrap();
    pending.after = Some(after.clone());
    pending.phase = CutoverPhase::Switching;
    save(state)?;
    progress("Switching Caddy traffic to the candidate...\n");
    if let Err(e) = router.apply(name, Some(domain), port) {
        return abort(state, router, name, format!("Caddy route update failed: {e}"));
    }
    if route(router, name)? != Some(after) {
        return Err("Caddy cutover could not be verified; both containers preserved".into());
    }
    finish(state, router, name).map_err(|e| format!("Caddy traffic switched; cutover cleanup incomplete: {e}"))
}

fn finish(state: &mut State, router: &Router, name: &str) -> Result<()> {
    let pending = tx(state, name).clone();
    let after = pending.after.as_ref().ok_or("missing target route in cutover journal")?;
    if route(router, name)?.as_ref() != Some(after) {
        return Err("Caddy target route no longer matches journal; both containers preserved".into());
    }
    let target_id = pending.target_id.as_deref().ok_or("missing target container ID in cutover journal")?;
    let source_id = pending.source_id.as_deref();
    let backup_id = pending.backup_id.as_deref();
    let active = lookup(name, Slot::Active)?;
    let candidate = lookup(name, target_slot(&pending))?;
    let previous = lookup(name, Slot::Previous)?;
    let swap = lookup(name, Slot::Swap)?;
    let old = lookup(name, Slot::Old)?;
    let target = if id(&active) == Some(target_id) { active.as_ref() } else { candidate.as_ref() };
    if !target.is_some_and(|c| c.id == target_id && c.running && c.port == Some(after.port)) {
        return Err("container serving the target route could not be verified".into());
    }
    if id(&active).is_some_and(|id| Some(id) != source_id && id != target_id)
        || id(&swap).is_some_and(|id| Some(id) != source_id)
        || id(&previous).is_some_and(|id| Some(id) != source_id && Some(id) != backup_id && !(pending.rollback && id == target_id))
        || id(&old).is_some_and(|id| Some(id) != backup_id)
        || (source_id.is_some() && ![id(&active), id(&swap), id(&previous)].contains(&source_id))
        || (!pending.rollback && id(&candidate).is_some_and(|id| id != target_id))
    {
        return Err("container slots do not match cutover journal".into());
    }
    // Persist the verified routing outcome before removing any old backup.
    if pending.phase != CutoverPhase::Committed {
        let app = state.apps.get_mut(name).unwrap();
        app.active = pending.after.clone();
        app.previous = pending.before.clone();
        app.cutover.as_mut().unwrap().phase = CutoverPhase::Committed;
        save(state)?;
    }
    if let Some(source) = source_id.filter(|source| id(&active) == Some(*source)) {
        docker::rename(name, Slot::Active, Slot::Swap, source).map_err(|e| e.to_string())?;
    }
    if id(&active) != Some(target_id) {
        docker::rename(name, target_slot(&pending), Slot::Active, target_id).map_err(|e| e.to_string())?;
    }
    if let Some(backup) = backup_id.filter(|backup| id(&previous) == Some(*backup)) {
        docker::rename(name, Slot::Previous, Slot::Old, backup).map_err(|e| e.to_string())?;
    }
    if let Some(source) = source_id.filter(|source| id(&previous) != Some(*source)) {
        if route(router, name)?.as_ref() != Some(after) {
            return Err("Caddy route changed during cleanup; previous container preserved".into());
        }
        docker::stop(name, Slot::Swap, source).map_err(|e| e.to_string())?;
        docker::rename(name, Slot::Swap, Slot::Previous, source).map_err(|e| e.to_string())?;
    }
    if let Some(old) = lookup(name, Slot::Old)? {
        if Some(old.id.as_str()) != backup_id { return Err("old backup identity changed".into()); }
        docker::remove(name, Slot::Old, &old.id).map_err(|e| e.to_string())?;
    }
    state.apps.get_mut(name).unwrap().cutover = None;
    save(state)
}

pub(super) fn reconcile(state: &mut State, router: &Router, name: &str) -> Result<()> {
    let pending = tx(state, name);
    let live = route(router, name)?;
    if pending.phase != CutoverPhase::Preparing && pending.after.is_some() && live == pending.after {
        finish(state, router, name)
    } else if pending.phase != CutoverPhase::Committed && live == pending.before {
        abandon(state, router, name)
    } else {
        Err("live route differs from both safe recovery outcomes; no containers changed".into())
    }
}
