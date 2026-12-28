//! One-time conversion of a trusted local image. The runtime never opens
//! containerd storage and only reads Hatch-owned copies.
use super::*;

use registry::distribution;
use sha2::{Digest, Sha256};
pub fn find(image: &str) -> Result<PathBuf> {
    lookup(image)?.with_context(|| format!("Image {image} missing. Run hatch core pull IMAGE"))
}
fn lookup(image: &str) -> Result<Option<PathBuf>> {
    // Short names and their configured registry references name the same image.
    let config = registry::Config::load()?;
    let full = config.resolve(image);
    let mut same = None;
    for dir in dirs(IMAGES)? {
        let Some(data) = present(&dir, read(&dir.join("image")))? else {
            continue;
        };
        let name = data["ref"].clone();
        if name == image {
            return Ok(Some(dir));
        }
        if name.as_str().is_some_and(|n| config.resolve(n) == full) {
            same = Some(dir);
        }
    }
    Ok(same)
}
/// Keep the directory inode alive across unlocked work. A migration can
/// exchange a directory without changing either its path or public ID.
pub(super) struct Snapshot {
    pub path: PathBuf,
    handle: File,
    pub data: Value,
}
impl Snapshot {
    pub fn capture(name: &str) -> Result<Self> {
        Self::open(find(name)?)
    }
    pub fn open(path: PathBuf) -> Result<Self> {
        Ok(Self {
            handle: File::open(&path)?,
            data: read(&path.join("image"))?,
            path,
        })
    }
    pub fn validate_path(&self, path: &Path) -> Result<()> {
        use std::os::unix::fs::MetadataExt;
        let old = self.handle.metadata()?;
        let current = fs::symlink_metadata(path)?;
        ensure!(
            path == self.path
                && current.dev() == old.dev()
                && current.ino() == old.ino()
                && read(&path.join("image"))? == self.data,
            "Image changed during operation. Retry"
        );
        Ok(())
    }
    pub fn validate(&self, name: &str) -> Result<()> {
        self.validate_path(&find(name)?)
    }
}

pub(super) fn digest(d: &Value) -> Result<&str> {
    d["digest"]
        .as_str()
        .and_then(|s| s.strip_prefix("sha256:"))
        .filter(|s| identity::full_id(s))
        .context("Expected SHA-256 descriptor")
}
fn blob(dir: &Path, d: &Value) -> Result<Value> {
    metadata_blob(&dir.join("blobs/sha256"), digest(d)?)
}
fn metadata_blob(dir: &Path, hash: &str) -> Result<Value> {
    ensure!(identity::full_id(hash), "Invalid blob ID");
    let file = dir.join(hash);
    let meta = fs::symlink_metadata(&file)?;
    ensure!(
        meta.is_file() && meta.len() <= 16 * 1024 * 1024,
        "Invalid or oversized metadata"
    );
    let bytes = fs::read(file)?;
    ensure!(
        format!("{:x}", Sha256::digest(&bytes)) == hash,
        "Blob digest mismatch"
    );
    Ok(serde_json::from_slice(&bytes)?)
}
/// The caller holds a layer lease and revalidates the image before commit.
/// Pin the base in the private build layout
/// before releasing the cache lease, so concurrent pruning cannot break export.
pub(super) fn base_blobs(image: &Path, dest: &Path) -> Result<(Vec<Value>, Vec<Value>)> {
    let (_lease, cache) = cache::try_layers()?;
    pin_base(image, &cache, dest)
}

