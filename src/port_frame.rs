//! Shared framing for the Core loopback tunnel. All integers are big-endian.
use std::io;
use tokio::io::{AsyncRead, AsyncReadExt};

pub const OPEN: u32 = u32::MAX - 1;
pub const RESET: u32 = u32::MAX;
pub const MAX_FRAME: usize = 65536;
const CHUNK: usize = 16384;

pub fn frame(id: u32, data: Option<&[u8]>) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(8 + data.map_or(0, <[u8]>::len));
    bytes.extend(id.to_be_bytes());
    bytes.extend(data.map_or(RESET, |b| b.len() as u32).to_be_bytes());
    bytes.extend(data.unwrap_or_default());
    bytes
}

// Read directly into the outgoing allocation. A short HTTP exchange needs
// little space. Full reads promote subsequent packets to bulk transfer size.
pub async fn pump(
    mut input: impl AsyncRead + Unpin,
    id: u32,
    output: &tokio::sync::mpsc::Sender<Vec<u8>>,
) -> io::Result<()> {
    let mut size = 1024;
    loop {
        let mut bytes = Vec::with_capacity(8 + size);
        bytes.extend(id.to_be_bytes());
        bytes.extend([0; 4]);
        let n = (&mut input).take(size as u64).read_buf(&mut bytes).await?;
        bytes[4..8].copy_from_slice(&(n as u32).to_be_bytes());
        output
            .send(bytes)
            .await
            .map_err(|_| io::ErrorKind::BrokenPipe)?;
        if n == 0 {
            return Ok(());
        }
        if n == size {
            size = CHUNK;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn bounded_packets_reassemble_through_backpressure_and_eof() -> io::Result<()> {
        let data: Vec<_> = (0..MAX_FRAME * 3).map(|i| i as u8).collect();
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(1);
        let collect = async {
            let mut result = Vec::new();
            while let Some(packet) = rx.recv().await {
                assert_eq!(&packet[..4], &17u32.to_be_bytes());
                let n = u32::from_be_bytes(packet[4..8].try_into().unwrap()) as usize;
                assert!(n <= CHUNK);
                assert_eq!(packet.len(), n + 8);
                if n == 0 {
                    break;
                }
                result.extend_from_slice(&packet[8..]);
            }
            assert_eq!(result, data);
            Ok(())
        };
        tokio::try_join!(pump(&data[..], 17, &tx), collect)?;
        drop(rx);
        assert_eq!(
            pump(&data[..], 17, &tx).await.unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );
        Ok(())
    }
}
