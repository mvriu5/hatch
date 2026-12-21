//! A small v3 launcher for the stock task server. No changes to the host daemon.
use super::*;
use prost::Message;
use std::{
    fs,
    io::{Read, Write},
    os::{fd::AsRawFd, unix::net::UnixListener},
    process::Stdio,
};
pub const PATH: &str = "/opt/hatch/containerd-shim-hatch-v2";
const SERVER: &str = "/usr/bin/containerd-shim-runc-v2";
const TTRPC: &str = "/run/containerd/containerd.sock.ttrpc";
const SOCKETS: &str = "/run/containerd/s";
const BUNDLES: &str = "/run/containerd/io.containerd.runtime.v2.task/hatch";
#[derive(Message)]
struct Params {
    #[prost(string, tag = "1")]
    id: String,
    #[prost(string, tag = "2")]
    ns: String,
    #[prost(int32, tag = "3")]
    level: i32,
    #[prost(string, tag = "4")]
    version: String,
    #[prost(string, tag = "5")]
    ttrpc: String,
    #[prost(string, tag = "6")]
    grpc: String,
    #[prost(string, tag = "7")]
    binary: String,
    #[prost(bytes, repeated, tag = "8")]
    extensions: Vec<Vec<u8>>,
    #[prost(string, tag = "9")]
    sockets: String,
}
#[derive(Message)]
struct Response {
    #[prost(int32, tag = "1")]
    version: i32,
    #[prost(string, tag = "2")]
    address: String,
    #[prost(string, tag = "3")]
    protocol: String,
}
fn accepts(p: &Params, args: &[String], input: &[u8]) -> bool {
    // Reject unknown fields, custom cgroup options, grouping and debug sockets.
    p.encode_to_vec() == input
        && p.version == "v2.4.3"
        && p.ns == "hatch"
        && identity::full_id(&p.id)
        && p.level == 0
        && p.grpc == CTR
        && p.ttrpc == TTRPC
        && p.sockets == SOCKETS
        && p.binary == "/usr/bin/containerd"
        && p.extensions.len() == 1
        && p.extensions[0]
            == b"\n4\n\x1acontainerd.runc.v1.Options\x12\x162\x14/opt/hatch/crun-1.32"
        && args
            == [
                "-namespace",
                "hatch",
                "-address",
                CTR,
                "-publish-binary",
                &p.binary,
                "-id",
                &p.id,
                "start",
            ]
}
fn delegate(args: &[String], input: &[u8]) -> Result<()> {
    let mut child = Command::new(SERVER)
        .args(args)
        .stdin(Stdio::piped())
        .spawn()?;
    let send = child.stdin.take().unwrap().write_all(input);
    let status = child.wait()?;
    send?;
    ensure!(status.success(), "Standard shim launch failed");
    Ok(())
}
pub fn run(args: &[String]) -> Result<()> {
    if args.last().is_none_or(|a| a != "start") {
        return Err(Command::new(SERVER).args(args).exec().into());
    }
    let mut input = vec![];
    std::io::stdin().read_to_end(&mut input)?;
    let Ok(p) = Params::decode(input.as_slice()) else {
        return delegate(args, &input);
    };
    if !accepts(&p, args, &input)
        || std::env::current_dir()? != Path::new(BUNDLES).join(&p.id)
        || std::env::var_os("SCHED_CORE").is_some()
        || !isolated::crun_available()
    {
        return delegate(args, &input);
    }
    let spec: Value = serde_json::from_slice(&fs::read("config.json")?)?;
    let labels = &spec["annotations"];
    if labels["nerdctl/networks"] != r#"["none"]"#
        || !labels["io.containerd.runc.v2.group"].is_null()
        || !labels["io.kubernetes.cri.sandbox-id"].is_null()
        || spec["hooks"]["createRuntime"][0]["path"] != "/opt/hatch/hatch-linux"
    {
        return delegate(args, &input);
    }
    let socket = format!("{SOCKETS}/hatch-{}", p.id);
    let Ok(listener) = UnixListener::bind(&socket) else {
        return delegate(args, &input);
    };
    let result = launch(&p, &listener, &socket);
    if result.is_err() {
        let _ = fs::remove_file(socket);
    }
    result
}
fn launch(p: &Params, listener: &UnixListener, socket: &str) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(socket, fs::Permissions::from_mode(0o600))?;
    // The stock server reads this bundle file when removing its socket.
    fs::File::create_new("address")?.write_all(format!("unix://{socket}").as_bytes())?;
    let mut cmd = Command::new(SERVER);
    cmd.args(["-namespace", "hatch", "-id", &p.id, "-address", CTR])
        .env("GOMAXPROCS", "2")
        .env("GRPC_ADDRESS", CTR)
        .env("TTRPC_ADDRESS", TTRPC)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    let fd = listener.as_raw_fd();
    // SAFETY: listener remains open through spawn. Only async-signal-safe syscalls
    // are used in the child. The task server expects the listener on descriptor 3.
    unsafe {
        cmd.pre_exec(move || {
            if libc::dup2(fd, 3) < 0 || libc::fcntl(3, libc::F_SETFD, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn()?;
    let publish = || -> Result<()> {
        let score: i32 = fs::read_to_string("/proc/self/oom_score_adj")?
            .trim()
            .parse()?;
        fs::write(
            format!("/proc/{}/oom_score_adj", child.id()),
            (score + 1).min(1000).to_string(),
        )?;
        let result = Response {
            version: 3,
            address: format!("unix://{socket}"),
            protocol: "ttrpc".into(),
        };
        std::io::stdout().write_all(&result.encode_to_vec())?;
        Ok(())
    };
    if let Err(e) = publish() {
        let _ = child.kill();
        let _ = child.wait();
        return Err(e);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_known_launcher_and_options() {
        let mut p = Params {
            id: "1".repeat(64),
            ns: "hatch".into(),
            version: "v2.4.3".into(),
            grpc: CTR.into(),
            ttrpc: TTRPC.into(),
            binary: "/usr/bin/containerd".into(),
            sockets: SOCKETS.into(),
            extensions: vec![
                b"\n4\n\x1acontainerd.runc.v1.Options\x12\x162\x14/opt/hatch/crun-1.32".to_vec(),
            ],
            ..Default::default()
        };
        let args = [
            "-namespace",
            "hatch",
            "-address",
            CTR,
            "-publish-binary",
            &p.binary,
            "-id",
            &p.id,
            "start",
        ]
        .map(str::to_owned);
        let mut input = p.encode_to_vec();
        assert!(accepts(&p, &args, &input));
        assert!(!accepts(&p, &args[..8], &input));
        input.extend_from_slice(&[80, 1]);
        assert!(!accepts(&p, &args, &input));
        p.ns = "moby".into();
        assert!(!accepts(&p, &args, &p.encode_to_vec()));
        p.ns = "hatch".into();
        p.extensions[0].push(0);
        assert!(!accepts(&p, &args, &p.encode_to_vec()));
    }
}
