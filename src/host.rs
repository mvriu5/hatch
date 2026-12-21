//! Windows side of the gateway: diagnostics and the user's certificate store.
//! Nothing here changes system settings without an explicit --yes.
use super::{LINUX, daemon, linux};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{process::Stdio, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    process::Command,
    time::timeout,
};

async fn worker(args: &[&str]) -> Result<(bool, String)> {
    let run = linux()
        .args(["--exec"])
        .arg(LINUX.as_str())
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .output();
    let out = timeout(Duration::from_secs(60), run).await??;
    Ok((out.status.success(), String::from_utf8(out.stdout)?))
}
/// wsl.exe prints UTF-16 unless WSL_UTF8 is set.
async fn wsl(args: &[&str]) -> Option<String> {
    let run = Command::new(r"C:\Windows\System32\wsl.exe")
        .args(args)
        .env("WSL_UTF8", "1")
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    let out = timeout(Duration::from_secs(20), run).await.ok()?.ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).replace('\0', ""))
}
fn check(code: &str, area: &str, severity: &str, message: String, help: &str) -> Value {
    let mut v =
        json!({"code":code,"area":area,"severity":severity,"message":message,"fixable":false});
    if severity != "ok" && !help.is_empty() {
        v["help"] = json!(help);
    }
    v
}
/// The version column of `wsl --list --verbose` for one distribution.
fn distribution(list: &str, name: &str) -> Option<u32> {
    list.lines().find_map(|line| {
        let words = line
            .trim_start_matches(['*', ' '])
            .split_whitespace()
            .collect::<Vec<_>>();
        (words.first() == Some(&name)).then(|| words.last()?.parse().ok())?
    })
}
/// Ask the gateway for its identity through Windows' own loopback address.
async fn reach(port: u16) -> Result<String> {
    timeout(Duration::from_secs(3), async {
        let mut s = TcpStream::connect(("127.0.0.1", port)).await?;
        s.write_all(
            format!("GET / HTTP/1.1\r\nHost: hatch.localhost:{port}\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .await?;
        let mut data = Vec::new();
        s.take(16 * 1024).read_to_end(&mut data).await?;
        let text = String::from_utf8_lossy(&data).into_owned();
        let body = text.split_once("\r\n\r\n").context("Incomplete reply")?.1;
        let value: Value = serde_json::from_str(body.trim())?;
        ensure!(value["service"] == "hatch-gateway", "Another program");
        Ok(value["instance"].as_str().unwrap_or_default().to_owned())
    })
    .await?
}
async fn checks() -> Result<Vec<Value>> {
    let mut out = Vec::new();
    let version = wsl(&["--version"]).await;
    let first = version
        .as_deref()
        .and_then(|v| v.lines().next())
        .map(str::trim)
        .filter(|l| !l.is_empty());
    out.push(match first {
        Some(line) => check("HATCH-W001", "wsl", "ok", line.to_owned(), ""),
        None => check(
            "HATCH-W001",
            "wsl",
            "error",
            "WSL does not report a version".into(),
            "Install or update it with wsl --install or wsl --update.",
        ),
    });
    let list = wsl(&["--list", "--verbose"]).await.unwrap_or_default();
    let (severity, message) = match distribution(&list, "Ubuntu") {
        Some(2) => ("ok", "Ubuntu uses WSL 2".to_owned()),
        Some(v) => ("error", format!("Ubuntu uses WSL {v}")),
        None => ("error", "The distribution Ubuntu is missing".into()),
    };
    out.push(check(
        "HATCH-W002",
        "wsl",
        severity,
        message,
        "Install it with wsl --install Ubuntu, or convert it with wsl --set-version Ubuntu 2.",
    ));
    let daemon = daemon::ask("ping").await;
    out.push(match daemon {
        Ok(_) => check(
            "HATCH-W003",
            "service",
            "ok",
            "The Windows service answers on its user-only pipe".into(),
            "",
        ),
        Err(_) => check(
            "HATCH-W003",
            "service",
            "info",
            "The Windows service is stopped".into(),
            "Commands still work through WSL. Start hatch daemon for faster requests.",
        ),
    });
    let desktop = std::path::Path::new(r"\\.\pipe\dockerDesktopLinuxEngine").exists();
    out.push(check(
        "HATCH-W004",
        "docker",
        "ok",
        format!(
            "Docker Desktop is {} (optional)",
            if desktop { "running" } else { "not running" }
        ),
        "",
    ));
    Ok(out)
}
fn summarize(checks: Vec<Value>) -> Value {
    let count = |s: &str| checks.iter().filter(|c| c["severity"] == s).count();
    json!({"version":1,"ok":count("error")==0,"errors":count("error"),"warnings":count("warning"),"checks":checks})
}
/// Windows checks first. Repairs and rollbacks belong to the Linux worker.
pub async fn doctor(args: &[String]) -> Result<()> {
    let json = match args {
        [] => false,
        [a] if a == "--json" => true,
        _ => return super::native(&[&["doctor".to_owned()], args].concat()).await,
    };
    let mut list = checks().await?;
    let usable = !list.iter().any(|c| c["severity"] == "error");
    if usable {
        match worker(&["doctor", "--json"]).await.and_then(|(_, text)| {
            serde_json::from_str::<Value>(text.trim()).context("The worker sent no report")
        }) {
            Ok(report) => list.extend(report["checks"].as_array().cloned().unwrap_or_default()),
            Err(e) => list.push(check(
                "HATCH-W005",
                "service",
                "error",
                format!("The Linux worker is not usable: {e:#}"),
                "Install matching binaries with scripts/build.ps1 -InstallUbuntu.",
            )),
        }
        if let Ok((_, text)) = worker(&["gateway", "status"]).await
            && let Ok(status) = serde_json::from_str::<Value>(text.trim())
            && let Some(port) = status["http_port"].as_u64().and_then(|p| p.try_into().ok())
        {
            let good = reach(port)
                .await
                .is_ok_and(|id| Some(id.as_str()) == status["instance"].as_str());
            list.push(check(
                "HATCH-W006",
                "ports",
                if good { "ok" } else { "warning" },
                if good {
                    format!("Windows reaches the gateway on port {port}")
                } else {
                    format!("Windows does not reach the gateway on port {port}")
                },
                "Another Windows program may own the port, or localhostForwarding is off in .wslconfig. Try hatch gateway start --port N.",
            ));
        }
    }
    let report = summarize(list);
    if json {
        println!("{report}");
    } else {
        for c in report["checks"].as_array().into_iter().flatten() {
            let text = |k: &str| c[k].as_str().unwrap_or_default();
            println!(
                "{:<7} {} {}: {}",
                text("severity"),
                text("code"),
                text("area"),
                text("message")
            );
            if let Some(help) = c["help"].as_str() {
                println!("        {help}");
            }
        }
    }
    ensure!(report["ok"] == true, "{} checks failed", report["errors"]);
    Ok(())
}

fn store_command(action: &str, value: &str) -> Vec<String> {
    ["-user", action, "Root", value].map(str::to_owned).to_vec()
}
/// `https trust --windows` and `https untrust --windows`. Everything else runs in WSL.
pub async fn https(args: &[String]) -> Result<()> {
    let words = args.iter().map(String::as_str).collect::<Vec<_>>();
    let (action, yes) = match words.as_slice() {
        [a @ ("trust" | "untrust"), "--windows"] => (*a, false),
        [a @ ("trust" | "untrust"), "--windows", "--yes"] => (*a, true),
        _ => return super::native(&[&["https".to_owned()], args].concat()).await,
    };
    let (_, text) = worker(&["https", "status"]).await?;
    let status: Value = serde_json::from_str(text.trim())?;
    ensure!(
        status["enabled"] == true,
        "Local HTTPS is not set up. Run hatch https init."
    );
    let serial = status["serial"].as_str().context("Missing serial number")?;
    ensure!(
        serial.len() == 32 && serial.bytes().all(|b| b.is_ascii_hexdigit()),
        "Invalid serial number"
    );
    println!(
        "Certificate: {}, SHA-256 {}",
        status["name"], status["sha256"]
    );
    let store = "the certificate store of the current Windows user (certmgr.msc, Trusted Root)";
    if !yes {
        println!(
            "Would {} {store}.",
            if action == "trust" {
                "add it to"
            } else {
                "remove it from"
            }
        );
        println!("Nothing was changed. Repeat with --yes to apply this.");
        return Ok(());
    }
    let certutil = r"C:\Windows\System32\certutil.exe";
    if action == "trust" {
        let (_, pem) = worker(&["https", "export"]).await?;
        let path = std::env::temp_dir().join(format!("hatch-ca-{serial}.crt"));
        std::fs::write(&path, pem)?;
        // Windows shows its own confirmation with the fingerprint.
        let run = Command::new(certutil)
            .args(store_command("-addstore", &path.to_string_lossy()))
            .status()
            .await;
        let _ = std::fs::remove_file(&path);
        ensure!(run?.success(), "Windows did not add the certificate");
    } else {
        let run = Command::new(certutil)
            .args(store_command("-delstore", serial))
            .status()
            .await?;
        ensure!(run.success(), "Windows did not remove the certificate");
    }
    let done = if action == "trust" {
        "trusted-windows"
    } else {
        "untrusted-windows"
    };
    if !worker(&["https", done, serial]).await?.0 {
        bail!("The store changed, but the change could not be recorded");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parse_distributions() {
        let list = "  NAME              STATE           VERSION\n* Ubuntu            Running         2\n  Ubuntu-22.04      Stopped         1\n";
        assert_eq!(distribution(list, "Ubuntu"), Some(2));
        assert_eq!(distribution(list, "Ubuntu-22.04"), Some(1));
        assert_eq!(distribution(list, "Debian"), None);
    }
    #[test]
    fn only_the_user_store() {
        for action in ["-addstore", "-delstore"] {
            let args = store_command(action, "x");
            assert_eq!(args[0], "-user");
            assert_eq!(args[2], "Root");
        }
    }
    #[test]
    fn severity_decides() {
        let ok = summarize(vec![check("A", "a", "warning", "m".into(), "h")]);
        assert_eq!((&ok["ok"], &ok["warnings"]), (&json!(true), &json!(1)));
        let bad = summarize(vec![check("A", "a", "error", "m".into(), "h")]);
        assert_eq!(bad["ok"], false);
    }
}
