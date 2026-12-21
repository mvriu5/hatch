//! Local domains, idle sleep and resource history for Compose projects.
//!
//! One optional process owns the loopback proxy and the sleep policy. It is
//! started explicitly and never touches projects without an enabled policy.
pub mod config;
mod doctor;
pub mod insights;
pub mod names;
mod policy;
mod proxy;
mod runtime;
mod tls;

use crate::{BINPATH, check, nerd, wire};
use anyhow::{Context, Result, bail, ensure};
use config::{Paths, Project, Stored};
use names::{Entry, Table, Target};
use policy::{Engine, Kind, eligible, kind};
use runtime::{Container, Native};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    net::{Ipv4Addr, Ipv6Addr},
    path::Path,
    process::{Command, Stdio},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, UnixListener, UnixStream},
    signal::unix::{SignalKind, signal},
};

pub const HTTP_PORT: u16 = 7080;
const HTTPS_PORT: u16 = 7443;
const UNIT: &str = "hatch-gateway";
const LIMIT: usize = 16 << 20;

pub struct Gateway {
    paths: Paths,
    pub instance: String,
    pub native: Arc<Native>,
    pub engine: Arc<Engine>,
    table: Arc<RwLock<Arc<Table>>>,
    acceptor: RwLock<Option<tokio_rustls::TlsAcceptor>>,
    problems: Mutex<Vec<String>>,
    /// Actual HTTP and HTTPS ports with the preferred ones.
    ports: Mutex<[Option<u16>; 4]>,
    insights: Option<Arc<insights::Collector>>,
    /// Compares the catalog so that unchanged state costs nothing.
    refreshed: AtomicU64,
}
/// Port of a service: explicit, else the lowest published TCP port. Ports that
/// are only declared by the image never become reachable on their own.
fn route_port(stored: &Stored, c: &Container) -> Option<u16> {
    let rule = stored.config.domains.services.get(&c.service);
    if rule.is_some_and(|r| r.disabled) || !stored.config.domains.enabled {
        return None;
    }
    if let Some(port) = rule.and_then(|r| r.port) {
        return Some(port);
    }
    if rule.is_none() && kind(&c.image, true) == Kind::Database {
        return None;
    }
    c.published
        .first()
        .or_else(|| rule.and_then(|_| c.exposed.first()))
        .copied()
}
/// One representative per service. Containers are sorted by name.
fn services(list: &[Container], project: &str) -> BTreeMap<String, Container> {
    let mut out = BTreeMap::new();
    for c in list.iter().filter(|c| c.project == project) {
        out.entry(c.service.clone()).or_insert_with(|| c.clone());
    }
    out
}
impl Gateway {
    fn new(paths: Paths, insights: Option<Arc<insights::Collector>>) -> Result<Arc<Self>> {
        let native = Native::new();
        let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
        Ok(Arc::new(Self {
            engine: Engine::new(paths.clone(), native.clone(), boot.trim().to_owned()),
            instance: fs::read_to_string("/proc/sys/kernel/random/uuid")?
                .trim()
                .to_owned(),
            native,
            paths,
            table: Default::default(),
            acceptor: Default::default(),
            problems: Default::default(),
            ports: Default::default(),
            insights,
            refreshed: AtomicU64::new(0),
        }))
    }
    pub fn table(&self) -> Arc<Table> {
        self.table.read().unwrap().clone()
    }
    pub fn acceptor(&self) -> Option<tokio_rustls::TlsAcceptor> {
        self.acceptor.read().unwrap().clone()
    }
    /// Read settings and containers, then update routes and policies. A broken
    /// project file only affects its own project.
    async fn refresh(&self) -> Result<()> {
        let revision = self.native.revision.load(Ordering::Acquire);
        let list = self.native.containers().await?;
        let mut projects = list
            .iter()
            .map(|c| c.project.clone())
            .collect::<BTreeSet<_>>();
        projects.extend(self.engine.tracked());
        let (mut entries, mut ports, mut problems) = (vec![], BTreeMap::new(), vec![]);
        for project in &projects {
            if config::project_name(project).is_err() {
                continue;
            }
            let stored = match config::load(&self.paths, project) {
                Ok(v) => v,
                Err(e) => {
                    problems.push(format!("{project}: {e:#}"));
                    let mut off = config::Stored::default();
                    off.config.domains.enabled = false;
                    off
                }
            };
            let mut kinds = BTreeMap::new();
            for (service, c) in services(&list, project) {
                let port = route_port(&stored, &c);
                let kind = kind(&c.image, port.is_some());
                kinds.insert(service.clone(), kind);
                let probe = port.or_else(|| {
                    (kind == Kind::Database)
                        .then(|| c.published.first().or(c.exposed.first()).copied())
                        .flatten()
                });
                if let Some(probe) = probe {
                    ports.insert((project.clone(), service.clone()), probe);
                }
                if let Some(port) = port {
                    let aliases = stored
                        .config
                        .domains
                        .services
                        .get(&service)
                        .map(|d| d.aliases.clone())
                        .unwrap_or_default();
                    entries.push(Entry {
                        target: Target {
                            project: project.clone(),
                            service,
                            port,
                        },
                        aliases,
                    });
                }
            }
            if kinds.is_empty() {
                self.engine.forget_project(project);
            } else {
                self.engine.sync(project, stored, &kinds);
            }
        }
        let table = names::build(&entries);
        problems.extend(table.problems.iter().cloned());
        *self.native.ports.lock().unwrap() = ports;
        *self.table.write().unwrap() = Arc::new(table);
        *self.problems.lock().unwrap() = problems;
        self.refreshed.store(revision, Ordering::Release);
        Ok(())
    }
    fn load_tls(&self) {
        let acceptor = tls::exists(&self.paths)
            .then(|| tls::acceptor(&self.paths, self.table.clone()))
            .transpose()
            .unwrap_or_else(|e| {
                eprintln!("https: {e:#}");
                None
            });
        *self.acceptor.write().unwrap() = acceptor;
    }
    fn url(&self, host: &str) -> (Option<String>, Option<String>) {
        let ports = self.ports.lock().unwrap();
        let make = |scheme: &str, port: Option<u16>| port.map(|p| format!("{scheme}://{host}:{p}"));
        (
            make("http", ports[0]),
            make(
                "https",
                ports[1].filter(|_| self.acceptor.read().unwrap().is_some()),
            ),
        )
    }
    fn status(&self) -> Value {
        let domains = self
            .table()
            .hosts
            .iter()
            .map(|(host, t)| {
                let (url, https_url) = self.url(host);
                json!({"host":host,"project":t.project,"service":t.service,"port":t.port,"url":url,"https_url":https_url})
            })
            .collect::<Vec<_>>();
        let ports = *self.ports.lock().unwrap();
        json!({"version":1,"running":true,"instance":self.instance,"http_port":ports[0],"https_port":ports[1],
            "preferred_port":ports[2],"domains":domains,"problems":*self.problems.lock().unwrap(),
            "sleep":self.engine.status(),"insights":{"enabled":self.insights.is_some(),
            "interval_seconds":self.insights.as_ref().map(|c| c.interval.as_secs())}})
    }
    async fn control(self: &Arc<Self>, line: &str) -> Result<Value> {
        let (cmd, arg) = line.split_once(' ').unwrap_or((line, ""));
        match cmd {
            "status" => Ok(self.status()),
            "reload" => {
                self.load_tls();
                self.refresh().await?;
                Ok(json!({"reloaded":true}))
            }
            "wake" => {
                self.refresh().await?;
                let result = self.engine.wake_project(config::project_name(arg)?).await?;
                Ok(json!({"woken":result.woken,"failed":result.failed}))
            }
            "release" => {
                let project = config::project_name(arg)?;
                self.refresh().await?;
                hold(&self.paths, project, 120)?;
                self.refresh().await?;
                self.engine.release(project).await?;
                Ok(json!({"released":project}))
            }
            _ => bail!("Unknown gateway command"),
        }
    }
}
fn unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}
/// Extend the hold of a project that already has settings.
fn hold(paths: &Paths, project: &str, seconds: u64) -> Result<()> {
    let mut stored = config::load(paths, project)?;
    if stored.sleep_enabled {
        stored.hold_until = stored.hold_until.max(unix() + seconds);
        config::save(paths, project, &stored)?;
    }
    Ok(())
}
/// Both loopback families share one port. Without IPv6, IPv4 is enough.
async fn bind(port: u16) -> std::io::Result<Vec<TcpListener>> {
    let v4 = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await?;
    let port = v4.local_addr()?.port();
    match TcpListener::bind((Ipv6Addr::LOCALHOST, port)).await {
        Ok(v6) => Ok(vec![v4, v6]),
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => Err(e),
        Err(_) => Ok(vec![v4]),
    }
}
/// The preferred port, then the next twenty, then any free one.
async fn bind_near(port: u16) -> Result<(Vec<TcpListener>, u16)> {
    for candidate in (port..=port.saturating_add(20)).chain([0, 0, 0]) {
        match bind(candidate).await {
            Ok(list) => {
                let actual = list[0].local_addr()?.port();
                return Ok((list, actual));
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::AddrInUse | std::io::ErrorKind::PermissionDenied
                ) => {}
            Err(e) => return Err(e.into()),
        }
    }
    bail!("No free loopback port")
}
fn lock(paths: &Paths) -> Result<File> {
    paths.prepare()?;
    let file = File::create(paths.lock())?;
    file.try_lock()
        .context("The Hatch gateway is already running")?;
    Ok(file)
}
struct Options {
    http: u16,
    https: u16,
    insights: Option<Duration>,
}
fn options(args: &[String]) -> Result<Options> {
    let mut out = Options {
        http: HTTP_PORT,
        https: HTTPS_PORT,
        insights: Some(Duration::from_secs(10)),
    };
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let mut value = || args.next().with_context(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--port" => out.http = value()?.parse()?,
            "--https-port" => out.https = value()?.parse()?,
            "--no-insights" => out.insights = None,
            "--insights-interval" => {
                let seconds = value()?.parse()?;
                ensure!(
                    (1..=60).contains(&seconds),
                    "The interval must be between 1 and 60 seconds"
                );
                out.insights = Some(Duration::from_secs(seconds));
            }
            _ => bail!(
                "gateway run|start [--port N] [--https-port N] [--no-insights] [--insights-interval SECONDS]"
            ),
        }
    }
    Ok(out)
}
async fn serve(paths: Paths, args: &[String]) -> Result<()> {
    let options = options(args)?;
    let _lock = lock(&paths)?;
    let collector = options
        .insights
        .map(|i| insights::Collector::new(&paths, i));
    let gateway = Gateway::new(paths.clone(), collector.clone())?;
    let mut term = signal(SignalKind::terminate())?;
    let mut ints = signal(SignalKind::interrupt())?;
    // Only a stale socket can be here while this process holds the lock.
    if fs::symlink_metadata(paths.socket()).is_ok() {
        fs::remove_file(paths.socket())?;
    }
    let (http, http_port) = bind_near(options.http).await?;
    let (https, https_port) = bind_near(options.https).await?;
    *gateway.ports.lock().unwrap() = [
        Some(http_port),
        Some(https_port),
        Some(options.http),
        Some(options.https),
    ];
    gateway.load_tls();
    gateway.refresh().await?;
    gateway.engine.tick(true).await;
    for (list, tls, port) in [(http, false, http_port), (https, true, https_port)] {
        for listener in list {
            tokio::spawn(proxy::listen(
                gateway.clone(),
                listener,
                proxy::Origin { tls, port },
            ));
        }
    }
    let events = collector.clone();
    let source = gateway.native.clone();
    tokio::spawn(gateway.native.clone().follow(move |event| {
        if let Some(c) = &events {
            let id = match &event {
                runtime::Event::Started(id) | runtime::Event::Oom(id) => id.clone(),
            };
            c.event(event, source.expected(&id));
        }
    }));
    if let Some(c) = collector.clone() {
        let gateway = gateway.clone();
        tokio::spawn(async move {
            let mut timer = tokio::time::interval(c.interval);
            timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                timer.tick().await;
                if let Err(e) = c.sample(&gateway.native, &gateway.engine).await {
                    eprintln!("insights: {e:#}");
                }
            }
        });
    }
    let (stop, mut stopped) = tokio::sync::mpsc::channel(1);
    let socket = UnixListener::bind(paths.socket())?;
    tokio::spawn(control(gateway.clone(), socket, stop));
    if http_port != options.http {
        println!("Port {} is in use. Using {http_port}.", options.http);
    }
    println!("Gateway ready on http://hatch.localhost:{http_port}");
    let mut timer = tokio::time::interval(Duration::from_secs(1));
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut count = 0u64;
    loop {
        tokio::select! {
            _=term.recv()=>break,
            _=ints.recv()=>break,
            _=stopped.recv()=>break,
            _=timer.tick()=>{}
        }
        count += 1;
        let changed = gateway.native.revision.load(Ordering::Acquire)
            != gateway.refreshed.load(Ordering::Acquire);
        if (changed || count.is_multiple_of(30))
            && let Err(e) = gateway.refresh().await
        {
            eprintln!("refresh: {e:#}");
        }
        // An orderly stop can take its whole grace period. Other projects and
        // the next pass must not wait for it.
        let engine = gateway.engine.clone();
        tokio::spawn(async move { engine.tick(changed || count.is_multiple_of(10)).await });
    }
    let _ = fs::remove_file(paths.socket());
    gateway.engine.settle(Duration::from_secs(45)).await;
    if let Some(c) = collector {
        c.flush(unix(), true)?;
    }
    Ok(())
}
async fn control(gateway: Arc<Gateway>, socket: UnixListener, stop: tokio::sync::mpsc::Sender<()>) {
    while let Ok((mut stream, _)) = socket.accept().await {
        let (gateway, stop) = (gateway.clone(), stop.clone());
        tokio::spawn(async move {
            let (r, mut w) = stream.split();
            let mut reader = tokio::io::BufReader::new(r);
            let mut line = Vec::new();
            let read = tokio::time::timeout(
                Duration::from_secs(5),
                wire::command(&mut reader, &mut line),
            );
            if !matches!(read.await, Ok(Ok(true))) {
                return;
            }
            let line = String::from_utf8_lossy(&line).into_owned();
            let result = if line == "stop" {
                Ok(json!({"stopped":true}))
            } else {
                gateway.control(&line).await
            };
            let value = result.unwrap_or_else(|e| json!({"error":format!("{e:#}")}));
            let _ = wire::reply(&mut w, &value, LIMIT).await;
            if line == "stop" {
                let _ = stop.send(()).await;
            }
        });
    }
}
/// Ask the running gateway. An error means that it is not available.
pub async fn request(paths: &Paths, line: &str) -> Result<Value> {
    let mut stream = UnixStream::connect(paths.socket())
        .await
        .context("The Hatch gateway is not running. Run hatch gateway start.")?;
    stream.write_all(format!("{line}\n").as_bytes()).await?;
    let size = stream.read_u32_le().await? as usize;
    ensure!(size <= LIMIT, "Invalid response");
    let mut data = vec![0; size];
    stream.read_exact(&mut data).await?;
    let value: Value = serde_json::from_slice(&data)?;
    if let Some(e) = value["error"].as_str() {
        bail!("{e}");
    }
    Ok(value)
}
/// Run a command in the gateway or, while it is stopped, in this process.
async fn request_or_local(paths: &Paths, line: &str) -> Result<Value> {
    if UnixStream::connect(paths.socket()).await.is_ok() {
        return request(paths, line).await;
    }
    let _lock = lock(paths)?;
    let gateway = Gateway::new(paths.clone(), None)?;
    gateway.refresh().await?;
    gateway.engine.tick(true).await;
    gateway.control(line).await
}
/// Requests of the JSON protocol. All of them only read.
pub async fn protocol(line: &str) -> Option<Result<Value>> {
    let words = line.split(' ').collect::<Vec<_>>();
    let paths = match Paths::from_env() {
        Ok(v) => v,
        Err(e) => return Some(Err(e)),
    };
    Some(match words.as_slice() {
        ["gateway"] => match UnixStream::connect(paths.socket()).await {
            Ok(_) => request(&paths, "status").await,
            Err(_) => Ok(json!({"version":1,"running":false})),
        },
        ["doctor"] => Ok(doctor::json(&paths).await),
        ["insights", seconds, project @ ..] if project.len() <= 1 => seconds
            .parse()
            .context("insights SECONDS [PROJECT]")
            .and_then(|s| insights::query(&paths, project.first().copied(), s, true)),
        _ => return None,
    })
}

