use super::*;
use crate::grpc::Grpc;
use http_body_util::{BodyExt, Full, Limited};
use hyper::{Request, body::Bytes, client::conn::http1};
use hyper_util::rt::TokioIo;
use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::UnixListener,
    sync::{Mutex, Semaphore},
    time::{sleep, timeout},
};

const SOCKET: &str = "/run/hatch/api.sock";
const LIMIT: usize = 16 * 1024 * 1024;
type Tx = http1::SendRequest<Full<Bytes>>;
#[derive(Default)]
struct Cache {
    entry: Option<(Instant, u64, Arc<Vec<u8>>)>,
}
#[derive(Default)]
struct State {
    core_only: bool,
    docker: Mutex<Option<Tx>>,
    grpc: Mutex<Option<Grpc>>,
    inventory: Mutex<Cache>,
    native: Mutex<Cache>,
    task_cache: Mutex<Cache>,
    core_stamp: Mutex<Option<std::time::SystemTime>>,
    revision: Arc<AtomicU64>,
    hits: AtomicU64,
    requests: AtomicU64,
}
fn native_row(line: &str) -> Result<Value> {
    let mut parts = line.split('\t');
    let v: Value = serde_json::from_str(parts.next().context("Missing row")?)?;
    let mut label = || {
        parts
            .next()
            .and_then(|s| serde_json::from_str::<String>(s).ok())
            .unwrap_or_default()
    };
    let (project, folder, service) = (label(), label(), label());
    let status = v["Status"].as_str().unwrap_or("");
    let state = if status.contains("Paused") {
        "paused"
    } else if status.starts_with("Up") {
        "running"
    } else if status.starts_with("Created") {
        "created"
    } else {
        "exited"
    };
    let key = v["ID"].as_str().context("Missing ID")?;
    ensure!(
        key.len() == 64 && key.bytes().all(|c| c.is_ascii_hexdigit()),
        "Bad ID"
    );
    let recovered = (state == "created")
        .then(|| crate::exited::status(key))
        .flatten();
    let (state, status) = if let Some(saved) = &recovered {
        ("exited", saved.as_str())
    } else {
        (state, status)
    };
    Ok(
        json!({"ID":key,"Names":v["Names"],"Image":v["Image"],"State":state,"Status":status,"Ports":v["Ports"],"Project":project,"Folder":folder,"Service":service}),
    )
}
impl State {
    fn new() -> Arc<Self> {
        let state = Arc::new(Self::default());
        tokio::spawn(events(state.revision.clone(), None));
        state
    }
    async fn docker(&self, method: &str, path: &str) -> Result<Value> {
        let mut guard = self.docker.lock().await;
        let mut tx = if let Some(tx) = guard.take().filter(|x| !x.is_closed()) {
            tx
        } else {
            let stream = UnixStream::connect("/var/run/docker.sock").await?;
            let (tx, conn) = http1::handshake(TokioIo::new(stream)).await?;
            tokio::spawn(async move {
                let _ = conn.await;
            });
            tx
        };
        let req = Request::builder()
            .method(method)
            .uri(format!("/v1.44{path}"))
            .header("Host", "localhost")
            .body(Full::new(Bytes::new()))?;
        let res = tx.send_request(req).await?;
        let status = res.status();
        let body = Limited::new(res.into_body(), LIMIT)
            .collect()
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?
            .to_bytes();
        *guard = Some(tx);
        ensure!(
            status.is_success(),
            "Docker {status}: {}",
            String::from_utf8_lossy(&body)
        );
        if body.is_empty() {
            Ok(Value::Null)
        } else {
            Ok(serde_json::from_slice(&body)?)
        }
    }
    async fn connection(&self) -> Result<Grpc> {
        let mut slot = self.grpc.lock().await;
        if slot.is_none() {
            *slot = Some(Grpc::connect(UnixStream::connect(CTR).await?).await?);
        }
        Ok(slot.as_ref().unwrap().clone())
    }
    async fn tasks(&self, ns: &str) -> Result<Vec<Value>> {
        let mut client = self.connection().await?;
        match client.list(ns).await {
            Ok(response) => Ok(response
                .tasks
                .into_iter()
                .map(|t| json!({"id":t.id,"pid":t.pid,"status":t.state}))
                .collect()),
            Err(e) => {
                *self.grpc.lock().await = None;
                Err(e)
            }
        }
    }
    async fn generation(&self) -> u64 {
        let stamp = core::stamp();
        let mut last = self.core_stamp.lock().await;
        if *last != stamp {
            *last = stamp;
            self.revision.fetch_add(1, Ordering::Release);
        }
        self.revision.load(Ordering::Acquire)
    }
    async fn snapshot(&self, cmd: &str) -> Result<Arc<Vec<u8>>> {
        if cmd != "tasks" {
            ensure!(
                !self.core_only || cmd == "native",
                "Docker inventory disabled in Core-only sessions"
            );
            return self.inventory(cmd == "native").await;
        }
        let mut cache = self.task_cache.lock().await;
        let generation = self.generation().await;
        if let Some((time, g, value)) = &cache.entry
            && *g == generation
            && time.elapsed() < Duration::from_millis(100)
        {
            self.hits.fetch_add(1, Ordering::Relaxed);
            return Ok(value.clone());
        }
        let mut tasks = core::tasks()?;
        if !self.core_only && Path::new(CTR).exists() {
            tasks.extend(self.tasks("hatch").await?);
        }
        let data = json!({"tasks":tasks});
        let mut bytes = Vec::new();
        wire::reply(&mut bytes, &data, LIMIT).await?;
        let frame = Arc::new(bytes);
        cache.entry = Some((Instant::now(), generation, frame.clone()));
        Ok(frame)
    }
    async fn inventory(&self, native: bool) -> Result<Arc<Vec<u8>>> {
        let mut cache = if native {
            self.native.lock().await
        } else {
            self.inventory.lock().await
        };
        let generation = self.generation().await;
        if let Some((time, g, value)) = &cache.entry
            && *g == generation
            && time.elapsed() < Duration::from_secs(2)
        {
            self.hits.fetch_add(1, Ordering::Relaxed);
            return Ok(value.clone());
        }
        let data = if native {
            let mut items = core::rows()?;
            if !self.core_only && Path::new(CTR).exists() {
                let result = tokio::process::Command::from(nerd())
                .args(["ps", "-a", "--no-trunc", "--format", r#"{{json .}}	{{json (.Label "com.docker.compose.project")}}	{{json (.Label "com.docker.compose.project.working_dir")}}	{{json (.Label "com.docker.compose.service")}}"#])
                .kill_on_drop(true)
                .output()
                .await?;
                ensure!(result.status.success(), "nerdctl ps failed");
                items.extend(
                    String::from_utf8(result.stdout)?
                        .lines()
                        .map(native_row)
                        .collect::<Result<Vec<_>>>()?,
                );
            }
            json!({"version":1,"source":"Hatch","items":items})
        } else {
            let rows = self.docker("GET", "/containers/json?all=1").await?;
            let items = rows
                .as_array()
                .context("Missing Docker inventory")?
                .iter()
                .map(inventory::row)
                .collect::<Result<Vec<_>>>()?;
            json!({"version":1,"source":"Ubuntu","items":items})
        };
        let mut bytes = Vec::new();
        wire::reply(&mut bytes, &data, LIMIT).await?;
        let data = Arc::new(bytes);
        cache.entry = Some((Instant::now(), generation, data.clone()));
        Ok(data)
    }
    async fn handle(&self, cmd: &str) -> Result<Value> {
        let result = self.once(cmd).await;
        if result.is_err() && cmd == "running" {
            // The backing daemon may have restarted with an existing transport.
            sleep(Duration::from_millis(25)).await;
            return self.once(cmd).await;
        }
        result
    }
    async fn once(&self, cmd: &str) -> Result<Value> {
        self.requests.fetch_add(1, Ordering::Relaxed);
        if let Some((verb, key)) = cmd.split_once(' ')
            && matches!(
                verb,
                "core-start"
                    | "core-stop"
                    | "core-kill"
                    | "native-start"
                    | "native-start-name"
                    | "native-kill"
            )
        {
            if let Some(id) = core::resolve(key)? {
                let op = match verb {
                    "core-kill" | "native-kill" => "kill",
                    "core-stop" => "stop",
                    _ => "start",
                };
                let target = id.clone();
                let revision = self.revision.clone();
                tokio::task::spawn_blocking(move || {
                    let outcome = core::mutate(op, &target);
                    revision.fetch_add(1, Ordering::Release);
                    outcome
                })
                .await??;
                return Ok(
                    json!({"core":key,"id":id,"direct":true, (if op=="kill"{"killed"}else if op=="stop"{"stopped"}else{"started"}):key}),
                );
            }
            ensure!(!verb.starts_with("core-"), "Unknown Core container");
        }
        ensure!(
            !self.core_only || matches!(cmd, "ping" | "metrics" | "core-running"),
            "Unsupported in Core-only session"
        );
        match cmd {
            "core-running" => Ok(
                json!({"ids":core::tasks()?.iter().filter(|v|v["status"]==2).map(|v|v["id"].clone()).collect::<Vec<_>>()}),
            ),
            "ping" => Ok(json!({"version":1,"ready":true})),

            "running" => Ok(
                json!({"ids":self.tasks("moby").await?.iter().filter(|v|v["status"]==2).map(|v|v["id"].clone()).collect::<Vec<_>>()}),
            ),

            "metrics" => Ok(
                json!({"coreOnly":self.core_only,"linuxPid":std::process::id(),"requests":self.requests.load(Ordering::Relaxed),"hits":self.hits.load(Ordering::Relaxed),"revision":self.revision.load(Ordering::Relaxed)}),
            ),
            _ if let Some(result) = crate::gateway::protocol(cmd).await => result,
            _ if cmd.starts_with("native-kill ") => {
                let key = &cmd["native-kill ".len()..];
                ensure!(identity::full_id(key), "Expected full container ID");
                let result = crate::fast::kill(self.connection().await?, key).await;
                if result.is_err() {
                    *self.grpc.lock().await = None;
                }
                self.revision.fetch_add(1, Ordering::Release);
                if result? {
                    Ok(json!({"killed":key}))
                } else {
                    Ok(json!({"unsupported":true}))
                }
            }
            _ if cmd.starts_with("native-start-name ") => {
                let name = &cmd["native-start-name ".len()..];
                ensure!(identity::routable_name(name), "Invalid native name");
                let Ok(id) = std::fs::read_to_string(Path::new(crate::isolated::NAMES).join(name))
                else {
                    return Ok(json!({"unsupported":true}));
                };
                ensure!(identity::full_id(&id), "Invalid name reservation");
                let result = crate::fast::start(self.connection().await?, &id, Some(name)).await;
                if result.is_err() {
                    *self.grpc.lock().await = None;
                }
                if !result? {
                    return Ok(json!({"unsupported":true}));
                }
                self.revision.fetch_add(1, Ordering::Release);
                Ok(json!({"started":name,"id":id,"direct":true}))
            }
            _ if cmd.starts_with("native-start ") => {
                let key = &cmd["native-start ".len()..];
                ensure!(identity::full_id(key), "Expected full container ID");
                let result = crate::fast::start(self.connection().await?, key, None).await;
                if result.is_err() {
                    *self.grpc.lock().await = None;
                }
                if result? {
                    self.revision.fetch_add(1, Ordering::Release);
                    return Ok(json!({"started":key,"direct":true}));
                }
                let result = tokio::process::Command::from(nerd())
                    .args(["start", key])
                    .kill_on_drop(true)
                    .output()
                    .await?;
                self.revision.fetch_add(1, Ordering::Release);
                ensure!(
                    result.status.success(),
                    "Native start failed: {}",
                    String::from_utf8_lossy(&result.stderr).trim()
                );
                Ok(json!({"started":key}))
            }
            _ => {
                let key = cmd.strip_prefix("start ").context("Unknown command")?;
                ensure!(identity::full_id(key), "Expected full container ID");
                let obj = self
                    .docker("GET", &format!("/containers/{key}/json"))
                    .await?;
                let labels = &obj["Config"]["Labels"];
                ensure!(
                    id(&obj)? == key
                        && (labels["io.mvriu5.hatch.managed"] == "1"
                            || labels["io.rust-engine.managed"] == "1"),
                    "Not a Hatch container"
                );
                self.docker("POST", &format!("/containers/{key}/start"))
                    .await?;
                self.revision.fetch_add(1, Ordering::Release);
                Ok(json!({"started":key}))
            }
        }
    }
}
// A dropped event stream invalidates the cache. TTL also covers Docker-only renames.
async fn events(revision: Arc<AtomicU64>, notify: Option<Arc<tokio::sync::Notify>>) {
    loop {
        if let Ok(socket) = UnixStream::connect(CTR).await
            && let Ok(mut grpc) = Grpc::connect(socket).await
        {
            let _ = grpc
                .subscribe(|| {
                    revision.fetch_add(1, Ordering::Release);
                    if let Some(n) = &notify {
                        n.notify_one();
                    }
                })
                .await;
        }
        revision.fetch_add(1, Ordering::Release);
        if let Some(n) = &notify {
            n.notify_one();
        }
        sleep(Duration::from_secs(2)).await;
    }
}
async fn stream<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    r: R,
    mut w: W,
    state: Arc<State>,
) -> Result<()> {
    let mut reader = tokio::io::BufReader::with_capacity(256, r);
    let mut line = Vec::with_capacity(97);
    while wire::command(&mut reader, &mut line).await? {
        let cmd = std::str::from_utf8(&line)?;
        if matches!(cmd, "inventory" | "native" | "tasks") {
            state.requests.fetch_add(1, Ordering::Relaxed);
            let data = timeout(Duration::from_secs(25), async {
                let result = state.snapshot(cmd).await;
                if result.is_err() && cmd != "native" {
                    sleep(Duration::from_millis(25)).await;
                    return state.snapshot(cmd).await;
                }
                result
            })
            .await;
            match data {
                Ok(Ok(frame)) => {
                    w.write_all(&frame).await?;
                    w.flush().await?;
                }
                Ok(Err(e)) => wire::reply(&mut w, &json!({"error":e.to_string()}), LIMIT).await?,
                Err(_) => wire::reply(&mut w, &json!({"error":"Request timeout"}), LIMIT).await?,
            }
            continue;
        }
        let response = match timeout(Duration::from_secs(25), state.handle(cmd)).await {
            Ok(Ok(data)) => data,
            Ok(Err(e)) => json!({"error":e.to_string()}),
            Err(_) => json!({"error":"Request timeout"}),
        };
        wire::reply(&mut w, &response, LIMIT).await?;
    }
    Ok(())
}
pub async fn session(core_only: bool) -> Result<()> {
    let state = if core_only {
        Arc::new(State {
            core_only: true,
            ..Default::default()
        })
    } else {
        State::new()
    };
    stream(tokio::io::stdin(), tokio::io::stdout(), state).await
}
pub async fn daemon() -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    if !Path::new("/run/hatch").exists() {
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create("/run/hatch")?;
    }
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::symlink_metadata("/run/hatch")?;
    ensure!(
        meta.is_dir() && meta.uid() == 0 && meta.mode() & 0o077 == 0,
        "Unsafe runtime directory"
    );
    let lock = std::fs::File::create("/run/hatch/lock")?;
    lock.try_lock().context("Already running")?;
    if Path::new(SOCKET).exists() {
        std::fs::remove_file(SOCKET)?;
    }
    let listener = UnixListener::bind(SOCKET)?;
    let state = State::new();
    let slots = Arc::new(Semaphore::new(32));
    loop {
        let (mut socket, _) = listener.accept().await?;
        if let Ok(permit) = slots.clone().try_acquire_owned() {
            let state = state.clone();
            tokio::spawn(async move {
                let _permit = permit;
                let (r, w) = socket.split();
                let _ = timeout(Duration::from_secs(45), stream(r, w, state)).await;
            });
        }
    }
}
pub async fn query(args: &[String]) -> Result<()> {
    let mut conn = UnixStream::connect(SOCKET).await?;
    let cmd = args.join(" ");
    ensure!(!cmd.contains(['\n', '\r']), "Invalid command");
    conn.write_all(format!("{cmd}\n").as_bytes()).await?;
    let size = conn.read_u32_le().await? as usize;
    ensure!(size <= LIMIT, "Invalid response");
    let mut buf = vec![0; size];
    conn.read_exact(&mut buf).await?;
    let data: Value = serde_json::from_slice(&buf)?;
    if let Some(err) = data["error"].as_str() {
        anyhow::bail!("{err}")
    }
    println!("{data}");
    Ok(())
}

