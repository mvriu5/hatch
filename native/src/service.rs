use super::*;
#[cfg(feature = "docker-compat")]
use http_body_util::{BodyExt, Full, Limited};
#[cfg(feature = "docker-compat")]
use hyper::{Request, body::Bytes, client::conn::http1};
#[cfg(feature = "docker-compat")]
use hyper_util::rt::TokioIo;
use std::{
    collections::HashMap,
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

#[path = "service_inventory.rs"]
pub(crate) mod catalog;
use catalog::{Changes, Index};

const SOCKET: &str = "/run/hatch/api.sock";
const LIMIT: usize = 16 * 1024 * 1024;
const NAME_HINT_LIMIT: usize = 512;
#[cfg(feature = "docker-compat")]
type Tx = http1::SendRequest<Full<Bytes>>;
#[derive(Default)]
struct Cache {
    entry: Option<(Instant, u64, Arc<Vec<u8>>)>,
}
#[derive(Default)]
struct TaskCache {
    snapshot: Cache,
    running: Arc<Value>,
}
#[derive(Default)]
struct State {
    core_only: bool,
    #[cfg(feature = "docker-compat")]
    docker: Mutex<Option<Tx>>,
    #[cfg(feature = "docker-compat")]
    inventory: Mutex<Cache>,
    native: Mutex<Cache>,
    index: Mutex<Option<(Instant, u64, Arc<Index>)>>,
    direct_reads: AtomicU64,
    name_hints: Mutex<HashMap<String, String>>,
    name_hits: AtomicU64,
    task_cache: Mutex<TaskCache>,
    core_stamp: Mutex<Option<std::time::SystemTime>>,
    revision: Arc<AtomicU64>,
    hits: AtomicU64,
    requests: AtomicU64,
}
impl State {
    fn new(restricted: bool) -> Arc<Self> {
        Arc::new(Self {
            core_only: restricted || !cfg!(feature = "docker-compat"),
            ..Default::default()
        })
    }
    #[cfg(feature = "docker-compat")]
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
    async fn index(&self) -> Result<Arc<Index>> {
        let mut index = self.index.lock().await;
        let generation = self.generation().await;
        if let Some((time, g, rows)) = &*index
            && *g == generation
            && time.elapsed() < Duration::from_secs(2)
        {
            self.hits.fetch_add(1, Ordering::Relaxed);
            return Ok(rows.clone());
        }
        let rows = tokio::task::spawn_blocking(|| core::rows().map(Index::new)).await??;
        let rows = Arc::new(rows);
        *index = Some((Instant::now(), generation, rows.clone()));
        Ok(rows)
    }
    async fn resolve(&self, key: &str) -> Result<Option<String>> {
        self.resolve_with(key, core::matches_name, core::resolve)
            .await
    }

    /// State changes invalidate inventory snapshots, but typically leave the
    /// container name intact. Treat both caches as hints only. The metadata on
    /// disk must still bind the requested name to the same full container ID.
    async fn resolve_with(
        &self,
        key: &str,
        matches: impl FnOnce(&str, &str) -> bool,
        lookup: impl FnOnce(&str) -> Result<Option<String>>,
    ) -> Result<Option<String>> {
        if !identity::routable_name(key) {
            // In particular, ID prefixes still require an ambiguity check.
            return lookup(key);
        }
        let remembered = self.name_hints.lock().await.get(key).cloned();
        let candidate = remembered.or_else(|| {
            self.index
                .try_lock()
                .ok()?
                .as_ref()?
                .2
                .by_name(key)
                .map(str::to_owned)
        });
        // Neither metadata I/O nor a full fallback scan holds a cache lock.
        if let Some(id) = candidate
            && identity::full_id(&id)
            && matches(&id, key)
        {
            self.name_hits.fetch_add(1, Ordering::Relaxed);
            return Ok(Some(id));
        }
        let current = lookup(key)?;
        let mut hints = self.name_hints.lock().await;
        if let Some(id) = &current {
            if hints.len() >= NAME_HINT_LIMIT
                && !hints.contains_key(key)
                && let Some(victim) = hints.keys().next().cloned()
            {
                hints.remove(&victim);
            }
            hints.insert(key.to_owned(), id.clone());
        } else {
            hints.remove(key);
        }
        Ok(current)
    }
    async fn snapshot(&self, cmd: &str) -> Result<Arc<Vec<u8>>> {
        if cmd != "tasks" {
            ensure!(
                !self.core_only || cmd == "native",
                "Docker inventory disabled in Core-only sessions"
            );
            return self.inventory(cmd == "native").await;
        }
        Ok(self.tasks().await?.0)
    }
    async fn tasks(&self) -> Result<(Arc<Vec<u8>>, Arc<Value>)> {
        let mut cache = self.task_cache.lock().await;
        let generation = self.generation().await;
        if let Some((time, g, value)) = &cache.snapshot.entry
            && *g == generation
            && time.elapsed() < Duration::from_millis(100)
        {
            self.hits.fetch_add(1, Ordering::Relaxed);
            return Ok((value.clone(), cache.running.clone()));
        }
        let tasks = core::tasks()?;
        let running = Arc::new(
            json!({"ids":tasks.iter().filter(|v|v["status"]==2).map(|v|v["id"].clone()).collect::<Vec<_>>()}),
        );
        let data = json!({"tasks":tasks});
        let mut bytes = Vec::new();
        wire::reply(&mut bytes, &data, LIMIT).await?;
        let frame = Arc::new(bytes);
        cache.snapshot.entry = Some((Instant::now(), generation, frame.clone()));
        cache.running = running.clone();
        Ok((frame, running))
    }
    async fn inventory(&self, native: bool) -> Result<Arc<Vec<u8>>> {
        let mut cache = if native {
            self.native.lock().await
        } else {
            #[cfg(not(feature = "docker-compat"))]
            anyhow::bail!("No Docker inventory in this build");
            #[cfg(feature = "docker-compat")]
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
            let index = self.index().await?;
            json!({"version":1,"source":"Hatch","items":index.rows})
        } else {
            #[cfg(not(feature = "docker-compat"))]
            unreachable!();
            #[cfg(feature = "docker-compat")]
            {
                let rows = self.docker("GET", "/containers/json?all=1").await?;
                let items = rows
                    .as_array()
                    .context("Missing Docker inventory")?
                    .iter()
                    .map(inventory::row)
                    .collect::<Result<Vec<_>>>()?;
                json!({"version":1,"source":"Ubuntu","items":items})
            }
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
            if let Some(id) = self.resolve(key).await? {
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
                    "ping"
                        | "features"
                        | "metrics"
                        | "core-running"
                        | "running"
                        | "gateway"
                        | "doctor"
                )
                || cmd.starts_with("insights "),
            "Unsupported in Core-only session"
        );
        match cmd {
            // The Windows Docker client pairs this query with client start.
            // Native lists use tasks and never need the Docker socket.
            #[cfg(feature = "docker-compat")]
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
            "running" | "core-running" => Ok((*self.tasks().await?.1).clone()),
            "ping" => Ok(json!({"version":1,"ready":true})),
            "features" => Ok(json!({"exec":true,"coreOnly":self.core_only})),

            "metrics" => Ok(
                json!({"coreOnly":self.core_only,"linuxPid":std::process::id(),"directReads":self.direct_reads.load(Ordering::Relaxed),"nameHits":self.name_hits.load(Ordering::Relaxed),"requests":self.requests.load(Ordering::Relaxed),"hits":self.hits.load(Ordering::Relaxed),"revision":self.revision.load(Ordering::Relaxed)}),
            ),
            _ if let Some(result) = crate::gateway::protocol(cmd).await => result,
            #[cfg(not(feature = "docker-compat"))]
            _ => anyhow::bail!("Unknown command"),
            #[cfg(feature = "docker-compat")]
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
const SIZE: usize = 4 * 1024 * 1024;
#[derive(Default)]
struct Output(Vec<u8>);
impl std::io::Write for Output {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > SIZE - self.0.len() {
            return Err(std::io::Error::other("Output too large for inventory pipe"));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
/// Only absolute, read-only operations can share this process. CWD-dependent
/// commands must still run in a child. Never redirect the session's stdout.
async fn read_direct(state: &State, args: &[String]) -> Result<Option<Value>> {
    let core = args.first().is_some_and(|a| a == "core");
    let args = &args[usize::from(core)..];
    let args = if !core && args.first().is_some_and(|a| a == "container") {
        &args[1..]
    } else {
        args
    };
    let mut output = Output::default();
    match args {
        [op, rest @ ..] if matches!(op.as_str(), "ps" | "list" | "ls") => {
            let index = state.index().await?;
            core::cli::write_rows(&mut output, rest, core, &index.rows)?;
        }
        [op, rest @ ..] if op == "inspect" => {
            let options = rest.to_vec();
            output = tokio::task::spawn_blocking(move || {
                core::cli::write_inspect(&mut output, &options)?;
                Ok::<_, anyhow::Error>(output)
            })
            .await??;
        }
        [op] if op == "images" => {
            output = tokio::task::spawn_blocking(move || {
                core::cli::write_images(&mut output)?;
                Ok::<_, anyhow::Error>(output)
            })
            .await??;
        }
        [kind, verb, flags @ ..]
            if matches!(kind.as_str(), "network" | "volume")
                && verb == "ls"
                && (flags.is_empty() || flags == ["-q"]) =>
        {
            let kind = kind.clone();
            output = tokio::task::spawn_blocking(move || {
                core::cli::write_resources(&mut output, &kind)?;
                Ok::<_, anyhow::Error>(output)
            })
            .await??;
        }
        _ => return Ok(None),
    }
    state.direct_reads.fetch_add(1, Ordering::Relaxed);
    Ok(Some(
        json!({"code":0,"stdout":String::from_utf8(output.0)?,"stderr":""}),
    ))
}
/// Run a bounded command and return its complete output.
async fn execute(state: &State, body: &[u8]) -> Result<Value> {
    let request: Value = serde_json::from_slice(body)?;
    let args: Vec<String> = serde_json::from_value(request["args"].clone())?;
    let kind = quick::kind(&args).context("Unsupported request")?;
    if kind == quick::Kind::Read {
        match read_direct(state, &args).await {
            Ok(Some(result)) => return Ok(result),
            Err(_) => return Ok(json!({"declined":true})),
            Ok(None) => {}
        }
    }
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
    let state = State::new(core_only);
    stream(tokio::io::stdin(), tokio::io::stdout(), state, true).await
}
pub async fn daemon(restricted: bool) -> Result<()> {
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
    let state = State::new(restricted);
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
    let state = State::new(true);
    let mut last: Option<Arc<Vec<u8>>> = None;
    let mut out = tokio::io::stdout();
    loop {
        let watch = Changes::watch(Path::new(core::BASE));
        let frame = state.inventory(true).await?;
        if last.as_ref() != Some(&frame) {
            out.write_all(&frame[4..]).await?;
            out.write_all(b"\n").await?;
            out.flush().await?;
            last = Some(frame);
        }
        match watch {
            Ok(events) => {
                // Backstop missed state transitions, deleted watches and queue overflow.
                if let Ok(Err(_)) = timeout(Duration::from_secs(5), events.changed()).await {
                    sleep(Duration::from_millis(350)).await;
                }
                state.revision.fetch_add(1, Ordering::Release);
            }
            Err(_) => sleep(Duration::from_millis(350)).await,
        }
    }
}
pub async fn parallel(args: &[String]) -> Result<()> {
    ensure!(
        args.len() >= 2 && !args[0].is_empty(),
        "Expected PROJECT SERVICE [SERVICE ...]"
    );
    let state = State::new(true);
    let index = state.index().await?;
    let mut ids = std::collections::BTreeSet::new();
    for name in &args[1..] {
        for row in index.members(&args[0], name)? {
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
    #[tokio::test]
    async fn names_are_rechecked_across_revisions_and_reassignment() -> Result<()> {
        let state = State::new(true);
        let old = "a".repeat(64);
        let new = "b".repeat(64);
        let first = state
            .resolve_with(
                "web",
                |_, _| panic!("cold cache"),
                |_| Ok(Some(old.clone())),
            )
            .await?;
        assert_eq!(first.as_ref(), Some(&old));
        state.revision.fetch_add(1, Ordering::Release);
        let hit = state
            .resolve_with(
                "web",
                |id, name| id == old && name == "web",
                |_| panic!("unnecessary scan"),
            )
            .await?;
        assert_eq!(hit.as_ref(), Some(&old));
        let moved = state
            .resolve_with(
                "web",
                |id, name| id == new && name == "web",
                |_| Ok(Some(new.clone())),
            )
            .await?;
        assert_eq!(moved.as_ref(), Some(&new));
        let removed = state
            .resolve_with(
                "web",
                |id, _| {
                    assert_eq!(id, new);
                    false
                },
                |_| Ok(None),
            )
            .await?;
        assert!(removed.is_none());
        assert!(state.name_hints.lock().await.is_empty());
        assert_eq!(state.name_hits.load(Ordering::Relaxed), 1);
        Ok(())
    }

    #[tokio::test]
    async fn name_hints_are_bounded() -> Result<()> {
        let state = State::new(true);
        for n in 0..NAME_HINT_LIMIT + 8 {
            state
                .resolve_with(
                    &format!("app-{n}"),
                    |_, _| false,
                    |_| Ok(Some(format!("{n:064x}"))),
                )
                .await?;
        }
        assert_eq!(state.name_hints.lock().await.len(), NAME_HINT_LIMIT);
        Ok(())
    }

    #[tokio::test]
    async fn stale_inventory_and_ambiguous_prefixes_do_not_select_a_target() -> Result<()> {
        let state = State::new(true);
        let old = "a".repeat(64);
        let prefix = &old[..12];
        let index = Index::new(vec![
            json!({"Names":"web","ID":old}),
            json!({"Names":prefix,"ID":old}),
        ]);
        *state.index.lock().await = Some((Instant::now(), 0, Arc::new(index)));
        assert!(
            state
                .resolve_with(
                    "web",
                    |id, _| {
                        assert_eq!(id, old);
                        false
                    },
                    |_| Ok(None)
                )
                .await?
                .is_none()
        );
        let ambiguous = state
            .resolve_with(
                prefix,
                |_, _| panic!("prefix treated as name"),
                |_| anyhow::bail!("Ambiguous container prefix"),
            )
            .await;
        assert!(ambiguous.is_err());
        Ok(())
    }
    #[tokio::test]
    async fn core_session_refuses_docker() {
        let state = State::new(true);
        assert!(state.snapshot("inventory").await.is_err());
        assert!(
            state
                .handle(&format!("start {}", "0".repeat(64)))
                .await
                .is_err()
        );
        assert_eq!(
            State::new(false).core_only,
            !cfg!(feature = "docker-compat")
        );
    }
    #[tokio::test]
    async fn direct_listing_matches_both_cli_formats() -> Result<()> {
        let state = State::new(true);
        let id = "a".repeat(64);
        let index = Index::new(vec![
            json!({"ID":id,"State":"running","Names":"web","Status":"Up","Image":"nginx"}),
        ]);
        *state.index.lock().await =
            Some((Instant::now(), state.generation().await, Arc::new(index)));
        let query = |args: Value| serde_json::to_vec(&json!({"args":args})).unwrap();
        let listed = execute(&state, &query(json!(["core", "ps", "-aq"]))).await?;
        assert_eq!(listed["stdout"], format!("{id}\n"));
        let formatted = execute(
            &state,
            &query(json!(["container", "ls", "--format", "{{.Names}}"])),
        )
        .await?;
        assert_eq!(formatted["stdout"], "web\n");
        assert_eq!(state.direct_reads.load(Ordering::Relaxed), 2);
        assert_eq!(
            execute(&state, &query(json!(["compose", "ps"]))).await?["declined"],
            true
        );
        Ok(())
    }
}
