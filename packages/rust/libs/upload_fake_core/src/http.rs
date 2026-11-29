use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::{
    Response,
    body::Incoming,
    header::{CACHE_CONTROL, CONTENT_LENGTH, CONTENT_TYPE},
};
use serde_json::Value;
use std::io;

pub type Reply = io::Result<Response<Full<Bytes>>>;

pub fn respond(
    status: u16,
    content_type: &'static str,
    bytes: impl Into<Bytes>,
) -> Response<Full<Bytes>> {
    let bytes = bytes.into();
    Response::builder()
        .status(status)
        .header(CACHE_CONTROL, "no-store")
        .header(CONTENT_TYPE, content_type)
        .header(CONTENT_LENGTH, bytes.len())
        .body(Full::new(bytes))
        .expect("valid fake response")
}

pub fn json_reply(status: u16, value: Value) -> Reply {
    Ok(respond(status, "application/json", value.to_string()))
}

pub fn empty(status: u16) -> Reply {
    Ok(respond(status, "application/json", Bytes::new()))
}

pub fn bad(status: u16, name: &str) -> Reply {
    json_reply(status, crate::state::error(name))
}

pub fn busy() -> Reply {
    let mut reply = empty(429)?;
    reply
        .headers_mut()
        .insert("Retry-After", hyper::header::HeaderValue::from_static("1"));
    Ok(reply)
}

pub fn disconnect() -> Reply {
    Err(io::Error::other("synthetic connection interruption"))
}

pub struct Body {
    source: Incoming,
    chunk: Bytes,
    pub declared: Option<usize>,
    pub read: usize,
}

impl Body {
    pub fn new(source: Incoming, declared: Option<usize>) -> Self {
        Self {
            source,
            chunk: Bytes::new(),
            declared,
            read: 0,
        }
    }

    async fn fill(&mut self) -> io::Result<()> {
        while self.chunk.is_empty() {
            let Some(frame) = self.source.frame().await else {
                return Ok(());
            };
            let frame = frame.map_err(io::Error::other)?;
            if let Ok(bytes) = frame.into_data() {
                self.chunk = bytes;
            }
        }
        Ok(())
    }

    pub async fn next(&mut self, max: usize) -> io::Result<Bytes> {
        self.fill().await?;
        let count = max.min(self.chunk.len());
        self.read += count;
        Ok(self.chunk.split_to(count))
    }

    pub async fn exact(&mut self, len: usize) -> io::Result<Vec<u8>> {
        let mut bytes = Vec::with_capacity(len);
        while bytes.len() < len {
            let part = self.next(len - bytes.len()).await?;
            if part.is_empty() {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            bytes.extend(&part);
        }
        Ok(bytes)
    }

    pub async fn all(&mut self, cap: usize) -> io::Result<Vec<u8>> {
        let mut data = Vec::new();
        while data.len() <= cap {
            let chunk = self.next(cap - data.len() + 1).await?;
            if chunk.is_empty() {
                break;
            }
            data.extend(&chunk);
        }
        Ok(data)
    }
}
