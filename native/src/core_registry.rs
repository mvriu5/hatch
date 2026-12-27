//! Registry configuration and root-only credentials for Hatch Core.
use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};

#[path = "core_distribution.rs"]
pub(super) mod distribution;

#[derive(Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Config {
    default: Option<String>,
    aliases: std::collections::BTreeMap<String, String>,
    pub mirrors: std::collections::BTreeMap<String, Vec<String>>,
}

impl Config {
    pub fn load() -> Result<Self> {
        let path = Path::new("/etc/hatch/registries.toml");
        if !path.try_exists()? {
            return Ok(Self::default());
        }
        let cfg: Self = toml::from_str(&fs::read_to_string(path)?)
            .context("Invalid /etc/hatch/registries.toml")?;
        host(cfg.default_host())?;
        for (h, mirrors) in &cfg.mirrors {
            host(h)?;
            for m in mirrors {
                host(m)?;
            }
        }
        for (key, target) in &cfg.aliases {
            ensure!(
                !key.contains(['/', ':', '@']) && target.contains('/') && !target.contains('@'),
                "Expected a short alias and a qualified repository"
            );
            let (h, path) = target.split_once('/').unwrap();
            host(h)?;
            ensure!(!path.contains(':'), "Alias target must omit tag");
        }
        Ok(cfg)
    }
    fn default_host(&self) -> &str {
        self.default.as_deref().unwrap_or(HUB)
    }
    pub fn resolve(&self, image: &str) -> String {
        let registry = self.default_host();
        match image.split_once('/') {
            Some((h, _)) if h.contains('.') || h.contains(':') || h == "localhost" => {
                image.to_string()
            }
            Some(_) => format!("{registry}/{image}"),
            None => {
                let name = image.split([':', '@']).next().unwrap();
                if let Some(target) = self.aliases.get(name) {
                    return format!("{target}{}", &image[name.len()..]);
                }
                if registry == HUB {
                    format!("{HUB}/library/{image}")
                } else {
                    format!("{registry}/{image}")
                }
            }
        }
    }
}
const HUB: &str = "docker.io";
/// Older installations used this key either alone or alongside docker.io.
const HUB_LEGACY: &str = "https://index.docker.io/v1/";

