//! Decide when services sleep and bring them back on demand.
//!
//! Intent is written before every runtime change, so a crash leaves enough
//! information to tell services Hatch put to sleep from services a person
//! stopped. Only the former are ever started again.
use super::config::{self, Health, Mode, Paths, Stored};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::time::Instant;

pub type Fut<'a, T> = Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Status {
    Running,
    Paused,
    Stopped,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Unit {
    pub id: String,
    pub status: Status,
}
pub type Observed = BTreeMap<String, Vec<Unit>>;
pub trait Runtime: Send + Sync + 'static {
    fn observe<'a>(&'a self, project: &'a str) -> Fut<'a, Observed>;
    fn pause<'a>(&'a self, id: &'a str) -> Fut<'a, ()>;
    fn resume<'a>(&'a self, id: &'a str) -> Fut<'a, ()>;
    /// Send the configured stop signal and honor the grace period.
    fn stop<'a>(&'a self, id: &'a str) -> Fut<'a, ()>;
    fn start<'a>(&'a self, id: &'a str) -> Fut<'a, ()>;
    /// One readiness probe. `started` is false after a resume.
    fn ready<'a>(
        &'a self,
        project: &'a str,
        service: &'a str,
        health: Option<&'a Health>,
        started: bool,
    ) -> Fut<'a, bool>;
    /// Direct connections, exec sessions or CPU use outside the proxy.
    fn busy<'a>(&'a self, project: &'a str, service: &'a str, cpu: f64) -> Fut<'a, bool>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Web,
    Database,
    Unknown,
}
const DATABASES: &[&str] = &[
    "postgres",
    "postgis",
    "pgvector",
    "timescale",
    "mysql",
    "mariadb",
    "percona",
    "mongo",
    "redis",
    "valkey",
    "keydb",
    "dragonfly",
    "memcached",
    "elasticsearch",
    "opensearch",
    "rabbitmq",
    "nats",
    "kafka",
    "redpanda",
    "zookeeper",
    "etcd",
    "minio",
    "clickhouse",
    "cassandra",
    "scylla",
    "influxdb",
    "mssql",
    "neo4j",
    "qdrant",
    "weaviate",
    "milvus",
    "couchdb",
    "cockroach",
    "surrealdb",
    "vault",
    "consul",
    "typesense",
    "meilisearch",
];
pub fn kind(image: &str, routed: bool) -> Kind {
    let name = image.split('@').next().unwrap_or(image);
    let name = name.rsplit('/').next().unwrap_or(name).to_ascii_lowercase();
    if DATABASES.iter().any(|d| name.contains(d)) {
        Kind::Database
    } else if routed {
        Kind::Web
    } else {
        Kind::Unknown
    }
}
/// Whether a service may sleep, with the reason shown in the plan.
pub fn eligible(stored: &Stored, service: &str, kind: Kind) -> (bool, &'static str) {
    let rule = stored.config.sleep.services.get(service);
    if rule.is_some_and(|r| r.keep_alive) {
        return (false, "keep_alive is set");
    }
    match (rule.and_then(|r| r.sleep), kind) {
        (Some(true), _) => (true, "enabled in the configuration"),
        (Some(false), _) => (false, "disabled in the configuration"),
        (None, Kind::Web) => (true, "web service with a local domain"),
        (None, Kind::Database) => (false, "database or stateful image"),
        (None, Kind::Unknown) => (false, "worker or unknown service without a domain"),
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Step {
    Pausing,
    Paused,
    Stopping,
    Stopped,
    Waking,
}
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Record {
    pub step: Step,
    pub ids: BTreeSet<String>,
    pub boot: String,
    pub since: u64,
}
#[derive(Debug, Default, Deserialize, Serialize)]
struct Records {
    version: u32,
    services: BTreeMap<String, Record>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Awake,
    /// Put to sleep by Hatch.
    Paused,
    Stopped,
    Changing,
    /// Started by Hatch but not healthy yet.
    Unready,
    /// Stopped or paused by someone else. Hatch leaves it alone.
    Off,
    PausedElsewhere,
}
impl Phase {
    fn ours(self) -> bool {
        matches!(
            self,
            Phase::Paused | Phase::Stopped | Phase::Changing | Phase::Unready
        )
    }
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Denied {
    Off(String),
    PausedElsewhere(String),
    Failed(String),
    Backoff { reason: String, retry: Duration },
}
impl Denied {
    pub fn code(&self) -> &'static str {
        match self {
            Denied::Off(_) => "service_stopped",
            Denied::PausedElsewhere(_) => "service_paused",
            Denied::Failed(_) => "wake_failed",
            Denied::Backoff { .. } => "wake_backoff",
        }
    }
    pub fn retry(&self) -> Option<u64> {
        match self {
            Denied::Failed(_) => Some(2),
            Denied::Backoff { retry, .. } => Some(retry.as_secs().max(1)),
            _ => None,
        }
    }
}
impl std::fmt::Display for Denied {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Denied::Off(s) => write!(
                f,
                "Service {s} is stopped. Hatch did not put it to sleep and will not start it."
            ),
            Denied::PausedElsewhere(s) => {
                write!(f, "Service {s} was paused outside the sleep policy.")
            }
            Denied::Failed(e) => write!(f, "Waking the project failed: {e}"),
            Denied::Backoff { reason, retry } => write!(
                f,
                "Waking failed repeatedly. Next attempt in {} s. Last error: {reason}",
                retry.as_secs().max(1)
            ),
        }
    }
}

