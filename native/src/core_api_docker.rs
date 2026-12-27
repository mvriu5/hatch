//! Adapter for the supported subset of the Docker Engine HTTP protocol.
use super::*;
#[path = "core_api_container.rs"]
mod detail;
pub(super) const API: &str = "1.48";
pub(super) const MAX_MINOR: u16 = 48;

pub(super) fn decode(raw: &str) -> Result<String> {
    let mut bytes = raw.bytes();
    let mut out = vec![];
    while let Some(b) = bytes.next() {
        if b == b'%' {
            let mut hex = || {
                bytes
                    .next()
                    .and_then(|b| (b as char).to_digit(16))
                    .context("Invalid escape")
            };
            out.push((hex()? * 16 + hex()?) as u8);
        } else {
            out.push(b);
        }
    }
    ensure!(!out.contains(&0), "Null in path");
    Ok(String::from_utf8(out)?)
}
pub(super) fn created(id: &str) -> u64 {
    fs::metadata(Path::new(BASE).join(id).join("meta"))
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs())
}
pub(super) fn command(id: &str) -> String {
    read(&Path::new(BASE).join(id).join("config.json"))
        .ok()
        .and_then(|spec| {
            serde_json::from_value::<Vec<String>>(spec["process"]["args"].clone()).ok()
        })
        .unwrap_or_default()
        .join(" ")
}

type Filters = BTreeMap<String, Vec<String>>;
fn filters(q: &mut Query<'_>, allowed: &[&str]) -> Result<Filters> {
    let raw: BTreeMap<String, Value> = serde_json::from_str(q.remove("filters").unwrap_or("{}"))?;
    let mut result = Filters::new();
    for (k, v) in raw {
        ensure!(allowed.contains(&k.as_str()), "Unsupported filter {k}");
        let list = if let Some(map) = v.as_object() {
            map.iter()
                .filter(|(_, v)| v.as_bool() == Some(true))
                .map(|(key, _)| key.clone())
                .collect()
        } else {
            serde_json::from_value::<Vec<String>>(v)?
        };
        if !list.is_empty() {
            result.insert(k, list);
        }
    }
    Ok(result)
}
fn matches_row(item: &Value, filters: &Filters) -> bool {
    filters.iter().all(|(k, vals)| {
        if k == "label" {
            return vals.iter().all(|label| match label.split_once('=') {
                Some((key, value)) => item["Labels"][key] == value,
                None => !item["Labels"][label].is_null(),
            });
        }
        vals.iter().any(|val| match k.as_str() {
            "id" => item["Id"].as_str().is_some_and(|id| id.starts_with(val)),
            "name" => item["Names"][0].as_str().is_some_and(|n| {
                let needle = val.trim_start_matches('^').trim_end_matches('$');
                let candidate = if needle.starts_with('/') {
                    n
                } else {
                    n.trim_start_matches('/')
                };
                match (val.starts_with('^'), val.ends_with('$')) {
                    (true, true) => candidate == needle,
                    (true, false) => candidate.starts_with(needle),
                    (false, true) => candidate.ends_with(needle),
                    _ => candidate.contains(needle),
                }
            }),
            "status" => item["State"] == *val,
            "ancestor" => item["Image"] == *val || item["ImageID"] == *val,
            "network" => item["NetworkSettings"]["Networks"].get(val).is_some(),
            "publish" | "expose" => item["Ports"].as_array().is_some_and(|ports| {
                ports.iter().any(|p| {
                    let (n, proto) = val.split_once('/').unwrap_or((val, "tcp"));
                    let field = if k == "publish" {
                        "PublicPort"
                    } else {
                        "PrivatePort"
                    };
                    p["Type"] == proto && p[field].as_u64().is_some_and(|v| n == v.to_string())
                })
            }),
            "exited" => {
                item["State"] == "exited"
                    && item["ExitCode"]
                        .as_i64()
                        .is_some_and(|c| val == &c.to_string())
            }
            "health" => item["HealthStatus"] == *val,
            _ => false,
        })
    })
}
fn containers(mut q: Query<'_>) -> Result<Value> {
    let f = filters(
        &mut q,
        &[
            "name", "status", "label", "id", "ancestor", "network", "publish", "expose", "exited",
            "health",
        ],
    )?;
    let all = flag(&mut q, "all", false)? || f.contains_key("status");
    let size = flag(&mut q, "size", false)?;
    let limit = q.remove("limit").unwrap_or("0").parse::<usize>()?;
    checked(&q)?;
    let mut result = vec![];
    for row in rows()? {
        if all || matches!(row["State"].as_str(), Some("running" | "paused")) {
            let mut item = docker_summary(&row)?;
            detail::enrich(&mut item, false, size)?;
            if matches_row(&item, &f) {
                result.push(item);
            }
        }
    }
    result.sort_by_key(|v| std::cmp::Reverse(v["Created"].as_u64()));
    if limit > 0 {
        result.truncate(limit);
    }
    Ok(Value::Array(result))
}

