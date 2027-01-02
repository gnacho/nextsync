//! Thin synchronous WebDAV client on top of ureq.

use crate::{Error, Result};
use roxmltree::{Document, ParsingOptions};
use std::io::Read;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteEntry {
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
    pub etag: String,
    pub fileid: Option<String>,
    pub mtime: Option<i64>,
    pub checksum: Option<String>,
    /// OpenCloud has the file but does not give its content yet (#383).
    pub processing: bool,
}

#[derive(Debug, Clone)]
pub struct HttpOptions {
    pub base_url: String,
    pub username: String,
    pub password: String,
    pub trust_invalid_certificates: bool,
    pub proxy: Option<String>,
    pub timeout: Duration,
}

/// How long the server may take to answer once it has a whole upload: it still
/// has to check it and store it.
const UPLOAD_ANSWER: Duration = Duration::from_secs(5 * 60);
/// A `MOVE` can be the assembly of a large chunked upload.
const ASSEMBLY: Duration = Duration::from_secs(10 * 60);

pub struct HttpClient {
    agent: ureq::Agent,
    auth: String,
    timeout: Duration,
}

/// The body of a `GET`, with what is needed to trust it.
pub struct Fetched {
    pub reader: Box<dyn Read + Send>,
    /// 206 when the server honoured the range, 200 when it sent the whole file.
    pub status: u16,
    etag: Option<String>,
}

impl Fetched {
    /// Whether the server says these bytes belong to another version than
    /// `expected`. Unknown on either side is not a difference.
    pub fn is_other_version(&self, expected: Option<&str>) -> bool {
        match (self.etag.as_deref(), expected) {
            (Some(actual), Some(expected)) => bare_etag(actual) != bare_etag(expected),
            _ => false,
        }
    }
}

/// The same version is written in several ways: quoted, marked as weak, or
/// with the suffix Apache adds to a compressed answer.
fn bare_etag(etag: &str) -> &str {
    let etag = etag.trim();
    let etag = etag.strip_prefix("W/").unwrap_or(etag).trim_matches('"');
    etag.strip_suffix("-gzip").unwrap_or(etag)
}

/// The ETag an upload answer carries, unquoted. Most uploads do not include
/// one, in which case this is `None` and the caller falls back to comparing
/// the listed size and date with what it sent.
pub(crate) fn response_etag(resp: &ureq::http::Response<ureq::Body>) -> Option<String> {
    resp.headers()
        .get("etag")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().trim_matches('"').to_string())
        .filter(|s| !s.is_empty())
}

impl HttpClient {
    pub fn new(opts: &HttpOptions) -> Result<Self> {
        static INIT: std::sync::Once = std::sync::Once::new();
        INIT.call_once(|| {
            let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        });
        // ureq is built with `rustls-no-provider`, so WebPki lookup is disabled
        // and the root certificates must be supplied explicitly. Without this
        // every HTTPS request to a normal CA-signed server panics.
        let native = rustls_native_certs::load_native_certs();
        let certs: Vec<ureq::tls::Certificate<'static>> = native
            .certs
            .iter()
            .map(|cert| ureq::tls::Certificate::from_der(cert.as_ref()).to_owned())
            .collect();
        let mut tls = ureq::tls::TlsConfig::builder()
            .root_certs(ureq::tls::RootCerts::new_with_certs(&certs));
        if opts.trust_invalid_certificates {
            tls = tls.disable_verification(true);
        }
        let mut cfg = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .allow_non_standard_methods(true)
            .timeout_global(Some(opts.timeout))
            .max_redirects(0)
            // The default keeps 3: one fewer than the workers of every phase,
            // which would open a new TLS connection over and over.
            .max_idle_connections_per_host(8)
            .tls_config(tls.build());
        if let Some(proxy) = &opts.proxy {
            let p = ureq::Proxy::new(proxy).map_err(|e| Error::Config(format!("proxy: {e}")))?;
            cfg = cfg.proxy(Some(p));
        }
        use ureq::unversioned::{resolver::DefaultResolver, transport::Connector};
        let agent = ureq::Agent::with_parts(
            cfg.build(),
            ureq::unversioned::transport::DefaultConnector::new()
                .chain(crate::idle::IdleLimit(opts.timeout)),
            DefaultResolver::default(),
        );
        let auth = format!(
            "Basic {}",
            base64_encode(format!("{}:{}", opts.username, opts.password).as_bytes())
        );
        Ok(Self {
            agent,
            auth,
            timeout: opts.timeout,
        })
    }

