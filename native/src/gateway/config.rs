//! Per-project settings. The gateway reads only validated copies in its private
//! state directory, never a file inside a project checkout.
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::Write,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

pub const VERSION: u32 = 1;

#[derive(Clone, Debug)]
pub struct Paths {
    pub state: PathBuf,
    pub run: PathBuf,
}
impl Paths {
    /// The overrides keep test instances away from a running gateway.
    pub fn from_env() -> Result<Self> {
        let pick = |key: &str, fallback: &str| -> Result<PathBuf> {
            let path = std::env::var_os(key).map_or_else(|| fallback.into(), PathBuf::from);
            ensure!(
                path.is_absolute() && path.parent().is_some(),
                "{key} must be an absolute directory"
            );
            Ok(path)
        };
        Ok(Self {
            state: pick("HATCH_STATE_DIR", "/var/lib/hatch/gateway")?,
            run: pick("HATCH_RUN_DIR", "/run/hatch")?,
        })
    }
    pub fn prepare(&self) -> Result<()> {
        for dir in [
            &self.state,
            &self.run,
            &self.projects(),
            &self.sleeping(),
            &self.insights(),
        ] {
            private_dir(dir)?;
        }
        Ok(())
    }
    pub fn projects(&self) -> PathBuf {
        self.state.join("projects")
    }
    pub fn sleeping(&self) -> PathBuf {
        self.state.join("sleeping")
    }
    pub fn insights(&self) -> PathBuf {
        self.state.join("insights")
    }
    pub fn tls(&self) -> PathBuf {
        self.state.join("tls")
    }
    pub fn socket(&self) -> PathBuf {
        self.run.join("gateway.sock")
    }
    pub fn lock(&self) -> PathBuf {
        self.run.join("gateway.lock")
    }
}

pub fn private_dir(path: &Path) -> Result<()> {
    if !path.exists() {
        fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(path)
            .with_context(|| format!("Creating {}", path.display()))?;
    }
    let meta = fs::symlink_metadata(path)?;
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    ensure!(
        meta.is_dir() && meta.uid() == uid && meta.mode() & 0o077 == 0,
        "Unsafe directory {} (expected mode 0700)",
        path.display()
    );
    Ok(())
}

/// Replace a file so that readers and a crash see either the old or new content.
pub fn write_atomic(path: &Path, data: &[u8]) -> Result<()> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let dir = path.parent().context("Missing parent directory")?;
    let name = path.file_name().context("Missing file name")?;
    let temp = dir.join(format!(
        ".{}.{}.{}",
        name.to_string_lossy(),
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let write = || -> Result<()> {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&temp)?;
        file.write_all(data)?;
        file.sync_all()?;
        fs::rename(&temp, path)?;
        File::open(dir)?.sync_all()?;
        Ok(())
    };
    let result = write();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result.with_context(|| format!("Writing {}", path.display()))
}
pub fn write_json(path: &Path, value: &impl Serialize) -> Result<()> {
    write_atomic(path, &serde_json::to_vec_pretty(value)?)
}
/// None means that the file does not exist. Broken content is an error.
pub fn read_json<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    let data = match fs::read(path) {
        Ok(v) => v,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("Reading {}", path.display())),
    };
    serde_json::from_slice(&data)
        .map(Some)
        .with_context(|| format!("Invalid JSON in {}", path.display()))
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// Freeze the processes. Resumes quickly and keeps their memory.
    #[default]
    Pause,
    /// Shut the service down in order. Releases its memory.
    Stop,
}
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct Project {
    pub version: u32,
    pub domains: Domains,
    pub sleep: Sleep,
}
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct Domains {
    pub enabled: bool,
    pub services: BTreeMap<String, Domain>,
}
impl Default for Domains {
    fn default() -> Self {
        Self {
            enabled: true,
            services: BTreeMap::new(),
        }
    }
}
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct Domain {
    pub port: Option<u16>,
    pub aliases: Vec<String>,
    pub disabled: bool,
}
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct Sleep {
    pub mode: Mode,
    pub idle_seconds: u64,
    /// With mode "pause", stop services that stayed paused for this long.
    pub stop_after_seconds: Option<u64>,
    pub wake_timeout_seconds: u64,
    pub max_attempts: u32,
    /// CPU use above this share of one core counts as a running job.
    pub busy_cpu_percent: f64,
    pub services: BTreeMap<String, Service>,
}
impl Default for Sleep {
    fn default() -> Self {
        Self {
            mode: Mode::Pause,
            idle_seconds: 900,
            stop_after_seconds: None,
            wake_timeout_seconds: 60,
            max_attempts: 3,
            busy_cpu_percent: 5.0,
            services: BTreeMap::new(),
        }
    }
}
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct Service {
    /// None keeps the default for the detected kind of service.
    pub sleep: Option<bool>,
    pub keep_alive: bool,
    pub depends_on: BTreeSet<String>,
    pub health: Option<Health>,
}
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct Health {
    /// Request this path and expect a 2xx or 3xx status. Without it, connect only.
    pub path: Option<String>,
    pub port: Option<u16>,
}