fn default_value(v: &Value) -> bool {
    match v {
        Value::Array(a) => a.is_empty(),
        Value::Object(map) => map.values().all(default_value),
        Value::Null => true,
        Value::Bool(b) => !*b,
        Value::Number(n) => n.as_i64() == Some(0),
        Value::String(s) => s.is_empty(),
    }
}

fn create_args(body: &[u8], name: Option<&str>) -> Result<Vec<String>> {
    let mut value: Value = serde_json::from_slice(body)?;
    let object = value.as_object_mut().context("Invalid container config")?;
    let mut extra = vec![];
    for (key, item) in &*object {
        if default_value(item) {
            continue;
        }
        match key.as_str() {
            "Image" | "Cmd" | "Env" | "Labels" | "WorkingDir" | "User" | "Name"
            | "AttachStdout" | "AttachStderr" | "ExposedPorts" => {}
            "Entrypoint" => extra.extend([
                "--entrypoint".to_owned(),
                serde_json::to_string(&serde_json::from_value::<Vec<String>>(item.clone())?)?,
            ]),
            "Hostname" if item.as_str().is_some_and(process::hostname) => {}
            "StdinOnce" if item == true => {}
            "NetworkingConfig" | "Volumes" => {}
            "Healthcheck" => detail::health(item)?,
            "OpenStdin" | "AttachStdin" if item == true => extra.push("-i".into()),
            "StopSignal" => extra.extend([
                "--stop-signal".into(),
                item.as_str().context("Invalid stop signal")?.into(),
            ]),
            "StopTimeout" => extra.extend(["--stop-timeout".into(), item.to_string()]),
            "HostConfig" => host_config(item, &mut extra)?,
            _ => anyhow::bail!("Unsupported container option {key}"),
        }
    }
    detail::network(&Value::Object(object.clone()), &mut extra)?;
    object.retain(|k, v| {
        matches!(k.as_str(), "Image" | "Name" | "Cmd" | "Env" | "Labels")
            || (matches!(k.as_str(), "WorkingDir" | "User") && !default_value(v))
    });
    let req: Container = serde_json::from_value(value)?;
    extra.extend(req.args(name)?);
    Ok(extra)
}
fn host_config(config: &Value, args: &mut Vec<String>) -> Result<()> {
    for (key, item) in config.as_object().context("Invalid HostConfig")? {
        if default_value(item) {
            continue;
        }
        match key.as_str() {
            "NetworkMode" if item.is_string() => {}
            "AutoRemove" if item == true => {}
            "PidsLimit" if item.as_i64().is_some_and(|n| (-1..=1_000_000).contains(&n)) => {}
            "LogConfig" => detail::logging(item, args)?,
            "Mounts" => detail::mounts(item, args)?,
            "Tmpfs" => {
                for (target, opts) in item.as_object().context("Invalid Tmpfs")? {
                    args.extend([
                        "--tmpfs".into(),
                        format!(
                            "{target}:{}",
                            opts.as_str().context("Invalid tmpfs options")?
                        ),
                    ]);
                }
            }
            "Runtime" if item == "crun" => {}
            "CpuPeriod" | "CpuQuota" => {}
            "ReadonlyRootfs" if item == true => {}
            "Init" if item == true => args.push("--init".into()),
            "Memory" => args.extend(["--memory".into(), item.to_string()]),
            "NanoCpus" => args.extend([
                "--cpus".into(),
                (item.as_u64().context("Invalid NanoCpus")? as f64 / 1e9).to_string(),
            ]),
            "RestartPolicy" => {
                let mut name = item["Name"]
                    .as_str()
                    .context("Missing restart policy")?
                    .to_owned();
                if let Some(n) = item["MaximumRetryCount"].as_u64().filter(|n| *n != 0) {
                    name.push_str(&format!(":{n}"))
                }
                args.extend(["--restart".into(), name]);
            }
            "Binds" | "CapAdd" | "CapDrop" | "SecurityOpt" => {
                let flag = match key.as_str() {
                    "Binds" => "--volume",
                    "CapDrop" => "--cap-drop",
                    "CapAdd" => "--cap-add",
                    _ => "--security-opt",
                };
                for val in serde_json::from_value::<Vec<String>>(item.clone())? {
                    args.extend([
                        flag.into(),
                        if flag == "--security-opt"
                            && matches!(
                                val.as_str(),
                                "no-new-privileges" | "no-new-privileges:true"
                            )
                        {
                            "no-new-privileges=true".into()
                        } else {
                            val
                        },
                    ]);
                }
            }
            "PortBindings" => {
                for (guest, bindings) in item.as_object().context("Expected port map")? {
                    let (port, proto) = guest
                        .split_once('/')
                        .context("Expected PORT/tcp or PORT/udp")?;
                    let port = port.parse::<u16>()?;
                    ensure!(matches!(proto, "udp" | "tcp"), "Unsupported port protocol");
                    for binding in bindings.as_array().context("Expected port bindings")? {
                        let host = binding["HostPort"]
                            .as_str()
                            .context("Missing host port")?
                            .parse::<u16>()?;
                        let ip = match binding["HostIp"].as_str().unwrap_or("") {
                            "" | "127.0.0.1" => "127.0.0.1",
                            "::1" => "[::1]",
                            _ => anyhow::bail!("Use loopback port bindings"),
                        };
                        args.extend(["-p".into(), format!("{ip}:{host}:{port}/{proto}")]);
                    }
                }
            }
            "CgroupnsMode" if item == "private" => {}
            "IpcMode" if item == "private" => {}
            "ShmSize" if item == 67108864 => {}
            "MemorySwappiness" if item == -1 => {}
            "ConsoleSize" if item == &json!([0, 0]) => {}
            _ => anyhow::bail!("Unsupported HostConfig option {key}"),
        }
    }
    Ok(())
}

