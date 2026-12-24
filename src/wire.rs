//! Newline-delimited commands and length-prefixed JSON responses.
use anyhow::{Result, ensure};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Largest request body that may follow a command line.
pub const BODY: usize = 64 * 1024;

pub async fn command(input: &mut (impl AsyncBufRead + Unpin), line: &mut Vec<u8>) -> Result<bool> {
    line.clear();
    let n = input.take(97).read_until(b'\n', line).await?;
    if n == 0 {
        return Ok(false);
    }
    ensure!(line.pop() == Some(b'\n'), "Truncated or oversized request");
    Ok(true)
}

pub async fn reply(
    output: &mut (impl AsyncWrite + Unpin),
    data: &serde_json::Value,
    limit: usize,
) -> Result<()> {
    let mut frame = Vec::with_capacity(256);
    frame.extend_from_slice(&[0; 4]);
    serde_json::to_writer(&mut frame, data)?;
    let size = frame.len() - 4;
    ensure!(size <= limit, "Response too large");
    frame[..4].copy_from_slice(&u32::try_from(size)?.to_le_bytes());
    output.write_all(&frame).await?;
    output.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn buffered_requests() {
        let mut data = &b"tasks\nnative\n"[..];
        let mut line = vec![];
        for expected in ["tasks", "native"] {
            assert!(command(&mut data, &mut line).await.unwrap());
            assert_eq!(line, expected.as_bytes());
        }
        assert!(!command(&mut data, &mut line).await.unwrap());
        assert!(command(&mut &b"shutdown"[..], &mut line).await.is_err());
        for len in [96, 97, 10000] {
            let data = format!("{}\n", "a".repeat(len));
            assert_eq!(
                command(&mut data.as_bytes(), &mut line).await.is_ok(),
                len == 96
            );
            assert!(line.len() <= 96);
        }
    }
    #[tokio::test]
    async fn frame_size() {
        let mut data = vec![];
        let json = serde_json::json!({"ok":true});
        assert!(reply(&mut data, &json, 3).await.is_err());
        assert!(data.is_empty());
        reply(&mut data, &json, 100).await.unwrap();
        assert_eq!(
            u32::from_le_bytes(data[..4].try_into().unwrap()) as usize,
            data.len() - 4
        );
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&data[4..]).unwrap(),
            json
        );
    }
}
