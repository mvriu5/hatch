//! Local-only HTTP interface to Core. The separate Windows inventory protocol
//! continues to use its own socket and never speaks HTTP.
use super::*;
use http_body_util::{BodyExt, Full, Limited};
use hyper::{
    Request, Response, StatusCode, Uri,
    body::{Bytes, Incoming},
    server::conn::http1,
    service::service_fn,
};
use hyper_util::rt::TokioIo;
use serde::Deserialize;
use std::{
    collections::{BTreeMap, VecDeque},
    convert::Infallible,
    os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt},
    sync::{Arc, Mutex},
};
use tokio::{net::UnixListener, sync::Semaphore, time::timeout};

#[path = "core_api_build.rs"]
mod build_api;
#[path = "core_api_resources.rs"]
mod catalog_api;
#[path = "core_api_docker.rs"]
mod docker;
#[path = "core_api_exec.rs"]
mod exec;

type Payload = http_body_util::combinators::UnsyncBoxBody<Bytes, std::io::Error>;
type Reply = Response<Payload>;

fn full(bytes: Bytes) -> Payload {
    Full::new(bytes)
        .map_err(|never| match never {})
        .boxed_unsync()
}

fn empty_body() -> Payload {
    full(Bytes::new())
}

struct Frames(tokio::sync::mpsc::Receiver<Bytes>);
impl hyper::body::Body for Frames {
    type Data = Bytes;
    type Error = std::io::Error;
    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<hyper::body::Frame<Bytes>, Self::Error>>> {
        self.0
            .poll_recv(cx)
            .map(|item| item.map(|b| Ok(hyper::body::Frame::data(b))))
    }
}

fn stream() -> (tokio::sync::mpsc::Sender<Bytes>, Reply) {
    let (tx, rx) = tokio::sync::mpsc::channel(16);
    let mut out = Response::new(Frames(rx).boxed_unsync());
    out.headers_mut()
        .insert("content-type", "application/json".parse().unwrap());
    (tx, out)
}

type Query<'a> = BTreeMap<&'a str, &'a str>;
const MAX_BODY: usize = 256 * 1024;

#[derive(Default)]
struct Journal {
    sequence: u64,
    records: VecDeque<Value>,
}

#[derive(Default, Clone)]
struct Events(Arc<Mutex<Journal>>, Arc<tokio::sync::Notify>);

impl Events {
    fn add(&self, action: &str, id: &str) {
        let mut log = self.0.lock().unwrap_or_else(|e| e.into_inner());
        log.sequence += 1;
        let n = log.sequence;
        if log.records.len() == 512 {
            log.records.pop_front();
        }
        log.records
            .push_back(json!({"sequence":n,"action":action,"id":id,"timeNano":time::OffsetDateTime::now_utc().unix_timestamp_nanos() as i64}));
        drop(log);
        self.1.notify_waiters();
    }
    fn since(&self, after: u64) -> Value {
        let log = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let first = log.sequence - log.records.len() as u64;
        json!({"cursor":log.sequence,"reset":after<first || after>log.sequence,
            "events":log.records.iter().filter(|v| v["sequence"].as_u64().unwrap_or(0)>after).collect::<Vec<_>>()})
    }
}

fn reply(status: u16, value: Value) -> Reply {
    let mut out = Response::new(if status == 204 || status == 304 {
        empty_body()
    } else {
        full(Bytes::from(value.to_string()))
    });
    *out.status_mut() = StatusCode::from_u16(status).expect("fixed status");
    out.headers_mut()
        .insert("content-type", "application/json".parse().unwrap());
    out
}
fn error(status: u16, msg: &str) -> Reply {
    reply(status, json!({"message":msg}))
}