fn timestamp(raw: &str) -> Result<i64> {
    let seconds = raw.split('.').next().unwrap_or("").parse::<i64>()?;
    Ok(seconds)
}
fn event_stream(mut q: Query<'_>, events: &Events) -> Result<Reply> {
    let f = filters(&mut q, &["type", "event", "container", "image"])?;
    let since = q.remove("since").map(timestamp).transpose()?;
    let until = q
        .remove("until")
        .map(timestamp)
        .transpose()?
        .unwrap_or(i64::MAX);
    checked(&q)?;
    let (tx, res) = stream();
    let log = events.clone();
    let mut cursor = if since.is_some() {
        0
    } else {
        log.0.lock().unwrap_or_else(|e| e.into_inner()).sequence
    };
    tokio::spawn(async move {
        loop {
            let wake = log.1.notified();
            let snapshot = log.since(cursor);
            cursor = snapshot["cursor"].as_u64().unwrap_or(0);
            for v in snapshot["events"].as_array().into_iter().flatten() {
                let (category, raw) = v["action"]
                    .as_str()
                    .unwrap_or("")
                    .split_once('-')
                    .unwrap_or(("container", v["action"].as_str().unwrap_or("")));
                let action = match raw {
                    "remove" => "destroy",
                    a => a,
                };
                let id = v["id"].as_str().unwrap_or("");
                let kind = match action {
                    "build" | "pull" | "push" | "tag" | "untag" | "prune"
                        if category != "container" || raw != "prune" =>
                    {
                        "image"
                    }
                    _ => category,
                };
                let nano = v["timeNano"].as_i64().unwrap_or(0);
                let seconds = nano / 1_000_000_000;
                if seconds < since.unwrap_or(0)
                    || seconds > until
                    || !f.iter().all(|(k, values)| {
                        values.iter().any(|s| match k.as_str() {
                            "type" => kind == s,
                            "event" => action == s,
                            _ => kind == k && id.starts_with(s),
                        })
                    })
                {
                    continue;
                }
                let out = json!({"Type":kind,"Action":action,"Actor":{"ID":id,"Attributes":{}},"scope":"local","time":seconds,"timeNano":nano,"status":action,"id":id});
                if tx.send(Bytes::from(format!("{out}\n"))).await.is_err() {
                    return;
                }
            }
            let left = until.saturating_sub(time::OffsetDateTime::now_utc().unix_timestamp());
            if left <= 0 {
                break;
            }
            tokio::select! {_=wake=>{},_=tx.closed()=>break,_=tokio::time::sleep(Duration::from_secs(left.min(3600) as u64))=>{}}
        }
    });
    Ok(res)
}

