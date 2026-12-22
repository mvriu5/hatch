//! Explicit compatibility path. Never modify the user's default Docker context.
use super::*;
use std::{fs, path::PathBuf};

fn validate(args: &[String]) -> Result<()> {
    ensure!(
        !args.is_empty() && !args[0].starts_with('-'),
        "Expected a Docker command"
    );
    if args[0] == "login" {
        ensure!(
            !args
                .iter()
                .any(|a| a.starts_with("-p") || a == "--password" || a.starts_with("--password=")),
            "Use interactive login or --password-stdin"
        );
    }
    Ok(())
}

pub async fn run(args: &[String]) -> Result<()> {
    validate(args)?;
    let dir = PathBuf::from(std::env::var_os("LOCALAPPDATA").context("Missing LOCALAPPDATA")?)
        .join("Hatch")
        .join("docker");
    fs::create_dir_all(&dir)?;
    let config = dir.join("config.json");
    if !config.exists() {
        use std::io::Write;
        fs::File::create_new(&config)?.write_all(br#"{"credsStore":"wincred"}"#)?;
    }
    if args[0] == "login" {
        ensure!(
            Command::new("docker-credential-wincred.exe")
                .arg("version")
                .output()
                .await
                .is_ok(),
            "Install docker-credential-wincred first"
        );
        let settings: Value = serde_json::from_slice(&fs::read(config)?)?;
        ensure!(
            settings["credsStore"] == "wincred",
            "Expected wincred in Hatch Docker config"
        );
    }
    let mut cmd = Command::new("docker.exe");
    for env in [
        "DOCKER_CONTEXT",
        "DOCKER_TLS_VERIFY",
        "DOCKER_TLS",
        "DOCKER_CERT_PATH",
        "BUILDX_BUILDER",
        "BUILDKIT_HOST",
    ] {
        cmd.env_remove(env);
    }
    let code = cmd
        .env("DOCKER_CONFIG", dir)
        .env("DOCKER_HOST", "npipe:////./pipe/hatch-ubuntu")
        .args(args)
        .status()
        .await
        .context("Install the Windows Docker CLI")?;
    if !code.success() {
        std::process::exit(code.code().unwrap_or(1));
    }
    Ok(())
}
#[test]
fn login_flags() {
    for flag in ["-p", "-psecret", "--password", "--password=x"] {
        assert!(validate(&["login".into(), flag.into()]).is_err());
    }
    assert!(validate(&["login".into(), "--password-stdin".into()]).is_ok());
}
