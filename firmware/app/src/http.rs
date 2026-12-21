//! HTTP transports: `/audio/hello`, `/audio/ingest` and the talk turn over
//! `/rpc`. Thin wrappers around `recorder_core`'s tested protocol code.

use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::time::Duration;

use esp_idf_svc::http::Method;
use esp_idf_svc::http::client::{Configuration, EspHttpConnection};
use esp_idf_svc::sys::{self, EspError};
use recorder_core::talk::{SseParser, TalkBody, TalkEvent, classify_plain, is_event_stream};
use recorder_core::upload::{IngestRequest, IngestTransport, TransportError};

const CHUNK: usize = 4096;
/// Largest non-SSE response body read (hello, plain JSON-RPC errors).
const MAX_PLAIN_BODY: usize = 16 * 1024;

#[derive(Clone)]
pub struct Endpoint {
    base: String,
    auth: String,
}

impl Endpoint {
    pub fn new(server_url: &str, token: &str) -> Self {
        Self {
            base: server_url.trim_end_matches('/').to_string(),
            auth: format!("Bearer {token}"),
        }
    }

    fn connect(&self, timeout: Duration) -> Result<EspHttpConnection, EspError> {
        EspHttpConnection::new(&Configuration {
            timeout: Some(timeout),
            buffer_size: Some(CHUNK),
            buffer_size_tx: Some(2048),
            crt_bundle_attach: Some(sys::esp_crt_bundle_attach),
            ..Default::default()
        })
    }
}

fn transport_error(e: EspError) -> TransportError {
    match e.code() {
        sys::ESP_ERR_HTTP_CONNECT => TransportError::Connect,
        sys::ESP_ERR_HTTP_EAGAIN | sys::ESP_ERR_TIMEOUT => TransportError::Timeout,
        _ => TransportError::Io(e.to_string()),
    }
}

/// Reads the response body into memory, up to `max` bytes.
fn read_body(conn: &mut EspHttpConnection, max: usize) -> Result<Vec<u8>, EspError> {
    let mut body = Vec::new();
    let mut buf = [0u8; 1024];
    loop {
        let n = conn.read(&mut buf)?;
        if n == 0 || body.len() >= max {
            return Ok(body);
        }
        body.extend_from_slice(&buf[..n.min(max - body.len())]);
    }
}

/// `POST /audio/hello`: the API key's id, which `voice/pipeline_run` takes as
/// `device_id`.
pub fn hello(ep: &Endpoint) -> anyhow::Result<String> {
    let mut conn = ep.connect(Duration::from_secs(15))?;
    let url = format!("{}/audio/hello", ep.base);
    conn.initiate_request(
        Method::Post,
        &url,
        &[("Authorization", &ep.auth), ("Content-Length", "0")],
    )?;
    conn.initiate_response()?;
    let status = conn.status();
    let body = read_body(&mut conn, MAX_PLAIN_BODY)?;
    anyhow::ensure!(
        status == 200,
        "hello: HTTP {status}: {}",
        String::from_utf8_lossy(&body).trim()
    );
    let v: serde_json::Value = serde_json::from_slice(&body)?;
    v.get("device_id")
        .and_then(|d| d.as_str())
        .map(str::to_owned)
        .ok_or_else(|| anyhow::anyhow!("hello: no device_id (server too old?)"))
}

pub struct HttpIngest {
    ep: Endpoint,
}

impl HttpIngest {
    pub fn new(ep: Endpoint) -> Self {
        Self { ep }
    }
}

impl IngestTransport for HttpIngest {
    fn post_ingest(&mut self, req: &IngestRequest, wav: &Path) -> Result<u16, TransportError> {
        let io = |e: std::io::Error| TransportError::Io(e.to_string());
        let mut file = File::open(wav).map_err(io)?;
        let len = file.metadata().map_err(io)?.len().to_string();
        let mut conn = self.ep.connect(Duration::from_secs(30)).map_err(transport_error)?;
        let url = format!("{}/audio/ingest?{}", self.ep.base, req.query());
        conn.initiate_request(
            Method::Post,
            &url,
            &[
                ("Authorization", &self.ep.auth),
                ("Content-Type", "audio/wav"),
                ("Content-Length", &len),
            ],
        )
        .map_err(transport_error)?;
        let mut buf = vec![0u8; CHUNK];
        loop {
            let n = file.read(&mut buf).map_err(io)?;
            if n == 0 {
                break;
            }
            conn.write_all(&buf[..n]).map_err(transport_error)?;
        }
        conn.initiate_response().map_err(transport_error)?;
        let status = conn.status();
        // Drain so the connection closes cleanly; the body is informational.
        let _ = read_body(&mut conn, MAX_PLAIN_BODY);
        Ok(status)
    }
}

/// One talk turn: streams `body` to `voice/pipeline_run` and reports every
/// event. Always ends with exactly one `Done` or `Error`: a stream that ends
/// without one, a timeout or any transport failure becomes an `Error`.
pub fn talk(ep: &Endpoint, mut body: TalkBody<'_>, on_event: &mut dyn FnMut(TalkEvent)) {
    if let Err(e) = talk_inner(ep, &mut body, on_event) {
        on_event(TalkEvent::Error {
            code: -1,
            message: format!("talk: {e}"),
        });
    }
}

fn talk_inner(
    ep: &Endpoint,
    body: &mut TalkBody<'_>,
    on_event: &mut dyn FnMut(TalkEvent),
) -> anyhow::Result<()> {
    // Per-read timeout: STT plus the model's first words can take a while.
    let mut conn = ep.connect(Duration::from_secs(60))?;
    let url = format!("{}/rpc", ep.base);
    let len = body.len().to_string();
    conn.initiate_request(
        Method::Post,
        &url,
        &[
            ("Authorization", &ep.auth),
            ("Content-Type", "application/json"),
            ("Accept", "text/event-stream, application/json"),
            ("Content-Length", &len),
        ],
    )?;
    let mut buf = vec![0u8; CHUNK];
    loop {
        let n = body.read(&mut buf)?;
        if n == 0 {
            break;
        }
        conn.write_all(&buf[..n])?;
    }
    conn.initiate_response()?;
    let status = conn.status();
    if !is_event_stream(conn.header("Content-Type")) {
        let body = read_body(&mut conn, MAX_PLAIN_BODY)?;
        on_event(classify_plain(status, &body));
        return Ok(());
    }
    let mut parser = SseParser::new();
    let mut read = [0u8; 1024];
    loop {
        let n = conn.read(&mut read)?;
        if n == 0 {
            anyhow::bail!("reply stream ended early");
        }
        for ev in parser.feed(&read[..n]) {
            let last = matches!(ev, TalkEvent::Done { .. } | TalkEvent::Error { .. });
            on_event(ev);
            if last {
                return Ok(());
            }
        }
    }
}
