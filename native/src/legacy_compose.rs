//! Lifecycle operations on already recorded Compose services. Read the stored
//! project labels before deciding whether to allocate a new Core project.
use super::*;
use std::collections::{BTreeMap, BTreeSet};
use yaml_rust2::{Yaml, YamlLoader};

fn dependencies(root: &Yaml, services: &BTreeSet<String>) -> Result<Vec<(String, Vec<String>)>> {
    let mut todo = BTreeMap::new();
    let definitions = root["services"]
        .as_hash()
        .context("Expected Compose services")?;
    for name in services {
        let svc = definitions
            .get(&Yaml::String(name.clone()))
            .context("Project name collides with another Compose file")?;
        let mut deps = vec![];
        let mut health = vec![];
        match &svc["depends_on"] {
            Yaml::Array(a) => {
                for d in a {
                    deps.push(d.as_str().context("Invalid dependency")?.to_owned())
                }
            }
            Yaml::Hash(m) => {
                for (k, c) in m {
                    let d = k.as_str().context("Bad dependency name")?.to_owned();
                    match c["condition"].as_str() {
                        Some("service_healthy") => health.push(d.clone()),
                        Some("service_started") | None => (),
                        _ => anyhow::bail!("Unsupported dependency condition"),
                    }
                    deps.push(d);
                }
            }
            Yaml::BadValue | Yaml::Null => (),
            _ => anyhow::bail!("Invalid dependencies"),
        }
        todo.insert(name.clone(), (deps, health));
    }
    let mut order = vec![];
    let mut ready = BTreeSet::new();
    while !todo.is_empty() {
        let name = todo
            .iter()
            .find(|(_, v)| v.0.iter().all(|d| ready.contains(d)))
            .map(|(n, _)| n.clone())
            .context("Cyclic or missing recorded dependency")?;
        let (_, health) = todo.remove(&name).unwrap();
        ready.insert(name.clone());
        order.push((name, health));
    }
    Ok(order)
}
// Some older records have no working_dir label. A file selected by a GUI
// must describe the entire stored set before we can infer the target.
fn same_services(root: &Yaml, groups: &BTreeMap<String, Vec<&Value>>) -> bool {
    let Some(defs) = root["services"].as_hash() else {
        return false;
    };
    defs.len() == groups.len()
        && groups.iter().all(|(key, rows)| {
            let Some(def) = defs.get(&Yaml::String(key.clone())) else {
                return false;
            };
            let Some(image) = def["image"].as_str() else {
                return false;
            };
            let full = core::image::qualified(image);
            rows.iter().all(|r| {
                r["Image"]
                    .as_str()
                    .is_some_and(|v| core::image::qualified(v) == full)
                    && def["container_name"]
                        .as_str()
                        .is_none_or(|v| r["Names"] == v)
            })
        })
}
pub async fn existing(args: &[String]) -> Result<bool> {
    let (file, explicit, i) = core::compose::source(args)?;
    let raw = fs::read_to_string(&file)?;
    let docs = YamlLoader::load_from_str(&raw)?;
    ensure!(docs.len() == 1, "Expected one Compose document");
    let root = &docs[0];
    if root["x-hatch"].as_str() == Some("core") {
        return Ok(false);
    }
    let dir = file.parent().context("Missing project directory")?;
    let fallback = dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let project = explicit.or(root["name"].as_str()).unwrap_or(&fallback);
    if project.is_empty() {
        return Ok(false);
    }
    let items = service::catalog::rows(connect().await?).await?;
    let mut groups: BTreeMap<String, Vec<&Value>> = BTreeMap::new();
    let mut inferred = false;
    for row in items.iter().filter(|v| v["Project"] == project) {
        let folder = row["Folder"].as_str().unwrap_or_default();
        inferred |= folder.is_empty() && explicit.is_none();
        ensure!(
            folder.is_empty() || Path::new(folder) == dir,
            "Stored Compose project belongs to another directory"
        );
        groups
            .entry(
                row["Service"]
                    .as_str()
                    .context("Missing service")?
                    .to_owned(),
            )
            .or_default()
            .push(row);
    }
    if groups.is_empty() {
        return Ok(false);
    }
    let op = args.get(i).context("Expected Compose operation")?.as_str();
    ensure!(
        !inferred || (op != "down" && same_services(root, &groups)),
        "Specify -p for removal or a mismatched project without a stored working directory"
    );
    let flags = &args[i + 1..];
    ensure!(
        match op {
            "up" => flags == ["-d"] || flags == ["--detach"],
            "start" | "stop" | "restart" | "ps" | "logs" | "down" => flags.is_empty(),
            _ => false,
        },
        "Existing project supports up -d, start, stop, restart, ps, logs or down"
    );
    let mut order = dependencies(root, &groups.keys().cloned().collect())?;
    if matches!(op, "stop" | "down" | "restart") {
        order.reverse();
        for (name, _) in &order {
            for row in &groups[name] {
                let id = row["ID"].as_str().context("Invalid ID")?;
                if op == "down" {
                    remove(id, row, true).await?
                } else if matches!(row["State"].as_str(), Some("running" | "paused")) {
                    fast::stop(id, false).await?;
                }
            }
        }
        if op != "restart" {
            return Ok(true);
        }
        order.reverse();
    }
    if op == "up" {
        eprintln!(
            "Reusing stored container specifications for {project}. No image or configuration changes are applied."
        );
    }
    for (name, checks) in order {
        if !matches!(op, "logs" | "ps") {
            for dep in checks {
                for row in &groups[&dep] {
                    let start = std::time::Instant::now();
                    let id = row["ID"].as_str().context("Invalid ID")?;
                    while let Err(e) = health(id, row).await {
                        if start.elapsed() >= Duration::from_secs(60) {
                            return Err(e);
                        }
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                }
            }
        }
        for row in &groups[&name] {
            let id = row["ID"].as_str().context("Invalid ID")?;
            match op {
                "ps" => println!("{row}"),
                "logs" => check(legacy_command().args(["logs", id]))?,
                _ if op == "restart"
                    || !matches!(row["State"].as_str(), Some("running" | "paused")) =>
                {
                    ensure!(
                        fast::start(connect().await?, id, None).await?,
                        "Could not start {name}"
                    );
                }
                _ => (),
            }
        }
    }
    Ok(true)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn implicit_file_matches_all_images() {
        let row = json!({"Image":"docker.io/library/busybox:1.37","Names":"example"});
        let g = BTreeMap::from([("web".into(), vec![&row])]);
        for (spec, expected) in [
            ("web: {image: 'busybox:1.37'}", true),
            ("web: {image: 'busybox:1.36'}", false),
            ("web: {image: 'busybox:1.37', container_name: other}", false),
            ("web: {image: 'busybox:1.37'}, db: {}", false),
        ] {
            let docs = YamlLoader::load_from_str(&format!("services: {{{spec}}}")).unwrap();
            assert_eq!(same_services(&docs[0], &g), expected);
        }
    }
    #[test]
    fn ordered() {
        let names = BTreeSet::from(["api".into(), "db".into()]);
        let raw = "services: {api: {depends_on: {db: {condition: service_healthy}}}, db: {}}";
        let plan = dependencies(&YamlLoader::load_from_str(raw).unwrap()[0], &names).unwrap();
        assert_eq!(plan[0].0, "db");
        assert_eq!(plan[1].1, ["db"]);
        assert!(
            dependencies(
                &YamlLoader::load_from_str("services: {api: {}}").unwrap()[0],
                &names
            )
            .is_err()
        );
    }
}
