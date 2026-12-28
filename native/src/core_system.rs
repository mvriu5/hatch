//! Space accounting and conservative collection of unused Core data.
use super::*;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Default)]
struct Options {
    apply: bool,
    keep: Option<u64>,
}

fn options(mut args: &[String]) -> Result<Options> {
    let mut mode = None;
    let mut keep = None;
    while let Some((arg, rest)) = args.split_first() {
        args = rest;
        match arg.as_str() {
            "--apply" | "--dry-run" if mode.is_none() => mode = Some(arg == "--apply"),
            "--keep-downloads" if keep.is_none() => {
                let (size, rest) = args.split_first().context("Missing download budget")?;
                args = rest;
                let split = size.bytes().take_while(u8::is_ascii_digit).count();
                let m = match &size[split..] {
                    "" | "B" => 1,
                    "KiB" => 1024,
                    "MiB" => 1024 * 1024,
                    "GiB" => 1024 * 1024 * 1024,
                    _ => anyhow::bail!("Expected bytes or a KiB, MiB, GiB suffix"),
                };
                keep = Some(
                    size[..split]
                        .parse::<u64>()?
                        .checked_mul(m)
                        .context("Download budget too large")?,
                );
            }
            _ => anyhow::bail!("Expected prune [--dry-run | --apply] [--keep-downloads SIZE]"),
        }
    }
    Ok(Options {
        apply: mode.unwrap_or(false),
        keep,
    })
}