fn info() -> Result<Value> {
    let items = rows()?;
    let count = |state: &str| items.iter().filter(|v| v["State"] == state).count();
    let mem = fs::read_to_string("/proc/meminfo")?
        .lines()
        .find_map(|line| {
            line.strip_prefix("MemTotal:")?
                .split_whitespace()
                .next()?
                .parse::<u64>()
                .ok()
        })
        .unwrap_or(0);
    Ok(
        json!({"ID":"hatch-core","Name":"Hatch Core","ServerVersion":env!("CARGO_PKG_VERSION"),"Containers":items.len(),"ContainersRunning":count("running"),"ContainersPaused":count("paused"),"ContainersStopped":count("created")+count("exited"),"Images":entries(IMAGES,"image")?.len(),"Driver":"hatch-core","DockerRootDir":ROOT,"OSType":"linux","Architecture":"x86_64","OperatingSystem":"Linux","NCPU":std::thread::available_parallelism()?.get(),"MemTotal":mem.saturating_mul(1024),"DefaultRuntime":"crun","Runtimes":{"crun":{"path":isolated::CRUN}},"Swarm":{"LocalNodeState":"inactive"},"Warnings":["Hatch Core supports a subset of the Docker API"]}),
    )
}

fn task_stats(id: &str) -> Result<Value> {
    let dir = Path::new("/sys/fs/cgroup/hatch-core").join(id);
    let count = |file: &str| {
        fs::read_to_string(dir.join(file))
            .ok()?
            .trim()
            .parse::<u64>()
            .ok()
    };
    let usage = fs::read_to_string(dir.join("cpu.stat"))
        .ok()
        .and_then(|s| {
            s.lines()
                .find_map(|line| line.strip_prefix("usage_usec ")?.parse::<u64>().ok())
        })
        .unwrap_or(0);
    let mem = count("memory.max").or_else(|| {
        fs::read_to_string("/proc/meminfo")
            .ok()?
            .lines()
            .find_map(|line| {
                line.strip_prefix("MemTotal:")?
                    .split_whitespace()
                    .next()?
                    .parse::<u64>()
                    .ok()
            })
            .map(|m| m * 1024)
    });
    let system = fs::read_to_string("/proc/stat")?
        .lines()
        .next()
        .unwrap_or("")
        .split_whitespace()
        .skip(1)
        .take(8)
        .filter_map(|s| s.parse::<u64>().ok())
        .sum::<u64>();
    let name = read(&Path::new(BASE).join(id).join("meta"))?["name"].clone();
    detail::extend_stats(
        id,
        &dir,
        json!({"id":id,"name":name,"read":logger::timestamp()?,"memory_stats":{"usage":count("memory.current").unwrap_or(0),"limit":mem},"pids_stats":{"current":count("pids.current").unwrap_or(0)},"cpu_stats":{"cpu_usage":{"total_usage":usage.saturating_mul(1000)},"online_cpus":std::thread::available_parallelism()?.get(),"system_cpu_usage":system.saturating_mul(1_000_000_000)/detail::hz()}}),
    )
}
fn stats_stream(id: String, follow: bool) -> Reply {
    let (tx, res) = stream();
    tokio::spawn(async move {
        let mut previous = Value::Null;
        loop {
            let key = id.clone();
            let Ok(Ok(mut v)) = tokio::task::spawn_blocking(move || task_stats(&key)).await else {
                break;
            };
            v["precpu_stats"] = previous;
            previous = v["cpu_stats"].clone();
            if tx.send(Bytes::from(format!("{v}\n"))).await.is_err() || !follow {
                break;
            }
            tokio::select! {_=tx.closed()=>break,_=tokio::time::sleep(Duration::from_secs(1))=>{}}
        }
    });
    res
}