    /// Listings and other short requests keep the limit on their total time. A
    /// transfer takes as long as it needs while data keeps moving (#419).
    fn send<S: ureq::AsSendBody>(
        &self,
        req: ureq::http::Request<S>,
    ) -> Result<ureq::http::Response<ureq::Body>> {
        let method = req.method().as_str().to_string();
        let full_listing =
            method == "PROPFIND" && req.headers().get("Depth").is_some_and(|depth| depth != "0");
        let config = self.agent.configure_request(req);
        let req = match method.as_str() {
            // A large folder is a transfer like any other (#388).
            _ if full_listing => config
                .timeout_global(None)
                .timeout_connect(Some(self.timeout))
                .build(),
            "GET" => config
                .timeout_global(None)
                .timeout_connect(Some(self.timeout))
                .build(),
            "PUT" | "PATCH" => config
                .timeout_global(None)
                .timeout_connect(Some(self.timeout))
                .timeout_recv_response(Some(UPLOAD_ANSWER.max(self.timeout)))
                .build(),
            "MOVE" => config
                .timeout_global(Some(ASSEMBLY.max(self.timeout)))
                .build(),
            _ => config.build(),
        };
        self.agent.run(req).map_err(Error::from)
    }

    fn request(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> Result<ureq::http::Response<ureq::Body>> {
        let m = ureq::http::Method::from_bytes(method.as_bytes())
            .map_err(|e| Error::Config(format!("method {method}: {e}")))?;
        let mut b = ureq::http::Request::builder()
            .method(m)
            .uri(url)
            .header("Authorization", &self.auth);
        for (k, v) in headers {
            b = b.header(*k, *v);
        }
        let req = b
            .body(body.unwrap_or(&[]))
            .map_err(|e| Error::Config(format!("request: {e}")))?;
        self.send(req)
    }

    fn check(&self, resp: &ureq::http::Response<ureq::Body>, url: &str) -> Result<u16> {
        let status = resp.status().as_u16();
        match status {
            200..=299 => Ok(status),
            // A 403 says this one path is not allowed, not that the account was
            // rejected: it falls through to a plain Http error and the caller
            // decides whether it is a per-item failure or a rejection (#415).
            401 => Err(Error::Auth(format!("{status} {url}"))),
            404 => Err(Error::NotFound(url.to_string())),
            _ => {
                // Honour the server's pacing hint before the caller applies
                // its own exponential backoff (429 rate limit, 503 overload).
                if status == 429 || status == 503 {
                    if let Some(secs) = resp
                        .headers()
                        .get("retry-after")
                        .and_then(|v| v.to_str().ok())
                        .and_then(parse_retry_after)
                    {
                        std::thread::sleep(std::time::Duration::from_secs(secs.min(30)));
                    }
                }
                Err(Error::Http {
                    status,
                    url: url.to_string(),
                    body: String::new(),
                })
            }
        }
    }

    pub fn propfind(&self, url: &str, depth: &str) -> Result<Vec<RemoteEntry>> {
        const BODY: &str = r#"<?xml version="1.0"?><d:propfind xmlns:d="DAV:" xmlns:oc="http://owncloud.org/ns"><d:prop><d:getetag/><d:getcontentlength/><d:getlastmodified/><d:resourcetype/><oc:fileid/><oc:checksums/></d:prop></d:propfind>"#;
        let mut resp = self.request(
            "PROPFIND",
            url,
            &[
                ("Depth", depth),
                ("Content-Type", "application/xml; charset=utf-8"),
            ],
            Some(BODY.as_bytes()),
        )?;
        self.check(&resp, url)?;
        let body = read_listing(resp.body_mut())
            .map_err(|e| Error::Transport(e.to_string()))?
            .ok_or_else(|| {
                Error::Response(format!(
                    "the listing of {url} is larger than {} MiB",
                    MAX_LISTING_BYTES >> 20
                ))
            })?;
        let text = std::str::from_utf8(&body)
            .map_err(|_| Error::Response(format!("the listing of {url} is not UTF-8")))?;
        parse_multistatus(text, if depth == "0" { "" } else { url })
    }

    pub fn get_reader(&self, url: &str) -> Result<Box<dyn Read + Send>> {
        let resp = self.request("GET", url, &[], None)?;
        self.check(&resp, url)?;
        Ok(Box::new(resp.into_body().into_reader()))
    }

    /// GET one byte range (`Range: bytes=start-end`). The status is returned
    /// untouched: 206 means the server honoured the range, 200 means it sent
    /// the whole file and the caller must fall back to a single stream
    /// (issue #272).
    pub fn get_range(&self, url: &str, start: u64, end: u64) -> Result<Fetched> {
        self.fetch(url, &[("Range", &format!("bytes={start}-{end}"))])
    }

    fn fetch(&self, url: &str, headers: &[(&str, &str)]) -> Result<Fetched> {
        let resp = self.request("GET", url, headers, None)?;
        let status = self.check(&resp, url)?;
        let etag = resp
            .headers()
            .get("etag")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        Ok(Fetched {
            reader: Box::new(resp.into_body().into_reader()),
            status,
            etag,
        })
    }

    /// The id of the signed-in user, `None` when it cannot be read.
    pub(crate) fn current_user(&self, base: &str, provider: crate::Provider) -> Option<String> {
        let url = format!("{base}{}", crate::user_id::endpoint(provider));
        let answer = self.fetch(&url, &[("OCS-APIRequest", "true")]);
        let mut body = Vec::new();
        match answer.and_then(|mut a| Ok(a.reader.read_to_end(&mut body)?)) {
            Ok(_) => crate::user_id::parse_or_say(provider, &body),
            Err(e) => {
                log::warn!("user id lookup failed: {e}");
                None
            }
        }
    }

    /// GET that may resume: sends `Range: bytes=<offset>-` when `offset > 0`.
    pub fn get_reader_from(&self, url: &str, offset: u64) -> Result<Fetched> {
        let range;
        let headers: &[(&str, &str)] = if offset > 0 {
            range = format!("bytes={offset}-");
            &[("Range", range.as_str())]
        } else {
            &[]
        };
        self.fetch(url, headers)
    }

    /// `if_match` is the quoted `If-Match` header value to guard an existing
    /// file with, or `None` when there is no known ETag. It is built by the
    /// caller: an empty ETag already became `None` there.
    pub fn put_file(
        &self,
        url: &str,
        path: &Path,
        mtime: Option<i64>,
        checksum: Option<&str>,
        create: bool,
        if_match: Option<&str>,
    ) -> Result<Option<String>> {
        let file = std::fs::File::open(path)?;
        let mtime_s = mtime.map(|m| m.to_string()).unwrap_or_default();
        let mut headers: Vec<(&str, &str)> = Vec::new();
        if !mtime_s.is_empty() {
            headers.push(("X-OC-Mtime", &mtime_s));
        }
        if let Some(cs) = checksum {
            headers.push(("OC-Checksum", cs));
        }
        if create {
            // 412 instead of replacing a file the listing did not show (#357).
            headers.push(("If-None-Match", "*"));
        } else if let Some(etag) = if_match {
            // 412 instead of replacing a version another client saved after
            // the listing (#414).
            headers.push(("If-Match", etag));
        }
        let m = ureq::http::Method::from_bytes(b"PUT").unwrap();
        let mut b = ureq::http::Request::builder()
            .method(m)
            .uri(url)
            .header("Authorization", &self.auth);
        for (k, v) in headers {
            b = b.header(k, v);
        }
        let req = b
            .body(&file)
            .map_err(|e| Error::Config(format!("body: {e}")))?;
        let resp = self.send(req)?;
        let etag = response_etag(&resp);
        self.check(&resp, url)?;
        Ok(etag)
    }

    pub fn put_bytes(&self, url: &str, bytes: &[u8], extra: &[(&str, &str)]) -> Result<u16> {
        let resp = self.request("PUT", url, extra, Some(bytes))?;
        self.check(&resp, url)
    }

    pub fn mkcol(&self, url: &str) -> Result<u16> {
        let resp = self.request("MKCOL", url, &[], None)?;
        match self.check(&resp, url) {
            Ok(s) => Ok(s),
            Err(Error::Http { status: 405, .. }) => Ok(405),
            Err(e) => Err(e),
        }
    }

    pub fn delete(&self, url: &str) -> Result<()> {
        let resp = self.request("DELETE", url, &[], None)?;
        match self.check(&resp, url) {
            Ok(_) => Ok(()),
            Err(Error::NotFound(_)) => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Renames `from` to `to`, never replacing what already has that name. With
    /// `if_match`, only while `from` is still at that (quoted) ETag; not every
    /// server looks at it on a MOVE.
    pub fn move_to(&self, from: &str, to: &str, if_match: Option<&str>) -> Result<u16> {
        let mut headers = vec![("Destination", to), ("Overwrite", "F")];
        headers.extend(if_match.map(|etag| ("If-Match", etag)));
        let resp = self.request("MOVE", from, &headers, None)?;
        self.check(&resp, from)
    }

    pub fn request_raw(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> Result<ureq::http::Response<ureq::Body>> {
        self.request(method, url, headers, body)
    }
}

/// Largest listing accepted, after decompression. An entry takes up to about
/// 1.2 KB, so 200,000 of them fit in one folder (#388).
pub const MAX_LISTING_BYTES: u64 = 256 << 20;
/// An entry is about 45 nodes. These bound the memory taken by a document full
/// of tiny elements or attributes; a real listing has hardly any attributes.
const MAX_XML_NODES: u32 = 12_000_000;
const MAX_XML_ATTRIBUTES: usize = 2_000_000;
const MAX_XML_DEPTH: usize = 64;

/// The whole body, or `None` when it is over [`MAX_LISTING_BYTES`]. The limit
/// of `ureq` itself counts compressed bytes, so it cannot be used for this.
pub fn read_listing(body: &mut ureq::Body) -> std::io::Result<Option<Vec<u8>>> {
    let mut out = Vec::new();
    body.as_reader()
        .take(MAX_LISTING_BYTES + 1)
        .read_to_end(&mut out)?;
    Ok((out.len() as u64 <= MAX_LISTING_BYTES).then_some(out))
}

/// Parse XML that came from a server.
pub fn parse_xml(xml: &str) -> std::result::Result<Document<'_>, String> {
    let (depth, attributes) = shape(xml);
    if depth > MAX_XML_DEPTH {
        return Err("elements are nested too deeply".into());
    }
    // The parser's node limit does not count them.
    if attributes > MAX_XML_ATTRIBUTES {
        return Err("too many attributes".into());
    }
    let options = ParsingOptions {
        nodes_limit: MAX_XML_NODES,
        ..Default::default()
    };
    Document::parse_with_options(xml, options).map_err(|e| e.to_string())
}

/// Deepest element nesting and number of attributes. The parser recurses once
/// per level, so a hostile document would overflow the stack (#389).
fn shape(xml: &str) -> (usize, usize) {
    let bytes = xml.as_bytes();
    let past = |from: usize, end: &str| {
        xml[from..]
            .find(end)
            .map_or(xml.len(), |at| from + at + end.len())
    };
    let (mut i, mut depth, mut deepest, mut attributes) = (0, 0usize, 0, 0);
    while let Some(at) = xml[i..].find('<') {
        i += at;
        let rest = &xml[i..];
        i = if rest.starts_with("<!--") {
            past(i + 4, "-->")
        } else if rest.starts_with("<![CDATA[") {
            past(i + 9, "]]>")
        } else if rest.starts_with("<?") {
            past(i + 2, "?>")
        } else if rest.starts_with("<!") {
            past(i + 2, ">")
        } else if rest.starts_with("</") {
            depth = depth.saturating_sub(1);
            past(i + 2, ">")
        } else {
            // A `>` inside an attribute value does not end the tag.
            let mut quote = None;
            let mut end = i + 1;
            while let Some(&b) = bytes.get(end) {
                match quote {
                    Some(q) if b == q => quote = None,
                    Some(_) => {}
                    None if b == b'"' || b == b'\'' => quote = Some(b),
                    None if b == b'>' => break,
                    None if b == b'=' => attributes += 1,
                    None => {}
                }
                end += 1;
            }
            deepest = deepest.max(depth + 1);
            if bytes.get(end - 1) != Some(&b'/') {
                depth += 1;
            }
            xml.len().min(end + 1)
        };
    }
    (deepest, attributes)
}

/// Entries of a listing. With a `request_url`, every entry has to be inside it
/// and the paths are relative to it. An answer that cannot be trusted as a whole
/// is an error: an entry left out would read as deleted on the server.
pub fn parse_multistatus(xml: &str, request_url: &str) -> Result<Vec<RemoteEntry>> {
    let doc = parse_xml(xml).map_err(Error::Xml)?;
    let broken = |what: &str| Error::Response(format!("{what} ({request_url})"));
    if !doc.root_element().has_tag_name(("DAV:", "multistatus")) {
        return Err(broken("the answer is not a WebDAV listing"));
    }
    let prefix = url_prefix(request_url);
    let prefix = prefix.trim_end_matches('/');
    let mut out = Vec::new();
    let mut responses = 0usize;
    for resp in doc
        .descendants()
        .filter(|n| n.has_tag_name(("DAV:", "response")))
    {
        responses += 1;
        let href = resp
            .descendants()
            .find(|n| n.has_tag_name(("DAV:", "href")))
            .and_then(|n| n.text())
            .map(str::trim)
            .filter(|href| !href.is_empty())
            .ok_or_else(|| broken("a listing entry has no address"))?;
        // `url_prefix` also takes the host off an absolute address.
        let mut path = url_prefix(href);
        if !request_url.is_empty() {
            path = match path.strip_prefix(prefix) {
                Some(rest) if rest.is_empty() || rest.starts_with('/') => rest.to_string(),
                _ => return Err(broken("a listing entry is outside the folder asked for")),
            };
        }
        path = path.trim_start_matches('/').to_string();
        if path.ends_with('/') && !path.is_empty() {
            path.pop();
        }
        if path.is_empty() {
            continue;
        }
        let mut is_dir = false;
        let mut size = 0u64;
        let mut etag = String::new();
        let mut fileid = None;
        let mut mtime = None;
        let mut checksum: Option<String> = None;
        let mut processing = false;
        for propstat in resp
            .descendants()
            .filter(|n| n.has_tag_name(("DAV:", "propstat")))
        {
            let status = propstat
                .descendants()
                .find(|n| n.has_tag_name(("DAV:", "status")))
                .and_then(|n| n.text());
            // OpenCloud lists a file it is still processing with 425 instead
            // of 200. Its properties are already the final ones (#383).
            let too_early = status.is_some_and(|t| t.contains("425"));
            if !too_early && !status.is_none_or(|t| t.contains("200")) {
                continue;
            }
            processing |= too_early;
            for prop in propstat
                .descendants()
                .find(|n| n.has_tag_name(("DAV:", "prop")))
                .into_iter()
                .flat_map(|p| p.children().filter(|c| c.is_element()))
            {
                match prop.tag_name().name() {
                    "getetag" => {
                        etag = prop
                            .text()
                            .unwrap_or_default()
                            .trim()
                            .trim_matches('"')
                            .to_string()
                    }
                    "getcontentlength" => {
                        size = prop.text().unwrap_or_default().trim().parse().unwrap_or(0)
                    }
                    "getlastmodified" => mtime = prop.text().and_then(parse_http_date),
                    "resourcetype" => {
                        is_dir = prop
                            .children()
                            .any(|c| c.has_tag_name(("DAV:", "collection")))
                    }
                    "fileid" => fileid = prop.text().map(|t| t.trim().to_string()),
                    "checksums" => {
                        checksum = prop.text().and_then(|t| {
                            t.split_whitespace().find_map(|c| {
                                c.strip_prefix("SHA1:")
                                    .or_else(|| c.strip_prefix("sha1:"))
                                    .map(|h| h.to_ascii_lowercase())
                            })
                        });
                    }
                    _ => {}
                }
            }
        }
        out.push(RemoteEntry {
            path,
            is_dir,
            size,
            etag,
            checksum,
            fileid,
            mtime,
            processing,
        });
    }
    // A listing of a folder names at least the folder itself.
    if responses == 0 && !request_url.is_empty() {
        return Err(broken("the listing is empty"));
    }
    Ok(out)
}

fn url_prefix(url: &str) -> String {
    if let Some(idx) = url.find("://") {
        let rest = &url[idx + 3..];
        let slash = rest.find('/').map(|i| idx + 3 + i).unwrap_or(url.len());
        percent_decode(&url[slash..])
    } else {
        percent_decode(url)
    }
}

pub fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let hex = |at: usize| bytes.get(at).and_then(|&b| (b as char).to_digit(16));
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if let (Some(high), Some(low)) = (hex(i + 1), hex(i + 2)) {
                out.push((high * 16 + low) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

pub fn percent_encode_path(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for b in value.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

pub fn base64_encode(input: &[u8]) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in input.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            T[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            T[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

pub fn parse_http_date(value: &str) -> Option<i64> {
    let v = value.trim();
    let month = |m: &str| {
        [
            "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
        ]
        .iter()
        .position(|x| x.eq_ignore_ascii_case(m))
        .map(|i| i as i64 + 1)
    };
    let parts: Vec<&str> = v.split_whitespace().collect();
    if parts.len() < 5 {
        return None;
    }
    let day: i64 = parts[1].parse().ok()?;
    let mon = month(parts[2])?;
    let year: i64 = parts[3].parse().ok()?;
    let hms: Vec<&str> = parts[4].split(':').collect();
    let h: i64 = hms.first()?.parse().ok()?;
    let m: i64 = hms.get(1)?.parse().ok()?;
    let s: i64 = hms.get(2)?.parse().ok()?;
    // Far outside these the arithmetic below overflows.
    let valid = (1..=9999).contains(&year)
        && (1..=31).contains(&day)
        && (0..24).contains(&h)
        && (0..60).contains(&m)
        && (0..=60).contains(&s);
    if !valid {
        return None;
    }
    Some(days_from_civil(year, mon, day) * 86400 + h * 3600 + m * 60 + s)
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

pub fn now_epoch() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tls_tests {
    use super::*;

    /// Regression: ureq is built with `rustls-no-provider`, so building an
    /// agent without explicit root certs panics with "WebPki is disabled".
    /// HTTPS with a real CA must work without the insecure flag.
    #[test]
    fn default_tls_configuration_builds_an_agent() {
        let opts = HttpOptions {
            base_url: "https://hub.example.com".to_string(),
            username: "user".to_string(),
            password: "secret".to_string(),
            trust_invalid_certificates: false,
            proxy: None,
            timeout: Duration::from_secs(5),
        };
        HttpClient::new(&opts).expect("agent with native root certs");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = r#"<?xml version="1.0"?>
<d:multistatus xmlns:d="DAV:" xmlns:s="http://sabredav.org/ns" xmlns:oc="http://owncloud.org/ns">
<d:response><d:href>/remote.php/dav/files/admin/</d:href><d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype><d:getetag>&quot;abc&quot;</d:getetag></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>
<d:response><d:href>/remote.php/dav/files/admin/Docs/</d:href><d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype><d:getetag>&quot;def&quot;</d:getetag><oc:fileid>7</oc:fileid></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>
<d:response><d:href>/remote.php/dav/files/admin/Docs/a%20b.txt</d:href><d:propstat><d:prop><d:resourcetype/><d:getetag>&quot;ghi&quot;</d:getetag><d:getcontentlength>12</d:getcontentlength><d:getlastmodified>Wed, 04 Nov 2026 22:47:17 GMT</d:getlastmodified><oc:fileid>9</oc:fileid></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat>
<d:propstat><d:prop><oc:checksums/></d:prop><d:status>HTTP/1.1 404 Not Found</d:status></d:propstat></d:response>
</d:multistatus>"#;

    #[test]
    fn parses_nextcloud_multistatus() {
        let url = "http://127.0.0.1:8081/remote.php/dav/files/admin/";
        let entries = parse_multistatus(FIXTURE, url).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].path, "Docs");
        assert!(entries[0].is_dir);
        assert_eq!(entries[0].fileid.as_deref(), Some("7"));
        let file = &entries[1];
        assert_eq!(file.path, "Docs/a b.txt");
        assert!(!file.is_dir);
        assert_eq!(file.size, 12);
        assert_eq!(file.etag, "ghi");
        let mtime = file.mtime.expect("mtime parsed");
        assert!(
            mtime > 1_700_000_000 && mtime < 1_900_000_000,
            "mtime {mtime}"
        );
    }

    #[test]
    fn percent_roundtrip() {
        let enc = percent_encode_path("/Docs/a b/ñ.txt");
        assert_eq!(enc, "/Docs/a%20b/%C3%B1.txt");
        assert_eq!(percent_decode(&enc), "/Docs/a b/ñ.txt");
    }

    #[test]
    fn base64_matches_reference() {
        assert_eq!(base64_encode(b"admin:pass"), "YWRtaW46cGFzcw==");
        assert_eq!(base64_encode(b"a"), "YQ==");
        assert_eq!(base64_encode(b"ab"), "YWI=");
    }
}

/// Parse a `Retry-After` header in its delay-seconds form. HTTP-date form is
/// ignored on purpose: servers that send it are rare and the caller's backoff
/// already covers that case.
pub fn parse_retry_after(value: &str) -> Option<u64> {
    value.trim().parse::<u64>().ok()
}

#[cfg(test)]
mod retry_after_tests {
    use super::parse_retry_after;

    #[test]
    fn parses_delay_seconds() {
        assert_eq!(parse_retry_after("5"), Some(5));
        assert_eq!(parse_retry_after(" 12 "), Some(12));
    }

    #[test]
    fn ignores_http_dates_and_garbage() {
        assert_eq!(parse_retry_after("Wed, 21 Oct 2015 07:28:00 GMT"), None);
        assert_eq!(parse_retry_after(""), None);
    }
}
