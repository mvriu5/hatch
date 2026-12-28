//! Docker-format image, network and volume routes over Core's own catalog.
use super::*;

#[path = "core_api_archive.rs"]
mod archive;
pub(super) use archive::load;

fn validate_tag(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name.len() <= 512
            && name.as_bytes()[0].is_ascii_alphanumeric()
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-:/".contains(&b))
            && !name.split('/').any(|p| matches!(p, "" | "." | ".."))
            && !name.ends_with(':'),
        "Invalid tag"
    );
    Ok(())
}

/// Duplicate the catalog record rather than moving the source tag. The layer
/// collector already accounts for every live record, including aliases.
pub(super) fn tag(from: &str, to: &str) -> Result<()> {
    validate_tag(to)?;
    let _hold = layers::hold()?;
    let guard = catalog_read()?;
    let (src, mut record) = find_image(from)?.context("Unknown source image")?;
    if let Some((existing, other)) = find_image(to)? {
        ensure!(
            existing == src
                || (other["info"][0]["Id"].is_string()
                    && other["info"][0]["Id"] == record["info"][0]["Id"]),
            "Destination already tagged"
        );
        return Ok(());
    }
    let source = image::Snapshot::open(src.clone())?;
    drop(guard);
    let stage = Stage::new(IMAGES)?;
    if let Some(names) = layers::of(&src)? {
        write(&stage.0.join("layers"), &json!(names))?;
        if src.join("migrated-oci").try_exists()? {
            write(
                &stage.0.join("migrated-oci"),
                &read(&src.join("migrated-oci"))?,
            )?;
        }
    } else {
        let root = src.join("rootfs");
        ensure!(
            fs::symlink_metadata(&root)?.is_dir(),
            "Missing root filesystem"
        );
        check(
            Command::new("/usr/bin/cp")
                .args(["-a", "--reflink=auto", "--"])
                .arg(root)
                .arg(stage.0.join("rootfs")),
        )?;
    }
    write(&stage.0.join("spec"), &read(&src.join("spec"))?)?;
    record["ref"] = json!(to);
    if let Some((_, hash)) = record["info"][0]["RepoDigests"][0]
        .as_str()
        .and_then(|s| s.rsplit_once('@'))
    {
        record["info"][0]["RepoDigests"][0] = json!(format!("{to}@{hash}"));
    }
    write(&stage.0.join("image"), &record)?;
    let _guard = catalog()?;
    let current = find_image(from)?.context("Source image disappeared")?;
    source.validate_path(&current.0)?;
    ensure!(find_image(to)?.is_none(), "Destination already tagged");
    stage.commit(IMAGES, &random_id()?)
}

fn config_blob(data: &Value) -> Option<Value> {
    let hash = data["info"][0]["Id"]
        .as_str()?
        .strip_prefix("sha256:")
        .filter(|s| identity::full_id(s))?;
    let path = cache::dir().join("layers/sha256").join(hash);
    if fs::metadata(&path).ok()?.len() > 16 * 1024 * 1024 {
        return None;
    }
    read(&path).ok()
}

fn history(data: &Value) -> Result<Value> {
    let config = config_blob(data).context("Image configuration no longer cached")?;
    let Some(steps) = config["history"].as_array() else {
        // The OCI history field is optional; never invent a command.
        return Ok(json!([]));
    };
    let mut rows = vec![];
    for (i, step) in steps.iter().rev().enumerate() {
        let mut row = json!({"Id":"<missing>","CreatedBy":step["created_by"].as_str().unwrap_or(""),"Comment":step["comment"].as_str().unwrap_or(""),"Tags":[]});
        if i == 0 {
            row["Id"] = data["info"][0]["Id"].clone();
            if let Some(name) = data["ref"].as_str() {
                row["Tags"] = json!([name]);
            }
        }
        rows.push(row)
    }
    Ok(Value::Array(rows))
}