/// The stored form also records whether sleeping was switched on.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct Stored {
    pub config: Project,
    pub sleep_enabled: bool,
    /// Unix time until which no service of this project may be put to sleep.
    pub hold_until: u64,
}

pub fn project_name(name: &str) -> Result<&str> {
    ensure!(
        (1..=80).contains(&name.len())
            && name.as_bytes()[0].is_ascii_alphanumeric()
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b)),
        "Invalid project name"
    );
    Ok(name)
}
impl Project {
    pub fn parse(data: &[u8]) -> Result<Self> {
        ensure!(data.len() <= 256 * 1024, "Configuration too large");
        let config: Self = serde_json::from_slice(data).context("Invalid configuration")?;
        config.validate()?;
        Ok(config)
    }
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.version == VERSION,
            "Unsupported configuration version {} (expected {VERSION})",
            self.version
        );
        let s = &self.sleep;
        ensure!(
            (1..=604_800).contains(&s.idle_seconds),
            "idle_seconds must be between 1 and 604800"
        );
        ensure!(
            s.stop_after_seconds
                .is_none_or(|v| (1..=604_800).contains(&v)),
            "stop_after_seconds must be between 1 and 604800"
        );
        ensure!(
            s.stop_after_seconds.is_none() || s.mode == Mode::Pause,
            "stop_after_seconds requires mode \"pause\""
        );
        ensure!(
            (1..=600).contains(&s.wake_timeout_seconds),
            "wake_timeout_seconds must be between 1 and 600"
        );
        ensure!(
            (1..=20).contains(&s.max_attempts),
            "max_attempts must be between 1 and 20"
        );
        ensure!(
            (0.1..=100.0).contains(&s.busy_cpu_percent),
            "busy_cpu_percent must be between 0.1 and 100"
        );
        let mut aliases = BTreeSet::new();
        for (name, domain) in &self.domains.services {
            project_name(name).context("Invalid service name in domains")?;
            ensure!(domain.port != Some(0), "Invalid port for {name}");
            for alias in &domain.aliases {
                super::names::alias(alias).with_context(|| format!("Service {name}"))?;
                ensure!(aliases.insert(alias), "Duplicate alias {alias}");
            }
        }
        for (name, service) in &s.services {
            project_name(name).context("Invalid service name in sleep")?;
            ensure!(
                !(service.keep_alive && service.sleep == Some(true)),
                "{name} sets both keep_alive and sleep"
            );
            for dep in &service.depends_on {
                project_name(dep).context("Invalid dependency name")?;
            }
            if let Some(health) = &service.health {
                ensure!(health.port != Some(0), "Invalid health port for {name}");
                ensure!(
                    health.path.as_ref().is_none_or(|p| p.starts_with('/')
                        && p.len() <= 1024
                        && p.bytes().all(|b| b.is_ascii_graphic())),
                    "Invalid health path for {name}"
                );
            }
        }
        self.levels()?;
        Ok(())
    }
    pub fn dependencies(&self, service: &str) -> BTreeSet<String> {
        self.sleep
            .services
            .get(service)
            .map(|s| s.depends_on.clone())
            .unwrap_or_default()
    }
    /// A service plus everything it needs, directly or indirectly.
    pub fn closure(&self, service: &str) -> BTreeSet<String> {
        let mut found = BTreeSet::new();
        let mut open = vec![service.to_owned()];
        while let Some(next) = open.pop() {
            if found.insert(next.clone()) {
                open.extend(self.dependencies(&next));
            }
        }
        found
    }
    /// Position in the start order. Services on the same level are independent.
    pub fn levels(&self) -> Result<BTreeMap<String, usize>> {
        let mut names = BTreeSet::new();
        for (name, service) in &self.sleep.services {
            names.insert(name.clone());
            names.extend(service.depends_on.iter().cloned());
        }
        let mut levels = BTreeMap::new();
        while levels.len() < names.len() {
            let ready = names
                .iter()
                .filter(|n| !levels.contains_key(*n))
                .filter_map(|n| {
                    self.dependencies(n)
                        .iter()
                        .map(|d| levels.get(d).map(|l| l + 1))
                        .try_fold(0, |a, b| b.map(|b: usize| a.max(b)))
                        .map(|level| (n.clone(), level))
                })
                .collect::<Vec<_>>();
            ensure!(!ready.is_empty(), "Dependency cycle between services");
            levels.extend(ready);
        }
        Ok(levels)
    }
}

