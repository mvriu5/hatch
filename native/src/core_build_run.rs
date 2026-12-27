//! RUN mounts are materialized outside the exported root. Only the transient
//! OCI config sees the host paths; never include secret contents in that config.
use super::*;
use std::os::unix::fs::{MetadataExt, PermissionsExt, chown};

enum Source {
    Bind {
        stage: Option<usize>,
        source: PathBuf,
        writable: bool,
    },
    Tmpfs {
        size: u64,
    },
    Secret {
        id: String,
        required: bool,
    },
    Cache {
        id: String,
        locked: bool,
        readonly: bool,
    },
}
struct Mount {
    target: PathBuf,
    source: Source,
    mode: u32,
    uid: u32,
    gid: u32,
}
fn component(s: &str) -> bool {
    !matches!(s, "" | "." | "..")
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-+@".contains(&b))
}
fn size(raw: &str) -> Result<u64> {
    let raw = raw.trim_end_matches(['b', 'B']);
    let (value, scale) = match raw.as_bytes().last() {
        Some(b'k' | b'K') => (&raw[..raw.len() - 1], 1024),
        Some(b'm' | b'M') => (&raw[..raw.len() - 1], 1024 * 1024),
        Some(b'g' | b'G') => (&raw[..raw.len() - 1], 1024 * 1024 * 1024),
        _ => (raw, 1),
    };
    value
        .parse::<u64>()?
        .checked_mul(scale)
        .filter(|v| *v > 0)
        .context("Invalid tmpfs size")
}
impl Mount {
    fn parse(raw: &str) -> Result<Self> {
        let mut options = BTreeMap::new();
        for field in raw.split(',') {
            let (name, value) = field.split_once('=').unwrap_or((field, "true"));
            let name = match name {
                "dst" | "destination" => "target",
                "src" => "source",
                "readonly" => "ro",
                "readwrite" => "rw",
                _ => name,
            };
            ensure!(
                !value.is_empty()
                    && (field.contains('=') || matches!(name, "ro" | "rw" | "required"))
                    && options.insert(name, value).is_none(),
                "Invalid or duplicate RUN mount field: {name}"
            );
        }
        let kind = options.remove("type").unwrap_or("bind");
        let target = options.remove("target");
        let target = if kind == "secret" && target.is_none() {
            format!(
                "/run/secrets/{}",
                options
                    .get("id")
                    .context("Secret requires an id or target")?
            )
        } else {
            target.context("RUN mount requires target")?.to_owned()
        };
        let tail = target
            .strip_prefix('/')
            .context("RUN mounts require absolute targets")?;
        ensure!(
            tail.split('/').all(component)
                && !matches!(tail.split('/').next(), Some("proc" | "sys" | "dev"))
                && !matches!(
                    tail,
                    "run" | "etc" | "bin" | "sbin" | "lib" | "lib64" | "usr"
                ),
            "Invalid or protected RUN mount target"
        );
        let mut mode = 0;
        let mut uid = 0;
        let mut gid = 0;
        if kind == "cache" || kind == "secret" {
            mode = u32::from_str_radix(
                options
                    .remove("mode")
                    .unwrap_or(if kind == "secret" { "0400" } else { "0755" }),
                8,
            )?;
            uid = options.remove("uid").unwrap_or("0").parse::<u32>()?;
            gid = options.remove("gid").unwrap_or("0").parse::<u32>()?;
            ensure!(
                mode <= 0o777 && uid != u32::MAX && gid != u32::MAX,
                "Invalid mount owner or mode"
            );
        }
        let source = match kind {
            "tmpfs" => Source::Tmpfs {
                size: size(options.remove("size").unwrap_or("64m"))?,
            },
            "secret" => {
                let id = options
                    .remove("id")
                    .unwrap_or_else(|| tail.rsplit('/').next().unwrap());
                ensure!(component(id), "Invalid secret id");
                Source::Secret {
                    id: id.into(),
                    required: options.remove("required").unwrap_or("false").parse()?,
                }
            }
            "cache" => {
                let id = options.remove("id").unwrap_or(&target);
                ensure!(
                    id.len() <= 512 && !id.contains(['\\', '$', '"', '\'']),
                    "Invalid cache id"
                );
                let sharing = options.remove("sharing").unwrap_or("shared");
                ensure!(
                    matches!(sharing, "locked" | "shared"),
                    "Unsupported cache sharing mode"
                );
                Source::Cache {
                    id: id.into(),
                    locked: sharing == "locked",
                    readonly: options.remove("ro").unwrap_or("false").parse()?,
                }
            }
            "bind" => {
                let source = options.remove("source").unwrap_or(".");
                ensure!(
                    !source.contains(['\\', '$', '"', '\''])
                        && !source.split('/').any(|s| s == ".."),
                    "Invalid RUN bind source"
                );
                let stage = options
                    .remove("from")
                    .map(str::parse::<usize>)
                    .transpose()?;
                let writable = if let Some(ro) = options.remove("ro") {
                    !ro.parse::<bool>()?
                } else {
                    options.remove("rw").unwrap_or("false").parse()?
                };
                Source::Bind {
                    stage,
                    source: source.trim_start_matches('/').into(),
                    writable,
                }
            }
            _ => anyhow::bail!("Unsupported RUN mount type"),
        };
        ensure!(options.is_empty(), "Unsupported RUN mount option");
        Ok(Self {
            target: target.into(),
            source,
            mode,
            uid,
            gid,
        })
    }
    fn apply_owner(&self, path: &Path) -> Result<()> {
        if self.uid != 0 || self.gid != 0 {
            chown(path, Some(self.uid), Some(self.gid))?;
        }
        fs::set_permissions(path, fs::Permissions::from_mode(self.mode))?;
        Ok(())
    }
}
fn parse(flags: &[String]) -> Result<Vec<Mount>> {
    let mut network = false;
    let mut mounts: Vec<Mount> = Vec::new();
    for flag in flags {
        if flag == "--network=none" && !network {
            network = true;
            continue;
        }
        let m = Mount::parse(
            flag.strip_prefix("--mount=")
                .context("Unsupported RUN option")?,
        )?;
        ensure!(
            mounts.len() < 64
                && mounts
                    .iter()
                    .all(|other| !m.target.starts_with(&other.target)
                        && !other.target.starts_with(&m.target)),
            "Too many or overlapping RUN mounts"
        );
        mounts.push(m);
    }
    Ok(mounts)
}
pub(super) fn validate(flags: &[String]) -> Result<()> {
    parse(flags).map(|_| ())
}
fn bind(src: &Path, target: &Path, readonly: bool) -> Value {
    json!({"source":src,"destination":target,"type":"bind","options":["bind","nodev","nosuid","noexec",if readonly{"ro"}else{"rw"}]})
}

