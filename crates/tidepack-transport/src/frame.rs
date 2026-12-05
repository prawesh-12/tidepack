//! Frames on a byte stream: `header_len u32 LE | header (JSON object) |
//! body_len u64 LE | body`. The header is a [`Request`] or [`Reply`] with a
//! request id `rid` beside its fields. Limits are checked before anything
//! is allocated, and a body is read as it arrives, never allocated up
//! front from a length the peer sent.

use std::io::{self, Read, Write};

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// The largest header.
pub const MAX_HEADER: u32 = 1 << 20;
/// The largest body.
pub const MAX_BODY: u64 = 64 << 20;

#[derive(Debug, Error)]
pub enum FrameError {
    #[error(transparent)]
    Io(#[from] io::Error),
    /// The stream ended inside a frame.
    #[error("the stream ended inside a frame")]
    Truncated,
    #[error("a frame's {what} is {len} bytes, over the limit of {limit}")]
    TooLarge {
        what: &'static str,
        len: u64,
        limit: u64,
    },
    #[error("a frame header is not valid: {0}")]
    BadHeader(String),
}

/// One frame, its header still JSON.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub header: Vec<u8>,
    pub body: Vec<u8>,
}

impl Frame {
    /// A frame for `message` with request id `rid`.
    pub fn new(rid: u64, message: &impl Serialize, body: Vec<u8>) -> Result<Self, FrameError> {
        let mut header = serde_json::to_vec(message)
            .map_err(|error| FrameError::BadHeader(error.to_string()))?;
        // `rid` goes last, after the message's own fields (`t` first).
        if header.len() < 2 || header.first() != Some(&b'{') || header.pop() != Some(b'}') {
            return Err(FrameError::BadHeader("not a JSON object".to_owned()));
        }
        if header.len() > 1 {
            header.push(b',');
        }
        header.extend_from_slice(format!(r#""rid":{rid}}}"#).as_bytes());
        check_len("header", header.len() as u64, u64::from(MAX_HEADER))?;
        check_len("body", body.len() as u64, MAX_BODY)?;
        Ok(Self { header, body })
    }

    /// The header as a JSON object, without its `rid`.
    pub fn fields(&self) -> Result<(u64, Map<String, Value>), FrameError> {
        let bad = |what: &str| FrameError::BadHeader(what.to_owned());
        let value: Value = serde_json::from_slice(&self.header)
            .map_err(|error| FrameError::BadHeader(error.to_string()))?;
        let Value::Object(mut fields) = value else {
            return Err(bad("not a JSON object"));
        };
        let rid = fields
            .remove("rid")
            .and_then(|rid| rid.as_u64())
            .ok_or_else(|| bad("no request id"))?;
        Ok((rid, fields))
    }

    /// The request id and the message.
    pub fn message<T: DeserializeOwned>(&self) -> Result<(u64, T), FrameError> {
        let (rid, fields) = self.fields()?;
        let message = serde_json::from_value(Value::Object(fields))
            .map_err(|error| FrameError::BadHeader(error.to_string()))?;
        Ok((rid, message))
    }

    fn prefix(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(4 + self.header.len() + 8);
        bytes.extend_from_slice(&(self.header.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&self.header);
        bytes.extend_from_slice(&(self.body.len() as u64).to_le_bytes());
        bytes
    }
}

fn check_len(what: &'static str, len: u64, limit: u64) -> Result<(), FrameError> {
    if len > limit {
        return Err(FrameError::TooLarge { what, len, limit });
    }
    Ok(())
}

/// Write one frame and flush.
pub fn write_frame(output: &mut impl Write, frame: &Frame) -> Result<(), FrameError> {
    output.write_all(&frame.prefix())?;
    output.write_all(&frame.body)?;
    output.flush()?;
    Ok(())
}

/// Read one frame; `None` if the stream ends cleanly before it starts.
pub fn read_frame(input: &mut impl Read) -> Result<Option<Frame>, FrameError> {
    let mut len = [0u8; 4];
    let mut got = 0;
    while got < len.len() {
        match input.read(&mut len[got..]) {
            Ok(0) if got == 0 => return Ok(None),
            Ok(0) => return Err(FrameError::Truncated),
            Ok(read) => got += read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error.into()),
        }
    }
    let header_len = u32::from_le_bytes(len);
    check_len("header", u64::from(header_len), u64::from(MAX_HEADER))?;
    let header = read_exact_growing(input, u64::from(header_len))?;
    let mut len = [0u8; 8];
    input.read_exact(&mut len).map_err(truncated)?;
    let body_len = u64::from_le_bytes(len);
    check_len("body", body_len, MAX_BODY)?;
    let body = read_exact_growing(input, body_len)?;
    Ok(Some(Frame { header, body }))
}

fn read_exact_growing(input: &mut impl Read, len: u64) -> Result<Vec<u8>, FrameError> {
    let mut bytes = Vec::new();
    (&mut *input).take(len).read_to_end(&mut bytes)?;
    if bytes.len() as u64 != len {
        return Err(FrameError::Truncated);
    }
    Ok(bytes)
}

fn truncated(error: io::Error) -> FrameError {
    if error.kind() == io::ErrorKind::UnexpectedEof {
        FrameError::Truncated
    } else {
        error.into()
    }
}

/// [`write_frame`] for an async stream.
pub async fn write_frame_async(
    output: &mut (impl AsyncWrite + Unpin),
    frame: &Frame,
) -> Result<(), FrameError> {
    output.write_all(&frame.prefix()).await?;
    output.write_all(&frame.body).await?;
    output.flush().await?;
    Ok(())
}

/// [`read_frame`] for an async stream.
pub async fn read_frame_async(
    input: &mut (impl AsyncRead + Unpin),
) -> Result<Option<Frame>, FrameError> {
    let mut len = [0u8; 4];
    let mut got = 0;
    while got < len.len() {
        match input.read(&mut len[got..]).await? {
            0 if got == 0 => return Ok(None),
            0 => return Err(FrameError::Truncated),
            read => got += read,
        }
    }
    let header_len = u32::from_le_bytes(len);
    check_len("header", u64::from(header_len), u64::from(MAX_HEADER))?;
    let header = read_exact_growing_async(input, u64::from(header_len)).await?;
    let mut len = [0u8; 8];
    input.read_exact(&mut len).await.map_err(truncated)?;
    let body_len = u64::from_le_bytes(len);
    check_len("body", body_len, MAX_BODY)?;
    let body = read_exact_growing_async(input, body_len).await?;
    Ok(Some(Frame { header, body }))
}

async fn read_exact_growing_async(
    input: &mut (impl AsyncRead + Unpin),
    len: u64,
) -> Result<Vec<u8>, FrameError> {
    let mut bytes = Vec::new();
    (&mut *input).take(len).read_to_end(&mut bytes).await?;
    if bytes.len() as u64 != len {
        return Err(FrameError::Truncated);
    }
    Ok(bytes)
}