pub(super) fn route(
    method: &str,
    path: &[&str],
    mut q: Query<'_>,
    body: &[u8],
    events: &Events,
) -> Result<Reply> {
    if !body.is_empty()
        && !(method == "POST"
            && matches!(path, ["containers", "create"] | ["containers", _, "update"]))
    {
        return Ok(error(400, "Unexpected body"));
    }
    match (method, path) {
        ("POST", ["containers", "prune"]) => detail::prune(q, events),
        ("GET", ["containers", key, "top"])
        | ("POST", ["containers", key, "rename" | "update"]) => {
            detail::operation(key, path[2], q, body, events)
        }
        ("GET", ["info"]) => {
            checked(&q)?;
            Ok(reply(200, info()?))
        }
        ("GET", ["events"]) => event_stream(q, events),
        ("GET", ["containers", "json"]) => Ok(reply(200, containers(q)?)),
        ("POST", ["containers", "create"]) => {
            if let Some(platform) = q.remove("platform") {
                ensure!(
                    platform == "linux/amd64" || platform.is_empty(),
                    "Unsupported platform"
                );
            }
            let args = create_args(body, q.remove("name"))?;
            checked(&q)?;
            let config: Value = serde_json::from_slice(body)?;
            let id = match image::create_detailed(&args, None, &config) {
                Ok(id) => id,
                Err(e) => {
                    return Ok(error(
                        if e.to_string().contains("Name in use") {
                            409
                        } else if e.to_string().contains("image") {
                            404
                        } else {
                            400
                        },
                        &e.to_string(),
                    ));
                }
            };
            events.add("create", &id);
            Ok(reply(201, json!({"Id":id,"Warnings":[]})))
        }
        ("GET", ["containers", key, "json"]) => {
            let size = flag(&mut q, "size", false)?;
            checked(&q)?;
            let Some(id) = resolve(key)? else {
                return Ok(error(404, "Unknown container"));
            };
            let mut value = cli::inspect(&id)?;
            detail::enrich(&mut value, true, size)?;
            let name = value["Name"].as_str().unwrap_or_default();
            value["Name"] = json!(format!("/{name}"));
            value["Path"] = value["Config"]["Cmd"][0].clone();
            value["Args"] = json!(
                value["Config"]["Cmd"]
                    .as_array()
                    .and_then(|a| a.get(1..))
                    .unwrap_or_default()
            );
            Ok(reply(200, value))
        }
        ("GET", ["containers", key, "stats"]) => {
            let follow = flag(&mut q, "stream", true)?;
            ensure!(
                !flag(&mut q, "one-shot", false)? || !follow,
                "One-shot requires stream=false"
            );
            checked(&q)?;
            let Some(id) = resolve(key)? else {
                return Ok(error(404, "Unknown container"));
            };
            Ok(stats_stream(id, follow))
        }
        ("POST", ["containers", key, "wait"]) => {
            let cond = q.remove("condition").unwrap_or("not-running");
            ensure!(
                matches!(cond, "next-exit" | "removed" | "not-running"),
                "Unsupported wait condition"
            );
            checked(&q)?;
            let Some(id) = resolve(key)? else {
                return Ok(error(404, "Unknown container"));
            };
            exec::wait(id, cond)
        }
        ("POST", ["containers", key, "kill"]) => {
            let signal = process::signal(
                q.remove("signal")
                    .filter(|s| !s.is_empty())
                    .unwrap_or("KILL"),
            )?;
            checked(&q)?;
            let Some(id) = resolve(key)? else {
                return Ok(error(404, "Unknown container"));
            };
            if matches!(signal.as_str(), "KILL" | "SIGKILL" | "9") {
                mutate("kill", &id)?;
            } else {
                let dir = Path::new(BASE).join(&id);
                let _guard = lock(&dir)?;
                ensure!(state(&dir)?["Running"] == true, "Not running");
                check(crun().args(["kill", &id, &signal]))?;
            }
            events.add("kill", &id);
            Ok(reply(204, Value::Null))
        }
        _ => Ok(error(404, "Unsupported Docker endpoint")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn docker_create_defaults_and_limits() {
        let item = json!({"Image":"test","Entrypoint":["/bin/sh"],"Cmd":["-c","true"],"AttachStdout":true,"HostConfig":{"NetworkMode":"default","ConsoleSize":[0,0],"MemorySwappiness":-1,"RestartPolicy":{"Name":"no","MaximumRetryCount":0},"Memory":10485760},"NetworkingConfig":{"EndpointsConfig":{"default":{}}}});
        let args = create_args(&serde_json::to_vec(&item).unwrap(), Some("demo")).unwrap();
        assert!(args.ends_with(&["test".into(), "-c".into(), "true".into()]));
        assert!(args.windows(2).any(|w| w == ["--memory", "10485760"]));
        for extra in [
            json!({"Privileged":true}),
            json!({"Devices":[{"PathOnHost":"/dev/mem"}]}),
            json!({"NetworkMode":"host","CapAdd":["ALL"]}),
        ] {
            assert!(
                create_args(
                    &serde_json::to_vec(&json!({"Image":"test","HostConfig":extra})).unwrap(),
                    None
                )
                .is_err()
            );
        }
    }
    #[test]
    fn url_encoded_filters_and_resource_paths() {
        let pairs = query(Some(
            "filters=%7B%22name%22%3A%5B%22%5E%2Fweb%24%22%5D%2C%22label%22%3A%7B%22team%3Done%22%3Atrue%7D%7D",
        ));
        let f = filters(&mut params(&pairs).unwrap(), &["name", "label"]).unwrap();
        assert!(matches_row(
            &json!({"Names":["/web"],"Labels":{"team":"one"}}),
            &f
        ));
        assert!(!matches_row(
            &json!({"Names":["/web-2"],"Labels":{"team":"one"}}),
            &f
        ));
        assert_eq!(
            decode("ghcr.io%2Fowner%2Fimg%3Atag").unwrap(),
            "ghcr.io/owner/img:tag"
        );
        assert!(decode("%00").is_err());
    }
    #[tokio::test]
    async fn event_stream_orders_filters_and_replays() {
        let events = Events::default();
        events.add("start", "abc");
        events.add("volume-create", "cache");
        let mut body = event_stream(
            BTreeMap::from([("since", "0"), ("filters", r#"{"type":["volume"]}"#)]),
            &events,
        )
        .unwrap()
        .into_body();
        for action in ["create", "destroy"] {
            if action == "destroy" {
                events.add("volume-remove", "cache");
            }
            let frame = timeout(Duration::from_secs(2), body.frame())
                .await
                .unwrap()
                .unwrap()
                .unwrap()
                .into_data()
                .unwrap();
            let item: Value = serde_json::from_slice(&frame).unwrap();
            assert_eq!(item["Type"], "volume");
            assert_eq!(item["Action"], action);
        }
    }
}
