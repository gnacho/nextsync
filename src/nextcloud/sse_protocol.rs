//! OpenCloud SSE protocol helpers: capability discovery, response validation
//! and the event-stream parser.
//!
//! Issue #346. OpenCloud ships no notify_push; its remote change channel is
//! Server-Sent Events. The `sse` service, compiled into the single `opencloud`
//! binary, takes events off the bus and pushes them to the user over one
//! long-lived authenticated HTTP stream, with `clientlog` composing the
//! messages.
//!
//! Everything here was read off the server at tag `v9.3.0`, the version the
//! reference deployment runs, rather than taken from the issue, which had the
//! route, the event name and the keepalive shape wrong:
//!
//! - Route, from `services/sse/pkg/service/service.go`:
//!   `mux.Route("/ocs/v2.php/apps/notifications/api/v1/notifications")` with
//!   `r.Get("/sse", ...)`.
//! - Frame layout, from the `r3labs/sse` server it embeds: `id:` first, then
//!   `data:`, then `event:`, terminated by a blank line. A keepalive is a
//!   *comment* (`: keepalive`), carrying no event and no data.
//! - Event names, from `services/clientlog/pkg/service/service.go`: around two
//!   dozen of them, no generic `file` type.

use serde_json::Value;

use crate::nextcloud::push_protocol::{header_values, HttpHead};

/// Path of the authenticated event stream, relative to the server root.
pub const SSE_SUBSCRIBE_PATH: &str = "/ocs/v2.php/apps/notifications/api/v1/notifications/sse";

/// Absolute URL of the event stream for a server URL.
pub fn sse_subscribe_url(server: &str) -> String {
    format!("{}{SSE_SUBSCRIBE_PATH}", server.trim_end_matches('/'))
}

/// Whether the server advertises SSE in its OCS capabilities (`core.support-sse`).
///
/// `Ok(false)` means "no channel here, fall back to the interval"; `Err` is a
/// structurally broken payload, which the caller treats as a failed discovery
/// and retries through the backoff, exactly like the notify_push path.
pub fn parse_sse_capability(payload: &Value) -> Result<bool, String> {
    let capabilities = payload
        .get("ocs")
        .and_then(|ocs| ocs.get("data"))
        .and_then(|data| data.get("capabilities"));
    let core = match capabilities {
        Some(Value::Object(capabilities)) => capabilities.get("core"),
        Some(_) => return Err("OCS capabilities is not an object.".to_string()),
        None => return Ok(false),
    };
    let core = match core {
        Some(Value::Object(core)) => core,
        Some(_) => return Err("OCS core capability is not an object.".to_string()),
        None => return Ok(false),
    };
    match core.get("support-sse") {
        Some(Value::Bool(supported)) => Ok(*supported),
        // Absent on every server older than the sse service, and on Nextcloud.
        None | Some(Value::Null) => Ok(false),
        Some(_) => Err("core.support-sse is not a boolean.".to_string()),
    }
}

/// Validate the response that opens the stream.
///
/// A proxy that answers the subscribe request with HTML, or with a 200 and the
/// wrong content type, would otherwise be parsed as an eternally silent stream.
pub fn validate_sse_response(head: &HttpHead) -> Result<(), String> {
    if head.status == 401 || head.status == 403 {
        return Err(format!(
            "The server rejected the credentials (HTTP {}).",
            head.status
        ));
    }
    if !(200..300).contains(&head.status) {
        return Err(format!("The event stream returned HTTP {}.", head.status));
    }
    let content_type = header_values(head, "content-type")
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if !content_type.starts_with("text/event-stream") {
        return Err(format!(
            "The event stream returned content type {:?} instead of text/event-stream.",
            content_type
        ));
    }
    Ok(())
}

/// One complete frame off the stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SseFrame {
    /// A comment line (`: keepalive`). Proof the connection is alive, nothing
    /// more: a parser that ignored these would mistake a healthy idle stream
    /// for a dead one and reconnect on a working connection.
    Comment(String),
    /// A dispatched event. `name` is absent when the server sends data with no
    /// `event:` line, which the SSE spec allows and means the default type.
    Event { name: Option<String>, data: String },
}

