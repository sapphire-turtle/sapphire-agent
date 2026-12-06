//! Talk protocol: the `voice/pipeline_run` JSON-RPC request (streamed, audio
//! base64-encoded in place) and parsing of the SSE / plain replies.

use std::io::Read;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::Value;

/// Streamed JSON-RPC body; `len()` is exact, `Read` yields prefix + base64(pcm) + suffix.
pub struct TalkBody<'a> {
    prefix: String,
    pcm: &'a [i16],
    suffix: String,
    pos: u64,
}

impl<'a> TalkBody<'a> {
    pub fn new(device_id: &str, device_name: &str, language: Option<&str>, pcm: &'a [i16]) -> Self {
        let q = |s: &str| serde_json::to_string(s).expect("string serializes");
        let mut prefix = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"voice/pipeline_run","params":{{"device_id":{},"device":{{"name":{},"description":"portable recorder"}},"#,
            q(device_id),
            q(device_name)
        );
        if let Some(lang) = language {
            prefix.push_str(&format!(r#""language":{},"#, q(lang)));
        }
        prefix.push_str(r#""audio":""#);
        Self {
            prefix,
            pcm,
            suffix: r#""}}"#.to_string(),
            pos: 0,
        }
    }

    fn b64_len(&self) -> u64 {
        4 * (self.pcm.len() as u64 * 2).div_ceil(3)
    }

    /// Exact byte length of the whole body.
    pub fn len(&self) -> u64 {
        self.prefix.len() as u64 + self.b64_len() + self.suffix.len() as u64
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Base64 of the 3-byte group `g` of the little-endian PCM bytes.
    fn group(&self, g: usize) -> [u8; 4] {
        let total = self.pcm.len() * 2;
        let mut raw = [0u8; 3];
        let mut n = 0;
        for i in g * 3..(g * 3 + 3).min(total) {
            raw[n] = self.pcm[i / 2].to_le_bytes()[i % 2];
            n += 1;
        }
        let mut out = [0u8; 4];
        STANDARD
            .encode_slice(&raw[..n], &mut out)
            .expect("4 bytes hold one group");
        out
    }
}

impl Read for TalkBody<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let prefix_len = self.prefix.len() as u64;
        let b64_end = prefix_len + self.b64_len();
        let mut n = 0;
        while n < buf.len() && self.pos < self.len() {
            let pos = self.pos;
            let (chunk, skip): (&[u8], usize);
            let group;
            if pos < prefix_len {
                chunk = self.prefix.as_bytes();
                skip = pos as usize;
            } else if pos < b64_end {
                let off = (pos - prefix_len) as usize;
                group = self.group(off / 4);
                chunk = &group;
                skip = off % 4;
            } else {
                chunk = self.suffix.as_bytes();
                skip = (pos - b64_end) as usize;
            }
            let take = (chunk.len() - skip).min(buf.len() - n);
            buf[n..n + take].copy_from_slice(&chunk[skip..skip + take]);
            n += take;
            self.pos += take as u64;
        }
        Ok(n)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum TalkEvent {
    Stage(String),
    SttFinal(String),
    AssistantText(String),
    Audio(Vec<i16>),
    Done {
        transcript: String,
        assistant_text: String,
    },
    Error {
        code: i64,
        message: String,
    },
}

fn error(code: i64, message: &str) -> TalkEvent {
    TalkEvent::Error {
        code,
        message: message.to_string(),
    }
}

fn str_field(v: &Value, key: &str) -> String {
    v.get(key).and_then(Value::as_str).unwrap_or("").to_string()
}

/// Map one parsed JSON-RPC message to an event; `None` for ignorable ones.
fn event_from_json(v: &Value) -> Option<TalkEvent> {
    if v.get("method").and_then(Value::as_str) == Some("notifications/progress") {
        let params = v.get("params")?;
        return match params.get("kind").and_then(Value::as_str)? {
            "stage" => Some(TalkEvent::Stage(str_field(params, "stage"))),
            "stt_final" => Some(TalkEvent::SttFinal(str_field(params, "text"))),
            "assistant_text" => Some(TalkEvent::AssistantText(str_field(params, "text"))),
            "audio_chunk" => {
                let bytes = params
                    .get("data")
                    .and_then(Value::as_str)
                    .and_then(|d| STANDARD.decode(d).ok())
                    .filter(|b| b.len() % 2 == 0);
                Some(match bytes {
                    Some(b) => TalkEvent::Audio(
                        b.as_chunks::<2>()
                            .0
                            .iter()
                            .map(|c| i16::from_le_bytes(*c))
                            .collect(),
                    ),
                    None => error(-1, "bad audio chunk"),
                })
            }
            _ => None,
        };
    }
    if let Some(r) = v.get("result").filter(|r| r.is_object()) {
        return Some(TalkEvent::Done {
            transcript: str_field(r, "transcript"),
            assistant_text: str_field(r, "assistant_text"),
        });
    }
    if let Some(e) = v.get("error").filter(|e| e.is_object()) {
        return Some(TalkEvent::Error {
            code: e.get("code").and_then(Value::as_i64).unwrap_or(-1),
            message: str_field(e, "message"),
        });
    }
    None
}

/// Incremental SSE parser (HTML spec subset: `data:` fields only).
#[derive(Default)]
pub struct SseParser {
    line: Vec<u8>,
    data: Option<String>,
}

impl SseParser {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn feed(&mut self, bytes: &[u8]) -> Vec<TalkEvent> {
        let mut events = Vec::new();
        for &b in bytes {
            if b != b'\n' {
                self.line.push(b);
                continue;
            }
            let mut line = std::mem::take(&mut self.line);
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            if line.is_empty() {
                if let Some(data) = self.data.take() {
                    let ev = match serde_json::from_str::<Value>(&data) {
                        Ok(v) => event_from_json(&v),
                        Err(_) => Some(error(-1, "malformed event")),
                    };
                    events.extend(ev);
                }
            } else if let Some(rest) = line.strip_prefix(b"data:") {
                let rest = rest.strip_prefix(b" ").unwrap_or(rest);
                let rest = String::from_utf8_lossy(rest);
                match &mut self.data {
                    Some(d) => {
                        d.push('\n');
                        d.push_str(&rest);
                    }
                    None => self.data = Some(rest.into_owned()),
                }
            }
            // Comments (`:`) and other fields are ignored.
        }
        events
    }
}

/// For a non-SSE response: 401/403 -> the body as the message; a JSON-RPC
/// `error` -> Error; a `result` -> Done; anything else -> "unexpected response".
pub fn classify_plain(status: u16, body: &[u8]) -> TalkEvent {
    if status == 401 || status == 403 {
        return TalkEvent::Error {
            code: i64::from(status),
            message: String::from_utf8_lossy(body).trim().to_string(),
        };
    }
    serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|v| event_from_json(&v))
        .unwrap_or_else(|| error(-1, "unexpected response"))
}

pub fn is_event_stream(content_type: Option<&str>) -> bool {
    content_type.is_some_and(|ct| {
        ct.split(';')
            .next()
            .is_some_and(|m| m.trim().eq_ignore_ascii_case("text/event-stream"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;

    fn pcm_bytes(pcm: &[i16]) -> Vec<u8> {
        pcm.iter().flat_map(|s| s.to_le_bytes()).collect()
    }

    fn sse(json: &str) -> String {
        format!("data: {json}\n\n")
    }

    fn sample_stream(audio: &[i16]) -> String {
        let chunk = STANDARD.encode(pcm_bytes(audio));
        [
            sse(
                r#"{"jsonrpc":"2.0","method":"notifications/progress","params":{"kind":"stage","stage":"stt","status":"start"}}"#,
            ),
            sse(
                r#"{"jsonrpc":"2.0","method":"notifications/progress","params":{"kind":"stt_final","text":"hello"}}"#,
            ),
            sse(
                r#"{"jsonrpc":"2.0","method":"notifications/progress","params":{"kind":"assistant_text","text":"hi there"}}"#,
            ),
            sse(&format!(
                r#"{{"jsonrpc":"2.0","method":"notifications/progress","params":{{"kind":"audio_chunk","data":"{chunk}"}}}}"#
            )),
            sse(
                r#"{"jsonrpc":"2.0","id":1,"result":{"transcript":"hello","assistant_text":"hi there"}}"#,
            ),
        ]
        .concat()
    }

    fn expected_events(audio: &[i16]) -> Vec<TalkEvent> {
        vec![
            TalkEvent::Stage("stt".into()),
            TalkEvent::SttFinal("hello".into()),
            TalkEvent::AssistantText("hi there".into()),
            TalkEvent::Audio(audio.to_vec()),
            TalkEvent::Done {
                transcript: "hello".into(),
                assistant_text: "hi there".into(),
            },
        ]
    }

    #[test]
    fn body_len_matches_bytes_read_and_is_valid_json() {
        for n in [1usize, 2, 3, 1000] {
            let pcm: Vec<i16> = (0..n)
                .map(|i| (i as i16).wrapping_mul(37).wrapping_sub(500))
                .collect();
            let mut body = TalkBody::new("dev\"1", "Rec \\ N", Some("ja"), &pcm);
            let len = body.len();
            let mut out = Vec::new();
            // Odd-sized reads exercise buffer boundaries.
            let mut buf = [0u8; 7];
            loop {
                let k = body.read(&mut buf).unwrap();
                if k == 0 {
                    break;
                }
                out.extend_from_slice(&buf[..k]);
            }
            assert_eq!(out.len() as u64, len, "n={n}");
            let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
            assert_eq!(v["jsonrpc"], "2.0");
            assert_eq!(v["id"], 1);
            assert_eq!(v["method"], "voice/pipeline_run");
            assert_eq!(v["params"]["device_id"], "dev\"1");
            assert_eq!(v["params"]["device"]["name"], "Rec \\ N");
            assert_eq!(v["params"]["device"]["description"], "portable recorder");
            assert_eq!(v["params"]["language"], "ja");
            let audio = STANDARD
                .decode(v["params"]["audio"].as_str().unwrap())
                .unwrap();
            assert_eq!(audio, pcm_bytes(&pcm), "n={n}");
        }
    }

    #[test]
    fn body_omits_language_when_none() {
        let pcm = [1i16, 2, 3];
        let mut body = TalkBody::new("d", "n", None, &pcm);
        let mut out = Vec::new();
        body.read_to_end(&mut out).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert!(v["params"].get("language").is_none());
        assert_eq!(out.len() as u64, body.len());
    }

    #[test]
    fn parses_events_split_across_feeds() {
        let audio = [1i16, -2, 300, -400, 5];
        let stream = sample_stream(&audio);
        let mut p = SseParser::new();
        let mut events = Vec::new();
        for b in stream.as_bytes() {
            events.extend(p.feed(std::slice::from_ref(b)));
        }
        assert_eq!(events, expected_events(&audio));
    }

    #[test]
    fn parses_crlf_lines() {
        let audio = [7i16, 8];
        let stream = sample_stream(&audio).replace('\n', "\r\n");
        let mut p = SseParser::new();
        assert_eq!(p.feed(stream.as_bytes()), expected_events(&audio));
    }

    #[test]
    fn error_after_audio_is_reported() {
        let chunk = STANDARD.encode(pcm_bytes(&[1, 2]));
        let stream = [
            sse(&format!(
                r#"{{"jsonrpc":"2.0","method":"notifications/progress","params":{{"kind":"audio_chunk","data":"{chunk}"}}}}"#
            )),
            sse(r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32603,"message":"tts failed"}}"#),
        ]
        .concat();
        let mut p = SseParser::new();
        assert_eq!(
            p.feed(stream.as_bytes()),
            vec![
                TalkEvent::Audio(vec![1, 2]),
                TalkEvent::Error {
                    code: -32603,
                    message: "tts failed".into()
                }
            ]
        );
    }

    #[test]
    fn keepalive_comments_are_ignored() {
        let stream = format!(
            ": keep-alive\n\n:\n{}",
            sse(r#"{"jsonrpc":"2.0","id":1,"result":{"transcript":"a","assistant_text":"b"}}"#)
        );
        let mut p = SseParser::new();
        assert_eq!(
            p.feed(stream.as_bytes()),
            vec![TalkEvent::Done {
                transcript: "a".into(),
                assistant_text: "b".into()
            }]
        );
    }

    #[test]
    fn multiline_data_joins_with_newline() {
        // JSON allows whitespace (a newline) between tokens.
        let stream = "data: {\"jsonrpc\":\"2.0\",\"id\":1,\ndata:\"result\":{\"transcript\":\"a\",\"assistant_text\":\"b\"}}\n\n";
        let mut p = SseParser::new();
        assert_eq!(
            p.feed(stream.as_bytes()),
            vec![TalkEvent::Done {
                transcript: "a".into(),
                assistant_text: "b".into()
            }]
        );
    }

    #[test]
    fn malformed_event_and_bad_audio_are_errors() {
        let mut p = SseParser::new();
        assert_eq!(
            p.feed(b"data: {not json\n\n"),
            vec![TalkEvent::Error {
                code: -1,
                message: "malformed event".into()
            }]
        );
        // 3 bytes: odd length.
        let odd = STANDARD.encode([1u8, 2, 3]);
        let ev = p.feed(
            sse(&format!(
                r#"{{"method":"notifications/progress","params":{{"kind":"audio_chunk","data":"{odd}"}}}}"#
            ))
            .as_bytes(),
        );
        assert!(matches!(ev.as_slice(), [TalkEvent::Error { code: -1, .. }]));
        let ev = p.feed(
            sse(
                r#"{"method":"notifications/progress","params":{"kind":"audio_chunk","data":"!!!"}}"#,
            )
            .as_bytes(),
        );
        assert!(matches!(ev.as_slice(), [TalkEvent::Error { code: -1, .. }]));
    }

    #[test]
    fn unknown_kinds_ignored() {
        let mut p = SseParser::new();
        let ev = p.feed(
            sse(r#"{"method":"notifications/progress","params":{"kind":"mystery"}}"#).as_bytes(),
        );
        assert!(ev.is_empty());
    }

    #[test]
    fn classifies_plain_json_error() {
        let body = br#"{"jsonrpc":"2.0","id":1,"error":{"code":-32602,"message":"params.device_id does not match the authenticated device"}}"#;
        assert_eq!(
            classify_plain(200, body),
            TalkEvent::Error {
                code: -32602,
                message: "params.device_id does not match the authenticated device".into()
            }
        );
    }

    #[test]
    fn classifies_401_plain_text() {
        assert_eq!(
            classify_plain(401, b"  unauthorized\n"),
            TalkEvent::Error {
                code: 401,
                message: "unauthorized".into()
            }
        );
        assert!(matches!(
            classify_plain(403, b"nope"),
            TalkEvent::Error { code: 403, .. }
        ));
    }

    #[test]
    fn classifies_plain_result_and_garbage() {
        assert_eq!(
            classify_plain(
                200,
                br#"{"jsonrpc":"2.0","id":1,"result":{"transcript":"a","assistant_text":"b"}}"#
            ),
            TalkEvent::Done {
                transcript: "a".into(),
                assistant_text: "b".into()
            }
        );
        let unexpected = TalkEvent::Error {
            code: -1,
            message: "unexpected response".into(),
        };
        assert_eq!(classify_plain(200, b"hello"), unexpected);
        assert_eq!(classify_plain(500, b"{}"), unexpected);
    }

    #[test]
    fn detects_event_stream_content_type() {
        assert!(is_event_stream(Some("text/event-stream; charset=utf-8")));
        assert!(is_event_stream(Some("Text/Event-Stream")));
        assert!(!is_event_stream(Some("application/json")));
        assert!(!is_event_stream(None));
    }

    #[test]
    fn body_len_is_prefix_plus_padded_base64_plus_suffix() {
        let pcm = [1i16, 2]; // 4 bytes -> 8 chars
        let body = TalkBody::new("d", "n", None, &pcm);
        let mut out = Vec::new();
        let mut b2 = TalkBody::new("d", "n", None, &pcm);
        b2.read_to_end(&mut out).unwrap();
        assert_eq!(body.len(), out.len() as u64);
        assert!(
            String::from_utf8(out)
                .unwrap()
                .contains(&STANDARD.encode(pcm_bytes(&pcm)))
        );
    }
}
