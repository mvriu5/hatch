//! A private writable layer above a shared image. The overlay is only mounted
//! inside the mount namespace of one crun process, so it disappears with the
//! container. Nothing has to be unmounted or restored after a WSL restart.
use super::*;
use std::{
    ffi::CString,
    os::unix::fs::{MetadataExt, PermissionsExt, chown},
};

struct Layer {
    /// Relative layer names keep the mount options below one page.
    base: CString,
    home: CString,
    target: CString,
    options: CString,
}
/// The read-only parts of an image from top to bottom, relative to LAYERS.
fn lowers(image: &Path) -> Result<Vec<String>> {
    let Some(mut names) = layers::of(image)? else {
        let root = image.join("rootfs");
        ensure!(root.is_dir(), "Image layer missing");
        return Ok(vec![root.to_str().context("Invalid path")?.to_owned()]);
    };
    ensure!(
        names
            .iter()
            .all(|n| Path::new(layers::LAYERS).join(n).is_dir()),
        "Image layer missing"
    );
    names.reverse();
    Ok(names)
}
/// Directories that hold the files of an image.
pub fn parts(image: &Path) -> Result<Vec<PathBuf>> {
    Ok(lowers(image)?
        .into_iter()
        .map(|n| Path::new(layers::LAYERS).join(n))
        .collect())
}
fn layer(dir: &Path) -> Result<Option<Layer>> {
    if !dir.join("lower").try_exists()? {
        return Ok(None);
    }
    let image = fs::read_to_string(dir.join("lower"))?;
    ensure!(identity::full_id(&image), "Invalid image layer");
    let lower = lowers(&Path::new(IMAGES).join(image))?.join(":");
    // Flattened images use an absolute path and may predate this directory.
    let base = if Path::new(layers::LAYERS).is_dir() {
        layers::LAYERS
    } else {
        "/"
    };
    Ok(Some(Layer {
        base: CString::new(base)?,
        home: CString::new(dir.to_str().context("Invalid path")?)?,
        target: CString::new(dir.join("rootfs").to_str().context("Invalid path")?)?,
        options: CString::new(format!(
            "lowerdir={},upperdir={},workdir={}",
            lower,
            dir.join("upper").display(),
            dir.join("work").display()
        ))?,
    }))
}
/// Only raw system calls on prepared strings. This also runs between fork and exec.
fn mount(layer: &Layer) -> std::io::Result<()> {
    // SAFETY: all pointers are NUL-terminated strings owned by the caller or
    // null for ignored fields. The caller is a disposable thread or child.
    let ok = unsafe {
        libc::unshare(libc::CLONE_NEWNS) == 0
            && libc::mount(
                std::ptr::null(),
                c"/".as_ptr(),
                std::ptr::null(),
                libc::MS_REC | libc::MS_SLAVE,
                std::ptr::null(),
            ) == 0
            && libc::chdir(layer.base.as_ptr()) == 0
            && libc::mount(
                c"overlay".as_ptr(),
                layer.target.as_ptr(),
                c"overlay".as_ptr(),
                0,
                layer.options.as_ptr().cast(),
            ) == 0
            && libc::chdir(layer.home.as_ptr()) == 0
    };
    if ok {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}
/// Mount the root filesystem for this crun process and its container only.
pub fn attach(cmd: &mut Command, dir: &Path) -> Result<()> {
    if let Some(layer) = layer(dir)? {
        // SAFETY: the forked child only runs system calls on strings it owns.
        unsafe {
            cmd.pre_exec(move || mount(&layer));
        }
    }
    Ok(())
}
/// Run a change against the merged root filesystem of a stopped container.
pub fn with<T: Send>(dir: &Path, change: impl FnOnce() -> Result<T> + Send) -> Result<T> {
    match layer(dir)? {
        Some(layer) => mounted(layer, change),
        None => change(),
    }
}
/// Read a stack of layers before it belongs to an image.
pub fn view<T: Send>(
    names: &[String],
    stage: &Path,
    look: impl FnOnce(&Path) -> Result<T> + Send,
) -> Result<T> {
    let (root, empty) = (stage.join("view"), stage.join("empty"));
    fs::create_dir(&root)?;
    fs::create_dir(&empty)?;
    let stack = names.iter().rev().cloned().collect::<Vec<_>>().join(":");
    let layer = Layer {
        base: CString::new(layers::LAYERS)?,
        home: c"/".into(),
        target: CString::new(root.to_str().context("Invalid path")?)?,
        // A read-only overlay needs at least two layers.
        options: CString::new(format!("lowerdir={stack}:{}", empty.display()))?,
    };
    mounted(layer, || look(&root))
}
fn mounted<T: Send>(layer: Layer, change: impl FnOnce() -> Result<T> + Send) -> Result<T> {
    std::thread::scope(|scope| {
        scope
            .spawn(move || {
                mount(&layer).context("Overlay mount failed")?;
                change()
            })
            .join()
            .unwrap_or_else(|_| Err(anyhow::anyhow!("Overlay thread failed")))
    })
}
/// Images without an entry for / unpack to a private directory. Every other
/// user would then be locked out of the container root.
pub fn root_mode(mode: u32) -> u32 {
    if mode & 0o7777 == 0o700 {
        0o755
    } else {
        mode & 0o7777
    }
}
pub fn fix_root(root: &Path) -> Result<()> {
    let mode = fs::metadata(root)?.permissions().mode();
    fs::set_permissions(root, fs::Permissions::from_mode(root_mode(mode)))?;
    Ok(())
}
/// Prepare the private upper and work directories. When the caller mounts
/// immediately via with(), it can skip the container mount probe.
pub fn prepare(stage: &Path, image: &Path) -> Result<()> {
    let source = parts(image)?.remove(0);
    let meta = fs::metadata(&source)?;
    for name in ["rootfs", "upper", "work"] {
        fs::create_dir(stage.join(name))?;
    }
    let upper = stage.join("upper");
    chown(&upper, Some(meta.uid()), Some(meta.gid()))?;
    fs::set_permissions(&upper, fs::Permissions::from_mode(root_mode(meta.mode())))?;
    let id = image
        .file_name()
        .and_then(|n| n.to_str())
        .context("Invalid image")?;
    fs::write(stage.join("lower"), id)?;
    Ok(())
}
pub fn create(stage: &Path, image: &Path) -> Result<()> {
    prepare(stage, image)?;
    match with(stage, || Ok(())) {
        Ok(()) => return Ok(()),
        Err(e) if layers::of(image)?.is_some() => return Err(e),
        Err(_) => {}
    }
    // Filesystems without overlay support keep the previous full copy.
    fs::remove_file(stage.join("lower"))?;
    for name in ["rootfs", "upper", "work"] {
        fs::remove_dir_all(stage.join(name))?;
    }
    check(
        Command::new("/usr/bin/cp")
            .args(["-a", "--reflink=auto"])
            .arg(parts(image)?.remove(0))
            .arg(stage.join("rootfs")),
    )?;
    fix_root(&stage.join("rootfs"))
}
pub fn users(image: &str) -> Result<bool> {
    for dir in dirs(BASE)? {
        if fs::read_to_string(dir.join("lower")).is_ok_and(|id| id == image) {
            return Ok(true);
        }
    }
    Ok(false)
}
/// Delete an untagged image after its last container is gone.
pub fn collect(image: &str) -> Result<()> {
    ensure!(identity::full_id(image), "Invalid image layer");
    let mut retired = vec![];
    let _guard = catalog()?;
    let dir = Path::new(IMAGES).join(image);
    if dir.is_dir() && read(&dir.join("image"))?["ref"].is_null() && !users(image)? {
        let trash = Stage(Path::new(IMAGES).join(format!(".removed-{image}")));
        fs::rename(dir, &trash.0)?;
        retired.push(trash);
        layers::collect(&mut retired)?;
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn open_private_roots_only() {
        assert_eq!(root_mode(0o40700), 0o755);
        assert_eq!(root_mode(0o40755), 0o755);
        assert_eq!(root_mode(0o41777), 0o1777);
        assert_eq!(root_mode(0o40750), 0o750);
    }
}