fn query(raw: Option<&str>) -> Vec<(String, String)> {
    url::form_urlencoded::parse(raw.unwrap_or_default().as_bytes())
        .into_owned()
        .collect()
}
fn params(pairs: &[(String, String)]) -> Result<Query<'_>> {
    let mut q = BTreeMap::new();
    for (key, val) in pairs {
        ensure!(
            q.insert(key.as_str(), val.as_str()).is_none(),
            "Duplicate query parameter"
        );
    }
    Ok(q)
}
fn flag(q: &mut Query<'_>, key: &str, default: bool) -> Result<bool> {
    match q.remove(key) {
        None => Ok(default),
        Some("true" | "1") => Ok(true),
        Some("false" | "0") => Ok(false),
        _ => anyhow::bail!("Invalid {key}"),
    }
}
fn checked(q: &Query<'_>) -> Result<()> {
    ensure!(q.is_empty(), "Unsupported query parameter");
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "PascalCase")]
struct Container {
    image: String,
    name: Option<String>,
    cmd: Option<Vec<String>>,
    env: Option<Vec<String>>,
    labels: Option<BTreeMap<String, String>>,
    working_dir: Option<String>,
    user: Option<String>,
}
impl Container {
    fn args(self, query_name: Option<&str>) -> Result<Vec<String>> {
        ensure!(
            !self.image.is_empty() && !self.image.starts_with('-'),
            "Invalid image"
        );
        ensure!(
            self.name.is_none() || query_name.is_none(),
            "Duplicate name"
        );
        let mut args = Vec::new();
        if let Some(name) = query_name.or(self.name.as_deref()) {
            ensure!(identity::routable_name(name), "Invalid name");
            args.extend(["--name".to_string(), name.to_string()]);
        }
        if let Some(wd) = self.working_dir {
            args.extend(["--workdir".to_string(), wd]);
        }
        if let Some(user) = self.user {
            args.extend(["--user".to_string(), user]);
        }
        for pair in self.env.unwrap_or_default() {
            args.extend(["--env".to_string(), pair]);
        }
        for (k, v) in self.labels.unwrap_or_default() {
            ensure!(!k.contains('='), "Invalid label");
            args.extend(["--label".to_string(), format!("{k}={v}")]);
        }
        args.push(self.image);
        args.extend(self.cmd.unwrap_or_default());
        ensure!(
            args.iter().all(|a| !a.contains('\0')),
            "Invalid null character"
        );
        Ok(args)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "PascalCase")]
struct Pull {
    image: String,
}

fn docker_summary(row: &Value) -> Result<Value> {
    let id = row["ID"]
        .as_str()
        .filter(|id| identity::full_id(id))
        .context("Invalid id")?;
    let meta = read(&Path::new(BASE).join(id).join("meta"))?;
    let ports = meta["Publish"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|p| json!({"IP":p[3].as_str().unwrap_or("127.0.0.1"),"PrivatePort":p[1],"PublicPort":p[0],"Type":p[2].as_str().unwrap_or("tcp")}))
        .collect::<Vec<_>>();
    let name = row["Names"].as_str().context("Missing name")?;
    Ok(
        json!({"Id":id,"Names":[format!("/{name}")],"Image":row["Image"],
        "State":row["State"],"Status":row["Status"],"Ports":ports,"Labels":meta["Labels"], "Created":docker::created(id), "Command":docker::command(id)}),
    )
}

fn stats() -> Result<Value> {
    let mut out = vec![];
    for row in tasks()? {
        let Some(id) = row["id"].as_str().filter(|s| identity::full_id(s)) else {
            continue;
        };
        let dir = Path::new("/sys/fs/cgroup/hatch-core").join(id);
        let count = |file: &str| {
            fs::read_to_string(dir.join(file))
                .ok()?
                .trim()
                .parse::<u64>()
                .ok()
        };
        let usage = fs::read_to_string(dir.join("cpu.stat")).ok().and_then(|s| {
            s.lines()
                .find_map(|line| line.strip_prefix("usage_usec ")?.parse::<u64>().ok())
        });
        out.push(json!({"Id":id,"MemoryBytes":count("memory.current"),"Processes":count("pids.current"),"CpuUsec":usage}));
    }
    Ok(Value::Array(out))
}

