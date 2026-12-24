//! One-time conversion of a trusted local image. The runtime never opens
//! containerd storage and only reads Hatch-owned copies.
use super::*;

fn output(cmd: &mut Command) -> Result<String> {
    let out = cmd.output()?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(String::from_utf8(out.stdout)?)
}
pub fn find(image: &str) -> Result<PathBuf> {
    // The short and the qualified Docker Hub name mean the same image.
    let full = qualified(image);
    let mut same = None;
    for (dir, data) in entries(IMAGES, "image")? {
        let name = data["ref"].clone();
        if name == image {
            return Ok(dir);
        }
        if name.as_str().is_some_and(|n| qualified(n) == full) {
            same = Some(dir);
        }
    }
    same.with_context(|| format!("Image {image} missing. Run hatch core pull IMAGE"))
}
fn digest(d: &Value) -> Result<&str> {
    d["digest"]
        .as_str()
        .and_then(|s| s.strip_prefix("sha256:"))
        .filter(|s| identity::full_id(s))
        .context("Expected SHA-256 descriptor")
}
fn blob(dir: &Path, d: &Value) -> Result<Value> {
    let hash = digest(d)?;
    let file = dir.join("blobs/sha256").join(hash);
    ensure!(
        fs::metadata(&file)?.len() <= 16 * 1024 * 1024,
        "Oversized metadata"
    );
    let sum = output(Command::new("/usr/bin/sha256sum").arg(&file))?;
    ensure!(
        sum.split_whitespace().next() == Some(hash),
        "Blob digest mismatch"
    );
    read(&file)
}
fn select<'a>(index: &'a Value, tag: Option<&str>) -> Result<&'a Value> {
    let mut items = index["manifests"]
        .as_array()
        .context("Missing OCI manifests")?
        .iter()
        .filter(|v| {
            if let Some(t) = tag {
                v["annotations"]["org.opencontainers.image.ref.name"] == t
            } else {
                v["platform"]["os"] == "linux" && v["platform"]["architecture"] == "amd64"
            }
        });
    let d = items
        .next()
        .context("Missing OCI tag or Linux amd64 manifest")?;
    ensure!(items.next().is_none(), "Ambiguous OCI selection");
    Ok(d)
}
/// Skopeo resolves the registry protocol. Import only the resulting local
/// layout, without a Docker credential helper or a containerd namespace.
pub(crate) fn qualified(image: &str) -> String {
    match image.split_once('/') {
        None => format!("docker.io/library/{image}"),
        Some((host, _)) if host.contains('.') || host.contains(':') || host == "localhost" => {
            image.to_owned()
        }
        _ => format!("docker.io/{image}"),
    }
}
pub fn pull(local_name: &str) -> Result<()> {
    let image = qualified(local_name);
    let (host, repo) = image
        .split_once('/')
        .context("Use a fully qualified registry/repository:tag")?;
    ensure!(
        (host.contains('.') || host.contains(':') || host == "localhost")
            && !repo.is_empty()
            && image
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-:/@".contains(&b))
            && !image.starts_with('-')
            && !image.contains("://")
            && !host.contains('@'),
        "Invalid registry reference"
    );
    mkdir(Path::new(ROOT))?;
    let tmp = Stage::new(ROOT)?;
    let layout = tmp.0.join("layout");
    let path = layout.to_str().context("Invalid layout")?;
    let (lock, layers) = cache::layers()?;
    let mut cmd = registry::skopeo()?;
    cmd.args(["--override-os", "linux", "--override-arch", "amd64", "copy"]);
    match registry::credentials(host)? {
        Some(file) => cmd.arg("--src-authfile").arg(file),
        None => cmd.arg("--src-no-creds"),
    };
    check(cmd.args([
        "--src-tls-verify=true",
        "--dest-shared-blob-dir",
        layers.to_str().context("Invalid cache path")?,
        &format!("docker://{image}"),
        &format!("oci:{path}:core"),
    ]))?;
    // The layout only holds an index. Its blobs live in the shared cache.
    let blobs = layout.join("blobs");
    if blobs.is_dir() {
        fs::remove_dir_all(&blobs)?;
    }
    std::os::unix::fs::symlink(&layers, &blobs)?;
    import(local_name, Some((path, "core")))?;
    let index = read(&layout.join("index.json"))?;
    let mut used = vec![];
    for desc in index["manifests"].as_array().into_iter().flatten() {
        let hash = digest(desc)?;
        used.push(hash.to_owned());
        let manifest = read(&layers.join("sha256").join(hash))?;
        let parts = manifest["layers"].as_array().into_iter().flatten();
        for part in parts.chain([&manifest["config"]]) {
            used.push(digest(part)?.to_owned());
        }
    }
    cache::used(lock, &used)
}
fn unused(image: &str) -> Result<()> {
    for (_, data) in entries(IMAGES, "image")? {
        ensure!(data["ref"] != image, "Already imported. Use a fresh tag");
    }
    Ok(())
}
/// Remove a tag. Containers keep their layer until the last one is gone.
pub fn untag(image: &str) -> Result<()> {
    let _guard = catalog()?;
    release(&find(image)?)
}
/// Move a tag to another image. Existing containers keep the previous one.
pub fn retag(from: &str, to: &str) -> Result<()> {
    let _guard = catalog()?;
    let path = find(from)?;
    if let Ok(old) = find(to) {
        if old == path {
            return Ok(());
        }
        release(&old)?;
    }
    let mut data = read(&path.join("image"))?;
    data["ref"] = json!(to);
    if let Some(digest) = data["info"][0]["RepoDigests"][0]
        .as_str()
        .and_then(|d| d.rsplit_once('@'))
        .map(|(_, d)| format!("{to}@{d}"))
    {
        data["info"][0]["RepoDigests"] = json!([digest]);
    }
    write(&path.join("image"), &data)
}
fn release(path: &Path) -> Result<()> {
    let id = path
        .file_name()
        .and_then(|n| n.to_str())
        .context("Invalid image")?;
    if overlay::users(id)? {
        let mut data = read(&path.join("image"))?;
        data["ref"] = Value::Null;
        return write(&path.join("image"), &data);
    }
    let trash = Stage(Path::new(IMAGES).join(format!(".removed-{}", random_id()?)));
    fs::rename(path, &trash.0)?;
    layers::collect()
}
/// The process an image starts, resolved against its files.
fn configured(root: &Path, cfg: &Value) -> Result<Value> {
    let list = |v: &Value| v.as_array().cloned().unwrap_or_default();
    let mut args = list(&cfg["Entrypoint"]);
    args.extend(list(&cfg["Cmd"]));
    let user = cfg["User"].as_str().filter(|u| !u.is_empty());
    let (user, home) = process::user(root, user.unwrap_or("0"))?;
    let mut env = list(&cfg["Env"]);
    let has = |env: &[Value], key: &str| {
        env.iter()
            .any(|v| v.as_str().is_some_and(|v| v.starts_with(key)))
    };
    if !has(&env, "PATH=") {
        env.push(json!(
            "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
        ));
    }
    if !has(&env, "HOME=") {
        env.push(json!(format!("HOME={}", home.as_deref().unwrap_or("/"))));
    }
    let cwd = cfg["WorkingDir"]
        .as_str()
        .filter(|d| !d.is_empty())
        .unwrap_or("/");
    ensure!(cwd.starts_with('/'), "Invalid working directory");
    Ok(json!({"args":args,"env":env,"user":user,"cwd":cwd}))
}
/// Unpack a whole image into one directory and return its process.
fn flatten(temp: &Path, source: &Path, mut desc: Value) -> Result<Value> {
    let tool = if Path::new("/usr/bin/umoci").is_file() {
        "/usr/bin/umoci"
    } else {
        "/opt/hatch/umoci"
    };
    ensure!(
        Path::new(tool).is_file(),
        "Install umoci or run scripts/install-core.sh"
    );
    let selected = temp.join("selected");
    fs::create_dir(&selected)?;
    std::os::unix::fs::symlink(source.join("blobs"), selected.join("blobs"))?;
    desc["annotations"] = json!({"org.opencontainers.image.ref.name":"core"});
    write(
        &selected.join("oci-layout"),
        &json!({"imageLayoutVersion":"1.0.0"}),
    )?;
    write(
        &selected.join("index.json"),
        &json!({"schemaVersion":2,"manifests":[desc]}),
    )?;
    check(Command::new(tool).current_dir(temp).args([
        "unpack",
        "--image",
        "selected:core",
        "bundle",
    ]))?;
    overlay::fix_root(&temp.join("bundle/rootfs"))?;
    Ok(read(&temp.join("bundle/config.json"))?["process"].clone())
}
pub fn import(image: &str, layout: Option<(&str, &str)>) -> Result<()> {
    ensure!(isolated::crun_available(), "Unsupported host for Core");
    ensure!(
        !image.is_empty() && !image.starts_with('-') && !image.contains(char::is_whitespace),
        "Invalid local image name"
    );
    // Unpack without the catalog lock so other images and containers can proceed.
    drop(catalog()?);
    unused(image)?;
    let temp = Stage::new(ROOT)?;
    let (path, tag) = layout.context("Expected OCI layout and tag")?;
    let source = fs::canonicalize(path)?;
    let index = read(&source.join("index.json"))?;
    let root = select(&index, Some(tag))?;
    let mut desc = root.clone();
    let mut manifest = blob(&source, &desc)?;
    if manifest.get("manifests").is_some() {
        desc = select(&manifest, None)?.clone();
        manifest = blob(&source, &desc)?;
    }
    let conf = blob(&source, &manifest["config"])?;
    ensure!(
        conf["architecture"] == "amd64" && conf["os"] == "linux",
        "Linux amd64 required"
    );
    let cfg = &conf["config"];
    // Images with a common base share its files. Unusual layers fall back to
    // one directory for the whole image.
    let hold = layers::hold()?;
    let layered = layers::unpack(&source, &manifest, &conf).and_then(|names| {
        let process = overlay::view(&names, &temp.0, |root| configured(root, cfg))?;
        Ok((names, process))
    });
    let (names, p) = match layered {
        Ok((names, process)) => (Some(names), process),
        Err(e) if e.is::<layers::Mismatch>() => return Err(e),
        Err(e) => {
            eprintln!("Cannot share layers of {image}: {e:#}");
            (None, flatten(&temp.0, &source, desc)?)
        }
    };
    let mut spec: Value = serde_json::from_str(include_str!("core_spec.json"))?;
    spec["process"] = json!({"args":p["args"],"env":p["env"],"user":p["user"],"cwd":p["cwd"],"capabilities":{},"noNewPrivileges":true});
    validate(&spec)?;
    let info = json!([{"Id":manifest["config"]["digest"],"RepoDigests":[format!("{image}@sha256:{}",digest(root)?)],"Os":"linux","Architecture":"amd64","Config":cfg}]);
    let _lock = catalog()?;
    unused(image)?;
    let stage = Stage::new(IMAGES)?;
    if let Some(names) = names {
        write(&stage.0.join("layers"), &json!(names))?;
    } else {
        fs::rename(temp.0.join("bundle/rootfs"), stage.0.join("rootfs"))?;
    }
    write(&stage.0.join("spec"), &spec)?;
    write(&stage.0.join("image"), &json!({"ref":image,"info":info}))?;
    stage.commit(IMAGES, &random_id()?)?;
    drop(hold);
    println!("{image}");
    Ok(())
}
pub fn validate(spec: &Value) -> Result<()> {
    let ns = spec["linux"]["namespaces"]
        .as_array()
        .context("Missing namespaces")?;
    ensure!(
        ns.iter().all(|n| n["path"].is_null())
            && ["pid", "ipc", "uts", "mount", "network", "cgroup"]
                .iter()
                .all(|kind| ns.iter().any(|n| n["type"] == *kind)),
        "Private namespaces required"
    );
    ensure!(
        spec["root"]["path"] == "rootfs"
            && spec["root"]["readonly"] == true
            && spec["linux"]["seccomp"]["defaultAction"] == "SCMP_ACT_ERRNO"
            && spec["process"]["noNewPrivileges"] == true
            && spec["process"]["capabilities"]
                .as_object()
                .is_some_and(|caps| caps
                    .values()
                    .all(|set| set.as_array().is_some_and(Vec::is_empty)))
            && spec["hooks"].is_null(),
        "Expected a restricted, read-only OCI configuration"
    );
    Ok(())
}
pub fn create(args: &[String]) -> Result<()> {
    println!("{}", create_for(args, None)?);
    Ok(())
}
pub fn create_for(args: &[String], project: Option<(&str, &str, &Path)>) -> Result<String> {
    let _lock = catalog()?;
    let mut it = args.iter().peekable();
    let mut name = None;
    let mut memory = None;
    let mut quota = None;
    let mut labels = json!({});
    let mut env = vec![];
    let mut publish = vec![];
    let mut networks: Vec<&str> = vec![];
    let mut aliases = json!({});
    let mut init = false;
    let mut stdin = false;
    let mut stop_signal = Value::Null;
    let mut stop_timeout = Value::Null;
    let mut volumes = vec![];
    let mut writable = false;
    let mut restart = "no";
    let mut health = Value::Null;
    let mut caps = process::Caps::default();
    let mut user = None;
    let mut entrypoint: Option<Vec<String>> = None;
    let mut workdir = None;
    let mut tmpfs = vec![];
    let mut log_max = None;
    while it.peek().is_some_and(|a| a.starts_with('-')) {
        let flag = it.next().unwrap();
        match flag.as_str() {
            "--writable" => writable = true,
            "--restart" => restart = it.next().context("Missing restart policy")?,
            "--health-cmd" => {
                health["Test"] = json!(["CMD-SHELL", it.next().context("Missing command")?])
            }
            "--health-test" => {
                health["Test"] = serde_json::from_str(it.next().context("Missing test")?)?
            }
            "--health-interval"
            | "--health-timeout"
            | "--health-start-period"
            | "--health-start-interval" => {
                let key = match flag.as_str() {
                    "--health-timeout" => "Timeout",
                    "--health-start-period" => "StartPeriod",
                    "--health-start-interval" => "StartInterval",
                    _ => "Interval",
                };
                health[key] = json!(policy::duration(it.next().context("Missing duration")?)?);
            }
            "--health-retries" => {
                health["Retries"] = json!(it.next().context("Missing retries")?.parse::<u32>()?)
            }
            "--no-healthcheck" => health = json!({"Test":["NONE"]}),
            "-p" | "--publish" => {
                let p = resources::bridge::port(it.next().context("Expected HOST:CONTAINER")?)?;
                ensure!(
                    publish.len() < 32 && !publish.iter().any(|v: &(u16, u16)| v.0 == p.0),
                    "Duplicate port or too many port mappings"
                );
                publish.push(p)
            }
            "--name" => name = Some(it.next().context("Missing name")?),
            "--cpus" => {
                let n = it.next().context("Missing CPU limit")?.parse::<f64>()?;
                ensure!((0.01..=1024.0).contains(&n), "Invalid CPU limit");
                quota = Some((n * 100000.0).round() as u64);
            }
            "--label" | "-l" => {
                let (key, value) = it
                    .next()
                    .context("Missing label")?
                    .split_once('=')
                    .context("Use KEY=value")?;
                ensure!(
                    !key.is_empty() && !key.starts_with("com.docker.compose."),
                    "Empty or reserved label"
                );
                labels[key] = json!(value);
            }
            "--network" | "--net" => networks.push(it.next().context("Expected network")?),
            "--network-alias" => {
                let (net, alias) = it
                    .next()
                    .and_then(|a| a.split_once('='))
                    .context("Use --network-alias NETWORK=NAME")?;
                ensure!(process::hostname(alias), "Invalid network alias {alias}");
                if aliases[net].is_null() {
                    aliases[net] = json!([]);
                }
                aliases[net].as_array_mut().unwrap().push(json!(alias));
            }
            "--init" => init = true,
            "-i" | "--interactive" => stdin = true,
            "--stop-signal" => {
                stop_signal = json!(process::signal(it.next().context("Missing signal")?)?)
            }
            "--stop-timeout" => {
                let limit = policy::stop_timeout(it.next().context("Missing stop timeout")?)?;
                stop_timeout = json!(limit.as_millis() as u64);
            }
            "-v" | "--volume" => volumes.push(it.next().context("Expected volume")?.as_str()),
            option if option.starts_with("--network=") => networks.push(&option[10..]),
            "--cap-drop" => caps.drop(it.next().context("Missing capability")?)?,
            "--cap-add" => caps.add(it.next().context("Missing capability")?)?,
            "-u" | "--user" => user = Some(it.next().context("Missing user")?),
            "-w" | "--workdir" => {
                let dir = it.next().context("Missing directory")?;
                ensure!(dir.starts_with('/'), "Use an absolute working directory");
                workdir = Some(dir);
            }
            "--entrypoint" => {
                let raw = it.next().context("Missing entrypoint")?;
                entrypoint = Some(if raw.starts_with('[') {
                    serde_json::from_str(raw)?
                } else if raw.is_empty() {
                    vec![]
                } else {
                    vec![raw.clone()]
                });
            }
            "--tmpfs" => tmpfs.push(it.next().context("Missing tmpfs directory")?.as_str()),
            "--log-max-size" => {
                let n = process::size(it.next().context("Missing log size")?)?;
                ensure!(n >= 65536, "Use a log size of at least 64k");
                log_max = Some(n);
            }
            "--security-opt" => ensure!(
                it.next().is_some_and(|s| s == "no-new-privileges=true"),
                "Unsupported security option"
            ),
            "--read-only" => writable = false,
            "--pull=never" => {}
            "--memory" => {
                let n = process::size(it.next().context("Missing memory limit")?)?;
                ensure!(
                    (4 << 20..=1 << 40).contains(&n),
                    "Use a memory limit of at least 4m"
                );
                memory = Some(n);
            }
            "-e" | "--env" => {
                let pair = it.next().context("Expected KEY=value")?;
                ensure!(
                    pair.split_once('=').is_some_and(|(k, _)| !k.is_empty()),
                    "Expected KEY=value"
                );
                env.push(pair);
            }
            _ => anyhow::bail!("Unsupported Core option {flag}"),
        }
    }
    if networks == ["none"] {
        networks.clear();
    }
    ensure!(
        networks
            .iter()
            .enumerate()
            .all(|(i, n)| *n != "none" && !networks[..i].contains(n)),
        "Network none and repeated networks cannot be combined"
    );
    let image = it.next().context("Expected imported image")?;
    let src = find(image)?;
    let id = random_id()?;
    let default_name = format!("core-{}", &id[..12]);
    let name = name.unwrap_or(&default_name);
    ensure!(
        identity::routable_name(name),
        "Use a name starting with core-"
    );
    ensure!(resolve(name)?.is_none(), "Name in use");
    let mut spec = read(&src.join("spec"))?;
    validate(&spec)?;
    let metadata = read(&src.join("image"))?;
    let config = &metadata["info"][0]["Config"];
    if writable {
        spec["root"]["readonly"] = json!(false);
    }
    if health.is_null() {
        health = config["Healthcheck"].clone();
    }
    policy::validate(restart, &health)?;
    if let Some(paths) = config["Volumes"].as_object() {
        for path in paths.keys() {
            ensure!(
                volumes
                    .iter()
                    .any(|v| resources::split(v).is_ok_and(|m| m.1 == path))
                    || tmpfs.iter().any(|t| t.split(':').next() == Some(path)),
                "Supply a named volume for {path}"
            );
        }
    }
    caps.apply(&mut spec)?;
    if let Some(dir) = workdir {
        spec["process"]["cwd"] = json!(dir);
    }
    let stage = Stage::new(BASE)?;
    overlay::create(&stage.0, &src)?;
    if let Some(raw) = user {
        let (id, home) = overlay::with(&stage.0, || process::user(&stage.0.join("rootfs"), raw))?;
        spec["process"]["user"] = id;
        if let Some(home) = home {
            let vars = spec["process"]["env"]
                .as_array_mut()
                .context("Missing environment")?;
            vars.retain(|v| !v.as_str().is_some_and(|v| v.starts_with("HOME=")));
            vars.push(json!(format!("HOME={home}")));
        }
    }
    if let Some(mut args) = entrypoint {
        args.extend(it.cloned());
        ensure!(!args.is_empty(), "Expected a command");
        spec["process"]["args"] = json!(args);
    } else if it.peek().is_some() {
        let mut args = config["Entrypoint"].as_array().cloned().unwrap_or_default();
        args.extend(it.map(|a| json!(a)));
        spec["process"]["args"] = json!(args);
    }
    if init {
        let args = spec["process"]["args"]
            .as_array_mut()
            .context("Missing command")?;
        args.insert(0, json!(init::TARGET));
        spec["mounts"].as_array_mut().context("Missing mounts")?.push(json!({"source":init::binary()?,"destination":init::TARGET,"type":"bind","options":["bind","ro","nodev","nosuid"]}));
    }
    for pair in env {
        let prefix = pair.split_once('=').unwrap().0.to_owned() + "=";
        let vars = spec["process"]["env"]
            .as_array_mut()
            .context("Missing environment")?;
        vars.retain(|v| !v.as_str().is_some_and(|v| v.starts_with(&prefix)));
        vars.push(json!(pair));
    }
    if let Some(limit) = memory {
        spec["linux"]["resources"]["memory"]["limit"] = json!(limit);
    }
    if let Some(limit) = quota {
        spec["linux"]["resources"]["cpu"]["period"] = json!(100000);
        spec["linux"]["resources"]["cpu"]["quota"] = json!(limit);
    }
    spec["hostname"] = json!(&id[..12]);
    spec["linux"]["cgroupsPath"] = json!(format!("/hatch-core/{id}"));
    let mounts = resources::attach(&id, &stage.0, &mut spec, &networks, &volumes, &tmpfs)?;
    let mut extra = Value::Null;
    let addr = if stage.0.join("bridge").exists() {
        let bridge = read(&stage.0.join("bridge"))?;
        if let Some(list) = bridge["extra"].as_array().filter(|l| !l.is_empty()) {
            extra = list
                .iter()
                .map(|l| json!({"Name":l["Name"],"IPAddress":l["address"]}))
                .collect();
        }
        bridge["address"].clone()
    } else {
        ensure!(
            publish.is_empty(),
            "Publishing requires a Core --driver bridge network"
        );
        json!("")
    };
    let (project, service, folder) = project.unwrap_or(("", "", Path::new("")));
    if !project.is_empty() && stage.0.join("bridge").exists() {
        fs::write(stage.0.join("hosts"), "127.0.0.1 localhost\n")?;
        spec["mounts"].as_array_mut().unwrap().push(json!({"source":Path::new(BASE).join(&id).join("hosts"),"destination":"/etc/hosts","type":"bind","options":["bind","ro","nodev","nosuid","noexec"]}));
    }
    write(&stage.0.join("config.json"), &spec)?;
    write(
        &stage.0.join("meta"),
        &json!({"id":id,"name":name,"RestartPolicy":restart,"StopSignal":if stop_signal.is_null(){config["StopSignal"].clone()}else{stop_signal},"StopTimeout":stop_timeout,"StdinOpen":stdin,"Healthcheck":health,"LogMax":log_max,"image":image,"Labels":labels,"Project":project,"Service":service,"Folder":folder,"NetworkMode":networks.first().unwrap_or(&"none"),"Networks":extra,"Aliases":aliases,"IPAddress":addr,"Publish":publish,"Mounts":mounts,"created":logger::timestamp()?}),
    )?;
    stage.commit(BASE, &id)?;
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn choose_platform() {
        let mut index = json!({"manifests":[{"platform":{"os":"linux","architecture":"arm64"}},{"platform":{"os":"linux","architecture":"amd64"}}]});
        assert_eq!(select(&index, None).unwrap(), &index["manifests"][1]);
        index["manifests"][0]["platform"]["architecture"] = json!("amd64");
        assert!(select(&index, None).is_err());
        assert!(digest(&json!({"digest":"sha256:../bad"})).is_err());
    }
}