/// Pull every complete frame out of `buffer`, leaving any partial tail behind.
///
/// Frames end at a blank line, so a frame split across two reads stays in the
/// buffer until the rest of it arrives. Line endings may be `\n`, `\r\n` or a
/// lone `\r`; the server uses `\n`, but the spec allows all three and a proxy
/// is free to rewrite them.
pub fn take_sse_frames(buffer: &mut Vec<u8>) -> Vec<SseFrame> {
    let mut frames = Vec::new();
    let mut consumed = 0usize;
    let mut comments: Vec<String> = Vec::new();
    let mut data: Vec<String> = Vec::new();
    let mut name: Option<String> = None;
    let mut seen_field = false;

    let mut offset = 0usize;
    // The lines are cut on the received bytes. Invalid UTF-8 changes length
    // when converted, so the offsets of the text would not match the buffer.
    while let Some((line, line_len)) = next_line(&buffer[offset..]) {
        let line = String::from_utf8_lossy(line).into_owned();
        offset += line_len;
        if line.is_empty() {
            // End of frame: emit what the fields built, then reset.
            if seen_field {
                if !data.is_empty() || name.is_some() {
                    frames.push(SseFrame::Event {
                        name: name.clone(),
                        data: data.join("\n"),
                    });
                }
                for comment in comments.drain(..) {
                    frames.push(SseFrame::Comment(comment));
                }
            }
            comments.clear();
            data.clear();
            name = None;
            seen_field = false;
            consumed = offset;
            continue;
        }
        seen_field = true;
        if let Some(comment) = line.strip_prefix(':') {
            comments.push(comment.trim_start().to_string());
            continue;
        }
        let (field, value) = match line.split_once(':') {
            Some((field, value)) => (field, value.strip_prefix(' ').unwrap_or(value)),
            // A line with no colon is a field with an empty value.
            None => (line.as_str(), ""),
        };
        match field {
            "event" => name = Some(value.to_string()),
            "data" => data.push(value.to_string()),
            // `id` and `retry` are part of the protocol but carry nothing this
            // client acts on: it never replays from a last-event id, and the
            // reconnect delay is the app's own backoff.
            _ => {}
        }
    }
    buffer.drain(..consumed);
    frames
}

/// Split off the first line, returning it without its terminator plus the
/// number of bytes it occupied. `None` when no terminator has arrived yet, so
/// a half-received line is never parsed as a whole one.
fn next_line(bytes: &[u8]) -> Option<(&[u8], usize)> {
    let position = bytes
        .iter()
        .position(|byte| matches!(byte, b'\n' | b'\r'))?;
    let line = &bytes[..position];
    let terminator = if bytes[position..].starts_with(b"\r\n") {
        2
    } else {
        1
    };
    Some((line, position + terminator))
}

/// Floor for the silence that declares a stream dead, in milliseconds.
///
/// Mirrors `PUSH_HEARTBEAT_TIMEOUT_MS`: long enough for a normal idle server,
/// short enough to catch a zombie before the user notices.
pub const SSE_SILENCE_FLOOR_MS: u64 = 75_000;

/// How many missed keepalives make a stream dead.
pub const SSE_SILENCE_GAP_FACTOR: u64 = 3;

/// Liveness tracker for one event stream.
///
/// A WebSocket has ping/pong, so notify_push can treat any silence past a fixed
/// timeout as a dead connection (issue #186). SSE has no such thing, and the
/// server-side keepalive is *optional*: `services/sse/pkg/config/config.go` at
/// `v9.3.0` declares `KeepAliveInterval` with no default, and the handler only
/// starts the ticker `if s.c.KeepAliveInterval != 0`. A default deployment
/// therefore holds the stream open in complete silence between real events, and
/// a fixed timeout would tear down perfectly healthy connections every 75s.
///
/// So the timeout is learned instead of assumed: the tracker measures the
/// cadence of the keepalive comments it actually receives, and only once it has
/// seen two of them (hence a real interval) does it start calling a silent
/// stream dead. On a server with keepalives off it never does, and liveness
/// falls back to the socket plus the remote-interval poll, which stays armed
/// for this channel precisely because of this.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseLiveness {
    last_activity_ms: u64,
    last_comment_ms: Option<u64>,
    /// Widest gap seen between consecutive keepalives. The widest, not the
    /// latest: a server under load delivers them late, and the deadline has to
    /// survive the worst cadence observed rather than the best.
    observed_gap_ms: Option<u64>,
}