// Only API-created resources carrying the requested labels are eligible.
// Re-check references under the same catalog lock as the final rename.
fn prune(kind: &str, mut q: Query<'_>, events: &Events) -> Result<Reply> {
    let f = filters(&mut q, &["label"])?;
    checked(&q)?;
    ensure!(
        f.contains_key("label"),
        "Prune requires a positive label filter"
    );
    let _guard = catalog()?;
    let containers = entries(BASE, "meta")?;
    let mut removed = vec![];
    for name in resources::names(kind)? {
        let dir = resource_dir(kind, &name)?;
        if !dir.join("labels.json").is_file() {
            continue;
        }
        let item = describe(kind, &name, &containers)?;
        if !matches(&item, &f) {
            continue;
        }
        if kind == "volume" {
            if item["Links"] != "0" || fs::read_dir(dir.join("data"))?.next().is_some() {
                continue;
            }
        } else if item["Containers"].as_object().is_none_or(|x| !x.is_empty())
            || Path::new("/run/netns")
                .join(item["Id"].as_str().context("Missing network ID")?)
                .try_exists()?
        {
            continue;
        }
        let stage = Stage::new(
            dir.parent()
                .and_then(Path::to_str)
                .context("Invalid path")?,
        )?;
        fs::rename(&dir, stage.0.join("removed"))?;
        events.add(&format!("{kind}-remove"), &name);
        removed.push(name);
    }
    Ok(reply(
        200,
        if kind == "volume" {
            json!({"VolumesDeleted":removed,"SpaceReclaimed":0})
        } else {
            json!({"NetworksDeleted":removed})
        },
    ))
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Values {
    List(Vec<String>),
    Map(BTreeMap<String, bool>),
}
type Filters = BTreeMap<String, Vec<String>>;
fn filters(q: &mut Query<'_>, allowed: &[&str]) -> Result<Filters> {
    let input: BTreeMap<String, Values> =
        serde_json::from_str(q.remove("filters").unwrap_or("{}"))?;
    let mut out = Filters::new();
    for (key, values) in input {
        ensure!(allowed.contains(&key.as_str()), "Unsupported filter {key}");
        let values = match values {
            Values::List(v) => v,
            Values::Map(m) => m.into_iter().filter(|(_, v)| *v).map(|(k, _)| k).collect(),
        };
        if !values.is_empty() {
            out.insert(key, values);
        }
    }
    Ok(out)
}

fn reference(name: &str, pattern: &str) -> bool {
    let mut parts = pattern.split('*');
    let Some(tail) = name.strip_prefix(parts.next().unwrap_or("")) else {
        return false;
    };
    let mut rest = tail;
    let mut parts = parts.peekable();
    if parts.peek().is_none() {
        return rest.is_empty() || rest.starts_with(':');
    }
    while let Some(part) = parts.next() {
        if parts.peek().is_none() {
            return rest.ends_with(part);
        }
        let Some((_, next)) = rest.split_once(part) else {
            return false;
        };
        rest = next;
    }
    true
}
fn matches(item: &Value, f: &Filters) -> bool {
    f.iter().all(|(key, vs)| {
        if key == "label" {
            return vs.iter().all(|v| match v.split_once('=') {
                Some((k, x)) => item["Labels"][k] == x,
                None => item["Labels"].get(v).is_some(),
            });
        }
        vs.iter().any(|v| match key.as_str() {
            "reference" => item["RepoTags"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|name| name.as_str().is_some_and(|s| reference(s, v))),
            "name" => item["Name"].as_str().is_some_and(|s| s.contains(v)),
            "id" => item["Id"].as_str().is_some_and(|s| s.starts_with(v)),
            "driver" => item["Driver"] == *v,
            "scope" => item["Scope"] == *v,
            "type" => v == "custom",
            "dangling" => {
                let unused =
                    item["RepoTags"].as_array().is_some_and(Vec::is_empty) || item["Links"] == "0";
                matches!(
                    (v.as_str(), unused),
                    ("true" | "1", true) | ("false" | "0", false)
                )
            }
            _ => false,
        })
    })
}
fn platform(q: &mut Query<'_>) -> Result<()> {
    if let Some(p) = q.remove("platform") {
        ensure!(
            matches!(p, "" | "linux/amd64" | "linux/amd64/v1"),
            "Expected linux/amd64"
        )
    }
    Ok(())
}

fn image_info(dir: &Path, data: &Value, inspect: bool) -> Result<Value> {
    let info = &data["info"][0];
    let tags = data["ref"].as_str().into_iter().collect::<Vec<_>>();
    let mut out = json!({"Id":info["Id"],"RepoTags":tags,"RepoDigests":info["RepoDigests"]});
    if inspect {
        if let Some(config) = config_blob(data) {
            out["RootFS"] = json!({"Type":"layers","Layers":config["rootfs"]["diff_ids"]});
            out["Author"] = config["author"].clone();
            out["Created"] = config["created"].clone();
        }
        out["Architecture"] = info["Architecture"].clone();
        out["Os"] = info["Os"].clone();
        out["Config"] = info["Config"].clone();
    } else {
        out["Labels"] = info["Config"]["Labels"].clone();
        out["Created"] = json!(fs::metadata(dir.join("image"))?.mtime());
    }
    if let Some(hash) = data["manifest"].as_str().filter(|h| identity::full_id(h))
        && let Ok(manifest) = read(&Path::new(ROOT).join("cache/layers/sha256").join(hash))
        && let Some(layers) = manifest["layers"].as_array()
        && let Some(n) = layers
            .iter()
            .try_fold(0u64, |total, l| total.checked_add(l["size"].as_u64()?))
    {
        out["Size"] = json!(n);
    }
    Ok(out)
}
// Older imported images can lack their compressed manifest. Measure each
// immutable layer once per request, including shared bases, in batches.
fn fill_sizes(items: &mut [Value], dirs: &[PathBuf], shared: bool) -> Result<()> {
    let mut refs = BTreeMap::<PathBuf, usize>::new();
    if shared {
        for dir in super::super::dirs(IMAGES)? {
            for id in layers::of(&dir)?.into_iter().flatten() {
                *refs.entry(Path::new(layers::LAYERS).join(id)).or_default() += 1;
            }
        }
    }
    let mut groups = vec![];
    let mut sizes = BTreeMap::<PathBuf, u64>::new();
    for (item, dir) in items.iter().zip(dirs) {
        let paths = if !shared && !item["Size"].is_null() {
            vec![]
        } else if let Some(names) = layers::of(dir)? {
            names
                .into_iter()
                .map(|name| Path::new(layers::LAYERS).join(name))
                .collect()
        } else {
            vec![dir.join("rootfs")]
        };
        for p in &paths {
            sizes.insert(p.clone(), 0);
        }
        groups.push(paths);
    }
    let paths: Vec<_> = sizes.keys().cloned().collect();
    for batch in paths.chunks(128) {
        let result = Command::new("/usr/bin/du")
            .args(["-sx", "--block-size=1", "--"])
            .args(batch)
            .output()?;
        for line in String::from_utf8_lossy(&result.stdout).lines() {
            if let Some((count, dir)) = line.split_once('\t')
                && let Some(size) = sizes.get_mut(Path::new(dir))
            {
                *size = count.parse()?;
            }
        }
    }
    for (item, group) in items.iter_mut().zip(groups) {
        if shared {
            item["SharedSize"] = json!(
                group
                    .iter()
                    .filter(|path| refs.get(*path).is_some_and(|n| *n > 1))
                    .map(|path| sizes[path])
                    .sum::<u64>()
            );
        }
        if !group.is_empty() {
            item["Size"] = json!(group.iter().map(|p| sizes[p]).sum::<u64>());
        }
    }
    Ok(())
}

fn find_image(key: &str) -> Result<Option<(PathBuf, Value)>> {
    let config = registry::Config::load()?;
    let full = config.resolve(key);
    let default_tag = format!("{full}:latest");
    let id = key.strip_prefix("sha256:").unwrap_or(key);
    let mut found = None;
    for (dir, data) in entries(IMAGES, "image")? {
        if data["ref"] == key {
            return Ok(Some((dir, data)));
        }
        let info = &data["info"][0];
        let by_id = (12..=64).contains(&id.len())
            && id.bytes().all(|b| b.is_ascii_hexdigit())
            && info["Id"]
                .as_str()
                .is_some_and(|s| s.trim_start_matches("sha256:").starts_with(id));
        if by_id
            || data["ref"].as_str().is_some_and(|s| {
                let name = config.resolve(s);
                name == full
                    || name == default_tag
                    || full.strip_suffix(":latest") == Some(name.as_str())
            })
            || info["RepoDigests"]
                .as_array()
                .is_some_and(|arr| arr.iter().any(|s| s == key))
        {
            if let Some((_, previous)) = &found {
                let previous: &Value = previous;
                ensure!(
                    by_id && previous["info"][0]["Id"] == info["Id"],
                    "Ambiguous image reference"
                );
                continue;
            }
            found = Some((dir, data));
        }
    }
    Ok(found)
}
fn image_tag(name: &str, q: &mut Query<'_>) -> Result<String> {
    let tag = q.remove("tag").unwrap_or("");
    ensure!(
        !name.is_empty() && name.len() <= 512 && tag.len() <= 128 && !name.starts_with('-'),
        "Invalid reference"
    );
    let name = if tag.is_empty() {
        name.to_owned()
    } else if tag.starts_with("sha256:") {
        format!("{name}@{tag}")
    } else {
        format!("{name}:{tag}")
    };
    ensure!(
        name.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-/:@".contains(&b)),
        "Invalid image name"
    );
    Ok(name)
}

fn images(method: &str, path: &[&str], mut q: Query<'_>, events: &Events) -> Result<Reply> {
    match (method, path) {
        ("GET", ["get"]) => {
            platform(&mut q)?;
            let key = q.remove("names").context("Specify one image name")?;
            checked(&q)?;
            archive::save(key)
        }
        ("GET", [parts @ .., "get"]) if !parts.is_empty() => {
            platform(&mut q)?;
            checked(&q)?;
            archive::save(&parts.join("/"))
        }
        ("GET", [parts @ .., "history"]) if !parts.is_empty() => {
            platform(&mut q)?;
            checked(&q)?;
            let Some((_, record)) = find_image(&parts.join("/"))? else {
                return Ok(error(404, "No such image"));
            };
            Ok(reply(200, history(&record)?))
        }
        ("POST", [parts @ .., "tag"]) if !parts.is_empty() => {
            let repo = q.remove("repo").context("Missing repo")?;
            let target = if q.contains_key("tag") {
                image_tag(repo, &mut q)?
            } else {
                format!("{repo}:latest")
            };
            checked(&q)?;
            tag(&parts.join("/"), &target)?;
            events.add("tag", &target);
            Ok(reply(201, Value::Null))
        }
        ("GET", ["json"]) => {
            let _ = flag(&mut q, "all", false)?;
            let _ = flag(&mut q, "digests", false)?;

            let shared = flag(&mut q, "shared-size", false)?;
            let _ = flag(&mut q, "manifests", false)?;
            let f = filters(&mut q, &["reference", "label", "dangling"])?;
            checked(&q)?;
            let mut items = vec![];
            let mut dirs = vec![];
            for (dir, data) in entries(IMAGES, "image")? {
                let item = image_info(&dir, &data, false)?;
                if matches(&item, &f) {
                    dirs.push(dir);
                    items.push(item)
                }
            }
            fill_sizes(&mut items, &dirs, shared)?;
            Ok(reply(200, Value::Array(items)))
        }
        ("GET", [parts @ .., "json"]) if !parts.is_empty() => {
            platform(&mut q)?;
            ensure!(
                !flag(&mut q, "manifests", false)?,
                "Manifest listing unsupported"
            );
            checked(&q)?;
            let Some((dir, data)) = find_image(&parts.join("/"))? else {
                return Ok(error(404, "No such image"));
            };
            let mut item = image_info(&dir, &data, true)?;
            fill_sizes(std::slice::from_mut(&mut item), &[dir], false)?;
            Ok(reply(200, item))
        }
        ("POST", ["create"]) => {
            platform(&mut q)?;
            let name = image_tag(q.remove("fromImage").context("Use fromImage")?, &mut q)?;
            checked(&q)?;
            if image::find(&name).is_ok() {
                return Ok(error(409, "Already imported. Use a fresh tag"));
            }
            image::pull(&name)?;
            events.add("pull", &name);
            Ok(reply(200, json!({"status":format!("Pulled {name}")})))
        }
        ("POST", [parts @ .., "push"]) if !parts.is_empty() => {
            platform(&mut q)?;
            let name = image_tag(&parts.join("/"), &mut q)?;
            checked(&q)?;
            image::push(&name)?;
            events.add("push", &name);
            Ok(reply(200, json!({"status":format!("Pushed {name}")})))
        }
        ("DELETE", parts) if !parts.is_empty() => {
            let _ = flag(&mut q, "force", false)?;
            let _ = flag(&mut q, "noprune", false)?;
            checked(&q)?;
            let key = parts.join("/");
            let Some((_, data)) = find_image(&key)? else {
                return Ok(error(404, "No such image"));
            };
            let Some(name) = data["ref"].as_str() else {
                return Ok(error(409, "Image already untagged"));
            };
            // Never delete by a stale ID resolved before reacquiring the Core lock.
            let config = registry::Config::load()?;
            ensure!(
                config.resolve(name) == config.resolve(&key),
                "Remove by repository and tag"
            );
            image::untag(&key)?;
            events.add("untag", name);
            Ok(reply(200, json!([{"Untagged":name}])))
        }
        _ => Ok(error(404, "Unsupported image operation")),
    }
}

fn resource_dir(kind: &str, name: &str) -> Result<PathBuf> {
    ensure!(identity::routable_name(name), "Invalid Core resource name");
    Ok(Path::new(ROOT).join(format!("{kind}s")).join(name))
}
fn describe(kind: &str, name: &str, containers: &[(PathBuf, Value)]) -> Result<Value> {
    let path = resource_dir(kind, name)?;
    let labels = if path.join("labels.json").try_exists()? {
        read(&path.join("labels.json"))?
    } else {
        json!({})
    };
    let mut item = json!({"Name":name,"Labels":labels,"Scope":"local","Options":{}});
    if kind == "network" {
        let id = fs::read_to_string(path.join("id"))?;
        ensure!(identity::full_id(&id), "Invalid network identity");
        item["Id"] = json!(format!("hatch-{id}"));
        item["Driver"] = json!(if path.join("bridge").exists() {
            "bridge"
        } else {
            "hatch-loopback"
        });
        item["Internal"] = json!(!path.join("egress").exists());
        item["EnableIPv6"] = json!(path.join("ipv6").exists());
        item["EnableIPv4"] = json!(true);
        if path.join("bridge").exists() {
            let subnet = resources::bridge::subnet(&path)?;
            let mut pools = vec![json!({"Subnet":format!("10.89.{subnet}.0/24")})];
            if item["EnableIPv6"] == true {
                pools.push(json!({"Subnet":format!("{}/64",resources::bridge::ula(subnet,0))}))
            }
            item["IPAM"] = json!({"Driver":"default","Config":pools});
        }
        item["Containers"] = json!({});
        for (_, meta) in containers.iter().filter(|(_, m)| resources::uses(m, name)) {
            let id = meta["id"].as_str().context("Invalid endpoint")?;
            item["Containers"][id] = json!({"Name":meta["name"]});
            if meta["NetworkMode"] == name {
                item["Containers"][id]["IPv4Address"] = meta["IPAddress"].clone();
            }
        }
    } else {
        item["Driver"] = json!("local");
        item["Mountpoint"] = json!(path.join("data"));
        item["Links"] = json!(
            containers
                .iter()
                .filter(|(_, m)| resources::mounts(m).iter().any(|v| v["Name"] == name))
                .count()
                .to_string()
        );
    }
    Ok(item)
}
fn resolve_resource(kind: &str, key: &str) -> Result<Option<String>> {
    let mut found = None;
    for name in resources::names(kind)? {
        if name == key {
            return Ok(Some(name));
        }
        if kind == "network" && key.len() >= 12 {
            let id = fs::read_to_string(resource_dir(kind, &name)?.join("id"))?;
            if format!("hatch-{id}").starts_with(key) {
                ensure!(found.is_none(), "Ambiguous network");
                found = Some(name);
            }
        }
    }
    Ok(found)
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "PascalCase", deny_unknown_fields)]
struct Create {
    name: Option<String>,
    driver: Option<String>,
    labels: Option<BTreeMap<String, String>>,
    driver_opts: Option<BTreeMap<String, String>>,
    options: Option<BTreeMap<String, String>>,
    scope: Option<String>,
    #[serde(rename = "IPAM")]
    ipam: Option<Ipam>,
    #[serde(rename = "EnableIPv6")]
    ipv6: Option<bool>,
    #[serde(rename = "EnableIPv4")]
    ipv4: Option<bool>,
    internal: bool,
    attachable: bool,
    check_duplicate: bool,
    ingress: bool,
    config_only: bool,
    config_from: Option<Value>,
}
fn empty(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::String(s) => s.is_empty(),
        Value::Object(m) => m.values().all(empty),
        Value::Array(a) => a.is_empty(),
        _ => false,
    }
}
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase", deny_unknown_fields)]
struct Ipam {
    driver: Option<String>,
    options: Option<BTreeMap<String, String>>,
    config: Option<Vec<Pool>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase", deny_unknown_fields)]
struct Pool {
    subnet: String,
    gateway: Option<String>,
}
impl Ipam {
    fn subnet(&self) -> Result<Option<u8>> {
        let pools = self.config.as_deref().unwrap_or_default();
        match pools {
            [] => Ok(None),
            [p] if p.gateway.as_deref().is_none_or(str::is_empty) => {
                let subnet = p
                    .subnet
                    .strip_prefix("10.89.")
                    .and_then(|s| s.strip_suffix(".0/24"))
                    .and_then(|n| n.parse::<u8>().ok())
                    .context("Use 10.89.N.0/24")?;
                Ok(Some(subnet))
            }
            _ => anyhow::bail!("Use a single Core subnet without an explicit gateway"),
        }
    }
    fn supported(&self) -> bool {
        matches!(self.driver.as_deref(), None | Some("" | "default"))
            && self.options.as_ref().is_none_or(BTreeMap::is_empty)
            && self.subnet().is_ok()
    }
}

impl Create {
    fn validate(&self, kind: &str) -> Result<()> {
        ensure!(
            !self.ingress
                && !self.config_only
                && !self.attachable
                && self.config_from.as_ref().is_none_or(empty)
                && self.ipam.as_ref().is_none_or(Ipam::supported)
                && self.driver_opts.as_ref().is_none_or(BTreeMap::is_empty)
                && self.options.as_ref().is_none_or(BTreeMap::is_empty)
                && matches!(self.scope.as_deref(), None | Some("" | "local")),
            "Unsupported resource configuration"
        );
        let driver = self.driver.as_deref().unwrap_or("");
        if kind == "network" {
            ensure!(
                matches!(driver, "" | "bridge") && self.ipv4 != Some(false),
                "Use a Core bridge network with IPv4"
            );
        } else {
            ensure!(
                matches!(driver, "" | "local" | "hatch-core")
                    && !self.internal
                    && !self.check_duplicate
                    && self.ipam.is_none()
                    && self.ipv6.is_none()
                    && self.ipv4.is_none(),
                "Use a local volume"
            );
        }
        Ok(())
    }
}

fn create(kind: &str, body: &[u8], events: &Events) -> Result<Reply> {
    let request: Create = serde_json::from_slice(body)?;
    request.validate(kind)?;
    let name = match request.name.filter(|v| !v.is_empty()) {
        Some(n) => n,
        None if kind == "volume" => format!("hatch-{}", random_id()?),
        _ => anyhow::bail!("Missing network name"),
    };
    let dest = resource_dir(kind, &name)?;
    let _guard = catalog()?;
    if dest.try_exists()? {
        if kind == "network" {
            return Ok(error(409, "Network already exists"));
        }
        return Ok(reply(201, describe(kind, &name, &entries(BASE, "meta")?)?));
    }
    // Commit labels and the resource atomically in the same directory layout as the CLI.
    let base = dest.parent().context("Invalid resource path")?;
    mkdir(base)?;
    let stage = Stage::new(base.to_str().context("Invalid resource path")?)?;
    write(
        &stage.0.join("labels.json"),
        &json!(request.labels.unwrap_or_default()),
    )?;
    let result = if kind == "network" {
        let id = random_id()?;
        fs::write(stage.0.join("id"), &id)?;
        fs::write(stage.0.join("bridge"), "1")?;
        if let Some(subnet) = request
            .ipam
            .as_ref()
            .map(Ipam::subnet)
            .transpose()?
            .flatten()
        {
            fs::write(stage.0.join("subnet"), subnet.to_string())?;
        }
        if request.ipv6 == Some(true) {
            fs::write(stage.0.join("ipv6"), "1")?
        }
        json!({"Id":format!("hatch-{id}"),"Warning":if request.internal {""} else {"Hatch bridges default to internal connectivity"}})
    } else {
        fs::create_dir(stage.0.join("data"))?;
        json!({"Name":name,"Mountpoint":dest.join("data"),"Driver":"local","Scope":"local","Labels":read(&stage.0.join("labels.json"))?,"Options":{}})
    };
    fs::rename(&stage.0, dest)?;
    events.add(&format!("{kind}-create"), &name);
    Ok(reply(201, result))
}

pub(super) fn route(
    method: &str,
    path: &[&str],
    mut q: Query<'_>,
    body: &[u8],
    events: &Events,
) -> Result<Reply> {
    let Some((group, rest)) = path.split_first() else {
        return Ok(error(404, "Missing resource"));
    };
    if !body.is_empty() && (method != "POST" || rest != ["create"] || *group == "images") {
        return Ok(error(400, "Unexpected body"));
    }
    let kind = match *group {
        "images" => return images(method, rest, q, events),
        "networks" => "network",
        "volumes" => "volume",
        _ => return Ok(error(404, "Unknown resource")),
    };
    match (method, rest) {
        ("POST", ["prune"]) => prune(kind, q, events),
        ("GET", []) => {
            let allowed = if kind == "network" {
                &["name", "driver", "id", "label", "scope", "type"][..]
            } else {
                &["name", "driver", "label", "dangling"][..]
            };
            let f = filters(&mut q, allowed)?;
            checked(&q)?;
            let mut out = vec![];
            let containers = entries(BASE, "meta")?;
            for name in resources::names(kind)? {
                let item = describe(kind, &name, &containers)?;
                if matches(&item, &f) {
                    out.push(item)
                }
            }
            Ok(reply(
                200,
                if kind == "volume" {
                    json!({"Volumes":out,"Warnings":[]})
                } else {
                    Value::Array(out)
                },
            ))
        }
        ("POST", ["create"]) => {
            checked(&q)?;
            create(kind, body, events)
        }
        ("GET", [key]) => {
            if kind == "network" {
                let _ = flag(&mut q, "verbose", false)?;
                ensure!(
                    matches!(q.remove("scope"), None | Some("" | "local")),
                    "Only local networks are supported"
                );
            }
            checked(&q)?;
            let Some(name) = resolve_resource(kind, key)? else {
                return Ok(error(404, "Resource not found"));
            };
            Ok(reply(200, describe(kind, &name, &entries(BASE, "meta")?)?))
        }
        ("DELETE", [key]) => {
            let force = kind == "volume" && flag(&mut q, "force", false)?;
            checked(&q)?;
            let Some(name) = resolve_resource(kind, key)? else {
                return Ok(if force {
                    reply(204, Value::Null)
                } else {
                    error(404, "Resource not found")
                });
            };
            if let Err(e) = resources::run(kind, &["rm".into(), name.clone()]) {
                return Ok(error(409, &e.to_string()));
            }
            events.add(&format!("{kind}-remove"), &name);
            Ok(reply(204, Value::Null))
        }
        _ => Ok(error(404, "Unsupported resource operation")),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn subnet_validation_and_tag_references() {
        let pool: Ipam =
            serde_json::from_value(json!({"Config":[{"Subnet":"10.89.83.0/24"}]})).unwrap();
        assert_eq!(pool.subnet().unwrap(), Some(83));
        let bad: Ipam =
            serde_json::from_value(json!({"Config":[{"Subnet":"192.168.0.0/16"}]})).unwrap();
        assert!(bad.subnet().is_err());
        assert!(validate_tag("localhost:8080/team/demo:latest").is_ok());
        assert!(validate_tag("registry/../other:name").is_err());
    }
    #[test]
    fn filter_formats_and_multiple_labels() -> Result<()> {
        let mut q = Query::from([(
            "filters",
            r#"{"name":{"match":true,"ignore":false},"label":["team=dev","active"]}"#,
        )]);
        let f = filters(&mut q, &["name", "label"])?;
        assert!(matches(
            &json!({"Name":"match1","Labels":{"team":"dev","active":"yes"}}),
            &f
        ));
        assert!(!matches(
            &json!({"Name":"match1","Labels":{"team":"dev"}}),
            &f
        ));
        Ok(())
    }
    #[test]
    fn reference_tags_and_paths() {
        assert!(reference("local/user/app:dev", "local/*/app:*"));
        assert!(reference("redis:latest", "redis"));
        assert!(!reference("redis-x", "redis"));
        assert!(resource_dir("network", "../../outside").is_err());
    }
    #[test]
    fn reject_mount_options_and_unsupported_network_types() {
        let v: Create = serde_json::from_value(json!({"DriverOpts":{"device":"/host"}})).unwrap();
        assert!(v.validate("volume").is_err());
        let n: Create = serde_json::from_value(json!({"Driver":"overlay"})).unwrap();
        assert!(n.validate("network").is_err());
        let default: Create =
            serde_json::from_value(json!({"IPAM":{"Driver":"default","Options":{},"Config":[]}}))
                .unwrap();
        assert!(default.validate("network").is_ok());
    }
}