struct Slot {
    kind: Kind,
    phase: Phase,
    active: usize,
    last: Instant,
    since: Instant,
    record: Option<Record>,
}
#[derive(Default)]
struct Failures {
    count: u32,
    /// Increases with each failed wake so that waiting requests share the result.
    generation: u64,
    until: Option<Instant>,
    reason: String,
}
impl Failures {
    fn reset(&mut self) {
        *self = Self {
            generation: self.generation,
            ..Default::default()
        };
    }
}
#[derive(Debug, Default)]
pub struct Woken {
    pub woken: Vec<String>,
    /// Service and reason.
    pub failed: BTreeMap<String, String>,
}
struct Live {
    stored: Stored,
    slots: BTreeMap<String, Slot>,
    /// Per requested service. A broken service must not block its neighbors.
    failures: BTreeMap<String, Failures>,
    broken: Option<String>,
    probed: Option<Instant>,
    wakes: u64,
    last_wake_ms: Option<u64>,
}
struct Project {
    name: String,
    /// Held for one runtime transition. At most one wake runs per project.
    op: tokio::sync::Mutex<()>,
    live: Mutex<Live>,
}

/// Counts as activity until dropped. Streams and upgraded connections keep it.
pub struct Lease(Option<(Arc<Project>, String)>);
impl Drop for Lease {
    fn drop(&mut self) {
        if let Some((project, service)) = self.0.take()
            && let Some(slot) = project.live.lock().unwrap().slots.get_mut(&service)
        {
            slot.active = slot.active.saturating_sub(1);
            slot.last = Instant::now();
        }
    }
}

