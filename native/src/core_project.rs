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
    /// Container options before the image.
    pub options: Vec<String>,
    pub command: Vec<String>,
    pub deps: Vec<String>,
    pub conditions: Value,
    pub image: String,
    pub build: Option<builder::Recipe>,
    /// Destinations that already have a mount.
    pub mounted: BTreeSet<String>,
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
    pub name: String,
    pub services: BTreeMap<String, Service>,
    /// Defined services that no active profile selects.
    pub inactive: BTreeSet<String>,
    /// Full Core volume names.
    pub volumes: BTreeSet<String>,
    pub order: Vec<String>,
    pub driver: String,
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
fn build(v: &Yaml, folder: &Path, env: &Env) -> Result<Option<builder::Recipe>> {
    if missing(v) {
        return Ok(None);
    }
    let context = if v.as_hash().is_some() {
        only(v, &["context", "dockerfile", "args", "target"])?;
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
    Ok(Some(builder::Recipe {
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
        raw = format!("{}:{raw}", string(&y["host_ip"])?);
    }
    if !missing(&y["protocol"]) {
        raw = format!("{raw}/{}", string(&y["protocol"])?);
    }
    Ok(raw)
}
const SERVICE: [&str; 27] = [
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
    "cap_add",
    "cap_drop",
    "security_opt",
    "user",
    "working_dir",
    "labels",
    "profiles",
    "init",
    "stdin_open",
];
pub fn plan(
    raw: &str,
    project: Option<&str>,
    folder: &Path,
    env: &Env,
    profiles: &[String],
) -> Result<Plan> {
    let docs = YamlLoader::load_from_str(raw)?;
    ensure!(docs.len() == 1, "Expected one Compose document");
    let root = &resolve(&docs[0], env)?;
    only(
        root,
        &["name", "version", "services", "volumes", "networks"],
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
    let mut driver = "bridge";
    if !missing(&root["networks"]) {
        only(&root["networks"], &["default"])?;
        let network = &root["networks"]["default"];
        if !missing(network) {
            only(network, &["internal", "driver"])?;
            ensure!(
                missing(&network["driver"]) || network["driver"].as_str() == Some("bridge"),
                "Only default bridge networking is supported"
            );
            if flag(&network["internal"], "internal")? == Some(false) {
                driver = "outbound"
            }
        }
    }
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
                folder,
                env,
                compatible,
                declared: &declared,
            },
            &mut volumes,
            &mut ports,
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
        name: name.to_owned(),
        services,
        inactive,
        order,
        volumes,
        driver: driver.into(),
    })
}
struct Scope<'a> {
    project: &'a str,
    name: &'a str,
    folder: &'a Path,
    env: &'a Env,
    compatible: bool,
    declared: &'a BTreeSet<String>,
}
fn service(
    v: &Yaml,
    cx: &Scope,
    volumes: &mut BTreeSet<String>,
    ports: &mut BTreeSet<u16>,
) -> Result<Service> {
    let (name, svc) = (cx.project, cx.name);
    only(v, &SERVICE)?;
    let build = build(&v["build"], cx.folder, cx.env)?;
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
            v["network_mode"].as_str() == Some("none") && missing(&v["ports"]),
            "Only network_mode: none can override the default bridge"
        );
    } else {
        args.extend(["--network".into(), format!("core-{name}-default")])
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
    ] {
        if !missing(&v[k]) {
            args.extend([option.into(), string(&v[k])?])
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
            let (host, _) = resources::bridge::port(&p)?;
            ensure!(ports.insert(host), "Duplicate host port");
            args.extend(["-p".into(), p]);
        }
    }
    let mut mounted = BTreeSet::new();
    if !missing(&v["volumes"]) {
        for m in v["volumes"].as_vec().context("Expected list form")? {
            let (arg, dest) = mount(m, name, svc, cx.folder, volumes, cx.declared)?;
            mounted.insert(dest);
            args.extend(["-v".into(), arg]);
        }
    }
    for t in one_or_more(&v["tmpfs"])? {
        mounted.insert(t.split(':').next().unwrap_or("").to_owned());
        args.extend(["--tmpfs".into(), t]);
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
        options: args,
        command: command(&v["command"])?,
        deps,
        conditions,
        image,
        build,
        mounted,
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
        plan(raw, None, Path::new("/tmp/demo"), &env, &[])
    }
    fn has(s: &Service, pair: [&str; 2]) -> bool {
        s.options.windows(2).any(|w| w == pair)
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
    fn compatible_mode_is_opt_in() {
        let p = parse("x-hatch: compatible\nservices:\n  a: {image: a}\n  b: {image: a, cap_drop: [ALL], read_only: true}").unwrap();
        assert!(has(&p.services["a"], ["--cap-add", "DEFAULT"]));
        assert!(p.services["a"].options.contains(&"--writable".to_string()));
        assert!(!p.services["b"].options.contains(&"DEFAULT".to_string()));
        assert!(!p.services["b"].options.contains(&"--writable".to_string()));
    }
}
