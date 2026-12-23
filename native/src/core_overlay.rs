//! A private writable layer above a shared image. The overlay is only mounted
//! inside the mount namespace of one crun process, so it disappears with the
//! container. Nothing has to be unmounted or restored after a WSL restart.
use super::*;
use std::{
    ffi::CString,
    os::unix::fs::{MetadataExt, PermissionsExt, chown},
};

struct Layer {
    target: CString,
    options: CString,
}
fn layer(dir: &Path) -> Result<Option<Layer>> {
    if !dir.join("lower").try_exists()? {
        return Ok(None);
    }
    let image = fs::read_to_string(dir.join("lower"))?;
    ensure!(identity::full_id(&image), "Invalid image layer");
    let lower = Path::new(IMAGES).join(image).join("rootfs");
    ensure!(lower.is_dir(), "Image layer missing");
    Ok(Some(Layer {
        target: CString::new(dir.join("rootfs").to_str().context("Invalid path")?)?,
        options: CString::new(format!(
            "lowerdir={},upperdir={},workdir={}",
            lower.display(),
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
            && libc::mount(
                c"overlay".as_ptr(),
                layer.target.as_ptr(),
                c"overlay".as_ptr(),
                0,
                layer.options.as_ptr().cast(),
            ) == 0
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
    let Some(layer) = layer(dir)? else {
        return change();
    };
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
pub fn create(stage: &Path, image: &Path) -> Result<()> {
    let source = image.join("rootfs");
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
    if with(stage, || Ok(())).is_ok() {
        return Ok(());
    }
    // Filesystems without overlay support keep the previous full copy.
    fs::remove_file(stage.join("lower"))?;
    for name in ["rootfs", "upper", "work"] {
        fs::remove_dir_all(stage.join(name))?;
    }
    check(
        Command::new("/usr/bin/cp")
            .args(["-a", "--reflink=auto"])
            .arg(source)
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
    let _guard = catalog()?;
    let dir = Path::new(IMAGES).join(image);
    if dir.is_dir() && read(&dir.join("image"))?["ref"].is_null() && !users(image)? {
        let trash = Stage(Path::new(IMAGES).join(format!(".removed-{image}")));
        fs::rename(dir, &trash.0)?;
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