pub struct Engine {
    paths: Paths,
    runtime: Arc<dyn Runtime>,
    boot: String,
    projects: Mutex<BTreeMap<String, Arc<Project>>>,
}
fn unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}
impl Engine {
    pub fn new(paths: Paths, runtime: Arc<dyn Runtime>, boot: String) -> Arc<Self> {
        Arc::new(Self {
            paths,
            runtime,
            boot,
            projects: Mutex::default(),
        })
    }
    fn get(&self, project: &str) -> Option<Arc<Project>> {
        self.projects.lock().unwrap().get(project).cloned()
    }
    fn record_path(&self, project: &str) -> std::path::PathBuf {
        self.paths.sleeping().join(format!("{project}.json"))
    }
    /// Apply settings and the current list of services. Unknown projects without
    /// an enabled policy and without sleeping services are not tracked.
    pub fn sync(&self, name: &str, stored: Stored, services: &BTreeMap<String, Kind>) {
        let (records, broken) = match config::read_json::<Records>(&self.record_path(name)) {
            Ok(v) => (v.unwrap_or_default(), None),
            Err(e) => (Records::default(), Some(format!("{e:#}"))),
        };
        let mut all = self.projects.lock().unwrap();
        if !stored.sleep_enabled && records.services.is_empty() && broken.is_none() {
            // Keep a tracked project while requests or a transition still use it.
            if let Some(p) = all.get(name) {
                p.live.lock().unwrap().stored = stored;
                if Arc::strong_count(p) == 1 {
                    all.remove(name);
                }
            }
            return;
        }
        let project = all.entry(name.to_owned()).or_insert_with(|| {
            Arc::new(Project {
                name: name.to_owned(),
                op: Default::default(),
                live: Mutex::new(Live {
                    stored: stored.clone(),
                    slots: BTreeMap::new(),
                    failures: BTreeMap::new(),
                    broken: broken.clone(),
                    probed: None,
                    wakes: 0,
                    last_wake_ms: None,
                }),
            })
        });
        let mut live = project.live.lock().unwrap();
        live.stored = stored;
        live.broken = broken;
        for (service, kind) in services {
            let slot = live.slots.entry(service.clone()).or_insert_with(|| Slot {
                kind: *kind,
                phase: Phase::Awake,
                active: 0,
                last: Instant::now(),
                since: Instant::now(),
                record: records.services.get(service).cloned(),
            });
            slot.kind = *kind;
        }
        live.slots
            .retain(|name, slot| services.contains_key(name) || slot.active > 0);
    }
    pub fn forget_project(&self, name: &str) {
        self.projects.lock().unwrap().remove(name);
    }
    pub fn tracked(&self) -> Vec<String> {
        self.projects.lock().unwrap().keys().cloned().collect()
    }
    fn persist(&self, project: &Project) -> Result<()> {
        let records = {
            let live = project.live.lock().unwrap();
            ensure!(live.broken.is_none(), "Sleep state is unreadable");
            Records {
                version: 1,
                services: live
                    .slots
                    .iter()
                    .filter_map(|(k, s)| s.record.clone().map(|r| (k.clone(), r)))
                    .collect(),
            }
        };
        config::write_json(&self.record_path(&project.name), &records)
    }
    fn mark(&self, p: &Project, service: &str, step: Option<Step>, units: &[Unit]) -> Result<()> {
        if let Some(slot) = p.live.lock().unwrap().slots.get_mut(service) {
            slot.record = step.map(|step| Record {
                step,
                ids: units.iter().map(|u| u.id.clone()).collect(),
                boot: self.boot.clone(),
                since: unix(),
            });
        }
        self.persist(p)
    }
    fn set(p: &Project, service: &str, phase: Phase) {
        if let Some(slot) = p.live.lock().unwrap().slots.get_mut(service)
            && slot.phase != phase
        {
            slot.phase = phase;
            slot.since = Instant::now();
        }
    }

    /// Compare stored intent with the runtime. Runs under the operation lock.
    fn reconcile(&self, p: &Project, observed: &Observed) -> Result<()> {
        let mut changed = false;
        {
            let mut live = p.live.lock().unwrap();
            for (name, slot) in &mut live.slots {
                let Some(units) = observed.get(name).filter(|u| !u.is_empty()) else {
                    continue;
                };
                let ids = units.iter().map(|u| u.id.clone()).collect::<BTreeSet<_>>();
                // A recreated container is a new decision by the user.
                if slot.record.as_ref().is_some_and(|r| r.ids != ids) {
                    slot.record = None;
                    changed = true;
                }
                let status = combined(units);
                let step = slot.record.as_ref().map(|r| r.step);
                let rebooted = slot.record.as_ref().is_some_and(|r| r.boot != self.boot);
                let phase = match (status, step) {
                    (Status::Running, _) if slot.phase == Phase::Unready => Phase::Unready,
                    (Status::Running, _) => Phase::Awake,
                    (Status::Paused, Some(_)) => Phase::Paused,
                    (Status::Paused, None) => Phase::PausedElsewhere,
                    // Paused tasks cannot survive a reboot.
                    (Status::Stopped, Some(Step::Paused | Step::Pausing)) if !rebooted => {
                        Phase::Off
                    }
                    (Status::Stopped, Some(_)) => Phase::Stopped,
                    (Status::Stopped, None) => Phase::Off,
                };
                if matches!(phase, Phase::Awake | Phase::Off) && slot.record.take().is_some() {
                    changed = true;
                }
                if slot.phase != phase {
                    slot.phase = phase;
                    slot.since = Instant::now();
                    if phase == Phase::Awake {
                        slot.last = Instant::now();
                    }
                }
            }
        }
        if changed { self.persist(p) } else { Ok(()) }
    }

