use super::*;
use std::io::{self, Write};

fn listing(args: &[String], core_only: bool) -> Result<()> {
    write_rows(&mut io::stdout().lock(), args, core_only, &rows()?)
}
pub(crate) fn write_rows(
    out: &mut impl Write,
    args: &[String],
    core_only: bool,
    items: &[Value],
) -> Result<()> {
    let all = args
        .iter()
        .any(|a| matches!(a.as_str(), "-a" | "-aq" | "-qa" | "--all"));
    let quiet = args
        .iter()
        .any(|a| matches!(a.as_str(), "-q" | "-aq" | "-qa" | "--quiet"));
    let fmt = args.windows(2).find(|a| a[0] == "--format").map(|a| &a[1]);
    let filters = args
        .iter()
        .enumerate()
        .filter_map(|(i, a)| {
            if a == "-f" || a == "--filter" {
                args.get(i + 1).map(String::as_str)
            } else {
                a.strip_prefix("--filter=")
            }
        })
        .collect::<Vec<_>>();
    for row in items {
        if !filters.is_empty()
            && !filters.iter().any(|f| {
                f.split_once('=').is_some_and(|(k, v)| match k {
                    "status" => row["State"] == v,
                    "name" => row["Names"].as_str().is_some_and(|n| n.contains(v)),
                    "id" => row["ID"].as_str().is_some_and(|id| id.starts_with(v)),
                    _ => false,
                })
            })
        {
            continue;
        }
        let all = all || filters.iter().any(|f| f.starts_with("status="));
        if !all && row["State"] != "running" && row["State"] != "paused" {
            continue;
        }
        let id = row["ID"].as_str().unwrap();
        if quiet {
            writeln!(out, "{id}")?;
        } else if let Some(t) = fmt {
            if t.starts_with("{{json .}}") {
                writeln!(
                    out,
                    "{row}{}",
                    if t.contains('\t') {
                        format!(
                            "\t{}\t{}\t{}",
                            row["Project"], row["Folder"], row["Service"]
                        )
                    } else {
                        String::new()
                    }
                )?
            } else {
                let mut line = t.clone();
                for (k, v) in row.as_object().unwrap() {
                    line = line.replace(&format!("{{{{.{k}}}}}"), v.as_str().unwrap_or(""));
                }
                writeln!(out, "{line}")?;
            }
        } else if core_only {
            writeln!(out, "{row}")?
        } else {
            writeln!(
                out,
                "{}\t{}\t{}\t{}",
                &id[..12],
                row["Image"],
                row["Status"],
                row["Names"]
            )?;
        }
    }
    Ok(())
}
fn bindings(meta: &Value) -> Value {
    let mut out = json!({});
    for p in meta["Publish"].as_array().into_iter().flatten() {
        let key = format!("{}/{}", p[1], resources::bridge::protocol(p));
        if out[&key].is_null() {
            out[&key] = json!([])
        }
        out[&key]
            .as_array_mut()
            .unwrap()
            .push(json!({"HostIp":resources::bridge::host_ip(p),"HostPort":p[0].to_string()}));
    }
    out
}
pub(super) fn attached_networks(meta: &Value) -> Value {
    let mut out = json!({});
    for (name, ip) in resources::bridge::addresses(meta) {
        let v6 = resources::bridge::ipv6_of(meta, name).unwrap_or_default();
        out[name] = json!({"IPAddress":ip,"IPPrefixLen":24,"GlobalIPv6Address":v6,"GlobalIPv6PrefixLen":if v6.is_empty(){0}else{64}});
    }
    out
}
pub(super) fn inspect(id: &str) -> Result<Value> {
    let dir = Path::new(BASE).join(id);
    let m = read(&dir.join("meta"))?;
    let spec = read(&dir.join("config.json"))?;
    inspect_from(id, &dir, &m, &spec)
}

