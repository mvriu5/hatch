//! Opt-in capabilities and users for images that start as root and then drop
//! privileges, such as the official database images.
use super::*;

/// The set Docker grants by default. Nothing outside this list is available.
const CAPS: [&str; 14] = [
    "CHOWN",
    "DAC_OVERRIDE",
    "FSETID",
    "FOWNER",
    "MKNOD",
    "NET_RAW",
    "SETGID",
    "SETUID",
    "SETFCAP",
    "SETPCAP",
    "NET_BIND_SERVICE",
    "SYS_CHROOT",
    "KILL",
    "AUDIT_WRITE",
];
#[derive(Default)]
pub struct Caps {
    add: Vec<String>,
    drop: Vec<String>,
}
fn cap(raw: &str) -> Result<String> {
    let name = raw.to_ascii_uppercase();
    let name = name.strip_prefix("CAP_").unwrap_or(&name);
    ensure!(
        CAPS.contains(&name),
        "Unsupported capability {raw}. Core allows Docker's default set only"
    );
    Ok(name.to_owned())
}
impl Caps {
    pub fn add(&mut self, raw: &str) -> Result<()> {
        if raw == "DEFAULT" {
            self.add.extend(CAPS.map(String::from));
        } else {
            self.add.push(cap(raw)?);
        }
        Ok(())
    }
    pub fn drop(&mut self, raw: &str) -> Result<()> {
        // Everything is dropped unless it was added explicitly.
        if raw != "ALL" {
            self.drop.push(cap(raw)?);
        }
        Ok(())
    }
    pub fn apply(&self, spec: &mut Value) -> Result<()> {
        let list = CAPS
            .iter()
            .filter(|c| self.add.iter().any(|a| a == *c) && !self.drop.iter().any(|d| d == *c))
            .map(|c| format!("CAP_{c}"))
            .collect::<Vec<_>>();
        if list.is_empty() {
            return Ok(());
        }
        spec["process"]["capabilities"] =
            json!({"bounding":list,"effective":list,"permitted":list});
        if list.iter().any(|c| c == "CAP_SYS_CHROOT") {
            spec["linux"]["seccomp"]["syscalls"]
                .as_array_mut()
                .context("Missing seccomp rules")?
                .push(json!({"names":["chroot"],"action":"SCMP_ACT_ALLOW"}));
        }
        Ok(())
    }
}
fn database(root: &Path, name: &str) -> String {
    let etc = root.join("etc");
    let file = etc.join(name);
    // Never follow a link out of the image.
    let plain = fs::symlink_metadata(&etc).is_ok_and(|m| m.is_dir())
        && fs::symlink_metadata(&file).is_ok_and(|m| m.is_file() && m.len() < 1024 * 1024);
    if plain {
        fs::read_to_string(file).unwrap_or_default()
    } else {
        String::new()
    }
}
/// Resolve USER[:GROUP] against the image. Returns the OCI user and its home.
pub fn user(root: &Path, raw: &str) -> Result<(Value, Option<String>)> {
    let passwd = database(root, "passwd");
    let groups = database(root, "group");
    let (name, group) = raw
        .split_once(':')
        .map_or((raw, None), |(u, g)| (u, Some(g)));
    ensure!(
        !name.is_empty() && group != Some(""),
        "Expected USER[:GROUP]"
    );
    let entry = passwd
        .lines()
        .map(|l| l.split(':').collect::<Vec<_>>())
        .find(|f| f.len() >= 6 && (f[0] == name || f[2] == name));
    let uid = match (name.parse::<u32>(), &entry) {
        (Ok(id), _) => id,
        (_, Some(f)) => f[2].parse()?,
        _ => anyhow::bail!("Unknown user {name} in image"),
    };
    let records = groups
        .lines()
        .map(|l| l.split(':').collect::<Vec<_>>())
        .filter(|f| f.len() >= 4)
        .collect::<Vec<_>>();
    let mut extra: Vec<u32> = vec![];
    let gid = match group {
        Some(g) => match g.parse::<u32>() {
            Ok(id) => id,
            Err(_) => records
                .iter()
                .find(|f| f[0] == g)
                .with_context(|| format!("Unknown group {g} in image"))?[2]
                .parse()?,
        },
        None => {
            if let Some(f) = &entry {
                for r in &records {
                    if r[3].split(',').any(|m| m == f[0]) {
                        extra.push(r[2].parse()?);
                    }
                }
                f[3].parse()?
            } else {
                0
            }
        }
    };
    let home = entry
        .map(|f| f[5].to_owned())
        .filter(|h| h.starts_with('/'));
    Ok((json!({"uid":uid,"gid":gid,"additionalGids":extra}), home))
}
/// A name for the generated hosts file.
pub fn hostname(raw: &str) -> bool {
    (1..=63).contains(&raw.len())
        && !raw.starts_with('-')
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}
pub fn signal(raw: &str) -> Result<String> {
    let name = raw.to_ascii_uppercase();
    ensure!(
        !name.is_empty() && name.len() <= 12 && name.bytes().all(|b| b.is_ascii_alphanumeric()),
        "Invalid signal {raw}"
    );
    Ok(name)
}
/// Bytes from 64m, 1g, 512mb or a plain number.
pub fn size(raw: &str) -> Result<u64> {
    let text = raw.to_ascii_lowercase();
    let digits = text.trim_end_matches(|c: char| c.is_ascii_alphabetic());
    let unit = match &text[digits.len()..] {
        "" | "b" => 1,
        "k" | "kb" => 1 << 10,
        "m" | "mb" => 1 << 20,
        "g" | "gb" => 1 << 30,
        _ => anyhow::bail!("Use a size such as 64m or 1g"),
    };
    digits
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(unit))
        .context("Use a size such as 64m or 1g")
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn capabilities_are_opt_in() {
        let base = json!({"process":{"capabilities":{}},"linux":{"seccomp":{"syscalls":[]}}});
        let mut spec = base.clone();
        Caps::default().apply(&mut spec).unwrap();
        assert_eq!(spec, base);
        let mut caps = Caps::default();
        caps.drop("ALL").unwrap();
        caps.add("cap_chown").unwrap();
        caps.apply(&mut spec).unwrap();
        assert_eq!(
            spec["process"]["capabilities"]["bounding"],
            json!(["CAP_CHOWN"])
        );
        let mut caps = Caps::default();
        caps.add("DEFAULT").unwrap();
        caps.drop("NET_RAW").unwrap();
        caps.apply(&mut spec).unwrap();
        assert_eq!(
            spec["process"]["capabilities"]["effective"]
                .as_array()
                .unwrap()
                .len(),
            13
        );
        assert!(Caps::default().add("SYS_ADMIN").is_err());
        assert!(Caps::default().add("ALL").is_err());
    }
    #[test]
    fn users_come_from_the_image() {
        let t = Stage::new("/tmp").unwrap();
        fs::create_dir(t.0.join("etc")).unwrap();
        fs::write(
            t.0.join("etc/passwd"),
            "root:x:0:0::/root:/bin/sh\napp:x:1000:1001::/home/app:/bin/sh\n",
        )
        .unwrap();
        fs::write(t.0.join("etc/group"), "app:x:1001:\nmedia:x:44:app\n").unwrap();
        let (u, home) = user(&t.0, "app").unwrap();
        assert_eq!(u, json!({"uid":1000,"gid":1001,"additionalGids":[44]}));
        assert_eq!(home.as_deref(), Some("/home/app"));
        assert_eq!(
            user(&t.0, "7:media").unwrap().0,
            json!({"uid":7,"gid":44,"additionalGids":[]})
        );
        assert_eq!(user(&t.0, "7").unwrap().0["gid"], 0);
        assert!(user(&t.0, "nobody").is_err());
        assert!(user(&t.0, "app:").is_err());
    }
    #[test]
    fn sizes() {
        assert_eq!(size("64m").unwrap(), 64 << 20);
        assert_eq!(size("1GB").unwrap(), 1 << 30);
        assert_eq!(size("4194304").unwrap(), 4 << 20);
        for bad in ["", "m", "-1m", "1.5g", "1t"] {
            assert!(size(bad).is_err());
        }
    }
}
