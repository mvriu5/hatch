//! Docker Engine request and response translation for Core containers.
use super::*;

pub(super) fn network(v: &Value, args: &mut Vec<String>) -> Result<()> {
    let h = &v["HostConfig"];
    let mode = h["NetworkMode"].as_str().unwrap_or("");
    ensure!(
        !matches!(mode, "host" | "nat") && !mode.starts_with("container:"),
        "Unsupported network mode"
    );
    let endpoint = &v["NetworkingConfig"]["EndpointsConfig"];
    let mut named = vec![];
    if !matches!(mode, "" | "none" | "default" | "bridge") {
        named.push(mode);
    }
    if let Some(map) = endpoint.as_object() {
        for (net, options) in map {
            if let Some(opts) = options.as_object() {
                for (k, val) in opts {
                    if default_value(val) {
                        continue;
                    }
                    ensure!(k == "Aliases", "Unsupported network setting {k}");
                    for alias in serde_json::from_value::<Vec<String>>(val.clone())? {
                        args.extend(["--network-alias".into(), format!("{net}={alias}")]);
                    }
                }
            }
            if !matches!(net.as_str(), "default" | "none" | "bridge")
                && !named.contains(&net.as_str())
            {
                named.push(net);
            }
        }
    }
    let ports = args.iter().any(|s| s == "-p");
    ensure!(
        mode != "none" || (!ports && named.is_empty()),
        "Network none is incompatible with ports or other networks"
    );
    if named.is_empty() && (ports || mode == "bridge") {
        named.push("core-api-default");
    }
    for net in named {
        ensure!(identity::routable_name(net), "Invalid network");
        args.extend(["--network".into(), net.to_owned()]);
    }
    if h["CpuQuota"].as_i64().is_some_and(|q| q > 0) {
        let period = h["CpuPeriod"].as_u64().filter(|p| *p > 0).unwrap_or(100000);
        ensure!(default_value(&h["NanoCpus"]), "Conflicting CPU limits");
        args.extend([
            "--cpus".into(),
            (h["CpuQuota"].as_f64().unwrap() / period as f64).to_string(),
        ]);
    } else {
        ensure!(
            default_value(&h["CpuPeriod"])
                && (default_value(&h["CpuQuota"]) || h["CpuQuota"] == -1),
            "Invalid CPU quota"
        );
    }
    Ok(())
}
pub(super) fn health(v: &Value) -> Result<()> {
    for (k, v) in v.as_object().context("Invalid health check")? {
        if default_value(v) {
            continue;
        }
        match k.as_str() {
            "Test" => {
                let _: Vec<String> = serde_json::from_value(v.clone())?;
            }
            "Retries" => ensure!(
                v.as_u64().is_some_and(|x| x <= u32::MAX as u64),
                "Invalid retries"
            ),
            "Interval" | "Timeout" | "StartPeriod" | "StartInterval" => ensure!(
                v.as_u64().is_some_and(|x| x <= 86_400_000_000_000),
                "Invalid health duration"
            ),
            _ => anyhow::bail!("Unknown health setting"),
        }
    }
    Ok(())
}
pub(super) fn logging(v: &Value, args: &mut Vec<String>) -> Result<()> {
    ensure!(
        matches!(v["Type"].as_str(), None | Some("" | "local" | "json-file")),
        "Unsupported log driver"
    );
    if let Some(opts) = v["Config"].as_object() {
        for (key, opt) in opts {
            ensure!(key == "max-size", "Unsupported logging option");
            args.extend([
                "--log-max-size".into(),
                opt.as_str().context("Invalid size")?.to_owned(),
            ]);
        }
    }
    Ok(())
}
pub(super) fn mounts(v: &Value, args: &mut Vec<String>) -> Result<()> {
    for m in v.as_array().context("Expected mounts")? {
        let dest = m["Target"].as_str().context("Missing mount target")?;
        ensure!(
            dest.starts_with('/') && !dest.contains(':'),
            "Invalid mount target"
        );
        let mode = if m["ReadOnly"] == true { "ro" } else { "rw" };
        for (k, v) in m.as_object().context("Invalid mount")? {
            ensure!(
                default_value(v)
                    || matches!(
                        k.as_str(),
                        "Target" | "Source" | "ReadOnly" | "Type" | "TmpfsOptions" | "Consistency"
                    )
                    || (k == "BindOptions" && *v == json!({"Propagation":"rprivate"})),
                "Unsupported mount option {k}"
            );
        }
        match m["Type"].as_str() {
            Some("tmpfs") => {
                let mut options = mode.to_owned();
                if let Some(opts) = m["TmpfsOptions"].as_object() {
                    for (k, v) in opts {
                        let val = v.as_u64().context("Invalid tmpfs option")?;
                        match k.as_str() {
                            "SizeBytes" if val > 0 => options += &format!(",size={val}"),
                            "Mode" if val <= 0o7777 => options += &format!(",mode={val:o}"),
                            _ if val == 0 => {}
                            _ => anyhow::bail!("Unsupported tmpfs option"),
                        }
                    }
                }
                args.extend(["--tmpfs".into(), format!("{dest}:{options}")]);
            }
            Some("bind" | "volume") => {
                let src = m["Source"].as_str().context("Missing mount source")?;
                ensure!(
                    if m["Type"] == "volume" {
                        identity::routable_name(src)
                    } else {
                        src.starts_with('/') && !src.contains(':')
                    },
                    "Use a named volume or absolute WSL path"
                );
                args.extend(["--volume".into(), format!("{src}:{dest}:{mode}")]);
            }
            _ => anyhow::bail!("Unsupported mount type"),
        }
    }
    Ok(())
}

