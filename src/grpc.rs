use anyhow::{Result, ensure};
use http_body_util::{BodyExt, Full, Limited};
use hyper::{Request, body::Bytes, client::conn::http2};
use hyper_util::rt::{TokioExecutor, TokioIo};
use prost::Message;
// Wire-compatible subset of containerd.services.tasks.v1.ListTasksResponse
// and containerd.v1.types.Process. Omitted fields are skipped by prost.
#[derive(Message)]
pub struct Tasks {
    #[prost(message, repeated, tag = "1")]
    pub tasks: Vec<Task>,
}
#[derive(Message)]
pub struct Task {
    #[prost(string, tag = "2")]
    pub id: String,
    #[prost(uint32, tag = "3")]
    pub pid: u32,
    #[prost(int32, tag = "4")]
    pub state: i32,
}
fn decode(data: &[u8]) -> Result<Tasks> {
    ensure!(data.len() >= 5 && data[0] == 0, "Invalid gRPC frame");
    ensure!(
        u32::from_be_bytes(data[1..5].try_into()?) as usize == data.len() - 5,
        "Invalid gRPC message length"
    );
    Ok(Tasks::decode(&data[5..])?)
}
#[cfg(unix)]
#[derive(Debug)]
pub struct NotFound;
#[cfg(unix)]
impl std::fmt::Display for NotFound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("containerd resource not found")
    }
}
#[cfg(unix)]
impl std::error::Error for NotFound {}

