//! Dockerfile and Hatchfile builds with the local OCI runtime.
#[path = "core_build_native.rs"]
pub(super) mod native;
#[path = "core_build_network.rs"]
mod network;
use super::*;
use std::collections::BTreeMap;
pub(crate) fn parse_secret(raw: &str) -> Result<(String, PathBuf)> {
    let (mut id, mut src) = (None, None);
    for field in raw.split(',') {
        match field.split_once('=') {
            Some(("type", "file")) => {}
            Some(("id", v)) if id.is_none() => id = Some(v),
            Some(("src" | "source", v)) if src.is_none() => src = Some(v),
            _ => anyhow::bail!("Use --secret id=NAME,src=FILE"),
        }
    }
    let id = id.context("Secret ID required")?;
    ensure!(
        !id.is_empty()
            && id.len() <= 128
            && !matches!(id, "." | "..")
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)),
        "Invalid secret ID"
    );
    let file = compose::path_arg(src.unwrap_or(id))?
        .canonicalize()
        .context("Secret source unavailable")?;
    ensure!(file.is_file(), "Expected a regular secret file");
    Ok((id.into(), file))
}

pub struct Recipe {
    pub no_cache: bool,
    pub secrets: BTreeMap<String, PathBuf>,
    pub pull: bool,
    pub outbound: bool,
    pub labels: Vec<(String, String)>,
    pub context: PathBuf,
    /// Relative to the context.
    pub dockerfile: Option<String>,
    pub args: Vec<(String, String)>,
    pub target: Option<String>,
}
impl Recipe {
    pub fn parse(args: &[String]) -> Result<(String, Self)> {
        let mut tag = None;
        let mut recipe = Self {
            no_cache: false,
            secrets: BTreeMap::new(),
            pull: false,
            outbound: false,
            labels: vec![],
            context: PathBuf::new(),
            dockerfile: None,
            args: vec![],
            target: None,
        };
        let mut words = Vec::new();
        let mut options = true;
        for word in args {
            if word == "--" {
                options = false
            }
            if options
                && word.starts_with("--")
                && let Some((flag, val)) = word.split_once('=')
            {
                words.extend([flag.to_string(), val.to_string()]);
            } else {
                words.push(word.clone());
            }
        }
        let mut it = words.iter().peekable();
        while it.peek().is_some_and(|a| a.starts_with('-')) {
            let flag = it.next().unwrap();
            if flag == "--" {
                break;
            }
            if flag == "--pull" {
                recipe.pull = true;
                continue;
            }
            if flag == "--no-cache" {
                recipe.no_cache = true;
                continue;
            }
            let value = it
                .next()
                .with_context(|| format!("Missing value for {flag}"))?;
            match flag.as_str() {
                "-t" | "--tag" => tag = Some(value.clone()),
                "-f" | "--file" => recipe.dockerfile = Some(value.clone()),
                "--builder" => ensure!(
                    matches!(value.as_str(), "native" | "auto"),
                    "Hatch builds natively. Use --builder native or omit the option"
                ),
                "--network" => {
                    recipe.outbound = match value.as_str() {
                        "none" => false,
                        "outbound" => true,
                        _ => anyhow::bail!("Use --network none or outbound"),
                    }
                }
                "--secret" => {
                    let (id, path) = parse_secret(value)?;
                    ensure!(
                        recipe.secrets.insert(id, path).is_none(),
                        "Duplicate secret ID"
                    );
                }
                "--label" => {
                    let (k, v) = value.split_once('=').unwrap_or((value, ""));
                    ensure!(!k.is_empty(), "Missing label name");
                    recipe.labels.push((k.into(), v.into()));
                }
                "--platform" => ensure!(value == "linux/amd64", "Only linux/amd64 is supported"),
                "--target" => recipe.target = Some(value.clone()),
                "--build-arg" => {
                    let (k, v) = value.split_once('=').context("Use --build-arg KEY=value")?;
                    recipe.args.push((k.into(), v.into()));
                }
                _ => anyhow::bail!("Unsupported build option {flag}"),
            }
        }
        recipe.context = compose::path_arg(it.next().context("Expected a build directory")?)?;
        ensure!(it.next().is_none(), "Expected one build directory");
        Ok((tag.context("Use build -t TAG DIRECTORY")?, recipe))
    }
}
type Bases = BTreeMap<String, image::Snapshot>;

