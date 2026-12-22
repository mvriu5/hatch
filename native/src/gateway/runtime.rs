//! Core catalog and process observations for the gateway.
use super::{
    config::Health,
    policy::{Fut, Observed, Runtime, Status, Unit},
};
use crate::core;
use anyhow::{Context, Result, ensure};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    net::Ipv4Addr,
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    path::PathBuf,
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::net::TcpStream;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Container {
    pub id: String,
    pub name: String,
    pub project: String,
    pub service: String,
    pub image: String,
    /// TCP ports published on the host and ports declared by the image.
    pub published: Vec<u16>,
    pub exposed: Vec<u16>,
    pub host_network: bool,
    pub healthcheck: bool,
    pub stop_timeout: u64,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Task {
    pub pid: u32,
    pub state: i32,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Event {
    Started(String),
    Oom(String),
}

struct Cached {
    at: Instant,
    revision: u64,
    list: Arc<Vec<Container>>,
}
struct Probe {
    at: Instant,
    pid: u32,
    cpu: Option<u64>,
    execs: HashSet<u32>,
    busy: bool,
}
/// Address of a running service. Valid while the same process runs and no event arrived.
struct Route {
    at: Instant,
    revision: u64,
    pid: u32,
    born: u64,
    addr: Endpoint,
}
/// Start time of a live process. Together with the PID it survives PID reuse.
fn born(stat: &str) -> Option<u64> {
    let mut fields = stat.rsplit_once(')')?.1.split_whitespace();
    if matches!(fields.next()?, "Z" | "X") {
        return None;
    }
    fields.nth(18)?.parse().ok()
}
fn alive(pid: u32) -> Option<u64> {
    born(&fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
}
/// The same private IP may exist on several project bridges. Pin the
/// endpoint namespace and create only the socket on a dedicated thread.
#[derive(Clone)]
pub struct Endpoint {
    net: Arc<fs::File>,
    port: u16,
}
impl Endpoint {
    fn open(id: &str, pid: u32, port: u16) -> Result<Self> {
        ensure!(
            crate::identity::full_id(id) && pid > 1,
            "Invalid task identity"
        );
        let net = fs::File::open(format!("/run/netns/hatch-ep-{id}"))
            .context("Gateway routes require a Core bridge")?;
        let m = net.metadata()?;
        let ns = fs::metadata(format!("/proc/{pid}/ns/net"))?;
        let host = fs::metadata("/proc/self/ns/net")?;
        let key = |v: &fs::Metadata| (v.dev(), v.ino());
        ensure!(
            key(&m) == key(&ns) && key(&ns) != key(&host),
            "Task network changed"
        );
        Ok(Self {
            net: Arc::new(net),
            port,
        })
    }
    pub async fn connect(&self) -> std::io::Result<TcpStream> {
        let net = self.net.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        std::thread::Builder::new()
            .name("hatch-connect".into())
            .spawn(move || {
                // SAFETY: net owns the namespace descriptor. The thread exits
                // immediately after creating a socket and never joins a pool.
                let socket = if unsafe { libc::setns(net.as_raw_fd(), libc::CLONE_NEWNET) } != 0 {
                    Err(std::io::Error::last_os_error())
                } else {
                    tokio::net::TcpSocket::new_v4()
                };
                let _ = tx.send(socket);
            })?;
        rx.await
            .map_err(std::io::Error::other)??
            .connect((Ipv4Addr::LOCALHOST, self.port).into())
            .await
    }
}
pub struct Native {
    routes: Mutex<HashMap<(String, String, u16), Route>>,
    cache: tokio::sync::Mutex<Option<Cached>>,
    pub revision: AtomicU64,
    /// Ports to probe, set by the gateway when routes change.
    pub ports: Mutex<BTreeMap<(String, String), u16>>,
    probes: Mutex<HashMap<String, Probe>>,
}
impl Native {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            cache: Default::default(),
            revision: AtomicU64::new(1),
            routes: Mutex::default(),
            ports: Mutex::default(),
            probes: Mutex::default(),
        })
    }
    pub async fn containers(&self) -> Result<Arc<Vec<Container>>> {
        let mut cache = self.cache.lock().await;
        let revision = self.revision.load(Ordering::Acquire);
        if let Some(c) = &*cache
            && c.revision == revision
            && c.at.elapsed() < Duration::from_secs(1)
        {
            return Ok(c.list.clone());
        }
        let mut list = core::rows()?
            .into_iter()
            .filter_map(|r| {
                let field = |key: &str| r[key].as_str().unwrap_or_default().to_owned();
                let project = field("Project");
                let service = field("Service");
                if project.is_empty() || service.is_empty() {
                    return None;
                }
                let ports = field("Ports");
                let published = ports
                    .split(',')
                    .filter_map(|v| v.split_once("->")?.1.split_once('/')?.0.parse().ok())
                    .collect();
                Some(Container {
                    id: field("ID"),
                    name: field("Names"),
                    project,
                    service,
                    image: field("Image"),
                    published,
                    stop_timeout: 10,
                    ..Default::default()
                })
            })
            .collect::<Vec<_>>();
        list.sort_by(|a, b| {
            (&a.project, &a.service, &a.name).cmp(&(&b.project, &b.service, &b.name))
        });
        let list = Arc::new(list);
        *cache = Some(Cached {
            at: Instant::now(),
            revision,
            list: list.clone(),
        });
        Ok(list)
    }
    pub async fn tasks(&self) -> Result<HashMap<String, Task>> {
        core::tasks()?
            .into_iter()
            .map(|t| {
                Ok((
                    t["id"].as_str().context("Missing task ID")?.to_owned(),
                    Task {
                        pid: t["pid"].as_u64().context("Missing task PID")?.try_into()?,
                        state: t["status"].as_i64().context("Missing state")?.try_into()?,
                    },
                ))
            })
            .collect()
    }
    async fn members(
        &self,
        project: &str,
        service: &str,
    ) -> Result<Vec<(Container, Option<Task>)>> {
        let tasks = self.tasks().await?;
        Ok(self
            .containers()
            .await?
            .iter()
            .filter(|c| c.project == project && c.service == service)
            .map(|c| (c.clone(), tasks.get(&c.id).copied()))
            .collect())
    }
    /// Address of the first running container of a service.
    pub async fn address(&self, project: &str, service: &str, port: u16) -> Result<Endpoint> {
        let key = (project.to_owned(), service.to_owned(), port);
        // Read before the lookup, so that a later event invalidates the result.
        let revision = self.revision.load(Ordering::Acquire);
        if let Some(r) = self.routes.lock().unwrap().get(&key)
            && r.revision == revision
            && r.at.elapsed() < Duration::from_secs(5)
            && alive(r.pid) == Some(r.born)
        {
            return Ok(r.addr.clone());
        }
        let members = self.members(project, service).await?;
        let (container, task) = members
            .iter()
            .find_map(|(c, t)| t.filter(|t| t.state == 2).map(|t| (c, t)))
            .with_context(|| format!("Service {service} is not running"))?;
        let addr = Endpoint::open(&container.id, task.pid, port)?;
        let mut routes = self.routes.lock().unwrap();
        routes.retain(|_, r| r.revision == revision);
        if let Some(born) = alive(task.pid) {
            routes.insert(
                key,
                Route {
                    at: Instant::now(),
                    revision,
                    pid: task.pid,
                    born,
                    addr: addr.clone(),
                },
            );
        }
        Ok(addr)
    }
    async fn command(&self, args: &[&str], limit: Duration) -> Result<()> {
        let run = tokio::process::Command::new("/proc/self/exe")
            .arg("core")
            .args(args)
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output();
        let out = tokio::time::timeout(limit, run)
            .await
            .with_context(|| format!("Hatch {} timed out", args[0]))??;
        self.revision.fetch_add(1, Ordering::Release);
        ensure!(
            out.status.success(),
            "Hatch {} failed: {}",
            args[0],
            String::from_utf8_lossy(&out.stderr)
                .lines()
                .last()
                .unwrap_or("no details")
                .chars()
                .take(300)
                .collect::<String>()
        );
        Ok(())
    }
    /// Follow runtime events until the process ends.
    pub async fn follow(self: Arc<Self>, seen: impl Fn(Event, bool)) {
        let mut previous: Option<HashMap<String, (u32, u64)>> = None;
        loop {
            if let Ok(tasks) = self.tasks().await {
                let mut now = HashMap::new();
                for (id, t) in tasks {
                    let oom = cgroup(t.pid)
                        .ok()
                        .and_then(|p| fs::read_to_string(p.join("memory.events")).ok())
                        .and_then(|v| field(&v, "oom_kill"))
                        .unwrap_or_default();
                    if let Some(old) = &previous {
                        if old.get(&id).is_none_or(|v| v.0 != t.pid) {
                            seen(Event::Started(id.clone()), core::policy_start(&id, t.pid));
                        }
                        if old.get(&id).is_some_and(|v| v.0 == t.pid && oom > v.1) {
                            seen(Event::Oom(id.clone()), false);
                        }
                    }
                    now.insert(id, (t.pid, oom));
                }
                if previous.as_ref() != Some(&now) {
                    self.revision.fetch_add(1, Ordering::Release);
                }
                previous = Some(now);
            }
            tokio::time::sleep(Duration::from_millis(750)).await;
        }
    }
}
impl Runtime for Native {
    fn observe<'a>(&'a self, project: &'a str) -> Fut<'a, Observed> {
        Box::pin(async move {
            let tasks = self.tasks().await?;
            let mut out = Observed::new();
            for c in self
                .containers()
                .await?
                .iter()
                .filter(|c| c.project == project)
            {
                let status = match tasks.get(&c.id).map(|t| t.state) {
                    Some(2) => Status::Running,
                    Some(4 | 5) => Status::Paused,
                    _ => Status::Stopped,
                };
                out.entry(c.service.clone()).or_default().push(Unit {
                    id: c.id.clone(),
                    status,
                });
            }
            Ok(out)
        })
    }
    fn pause<'a>(&'a self, id: &'a str) -> Fut<'a, ()> {
        Box::pin(async move { self.command(&["pause", id], Duration::from_secs(10)).await })
    }
    fn resume<'a>(&'a self, id: &'a str) -> Fut<'a, ()> {
        Box::pin(async move {
            self.command(&["unpause", id], Duration::from_secs(10))
                .await
        })
    }
    fn stop<'a>(&'a self, id: &'a str) -> Fut<'a, ()> {
        Box::pin(async move {
            let grace = self
                .containers()
                .await?
                .iter()
                .find(|c| c.id == id)
                .map_or(10, |c| c.stop_timeout);
            // Hatch applies the container's stop signal and timeout.
            self.command(&["stop", id], Duration::from_secs(grace + 30))
                .await
        })
    }
    fn start<'a>(&'a self, id: &'a str) -> Fut<'a, ()> {
        Box::pin(async move {
            let id = id.to_owned();
            let result = tokio::task::spawn_blocking(move || core::mutate("wake", &id)).await?;
            self.revision.fetch_add(1, Ordering::Release);
            result
        })
    }
    fn ready<'a>(
        &'a self,
        project: &'a str,
        service: &'a str,
        health: Option<&'a Health>,
        _started: bool,
    ) -> Fut<'a, bool> {
        Box::pin(async move {
            let members = self.members(project, service).await?;
            if members.is_empty() || members.iter().any(|(_, t)| t.is_none_or(|t| t.state != 2)) {
                return Ok(false);
            }
            let known = self
                .ports
                .lock()
                .unwrap()
                .get(&(project.to_owned(), service.to_owned()))
                .copied();
            if let Some(port) = health.and_then(|h| h.port).or(known) {
                let addr = self.address(project, service, port).await?;
                let limit = Duration::from_secs(2);
                let stream = tokio::time::timeout(limit, addr.connect()).await??;
                if let Some(path) = health.and_then(|h| h.path.as_deref()) {
                    let status =
                        tokio::time::timeout(limit, super::proxy::probe(stream, path)).await??;
                    if !(200..400).contains(&status) {
                        return Ok(false);
                    }
                }
            }
            Ok(true)
        })
    }
    fn busy<'a>(&'a self, project: &'a str, service: &'a str, cpu: f64) -> Fut<'a, bool> {
        Box::pin(async move {
            for (c, task) in self.members(project, service).await? {
                let Some(task) = task.filter(|t| t.state == 2) else {
                    continue;
                };
                ensure!(
                    !c.host_network,
                    "Host networking hides the service's connections"
                );
                if self.sample(&c.id, task.pid, cpu)? {
                    return Ok(true);
                }
            }
            Ok(false)
        })
    }
}
impl Native {
    fn sample(&self, id: &str, pid: u32, percent: f64) -> Result<bool> {
        let cgroup = cgroup(pid)?;
        let usage = field(&fs::read_to_string(cgroup.join("cpu.stat"))?, "usage_usec");
        let members = fs::read_to_string(cgroup.join("cgroup.procs"))?
            .lines()
            .filter_map(|l| l.parse().ok())
            .collect::<HashSet<u32>>();
        // Exec sessions are children of the shim, outside the container's tree.
        let execs = members
            .iter()
            .copied()
            .filter(|p| *p != pid && parent(*p).is_some_and(|pp| !members.contains(&pp)))
            .collect::<HashSet<_>>();
        let connected = ["tcp", "tcp6"].iter().try_fold(Vec::new(), |mut all, f| {
            all.push(fs::read_to_string(format!("/proc/{pid}/net/{f}"))?);
            Ok::<_, anyhow::Error>(all)
        })?;
        let mut probes = self.probes.lock().unwrap();
        let now = Instant::now();
        let old = probes.get(id).filter(|p| p.pid == pid);
        if let Some(p) = old
            && now - p.at < Duration::from_millis(300)
        {
            return Ok(p.busy);
        }
        let load = old.and_then(|p| {
            let used = usage?.checked_sub(p.cpu?)? as f64;
            Some(used / (now - p.at).as_micros() as f64 * 100.0)
        });
        // Health probes are short. A job is still there on the next sample.
        let job = old.is_some_and(|p| p.execs.intersection(&execs).next().is_some());
        let busy = clients(&connected.concat()) || job || load.is_none_or(|l| l > percent);
        probes.insert(
            id.to_owned(),
            Probe {
                at: now,
                pid,
                cpu: usage,
                execs,
                busy,
            },
        );
        Ok(busy)
    }
}
fn parent(pid: u32) -> Option<u32> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The command name may contain spaces and parentheses.
    stat.rsplit_once(')')?
        .1
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}
pub fn cgroup(pid: u32) -> Result<PathBuf> {
    let text = fs::read_to_string(format!("/proc/{pid}/cgroup"))?;
    let path = text
        .lines()
        .find_map(|l| l.strip_prefix("0::/"))
        .context("cgroup v2 is not available")?;
    ensure!(
        !path.is_empty() && !path.contains(".."),
        "Unexpected cgroup"
    );
    Ok(PathBuf::from("/sys/fs/cgroup").join(path))
}
pub fn field(text: &str, name: &str) -> Option<u64> {
    text.lines().find_map(|l| {
        let (key, value) = l.split_once(' ')?;
        (key == name).then(|| value.trim().parse().ok())?
    })
}
/// Established connections from other hosts to a listening port.
fn clients(tables: &str) -> bool {
    let rows = tables
        .lines()
        .filter_map(|l| {
            let mut f = l.split_whitespace().skip(1);
            let (local, remote, state) = (f.next()?, f.next()?, f.next()?);
            Some((local.rsplit_once(':')?.1, remote.rsplit_once(':')?.0, state))
        })
        .collect::<Vec<_>>();
    let listening = rows
        .iter()
        .filter(|r| r.2 == "0A")
        .map(|r| r.0)
        .collect::<HashSet<_>>();
    rows.iter().any(|(port, remote, state)| {
        *state == "01"
            && listening.contains(port)
            && !remote.ends_with("0100007F")
            && *remote != "00000000000000000000000001000000"
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn invalid_endpoint() {
        assert!(Endpoint::open("../bad", 2, 80).is_err());
        assert!(Endpoint::open(&"a".repeat(64), 1, 80).is_err());
    }
    #[test]
    fn process_identity() {
        let stat = |state: &str| {
            format!("7 (a) b) {state} 1 7 7 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 4242 9 9")
        };
        assert_eq!(born(&stat("S")), Some(4242));
        assert_eq!(born(&stat("Z")), None);
        assert_eq!(born("7 (a"), None);
        let own = std::process::id();
        assert!(alive(own).is_some() && alive(own) == alive(own));
        assert_eq!(alive(u32::MAX), None);
    }
    #[test]
    fn only_inbound_clients_count() {
        let head = "  sl  local_address rem_address   st\n";
        let listen = "   0: 00000000:0050 00000000:0000 0A 0\n";
        let table = |row: &str| format!("{head}{listen}{row}");
        assert!(clients(&table("   1: 0306040A:0050 0106040A:C001 01 0\n")));
        for idle in [
            "",
            "   1: 0306040A:C001 0206040A:1538 01 0\n",
            "   1: 0100007F:0050 0100007F:C001 01 0\n",
            "   1: 0306040A:0050 0106040A:C001 06 0\n",
        ] {
            assert!(!clients(&table(idle)));
        }
    }
    #[test]
    fn counters() {
        assert_eq!(field("usage_usec 12\nuser_usec 3\n", "user_usec"), Some(3));
        assert_eq!(field("usage 12\n", "usage_usec"), None);
        assert_eq!(
            parent(std::process::id()),
            Some(std::os::unix::process::parent_id())
        );
    }
}
