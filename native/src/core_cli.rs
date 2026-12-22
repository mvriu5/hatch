use super::*;
fn listing(args: &[String], core_only: bool) -> Result<()> {
    print_rows(args, core_only, rows()?)
}
pub(crate) fn print_rows(args: &[String], core_only: bool, items: Vec<Value>) -> Result<()> {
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
            println!("{id}");
        } else if let Some(t) = fmt {
            if t.starts_with("{{json .}}") {
                println!(
                    "{row}{}",
                    if t.contains('\t') {
                        format!(
                            "\t{}\t{}\t{}",
                            row["Project"], row["Folder"], row["Service"]
                        )
                    } else {
                        String::new()
                    }
                )
            } else {
                let mut line = t.clone();
                for (k, v) in row.as_object().unwrap() {
                    line = line.replace(&format!("{{{{.{k}}}}}"), v.as_str().unwrap_or(""));
                }
                println!("{line}");
            }
        } else if core_only {
            println!("{row}")
        } else {
            println!(
                "{}\t{}\t{}\t{}",
                &id[..12],
                row["Image"],
                row["Status"],
                row["Names"]
            );
        }
    }
    Ok(())
}
fn bindings(meta: &Value) -> Value {
    let mut out = json!({});
    for p in meta["Publish"].as_array().into_iter().flatten() {
        let key = format!("{}/tcp", p[1]);
        if out[&key].is_null() {
            out[&key] = json!([])
        }
        out[&key]
            .as_array_mut()
            .unwrap()
            .push(json!({"HostIp":"127.0.0.1","HostPort":p[0].to_string()}));
    }
    out
}
fn inspect(id: &str) -> Result<Value> {
    let dir = Path::new(BASE).join(id);
    let m = read(&dir.join("meta"))?;
    let spec = read(&dir.join("config.json"))?;
    let mut st = state(&dir)?;
    st.as_object_mut().unwrap().remove("Token");
    Ok(
        json!({"Id":id,"Name":m["name"],"Created":m["created"],"State":st,
        "Config":{"Image":m["image"],"Env":spec["process"]["env"],"Cmd":spec["process"]["args"]},
        "NetworkSettings":{"IPAddress":m["IPAddress"],"Ports":bindings(&m)},"HostConfig":{"PortBindings":bindings(&m),"NetworkMode":m["NetworkMode"].as_str().unwrap_or("none"),"ReadonlyRootfs":true,"CapDrop":["ALL"]},"Mounts":resources::mounts(&m),"Runtime":"core"}),
    )
}
// Mount inventory is a snapshot. A container may disappear after ps.
// Retry only the affected batch and never suppress other inspection errors.
fn mounts(keys: &[&str], format: &str) -> Result<()> {
    if keys.is_empty() {
        return Ok(());
    }
    let out = legacy_command()
        .args(["container", "inspect", "--format", format])
        .args(keys)
        .output()?;
    if out.status.success() {
        print!("{}", String::from_utf8(out.stdout)?);
        return Ok(());
    }
    let err = String::from_utf8_lossy(&out.stderr);
    ensure!(
        keys.iter()
            .any(|id| err.contains(&format!("no such container: {id}"))),
        "{err}"
    );
    if keys.len() > 1 {
        let (a, b) = keys.split_at(keys.len() / 2);
        mounts(a, format)?;
        mounts(b, format)?;
    }
    Ok(())
}

