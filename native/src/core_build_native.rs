//! Native multi-stage frontend. Plan every instruction before doing any
//! work. A failed RUN is never replayed with another backend.
use super::*;
use serde::{Deserialize, Serialize};
#[path = "core_build_steps.rs"]
mod steps;
use std::{collections::BTreeMap, path::Component};
#[path = "core_build_copy.rs"]
mod copy;
#[path = "core_build_run.rs"]
mod launch;
#[path = "core_build_syntax.rs"]
mod syntax;
type Vars = BTreeMap<String, String>;
#[derive(Serialize)]
pub(super) struct Plan {
    stages: Vec<BuildStage>,
    globals: Vars,
}
#[derive(Clone, Serialize)]
struct BuildStage {
    base: String,
    parent: Option<usize>,
    steps: Vec<Step>,
    needed: bool,
}
impl BuildStage {
    fn dependencies(&self) -> impl Iterator<Item = usize> + '_ {
        self.parent.into_iter().chain(
            self.steps
                .iter()
                .flat_map(|step| match step {
                    Step::Copy(c) => c.from.as_slice(),
                    Step::Run(_, _, links) => links.as_slice(),
                    _ => &[],
                })
                .copied(),
        )
    }
    fn bases(&self) -> impl Iterator<Item = &str> {
        (self.parent.is_none() && self.base != "scratch")
            .then_some(self.base.as_str())
            .into_iter()
            .chain(self.steps.iter().filter_map(|step| match step {
                Step::Copy(c) => c.external.as_deref(),
                _ => None,
            }))
    }
}
impl Plan {
    pub(super) fn bases(&self) -> std::collections::BTreeSet<&str> {
        self.stages
            .iter()
            .filter(|s| s.needed)
            .flat_map(BuildStage::bases)
            .collect()
    }
    pub(super) fn ensure_bases(&self, pull: bool) -> Result<()> {
        for name in self.bases() {
            if pull {
                let tag = format!("hatch-refresh:{}", &random_id()?[..24]);
                image::pull_as(name, &tag)?;
                image::retag(&tag, name)?;
            } else if image::find(name).is_err()
                && let Err(e) = image::pull(name)
                && image::find(name).is_err()
            {
                return Err(e);
            }
        }
        Ok(())
    }
    pub(super) fn cache_inputs(
        &self,
        recipe: &Recipe,
        tmp: &Path,
        bases: &Bases,
    ) -> Result<Option<CacheInputs>> {
        let dynamic = self
            .stages
            .iter()
            .filter(|s| s.needed)
            .flat_map(|s| &s.steps)
            .any(|s| match s {
                Step::Trigger(_) => true,
                Step::Run(_, flags, _) => flags.iter().any(|f| f.starts_with("--mount=")),
                _ => false,
            });
        if recipe.outbound
            || !recipe.secrets.is_empty()
            || dynamic
            || tmp.starts_with(recipe.context.canonicalize()?)
        {
            return Ok(None);
        }
        let mut ids = vec![];
        for (name, base) in bases {
            let info = &base.data["info"][0];
            if !info["Config"]["OnBuild"].is_null() || !info["Id"].is_string() {
                return Ok(None);
            }
            let migrated = base.path.join("migrated-oci");
            let local = if migrated.try_exists()? {
                read(&migrated)?
            } else {
                Value::Null
            };
            ids.push((name, &info["Id"], &base.data["manifest"], local));
        }
        let scan = compose::context::scan(recipe, &tmp.join("context-index"), false)?;
        let seed = compose::sha(&serde_json::to_vec(&(
            "native-v5",
            "linux/amd64",
            ids,
            &recipe.args,
            &scan.ignore,
            &recipe.target,
            &recipe.dockerfile,
            &self.globals,
        ))?)?;
        let key = compose::sha(&serde_json::to_vec(&(&seed, &scan.digest, self))?)?;
        Ok(Some(CacheInputs { key, seed, scan }))
    }
}
#[derive(Clone, Serialize)]
struct Transfer {
    op: String,
    flags: Vec<String>,
    from: Option<usize>,
    external: Option<String>,
    inline: Option<(String, bool)>,
    paths: Vec<String>,
    to: String,
}
#[derive(Clone, Serialize)]
enum Step {
    Workdir(String),
    Copy(Transfer),
    Run(String, Vec<String>, Vec<usize>),
    Command(&'static str, String),
    Trigger(String),
    Volume(String),
    Port(String),
    Set(&'static str, Value),
    Arg(String, Option<String>),
    Env(String, String),
    Map(&'static str, String, Value),
}
fn command(raw: &str, cfg: &Value) -> Result<Vec<String>> {
    if raw
        .strip_prefix('[')
        .is_some_and(|s| s.trim_start().starts_with('"') || s.trim_start().starts_with(']'))
    {
        let args: Vec<String> = serde_json::from_str(raw)?;
        ensure!(!args.is_empty(), "Empty command");
        Ok(args)
    } else {
        let mut shell: Vec<String> = if cfg["Shell"].is_array() {
            serde_json::from_value(cfg["Shell"].clone())?
        } else {
            vec!["/bin/sh".into(), "-c".into()]
        };
        ensure!(!shell.is_empty(), "Empty SHELL");
        shell.push(raw.into());
        Ok(shell)
    }
}
fn port(raw: &str) -> Result<String> {
    let (n, proto) = raw.split_once('/').unwrap_or((raw, "tcp"));
    ensure!(
        n.parse::<u16>()? > 0 && matches!(proto, "tcp" | "udp"),
        "Invalid port"
    );
    Ok(format!("{n}/{proto}"))
}

fn arg(raw: &str) -> Result<(String, Option<String>)> {
    let (name, default) = raw
        .split_once('=')
        .map_or((raw, None), |(k, v)| (k, Some(v.to_owned())));
    ensure!(
        !name.is_empty() && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_'),
        "Invalid ARG name"
    );
    Ok((name.to_owned(), default))
}
fn expand(text: &str, env: &Vars, args: &Vars) -> Result<String> {
    let mut out = String::new();
    let mut rest = text;
    while let Some((prefix, right)) = rest.split_once('$') {
        out.push_str(prefix);
        if let Some(literal) = right.strip_prefix('$') {
            out.push('$');
            rest = literal;
            continue;
        }
        let braced = right.starts_with('{');
        let right = right.strip_prefix('{').unwrap_or(right);
        let n = right
            .bytes()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == b'_')
            .count();
        ensure!(n > 0, "Invalid variable");
        let (key, suffix) = right.split_at(n);
        let value = env.get(key).or_else(|| args.get(key));
        if braced && (suffix.starts_with(":-") || suffix.starts_with(":+")) {
            let (other, tail) = suffix[2..]
                .split_once('}')
                .context("Unclosed variable expression")?;
            let present = value.is_some_and(|v| !v.is_empty());
            if present == suffix.starts_with(":+") {
                out.push_str(other);
            } else if let Some(value) = value {
                out.push_str(value);
            }
            rest = tail;
            continue;
        }
        rest = if braced {
            suffix
                .strip_prefix('}')
                .context("Unsupported variable expression")?
        } else {
            suffix
        };
        out.push_str(value.with_context(|| format!("Undefined variable {key}"))?);
    }
    out.push_str(rest);
    Ok(out)
}
fn select(raw: &str, names: &BTreeMap<String, usize>, count: usize) -> Result<usize> {
    names
        .get(&raw.to_ascii_lowercase())
        .copied()
        .or_else(|| raw.parse::<usize>().ok())
        .filter(|n| *n < count)
        .context("Expected an earlier stage name or index")
}
fn dockerfile(text: &str, options: &[(String, String)], target: Option<&str>) -> Result<Plan> {
    let mut stages: Vec<BuildStage> = vec![];
    let mut names = BTreeMap::new();
    let mut globals = Vars::from([
        ("TARGETPLATFORM".into(), "linux/amd64".into()),
        ("BUILDPLATFORM".into(), "linux/amd64".into()),
        ("TARGETOS".into(), "linux".into()),
        ("BUILDOS".into(), "linux".into()),
        ("TARGETARCH".into(), "amd64".into()),
        ("BUILDARCH".into(), "amd64".into()),
    ]);

    for syntax::Instruction { op, raw, inline } in syntax::instructions(text)? {
        let v = raw.as_str();
        if op == "ARG" && stages.is_empty() {
            let fields = syntax::words(v)?;
            ensure!(fields.len() == 1, "Multi-value ARG");
            let (name, default) = arg(&fields[0])?;
            if let Some((_, value)) = options.iter().rev().find(|(k, _)| k == &name) {
                globals.insert(name, value.clone());
            } else if let Some(value) = default {
                let val = expand(&value, &globals, &Vars::new())?;
                globals.insert(name, val);
            }
            continue;
        }
        if op == "FROM" {
            let (flags, v) = syntax::flags(v)?;
            for flag in flags {
                ensure!(
                    expand(&flag, &globals, &Vars::new())? == "--platform=linux/amd64",
                    "Only linux/amd64 bases are supported"
                );
            }
            let fields = v.split_whitespace().collect::<Vec<_>>();
            let base = expand(
                fields.first().context("Missing base")?,
                &globals,
                &Vars::new(),
            )?;
            ensure!(
                !base.is_empty() && !base.contains(char::is_whitespace),
                "Invalid base"
            );
            let parent = names.get(&base.to_ascii_lowercase()).copied();
            if let [_, keyword, name] = fields.as_slice() {
                ensure!(
                    keyword.eq_ignore_ascii_case("as")
                        && name.as_bytes()[0].is_ascii_alphabetic()
                        && name
                            .bytes()
                            .all(|c| c.is_ascii_alphanumeric() || b"_-.".contains(&c)),
                    "Invalid stage"
                );
                ensure!(
                    names
                        .insert(name.to_ascii_lowercase(), stages.len())
                        .is_none(),
                    "Duplicate stage name"
                );
            } else {
                ensure!(fields.len() == 1, "Invalid FROM");
            }
            stages.push(BuildStage {
                base,
                parent,
                steps: vec![],
                needed: false,
            });
            continue;
        }
        let count = stages.len();
        let steps = &mut stages.last_mut().context("Expected FROM")?.steps;
        let step = match op.as_str() {
            "WORKDIR" => Step::Workdir(v.into()),
            "USER" => Step::Set("User", json!(v)),
            "CMD" => Step::Command("Cmd", v.into()),
            "ENTRYPOINT" => Step::Command("Entrypoint", v.into()),
            "SHELL" => {
                let shell: Vec<String> = serde_json::from_str(v).context("SHELL requires JSON")?;
                ensure!(!shell.is_empty(), "Empty SHELL");
                Step::Set("Shell", json!(shell))
            }
            "STOPSIGNAL" => Step::Set("StopSignal", json!(process::signal(v)?)),
            "HEALTHCHECK" => Step::Set("Healthcheck", syntax::health(v)?),
            "VOLUME" | "EXPOSE" => {
                let values = syntax::words(v)?;
                ensure!(!values.is_empty(), "Missing values");
                for value in values {
                    steps.push(if op == "VOLUME" {
                        Step::Volume(value)
                    } else {
                        Step::Port(value)
                    });
                }
                continue;
            }
            "ONBUILD" => {
                let prefix = v
                    .split_whitespace()
                    .next()
                    .context("Missing trigger")?
                    .to_ascii_uppercase();
                ensure!(
                    !matches!(prefix.as_str(), "ONBUILD" | "FROM" | "MAINTAINER"),
                    "Invalid ONBUILD trigger"
                );
                Step::Trigger(v.into())
            }
            "RUN" => {
                let (mut flags, cmd) = syntax::flags(v)?;
                let mut links = vec![];
                for f in &mut flags {
                    if let Some(opts) = f.strip_prefix("--mount=") {
                        let mut normalized = vec![];
                        for option in opts.split(',') {
                            if let Some(name) = option.strip_prefix("from=") {
                                let i = select(name, &names, count - 1)?;
                                links.push(i);
                                normalized.push(format!("from={i}"));
                            } else {
                                normalized.push(option.to_owned());
                            }
                        }
                        *f = format!("--mount={}", normalized.join(","));
                    }
                }
                launch::validate(&flags)?;
                Step::Run(cmd.into(), flags, links)
            }
            "ARG" => {
                let fields = syntax::words(v)?;
                ensure!(fields.len() == 1, "Expected ARG NAME[=value]");
                let (k, d) = arg(&fields[0])?;
                Step::Arg(k, d)
            }
            "ENV" | "LABEL" => {
                let fields = syntax::words(v)?;
                ensure!(!fields.is_empty(), "Missing assignment");
                if op == "ENV" && fields.len() > 1 && !fields[0].contains('=') {
                    steps.push(Step::Env(fields[0].clone(), fields[1..].join(" ")));
                } else {
                    for pair in fields {
                        let (k, val) = pair.split_once('=').context("Expected KEY=value")?;
                        ensure!(!k.is_empty(), "Missing key");
                        steps.push(if op == "ENV" {
                            Step::Env(k.into(), val.into())
                        } else {
                            Step::Map("Labels", k.into(), json!(val))
                        });
                    }
                }
                continue;
            }
            "COPY" | "ADD" => {
                let (options, body) = syntax::flags(v)?;
                let mut from = None;
                let mut external = None;
                let mut flags = vec![];
                for opt in options {
                    if let Some(name) = opt.strip_prefix("--from=") {
                        ensure!(
                            op == "COPY"
                                && from.is_none()
                                && external.is_none()
                                && inline.is_none(),
                            "Invalid --from"
                        );
                        if let Ok(n) = select(name, &names, count - 1) {
                            from = Some(n);
                        } else {
                            ensure!(
                                !name.is_empty()
                                    && name.parse::<usize>().is_err()
                                    && !names.contains_key(&name.to_ascii_lowercase()),
                                "Invalid stage reference"
                            );
                            external = Some(name.to_string());
                        }
                    } else {
                        flags.push(opt)
                    }
                }
                let mut paths = syntax::words(body)?;
                ensure!(paths.len() >= 2, "Expected source and destination");
                let to = paths.pop().unwrap();
                ensure!(
                    paths.len() == 1 || to.ends_with('/'),
                    "Multiple sources need directory destination"
                );
                Step::Copy(Transfer {
                    op,
                    flags,
                    from,
                    external,
                    inline,
                    paths,
                    to,
                })
            }
            "MAINTAINER" => Step::Set("Author", json!(v)),
            _ => anyhow::bail!("Unsupported instruction {op}"),
        };
        steps.push(step);
    }
    ensure!(!stages.is_empty(), "Missing FROM");
    let last = if let Some(t) = target {
        select(t, &names, stages.len())?
    } else {
        stages.len() - 1
    };
    stages.truncate(last + 1);
    let mut pending = vec![last];
    while let Some(n) = pending.pop() {
        let s = &mut stages[n];
        if s.needed {
            continue;
        }
        s.needed = true;
        pending.extend(s.dependencies());
    }
    Ok(Plan { stages, globals })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Hatchfile {
    image: Image,
    #[serde(default)]
    step: Vec<Instruction>,
    run: Option<Run>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Image {
    from: String,
    workdir: Option<String>,
    user: Option<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Instruction {
    copy: Option<Vec<String>>,
    to: Option<String>,
    run: Option<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Run {
    command: Option<Vec<String>>,
    entrypoint: Option<Vec<String>>,
    #[serde(default)]
    ports: Vec<u16>,
}
fn hatchfile(text: &str) -> Result<Plan> {
    let f: Hatchfile = toml::from_str(text)?;
    let mut steps = vec![];
    if let Some(w) = f.image.workdir {
        steps.push(Step::Workdir(w));
    }
    for (k, v) in f.image.env {
        steps.push(Step::Env(k, v));
    }
    if let Some(u) = f.image.user {
        steps.push(Step::Set("User", json!(u)));
    }
    for s in f.step {
        steps.push(match (s.copy, s.run, s.to) {
            (Some(files), None, to) if !files.is_empty() => Step::Copy(Transfer {
                op: "COPY".into(),
                flags: vec![],
                from: None,
                external: None,
                inline: None,
                paths: files,
                to: to.unwrap_or_else(|| "./".into()),
            }),
            (None, Some(cmd), None) => Step::Run(cmd, vec![], vec![]),
            _ => anyhow::bail!("Each Hatchfile step requires either copy or run"),
        });
    }
    if let Some(r) = f.run {
        if let Some(v) = r.entrypoint {
            steps.push(Step::Set("Entrypoint", json!(v)));
        }
        if let Some(v) = r.command {
            steps.push(Step::Set("Cmd", json!(v)));
        }
        for n in r.ports {
            steps.push(Step::Port(n.to_string()));
        }
    }
    Ok(Plan {
        globals: Vars::new(),
        stages: vec![BuildStage {
            base: f.image.from,
            parent: None,
            steps,
            needed: true,
        }],
    })
}
pub(super) fn plan(file: &Path, recipe: &Recipe) -> Result<Plan> {
    let text = fs::read_to_string(file)?;
    if file.file_name().is_some_and(|n| n == "Hatchfile") {
        ensure!(
            recipe.target.is_none() && recipe.args.is_empty(),
            "Hatchfile uses image.env and a single stage"
        );
        hatchfile(&text)
    } else {
        dockerfile(&text, &recipe.args, recipe.target.as_deref())
    }
}
// No host-side operation follows an image symlink, including dangling links
// created by an earlier RUN. The staged root is private and RUN is synchronous.
fn checked(base: &Path, relative: &Path) -> Result<PathBuf> {
    let mut path = base.to_owned();
    for c in relative.components() {
        if c == Component::CurDir {
            continue;
        }
        let Component::Normal(name) = c else {
            anyhow::bail!("Path outside build root")
        };
        path.push(name);
        match fs::symlink_metadata(&path) {
            Ok(m) => ensure!(
                !m.is_symlink(),
                "Native COPY/WORKDIR cannot follow symlinks"
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(path)
}
fn relative(cwd: &str, text: &str) -> Result<PathBuf> {
    let path = Path::new(cwd).join(text);
    Ok(path.strip_prefix("/")?.to_owned())
}
fn prepare(base: &str, tmp: &Path, root: &Path, bases: &Bases) -> Result<Value> {
    if base == "scratch" {
        fs::create_dir(root)?;
        return Ok(json!({}));
    }
    let _hold = layers::hold()?;
    let dir = &bases.get(base).context("Missing base snapshot")?.path;
    let cfg = base_config(dir)?;
    let clone = |source: &Path| {
        check(
            Command::new("/usr/bin/cp")
                .args(["-a", "--reflink=auto", "--"])
                .arg(source)
                .arg(root),
        )
    };
    if let Some(names) = layers::of(dir)? {
        overlay::view(&names, tmp, clone)?;
    } else {
        clone(&dir.join("rootfs"))?;
    }
    Ok(cfg)
}
fn base_config(dir: &Path) -> Result<Value> {
    let mut cfg = read(&dir.join("image"))?["info"][0]["Config"].clone();
    if cfg.is_null() {
        cfg = json!({});
    }
    ensure!(
        cfg.is_object()
            && ["Labels", "Volumes", "ExposedPorts"]
                .iter()
                .all(|k| cfg[*k].is_null() || cfg[*k].is_object()),
        "Invalid base image configuration"
    );
    Ok(cfg)
}
fn triggers(cfg: &mut Value, recipe: &Recipe) -> Result<Vec<Step>> {
    if cfg["OnBuild"].is_null() {
        return Ok(vec![]);
    }
    let raw: Vec<String> = serde_json::from_value(cfg["OnBuild"].take())?;
    let mut out = vec![];
    for trigger in raw {
        ensure!(!trigger.contains(['\r', '\n']), "Invalid ONBUILD trigger");
        let mut sub = dockerfile(&format!("FROM scratch\n{trigger}"), &recipe.args, None)?;
        ensure!(sub.stages.len() == 1, "ONBUILD cannot start a stage");
        let steps = sub.stages.remove(0).steps;
        for step in &steps {
            ensure!(!matches!(step, Step::Trigger(_)), "Nested ONBUILD");
            if let Step::Copy(t) = step {
                ensure!(t.external.is_none(), "External ONBUILD source");
            }
            if let Step::Run(_, flags, _) = step {
                ensure!(
                    !flags.iter().any(|f| f.starts_with("--mount=")),
                    "ONBUILD cannot mount build inputs"
                );
            }
        }
        out.extend(steps);
    }
    Ok(out)
}
#[cfg(test)]
fn execute(plan: &Plan, recipe: &Recipe, tmp: &Path, layout: &Path) -> Result<()> {
    execute_cached(plan, recipe, tmp, layout, &Bases::new(), None)
}
pub(super) fn execute_cached(
    plan: &Plan,
    recipe: &Recipe,
    tmp: &Path,
    layout: &Path,
    bases: &Bases,
    cache: Option<&StepCache>,
) -> Result<()> {
    let source = recipe.context.canonicalize()?;
    ensure!(
        !tmp.starts_with(&source),
        "Context includes build scratch directory"
    );
    let ignore = compose::context::Ignore::load(recipe)?;
    let mut built: BTreeMap<usize, Output> = BTreeMap::new();
    let last = plan.stages.len() - 1;
    // Limit fan-out even when Compose is building several services concurrently.
    let limit = std::thread::available_parallelism()
        .map_or(1, usize::from)
        .min(2);
    let mut pending = plan
        .stages
        .iter()
        .enumerate()
        .filter_map(|(n, s)| s.needed.then_some(n))
        .collect::<Vec<_>>();
    while !pending.is_empty() {
        let wave = pending
            .iter()
            .copied()
            .filter(|&n| {
                plan.stages[n]
                    .dependencies()
                    .all(|dep| built.contains_key(&dep))
            })
            .take(limit)
            .collect::<Vec<_>>();
        ensure!(!wave.is_empty(), "Circular build dependency");
        let build_one = |n: usize| -> Result<(usize, Output)> {
            let folder = if n == last {
                tmp.to_owned()
            } else {
                tmp.join(format!("stage-{n}"))
            };
            mkdir(&folder)?;
            let cx = Inputs {
                source: &source,
                recipe,
                globals: &plan.globals,
                ignore: &ignore,
                built: &built,
                bases,
                cache,
            };
            let out = execute_stage(
                plan.stages[n].clone(),
                &folder,
                cx,
                (n == last).then_some(layout),
            )
            .with_context(|| format!("Building stage {n}"))?;
            Ok((n, out))
        };
        let results = if let [n] = wave.as_slice() {
            vec![build_one(*n)?]
        } else {
            std::thread::scope(|scope| {
                let tasks = wave
                    .iter()
                    .map(|n| scope.spawn(|| build_one(*n)))
                    .collect::<Vec<_>>();
                tasks
                    .into_iter()
                    .map(|task| {
                        task.join()
                            .map_err(|_| anyhow::anyhow!("Stage thread failed"))?
                    })
                    .collect::<Result<Vec<_>>>()
            })?
        };
        for (n, output) in results {
            if n == last {
                return Ok(());
            }
            built.insert(n, output);
        }
        pending.retain(|n| !built.contains_key(n));
    }
    anyhow::bail!("Missing target stage")
}
struct Output {
    checkpoint: Option<String>,
    root: PathBuf,
    cfg: Value,
    args: Vars,
}
struct Inputs<'a> {
    source: &'a Path,
    recipe: &'a Recipe,
    globals: &'a Vars,
    ignore: &'a compose::context::Ignore,
    built: &'a BTreeMap<usize, Output>,
    bases: &'a Bases,
    cache: Option<&'a StepCache>,
}
fn execute_stage(
    plan: BuildStage,
    tmp: &Path,
    cx: Inputs<'_>,
    layout: Option<&Path>,
) -> Result<Output> {
    // Only the target can be released immediately after export. Intermediate
    // roots must remain readable by later COPY, RUN --mount and FROM steps.
    if let Some(layout) = layout
        && plan.parent.is_none()
        && plan.base != "scratch"
    {
        let _hold = layers::hold()?;
        let dir = &cx
            .bases
            .get(&plan.base)
            .context("Missing base snapshot")?
            .path;
        if layers::of(dir)?.is_some_and(|v| v.len() < 100) {
            let cfg = base_config(dir)?;
            // The tag can be retired while RUN executes. Keep its read-only
            // layers alive and pin the exact OCI blobs before releasing it.
            overlay::prepare(tmp, dir)?;
            let pinned = Stage::new(tmp.to_str().context("Invalid scratch path")?)?;
            let blobs = pinned.0.join("blobs/sha256");
            mkdir(&blobs)?;
            // The mounted tree uses already verified unpacked layers. Check
            // the independent export blobs concurrently, joining before export.
            return std::thread::scope(|scope| {
                let verify = scope.spawn(|| image::base_blobs(dir, &blobs));
                let checkpoints = steps::Checkpoints::open(&plan, &cx, tmp, true)?;
                overlay::with(tmp, || {
                    let mut out = run_steps(plan, tmp, &cx, cfg, Vars::new(), checkpoints)?;
                    let base = verify
                        .join()
                        .map_err(|_| anyhow::anyhow!("Base verification thread failed"))?
                        .ok();
                    let upper = tmp.join("upper");
                    let (source, ancestry) = match base {
                        Some(base) if plain_upper(&upper)? => {
                            mkdir(&layout.join("blobs"))?;
                            fs::rename(&blobs, layout.join("blobs/sha256"))?;
                            (&upper, base)
                        }
                        _ => (&out.root, Default::default()),
                    };
                    export(source, layout, &mut out.cfg, cx.recipe, ancestry)?;
                    Ok(out)
                })
            });
        }
    }
    let root = tmp.join("rootfs");
    let mut args = Vars::new();
    let cfg = if let Some(n) = plan.parent {
        let base = cx.built.get(&n).context("Missing parent stage")?;
        check(
            Command::new("/usr/bin/cp")
                .args(["-a", "--reflink=auto", "--"])
                .arg(&base.root)
                .arg(&root),
        )?;
        args = base.args.clone();
        base.cfg.clone()
    } else {
        prepare(&plan.base, tmp, &root, cx.bases)?
    };
    let checkpoints = steps::Checkpoints::open(&plan, &cx, tmp, false)?;
    let mut out = run_steps(plan, tmp, &cx, cfg, args, checkpoints)?;
    if let Some(layout) = layout {
        export(
            &out.root,
            layout,
            &mut out.cfg,
            cx.recipe,
            Default::default(),
        )?;
    }
    Ok(out)
}
fn run_steps(
    plan: BuildStage,
    tmp: &Path,
    cx: &Inputs<'_>,
    mut cfg: Value,
    mut args: Vars,
    mut checkpoints: steps::Checkpoints,
) -> Result<Output> {
    let root = tmp.join("rootfs");
    let mut cwd = cfg["WorkingDir"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or("/")
        .to_string();
    cfg["WorkingDir"] = json!(cwd);
    let mut env = BTreeMap::new();
    for kv in cfg["Env"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        if let Some((k, v)) = kv.split_once('=') {
            env.insert(k.to_owned(), v.to_owned());
        }
    }
    env.entry("PATH".into())
        .or_insert_with(|| "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into());
    let mut cmd_set = false;
    for (index, step) in triggers(&mut cfg, cx.recipe)?
        .into_iter()
        .chain(plan.steps)
        .enumerate()
    {
        let restored = index < checkpoints.resume;
        match step {
            Step::Copy(_) | Step::Run(..) if restored => continue,
            Step::Trigger(raw) => {
                if cfg["OnBuild"].is_null() {
                    cfg["OnBuild"] = json!([]);
                }
                cfg["OnBuild"]
                    .as_array_mut()
                    .context("Invalid OnBuild")?
                    .push(json!(raw));
            }
            Step::Volume(value) => {
                let path = expand(&value, &env, &args)?;
                ensure!(
                    path.starts_with('/') && path != "/",
                    "Absolute volume path required"
                );
                if !restored {
                    checked(&root, &relative("/", &path)?)?;
                }
                cfg["Volumes"][path] = json!({});
            }
            Step::Port(value) => {
                cfg["ExposedPorts"][port(&expand(&value, &env, &args)?)?] = json!({});
            }
            Step::Command(key, raw) => {
                if key == "Entrypoint" && !cmd_set {
                    cfg["Cmd"] = Value::Null;
                }
                if key == "Cmd" {
                    cmd_set = true;
                }
                cfg[key] = json!(command(&raw, &cfg)?);
            }
            Step::Set(key, value) => {
                if key == "Entrypoint" && !cmd_set {
                    cfg["Cmd"] = Value::Null;
                }
                if key == "Cmd" {
                    cmd_set = true;
                }
                cfg[key] = if key == "User" {
                    json!(expand(
                        value.as_str().context("Expected user")?,
                        &env,
                        &args
                    )?)
                } else {
                    value
                };
            }
            Step::Map(key, name, value) => {
                cfg[key][name] = if let Some(text) = value.as_str() {
                    json!(expand(text, &env, &args)?)
                } else {
                    value
                };
            }
            Step::Env(k, v) => {
                env.insert(k, expand(&v, &env, &args)?);
            }
            Step::Arg(k, default) => {
                let val = cx
                    .recipe
                    .args
                    .iter()
                    .rev()
                    .find(|(name, _)| name == &k)
                    .map(|(_, v)| v.clone())
                    .or(default.map(|d| expand(&d, &env, &args)).transpose()?)
                    .or_else(|| args.get(&k).or_else(|| cx.globals.get(&k)).cloned());
                if let Some(val) = val {
                    args.insert(k, val);
                }
            }
            Step::Workdir(v) => {
                let path = relative(&cwd, &expand(&v, &env, &args)?)?;
                if !restored {
                    fs::create_dir_all(checked(&root, &path)?)?;
                }
                cwd = format!("/{}", path.display());
                cfg["WorkingDir"] = json!(cwd);
            }
            Step::Run(raw, flags, _) => {
                let mut combined = args.clone();
                combined.extend(env.clone());
                launch::run(tmp, &cfg, command(&raw, &cfg)?, combined, &flags, cx)?;
            }
            Step::Copy(t) => {
                let aux;
                let (source, ignore) = if let Some(n) = t.from {
                    (
                        cx.built
                            .get(&n)
                            .context("Missing source stage")?
                            .root
                            .as_path(),
                        None,
                    )
                } else if let Some(external) = t.external {
                    aux = Stage::new(tmp.to_str().context("Invalid temp path")?)?;
                    let external_root = aux.0.join("rootfs");
                    prepare(&external, &aux.0, &external_root, cx.bases)?;
                    let paths = t
                        .paths
                        .iter()
                        .map(|v| expand(v, &env, &args))
                        .collect::<Result<Vec<_>>>()?;
                    let flags = t
                        .flags
                        .iter()
                        .map(|v| expand(v, &env, &args))
                        .collect::<Result<Vec<_>>>()?;
                    copy::apply(
                        &external_root,
                        &root,
                        None,
                        &cwd,
                        &t.op,
                        &flags,
                        &paths,
                        &expand(&t.to, &env, &args)?,
                    )?;
                    checkpoints.save(index);
                    continue;
                } else if let Some((data, expand_vars)) = t.inline {
                    aux = Stage::new(tmp.to_str().context("Invalid temp path")?)?;
                    let data = if expand_vars {
                        expand(&data, &env, &args)?
                    } else {
                        data
                    };
                    fs::write(aux.0.join("heredoc"), data)?;
                    (aux.0.as_path(), None)
                } else {
                    (cx.source, Some(cx.ignore))
                };
                let paths = t
                    .paths
                    .iter()
                    .map(|v| expand(v, &env, &args))
                    .collect::<Result<Vec<_>>>()?;
                let flags = t
                    .flags
                    .iter()
                    .map(|v| expand(v, &env, &args))
                    .collect::<Result<Vec<_>>>()?;
                copy::apply(
                    source,
                    &root,
                    ignore,
                    &cwd,
                    &t.op,
                    &flags,
                    &paths,
                    &expand(&t.to, &env, &args)?,
                )?;
            }
        }
        checkpoints.save(index);
    }
    cfg["Env"] = json!(
        env.into_iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
    );
    Ok(Output {
        root,
        cfg,
        args,
        checkpoint: checkpoints.result,
    })
}
fn descriptor(blobs: &Path, kind: &str, file: &Path) -> Result<Value> {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    let size = std::io::copy(&mut File::open(file)?, &mut hash)?;
    let digest = format!("{:x}", hash.finalize());
    finish_blob(blobs, kind, file, digest, size)
}
fn finish_blob(blobs: &Path, kind: &str, file: &Path, digest: String, size: u64) -> Result<Value> {
    fs::rename(file, blobs.join(&digest))?;
    Ok(
        json!({"mediaType":format!("application/vnd.oci.image.{kind}"),"digest":format!("sha256:{digest}"),"size":size}),
    )
}
// Raw overlay entries with whiteouts, redirects, opaque directories or
// metadata-only copies are not portable OCI layer contents. In those cases
// archive the merged mount instead, without rerunning any build commands.
fn plain_upper(root: &Path) -> Result<bool> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};
    let mut pending = vec![root.to_owned()];
    let mut attrs = [0u8; 4096];
    while let Some(path) = pending.pop() {
        let kind = fs::symlink_metadata(&path)?.file_type();
        if path
            .file_name()
            .is_some_and(|n| n.as_bytes().starts_with(b".wh."))
            || !(kind.is_dir() || kind.is_file() || kind.is_symlink())
        {
            return Ok(false);
        }
        let name = CString::new(path.as_os_str().as_bytes())?;
        // SAFETY: name is NUL terminated, attrs is writable for its full length.
        // Do not follow any symlink supplied by the build.
        let n = unsafe { libc::llistxattr(name.as_ptr(), attrs.as_mut_ptr().cast(), attrs.len()) };
        if n < 0
            || attrs[..n as usize].split(|b| *b == 0).any(|k| {
                !k.is_empty()
                    && (!k.starts_with(b"user.") || k.starts_with(b"user.overlay."))
                    && k != b"security.capability"
                    && !matches!(
                        k,
                        b"trusted.overlay.origin"
                            | b"trusted.overlay.uuid"
                            | b"trusted.overlay.impure"
                    )
            })
        {
            return Ok(false);
        }
        if kind.is_dir() {
            for entry in fs::read_dir(path)? {
                pending.push(entry?.path());
            }
        }
    }
    Ok(true)
}
fn export(
    root: &Path,
    layout: &Path,
    cfg: &mut Value,
    recipe: &Recipe,
    ancestry: (Vec<Value>, Vec<Value>),
) -> Result<()> {
    for (name, value) in &recipe.labels {
        cfg["Labels"][name] = json!(value);
    }
    export_layout(root, layout, cfg, ancestry, false)
}

// Locally migrated images must preserve original mtimes. Reproducible builds
// continue to normalize their generated layer to the epoch.
pub(in crate::core) fn export_flat(root: &Path, layout: &Path, cfg: &Value) -> Result<()> {
    export_layout(root, layout, cfg, Default::default(), true)
}

fn export_layout(
    root: &Path,
    layout: &Path,
    cfg: &Value,
    (mut layers, mut diffs): (Vec<Value>, Vec<Value>),
    preserve_times: bool,
) -> Result<()> {
    let blobs = layout.join("blobs/sha256");
    mkdir(&blobs)?;
    let file = layout.join("output");
    let layer = archive_layer(root, &blobs, &file, preserve_times)?;
    diffs.push(layer["digest"].clone());
    layers.push(layer);
    write(
        &file,
        &json!({"architecture":"amd64","os":"linux","config":cfg,"rootfs":{"type":"layers","diff_ids":diffs}}),
    )?;
    let conf = descriptor(&blobs, "config.v1+json", &file)?;
    write(
        &file,
        &json!({"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json","config":conf,"layers":layers}),
    )?;
    let manifest = descriptor(&blobs, "manifest.v1+json", &file)?;
    write(
        &layout.join("oci-layout"),
        &json!({"imageLayoutVersion":"1.0.0"}),
    )?;
    write(
        &layout.join("index.json"),
        &json!({"schemaVersion":2,"manifests":[manifest]}),
    )
}

fn archive_layer(root: &Path, blobs: &Path, file: &Path, preserve_times: bool) -> Result<Value> {
    let mut tar = Command::new("/usr/bin/tar");
    if !preserve_times {
        tar.arg("--mtime=@0");
    }
    let mut output = File::create_new(file)?;
    let mut child = tar
        .args([
            "--sort=name",
            "--numeric-owner",
            "--format=pax",
            "--pax-option=delete=atime,delete=ctime,exthdr.name=%d/PaxHeaders/%f",
            "--xattrs",
            "--xattrs-include=user.*",
            "--xattrs-include=security.capability",
            "-cf",
        ])
        .arg("-")
        .arg("-C")
        .arg(root)
        .arg(".")
        .stdout(Stdio::piped())
        .spawn()?;
    let stream = child.stdout.take().context("Missing tar stream")?;
    let result = image::stream_blob(stream, &mut output);
    let status = child.wait()?;
    let (digest, size) = result?;
    ensure!(status.success(), "Layer archive failed: {status}");
    finish_blob(blobs, "layer.v1.tar", file, digest, size)
}
#[cfg(test)]
mod tests {
    use super::*;
    fn dockerfile(text: &str) -> Result<Plan> {
        super::dockerfile(text, &[], None)
    }
    #[test]
    fn portable_upper_does_not_follow_links() -> Result<()> {
        use std::os::unix::{fs::symlink, net::UnixListener};
        let dir = Stage::new("/tmp")?;
        fs::create_dir(dir.0.join("nested"))?;
        fs::write(dir.0.join("nested/new"), "payload")?;
        symlink("/", dir.0.join("link"))?;
        assert!(plain_upper(&dir.0)?);
        let _socket = UnixListener::bind(dir.0.join("nested/socket"))?;
        assert!(!plain_upper(&dir.0)?);
        Ok(())
    }
    #[test]
    fn supported_frontends() {
        let p = dockerfile("FROM scratch\nCOPY hello /hello\nCMD [\"/hello\"]").unwrap();
        assert_eq!(p.stages[0].steps.len(), 2);
        assert!(dockerfile("FROM busybox AS stage\nFROM scratch").is_ok());
        assert!(dockerfile("FROM busybox\nRUN --network=none true").is_ok());
        assert!(dockerfile("FROM busybox\nRUN true").is_ok());
        assert!(dockerfile("FROM busybox\nRUN --network=host true").is_err());
        assert!(dockerfile("FROM alpine\nCOPY --from=0 /bin /bin").is_err());
        let p=hatchfile("[image]\nfrom='scratch'\n[[step]]\ncopy=['hello']\n[run]\ncommand=['/hello']\nports=[8080]").unwrap();
        assert_eq!(p.stages[0].steps.len(), 3);
        assert!(hatchfile("[image]\nfrom='scratch'\nunknown=1").is_err());
    }
    #[test]
    fn target_dependencies_and_variables() -> Result<()> {
        let tmp = Stage::new("/tmp")?;
        let source = tmp.0.join("context");
        fs::create_dir(&source)?;
        fs::write(source.join("hello"), "from stage")?;
        fs::write(source.join(".dockerignore"), "build\n")?;
        let recipe = Recipe {
            no_cache: false,
            outbound: false,
            secrets: Default::default(),
            pull: false,
            labels: vec![],
            context: source.clone(),
            dockerfile: None,
            args: vec![("NAME".into(), "hello".into())],
            target: Some("release".into()),
        };
        let text = r#"ARG BASE=scratch
FROM ${BASE} AS source
ARG NAME=input
COPY $NAME /build/hello
FROM source AS prepare
ENV OUTPUT=$NAME
COPY $OUTPUT /build/copy
FROM scratch AS unused
RUN false
FROM scratch AS independent
COPY hello /standalone
FROM scratch AS release
COPY --from=prepare /build/copy /hello
COPY --from=0 /build/hello /again
COPY --from=independent /standalone /independent
CMD ["/hello"]
FROM scratch AS debug
RUN false"#;
        fs::write(source.join("Dockerfile"), text)?;
        let plan = super::dockerfile(text, &recipe.args, recipe.target.as_deref())?;

        assert_eq!(plan.stages.len(), 5);
        assert!(!plan.stages[2].needed);
        let key = plan
            .cache_inputs(&recipe, &tmp.0, &Bases::new())?
            .unwrap()
            .key;
        execute(&plan, &recipe, &tmp.0, &tmp.0.join("oci"))?;
        for file in ["hello", "again", "independent"] {
            assert_eq!(
                fs::read_to_string(tmp.0.join("rootfs").join(file))?,
                "from stage"
            );
        }
        assert!(!tmp.0.join("rootfs/build").exists());
        fs::write(source.join("hello"), "new input")?;
        assert_ne!(
            key,
            super::dockerfile(text, &recipe.args, recipe.target.as_deref())?
                .cache_inputs(&recipe, &tmp.0, &Bases::new())?
                .unwrap()
                .key
        );
        assert!(super::dockerfile(text, &[], Some("missing")).is_err());
        Ok(())
    }
    #[test]
    fn native_metadata_and_heredocs() -> Result<()> {
        let tmp = Stage::new("/tmp")?;
        let source = tmp.0.join("context");
        fs::create_dir(&source)?;
        let recipe = Recipe {
            no_cache: false,
            pull: false,
            outbound: false,
            labels: vec![("origin".into(), "cli".into())],
            secrets: Default::default(),
            context: source,
            dockerfile: None,
            args: vec![],
            target: None,
        };
        let plan = dockerfile(
            r#"# syntax=docker/dockerfile:1
FROM scratch AS parent
ONBUILD ENV HELLO=world
FROM parent
SHELL ["/bin/ash","-c"]
COPY --chmod=0644 <<MSG /message
hello $HELLO
MSG
COPY <<'RAW' /literal
$HELLO
RAW
VOLUME ["/data","/tmp"]
LABEL origin=source author="Hatch User"
HEALTHCHECK --interval=10s --timeout=2s --retries=4 CMD ["true"]
STOPSIGNAL SIGTERM
CMD echo hello
"#,
        )?;
        let layout = tmp.0.join("layout");
        execute(&plan, &recipe, &tmp.0, &layout)?;
        assert_eq!(
            fs::read_to_string(tmp.0.join("rootfs/message"))?,
            "hello world\n"
        );
        assert_eq!(
            fs::read_to_string(tmp.0.join("rootfs/literal"))?,
            "$HELLO\n"
        );
        let blob = |d: &Value| read(&layout.join("blobs/sha256").join(image::digest(d)?));
        let manifest = blob(&read(&layout.join("index.json"))?["manifests"][0])?;
        let cfg = blob(&manifest["config"])?["config"].clone();
        assert_eq!(cfg["Cmd"], json!(["/bin/ash", "-c", "echo hello"]));
        assert_eq!(cfg["Healthcheck"]["Interval"], 10_000_000_000_u64);
        assert_eq!(cfg["Healthcheck"]["Test"], json!(["CMD", "true"]));
        assert_eq!(cfg["Labels"]["origin"], "cli");
        assert_eq!(cfg["Labels"]["author"], "Hatch User");
        assert!(cfg["Volumes"]["/data"].is_object() && cfg["OnBuild"].is_null());
        Ok(())
    }
    #[test]
    fn parse_mount_sources_and_scripts() -> Result<()> {
        let plan = dockerfile(
            "FROM scratch AS inputs\nFROM scratch\nRUN --mount=type=bind,from=inputs,target=/input <<EOF\ncat /input/file\nEOF",
        )?;
        assert!(plan.stages[0].needed);
        assert!(
            matches!(&plan.stages[1].steps[0],Step::Run(raw,flags,_) if raw=="cat /input/file\n" && flags[0].contains("from=0"))
        );
        assert!(dockerfile("FROM scratch\nCOPY <<EOF /file\ntruncated").is_err());
        assert!(dockerfile("FROM scratch\nONBUILD FROM other").is_err());
        Ok(())
    }
    #[test]
    fn reject_escape() -> Result<()> {
        let tmp = Stage::new("/tmp")?;
        std::os::unix::fs::symlink("/tmp", tmp.0.join("outside"))?;
        for name in ["../file", "/etc/passwd", "outside/child"] {
            assert!(checked(&tmp.0, Path::new(name)).is_err());
        }
        Ok(())
    }
    #[test]
    fn scratch_oci_image() -> Result<()> {
        let tmp = Stage::new("/tmp")?;
        let source = tmp.0.join("context");
        fs::create_dir(&source)?;
        fs::write(source.join("hello"), "hi")?;
        fs::write(source.join(".dockerignore"), "secret\n")?;
        fs::write(source.join("secret"), "do not include")?;
        let recipe = Recipe {
            no_cache: false,
            outbound: false,
            secrets: Default::default(),
            pull: false,
            labels: vec![],
            context: source,
            dockerfile: None,
            args: vec![],
            target: None,
        };
        let plan =
            dockerfile("FROM scratch\nWORKDIR /app\nCOPY . .\nENV TEST=1\nCMD [\"/app/hello\"]")?;
        let layout = tmp.0.join("oci");
        execute(&plan, &recipe, &tmp.0, &layout)?;
        assert!(!tmp.0.join("rootfs/app/secret").exists());
        assert_eq!(fs::read_to_string(tmp.0.join("rootfs/app/hello"))?, "hi");
        assert_eq!(
            read(&layout.join("index.json"))?["manifests"][0]["mediaType"],
            "application/vnd.oci.image.manifest.v1+json"
        );
        Ok(())
    }
}
