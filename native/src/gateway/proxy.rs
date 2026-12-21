//! Loopback reverse proxy. Targets come only from the route table. A request is
//! written to at most one upstream connection and is never sent again.
use super::{
    Gateway,
    names::{self, SELF},
    policy::Lease,
};
use anyhow::{Context, Result};
use http_body_util::{Empty, Full};
use hyper::{
    HeaderMap, Method, Request, Response, StatusCode, Uri, Version,
    body::{Body, Bytes, Frame, Incoming, SizeHint},
    header::{self, HeaderName, HeaderValue},
    service::service_fn,
};
use hyper_util::rt::{TokioIo, TokioTimer};
use serde_json::json;
use std::{
    net::{IpAddr, SocketAddr},
    pin::Pin,
    sync::Arc,
    task::{Context as Cx, Poll},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::{TcpListener, TcpStream},
    sync::Semaphore,
};

const CONNECTIONS: usize = 1024;
#[derive(Clone, Copy)]
pub struct Origin {
    pub tls: bool,
    pub port: u16,
}
/// The lease ends with the last byte or when the client disconnects.
pub enum Payload {
    Text(Full<Bytes>),
    Stream(Incoming, #[allow(dead_code)] Lease),
}
impl Body for Payload {
    type Data = Bytes;
    type Error = hyper::Error;
    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Cx<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, hyper::Error>>> {
        match self.get_mut() {
            Payload::Text(b) => Pin::new(b).poll_frame(cx).map_err(|e| match e {}),
            Payload::Stream(b, _) => Pin::new(b).poll_frame(cx),
        }
    }
    fn is_end_stream(&self) -> bool {
        match self {
            Payload::Text(b) => b.is_end_stream(),
            Payload::Stream(b, _) => b.is_end_stream(),
        }
    }
    fn size_hint(&self) -> SizeHint {
        match self {
            Payload::Text(b) => b.size_hint(),
            Payload::Stream(b, _) => b.size_hint(),
        }
    }
}

pub async fn listen(gateway: Arc<Gateway>, listener: TcpListener, origin: Origin) {
    let slots = Arc::new(Semaphore::new(CONNECTIONS));
    loop {
        // Waiting for a slot leaves further clients in the accept queue.
        let permit = slots.clone().acquire_owned().await.expect("open semaphore");
        let (stream, peer) = match listener.accept().await {
            Ok(v) => v,
            Err(_) => {
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
        };
        let gateway = gateway.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let _ = stream.set_nodelay(true);
            if origin.tls {
                let Some(acceptor) = gateway.acceptor() else {
                    return;
                };
                let hello = tokio::time::timeout(Duration::from_secs(10), acceptor.accept(stream));
                if let Ok(Ok(stream)) = hello.await {
                    serve(gateway, stream, peer.ip(), origin).await;
                }
            } else {
                serve(gateway, stream, peer.ip(), origin).await;
            }
        });
    }
}
async fn serve<S>(gateway: Arc<Gateway>, stream: S, peer: IpAddr, origin: Origin)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let service = service_fn(move |req| {
        let gateway = gateway.clone();
        async move { Ok::<_, std::convert::Infallible>(handle(&gateway, req, peer, origin).await) }
    });
    let _ = hyper::server::conn::http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(Duration::from_secs(60))
        .serve_connection(TokioIo::new(stream), service)
        .with_upgrades()
        .await;
}
fn reply(status: StatusCode, code: &str, text: &str, retry: Option<u64>) -> Response<Payload> {
    let body = json!({"error":code,"message":text,"source":"hatch"});
    let mut res = Response::new(Payload::Text(Full::new(Bytes::from(format!("{body}\n")))));
    *res.status_mut() = status;
    let headers = res.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if let Some(seconds) = retry {
        headers.insert(header::RETRY_AFTER, seconds.into());
    }
    res
}
/// Exactly one valid Host header. An absolute request target must agree with it.
fn host<'a>(headers: &'a HeaderMap, uri: &Uri, origin: Origin) -> Option<&'a str> {
    let mut all = headers.get_all(header::HOST).iter();
    let (value, None) = (all.next()?, all.next()) else {
        return None;
    };
    if uri
        .authority()
        .is_some_and(|a| a.as_str().as_bytes() != value.as_bytes())
    {
        return None;
    }
    names::parse_host(
        value.as_bytes(),
        origin.port,
        if origin.tls { 443 } else { 80 },
    )
}
const HOP: [&str; 8] = [
    "connection",
    "proxy-connection",
    "keep-alive",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "proxy-authorization",
];
fn strip(headers: &mut HeaderMap) {
    let listed = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .filter_map(|v| v.trim().parse::<HeaderName>().ok())
        // A client must not remove headers the proxy relies on.
        .filter(|n| n != header::HOST && n != header::CONTENT_LENGTH)
        .collect::<Vec<_>>();
    for name in listed {
        headers.remove(name);
    }
    for name in HOP {
        headers.remove(name);
    }
}
/// Replace everything the client claims about its origin.
fn forwarded(headers: &mut HeaderMap, host: &str, peer: IpAddr, origin: Origin) -> Result<()> {
    let claimed = headers
        .keys()
        .filter(|k| {
            k.as_str() == "forwarded"
                || k.as_str() == "x-real-ip"
                || k.as_str().starts_with("x-forwarded-")
        })
        .cloned()
        .collect::<Vec<_>>();
    for name in claimed {
        headers.remove(name);
    }
    let proto = if origin.tls { "https" } else { "http" };
    let node = match peer {
        IpAddr::V4(ip) => ip.to_string(),
        IpAddr::V6(ip) => format!("\"[{ip}]\""),
    };
    let authority = headers
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .unwrap_or(host)
        .to_owned();
    for (name, value) in [
        ("x-forwarded-for", peer.to_string()),
        ("x-forwarded-host", authority.clone()),
        ("x-forwarded-proto", proto.into()),
        ("x-forwarded-port", origin.port.to_string()),
        (
            "forwarded",
            format!("for={node};host=\"{authority}\";proto={proto}"),
        ),
    ] {
        headers.insert(HeaderName::from_static(name), value.parse()?);
    }
    Ok(())
}
/// Retry only while no connection exists, so no request byte was sent.
async fn connect(addr: SocketAddr, limit: Duration) -> std::io::Result<TcpStream> {
    let begin = Instant::now();
    loop {
        let attempt = tokio::time::timeout(limit, TcpStream::connect(addr)).await;
        match attempt {
            Ok(Ok(s)) => {
                let _ = s.set_nodelay(true);
                return Ok(s);
            }
            Ok(Err(e)) if begin.elapsed() >= limit => return Err(e),
            Err(e) => return Err(e.into()),
            Ok(Err(_)) => tokio::time::sleep(Duration::from_millis(50)).await,
        }
    }
}
async fn handle(
    gateway: &Arc<Gateway>,
    req: Request<Incoming>,
    peer: IpAddr,
    origin: Origin,
) -> Response<Payload> {
    if req.method() == Method::CONNECT {
        return reply(
            StatusCode::METHOD_NOT_ALLOWED,
            "connect_refused",
            "Hatch is not a forward proxy.",
            None,
        );
    }
    let Some(name) = host(req.headers(), req.uri(), origin).map(str::to_owned) else {
        return reply(
            StatusCode::BAD_REQUEST,
            "invalid_host",
            "The Host header is not a local Hatch domain with this port.",
            None,
        );
    };
    if name == SELF {
        let mut res = reply(StatusCode::OK, "", "", None);
        *res.body_mut() = Payload::Text(Full::new(Bytes::from(format!(
            "{}\n",
            json!({"service":"hatch-gateway","version":1,"instance":gateway.instance})
        ))));
        return res;
    }
    let Some(target) = gateway.table().hosts.get(&name).cloned() else {
        return reply(
            StatusCode::NOT_FOUND,
            "unknown_host",
            "No service is configured for this domain. Run hatch domains list.",
            None,
        );
    };
    let lease = match gateway
        .engine
        .acquire(&target.project, &target.service)
        .await
    {
        Ok(v) => v,
        Err(e) => {
            return reply(
                StatusCode::SERVICE_UNAVAILABLE,
                e.code(),
                &e.to_string(),
                e.retry(),
            );
        }
    };
    let addr = match gateway
        .native
        .address(&target.project, &target.service, target.port)
        .await
    {
        Ok(v) => v,
        Err(e) => {
            return reply(
                StatusCode::SERVICE_UNAVAILABLE,
                "service_unavailable",
                &format!("{e:#}."),
                Some(5),
            );
        }
    };
    let stream = match connect(addr, Duration::from_secs(3)).await {
        Ok(v) => v,
        Err(e) => {
            return reply(
                StatusCode::BAD_GATEWAY,
                "connect_failed",
                &format!(
                    "Service {} does not accept connections on port {}: {e}.",
                    target.service, target.port
                ),
                Some(2),
            );
        }
    };
    match forward(req, stream, &name, peer, origin, lease).await {
        Ok(v) => v,
        Err(e) => {
            eprintln!("proxy {name}: {e:#}");
            reply(
                StatusCode::BAD_GATEWAY,
                "upstream_failed",
                "The service closed the connection without a valid response. Hatch did not repeat the request.",
                None,
            )
        }
    }
}
async fn forward(
    mut req: Request<Incoming>,
    stream: TcpStream,
    host: &str,
    peer: IpAddr,
    origin: Origin,
    lease: Lease,
) -> Result<Response<Payload>> {
    // HTTP/2 over cleartext would bypass the checks for each request.
    let upgrade = req
        .headers()
        .get(header::UPGRADE)
        .filter(|v| !v.as_bytes().eq_ignore_ascii_case(b"h2c") && req.version() == Version::HTTP_11)
        .cloned();
    let client = upgrade.is_some().then(|| hyper::upgrade::on(&mut req));
    let path = req.uri().path_and_query().map_or("/", |p| p.as_str());
    *req.uri_mut() = path.parse().context("Invalid path")?;
    *req.version_mut() = Version::HTTP_11;
    strip(req.headers_mut());
    forwarded(req.headers_mut(), host, peer, origin)?;
    if let Some(value) = upgrade {
        req.headers_mut().insert(header::UPGRADE, value);
        req.headers_mut()
            .insert(header::CONNECTION, HeaderValue::from_static("upgrade"));
    }
    let (mut tx, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await?;
    tokio::spawn(async move {
        let _ = conn.with_upgrades().await;
    });
    let mut res = tx.send_request(req).await?;
    if res.status() == StatusCode::SWITCHING_PROTOCOLS {
        let client = client.context("Unrequested protocol upgrade")?;
        let server = hyper::upgrade::on(&mut res);
        tokio::spawn(async move {
            let _lease = lease;
            if let (Ok(a), Ok(b)) = tokio::join!(client, server) {
                let _ =
                    tokio::io::copy_bidirectional(&mut TokioIo::new(a), &mut TokioIo::new(b)).await;
            }
        });
        let (parts, _) = res.into_parts();
        return Ok(Response::from_parts(parts, Payload::Text(Full::default())));
    }
    strip(res.headers_mut());
    let (parts, body) = res.into_parts();
    Ok(Response::from_parts(parts, Payload::Stream(body, lease)))
}
/// Status of a plain GET, used by configured health checks.
pub async fn probe(stream: TcpStream, path: &str) -> Result<u16> {
    let (mut tx, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await?;
    let job = tokio::spawn(conn);
    let req = Request::get(path)
        .header(header::HOST, "localhost")
        .header(header::USER_AGENT, "hatch-health")
        .body(Empty::<Bytes>::new())?;
    let status = tx.send_request(req).await?.status().as_u16();
    job.abort();
    Ok(status)
}

#[cfg(test)]
mod tests {
    use super::*;
    const HTTP: Origin = Origin {
        tls: false,
        port: 7080,
    };
    #[test]
    fn one_matching_host() {
        let mut h = HeaderMap::new();
        let uri = Uri::from_static("/");
        assert!(host(&h, &uri, HTTP).is_none());
        h.insert(header::HOST, "a.b.localhost:7080".parse().unwrap());
        assert_eq!(host(&h, &uri, HTTP), Some("a.b.localhost"));
        let other = Uri::from_static("http://evil.localhost:7080/");
        assert!(host(&h, &other, HTTP).is_none());
        assert!(host(&h, &Uri::from_static("http://a.b.localhost:7080/x"), HTTP).is_some());
        h.append(header::HOST, "a.b.localhost:7080".parse().unwrap());
        assert!(host(&h, &uri, HTTP).is_none());
    }
    #[test]
    fn replace_untrusted_headers() {
        let mut h = HeaderMap::new();
        for (k, v) in [
            ("host", "a.b.localhost:7080"),
            ("connection", "keep-alive, x-secret, host"),
            ("x-secret", "1"),
            ("transfer-encoding", "chunked"),
            ("x-forwarded-for", "8.8.8.8"),
            ("x-forwarded-user", "admin"),
            ("forwarded", "for=8.8.8.8"),
            ("x-real-ip", "8.8.8.8"),
            ("cookie", "a=b"),
        ] {
            h.insert(HeaderName::from_static(k), v.parse().unwrap());
        }
        strip(&mut h);
        forwarded(&mut h, "a.b.localhost", "::1".parse().unwrap(), HTTP).unwrap();
        assert!(!h.contains_key("x-secret") && !h.contains_key("connection"));
        assert!(!h.contains_key("x-forwarded-user") && !h.contains_key("x-real-ip"));
        assert!(!h.contains_key("transfer-encoding"));
        assert_eq!(h["x-forwarded-for"], "::1");
        assert_eq!(
            h["forwarded"],
            "for=\"[::1]\";host=\"a.b.localhost:7080\";proto=http"
        );
        assert_eq!(h["host"], "a.b.localhost:7080");
        assert_eq!(h["cookie"], "a=b");
    }
}
