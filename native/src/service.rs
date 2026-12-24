use super::*;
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
    inventory: Mutex<Cache>,
    native: Mutex<Cache>,
    task_cache: Mutex<Cache>,
    core_stamp: Mutex<Option<std::time::SystemTime>>,
    revision: Arc<AtomicU64>,
    hits: AtomicU64,
    requests: AtomicU64,
}
impl State {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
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
        let tasks = core::tasks()?;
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
            let items = core::rows()?;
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
                // Requests end after 25 seconds. A slower stop needs its own process.
                if verb == "core-stop" && core::grace(&id)? > Duration::from_secs(15) {
                    return Ok(json!({"declined":true}));
                }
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
            anyhow::bail!("Unknown Hatch container");
        }
        ensure!(
            !self.core_only
                || matches!(
                    cmd,
                    "ping" | "features" | "metrics" | "core-running" | "running"
                ),
            "Unsupported in Core-only session"
        );
        match cmd {
            // The Windows Docker client pairs this query with client start.
            // Native lists use tasks and never need the Docker socket.
            "running" if !self.core_only => {
                let containers = self.docker("GET", "/containers/json").await?;
                let ids = containers
                    .as_array()
                    .context("Expected Docker container list")?
                    .iter()
                    .filter(|v| v["State"] == "running")
                    .map(id)
                    .collect::<Result<Vec<_>>>()?;
                Ok(json!({"ids":ids}))
            }
            "running" | "core-running" => Ok(
                json!({"ids":core::tasks()?.iter().filter(|v|v["status"]==2).map(|v|v["id"].clone()).collect::<Vec<_>>()}),
            ),
            "ping" => Ok(json!({"version":1,"ready":true})),
            "features" => Ok(json!({"exec":true,"coreOnly":self.core_only})),

            "metrics" => Ok(
                json!({"coreOnly":self.core_only,"linuxPid":std::process::id(),"requests":self.requests.load(Ordering::Relaxed),"hits":self.hits.load(Ordering::Relaxed),"revision":self.revision.load(Ordering::Relaxed)}),
            ),
            _ if let Some(result) = crate::gateway::protocol(cmd).await => result,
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
/// The Linux view of the caller's Windows directory.
fn folder(raw: &str) -> Option<std::path::PathBuf> {
    let (drive, rest) = raw.split_once(":\\")?;
    let letter = drive.chars().next().filter(char::is_ascii_alphabetic)?;
    let path = Path::new("/mnt")
        .join(letter.to_ascii_lowercase().to_string())
        .join(rest.replace('\\', "/"));
    (drive.len() == 1 && path.is_dir()).then_some(path)
}
/// Run one short command in its own process and return its complete output.
async fn execute(state: &State, body: &[u8]) -> Result<Value> {
    const SIZE: usize = 4 * 1024 * 1024;
    let request: Value = serde_json::from_slice(body)?;
    let args: Vec<String> = serde_json::from_value(request["args"].clone())?;
    let kind = quick::kind(&args).context("Unsupported request")?;
    let Some(cwd) = request["cwd"].as_str().and_then(folder) else {
        return Ok(json!({"declined":true}));
    };
    let mut cmd = tokio::process::Command::new("/proc/self/exe");
    if state.core_only {
        cmd.arg("--core-only");
    }
    let out = cmd
        .args(&args)
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .output()
        .await?;
    if kind == quick::Kind::Change {
        state.revision.fetch_add(1, Ordering::Release);
    } else if out.stdout.len() + out.stderr.len() > SIZE
        || std::str::from_utf8(&out.stdout).is_err()
        || std::str::from_utf8(&out.stderr).is_err()
    {
        // The caller repeats the query with a direct connection.
        return Ok(json!({"declined":true}));
    }
    Ok(json!({
        "code": out.status.code().unwrap_or(1),
        "stdout": String::from_utf8_lossy(&out.stdout),
        "stderr": String::from_utf8_lossy(&out.stderr),
    }))
}
/// Continue with the new program after an update replaced this one. The
/// service keeps its pipes, so it does not have to restart.
fn renew() {
    let Ok(path) = std::fs::read_link("/proc/self/exe") else {
        return;
    };
    let Some(path) = path.to_str().and_then(|p| p.strip_suffix(" (deleted)")) else {
        return;
    };
    if Path::new(path).is_file() {
        // Only returns if the new program cannot start.
        let _ = std::process::Command::new(path)
            .args(std::env::args_os().skip(1))
            .exec();
    }
}
async fn stream<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    r: R,
    mut w: W,
    state: Arc<State>,
    own_process: bool,
) -> Result<()> {
    let mut reader = tokio::io::BufReader::with_capacity(256, r);
    let mut line = Vec::with_capacity(97);
    let mut served = false;
    loop {
        // Between two requests no input is pending and all output is sent.
        if own_process && served && reader.buffer().is_empty() {
            renew();
        }
        served = true;
        if !wire::command(&mut reader, &mut line).await? {
            break;
        }
        let cmd = std::str::from_utf8(&line)?;
        if let Some(size) = cmd.strip_prefix("core-exec ") {
            let size: usize = size.parse()?;
            ensure!(size <= wire::BODY, "Oversized request");
            let mut body = vec![0; size];
            reader.read_exact(&mut body).await?;
            state.requests.fetch_add(1, Ordering::Relaxed);
            let reply = match timeout(Duration::from_secs(25), execute(&state, &body)).await {
                Ok(Ok(data)) => data,
                Ok(Err(e)) => json!({"error":e.to_string()}),
                Err(_) => json!({"error":"Request timeout"}),
            };
            wire::reply(&mut w, &reply, LIMIT).await?;
            continue;
        }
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
fn resume() {
    std::thread::spawn(|| {
        if let Err(e) = core::resume() {
            eprintln!("Resume: {e:#}");
        }
    });
}
pub async fn session(core_only: bool) -> Result<()> {
    core::device_cache::init();
    resume();
    let state = if core_only {
        Arc::new(State {
            core_only: true,
            ..Default::default()
        })
    } else {
        State::new()
    };
    stream(tokio::io::stdin(), tokio::io::stdout(), state, true).await
}
pub async fn daemon() -> Result<()> {
    core::device_cache::init();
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
    resume();
    let state = State::new();
    let slots = Arc::new(Semaphore::new(32));
    loop {
        let (mut socket, _) = listener.accept().await?;
        if let Ok(permit) = slots.clone().try_acquire_owned() {
            let state = state.clone();
            tokio::spawn(async move {
                let _permit = permit;
                let (r, w) = socket.split();
                let _ = timeout(Duration::from_secs(45), stream(r, w, state, false)).await;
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
        sleep(Duration::from_millis(350)).await;
    }
}
pub async fn parallel(args: &[String]) -> Result<()> {
    ensure!(
        args.len() >= 2 && !args[0].is_empty(),
        "Expected PROJECT SERVICE [SERVICE ...]"
    );
    let state = Arc::new(State {
        core_only: true,
        ..State::default()
    });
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
