//! One encoding for the HTTP body, WebSocket frame and lossless trace.
use crate::calltrace::FRAME_ITEMS_HOLE;
use serde::Serialize;
use serde_json::{Map, Value};
use tokio_util::bytes::Bytes;

// Keep complete items together: trace blobs are slices of the transport buffers.
// A single large item can exceed the target, but is never split or truncated.
const CHUNK_TARGET: usize = 64 * 1024;

pub(crate) struct RequestBody {
    pub(crate) frame: Value,
    pub(crate) key: String,
    pub(crate) items: Vec<Bytes>,
    chunks: Vec<Bytes>,
}

impl RequestBody {
    pub(crate) fn new(
        mut frame: Value,
        key: &str,
        items: impl IntoIterator<Item = impl Serialize>,
    ) -> Self {
        frame[key] = Value::String(FRAME_ITEMS_HOLE.into());
        let mut body = Self {
            frame,
            key: key.to_owned(),
            items: Vec::new(),
            chunks: vec![Bytes::new()],
        };
        let mut buf = Vec::new();
        let mut spans = Vec::new();
        for (i, item) in items.into_iter().enumerate() {
            if i != 0 {
                buf.push(b',');
            }
            let start = buf.len();
            serde_json::to_writer(&mut buf, &item).expect("JSON item into memory");
            spans.push(start..buf.len());
            if buf.len() >= CHUNK_TARGET {
                body.push_chunk(std::mem::take(&mut buf), &mut spans);
            }
        }
        if !buf.is_empty() {
            body.push_chunk(buf, &mut spans);
        }
        body.chunks.push(Bytes::new());
        body.reframe(|_| {});
        body
    }

    fn push_chunk(&mut self, buf: Vec<u8>, spans: &mut Vec<std::ops::Range<usize>>) {
        let chunk = Bytes::from(buf.into_boxed_slice());
        self.items.extend(spans.drain(..).map(|s| chunk.slice(s)));
        self.chunks.push(chunk);
    }

    // Only the envelope changes on a WS -> SSE or stream_options fallback. Encode
    // keys in serde_json's map order, never search for a marker inside user text.
    pub(crate) fn reframe(&mut self, change: impl FnOnce(&mut Map<String, Value>)) {
        let frame = self.frame.as_object_mut().expect("request object");
        change(frame);
        let mut buf = vec![b'{'];
        for (i, (key, value)) in frame.iter().enumerate() {
            if i != 0 {
                buf.push(b',');
            }
            serde_json::to_writer(&mut buf, key).expect("JSON key into memory");
            buf.push(b':');
            if key == &self.key {
                buf.push(b'[');
                self.chunks[0] = Bytes::from(std::mem::take(&mut buf));
                buf.push(b']');
            } else {
                serde_json::to_writer(&mut buf, value).expect("JSON value into memory");
            }
        }
        buf.push(b'}');
        *self.chunks.last_mut().unwrap() = Bytes::from(buf);
    }

    pub(crate) fn chunks(&self) -> &[Bytes] {
        &self.chunks
    }

    pub(crate) fn len(&self) -> usize {
        self.chunks.iter().map(Bytes::len).sum()
    }

    // WebSocket text frames and signed requests require contiguous bytes.
    pub(crate) fn contiguous(&self) -> Vec<u8> {
        self.chunks.concat()
    }

    pub(crate) fn http(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        let len = self.len();
        if len < CHUNK_TARGET {
            return req.body(self.contiguous());
        }
        let chunks = self.chunks.clone().into_iter().map(Ok::<_, std::io::Error>);
        req.header(reqwest::header::CONTENT_LENGTH, len)
            .body(reqwest::Body::wrap_stream(futures_util::stream::iter(
                chunks,
            )))
    }
}
