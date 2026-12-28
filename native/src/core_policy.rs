//! Runtime policy is scoped to one start token. See core::resume for WSL restarts.
use super::*;
use std::process::ExitStatus;

pub fn validate(policy: &str, health: &Value) -> Result<()> {
    ensure!(
        matches!(policy, "no" | "unless-stopped" | "always" | "on-failure")
            || policy
                .strip_prefix("on-failure:")
                .is_some_and(|v| v.parse::<u32>().is_ok()),
        "Unsupported restart policy"
    );
    if health.is_null() {
        return Ok(());
    }
    let test: Vec<String> = serde_json::from_value(health["Test"].clone())?;
    ensure!(
        matches!(test.first().map(String::as_str),Some("CMD") if test.len()>1)
            || matches!(test.first().map(String::as_str),Some("CMD-SHELL") if test.len()==2)
            || test == ["NONE"],
        "Invalid health test"
    );
    Ok(())
}
/// Seconds, or a duration with a unit. Compose also combines units as in 1m30s.
pub fn stop_timeout(raw: &str) -> Result<Duration> {
    let limit = if let Ok(n) = raw.parse::<u64>() {
        Duration::from_secs(n)
    } else {
        Duration::from_nanos(duration(raw)?)
    };
    ensure!(
        limit <= Duration::from_secs(3600),
        "Use a stop timeout of at most one hour"
    );
    Ok(limit)
}
pub fn duration(s: &str) -> Result<u64> {
    if let Some((minutes, rest)) = s.split_once('m')
        && rest.ends_with('s')
        && rest != "s"
    {
        return duration(&format!("{minutes}m"))?
            .checked_add(duration(rest)?)
            .context("Invalid duration");
    }
    for (unit, k) in [
        ("ms", 1_000_000),
        ("s", 1_000_000_000),
        ("m", 60_000_000_000u64),
    ] {
        if let Some(n) = s.strip_suffix(unit) {
            return n
                .parse::<u64>()?
                .checked_mul(k)
                .filter(|v| *v > 0)
                .context("Invalid duration");
        }
    }
    anyhow::bail!("Use ms, s or m")
}
fn delay(h: &Value, key: &str, default: u64) -> Duration {
    Duration::from_nanos(
        h[key]
            .as_u64()
            .filter(|n| *n > 0)
            .unwrap_or(default * 1_000_000_000),
    )
    .max(Duration::from_millis(50))
}
fn probe(
    id: &str,
    h: &Value,
    child: &mut std::process::Child,
    workload: Option<&File>,
) -> Result<bool> {
    let args: Vec<String> = serde_json::from_value(h["Test"].clone())?;
    let mut proc = crun();
    proc.args(["exec", "--no-new-privs", id]);
    if args[0] == "CMD-SHELL" {
        proc.args(["/bin/sh", "-c"]);
    }
    let mut check = proc
        .args(&args[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()?;
    let begin = Instant::now();
    let limit = delay(h, "Timeout", 30);
    let fd = events::pidfd(&check);
    let mut exited = false;
    loop {
        if let Some(s) = check.try_wait()? {
            return Ok(s.success());
        }
        if exited
            || begin.elapsed() >= limit
            || (workload.is_none() && !matches!(child.try_wait(), Ok(None)))
        {
            // The group leader is still our unreaped child.
            unsafe {
                libc::kill(-(check.id() as i32), libc::SIGKILL);
            }
            check.wait()?;
            return Ok(false);
        }
        let mut left = limit.saturating_sub(begin.elapsed());
        if fd.is_none() || workload.is_none() {
            left = left.min(Duration::from_millis(20));
        }
        exited = events::poll(fd.as_ref(), workload, left, Duration::from_millis(20))[1];
    }
}
pub fn supervise(
    cmd: &mut Command,
    dir: &Path,
    id: &str,
    token: &str,
    m: &Value,
) -> std::io::Result<ExitStatus> {
    let mut child = cmd.spawn()?;
    logs::watch(dir, m["LogMax"].as_u64().unwrap_or(logs::LIMIT));
    let h = &m["Healthcheck"];
    if h.is_null() || h["Test"][0] == "NONE" || validate("no", h).is_err() {
        return child.wait();
    }
    let mut failures = 0u64;
    let fd = events::pidfd(&child);
    let mut status = "starting";
    let begin = Instant::now();
    let grace = Duration::from_nanos(h["StartPeriod"].as_u64().unwrap_or(0));
    let mut last = begin;
    // Look for an early success instead of waiting for the first full interval.
    // Failures only count once the regular schedule begins.
    let mut quick = Duration::from_millis(100);
    loop {
        if let Some(s) = child.try_wait()? {
            return Ok(s);
        }
        let regular = delay(h, "Interval", 30);
        let early = status == "starting" && begin.elapsed() < regular;
        let warming = status == "starting" && begin.elapsed() < grace;
        let mut interval = if warming {
            delay(h, "StartInterval", 5)
        } else {
            regular
        };
        if early {
            interval = interval.min(quick);
        }
        if last.elapsed() < interval {
            events::poll(
                fd.as_ref(),
                None,
                interval.saturating_sub(last.elapsed()),
                Duration::from_millis(100),
            );
            continue;
        }
        let success = probe(id, h, &mut child, fd.as_ref()).unwrap_or(false);
        if let Some(s) = child.try_wait()? {
            return Ok(s);
        }
        if success {
            failures = 0;
            status = "healthy"
        } else if !warming && !early {
            failures += 1;
            if failures >= h["Retries"].as_u64().filter(|n| *n > 0).unwrap_or(3) {
                status = "unhealthy"
            }
        }
        let _ = write(
            &dir.join("health"),
            &json!({"Token":token,"Status":status,"FailingStreak":failures}),
        );
        last = Instant::now();
        quick = (quick * 2).min(Duration::from_secs(5));
    }
}
fn retry(policy: &str, code: i32, n: u64) -> bool {
    match policy {
        "always" | "unless-stopped" => true,
        "on-failure" => code != 0,
        _ => {
            code != 0
                && policy
                    .strip_prefix("on-failure:")
                    .and_then(|v| v.parse::<u64>().ok())
                    .is_some_and(|limit| limit == 0 || n < limit)
        }
    }
}
pub fn pending(dir: &Path, code: i32) -> Result<Option<u64>> {
    let m = read(&dir.join("meta"))?;
    let n = read(&dir.join("restarts"))
        .ok()
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    if !retry(m["RestartPolicy"].as_str().unwrap_or("no"), code, n)
        || dir.join("manual-stop").exists()
    {
        return Ok(None);
    }
    Ok(Some(n))
}
pub fn restart(dir: &Path, id: &str, token: &str, n: u64, uptime: Duration) -> Result<()> {
    std::thread::sleep(Duration::from_millis(
        if uptime >= Duration::from_secs(10) {
            100
        } else {
            (100 << n.min(10)).min(60000)
        },
    ));
    let guard = File::open(dir)?;
    guard.lock()?;
    if read(&dir.join("state"))?["Token"] == token && !dir.join("manual-stop").exists() {
        write(&dir.join("restarts"), &json!(n + 1))?;
        start(id, dir, false)?;
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reaps_short_lived_workload_before_first_health_probe() -> Result<()> {
        let stage = Stage::new("/tmp")?;
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "exit 23"]);
        let meta = json!({"Healthcheck":{"Test":["CMD","true"],"Interval":60_000_000_000u64}});
        let status = supervise(&mut cmd, &stage.0, "test", "token", &meta)?;
        assert_eq!(status.code(), Some(23));
        assert!(!stage.0.join("health").exists());
        Ok(())
    }
    #[test]
    fn limits() {
        assert!(retry("unless-stopped", 0, 10));
        assert!(!retry("on-failure:2", 1, 2));
        assert!(retry("on-failure:2", 1, 1));
        assert!(!retry("on-failure", 0, 1));
        assert_eq!(duration("2s").unwrap(), 2000000000);
        assert_eq!(duration("1m30s").unwrap(), 90_000_000_000);
        assert_eq!(duration("5ms").unwrap(), 5_000_000);
        assert_eq!(stop_timeout("0").unwrap(), Duration::ZERO);
        assert!(stop_timeout("2h").is_err() && stop_timeout("61m").is_err());
        assert!(validate("always", &json!({"Test":["CMD"]})).is_err());
    }
}