pub(super) fn inspect_from(id: &str, dir: &Path, m: &Value, spec: &Value) -> Result<Value> {
    let mut st = state(dir)?;
    st.as_object_mut().unwrap().remove("Token");
    let ports = bindings(m);
    Ok(
        json!({"Id":id,"Name":m["name"],"RestartCount":read(&dir.join("restarts")).unwrap_or(json!(0)),"Created":m["created"],"State":st,
        "Config":{"Image":m["image"],"Env":spec["process"]["env"],"Cmd":spec["process"]["args"],"Healthcheck":m["Healthcheck"],"Labels":m["Labels"]},
        "NetworkSettings":{"IPAddress":m["IPAddress"],"GlobalIPv6Address":m["GlobalIPv6Address"].as_str().unwrap_or(""),"Networks":attached_networks(m),"Ports":ports},"HostConfig":{"PortBindings":ports,"NetworkMode":m["NetworkMode"].as_str().unwrap_or("none"),"ReadonlyRootfs":spec["root"]["readonly"].as_bool().unwrap_or(false),"RestartPolicy":{"Name":m["RestartPolicy"].as_str().unwrap_or("no")},"CapDrop":if m["Imported"]==true{json!(null)}else{json!(["ALL"])}},"Mounts":resources::mounts(m),"Runtime":"core"}),
    )
}
pub(crate) fn write_inspect(out: &mut impl Write, rest: &[String]) -> Result<()> {
    let (fmt, keys) = if let Some(fmt) = rest.first().and_then(|a| a.strip_prefix("--format=")) {
        (Some(fmt), &rest[1..])
    } else if rest.len() > 2 && rest[0] == "--format" {
        (Some(rest[1].as_str()), &rest[2..])
    } else {
        (None, rest)
    };
    let ids = keys
        .iter()
        .map(|k| resolve(k))
        .collect::<Result<Vec<_>>>()?;
    let mut output = vec![];
    if fmt == Some("{{json .Name}}\t{{json .Mounts}}") && keys.iter().all(|k| identity::full_id(k))
    {
        // Diffy may have listed a container which has since disappeared.
        for id in ids.into_iter().flatten() {
            let dir = Path::new(BASE).join(id);
            match read(&dir.join("meta")) {
                Ok(m) => writeln!(out, "{}\t{}", m["name"], json!(resources::mounts(&m)))?,
                Err(_) if !dir.try_exists()? => continue,
                Err(e) => return Err(e),
            }
        }
        return Ok(());
    }
    for id in ids {
        let id = id.context("Unknown Core container")?;
        let row = inspect(&id)?;
        match fmt {
            None => output.push(row),
            Some("{{json .}}") => writeln!(out, "{row}")?,
            Some("{{.Id}}" | "{{.ID}}") => writeln!(out, "{id}")?,
            Some("{{.State.Status}}") => {
                writeln!(out, "{}", row["State"]["Status"].as_str().unwrap())?
            }
            Some("{{json .Name}}\t{{json .Mounts}}") => {
                writeln!(out, "{}\t{}", row["Name"], row["Mounts"])?
            }
            _ => anyhow::bail!("Unsupported Core inspect format"),
        }
    }
    if fmt.is_none() {
        writeln!(out, "{}", json!(output))?
    }

    Ok(())
}
pub(crate) fn write_images(out: &mut impl Write) -> Result<()> {
    for (_, image) in entries(IMAGES, "image")? {
        if let Some(name) = image["ref"].as_str() {
            writeln!(out, "{name}")?
        }
    }
    Ok(())
}
pub(crate) fn write_resources(out: &mut impl Write, kind: &str) -> Result<()> {
    for name in resources::names(kind)? {
        writeln!(out, "{name}")?;
    }
    Ok(())
}
fn action(args: &[String]) -> Result<bool> {
    let Some((op, rest)) = args.split_first() else {
        return Ok(false);
    };
    match op.as_str() {
        "start" | "stop" | "restart" | "kill" | "pause" | "unpause" | "rm" => {
            let force = op == "rm" && rest.first().is_some_and(|s| s == "-f");
            let (limit, keys) = match rest {
                [flag, value, keys @ ..]
                    if matches!(op.as_str(), "stop" | "restart")
                        && matches!(flag.as_str(), "-t" | "--time" | "--timeout") =>
                {
                    (Some(policy::stop_timeout(value)?), keys)
                }
                _ => (None, &rest[usize::from(force)..]),
            };
            let ids = keys
                .iter()
                .map(|k| resolve(k))
                .collect::<Result<Vec<_>>>()?;
            ensure!(
                !keys.is_empty() && keys.iter().all(|s| !s.starts_with('-')),
                "Unsupported options for Core"
            );
            ensure!(ids.iter().all(Option::is_some), "Unknown Core container");
            for (k, id) in keys.iter().zip(ids) {
                if let Some(id) = id {
                    change(if force { "force-rm" } else { op }, &id, limit)?;
                    println!("{k}");
                }
            }
        }
        "inspect" => write_inspect(&mut io::stdout().lock(), rest)?,
        "logs" | "wait" => {
            let Some(id) = rest.last().map(|k| resolve(k)).transpose()?.flatten() else {
                return Ok(false);
            };
            let dir = Path::new(BASE).join(id);
            if op == "logs" {
                let n = rest
                    .windows(2)
                    .find(|p| p[0] == "--tail")
                    .map(|p| p[1].parse::<usize>())
                    .transpose()?;
                let follow = rest.iter().any(|a| a == "-f" || a == "--follow");
                logs::show(&dir, n, follow, "")?;
            } else {
                let mut grace = None;
                let mut changes = events::Changes::state(&dir);
                loop {
                    let st = state(&dir)?;
                    if st["Running"] != true {
                        // crun can remove the cgroup just before the monitor publishes its exit code.
                        if st["ExitCode"].is_null()
                            && !st["Token"].is_null()
                            && grace.get_or_insert_with(Instant::now).elapsed()
                                < Duration::from_secs(2)
                        {
                            changes.wait(Duration::from_millis(100), Duration::from_millis(10));
                            continue;
                        }
                        println!("{}", st["ExitCode"]);
                        break;
                    }
                    grace = None;
                    changes.wait(Duration::from_secs(1), Duration::from_millis(50));
                }
            }
        }
        "exec" => {
            let flags = rest
                .iter()
                .take_while(|a| matches!(a.as_str(), "-it" | "-i" | "-t" | "--"))
                .count();
            let Some(id) = rest.get(flags).map(|k| resolve(k)).transpose()?.flatten() else {
                return Ok(false);
            };
            let mut cmd = crun();
            cmd.args(["exec", "--no-new-privs"]);
            if rest[..flags].iter().any(|f| f.contains('t')) {
                cmd.arg("-t");
            }
            return Err(cmd.arg(id).args(&rest[flags + 1..]).exec().into());
        }
        _ => return Ok(false),
    }
    Ok(true)
}
pub fn dispatch(args: &[String], sub: &[String]) -> Result<bool> {
    if resources::inventory(args)? {
        return Ok(true);
    }
    // The desktop client uses the native CLI for these details even when
    // it receives the main inventory from the named pipe.
    if args
        == [
            "image",
            "ls",
            "-a",
            "--no-trunc",
            "--digests",
            "--format",
            "{{json .}}",
        ]
    {
        for (_, image) in entries(IMAGES, "image")? {
            let Some(name) = image["ref"].as_str() else {
                continue;
            };
            let info = &image["info"][0];
            let (repo, tag) = name
                .rsplit_once(':')
                .filter(|(_, t)| !t.contains('/') && !name.contains('@'))
                .unwrap_or((name, "<none>"));
            let digest = info["RepoDigests"][0]
                .as_str()
                .and_then(|d| d.rsplit_once('@'))
                .map(|(_, d)| d)
                .unwrap_or("");
            println!(
                "{}",
                json!({"Repository":repo,"Tag":tag,"ID":info["Id"],"Digest":digest,"Runtime":"core"})
            );
        }
        return Ok(true);
    }
    if args == ["info", "--format", "{{.NCPU}} {{.MemTotal}}"] {
        let mem = fs::read_to_string("/proc/meminfo")?;
        let kib = mem
            .lines()
            .find_map(|l| l.strip_prefix("MemTotal:"))
            .and_then(|v| v.split_whitespace().next())
            .context("No memory total")?
            .parse::<u64>()?;
        println!("{} {}", std::thread::available_parallelism()?, kib * 1024);
        return Ok(true);
    }
    match sub.first().map(String::as_str) {
        Some("ps" | "list" | "ls") => {
            listing(sub, false)?;
            Ok(true)
        }
        Some("stats")
            if sub.iter().any(|a| a == "{{json .}}") && sub.iter().any(|a| a == "--no-stream") =>
        {
            for r in rows()? {
                if r["State"] != "running" {
                    continue;
                }
                let id = r["ID"].as_str().unwrap();
                if let Ok(mem) =
                    fs::read_to_string(format!("/sys/fs/cgroup/hatch-core/{id}/memory.current"))
                {
                    println!(
                        "{}",
                        json!({"ID":id,"Name":r["Names"],"MemUsage":format!("{}B",mem.trim())})
                    );
                }
            }
            Ok(true)
        }
        Some(
            "start" | "stop" | "kill" | "restart" | "pause" | "unpause" | "rm" | "inspect" | "exec"
            | "logs" | "wait",
        ) => action(sub),
        _ => Ok(false),
    }
}
pub fn run(args: &[String]) -> Result<()> {
    match args {
        #[cfg(feature = "legacy-migration")]
        [op, rest @ ..] if op == "migrate" => migrate::run(rest)?,
        [op, rest @ ..] if op == "system" => system::run(rest)?,
        [op, rest @ ..] if op == "api" => api::run(rest)?,
        [op, list] if op == "auth" && list == "list" => registry::list()?,
        [op, name] if op == "push" => image::push(name)?,
        [op, verb, sep, key] if op == "volume" && verb == "rm" && sep == "--" => {
            resources::run(op, &[verb.clone(), key.clone()])?
        }
        [op, verb, sep, key] if op == "image" && verb == "rm" && sep == "--" => {
            run(&["rmi".into(), key.clone()])?
        }
        [op, flag, key] if op == "pull" && flag == "--wincred" => image::pull_wincred(key)?,
        [op, sep, key] if op == "pull" && sep == "--" => image::pull(key)?,
        [op, rest @ ..] if op == "build" => {
            let (tag, recipe) = builder::Recipe::parse(rest)?;
            builder::build(&tag, &recipe)?;
        }
        [op, rest @ ..] if op == "login" => registry::login(rest)?,
        [op, rest @ ..] if op == "logout" => registry::logout(rest)?,
        [op, rest @ ..] if op == "cache" => cache::run(rest)?,
        [op, flag, rest @ ..] if op == "run" && flag == "--rm" => once::run(rest)?,
        [op, flag, rest @ ..] if op == "run" && matches!(flag.as_str(), "-d" | "--detach") => {
            let id = image::create_for(rest, None)?;
            if let Err(e) = mutate("start", &id) {
                let _ = mutate("rm", &id);
                return Err(e);
            }
            println!("{id}");
        }
        [op, key] if op == "port" => {
            let id = resolve(key)?.context("Unknown container")?;
            for p in read(&Path::new(BASE).join(id).join("meta"))?["Publish"]
                .as_array()
                .into_iter()
                .flatten()
            {
                println!(
                    "{}/{} -> {}:{}",
                    p[1],
                    resources::bridge::protocol(p),
                    resources::bridge::display_ip(p),
                    p[0]
                );
            }
        }
        [op, rest @ ..] if matches!(op.as_str(), "backup" | "clone" | "restore" | "snapshots") => {
            ensure!(rest.iter().all(|v| !v.starts_with('-')), "Invalid argument");
            projects::core_run(args)?;
        }
        [op, rest @ ..] if op == "compose" => compose::run(rest)?,
        [kind, rest @ ..] if matches!(kind.as_str(), "volume" | "network") => {
            resources::run(kind, rest)?
        }
        [op, img] if op == "pull" => image::pull(img)?,
        [op, img, path, tag] if matches!(op.as_str(), "import" | "load") => {
            image::import_local(img, path, tag)?
        }
        [op, _] if op == "import" => anyhow::bail!(
            "Use import IMAGE OCI_DIRECTORY TAG for an offline image or pull IMAGE for a registry"
        ),
        [op, verb, rest @ ..] if op == "image" && verb == "inspect" => {
            let (key, format) = match rest {
                [img] => (img, None),
                [flag, fmt, img] if flag == "--format" => (img, Some(fmt)),
                _ => anyhow::bail!("Expected image inspect [--format FORMAT] IMAGE"),
            };
            let mut found = None;
            for (dir, image) in entries(IMAGES, "image")? {
                if image["ref"] == *key || image["info"][0]["Id"] == *key {
                    found = Some((dir, image));
                    break;
                }
            }
            let (dir, image) = found.context("Unknown Core image")?;
            if let Some(fmt) = format {
                let info = &image["info"][0];
                let size = Command::new("/usr/bin/du")
                    .args(["-scb", "--"])
                    .args(overlay::parts(&dir)?)
                    .output()?;
                ensure!(size.status.success(), "Image size unavailable");
                let size = String::from_utf8(size.stdout)?;
                let display = fmt
                    .replace(
                        "{{.Created}}",
                        info["Created"].as_str().unwrap_or("unknown"),
                    )
                    .replace("{{.Os}}", "linux")
                    .replace("{{.Architecture}}", "amd64")
                    .replace("{{json .RepoTags}}", &json!([image["ref"]]).to_string())
                    .replace(
                        "{{.Size}}",
                        // The last line is the total.
                        size.lines()
                            .last()
                            .and_then(|l| l.split_whitespace().next())
                            .context("Missing size")?,
                    );
                println!("{display}");
            } else {
                println!("{}", image["info"]);
            }
        }
        [op, img] if op == "rmi" => {
            image::untag(img)?;
            println!("{img}");
        }
        [op] if op == "images" => write_images(&mut io::stdout().lock())?,
        [op, rest @ ..] if op == "create" => image::create(rest)?,
        [op, rest @ ..] if matches!(op.as_str(), "ps" | "ls" | "list") => listing(rest, true)?,
        [op] if op == "running" => {
            for t in tasks()? {
                if t["status"] == 2 {
                    println!("{}", t["id"].as_str().unwrap())
                }
            }
        }
        _ => ensure!(
            action(args)?,
            "Expected core pull IMAGE | import IMAGE | images | create [--name core-NAME] IMAGE [COMMAND...] | start | stop | kill | restart | exec | inspect | logs | ps | rm"
        ),
    }
    Ok(())
}