impl SseLiveness {
    /// Start tracking a stream opened at `now_ms`.
    pub fn new(now_ms: u64) -> Self {
        Self {
            last_activity_ms: now_ms,
            last_comment_ms: None,
            observed_gap_ms: None,
        }
    }

    /// Record inbound bytes of any kind.
    pub fn note_activity(&mut self, now_ms: u64) {
        self.last_activity_ms = now_ms;
    }

    /// Record a keepalive comment, which also teaches the cadence.
    pub fn note_comment(&mut self, now_ms: u64) {
        if let Some(previous) = self.last_comment_ms {
            let gap = now_ms.saturating_sub(previous);
            self.observed_gap_ms = Some(self.observed_gap_ms.unwrap_or(0).max(gap));
        }
        self.last_comment_ms = Some(now_ms);
        self.note_activity(now_ms);
    }

    /// The silence that would declare the stream dead, once one is known.
    pub fn silence_deadline_ms(&self) -> Option<u64> {
        self.observed_gap_ms.map(|gap| {
            gap.saturating_mul(SSE_SILENCE_GAP_FACTOR)
                .max(SSE_SILENCE_FLOOR_MS)
        })
    }

    /// Whether the stream has been silent long enough to be considered dead.
    pub fn is_stale(&self, now_ms: u64) -> bool {
        match self.silence_deadline_ms() {
            Some(deadline) => now_ms.saturating_sub(self.last_activity_ms) > deadline,
            None => false,
        }
    }
}

/// Incremental decoder for the body framing of a long-lived response.
///
/// The one-shot `decode_chunked` in `push.rs` reads a body to completion, which
/// an event stream never reaches. This one takes whatever bytes have arrived so
/// far, appends the decoded payload to `out` and keeps the leftovers for the
/// next read, which is the only way a chunk split across two reads survives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BodyFraming {
    /// `Transfer-Encoding: chunked`, how HTTP/1.1 servers frame a stream.
    Chunked(ChunkedDecoder),
    /// No framing at all: bytes are the payload, as with HTTP/2 via a proxy
    /// that strips the chunking, or a server answering with `Connection: close`.
    Identity,
}

impl BodyFraming {
    /// Pick the framing a response head declares.
    pub fn from_head(head: &HttpHead) -> Self {
        let chunked = header_values(head, "transfer-encoding").any(|value| {
            value
                .split(',')
                .any(|token| token.trim().eq_ignore_ascii_case("chunked"))
        });
        if chunked {
            Self::Chunked(ChunkedDecoder::default())
        } else {
            Self::Identity
        }
    }

    /// Move everything decodable from `input` into `out`.
    pub fn decode(&mut self, input: &mut Vec<u8>, out: &mut Vec<u8>) -> Result<(), String> {
        match self {
            Self::Chunked(decoder) => decoder.decode(input, out),
            Self::Identity => {
                out.append(input);
                Ok(())
            }
        }
    }
}

/// State of a chunked body being decoded across reads.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChunkedDecoder {
    /// Bytes still owed by the chunk being read.
    remaining: usize,
    /// Whether the terminating zero-length chunk has arrived.
    finished: bool,
}

impl ChunkedDecoder {
    /// Whether the body has ended (the server closed the stream properly).
    pub fn finished(&self) -> bool {
        self.finished
    }

    fn decode(&mut self, input: &mut Vec<u8>, out: &mut Vec<u8>) -> Result<(), String> {
        let mut consumed = 0usize;
        loop {
            if self.finished {
                break;
            }
            if self.remaining > 0 {
                let available = input.len() - consumed;
                let take = self.remaining.min(available);
                out.extend_from_slice(&input[consumed..consumed + take]);
                consumed += take;
                self.remaining -= take;
                if self.remaining > 0 {
                    // Ran out of input mid-chunk; the rest comes next read.
                    break;
                }
                // Swallow the CRLF that closes the chunk, waiting for it if it
                // has not arrived (otherwise it would be read as a size line).
                match crlf_len(&input[consumed..]) {
                    Some(len) => consumed += len,
                    None => {
                        self.remaining = 0;
                        // Put back what the chunk consumed and wait: re-reading
                        // is not possible, so rewind to before the CRLF only.
                        break;
                    }
                }
                continue;
            }
            // Expect a size line.
            let line_end = match find_line_end(&input[consumed..]) {
                Some(end) => end,
                None => break,
            };
            let line = String::from_utf8_lossy(&input[consumed..consumed + line_end.0]);
            let size_text = line.split(';').next().unwrap_or("").trim();
            if size_text.is_empty() {
                // A stray blank line between chunks: skip it.
                consumed += line_end.0 + line_end.1;
                continue;
            }
            let size = usize::from_str_radix(size_text, 16)
                .map_err(|_| format!("Malformed chunk size {size_text:?} in the event stream."))?;
            consumed += line_end.0 + line_end.1;
            if size == 0 {
                self.finished = true;
                break;
            }
            self.remaining = size;
        }
        input.drain(..consumed);
        Ok(())
    }
}

