//! Content-based Compose rebuilds. The index lives beside the project, never
//! in the context. It contains digests and metadata, not file contents.
use super::*;
use globset::{GlobBuilder, GlobMatcher};
use sha2::{Digest, Sha256};
use std::os::unix::{ffi::OsStrExt, fs::MetadataExt};

pub(crate) struct Ignore {
    secret_files: BTreeSet<(u64, u64)>,
    secret_paths: BTreeSet<PathBuf>,
    root: PathBuf,
    rules: Vec<(GlobMatcher, bool)>,
    file: PathBuf,
    recipe: PathBuf,
}
impl Ignore {
    pub(crate) fn load(recipe: &builder::Recipe) -> Result<Self> {
        let root = &recipe.context;
        let source = root.join(recipe.dockerfile.as_deref().unwrap_or_else(|| {
            if root.join("Dockerfile").is_file() {
                "Dockerfile"
            } else {
                "Hatchfile"
            }
        }));
        let mut specific = source.as_os_str().to_owned();
        specific.push(".dockerignore");
        let mut file = PathBuf::from(specific);
        if !file.try_exists()? {
            file = root.join(".dockerignore");
        }
        // File grants never become COPY inputs, even with COPY . or a later
        // .dockerignore re-inclusion. Check inode aliases as well as paths.
        let mut secret_files = BTreeSet::new();
        let mut secret_paths = BTreeSet::new();
        if !recipe.secrets.is_empty() {
            let context = root.canonicalize()?;
            for (id, path) in &recipe.secrets {
                let m = fs::symlink_metadata(path)
                    .with_context(|| format!("Missing build secret {id}"))?;
                ensure!(m.is_file(), "Build secret {id} must be a regular file");
                secret_files.insert((m.dev(), m.ino()));
                if let Ok(relative) = path.canonicalize()?.strip_prefix(&context) {
                    secret_paths.insert(relative.to_owned());
                }
            }
            for input in [&source, &file] {
                if input.try_exists()? {
                    let m = fs::metadata(input)?;
                    ensure!(
                        !secret_files.contains(&(m.dev(), m.ino())),
                        "A build secret cannot be the recipe or ignore file"
                    );
                }
            }
        }
        let raw = if file.try_exists()? {
            let m = fs::symlink_metadata(&file)?;
            ensure!(
                m.is_file() && m.len() <= 1024 * 1024,
                "Expected regular ignore file up to 1 MiB"
            );
            fs::read_to_string(&file)?
        } else {
            String::new()
        };
        Ok(Self {
            secret_files,
            secret_paths,
            root: root.clone(),
            rules: Self::parse(&raw)?,
            file,
            recipe: source,
        })
    }
    fn parse(raw: &str) -> Result<Vec<(GlobMatcher, bool)>> {
        let mut rules = Vec::new();
        for line in raw.trim_start_matches('\u{feff}').lines() {
            if line.starts_with('#') {
                continue;
            }
            let mut pattern = line.trim();
            let include = pattern.starts_with('!');
            if include {
                pattern = pattern[1..].trim();
                ensure!(!pattern.is_empty(), "Empty ignore exception");
            }
            let parts: Vec<_> = pattern
                .split('/')
                .filter(|s| !matches!(*s, "" | "."))
                .collect();
            if parts.is_empty() {
                continue;
            }
            ensure!(!parts.contains(&".."), "Parent traversal in .dockerignore");
            // Braces are literals in filepath.Match, not alternation.
            let glob = parts.join("/").replace('{', "\\{").replace('}', "\\}");
            let matcher = GlobBuilder::new(&glob)
                .literal_separator(true)
                .backslash_escape(true)
                .build()?
                .compile_matcher();
            rules.push((matcher, !include));
        }
        Ok(rules)
    }
    pub(crate) fn excludes(&self, relative: &Path) -> bool {
        if !self.secret_files.is_empty() {
            let relative = relative.strip_prefix(".").unwrap_or(relative);
            if self.secret_paths.contains(relative)
                || fs::symlink_metadata(self.root.join(relative))
                    .is_ok_and(|m| self.secret_files.contains(&(m.dev(), m.ino())))
            {
                return true;
            }
        }
        self.rules
            .iter()
            .rev()
            .find_map(|(matcher, exclude)| {
                relative
                    .ancestors()
                    .take_while(|p| !p.as_os_str().is_empty())
                    .any(|p| matcher.is_match(p))
                    .then_some(*exclude)
            })
            .unwrap_or(false)
    }
    pub(crate) fn may_reinclude(&self) -> bool {
        self.rules.iter().any(|(_, exclude)| !exclude)
    }
}

