use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Target {
    pub(super) name: String,
    pub(super) id: String,
    pub(super) port: u16,
    pub(super) path: String,
    pub(super) timeout: Duration,
    pub(super) interval: Duration,
}

pub(super) struct Reading {
    pub(super) status: &'static str,
    pub(super) age: Duration,
}

#[derive(Clone)]
pub(super) struct Monitor {
    owner: Arc<Owner>,
}

struct Owner(Arc<Shared>);

impl Drop for Owner {
    fn drop(&mut self) { self.0.stop(); }
}

pub(super) struct PauseGuard {
    shared: Arc<Shared>,
    name: String,
}

struct Shared {
    state: Mutex<State>,
    wake: Condvar,
}

impl Shared {
    fn stop(&self) {
        let mut state = self.state.lock().unwrap();
        state.stopped = true;
        state.targets.clear();
        state.completed.clear();
        self.wake.notify_all();
    }
}

struct State {
    stopped: bool,
    refresh: bool,
    // A resolver result started before a mutation cannot authorize a reading.
    revision: u64,
    pending_discovery: bool,
    retry_at: Option<Instant>,
    targets: BTreeMap<String, Entry>,
    paused: BTreeMap<String, usize>,
    in_flight: BTreeMap<String, u64>,
    next_generation: u64,
    completed: VecDeque<Completion>,
}

struct Entry {
    target: Target,
    generation: u64,
    due: Option<Instant>,
    reading: Option<(bool, Instant)>,
}

struct Completion {
    target: Target,
    generation: u64,
    healthy: bool,
    at: Instant,
}

impl Monitor {
    pub(super) fn new(initial_refresh: bool, resolve: fn() -> Result<Vec<Target>, String>) -> Self {
        Self::with_probe(initial_refresh, resolve, |target| {
            rustdock_watch::probe(target.port, &target.path, target.timeout.min(Duration::from_secs(5)))
        })
    }

    fn with_probe<R, P>(initial_refresh: bool, resolve: R, probe: P) -> Self
    where
        R: Fn() -> Result<Vec<Target>, String> + Send + 'static,
        P: Fn(&Target) -> bool + Send + Sync + 'static,
    {
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                stopped: false,
                refresh: initial_refresh,
                revision: 0,
                pending_discovery: initial_refresh,
                retry_at: None,
                targets: BTreeMap::new(),
                paused: BTreeMap::new(),
                in_flight: BTreeMap::new(),
                next_generation: 0,
                completed: VecDeque::new(),
            }),
            wake: Condvar::new(),
        });
        let coordinator = Arc::clone(&shared);
        thread::spawn(move || coordinate(coordinator, resolve, Arc::new(probe)));
        Self { owner: Arc::new(Owner(shared)) }
    }

    #[cfg(test)]
    fn refresh(&self) {
        let shared = &self.owner.0;
        let mut state = shared.state.lock().unwrap();
        if !state.stopped {
            state.revision = state.revision.wrapping_add(1);
            state.refresh = true;
            state.pending_discovery = true;
            state.retry_at = None;
            shared.wake.notify_one();
        }
    }

    pub(super) fn pause(&self, name: &str) -> PauseGuard {
        let shared = &self.owner.0;
        let mut state = shared.state.lock().unwrap();
        *state.paused.entry(name.to_owned()).or_default() += 1;
        state.next_generation = state.next_generation.wrapping_add(1);
        let generation = state.next_generation;
        if let Some(entry) = state.targets.get_mut(name) {
            entry.generation = generation;
            entry.reading = None;
        }
        // Invalidate a resolve already underway even when this app was not in its last snapshot.
        state.revision = state.revision.wrapping_add(1);
        if !state.stopped && (state.targets.contains_key(name) || state.in_flight.contains_key(name) || state.pending_discovery) {
            state.refresh = true;
            state.retry_at = None;
            shared.wake.notify_one();
        }
        PauseGuard { shared: Arc::clone(shared), name: name.to_owned() }
    }

    pub(super) fn reading(&self, name: &str, id: &str, port: u16) -> Option<Reading> {
        let state = self.owner.0.state.lock().unwrap();
        if state.stopped || state.paused.contains_key(name) {
            return None;
        }
        let entry = state.targets.get(name)?;
        if entry.target.id != id || entry.target.port != port {
            return None;
        }
        let (healthy, at) = entry.reading?;
        Some(Reading { status: if healthy { "healthy" } else { "unhealthy" }, age: at.elapsed() })
    }

    pub(super) fn shutdown(&self) {
        self.owner.0.stop();
    }
}