fn size(dir: &Path) -> Result<u64> {
    let out = Command::new("/usr/bin/du")
        .args([
            "--summarize",
            "--one-file-system",
            "--apparent-size",
            "--block-size=1",
            "--",
        ])
        .arg(dir)
        .output()?;
    ensure!(out.status.success(), "Size unavailable");
    Ok(std::str::from_utf8(&out.stdout)?
        .split_whitespace()
        .next()
        .context("Missing file size")?
        .parse()?)
}
pub(super) fn enrich(v: &mut Value, inspect: bool, measure: bool) -> Result<()> {
    let id = v["Id"]
        .as_str()
        .filter(|s| identity::full_id(s))
        .context("Missing ID")?;
    let dir = Path::new(BASE).join(id);
    let m = read(&dir.join("meta"))?;
    let spec = if inspect {
        let spec = read(&dir.join("config.json"))?;
        *v = cli::inspect_from(id, &dir, &m, &spec)?;
        spec
    } else {
        Value::Null
    };
    let cfg = read(&dir.join("api-config")).unwrap_or_default();
    if measure {
        let upper = dir.join("upper");
        v["SizeRw"] = if upper.is_dir() {
            json!(size(&upper)?)
        } else {
            Value::Null
        };
        v["SizeRootFs"] = json!(overlay::with(&dir, || size(&dir.join("rootfs")))?);
    }
    if !inspect {
        v["ImageID"] = cfg["Image"].clone();
        v["HostConfig"] = json!({"NetworkMode":m["NetworkMode"]});
        v["Mounts"] = m["Mounts"].clone();
        v["NetworkSettings"] = json!({"Networks":cli::attached_networks(&m)});
        v["ExitCode"] = state(&dir)?["ExitCode"].clone();
        v["HealthStatus"] = read(&dir.join("health")).unwrap_or_default()["Status"].clone();
        if v["HealthStatus"].is_null() {
            v["HealthStatus"] = json!("none");
        }
        return Ok(());
    }
    let resources = &spec["linux"]["resources"];
    v["Driver"] = json!("hatch-core");
    v["Platform"] = json!("linux");
    v["Image"] = cfg["Image"].clone();
    v["Config"]["User"] = cfg["User"].clone();
    v["Config"]["OpenStdin"] = json!(m["StdinOpen"] == true);
    v["Config"]["StdinOnce"] = json!(cfg["StdinOnce"] == true);
    v["Config"]["WorkingDir"] = spec["process"]["cwd"].clone();
    v["Config"]["Hostname"] = spec["hostname"].clone();
    v["Config"]["StopSignal"] = m["StopSignal"].clone();
    v["Config"]["StopTimeout"] = json!(m["StopTimeout"].as_u64().unwrap_or(10000) / 1000);
    v["Config"]["ExposedPorts"] = cfg["ExposedPorts"].clone();
    if let Some(keys) = v["NetworkSettings"]["Ports"].as_object().cloned() {
        for k in keys.keys() {
            v["Config"]["ExposedPorts"][k] = json!({});
        }
    }
    v["HostConfig"]["AutoRemove"] = json!(cfg["AutoRemove"] == true);
    v["HostConfig"]["Runtime"] = json!("crun");
    v["HostConfig"]["Memory"] = json!(resources["memory"]["limit"].as_u64().unwrap_or(0));
    v["HostConfig"]["PidsLimit"] = resources["pids"]["limit"].clone();
    v["HostConfig"]["NanoCpus"] = json!(resources["cpu"]["quota"].as_u64().unwrap_or(0) * 10_000);
    let policy = m["RestartPolicy"].as_str().unwrap_or("no");
    let (policy, retries) = policy.split_once(':').unwrap_or((policy, "0"));
    v["HostConfig"]["RestartPolicy"] =
        json!({"Name":policy,"MaximumRetryCount":retries.parse::<u32>().unwrap_or_default()});
    // state() already verified the live generation. Do not overwrite that
    // snapshot with a previous generation's health record during restart.
    if v["State"]["Health"].is_null()
        && let Ok(data) = read(&dir.join("health"))
    {
        v["State"]["Health"] = data;
    }
    Ok(())
}