fn pin_base(image: &Path, cache: &Path, dest: &Path) -> Result<(Vec<Value>, Vec<Value>)> {
    let names = layers::of(image)?.context("Flat base image")?;
    let info = read(&image.join("image"))?;
    let migrated = image.join("migrated-oci");
    let original = &info["info"][0]["Id"];
    let local = if migrated.try_exists()? {
        let data = read(&migrated)?;
        ensure!(
            data["source"] == *original && original.is_string(),
            "Legacy image changed"
        );
        Some(data)
    } else {
        None
    };
    let hash = local.as_ref().unwrap_or(&info)["manifest"]
        .as_str()
        .context("Missing base manifest")?;
    let manifest = metadata_blob(cache, hash)?;
    let config = &manifest["config"];
    let expected = local.as_ref().map_or(original, |v| &v["config"]);
    ensure!(config["digest"] == *expected, "Base image changed");
    let conf = metadata_blob(cache, digest(config)?)?;
    if local.is_some() {
        ensure!(
            conf["config"] == info["info"][0]["Config"],
            "Legacy config changed"
        );
    }
    let diffs = conf["rootfs"]["diff_ids"]
        .as_array()
        .context("Missing layer IDs")?;
    layers::check_base(&names, diffs)?;
    let parts = manifest["layers"]
        .as_array()
        .context("Missing base layers")?;
    ensure!(parts.len() == names.len(), "Base layer count mismatch");
    let parent = dest
        .parent()
        .and_then(Path::to_str)
        .context("Invalid blob path")?;
    let stage = Stage::new(parent)?;
    for part in parts {
        let id = digest(part)?;
        let path = stage.0.join(id);
        // Repeated layer descriptors are legal. Pin each distinct blob once.
        if !path.try_exists()? {
            fs::hard_link(cache.join(id), &path)?;
            ensure!(fs::symlink_metadata(&path)?.is_file(), "Invalid base layer");
            distribution::verified(
                &path,
                id,
                part["size"].as_u64().context("Missing layer size")?,
            )?;
        } else {
            ensure!(
                part["size"] == fs::metadata(path)?.len(),
                "Layer size mismatch"
            );
        }
    }
    fs::rename(&stage.0, dest)?;
    Ok((parts.clone(), diffs.clone()))
}