fn action(args: &[String], mixed: bool) -> Result<bool> {
    let Some((op, rest)) = args.split_first() else {
        return Ok(false);
    };
    match op.as_str() {
        "start" | "stop" | "restart" | "kill" | "pause" | "unpause" | "rm" => {
            let force = op == "rm" && rest.first().is_some_and(|s| s == "-f");
            let keys = &rest[usize::from(force)..];
            let ids = keys
                .iter()
                .map(|k| resolve(k))
                .collect::<Result<Vec<_>>>()?;
            if mixed && ids.iter().all(Option::is_none) {
                return Ok(false);
            }
            ensure!(
                !keys.is_empty() && keys.iter().all(|s| !s.starts_with('-')),
                "Unsupported options for Core"
            );
            if !mixed {
                ensure!(ids.iter().all(Option::is_some), "Unknown Core container")
            }
            for (k, id) in keys.iter().zip(ids) {
                if let Some(id) = id {
                    mutate(if force { "force-rm" } else { op }, &id)?;
                    println!("{k}");
                } else {
                    let mut cmd = legacy_command();
                    cmd.arg(op);
                    if force {
                        cmd.arg("-f");
                    }
                    check(cmd.arg(k))?;
                }
            }
        }
        "inspect" => {
            let (fmt, keys) = if rest.len() > 2 && rest[0] == "--format" {
                (Some(rest[1].as_str()), &rest[2..])
            } else {
                (None, rest)
            };
            let ids = keys
                .iter()
                .map(|k| resolve(k))
                .collect::<Result<Vec<_>>>()?;
            if mixed
                && let Some(format @ "{{json .Name}}\t{{json .Mounts}}") = fmt
                && !keys.is_empty()
                && keys.iter().all(|k| identity::full_id(k))
            {
                let mut native = Vec::new();
                for (key, id) in keys.iter().zip(ids) {
                    if let Some(id) = id {
                        let dir = Path::new(BASE).join(id);
                        match read(&dir.join("meta")) {
                            Ok(m) => println!("{}\t{}", m["name"], json!(resources::mounts(&m))),
                            Err(_) if !dir.try_exists()? => continue,
                            Err(e) => return Err(e),
                        }
                    } else {
                        native.push(key.as_str());
                    }
                }
                mounts(&native, format)?;
                return Ok(true);
            }
            if mixed && ids.iter().all(Option::is_none) {
                return Ok(false);
            }
            let mut output = vec![];
            for (k, id) in keys.iter().zip(ids) {
                if let Some(id) = id {
                    let row = inspect(&id)?;
                    match fmt {
                        None => output.push(row),
                        Some("{{.Id}}") => println!("{id}"),
                        Some("{{.State.Status}}") => {
                            println!("{}", row["State"]["Status"].as_str().unwrap())
                        }
                        Some("{{json .Name}}\t{{json .Mounts}}") => {
                            println!("{}\t{}", row["Name"], row["Mounts"])
                        }
                        _ => anyhow::bail!("Unsupported Core inspect format"),
                    }
                } else {
                    ensure!(mixed && !k.starts_with('-'), "Unknown Core container");
                    let mut cmd = legacy_command();
                    cmd.args(["container", "inspect"]);
                    if let Some(format) = fmt {
                        check(cmd.args(["--format", format, k]))?;
                    } else {
                        let out = cmd.arg(k).output()?;
                        ensure!(out.status.success(), "Inspect failed");
                        output.extend(serde_json::from_slice::<Vec<Value>>(&out.stdout)?);
                    }
                }
            }
            if fmt.is_none() {
                println!("{}", json!(output))
            }
        }
        "logs" | "wait" => {
            let Some(id) = rest.last().map(|k| resolve(k)).transpose()?.flatten() else {
                return Ok(false);
            };
            let dir = Path::new(BASE).join(id);
            if op == "logs" {
                if !dir.join("output").exists() {
                    return Ok(true);
                }
                let mut cmd = Command::new("/usr/bin/tail");
                let n = rest
                    .windows(2)
                    .find(|p| p[0] == "--tail")
                    .map(|p| p[1].parse::<usize>())
                    .transpose()?;
                cmd.arg("-n").arg(n.map_or("+1".into(), |n| n.to_string()));
                check(cmd.arg(dir.join("output")))?;
            } else {
                loop {
                    let st = state(&dir)?;
                    if st["Running"] != true {
                        println!("{}", st["ExitCode"]);
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(50));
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
    if !compat_available() {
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
            for dir in dirs(IMAGES)? {
                let image = read(&dir.join("image"))?;
                let name = image["ref"].as_str().context("Missing image reference")?;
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
    } else if !Path::new(BASE).exists() || dirs(BASE)?.is_empty() {
        return Ok(false);
    }
    match sub.first().map(String::as_str) {
        Some("ps" | "list" | "ls") => {
            supported(args)?;
            if compat_available() {
                check(legacy_command().args(args))?;
            }
            listing(sub, false)?;
            Ok(true)
        }
        Some("stats")
            if sub.iter().any(|a| a == "{{json .}}") && sub.iter().any(|a| a == "--no-stream") =>
        {
            supported(args)?;
            if compat_available() {
                check(legacy_command().args(args))?;
            }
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
        ) => {
            supported(args)?;
            action(sub, !standalone())
        }
        _ => Ok(false),
    }
}
pub fn run(args: &[String]) -> Result<()> {
    match args {
        [op, flag] if op == "system" && flag == "df" => {
            resources::inventory(&[
                "system".into(),
                "df".into(),
                "-v".into(),
                "--format".into(),
                "{{json .}}".into(),
            ])?;
        }
        [op, verb, sep, key] if op == "volume" && verb == "rm" && sep == "--" => {
            resources::run(op, &[verb.clone(), key.clone()])?
        }
        [op, verb, sep, key] if op == "image" && verb == "rm" && sep == "--" => {
            run(&["rmi".into(), key.clone()])?
        }
        [op, sep, key] if op == "pull" && sep == "--" => image::pull(key)?,
        [op, flag, tag, sep, dir] if op == "build" && flag == "--tag" && sep == "--" => {
            builder::build(tag, &compose::path_arg(dir)?)?
        }
        [op, flag, rest @ ..] if op == "run" && flag == "--rm" => once::run(rest)?,
        [op, flag, tag, dir] if op == "build" && matches!(flag.as_str(), "-t" | "--tag") => {
            builder::build(tag, &compose::path_arg(dir)?)?
        }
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
                println!("{}/tcp -> 127.0.0.1:{}", p[1], p[0]);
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
        [op, img] if op == "import" => image::import(img, None)?,
        [op, img, path, tag] if op == "load" => image::import(img, Some((path, tag)))?,
        [op, verb, rest @ ..] if op == "image" && verb == "inspect" => {
            let (key, format) = match rest {
                [img] => (img, None),
                [flag, fmt, img] if flag == "--format" => (img, Some(fmt)),
                _ => anyhow::bail!("Expected image inspect [--format FORMAT] IMAGE"),
            };
            let mut found = None;
            for dir in dirs(IMAGES)? {
                let image = read(&dir.join("image"))?;
                if image["ref"] == *key || image["info"][0]["Id"] == *key {
                    found = Some((dir, image));
                    break;
                }
            }
            let (dir, image) = found.context("Unknown Core image")?;
            if let Some(fmt) = format {
                let info = &image["info"][0];
                let size = Command::new("/usr/bin/du")
                    .args(["-sb", "--"])
                    .arg(dir.join("rootfs"))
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
                        size.split_whitespace().next().context("Missing size")?,
                    );
                println!("{display}");
            } else {
                println!("{}", image["info"]);
            }
        }
        [op, img] if op == "rmi" => {
            let _guard = catalog()?;
            let path = image::find(img)?;
            let trash = Stage(Path::new(IMAGES).join(format!(".removed-{}", random_id()?)));
            fs::rename(path, &trash.0)?;
            println!("{img}");
        }
        [op] if op == "images" => {
            for dir in dirs(IMAGES)? {
                println!("{}", read(&dir.join("image"))?["ref"].as_str().unwrap())
            }
        }
        [op, rest @ ..] if op == "create" => image::create(rest)?,
        [op, rest @ ..] if op == "ps" => listing(rest, true)?,
        [op] if op == "running" => {
            for t in tasks()? {
                if t["status"] == 2 {
                    println!("{}", t["id"].as_str().unwrap())
                }
            }
        }
        _ => ensure!(
            action(args, false)?,
            "Expected core pull IMAGE | import IMAGE | images | create [--name core-NAME] IMAGE [COMMAND...] | start | stop | kill | restart | exec | inspect | logs | ps | rm"
        ),
    }
    Ok(())
}