fn compose_file() -> bool {
    [
        "compose.yaml",
        "compose.yml",
        "docker-compose.yaml",
        "docker-compose.yml",
    ]
    .iter()
    .any(|f| Path::new(f).is_file())
}
/// Settings from --config, hatch.json in the current directory or the store.
async fn proposed(paths: &Paths, project: &str, file: Option<&str>) -> Result<Stored> {
    let mut stored = config::load(paths, project);
    let file = file.or_else(|| Path::new("hatch.json").is_file().then_some("hatch.json"));
    if let Some(file) = file {
        let data = fs::read(file).with_context(|| format!("Reading {file}"))?;
        let config = Project::parse(&data).with_context(|| file.to_owned())?;
        let old = stored.unwrap_or_default();
        stored = Ok(Stored { config, ..old });
    }
    let mut stored = stored?;
    if compose_file() {
        let out = nerd()
            .args(["compose", "-p", project, "config"])
            .stderr(Stdio::null())
            .output()?;
        if out.status.success() {
            config::import_dependencies(&mut stored.config, &String::from_utf8(out.stdout)?)?;
        } else {
            eprintln!("Could not read dependencies from the Compose file.");
        }
    }
    Ok(stored)
}
async fn plan(project: &str, stored: &Stored) -> Result<Value> {
    let list = Native::new().containers().await?;
    let found = services(&list, project);
    let entries = found
        .iter()
        .filter_map(|(service, c)| {
            Some(Entry {
                target: Target {
                    project: project.into(),
                    service: service.clone(),
                    port: route_port(stored, c)?,
                },
                aliases: stored
                    .config
                    .domains
                    .services
                    .get(service)
                    .map(|d| d.aliases.clone())
                    .unwrap_or_default(),
            })
        })
        .collect::<Vec<_>>();
    let table = names::build(&entries);
    let mut warnings = table.problems.clone();
    let rules = &stored.config.sleep;
    let kinds = found
        .iter()
        .map(|(s, c)| (s.clone(), kind(&c.image, route_port(stored, c).is_some())))
        .collect::<BTreeMap<_, _>>();
    let rows = found
        .iter()
        .map(|(service, c)| {
            let (mut sleeps, mut reason) = eligible(stored, service, kinds[service]);
            if sleeps && c.host_network {
                (sleeps, reason) = (false, "host networking hides its connections");
            }
            // A dependency of a service that never sleeps is always in use.
            let user = found.keys().find(|o| {
                *o != service && stored.config.closure(o).contains(service) && !eligible(stored, o, kinds[*o]).0
            });
            let reason = match user.filter(|_| sleeps) {
                Some(o) => {
                    sleeps = false;
                    format!("needed by {o}, which stays awake")
                }
                None => reason.to_owned(),
            };
            json!({"service":service,"kind":kinds[service],"action":if !sleeps {"keep"} else if rules.mode==config::Mode::Stop {"stop"} else {"pause"},
                "reason":reason,"domain":table.primary(project, service),"port":route_port(stored, c),
                "depends_on":stored.config.dependencies(service),"stop_timeout_seconds":c.stop_timeout,"published_ports":c.published})
        })
        .collect::<Vec<_>>();
    for name in rules.services.keys().filter(|n| !found.contains_key(*n)) {
        warnings.push(format!("Service {name} has settings but no container."));
    }
    if found.is_empty() {
        warnings.push(format!(
            "Project {project} has no containers in the Hatch namespace."
        ));
    }
    if rows.iter().any(|r| {
        r["action"] != "keep"
            && r["published_ports"]
                .as_array()
                .is_some_and(|p| !p.is_empty())
    }) {
        warnings.push(
            "Published ports bypass the gateway and cannot wake a service. Use the domain.".into(),
        );
    }
    Ok(
        json!({"version":1,"project":project,"enabled":stored.sleep_enabled,"mode":rules.mode,"idle_seconds":rules.idle_seconds,
        "stop_after_seconds":rules.stop_after_seconds,"hold_until":stored.hold_until,"services":rows,"warnings":warnings}),
    )
}
fn print_plan(plan: &Value) {
    println!(
        "{}: sleep is {}, mode {}, idle after {} s{}",
        plan["project"].as_str().unwrap_or_default(),
        if plan["enabled"] == true {
            "enabled"
        } else {
            "disabled"
        },
        plan["mode"].as_str().unwrap_or_default(),
        plan["idle_seconds"],
        plan["stop_after_seconds"]
            .as_u64()
            .map(|s| format!(", stop after {s} s paused"))
            .unwrap_or_default()
    );
    for s in plan["services"].as_array().into_iter().flatten() {
        println!(
            "  {:<6} {:<20} {} ({}){}",
            s["action"].as_str().unwrap_or_default(),
            s["service"].as_str().unwrap_or_default(),
            s["domain"].as_str().unwrap_or("no domain"),
            s["reason"].as_str().unwrap_or_default(),
            s["depends_on"]
                .as_array()
                .filter(|d| !d.is_empty())
                .map(|d| format!(
                    ", needs {}",
                    d.iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(", ")
                ))
                .unwrap_or_default()
        );
    }
    for w in plan["warnings"].as_array().into_iter().flatten() {
        println!("  note: {}", w.as_str().unwrap_or_default());
    }
}
async fn reload(paths: &Paths) -> Result<bool> {
    if UnixStream::connect(paths.socket()).await.is_err() {
        return Ok(false);
    }
    request(paths, "reload").await?;
    Ok(true)
}
/// Returns false when the original Compose command has to run as well.
async fn sleep(paths: &Paths, args: &[&str]) -> Result<bool> {
    let usage = "sleep PROJECT | sleep plan|enable|disable|status PROJECT [--config FILE] [--json] | sleep hold PROJECT SECONDS";
    let (action, rest) = match args {
        [project] => {
            // Traffic must not undo a manual stop.
            let project = config::project_name(project)?;
            if config::stored_projects(paths)?.contains(project) {
                request_or_local(paths, &format!("release {project}")).await?;
            }
            return Ok(false);
        }
        [action, rest @ ..] => (*action, rest),
        _ => bail!("{usage}"),
    };
    let project = config::project_name(rest.first().context(usage)?)?;
    let (mut file, mut json) = (None, false);
    if action == "hold" {
        let seconds = rest.get(1).context(usage)?.parse::<u64>()?;
        ensure!(
            rest.len() == 2 && seconds <= 604_800,
            "Hold a project for up to 604800 seconds"
        );
        let mut stored = config::load(paths, project)?;
        ensure!(stored.sleep_enabled, "Sleep is not enabled for {project}");
        stored.hold_until = if seconds == 0 { 0 } else { unix() + seconds };
        config::save(paths, project, &stored)?;
        reload(paths).await?;
        println!("{project} stays awake for {seconds} s.");
        return Ok(true);
    }
    let mut flags = rest[1..].iter();
    while let Some(flag) = flags.next() {
        match *flag {
            "--config" => file = Some(*flags.next().context(usage)?),
            "--json" => json = true,
            _ => bail!("{usage}"),
        }
    }
    let show = |plan: &Value| {
        if json {
            println!("{plan}");
        } else {
            print_plan(plan);
        }
    };
    match action {
        "plan" => {
            let stored = proposed(paths, project, file).await?;
            show(&plan(project, &stored).await?);
        }
        "enable" => {
            let mut stored = proposed(paths, project, file).await?;
            stored.sleep_enabled = true;
            let plan = plan(project, &stored).await?;
            ensure!(
                plan["services"].as_array().is_some_and(|s| !s.is_empty()),
                "Project {project} has no containers in the Hatch namespace"
            );
            paths.prepare()?;
            config::save(paths, project, &stored)?;
            show(&plan);
            if !reload(paths).await? {
                eprintln!("The policy starts with the gateway. Run hatch gateway start.");
            }
        }
        "disable" => {
            let mut stored = config::load(paths, project)?;
            if stored.sleep_enabled {
                stored.sleep_enabled = false;
                stored.hold_until = 0;
                config::save(paths, project, &stored)?;
            }
            // Nothing could wake these services later.
            let woken = request_or_local(paths, &format!("wake {project}")).await?;
            reload(paths).await?;
            println!("Sleep is disabled for {project}. Woken: {}", woken["woken"]);
            // The policy is off either way, so this is not a failure of the command.
            for (service, reason) in woken["failed"].as_object().into_iter().flatten() {
                eprintln!("warning: {service} is not ready: {reason}");
            }
        }
        "status" => {
            let status = request(paths, "status").await?;
            let row = status["sleep"]
                .as_array()
                .and_then(|l| l.iter().find(|p| p["project"] == project))
                .with_context(|| format!("Sleep is not enabled for {project}"))?;
            if json {
                println!("{row}");
            } else {
                for (name, s) in row["services"].as_object().into_iter().flatten() {
                    println!(
                        "{name}: {} for {} s, {} active, idle {} s, {}",
                        s["state"].as_str().unwrap_or_default(),
                        s["state_seconds"],
                        s["active"],
                        s["idle_seconds"],
                        s["reason"].as_str().unwrap_or_default()
                    );
                }
                if let Some(e) = row["last_error"].as_str().or(row["error"].as_str()) {
                    println!("last error: {e}");
                }
            }
        }
        _ => bail!("{usage}"),
    }
    Ok(true)
}
async fn wake(paths: &Paths, project: &str) -> Result<bool> {
    let project = config::project_name(project)?;
    if !paths.sleeping().join(format!("{project}.json")).exists() {
        return Ok(false);
    }
    let result = request_or_local(paths, &format!("wake {project}")).await?;
    let woken = result["woken"].as_array().is_some_and(|w| !w.is_empty());
    if woken {
        println!("Woken: {}", result["woken"]);
    }
    if let Some(failed) = result["failed"].as_object().filter(|f| !f.is_empty()) {
        let reasons = failed
            .iter()
            .map(|(s, r)| format!("{s}: {}", r.as_str().unwrap_or_default()))
            .collect::<Vec<_>>();
        bail!("Some services are not ready. {}", reasons.join("; "));
    }
    Ok(woken)
}
async fn domains(paths: &Paths, args: &[&str]) -> Result<()> {
    match args {
        [] | ["list"] | ["list", "--json"] => {
            let status = request(paths, "status").await?;
            if args.contains(&"--json") {
                println!(
                    "{}",
                    json!({"version":1,"domains":status["domains"],"problems":status["problems"]})
                );
                return Ok(());
            }
            for d in status["domains"].as_array().into_iter().flatten() {
                println!(
                    "{}  {}/{} port {}",
                    d["https_url"]
                        .as_str()
                        .or(d["url"].as_str())
                        .unwrap_or_default(),
                    d["project"].as_str().unwrap_or_default(),
                    d["service"].as_str().unwrap_or_default(),
                    d["port"]
                );
            }
            for p in status["problems"].as_array().into_iter().flatten() {
                println!("problem: {}", p.as_str().unwrap_or_default());
            }
        }
        ["apply", project, rest @ ..] => {
            let file = match rest {
                [] => None,
                ["--config", file] => Some(*file),
                _ => bail!("domains apply PROJECT [--config FILE]"),
            };
            let project = config::project_name(project)?;
            let stored = proposed(paths, project, file).await?;
            paths.prepare()?;
            config::save(paths, project, &stored)?;
            print_plan(&plan(project, &stored).await?);
            reload(paths).await?;
        }
        _ => bail!("domains list [--json] | domains apply PROJECT [--config FILE]"),
    }
    Ok(())
}
const TRUST: &str = "/usr/local/share/ca-certificates/hatch-local.crt";
fn record(paths: &Paths, action: &str) -> Result<()> {
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    let mut log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(paths.tls().join("trust.log"))?;
    writeln!(log, "{} {action}", crate::logger::timestamp()?)?;
    Ok(())
}
async fn https(paths: &Paths, args: &[&str]) -> Result<()> {
    match args {
        ["init"] | ["rotate"] => {
            if args == ["rotate"] {
                ensure!(tls::exists(paths), "Run hatch https init first");
            }
            let info = tls::create(paths, args == ["rotate"])?;
            record(paths, &format!("{} {}", args[0], info.sha256))?;
            println!("Created {} (SHA-256 {}).", info.name, info.sha256);
            println!("No trust store was changed. Preview the next step with hatch https trust.");
            reload(paths).await?;
        }
        ["status"] | ["status", "--json"] => {
            let value = match tls::load(paths) {
                Ok(a) => {
                    json!({"version":1,"enabled":true,"name":a.info.name,"serial":a.info.serial,"sha256":a.info.sha256,
                    "not_after":a.info.not_after,"trusted_in_wsl":fs::read(TRUST).ok().is_some_and(|t| fs::read(tls::certificate(paths)).is_ok_and(|c| c==t))})
                }
                Err(e) => json!({"version":1,"enabled":false,"reason":format!("{e:#}")}),
            };
            println!("{value}");
        }
        ["export"] => print!(
            "{}",
            fs::read_to_string(tls::certificate(paths)).context("Run hatch https init first")?
        ),
        ["trust"] | ["trust", "--yes"] => {
            let cert = fs::read(tls::certificate(paths)).context("Run hatch https init first")?;
            println!(
                "Trust in WSL: copy the certificate to {TRUST} and run update-ca-certificates."
            );
            if args.len() == 1 {
                println!("Nothing was changed. Repeat with --yes to apply this.");
                return Ok(());
            }
            config::write_atomic(Path::new(TRUST), &cert)?;
            fs::set_permissions(TRUST, std::os::unix::fs::PermissionsExt::from_mode(0o644))?;
            record(paths, "trust wsl")?;
            check(&mut Command::new("/usr/sbin/update-ca-certificates"))?;
        }
        ["untrust"] | ["untrust", "--yes"] => {
            println!("Remove trust in WSL: delete {TRUST} and run update-ca-certificates --fresh.");
            if args.len() == 1 {
                println!("Nothing was changed. Repeat with --yes to apply this.");
                return Ok(());
            }
            if Path::new(TRUST).exists() {
                fs::remove_file(TRUST)?;
            }
            record(paths, "untrust wsl")?;
            check(Command::new("/usr/sbin/update-ca-certificates").arg("--fresh"))?;
        }
        ["trusted-windows", serial] | ["untrusted-windows", serial] => {
            // Called by hatch.exe after the Windows store changed.
            ensure!(
                serial.len() == 32 && serial.bytes().all(|b| b.is_ascii_hexdigit()),
                "Invalid serial number"
            );
            record(paths, &args.join(" "))?;
        }
        _ => bail!("https init | rotate | status | export | trust [--yes] | untrust [--yes]"),
    }
    Ok(())
}
async fn manage(paths: &Paths, args: &[String]) -> Result<()> {
    let words = args.iter().map(String::as_str).collect::<Vec<_>>();
    match words.as_slice() {
        ["run", ..] => serve(paths.clone(), &args[1..]).await?,
        ["start", ..] => {
            options(&args[1..])?;
            paths.prepare()?;
            ensure!(
                UnixStream::connect(paths.socket()).await.is_err(),
                "The Hatch gateway is already running"
            );
            let mut c = Command::new("/usr/bin/systemd-run");
            c.args([
                &format!("--unit={UNIT}"),
                "--collect",
                "--quiet",
                "--property=TimeoutStopSec=60",
            ]);
            c.arg(format!("--setenv=PATH={BINPATH}"));
            for key in ["HATCH_STATE_DIR", "HATCH_RUN_DIR"] {
                if let Some(v) = std::env::var_os(key) {
                    c.arg(format!("--setenv={key}={}", v.to_string_lossy()));
                }
            }
            check(
                c.arg(std::env::current_exe()?)
                    .args(["gateway", "run"])
                    .args(&args[1..]),
            )?;
            for _ in 0..100 {
                if let Ok(s) = request(paths, "status").await {
                    println!("Gateway ready on http://hatch.localhost:{}", s["http_port"]);
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            bail!("The gateway did not start. Check journalctl -u {UNIT}.");
        }
        ["stop"] => {
            let status = request(paths, "status").await?;
            request(paths, "stop").await?;
            let asleep = status["sleep"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|p| {
                    p["services"].as_object().is_some_and(|s| {
                        s.values()
                            .any(|v| matches!(v["state"].as_str(), Some("paused" | "stopped")))
                    })
                })
                .filter_map(|p| p["project"].as_str())
                .collect::<Vec<_>>();
            println!("Gateway stopped.");
            if !asleep.is_empty() {
                println!(
                    "Still asleep: {}. Run hatch wake PROJECT or start the gateway again.",
                    asleep.join(", ")
                );
            }
        }
        ["status"] => println!("{}", protocol("gateway").await.context("Missing reply")??),
        _ => bail!("gateway start | run | stop | status"),
    }
    Ok(())
}
/// Handle gateway commands. Returns false for everything that is not ours.
pub async fn dispatch(args: &[String]) -> Result<bool> {
    let Some((op, rest)) = args.split_first() else {
        return Ok(false);
    };
    let words = rest.iter().map(String::as_str).collect::<Vec<_>>();
    if matches!(op.as_str(), "help" | "--help") {
        println!(
            "Gateway | gateway start|run|stop|status | domains list|apply | sleep plan|enable|disable|status|hold PROJECT | https init|rotate|status|export|trust|untrust | insights [PROJECT] | doctor [--json|--dry-run|--fix|--rollback ID]"
        );
        return Ok(false);
    }
    if !matches!(
        op.as_str(),
        "gateway" | "domains" | "sleep" | "wake" | "https" | "insights" | "doctor"
    ) {
        return Ok(false);
    }
    let paths = Paths::from_env()?;
    match op.as_str() {
        "gateway" => manage(&paths, rest).await?,
        "domains" => domains(&paths, &words).await?,
        "sleep" => return sleep(&paths, &words).await,
        "wake" => match words.as_slice() {
            [project] => return wake(&paths, project).await,
            _ => return Ok(false),
        },
        "https" => https(&paths, &words).await?,
        "insights" => insights::run(&paths, rest)?,
        _ => doctor::run(&paths, rest).await?,
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn web(image: &str, published: &[u16], exposed: &[u16]) -> Container {
        Container {
            service: "web".into(),
            image: image.into(),
            published: published.into(),
            exposed: exposed.into(),
            ..Default::default()
        }
    }
    #[test]
    fn only_published_or_configured_ports_are_routed() {
        let mut stored = Stored::default();
        assert_eq!(
            route_port(&stored, &web("nginx", &[80, 443], &[80])),
            Some(80)
        );
        assert_eq!(route_port(&stored, &web("nginx", &[], &[80])), None);
        assert_eq!(
            route_port(&stored, &web("postgres:18", &[5432], &[5432])),
            None
        );
        let rule = stored
            .config
            .domains
            .services
            .entry("web".into())
            .or_default();
        rule.port = Some(3000);
        assert_eq!(route_port(&stored, &web("nginx", &[80], &[])), Some(3000));
        stored.config.domains.services.get_mut("web").unwrap().port = None;
        assert_eq!(route_port(&stored, &web("nginx", &[], &[80])), Some(80));
        stored
            .config
            .domains
            .services
            .get_mut("web")
            .unwrap()
            .disabled = true;
        assert_eq!(route_port(&stored, &web("nginx", &[80], &[])), None);
    }
    #[tokio::test]
    async fn occupied_ports_fall_back() {
        let (first, port) = bind_near(0).await.unwrap();
        let (_second, other) = bind_near(port).await.unwrap();
        assert_ne!(port, other);
        assert!(first[0].local_addr().unwrap().ip().is_loopback());
    }
    #[test]
    fn single_gateway() {
        let t = config::tests::temp("lock");
        let held = lock(&t.0).unwrap();
        assert!(lock(&t.0).is_err());
        drop(held);
        assert!(lock(&t.0).is_ok());
    }
}