#[derive(serde::Serialize, serde::Deserialize, PartialEq, Eq)]
struct Stamp {
    dev: u64,
    ino: u64,
    size: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}
impl From<&fs::Metadata> for Stamp {
    fn from(m: &fs::Metadata) -> Self {
        Self {
            dev: m.dev(),
            ino: m.ino(),
            size: m.len(),
            modified: (m.mtime(), m.mtime_nsec()),
            changed: (m.ctime(), m.ctime_nsec()),
        }
    }
}
type Index = BTreeMap<String, (Stamp, String)>;

fn digest(path: &Path, m: &fs::Metadata, previous: &Index, index: &mut Index) -> Result<String> {
    let stamp = Stamp::from(m);
    let key = sha(path.as_os_str().as_bytes())?;
    let sum = if let Some((old, sum)) = previous.get(&key)
        && *old == stamp
    {
        sum.clone()
    } else {
        let mut file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        ensure!(file.metadata()?.is_file(), "Expected regular file");
        let mut sum = Sha256::new();
        std::io::copy(&mut file, &mut sum)?;
        ensure!(
            Stamp::from(&file.metadata()?) == stamp,
            "Build context changed during scan. Retry the build"
        );
        format!("{:x}", sum.finalize())
    };
    index.insert(key, (stamp, sum.clone()));
    Ok(sum)
}
// A file passed to one build must not become ordinary COPY input in
// another build that happens to use an overlapping directory.
pub(super) fn check_sources(recipe: &builder::Recipe, sources: &BTreeSet<PathBuf>) -> Result<()> {
    if sources.is_empty() {
        return Ok(());
    }
    let root = recipe.context.canonicalize()?;
    let mut ignore = None;
    for source in sources {
        if !source.try_exists()? {
            continue;
        }
        let file = source.canonicalize()?;
        if let Ok(relative) = file.strip_prefix(&root) {
            if ignore.is_none() {
                ignore = Some(Ignore::load(recipe)?);
            }
            let policy = ignore.as_ref().unwrap();
            ensure!(
                policy.excludes(relative)
                    && file != policy.recipe.canonicalize()?
                    && policy.file.canonicalize().ok().as_ref() != Some(&file),
                "A declared secret is exposed by the build context. Move it outside the context or add it to .dockerignore"
            );
        }
    }
    Ok(())
}
fn frame(sum: &mut Sha256, data: &[u8]) {
    sum.update((data.len() as u64).to_be_bytes());
    sum.update(data);
}
pub(crate) fn fingerprint(recipe: &builder::Recipe, cache: &Path) -> Result<String> {
    Ok(scan(recipe, cache, true)?.digest)
}

