//! Run one private disposable dev container. Only proxy connections count as activity.
use super::*;
use std::{
    net::SocketAddr,
    time::{Duration, Instant},
};
use tokio::{
    net::{TcpListener, TcpStream},
    signal::unix::{SignalKind, signal},
    task::JoinSet,
    time::{sleep, timeout},
};
impl Container {
    async fn pause(&self, paused: bool) -> Result<()> {
        core::mutate(
            if paused { "pause" } else { "unpause" },
            self.id.as_deref().context("Missing container")?,
        )
    }
}
struct Container {
    network: String,
    id: Option<String>,
}
impl Drop for Container {
    fn drop(&mut self) {
        if let Some(id) = &self.id {
            let _ = core::mutate("force-rm", id);
        }
        let _ = core::run(&["network".into(), "rm".into(), self.network.clone()]);
    }
}
fn name(s: &str) -> bool {
    (1..=50).contains(&s.len())
        && !s.starts_with('-')
        && !s.ends_with('-')
        && s.bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}
async fn relay(mut client: TcpStream, addr: SocketAddr) -> Result<()> {
    let start = Instant::now();
    let mut upstream = loop {
        match TcpStream::connect(addr).await {
            Ok(s) => break s,
            Err(_) if start.elapsed() < Duration::from_secs(10) => {
                sleep(Duration::from_millis(80)).await
            }
            Err(e) => return Err(e.into()),
        }
    };
    tokio::io::copy_bidirectional(&mut client, &mut upstream).await?;
    Ok(())
}
pub async fn run(a: &[String]) -> Result<()> {
    ensure!(
        (3..=4).contains(&a.len()),
        "dev NAME IMAGE CONTAINER_PORT [IDLE_SECONDS]"
    );
    let n = &a[0];
    let image = &a[1];
    let port = a[2].parse::<u16>()?;
    let idle = a.get(3).map_or(Ok(300), |s| s.parse::<u64>())?;
    ensure!(
        name(n) && !image.starts_with('-') && port > 0 && (1..=86400).contains(&idle),
        "Invalid name, image, port or idle period"
    );
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let public = listener.local_addr()?.port();
    let mut term = signal(SignalKind::terminate())?;
    let mut ints = signal(SignalKind::interrupt())?;
    let (instance, target) = {
        let network = format!("core-dev-{}-{n}", std::process::id());
        let endpoint = TcpListener::bind(("127.0.0.1", 0)).await?;
        let target = endpoint.local_addr()?;
        core::run(&[
            "network".into(),
            "create".into(),
            "--driver".into(),
            "outbound".into(),
            network.clone(),
        ])?;
        let mut c = Container { network, id: None };
        let id = core::dev_create(
            image,
            &[
                "--name".into(),
                format!("core-dev-{n}"),
                "--network".into(),
                c.network.clone(),
                "-p".into(),
                format!("{}:{port}", target.port()),
                image.clone(),
            ],
        )?;
        c.id = Some(id.clone());
        drop(endpoint);
        core::mutate("start", &id)?;
        (c, target)
    };
    println!("http://{n}.hatch.localhost:{public} (127.0.0.1:{public})");
    let mut connections = JoinSet::new();
    let mut paused = false;
    loop {
        tokio::select! {
        _=ints.recv()=>break,
        _=term.recv()=>break,
        _=connections.join_next(),if !connections.is_empty()=>{},
        _=sleep(Duration::from_secs(idle)),if connections.is_empty() && !paused=>{
        instance.pause(true).await?;
        paused=true;
        eprintln!("idle: paused {n}");
        }
        pair=listener.accept(),if connections.len()<128=>{
        let(client,_)=pair?;
        if paused{
        let start=Instant::now();
        instance.pause(false).await?;
        paused=false;
        eprintln!("resumed {n} in {:?}",start.elapsed());
        }
        connections.spawn(async move{if let Err(e)=relay(client,target).await{eprintln!("proxy: {e}");}});
        }
        }
    }
    let _ = timeout(Duration::from_secs(1), connections.shutdown()).await;
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn domains() {
        assert!(name("docs-2"));
        for bad in ["", "-bad", "bad-", "a.b", "A", "a/b"] {
            assert!(!name(bad));
        }
    }
}