/// Placeholders must not replace pre-existing files in the image. On success
/// remove only inodes created here, walking the path again after untrusted RUN.
#[derive(Default)]
struct Targets(Vec<(PathBuf, u64, u64)>);
impl Targets {
    fn prepare(&mut self, root: &Path, target: &Path, file: bool) -> Result<()> {
        let relative = target.strip_prefix("/")?;
        let mut path = PathBuf::new();
        for part in relative.components() {
            path.push(part);
            let dest = checked(root, &path)?;
            let leaf = file && path == relative;
            if dest.try_exists()? {
                ensure!(
                    if leaf { dest.is_file() } else { dest.is_dir() },
                    "Wrong RUN mount target type"
                );
                continue;
            }
            if leaf {
                File::create_new(&dest)?;
            } else {
                fs::create_dir(&dest)?;
            }
            let m = fs::symlink_metadata(&dest)?;
            self.0.push((path.clone(), m.dev(), m.ino()));
        }
        Ok(())
    }
    fn clean(self, root: &Path) -> Result<()> {
        for (relative, dev, ino) in self.0.into_iter().rev() {
            let dest = checked(root, &relative)?;
            let m = match fs::symlink_metadata(&dest) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                result => result?,
            };
            if (m.dev(), m.ino()) != (dev, ino) {
                continue;
            }
            if m.is_file() && m.len() == 0 {
                fs::remove_file(dest)?;
            } else if m.is_dir() && fs::read_dir(&dest)?.next().is_none() {
                fs::remove_dir(dest)?;
            }
        }
        Ok(())
    }
}

fn cache_dir(scope: &Path, id: &str) -> PathBuf {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    hash.update(scope.as_os_str().as_encoded_bytes());
    hash.update([0]);
    hash.update(id.as_bytes());
    cache::dir()
        .join("mounts")
        .join(format!("{:x}", hash.finalize()))
}