/// Paths identify files in the local index, never in the portable build key.
/// The project watcher still distinguishes different configured directories.
#[derive(Debug, PartialEq)]
pub(crate) struct Scan {
    pub digest: String,
    pub ignore: Option<String>,
    entries: BTreeMap<PathBuf, [u8; 32]>,
}
impl Scan {
    pub fn inputs(&self, paths: &[String]) -> String {
        let mut sum = Sha256::new();
        for path in paths {
            // Dynamic expressions and patterns conservatively depend on
            // the entire filtered context, including newly matching files.
            if path.contains(['$', '*', '?', '[', '\\']) || path.split('/').any(|p| p == "..") {
                return self.digest.clone();
            }
            let prefix = Path::new(path.trim_start_matches('/'));
            let prefix = prefix.strip_prefix(".").unwrap_or(prefix);
            for (name, hash) in self.entries.range(prefix.to_owned()..) {
                if !name.starts_with(prefix) {
                    break;
                }
                frame(&mut sum, hash);
            }
        }
        format!("{:x}", sum.finalize())
    }
}
pub(crate) fn scan(recipe: &builder::Recipe, cache: &Path, project: bool) -> Result<Scan> {
    let ignore = Ignore::load(recipe)?;
    let mut files = BTreeMap::new();
    let mut links = BTreeMap::new();
    let previous: Index = fs::read(cache)
        .ok()
        .and_then(|s| serde_json::from_slice(&s).ok())
        .unwrap_or_default();
    let mut index = Index::new();
    let mut sum = Sha256::new();
    frame(
        &mut sum,
        &serde_json::to_vec(&(
            project.then_some(&recipe.context),
            &recipe.dockerfile,
            &recipe.args,
            &recipe.target,
            &recipe.labels,
            recipe.outbound,
            // Only references enter the fingerprint. The native builder
            // skips cache hits for file grants, allowing secret rotation.
            &recipe.secrets,
        ))?,
    );
    // Always track recipe and active ignore policy, even when excluded from COPY.
    let mut policy = None;
    for path in [&ignore.recipe, &ignore.file] {
        if path == &ignore.file && !path.try_exists()? {
            continue;
        }
        let real = path
            .canonicalize()
            .with_context(|| format!("Missing build input {}", path.display()))?;
        let m = real.metadata()?;
        ensure!(m.is_file(), "Expected regular build input");
        let hash = digest(&real, &m, &previous, &mut index)?;
        frame(&mut sum, hash.as_bytes());
        if path == &ignore.file {
            policy = Some(hash);
        }
    }
    let mut pending = vec![recipe.context.clone()];
    while let Some(folder) = pending.pop() {
        let mut entries = fs::read_dir(&folder)?
            .map(|entry| entry.map(|e| e.path()))
            .collect::<std::io::Result<Vec<_>>>()?;
        entries.sort();
        for path in entries {
            let relative = path.strip_prefix(&recipe.context)?;
            let excluded = ignore.excludes(relative);
            if excluded && !ignore.may_reinclude() {
                continue;
            }
            let m = fs::symlink_metadata(&path)?;
            if m.is_dir() {
                pending.push(path.clone());
            }
            if excluded {
                continue;
            }
            let mut item = Sha256::new();
            frame(&mut item, relative.as_os_str().as_bytes());
            for n in [m.mode(), m.uid(), m.gid()] {
                item.update(n.to_be_bytes());
            }
            if m.is_symlink() {
                frame(&mut item, fs::read_link(&path)?.as_os_str().as_bytes());
            } else if m.is_file() {
                // COPY preserves hard links. Bind their topology without
                // incorporating host inode numbers into a portable key.
                let first = links
                    .entry((m.dev(), m.ino()))
                    .or_insert_with(|| relative.to_owned());
                frame(&mut item, first.as_os_str().as_bytes());
                frame(
                    &mut item,
                    digest(&path, &m, &previous, &mut index)?.as_bytes(),
                );
            }
            let hash: [u8; 32] = item.finalize().into();
            frame(&mut sum, &hash);
            if !project {
                files.insert(relative.to_owned(), hash);
            }
        }
    }
    if index != previous {
        write(cache, &serde_json::to_value(&index)?)?;
    }
    Ok(Scan {
        digest: format!("{:x}", sum.finalize()),
        entries: files,
        ignore: policy,
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn copy_keys_follow_filtered_subtrees_and_hard_link_topology() -> Result<()> {
        let tmp = Stage::new("/tmp")?;
        let root = tmp.0.join("ctx");
        fs::create_dir_all(root.join("src"))?;
        fs::write(root.join("Dockerfile"), "FROM scratch\nCOPY src /src")?;
        fs::write(root.join(".dockerignore"), "src/ignored")?;
        fs::write(root.join("src/one"), b"a")?;
        fs::write(root.join("src/two"), b"a")?;
        let (_, recipe) =
            builder::Recipe::parse(&["-t".into(), "demo".into(), root.to_str().unwrap().into()])?;
        let current = || scan(&recipe, &tmp.0.join("index"), false);
        let key = |scan: &Scan| scan.inputs(&["./src/".into()]);
        let a = current()?;
        fs::write(root.join("src/ignored"), "hidden")?;
        fs::write(root.join("src-other"), "unrelated")?;
        let b = current()?;
        assert_eq!(key(&a), key(&b));
        assert_ne!(a.inputs(&[".".into()]), b.inputs(&[".".into()]));
        fs::remove_file(root.join("src/two"))?;
        fs::hard_link(root.join("src/one"), root.join("src/two"))?;
        let c = current()?;
        assert_ne!(key(&b), key(&c));
        fs::write(root.join("src/one"), "b")?;
        assert_ne!(key(&c), key(&current()?));
        Ok(())
    }

    #[test]
    fn secrets_do_not_enter_copy_or_project_indexes() -> Result<()> {
        let tmp = Stage::new("/tmp")?;
        let root = tmp.0.join("src");
        let index = tmp.0.join("index");
        fs::create_dir(&root)?;
        fs::write(root.join("Dockerfile"), "FROM scratch")?;
        fs::write(root.join(".dockerignore"), "!token\n")?;
        let token = root.join("token");
        fs::write(&token, "fixture-1")?;
        fs::hard_link(&token, root.join("alias"))?;
        let (_, mut recipe) = builder::Recipe::parse(&[
            "-t".into(),
            "demo".into(),
            root.to_str().unwrap().to_string(),
        ])?;
        let sources = BTreeSet::from([token.clone()]);
        assert!(check_sources(&recipe, &sources).is_err());
        recipe.secrets.insert("token".into(), token.clone());
        check_sources(&recipe, &sources)?;
        let ignore = Ignore::load(&recipe)?;
        assert!(ignore.excludes(Path::new("token")));
        assert!(ignore.excludes(Path::new("./alias")));
        let before = fingerprint(&recipe, &index)?;
        fs::write(token, "fixture-2")?;
        assert_eq!(before, fingerprint(&recipe, &index)?);
        let raw = fs::read_to_string(index)?;
        assert!(!raw.contains(&sha(b"fixture-1")?) && !raw.contains(&sha(b"fixture-2")?));
        recipe.secrets.insert("bad".into(), root.join("Dockerfile"));
        assert!(Ignore::load(&recipe).is_err());
        Ok(())
    }
    #[test]
    fn context_changes_and_ignore_precedence() -> Result<()> {
        let temp = Stage::new("/tmp")?;
        let root = temp.0.join("src");
        let cache = temp.0.join("index.json");
        fs::create_dir_all(root.join("out"))?;
        fs::write(root.join("Dockerfile"), "FROM scratch")?;
        fs::write(
            root.join(".dockerignore"),
            "**/*.log\nout/\n!out/keep\nDockerfile",
        )?;
        let (_, recipe) = builder::Recipe::parse(&[
            "-t".into(),
            "demo".into(),
            root.to_str().unwrap().to_string(),
        ])?;
        let current = || fingerprint(&recipe, &cache);
        let a = current()?;
        fs::write(root.join("x.log"), "ignored")?;
        fs::write(root.join("out/no"), "ignored")?;
        assert_eq!(a, current()?);
        fs::write(root.join("out/keep"), "a")?;
        let b = current()?;
        assert_ne!(a, b);
        fs::write(root.join("out/keep"), "b")?;
        let c = current()?;
        assert_ne!(b, c);
        fs::write(root.join("Dockerfile"), "FROM busybox")?;
        assert_ne!(c, current()?);
        fs::write(root.join("Dockerfile.dockerignore"), "*.tmp")?;
        let d = current()?;
        fs::write(root.join("x.log"), "included")?;
        assert_ne!(d, current()?);
        Ok(())
    }
}