struct CacheInputs {
    key: String,
    seed: String,
    scan: compose::context::Scan,
}

struct StepCache {
    inputs: CacheInputs,
    pending: PathBuf,
    hits: std::sync::atomic::AtomicUsize,
    misses: std::sync::atomic::AtomicUsize,
}

#[derive(Default, serde::Serialize)]
pub(crate) struct Metrics {
    tag_hit: bool,
    step_hits: usize,
    step_misses: usize,
    bypass: bool,
}

impl Metrics {
    fn report(self) -> Self {
        eprintln!("Build cache {}", json!(self));
        self
    }
}

/// Build and move the tag. An unchanged result keeps the current image.
pub fn build(image: &str, recipe: &Recipe) -> Result<Metrics> {
    ensure!(
        !image.is_empty()
            && !image.starts_with('-')
            && image
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-:/".contains(&b)),
        "Invalid target tag"
    );
    let context = recipe.context.canonicalize()?;
    let file = context
        .join(recipe.dockerfile.as_deref().unwrap_or_else(|| {
            if !context.join("Dockerfile").exists() && context.join("Hatchfile").is_file() {
                "Hatchfile"
            } else {
                "Dockerfile"
            }
        }))
        .canonicalize()
        .context("Expected a local Dockerfile")?;
    ensure!(file.is_file(), "Expected a local Dockerfile");
    if !recipe.secrets.is_empty() {
        compose::context::Ignore::load(recipe)?;
    }
    let _lease = cache::build_lease()?;
    mkdir(Path::new(ROOT))?;
    mkdir(Path::new(LIVE))?;
    let tmp = Stage::new(ROOT)?;
    let layout = tmp.0.join("layout");
    let plan = native::plan(&file, recipe)?;
    plan.ensure_bases(recipe.pull)?;
    // Only selected local dependencies participate. Never delay a container
    // start or scan unrelated tags to upgrade an old store.
    for base in plan.bases() {
        let started = Instant::now();
        match migrate_image::automatic(base) {
            Ok(true) => eprintln!(
                "Migrated {base} to OCI layers in {:.3} ms",
                started.elapsed().as_secs_f64() * 1000.0
            ),
            Ok(false) => {}
            Err(err) => eprintln!("Keeping existing image {base} for this build: {err:#}"),
        }
    }
    let guard = catalog_read()?;
    let bases = plan
        .bases()
        .into_iter()
        .map(|name| Ok((name.to_owned(), image::Snapshot::capture(name)?)))
        .collect::<Result<Bases>>()?;
    drop(guard);
    let validate = || {
        for (name, snapshot) in &bases {
            snapshot.validate(name)?;
        }
        Ok(())
    };
    let inputs = plan.cache_inputs(recipe, &tmp.0, &bases).ok().flatten();
    let enabled = !recipe.no_cache && !recipe.pull && inputs.is_some();
    if enabled && let Some(input) = &inputs {
        let _guard = catalog_read()?;
        validate()?;
        if cached(image, &input.key).unwrap_or(false) {
            println!("{image} is up to date (native cache)");
            return Ok(Metrics {
                tag_hit: true,
                ..Default::default()
            }
            .report());
        }
    }
    let cache = inputs.map(|inputs| StepCache {
        inputs,
        pending: tmp.0.join("checkpoints"),
        hits: Default::default(),
        misses: Default::default(),
    });
    let active = cache.as_ref().filter(|_| enabled);
    native::execute_cached(&plan, recipe, &tmp.0, &layout, &bases, active)?;
    if let Some(cache) = &cache {
        let after = plan.cache_inputs(recipe, &tmp.0, &bases)?;
        ensure!(
            after.is_some_and(|v| v.key == cache.inputs.key),
            "The build context changed during the build. Retry the build"
        );
    }
    publish(image, &layout, &validate)?;
    // Keep the original OCI blobs available for push. The tag remains usable
    // even if the optional download cache cannot retain the exported blobs.
    if let Err(e) = remember(&layout) {
        eprintln!("Build complete, cannot cache output for push: {e:#}");
    } else if let Some(cache) = &cache
        && let Err(e) = record(image, &cache.inputs.key, &layout)
    {
        eprintln!("Build complete, could not save native cache key: {e:#}");
    }
    let mut metrics = Metrics {
        bypass: !enabled,
        ..Default::default()
    };
    if let Some(cache) = active {
        use std::sync::atomic::Ordering::Relaxed;
        metrics.step_hits = cache.hits.load(Relaxed);
        metrics.step_misses = cache.misses.load(Relaxed);
        if let Err(e) = cache::publish_steps(&cache.pending) {
            eprintln!("Build complete, cannot retain checkpoints: {e:#}");
        }
    }
    drop(_lease);
    if metrics.step_misses > 0
        && let Err(e) = cache::trim_steps()
    {
        eprintln!("Checkpoint cleanup deferred: {e:#}");
    }
    Ok(metrics.report())
}