fn route(method: &str, uri: &Uri, body: &[u8], events: &Events) -> Result<Reply> {
    if std::env::var_os("HATCH_TRACE_LIFECYCLE").is_none() {
        return route_inner(method, uri, body, events);
    }
    let start = Instant::now();
    let result = route_inner(method, uri, body, events);
    let parts: Vec<_> = uri.path().rsplit('/').take(3).collect();
    let op = match (method, parts.as_slice()) {
        ("POST", ["create", "containers", ..] | ["containers", "v1", ..]) => "create",
        ("POST", [op @ ("start" | "kill" | "stop"), _, "containers"]) => *op,
        ("GET", ["json", _, "containers"] | [_, "containers", "v1"]) => "inspect",
        _ => return result,
    };
    let status = result.as_ref().map_or(400, |r| r.status().as_u16());
    eprintln!(
        "lifecycle op={op} status={status} elapsed_us={}",
        start.elapsed().as_micros()
    );
    result
}

fn route_inner(method: &str, uri: &Uri, body: &[u8], events: &Events) -> Result<Reply> {
    let parts: Vec<_> = uri.path().split('/').skip(1).collect();
    let (native, path) = match parts.as_slice() {
        ["v1", rest @ ..] => (true, rest),
        [version, rest @ ..]
            if version
                .strip_prefix("v1.")
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())) =>
        {
            (false, rest)
        }
        other => (false, other),
    };
    let pairs = query(uri.query());
    let mut q = params(&pairs)?;
    if method == "GET" && native && path == ["build"] {
        checked(&q)?;
        return Ok(reply(200, build_api::capabilities()));
    }
    if method == "POST" && path == ["build", "prune"] {
        return build_api::prune(q, body, events);
    }
    if native && method == "POST" && matches!(path, ["networks" | "volumes"]) {
        return catalog_api::route(method, &[path[0], "create"], q, body, events);
    }
    if matches!(path.first(), Some(&"images" | &"networks" | &"volumes"))
        && (!native || path.len() > 1 && path != ["images", "pull"])
    {
        let decoded = path
            .iter()
            .map(|s| docker::decode(s))
            .collect::<Result<Vec<_>>>()?;
        let path = decoded.iter().map(String::as_str).collect::<Vec<_>>();
        return catalog_api::route(method, &path, q, body, events);
    }
    if !native
        && matches!(
            path,
            ["containers", "create"]
                | ["containers", "json"]
                | [
                    "containers",
                    _,
                    "stats" | "wait" | "kill" | "json" | "top" | "rename" | "update"
                ]
                | ["containers", "prune"]
                | ["events"]
                | ["info"]
        )
    {
        return docker::route(method, path, q, body, events);
    }
    if !native && method == "DELETE" {
        ensure!(!flag(&mut q, "link", false)?, "Cannot remove network links");
    }
    if !body.is_empty()
        && !matches!(
            (method, path, native),
            ("POST", ["containers"], true) | ("POST", ["images", "pull"], true)
        )
    {
        return Ok(error(400, "Unexpected request body"));
    }
    let result = match (method, path, native) {
        ("GET" | "HEAD", ["_ping"], false) => {
            checked(&q)?;
            let mut res = Response::new(full(Bytes::from_static(b"OK")));
            res.headers_mut()
                .insert("content-type", "text/plain".parse().unwrap());
            return Ok(res);
        }
        ("GET", ["version"], _) => {
            json!({"Version":env!("CARGO_PKG_VERSION"),"Os":"linux","Arch":"amd64","Platform":{"Name":"Hatch Core"},"Compatibility":"subset","ApiVersion":docker::API,"MinAPIVersion":"1.40","Components":[{"Name":"Engine","Version":env!("CARGO_PKG_VERSION"),"Details":{"ApiVersion":docker::API,"MinAPIVersion":"1.40","Os":"linux","Arch":"amd64"}}]})
        }
        ("GET", ["containers"], true) => {
            let all = flag(&mut q, "all", true)?;
            let mut out = vec![];
            for row in rows()? {
                if all || matches!(row["State"].as_str(), Some("running" | "paused")) {
                    out.push(row);
                }
            }
            Value::Array(out)
        }
        ("POST", ["containers"], true) => {
            let req: Container = serde_json::from_slice(body)?;
            let args = req.args(q.remove("name"))?;
            checked(&q)?;
            let id = image::create_for(&args, None)?;
            events.add("create", &id);
            return Ok(reply(201, json!({"Id":id,"Warnings":[]})));
        }
        ("GET", ["containers", key], true) => {
            let Some(id) = resolve(key)? else {
                return Ok(error(404, "Unknown container"));
            };
            cli::inspect(&id)?
        }
        ("POST", ["containers", key, op], _)
            if matches!(*op, "start" | "stop" | "restart" | "pause" | "unpause") =>
        {
            let limit = if matches!(*op, "stop" | "restart") {
                q.remove("t").map(policy::stop_timeout).transpose()?
            } else {
                None
            };
            checked(&q)?;
            let Some(id) = resolve(key)? else {
                return Ok(error(404, "Unknown container"));
            };
            let changed = if *op == "start" {
                api_start(&id)
            } else if *op == "stop" && state(&Path::new(BASE).join(&id))?["Running"] != true {
                Ok(false)
            } else {
                change(op, &id, limit).map(|_| true)
            };
            match changed {
                Ok(false) => return Ok(reply(if native { 204 } else { 304 }, Value::Null)),
                Err(e) => return Ok(error(409, &e.to_string())),
                Ok(true) => {}
            }
            events.add(op, &id);
            return Ok(reply(204, Value::Null));
        }
        ("DELETE", ["containers", key], _) => {
            let force = flag(&mut q, "force", false)?;
            let volumes = !native && flag(&mut q, "v", false)?;
            checked(&q)?;
            let Some(id) = resolve(key)? else {
                return Ok(error(404, "Unknown container"));
            };
            let op = match (force, volumes) {
                (true, true) => "force-rm-volumes",
                (true, false) => "force-rm",
                (false, true) => "rm-volumes",
                (false, false) => "rm",
            };
            if let Err(e) = mutate(op, &id) {
                return Ok(error(409, &e.to_string()));
            }
            events.add("remove", &id);
            return Ok(reply(204, Value::Null));
        }
        ("GET", ["images"], true) => {
            let mut out = vec![];
            for (_, item) in entries(IMAGES, "image")? {
                if let Some(name) = item["ref"].as_str() {
                    let info = &item["info"][0];
                    out.push(json!({"Id":info["Id"],"RepoTags":[name],"RepoDigests":info["RepoDigests"]}));
                }
            }
            Value::Array(out)
        }
        ("POST", ["images", "pull"], true) => {
            checked(&q)?;
            let req: Pull = serde_json::from_slice(body)?;
            ensure!(
                !req.image.is_empty() && req.image.len() <= 512 && !req.image.starts_with('-'),
                "Invalid image"
            );
            image::pull(&req.image)?;
            events.add("pull", &req.image);
            json!({"Image":req.image})
        }
        ("GET", [kind @ ("networks" | "volumes")], true) => {
            let resource = if *kind == "networks" {
                "network"
            } else {
                "volume"
            };
            let items = resources::names(resource)?
                .iter()
                .map(|name| resources::info(resource, name))
                .collect::<Result<Vec<_>>>()?;
            Value::Array(items)
        }
        ("GET", ["stats"], true) => stats()?,
        ("GET", ["events"], true) => events.since(q.remove("after").unwrap_or("0").parse()?),
        _ => return Ok(error(404, "Unsupported Hatch endpoint")),
    };
    checked(&q)?;
    Ok(reply(200, result))
}