    /// Wait until a service can take a request. Services without a policy pass.
    pub async fn acquire(self: &Arc<Self>, project: &str, service: &str) -> Result<Lease, Denied> {
        let Some(p) = self.get(project) else {
            return Ok(Lease(None));
        };
        let lease = {
            let mut live = p.live.lock().unwrap();
            let Some(slot) = live.slots.get_mut(service) else {
                return Ok(Lease(None));
            };
            slot.active += 1;
            slot.last = Instant::now();
            let phase = slot.phase;
            let wake = needs_wake(&live, service);
            drop(live);
            let lease = Lease(Some((p.clone(), service.to_owned())));
            if !wake {
                return match phase {
                    Phase::Off => Err(Denied::Off(service.into())),
                    Phase::PausedElsewhere => Err(Denied::PausedElsewhere(service.into())),
                    _ => Ok(lease),
                };
            }
            lease
        };
        // Detached, so a client that disconnects does not interrupt the wake.
        let (engine, name) = (self.clone(), service.to_owned());
        let generation = p
            .live
            .lock()
            .unwrap()
            .failures
            .get(service)
            .map_or(0, |f| f.generation);
        tokio::spawn(async move { engine.wake(&p, &name, generation, false).await })
            .await
            .unwrap_or_else(|e| Err(Denied::Failed(e.to_string())))?;
        Ok(lease)
    }

    async fn wake(
        &self,
        p: &Arc<Project>,
        service: &str,
        generation: u64,
        manual: bool,
    ) -> Result<(), Denied> {
        let _op = p.op.lock().await;
        let (stored, wanted) = {
            let mut live = p.live.lock().unwrap();
            if !needs_wake(&live, service) {
                return match live.slots.get(service).map(|s| s.phase) {
                    Some(Phase::Off) => Err(Denied::Off(service.into())),
                    Some(Phase::PausedElsewhere) => Err(Denied::PausedElsewhere(service.into())),
                    _ => Ok(()),
                };
            }
            let failures = live.failures.entry(service.to_owned()).or_default();
            if manual {
                failures.reset();
            } else if failures.generation != generation {
                return Err(Denied::Failed(failures.reason.clone()));
            } else if let Some(until) = failures.until {
                let now = Instant::now();
                if now < until {
                    return Err(Denied::Backoff {
                        reason: failures.reason.clone(),
                        retry: until - now,
                    });
                }
            }
            (live.stored.clone(), live.stored.config.closure(service))
        };
        let begin = Instant::now();
        let result = self.wake_all(p, &stored, wanted).await;
        let mut live = p.live.lock().unwrap();
        match result {
            Ok(()) => {
                live.failures.entry(service.to_owned()).or_default().reset();
                live.wakes += 1;
                live.last_wake_ms = Some(begin.elapsed().as_millis() as u64);
                Ok(())
            }
            Err(e) => {
                let f = live.failures.entry(service.to_owned()).or_default();
                f.count += 1;
                f.generation += 1;
                f.reason = format!("{e:#}");
                let over = f.count.saturating_sub(stored.config.sleep.max_attempts);
                if f.count >= stored.config.sleep.max_attempts {
                    let wait = Duration::from_secs((30u64 << over.min(4)).min(300));
                    f.until = Some(Instant::now() + wait);
                }
                eprintln!("wake {}: {}", p.name, f.reason);
                Err(Denied::Failed(f.reason.clone()))
            }
        }
    }
    async fn wake_all(&self, p: &Project, stored: &Stored, wanted: BTreeSet<String>) -> Result<()> {
        let limit = Duration::from_secs(stored.config.sleep.wake_timeout_seconds);
        let deadline = Instant::now() + limit;
        let observed = tokio::time::timeout_at(deadline, self.runtime.observe(&p.name)).await??;
        self.reconcile(p, &observed)?;
        let levels = stored.config.levels()?;
        let mut order: BTreeMap<usize, Vec<String>> = BTreeMap::new();
        for name in wanted {
            // Services someone stopped by hand stay off, also as dependencies.
            if p.live
                .lock()
                .unwrap()
                .slots
                .get(&name)
                .is_some_and(|s| s.phase.ours())
            {
                order
                    .entry(levels.get(&name).copied().unwrap_or(0))
                    .or_default()
                    .push(name);
            }
        }
        for names in order.into_values() {
            let jobs = names.iter().map(|name| {
                let units = observed.get(name).cloned().unwrap_or_default();
                async move {
                    let result =
                        tokio::time::timeout_at(deadline, self.wake_one(p, stored, name, &units))
                            .await;
                    match result {
                        Ok(Ok(())) => {
                            if let Some(s) = p.live.lock().unwrap().slots.get_mut(name) {
                                s.last = Instant::now();
                            }
                            self.mark(p, name, None, &units)?;
                            Self::set(p, name, Phase::Awake);
                            Ok(())
                        }
                        Ok(Err(e)) => {
                            Self::set(p, name, Phase::Unready);
                            Err(e.context(format!("service {name}")))
                        }
                        Err(_) => {
                            Self::set(p, name, Phase::Unready);
                            Err(anyhow::anyhow!(
                                "service {name} was not ready within {} s",
                                limit.as_secs()
                            ))
                        }
                    }
                }
            });
            for result in join_all(jobs).await {
                result?;
            }
        }
        Ok(())
    }
    async fn wake_one(
        &self,
        p: &Project,
        stored: &Stored,
        name: &str,
        units: &[Unit],
    ) -> Result<()> {
        ensure!(!units.is_empty(), "container is missing");
        Self::set(p, name, Phase::Changing);
        self.mark(p, name, Some(Step::Waking), units)?;
        let mut started = false;
        for unit in units {
            match unit.status {
                Status::Running => {}
                Status::Paused => self.runtime.resume(&unit.id).await?,
                Status::Stopped => {
                    started = true;
                    self.runtime.start(&unit.id).await?;
                }
            }
        }
        let health = stored
            .config
            .sleep
            .services
            .get(name)
            .and_then(|s| s.health.as_ref());
        let begin = Instant::now();
        loop {
            if self
                .runtime
                .ready(&p.name, name, health, started)
                .await
                .unwrap_or(false)
            {
                return Ok(());
            }
            let pause = if begin.elapsed() < Duration::from_secs(2) {
                25
            } else {
                250
            };
            tokio::time::sleep(Duration::from_millis(pause)).await;
        }
    }