pub(super) fn hz() -> u64 {
    // SAFETY: sysconf receives a constant and no pointers.
    u64::try_from(unsafe { libc::sysconf(libc::_SC_CLK_TCK) })
        .ok()
        .filter(|n| *n > 0)
        .unwrap_or(100)
}
fn numbers(file: &Path) -> Value {
    let mut out = json!({});
    for line in fs::read_to_string(file).unwrap_or_default().lines() {
        if let Some((k, v)) = line.split_once(' ')
            && let Ok(n) = v.parse::<u64>()
        {
            out[k] = json!(n);
        }
    }
    out
}
pub(super) fn extend_stats(id: &str, dir: &Path, mut v: Value) -> Result<Value> {
    let cpu = numbers(&dir.join("cpu.stat"));
    for (key, name) in [
        ("user_usec", "usage_in_usermode"),
        ("system_usec", "usage_in_kernelmode"),
    ] {
        v["cpu_stats"]["cpu_usage"][name] = json!(cpu[key].as_u64().unwrap_or(0) * 1000);
    }
    v["memory_stats"]["stats"] = numbers(&dir.join("memory.stat"));
    v["memory_stats"]["max_usage"] = json!(
        fs::read_to_string(dir.join("memory.peak"))
            .unwrap_or_default()
            .trim()
            .parse::<u64>()
            .unwrap_or_default()
    );
    let mut io = vec![];
    for line in fs::read_to_string(dir.join("io.stat"))
        .unwrap_or_default()
        .lines()
    {
        let mut parts = line.split_whitespace();
        let Some((a, b)) = parts.next().and_then(|s| s.split_once(':')) else {
            continue;
        };
        for field in parts {
            let Some((op, size)) = field.split_once('=') else {
                continue;
            };
            if matches!(op, "rbytes" | "wbytes") {
                io.push(json!({"major":a.parse::<u32>()?,"minor":b.parse::<u32>()?,"op":if op=="rbytes"{"Read"}else{"Write"},"value":size.parse::<u64>()?}));
            }
        }
    }
    v["blkio_stats"] = json!({"io_service_bytes_recursive":io});
    let mut networks = json!({});
    if let Ok(pids) = fs::read_to_string(dir.join("cgroup.procs"))
        && let Some(pid) = pids.lines().next().and_then(|p| p.parse::<u32>().ok())
    {
        let file = format!("/proc/{pid}");
        if let Ok(net) = fs::read_to_string(format!("{file}/net/dev"))
            && fs::read_to_string(format!("{file}/cgroup"))
                .is_ok_and(|s| s.lines().any(|s| s.ends_with(&format!("/hatch-core/{id}"))))
        {
            for line in net.lines() {
                let Some((key, fields)) = line.trim().split_once(':') else {
                    continue;
                };
                if key == "lo" {
                    continue;
                }
                let n: Vec<u64> = fields
                    .split_whitespace()
                    .filter_map(|s| s.parse().ok())
                    .collect();
                if n.len() >= 16 {
                    networks[key] = json!({"rx_bytes":n[0],"rx_packets":n[1],"rx_errors":n[2],"rx_dropped":n[3],"tx_bytes":n[8],"tx_packets":n[9],"tx_errors":n[10],"tx_dropped":n[11]});
                }
            }
        }
    }
    v["networks"] = networks;
    Ok(v)
}
fn top(id: &str, fmt: &str) -> Result<Value> {
    ensure!(
        matches!(
            fmt,
            "" | "ef" | "-ef" | "-e" | "aux" | "ax" | "www" | "ww" | "w"
        ),
        "Only standard process lists supported"
    );
    let cgroup = format!("/sys/fs/cgroup/hatch-core/{id}/cgroup.procs");
    let mut processes = vec![];
    for pid in fs::read_to_string(cgroup)?
        .lines()
        .filter_map(|p| p.parse::<u32>().ok())
    {
        let dir = Path::new("/proc").join(pid.to_string());
        let Ok(status) = fs::read_to_string(dir.join("status")) else {
            continue;
        };
        let field = |name: &str| {
            status
                .lines()
                .find_map(|s| s.strip_prefix(name)?.split_whitespace().next())
                .unwrap_or("")
        };
        let cmd = String::from_utf8_lossy(&fs::read(dir.join("cmdline")).unwrap_or_default())
            .replace('\0', " ");
        if fs::read_to_string(dir.join("cgroup"))
            .is_ok_and(|s| s.lines().any(|s| s.ends_with(&format!("/hatch-core/{id}"))))
        {
            processes.push(json!([
                field("Uid:"),
                pid.to_string(),
                field("PPid:"),
                field("State:"),
                cmd.trim()
            ]));
        }
    }
    Ok(json!({"Titles":["UID","PID","PPID","STAT","CMD"],"Processes":processes}))
}