// A missing store is empty. A symlink in place of a store is an error.
fn directory(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(m) => {
            ensure!(m.is_dir(), "Expected a directory at {}", path.display());
            Ok(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

// Batch small argument lists. du does not follow links and counts allocated
// blocks once per hard-linked file within a tree, including sparse files.
pub(super) fn allocated(paths: &[PathBuf]) -> Result<u64> {
    let mut total = 0;
    for batch in paths.chunks(128) {
        let out = Command::new("/usr/bin/du")
            .args(["-sx", "--block-size=1", "--"])
            .args(batch)
            .output()?;
        ensure!(
            out.status.success(),
            "Cannot measure storage: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        for line in String::from_utf8(out.stdout)?.lines() {
            total += line
                .split_once('\t')
                .context("Unexpected du output")?
                .0
                .parse::<u64>()?;
        }
    }
    Ok(total)
}

#[derive(Default)]
struct References {
    layers: BTreeMap<String, usize>,
    manifests: BTreeSet<String>,
}

fn references() -> Result<References> {
    let mut refs = References::default();
    for image in dirs(IMAGES)? {
        if let Some(names) = layers::of(&image)? {
            for name in names {
                *refs.layers.entry(name).or_default() += 1;
            }
        } else {
            ensure!(
                directory(&image.join("rootfs"))?,
                "Incomplete image {}",
                image.display()
            );
        }
        let data = read(&image.join("image"))?;
        let sidecar = image.join("migrated-oci");
        if sidecar.try_exists()? {
            let oci = read(&sidecar)?;
            let id = oci["manifest"]
                .as_str()
                .context("Missing migrated manifest")?;
            ensure!(
                identity::full_id(id) && oci["source"] == data["info"][0]["Id"],
                "Invalid migrated manifest"
            );
            refs.manifests.insert(id.to_owned());
        }
        if let Some(id) = data["manifest"].as_str() {
            ensure!(identity::full_id(id), "Invalid image manifest");
            refs.manifests.insert(id.to_owned());
        }
        for reference in data["info"][0]["RepoDigests"]
            .as_array()
            .into_iter()
            .flatten()
        {
            let (_, id) = reference
                .as_str()
                .and_then(|r| r.rsplit_once("@sha256:"))
                .context("Invalid image digest")?;
            ensure!(identity::full_id(id), "Invalid image digest");
            refs.manifests.insert(id.to_owned());
        }
    }
    Ok(refs)
}

fn df() -> Result<()> {
    let mut data = json!({});
    let mut total = 0;
    let refs = if directory(Path::new(ROOT))? {
        let guard = File::open(ROOT)?;
        guard.lock_shared()?;
        references()?
    } else {
        References::default()
    };
    for name in [
        "images",
        "layers",
        "containers",
        "volumes",
        "cache/layers",
        "cache/mounts",
        "cache/steps",
    ] {
        let path = Path::new(ROOT).join(name);
        let size = if directory(&path)? {
            allocated(&[path])?
        } else {
            0
        };
        data[name] = json!(size);
        total += size;
    }
    let shared: Vec<_> = refs
        .layers
        .iter()
        .filter(|(_, count)| **count > 1)
        .map(|(name, _)| Path::new(layers::LAYERS).join(name))
        .collect();
    println!(
        "{}",
        json!({"Bytes":data,"TotalBytes":total,"ReferencedLayers":refs.layers.len(),
        "SharedLayers":shared.len(),"SharedLayerBytes":allocated(&shared)?})
    );
    Ok(())
}

fn orphans(base: &Path, refs: &References) -> Result<Vec<PathBuf>> {
    let mut paths = vec![];
    for entry in fs::read_dir(base)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.len() == 32
            && name.bytes().all(|b| b.is_ascii_hexdigit())
            && !refs.layers.contains_key(&name)
            && entry.file_type()?.is_dir()
        {
            paths.push(entry.path());
        }
    }
    paths.sort();
    Ok(paths)
}

fn digest(desc: &Value) -> Result<String> {
    Ok(desc["digest"]
        .as_str()
        .and_then(|v| v.strip_prefix("sha256:"))
        .filter(|id| identity::full_id(id))
        .context("Invalid OCI descriptor")?
        .to_owned())
}

// Protect any remaining cached manifest and all its reachable descriptors.
// Missing manifests are normal for local builds and older evicted downloads.
fn reachable(base: &Path, mut pending: BTreeSet<String>) -> Result<BTreeSet<String>> {
    let mut live = BTreeSet::new();
    while let Some(id) = pending.pop_first() {
        if !live.insert(id.clone()) {
            continue;
        }
        let path = base.join(id);
        if !path.try_exists()? {
            continue;
        }
        let metadata = fs::symlink_metadata(&path)?;
        ensure!(
            metadata.is_file() && metadata.len() <= 16 * 1024 * 1024,
            "Invalid cached manifest"
        );
        let data = read(&path)?;
        if let Some(list) = data["manifests"].as_array() {
            for desc in list {
                pending.insert(digest(desc)?);
            }
        } else {
            live.insert(digest(&data["config"])?);
            for desc in data["layers"].as_array().context("Invalid layer list")? {
                live.insert(digest(desc)?);
            }
        }
    }
    Ok(live)
}

fn downloads(base: &Path, live: &BTreeSet<String>, budget: u64) -> Result<(Vec<PathBuf>, u64)> {
    let mut items = vec![];
    let mut total = 0;
    for entry in fs::read_dir(base)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !identity::full_id(&name) || !entry.file_type()?.is_file() {
            continue;
        }
        let m = entry.metadata()?;
        total += m.len();
        if !live.contains(&name) {
            items.push((m.modified()?, entry.path(), m.len()));
        }
    }
    items.sort();
    let mut paths = vec![];
    for (_, path, size) in items {
        if total <= budget {
            break;
        }
        total -= size;
        paths.push(path);
    }
    Ok((paths, total))
}

// Imports take the layer lock before the catalog. Never block in reverse order.
fn exclusive(path: &Path) -> Result<File> {
    let lock = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    lock.try_lock()
        .context("Storage busy, retry after the active import or pull")?;
    Ok(lock)
}

fn prune(opts: Options) -> Result<()> {
    let root = Path::new(ROOT);
    if !directory(root)? {
        println!(
            "{}",
            json!({"DryRun":!opts.apply,"Layers":[],"Downloads":[],"CandidateBytes":0})
        );
        return Ok(());
    }
    let guard = File::open(root)?;
    guard.lock()?;
    directory(Path::new(IMAGES))?;
    let refs = references()?;
    let base = Path::new(layers::LAYERS);
    let _layers;
    let layers = if directory(base)? {
        _layers = exclusive(&base.join(".lock"))?;
        orphans(base, &refs)?
    } else {
        vec![]
    };
    let cache = cache::dir();
    let blobs = cache.join("layers/sha256");
    let _downloads;
    let (files, remaining) = if let Some(limit) = opts.keep
        && directory(&cache)?
        && directory(&cache.join("layers"))?
        && directory(&blobs)?
    {
        _downloads = exclusive(&cache.join("layers.lock"))?;
        let live = reachable(&blobs, refs.manifests)?;
        let (paths, bytes) = downloads(&blobs, &live, limit)?;
        (paths, Some(bytes))
    } else {
        (vec![], None)
    };
    let bytes = allocated(&layers)? + allocated(&files)?;
    let mut retired = Vec::new();
    if opts.apply {
        for dir in &layers {
            let trash = base.join(format!(".tmp-{}", random_id()?));
            fs::rename(dir, &trash)?;
            retired.push(Stage(trash));
        }
        for file in &files {
            fs::remove_file(file)?;
        }
    }
    drop(guard);
    drop(retired);
    println!(
        "{}",
        json!({"DryRun":!opts.apply,"Layers":layers,"Downloads":files,
        "CandidateBytes":bytes,"RemainingDownloadBytes":remaining})
    );
    Ok(())
}

pub fn run(args: &[String]) -> Result<()> {
    match args {
        [op] if op == "df" => df(),
        [op, rest @ ..] if op == "prune" => prune(options(rest)?),
        _ if args == ["df", "-v", "--format", "{{json .}}"] => {
            resources::inventory(&[&["system".to_owned()][..], args].concat())?;
            Ok(())
        }
        _ => anyhow::bail!(
            "Expected system df or system prune [--dry-run | --apply] [--keep-downloads SIZE]"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Result<Stage> {
        Stage::new(
            std::env::temp_dir()
                .to_str()
                .context("Invalid temporary path")?,
        )
    }

    #[test]
    fn prune_requires_explicit_apply() -> Result<()> {
        assert!(!options(&[])?.apply);
        assert!(!options(&["--dry-run".into()])?.apply);
        let opts = options(&["--keep-downloads".into(), "2GiB".into(), "--apply".into()])?;
        assert!(opts.apply);
        assert_eq!(opts.keep, Some(2u64 << 30));
        assert!(options(&["--apply".into(), "--dry-run".into()]).is_err());
        for value in ["", "-1", "0g", "999999999999GiB"] {
            assert!(options(&["--keep-downloads".into(), value.into()]).is_err());
        }
        Ok(())
    }

    #[test]
    fn only_unreferenced_layer_directories_are_selected() -> Result<()> {
        let temp = fixture()?;
        let mut refs = References::default();
        refs.layers.insert("a".repeat(32), 2);
        let orphan = temp.0.join("b".repeat(32));
        fs::create_dir(temp.0.join("a".repeat(32)))?;
        fs::create_dir(&orphan)?;
        fs::create_dir(temp.0.join(".tmp-unfinished"))?;
        std::os::unix::fs::symlink(&orphan, temp.0.join("c".repeat(32)))?;
        assert_eq!(orphans(&temp.0, &refs)?, [orphan]);
        Ok(())
    }

    #[test]
    fn downloaded_blobs_and_config_stay_reachable_through_indexes() -> Result<()> {
        let temp = fixture()?;
        let base = &temp.0;
        let [index, manifest, config, layer, stale] =
            ["1", "2", "3", "4", "5"].map(|v| v.repeat(64));
        let desc = |id: &str| json!({"digest":format!("sha256:{id}")});
        write(&base.join(&index), &json!({"manifests":[desc(&manifest)]}))?;
        write(
            &base.join(&manifest),
            &json!({"config":desc(&config),"layers":[desc(&layer)]}),
        )?;
        for id in [&config, &layer, &stale] {
            fs::write(base.join(id), "data")?;
        }
        let live = reachable(base, BTreeSet::from([index]))?;
        let (zero, remaining) = downloads(base, &live, 0)?;
        assert_eq!(zero, [base.join(stale)]);
        assert!(remaining > 0);
        assert!(downloads(base, &live, u64::MAX)?.0.is_empty());
        write(
            &base.join(&manifest),
            &json!({"config":desc("../../etc"),"layers":[]}),
        )?;
        assert!(reachable(base, BTreeSet::from([manifest])).is_err());
        Ok(())
    }

    #[test]
    fn a_concurrent_import_blocks_collection() -> Result<()> {
        let temp = fixture()?;
        let path = temp.0.join(".lock");
        let import = File::create(&path)?;
        import.lock_shared()?;
        assert!(exclusive(&path).is_err());
        drop(import);
        assert!(exclusive(&path).is_ok());
        Ok(())
    }
}
