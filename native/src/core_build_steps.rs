//! A checkpoint is a cumulative OCI layer relative to the immutable FROM
//! image (or a full layer for scratch/intermediate roots). Restore only the
//! longest matching prefix, before mounting the private OverlayFS upper.
//! Never publish intermediate, potentially deleted files in the final image.
use super::*;
use std::sync::atomic::Ordering::Relaxed;

#[derive(Default)]
pub(super) struct Checkpoints<'a> {
    cache: Option<&'a StepCache>,
    tree: PathBuf,
    keys: BTreeMap<usize, String>,
    pub resume: usize,
    pub result: Option<String>,
}

fn keys(
    plan: &BuildStage,
    cx: &Inputs<'_>,
    cache: &StepCache,
    upper: bool,
) -> Result<BTreeMap<usize, String>> {
    let dependency = |n: usize| -> Result<_> {
        let output = cx.built.get(&n).context("Missing stage")?;
        Ok((
            &output.cfg,
            &output.args,
            output.checkpoint.as_ref().context("Uncached input stage")?,
        ))
    };
    let mut previous = compose::sha(&serde_json::to_vec(&(
        "checkpoint-v1",
        &cache.inputs.seed,
        upper,
        &plan.base,
        plan.parent.map(dependency).transpose()?,
    ))?)?;
    let mut keys = BTreeMap::new();
    for (index, step) in plan.steps.iter().enumerate() {
        let mut files = None;
        let mut stage = None;
        if let Step::Copy(t) = step {
            if let Some(n) = t.from {
                stage = Some(dependency(n)?);
            } else if t.external.is_none() && t.inline.is_none() {
                files = Some(cache.inputs.scan.inputs(&t.paths));
            }
        }
        // Include all metadata instructions even though they are cheap to replay.
        previous = compose::sha(&serde_json::to_vec(&(&previous, step, files, stage))?)?;
        if matches!(step, Step::Workdir(_) | Step::Run(..) | Step::Copy(_)) {
            keys.insert(index, previous.clone());
        }
    }
    Ok(keys)
}

fn restore(tmp: &Path, tree: &Path, key: &str) -> Result<String> {
    let path = cache::dir().join("steps").join(key);
    let desc = read(&path.join("layer"))?;
    ensure!(desc["key"] == key, "Wrong checkpoint");
    let stage = Stage::new(tmp.to_str().context("Invalid scratch path")?)?;
    layers::restore(&path, &stage.0, &desc)?;
    let result = compose::sha(&serde_json::to_vec(&desc)?)?;
    migrate_image::exchange(tree, &stage.0.join("fs"))?;
    Ok(result)
}

impl<'a> Checkpoints<'a> {
    pub fn open(plan: &BuildStage, cx: &Inputs<'a>, tmp: &Path, upper: bool) -> Result<Self> {
        let Some(cache) = cx.cache else {
            return Ok(Self::default());
        };
        let Ok(keys) = keys(plan, cx, cache, upper) else {
            return Ok(Self::default());
        };
        let tree = tmp.join(if upper { "upper" } else { "rootfs" });
        let mut state = Self {
            cache: Some(cache),
            keys,
            tree,
            ..Default::default()
        };
        for (&index, key) in state.keys.iter().rev() {
            if let Ok(result) = restore(tmp, &state.tree, key) {
                state.resume = index + 1;
                state.result = Some(result);
                break;
            }
        }
        let hits = state.keys.range(..state.resume).count();
        cache.hits.fetch_add(hits, Relaxed);
        cache.misses.fetch_add(state.keys.len() - hits, Relaxed);
        Ok(state)
    }

    pub fn save(&mut self, index: usize) {
        if index < self.resume {
            return;
        }
        let Some(key) = self.keys.get(&index) else {
            return;
        };
        self.result = None;
        let Some(cache) = self.cache else { return };
        match save(cache, &self.tree, key) {
            Ok(id) => self.result = Some(id),
            Err(_) => {
                // Whiteouts, redirects, unsupported xattrs and I/O errors
                // disable further snapshots. Never repeat an executed RUN.
                self.cache = None;
            }
        }
    }
}

fn save(cache: &StepCache, tree: &Path, key: &str) -> Result<String> {
    ensure!(plain_upper(tree)?, "Non-portable checkpoint");
    mkdir(&cache.pending)?;
    let stage = Stage::new(
        cache
            .pending
            .to_str()
            .context("Invalid checkpoint directory")?,
    )?;
    let blobs = stage.0.join("blobs/sha256");
    mkdir(&blobs)?;
    let mut desc = archive_layer(tree, &blobs, &stage.0.join("output"), true)?;
    desc["key"] = json!(key);
    write(&stage.0.join("layer"), &desc)?;
    let result = compose::sha(&serde_json::to_vec(&desc)?)?;
    stage.commit(cache.pending.to_str().unwrap(), key)?;
    Ok(result)
}