async fn handle(req: Request<Incoming>, events: Events) -> Result<Reply, Infallible> {
    let mut response = dispatch_http(req, events).await?;
    let headers = response.headers_mut();
    headers.insert("Api-Version", docker::API.parse().unwrap());
    headers.insert("Ostype", "linux".parse().unwrap());
    headers.insert("Builder-Version", "1".parse().unwrap());
    headers.insert("Docker-Experimental", "false".parse().unwrap());
    Ok(response)
}
async fn dispatch_http(req: Request<Incoming>, events: Events) -> Result<Reply, Infallible> {
    let segments: Vec<_> = req.uri().path().split('/').skip(1).collect();
    let path = match segments.as_slice() {
        [v, rest @ ..] if v.starts_with("v1.") => {
            if !v[3..]
                .parse::<u16>()
                .is_ok_and(|n| (40..=docker::MAX_MINOR).contains(&n))
            {
                return Ok(error(400, "Unsupported API version"));
            }
            rest
        }
        rest => rest,
    };
    if matches!(
        path,
        ["containers", _, "exec" | "attach" | "logs"] | ["exec", ..]
    ) {
        return exec::handle(req).await;
    }
    if req.method() == hyper::Method::POST {
        match path {
            ["build"] | ["v1", "build"] => return Ok(build_api::handle(req, events).await),
            ["images", "load"] | ["v1", "images", "load"] => {
                return Ok(catalog_api::load(req, events).await);
            }
            ["grpc" | "session"] => {
                return Ok(error(
                    501,
                    "Hatch Core accepts tar builds. Use hatch build or DOCKER_BUILDKIT=0 docker build",
                ));
            }
            _ => {}
        }
    }
    let (head, body) = req.into_parts();
    let body = match timeout(
        Duration::from_secs(10),
        Limited::new(body, MAX_BODY).collect(),
    )
    .await
    {
        Ok(Ok(data)) => data.to_bytes(),
        Ok(Err(_)) => return Ok(error(413, "Invalid or oversized body")),
        Err(_) => return Ok(error(408, "Body timeout")),
    };
    let result =
        tokio::task::spawn_blocking(move || route(head.method.as_str(), &head.uri, &body, &events))
            .await;
    Ok(match result {
        Ok(Ok(res)) => res,
        Ok(Err(e)) => error(400, &e.to_string()),
        Err(_) => error(500, "Core request failed"),
    })
}

