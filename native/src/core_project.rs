//! Read a Compose file into a plan. Unknown keys fail instead of being ignored.
use super::*;
use std::collections::{BTreeMap, BTreeSet};
use yaml_rust2::{Yaml, YamlLoader, yaml::Hash};

pub type Env = BTreeMap<String, String>;

pub fn key(k: &str) -> Result<()> {
    ensure!(
        !k.is_empty()
            && k.len() <= 30
            && k.as_bytes()[0].is_ascii_alphanumeric()
            && k.bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c)),
        "Invalid project, volume or service name {k}"
    );
    Ok(())
}
/// Variables that WSL sets itself would otherwise shadow a project's .env file.
const HOST_ONLY: [&str; 9] = [
    "NAME", "HOSTTYPE", "LOGNAME", "USER", "HOME", "SHELL", "TERM", "LANG", "PWD",
];
pub fn lookup(env: &Env, name: &str) -> Option<String> {
    let host = std::env::var(name).ok();
    if HOST_ONLY.contains(&name) {
        env.get(name).cloned().or(host)
    } else {
        host.or_else(|| env.get(name).cloned())
    }
}
pub fn dotenv(raw: &str) -> Result<Vec<(String, Option<String>)>> {
    let mut out = vec![];
    for (n, line) in raw.trim_start_matches('\u{feff}').lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        let Some((k, v)) = line.split_once('=') else {
            ensure!(
                !line.contains(char::is_whitespace),
                "Invalid environment file line {}",
                n + 1
            );
            out.push((line.into(), None));
            continue;
        };
        let (k, v) = (k.trim(), v.trim());
        ensure!(
            !k.is_empty() && !k.contains(char::is_whitespace),
            "Invalid environment file line {}",
            n + 1
        );
        let value = if let Some(rest) = v.strip_prefix('\'') {
            let end = rest.find('\'').context("Unterminated quote")?;
            rest[..end].to_owned()
        } else if let Some(rest) = v.strip_prefix('"') {
            let mut text = String::new();
            let mut chars = rest.chars();
            loop {
                match chars.next().context("Unterminated quote")? {
                    '"' => break,
                    '\\' => match chars.next().context("Unterminated quote")? {
                        'n' => text.push('\n'),
                        'r' => text.push('\r'),
                        't' => text.push('\t'),
                        c @ ('"' | '\\' | '$') => text.push(c),
                        c => text.extend(['\\', c]),
                    },
                    c => text.push(c),
                }
            }
            text
        } else if v.starts_with('#') {
            String::new()
        } else {
            v.split(" #").next().unwrap_or("").trim_end().to_owned()
        };
        out.push((k.into(), Some(value)));
    }
    Ok(out)
}
fn expand(raw: &str, env: &Env) -> Result<String> {
    let mut out = String::new();
    let mut rest = raw;
    while let Some(at) = rest.find('$') {
        out.push_str(&rest[..at]);
        rest = &rest[at + 1..];
        if let Some(tail) = rest.strip_prefix('$') {
            out.push('$');
            rest = tail;
            continue;
        }
        let word = |s: &str| {
            s.bytes()
                .position(|b| !b.is_ascii_alphanumeric() && b != b'_')
                .unwrap_or(s.len())
        };
        let Some(body) = rest.strip_prefix('{') else {
            let end = word(rest);
            ensure!(
                end > 0 && !rest.as_bytes()[0].is_ascii_digit(),
                "Invalid variable in {raw}. Write $$ for a dollar sign"
            );
            out.push_str(&value(env, &rest[..end]));
            rest = &rest[end..];
            continue;
        };
        let mut depth = 1;
        let close = body
            .char_indices()
            .find(|(i, c)| {
                match c {
                    '{' if body[..*i].ends_with('$') => depth += 1,
                    '}' => depth -= 1,
                    _ => {}
                }
                depth == 0
            })
            .with_context(|| format!("Unterminated variable in {raw}"))?
            .0;
        let inner = &body[..close];
        rest = &body[close + 1..];
        let end = word(inner);
        let (name, op) = inner.split_at(end);
        ensure!(!name.is_empty(), "Invalid variable in {raw}");
        let current = lookup(env, name);
        let (strict, op) = op
            .strip_prefix(':')
            .map_or((false, op), |rest| (true, rest));
        let set = current.as_ref().is_some_and(|v| !strict || !v.is_empty());
        match op.chars().next() {
            None if !strict => out.push_str(&value(env, name)),
            Some('-') if set => out.push_str(&current.unwrap()),
            Some('-') => out.push_str(&expand(&op[1..], env)?),
            Some('+') if set => out.push_str(&expand(&op[1..], env)?),
            Some('+') => {}
            Some('?') => {
                ensure!(set, "Variable {name} required. {}", expand(&op[1..], env)?);
                out.push_str(&current.unwrap());
            }
            _ => anyhow::bail!("Invalid variable in {raw}"),
        }
    }
    out.push_str(rest);
    Ok(out)
}
fn value(env: &Env, name: &str) -> String {
    lookup(env, name).unwrap_or_else(|| {
        eprintln!("Variable {name} is not set. Using an empty value.");
        String::new()
    })
}
/// Expand variables in values and resolve YAML merge keys.
fn resolve(node: &Yaml, env: &Env) -> Result<Yaml> {
    Ok(match node {
        Yaml::String(s) => Yaml::String(expand(s, env)?),
        Yaml::Array(items) => Yaml::Array(
            items
                .iter()
                .map(|v| resolve(v, env))
                .collect::<Result<_>>()?,
        ),
        Yaml::Hash(map) => {
            let mut out = Hash::new();
            for (k, v) in map {
                if k.as_str() != Some("<<") {
                    out.insert(k.clone(), resolve(v, env)?);
                }
            }
            if let Some(merge) = map.get(&Yaml::String("<<".into())) {
                let sources = match merge {
                    Yaml::Array(items) => items.iter().collect(),
                    other => vec![other],
                };
                for source in sources {
                    let source = resolve(source, env)?;
                    for (k, v) in source.as_hash().context("Expected a mapping to merge")? {
                        if !out.contains_key(k) {
                            out.insert(k.clone(), v.clone());
                        }
                    }
                }
            }
            Yaml::Hash(out)
        }
        other => other.clone(),
    })
}
fn text(s: &str) -> Yaml {
    Yaml::String(s.into())
}
/// Lists of names and KEY=value pairs merge by key, like their mapping form.
fn keyed(y: Yaml, field: &str) -> Yaml {
    let Yaml::Array(items) = y else {
        return y;
    };
    let mut map = Hash::new();
    for item in items {
        let Some(raw) = item.as_str() else {
            continue;
        };
        let (k, v) = match (field, raw.split_once('=')) {
            ("depends_on", _) => {
                let started = Hash::from_iter([(text("condition"), text("service_started"))]);
                (raw, Yaml::Hash(started))
            }
            ("networks", _) | (_, None) => (raw, Yaml::Null),
            (_, Some((k, v))) => (k, text(v)),
        };
        map.insert(text(k), v);
    }
    Yaml::Hash(map)
}
/// The path a volume entry is mounted at.
fn destination(y: &Yaml) -> Option<String> {
    if y.as_hash().is_some() {
        return y["target"].as_str().map(String::from);
    }
    let raw = y.as_str()?;
    if !raw.contains(':') {
        return Some(raw.into());
    }
    Some(resources::split(raw).ok()?.1.into())
}
/// Apply a later Compose file on top of an earlier one.
fn merge(base: Yaml, over: Yaml, path: &[&str]) -> Yaml {
    if missing(&over) {
        return base;
    }
    if missing(&base) {
        return over;
    }
    let field = match path {
        ["services", _, field] => *field,
        ["services", _, "healthcheck", "test"] => "test",
        ["services", _, "build", "args"] => "args",
        ["services", _, "build", "labels"] => "labels",
        _ => "",
    };
    if matches!(field, "command" | "entrypoint" | "test") {
        return over;
    }
    let (base, over) = match field {
        "environment" | "labels" | "args" | "depends_on" | "networks" => {
            (keyed(base, field), keyed(over, field))
        }
        "build" => {
            let long = |y: Yaml| match y {
                Yaml::String(_) => Yaml::Hash(Hash::from_iter([(text("context"), y)])),
                y => y,
            };
            (long(base), long(over))
        }
        "env_file" | "tmpfs" => {
            let many = |y: Yaml| match y {
                Yaml::Array(_) => y,
                y => Yaml::Array(vec![y]),
            };
            (many(base), many(over))
        }
        _ => (base, over),
    };
    match (base, over) {
        (Yaml::Hash(mut a), Yaml::Hash(b)) => {
            for (k, v) in b {
                let old = a.get(&k).cloned().unwrap_or(Yaml::BadValue);
                let mut path = path.to_vec();
                path.push(k.as_str().unwrap_or_default());
                let merged = merge(old, v, &path);
                a.insert(
                    k,
                    if merged.is_badvalue() {
                        Yaml::Null
                    } else {
                        merged
                    },
                );
            }
            Yaml::Hash(a)
        }
        (Yaml::Array(mut a), Yaml::Array(b)) => {
            if field == "volumes" {
                a.retain(|old| {
                    destination(old)
                        .is_none_or(|d| !b.iter().any(|new| destination(new).as_ref() == Some(&d)))
                });
            }
            for item in b {
                if !a.contains(&item) {
                    a.push(item);
                }
            }
            Yaml::Array(a)
        }
        (_, over) => over,
    }
}
fn missing(y: &Yaml) -> bool {
    y.is_badvalue() || y.is_null()
}
fn string(y: &Yaml) -> Result<String> {
    let s = match y {
        Yaml::String(s) | Yaml::Real(s) => s.clone(),
        Yaml::Integer(n) => n.to_string(),
        Yaml::Boolean(b) => b.to_string(),
        _ => anyhow::bail!("Expected a scalar"),
    };
    ensure!(!s.contains('\0'), "Invalid character");
    Ok(s)
}
fn flag(y: &Yaml, name: &str) -> Result<Option<bool>> {
    if missing(y) {
        return Ok(None);
    }
    match string(y)?.as_str() {
        "true" => Ok(Some(true)),
        "false" => Ok(Some(false)),
        _ => anyhow::bail!("{name} must be boolean"),
    }
}
fn only(y: &Yaml, keys: &[&str]) -> Result<()> {
    for k in y.as_hash().context("Expected a mapping")?.keys() {
        let k = k.as_str().context("Expected a key")?;
        ensure!(
            k.starts_with("x-") || keys.contains(&k),
            "Unsupported Compose key {k}"
        );
    }
    Ok(())
}
fn list(y: &Yaml) -> Result<Vec<String>> {
    if missing(y) {
        return Ok(vec![]);
    }
    y.as_vec()
        .context("Expected list form")?
        .iter()
        .map(string)
        .collect()
}
fn one_or_more(y: &Yaml) -> Result<Vec<String>> {
    if missing(y) || y.as_vec().is_some() {
        list(y)
    } else {
        Ok(vec![string(y)?])
    }
}
/// Mapping or KEY=value list. A key without a value has no second part.
fn pairs(y: &Yaml) -> Result<Vec<(String, Option<String>)>> {
    let out: Vec<(String, Option<String>)> = if let Some(map) = y.as_hash() {
        map.iter()
            .map(|(k, v)| {
                Ok((
                    string(k)?,
                    if v.is_null() { None } else { Some(string(v)?) },
                ))
            })
            .collect::<Result<_>>()?
    } else {
        list(y)?
            .into_iter()
            .map(|p| match p.split_once('=') {
                Some((k, v)) => (k.to_owned(), Some(v.to_owned())),
                None => (p, None),
            })
            .collect()
    };
    ensure!(
        out.iter().all(|(k, _)| !k.is_empty() && !k.contains('=')),
        "Invalid key"
    );
    Ok(out)
}
/// Split a command string like a POSIX shell, without any expansion.
fn words(raw: &str) -> Result<Vec<String>> {
    let mut out = vec![];
    let mut word: Option<String> = None;
    let mut quote = None;
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some('"'), '\\') => {
                let next = chars.next().context("Unterminated quote")?;
                let w = word.get_or_insert_default();
                if !matches!(next, '"' | '\\' | '$' | '`') {
                    w.push('\\');
                }
                w.push(next);
            }
            (Some(_), c) => word.get_or_insert_default().push(c),
            (None, '\'' | '"') => {
                quote = Some(c);
                word.get_or_insert_default();
            }
            (None, '\\') => word
                .get_or_insert_default()
                .push(chars.next().context("Trailing backslash")?),
            (None, c) if c.is_whitespace() => out.extend(word.take()),
            (None, c) => word.get_or_insert_default().push(c),
        }
    }
    ensure!(quote.is_none(), "Unterminated quote");
    out.extend(word);
    Ok(out)
}
fn command(y: &Yaml) -> Result<Vec<String>> {
    if missing(y) || y.as_vec().is_some() {
        list(y)
    } else {
        words(&string(y)?)
    }
}
fn slug(path: &str) -> String {
    path.trim_matches('/')
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}
pub struct Service {
    pub replicas: Option<usize>,
    pub fixed: bool,
    pub ephemeral: Vec<usize>,
    /// Container options before the image.
    pub options: Vec<String>,
    pub command: Vec<String>,
    pub deps: Vec<String>,
    pub conditions: Value,
    pub image: String,
    pub build: Option<builder::Recipe>,
    /// Destinations that already have a mount.
    pub mounted: BTreeSet<String>,
    pub file_mounts: Vec<PathBuf>,
    pub isolated: bool,
    pub watch: Vec<sync::Rule>,
}
impl Service {
    pub fn args(&self) -> Vec<String> {
        let mut args = self.options.clone();
        args.push(self.image.clone());
        args.extend(self.command.iter().cloned());
        args
    }
    pub fn anonymous(project: &str, name: &str, dest: &str) -> String {
        format!("core-{project}-{name}-{}", slug(dest))
    }
}
pub struct Plan {
    pub secret_sources: BTreeSet<PathBuf>,
    pub ipv6: BTreeSet<String>,
    pub udp: BTreeSet<String>,
    pub name: String,
    pub services: BTreeMap<String, Service>,
    /// Defined services that no active profile selects.
    pub inactive: BTreeSet<String>,
    /// Full Core volume names.
    pub volumes: BTreeSet<String>,
    pub order: Vec<String>,
    /// Networks with at least one service and their driver.
    pub networks: BTreeMap<String, String>,
}
impl Plan {
    /// The requested services together with everything they depend on.
    pub fn select(&self, names: &[String]) -> Result<BTreeSet<String>> {
        if names.is_empty() {
            return Ok(self.order.iter().cloned().collect());
        }
        let mut out = BTreeSet::new();
        let mut open = names.to_vec();
        while let Some(name) = open.pop() {
            let service = self
                .services
                .get(&name)
                .with_context(|| format!("Unknown or inactive service {name}"))?;
            if out.insert(name) {
                open.extend(service.deps.iter().cloned());
            }
        }
        Ok(out)
    }
}
fn build(v: &Yaml, cx: &Scope) -> Result<Option<builder::Recipe>> {
    let folder = cx.folder;
    let env = cx.env;
    if missing(v) {
        return Ok(None);
    }
    let context = if v.as_hash().is_some() {
        only(
            v,
            &[
                "context",
                "dockerfile",
                "args",
                "target",
                "no_cache",
                "pull",
                "labels",
                "secrets",
                "platforms",
                "network",
            ],
        )?;
        if missing(&v["context"]) {
            ".".into()
        } else {
            string(&v["context"])?
        }
    } else {
        string(v)?
    };
    let text = |y: &Yaml| {
        if missing(y) {
            Ok(None)
        } else {
            string(y).map(Some)
        }
    };
    let (dockerfile, target, args) = if v.as_hash().is_some() {
        (
            text(&v["dockerfile"])?,
            text(&v["target"])?,
            pairs(&v["args"])?
                .into_iter()
                .filter_map(|(k, v)| {
                    let v = v.or_else(|| lookup(env, &k))?;
                    Some((k, v))
                })
                .collect(),
        )
    } else {
        (None, None, vec![])
    };
    ensure!(
        matches!(
            text(&v["x-hatch-builder"])?.as_deref(),
            None | Some("native" | "auto")
        ),
        "Only the native builder is available"
    );
    let outbound = match text(&v["network"])?.as_deref() {
        None | Some("none") => false,
        Some("outbound") => true,
        _ => anyhow::bail!("Use build.network: none or outbound"),
    };
    if !missing(&v["platforms"]) {
        ensure!(
            list(&v["platforms"])? == ["linux/amd64"],
            "Only linux/amd64 is available"
        );
    }
    let mut secrets = BTreeMap::new();
    if !missing(&v["secrets"]) {
        for grant in v["secrets"]
            .as_vec()
            .context("Expected a list of build secret grants")?
        {
            let (source, id) = if grant.as_hash().is_some() {
                only(grant, &["source", "target"])?;
                let source = string(&grant["source"])?;
                let id = text(&grant["target"])?.unwrap_or_else(|| source.clone());
                (source, id)
            } else {
                let source = string(grant)?;
                (source.clone(), source)
            };
            ensure!(
                !id.is_empty()
                    && id.len() <= 128
                    && !matches!(id.as_str(), "." | "..")
                    && id
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c)),
                "Invalid build secret ID"
            );
            let path = cx
                .files
                .get(&("secrets", source.clone()))
                .with_context(|| format!("Unknown build secret {source}"))?;
            ensure!(
                secrets.insert(id.clone(), path.clone()).is_none(),
                "Duplicate build secret ID {id}"
            );
        }
    }
    let labels = pairs(&v["labels"])?
        .into_iter()
        .map(|(name, value)| (name, value.unwrap_or_default()))
        .collect();
    Ok(Some(builder::Recipe {
        outbound,
        no_cache: flag(&v["no_cache"], "no_cache")?.unwrap_or(false),
        pull: flag(&v["pull"], "pull")?.unwrap_or(false),
        secrets,
        labels,
        context: folder.join(compose::path_arg(&context)?),
        dockerfile,
        args,
        target,
    }))
}
/// Returns the -v argument and its destination.
fn mount(
    y: &Yaml,
    project: &str,
    service: &str,
    folder: &Path,
    named: &mut BTreeSet<String>,
    declared: &BTreeSet<String>,
) -> Result<(String, String)> {
    let (source, dest, mode) = if y.as_hash().is_some() {
        only(y, &["type", "source", "target", "read_only"])?;
        let kind = string(&y["type"])?;
        ensure!(
            matches!(kind.as_str(), "bind" | "volume"),
            "Unsupported mount type {kind}"
        );
        let source = if missing(&y["source"]) {
            ensure!(kind == "volume", "A bind mount needs a source");
            None
        } else {
            Some(string(&y["source"])?)
        };
        ensure!(
            kind == "volume" || source.as_ref().is_some_and(|s| host_path(s)),
            "Use a path such as ./src for a bind mount"
        );
        let mode = if flag(&y["read_only"], "read_only")? == Some(true) {
            "ro"
        } else {
            "rw"
        };
        (source, string(&y["target"])?, mode)
    } else {
        let raw = string(y)?;
        if raw.starts_with('/') && !raw.contains(':') {
            (None, raw, "rw")
        } else {
            let (source, dest, writable) = resources::split(&raw)?;
            (
                Some(source.to_owned()),
                dest.to_owned(),
                if writable { "rw" } else { "ro" },
            )
        }
    };
    ensure!(dest.starts_with('/'), "Use an absolute mount destination");
    let dest = match dest.trim_end_matches('/') {
        "" => anyhow::bail!("Protected destination"),
        d => d.to_owned(),
    };
    let source = match source {
        None => {
            let name = Service::anonymous(project, service, &dest);
            named.insert(name.clone());
            name
        }
        Some(s) if host_path(&s) => {
            let path = folder.join(compose::path_arg(&s)?);
            let path = path.to_str().context("Invalid mount source")?.to_owned();
            ensure!(!path.contains(':'), "Unsupported character in {path}");
            path
        }
        Some(s) => {
            ensure!(declared.contains(&s), "Unknown volume {s}");
            format!("core-{project}-{s}")
        }
    };
    Ok((format!("{source}:{dest}:{mode}"), dest))
}
fn host_path(s: &str) -> bool {
    s.starts_with(['.', '/']) || s.as_bytes().get(1) == Some(&b':')
}
fn port(y: &Yaml) -> Result<String> {
    if y.as_hash().is_none() {
        return string(y);
    }
    only(y, &["target", "published", "host_ip", "protocol", "mode"])?;
    let mut raw = format!("{}:{}", string(&y["published"])?, string(&y["target"])?);
    if !missing(&y["host_ip"]) {
        let host = string(&y["host_ip"])?;
        raw = format!("{}:{raw}", if host == "::1" { "[::1]" } else { &host });
    }
    if !missing(&y["protocol"]) {
        raw = format!("{raw}/{}", string(&y["protocol"])?);
    }
    Ok(raw)
}
const SERVICE: [&str; 35] = [
    "scale",
    "secrets",
    "configs",
    "deploy",
    "image",
    "container_name",
    "build",
    "command",
    "entrypoint",
    "environment",
    "env_file",
    "depends_on",
    "ports",
    "expose",
    "volumes",
    "tmpfs",
    "read_only",
    "restart",
    "healthcheck",
    "mem_limit",
    "cpus",
    "network_mode",
    "networks",
    "cap_add",
    "cap_drop",
    "security_opt",
    "user",
    "working_dir",
    "labels",
    "profiles",
    "init",
    "stdin_open",
    "stop_grace_period",
    "stop_signal",
    "develop",
];
/// Returns the network keys of a service with their aliases.
fn attached(y: &Yaml, drivers: &BTreeMap<String, String>) -> Result<Vec<(String, Vec<String>)>> {
    let mut out = vec![];
    if let Some(map) = y.as_hash() {
        for (k, v) in map {
            let mut aliases = vec![];
            if !missing(v) {
                only(v, &["aliases"])?;
                aliases = list(&v["aliases"])?;
            }
            out.push((string(k)?, aliases));
        }
    } else if missing(y) {
        out.push(("default".into(), vec![]));
    } else {
        out.extend(list(y)?.into_iter().map(|n| (n, vec![])));
    }
    ensure!(!out.is_empty(), "Use network_mode: none without a network");
    for (net, _) in &out {
        ensure!(drivers.contains_key(net), "Unknown network {net}");
    }
    Ok(out)
}
fn watches(y: &Yaml, folder: &Path) -> Result<Vec<sync::Rule>> {
    if missing(y) {
        return Ok(vec![]);
    }
    only(y, &["watch"])?;
    if missing(&y["watch"]) {
        return Ok(vec![]);
    }
    y["watch"]
        .as_vec()
        .context("Expected list form")?
        .iter()
        .map(|rule| {
            only(rule, &["action", "path", "target", "ignore"])?;
            let action = match string(&rule["action"])?.as_str() {
                "sync" => sync::Action::Sync,
                "restart" => sync::Action::Restart,
                "sync+restart" => sync::Action::SyncRestart,
                "rebuild" => sync::Action::Rebuild,
                other => anyhow::bail!("Unsupported watch action {other}"),
            };
            let copies = matches!(action, sync::Action::Sync | sync::Action::SyncRestart);
            let target = if copies {
                string(&rule["target"]).context("A sync rule needs a target")?
            } else {
                String::new()
            };
            ensure!(
                !copies || target.starts_with('/') && !target.split('/').any(|p| p == ".."),
                "Use an absolute watch target"
            );
            Ok(sync::Rule {
                action,
                path: folder.join(compose::path_arg(&string(&rule["path"])?)?),
                target,
                ignore: list(&rule["ignore"])?,
            })
        })
        .collect()
}
// Keep each included model's original folder for build contexts, watch rules,
// env files, local binds and file grants. Unlike -f overrides, includes must
// not silently change an existing resource.
type Origins = BTreeMap<(&'static str, String), PathBuf>;
fn includes(
    root: &mut Yaml,
    folder: &Path,
    env: &Env,
    seen: &mut BTreeSet<PathBuf>,
    origins: &mut Origins,
) -> Result<()> {
    let Yaml::Hash(map) = root else {
        anyhow::bail!("Expected a Compose mapping")
    };
    let Some(items) = map.remove(&text("include")) else {
        return Ok(());
    };
    for entry in items.as_vec().context("Expected include list")? {
        let raw = if entry.as_hash().is_some() {
            only(entry, &["path"])?;
            string(&entry["path"])?
        } else {
            string(entry)?
        };
        ensure!(
            !raw.contains("://"),
            "Only local Compose includes are supported"
        );
        let file = folder
            .join(compose::path_arg(&raw)?)
            .canonicalize()
            .with_context(|| format!("Include {raw}"))?;
        ensure!(
            seen.len() < 32 && seen.insert(file.clone()),
            "Cyclic or repeated include, or more than 32 files"
        );
        let meta = file.metadata()?;
        ensure!(
            meta.is_file() && meta.len() <= 1024 * 1024,
            "Expected local Compose file up to 1 MiB"
        );
        let dir = file.parent().context("Missing include folder")?;
        let mut local = Env::new();
        let dotenv_file = dir.join(".env");
        if dotenv_file.is_file() {
            for (k, v) in dotenv(&fs::read_to_string(dotenv_file)?)? {
                if let Some(v) = v {
                    local.insert(k, v);
                }
            }
        }
        local.extend(env.clone());
        let docs = YamlLoader::load_from_str(&fs::read_to_string(&file)?)?;
        ensure!(docs.len() == 1, "Expected one document in include");
        let mut child = resolve(&docs[0], &local)?;
        includes(&mut child, dir, &local, seen, origins)?;
        only(
            &child,
            &[
                "name", "version", "services", "volumes", "networks", "secrets", "configs",
            ],
        )?;
        ensure!(
            missing(&child["x-hatch"]),
            "Set x-hatch on the parent Compose file"
        );
        for field in ["services", "volumes", "networks", "secrets", "configs"] {
            if missing(&child[field]) {
                continue;
            }
            if !map.contains_key(&text(field)) {
                map.insert(text(field), Yaml::Hash(Hash::new()));
            }
            let Some(Yaml::Hash(dest)) = map.get_mut(&text(field)) else {
                anyhow::bail!("Expected {field} mapping")
            };
            for (key, value) in child[field]
                .as_hash()
                .context("Expected included resource map")?
            {
                let name = string(key)?;
                ensure!(
                    !dest.contains_key(key),
                    "Conflicting {field} definition {name} in {raw}"
                );
                origins
                    .entry((field, name))
                    .or_insert_with(|| dir.to_owned());
                dest.insert(key.clone(), value.clone());
            }
        }
    }
    Ok(())
}
pub fn plan(
    files: &[String],
    project: Option<&str>,
    folder: &Path,
    env: &Env,
    profiles: &[String],
) -> Result<Plan> {
    let mut root = Yaml::Null;
    for raw in files {
        let docs = YamlLoader::load_from_str(raw)?;
        ensure!(docs.len() == 1, "Expected one Compose document");
        root = merge(root, resolve(&docs[0], env)?, &[]);
    }
    let mut origins = Origins::new();
    includes(&mut root, folder, env, &mut BTreeSet::new(), &mut origins)?;
    let root = &root;
    only(
        root,
        &[
            "name", "version", "services", "volumes", "networks", "secrets", "configs",
        ],
    )?;
    // Docker Compose ignores this key, so one file can serve both.
    let compatible = match &root["x-hatch"] {
        y if missing(y) => false,
        y => match string(y)?.as_str() {
            "core" => false,
            "compatible" => true,
            other => anyhow::bail!("Unknown x-hatch mode {other}. Use core or compatible"),
        },
    };
    let fallback = folder
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let name = project.or(root["name"].as_str()).unwrap_or(&fallback);
    key(name)?;
    let mut drivers = BTreeMap::from([("default".to_owned(), "bridge".to_owned())]);
    let mut ipv6 = BTreeSet::new();
    let mut udp = BTreeSet::new();
    if !missing(&root["networks"]) {
        for (net, config) in root["networks"]
            .as_hash()
            .context("Expected networks map")?
        {
            let net = string(net)?;
            key(&net)?;
            let mut driver = "bridge";
            if !missing(config) {
                only(config, &["internal", "driver", "enable_ipv6"])?;
                ensure!(
                    missing(&config["driver"]) || config["driver"].as_str() == Some("bridge"),
                    "Only bridge networks are supported"
                );
                if flag(&config["internal"], "internal")? == Some(false) {
                    driver = "outbound"
                }
                if flag(&config["enable_ipv6"], "enable_ipv6")?.unwrap_or(false) {
                    ipv6.insert(net.clone());
                }
                if flag(&config["x-hatch-udp"], "x-hatch-udp")?.unwrap_or(false) {
                    ensure!(driver == "outbound", "UDP egress requires internal: false");
                    udp.insert(net.clone());
                }
            }
            drivers.insert(net, driver.into());
        }
    }
    let mut networks = BTreeMap::new();
    let mut declared = BTreeSet::new();
    if !missing(&root["volumes"]) {
        for (v, config) in root["volumes"].as_hash().context("Expected volumes map")? {
            let v = string(v)?;
            key(&v)?;
            ensure!(
                config.is_null() || config.as_hash().is_some_and(|h| h.is_empty()),
                "Only named local volumes are supported"
            );
            declared.insert(v);
        }
    }
    let mut volumes = declared
        .iter()
        .map(|v| format!("core-{name}-{v}"))
        .collect::<BTreeSet<_>>();
    let mut files = BTreeMap::new();
    for field in ["secrets", "configs"] {
        if missing(&root[field]) {
            continue;
        }
        for (k, spec) in root[field].as_hash().context("Expected a file map")? {
            let id = string(k)?;
            ensure!(
                !id.is_empty()
                    && id.len() <= 255
                    && id != "."
                    && id != ".."
                    && id
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c)),
                "Invalid {field} name"
            );
            only(spec, &["file"])?;
            let raw =
                string(&spec["file"]).with_context(|| format!("Expected file for {field} {id}"))?;
            ensure!(!raw.is_empty(), "Empty source for {field} {id}");
            let origin = origins
                .get(&(field, id.clone()))
                .map_or(folder, PathBuf::as_path);
            let path = origin.join(compose::path_arg(&raw)?);
            ensure!(
                !path.to_str().context("Non-UTF8 path")?.contains(':'),
                "Invalid file path"
            );
            files.insert((field, id), path);
        }
    }
    let mut services = BTreeMap::new();
    let mut inactive = BTreeSet::new();
    let mut ports = BTreeSet::new();
    for (k, v) in root["services"].as_hash().context("Missing services")? {
        let svc = string(k)?;
        key(&svc)?;
        let needs = one_or_more(&v["profiles"])?;
        if !needs.is_empty()
            && !needs
                .iter()
                .any(|p| profiles.contains(p) || profiles.iter().any(|a| a == "*"))
        {
            inactive.insert(svc);
            continue;
        }
        let service = service(
            v,
            &Scope {
                project: name,
                name: &svc,
                folder: origins
                    .get(&("services", svc.clone()))
                    .map_or(folder, PathBuf::as_path),
                env,
                compatible,
                declared: &declared,
                files: &files,
                drivers: &drivers,
            },
            &mut volumes,
            &mut ports,
            &mut networks,
        )
        .with_context(|| format!("Service {svc}"))?;
        services.insert(svc, service);
    }
    ensure!(
        !services.is_empty() && services.len() <= 128,
        "Expected 1 to 128 active services"
    );
    let mut order: Vec<String> = vec![];
    while order.len() < services.len() {
        let before = order.len();
        for (k, v) in &services {
            for dep in &v.deps {
                ensure!(
                    !inactive.contains(dep),
                    "Service {k} depends on {dep}, which needs another profile"
                );
            }
            if !order.contains(k) && v.deps.iter().all(|d| order[..before].contains(d)) {
                order.push(k.clone())
            }
        }
        ensure!(order.len() > before, "Unknown service or dependency cycle");
    }
    Ok(Plan {
        secret_sources: files
            .into_iter()
            .filter_map(|((kind, _), path)| (kind == "secrets").then_some(path))
            .collect(),
        ipv6,
        udp,
        name: name.to_owned(),
        services,
        inactive,
        order,
        volumes,
        networks,
    })
}
struct Scope<'a> {
    project: &'a str,
    name: &'a str,
    folder: &'a Path,
    env: &'a Env,
    compatible: bool,
    declared: &'a BTreeSet<String>,
    files: &'a BTreeMap<(&'static str, String), PathBuf>,
    drivers: &'a BTreeMap<String, String>,
}
fn service(
    v: &Yaml,
    cx: &Scope,
    volumes: &mut BTreeSet<String>,
    ports: &mut BTreeSet<(u16, bool, bool)>,
    networks: &mut BTreeMap<String, String>,
) -> Result<Service> {
    let (name, svc) = (cx.project, cx.name);
    only(v, &SERVICE)?;
    let build = build(&v["build"], cx)?;
    let image = if missing(&v["image"]) && build.is_some() {
        format!("{name}-{svc}:latest")
    } else {
        string(&v["image"]).context("Each service needs an image or build")?
    };
    ensure!(
        !image.is_empty() && !image.starts_with('-') && !image.contains(char::is_whitespace),
        "Invalid image"
    );
    let container = if missing(&v["container_name"]) {
        format!("core-{name}-{svc}-1")
    } else {
        let n = string(&v["container_name"])?;
        ensure!(identity::routable_name(&n), "Invalid Core container name");
        n
    };
    let mut args = vec!["--name".into(), container];
    if !missing(&v["network_mode"]) {
        ensure!(
            v["network_mode"].as_str() == Some("none")
                && missing(&v["ports"])
                && missing(&v["networks"]),
            "Only network_mode: none without ports and networks is supported"
        );
    } else {
        for (net, aliases) in attached(&v["networks"], cx.drivers)? {
            let full = format!("core-{name}-{net}");
            networks.insert(net.clone(), cx.drivers[&net].clone());
            for alias in aliases {
                args.extend(["--network-alias".into(), format!("{full}={alias}")]);
            }
            args.extend(["--network".into(), full]);
        }
    }
    if flag(&v["init"], "init")? == Some(true) {
        args.push("--init".into());
    }
    if flag(&v["stdin_open"], "stdin_open")? == Some(true) {
        args.push("--interactive".into());
    }
    if !flag(&v["read_only"], "read_only")?.unwrap_or(!cx.compatible) {
        args.push("--writable".into())
    }
    if !missing(&v["restart"]) {
        let restart = string(&v["restart"])?;
        policy::validate(&restart, &Value::Null)?;
        args.extend(["--restart".into(), restart]);
    }
    let h = &v["healthcheck"];
    if !missing(h) {
        only(
            h,
            &[
                "test",
                "interval",
                "timeout",
                "start_period",
                "start_interval",
                "retries",
                "disable",
            ],
        )?;
        if flag(&h["disable"], "disable")? == Some(true) {
            args.push("--no-healthcheck".into())
        } else {
            let test = if h["test"].as_str().is_some() {
                vec!["CMD-SHELL".into(), string(&h["test"])?]
            } else {
                list(&h["test"])?
            };
            policy::validate("no", &json!({"Test":test}))?;
            args.extend(["--health-test".into(), serde_json::to_string(&test)?]);
            for k in [
                "interval",
                "timeout",
                "start_period",
                "start_interval",
                "retries",
            ] {
                if !missing(&h[k]) {
                    args.extend([format!("--health-{}", k.replace('_', "-")), string(&h[k])?]);
                }
            }
        }
    }
    for (k, option) in [
        ("mem_limit", "--memory"),
        ("cpus", "--cpus"),
        ("user", "--user"),
        ("working_dir", "--workdir"),
        ("stop_grace_period", "--stop-timeout"),
        ("stop_signal", "--stop-signal"),
    ] {
        if !missing(&v[k]) {
            args.extend([option.into(), string(&v[k])?])
        }
    }
    if !missing(&v["deploy"]) {
        only(&v["deploy"], &["resources", "replicas"])?;
    }
    let mut replicas = None;
    for value in [&v["scale"], &v["deploy"]["replicas"]] {
        if !missing(value) {
            let n = string(value)?
                .parse::<usize>()
                .context("Invalid replica count")?;
            ensure!(
                n <= 128 && replicas.is_none_or(|r| r == n),
                "Invalid or inconsistent replica counts"
            );
            replicas = Some(n);
        }
    }
    if !missing(&v["deploy"]["resources"]) {
        let deploy = &v["deploy"];

        let resources = &deploy["resources"];
        only(resources, &["limits"])?;
        let limits = &resources["limits"];
        only(limits, &["cpus", "memory"])?;
        for (key, short, flag) in [
            ("cpus", "cpus", "--cpus"),
            ("memory", "mem_limit", "--memory"),
        ] {
            if !missing(&limits[key]) {
                let value = string(&limits[key])?;
                if missing(&v[short]) {
                    args.extend([flag.into(), value]);
                } else {
                    ensure!(
                        string(&v[short])? == value,
                        "Conflicting limits for {short}"
                    );
                }
            }
        }
    }
    let drops = list(&v["cap_drop"])?;
    if cx.compatible && !drops.iter().any(|c| c == "ALL") {
        args.extend(["--cap-add".into(), "DEFAULT".into()]);
    }
    for c in list(&v["cap_add"])? {
        args.extend(["--cap-add".into(), c]);
    }
    for c in drops {
        args.extend(["--cap-drop".into(), c]);
    }
    for opt in list(&v["security_opt"])? {
        ensure!(
            matches!(
                opt.as_str(),
                "no-new-privileges:true" | "no-new-privileges=true"
            ),
            "Unsupported security option"
        )
    }
    if !missing(&v["ports"]) {
        for p in v["ports"].as_vec().context("Expected list form")? {
            let p = port(p)?;
            let host = resources::bridge::port(&p)?.key();
            ensure!(ports.insert(host), "Duplicate host port");
            args.extend(["-p".into(), p]);
        }
    }
    let mut mounted = BTreeSet::new();
    let mut ephemeral = vec![];
    if !missing(&v["volumes"]) {
        for m in v["volumes"].as_vec().context("Expected list form")? {
            let (arg, dest) = mount(m, name, svc, cx.folder, volumes, cx.declared)?;
            if (m.as_hash().is_some() && missing(&m["source"]))
                || m.as_str()
                    .is_some_and(|s| s.starts_with('/') && !s.contains(':'))
            {
                ephemeral.push(args.len() + 1);
            }
            mounted.insert(dest);
            args.extend(["-v".into(), arg]);
        }
    }
    for t in one_or_more(&v["tmpfs"])? {
        mounted.insert(t.split(':').next().unwrap_or("").to_owned());
        args.extend(["--tmpfs".into(), t]);
    }
    let mut file_mounts = vec![];
    for field in ["secrets", "configs"] {
        if missing(&v[field]) {
            continue;
        }
        for item in v[field]
            .as_vec()
            .context("Expected a list of file grants")?
        {
            let (source, target) = if item.as_hash().is_some() {
                only(item, &["source", "target"])?;
                let target = if missing(&item["target"]) {
                    None
                } else {
                    Some(string(&item["target"])?)
                };
                (string(&item["source"])?, target)
            } else {
                (string(item)?, None)
            };
            let file = cx
                .files
                .get(&(field, source.clone()))
                .with_context(|| format!("Unknown {field} source {source}"))?;
            let base = if field == "secrets" {
                "/run/secrets/"
            } else {
                "/"
            };
            let target = target.unwrap_or(source);
            let dest = if target.starts_with('/') {
                target
            } else {
                format!("{base}{target}")
            };
            ensure!(
                dest[1..]
                    .split('/')
                    .all(|part| !matches!(part, "" | "." | "..")
                        && part
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))),
                "Invalid {field} target"
            );
            ensure!(
                mounted.insert(dest.clone()),
                "Duplicate mount target {dest}"
            );
            file_mounts.push(file.clone());
            args.extend(["-v".into(), format!("{}:{dest}:ro", file.display())]);
        }
    }
    let mut vars = Env::new();
    if !missing(&v["env_file"]) {
        let files = match &v["env_file"] {
            Yaml::Array(items) => items.iter().collect(),
            one => vec![one],
        };
        for f in files {
            let (path, required) = if f.as_hash().is_some() {
                only(f, &["path", "required"])?;
                (
                    string(&f["path"])?,
                    flag(&f["required"], "required")?.unwrap_or(true),
                )
            } else {
                (string(f)?, true)
            };
            let file = cx.folder.join(compose::path_arg(&path)?);
            if !required && !file.exists() {
                continue;
            }
            let raw = fs::read_to_string(&file)
                .with_context(|| format!("Environment file {path} missing"))?;
            for (k, v) in dotenv(&raw)? {
                if let Some(v) = v.or_else(|| lookup(cx.env, &k)) {
                    vars.insert(k, v);
                }
            }
        }
    }
    for (k, v) in pairs(&v["environment"])? {
        match v.or_else(|| lookup(cx.env, &k)) {
            Some(v) => vars.insert(k, v),
            None => vars.remove(&k),
        };
    }
    for (k, v) in vars {
        args.extend(["-e".into(), format!("{k}={v}")]);
    }
    for (k, v) in pairs(&v["labels"])? {
        args.extend(["--label".into(), format!("{k}={}", v.unwrap_or_default())]);
    }
    if !missing(&v["entrypoint"]) {
        args.extend([
            "--entrypoint".into(),
            serde_json::to_string(&command(&v["entrypoint"])?)?,
        ]);
    }
    let mut conditions = json!({});
    let deps = if let Some(map) = v["depends_on"].as_hash() {
        let mut deps = vec![];
        for (dep, cfg) in map {
            only(cfg, &["condition"])?;
            let c = string(&cfg["condition"])?;
            ensure!(
                matches!(
                    c.as_str(),
                    "service_started" | "service_healthy" | "service_completed_successfully"
                ),
                "Unsupported condition"
            );
            conditions[string(dep)?] = json!(c);
            deps.push(string(dep)?);
        }
        deps
    } else {
        list(&v["depends_on"])?
    };
    Ok(Service {
        replicas,
        fixed: !missing(&v["container_name"]) || v["ports"].as_vec().is_some_and(|p| !p.is_empty()),
        ephemeral,
        options: args,
        command: command(&v["command"])?,
        deps,
        conditions,
        image,
        build,
        mounted,
        file_mounts,
        isolated: v["network_mode"].as_str() == Some("none"),
        watch: watches(&v["develop"], cx.folder)?,
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    fn parse(raw: &str) -> Result<Plan> {
        let env = Env::from([
            ("HATCH_T_TAG".into(), "1.37".into()),
            ("HATCH_T_EMPTY".into(), "".into()),
        ]);
        plan(
            &raw.split("\n---\n").map(String::from).collect::<Vec<_>>(),
            None,
            Path::new("/tmp/demo"),
            &env,
            &[],
        )
    }
    fn has(s: &Service, pair: [&str; 2]) -> bool {
        s.options.windows(2).any(|w| w == pair)
    }
    #[test]
    fn included_files_keep_their_directory() -> Result<()> {
        let tmp = Stage::new("/tmp")?;
        let sub = tmp.0.join("common");
        fs::create_dir(&sub)?;
        fs::write(
            sub.join("compose.yaml"),
            "services: {db: {build: ./image, configs: [settings]}}\nconfigs: {settings: {file: ./settings}}",
        )?;
        let load = |root: &str| plan(&[root.to_owned()], Some("demo"), &tmp.0, &Env::new(), &[]);
        let p =
            load("include: [common/compose.yaml]\nservices: {web: {image: a, depends_on: [db]}}")?;
        assert_eq!(p.order, ["db", "web"]);
        assert_eq!(
            p.services["db"].build.as_ref().unwrap().context,
            sub.join("image")
        );
        assert_eq!(p.services["db"].file_mounts, [sub.join("settings")]);
        assert!(load("include: [common/compose.yaml]\nservices: {db: {image: b}}").is_err());
        fs::write(sub.join("compose.yaml"), "include: [compose.yaml]")?;
        assert!(load("include: [common/compose.yaml]").is_err());
        Ok(())
    }
    #[test]
    fn port_families_and_protocols() -> Result<()> {
        let p = parse(
            "services: {web: {image: a, ports: ['8080:80/tcp','8080:80/udp', {target: 80, published: 8080, host_ip: '::1'}]}}\nnetworks: {default: {internal: false, enable_ipv6: true, x-hatch-udp: true}}",
        )?;
        assert!(p.ipv6.contains("default") && p.udp.contains("default"));
        assert!(has(&p.services["web"], ["-p", "[::1]:8080:80"]));
        assert!(parse("services: {a: {image: a, ports: ['8080:80/udp','8080:81/udp']}}").is_err());
        Ok(())
    }
    #[test]
    fn file_grants_and_limits() {
        let p = parse("secrets: {token: {file: token.txt}}\nconfigs: {conf: {file: settings.ini}}\nservices:\n  app:\n    image: a\n    secrets: [token]\n    configs: [{source: conf, target: /etc/demo.ini}]\n    deploy: {resources: {limits: {memory: 128m, cpus: 0.5}}}").unwrap();
        let s = &p.services["app"];
        assert!(has(s, ["-v", "/tmp/demo/token.txt:/run/secrets/token:ro"]));
        assert!(has(s, ["-v", "/tmp/demo/settings.ini:/etc/demo.ini:ro"]));
        assert!(has(s, ["--memory", "128m"]) && has(s, ["--cpus", "0.5"]));
        assert!(parse("services: {app: {image: a, secrets: [missing]}}").is_err());
        assert!(parse("configs: {x: {file: settings}}\nservices: {app: {image: a, configs: [{source: x, target: '../bad'}]}}").is_err());
        assert!(
            parse("services: {app: {image: a, cpus: 1, deploy: {resources: {limits: {cpus: 2}}}}}")
                .is_err()
        );
    }
    #[test]
    fn ordered() {
        let p = parse("services:\n  api: {image: busybox, depends_on: [db]}\n  db: {image: busybox}\n  worker: {image: busybox}").unwrap();
        assert_eq!(p.order, ["db", "worker", "api"]);
        let picked = p.select(&["api".into()]).unwrap();
        assert_eq!(picked.into_iter().collect::<Vec<_>>(), ["api", "db"]);
        assert!(p.select(&["nope".into()]).is_err());
    }
    #[test]
    fn native_build_grants_are_separate_from_runtime() -> Result<()> {
        let p = parse(
            "secrets: {cred: {file: ./token}}\nservices:\n  api:\n    build:\n      context: ./src\n      labels: {revision: r3}\n      pull: true\n      no_cache: true\n      network: none\n      platforms: [linux/amd64]\n      secrets: [{source: cred, target: registry}]",
        )?;
        let service = &p.services["api"];
        let recipe = service.build.as_ref().unwrap();
        assert_eq!(recipe.secrets["registry"], Path::new("/tmp/demo/token"));
        assert_eq!(recipe.labels, vec![("revision".into(), "r3".into())]);
        assert!(recipe.pull && recipe.no_cache);
        assert!(service.file_mounts.is_empty());
        assert!(!service.options.iter().any(|arg| arg.contains("token")));
        for build in [
            "{secrets: [cred,cred]}",
            "{secrets: [{source: cred, target: ../token}]}",
            "{secrets: [{source: cred, uid: 42}]}",
            "{platforms: [linux/arm64]}",
            "{x-hatch-builder: other}",
        ] {
            assert!(
                parse(&format!(
                    "secrets: {{cred: {{file: token}}}}\nservices: {{api: {{build: {build}}}}}"
                ))
                .is_err()
            );
        }
        Ok(())
    }
    #[test]
    fn compose_build() {
        let p = parse("services: {web: {build: {context: ./web, dockerfile: dev.Dockerfile, target: dev, args: {TAG: $HATCH_T_TAG}}}}").unwrap();
        let web = &p.services["web"];
        assert_eq!(web.image, "demo-web:latest");
        let b = web.build.as_ref().unwrap();
        assert_eq!(b.context, Path::new("/tmp/demo/./web"));
        assert_eq!(b.dockerfile.as_deref(), Some("dev.Dockerfile"));
        assert_eq!(b.args, [("TAG".to_string(), "1.37".to_string())]);
        assert!(parse("services: {web: {build: {context: ., secrets: [x]}}}").is_err());
    }
    #[test]
    fn invalid() {
        for raw in [
            "services: {web: {image: a, privileged: true}}",
            "services: {web: {image: a, depends_on: [web]}}",
            "services: {web: {image: a, volumes: ['data:/data']}}",
            "services: {web: {image: a, command: 'echo \"open'}}",
            "x-hatch: fast\nservices: {web: {image: a}}",
        ] {
            assert!(parse(raw).is_err(), "{raw}");
        }
    }
    #[test]
    fn variables() {
        let env = Env::from([
            ("HATCH_T_A".into(), "x".into()),
            ("HATCH_T_E".into(), "".into()),
        ]);
        for (raw, want) in [
            ("$HATCH_T_A-1", "x-1"),
            ("${HATCH_T_A}${HATCH_T_E}", "x"),
            ("${HATCH_T_E:-d}", "d"),
            ("${HATCH_T_E-d}", ""),
            ("${HATCH_T_NO:-${HATCH_T_A}y}", "xy"),
            ("${HATCH_T_A:+set}${HATCH_T_NO+set}", "set"),
            ("a$$b", "a$b"),
        ] {
            assert_eq!(expand(raw, &env).unwrap(), want, "{raw}");
        }
        for raw in ["${HATCH_T_NO:?need it}", "${HATCH_T_A", "cost $5", "${}"] {
            assert!(expand(raw, &env).is_err(), "{raw}");
        }
    }
    #[test]
    fn environment_files() {
        let got = dotenv("# c\nA=1 # note\nexport B='x #y'\nC=\"l\\n2\"\nD=\nE\n").unwrap();
        let want = [
            ("A", Some("1")),
            ("B", Some("x #y")),
            ("C", Some("l\n2")),
            ("D", Some("")),
            ("E", None),
        ];
        assert_eq!(got, want.map(|(k, v)| (k.to_string(), v.map(String::from))));
        assert!(dotenv("A='x").is_err());
    }
    #[test]
    fn service_options() {
        let p = parse(
            "x-base: &base {restart: always, user: '1000'}\nservices:\n  web:\n    <<: *base\n    image: busybox:${HATCH_T_TAG}\n    user: app\n    entrypoint: /bin/sh -c\n    command: 'echo \"a b\"'\n    cap_add: [CHOWN]\n    volumes: ['./src:/app:ro', /app/node_modules, 'data:/data']\n  extra: {image: a, profiles: [debug]}\nvolumes: {data: }",
        )
        .unwrap();
        let web = &p.services["web"];
        assert_eq!(web.image, "busybox:1.37");
        assert_eq!(web.command, ["echo", "a b"]);
        assert!(has(web, ["--restart", "always"]) && has(web, ["--user", "app"]));
        assert!(has(web, ["--entrypoint", "[\"/bin/sh\",\"-c\"]"]));
        assert!(has(web, ["--cap-add", "CHOWN"]));
        assert!(has(web, ["-v", "/tmp/demo/./src:/app:ro"]));
        assert!(has(
            web,
            ["-v", "core-demo-web-app-node-modules:/app/node_modules:rw"]
        ));
        assert!(has(web, ["-v", "core-demo-data:/data:rw"]));
        assert!(p.volumes.contains("core-demo-web-app-node-modules"));
        assert!(p.inactive.contains("extra"));
        assert!(!web.options.contains(&"--writable".to_string()));
    }
    #[test]
    fn later_files_override() {
        let p = parse("services:\n  web:\n    build: ./web\n    command: [a, b]\n    environment: [A=1, B=2]\n    ports: ['80:80']\n    volumes: ['./src:/app', 'data:/data']\n    depends_on: [db]\n  db: {image: a}\nvolumes: {data: }\n---\nservices:\n  web:\n    build: {target: dev}\n    command: [c]\n    environment: {B: 3}\n    ports: ['81:81']\n    volumes: ['./other:/app']\n    depends_on: {db: {condition: service_healthy}}\n  tool: {image: a}").unwrap();
        let web = &p.services["web"];
        assert_eq!(web.command, ["c"]);
        let build = web.build.as_ref().unwrap();
        assert!(build.context.ends_with("web") && build.target.as_deref() == Some("dev"));
        for pair in [
            ["-e", "A=1"],
            ["-e", "B=3"],
            ["-p", "80:80"],
            ["-p", "81:81"],
            ["-v", "/tmp/demo/./other:/app:rw"],
            ["-v", "core-demo-data:/data:rw"],
        ] {
            assert!(has(web, pair), "{pair:?}");
        }
        assert!(!web.options.iter().any(|o| o.contains("./src")));
        assert_eq!(web.conditions["db"], "service_healthy");
        assert!(p.services.contains_key("tool"));
    }
    #[test]
    fn separate_networks() {
        let p = parse("services:\n  web: {image: a, networks: [front, back]}\n  db: {image: a, networks: {back: {aliases: [store]}}}\nnetworks: {front: {internal: false}, back: }").unwrap();
        assert_eq!(
            p.networks,
            BTreeMap::from([
                ("front".into(), "outbound".into()),
                ("back".into(), "bridge".into())
            ])
        );
        assert!(has(&p.services["web"], ["--network", "core-demo-front"]));
        assert!(has(&p.services["web"], ["--network", "core-demo-back"]));
        assert!(has(
            &p.services["db"],
            ["--network-alias", "core-demo-back=store"]
        ));
        assert!(parse("services: {a: {image: a, networks: [nope]}}").is_err());
        assert!(parse("services: {a: {image: a, networks: []}}").is_err());
    }
    #[test]
    fn process_options() {
        let p = parse("services:\n  a:\n    image: a\n    init: true\n    stdin_open: true\n    stop_grace_period: 1m30s\n    stop_signal: SIGINT\n    develop: {watch: [{action: sync, path: ./src, target: /app, ignore: [x/]}, {action: rebuild, path: go.mod}]}").unwrap();
        let a = &p.services["a"];
        assert!(a.options.contains(&"--init".to_string()));
        assert!(a.options.contains(&"--interactive".to_string()));
        assert!(has(a, ["--stop-timeout", "1m30s"]) && has(a, ["--stop-signal", "SIGINT"]));
        assert_eq!(a.watch.len(), 2);
        assert_eq!(a.watch[1].action, sync::Action::Rebuild);
        assert!(
            parse("services: {a: {image: a, develop: {watch: [{action: sync, path: .}]}}}")
                .is_err()
        );
    }
    #[test]
    fn compatible_mode_is_opt_in() {
        let p = parse("x-hatch: compatible\nservices:\n  a: {image: a}\n  b: {image: a, cap_drop: [ALL], read_only: true}").unwrap();
        assert!(has(&p.services["a"], ["--cap-add", "DEFAULT"]));
        assert!(p.services["a"].options.contains(&"--writable".to_string()));
        assert!(!p.services["b"].options.contains(&"DEFAULT".to_string()));
        assert!(!p.services["b"].options.contains(&"--writable".to_string()));
    }
}
