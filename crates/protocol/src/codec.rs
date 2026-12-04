use serde::{Serialize, de::DeserializeOwned};
use thiserror::Error;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const CLIENT_MAGIC: &[u8; 4] = b"PNO1";
pub const MAX_FRAME_BYTES: usize = 32 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum ProtocolError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("encode error: {0}")]
    Encode(#[from] rmp_serde::encode::Error),
    #[error("decode error: {0}")]
    Decode(#[from] rmp_serde::decode::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("frame too large: {0} bytes")]
    FrameTooLarge(usize),
    #[error("connection closed")]
    Closed,
}

pub async fn write_frame<W, T>(writer: &mut W, msg: &T) -> Result<(), ProtocolError>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let payload = rmp_serde::to_vec_named(msg)?;
    if payload.len() > MAX_FRAME_BYTES {
        return Err(ProtocolError::FrameTooLarge(payload.len()));
    }
    let len = (payload.len() as u32).to_be_bytes();
    writer.write_all(&len).await?;
    writer.write_all(&payload).await?;
    writer.flush().await?;
    Ok(())
}

pub async fn read_frame<R, T>(reader: &mut R) -> Result<T, ProtocolError>
where
    R: AsyncRead + Unpin,
    T: DeserializeOwned,
{
    let mut len_buf = [0u8; 4];
    match reader.read_exact(&mut len_buf).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
            return Err(ProtocolError::Closed);
        }
        Err(e) => return Err(ProtocolError::Io(e)),
    }
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > MAX_FRAME_BYTES {
        return Err(ProtocolError::FrameTooLarge(len));
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).await?;
    let msg = rmp_serde::from_slice(&buf)?;
    Ok(msg)
}

pub async fn write_json_line<W, T>(writer: &mut W, msg: &T) -> Result<(), ProtocolError>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let mut line = serde_json::to_vec(msg)?;
    line.push(b'\n');
    writer.write_all(&line).await?;
    writer.flush().await?;
    Ok(())
}

pub async fn read_json_line<R, T>(reader: &mut R) -> Result<T, ProtocolError>
where
    R: AsyncBufRead + Unpin,
    T: DeserializeOwned,
{
    let mut raw = Vec::new();
    let mut limited = reader.take((MAX_FRAME_BYTES + 1) as u64);
    let n = limited.read_until(b'\n', &mut raw).await?;
    if n == 0 {
        return Err(ProtocolError::Closed);
    }
    if raw.len() > MAX_FRAME_BYTES {
        return Err(ProtocolError::FrameTooLarge(raw.len()));
    }
    let line = std::str::from_utf8(&raw)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let msg = serde_json::from_str(line.trim())?;
    Ok(msg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{ClientMessage, JsonRpcRequest, Size};
    use tokio::io::BufReader;

    #[tokio::test]
    async fn frame_roundtrip() {
        let (mut a, mut b) = tokio::io::duplex(4096);
        let msg = ClientMessage::Attach {
            session: Some("work".into()),
            create_if_missing: true,
            size: Size { cols: 120, rows: 40 },
            cwd: Some("/tmp".into()),
        };
        write_frame(&mut a, &msg).await.unwrap();
        let decoded: ClientMessage = read_frame(&mut b).await.unwrap();
        assert_eq!(msg, decoded);
    }

    #[tokio::test]
    async fn json_line_roundtrip_and_eof() {
        let (mut a, b) = tokio::io::duplex(4096);
        let req = JsonRpcRequest {
            id: Some(serde_json::json!(1)),
            method: "server.ping".into(),
            params: serde_json::json!({}),
        };
        write_json_line(&mut a, &req).await.unwrap();
        drop(a);

        let mut reader = BufReader::new(b);
        let decoded: JsonRpcRequest = read_json_line(&mut reader).await.unwrap();
        assert_eq!(decoded.method, "server.ping");

        let eof = read_json_line::<_, JsonRpcRequest>(&mut reader).await;
        assert!(matches!(eof, Err(ProtocolError::Closed)));
    }

    #[tokio::test]
    async fn json_line_rejects_oversized_payload() {
        let mut reader = BufReader::new(tokio::io::repeat(b'x'));
        let err = read_json_line::<_, JsonRpcRequest>(&mut reader).await;
        assert!(matches!(err, Err(ProtocolError::FrameTooLarge(_))));
    }
}
