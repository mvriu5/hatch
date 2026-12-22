//! Conservative Compose subset backed exclusively by Core.
use super::*;
use std::collections::{BTreeMap, BTreeSet};
use yaml_rust2::{Yaml, YamlLoader};

fn string(y: &Yaml) -> Result<String> {
    let s = match y {
        Yaml::String(s) | Yaml::Real(s) => s.clone(),
        Yaml::Integer(n) => n.to_string(),
        Yaml::Boolean(b) => b.to_string(),
        _ => anyhow::bail!("Expected a scalar"),
    };
    ensure!(
        !s.contains('\0') && !s.contains('$'),
        "Interpolation and dollar expansion require Docker Compose"
    );
    Ok(s)
}
fn key(k: &str) -> Result<()> {
    ensure!(
        !k.is_empty()
            && k.len() <= 30
            && k.as_bytes()[0].is_ascii_alphanumeric()
            && k.bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c)),
        "Invalid project, volume or service name {k}"
    );
    Ok(())
}
fn only(y: &Yaml, keys: &[&str]) -> Result<()> {
    for k in y.as_hash().context("Expected a mapping")?.keys() {
        let k = k.as_str().context("Expected a key")?;
        ensure!(keys.contains(&k), "Unsupported Compose key {k}");
    }
    Ok(())
}
fn list(y: &Yaml) -> Result<Vec<String>> {
    if y.is_badvalue() {
        return Ok(vec![]);
    }
    y.as_vec()
        .context("Expected list form")?
        .iter()
        .map(string)
        .collect()
}
struct Service {
    args: Vec<String>,
    deps: Vec<String>,
    conditions: Value,
    image: String,
    build: Option<PathBuf>,
}
struct Plan {
    name: String,
    services: BTreeMap<String, Service>,
    volumes: BTreeSet<String>,
    order: Vec<String>,
    layers: Vec<Vec<String>>,
    driver: String,
}
fn plan(raw: &str, project: Option<&str>, fallback: &str) -> Result<Plan> {
    let docs = YamlLoader::load_from_str(raw)?;
    ensure!(docs.len() == 1, "Expected one Compose document");
    let root = &docs[0];
    only(
        root,
        &[
            "name", "version", "services", "volumes", "networks", "x-hatch",
        ],
    )?;
    let fallback = fallback.to_ascii_lowercase();
    let name = project.or(root["name"].as_str()).unwrap_or(&fallback);
    key(name)?;
    let mut driver = "bridge";
    if !root["networks"].is_badvalue() {
        only(&root["networks"], &["default"])?;
        let network = &root["networks"]["default"];
        if !network.is_badvalue() && !network.is_null() {
            only(network, &["internal", "driver"])?;
            ensure!(
                network["driver"].is_badvalue() || network["driver"].as_str() == Some("bridge"),
                "Only default bridge networking is supported"
            );
            if !network["internal"].is_badvalue()
                && !network["internal"]
                    .as_bool()
                    .context("Expected boolean internal")?
            {
                driver = "outbound"
            }
        }
    }
    let mut volumes = BTreeSet::new();
    if !root["volumes"].is_badvalue() {
        for (v, config) in root["volumes"].as_hash().context("Expected volumes map")? {
            let v = string(v)?;
            key(&v)?;
            ensure!(
                config.is_null() || config.as_hash().is_some_and(|h| h.is_empty()),
                "Only named local volumes are supported"
            );
            volumes.insert(v);
        }
    }
    let mut services = BTreeMap::new();
    let mut ports = BTreeSet::new();
    for (k, v) in root["services"].as_hash().context("Missing services")? {
        let svc = string(k)?;
        key(&svc)?;
        only(
            v,
            &[
                "image",
                "container_name",
                "build",
                "command",
                "environment",
                "depends_on",
                "ports",
                "volumes",
                "read_only",
                "restart",
                "healthcheck",
                "mem_limit",
                "network_mode",
                "cap_drop",
                "security_opt",
            ],
        )?;
        let build = if v["build"].is_badvalue() {
            None
        } else {
            let context = if v["build"].as_hash().is_some() {
                only(&v["build"], &["context"])?;
                string(&v["build"]["context"])?
            } else {
                string(&v["build"])?
            };
            Some(path_arg(&context)?)
        };
        let image = if v["image"].is_badvalue() && build.is_some() {
            format!("{name}-{svc}:latest")
        } else {
            string(&v["image"]).context("Each service needs an image or build")?
        };
        ensure!(
            !image.is_empty() && !image.starts_with('-') && !image.contains(char::is_whitespace),
            "Invalid image"
        );
        let container = if v["container_name"].is_badvalue() {
            format!("core-{name}-{svc}-1")
        } else {
            let n = string(&v["container_name"])?;
            ensure!(identity::routable_name(&n), "Invalid Core container name");
            n
        };
        let mut args = vec!["--name".into(), container];
        if !v["network_mode"].is_badvalue() {
            ensure!(
                v["network_mode"].as_str() == Some("none") && v["ports"].is_badvalue(),
                "Only network_mode: none can override the default bridge"
            );
        } else {
            args.extend(["--network".into(), format!("core-{name}-default")])
        }
        if !v["read_only"].is_badvalue()
            && !v["read_only"]
                .as_bool()
                .context("read_only must be boolean")?
        {
            args.push("--writable".into())
        }
        if !v["restart"].is_badvalue() {
            let restart = string(&v["restart"])?;
            policy::validate(&restart, &Value::Null)?;
            args.extend(["--restart".into(), restart]);
        }
        let h = &v["healthcheck"];
        if !h.is_badvalue() {
            only(
                h,
                &[
                    "test",
                    "interval",
                    "timeout",
                    "start_period",
                    "start_interval",
                    "retries",
                    "disable",
                ],
            )?;
            if h["disable"].as_bool() == Some(true) {
                args.push("--no-healthcheck".into())
            } else {
                let test = if h["test"].as_str().is_some() {
                    vec!["CMD-SHELL".into(), string(&h["test"])?]
                } else {
                    list(&h["test"])?
                };
                policy::validate("no", &json!({"Test":test}))?;
                args.extend(["--health-test".into(), serde_json::to_string(&test)?]);
                for k in [
                    "interval",
                    "timeout",
                    "start_period",
                    "start_interval",
                    "retries",
                ] {
                    if !h[k].is_badvalue() {
                        args.extend([format!("--health-{}", k.replace('_', "-")), string(&h[k])?]);
                    }
                }
            }
        }
        if !v["mem_limit"].is_badvalue() {
            args.extend(["--memory".into(), string(&v["mem_limit"])?])
        }
        for opt in list(&v["cap_drop"])? {
            ensure!(opt == "ALL", "Core drops all capabilities")
        }
        for opt in list(&v["security_opt"])? {
            ensure!(
                matches!(
                    opt.as_str(),
                    "no-new-privileges:true" | "no-new-privileges=true"
                ),
                "Unsupported security option"
            )
        }
        for p in list(&v["ports"])? {
            let (host, _) = resources::bridge::port(&p)?;
            ensure!(ports.insert(host), "Duplicate host port");
            args.extend(["-p".into(), p]);
        }
        for mount in list(&v["volumes"])? {
            let (vol, dest) = mount
                .split_once(':')
                .context("Expected named volume mount")?;
            ensure!(
                volumes.contains(vol) && dest.starts_with('/'),
                "Unknown volume or bind mount {vol}"
            );
            args.extend(["-v".into(), format!("core-{name}-{vol}:{dest}")]);
        }
        if let Some(env) = v["environment"].as_hash() {
            for (k, val) in env {
                let k = string(k)?;
                ensure!(!k.is_empty() && !k.contains('='), "Invalid environment key");
                args.extend(["-e".into(), format!("{k}={}", string(val)?)])
            }
        } else {
            for pair in list(&v["environment"])? {
                ensure!(pair.contains('='), "Expected KEY=value");
                args.extend(["-e".into(), pair])
            }
        }
        args.push(image.clone());
        args.extend(list(&v["command"]).context("Use command in list form")?);
        let mut conditions = json!({});
        let deps = if let Some(map) = v["depends_on"].as_hash() {
            let mut deps = vec![];
            for (dep, cfg) in map {
                only(cfg, &["condition"])?;
                let c = string(&cfg["condition"])?;
                ensure!(
                    matches!(
                        c.as_str(),
                        "service_started" | "service_healthy" | "service_completed_successfully"
                    ),
                    "Unsupported condition"
                );
                conditions[string(dep)?] = json!(c);
                deps.push(string(dep)?);
            }
            deps
        } else {
            list(&v["depends_on"])?
        };
        services.insert(
            svc,
            Service {
                args,
                deps,
                conditions,
                image,
                build,
            },
        );
    }
    ensure!(
        !services.is_empty() && services.len() <= 128,
        "Expected 1 to 128 services"
    );
    let mut order = vec![];
    let mut layers = vec![];
    while order.len() < services.len() {
        let before = order.len();
        for (k, v) in &services {
            if !order.contains(k) && v.deps.iter().all(|d| order[..before].contains(d)) {
                order.push(k.clone())
            }
        }
        ensure!(order.len() > before, "Unknown service or dependency cycle");
        layers.push(order[before..].to_vec());
    }
    Ok(Plan {
        name: name.to_owned(),
        services,
        order,
        layers,
        volumes,
        driver: driver.into(),
    })
}
pub(super) fn path_arg(raw: &str) -> Result<PathBuf> {
    if raw.as_bytes().get(1) == Some(&b':') {
        let out = Command::new("/usr/bin/wslpath")
            .args(["-a", raw])
            .output()?;
        ensure!(out.status.success(), "Invalid Windows path");
        return Ok(String::from_utf8(out.stdout)?.trim_end().into());
    }
    Ok(raw.into())
}
pub(crate) fn source(args: &[String]) -> Result<(PathBuf, Option<&str>, usize)> {
    let mut file = None;
    let mut directory = None;
    let mut project = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--project-directory" => {
                directory = Some(
                    path_arg(args.get(i + 1).context("Missing project directory")?)?
                        .canonicalize()?,
                )
            }
            "-f" | "--file" => {
                ensure!(file.is_none(), "Only one Compose file supported");
                file = Some(path_arg(args.get(i + 1).context("Missing file")?)?)
            }
            "-p" | "--project-name" => {
                project = Some(args.get(i + 1).context("Missing project")?.as_str())
            }
            _ => break,
        }
        i += 2;
    }
    if let Some(name) = project
        && file.is_none()
        && directory.is_none()
    {
        key(name)?;
        let manifest = Path::new(ROOT)
            .join("projects")
            .join(name)
            .join("project.json");
        if manifest.try_exists()? {
            let record = read(&manifest)?;
            if record["imported"] == true {
                file = Some(PathBuf::from(
                    record["file"].as_str().context("Missing imported file")?,
                ));
            }
        }
    }
    let file = file
        .or_else(|| {
            [
                "compose.yaml",
                "compose.yml",
                "docker-compose.yaml",
                "docker-compose.yml",
            ]
            .iter()
            .map(PathBuf::from)
            .find(|p| p.is_file())
        })
        .context("Compose file missing")?;
    ensure!(
        file.is_file() && fs::metadata(&file)?.len() <= 1024 * 1024,
        "Expected Compose file up to 1 MiB"
    );
    let file = file.canonicalize()?;
    ensure!(
        directory.is_none() || directory.as_deref() == file.parent(),
        "Use the Compose file directory"
    );
    Ok((file, project, i))
}
fn apply(project: &Plan, folder: &Path, manifest: &Path, record: &mut Value) -> Result<()> {
    let net = format!("core-{}-default", project.name);
    for service in project.services.values() {
        if image::find(&service.image).is_err() {
            if let Some(path) = &service.build {
                builder::build(&service.image, &folder.join(path))?
            } else {
                image::pull(&service.image)?
            }
        }
    }
    for vol in &project.volumes {
        let name = format!("core-{}-{vol}", project.name);
        if !Path::new(ROOT).join("volumes").join(&name).is_dir() {
            resources::run("volume", &["create".into(), name])?;
        }
    }
    if record["network"].is_null() {
        resources::run(
            "network",
            &[
                "create".into(),
                "--driver".into(),
                project.driver.clone(),
                net.clone(),
            ],
        )?;
        record["network"] = json!(fs::read_to_string(
            Path::new(ROOT).join("networks").join(&net).join("id")
        )?);
        write(manifest, record)?;
    }
    ensure!(
        record["network"]
            == fs::read_to_string(Path::new(ROOT).join("networks").join(&net).join("id"))?,
        "Project network changed"
    );
    let mut hosts = "127.0.0.1 localhost\n".to_string();
    for name in &project.order {
        let service = &project.services[name];
        let id = match record["ids"][name].as_str() {
            Some(id) if Path::new(BASE).join(id).is_dir() => id.to_string(),
            _ => {
                let id = image::create_for(&service.args, Some((&project.name, name, folder)))?;
                record["ids"][name] = json!(id);
                write(manifest, record)?;
                id
            }
        };
        let m = read(&Path::new(BASE).join(&id).join("meta"))?;
        ensure!(
            m["Project"] == project.name && m["Service"] == *name,
            "Ownership mismatch"
        );
        if let Some(ip) = m["IPAddress"].as_str().filter(|s| !s.is_empty()) {
            hosts.push_str(&format!("{ip} {name}\n"));
        }
    }
    for name in &project.order {
        let dir = Path::new(BASE).join(record["ids"][name].as_str().unwrap());
        if dir.join("bridge").exists() {
            let path = dir.join("hosts");
            if fs::read_to_string(&path).ok().as_deref() != Some(&hosts) {
                fs::write(path, &hosts)?
            }
        }
    }
    Ok(())
}
fn wait_for_dependencies(record: &Value, name: &str) -> Result<()> {
    if let Some(deps) = record["dependencies"][name].as_object() {
        for (dep, condition) in deps {
            if condition == "service_started" {
                continue;
            }
            let id = record["ids"][dep].as_str().context("Missing dependency")?;
            ensure!(identity::full_id(id), "Invalid dependency");
            let dir = Path::new(BASE).join(id);
            let begin = Instant::now();
            loop {
                let st = state(&dir)?;
                if condition == "service_healthy" && st["Health"]["Status"] == "healthy" {
                    break;
                }
                if condition == "service_completed_successfully"
                    && st["Status"] == "exited"
                    && st["ExitCode"] == 0
                {
                    break;
                }
                ensure!(
                    begin.elapsed() < Duration::from_secs(180)
                        && (st["Running"] == true
                            || st["Restarting"] == true
                            || st["Status"] == "starting"
                            || st["ExitCode"].is_null()
                                && begin.elapsed() < Duration::from_secs(1)),
                    "Dependency {dep} failed {condition}"
                );
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
    Ok(())
}
fn lifecycle(record: &Value, verb: &str) -> Result<()> {
    let names = record["order"]
        .as_array()
        .context("Invalid project order")?;
    let mut ids = vec![];
    for name in names {
        if let Some(id) = record["ids"][name.as_str().context("Invalid service")?].as_str() {
            ensure!(identity::full_id(id), "Invalid project ID");
            if Path::new(BASE).join(id).exists() {
                ids.push(id)
            }
        }
    }
    if matches!(verb, "down" | "stop" | "restart") {
        for id in ids.iter().rev() {
            if verb == "down" {
                mutate("force-rm", id)?
            } else {
                let st = state(&Path::new(BASE).join(id))?;
                if st["Running"] == true || st["Restarting"] == true {
                    mutate("stop", id)?
                }
            }
        }
    }
    if matches!(verb, "start" | "restart" | "up") {
        let mut started = vec![];
        let layers: Vec<Vec<String>> = serde_json::from_value(record["layers"].clone())?;
        for layer in layers {
            for batch in layer.chunks(4) {
                let results = std::thread::scope(|scope| {
                    let mut handles = Vec::new();
                    for name in batch {
                        handles.push(scope.spawn(move || -> Result<Option<&str>> {
                            let id = record["ids"][name]
                                .as_str()
                                .context("Incomplete project, run up")?;
                            ensure!(identity::full_id(id), "Invalid project ID");
                            if state(&Path::new(BASE).join(id))?["Running"] == true {
                                return Ok(None);
                            }
                            wait_for_dependencies(record, name)?;
                            mutate("start", id)?;
                            Ok(Some(id))
                        }));
                    }
                    handles
                        .into_iter()
                        .map(|h| {
                            h.join()
                                .unwrap_or_else(|_| Err(anyhow::anyhow!("Start thread failed")))
                        })
                        .collect::<Vec<_>>()
                });
                let mut failure = None;
                for result in results {
                    match result {
                        Ok(Some(id)) => started.push(id),
                        Ok(None) => (),
                        Err(e) => failure = Some(e),
                    }
                }
                if let Some(e) = failure {
                    for old in started.into_iter().rev() {
                        let _ = mutate("kill", old);
                    }
                    return Err(e);
                }
            }
        }
    }
    Ok(())
}
pub fn rebuild(service: &str) -> Result<()> {
    key(service)?;
    run(&["up".into(), "--build".into(), "-d".into(), service.into()])
}
pub fn run(args: &[String]) -> Result<()> {
    let (file, project, i) = source(args)?;
    let cmd = args
        .get(i)
        .context("Expected up -d, down, start, stop, restart, config, logs or ps")?
        .as_str();
    let mut flags = &args[i + 1..];
    let rebuild = cmd == "up" && flags.first().is_some_and(|v| v == "--build");
    let mut target = None;
    if rebuild {
        flags = &flags[1..];
        if flags.len() == 2 {
            target = Some(flags[1].clone());
            flags = &flags[..1];
        }
    }
    ensure!(
        match cmd {
            "up" => flags == ["-d"] || flags == ["--detach"],
            "down" | "ps" | "config" | "logs" | "start" | "stop" | "restart" => flags.is_empty(),
            _ => false,
        },
        "Unsupported Compose command or options. Use up -d for detached projects"
    );
    let folder = file.parent().context("Invalid project directory")?;
    let candidate = project
        .or_else(|| folder.file_name()?.to_str())
        .context("Missing project name")?;
    if key(candidate).is_ok() {
        let dir = Path::new(ROOT).join("projects").join(candidate);
        let manifest = dir.join("project.json");
        if manifest.try_exists()? {
            let _guard = lock(&dir)?;
            let record = read(&manifest)?;
            if record["imported"] == true {
                ensure!(
                    record["file"] == json!(file),
                    "Imported project belongs to a different Compose file"
                );
                ensure!(
                    !rebuild,
                    "Rebuilding a captured writable root requires an explicit recreation"
                );
                match cmd {
                    "ps" | "logs" => {
                        for row in rows()? {
                            if row["Project"] == candidate {
                                if cmd == "ps" {
                                    println!("{row}")
                                } else {
                                    cli::run(&["logs".into(), row["ID"].as_str().unwrap().into()])?;
                                }
                            }
                        }
                    }
                    "config" => println!(
                        "{}",
                        json!({"name":candidate,"services":record["order"],"imported":true})
                    ),
                    _ => lifecycle(&record, if cmd == "down" { "stop" } else { cmd })?,
                }
                return Ok(());
            }
        }
    }
    let raw = fs::read_to_string(&file)?;
    let sum = Command::new("/usr/bin/sha256sum").arg(&file).output()?;
    ensure!(sum.status.success(), "Could not fingerprint project");
    let digest = String::from_utf8(sum.stdout)?
        .split_whitespace()
        .next()
        .context("Missing file digest")?
        .to_owned();
    let mut plan = plan(
        &raw,
        project,
        folder.file_name().and_then(|n| n.to_str()).unwrap_or(""),
    )?;
    if cmd == "config" {
        println!(
            "{}",
            json!({"name":plan.name,"services":plan.order,"driver":plan.driver})
        );
        return Ok(());
    }
    let dir = Path::new(ROOT).join("projects").join(&plan.name);
    mkdir(&dir)?;
    let _guard = lock(&dir)?;
    let manifest = dir.join("project.json");
    let mut record = if manifest.exists() {
        let value = read(&manifest)?;
        ensure!(
            value["file"] == json!(file),
            "Project name already used in another folder"
        );
        ensure!(
            cmd != "up" || value["source"] == digest,
            "Compose file changed. Run down before up"
        );
        value
    } else {
        if cmd == "down" || cmd == "ps" {
            return Ok(());
        }
        ensure!(cmd == "up", "Project not created");
        json!({"file":file,"source":digest,"dependencies":plan.services.iter().map(|(k,v)|(k.clone(),v.conditions.clone())).collect::<BTreeMap<_,_>>(),"order":plan.order,"layers":plan.layers,"ids":{}})
    };
    if rebuild {
        let mut built = vec![];
        for (name, service) in &mut plan.services {
            if target.as_ref().is_some_and(|n| n != name) {
                continue;
            }
            if let Some(path) = &service.build {
                let tag = format!("{}-{}:{}", plan.name, name, &random_id()?[..12]);
                builder::build(&tag, &folder.join(path))?;
                built.push((name.clone(), tag));
            }
        }
        ensure!(!built.is_empty(), "No matching build contexts");
        for (name, tag) in built {
            if let Some(id) = record["ids"][&name].as_str()
                && Path::new(BASE).join(id).exists()
            {
                mutate("force-rm", id)?;
            }
            record["ids"][&name] = Value::Null;
            record["built"][&name] = json!(tag);
            write(&manifest, &record)?;
        }
    }
    if cmd == "up" {
        for (name, service) in &mut plan.services {
            if let Some(tag) = record["built"][name].as_str() {
                let index = service
                    .args
                    .iter()
                    .position(|v| v == &service.image)
                    .context("Image argument missing")?;
                service.args[index] = tag.to_string();
                service.image = tag.to_string();
            }
        }
        apply(&plan, folder, &manifest, &mut record)?
    }
    if cmd == "ps" || cmd == "logs" {
        for row in rows()? {
            if row["Project"] == plan.name {
                if cmd == "ps" {
                    println!("{row}")
                } else {
                    cli::run(&["logs".into(), row["ID"].as_str().unwrap().into()])?
                }
            }
        }
        return Ok(());
    }
    lifecycle(&record, cmd)?;
    if cmd == "down" {
        let net = format!("core-{}-default", plan.name);
        let marker = Path::new(ROOT).join("networks").join(&net).join("id");
        if marker.try_exists()? {
            ensure!(
                record["network"] == fs::read_to_string(marker)?,
                "Refusing to remove a different network"
            );
            resources::run("network", &["rm".into(), net])?;
        }
        fs::remove_file(manifest)?;
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ordered() {
        let p = plan(
            "services:\n  api: {image: busybox, depends_on: [db]}\n  db: {image: busybox}\n  worker: {image: busybox}",
            None,
            "test",
        )
        .unwrap();
        assert_eq!(p.order, ["db", "worker", "api"]);
        assert_eq!(p.layers[0], ["db", "worker"]);
    }
    #[test]
    fn compose_build() {
        let p = plan("services: {web: {build: {context: ./web}}}", None, "demo").unwrap();
        assert_eq!(p.services["web"].image, "demo-web:latest");
        assert_eq!(p.services["web"].build.as_deref(), Some(Path::new("./web")));
        assert!(
            plan(
                "services: {web: {build: {context: ., args: {x: y}}}}",
                None,
                "demo"
            )
            .is_err()
        );
    }
    #[test]
    fn invalid() {
        for raw in [
            "services: {web: {image: a, privileged: true}}",
            "services: {web: {image: a, depends_on: [web]}}",
            "services: {web: {image: a, volumes: ['/tmp:/data']}}",
        ] {
            assert!(plan(raw, None, "test").is_err());
        }
    }
}
