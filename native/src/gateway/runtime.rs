//! containerd access for the gateway. Lists use one RPC for all containers and
//! activity comes from /proc and cgroup v2, so nothing here runs per interval
//! as a separate process. Only starts and orderly stops use nerdctl.
use super::{
    config::Health,
    policy::{Fut, Observed, Runtime, Status, Unit},
};
use crate::{CTR, grpc::Grpc, nerd};
use anyhow::{Context, Result, ensure};
use prost::Message;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::PathBuf,
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::net::{TcpStream, UnixStream};

pub const PROJECT: &str = "com.docker.compose.project";
pub const SERVICE: &str = "com.docker.compose.service";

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
#[derive(Message)]
struct Listed {
    #[prost(message, repeated, tag = "1")]
    containers: Vec<Meta>,
}
// The OCI spec holds environment variables and command lines. It is not
// declared here, so prost skips those bytes.
#[derive(Message)]
struct Meta {
    #[prost(string, tag = "1")]
    id: String,
    #[prost(map = "string, string", tag = "2")]
    labels: HashMap<String, String>,
    #[prost(string, tag = "3")]
    image: String,
}
#[derive(Message)]
struct Filters {
    #[prost(string, repeated, tag = "1")]
    filters: Vec<String>,
}
#[derive(Message)]
struct Key {
    #[prost(string, tag = "1")]
    id: String,
}
#[derive(Message)]
struct Got {
    #[prost(message, optional, tag = "1")]
    container: Option<Meta>,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Event {
    Started(String),
    Oom(String),
}
/// Decode the few event types the history needs. Exec events are ignored.
pub fn event(envelope: &[u8]) -> Option<Event> {
    #[derive(Message)]
    struct Envelope {
        #[prost(string, tag = "3")]
        topic: String,
        #[prost(message, optional, tag = "4")]
        event: Option<Any>,
    }
    #[derive(Message)]
    struct Any {
        #[prost(bytes, tag = "2")]
        value: Vec<u8>,
    }
    let e = Envelope::decode(envelope).ok()?;
    let id = Key::decode(e.event?.value.as_slice()).ok()?.id;
    match e.topic.as_str() {
        "/tasks/start" => Some(Event::Started(id)),
        "/tasks/oom" => Some(Event::Oom(id)),
        _ => None,
    }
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
    addr: SocketAddr,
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
pub struct Native {
    routes: Mutex<HashMap<(String, String, u16), Route>>,
    grpc: tokio::sync::Mutex<Option<Grpc>>,
    cache: tokio::sync::Mutex<Option<Cached>>,
    pub revision: AtomicU64,
    /// Ports to probe, set by the gateway when routes change.
    pub ports: Mutex<BTreeMap<(String, String), u16>>,
    probes: Mutex<HashMap<String, Probe>>,
    /// Containers the sleep policy starts, so that history can tell them apart.
    starting: Mutex<HashSet<String>>,
}
fn ports(meta: &Meta) -> (Vec<u16>, Vec<u16>) {
    let read = |text: &str| serde_json::from_str::<serde_json::Value>(text).ok();
    let mut published = meta
        .labels
        .get("nerdctl/state-dir")
        .and_then(|dir| fs::read_to_string(PathBuf::from(dir).join("network-config.json")).ok())
        .and_then(|s| read(&s))
        .and_then(|v| v["portMappings"].as_array().cloned())
        .unwrap_or_default()
        .iter()
        .filter(|p| p["Protocol"] == "tcp")
        .filter_map(|p| p["ContainerPort"].as_u64()?.try_into().ok())
        .collect::<Vec<u16>>();
    published.sort_unstable();
    published.dedup();
    let mut exposed = meta
        .labels
        .get("nerdctl/exposed-ports")
        .and_then(|s| read(s))
        .and_then(|v| {
            v.as_object().map(|m| {
                m.keys()
                    .filter_map(|k| k.strip_suffix("/tcp")?.parse().ok())
                    .collect::<Vec<u16>>()
            })
        })
        .unwrap_or_default();
    exposed.sort_unstable();
    (published, exposed)
}
impl Native {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            grpc: Default::default(),
            cache: Default::default(),
            revision: AtomicU64::new(1),
            routes: Mutex::default(),
            ports: Mutex::default(),
            probes: Mutex::default(),
            starting: Mutex::default(),
        })
    }
    /// Whether the last start of this container came from the sleep policy.
    pub fn expected(&self, id: &str) -> bool {
        self.starting.lock().unwrap().remove(id)
    }
    async fn connection(&self) -> Result<Grpc> {
        let mut slot = self.grpc.lock().await;
        if slot.is_none() {
            *slot = Some(
                Grpc::connect(
                    UnixStream::connect(CTR)
                        .await
                        .context("containerd is not reachable")?,
                )
                .await?,
            );
        }
        Ok(slot.as_ref().unwrap().clone())
    }
    /// Reads may retry once on a fresh connection.
    async fn read(&self, method: &str, payload: &impl Message) -> Result<hyper::body::Bytes> {
        if let Ok(v) = self.connection().await?.hatch(method, payload).await {
            return Ok(v);
        }
        *self.grpc.lock().await = None;
        self.connection().await?.hatch(method, payload).await
    }
    pub async fn containers(&self) -> Result<Arc<Vec<Container>>> {
        let mut cache = self.cache.lock().await;
        let revision = self.revision.load(Ordering::Acquire);
        if let Some(c) = &*cache
            && c.revision == revision
            && c.at.elapsed() < Duration::from_secs(30)
        {
            return Ok(c.list.clone());
        }
        let filter = Filters {
            filters: vec![format!("labels.\"{PROJECT}\"")],
        };
        let data = self.read("containers.v1.Containers/List", &filter).await?;
        let mut list = Listed::decode(data)?
            .containers
            .into_iter()
            .filter(|m| crate::identity::full_id(&m.id))
            .filter_map(|m| {
                let label = |k: &str| m.labels.get(k).cloned().unwrap_or_default();
                let (published, exposed) = ports(&m);
                Some(Container {
                    name: label("nerdctl/name"),
                    project: m.labels.get(PROJECT)?.clone(),
                    service: m.labels.get(SERVICE)?.clone(),
                    published,
                    exposed,
                    host_network: label("nerdctl/networks").contains("\"host\""),
                    healthcheck: m.labels.contains_key("nerdctl/healthcheck"),
                    stop_timeout: label("nerdctl/stop-timeout").parse().unwrap_or(10),
                    image: m.image,
                    id: m.id,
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
        let list = match self.connection().await?.list("hatch").await {
            Ok(v) => v,
            Err(_) => {
                *self.grpc.lock().await = None;
                self.connection().await?.list("hatch").await?
            }
        };
        Ok(list
            .tasks
            .into_iter()
            .map(|t| {
                (
                    t.id,
                    Task {
                        pid: t.pid,
                        state: t.state,
                    },
                )
            })
            .collect())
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
    pub async fn address(&self, project: &str, service: &str, port: u16) -> Result<SocketAddr> {
        let key = (project.to_owned(), service.to_owned(), port);
        // Read before the lookup, so that a later event invalidates the result.
        let revision = self.revision.load(Ordering::Acquire);
        if let Some(r) = self.routes.lock().unwrap().get(&key)
            && r.revision == revision
            && r.at.elapsed() < Duration::from_secs(5)
            && alive(r.pid) == Some(r.born)
        {
            return Ok(r.addr);
        }
        let members = self.members(project, service).await?;
        let (container, task) = members
            .iter()
            .find_map(|(c, t)| t.filter(|t| t.state == 2).map(|t| (c, t)))
            .with_context(|| format!("Service {service} is not running"))?;
        let ip = if container.host_network {
            Ipv4Addr::LOCALHOST
        } else {
            let table = fs::read_to_string(format!("/proc/{}/net/fib_trie", task.pid))?;
            local_address(&table).context("The container has no reachable address")?
        };
        let addr = (IpAddr::V4(ip), port).into();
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
                    addr,
                },
            );
        }
        Ok(addr)
    }
    async fn healthy(&self, id: &str) -> Result<bool> {
        // A stored state can predate the start, so run the check itself first.
        let run = tokio::process::Command::from(nerd())
            .args(["container", "healthcheck", id])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .status()
            .await?;
        if !run.success() {
            return Ok(false);
        }
        let key = Key { id: id.into() };
        let data = self.read("containers.v1.Containers/Get", &key).await?;
        let meta = Got::decode(data)?.container.context("Missing container")?;
        let state = meta
            .labels
            .get("nerdctl/healthstate")
            .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
            .context("Missing health state")?;
        Ok(state["Status"] == "healthy" && state["FailingStreak"].as_u64().unwrap_or(0) == 0)
    }
    async fn command(&self, args: &[&str], limit: Duration) -> Result<()> {
        let run = tokio::process::Command::from(nerd())
            .args(args)
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output();
        let out = tokio::time::timeout(limit, run)
            .await
            .with_context(|| format!("nerdctl {} timed out", args[0]))??;
        self.revision.fetch_add(1, Ordering::Release);
        ensure!(
            out.status.success(),
            "nerdctl {} failed: {}",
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
    pub async fn follow(self: Arc<Self>, seen: impl Fn(Event)) {
        loop {
            if let Ok(socket) = UnixStream::connect(CTR).await
                && let Ok(mut grpc) = Grpc::connect(socket).await
            {
                let _ = grpc
                    .envelopes("hatch", |raw| {
                        self.revision.fetch_add(1, Ordering::Release);
                        if let Some(e) = event(raw) {
                            seen(e);
                        }
                    })
                    .await;
            }
            self.revision.fetch_add(1, Ordering::Release);
            tokio::time::sleep(Duration::from_secs(2)).await;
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
        Box::pin(async move {
            let _guard = crate::exited::lock(id)?;
            self.connection().await?.pause_dev(id, true).await
        })
    }
    fn resume<'a>(&'a self, id: &'a str) -> Fut<'a, ()> {
        Box::pin(async move {
            let _guard = crate::exited::lock(id)?;
            self.connection().await?.pause_dev(id, false).await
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
            let _guard = crate::exited::lock(id)?;
            // nerdctl applies the container's stop signal and timeout.
            self.command(&["stop", id], Duration::from_secs(grace + 30))
                .await
        })
    }
    fn start<'a>(&'a self, id: &'a str) -> Fut<'a, ()> {
        Box::pin(async move {
            self.starting.lock().unwrap().insert(id.to_owned());
            let direct = crate::fast::start(self.connection().await?, id, None).await?;
            self.revision.fetch_add(1, Ordering::Release);
            if direct {
                return Ok(());
            }
            let _guard = crate::exited::lock(id)?;
            self.command(&["start", id], Duration::from_secs(120)).await
        })
    }
    fn ready<'a>(
        &'a self,
        project: &'a str,
        service: &'a str,
        health: Option<&'a Health>,
        started: bool,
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
                let stream = tokio::time::timeout(limit, TcpStream::connect(addr)).await??;
                if let Some(path) = health.and_then(|h| h.path.as_deref()) {
                    let status =
                        tokio::time::timeout(limit, super::proxy::probe(stream, path)).await??;
                    if !(200..400).contains(&status) {
                        return Ok(false);
                    }
                }
            }
            if started {
                for (c, _) in members.iter().filter(|(c, _)| c.healthcheck) {
                    if !self.healthy(&c.id).await? {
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
fn local_address(table: &str) -> Option<Ipv4Addr> {
    let mut last = None;
    for line in table.lines().map(str::trim) {
        if let Some(ip) = line.strip_prefix("|-- ") {
            last = ip.parse::<Ipv4Addr>().ok();
        } else if line == "/32 host LOCAL"
            && let Some(ip) = last.filter(|ip| !ip.is_loopback())
        {
            return Some(ip);
        }
    }
    None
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
    fn addresses() {
        let table = "Main:\n  +-- 0.0.0.0/0 3 0 5\n     |-- 0.0.0.0\n        /0 universe UNICAST\n     |-- 10.4.6.2\n        /32 host LOCAL\n     |-- 127.0.0.1\n        /32 host LOCAL\n";
        assert_eq!(local_address(table), Some([10, 4, 6, 2].into()));
        assert_eq!(local_address("|-- 127.0.0.1\n/32 host LOCAL"), None);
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
    fn decode_events() {
        // topic "/tasks/start", Any { value: container_id "ab" }
        let mut raw = vec![26, 12];
        raw.extend_from_slice(b"/tasks/start");
        raw.extend_from_slice(&[34, 6, 18, 4, 10, 2, b'a', b'b']);
        assert_eq!(event(&raw), Some(Event::Started("ab".into())));
        assert_eq!(event(&[1, 2, 3]), None);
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
