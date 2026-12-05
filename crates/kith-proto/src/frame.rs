//! Control message framing: a u16 big-endian length, then that many bytes
//! of JSON.

use std::io;

use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Largest JSON body a frame may carry. Control messages are tiny; the
/// limit keeps a misbehaving peer from making us buffer much.
pub const MAX_FRAME_LEN: usize = 16 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum FrameError {
    #[error("frame of {0} bytes exceeds the {MAX_FRAME_LEN} byte limit")]
    TooLarge(usize),
    #[error("malformed frame: {0}")]
    Json(#[from] serde_json::Error),
    /// Valid JSON, but not an object (serde would otherwise accept e.g. an
    /// array for a struct).
    #[error("frame is not a JSON object")]
    NotAnObject,
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// Writes one frame. Does not flush or finish the stream.
pub async fn write_frame<W, T>(writer: &mut W, message: &T) -> Result<(), FrameError>
where
    W: AsyncWrite + Unpin + ?Sized,
    T: Serialize + ?Sized,
{
    let body = serde_json::to_vec(message)?;
    if body.len() > MAX_FRAME_LEN {
        return Err(FrameError::TooLarge(body.len()));
    }
    // One write, so the length and body usually share a packet.
    let mut buf = Vec::with_capacity(2 + body.len());
    buf.extend_from_slice(&(body.len() as u16).to_be_bytes());
    buf.extend_from_slice(&body);
    writer.write_all(&buf).await?;
    Ok(())
}

/// Reads one frame. Reads exactly the frame's bytes, so whatever follows
/// (e.g. raw stream data after a header) is left in the reader.
///
/// A stream that ends before a complete frame gives an
/// [`io::ErrorKind::UnexpectedEof`] error.
pub async fn read_frame<R, T>(reader: &mut R) -> Result<T, FrameError>
where
    R: AsyncRead + Unpin + ?Sized,
    T: DeserializeOwned,
{
    let mut len = [0; 2];
    reader.read_exact(&mut len).await?;
    let len = u16::from_be_bytes(len) as usize;
    if len > MAX_FRAME_LEN {
        return Err(FrameError::TooLarge(len));
    }
    let mut body = vec![0; len];
    reader.read_exact(&mut body).await?;
    let value: serde_json::Value = serde_json::from_slice(&body)?;
    if !value.is_object() {
        return Err(FrameError::NotAnObject);
    }
    Ok(serde_json::from_value(value)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{PairError, PairRequest, PairResponse, StreamHeader, Welcome};

    async fn round_trip<T: Serialize + DeserializeOwned>(message: &T) -> T {
        let mut buf = Vec::new();
        write_frame(&mut buf, message).await.unwrap();
        let mut reader = &buf[..];
        let out = read_frame(&mut reader).await.unwrap();
        assert!(reader.is_empty(), "read exactly one frame");
        out
    }

    #[tokio::test]
    async fn messages_round_trip() {
        let welcome = Welcome {
            version: 7,
            exposes: true,
        };
        assert_eq!(round_trip(&welcome).await, welcome);
        let header = StreamHeader {
            from: Some(iroh::SecretKey::generate().public()),
            ..Default::default()
        };
        assert_eq!(round_trip(&header).await, header);
        let header = StreamHeader {
            exposed: Some("dev".parse().unwrap()),
            ..Default::default()
        };
        assert_eq!(round_trip(&header).await, header);
        assert_eq!(round_trip(&StreamHeader::default()).await.from, None);

        let token = crate::InviteToken::generate();
        assert_eq!(round_trip(&PairRequest { token }).await.token, token);
        for response in [
            PairResponse::Ok,
            PairResponse::Error {
                reason: PairError::UsedUp,
            },
        ] {
            assert_eq!(round_trip(&response).await, response);
        }
    }

    #[tokio::test]
    async fn leaves_trailing_bytes() {
        let mut buf = Vec::new();
        write_frame(&mut buf, &StreamHeader::default())
            .await
            .unwrap();
        buf.extend_from_slice(b"GET / HTTP/1.1");
        let mut reader = &buf[..];
        let _: StreamHeader = read_frame(&mut reader).await.unwrap();
        assert_eq!(reader, b"GET / HTTP/1.1");
    }

    #[tokio::test]
    async fn ignores_unknown_fields() {
        let body = br#"{"version":1,"apps":["notes"]}"#;
        let mut buf = (body.len() as u16).to_be_bytes().to_vec();
        buf.extend_from_slice(body);
        let welcome: Welcome = read_frame(&mut &buf[..]).await.unwrap();
        assert_eq!(welcome.version, 1);
    }

    #[tokio::test]
    async fn size_limit() {
        // Writing: refused before anything is sent.
        let big = serde_json::json!({ "pad": "a".repeat(MAX_FRAME_LEN) });
        let mut buf = Vec::new();
        assert!(matches!(
            write_frame(&mut buf, &big).await,
            Err(FrameError::TooLarge(_))
        ));
        assert!(buf.is_empty());

        // Reading: refused from the length prefix alone.
        let len = (MAX_FRAME_LEN as u16 + 1).to_be_bytes();
        let result: Result<Welcome, _> = read_frame(&mut &len[..]).await;
        assert!(matches!(result, Err(FrameError::TooLarge(n)) if n == MAX_FRAME_LEN + 1));
    }

    #[tokio::test]
    async fn truncated_and_malformed() {
        let result: Result<Welcome, _> = read_frame(&mut &[0u8, 10, b'{'][..]).await;
        assert!(
            matches!(result, Err(FrameError::Io(e)) if e.kind() == io::ErrorKind::UnexpectedEof)
        );
        let result: Result<Welcome, _> = read_frame(&mut &[0u8, 1, b'{'][..]).await;
        assert!(matches!(result, Err(FrameError::Json(_))));
        let result: Result<StreamHeader, _> = read_frame(&mut &[0u8, 2, b'[', b']'][..]).await;
        assert!(matches!(result, Err(FrameError::NotAnObject)));
    }
}
