//! Anonymous, per-command networking for explicitly connected native RUNs.
//! No container network, host resolver file or device is shared with the build.
use super::*;
use resources::bridge::{Proxy, egress};
use std::os::{fd::AsRawFd, unix::fs::PermissionsExt};

pub(super) struct Network {
    _namespace: File,
    _resolver: Stage,
    relay: Option<Proxy>,
}

fn validate_target(tmp: &Path, spec: &Value) -> Result<()> {
    let mut path = tmp.join("rootfs");
    for part in ["", "etc", "resolv.conf"] {
        if !part.is_empty() {
            path.push(part);
        }
        let meta = fs::symlink_metadata(&path).context("Missing RUN resolver mount point")?;
        ensure!(
            if part == "resolv.conf" {
                meta.is_file()
            } else {
                meta.is_dir()
            },
            "RUN resolver requires a regular /etc/resolv.conf and real parent directories"
        );
    }
    let dest = Path::new("/etc/resolv.conf");
    for m in spec["mounts"].as_array().context("Expected OCI mounts")? {
        let other = Path::new(m["destination"].as_str().context("Invalid mount target")?);
        ensure!(
            !dest.starts_with(other) && !other.starts_with(dest),
            "Conflicting RUN resolver mount"
        );
    }
    Ok(())
}

impl Network {
    pub(super) fn prepare(tmp: &Path, id: &str, spec: &mut Value) -> Result<Self> {
        ensure!(identity::full_id(id), "Expected build ID");
        validate_target(tmp, spec)?;
        let resolver = Stage::new(tmp.to_str().context("Invalid build directory")?)?;
        let source = resolver.0.join("resolv.conf");
        fs::write(
            &source,
            b"nameserver 127.0.0.11\noptions timeout:3 attempts:2\n",
        )?;
        fs::set_permissions(&source, fs::Permissions::from_mode(0o444))?;

        let ns = spec["linux"]["namespaces"]
            .as_array_mut()
            .context("Expected OCI namespaces")?
            .iter_mut()
            .find(|item| item["type"] == "network")
            .context("Expected network namespace")?;
        ensure!(
            ns["path"].is_null(),
            "Build cannot join an existing network"
        );
        let (namespace, relay) =
            egress::build_network().context("Failed to set up isolated build network")?;
        // crun resolves the parent's namespace descriptor before switching
        // root. CLOEXEC keeps the descriptor out of the build process itself.
        ns["path"] = json!(format!(
            "/proc/{}/fd/{}",
            std::process::id(),
            namespace.as_raw_fd()
        ));
        spec["mounts"].as_array_mut().unwrap().push(json!({
            "source":source,"destination":"/etc/resolv.conf","type":"bind",
            "options":["bind","ro","nosuid","nodev","noexec"]
        }));
        Ok(Self {
            _namespace: namespace,
            _resolver: resolver,
            relay: Some(relay),
        })
    }
}

impl Drop for Network {
    fn drop(&mut self) {
        if let Some(relay) = self.relay.take() {
            relay.stop()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reject_resolver_aliases() -> Result<()> {
        let tmp = Stage::new("/tmp")?;
        let root = tmp.0.join("rootfs");
        fs::create_dir(&root)?;
        let spec = json!({"mounts":[]});
        std::os::unix::fs::symlink("/etc", root.join("etc"))?;
        assert!(validate_target(&tmp.0, &spec).is_err());
        fs::remove_file(root.join("etc"))?;
        fs::create_dir(root.join("etc"))?;
        let dest = root.join("etc/resolv.conf");
        std::os::unix::fs::symlink("/etc/resolv.conf", &dest)?;
        assert!(validate_target(&tmp.0, &spec).is_err());
        fs::remove_file(&dest)?;
        fs::write(&dest, "")?;
        validate_target(&tmp.0, &spec)?;
        assert!(validate_target(&tmp.0, &json!({"mounts":[{"destination":"/etc"}]})).is_err());
        Ok(())
    }
}