fn dir() -> PathBuf {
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
    let parsed = url::Url::parse(&format!("https://{raw}/"))?;
    ensure!(
        parsed.host_str().is_some() && !raw.ends_with(':') && !raw.starts_with('.'),
        "Invalid registry"
    );
    Ok(match raw {
        "index.docker.io" | "registry-1.docker.io" => HUB,
        other => other,
    })
}
/// Read the previous Hub key without mutating the user's file. On the next
/// successful login or logout, only the canonical spelling is persisted.
fn normalized(mut data: Value) -> Result<Value> {
    let entries = data["auths"]
        .as_object_mut()
        .context("Invalid registry config")?;
    if let Some(old) = entries.remove(HUB_LEGACY) {
        entries.entry(HUB).or_insert(old);
    }
    Ok(data)
}
fn accounts() -> Result<Value> {
    if file().try_exists()? {
        normalized(read(&file())?)
    } else {
        Ok(json!({"auths":{}}))
    }
}
/// The credential file, if it has an entry for this registry.
pub fn credentials(name: &str) -> Result<Option<PathBuf>> {
    Ok(accounts()?["auths"].get(host(name)?).map(|_| file()))
}
pub fn list() -> Result<()> {
    for k in accounts()?["auths"]
        .as_object()
        .context("Invalid registry config")?
        .keys()
    {
        println!("{k}");
    }
    Ok(())
}
pub(super) fn basic(name: &str) -> Result<Option<String>> {
    accounts()?["auths"]
        .get(host(name)?)
        .map(|v| {
            Ok(v["auth"]
                .as_str()
                .context("Unsupported credential format")?
                .to_owned())
        })
        .transpose()
}
fn lock() -> Result<File> {
    mkdir(&dir())?;
    let file = File::open(dir())?;
    file.lock()?;
    Ok(file)
}
pub fn login(args: &[String]) -> Result<()> {
    let mut registry = None;
    let mut user = None;
    let mut stdin = false;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-u" | "--username" => user = Some(it.next().context("Missing user")?),
            "--password-stdin" => stdin = true,
            a if !a.starts_with('-') && registry.is_none() => registry = Some(host(a)?),
            _ => anyhow::bail!("Use login [REGISTRY] -u USER --password-stdin"),
        }
    }
    let config = Config::load()?;
    let registry = registry.unwrap_or(host(config.default_host())?);
    if !stdin {
        let _guard = lock()?;
        let mut cmd = skopeo()?;
        cmd.args(["login", "--authfile"]).arg(file());
        if let Some(user) = user {
            cmd.arg("--username").arg(user);
        }
        check(cmd.arg(registry))?;
        fs::set_permissions(file(), std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
        return write(&file(), &accounts()?);
    }
    let user = user.context("Missing -u USER")?;
    ensure!(!user.is_empty() && !user.contains(':'), "Invalid username");
    let mut pass = String::new();
    std::io::stdin().take(65537).read_to_string(&mut pass)?;
    ensure!(pass.len() <= 65536, "Password too long");
    let pass = pass.trim_end_matches(['\r', '\n']);
    ensure!(
        !pass.is_empty() && !pass.contains(['\r', '\n']),
        "Expected one password"
    );
    let value = STANDARD.encode(format!("{user}:{pass}"));
    distribution::blocking(|| distribution::check_login(registry, &value))?;
    let _guard = lock()?;
    let mut data = accounts()?;
    data["auths"][registry] = json!({"auth":value});
    write(&file(), &data)?;
    println!("Logged in to {registry}");
    Ok(())
}
pub fn logout(args: &[String]) -> Result<()> {
    ensure!(args.len() <= 1, "Use logout [REGISTRY]");
    let config = Config::load()?;
    let registry = host(args.first().map_or(config.default_host(), String::as_str))?;
    let _guard = lock()?;
    let mut data = accounts()?;
    let entries = data["auths"]
        .as_object_mut()
        .context("Invalid credential file")?;
    ensure!(
        entries.remove(registry).is_some(),
        "Not logged in to {registry}"
    );
    write(&file(), &data)?;
    println!("Removed credentials for {registry}");
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn migrate_hub_entry() {
        let legacy = json!({"auths":{(HUB_LEGACY):{"auth":"old"},"r.test":{"auth":"other"}}});
        let old = normalized(legacy.clone()).unwrap();
        assert_eq!(old["auths"][HUB]["auth"], "old");
        assert_eq!(old["auths"]["r.test"]["auth"], "other");
        assert!(old["auths"].get(HUB_LEGACY).is_none());
        let mut both = legacy;
        both["auths"][HUB] = json!({"auth":"new"});
        let new = normalized(both).unwrap();
        assert_eq!(new["auths"][HUB]["auth"], "new");
        assert_eq!(normalized(new.clone()).unwrap(), new);
    }
    #[test]
    fn short_names() {
        let mut cfg = Config::default();
        assert_eq!(cfg.resolve("alpine:3"), "docker.io/library/alpine:3");
        cfg.default = Some("reg.test".into());
        cfg.aliases.insert("db".into(), "db.test/team/pg".into());
        assert_eq!(cfg.resolve("db:16"), "db.test/team/pg:16");
        assert_eq!(cfg.resolve("org/image:3"), "reg.test/org/image:3");
        assert_eq!(cfg.resolve("other.test/image"), "other.test/image");
        assert_eq!(cfg.resolve("redis"), "reg.test/redis");
    }
    #[test]
    fn registry_names() {
        assert_eq!(host("index.docker.io").unwrap(), HUB);
        assert_eq!(host("localhost:5000").unwrap(), "localhost:5000");
        for bad in ["", "-x", "https://ghcr.io", "a/b", "user@host"] {
            assert!(host(bad).is_err(), "{bad}");
        }
    }
}
