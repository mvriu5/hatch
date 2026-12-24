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
pub struct Recipe {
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
            context: PathBuf::new(),
            dockerfile: None,
            args: vec![],
            target: None,
        };
        let mut it = args.iter().peekable();
        while it.peek().is_some_and(|a| a.starts_with('-')) {
            let flag = it.next().unwrap();
            if flag == "--" {
                break;
            }
            let value = it
                .next()
                .with_context(|| format!("Missing value for {flag}"))?;
            match flag.as_str() {
                "-t" | "--tag" => tag = Some(value.clone()),
                "-f" | "--file" => recipe.dockerfile = Some(value.clone()),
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
        .join(recipe.dockerfile.as_deref().unwrap_or("Dockerfile"))
        .canonicalize()
        .context("Expected a local Dockerfile")?;
    ensure!(file.is_file(), "Expected a local Dockerfile");
    let folder = file.parent().context("Invalid Dockerfile")?;
    let name = file
        .file_name()
        .and_then(|n| n.to_str())
        .context("Invalid Dockerfile name")?;
    mkdir(Path::new(ROOT))?;
    mkdir(Path::new(LIVE))?;
    let tmp = Stage::new(ROOT)?;
    let runtime = Stage::new(LIVE)?;
    let (_cache, state) = cache::builds()?;
    let socket = runtime.0.join("build.sock");
    let address = format!("unix://{}", socket.display());
    let layout = tmp.0.join("layout");
    let mut client = tool("buildctl")?;
    let mut worker = Worker(
        tool("buildkitd")?
            .args(["--addr", &address, "--root"])
            .arg(state)
            .args([
                "--containerd-worker=false",
                "--oci-worker=true",
                "--oci-worker-binary",
                isolated::CRUN,
                "--oci-worker-gc",
                "--oci-worker-gc-keepstorage",
                "2000,2000,10000",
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
    let opts = recipe
        .args
        .iter()
        .map(|(k, v)| format!("build-arg:{k}={v}"))
        .chain(recipe.target.iter().map(|t| format!("target={t}")))
        .flat_map(|o| ["--opt".to_owned(), o]);
    if registry::dir().join("config.json").is_file() {
        client.env("DOCKER_CONFIG", registry::dir());
    }
    client.current_dir(context).args([
        "--addr",
        &address,
        "build",
        "--frontend",
        "dockerfile.v0",
        "--local",
        "context=.",
        "--local",
        &format!("dockerfile={}", folder.display()),
        "--opt",
        &format!("filename={name}"),
        "--opt",
        "platform=linux/amd64",
        "--output",
        &format!("type=oci,tar=false,dest={},name={image}", layout.display()),
    ]);
    check(client.args(opts))?;
    drop(worker);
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
        if id.is_string() && read(&old.join("image"))?["info"][0]["Id"] == *id {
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
