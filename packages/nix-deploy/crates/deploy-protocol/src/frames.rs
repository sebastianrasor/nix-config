//! Length-prefixed JSON framing for Iroh streams and Unix domain sockets.

use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::{MAX_FRAME_BYTES, ProtocolError};

/// Write a single 4-byte big-endian length-prefixed JSON frame and flush.
///
/// # Errors
/// Returns [`ProtocolError`] if serialization fails, the frame exceeds [`MAX_FRAME_BYTES`],
/// or writing to `writer` fails.
pub async fn write_frame<W, T>(writer: &mut W, value: &T) -> Result<(), ProtocolError>
where
    W: AsyncWrite + Unpin + Send,
    T: Serialize + Sync,
{
    let payload = serde_json::to_vec(value)?;
    if payload.len() > MAX_FRAME_BYTES {
        return Err(ProtocolError::FrameTooLarge {
            len: payload.len(),
            max: MAX_FRAME_BYTES,
        });
    }
    let len = u32::try_from(payload.len()).map_err(|_| ProtocolError::FrameTooLarge {
        len: payload.len(),
        max: MAX_FRAME_BYTES,
    })?;
    writer.write_all(&len.to_be_bytes()).await?;
    writer.write_all(&payload).await?;
    writer.flush().await?;
    Ok(())
}

const INITIAL_FRAME_CAP: usize = 8 * 1024;

/// Read a single 4-byte big-endian length-prefixed JSON frame.
///
/// Returns `Ok(None)` on clean EOF before the length header begins.
///
/// # Cancellation safety
///
/// This function is **not** cancel-safe: it performs multiple sequential reads into local
/// buffers, so dropping the future mid-frame discards already-read bytes and desynchronizes
/// the stream. Only cancel it in `tokio::select!` branches that terminate the stream loop.
///
/// # Errors
/// Returns [`ProtocolError`] on truncated input, oversized frames, invalid JSON, or I/O errors.
pub async fn read_frame<R, T>(reader: &mut R) -> Result<Option<T>, ProtocolError>
where
    R: AsyncRead + Unpin + Send,
    T: DeserializeOwned,
{
    let mut header = [0u8; 4];
    let first = reader.read(&mut header[..1]).await?;
    if first == 0 {
        return Ok(None);
    }
    reader.read_exact(&mut header[1..]).await?;
    let len_u32 = u32::from_be_bytes(header);
    let len = len_u32 as usize;
    if len == 0 || len > MAX_FRAME_BYTES {
        return Err(ProtocolError::FrameTooLarge {
            len,
            max: MAX_FRAME_BYTES,
        });
    }
    let mut buf = Vec::with_capacity(len.min(INITIAL_FRAME_CAP));
    let read = reader
        .take(u64::from(len_u32))
        .read_to_end(&mut buf)
        .await?;
    if read != len {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            format!("truncated frame payload: expected {len} bytes, got {read}"),
        )
        .into());
    }
    Ok(Some(serde_json::from_slice(&buf)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ServerMessage;

    #[tokio::test]
    async fn partial_header_eof_returns_io_error() {
        for partial in [&[0u8][..], &[0, 0][..], &[0, 0, 1][..]] {
            let mut cursor = std::io::Cursor::new(partial);
            let err = read_frame::<_, ServerMessage>(&mut cursor)
                .await
                .expect_err("truncated header must fail");
            assert!(
                matches!(err, ProtocolError::Io(ref io) if io.kind() == std::io::ErrorKind::UnexpectedEof),
                "expected UnexpectedEof for {} bytes, got {err:?}",
                partial.len()
            );
        }
    }

    #[tokio::test]
    async fn truncated_payload_returns_io_error() {
        let mut bytes = 10u32.to_be_bytes().to_vec();
        bytes.extend_from_slice(b"abc");
        let mut cursor = std::io::Cursor::new(bytes);
        let err = read_frame::<_, ServerMessage>(&mut cursor)
            .await
            .expect_err("truncated payload must fail");
        assert!(
            matches!(err, ProtocolError::Io(ref io) if io.kind() == std::io::ErrorKind::UnexpectedEof),
            "expected UnexpectedEof for truncated payload, got {err:?}"
        );
    }
}