/// Acquire locks in digest order, even for RUNs that list caches in opposite
/// orders. The lock inode sits outside the directory writable by the guest.
fn cache_locks(scope: &Path, mounts: &[Mount]) -> Result<Vec<File>> {
    let mut caches = BTreeMap::new();
    for m in mounts {
        if let Source::Cache { id, locked, .. } = &m.source {
            ensure!(
                caches.insert(cache_dir(scope, id), (m, *locked)).is_none(),
                "Duplicate RUN cache id"
            );
        }
    }
    let mut locks = vec![];
    for (folder, (m, locked)) in caches {
        mkdir(&folder)?;
        let lock = File::open(&folder)?;
        let path = folder.join("data");
        if locked || !path.try_exists()? {
            lock.lock()?;
            if !path.try_exists()? {
                fs::create_dir(&path)?;
                m.apply_owner(&path)?;
            }
            if !locked {
                lock.lock_shared()?;
            }
        } else {
            lock.lock_shared()?;
        }
        ensure!(
            fs::symlink_metadata(&path)?.is_dir(),
            "Invalid cache directory"
        );
        locks.push(lock);
    }
    Ok(locks)
}
fn secret(source: &Path, dest: &Path) -> Result<()> {
    const MAX: u64 = 512 * 1024;
    let input = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(source)?;
    let meta = input.metadata()?;
    ensure!(
        meta.is_file() && meta.len() <= MAX,
        "Expected a secret file up to 512 KiB"
    );
    let mut out = OpenOptions::new()
        .write(true)
        .mode(0o600)
        .create_new(true)
        .open(dest)?;
    ensure!(
        std::io::copy(&mut input.take(MAX + 1), &mut out)? <= MAX,
        "Secret exceeds 512 KiB"
    );
    Ok(())
}

