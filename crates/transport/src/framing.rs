//! Length-prefixed message framing over QUIC streams.

use opensky_protocol::msg::{self, MAX_MSG_LEN};
use serde::{de::DeserializeOwned, Serialize};

#[derive(Debug, thiserror::Error)]
pub enum FramingError {
    #[error("stream write failed: {0}")]
    Write(#[from] quinn::WriteError),
    #[error("stream read failed: {0}")]
    Read(#[from] quinn::ReadExactError),
    #[error(transparent)]
    Msg(#[from] msg::MsgError),
    #[error("peer sent a {0} byte message (limit {MAX_MSG_LEN})")]
    TooLarge(usize),
}

/// Writes one message. Returns once it is queued for transmission.
pub async fn write_msg<T: Serialize>(send: &mut quinn::SendStream, message: &T) -> Result<(), FramingError> {
    let bytes = msg::encode(message)?;
    send.write_all(&bytes).await?;
    Ok(())
}

/// Reads one message. `Ok(None)` means the peer finished the stream cleanly
/// between messages.
pub async fn read_msg<T: DeserializeOwned>(recv: &mut quinn::RecvStream) -> Result<Option<T>, FramingError> {
    let mut len = [0u8; 4];
    match recv.read_exact(&mut len).await {
        Ok(()) => {}
        Err(quinn::ReadExactError::FinishedEarly(0)) => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let len = u32::from_le_bytes(len) as usize;
    if len > MAX_MSG_LEN {
        return Err(FramingError::TooLarge(len));
    }
    let mut body = vec![0u8; len];
    recv.read_exact(&mut body).await?;
    Ok(Some(msg::decode(&body)?))
}
