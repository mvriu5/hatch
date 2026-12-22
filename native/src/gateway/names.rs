//! Deterministic local host names and the table of permitted proxy targets.
use anyhow::{Result, ensure};
use graviola::hashing::{Hash, Sha256};
use std::collections::{BTreeMap, BTreeSet};

pub const SUFFIX: &str = "localhost";
/// Reserved for the gateway's own status endpoint.
pub const SELF: &str = "hatch.localhost";

pub fn hex(data: &[u8]) -> String {
    data.iter().map(|b| format!("{b:02x}")).collect()
}
fn digest(text: &str) -> String {
    hex(&Sha256::hash(text.as_bytes()).as_ref()[..4])
}
/// Lowercase letters, digits and single hyphens. Shortened names keep a hash.
pub fn label(raw: &str) -> String {
    let mut out = String::new();
    for c in raw.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    let out = out.trim_end_matches('-');
    if out.is_empty() {
        return format!("x-{}", digest(raw));
    }
    if out.len() > 63 {
        return format!("{}-{}", out[..54].trim_end_matches('-'), digest(raw));
    }
    out.to_owned()
}
pub fn alias(name: &str) -> Result<()> {
    let labels = name.split('.').collect::<Vec<_>>();
    ensure!(
        name.len() <= 253
            && labels.len() >= 2
            && labels.last() == Some(&SUFFIX)
            && labels.iter().all(|l| (1..=63).contains(&l.len())
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')),
        "Alias {name} must be a lowercase name below .localhost"
    );
    ensure!(name != SELF, "{SELF} is reserved");
    Ok(())
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Target {
    pub project: String,
    pub service: String,
    pub port: u16,
}
#[derive(Clone, Debug)]
pub struct Entry {
    pub target: Target,
    pub aliases: Vec<String>,
}
#[derive(Clone, Debug, Default)]
pub struct Table {
    pub hosts: BTreeMap<String, Target>,
    pub problems: Vec<String>,
}
impl Table {
    pub fn primary(&self, project: &str, service: &str) -> Option<&str> {
        let mut names = self
            .hosts
            .iter()
            .filter(|(_, t)| t.project == project && t.service == service)
            .map(|(h, _)| h.as_str())
            .collect::<Vec<_>>();
        let plain = format!("{}.{}.{SUFFIX}", label(service), label(project));
        names.sort_by_key(|n| (*n != plain, !n.starts_with(&label(service)), *n));
        names.first().copied()
    }
}
/// The result depends only on the set of entries, not on their order. When two
/// services claim one name nobody gets it. Derived names then add a hash.
pub fn build(entries: &[Entry]) -> Table {
    let mut table = Table::default();
    let mut derived: BTreeMap<String, BTreeSet<Target>> = BTreeMap::new();
    let mut aliases: BTreeMap<String, BTreeSet<Target>> = BTreeMap::new();
    for entry in entries {
        let t = &entry.target;
        derived
            .entry(format!(
                "{}.{}.{SUFFIX}",
                label(&t.service),
                label(&t.project)
            ))
            .or_default()
            .insert(t.clone());
        for name in &entry.aliases {
            aliases.entry(name.clone()).or_default().insert(t.clone());
        }
    }
    for (host, targets) in derived {
        if targets.len() == 1 {
            table
                .hosts
                .extend(targets.into_iter().map(|t| (host.clone(), t)));
            continue;
        }
        table.problems.push(format!(
            "{host} is claimed by {}. Each service uses a name with a hash instead.",
            describe(&targets)
        ));
        for t in targets {
            let key = digest(&format!("{}\0{}", t.project, t.service));
            let short = label(&t.service);
            let short = short[..short.len().min(54)].trim_end_matches('-');
            table
                .hosts
                .insert(format!("{short}-{key}.{}.{SUFFIX}", label(&t.project)), t);
        }
    }
    let taken = table.hosts.keys().cloned().collect::<BTreeSet<_>>();
    for (host, targets) in aliases {
        if taken.contains(&host) {
            if table.hosts.get(&host) != targets.first() || targets.len() > 1 {
                table.problems.push(format!(
                    "Alias {host} is already a service name and was ignored."
                ));
            }
        } else if targets.len() > 1 {
            table.problems.push(format!(
                "Alias {host} is claimed by {} and was ignored.",
                describe(&targets)
            ));
        } else {
            table
                .hosts
                .extend(targets.into_iter().map(|t| (host.clone(), t)));
        }
    }
    table
}
fn describe(targets: &BTreeSet<Target>) -> String {
    targets
        .iter()
        .map(|t| format!("{}/{}", t.project, t.service))
        .collect::<Vec<_>>()
        .join(" and ")
}
/// Accept exactly `name:port`. The port may be left out only when it is the default.
pub fn parse_host(value: &[u8], port: u16, default: u16) -> Option<&str> {
    let text = std::str::from_utf8(value).ok()?;
    let host = match text.split_once(':') {
        Some((host, given)) => (given == port.to_string()).then_some(host)?,
        None => (port == default).then_some(text)?,
    };
    (host == SELF || alias(host).is_ok()).then_some(host)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn entry(project: &str, service: &str, aliases: &[&str]) -> Entry {
        Entry {
            target: Target {
                project: project.into(),
                service: service.into(),
                port: 80,
            },
            aliases: aliases.iter().map(|s| s.to_string()).collect(),
        }
    }
    #[test]
    fn normalize() {
        assert_eq!(label("My_App.v2"), "my-app-v2");
        assert_eq!(label("--a__b--"), "a-b");
        assert!(label("ü").starts_with("x-"));
        assert_ne!(label("ü"), label("ö"));
        let (a, b) = (label(&"a".repeat(70)), label(&"a".repeat(71)));
        assert!(a.len() <= 63 && a != b);
    }
    #[test]
    fn collisions_do_not_depend_on_order() {
        let mut list = vec![
            entry("shop", "web_app", &[]),
            entry("shop", "web-app", &[]),
            entry("shop", "api", &["dup.localhost", "good.localhost"]),
            entry("blog", "api", &["dup.localhost", "api.shop.localhost"]),
        ];
        let first = build(&list);
        assert!(!first.hosts.contains_key("web-app.shop.localhost"));
        assert!(!first.hosts.contains_key("dup.localhost"));
        assert_eq!(first.hosts["good.localhost"].project, "shop");
        assert_eq!(first.hosts["api.shop.localhost"].project, "shop");
        assert_eq!(first.hosts.len(), 5);
        assert_eq!(first.problems.len(), 3);
        assert_eq!(first.primary("shop", "api"), Some("api.shop.localhost"));
        assert!(
            first
                .primary("shop", "web_app")
                .unwrap()
                .starts_with("web-app-")
        );
        list.reverse();
        assert_eq!(build(&list).hosts, first.hosts);
        // Generated names must stay valid host names.
        for host in first.hosts.keys() {
            alias(host).unwrap();
        }
    }
    #[test]
    fn strict_hosts() {
        let ok = |v: &str| parse_host(v.as_bytes(), 7080, 80).is_some();
        assert!(ok("web.shop.localhost:7080"));
        for bad in [
            "web.shop.localhost",
            "web.shop.localhost:80",
            "web.shop.localhost:07080",
            "web.shop.localhost.:7080",
            "WEB.shop.localhost:7080",
            "example.com:7080",
            "localhost:7080",
            "127.0.0.1:7080",
            "[::1]:7080",
            "a@web.shop.localhost:7080",
            "web..localhost:7080",
            "web.shop.localhost:7080:7080",
            "",
            ":7080",
        ] {
            assert!(!ok(bad), "{bad}");
        }
        assert!(parse_host(b"a.localhost", 80, 80).is_some());
    }
}