/// Local layouts are mutable, including those on Windows filesystems. Keep an
/// independent verified copy in the same bounded cache used by registry pulls.
fn retain_layout(source: &Path, desc: &Value, manifest: &Value) -> Result<()> {
    let (lock, cache) = cache::layers()?;
    let used = copy_layout(source, desc, manifest, &cache)?;
    cache::used(lock, &used)
}
/// Hash the exact bytes being persisted, without rereading the destination.
pub(super) fn stream_blob(mut source: impl Read, dest: &mut File) -> Result<(String, u64)> {
    use std::io::Write;
    let mut sha = Sha256::new();
    let mut buffer = vec![0; 128 * 1024];
    let mut size = 0;
    loop {
        let n = match source.read(&mut buffer) {
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if n == 0 {
            break;
        }
        dest.write_all(&buffer[..n])?;
        sha.update(&buffer[..n]);
        size += n as u64;
    }
    Ok((format!("{:x}", sha.finalize()), size))
}

fn copy_layout(source: &Path, desc: &Value, manifest: &Value, cache: &Path) -> Result<Vec<String>> {
    let dir = cache.join("sha256");
    mkdir(&dir)?;
    let stage = Stage::new(cache.to_str().context("Invalid cache path")?)?;
    let mut used = std::collections::BTreeSet::new();
    for part in manifest["layers"]
        .as_array()
        .context("Missing layers")?
        .iter()
        .chain([&manifest["config"], desc])
    {
        let id = digest(part)?;
        if !used.insert(id.to_owned()) {
            continue;
        }
        let size = part["size"].as_u64().context("Missing descriptor size")?;
        let dest = dir.join(id);
        if distribution::verified(&dest, id, size).is_err() {
            let path = stage.0.join(id);
            let input = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(source.join("blobs/sha256").join(id))?;
            let meta = input.metadata()?;
            ensure!(meta.is_file() && meta.len() == size, "Invalid source blob");
            let mut output = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)?;
            let (actual, len) = stream_blob(input.take(size), &mut output)?;
            ensure!(len == size && actual == id, "Blob digest mismatch");
        }
    }
    for entry in fs::read_dir(&stage.0)? {
        let entry = entry?;
        fs::rename(entry.path(), dir.join(entry.file_name()))?;
    }
    Ok(used.into_iter().collect())
}
pub(super) fn select<'a>(index: &'a Value, tag: Option<&str>) -> Result<&'a Value> {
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
/// Push only to an explicit registry and repository. Mirrors are read-only.
pub fn push(name: &str) -> Result<()> {
    let (host, repo) = name
        .split_once('/')
        .context("Use REGISTRY/REPOSITORY:TAG")?;
    ensure!(
        (host.contains('.') || host.contains(':') || host == "localhost")
            && repo.contains(':')
            && !repo.contains('@'),
        "Use REGISTRY/REPOSITORY:TAG"
    );
    let info = read(&find(name)?.join("image"))?;
    let hash = info["manifest"]
        .as_str()
        .context("Only images with cached manifests can be pushed")?;
    let (_lock, layers) = cache::layers()?;
    distribution::blocking(|| distribution::upload(host, repo, hash, &layers))?;
    println!("{name}@sha256:{hash}");
    Ok(())
}
fn wincred(name: &str, credentials: &Value) -> Result<String> {
    use base64::{Engine, engine::general_purpose::STANDARD};
    let (host, _) = name.split_once('/').context("Use REGISTRY/REPOSITORY")?;
    ensure!(
        (host.contains('.') || host.contains(':') || host == "localhost")
            && credentials["registry"].as_str() == Some(host),
        "Registry does not match supplied credentials"
    );
    let user = credentials["username"]
        .as_str()
        .context("Missing username")?;
    let password = credentials["password"]
        .as_str()
        .context("Missing password")?;
    ensure!(
        !user.is_empty() && !user.contains(':') && !password.is_empty(),
        "Invalid credentials"
    );
    Ok(STANDARD.encode(format!("{user}:{password}")))
}
pub fn pull_wincred(local_name: &str) -> Result<()> {
    let mut data = vec![];
    std::io::stdin().take(65537).read_to_end(&mut data)?;
    ensure!(data.len() <= 65536, "Oversized credentials");
    let info: Value =
        serde_json::from_slice(&data).map_err(|_| anyhow::anyhow!("Invalid credentials"))?;
    pull_with(local_name, local_name, Some(&wincred(local_name, &info)?))
}
pub fn pull(local_name: &str) -> Result<()> {
    pull_as(local_name, local_name)
}
/// Resolve and authenticate only against the requested remote. A builder
/// can import under a fresh local tag and retag it after every check passes.
pub fn pull_as(remote_name: &str, local_tag: &str) -> Result<()> {
    pull_with(remote_name, local_tag, None)
}
fn pull_with(remote_name: &str, local_name: &str, supplied: Option<&str>) -> Result<()> {
    let config = registry::Config::load()?;
    let image = config.resolve(remote_name);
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
    if supplied.is_some() {
        distribution::blocking(|| distribution::download(host, repo, &layout, &layers, supplied))?;
    } else if std::env::var("HATCH_REGISTRY_BACKEND").as_deref() == Ok("skopeo") {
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
    } else {
        distribution::blocking(|| {
            for mirror in config.mirrors.get(host).into_iter().flatten() {
                match distribution::download(mirror, repo, &layout, &layers, None) {
                    Ok(()) => return Ok(()),
                    Err(e) => eprintln!("Mirror {mirror} unavailable: {e}"),
                }
            }
            distribution::download(host, repo, &layout, &layers, None)
        })?;
    }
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
    let guard = catalog()?;
    let retired = release(&find(image)?)?;
    drop(guard);
    drop(retired);
    Ok(())
}
/// Move a tag to another image. Existing containers keep the previous one.
pub fn retag(from: &str, to: &str) -> Result<()> {
    let guard = catalog()?;
    let path = find(from)?;
    let old = lookup(to)?;
    if old.as_ref() == Some(&path) {
        return Ok(());
    }
    let file = path.join("image");
    let source = read(&file)?;
    let mut data = source.clone();
    data["ref"] = json!(to);
    if let Some(digest) = data["info"][0]["RepoDigests"][0]
        .as_str()
        .and_then(|d| d.rsplit_once('@'))
        .map(|(_, d)| format!("{to}@{d}"))
    {
        data["info"][0]["RepoDigests"] = json!([digest]);
    }
    // Publish with an atomic rename before retiring the previous tag. A failed
    // metadata write cannot take down the old image. Container creation takes
    // this same catalog lock, so only fully resolved versions are selectable.
    write(&file, &data)?;
    if let Some(old) = old {
        match release(&old) {
            Ok(retired) => {
                drop(guard);
                drop(retired);
            }
            Err(err) => {
                write(&file, &source).context("Could not roll back tag replacement")?;
                return Err(err);
            }
        }
    }
    Ok(())
}
fn release(path: &Path) -> Result<Vec<Stage>> {
    let id = path
        .file_name()
        .and_then(|n| n.to_str())
        .context("Invalid image")?;
    if overlay::users(id)? {
        let mut data = read(&path.join("image"))?;
        data["ref"] = Value::Null;
        write(&path.join("image"), &data)?;
        return Ok(vec![]);
    }
    let trash = Stage(Path::new(IMAGES).join(format!(".removed-{}", random_id()?)));
    fs::rename(path, &trash.0)?;
    let mut retired = vec![trash];
    if let Err(e) = layers::collect(&mut retired) {
        eprintln!("Layer cleanup deferred: {e:#}");
    }
    Ok(retired)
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
// Refuse migrations where OCI extraction would silently drop entries or
// reinterpret their names. In particular an ordinary .wh.* file on disk
// must never turn into a whiteout. Symlinks are always archived as links.
fn check_flat(root: &Path) -> Result<()> {
    use std::{
        ffi::CString,
        os::unix::{ffi::OsStrExt, fs::MetadataExt},
    };
    let mut pending = vec![root.to_owned()];
    let mut attrs = [0u8; 4096];
    let meta = fs::symlink_metadata(root)?;
    ensure!(meta.is_dir(), "Invalid image root");
    while let Some(path) = pending.pop() {
        let m = fs::symlink_metadata(&path)?;
        ensure!(
            m.dev() == meta.dev() && (m.is_dir() || m.is_file() || m.is_symlink()),
            "Unsupported image entry"
        );
        let name = CString::new(path.as_os_str().as_bytes())?;
        // SAFETY: name is terminated, attrs is writable for the passed length.
        let n = unsafe { libc::llistxattr(name.as_ptr(), attrs.as_mut_ptr().cast(), attrs.len()) };
        if n < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        for key in attrs[..n as usize]
            .split(|b| *b == 0)
            .filter(|k| !k.is_empty())
        {
            ensure!(
                key == b"security.capability"
                    || (key.starts_with(b"user.") && !key.starts_with(b"user.overlay.")),
                "Unsupported image attribute"
            );
        }
        if m.is_dir() {
            for entry in fs::read_dir(path)? {
                let entry = entry?;
                ensure!(
                    !entry.file_name().as_bytes().starts_with(b".wh."),
                    "Reserved OCI whiteout name"
                );
                pending.push(entry.path());
            }
        }
    }
    Ok(())
}

/// Build an unpublished replacement. The caller keeps layers::hold alive
/// through publication and rechecks the original under the catalog lock.
pub(super) fn convert_flat(source: &Path, staged: &Path) -> Result<()> {
    ensure!(layers::of(source)?.is_none(), "Already layered");
    let root = source.join("rootfs");
    check_flat(&root)?;
    let info = read(&source.join("image"))?;
    let original = &info["info"][0];
    ensure!(original["Id"].is_string(), "Missing legacy image ID");
    let tmp = Stage::new(ROOT)?;
    let layout = tmp.0.join("layout");
    builder::native::export_flat(&root, &layout, &original["Config"])?;
    let index = read(&layout.join("index.json"))?;
    let desc = &index["manifests"][0];
    let manifest = blob(&layout, desc)?;
    let conf = blob(&layout, &manifest["config"])?;
    let names = layers::unpack(&layout, &manifest, &conf)?;
    overlay::view(&names, &tmp.0, |_| Ok(()))?;
    // Generated under a private Stage, unlike a mutable local import.
    // Move the verified bytes into the cache without another copy or hash.
    builder::remember(&layout)?;
    for file in ["image", "spec"] {
        let src = source.join(file);
        let dst = staged.join(file);
        let meta = fs::symlink_metadata(&src)?;
        ensure!(meta.is_file(), "Invalid image metadata");
        fs::copy(src, &dst)?;
        File::open(dst)?.set_modified(meta.modified()?)?;
    }
    // A synthesized layer has a new DiffID. Never claim its config digest
    // is the original one, or change the external ID, tags or RepoDigests.
    write(
        &staged.join("migrated-oci"),
        &json!({
            "source": original["Id"], "config": manifest["config"]["digest"], "manifest":digest(desc)?
        }),
    )?;
    write(&staged.join("layers"), &json!(names))
}

pub fn import(image: &str, layout: Option<(&str, &str)>) -> Result<()> {
    import_layout(image, layout, false, None)
}
pub fn import_local(image: &str, path: &str, tag: &str) -> Result<()> {
    import_layout(image, Some((path, tag)), true, None)
}
pub(super) fn publish_build(
    image: &str,
    path: &str,
    validate: &dyn Fn() -> Result<()>,
) -> Result<()> {
    import_layout(image, Some((path, "core")), false, Some(validate))
}
fn import_layout(
    image: &str,
    layout: Option<(&str, &str)>,
    retain: bool,
    replace: Option<&dyn Fn() -> Result<()>>,
) -> Result<()> {
    ensure!(isolated::crun_available(), "Unsupported host for Core");
    ensure!(
        !image.is_empty() && !image.starts_with('-') && !image.contains(char::is_whitespace),
        "Invalid local image name"
    );
    // Unpack without the catalog lock so other images and containers can proceed.
    drop(catalog_dir()?);
    if replace.is_none() {
        unused(image)?;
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
            let flat = temp.0.join("rootfs");
            layers::flatten(&flat, &source, &manifest, &conf)?;
            (None, configured(&flat, cfg)?)
        }
    };
    let mut spec: Value = serde_json::from_str(include_str!("core_spec.json"))?;
    spec["process"] = json!({"args":p["args"],"env":p["env"],"user":p["user"],"cwd":p["cwd"],"capabilities":{},"noNewPrivileges":true});
    validate(&spec)?;
    let info = json!([{"Id":manifest["config"]["digest"],"RepoDigests":[format!("{image}@sha256:{}",digest(root)?)],"Os":"linux","Architecture":"amd64","Config":cfg}]);
    let stage = Stage::new(IMAGES)?;
    if let Some(names) = names {
        write(&stage.0.join("layers"), &json!(names))?;
    } else {
        fs::rename(temp.0.join("rootfs"), stage.0.join("rootfs"))?;
    }
    write(&stage.0.join("spec"), &spec)?;
    write(
        &stage.0.join("image"),
        &json!({"ref":image,"info":info,"manifest":digest(&desc)?}),
    )?;
    let id = random_id()?;
    let lock = catalog()?;
    let old = if let Some(validate) = replace {
        validate()?;
        lookup(image)?
    } else {
        unused(image)?;
        None
    };
    stage.commit(IMAGES, &id)?;
    drop(hold);
    let retired = if let Some(old) = old {
        match release(&old) {
            Ok(retired) => retired,
            Err(e) => {
                fs::rename(Path::new(IMAGES).join(id), &stage.0)
                    .context("Cannot roll back build")?;
                return Err(e);
            }
        }
    } else {
        vec![]
    };
    drop(lock);
    drop(retired);
    if retain && let Err(e) = retain_layout(&source, &desc, &manifest) {
        eprintln!("Image imported without reusable OCI cache: {e:#}");
    }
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
    create_detailed(args, project, &Value::Null)
}
pub fn create_detailed(
    args: &[String],
    project: Option<(&str, &str, &Path)>,
    docker: &Value,
) -> Result<String> {
    let mut it = args.iter().peekable();
    let mut name = None;
    let mut memory = None;
    let mut quota = None;
    let mut labels = json!({});
    let mut env = vec![];
    let mut publish: Vec<resources::bridge::Port> = vec![];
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
                    publish.len() < 32 && !publish.iter().any(|v| v.key() == p.key()),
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
                    !key.is_empty()
                        && (!docker.is_null() || !key.starts_with("com.docker.compose.")),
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
    let guard = catalog_read()?;
    let snapshot = Snapshot::capture(image)?;
    let src = &snapshot.path;
    let mut spec = read(&src.join("spec"))?;
    drop(guard);
    let id = random_id()?;
    let default_name = format!("core-{}", &id[..12]);
    let name = name.unwrap_or(&default_name);
    ensure!(
        identity::routable_name(name),
        "Use a name starting with core-"
    );
    validate(&spec)?;
    let metadata = &snapshot.data;
    let config = &metadata["info"][0]["Config"];
    if let Some(values) = config["Labels"].as_object() {
        for (key, val) in values {
            if labels[key].is_null() {
                labels[key] = val.clone()
            }
        }
    }
    if writable {
        spec["root"]["readonly"] = json!(false);
    }
    if health.is_null() {
        health = config["Healthcheck"].clone();
    }
    if let Some(options) = docker["Healthcheck"].as_object() {
        for (key, val) in options {
            if !val.is_null()
                && val != 0
                && !(key == "Test" && val.as_array().is_some_and(Vec::is_empty))
            {
                health[key] = val.clone();
            }
        }
    }
    let auto = docker["HostConfig"]["AutoRemove"] == true;
    ensure!(
        !auto || restart == "no",
        "AutoRemove cannot use a restart policy"
    );
    policy::validate(restart, &health)?;
    let stage = Stage::new(BASE)?;
    // Overlay probing, the flat fallback and user lookup can involve slow I/O.
    // The stage stays invisible until the image and name have been rechecked.
    overlay::create(&stage.0, src)?;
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
    let mut anonymous = vec![];
    let mut mappings = vec![];
    let mut destinations = std::collections::BTreeSet::new();
    for paths in [&config["Volumes"], &docker["Volumes"]]
        .into_iter()
        .filter_map(Value::as_object)
    {
        destinations.extend(paths.keys());
    }
    for path in destinations {
        if volumes
            .iter()
            .any(|v| resources::split(v).is_ok_and(|m| m.1 == path))
            || tmpfs.iter().any(|t| t.split(':').next() == Some(path))
        {
            continue;
        }
        ensure!(!docker.is_null(), "Supply a named volume for {path}");
        ensure!(
            path.starts_with('/') && !path.contains(':') && mappings.len() < 64,
            "Invalid anonymous volume"
        );
        mappings.push((format!("anon-{}", random_id()?), path));
    }
    caps.apply(&mut spec)?;
    if let Some(dir) = workdir {
        spec["process"]["cwd"] = json!(dir);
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
    spec["hostname"] = json!(
        docker["Hostname"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or(&id[..12])
    );
    if let Some(n) = docker["HostConfig"]["PidsLimit"]
        .as_i64()
        .filter(|n| *n > 0)
    {
        spec["linux"]["resources"]["pids"] = json!({"limit":n})
    }
    if !docker.is_null() {
        fs::write(
            stage.0.join("api-logs"),
            if docker["StdinOnce"] == true {
                "once"
            } else {
                "open"
            },
        )?;
        if auto {
            fs::write(stage.0.join("auto-remove"), "1")?;
        }
        let mut exposed = config["ExposedPorts"].clone();
        if let Some(items) = docker["ExposedPorts"].as_object() {
            for key in items.keys() {
                exposed[key] = json!({})
            }
        }
        write(
            &stage.0.join("api-config"),
            &json!({"Image":metadata["info"][0]["Id"],"Cmd":docker["Cmd"],"Entrypoint":docker["Entrypoint"],"ExposedPorts":exposed,"StdinOnce":docker["StdinOnce"]==true,"AutoRemove":auto,"User":user.map(String::as_str).or_else(||config["User"].as_str()).unwrap_or("")}),
        )?;
    }
    spec["linux"]["cgroupsPath"] = json!(format!("/hatch-core/{id}"));
    let _lock = catalog()?;
    snapshot.validate(image)?;
    ensure!(resolve(name)?.is_none(), "Name in use");
    let mut anonymous_mounts = Vec::new();
    for (name, path) in mappings {
        let base = Path::new(ROOT).join("volumes");
        mkdir(&base)?;
        let volume = base.join(&name);
        fs::DirBuilder::new().mode(0o700).create(&volume)?;
        anonymous.push(Stage(volume.clone()));
        fs::create_dir(volume.join("data"))?;
        fs::write(volume.join("anonymous-owner"), &id)?;
        anonymous_mounts.push(format!("{name}:{path}"));
    }
    volumes.extend(anonymous_mounts.iter().map(String::as_str));
    if !docker.is_null() && networks.contains(&"core-api-default") {
        let base = Path::new(ROOT).join("networks");
        let net = base.join("core-api-default");
        if !net.try_exists()? {
            mkdir(&base)?;
            let temp = Stage::new(base.to_str().unwrap())?;
            fs::write(temp.0.join("id"), random_id()?)?;
            fs::write(temp.0.join("bridge"), "1")?;
            fs::write(temp.0.join("ipv6"), "1")?;
            temp.commit(base.to_str().unwrap(), "core-api-default")?;
        }
        ensure!(
            net.join("bridge").is_file() && !net.join("egress").exists(),
            "Core API default network must be internal"
        );
    }
    let mounts = resources::attach(&id, &stage.0, &mut spec, &networks, &volumes, &tmpfs)?;
    let mut extra = Value::Null;
    let mut addr6 = json!("");
    let addr = if stage.0.join("bridge").exists() {
        let bridge = read(&stage.0.join("bridge"))?;
        addr6 = json!(bridge["address6"].as_str().unwrap_or(""));
        if let Some(list) = bridge["extra"].as_array().filter(|l| !l.is_empty()) {
            extra = list
                .iter()
                .map(|l| json!({"Name":l["Name"],"IPAddress":l["address"],"GlobalIPv6Address":l["address6"].as_str().unwrap_or("")}))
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
        &json!({"id":id,"name":name,"RestartPolicy":restart,"StopSignal":if stop_signal.is_null(){config["StopSignal"].clone()}else{stop_signal},"StopTimeout":stop_timeout,"StdinOpen":stdin,"Healthcheck":health,"LogMax":log_max,"image":image,"Labels":labels,"Project":project,"Service":service,"Folder":folder,"NetworkMode":networks.first().unwrap_or(&"none"),"Networks":extra,"Aliases":aliases,"IPAddress":addr,"GlobalIPv6Address":addr6,"Publish":publish.iter().map(|p|p.metadata()).collect::<Vec<_>>(),"Mounts":mounts,"created":logger::timestamp()?}),
    )?;
    stage.commit(BASE, &id)?;
    // The catalog now owns these volumes. Before commit Stage cleans failures.
    for mut volume in anonymous {
        volume.0.clear();
    }
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reject_retagged_or_exchanged_snapshot_even_with_same_id() -> Result<()> {
        let root = Stage::new("/tmp")?;
        let dir = root.0.join("image-dir");
        fs::create_dir(&dir)?;
        let data = json!({"ref":"example","info":[{"Id":"same"}]});
        write(&dir.join("image"), &data)?;
        let snapshot = Snapshot::open(dir.clone())?;
        snapshot.validate_path(&dir)?;
        write(
            &dir.join("image"),
            &json!({"ref":"different","info":[{"Id":"same"}]}),
        )?;
        assert!(snapshot.validate_path(&dir).is_err());
        fs::rename(&dir, root.0.join("old"))?;
        fs::create_dir(&dir)?;
        write(&dir.join("image"), &data)?;
        assert!(snapshot.validate_path(&dir).is_err());
        Ok(())
    }

    #[test]
    fn local_base_is_independent_verified_and_pinned() -> Result<()> {
        let temp = Stage::new("/tmp")?;
        let source = temp.0.join("source");
        let blobs = source.join("blobs/sha256");
        let dest = temp.0.join("pinned");
        let cache = temp.0.join("cache");
        let image = temp.0.join("image");
        mkdir(&image)?;
        mkdir(&blobs)?;
        mkdir(&dest)?;
        let store = |data: &[u8]| -> Result<Value> {
            let id = format!("{:x}", Sha256::digest(data));
            fs::write(blobs.join(&id), data)?;
            Ok(json!({"digest":format!("sha256:{id}"), "size":data.len()}))
        };
        let layer = store(b"base")?;
        let id = digest(&layer)?;
        let diffs = json!([layer["digest"]]);
        let config = store(&serde_json::to_vec(&json!({"rootfs":{"diff_ids":diffs}}))?)?;
        let manifest = json!({"config":config,"layers":[layer]});
        let desc = store(&serde_json::to_vec(&manifest)?)?;
        write(
            &image.join("image"),
            &json!({"manifest":digest(&desc)?,"info":[{"Id":config["digest"]}]}),
        )?;
        write(&image.join("layers"), &json!([&id[..32]]))?;
        assert_eq!(copy_layout(&source, &desc, &manifest, &cache)?.len(), 3);
        let sha = cache.join("sha256");
        fs::write(blobs.join(id), b"edit")?;
        assert_eq!(fs::read(sha.join(id))?, b"base");
        fs::write(sha.join(id), b"oops")?;
        assert!(pin_base(&image, &sha, &dest).is_err());
        assert!(fs::read_dir(&dest)?.next().is_none());
        fs::write(sha.join(id), b"base")?;
        let (parts, ids) = pin_base(&image, &sha, &dest)?;
        assert_eq!(parts, vec![layer.clone()]);
        assert_eq!(json!(ids), diffs);
        fs::remove_file(sha.join(id))?;
        assert_eq!(fs::read(dest.join(id))?, b"base");
        Ok(())
    }
    #[test]
    fn flat_preflight_does_not_follow_symlinks_or_allow_whiteouts() -> Result<()> {
        let temp = Stage::new("/tmp")?;
        let root = temp.0.join("rootfs");
        mkdir(&root)?;
        let link = root.join("link");
        std::os::unix::fs::symlink("/", &link)?;
        check_flat(&root)?;
        assert!(check_flat(&link).is_err());
        let reserved = root.join(".wh.original");
        fs::write(&reserved, b"")?;
        assert!(check_flat(&root).is_err());
        fs::remove_file(reserved)?;
        let _socket = std::os::unix::net::UnixListener::bind(root.join("socket"))?;
        assert!(check_flat(&root).is_err());
        Ok(())
    }

    #[test]
    fn synthetic_base_is_bound_to_legacy_config_and_id() -> Result<()> {
        let temp = Stage::new("/tmp")?;
        let root = temp.0.join("root");
        let layout = temp.0.join("layout");
        let image = temp.0.join("image");
        let dest = temp.0.join("pinned");
        mkdir(&root)?;
        mkdir(&image)?;
        fs::write(root.join("sample"), "test")?;
        let cfg = json!({"Cmd":["cat", "/sample"]});
        builder::native::export_flat(&root, &layout, &cfg)?;
        let index = read(&layout.join("index.json"))?;
        let desc = &index["manifests"][0];
        let manifest = blob(&layout, desc)?;
        let id = digest(&manifest["layers"][0])?;
        let cache = layout.join("blobs/sha256");
        write(&image.join("layers"), &json!([&id[..32]]))?;
        write(
            &image.join("migrated-oci"),
            &json!({
                "source": "legacy", "config": manifest["config"]["digest"], "manifest": digest(desc)?
            }),
        )?;
        let info = image.join("image");
        write(&info, &json!({"info":[{"Id":"wrong","Config":cfg}]}))?;
        assert!(pin_base(&image, &cache, &dest).is_err());
        write(&info, &json!({"info":[{"Id":"legacy","Config":{}}]}))?;
        assert!(pin_base(&image, &cache, &dest).is_err());
        write(&info, &json!({"info":[{"Id":"legacy","Config":cfg}]}))?;
        assert_eq!(pin_base(&image, &cache, &dest)?.0.len(), 1);
        assert!(dest.join(id).is_file());
        Ok(())
    }
    #[test]
    fn credential_scope() {
        let data = json!({"registry":"r.test","username":"user","password":"secret"});
        assert!(wincred("r.test/a/b", &data).is_ok());
        for name in ["a/b", "r.test.evil/app", "r.test:5000/app", "ubuntu"] {
            assert!(wincred(name, &data).is_err());
        }
    }
    #[test]
    fn choose_platform() {
        let mut index = json!({"manifests":[{"platform":{"os":"linux","architecture":"arm64"}},{"platform":{"os":"linux","architecture":"amd64"}}]});
        assert_eq!(select(&index, None).unwrap(), &index["manifests"][1]);
        index["manifests"][0]["platform"]["architecture"] = json!("amd64");
        assert!(select(&index, None).is_err());
        assert!(digest(&json!({"digest":"sha256:../bad"})).is_err());
    }
}