    /// One scheduler pass over all projects. Projects do not wait for each other.
    pub async fn tick(self: &Arc<Self>, refresh: bool) {
        let projects = self
            .projects
            .lock()
            .unwrap()
            .values()
            .cloned()
            .collect::<Vec<_>>();
        let jobs = projects.iter().map(|p| async move {
            if refresh && let Ok(_op) = p.op.try_lock() {
                let result = match self.runtime.observe(&p.name).await {
                    Ok(observed) => self.reconcile(p, &observed),
                    Err(e) => Err(e),
                };
                if let Err(e) = result {
                    eprintln!("sync {}: {e:#}", p.name);
                }
            }
            if let Err(e) = self.sleep_due(p).await {
                eprintln!("sleep {}: {e:#}", p.name);
            }
        });
        join_all(jobs).await;
    }
    async fn sleep_due(&self, p: &Project) -> Result<()> {
        let (stored, mut names, probe) = {
            let mut live = p.live.lock().unwrap();
            if !live.stored.sleep_enabled
                || live.broken.is_some()
                || live.stored.hold_until > unix()
            {
                return Ok(());
            }
            let every = Duration::from_secs(live.stored.config.sleep.idle_seconds) / 2;
            let probe = live
                .probed
                .is_none_or(|t| t.elapsed() >= every.min(Duration::from_secs(5)));
            if probe {
                live.probed = Some(Instant::now());
            }
            (
                live.stored.clone(),
                live.slots.keys().cloned().collect::<Vec<_>>(),
                probe,
            )
        };
        let rules = &stored.config.sleep;
        let levels = stored.config.levels()?;
        // Dependents go first so that nothing loses a service it still uses.
        names.sort_by_key(|n| std::cmp::Reverse(levels.get(n).copied().unwrap_or(0)));
        for name in names {
            let idle = Duration::from_secs(rules.idle_seconds);
            let Some(mut action) = due(&p.live.lock().unwrap(), &name, idle) else {
                continue;
            };
            if matches!(action, Due::Later | Due::Sleep) && (probe || action == Due::Sleep) {
                let busy = self
                    .runtime
                    .busy(&p.name, &name, rules.busy_cpu_percent)
                    .await
                    // Without a reading assume that the service is in use.
                    .unwrap_or(true);
                if busy {
                    if let Some(s) = p.live.lock().unwrap().slots.get_mut(&name) {
                        s.last = Instant::now();
                    }
                    action = Due::Later;
                }
            }
            if action == Due::Later {
                continue;
            }
            let Ok(_op) = p.op.try_lock() else {
                return Ok(());
            };
            let observed = self.runtime.observe(&p.name).await?;
            self.reconcile(p, &observed)?;
            let units = observed.get(&name).cloned().unwrap_or_default();
            // A request may have arrived since the first check. From here on new
            // requests see Changing and wait for the operation lock.
            {
                let mut live = p.live.lock().unwrap();
                if units.is_empty() || due(&live, &name, idle) != Some(action) {
                    continue;
                }
                live.slots.get_mut(&name).unwrap().phase = Phase::Changing;
            }
            let stop = action == Due::Deepen || rules.mode == Mode::Stop;
            if let Err(e) = self.put_to_sleep(p, &name, &units, stop).await {
                // Learn the real state before anything else happens.
                let observed = self.runtime.observe(&p.name).await?;
                self.reconcile(p, &observed)?;
                if let Some(s) = p.live.lock().unwrap().slots.get_mut(&name) {
                    s.last = Instant::now();
                }
                return Err(e.context(format!("service {name}")));
            }
        }
        Ok(())
    }
    async fn put_to_sleep(
        &self,
        p: &Project,
        name: &str,
        units: &[Unit],
        stop: bool,
    ) -> Result<()> {
        let (begin, end, phase) = if stop {
            (Step::Stopping, Step::Stopped, Phase::Stopped)
        } else {
            (Step::Pausing, Step::Paused, Phase::Paused)
        };
        self.mark(p, name, Some(begin), units)?;
        for unit in units {
            match (stop, unit.status) {
                (true, Status::Paused) => {
                    // A frozen process cannot handle its stop signal.
                    self.runtime.resume(&unit.id).await?;
                    self.runtime.stop(&unit.id).await?;
                }
                (true, Status::Running) => self.runtime.stop(&unit.id).await?,
                (false, Status::Running) => self.runtime.pause(&unit.id).await?,
                _ => {}
            }
        }
        self.mark(p, name, Some(end), units)?;
        Self::set(p, name, phase);
        eprintln!(
            "{} {}/{name}",
            if stop { "stopped" } else { "paused" },
            p.name
        );
        Ok(())
    }

