//! Export one local Dockerfile directly to an OCI layout using an isolated
//! BuildKit worker. No shared daemon, image namespace or long-lived socket.
use super::*;
struct Worker(std::process::Child);
impl Drop for Worker {
    fn drop(&mut self) {
        if !matches!(self.0.try_wait(), Ok(Some(_))) {
            // SAFETY: this is our unreaped child, so its PID cannot be reused.
            unsafe {
                libc::kill(self.0.id() as i32, libc::SIGTERM);
            }
            for _ in 0..100 {
                if matches!(self.0.try_wait(), Ok(Some(_))) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            let _ = self.0.kill();
        }
        let _ = self.0.wait();
    }
}
pub(crate) fn tool(name: &str) -> Result<Command> {
    for path in [
        "/usr/bin",
        "/usr/local/bin",
        "/opt/hatch/buildkit/bin",
        "/opt/hatch/tools-2.4.4/bin",
    ] {
        let p = Path::new(path).join(name);
        if p.is_file() {
            return Ok(Command::new(p));
        }
    }
    anyhow::bail!("Install BuildKit ({name} missing)")
}
pub fn build(image: &str, context: &Path) -> Result<()> {
    ensure!(
        !image.is_empty()
            && !image.starts_with('-')
            && image
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-:/".contains(&b)),
        "Invalid target tag"
    );
    let context = context.canonicalize()?;
    ensure!(
        context.join("Dockerfile").is_file(),
        "Expected a local Dockerfile"
    );
    ensure!(
        image::find(image).is_err(),
        "Tag already exists. Use a fresh tag"
    );
    mkdir(Path::new(ROOT))?;
    mkdir(Path::new(LIVE))?;
    let tmp = Stage::new(ROOT)?;
    let runtime = Stage::new(LIVE)?;
    let socket = runtime.0.join("build.sock");
    let address = format!("unix://{}", socket.display());
    let layout = tmp.0.join("layout");
    let mut client = tool("buildctl")?;
    let mut worker = Worker(
        tool("buildkitd")?
            .args(["--addr", &address, "--root"])
            .arg(tmp.0.join("state"))
            .args([
                "--containerd-worker=false",
                "--oci-worker=true",
                "--oci-worker-binary",
                isolated::CRUN,
                "--oci-worker-snapshotter=native",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()?,
    );
    for _ in 0..400 {
        ensure!(worker.0.try_wait()?.is_none(), "BuildKit worker exited");
        if socket.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    ensure!(socket.exists(), "BuildKit startup timed out");
    check(client.current_dir(context).args([
        "--addr",
        &address,
        "build",
        "--frontend",
        "dockerfile.v0",
        "--local",
        "context=.",
        "--local",
        "dockerfile=.",
        "--opt",
        "platform=linux/amd64",
        "--output",
        &format!("type=oci,tar=false,dest={},name={image}", layout.display()),
    ]))?;
    drop(worker);
    let index = read(&layout.join("index.json"))?;
    let entries = index["manifests"]
        .as_array()
        .context("Missing build output")?;
    ensure!(entries.len() == 1, "Expected a single build result");
    let mut desc = entries[0].clone();
    desc["annotations"] = json!({"org.opencontainers.image.ref.name":"core"});
    write(
        &layout.join("index.json"),
        &json!({"schemaVersion":2,"manifests":[desc]}),
    )?;
    image::import(
        image,
        Some((layout.to_str().context("Invalid path")?, "core")),
    )
}
