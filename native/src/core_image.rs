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
    for dir in dirs(IMAGES)? {
        if read(&dir.join("image"))?["ref"] == image {
            return Ok(dir);
        }
    }
    anyhow::bail!("Image not imported. Run hatch core import IMAGE")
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
    let local = Path::new("/opt/hatch/registry");
    let mut cmd = if Path::new("/usr/bin/skopeo").is_file() {
        Command::new("/usr/bin/skopeo")
    } else {
        let binary = local.join("usr/bin/skopeo");
        ensure!(
            binary.is_file(),
            "Run scripts/install-registry.sh or install skopeo"
        );
        let mut cmd = Command::new(binary);
        cmd.env("LD_LIBRARY_PATH", local.join("usr/lib/x86_64-linux-gnu"));
        if !Path::new("/etc/containers/policy.json").exists() {
            cmd.arg("--policy")
                .arg(local.join("etc/containers/policy.json"));
        }
        cmd
    };
    let path = layout.to_str().context("Invalid layout")?;
    check(cmd.args([
        "--override-os",
        "linux",
        "--override-arch",
        "amd64",
        "copy",
        "--src-no-creds",
        "--src-tls-verify=true",
        &format!("docker://{image}"),
        &format!("oci:{path}:core"),
    ]))?;
    import(local_name, Some((path, "core")))
}
pub fn import(image: &str, layout: Option<(&str, &str)>) -> Result<()> {
    ensure!(isolated::crun_available(), "Unsupported host for Core");
    ensure!(
        !image.is_empty() && !image.starts_with('-') && !image.contains(char::is_whitespace),
        "Invalid local image name"
    );
    let tool = if Path::new("/usr/bin/umoci").is_file() {
        "/usr/bin/umoci"
    } else {
        "/opt/hatch/umoci"
    };
    ensure!(
        Path::new(tool).is_file(),
        "Install umoci or run scripts/install-core.sh"
    );
    let _lock = catalog()?;
    for dir in dirs(IMAGES)? {
        ensure!(
            read(&dir.join("image"))?["ref"] != image,
            "Already imported. Use a fresh tag"
        );
    }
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
    let selected = temp.0.join("selected");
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
    check(Command::new(tool).current_dir(&temp.0).args([
        "unpack",
        "--image",
        "selected:core",
        "bundle",
    ]))?;
    let p = &read(&temp.0.join("bundle/config.json"))?["process"];
    let mut spec: Value = serde_json::from_str(include_str!("core_spec.json"))?;
    spec["process"] = json!({"args":p["args"],"env":p["env"],"user":p["user"],"cwd":p["cwd"],"capabilities":{},"noNewPrivileges":true});
    validate(&spec)?;
    let info = json!([{"Id":manifest["config"]["digest"],"RepoDigests":[format!("{image}@sha256:{}",digest(root)?)],"Os":"linux","Architecture":"amd64","Config":cfg}]);
    let stage = Stage::new(IMAGES)?;
    fs::rename(temp.0.join("bundle/rootfs"), stage.0.join("rootfs"))?;
    write(&stage.0.join("spec"), &spec)?;
    write(&stage.0.join("image"), &json!({"ref":image,"info":info}))?;
    stage.commit(IMAGES, &random_id()?)?;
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
    let mut network = "none";
    let mut volumes = vec![];
    let mut writable = false;
    let mut restart = "no";
    let mut health = Value::Null;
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
            "--network" | "--net" => network = it.next().context("Expected network")?,
            "-v" | "--volume" => volumes.push(it.next().context("Expected volume")?.as_str()),
            option if option.starts_with("--network=") => network = &option[10..],
            "--cap-drop" => ensure!(
                it.next().is_some_and(|s| s == "ALL"),
                "Core drops all capabilities"
            ),
            "--security-opt" => ensure!(
                it.next().is_some_and(|s| s == "no-new-privileges=true"),
                "Unsupported security option"
            ),
            "--read-only" => writable = false,
            "--pull=never" => {}
            "--memory" => {
                let s = it.next().context("Missing memory limit")?;
                let n = s.trim_end_matches(['M', 'm']).parse::<u64>()?;
                ensure!(
                    s.len() == n.to_string().len() + 1 && (4..=1048576).contains(&n),
                    "Use a MiB limit such as 64m"
                );
                memory = Some(n * 1048576);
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
                    .any(|v| v.split(':').nth(1) == Some(path.as_str())),
                "Supply a named volume for {path}"
            );
        }
    }
    if it.peek().is_some() {
        let mut args = config["Entrypoint"].as_array().cloned().unwrap_or_default();
        args.extend(it.map(|a| json!(a)));
        spec["process"]["args"] = json!(args);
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
    let stage = Stage::new(BASE)?;
    check(
        Command::new("/usr/bin/cp")
            .args(["-a", "--reflink=auto"])
            .arg(src.join("rootfs"))
            .arg(stage.0.join("rootfs")),
    )?;
    let mounts = resources::attach(&id, &stage.0, &mut spec, network, &volumes)?;
    let addr = if stage.0.join("bridge").exists() {
        read(&stage.0.join("bridge"))?["address"].clone()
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
        &json!({"id":id,"name":name,"RestartPolicy":restart,"StopSignal":config["StopSignal"],"Healthcheck":health,"image":image,"Labels":labels,"Project":project,"Service":service,"Folder":folder,"NetworkMode":network,"IPAddress":addr,"Publish":publish,"Mounts":mounts,"created":logger::timestamp()?}),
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
