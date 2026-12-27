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
/// Build and move the tag. An unchanged result keeps the current image.
pub fn build(image: &str, recipe: &Recipe) -> Result<()> {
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
    let key = if !recipe.outbound && recipe.secrets.is_empty() {
        plan.cache_key(recipe, &tmp.0).ok().flatten()
    } else {
        None
    };
    if !recipe.no_cache
        && !recipe.pull
        && let Some(id) = &key
        && cached(image, id).unwrap_or(false)
    {
        println!("{image} is up to date (native cache)");
        return Ok(());
    }
    native::execute(&plan, recipe, &tmp.0, &layout)?;
    if key.is_some() && key != plan.cache_key(recipe, &tmp.0).ok().flatten() {
        anyhow::bail!("The build context or base image changed during the build. Retry the build")
    }
    publish(image, &layout)?;
    // Keep the original OCI blobs available for push. The tag remains usable
    // even if the optional download cache cannot retain the exported blobs.
    if let Err(e) = remember(&layout) {
        eprintln!("Build complete, cannot cache output for push: {e:#}");
    } else if let Some(key) = key
        && let Err(e) = record(image, &key, &layout)
    {
        eprintln!("Build complete, could not save native cache key: {e:#}");
    }
    Ok(())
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
            &json!({"key":key,"manifest":hash}),
        )?;
    }
    Ok(())
}

fn cached(tag: &str, key: &str) -> Result<bool> {
    let path = image::find(tag)?;
    let memo = read(&path.join("native-build"))?;
    if memo["key"] != key {
        return Ok(false);
    }
    let info = read(&path.join("image"))?;
    let hash = info["manifest"].as_str().context("Missing manifest")?;
    if !identity::full_id(hash) || memo["manifest"] != hash {
        return Ok(false);
    }
    let (_lock, dir) = cache::layers()?;
    let blobs = dir.join("sha256");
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

fn remember(layout: &Path) -> Result<()> {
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
        match fs::hard_link(item.path(), dir.join(&hash)) {
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            result => result?,
        }
        used.push(hash);
    }
    cache::used(lock, &used)
}

fn publish(image: &str, layout: &Path) -> Result<()> {
    let index = read(&layout.join("index.json"))?;
    let entries = index["manifests"]
        .as_array()
        .context("Missing build output")?;
    ensure!(entries.len() == 1, "Expected a single build result");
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
            println!("{image} is up to date");
            return Ok(());
        }
    }
    let mut desc = entries[0].clone();
    desc["annotations"] = json!({"org.opencontainers.image.ref.name":"core"});
    write(
        &layout.join("index.json"),
        &json!({"schemaVersion":2,"manifests":[desc]}),
    )?;
    let staged = format!("hatch-build:{}", &random_id()?[..24]);
    image::import(
        &staged,
        Some((layout.to_str().context("Invalid path")?, "core")),
    )?;
    image::retag(&staged, image)
}