pub fn load(paths: &Paths, project: &str) -> Result<Stored> {
    let path = paths
        .projects()
        .join(format!("{}.json", project_name(project)?));
    let Some(stored) = read_json::<Stored>(&path)? else {
        return Ok(Stored {
            config: Project {
                version: VERSION,
                ..Default::default()
            },
            ..Default::default()
        });
    };
    stored
        .config
        .validate()
        .with_context(|| format!("Invalid settings in {}", path.display()))?;
    Ok(stored)
}
pub fn save(paths: &Paths, project: &str, stored: &Stored) -> Result<()> {
    stored.config.validate()?;
    write_json(
        &paths
            .projects()
            .join(format!("{}.json", project_name(project)?)),
        stored,
    )
}
/// Names of all projects with stored settings, including broken files.
pub fn stored_projects(paths: &Paths) -> Result<BTreeSet<String>> {
    let entries = match fs::read_dir(paths.projects()) {
        Ok(v) => v,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeSet::new()),
        Err(e) => return Err(e.into()),
    };
    Ok(entries
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter_map(|n| n.strip_suffix(".json").map(str::to_owned))
        .filter(|n| project_name(n).is_ok())
        .collect())
}

/// Read depends_on from the local Compose document. Explicit settings are kept.
pub fn import_dependencies(config: &mut Project, yaml: &str) -> Result<()> {
    let docs = yaml_rust2::YamlLoader::load_from_str(yaml).context("Invalid Compose output")?;
    let Some(services) = docs.first().and_then(|d| d["services"].as_hash()) else {
        return Ok(());
    };
    for (name, body) in services {
        let Some(name) = name.as_str() else { continue };
        let deps = match &body["depends_on"] {
            yaml_rust2::Yaml::Hash(map) => {
                map.keys().filter_map(|k| k.as_str()).collect::<Vec<_>>()
            }
            yaml_rust2::Yaml::Array(list) => list.iter().filter_map(|k| k.as_str()).collect(),
            _ => continue,
        };
        config
            .sleep
            .services
            .entry(name.to_owned())
            .or_default()
            .depends_on
            .extend(deps.into_iter().map(str::to_owned));
    }
    config.validate()
}