/// Length of a CRLF (or bare LF) at the start of `bytes`, if one is there.
fn crlf_len(bytes: &[u8]) -> Option<usize> {
    match bytes.first()? {
        b'\r' if bytes.get(1) == Some(&b'\n') => Some(2),
        b'\r' => None,
        b'\n' => Some(1),
        _ => Some(0),
    }
}

/// `(length without terminator, terminator length)` of the first line.
fn find_line_end(bytes: &[u8]) -> Option<(usize, usize)> {
    let position = bytes.iter().position(|byte| *byte == b'\n')?;
    if position > 0 && bytes[position - 1] == b'\r' {
        Some((position - 1, 2))
    } else {
        Some((position, 1))
    }
}

/// Events that are known *not* to change what a sync would download.
///
/// The list is a deny-list on purpose. For a sync client an extra sync is
/// cheap (it compares etags and usually downloads nothing) while a missed
/// change is expensive: the folder sits stale until the interval poll, which is
/// precisely what this channel exists to avoid. So an unknown event type, as a
/// newer server will eventually send, triggers a sync, and only the types
/// measured to carry no content change are dropped.
const IGNORED_EVENTS: &[&str] = &[
    // A lock changes who may write, not what the bytes are.
    "file-locked",
    "file-unlocked",
    // Favourites are per-user metadata this client does not sync.
    "item-favorite-added",
    "item-favorite-removed",
    // Public links are a server-side sharing concern with no local effect.
    "link-created",
    "link-updated",
    "link-removed",
    // The end of an OIDC session, handled by the credential layer.
    "backchannel-logout",
];