impl Drop for PauseGuard {
    fn drop(&mut self) {
        let mut state = self.shared.state.lock().unwrap();
        if let Some(count) = state.paused.get_mut(&self.name) {
            *count -= 1;
            if *count == 0 {
                state.paused.remove(&self.name);
                state.revision = state.revision.wrapping_add(1);
                if !state.stopped {
                    state.pending_discovery = true;
                    state.refresh = true;
                    state.retry_at = None;
                    self.shared.wake.notify_one();
                }
            }
        }
    }
}

fn coordinate<R, P>(shared: Arc<Shared>, resolve: R, probe: Arc<P>)
where
    R: Fn() -> Result<Vec<Target>, String>,
    P: Fn(&Target) -> bool + Send + Sync + 'static,
{
    let mut state = shared.state.lock().unwrap();
    loop {
        if state.stopped {
            return;
        }
        let now = Instant::now();
        if state.refresh || !state.completed.is_empty() || state.retry_at.is_some_and(|at| at <= now) {
            state.refresh = false;
            state.retry_at = None;
            let revision = state.revision;
            let completed: Vec<_> = state.completed.drain(..).collect();
            drop(state);
            let snapshot = resolve();
            state = shared.state.lock().unwrap();
            if state.stopped {
                return;
            }
            if revision != state.revision {
                // Completion still needs a fresh resolve after the mutation.
                state.completed.extend(completed);
                state.refresh = true;
                continue;
            }
            match snapshot {
                Ok(targets) => {
                    state.pending_discovery = false;
                    let mut old = std::mem::take(&mut state.targets);
                    for target in targets {
                        let name = target.name.clone();
                        let entry = match old.remove(&name) {
                            Some(entry) if entry.target == target => entry,
                            _ => {
                                state.next_generation = state.next_generation.wrapping_add(1);
                                Entry { target, generation: state.next_generation, due: Some(Instant::now()), reading: None }
                            }
                        };
                        state.targets.insert(name, entry);
                    }
                    for completion in completed {
                        state.in_flight.remove(&completion.target.name);
                        if state.paused.contains_key(&completion.target.name) {
                            continue;
                        }
                        if let Some(entry) = state.targets.get_mut(&completion.target.name) {
                            if entry.generation == completion.generation && entry.target == completion.target {
                                if let Some((previous, _)) = entry.reading {
                                    if previous != completion.healthy {
                                        eprintln!("watch {}: {} -> {}", entry.target.name,
                                            if previous { "healthy" } else { "unhealthy" },
                                            if completion.healthy { "healthy" } else { "unhealthy" });
                                    }
                                }
                                entry.reading = Some((completion.healthy, completion.at));
                                entry.due = completion.at.checked_add(entry.target.interval);
                            }
                        }
                    }
                }
                Err(_) => {
                    for completion in completed {
                        state.in_flight.remove(&completion.target.name);
                    }
                    let mut generation = state.next_generation;
                    for entry in state.targets.values_mut() {
                        entry.reading = None;
                        generation = generation.wrapping_add(1);
                        entry.generation = generation;
                    }
                    state.next_generation = generation;
                    if state.pending_discovery || !state.targets.is_empty() || !state.in_flight.is_empty() {
                        state.retry_at = Some(Instant::now() + Duration::from_secs(1));
                    }
                }
            }
            continue;
        }
        if state.retry_at.is_none() {
            while state.in_flight.len() < 2 {
                let now = Instant::now();
                let candidate = state.targets.iter()
                    .filter(|(name, entry)| entry.due.is_some_and(|due| due <= now) && !state.paused.contains_key(*name) && !state.in_flight.contains_key(*name))
                    .min_by_key(|(_, entry)| entry.due)
                    .map(|(_, entry)| (entry.target.clone(), entry.generation));
                let Some((target, generation)) = candidate else { break };
                state.in_flight.insert(target.name.clone(), generation);
                let worker_shared = Arc::clone(&shared);
                let worker_probe = Arc::clone(&probe);
                thread::spawn(move || {
                    let healthy = worker_probe(&target);
                    let mut state = worker_shared.state.lock().unwrap();
                    if !state.stopped {
                        state.completed.push_back(Completion { target, generation, healthy, at: Instant::now() });
                        worker_shared.wake.notify_one();
                    }
                });
            }
        }
        let deadline = if state.retry_at.is_some() {
            state.retry_at
        } else if state.in_flight.len() < 2 {
            state.targets.iter()
                .filter(|(name, _)| !state.paused.contains_key(*name) && !state.in_flight.contains_key(*name))
                .filter_map(|(_, entry)| entry.due).min()
        } else {
            None
        };
        state = if let Some(deadline) = deadline {
            shared.wake.wait_timeout(state, deadline.saturating_duration_since(Instant::now())).unwrap().0
        } else {
            shared.wake.wait(state).unwrap()
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn target() -> Target {
        Target {
            name: "app".into(), id: "one".into(), port: 1234, path: "/".into(),
            timeout: Duration::from_secs(1), interval: Duration::from_secs(60),
        }
    }

    fn wait_for(mut predicate: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while !predicate() {
            assert!(Instant::now() < deadline, "scheduler did not reach expected state");
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn pause_invalidates_in_flight_and_identity_is_checked() {
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let release_rx = Mutex::new(release_rx);
        let monitor = Monitor::with_probe(true, || Ok(vec![target()]), move |_| {
            started_tx.send(()).unwrap();
            release_rx.lock().unwrap().recv().unwrap()
        });
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let guard = monitor.pause("app");
        release_tx.send(false).unwrap();
        drop(guard);
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(monitor.reading("app", "one", 1234).is_none());
        release_tx.send(true).unwrap();
        wait_for(|| monitor.reading("app", "one", 1234).is_some());
        assert_eq!(monitor.reading("app", "one", 1234).unwrap().status, "healthy");
        assert!(monitor.reading("app", "other", 1234).is_none());
        assert!(monitor.reading("app", "one", 1235).is_none());
        monitor.shutdown();
    }

    #[test]
    fn idle_pause_resume_discovers_and_resolver_failure_clears_reading() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let fail = Arc::new(AtomicBool::new(false));
        let resolver_fail = Arc::clone(&fail);
        let monitor = Monitor::with_probe(false, move || {
            if resolver_fail.load(Ordering::SeqCst) { Err("unavailable".into()) }
            else { Ok(vec![target()]) }
        }, |_| true);
        assert!(monitor.reading("app", "one", 1234).is_none());
        drop(monitor.pause("app"));
        wait_for(|| monitor.reading("app", "one", 1234).is_some());
        fail.store(true, Ordering::SeqCst);
        monitor.refresh();
        wait_for(|| monitor.reading("app", "one", 1234).is_none());
        monitor.shutdown();
    }

    #[test]
    fn slow_probes_are_bounded_and_do_not_block_shutdown() {
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Mutex::new(release_rx);
        let monitor = Monitor::with_probe(true, || Ok(["one", "two", "three"].map(|name| {
            Target { name: name.into(), id: name.into(), ..target() }
        }).to_vec()), move |target| {
            started_tx.send(target.name.clone()).unwrap();
            let _ = release_rx.lock().unwrap().recv();
            true
        });
        let first = started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let second = started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_ne!(first, second);
        assert_eq!(started_rx.recv_timeout(Duration::from_millis(50)), Err(mpsc::RecvTimeoutError::Timeout));
        let (stopped_tx, stopped_rx) = mpsc::channel();
        let stopping = monitor.clone();
        thread::spawn(move || {
            stopping.shutdown();
            let _ = stopped_tx.send(());
        });
        stopped_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        drop(release_tx);
        assert!(monitor.reading(&first, &first, 1234).is_none());
        assert_eq!(started_rx.recv_timeout(Duration::from_secs(1)), Err(mpsc::RecvTimeoutError::Disconnected));
    }
}
