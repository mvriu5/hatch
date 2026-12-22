//! Compatibility commands for the existing hatch namespace. All ctr calls are
//! scoped here. Never switch to the user's Docker socket or the moby namespace.
use super::*;
#[path = "legacy_compose.rs"]
pub mod compose;
use grpc::Grpc;
use std::{
    fs,
    io::{BufRead, BufReader},
    time::Duration,
};
const VOLUMES: &str = "/var/lib/hatch/nerdctl/1935db59/volumes/hatch";
fn ctr() -> Command {
    let mut c = Command::new("/usr/bin/ctr");
    c.args(["--address", CTR, "--namespace", "hatch"]);
    c
}
fn output(c: &mut Command) -> Result<String> {
    let o = c.output()?;
    ensure!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    Ok(String::from_utf8(o.stdout)?)
}
fn object(c: &mut Command) -> Result<Value> {
    Ok(serde_json::from_str(&output(c)?)?)
}
async fn connect() -> Result<Grpc> {
    Grpc::connect(UnixStream::connect(CTR).await?).await
}
fn image_rows() -> Result<Vec<(String, String)>> {
    let mut out = vec![];
    for line in output(ctr().args(["images", "ls"]))?.lines().skip(1) {
        let mut parts = line.split_whitespace();
        let Some(name) = parts.next() else { continue };
        if name.contains('@') || name.starts_with("sha256:") {
            continue;
        }
        if let Some(hash) = parts.nth(1) {
            out.push((name.to_owned(), hash.to_owned()))
        }
    }
    Ok(out)
}
fn image_info(name: &str, hash: &str) -> Result<Value> {
    let blob = |key: &str| -> Result<Value> {
        ensure!(
            key.strip_prefix("sha256:").is_some_and(identity::full_id),
            "Invalid image digest"
        );
        object(ctr().args(["content", "get", key]))
    };
    let mut doc = blob(hash)?;
    if let Some(list) = doc["manifests"].as_array() {
        let desc = list
            .iter()
            .find(|v| v["platform"]["os"] == "linux" && v["platform"]["architecture"] == "amd64")
            .context("Missing Linux amd64 platform")?;
        doc = blob(desc["digest"].as_str().context("Missing platform digest")?)?;
    }
    let id = doc["config"]["digest"].as_str().context("Missing config")?;
    let config = blob(id)?;
    let size = doc["layers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v["size"].as_u64())
        .sum::<u64>();
    Ok(
        json!({"Id":id,"Created":config["created"],"Os":config["os"],"Architecture":config["architecture"],"Config":config["config"],"Size":size,"RepoTags":[name],"RepoDigests":[format!("{name}@{hash}")]}),
    )
}
fn images(args: &[String]) -> Result<()> {
    let list = image_rows()?;
    if args.first().is_some_and(|v| v == "inspect") {
        let key = args.last().context("Expected image")?;
        let full = core::image::qualified(key);
        if let Some((name, hash)) = list
            .iter()
            .find(|(n, h)| *n == full || h == key || n == key)
        {
            let v = image_info(name, hash)?;
            if let Some(f) = format_arg(args) {
                println!(
                    "{}",
                    f.replace("{{.Created}}", v["Created"].as_str().unwrap_or("unknown"))
                        .replace("{{.Os}}", "linux")
                        .replace("{{.Architecture}}", "amd64")
                        .replace("{{json .RepoTags}}", &v["RepoTags"].to_string())
                        .replace("{{.Size}}", &v["Size"].to_string())
                );
            } else {
                println!("{}", json!([v]))
            }
            return Ok(());
        }
        return check(standalone_cmd().arg("image").args(args));
    }
    ensure!(
        args.is_empty() || matches!(args[0].as_str(), "ls" | "list") || args[0].starts_with('-'),
        "Unknown image command"
    );
    for (name, hash) in list {
        let (repo, tag) = name.rsplit_once(':').unwrap_or((&name, "<none>"));
        if format_arg(args).is_some() {
            println!(
                "{}",
                json!({"Repository":repo,"Tag":tag,"ID":hash,"Digest":hash,"Runtime":"containerd"})
            )
        } else {
            println!("{name}")
        }
    }
    if format_arg(args).is_some() {
        check(standalone_cmd().args([
            "image",
            "ls",
            "-a",
            "--no-trunc",
            "--digests",
            "--format",
            "{{json .}}",
        ]))
    } else {
        core::run(&["images".into()])
    }
}
fn standalone_cmd() -> Command {
    let mut c = Command::new("/proc/self/exe");
    c.arg("--core-only");
    c
}
fn format_arg(args: &[String]) -> Option<&str> {
    args.iter().enumerate().find_map(|(i, a)| {
        if a == "--format" || a == "-f" {
            args.get(i + 1).map(String::as_str)
        } else {
            a.strip_prefix("--format=")
        }
    })
}
fn volumes() -> Result<Vec<String>> {
    let mut names = vec![];
    if Path::new(VOLUMES).is_dir() {
        for e in fs::read_dir(VOLUMES)? {
            let e = e?;
            let n = e.file_name().to_string_lossy().into_owned();
            if e.file_type()?.is_dir()
                && isolated::valid_name(&n)
                && e.path().join("_data").is_dir()
            {
                names.push(n)
            }
        }
    }
    Ok(names)
}
pub fn volume(name: &str) -> Option<std::path::PathBuf> {
    if !isolated::valid_name(name) {
        return None;
    }
    let p = Path::new(VOLUMES).join(name).join("_data");
    (p.is_dir() && p.canonicalize().ok()? == p).then_some(p)
}
fn volume_info(name: &str) -> Result<Value> {
    let p = volume(name).context("Invalid local volume")?;
    let size = output(
        Command::new("/usr/bin/du")
            .args(["-sx", "-B1", "--"])
            .arg(&p),
    )?;
    Ok(
        json!({"Name":name,"Mountpoint":p,"Driver":"local","Scope":"local","Size":format!("{}B",size.split_whitespace().next().context("Missing usage")?)}),
    )
}
fn resources(args: &[String]) -> Result<()> {
    let op = args.get(1).context("Expected operation")?;
    let key = args.last().unwrap();
    if args[0] == "system" && op == "df" {
        let mut data = object(standalone_cmd().args(args))?;
        let rows = data["Volumes"].as_array_mut().context("Missing volumes")?;
        for name in volumes()? {
            rows.push(volume_info(&name)?)
        }
        println!("{data}");
        return Ok(());
    }
    if args[0] == "volume" {
        if op == "ls" {
            for n in volumes()? {
                println!("{n}")
            }
        } else if volume(key).is_some() {
            ensure!(
                op == "inspect",
                "Existing legacy volume. Back it up before migration"
            );
            let info = volume_info(key)?;
            if let Some(f) = format_arg(args) {
                println!(
                    "{}",
                    f.replace("{{.Name}}", key).replace(
                        "{{.Mountpoint}}",
                        info["Mountpoint"].as_str().unwrap_or_default()
                    )
                );
            } else {
                println!("{}", json!([info]))
            }
            return Ok(());
        }
    } else if args[0] == "network" {
        for net in legacy_net::networks()? {
            let item = json!({"ID":net["nerdctlID"],"Name":net["name"],"Driver":"bridge","Labels":net["nerdctlLabels"]});
            if op == "ls" {
                println!("{item}")
            } else if net["name"] == *key {
                ensure!(op == "inspect", "Legacy network is reserved");
                println!("{}", json!([item]));
                return Ok(());
            }
        }
    }
    check(standalone_cmd().args(args))
}
pub async fn create(args: &[String], publish: Option<(u16, u16)>) -> Result<String> {
    let id = core::random_id()?;
    let mut cmd = ctr();
    cmd.args(["containers", "create", "--seccomp"]);
    if isolated::crun_available() {
        cmd.args(["--runc-binary", isolated::CRUN]);
    }
    let mut it = args[1..].iter().peekable();
    let mut name = &id[..12];
    while it.peek().is_some_and(|v| v.starts_with('-')) {
        match it.next().unwrap().as_str() {
            "--name" => name = it.next().context("Missing name")?,
            "--network" | "--net" => ensure!(
                it.next().is_some_and(|a| a == "none"),
                "Use an isolated network"
            ),
            "--network=none" | "--net=none" | "--pull=never" => (),
            "--cap-drop" => ensure!(it.next().is_some_and(|v| v == "ALL"), "Expected ALL"),
            "--security-opt" => ensure!(
                it.next().is_some_and(|v| v == "no-new-privileges=true"),
                "Unknown security option"
            ),
            "--label" | "-l" => {
                let v = it.next().context("Missing label")?;
                ensure!(
                    !v.starts_with("nerdctl/") && !v.starts_with("containerd.io/"),
                    "Reserved label"
                );
                cmd.args(["--label", v]);
            }
            "--env" | "-e" => {
                cmd.args(["--env", it.next().context("Expected variable")?]);
            }
            "--read-only" => {
                cmd.arg("--read-only");
            }
            "--memory" => {
                let v = it.next().context("Missing memory limit")?;
                let b = if let Some(m) = v.strip_suffix(['m', 'M']) {
                    m.parse::<u64>()?
                        .checked_mul(1048576)
                        .context("Memory overflow")?
                } else {
                    v.parse()?
                };
                cmd.arg("--memory-limit").arg(b.to_string());
            }
            v => anyhow::bail!("Unsupported native create flag {v}. Use hatch core create"),
        }
    }
    ensure!(
        isolated::valid_name(name) && core::resolve(name)?.is_none(),
        "Invalid or reserved name"
    );
    let image = core::image::qualified(it.next().context("Expected image")?);
    let dir = Path::new(fast::ROOT).join(&id);
    for (k, v) in [
        ("namespace", "hatch"),
        (
            "networks",
            if publish.is_some() {
                r#"["bridge"]"#
            } else {
                r#"["none"]"#
            },
        ),
        ("state-dir", dir.to_str().unwrap()),
        ("auto-remove", "false"),
        ("name", name),
        (
            "log-config",
            r#"{"driver":"json-file","address":"/run/containerd/containerd.sock"}"#,
        ),
    ] {
        cmd.arg("--label").arg(format!("nerdctl/{k}={v}"));
    }
    cmd.arg(image).arg(&id).args(it);
    fs::create_dir_all(fast::ROOT)?;
    fs::create_dir_all(isolated::NAMES)?;
    let lock = fs::File::open(isolated::NAMES)?;
    lock.lock()?;
    let path = Path::new(isolated::NAMES).join(name);
    ensure!(
        !path.try_exists()?
            && !service::catalog::rows(connect().await?)
                .await?
                .iter()
                .any(|r| r["Names"] == name),
        "Name already in use"
    );
    fs::create_dir(&dir)?;
    let net = if let Some((host, container)) = publish {
        json!({"portMappings":[{"HostPort":host,"ContainerPort":container,"HostIP":"127.0.0.1","Protocol":"tcp"}]})
    } else {
        json!({})
    };
    fs::write(dir.join("network-config.json"), serde_json::to_vec(&net)?)?;
    if let Err(e) = check(&mut cmd) {
        let _ = fs::remove_dir_all(&dir);
        return Err(e);
    }
    if let Err(e) = fast::configure(&id).await {
        let _ = ctr().args(["containers", "rm", &id]).status();
        let _ = fs::remove_dir_all(&dir);
        return Err(e);
    }
    fs::write(path, &id)?;
    Ok(id)
}

fn details(id: &str, row: &Value) -> Result<Value> {
    let c = object(ctr().args(["containers", "info", id]))?;
    let labels = &c["Labels"];
    let proc = &c["Spec"]["process"];
    let mounts = labels
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(k, _)| k.starts_with("nerdctl/mounts."))
        .filter_map(|(_, v)| serde_json::from_str::<Value>(v.as_str()?).ok())
        .collect::<Vec<_>>();
    let code = row["Status"]
        .as_str()
        .and_then(|s| s.strip_prefix("Exited ("))
        .and_then(|s| s.split_once(')'))
        .and_then(|(v, _)| v.parse::<u32>().ok())
        .unwrap_or(0);
    let parse = |k: &str| {
        labels[k]
            .as_str()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
    };
    Ok(
        json!({"Id":id,"Name":row["Names"],"Created":c["CreatedAt"],"Image":c["Image"],"State":{"Status":row["State"],"Running":row["State"]=="running","Paused":row["State"]=="paused","ExitCode":code,"Health":parse("nerdctl/healthstate")},"Config":{"Image":c["Image"],"Env":proc["env"],"Cmd":proc["args"],"Healthcheck":parse("nerdctl/healthcheck")},"HostConfig":parse("nerdctl/host-config"),"Mounts":mounts}),
    )
}
fn select<'a>(items: &'a [Value], key: &str) -> Result<&'a Value> {
    let mut matches = items.iter().filter(|v| {
        v["Names"] == key
            || (key.len() >= 12 && v["ID"].as_str().is_some_and(|id| id.starts_with(key)))
    });
    let row = matches
        .next()
        .with_context(|| format!("no such container: {key}"))?;
    ensure!(matches.next().is_none(), "Ambiguous container");
    Ok(row)
}
fn task_exec(id: &str, tty: bool, words: &[String]) -> Result<Command> {
    ensure!(!words.is_empty(), "Expected command");
    let mut cmd = ctr();
    cmd.args(["tasks", "exec", "--exec-id", &core::random_id()?]);
    if tty {
        cmd.arg("--tty");
    }
    cmd.arg(id).args(words);
    Ok(cmd)
}
async fn health(id: &str, row: &Value) -> Result<()> {
    let d = details(id, row)?;
    let h = &d["Config"]["Healthcheck"];
    let test = h["Test"].as_array().context("No health check")?;
    let mut words = test
        .iter()
        .map(|v| v.as_str().map(str::to_owned).context("Invalid check"))
        .collect::<Result<Vec<_>>>()?;
    match words.first().map(String::as_str) {
        Some("CMD") => {
            words.remove(0);
        }
        Some("CMD-SHELL") => {
            words[0] = "-c".into();
            words.insert(0, "/bin/sh".into());
        }
        _ => anyhow::bail!("Unknown health check"),
    }
    let limit = h["Timeout"]
        .as_u64()
        .filter(|v| *v > 0)
        .unwrap_or(30_000_000_000);
    let cmd = task_exec(id, false, &words)?;
    let ok = tokio::time::timeout(
        Duration::from_nanos(limit),
        tokio::process::Command::from(cmd)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .is_ok_and(|r| r.is_ok_and(|o| o.status.success()));
    let state = json!({"Status":if ok{"healthy"}else{"unhealthy"},"FailingStreak":if ok{0}else{1}});
    fast::set_label(
        &mut connect().await?,
        id,
        "nerdctl/healthstate",
        &state.to_string(),
    )
    .await?;
    ensure!(ok, "Health check failed");
    Ok(())
}
async fn remove(id: &str, row: &Value, force: bool) -> Result<()> {
    ensure!(
        identity::full_id(id) && row["ID"] == id,
        "Invalid container ID"
    );
    if row["State"] == "running" || row["State"] == "paused" {
        ensure!(force, "Stop the container first");
        fast::stop(id, true).await?;
    }
    let _lock = exited::lock(id)?;
    fast::release(id, None).await?;
    check(ctr().args(["containers", "rm", id]))?;
    if let Some(name) = row["Names"].as_str().filter(|n| isolated::valid_name(n)) {
        let path = Path::new(isolated::NAMES).join(name);
        if fs::read_to_string(&path).is_ok_and(|owner| owner == id) {
            fs::remove_file(path)?;
        }
    }
    let dir = Path::new(fast::ROOT).join(id);
    if dir.is_dir() {
        fs::remove_dir_all(dir)?;
    }
    Ok(())
}
pub async fn run(args: &[String]) -> Result<()> {
    let args = if args.first().is_some_and(|v| v == "container") {
        &args[1..]
    } else {
        args
    };
    let (verb, rest) = args.split_first().context("Expected command")?;
    let op = verb.as_str();
    match op {
        "version" => return check(ctr().arg("version")),
        "create" if isolated::candidate(args) => {
            println!("{}", create(args, None).await?);
            return Ok(());
        }
        "create" => return core::run(args),
        "run" | "pull" | "rmi" => return core::run(args),
        "info" | "build" => return check(standalone_cmd().args(args)),
        "system" | "network" | "volume" => return resources(args),
        "images" => return images(rest),
        "image" if rest.first().is_some_and(|v| v == "rm") => {
            return check(standalone_cmd().args(args));
        }
        "image" => return images(rest),
        "tag" if rest.len() == 2 => {
            return check(ctr().args([
                "images",
                "tag",
                &core::image::qualified(&rest[0]),
                &core::image::qualified(&rest[1]),
            ]));
        }
        _ => (),
    }
    let items = service::catalog::rows(connect().await?).await?;
    if matches!(op, "ps" | "ls" | "list") {
        return core::cli::print_rows(args, false, items);
    }
    if op == "stats" {
        for r in &items {
            if r["State"] != "running" {
                continue;
            }
            let id = r["ID"].as_str().unwrap();
            let c = object(ctr().args(["containers", "info", id]))?;
            if let Some(path) = c["Spec"]["linux"]["cgroupsPath"].as_str() {
                let p = Path::new("/sys/fs/cgroup").join(path.trim_start_matches('/'));
                if let Ok(mem) = fs::read_to_string(p.join("memory.current")) {
                    println!(
                        "{}",
                        json!({"ID":id,"Name":r["Names"],"MemUsage":format!("{}B",mem.trim())})
                    );
                }
            }
        }
        return Ok(());
    }
    let fmt = format_arg(rest);
    let mut i = 0;
    let mut force = false;
    let mut tty = false;
    let mut tail = None;
    while i < rest.len() && rest[i].starts_with('-') {
        match rest[i].as_str() {
            "--" => {
                i += 1;
                break;
            }
            "-f" | "--force" if op == "rm" => force = true,
            "--format" | "-f" if op == "inspect" => i += 1,
            f if op == "inspect" && f.starts_with("--format=") => (),
            "--tail" if op == "logs" => {
                i += 1;
                tail = Some(rest.get(i).context("Missing count")?.parse::<usize>()?);
            }
            "-i" | "-it" | "-t" if op == "exec" => tty |= rest[i].contains('t'),
            v => anyhow::bail!("Unsupported option {v}"),
        }
        i += 1;
    }
    ensure!(i < rest.len(), "Missing target for {op}");
    let mut out = vec![];
    for key in &rest[i..] {
        let row = select(&items, key)?;
        let id = row["ID"].as_str().context("Missing ID")?;
        ensure!(identity::full_id(id), "Invalid ID");
        match op {
            "inspect" => {
                let d = details(id, row)?;
                match fmt {
                    None => out.push(d),
                    Some("{{.Id}}" | "{{.ID}}") => println!("{id}"),
                    Some("{{.State.Status}}") => println!("{}", row["State"].as_str().unwrap()),
                    Some("{{json .Name}}\t{{json .Mounts}}") => {
                        println!("{}\t{}", d["Name"], d["Mounts"])
                    }
                    Some("{{json .}}") => println!("{d}"),
                    _ => anyhow::bail!("Unsupported inspect format"),
                }
            }
            "exec" => return Err(task_exec(id, tty, &rest[i + 1..])?.exec().into()),
            "healthcheck" => health(id, row).await?,
            "restart" | "start" | "stop" | "kill" => {
                if op != "start" {
                    fast::stop(id, op == "kill").await?;
                }
                if matches!(op, "restart" | "start") {
                    ensure!(
                        fast::start(connect().await?, id, None).await?,
                        "Container running or unsupported runtime configuration"
                    );
                }
                println!("{key}");
            }
            "pause" | "unpause" => {
                connect().await?.pause_dev(id, op == "pause").await?;
                println!("{key}");
            }
            "rm" => {
                remove(id, row, force).await?;
                println!("{key}")
            }
            "port" => println!("{}", row["Ports"].as_str().unwrap_or_default()),
            "top" => check(ctr().args(["tasks", "ps", id]))?,
            "logs" => {
                let file = Path::new(fast::ROOT)
                    .join(id)
                    .join(format!("{id}-json.log"));
                if !file.try_exists()? {
                    continue;
                }
                let mut lines = std::collections::VecDeque::new();
                for line in BufReader::new(fs::File::open(file)?).lines() {
                    let line = line?;
                    let Ok(v) = serde_json::from_str::<Value>(&line) else {
                        continue;
                    };
                    let text = v["log"].as_str().unwrap_or_default();
                    if let Some(n) = tail {
                        lines.push_back(text.to_owned());
                        if lines.len() > n {
                            lines.pop_front();
                        }
                    } else {
                        print!("{text}")
                    }
                }
                for line in lines {
                    print!("{line}")
                }
            }
            "wait" => loop {
                if let Some(code) = exited::code(id) {
                    println!("{code}");
                    break;
                }
                let tasks = connect().await?.list("hatch").await?;
                let task = tasks
                    .tasks
                    .iter()
                    .find(|t| t.id == id)
                    .context("Task not started")?;
                if task.state == 3 {
                    println!("{}", task.exit_code);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            },
            _ => anyhow::bail!(
                "Unsupported native operation {op}. Use hatch docker for Docker-managed projects"
            ),
        }
    }
    if op == "inspect" && fmt.is_none() {
        println!("{}", json!(out))
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn matching_is_unambiguous() {
        let rows = [
            json!({"ID":"abc1234567890","Names":"foo"}),
            json!({"ID":"abc1234567891","Names":"bar"}),
        ];
        assert!(select(&rows, "abc123456789").is_err());
        assert!(select(&rows, "foo").is_ok());
        assert!(select(&rows, "../foo").is_err());
    }
}