/// Whether an event name means the remote content may have changed.
pub fn is_remote_change_event(name: &str) -> bool {
    !IGNORED_EVENTS.contains(&name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A head shaped exactly like `parse_http_head` leaves one: names
    /// lowercased, which is what `header_values` matches against.
    fn head(status: u16, headers: &[(&str, &str)]) -> HttpHead {
        HttpHead {
            status,
            headers: headers
                .iter()
                .map(|(name, value)| (name.to_ascii_lowercase(), value.to_string()))
                .collect(),
        }
    }

    #[test]
    fn invalid_utf8_does_not_move_the_frame_boundaries() {
        // Each invalid byte becomes three in the converted text.
        let mut buffer = b"data: \xff\xff\xff\n\nevent: item-moved\ndata: {}\n\nda".to_vec();
        let frames = take_sse_frames(&mut buffer);
        assert_eq!(frames.len(), 2, "{frames:?}");
        assert!(
            matches!(&frames[1], SseFrame::Event { name: Some(name), .. } if name == "item-moved")
        );
        assert_eq!(buffer, b"da");
    }

    #[test]
    fn a_character_cut_by_a_packet_is_kept_whole() {
        let bytes = "data: año\n\n".as_bytes();
        let mut buffer = bytes[..8].to_vec();
        assert!(take_sse_frames(&mut buffer).is_empty());
        buffer.extend_from_slice(&bytes[8..]);
        assert_eq!(
            take_sse_frames(&mut buffer),
            [SseFrame::Event {
                name: None,
                data: "año".to_string()
            }]
        );
    }

    #[test]
    fn capability_reads_the_core_flag() {
        let payload = json!({
            "ocs": { "data": { "capabilities": { "core": {
                "pollinterval": 60,
                "support-sse": true
            } } } }
        });
        assert_eq!(parse_sse_capability(&payload), Ok(true));
    }

    #[test]
    fn capability_is_absent_on_a_nextcloud_server() {
        // Measured against the real payload shape: Nextcloud has a `core`
        // block, with no `support-sse` in it.
        let payload = json!({
            "ocs": { "data": { "capabilities": {
                "core": { "pollinterval": 60, "webdav-root": "remote.php/webdav" },
                "notify_push": { "endpoints": { "websocket": "wss://host/push/ws" } }
            } } }
        });
        assert_eq!(parse_sse_capability(&payload), Ok(false));
    }

    #[test]
    fn capability_false_is_not_support() {
        let payload = json!({
            "ocs": { "data": { "capabilities": { "core": { "support-sse": false } } } }
        });
        assert_eq!(parse_sse_capability(&payload), Ok(false));
    }

    #[test]
    fn capability_rejects_a_malformed_payload() {
        let payload = json!({
            "ocs": { "data": { "capabilities": { "core": { "support-sse": "yes" } } } }
        });
        assert!(parse_sse_capability(&payload).is_err());
        let payload = json!({ "ocs": { "data": { "capabilities": "nope" } } });
        assert!(parse_sse_capability(&payload).is_err());
    }

    #[test]
    fn capability_tolerates_a_missing_block() {
        assert_eq!(parse_sse_capability(&json!({})), Ok(false));
        assert_eq!(
            parse_sse_capability(&json!({ "ocs": { "data": { "capabilities": {} } } })),
            Ok(false)
        );
    }

    #[test]
    fn subscribe_url_is_the_route_the_server_registers() {
        assert_eq!(
            sse_subscribe_url("https://drive.example.com"),
            "https://drive.example.com/ocs/v2.php/apps/notifications/api/v1/notifications/sse"
        );
        // A trailing slash must not double up.
        assert_eq!(
            sse_subscribe_url("https://drive.example.com/"),
            "https://drive.example.com/ocs/v2.php/apps/notifications/api/v1/notifications/sse"
        );
    }

    #[test]
    fn response_validation_accepts_the_stream_and_its_charset() {
        assert_eq!(
            validate_sse_response(&head(200, &[("Content-Type", "text/event-stream")])),
            Ok(())
        );
        assert_eq!(
            validate_sse_response(&head(
                200,
                &[("content-type", "text/event-stream; charset=utf-8")]
            )),
            Ok(())
        );
    }

    #[test]
    fn response_validation_runs_on_a_real_parsed_head() {
        // Guards the helper above against drifting from the real parser: this
        // one goes through `parse_http_head`, headers and casing included.
        let head = crate::nextcloud::push_protocol::parse_http_head(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\n",
        )
        .expect("the head parses");
        assert_eq!(validate_sse_response(&head), Ok(()));
    }

    #[test]
    fn response_validation_separates_a_rejected_credential_from_a_broken_proxy() {
        // The distinction matters: one must stop retrying after a few attempts,
        // the other must keep reconnecting.
        let rejected = validate_sse_response(&head(401, &[])).unwrap_err();
        assert!(rejected.contains("credentials"), "{rejected}");
        let proxied =
            validate_sse_response(&head(200, &[("Content-Type", "text/html")])).unwrap_err();
        assert!(proxied.contains("text/event-stream"), "{proxied}");
        let gateway = validate_sse_response(&head(502, &[])).unwrap_err();
        assert!(gateway.contains("502"), "{gateway}");
    }

    #[test]
    fn parses_the_frame_the_server_actually_sends() {
        // Field order is the server's: id, then data, then event. A parser that
        // assumed `event:` came first would read this as an unnamed event.
        let mut buffer = Vec::from(
            "id: 1\ndata: {\"itemid\":\"a!b\",\"etag\":\"x\"}\nevent: postprocessing-finished\n\n",
        );
        assert_eq!(
            take_sse_frames(&mut buffer),
            vec![SseFrame::Event {
                name: Some("postprocessing-finished".to_string()),
                data: "{\"itemid\":\"a!b\",\"etag\":\"x\"}".to_string(),
            }]
        );
        assert!(buffer.is_empty());
    }

    #[test]
    fn parses_the_keepalive_comment() {
        let mut buffer = Vec::from(": keepalive\n\n");
        assert_eq!(
            take_sse_frames(&mut buffer),
            vec![SseFrame::Comment("keepalive".to_string())]
        );
    }

    #[test]
    fn keeps_a_partial_frame_until_the_rest_arrives() {
        // The whole point of buffering: a frame split across two reads must not
        // be dispatched half-parsed, and must not be lost either.
        let mut buffer = Vec::from("id: 1\ndata: {\"itemid\"");
        assert_eq!(take_sse_frames(&mut buffer), vec![]);
        buffer.extend_from_slice(b":\"a\"}\nevent: item-moved\n\n");
        assert_eq!(
            take_sse_frames(&mut buffer),
            vec![SseFrame::Event {
                name: Some("item-moved".to_string()),
                data: "{\"itemid\":\"a\"}".to_string(),
            }]
        );
        assert!(buffer.is_empty());
    }

    #[test]
    fn a_line_without_its_terminator_is_not_a_line() {
        // Without this the last field of a frame could be parsed from half its
        // bytes, e.g. `event: item-mov`.
        let mut buffer = Vec::from("data: x\nevent: item-mov");
        assert_eq!(take_sse_frames(&mut buffer), vec![]);
        assert_eq!(buffer, b"data: x\nevent: item-mov");
    }

    #[test]
    fn parses_several_frames_from_one_read() {
        let mut buffer = Vec::from(
            "data: a\nevent: file-touched\n\n: keepalive\n\ndata: b\nevent: item-trashed\n\n",
        );
        assert_eq!(
            take_sse_frames(&mut buffer),
            vec![
                SseFrame::Event {
                    name: Some("file-touched".to_string()),
                    data: "a".to_string()
                },
                SseFrame::Comment("keepalive".to_string()),
                SseFrame::Event {
                    name: Some("item-trashed".to_string()),
                    data: "b".to_string()
                },
            ]
        );
    }

    #[test]
    fn accepts_the_other_line_endings_the_spec_allows() {
        let mut buffer = Vec::from("data: a\r\nevent: file-touched\r\n\r\n");
        assert_eq!(
            take_sse_frames(&mut buffer),
            vec![SseFrame::Event {
                name: Some("file-touched".to_string()),
                data: "a".to_string()
            }]
        );
        let mut buffer = Vec::from("data: a\revent: file-touched\r\r");
        assert_eq!(
            take_sse_frames(&mut buffer),
            vec![SseFrame::Event {
                name: Some("file-touched".to_string()),
                data: "a".to_string()
            }]
        );
    }

    #[test]
    fn joins_multi_line_data_and_keeps_a_colon_in_the_value() {
        let mut buffer = Vec::from("data: one\ndata: two\nevent: item-moved\n\n");
        assert_eq!(
            take_sse_frames(&mut buffer),
            vec![SseFrame::Event {
                name: Some("item-moved".to_string()),
                data: "one\ntwo".to_string()
            }]
        );
        // A value containing a colon must survive the field split.
        let mut buffer = Vec::from("data: {\"a\":\"b\"}\n\n");
        assert_eq!(
            take_sse_frames(&mut buffer),
            vec![SseFrame::Event {
                name: None,
                data: "{\"a\":\"b\"}".to_string()
            }]
        );
    }

    #[test]
    fn a_frame_of_nothing_is_not_an_event() {
        // Blank lines between frames, and the leading ones some proxies inject,
        // must not be dispatched as unnamed events with empty data.
        let mut buffer = Vec::from("\n\n\n");
        assert_eq!(take_sse_frames(&mut buffer), vec![]);
        assert!(buffer.is_empty());
    }

    #[test]
    fn a_silent_server_is_never_declared_dead() {
        // The measured default: `KeepAliveInterval` has no default value, so a
        // stock OpenCloud sends nothing between real events. A fixed timeout
        // would reconnect every 75s on a healthy connection.
        let liveness = SseLiveness::new(0);
        assert_eq!(liveness.silence_deadline_ms(), None);
        assert!(!liveness.is_stale(10 * 60 * 1_000));
        assert!(!liveness.is_stale(24 * 60 * 60 * 1_000));
    }

    #[test]
    fn one_keepalive_is_not_a_cadence() {
        // A single comment gives no interval to measure, so still no deadline.
        let mut liveness = SseLiveness::new(0);
        liveness.note_comment(30_000);
        assert_eq!(liveness.silence_deadline_ms(), None);
        assert!(!liveness.is_stale(10 * 60 * 1_000));
    }

    #[test]
    fn two_keepalives_arm_the_deadline() {
        let mut liveness = SseLiveness::new(0);
        liveness.note_comment(30_000);
        liveness.note_comment(60_000);
        // 30s cadence, so three missed keepalives: 90s.
        assert_eq!(liveness.silence_deadline_ms(), Some(90_000));
        assert!(!liveness.is_stale(60_000 + 90_000));
        assert!(liveness.is_stale(60_000 + 90_001));
    }

    #[test]
    fn a_fast_cadence_is_floored() {
        // A 5s keepalive would otherwise declare death after 15s of silence,
        // which a slow sync or a busy server reaches without being dead.
        let mut liveness = SseLiveness::new(0);
        liveness.note_comment(5_000);
        liveness.note_comment(10_000);
        assert_eq!(liveness.silence_deadline_ms(), Some(SSE_SILENCE_FLOOR_MS));
        assert!(!liveness.is_stale(10_000 + SSE_SILENCE_FLOOR_MS));
        assert!(liveness.is_stale(10_000 + SSE_SILENCE_FLOOR_MS + 1));
    }

    #[test]
    fn a_slow_cadence_widens_the_deadline_past_the_floor() {
        // `SSE_KEEPALIVE_INTERVAL=60s` is a legitimate setting, and three of
        // them is 180s: tearing down at the 75s floor would be a false positive.
        let mut liveness = SseLiveness::new(0);
        liveness.note_comment(60_000);
        liveness.note_comment(120_000);
        assert_eq!(liveness.silence_deadline_ms(), Some(180_000));
        assert!(!liveness.is_stale(120_000 + 180_000));
        assert!(liveness.is_stale(120_000 + 180_001));
    }

    #[test]
    fn the_widest_gap_wins() {
        // A server that delivered one keepalive late must not leave the
        // deadline sized for its best cadence.
        let mut liveness = SseLiveness::new(0);
        liveness.note_comment(100_000);
        liveness.note_comment(200_000);
        liveness.note_comment(201_000);
        assert_eq!(liveness.silence_deadline_ms(), Some(300_000));
    }

    #[test]
    fn a_real_event_counts_as_activity() {
        let mut liveness = SseLiveness::new(0);
        liveness.note_comment(30_000);
        liveness.note_comment(60_000);
        assert!(liveness.is_stale(60_000 + 90_001));
        liveness.note_activity(100_000);
        assert!(!liveness.is_stale(100_000 + 90_000));
        assert!(liveness.is_stale(100_000 + 90_001));
    }

    fn chunked() -> BodyFraming {
        BodyFraming::from_head(&head(200, &[("Transfer-Encoding", "chunked")]))
    }

    #[test]
    fn framing_comes_from_the_response_head() {
        assert_eq!(chunked(), BodyFraming::Chunked(ChunkedDecoder::default()));
        assert_eq!(
            BodyFraming::from_head(&head(200, &[("Transfer-Encoding", "gzip, chunked")])),
            BodyFraming::Chunked(ChunkedDecoder::default())
        );
        assert_eq!(
            BodyFraming::from_head(&head(200, &[("Content-Type", "text/event-stream")])),
            BodyFraming::Identity
        );
    }

    #[test]
    fn dechunks_a_whole_frame() {
        let mut framing = chunked();
        let mut input = Vec::from("12\r\ndata: a\nevent: x\n\n\r\n");
        let mut out = Vec::new();
        framing.decode(&mut input, &mut out).expect("decodes");
        assert_eq!(String::from_utf8_lossy(&out), "data: a\nevent: x\n\n");
        assert!(input.is_empty(), "everything consumed");
    }

    #[test]
    fn dechunks_a_chunk_split_across_reads() {
        // The failure this decoder exists for: the one-shot decoder would block
        // waiting for the rest of a body that never ends.
        let mut framing = chunked();
        let mut out = Vec::new();
        let mut input = Vec::from("12\r\ndata: a\nev");
        framing.decode(&mut input, &mut out).expect("decodes");
        assert_eq!(String::from_utf8_lossy(&out), "data: a\nev");
        assert!(input.is_empty());
        input.extend_from_slice(b"ent: x\n\n\r\n");
        framing.decode(&mut input, &mut out).expect("decodes");
        assert_eq!(String::from_utf8_lossy(&out), "data: a\nevent: x\n\n");
        assert!(input.is_empty());
    }

    #[test]
    fn dechunks_when_the_terminating_crlf_arrives_late() {
        // The CRLF that closes a chunk can land in the next read, and must not
        // be mistaken for the size line of the chunk after it.
        let mut framing = chunked();
        let mut out = Vec::new();
        let mut input = Vec::from("3\r\nabc");
        framing.decode(&mut input, &mut out).expect("decodes");
        assert_eq!(String::from_utf8_lossy(&out), "abc");
        input.extend_from_slice(b"\r\n3\r\ndef\r\n");
        framing.decode(&mut input, &mut out).expect("decodes");
        assert_eq!(String::from_utf8_lossy(&out), "abcdef");
        assert!(input.is_empty());
    }

    #[test]
    fn dechunks_a_size_line_split_across_reads() {
        let mut framing = chunked();
        let mut out = Vec::new();
        let mut input = Vec::from("1");
        framing.decode(&mut input, &mut out).expect("decodes");
        assert!(out.is_empty(), "nothing decodable yet");
        input.extend_from_slice(b"2\r\ndata: a\nevent: x\n\n\r\n");
        framing.decode(&mut input, &mut out).expect("decodes");
        assert_eq!(String::from_utf8_lossy(&out), "data: a\nevent: x\n\n");
    }

    #[test]
    fn dechunks_several_chunks_from_one_read() {
        let mut framing = chunked();
        let mut out = Vec::new();
        let mut input = Vec::from("3\r\nabc\r\n3\r\ndef\r\n");
        framing.decode(&mut input, &mut out).expect("decodes");
        assert_eq!(String::from_utf8_lossy(&out), "abcdef");
    }

    #[test]
    fn notices_the_end_of_the_body() {
        let mut framing = chunked();
        let mut out = Vec::new();
        let mut input = Vec::from("3\r\nabc\r\n0\r\n\r\n");
        framing.decode(&mut input, &mut out).expect("decodes");
        assert_eq!(String::from_utf8_lossy(&out), "abc");
        match framing {
            BodyFraming::Chunked(decoder) => assert!(decoder.finished(), "the body ended"),
            BodyFraming::Identity => panic!("declared chunked"),
        }
    }

    #[test]
    fn accepts_a_chunk_extension_and_rejects_a_bad_size() {
        let mut framing = chunked();
        let mut out = Vec::new();
        let mut input = Vec::from("3;name=value\r\nabc\r\n");
        framing.decode(&mut input, &mut out).expect("decodes");
        assert_eq!(String::from_utf8_lossy(&out), "abc");

        let mut framing = chunked();
        let mut input = Vec::from("zz\r\nabc\r\n");
        let error = framing
            .decode(&mut input, &mut Vec::new())
            .expect_err("a non-hex size is not decodable");
        assert!(error.contains("chunk size"), "{error}");
    }

    #[test]
    fn identity_framing_passes_bytes_through() {
        let mut framing = BodyFraming::Identity;
        let mut out = Vec::new();
        let mut input = Vec::from(": keepalive\n\n");
        framing.decode(&mut input, &mut out).expect("decodes");
        assert_eq!(String::from_utf8_lossy(&out), ": keepalive\n\n");
        assert!(input.is_empty());
    }

    #[test]
    fn change_classification_covers_the_catalogue_the_server_emits() {
        // Every type `clientlog` can send at v9.3.0, split by whether it can
        // change what a sync downloads.
        for name in [
            "postprocessing-finished",
            "item-trashed",
            "item-restored",
            "folder-created",
            "item-renamed",
            "item-moved",
            "file-touched",
            "item-metadata-changed",
            "share-created",
            "share-updated",
            "share-removed",
            "space-member-added",
            "space-member-removed",
            "space-share-updated",
            "space-created",
            "space-enabled",
            "space-disabled",
            "space-deleted",
        ] {
            assert!(is_remote_change_event(name), "{name} should sync");
        }
        for name in IGNORED_EVENTS {
            assert!(!is_remote_change_event(name), "{name} should not sync");
        }
    }

    #[test]
    fn an_unknown_event_still_triggers_a_sync() {
        // Deliberate: a newer server inventing a type must not leave the folder
        // stale until the interval poll.
        assert!(is_remote_change_event("something-new-in-v10"));
    }
}