fn record(tag: &str, key: &str, layout: &Path) -> Result<()> {
    let index = read(&layout.join("index.json"))?;
    let hash = image::digest(&index["manifests"][0])?;
    let _guard = catalog()?;
    let path = image::find(tag)?;
    let data = read(&path.join("image"))?;
    if data["manifest"] == hash {
        write(
            &path.join("native-build"),
            &json!({"key":key,"manifest":hash,"generation":cache::generation()?}),
        )?;
    }
    Ok(())
}

fn cached(tag: &str, key: &str) -> Result<bool> {
    let path = image::find(tag)?;
    let memo = read(&path.join("native-build"))?;
    if memo["key"] != key || memo["generation"] != cache::generation()? {
        return Ok(false);
    }
    let info = read(&path.join("image"))?;
    let hash = info["manifest"].as_str().context("Missing manifest")?;
    if !identity::full_id(hash) || memo["manifest"] != hash {
        return Ok(false);
    }
    let (_lock, blobs) = cache::try_layers()?;
    let manifest = read(&blobs.join(hash))?;
    for d in manifest["layers"]
        .as_array()
        .context("Invalid manifest")?
        .iter()
        .chain([&manifest["config"]])
    {
        if !blobs.join(image::digest(d)?).is_file() {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(super) fn remember(layout: &Path) -> Result<()> {
    let (lock, path) = cache::layers()?;
    let dir = path.join("sha256");
    mkdir(&dir)?;
    let mut used = Vec::new();
    for item in fs::read_dir(layout.join("blobs/sha256"))? {
        let item = item?;
        let hash = item
            .file_name()
            .into_string()
            .map_err(|_| anyhow::anyhow!("Bad blob name"))?;
        ensure!(
            identity::full_id(&hash) && item.file_type()?.is_file(),
            "Invalid output blob"
        );
        // A stale or corrupted destination must not shadow a fresh blob.
        // Rename is atomic, and pinned readers keep their original inode.
        fs::rename(item.path(), dir.join(&hash))?;
        used.push(hash);
    }
    cache::used(lock, &used)
}

fn publish(image: &str, layout: &Path, validate: &dyn Fn() -> Result<()>) -> Result<()> {
    let index = read(&layout.join("index.json"))?;
    let entries = index["manifests"]
        .as_array()
        .context("Missing build output")?;
    ensure!(entries.len() == 1, "Expected a single build result");
    let guard = catalog_read()?;
    if let Ok(old) = image::find(image) {
        let hash = entries[0]["digest"]
            .as_str()
            .and_then(|d| d.strip_prefix("sha256:"))
            .filter(|h| identity::full_id(h))
            .context("Invalid build digest")?;
        let manifest = read(&layout.join("blobs/sha256").join(hash))?;
        let id = &manifest["config"]["digest"];
        let previous = read(&old.join("image"))?;
        if id.is_string() && previous["info"][0]["Id"] == *id && previous["manifest"] == hash {
            validate()?;
            println!("{image} is up to date");
            return Ok(());
        }
    }
    drop(guard);
    let mut desc = entries[0].clone();
    desc["annotations"] = json!({"org.opencontainers.image.ref.name":"core"});
    write(
        &layout.join("index.json"),
        &json!({"schemaVersion":2,"manifests":[desc]}),
    )?;
    image::publish_build(image, layout.to_str().context("Invalid path")?, validate)
}
