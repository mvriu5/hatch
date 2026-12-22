//! Bounded local resource history. One minute buckets are kept for a day and
//! merged into hourly buckets for thirty days. Only names, IDs and counters are
//! stored. Command lines, environment variables and labels never reach it.
use super::{
    config::{self, Paths},
    policy::{Engine, Phase},
    runtime::{self, Container, Event, Native, Task},
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

pub const VERSION: u32 = 1;
const HOUR: u64 = 3600;
const MINUTES_KEPT: u64 = 24 * HOUR;
const HOURS_KEPT: u64 = 30 * 24 * HOUR;
const MAX_BYTES: u64 = 64 << 20;
const POINTS: usize = 300;
/// Stored in place of a limit when the cgroup has none.
const UNLIMITED: u64 = u64::MAX;

/// Counters are None when the kernel did not provide them.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct Bucket {
    pub t: u64,
    pub span: u64,
    pub project: String,
    pub service: String,
    pub name: String,
    pub id: String,
    /// Seconds with a running task.
    pub up: f64,
    /// Seconds asleep through the policy.
    pub paused: f64,
    pub stopped: f64,
    pub cpu_us: Option<u64>,
    /// Sum of RSS times seconds, for exact averages after merging.
    pub rss_area: Option<f64>,
    pub rss_max: Option<u64>,
    pub mem_max: Option<u64>,
    pub limit: Option<u64>,
    pub rx: Option<u64>,
    pub tx: Option<u64>,
    pub read: Option<u64>,
    pub write: Option<u64>,
    pub restarts: u64,
    pub oom: u64,
}
fn add<T: std::ops::Add<Output = T>>(a: Option<T>, b: Option<T>) -> Option<T> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a + b),
        (a, b) => a.or(b),
    }
}
impl Bucket {
    fn merge(&mut self, b: &Bucket) {
        self.up += b.up;
        self.paused += b.paused;
        self.stopped += b.stopped;
        self.cpu_us = add(self.cpu_us, b.cpu_us);
        self.rss_area = add(self.rss_area, b.rss_area);
        self.rss_max = self.rss_max.max(b.rss_max);
        self.mem_max = self.mem_max.max(b.mem_max);
        self.limit = b.limit.or(self.limit);
        self.rx = add(self.rx, b.rx);
        self.tx = add(self.tx, b.tx);
        self.read = add(self.read, b.read);
        self.write = add(self.write, b.write);
        self.restarts += b.restarts;
        self.oom += b.oom;
    }
    fn view(&self) -> Value {
        let measured = self.up + self.paused;
        let limit = match self.limit {
            Some(UNLIMITED) => json!("unlimited"),
            other => json!(other),
        };
        json!({
            "running_seconds": self.up.round(),
            "paused_seconds": self.paused.round(),
            "stopped_seconds": self.stopped.round(),
            "cpu_seconds": self.cpu_us.map(|v| v as f64 / 1e6),
            "cpu_percent": self.cpu_us.filter(|_| self.up > 0.0).map(|v| (v as f64 / self.up / 100.0).round() / 100.0),
            "rss_avg_bytes": self.rss_area.filter(|_| measured > 0.0).map(|a| (a / measured).round()),
            "rss_max_bytes": self.rss_max,
            "memory_max_bytes": self.mem_max,
            "memory_limit_bytes": limit,
            "network_rx_bytes": self.rx,
            "network_tx_bytes": self.tx,
            "block_read_bytes": self.read,
            "block_write_bytes": self.write,
            "restarts": self.restarts,
            "oom_events": self.oom,
        })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Counters {
    cpu: Option<u64>,
    rx: Option<u64>,
    tx: Option<u64>,
    read: Option<u64>,
    write: Option<u64>,
}
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Reading {
    counters: Counters,
    rss: Option<u64>,
    memory: Option<u64>,
    limit: Option<u64>,
}
fn network(text: &str) -> (Option<u64>, Option<u64>) {
    let mut sum = (0, 0);
    for line in text.lines().skip(2) {
        let Some((name, rest)) = line.split_once(':') else {
            return (None, None);
        };
        if name.trim() == "lo" {
            continue;
        }
        let values = rest
            .split_whitespace()
            .map(|v| v.parse::<u64>().ok())
            .collect::<Option<Vec<_>>>();
        let Some(values) = values.filter(|v| v.len() >= 9) else {
            return (None, None);
        };
        sum = (sum.0 + values[0], sum.1 + values[8]);
    }
    (Some(sum.0), Some(sum.1))
}
fn blocks(text: &str) -> (Option<u64>, Option<u64>) {
    let sum = |key: &str| {
        Some(
            text.split_whitespace()
                .filter_map(|f| f.strip_prefix(key)?.parse::<u64>().ok())
                .sum(),
        )
    };
    (sum("rbytes="), sum("wbytes="))
}
fn read(task: Task, host_network: bool) -> Reading {
    let Ok(dir) = runtime::cgroup(task.pid) else {
        return Reading::default();
    };
    let text = |name: &str| fs::read_to_string(dir.join(name)).ok();
    let number = |name: &str| text(name)?.trim().parse().ok();
    // Interface counters of the host do not belong to one container.
    let (rx, tx) = (!host_network)
        .then(|| fs::read_to_string(format!("/proc/{}/net/dev", task.pid)).ok())
        .flatten()
        .map_or((None, None), |t| network(&t));
    let (read, write) = text("io.stat").map_or((None, None), |t| blocks(&t));
    Reading {
        counters: Counters {
            cpu: text("cpu.stat").and_then(|t| runtime::field(&t, "usage_usec")),
            rx,
            tx,
            read,
            write,
        },
        rss: text("memory.stat").and_then(|t| runtime::field(&t, "anon")),
        memory: number("memory.current"),
        limit: text("memory.max").and_then(|t| match t.trim() {
            "max" => Some(UNLIMITED),
            v => v.parse().ok(),
        }),
    }
}

#[derive(Default)]
struct State {
    last: Option<Instant>,
    counters: HashMap<String, (u32, Counters)>,
    open: BTreeMap<String, Bucket>,
    seen: HashSet<String>,
    restarts: HashMap<String, u64>,
    oom: HashMap<String, u64>,
}
pub struct Collector {
    dir: PathBuf,
    pub interval: Duration,
    state: Mutex<State>,
}
fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}
impl Collector {
    pub fn new(paths: &Paths, interval: Duration) -> Arc<Self> {
        Arc::new(Self {
            dir: paths.insights(),
            interval,
            state: Mutex::default(),
        })
    }
    pub fn event(&self, event: Event, woken_by_policy: bool) {
        let mut s = self.state.lock().unwrap();
        match event {
            Event::Started(id) => {
                if !s.seen.insert(id.clone()) && !woken_by_policy {
                    *s.restarts.entry(id).or_default() += 1;
                }
            }
            Event::Oom(id) => *s.oom.entry(id).or_default() += 1,
        }
    }
    pub async fn sample(&self, native: &Native, engine: &Engine) -> Result<()> {
        let tasks = native.tasks().await?;
        let containers = native.containers().await?;
        self.record(
            &containers,
            &tasks,
            |c| engine.sleeping(&c.project, &c.service),
            read,
            now(),
            Instant::now(),
        );
        self.flush(now(), false)
    }
    fn record(
        &self,
        containers: &[Container],
        tasks: &HashMap<String, Task>,
        sleeping: impl Fn(&Container) -> Option<Phase>,
        read: impl Fn(Task, bool) -> Reading,
        wall: u64,
        at: Instant,
    ) {
        let mut guard = self.state.lock().unwrap();
        let s = &mut *guard;
        // After a suspended host, do not credit the gap to any container.
        let step = s
            .last
            .map(|l| (at - l).min(self.interval * 3).as_secs_f64());
        s.last = Some(at);
        let mut present = HashSet::new();
        for c in containers {
            present.insert(c.id.clone());
            let task = tasks.get(&c.id).filter(|t| matches!(t.state, 2 | 4 | 5));
            let phase = sleeping(c);
            if task.is_none() && phase.is_none() {
                s.counters.remove(&c.id);
                continue;
            }
            let b = s.open.entry(c.id.clone()).or_insert_with(|| Bucket {
                t: wall / 60 * 60,
                span: 60,
                project: c.project.clone(),
                service: c.service.clone(),
                name: c.name.clone(),
                id: c.id[..12].to_owned(),
                ..Default::default()
            });
            let elapsed = step.unwrap_or(0.0);
            let Some(task) = task else {
                b.stopped += elapsed;
                s.seen.insert(c.id.clone());
                s.counters.remove(&c.id);
                continue;
            };
            s.seen.insert(c.id.clone());
            if phase == Some(Phase::Paused) {
                b.paused += elapsed;
            } else {
                b.up += elapsed;
            }
            let r = read(*task, c.host_network);
            let base = match s.counters.get(&c.id) {
                Some((pid, old)) if *pid == task.pid => Some(*old),
                // Started since the last sample, so its counters began at zero.
                _ if step.is_some() => Some(Counters {
                    cpu: Some(0),
                    rx: Some(0),
                    tx: Some(0),
                    read: Some(0),
                    write: Some(0),
                }),
                _ => None,
            };
            let n = r.counters;
            let diff = |new: Option<u64>, old: fn(&Counters) -> Option<u64>| {
                let new = new?;
                match &base {
                    Some(b) => Some(new.saturating_sub(old(b)?)),
                    None => Some(0),
                }
            };
            b.cpu_us = add(b.cpu_us, diff(n.cpu, |c| c.cpu));
            b.rx = add(b.rx, diff(n.rx, |c| c.rx));
            b.tx = add(b.tx, diff(n.tx, |c| c.tx));
            b.read = add(b.read, diff(n.read, |c| c.read));
            b.write = add(b.write, diff(n.write, |c| c.write));
            b.rss_area = add(b.rss_area, r.rss.map(|v| v as f64 * elapsed));
            b.rss_max = b.rss_max.max(r.rss);
            b.mem_max = b.mem_max.max(r.memory);
            b.limit = r.limit;
            s.counters.insert(c.id.clone(), (task.pid, n));
        }
        for (id, b) in &mut s.open {
            b.restarts += s.restarts.remove(id).unwrap_or(0);
            b.oom += s.oom.remove(id).unwrap_or(0);
        }
        s.counters.retain(|k, _| present.contains(k));
        s.seen.retain(|k| present.contains(k));
        s.restarts.retain(|k, _| present.contains(k));
        s.oom.retain(|k, _| present.contains(k));
    }
    pub fn flush(&self, wall: u64, all: bool) -> Result<()> {
        let done = {
            let mut s = self.state.lock().unwrap();
            let (done, open) = std::mem::take(&mut s.open)
                .into_iter()
                .partition::<BTreeMap<_, _>, _>(|(_, b)| all || b.t + 60 <= wall);
            s.open = open;
            done
        };
        if done.is_empty() {
            return Ok(());
        }
        let mut hours: BTreeMap<u64, Vec<u8>> = BTreeMap::new();
        for b in done.values() {
            let out = hours.entry(b.t / HOUR * HOUR).or_default();
            serde_json::to_writer(&mut *out, b)?;
            out.push(b'\n');
        }
        for (hour, data) in hours {
            fs::OpenOptions::new()
                .create(true)
                .append(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(self.dir.join(format!("minute-{hour}.jsonl")))?
                .write_all(&data)?;
        }
        compact(&self.dir, wall)
    }
}
fn files(dir: &Path) -> Result<Vec<(String, u64, PathBuf, u64)>> {
    let mut out = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some((kind, stamp)) = name.strip_suffix(".jsonl").and_then(|n| n.split_once('-'))
        else {
            continue;
        };
        if let (true, Ok(stamp)) = (matches!(kind, "minute" | "hour"), stamp.parse()) {
            out.push((
                kind.to_owned(),
                stamp,
                entry.path(),
                entry.metadata()?.len(),
            ));
        }
    }
    out.sort_by_key(|f| f.1);
    Ok(out)
}
/// A partial last line after a crash is skipped.
fn rows(path: &Path) -> Vec<Bucket> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}
fn compact(dir: &Path, wall: u64) -> Result<()> {
    let list = files(dir)?;
    let mut size = list.iter().map(|f| f.3).sum::<u64>();
    for (kind, stamp, path, bytes) in &list {
        let target = dir.join(format!("hour-{stamp}.jsonl"));
        // Wait one more minute for buckets that close late.
        if kind == "minute" && stamp + HOUR + 60 <= wall && !target.exists() {
            let mut merged: BTreeMap<String, Bucket> = BTreeMap::new();
            for mut b in rows(path) {
                (b.t, b.span) = (*stamp, HOUR);
                match merged.get_mut(&b.id) {
                    Some(m) => m.merge(&b),
                    None => {
                        merged.insert(b.id.clone(), b);
                    }
                }
            }
            let mut data = Vec::new();
            for b in merged.values() {
                serde_json::to_writer(&mut data, b)?;
                data.push(b'\n');
            }
            config::write_atomic(&target, &data)?;
        }
        let keep = if kind == "minute" {
            MINUTES_KEPT
        } else {
            HOURS_KEPT
        };
        if stamp + HOUR + keep <= wall || (size > MAX_BYTES && stamp + HOUR <= wall) {
            fs::remove_file(path)?;
            size -= bytes;
        }
    }
    Ok(())
}

