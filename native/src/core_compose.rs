//! Conservative Compose subset backed exclusively by Core.
use super::*;
#[path = "core_context.rs"]
pub(crate) mod context;
#[path = "core_project.rs"]
mod project;
#[path = "core_scale.rs"]
mod scale;
use project::{Env, Plan, key};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Condvar, Mutex},
};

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
struct Options<'a> {
    files: Vec<PathBuf>,
    project: Option<&'a str>,
    env_files: Vec<PathBuf>,
    profiles: Vec<String>,
    /// Position of the verb.
    verb: usize,
}
fn source(args: &[String]) -> Result<Options<'_>> {
    let mut files = vec![];
    let mut directory = None;
    let mut project = None;
    let mut env_files = vec![];
    let mut profiles = vec![];
    let mut i = 0;
    while i < args.len() {
        let next = || args.get(i + 1);
        match args[i].as_str() {
            "--project-directory" => {
                directory =
                    Some(path_arg(next().context("Missing project directory")?)?.canonicalize()?)
            }
            "-f" | "--file" => files.push(path_arg(next().context("Missing file")?)?),
            "-p" | "--project-name" => project = Some(next().context("Missing project")?.as_str()),
            "--env-file" => env_files.push(
                path_arg(next().context("Missing environment file")?)?
                    .canonicalize()
                    .context("Environment file missing")?,
            ),
            "--profile" => profiles.push(next().context("Missing profile")?.clone()),
            _ => break,
        }
        i += 2;
    }
    if let Some(name) = project
        && files.is_empty()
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
                files.push(PathBuf::from(
                    record["file"].as_str().context("Missing imported file")?,
                ));
            }
        }
    }
    if files.is_empty() {
        let main = [
            "compose.yaml",
            "compose.yml",
            "docker-compose.yaml",
            "docker-compose.yml",
        ];
        let base = main
            .iter()
            .find(|p| Path::new(p).is_file())
            .context("Compose file missing")?;
        files.push(base.into());
        // Docker Compose picks up this second file by itself as well.
        let extra = main.map(|p| p.replacen("compose.", "compose.override.", 1));
        files.extend(extra.iter().map(PathBuf::from).find(|p| p.is_file()));
    }
    let files = files
        .into_iter()
        .map(|file| {
            ensure!(
                file.is_file() && fs::metadata(&file)?.len() <= 1024 * 1024,
                "Expected Compose file up to 1 MiB: {}",
                file.display()
            );
            Ok(file.canonicalize()?)
        })
        .collect::<Result<Vec<_>>>()?;
    ensure!(
        directory.is_none() || directory.as_deref() == files[0].parent(),
        "Use the Compose file directory"
    );
    Ok(Options {
        files,
        project,
        env_files,
        profiles,
        verb: i,
    })
}
pub(super) fn sha(data: &[u8]) -> Result<String> {
    use sha2::{Digest, Sha256};
    Ok(format!("{:x}", Sha256::digest(data)))
}
fn container(id: &str) -> PathBuf {
    Path::new(BASE).join(id)
}
/// The container of a service, if it still exists.
fn existing<'a>(record: &'a Value, name: &str) -> Result<Option<&'a str>> {
    let Some(id) = record["ids"][name].as_str() else {
        return Ok(None);
    };
    ensure!(identity::full_id(id), "Invalid project ID");
    Ok(container(id).is_dir().then_some(id))
}
/// Give the process its regular stop signal before removing the container.
fn retire(id: &str) -> Result<()> {
    if state(&container(id))?["Running"] == true {
        mutate("stop", id)?;
    }
    mutate("force-rm", id)
}
fn pull_missing(images: BTreeSet<&str>) -> Result<()> {
    let missing = images
        .into_iter()
        .filter(|i| image::find(i).is_err())
        .collect::<Vec<_>>();
    for batch in missing.chunks(4) {
        std::thread::scope(|scope| {
            let jobs = batch
                .iter()
                .map(|i| scope.spawn(move || image::pull(i).with_context(|| format!("Pull {i}"))))
                .collect::<Vec<_>>();
            // Wait for every download before reporting the first failure.
            jobs.into_iter()
                .map(|j| {
                    j.join()
                        .unwrap_or_else(|_| Err(anyhow::anyhow!("Pull thread failed")))
                })
                .collect::<Vec<_>>()
                .into_iter()
                .collect::<Result<()>>()
        })?;
    }
    Ok(())
}
struct Update<'a> {
    groups: &'a BTreeSet<String>,
    names: &'a BTreeSet<String>,
    /// Services whose images are built again.
    rebuild: &'a BTreeSet<String>,
    remove_orphans: bool,
    /// The file is unchanged since a version that stored no fingerprints.
    legacy_same: bool,
}
fn build_parallelism() -> Result<usize> {
    if let Ok(v) = std::env::var("HATCH_BUILD_JOBS") {
        let slots: usize = v.parse().context("HATCH_BUILD_JOBS must be 1..16")?;
        ensure!((1..=16).contains(&slots), "HATCH_BUILD_JOBS must be 1..16");
        return Ok(slots);
    }
    let cpus = std::thread::available_parallelism().map_or(1, usize::from);
    let memory = fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|data| {
            data.lines().find_map(|line| {
                line.strip_prefix("MemAvailable:")?
                    .split_whitespace()
                    .next()?
                    .parse::<usize>()
                    .ok()
            })
        })
        .map_or(1, |kib| kib / (1024 * 1024));
    Ok(cpus.min(memory).clamp(1, 4))
}
fn images(plan: &Plan, update: &Update, manifest: &Path, record: &mut Value) -> Result<()> {
    let mut pulls = BTreeSet::new();
    let mut digests = BTreeMap::new();
    let mut jobs = BTreeSet::new();
    let mut tags = BTreeMap::new();
    for name in update.names {
        if name.contains('#') {
            continue;
        }
        let service = &plan.services[name];
        let Some(recipe) = &service.build else {
            pulls.insert(service.image.as_str());
            continue;
        };
        // Older versions kept rebuilt images under a generated tag.
        if let Some(tag) = record["built"][name].as_str() {
            if image::find(tag).is_ok() {
                image::retag(tag, &service.image)?;
            }
            record["built"][name] = Value::Null;
            write(manifest, record)?;
        }
        context::check_sources(recipe, &plan.secret_sources)
            .with_context(|| format!("Check secrets for {name}"))?;
        let index = manifest.with_file_name(format!("context-{name}.json"));
        let digest = context::fingerprint(recipe, &index)
            .with_context(|| format!("Scan context for {name}"))?;
        let tag = registry::Config::load()?.resolve(&service.image);
        let policy = (recipe.pull, recipe.no_cache);
        if let Some((other, sum, previous)) = tags.get(&tag) {
            ensure!(
                sum == &digest && policy == *previous,
                "Services {name} and {other} have conflicting builds for {}",
                service.image
            );
        } else {
            tags.insert(tag.clone(), (name, digest.clone(), policy));
        }
        if recipe.no_cache
            || recipe.pull
            || !recipe.secrets.is_empty()
            || update.rebuild.contains(name)
            || image::find(&service.image).is_err()
            || record["recipe"][name] != digest
            || record["recipeImage"][name] != service.image
        {
            // Identical builds for the same tag are run only once.
            jobs.insert(tags[&tag].0.clone());
        }
        digests.insert(name, digest);
    }
    if !jobs.is_empty() {
        let deps = update
            .names
            .iter()
            .map(|n| (n.clone(), plan.services[n].deps.clone()))
            .collect();
        schedule(
            build_parallelism()?,
            update.names,
            &deps,
            &|_, _| Ok(()),
            &|name| {
                if jobs.contains(name) {
                    let service = &plan.services[name];
                    builder::build(
                        &service.image,
                        service.build.as_ref().context("Missing recipe")?,
                    )
                    .with_context(|| format!("Build {name}"))?;
                }
                Ok(())
            },
        )?;
    }
    // Worker threads never race on the project manifest. Publish only after
    // the entire set succeeds, so an interrupted batch can always be retried.
    if !digests.is_empty() {
        for (name, digest) in digests {
            record["recipe"][name] = json!(digest);
            record["recipeImage"][name] = json!(plan.services[name].image);
        }
        write(manifest, record)?;
    }
    pull_missing(pulls)
}
/// The recorded identity of a project network. Older records only know one.
fn network_id<'a>(record: &'a Value, net: &str) -> &'a Value {
    match record["networks"].get(net) {
        Some(id) => id,
        None if net == "default" => &record["network"],
        None => &Value::Null,
    }
}
fn remember_network(record: &mut Value, net: &str, id: Value) {
    if record["networks"].is_null() {
        record["networks"] = json!({});
    }
    if net == "default" {
        record["network"] = id.clone();
    }
    record["networks"][net] = id;
}
fn network(plan: &Plan, manifest: &Path, record: &mut Value) -> Result<()> {
    for (net, driver) in &plan.networks {
        let full = format!("core-{}-{net}", plan.name);
        let base = Path::new(ROOT).join("networks");
        let dir = base.join(&full);
        let id = network_id(record, net);
        if !id.is_null() {
            ensure!(
                *id == fs::read_to_string(dir.join("id"))?,
                "Project network changed"
            );
            let current = if dir.join("egress").exists() {
                "outbound"
            } else {
                "bridge"
            };
            if current == driver
                && dir.join("ipv6").exists() == plan.ipv6.contains(net)
                && dir.join("udp").exists() == plan.udp.contains(net)
            {
                continue;
            }
            // Its endpoints belong to the old bridge.
            let ids: BTreeMap<String, Value> = serde_json::from_value(record["ids"].clone())?;
            for name in ids.keys() {
                if let Some(id) = existing(record, name)? {
                    if !resources::uses(&read(&container(id).join("meta"))?, &full) {
                        continue;
                    }
                    retire(id)?;
                }
                record["ids"][name] = Value::Null;
                write(manifest, record)?;
            }
            resources::run("network", &["rm".into(), full.clone()])?;
            remember_network(record, net, Value::Null);
            write(manifest, record)?;
        }
        // Subnets only have to differ within one project.
        let mut subnet = 0;
        if net != "default" {
            let mut used = BTreeSet::from([0]);
            for other in record["networks"]
                .as_object()
                .into_iter()
                .flat_map(|m| m.keys())
            {
                let dir = base.join(format!("core-{}-{other}", plan.name));
                if dir.is_dir() {
                    used.insert(resources::bridge::subnet(&dir)?);
                }
            }
            subnet = (1..=255)
                .find(|n| !used.contains(n))
                .context("Too many networks")?;
        }
        let mut args = vec![
            "create".into(),
            "--driver".into(),
            driver.clone(),
            "--subnet".into(),
            format!("10.89.{subnet}.0/24"),
        ];
        if plan.ipv6.contains(net) {
            args.push("--ipv6".into());
        }
        if plan.udp.contains(net) {
            args.push("--udp".into());
        }
        args.push(full);
        resources::run("network", &args)?;
        remember_network(record, net, json!(fs::read_to_string(dir.join("id"))?));
        write(manifest, record)?;
    }
    Ok(())
}
fn apply(
    plan: &mut Plan,
    folder: &Path,
    manifest: &Path,
    record: &mut Value,
    update: &Update,
) -> Result<()> {
    // Never turn a missing secret or config into a directory. A changed
    // inode requires a fresh file bind after an atomic replacement.
    use std::os::unix::fs::MetadataExt;
    let mut bindings = BTreeMap::new();
    for name in update.names {
        let mut files = Vec::new();
        for path in &plan.services[name].file_mounts {
            let meta = fs::symlink_metadata(path)
                .with_context(|| format!("Missing secret/config file for {name}"))?;
            ensure!(
                meta.is_file(),
                "Expected a regular secret/config file for {name}"
            );
            files.push((meta.dev(), meta.ino()));
        }
        bindings.insert(name, files);
    }
    images(plan, update, manifest, record)?;
    let mut fingerprints = BTreeMap::new();
    for name in update.names {
        let service = plan.services.get_mut(name).context("Unknown service")?;
        let source = image::find(&service.image)?;
        // Images may declare volumes the file does not mention.
        let info = read(&source.join("image"))?;
        if let Some(paths) = info["info"][0]["Config"]["Volumes"].as_object() {
            for path in paths.keys().map(|p| p.trim_end_matches('/')) {
                if !service.mounted.contains(path) {
                    let mut volume =
                        project::Service::anonymous(&plan.name, scale::base(name), path);
                    if let Some((_, n)) = name.split_once('#') {
                        volume.push_str(&format!(".replica-{n}"));
                    }
                    service
                        .options
                        .extend(["-v".into(), format!("{volume}:{path}")]);
                    plan.volumes.insert(volume);
                }
            }
        }
        let mut identity = json!([service.args(), source.file_name().and_then(|n| n.to_str())]);
        if !bindings[name].is_empty() {
            identity.as_array_mut().unwrap().push(json!(bindings[name]));
        }
        fingerprints.insert(name.clone(), sha(identity.to_string().as_bytes())?);
    }
    // Like Docker, create a missing bind source, but only inside the project.
    for name in update.names {
        for pair in plan.services[name].options.windows(2) {
            if pair[0] == "-v" {
                let source = Path::new(resources::split(&pair[1])?.0);
                if source.starts_with(folder)
                    && !source.components().any(|c| c.as_os_str() == "..")
                    && !source.exists()
                {
                    ensure!(
                        !plan.services[name]
                            .file_mounts
                            .iter()
                            .any(|path| path == source),
                        "Missing file mount"
                    );
                    fs::create_dir_all(source)?;
                }
            }
        }
    }
    for vol in &plan.volumes {
        if !Path::new(ROOT).join("volumes").join(vol).is_dir() {
            resources::run("volume", &["create".into(), vol.clone()])?;
        }
    }
    // Retain detached replica volumes until an explicit down -v.
    let mut owned = plan.volumes.clone();
    owned.extend(
        record["volumes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(str::to_owned)),
    );
    record["volumes"] = json!(owned);
    network(plan, manifest, record)?;

    let recorded: BTreeMap<String, Value> = serde_json::from_value(record["ids"].clone())?;
    for name in recorded.keys() {
        if plan.services.contains_key(name) || plan.inactive.contains(scale::base(name)) {
            continue;
        }
        if let Some(id) = existing(record, name)? {
            if !update.remove_orphans && !update.groups.contains(scale::base(name)) {
                eprintln!("Service {name} is no longer defined. Use up -d --remove-orphans.");
                continue;
            }
            let meta = read(&container(id).join("meta"))?;
            ensure!(
                meta["Project"] == plan.name && meta["Service"] == scale::base(name),
                "Ownership mismatch"
            );
            retire(id)?;
        }
        for field in ["ids", "hash"] {
            if let Some(map) = record[field].as_object_mut() {
                map.remove(name);
            }
        }
        write(manifest, record)?;
    }
    for name in plan.order.iter().filter(|n| update.names.contains(*n)) {
        let service = &plan.services[name];
        let hash = json!(fingerprints[name]);
        let id = match existing(record, name)?.map(String::from) {
            Some(id)
                if record["hash"][name] == hash
                    || record["hash"][name].is_null() && update.legacy_same =>
            {
                id
            }
            old => {
                if let Some(old) = old {
                    eprintln!("Recreating {name}");
                    retire(&old)?;
                }
                let id = image::create_for(
                    &service.args(),
                    Some((&plan.name, scale::base(name), folder)),
                )?;
                record["ids"][name] = json!(id);
                id
            }
        };
        record["hash"][name] = hash;
        write(manifest, record)?;
        let m = read(&container(&id).join("meta"))?;
        ensure!(
            m["Project"] == plan.name && m["Service"] == scale::base(name),
            "Ownership mismatch"
        );
    }
    hosts(record)
}
/// Running containers see the new addresses because the file is changed in place.
/// Each container only knows services that share a network with it.
fn hosts(record: &Value) -> Result<()> {
    let ids: BTreeMap<String, Value> = serde_json::from_value(record["ids"].clone())?;
    let mut peers = vec![];
    for name in ids.keys() {
        if let Some(id) = existing(record, name)? {
            let dir = container(id);
            let meta = read(&dir.join("meta"))?;
            peers.push((name, dir, meta));
        }
    }
    for (_, dir, meta) in &peers {
        if !dir.join("bridge").exists() {
            continue;
        }
        let own = resources::bridge::addresses(meta);
        let mut text = "127.0.0.1 localhost\n".to_string();
        for (name, _, peer) in &peers {
            let shared = resources::bridge::addresses(peer)
                .into_iter()
                .filter(|(net, _)| own.iter().any(|(n, _)| n == net));
            for (i, (net, ip)) in shared.enumerate() {
                let mut names = vec![];
                // One address is enough for the service name itself.
                if i == 0 {
                    names.push(scale::base(name));
                    if let Some(container_name) = peer["name"].as_str() {
                        names.push(container_name);
                    }
                }
                let aliases = peer["Aliases"][net].as_array().into_iter().flatten();
                names.extend(aliases.filter_map(|a| a.as_str()));
                if !names.is_empty() {
                    text.push_str(&format!("{ip} {}\n", names.join(" ")));
                    if let Some(v6) = resources::bridge::ipv6_of(peer, net) {
                        text.push_str(&format!("{v6} {}\n", names.join(" ")));
                    }
                }
            }
        }
        let path = dir.join("hosts");
        if fs::read_to_string(&path).ok().as_deref() != Some(&text) {
            fs::write(path, &text)?
        }
    }
    Ok(())
}
fn dependencies(record: &Value, name: &str) -> Result<Vec<String>> {
    if let Some(deps) = record["deps"].get(name) {
        return Ok(serde_json::from_value(deps.clone())?);
    }
    // Records of older versions and imports only store start layers.
    let layers: Vec<Vec<String>> =
        serde_json::from_value(record["layers"].clone()).unwrap_or_default();
    Ok(layers
        .iter()
        .position(|l| l.iter().any(|n| n == name))
        .and_then(|i| i.checked_sub(1))
        .map(|i| layers[i].clone())
        .unwrap_or_default())
}
fn wait_for(record: &Value, dep: &str, condition: &str, stop: Stop) -> Result<()> {
    if condition == "service_started" {
        return Ok(());
    }
    let dir = container(existing(record, dep)?.context("Missing dependency")?);
    let begin = Instant::now();
    let mut unknown = None;
    let mut changes = events::Changes::state(&dir);
    loop {
        let st = state(&dir)?;
        // The process is gone, but its monitor has not stored the exit code yet.
        // A busy computer may need a while for that.
        let pending = st["ExitCode"].is_null()
            && unknown.get_or_insert_with(Instant::now).elapsed() < Duration::from_secs(10);
        if !st["ExitCode"].is_null() {
            unknown = None;
        }
        if condition == "service_healthy" && st["Health"]["Status"] == "healthy"
            || condition == "service_completed_successfully"
                && st["Status"] == "exited"
                && st["ExitCode"] == 0
        {
            return Ok(());
        }
        ensure!(
            begin.elapsed() < Duration::from_secs(180)
                && (st["Running"] == true
                    || st["Restarting"] == true
                    || st["Status"] == "starting"
                    || pending),
            "Dependency {dep} failed {condition}"
        );
        ensure!(!stop(), "Canceled");
        // Cancellation is supplied as a callback, with no pollable fd.
        changes.wait(Duration::from_millis(100), Duration::from_millis(25));
    }
}
#[derive(Default)]
struct Progress {
    done: BTreeSet<String>,
    active: usize,
    failed: bool,
}
type Stop<'a> = &'a dyn Fn() -> bool;
/// Run one job per service as soon as its own dependencies are done. At most
/// `slots` jobs run at a time. Waiting for a dependency does not take a slot.
fn schedule(
    slots: usize,
    names: &BTreeSet<String>,
    deps: &BTreeMap<String, Vec<String>>,
    ready: &(dyn Fn(&str, Stop) -> Result<()> + Sync),
    job: &(dyn Fn(&str) -> Result<()> + Sync),
) -> Result<()> {
    let progress = Mutex::new(Progress::default());
    let changed = Condvar::new();
    let stopped = || progress.lock().unwrap().failed;
    let run = |name: &str| -> Result<()> {
        let mut p = progress.lock().unwrap();
        while !p.failed
            && deps[name]
                .iter()
                .any(|d| names.contains(d) && !p.done.contains(d))
        {
            p = changed.wait(p).unwrap();
        }
        if p.failed {
            return Ok(());
        }
        drop(p);
        ready(name, &stopped)?;
        let mut p = progress.lock().unwrap();
        while !p.failed && p.active >= slots {
            p = changed.wait(p).unwrap();
        }
        if p.failed {
            return Ok(());
        }
        p.active += 1;
        drop(p);
        let result = job(name);
        let mut p = progress.lock().unwrap();
        p.active -= 1;
        if result.is_ok() {
            p.done.insert(name.to_owned());
        }
        drop(p);
        changed.notify_all();
        result
    };
    std::thread::scope(|scope| {
        let jobs = names
            .iter()
            .map(|name| {
                let (run, progress, changed) = (&run, &progress, &changed);
                scope.spawn(move || {
                    let result =
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(name)))
                            .unwrap_or_else(|_| Err(anyhow::anyhow!("Worker panicked")))
                            .with_context(|| format!("Service {name}"));
                    if result.is_err() {
                        let first = !std::mem::replace(&mut progress.lock().unwrap().failed, true);
                        changed.notify_all();
                        // Later errors only follow from the first one.
                        return if first { result } else { Ok(()) };
                    }
                    result
                })
            })
            .collect::<Vec<_>>();
        jobs.into_iter()
            .map(|j| {
                j.join()
                    .unwrap_or_else(|_| Err(anyhow::anyhow!("Start thread failed")))
            })
            .collect::<Vec<_>>()
            .into_iter()
            .collect()
    })
}
fn start_all(record: &Value, names: &BTreeSet<String>) -> Result<Vec<String>> {
    let deps = names
        .iter()
        .map(|n| Ok((n.clone(), dependencies(record, n)?)))
        .collect::<Result<BTreeMap<_, _>>>()?;
    let running = |name: &str| -> Result<bool> {
        let id = existing(record, name)?.context("Incomplete project, run up")?;
        Ok(state(&container(id))?["Running"] == true)
    };
    let started = Mutex::new(vec![]);
    let result = schedule(
        4,
        names,
        &deps,
        &|name, stop| {
            if !running(name)? {
                for (dep, condition) in record["dependencies"][name]
                    .as_object()
                    .into_iter()
                    .flatten()
                {
                    if names.contains(dep) {
                        wait_for(record, dep, condition.as_str().unwrap_or(""), stop)?;
                    }
                }
            }
            Ok(())
        },
        &|name| {
            if !running(name)? {
                let id = existing(record, name)?.context("Missing container")?;
                mutate("start", id)?;
                started.lock().unwrap().push(id.to_owned());
            }
            Ok(())
        },
    );
    let started = started.into_inner().unwrap();
    if let Err(e) = result {
        for id in started.iter().rev() {
            let _ = mutate("kill", id);
        }
        return Err(e);
    }
    Ok(started)
}
/// Stop services at the same time, but never before the ones that need them.
fn stop_all(
    record: &Value,
    names: &BTreeSet<String>,
    remove: bool,
    limit: Option<Duration>,
) -> Result<()> {
    let mut users: BTreeMap<String, Vec<String>> =
        names.iter().map(|n| (n.clone(), vec![])).collect();
    for name in names {
        for dep in dependencies(record, name)? {
            if let Some(list) = users.get_mut(&dep) {
                list.push(name.clone());
            }
        }
    }
    schedule(16, names, &users, &|_, _| Ok(()), &|name| {
        let Some(id) = existing(record, name)? else {
            return Ok(());
        };
        let st = state(&container(id))?;
        if st["Running"] == true || st["Restarting"] == true {
            change("stop", id, limit)?;
        }
        if remove {
            mutate("force-rm", id)?;
        }
        Ok(())
    })
}
fn lifecycle(
    record: &Value,
    verb: &str,
    only: Option<&BTreeSet<String>>,
    limit: Option<Duration>,
) -> Result<()> {
    let mut names: Vec<String> =
        serde_json::from_value(record["order"].clone()).context("Invalid project order")?;
    let ids: BTreeMap<String, Value> = serde_json::from_value(record["ids"].clone())?;
    // Services of other profiles and orphans still belong to the project.
    if verb == "down" || verb == "stop" {
        names.extend(
            ids.keys()
                .filter(|n| !names.contains(n))
                .cloned()
                .collect::<Vec<_>>(),
        );
    }
    if let Some(only) = only {
        names.retain(|n| only.contains(n));
    }
    let names = names.into_iter().collect::<BTreeSet<_>>();
    if matches!(verb, "down" | "stop" | "restart") {
        stop_all(record, &names, verb == "down", limit)?;
    }
    if matches!(verb, "start" | "restart" | "up") {
        start_all(record, &names)?;
    }
    Ok(())
}
/// Start the given containers of one project again after a WSL restart.
pub fn resume(project: &str, ids: &[String]) -> Result<()> {
    key(project)?;
    let dir = Path::new(ROOT).join("projects").join(project);
    let _guard = lock(&dir)?;
    let record = read(&dir.join("project.json"))?;
    let known: BTreeMap<String, Value> = serde_json::from_value(record["ids"].clone())?;
    let names = known
        .into_iter()
        .filter(|(_, id)| id.as_str().is_some_and(|id| ids.iter().any(|i| i == id)))
        .map(|(name, _)| name)
        .collect::<BTreeSet<_>>();
    start_all(&record, &names)?;
    Ok(())
}
pub fn rebuild(service: &str) -> Result<()> {
    key(service)?;
    run(&["up".into(), "--build".into(), "-d".into(), service.into()])
}
fn show_logs(project: &str, flags: &[String]) -> Result<()> {
    let mut follow = false;
    let mut lines = None;
    let mut only = vec![];
    let mut it = flags.iter();
    while let Some(f) = it.next() {
        match f.as_str() {
            "-f" | "--follow" => follow = true,
            "--tail" | "-n" => {
                let n = it.next().context("Missing line count")?;
                lines = if n == "all" { None } else { Some(n.parse()?) };
            }
            name => {
                key(name)?;
                only.push(name);
            }
        }
    }
    let rows = rows()?
        .into_iter()
        .filter(|r| {
            r["Project"] == project && (only.is_empty() || only.iter().any(|n| r["Service"] == *n))
        })
        .collect::<Vec<_>>();
    ensure!(!rows.is_empty() || only.is_empty(), "Unknown service");
    let one = |row: &Value, prefix: bool| {
        let prefix = if prefix {
            format!("{} | ", row["Names"].as_str().unwrap_or(""))
        } else {
            String::new()
        };
        logs::show(
            &container(row["ID"].as_str().unwrap()),
            lines,
            follow,
            &prefix,
        )
    };
    if !follow {
        return rows.iter().try_for_each(|r| one(r, rows.len() > 1));
    }
    std::thread::scope(|scope| {
        rows.iter()
            .map(|r| scope.spawn(|| one(r, rows.len() > 1)))
            .collect::<Vec<_>>()
            .into_iter()
            .try_for_each(|j| {
                j.join()
                    .unwrap_or_else(|_| Err(anyhow::anyhow!("Log thread failed")))
            })
    })
}
#[derive(Default)]
struct BuildFlags {
    outbound: Option<bool>,
    pull: bool,
    no_cache: bool,
    target: Option<String>,
    args: BTreeMap<String, String>,
    labels: BTreeMap<String, String>,
    secrets: BTreeMap<String, PathBuf>,
}
impl BuildFlags {
    fn option(&mut self, option: &str, next: &mut std::slice::Iter<'_, String>) -> Result<()> {
        match option {
            "--pull" => {
                self.pull = true;
                return Ok(());
            }
            "--no-cache" => {
                self.no_cache = true;
                return Ok(());
            }
            _ => {}
        }
        let (key, inline) = option
            .split_once('=')
            .map_or((option, None), |(k, v)| (k, Some(v)));
        ensure!(
            matches!(
                key,
                "--build-arg"
                    | "--label"
                    | "--target"
                    | "--builder"
                    | "--secret"
                    | "--platform"
                    | "--network"
            ),
            "Unsupported compose build option {key}"
        );
        let value = inline
            .or_else(|| next.next().map(String::as_str))
            .filter(|v| !v.is_empty())
            .with_context(|| format!("Missing value for {key}"))?;
        match key {
            "--network" => {
                self.outbound = Some(match value {
                    "none" => false,
                    "outbound" => true,
                    _ => anyhow::bail!("Use --network none or outbound"),
                })
            }
            "--platform" => ensure!(value == "linux/amd64", "Only linux/amd64 is available"),
            "--builder" => ensure!(
                matches!(value, "native" | "auto"),
                "Only the native builder is available"
            ),
            "--secret" => {
                let (id, path) = builder::parse_secret(value)?;
                ensure!(
                    self.secrets.insert(id.clone(), path).is_none(),
                    "Duplicate build secret {id}"
                );
            }
            "--target" => self.target = Some(value.into()),
            _ => {
                let (name, raw) = value.split_once('=').context("Expected KEY=VALUE")?;
                ensure!(!name.is_empty(), "Empty key");
                let dst = if key == "--build-arg" {
                    &mut self.args
                } else {
                    &mut self.labels
                };
                dst.insert(name.to_owned(), raw.to_owned());
            }
        }
        Ok(())
    }
    fn apply(&self, plan: &mut Plan, names: &BTreeSet<String>, explicit: &[String]) -> Result<()> {
        // Never pass CLI secrets to a transitive dependency or fan them out
        // across unrelated builds. Compose grants already have service scope.
        if !self.secrets.is_empty() {
            ensure!(
                matches!(explicit,[name] if names.contains(name))
                    || explicit.is_empty() && names.len() == 1,
                "Select one build service for --secret"
            );
        }
        plan.secret_sources.extend(self.secrets.values().cloned());
        for name in names {
            if !explicit.is_empty() && !explicit.contains(name) {
                continue;
            }
            let recipe = plan
                .services
                .get_mut(name)
                .and_then(|s| s.build.as_mut())
                .context("Missing recipe")?;
            recipe.no_cache |= self.no_cache;
            recipe.pull |= self.pull;
            if let Some(enabled) = self.outbound {
                recipe.outbound = enabled;
            }
            if self.target.is_some() {
                recipe.target.clone_from(&self.target);
            }
            for (overrides, values) in [
                (&self.args, &mut recipe.args),
                (&self.labels, &mut recipe.labels),
            ] {
                values.retain(|(key, _)| !overrides.contains_key(key));
                values.extend(
                    overrides
                        .iter()
                        .map(|(key, value)| (key.clone(), value.clone())),
                );
            }
            recipe.secrets.extend(self.secrets.clone());
        }
        Ok(())
    }
}
struct Flags {
    options: BuildFlags,
    scales: BTreeMap<String, usize>,
    build: bool,
    orphans: bool,
    volumes: bool,
    /// Replaces the stop timeout of every container.
    limit: Option<Duration>,
    names: Vec<String>,
}
fn flags(cmd: &str, args: &[String]) -> Result<Flags> {
    let mut out = Flags {
        options: BuildFlags::default(),
        scales: BTreeMap::new(),
        build: false,
        orphans: false,
        volumes: false,
        limit: None,
        names: vec![],
    };
    let mut detached = false;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match (cmd, a.as_str()) {
            ("down" | "stop" | "restart", "-t" | "--timeout") => {
                out.limit = Some(policy::stop_timeout(it.next().context("Missing timeout")?)?)
            }
            ("build", flag) if flag.starts_with("--") => out.options.option(flag, &mut it)?,
            ("up", "-d" | "--detach") => detached = true,
            ("up", "--build") => out.build = true,
            ("up", "--scale") => scale::parse(
                &mut out.scales,
                it.next().context("Expected SERVICE=COUNT")?,
            )?,
            ("up", value) if value.starts_with("--scale=") => {
                scale::parse(&mut out.scales, &value[8..])?
            }
            ("up", "--remove-orphans") => out.orphans = true,
            ("down", "-v" | "--volumes") => out.volumes = true,
            ("up" | "watch" | "build", name) if !name.starts_with('-') => {
                key(name)?;
                out.names.push(name.into())
            }
            _ => anyhow::bail!("Unsupported option {a} for compose {cmd}"),
        }
    }
    ensure!(cmd != "up" || detached, "Use up -d for detached projects");
    Ok(out)
}
fn print_rows(project: &str) -> Result<()> {
    for row in rows()? {
        if row["Project"] == project {
            println!("{row}")
        }
    }
    Ok(())
}
/// Foreground jobs use a fresh name, isolated network and inherited stdio.
/// They never replace a regular service or take over its restart policy.
fn one_shot(plan: &Plan, args: &[String]) -> Result<()> {
    let [rm, name, command @ ..] = args else {
        anyhow::bail!("Expected run --rm SERVICE [COMMAND ...]")
    };
    ensure!(rm == "--rm", "Only disposable Compose jobs are supported");
    let service = plan
        .services
        .get(name)
        .context("Unknown or inactive service")?;
    ensure!(
        service.isolated && service.deps.is_empty(),
        "One-shot services require network_mode: none and no dependencies"
    );
    for path in &service.file_mounts {
        ensure!(
            fs::symlink_metadata(path)?.is_file(),
            "Expected regular config or secret"
        );
    }
    if image::find(&service.image).is_err() {
        if let Some(recipe) = &service.build {
            context::check_sources(recipe, &plan.secret_sources)?;
            builder::build(&service.image, recipe)?;
        } else {
            image::pull(&service.image)?;
        }
    }
    // The first pair is always --name and the service's persistent name.
    ensure!(
        service.options.first().is_some_and(|s| s == "--name"),
        "Missing service name"
    );
    let mut create = service.options[2..].to_vec();
    create.push(service.image.clone());
    create.extend_from_slice(if command.is_empty() {
        &service.command
    } else {
        command
    });
    let id = image::create_for(&create, None)?;
    let dir = container(&id);
    let result = (|| -> Result<_> {
        let _guard = lock(&dir)?;
        mkdir(Path::new(LIVE))?;
        let mut task = crun();
        task.current_dir(&dir).args(["run", &id]);
        overlay::attach(&mut task, &dir)?;
        Ok(task.status()?)
    })();
    let cleanup = mutate("rm", &id);
    let status = result?;
    cleanup?;
    if !status.success() {
        use std::os::unix::process::ExitStatusExt;
        std::process::exit(
            status
                .code()
                .unwrap_or_else(|| 128 + status.signal().unwrap_or(0)),
        );
    }
    Ok(())
}
pub fn run(args: &[String]) -> Result<()> {
    let options = source(args)?;
    let file = &options.files[0];
    let cmd = args
        .get(options.verb)
        .context(
            "Expected up -d, build, exec, run, down, start, stop, restart, watch, config, logs or ps",
        )?
        .as_str();
    ensure!(
        matches!(
            cmd,
            "up" | "build"
                | "run"
                | "exec"
                | "down"
                | "ps"
                | "config"
                | "logs"
                | "start"
                | "stop"
                | "restart"
                | "watch"
        ),
        "Unsupported Compose command {cmd}"
    );
    let rest = &args[options.verb + 1..];
    let flags = if matches!(cmd, "logs" | "exec" | "run") {
        flags(cmd, &[])?
    } else {
        flags(cmd, rest)?
    };
    let folder = file.parent().context("Invalid project directory")?;
    let candidate = options
        .project
        .or_else(|| folder.file_name()?.to_str())
        .context("Missing project name")?;
    if key(candidate).is_ok() {
        let dir = Path::new(ROOT).join("projects").join(candidate);
        let manifest = dir.join("project.json");
        if manifest.try_exists()? {
            let record = read(&manifest)?;
            if record["imported"] == true {
                ensure!(
                    record["file"] == json!(file) && options.files.len() == 1,
                    "Imported project belongs to a different Compose file"
                );
                ensure!(
                    !flags.build
                        && !flags.volumes
                        && flags.names.is_empty()
                        && flags.scales.is_empty(),
                    "Rebuilding or partly changing an imported project requires an explicit recreation"
                );
                match cmd {
                    "watch" | "build" | "exec" | "run" => {
                        anyhow::bail!("Unsupported command for imported projects")
                    }
                    "ps" => print_rows(candidate)?,
                    "logs" => show_logs(candidate, rest)?,
                    "config" => println!(
                        "{}",
                        json!({"name":candidate,"services":record["order"],"imported":true})
                    ),
                    _ => {
                        let _guard = lock(&dir)?;
                        lifecycle(
                            &record,
                            if cmd == "down" { "stop" } else { cmd },
                            None,
                            flags.limit,
                        )?
                    }
                }
                return Ok(());
            }
        }
    }
    let raw = options
        .files
        .iter()
        .map(|f| Ok(fs::read_to_string(f)?))
        .collect::<Result<Vec<_>>>()?;
    let mut env = Env::new();
    let mut env_files = options.env_files.clone();
    if env_files.is_empty() && folder.join(".env").is_file() {
        env_files.push(folder.join(".env"));
    }
    for path in env_files {
        for (k, v) in project::dotenv(&fs::read_to_string(&path)?)? {
            if let Some(v) = v {
                env.insert(k, v);
            }
        }
    }
    let mut profiles = options.profiles.clone();
    if let Some(list) = project::lookup(&env, "COMPOSE_PROFILES") {
        profiles.extend(list.split(',').map(|p| p.trim().to_owned()));
    }
    let mut plan = project::plan(&raw, options.project, folder, &env, &profiles)?;
    if cmd == "config" {
        let groups = plan.select(&[])?;
        let counts = scale::expand(&mut plan, &groups, &flags.scales, &Value::Null)?;
        println!(
            "{}",
            json!({"name":plan.name,"services":plan.order,"replicas":counts,"networks":plan.networks,"ipv6":plan.ipv6,"udp":plan.udp,"inactive":plan.inactive})
        );
        return Ok(());
    }
    if cmd == "ps" {
        return print_rows(&plan.name);
    }
    // Following logs must not block other commands on the project.
    if cmd == "logs" {
        return show_logs(&plan.name, rest);
    }
    let dir = Path::new(ROOT).join("projects").join(&plan.name);
    if cmd == "run" {
        return one_shot(&plan, rest);
    }
    if cmd == "exec" {
        let record = read(&dir.join("project.json"))?;
        ensure!(
            record["file"] == json!(file),
            "Project belongs to another directory"
        );
        let mut tty = std::io::IsTerminal::is_terminal(&std::io::stdin());
        let mut index = 1;
        let mut args = rest;
        loop {
            match args {
                [flag, more @ ..] if flag == "-T" || flag == "--no-tty" => {
                    tty = false;
                    args = more;
                }
                [flag, more @ ..] if flag == "-it" || flag == "-t" => {
                    tty = true;
                    args = more;
                }
                [flag, n, more @ ..] if flag == "--index" => {
                    index = n.parse::<usize>()?;
                    ensure!((1..=128).contains(&index), "Invalid index");
                    args = more;
                }
                _ => break,
            }
        }
        let [name, command @ ..] = args else {
            anyhow::bail!("Expected exec SERVICE COMMAND")
        };
        ensure!(
            plan.services.contains_key(name) && !command.is_empty(),
            "Expected active service and command"
        );
        let id = existing(&record, &scale::instance(name, index))?.context("Container missing")?;
        let meta = read(&container(id).join("meta"))?;
        ensure!(
            meta["Project"] == plan.name && meta["Service"] == *name,
            "Ownership mismatch"
        );
        let mut call = vec![
            "exec".into(),
            if tty { "-it" } else { "-i" }.into(),
            id.to_owned(),
        ];
        call.extend_from_slice(command);
        return cli::run(&call);
    }
    if cmd == "watch" {
        let picked = if flags.names.is_empty() {
            plan.order.clone()
        } else {
            flags.names.clone()
        };
        let mut rules = vec![];
        for name in &picked {
            let service = plan
                .services
                .get(name)
                .with_context(|| format!("Unknown service {name}"))?;
            rules.extend(service.watch.iter().map(|r| (name.clone(), r.clone())));
        }
        ensure!(!rules.is_empty(), "No service has develop.watch rules");
        let up = |extra: &[&str]| {
            let mut all = args[..options.verb].to_vec();
            all.extend(["up", "-d"].iter().chain(extra).map(|a| a.to_string()));
            run(&all)
        };
        // Start from the current sources, so later edits are the only difference.
        let mut first = picked.iter().map(String::as_str).collect::<Vec<_>>();
        if picked.iter().any(|n| plan.services[n].build.is_some()) {
            first.push("--build");
        }
        up(&first)?;
        let manifest = dir.join("project.json");
        let record = read(&manifest)?;
        let mut expanded = vec![];
        for (name, rule) in rules {
            let count = record["replicas"][&name].as_u64().unwrap_or(1) as usize;
            ensure!(count > 0 && count <= 128, "Expected running service {name}");
            let copies = if rule.action == sync::Action::Rebuild {
                1
            } else {
                count
            };
            for n in 1..=copies {
                expanded.push((scale::instance(&name, n), rule.clone()));
            }
        }
        let rules = expanded;
        return sync::watch(
            &rules,
            &|name| {
                Ok(existing(&read(&manifest)?, name)?
                    .context("Container missing")?
                    .to_owned())
            },
            &|name| up(&["--build", name]),
        );
    }
    mkdir(&dir)?;
    let _guard = lock(&dir)?;
    let manifest = dir.join("project.json");
    let digest = sha(raw.concat().as_bytes())?;
    let mut record = if manifest.exists() {
        let value = read(&manifest)?;
        ensure!(
            value["file"] == json!(file),
            "Project name already used in another folder"
        );
        value
    } else {
        if cmd == "down" {
            return Ok(());
        }
        ensure!(matches!(cmd, "up" | "build"), "Project not created");
        json!({"file":file,"ids":{}})
    };
    if cmd == "build" {
        let names = plan
            .select(&flags.names)?
            .into_iter()
            .filter(|n| plan.services[n].build.is_some())
            .collect::<BTreeSet<_>>();
        ensure!(!names.is_empty(), "No matching build contexts");
        flags.options.apply(&mut plan, &names, &flags.names)?;
        return images(
            &plan,
            &Update {
                groups: &names,
                names: &names,
                rebuild: &names,
                remove_orphans: false,
                legacy_same: false,
            },
            &manifest,
            &mut record,
        );
    }
    if cmd == "up" {
        let groups = plan.select(&flags.names)?;
        let counts = scale::expand(&mut plan, &groups, &flags.scales, &record)?;
        let names = plan
            .order
            .iter()
            .filter(|id| groups.contains(scale::base(id)))
            .cloned()
            .collect::<BTreeSet<_>>();
        let rebuild = if flags.build {
            names
                .iter()
                .filter(|n| plan.services[*n].build.is_some())
                .filter(|n| flags.names.is_empty() || flags.names.contains(n))
                .cloned()
                .collect::<BTreeSet<_>>()
        } else {
            BTreeSet::new()
        };
        ensure!(
            !flags.build || !rebuild.is_empty(),
            "No matching build contexts"
        );
        let legacy_same = record["source"] == digest;
        apply(
            &mut plan,
            folder,
            &manifest,
            &mut record,
            &Update {
                groups: &groups,
                names: &names,
                rebuild: &rebuild,
                remove_orphans: flags.orphans,
                legacy_same,
            },
        )?;
        for name in &groups {
            record["replicas"][name] = json!(counts[name]);
        }
        record["source"] = json!(digest);
        record["order"] = json!(plan.order);
        record["deps"] = json!(
            plan.services
                .iter()
                .map(|(k, v)| (k, &v.deps))
                .collect::<BTreeMap<_, _>>()
        );
        record["dependencies"] = json!(
            plan.services
                .iter()
                .map(|(k, v)| (k, &v.conditions))
                .collect::<BTreeMap<_, _>>()
        );
        write(&manifest, &record)?;
        return lifecycle(&record, cmd, Some(&names), None);
    }
    // An interrupted first up may have stopped before the order was stored.
    if record["order"].is_null() {
        record["order"] = json!(plan.order);
    }
    if cmd != "down" && cmd != "stop" {
        // Only services that were created can start.
        let made = plan
            .order
            .iter()
            .chain(record["ids"].as_object().into_iter().flat_map(|m| m.keys()))
            .filter(|n| existing(&record, n).is_ok_and(|id| id.is_some()))
            .cloned()
            .collect::<BTreeSet<_>>();
        ensure!(!made.is_empty(), "Incomplete project, run up");
        return lifecycle(&record, cmd, Some(&made), flags.limit);
    }
    lifecycle(&record, cmd, None, flags.limit)?;
    if cmd == "down" {
        let mut nets = BTreeSet::from(["default".to_owned()]);
        nets.extend(
            record["networks"]
                .as_object()
                .into_iter()
                .flat_map(|m| m.keys().cloned()),
        );
        for net in nets {
            let full = format!("core-{}-{net}", plan.name);
            let marker = Path::new(ROOT).join("networks").join(&full).join("id");
            if marker.try_exists()? {
                ensure!(
                    *network_id(&record, &net) == fs::read_to_string(marker)?,
                    "Refusing to remove a different network"
                );
                resources::run("network", &["rm".into(), full])?;
            }
        }
        if flags.volumes {
            for volume in record["volumes"].as_array().into_iter().flatten() {
                let name = volume.as_str().context("Invalid volume")?;
                if Path::new(ROOT).join("volumes").join(name).is_dir() {
                    resources::run("volume", &["rm".into(), name.into()])?;
                }
            }
        }
        for name in record["recipe"]
            .as_object()
            .into_iter()
            .flat_map(|m| m.keys())
        {
            key(name)?;
            let index = dir.join(format!("context-{name}.json"));
            if index.try_exists()? {
                fs::remove_file(index)?;
            }
        }
        fs::remove_file(manifest)?;
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    fn graph(edges: &[(&str, &[&str])]) -> (BTreeSet<String>, BTreeMap<String, Vec<String>>) {
        let deps = edges
            .iter()
            .map(|(n, d)| (n.to_string(), d.iter().map(|s| s.to_string()).collect()))
            .collect::<BTreeMap<_, _>>();
        (deps.keys().cloned().collect(), deps)
    }
    #[test]
    fn build_overrides_do_not_leak_to_dependencies() -> Result<()> {
        let mut plan=project::plan(&["services: {db: {build: .}, app: {build: {context: ., args: {KEY: a}}, depends_on: [db]}}".into()],Some("demo"),Path::new("/tmp"),&Env::new(),&[])?;
        let tmp = Stage::new("/tmp")?;
        let path = tmp.0.join("token");
        fs::write(&path, "fixture")?;
        let secret = format!("id=key,src={}", path.display());
        let args = [
            "--build-arg=KEY=b",
            "--network=outbound",
            "--label",
            "revision=r3",
            "--target",
            "release",
            "--secret",
            &secret,
            "--pull",
            "--no-cache",
            "app",
        ]
        .map(str::to_owned);
        let options = flags("build", &args)?;
        let names = plan.select(&options.names)?;
        assert!(options.options.apply(&mut plan, &names, &[]).is_err());
        options.options.apply(&mut plan, &names, &options.names)?;
        let app = plan.services["app"].build.as_ref().unwrap();
        assert_eq!(app.args, vec![("KEY".to_owned(), "b".into())]);
        assert_eq!(app.labels, vec![("revision".to_owned(), "r3".into())]);
        assert_eq!(app.secrets["key"], path);
        assert_eq!(app.target.as_deref(), Some("release"));
        assert!(app.pull && app.no_cache && app.outbound);
        let db = plan.services["db"].build.as_ref().unwrap();
        assert!(db.secrets.is_empty() && db.args.is_empty() && !db.pull && !db.no_cache);
        Ok(())
    }
    #[test]
    fn slow_services_only_hold_back_their_dependents() {
        let (names, deps) = graph(&[
            ("slow", &[]),
            ("app", &["slow"]),
            ("fast", &[]),
            ("next", &["fast"]),
        ]);
        let log = Mutex::new(vec![]);
        schedule(4, &names, &deps, &|_, _| Ok(()), &|n| {
            if n == "slow" {
                // Finishes only after an unrelated chain has completed.
                let begin = Instant::now();
                while !log.lock().unwrap().contains(&"next".to_string()) {
                    ensure!(begin.elapsed() < Duration::from_secs(5), "blocked");
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            log.lock().unwrap().push(n.to_owned());
            Ok(())
        })
        .unwrap();
        assert_eq!(log.into_inner().unwrap(), ["fast", "next", "slow", "app"]);
    }
    #[test]
    fn failures_cancel_dependents() {
        let (names, deps) = graph(&[("a", &[]), ("b", &["a"]), ("c", &["b"])]);
        let ran = Mutex::new(vec![]);
        let err = schedule(4, &names, &deps, &|_, _| Ok(()), &|n| {
            ran.lock().unwrap().push(n.to_owned());
            anyhow::bail!("broken")
        })
        .unwrap_err();
        assert!(format!("{err:#}").contains("Service a: broken"));
        assert_eq!(ran.into_inner().unwrap(), ["a"]);
    }
    #[test]
    fn older_records_keep_their_layers() {
        let record = json!({"layers":[["db"],["api","web"]]});
        assert!(dependencies(&record, "db").unwrap().is_empty());
        assert_eq!(dependencies(&record, "web").unwrap(), ["db"]);
    }
}