    /// Wake everything Hatch put to sleep. One failure does not keep the other
    /// services asleep.
    pub async fn wake_project(self: &Arc<Self>, name: &str) -> Result<Woken> {
        let mut result = Woken::default();
        let Some(p) = self.get(name) else {
            return Ok(result);
        };
        {
            let _op = p.op.lock().await;
            let observed = self.runtime.observe(name).await?;
            self.reconcile(&p, &observed)?;
        }
        let names = {
            let live = p.live.lock().unwrap();
            live.slots
                .iter()
                .filter(|(_, s)| s.phase.ours())
                .map(|(n, _)| n.clone())
                .collect::<Vec<_>>()
        };
        for service in names {
            let (engine, project, target) = (self.clone(), p.clone(), service.clone());
            match tokio::spawn(async move { engine.wake(&project, &target, 0, true).await }).await?
            {
                Ok(()) => result.woken.push(service),
                Err(e) => {
                    result.failed.insert(service, e.to_string());
                }
            }
        }
        if !result.failed.is_empty() {
            // A service that runs without passing its check is no longer asleep.
            let _op = p.op.lock().await;
            let observed = self.runtime.observe(name).await?;
            self.reconcile(&p, &observed)?;
            for service in result.failed.keys() {
                if let Some(units) = observed.get(service)
                    && !units.is_empty()
                    && combined(units) == Status::Running
                {
                    self.mark(&p, service, None, units)?;
                }
            }
        }
        Ok(result)
    }
    /// A person stops the project. Traffic must not bring it back.
    pub async fn release(&self, name: &str) -> Result<()> {
        let Some(p) = self.get(name) else {
            return Ok(());
        };
        let _op = p.op.lock().await;
        {
            let mut live = p.live.lock().unwrap();
            // Covers the time until the caller has stopped the containers.
            live.stored.hold_until = live.stored.hold_until.max(unix() + 120);
            for slot in live.slots.values_mut() {
                slot.record = None;
                slot.phase = match slot.phase {
                    Phase::Paused | Phase::PausedElsewhere => Phase::PausedElsewhere,
                    Phase::Awake | Phase::Unready => Phase::Awake,
                    _ => Phase::Off,
                };
            }
        }
        self.persist(&p)
    }
    /// Wait for running transitions, for example before the process exits.
    pub async fn settle(&self, limit: Duration) {
        let projects = self
            .projects
            .lock()
            .unwrap()
            .values()
            .cloned()
            .collect::<Vec<_>>();
        let _ = tokio::time::timeout(limit, async {
            for p in &projects {
                std::mem::forget(p.op.lock().await);
            }
        })
        .await;
    }
    pub fn sleeping(&self, project: &str, service: &str) -> Option<Phase> {
        let p = self.get(project)?;
        let live = p.live.lock().unwrap();
        live.slots
            .get(service)
            .map(|s| s.phase)
            .filter(|p| matches!(p, Phase::Paused | Phase::Stopped))
    }
    pub fn status(&self) -> Value {
        let projects = self
            .projects
            .lock()
            .unwrap()
            .values()
            .cloned()
            .collect::<Vec<_>>();
        let rows = projects.iter().map(|p| {
            let live = p.live.lock().unwrap();
            let services = live.slots.iter().map(|(name, s)| {
                let (sleeps, reason) = eligible(&live.stored, name, s.kind);
                (name.clone(), json!({"state":s.phase,"kind":s.kind,"active":s.active,"sleeps":sleeps,"reason":reason,"failures":live.failures.get(name).map_or(0, |f| f.count),"idle_seconds":s.last.elapsed().as_secs(),"state_seconds":s.since.elapsed().as_secs()}))
            }).collect::<serde_json::Map<_, _>>();
            json!({"project":p.name,"enabled":live.stored.sleep_enabled,"hold_until":live.stored.hold_until,"error":live.broken,"wakes":live.wakes,"last_wake_ms":live.last_wake_ms,"last_error":live.failures.values().filter(|f| f.count > 0).map(|f| f.reason.as_str()).next(),"services":services})
        }).collect::<Vec<_>>();
        json!(rows)
    }
}
fn combined(units: &[Unit]) -> Status {
    if units.iter().all(|u| u.status == Status::Running) {
        Status::Running
    } else if units.iter().any(|u| u.status == Status::Stopped) {
        Status::Stopped
    } else {
        Status::Paused
    }
}
fn needs_wake(live: &Live, service: &str) -> bool {
    live.slots
        .get(service)
        .is_some_and(|s| s.phase.ours() || s.phase == Phase::Awake)
        && live
            .stored
            .config
            .closure(service)
            .iter()
            .any(|n| live.slots.get(n).is_some_and(|s| s.phase.ours()))
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Due {
    /// Eligible but recently used.
    Later,
    Sleep,
    /// Paused long enough to be stopped.
    Deepen,
}
fn due(live: &Live, name: &str, idle: Duration) -> Option<Due> {
    let slot = live.slots.get(name)?;
    if !eligible(&live.stored, name, slot.kind).0 || slot.active > 0 {
        return None;
    }
    if slot.phase == Phase::Paused {
        let after = Duration::from_secs(live.stored.config.sleep.stop_after_seconds?);
        return (slot.since.elapsed() >= after).then_some(Due::Deepen);
    }
    if slot.phase != Phase::Awake {
        return None;
    }
    // A dependency stays up while any dependent may still use it.
    let needed = live.slots.iter().any(|(other, s)| {
        other != name
            && matches!(s.phase, Phase::Awake | Phase::Changing | Phase::Unready)
            && live.stored.config.closure(other).contains(name)
    });
    if needed {
        return None;
    }
    Some(if slot.last.elapsed() >= idle {
        Due::Sleep
    } else {
        Due::Later
    })
}
/// Poll all futures concurrently on the current task.
pub async fn join_all<F: Future>(jobs: impl IntoIterator<Item = F>) -> Vec<F::Output> {
    let mut jobs = jobs
        .into_iter()
        .map(|f| (Box::pin(f), None))
        .collect::<Vec<_>>();
    std::future::poll_fn(|cx| {
        let mut waiting = false;
        for (job, out) in &mut jobs {
            if out.is_none() {
                match job.as_mut().poll(cx) {
                    std::task::Poll::Ready(v) => *out = Some(v),
                    std::task::Poll::Pending => waiting = true,
                }
            }
        }
        if waiting {
            std::task::Poll::Pending
        } else {
            std::task::Poll::Ready(())
        }
    })
    .await;
    jobs.into_iter().filter_map(|(_, out)| out).collect()
}

#[cfg(test)]
#[path = "policy_tests.rs"]
mod tests;
