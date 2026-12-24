//! Registry access through skopeo. Credentials live in one file that only
//! root can read. They are only sent to the registry they were entered for.
use super::*;

const HUB: &str = "docker.io";
/// BuildKit looks for this name instead.
const HUB_LEGACY: &str = "https://index.docker.io/v1/";

/// Uses the Docker client format, so BuildKit can read it as well.
pub fn dir() -> PathBuf {
    Path::new(ROOT).join("auth")
}
fn file() -> PathBuf {
    dir().join("config.json")
}
pub fn skopeo() -> Result<Command> {
    let local = Path::new("/opt/hatch/registry");
    if Path::new("/usr/bin/skopeo").is_file() {
        return Ok(Command::new("/usr/bin/skopeo"));
    }
    let binary = local.join("usr/bin/skopeo");
    ensure!(
        binary.is_file(),
        "Run scripts/install-registry.sh or install skopeo"
    );
    let mut cmd = Command::new(binary);
    cmd.env("LD_LIBRARY_PATH", local.join("usr/lib/x86_64-linux-gnu"));
    if !Path::new("/etc/containers/policy.json").exists() {
        cmd.arg("--policy")
            .arg(local.join("etc/containers/policy.json"));
    }
    Ok(cmd)
}
fn host(raw: &str) -> Result<&str> {
    ensure!(
        !raw.is_empty()
            && !raw.starts_with('-')
            && raw
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-:".contains(&b)),
        "Use a registry name such as ghcr.io"
    );
    Ok(match raw {
        "index.docker.io" | "registry-1.docker.io" => HUB,
        other => other,
    })
}
/// The credential file, if it has an entry for this registry.
pub fn credentials(name: &str) -> Result<Option<PathBuf>> {
    let path = file();
    if !path.try_exists()? {
        return Ok(None);
    }
    Ok(read(&path)?["auths"].get(host(name)?).map(|_| path))
}
pub fn login(args: &[String]) -> Result<()> {
    let mut registry = None;
    let mut options = vec![];
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-u" | "--username" => options.extend([
                "--username".into(),
                it.next().context("Missing user")?.clone(),
            ]),
            "--password-stdin" => options.push(a.clone()),
            "-p" | "--password" => anyhow::bail!(
                "A password argument is visible to other programs. Use --password-stdin"
            ),
            a if registry.is_none() => registry = Some(host(a)?),
            _ => anyhow::bail!("Use login [REGISTRY] [-u USER] [--password-stdin]"),
        }
    }
    let registry = registry.unwrap_or(HUB);
    mkdir(&dir())?;
    let status = skopeo()?
        .args(["login", "--authfile"])
        .arg(file())
        .args(options)
        .arg(registry)
        .status()?;
    ensure!(status.success(), "Login to {registry} failed");
    fs::set_permissions(file(), std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    if registry == HUB {
        let mut data = read(&file())?;
        data["auths"][HUB_LEGACY] = data["auths"][HUB].clone();
        write(&file(), &data)?;
    }
    Ok(())
}
pub fn logout(args: &[String]) -> Result<()> {
    ensure!(args.len() <= 1, "Use logout [REGISTRY]");
    let registry = host(args.first().map_or(HUB, String::as_str))?;
    ensure!(
        credentials(registry)?.is_some(),
        "Not logged in to {registry}"
    );
    let mut data = read(&file())?;
    let entries = data["auths"]
        .as_object_mut()
        .context("Invalid credential file")?;
    entries.remove(registry);
    if registry == HUB {
        entries.remove(HUB_LEGACY);
    }
    write(&file(), &data)?;
    println!("Removed credentials for {registry}");
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn registry_names() {
        assert_eq!(host("index.docker.io").unwrap(), HUB);
        assert_eq!(host("localhost:5000").unwrap(), "localhost:5000");
        for bad in ["", "-x", "https://ghcr.io", "a/b", "user@host"] {
            assert!(host(bad).is_err(), "{bad}");
        }
    }
}