fn listener(dir: &Path) -> Result<(UnixListener, File)> {
    mkdir(dir)?;
    let meta = fs::symlink_metadata(dir)?;
    ensure!(
        meta.is_dir() && meta.uid() == 0 && meta.mode() & 0o077 == 0,
        "Use a private root-owned runtime directory"
    );
    // The lock covers stale socket cleanup and the whole lifetime of the server.
    let guard = File::open(dir)?;
    guard.try_lock().context("Hatch API already running")?;
    let path = dir.join("api.sock");
    if let Ok(meta) = fs::symlink_metadata(&path) {
        ensure!(
            meta.file_type().is_socket() && meta.uid() == 0,
            "Unexpected API socket path"
        );
        fs::remove_file(&path)?;
    }
    let socket = UnixListener::bind(&path)?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    Ok((socket, guard))
}

async fn serve() -> Result<()> {
    let dir = Path::new(LIVE);
    let (socket, _guard) = listener(dir)?;
    device_cache::init();
    let slots = Arc::new(Semaphore::new(32));
    let events = Events::default();
    eprintln!("Hatch API listening on {LIVE}/api.sock");
    loop {
        let slot = slots.clone().acquire_owned().await?;
        let (stream, _) = socket.accept().await?;
        if !stream.peer_cred().is_ok_and(|cred| cred.uid() == 0) {
            continue;
        }
        let journal = events.clone();
        tokio::spawn(async move {
            let _slot = slot;
            let connection = http1::Builder::new()
                .max_buf_size(32768)
                .serve_connection(
                    TokioIo::new(stream),
                    service_fn(move |req| handle(req, journal.clone())),
                )
                .with_upgrades();
            let _ = timeout(Duration::from_secs(900), connection).await;
        });
    }
}