#[cfg(test)]
pub mod tests {
    use super::*;
    pub struct Temp(pub Paths, PathBuf);
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.1);
        }
    }
    pub fn temp(name: &str) -> Temp {
        let root = std::env::temp_dir().join(format!("hatch-unit-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let paths = Paths {
            state: root.join("state"),
            run: root.join("run"),
        };
        paths.prepare().unwrap();
        Temp(paths, root)
    }
    #[test]
    fn reject_broken_configuration() {
        for bad in [
            "",
            "{",
            "[]",
            "{}",
            r#"{"version":2}"#,
            r#"{"version":1,"sleeep":{}}"#,
            r#"{"version":1,"sleep":{"idle_seconds":0}}"#,
            r#"{"version":1,"sleep":{"idle_seconds":-1}}"#,
            r#"{"version":1,"sleep":{"mode":"hibernate"}}"#,
            r#"{"version":1,"sleep":{"mode":"stop","stop_after_seconds":5}}"#,
            r#"{"version":1,"sleep":{"services":{"web":{"sleep":true,"keep_alive":true}}}}"#,
            r#"{"version":1,"sleep":{"services":{"a":{"depends_on":["b"]},"b":{"depends_on":["a"]}}}}"#,
            r#"{"version":1,"sleep":{"services":{"a":{"depends_on":["a"]}}}}"#,
            r#"{"version":1,"sleep":{"services":{"../a":{}}}}"#,
            r#"{"version":1,"sleep":{"services":{"a":{"health":{"path":"/a b"}}}}}"#,
            r#"{"version":1,"domains":{"services":{"a":{"aliases":["example.com"]}}}}"#,
            r#"{"version":1,"domains":{"services":{"a":{"port":0}}}}"#,
            r#"{"version":1,"domains":{"services":{"a":{"port":70000}}}}"#,
            r#"{"version":1,"domains":{"services":{"a":{"aliases":["x.localhost"]},"b":{"aliases":["x.localhost"]}}}}"#,
        ] {
            assert!(Project::parse(bad.as_bytes()).is_err(), "{bad}");
        }
        assert!(Project::parse(br#"{"version":1}"#).is_ok());
    }
    #[test]
    fn dependency_levels_and_import() {
        let mut p = Project::parse(br#"{"version":1}"#).unwrap();
        import_dependencies(
            &mut p,
            "services:\n  web:\n    depends_on:\n      api: {condition: service_started}\n      cache: {}\n  api:\n    depends_on: [db]\n  db: {}\n",
        )
        .unwrap();
        let levels = p.levels().unwrap();
        assert_eq!(
            (levels["db"], levels["cache"], levels["api"], levels["web"]),
            (0, 0, 1, 2)
        );
        assert_eq!(p.closure("web").len(), 4);
        assert_eq!(p.closure("api"), ["api", "db"].map(String::from).into());
        assert!(import_dependencies(&mut p, "services:\n  db:\n    depends_on: [web]\n").is_err());
        assert!(import_dependencies(&mut p, "a: [").is_err());
    }
    #[test]
    fn atomic_state() {
        let t = temp("atomic");
        let mut stored = load(&t.0, "demo").unwrap();
        assert!(!stored.sleep_enabled);
        stored.sleep_enabled = true;
        save(&t.0, "demo", &stored).unwrap();
        assert_eq!(load(&t.0, "demo").unwrap(), stored);
        assert_eq!(fs::read_dir(t.0.projects()).unwrap().count(), 1);
        fs::write(t.0.projects().join("demo.json"), "{\"config\":").unwrap();
        assert!(load(&t.0, "demo").is_err());
        assert_eq!(stored_projects(&t.0).unwrap().len(), 1);
        for bad in ["../x", "", "a/b", ".x"] {
            assert!(load(&t.0, bad).is_err());
        }
    }
}