#[derive(Clone)]
pub struct Grpc(http2::SendRequest<Full<Bytes>>);
impl Grpc {
    pub async fn connect<
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    >(
        s: S,
    ) -> Result<Self> {
        let (tx, conn) = http2::handshake(TokioExecutor::new(), TokioIo::new(s)).await?;
        tokio::spawn(async move {
            let _ = conn.await;
        });
        Ok(Self(tx))
    }
    #[cfg(unix)]
    pub async fn subscribe(&mut self, revision: &std::sync::atomic::AtomicU64) -> Result<()> {
        let req = Request::post("http://localhost/containerd.services.events.v1.Events/Subscribe")
            .header("content-type", "application/grpc")
            .header("te", "trailers")
            .body(Full::new(Bytes::from_static(&[0; 5])))?;
        let mut res = self.0.send_request(req).await?;
        ensure!(res.status().is_success(), "Events unavailable");
        while let Some(frame) = res.body_mut().frame().await {
            if frame?.is_data() {
                revision.fetch_add(1, std::sync::atomic::Ordering::Release);
            }
        }
        Ok(())
    }
    #[cfg(unix)]
    pub async fn pause_dev(&mut self, key: &str, paused: bool) -> Result<()> {
        #[derive(Message)]
        struct Target {
            #[prost(string, tag = "1")]
            container_id: String,
        }
        ensure!(
            key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit()),
            "Invalid task ID"
        );
        let msg = Target {
            container_id: key.into(),
        }
        .encode_to_vec();
        let mut frame = vec![0u8];
        frame.extend_from_slice(&(msg.len() as u32).to_be_bytes());
        frame.extend_from_slice(&msg);
        let method = if paused { "Pause" } else { "Resume" };
        let req = Request::post(format!(
            "http://localhost/containerd.services.tasks.v1.Tasks/{method}"
        ))
        .header("content-type", "application/grpc")
        .header("te", "trailers")
        .header("containerd-namespace", "hatch")
        .body(Full::new(Bytes::from(frame)))?;
        let response = self.unary(req).await?;
        ensure!(response.as_ref() == [0; 5], "Expected empty gRPC response");
        Ok(())
    }
    #[cfg(unix)]
    pub async fn hatch(&mut self, method: &str, payload: &impl Message) -> Result<Bytes> {
        let mut data = vec![0];
        data.extend_from_slice(&(payload.encoded_len() as u32).to_be_bytes());
        payload.encode(&mut data)?;
        let req = Request::post(format!("http://localhost/containerd.services.{method}"))
            .header("content-type", "application/grpc")
            .header("te", "trailers")
            .header("containerd-namespace", "hatch")
            .body(Full::new(Bytes::from(data)))?;
        let bytes = self.unary(req).await?;
        ensure!(
            bytes.len() >= 5
                && bytes[0] == 0
                && u32::from_be_bytes(bytes[1..5].try_into()?) as usize == bytes.len() - 5,
            "Invalid RPC response"
        );
        Ok(bytes.slice(5..))
    }
    pub async fn list(&mut self, ns: &str) -> Result<Tasks> {
        let req = Request::post("http://localhost/containerd.services.tasks.v1.Tasks/List")
            .header("content-type", "application/grpc")
            .header("te", "trailers")
            .header("containerd-namespace", ns)
            .body(Full::new(Bytes::from_static(&[0; 5])))?;
        decode(&self.unary(req).await?)
    }
    /// Stream raw event envelopes of one namespace. Messages can span HTTP/2 frames.
    #[cfg(unix)]
    pub async fn envelopes(&mut self, ns: &str, mut seen: impl FnMut(&[u8])) -> Result<()> {
        #[derive(Message)]
        struct Filters {
            #[prost(string, repeated, tag = "1")]
            filters: Vec<String>,
        }
        let msg = Filters {
            filters: vec![format!("namespace=={ns}")],
        }
        .encode_to_vec();
        let mut data = vec![0u8];
        data.extend_from_slice(&(msg.len() as u32).to_be_bytes());
        data.extend_from_slice(&msg);
        let req = Request::post("http://localhost/containerd.services.events.v1.Events/Subscribe")
            .header("content-type", "application/grpc")
            .header("te", "trailers")
            .body(Full::new(Bytes::from(data)))?;
        let mut res = self.0.send_request(req).await?;
        ensure!(res.status().is_success(), "Events unavailable");
        let mut pending: Vec<u8> = Vec::new();
        while let Some(frame) = res.body_mut().frame().await {
            let Ok(chunk) = frame?.into_data() else {
                continue;
            };
            pending.extend_from_slice(&chunk);
            while pending.len() >= 5 {
                let size = u32::from_be_bytes(pending[1..5].try_into()?) as usize;
                ensure!(pending[0] == 0 && size <= 1 << 20, "Invalid event frame");
                if pending.len() < size + 5 {
                    break;
                }
                seen(&pending[5..size + 5]);
                pending.drain(..size + 5);
            }
        }
        Ok(())
    }
    async fn unary(&mut self, req: Request<Full<Bytes>>) -> Result<Bytes> {
        let res = self.0.send_request(req).await?;
        ensure!(
            res.status().is_success(),
            "containerd HTTP {}",
            res.status()
        );
        let (head, body) = res.into_parts();
        let collected = Limited::new(body, 8 * 1024 * 1024)
            .collect()
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        let meta = collected.trailers().unwrap_or(&head.headers);
        #[cfg(unix)]
        if meta.get("grpc-status").is_some_and(|v| v == "5") {
            return Err(NotFound.into());
        }
        ensure!(
            meta.get("grpc-status").is_some_and(|v| v == "0"),
            "containerd: {:?}",
            meta.get("grpc-message")
        );
        Ok(collected.to_bytes())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn frames() {
        assert!(decode(&[0; 5]).unwrap().tasks.is_empty());
        for bad in [&[0u8; 4][..], &[1, 0, 0, 0, 0], &[0, 0, 0, 0, 1]] {
            assert!(decode(bad).is_err());
        }
        let row = &decode(&[0, 0, 0, 0, 9, 10, 7, 18, 1, 97, 24, 42, 32, 2])
            .unwrap()
            .tasks[0];
        assert_eq!((&*row.id, row.pid, row.state), ("a", 42, 2));
    }
}