// std::io::copy can choose splice on Linux. A subsequent blocking splice
// from the Unix socket can hold the output pipe lock while the client is
// waiting to read the previous response. Use explicit reads and writes.
fn relay_bytes(mut from: impl std::io::Read, mut to: impl std::io::Write) -> std::io::Result<()> {
    let mut buffer = [0; 16384];
    loop {
        match from.read(&mut buffer) {
            Ok(0) => return Ok(()),
            Ok(n) => to.write_all(&buffer[..n])?,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}

async fn dial_stdio() -> Result<()> {
    use std::{io, net::Shutdown, os::fd::AsFd};
    // This process owns exactly one connection. Copy on the two existing
    // threads instead of allocating and scheduling a channel item per read.
    let socket = tokio::net::UnixStream::connect(Path::new(LIVE).join("api.sock"))
        .await
        .context("Start hatch api serve first")?;
    ensure!(socket.peer_cred()?.uid() == 0, "Unexpected API owner");
    let socket = socket.into_std()?;
    socket.set_nonblocking(false)?;
    let mut tx = socket.try_clone()?;
    // Use the raw stdout descriptor to avoid line buffering binary replies.
    let output = File::from(io::stdout().as_fd().try_clone_to_owned()?);
    // A detached stdin reader lets us exit immediately on server disconnect.
    std::thread::spawn(move || {
        let how = match relay_bytes(io::stdin().lock(), &mut tx) {
            Ok(_) => Shutdown::Write,
            Err(_) => Shutdown::Both,
        };
        let _ = tx.shutdown(how);
    });
    Ok(relay_bytes(socket, output)?)
}

pub fn run(args: &[String]) -> Result<()> {
    let dial = args == ["dial-stdio"];
    let ports = args == ["port-stdio"];
    ensure!(
        args == ["serve"] || dial || ports,
        "Use hatch api serve, dial-stdio or port-stdio"
    );
    // CLI dispatch is synchronous and may already be running inside Tokio.
    std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(16)
            .build()?
            .block_on(async {
                if dial {
                    dial_stdio().await
                } else if ports {
                    resources::bridge::windows::stdio().await
                } else {
                    serve().await
                }
            })
    })
    .join()
    .map_err(|_| anyhow::anyhow!("Hatch API server failed"))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_and_compatibility_routes() {
        for (path, status) in [
            ("/_ping", 200),
            ("/version", 200),
            ("/v1/version", 200),
            ("/v1.45/_ping", 200),
            ("/v1.x/version", 404),
            ("/v1/unknown", 404),
        ] {
            let res = route("GET", &path.parse().unwrap(), &[], &Events::default()).unwrap();
            assert_eq!(res.status(), status);
        }
    }

    #[test]
    fn reject_unsupported_create_and_action_inputs_before_any_mutation() {
        for (method, path, body) in [
            ("POST", "/v1/containers", r#"{"Image":"--writable"}"#),
            (
                "POST",
                "/v1/containers",
                r#"{"Image":"alpine","HostConfig":{"Privileged":true}}"#,
            ),
            (
                "POST",
                "/v1.45/containers/create?name=--writable",
                r#"{"Image":"alpine"}"#,
            ),
            ("DELETE", "/v1/containers/missing?force=1&force=0", ""),
            ("DELETE", "/v1/containers/missing?v=1", ""),
            ("POST", "/v1/containers/missing/start?force=1", ""),
        ] {
            assert!(
                route(
                    method,
                    &path.parse().unwrap(),
                    body.as_bytes(),
                    &Events::default()
                )
                .is_err()
            );
        }
    }

    #[test]
    fn command_arguments_are_not_container_options() {
        let req: Container = serde_json::from_value(
            json!({"Image":"alpine","Cmd":["--writable"],"Env":["MESSAGE=hello world"]}),
        )
        .unwrap();
        assert_eq!(
            req.args(Some("scratch-1")).unwrap(),
            [
                "--name",
                "scratch-1",
                "--env",
                "MESSAGE=hello world",
                "alpine",
                "--writable"
            ]
        );
    }

    #[tokio::test]
    async fn socket_round_trip() -> Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (mut client, server) = tokio::net::UnixStream::pair()?;
        let task = tokio::spawn(async move {
            http1::Builder::new()
                .serve_connection(
                    TokioIo::new(server),
                    service_fn(move |req| handle(req, Events::default())),
                )
                .await
        });
        client
            .write_all(b"GET /v1/version HTTP/1.1\r\nHost: local\r\nConnection: close\r\n\r\n")
            .await?;
        let mut response = String::new();
        timeout(Duration::from_secs(5), client.read_to_string(&mut response)).await??;
        task.await??;
        assert!(response.starts_with("HTTP/1.1 200"));
        assert!(response.contains("Hatch Core"));
        Ok(())
    }

    #[test]
    fn bounded_journal_marks_gaps() {
        let log = Events::default();
        for _ in 0..513 {
            log.add("start", "sample");
        }
        let tail = log.since(512);
        assert_eq!(tail["events"].as_array().unwrap().len(), 1);
        assert_eq!(tail["cursor"], 513);
        assert_eq!(tail["reset"], false);
        assert_eq!(log.since(0)["reset"], true);
        assert_eq!(log.since(600)["reset"], true);
    }
}