pub async fn follow() -> Result<()> {
    let state = State::default();
    let changed = Arc::new(tokio::sync::Notify::new());
    tokio::spawn(events(state.revision.clone(), Some(changed.clone())));
    let mut last: Option<Arc<Vec<u8>>> = None;
    let mut out = tokio::io::stdout();
    loop {
        let frame = state.inventory(true).await?;
        if last.as_ref() != Some(&frame) {
            out.write_all(&frame[4..]).await?;
            out.write_all(b"\n").await?;
            out.flush().await?;
            last = Some(frame);
        }
        let _ = timeout(Duration::from_secs(30), changed.notified()).await;
        sleep(Duration::from_millis(60)).await;
    }
}
pub async fn parallel(args: &[String]) -> Result<()> {
    ensure!(
        args.len() >= 2 && !args[0].is_empty(),
        "Expected PROJECT SERVICE [SERVICE ...]"
    );
    let state = Arc::new(State::default());
    let snapshot: Value = serde_json::from_slice(&state.inventory(true).await?[4..])?;
    let rows = snapshot["items"].as_array().context("Missing items")?;
    let mut ids = std::collections::BTreeSet::new();
    for name in &args[1..] {
        let matches = rows
            .iter()
            .filter(|r| r["Project"] == args[0] && r["Service"] == *name)
            .collect::<Vec<_>>();
        ensure!(
            !name.is_empty() && !matches.is_empty(),
            "Missing service {name}"
        );
        for row in matches {
            if row["State"] == "running" {
                continue;
            }
            ensure!(
                row["State"] == "created" || row["State"] == "exited",
                "Cannot start {name}"
            );
            ids.insert(row["ID"].as_str().context("Missing ID")?.to_owned());
        }
    }
    let mut jobs = tokio::task::JoinSet::new();
    let mut failed = false;
    let mut pending = ids.into_iter();
    loop {
        while !failed && jobs.len() < 4 {
            let Some(id) = pending.next() else { break };
            let s = state.clone();
            jobs.spawn(async move {
                let result = s.handle(&format!("native-start {id}")).await;
                (id, result)
            });
        }
        let Some(result) = jobs.join_next().await else {
            break;
        };
        match result? {
            (_, Ok(v)) => println!("{v}"),
            (id, Err(e)) => {
                failed = true;
                eprintln!("{id}: {e}");
            }
        }
    }
    ensure!(
        !failed,
        "Partial start. Inspect the project before retrying."
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn native_fields() {
        let line = format!(
            "{}\t\"demo\"\t\"\"\t\"web\"",
            json!({"ID":"b".repeat(64),"Status":"Up","Names":"a","Labels":"secret","Command":"private"})
        );
        let row = native_row(&line).unwrap();
        assert_eq!(row["Project"], "demo");
        assert_eq!(row["Service"], "web");
        assert_eq!(row["State"], "running");
        assert!(row.get("Labels").is_none() && row.get("Command").is_none());
        assert!(native_row("{}").is_err());
    }
}