pub(super) fn run(
    tmp: &Path,
    cfg: &Value,
    args: Vec<String>,
    mut env: BTreeMap<String, String>,
    flags: &[String],
    cx: &Inputs<'_>,
) -> Result<()> {
    let root = tmp.join("rootfs");
    let raw = cfg["User"]
        .as_str()
        .filter(|u| !u.is_empty())
        .unwrap_or("0");
    let (user, home) = process::user(&root, raw)?;
    env.entry("HOME".into())
        .or_insert_with(|| home.unwrap_or_else(|| "/".into()));
    let mut spec: Value = serde_json::from_str(include_str!("core_spec.json"))?;
    let id = random_id()?;
    let env: Vec<_> = env.into_iter().map(|(k, v)| format!("{k}={v}")).collect();
    spec["process"] = json!({"args":args,"env":env,"user":user,"cwd":cfg["WorkingDir"],"capabilities":{},"noNewPrivileges":true});
    let mounts = parse(flags)?;
    let outbound = cx.recipe.outbound && !flags.iter().any(|flag| flag == "--network=none");
    if outbound {
        ensure!(
            !mounts
                .iter()
                .any(|m| m.target.starts_with("/etc/resolv.conf")),
            "Reserved resolver target"
        );
    }
    let _locks = cache_locks(cx.source, &mounts)?;
    let mut targets = Targets::default();
    let mut temps = vec![];
    for mount in &mounts {
        let target = &mount.target;
        let mut file = false;
        let entry = match &mount.source {
            Source::Tmpfs { size } => {
                json!({"source":"tmpfs","destination":target,"type":"tmpfs","options":["nosuid","nodev","noexec","mode=1777",format!("size={size}")]})
            }
            Source::Cache { id, readonly, .. } => {
                bind(&cache_dir(cx.source, id).join("data"), target, *readonly)
            }
            Source::Secret { id, required } => {
                let Some(path) = cx.recipe.secrets.get(id) else {
                    ensure!(!required, "Missing required build secret {id}");
                    continue;
                };
                let scratch = Stage::new("/dev/shm")?;
                let temp = scratch.0.join("secret");
                secret(path, &temp)?;
                mount.apply_owner(&temp)?;
                temps.push(scratch);
                file = true;
                bind(&temp, target, true)
            }
            Source::Bind {
                stage,
                source,
                writable,
            } => {
                // Stage a filtered copy even for read-only mounts. RW changes
                // are discarded and can never write through into the context.
                let scratch = Stage::new(tmp.to_str().context("Invalid scratch path")?)?;
                let (base, ignore) = if let Some(stage) = stage {
                    (
                        cx.built
                            .get(stage)
                            .context("Missing RUN source stage")?
                            .root
                            .as_path(),
                        None,
                    )
                } else {
                    (cx.source, Some(cx.ignore))
                };
                let name = if source.as_os_str().is_empty() {
                    "."
                } else {
                    source.to_str().context("Invalid bind source")?
                };
                copy::apply(
                    base,
                    &scratch.0,
                    ignore,
                    "/",
                    "COPY",
                    &[],
                    &[name.to_owned()],
                    "/content",
                )?;
                // COPY can preserve links. Its result may be used as a host
                // bind source only when the top-level entry itself is real.
                let temp = checked(&scratch.0, Path::new("content"))?;
                file = temp.is_file();
                temps.push(scratch);
                bind(&temp, target, !writable)
            }
        };
        targets.prepare(&root, target, file)?;
        spec["mounts"]
            .as_array_mut()
            .context("Missing OCI mounts")?
            .push(entry);
    }
    image::validate(&spec)?;
    spec["root"]["readonly"] = json!(false);
    spec["linux"]["cgroupsPath"] = json!(format!("/hatch-core/{id}"));
    let _network = if outbound {
        targets.prepare(&root, Path::new("/etc/resolv.conf"), true)?;
        Some(network::Network::prepare(tmp, &id, &mut spec)?)
    } else {
        None
    };
    write(&tmp.join("config.json"), &spec)?;
    check(
        crun()
            .current_dir(tmp)
            .stdin(Stdio::null())
            .args(["run", &id]),
    )
    .context("Native RUN failed (no added capabilities)")?;
    targets.clean(&root)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    #[test]
    fn parse_mounts() -> Result<()> {
        let parsed = parse(&[
            "--mount=type=secret,id=token,required,uid=1000,gid=400,mode=0440".into(),
            "--mount=type=bind,from=0,source=/src,dst=/input".into(),
            "--mount=type=cache,id=rust,sharing=locked,target=/cache".into(),
            "--mount=type=tmpfs,target=/tmp,size=32MB".into(),
            "--network=none".into(),
        ])?;
        assert_eq!(parsed[0].target, Path::new("/run/secrets/token"));
        assert_eq!(
            (parsed[0].mode, parsed[0].uid, parsed[0].gid),
            (0o440, 1000, 400)
        );
        assert!(matches!(
            parsed[0].source,
            Source::Secret { required: true, .. }
        ));
        assert!(matches!(
            parsed[1].source,
            Source::Bind {
                stage: Some(0),
                writable: false,
                ..
            }
        ));
        assert!(matches!(
            parsed[2].source,
            Source::Cache { locked: true, .. }
        ));
        assert!(matches!(parsed[3].source, Source::Tmpfs { size: 33554432 }));
        Ok(())
    }
    #[test]
    fn reject_unsafe_or_unsupported_mounts() {
        for bad in [
            "--network=host",
            "--network=outbound",
            "--security=insecure",
            "--mount=type=secret,id=..",
            "--mount=type=secret,id=foo,mode=04755",
            "--mount=type=bind,target=/proc/self",
            "--mount=type=bind,target=/x,source=../bad",
            "--mount=type=bind,target=/x,dst=/y",
            "--mount=type=bind,target=/x,ro,rw",
            "--mount=type=tmpfs,size=0,target=/tmp",
            "--mount=type=cache,target=/tmp/../dev",
            "--mount=type=cache,target=/",
            "--mount=type=cache,target=/a,uid=4294967295",
            "--mount=type=secret,id=x,env=TOKEN",
            "--mount=type=ssh,target=/src",
        ] {
            assert!(validate(&[bad.to_owned()]).is_err(), "{bad}")
        }
        assert!(
            validate(&[
                "--mount=type=tmpfs,target=/tmp".into(),
                "--mount=target=/tmp/source".into()
            ])
            .is_err()
        );
    }
    #[test]
    fn scoped_cache_and_staging() -> Result<()> {
        let tmp = Stage::new("/tmp")?;
        let root = &tmp.0;
        assert_ne!(
            cache_dir(Path::new("/one"), "shared"),
            cache_dir(Path::new("/two"), "shared")
        );
        assert!(cache_dir(root, "../../danger").starts_with(cache::dir().join("mounts")));
        let mut targets = Targets::default();
        fs::write(root.join("keep"), "original")?;
        targets.prepare(root, Path::new("/keep"), true)?;
        targets.prepare(root, Path::new("/run/secrets/key"), true)?;
        targets.prepare(root, Path::new("/created"), false)?;
        fs::write(root.join("created/output"), "result")?;
        symlink("/tmp", root.join("bad"))?;
        assert!(
            targets
                .prepare(root, Path::new("/bad/escape"), true)
                .is_err()
        );
        targets.clean(root)?;
        assert!(!root.join("run").exists());
        assert_eq!(fs::read(root.join("keep"))?, b"original");
        assert_eq!(fs::read(root.join("created/output"))?, b"result");
        Ok(())
    }
    #[test]
    fn secret_source_requires_small_regular_file() -> Result<()> {
        let tmp = Stage::new("/tmp")?;
        let path = tmp.0.join("input");
        let dest = tmp.0.join("copy");
        let link = tmp.0.join("link");
        fs::write(&path, "credential")?;
        symlink(&path, &link)?;
        assert!(secret(&link, &dest).is_err());
        assert!(secret(&tmp.0, &dest).is_err());
        secret(&path, &dest)?;
        assert_eq!(fs::read(dest)?, b"credential");
        File::create(&path)?.set_len(512 * 1024 + 1)?;
        assert!(secret(&path, &tmp.0.join("large")).is_err());
        Ok(())
    }
}