pub(super) fn operation(
    key: &str,
    op: &str,
    mut q: Query<'_>,
    body: &[u8],
    events: &Events,
) -> Result<Reply> {
    let Some(id) = resolve(key)? else {
        return Ok(error(404, "Unknown container"));
    };
    let dir = Path::new(BASE).join(&id);
    if op == "top" {
        let fmt = q.remove("ps_args").unwrap_or("-ef");
        checked(&q)?;
        if state(&dir)?["Running"] != true {
            return Ok(error(409, "Container stopped"));
        }
        return Ok(reply(200, top(&id, fmt)?));
    }
    let _catalog = catalog()?;
    let _lock = lock(&dir)?;
    let mut meta = read(&dir.join("meta"))?;
    ensure!(
        meta["Project"].as_str().unwrap_or_default().is_empty(),
        "Managed by Compose"
    );
    let res = if op == "rename" {
        let name = q
            .remove("name")
            .context("Missing name")?
            .trim_start_matches('/');
        checked(&q)?;
        ensure!(identity::routable_name(name), "Invalid name");
        if resolve(name)?.is_some() {
            return Ok(error(409, "Name in use"));
        }
        meta["name"] = json!(name);
        reply(204, Value::Null)
    } else {
        checked(&q)?;
        let cfg: Value = serde_json::from_slice(body)?;
        let mut opts = vec![];
        host_config(&cfg, &mut opts)?;
        ensure!(
            opts.len() == 2 && opts[0] == "--restart",
            "Update accepts a restart policy only"
        );
        ensure!(
            !dir.join("auto-remove").exists() || opts[1] == "no",
            "AutoRemove requires no restart"
        );
        policy::validate(&opts[1], &meta["Healthcheck"])?;
        meta["RestartPolicy"] = json!(opts[1]);
        reply(200, json!({"Warnings":[]}))
    };
    write(&dir.join("meta"), &meta)?;
    File::open(BASE)?.set_modified(std::time::SystemTime::now())?;
    events.add(op, &id);
    Ok(res)
}

pub(super) fn prune(mut q: Query<'_>, events: &Events) -> Result<Reply> {
    let f = filters(&mut q, &["label"])?;
    checked(&q)?;
    let mut removed = vec![];
    let mut bytes = 0;
    for row in rows()? {
        if !matches!(row["State"].as_str(), Some("created" | "exited")) || row["Project"] != "" {
            continue;
        }
        let Some(id) = row["ID"].as_str().filter(|id| identity::full_id(id)) else {
            continue;
        };
        let dir = Path::new(BASE).join(id);
        let Ok(guard) = lock(&dir) else { continue };
        let Ok(meta) = read(&dir.join("meta")) else {
            continue;
        };
        if meta["Imported"] == true
            || !dir.join("api-config").is_file()
            || !matches_row(&json!({"Labels":meta["Labels"]}), &f)
        {
            continue;
        }
        if !matches!(state(&dir)?["Status"].as_str(), Some("created" | "exited")) {
            continue;
        }
        let usage = size(&dir).unwrap_or(0);
        if change_locked("rm-volumes", id, None, guard).is_ok() {
            removed.push(id.to_owned());
            bytes += usage;
            events.add("remove", id);
        }
    }
    Ok(reply(
        200,
        json!({"ContainersDeleted":removed,"SpaceReclaimed":bytes}),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn dual_stack_args() -> Result<()> {
        let item = json!({"Image":"busybox","Hostname":"web","Healthcheck":{"Test":["CMD","true"]},"HostConfig":{"AutoRemove":true,"PortBindings":{"53/udp":[{"HostIp":"::1","HostPort":"1053"}]},"Tmpfs":{"/data":"size=4m"},"Mounts":[{"Type":"volume","Source":"test-volume","Target":"/store","ReadOnly":true}]}});
        let args = create_args(&item, None)?;
        for pair in [
            ["-p", "[::1]:1053:53/udp"],
            ["--network", "core-api-default"],
            ["--volume", "test-volume:/store:ro"],
            ["--tmpfs", "/data:size=4m"],
        ] {
            assert!(args.windows(2).any(|w| w == pair));
        }
        Ok(())
    }
    #[test]
    fn refuse_permissions_or_invalid_bindings() {
        for h in [
            json!({"NetworkMode":"host"}),
            json!({"PortBindings":{"90/tcp":[{"HostIp":"0.0.0.0","HostPort":"80"}]}}),
            json!({"Mounts":[{"Type":"bind","Source":"data","Target":"/data"}]}),
        ] {
            let item = json!({"Image":"bb","HostConfig":h});
            assert!(create_args(&item, None).is_err());
        }
    }
}