/// History for the CLI, the SDK and a UI. New fields may appear in version 1.
pub fn query(paths: &Paths, project: Option<&str>, seconds: u64, series: bool) -> Result<Value> {
    query_at(&paths.insights(), project, seconds, series, now())
}
fn query_at(
    dir: &Path,
    project: Option<&str>,
    seconds: u64,
    series: bool,
    to: u64,
) -> Result<Value> {
    ensure!(
        (60..=HOURS_KEPT).contains(&seconds),
        "Choose a window from 1 minute to 30 days"
    );
    let from = to.saturating_sub(seconds);
    let list = if dir.exists() { files(dir)? } else { vec![] };
    let fine = list
        .iter()
        .filter(|f| f.0 == "minute")
        .map(|f| f.1)
        .collect::<HashSet<_>>();
    let mut data: BTreeMap<(String, String, String), BTreeMap<u64, Bucket>> = BTreeMap::new();
    let step = (seconds.div_ceil(POINTS as u64)).div_ceil(60) * 60;
    let mut latest = 0;
    for (kind, stamp, path, _) in &list {
        if stamp + HOUR <= from || *stamp > to || (kind == "hour" && fine.contains(stamp)) {
            continue;
        }
        for mut b in rows(path) {
            if b.t + b.span <= from || b.t > to || project.is_some_and(|p| p != b.project) {
                continue;
            }
            latest = latest.max(b.t + b.span);
            let span = step.max(b.span);
            (b.t, b.span) = (b.t / span * span, span);
            let points = data
                .entry((b.project.clone(), b.service.clone(), b.name.clone()))
                .or_default();
            match points.get_mut(&b.t) {
                Some(p) => p.merge(&b),
                None => {
                    points.insert(b.t, b);
                }
            }
        }
    }
    let mut projects: BTreeMap<String, (Bucket, Vec<Value>)> = BTreeMap::new();
    for ((project, service, name), points) in data {
        let mut total = Bucket::default();
        points.values().for_each(|p| total.merge(p));
        let mut row = json!({"service":service,"name":name,"id":points.values().next_back().map(|b| &b.id),"total":total.view()});
        if series {
            row["series"] = points
                .values()
                .map(|b| {
                    let mut v = b.view();
                    v["time"] = json!(b.t);
                    v["span_seconds"] = json!(b.span);
                    v
                })
                .collect();
        }
        let entry = projects.entry(project).or_default();
        // Peaks of different containers may not coincide, so the project shows
        // only sums that stay correct when added.
        entry.0.merge(&total);
        entry.1.push(row);
    }
    let projects = projects
        .into_iter()
        .map(|(name, (total, containers))| {
            let mut total = total.view();
            for key in [
                "rss_max_bytes",
                "memory_max_bytes",
                "memory_limit_bytes",
                "cpu_percent",
                "rss_avg_bytes",
            ] {
                total.as_object_mut().unwrap().remove(key);
            }
            json!({"project":name,"total":total,"containers":containers})
        })
        .collect::<Vec<_>>();
    Ok(
        json!({"version":VERSION,"from":from,"to":to,"resolution_seconds":step,
        "last_sample":(latest>0).then_some(latest),"projects":projects}),
    )
}
const COLUMNS: [&str; 15] = [
    "running_seconds",
    "paused_seconds",
    "stopped_seconds",
    "cpu_seconds",
    "cpu_percent",
    "rss_avg_bytes",
    "rss_max_bytes",
    "memory_max_bytes",
    "memory_limit_bytes",
    "network_rx_bytes",
    "network_tx_bytes",
    "block_read_bytes",
    "block_write_bytes",
    "restarts",
    "oom_events",
];
fn cell(v: &Value) -> String {
    match v {
        Value::Null => "unknown".into(),
        Value::String(s) if s.contains([',', '"', '\n']) => {
            format!("\"{}\"", s.replace('"', "\"\""))
        }
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}
pub fn csv(data: &Value) -> String {
    let mut out = format!(
        "time,span_seconds,project,service,container,{}\n",
        COLUMNS.join(",")
    );
    for project in data["projects"].as_array().into_iter().flatten() {
        for c in project["containers"].as_array().into_iter().flatten() {
            for point in c["series"].as_array().into_iter().flatten() {
                let row = [
                    &point["time"],
                    &point["span_seconds"],
                    &project["project"],
                    &c["service"],
                    &c["name"],
                ]
                .into_iter()
                .chain(COLUMNS.iter().map(|k| &point[*k]))
                .map(cell)
                .collect::<Vec<_>>();
                out.push_str(&row.join(","));
                out.push('\n');
            }
        }
    }
    out
}
fn seconds(text: &str) -> Result<u64> {
    let (number, unit) = match text.char_indices().next_back() {
        Some((i, 's')) => (&text[..i], 1),
        Some((i, 'm')) => (&text[..i], 60),
        Some((i, 'h')) => (&text[..i], HOUR),
        Some((i, 'd')) => (&text[..i], 24 * HOUR),
        _ => (text, 1),
    };
    number
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(unit))
        .with_context(|| format!("Invalid time window {text}. Use for example 30m, 24h or 7d."))
}
pub fn run(paths: &Paths, args: &[String]) -> Result<()> {
    let usage = "insights [PROJECT] [--since 1h] [--json | --csv] [--output FILE]";
    let (mut project, mut since, mut format, mut output) = (None, HOUR, "text", None);
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--since" => since = seconds(args.next().context(usage)?)?,
            "--json" => format = "json",
            "--csv" => format = "csv",
            "--output" => output = Some(args.next().context(usage)?),
            name if !name.starts_with('-') && project.is_none() => {
                project = Some(config::project_name(name)?);
            }
            _ => anyhow::bail!("{usage}"),
        }
    }
    let data = query(paths, project, since, format != "text")?;
    let text = match format {
        "json" => format!("{data}\n"),
        "csv" => csv(&data),
        _ => table(&data),
    };
    match output {
        Some(path) => fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(path)
            .with_context(|| format!("Creating {path}"))?
            .write_all(text.as_bytes())?,
        None => print!("{text}"),
    }
    Ok(())
}
fn table(data: &Value) -> String {
    let size = |v: &Value| match v {
        Value::Null => "unknown".to_owned(),
        Value::String(s) => s.clone(),
        v => format!("{:.1} MiB", v.as_f64().unwrap_or(0.0) / 1_048_576.0),
    };
    let plain = |v: &Value| {
        if v.is_null() {
            "unknown".into()
        } else {
            v.to_string()
        }
    };
    let mut out = String::new();
    for p in data["projects"].as_array().into_iter().flatten() {
        out.push_str(&format!("{}\n", p["project"].as_str().unwrap_or_default()));
        for c in p["containers"].as_array().into_iter().flatten() {
            let t = &c["total"];
            out.push_str(&format!(
                "  {:<24} cpu {}% | rss {} (max {}) | limit {} | net {} in, {} out | disk {} read, {} written | restarts {} | asleep {} s paused, {} s stopped\n",
                c["name"].as_str().unwrap_or_default(),
                plain(&t["cpu_percent"]), size(&t["rss_avg_bytes"]), size(&t["rss_max_bytes"]),
                size(&t["memory_limit_bytes"]), size(&t["network_rx_bytes"]), size(&t["network_tx_bytes"]),
                size(&t["block_read_bytes"]), size(&t["block_write_bytes"]), t["restarts"],
                t["paused_seconds"], t["stopped_seconds"]
            ));
        }
    }
    if out.is_empty() {
        out.push_str("No samples in this window. History is recorded while the gateway runs.\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{super::config::tests::temp, *};
    fn container(n: u8) -> Container {
        Container {
            id: format!("{n:064}"),
            name: format!("demo-web-{n}"),
            project: "demo".into(),
            service: "web".into(),
            ..Default::default()
        }
    }
    fn reading(cpu: u64) -> Reading {
        Reading {
            counters: Counters {
                cpu: Some(cpu),
                rx: Some(cpu * 2),
                ..Default::default()
            },
            rss: Some(1000),
            memory: Some(2000),
            limit: Some(UNLIMITED),
        }
    }
    #[test]
    fn counters_restarts_and_sleep() {
        let t = temp("insights");
        let c = Collector::new(&t.0, Duration::from_secs(10));
        let list = [container(1)];
        let running = |pid| HashMap::from([(list[0].id.clone(), Task { pid, state: 2 })]);
        let begin = Instant::now();
        let at = |s| begin + Duration::from_secs(s);
        let base = 1_800_000_000 / HOUR * HOUR;
        c.record(
            &list,
            &running(5),
            |_| None,
            |_, _| reading(5_000_000),
            base,
            at(0),
        );
        c.record(
            &list,
            &running(5),
            |_| None,
            |_, _| reading(6_000_000),
            base + 10,
            at(10),
        );
        // A new task starts from zero, also when its counter is lower.
        c.event(Event::Started(list[0].id.clone()), false);
        c.record(
            &list,
            &running(9),
            |_| None,
            |_, _| reading(500_000),
            base + 20,
            at(20),
        );
        c.event(Event::Started(list[0].id.clone()), true);
        c.record(
            &list,
            &HashMap::new(),
            |_| Some(Phase::Stopped),
            |_, _| unreachable!(),
            base + 30,
            at(30),
        );
        // A long gap counts as at most three intervals.
        c.record(
            &list,
            &running(9),
            |_| Some(Phase::Paused),
            |_, _| reading(0),
            base + 40,
            at(5000),
        );
        c.flush(base + 40, true).unwrap();
        let data = query_at(&t.0.insights(), Some("demo"), HOUR, true, base + 60).unwrap();
        let total = &data["projects"][0]["containers"][0]["total"];
        assert_eq!(total["cpu_seconds"], 1.5);
        assert_eq!(total["running_seconds"], 20.0);
        assert_eq!(total["stopped_seconds"], 10.0);
        assert_eq!(total["paused_seconds"], 30.0);
        assert_eq!(total["restarts"], 1);
        assert_eq!(total["memory_limit_bytes"], "unlimited");
        assert!(total["network_tx_bytes"].is_null());
        assert!(csv(&data).lines().nth(1).unwrap().contains(",unknown,"));
        assert_eq!(
            query_at(&t.0.insights(), Some("x"), HOUR, true, base).unwrap()["projects"],
            json!([])
        );
    }
    #[test]
    fn retention_with_simulated_time() {
        let t = temp("retention");
        let dir = t.0.insights();
        let c = Collector::new(&t.0, Duration::from_secs(10));
        let begin = 1_800_000_000 / HOUR * HOUR;
        for step in 0..(40 * 4) {
            let wall = begin + step * 6 * HOUR;
            c.state.lock().unwrap().open.insert(
                "a".into(),
                Bucket {
                    t: wall,
                    span: 60,
                    project: "demo".into(),
                    id: "a".into(),
                    up: 60.0,
                    cpu_us: Some(1),
                    ..Default::default()
                },
            );
            c.flush(wall + 60, false).unwrap();
        }
        let end = begin + 40 * 24 * HOUR;
        let list = files(&dir).unwrap();
        let count = |k: &str| list.iter().filter(|f| f.0 == k).count() as u64;
        assert!((4..=5).contains(&count("minute")), "{}", count("minute"));
        assert!((119..=121).contains(&count("hour")), "{}", count("hour"));
        let day = query_at(&dir, None, 48 * HOUR, true, end).unwrap();
        let c = &day["projects"][0]["containers"][0];
        // Both resolutions count each minute once.
        assert_eq!(c["total"]["running_seconds"], 8.0 * 60.0);
        assert!(c["series"].as_array().unwrap().len() <= POINTS);
    }
    #[test]
    fn parse_kernel_files() {
        let dev = "Inter-|   Receive\n face |bytes\n    lo: 9 0 0 0 0 0 0 0 9 0\n  eth0: 10 1 0 0 0 0 0 0 20 1\n";
        assert_eq!(network(dev), (Some(10), Some(20)));
        assert_eq!(network("a\nb\nbroken"), (None, None));
        assert_eq!(
            blocks("8:80 rbytes=3 wbytes=4 rios=1\n8:0 rbytes=1 wbytes=0\n"),
            (Some(4), Some(4))
        );
        assert_eq!(seconds("2h").unwrap(), 7200);
        for bad in ["", "h", "-1h", "1w", "99999999999999999999d"] {
            assert!(seconds(bad).is_err());
        }
    }
}
