//! OpenCloud TUS uploads against a fake server that reads `Upload-Metadata`
//! the way reva does: base64-decoded values, the filename used literally.

use native_engine::http::{percent_encode_path, HttpClient, HttpOptions};
use native_engine::transfer::{sha1_hex_bytes, upload};
use native_engine::{CancelToken, Engine, EngineConfig, NullSink, Provider, SyncSummary};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const PREFIX: &str = "/dav/spaces/space";
const TUS_PREFIX: &str = "/__tus/";
const MODIFIED: &str = "Sun, 06 Nov 1994 08:49:37 GMT";
const MODIFIED_EPOCH: i64 = 784_111_777;
const SERVER_MAX_CHUNK: usize = 10_000_000;

#[derive(Clone)]
struct Node {
    content: Option<Vec<u8>>,
    etag: u64,
    id: u64,
    mtime: i64,
    checksum: Option<String>,
}

struct Upload {
    path: String,
    length: usize,
    data: Vec<u8>,
    mtime: i64,
    checksum: Option<String>,
}

struct State {
    nodes: BTreeMap<String, Node>,
    uploads: BTreeMap<u64, Upload>,
    next_upload: u64,
    clock: u64,
    post_count: usize,
    patch_count: usize,
    patch_lengths: Vec<usize>,
    empty_patch_count: usize,
    patch_fail_after: Option<usize>,
    truncate_on_post: Option<PathBuf>,
    /// Answer the next TUS creation POST with this status (failure injection).
    post_status: Option<u16>,
    refused_posts: usize,
    refused_patches: usize,
    /// Answer every TUS PATCH with this status (failure injection).
    patch_status: Option<u16>,
    /// Store the next finished upload and hang up without an answer.
    lose_answer: bool,
    hang_up: bool,
}

impl Default for State {
    fn default() -> Self {
        Self {
            nodes: BTreeMap::new(),
            uploads: BTreeMap::new(),
            next_upload: 1,
            clock: 0,
            post_count: 0,
            patch_count: 0,
            patch_lengths: Vec::new(),
            empty_patch_count: 0,
            patch_fail_after: None,
            truncate_on_post: None,
            post_status: None,
            refused_posts: 0,
            refused_patches: 0,
            patch_status: None,
            lose_answer: false,
            hang_up: false,
        }
    }
}

struct Response {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Response {
    fn empty(status: u16) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    fn with_header(mut self, name: &str, value: impl Into<String>) -> Self {
        self.headers.push((name.to_string(), value.into()));
        self
    }

    fn body(status: u16, body: impl Into<Vec<u8>>) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: body.into(),
        }
    }
}

fn parent(path: &str) -> String {
    path.rsplit_once('/')
        .map(|(dir, _)| dir.to_string())
        .unwrap_or_default()
}

fn rel_from_target(target: &str) -> Option<String> {
    let rest = target.strip_prefix(PREFIX)?;
    if !rest.is_empty() && !rest.starts_with('/') {
        return None;
    }
    Some(rest.trim_matches('/').to_string())
}

fn base64_decode(value: &str) -> Option<Vec<u8>> {
    let bytes = value.as_bytes();
    if bytes.len() % 4 != 0 {
        return None;
    }
    let mut out = Vec::new();
    let mut buffer = 0u32;
    let mut bits = 0u32;
    for (index, &byte) in bytes.iter().enumerate() {
        if byte == b'=' {
            if index + 2 < bytes.len() {
                return None;
            }
            break;
        }
        let digit = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        buffer = (buffer << 6) | u32::from(digit);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
        }
    }
    Some(out)
}

fn parse_metadata(header: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for element in header.split(',') {
        let element = element.trim();
        let mut parts = element.split(' ');
        let key = parts.next().unwrap_or("");
        if key.is_empty() {
            continue;
        }
        let Some(encoded) = parts.next() else {
            out.insert(key.to_string(), String::new());
            continue;
        };
        if parts.next().is_some() {
            continue;
        }
        let Some(decoded) = base64_decode(encoded) else {
            continue;
        };
        out.insert(
            key.to_string(),
            String::from_utf8_lossy(&decoded).to_string(),
        );
    }
    out
}

impl State {
    fn touch(&mut self, path: &str) {
        self.clock += 1;
        let etag = self.clock;
        let mut current = path.to_string();
        loop {
            if let Some(node) = self.nodes.get_mut(&current) {
                node.etag = etag;
            }
            if current.is_empty() {
                break;
            }
            current = parent(&current);
        }
    }

    fn put(&mut self, path: &str, content: Option<Vec<u8>>, mtime: i64, checksum: Option<String>) {
        self.clock += 1;
        let id = self.nodes.get(path).map_or(self.clock, |node| node.id);
        self.nodes.insert(
            path.to_string(),
            Node {
                content,
                etag: 0,
                id,
                mtime,
                checksum,
            },
        );
        self.touch(path);
    }
}

struct OpenCloudServer {
    url: String,
    state: Arc<Mutex<State>>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl OpenCloudServer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let state = Arc::new(Mutex::new(State::default()));
        state.lock().unwrap().put("", None, MODIFIED_EPOCH, None);
        let stop = Arc::new(AtomicBool::new(false));
        let (shared, stopped) = (Arc::clone(&state), Arc::clone(&stop));
        let thread = std::thread::spawn(move || {
            for stream in listener.incoming() {
                if stopped.load(Ordering::SeqCst) {
                    break;
                }
                let shared = Arc::clone(&shared);
                std::thread::spawn(move || serve(stream.unwrap(), &shared));
            }
        });
        Self {
            url,
            state,
            stop,
            thread: Some(thread),
        }
    }

    fn seed(&self, path: &str, content: &str, mtime: i64) {
        self.state
            .lock()
            .unwrap()
            .put(path, Some(content.as_bytes().to_vec()), mtime, None);
    }

    fn exists(&self, path: &str) -> bool {
        self.state.lock().unwrap().nodes.contains_key(path)
    }

    fn size(&self, path: &str) -> Option<usize> {
        self.state
            .lock()
            .unwrap()
            .nodes
            .get(path)
            .and_then(|node| node.content.as_ref().map(Vec::len))
    }

    fn read(&self, path: &str) -> Option<String> {
        let state = self.state.lock().unwrap();
        let content = state.nodes.get(path)?.content.clone()?;
        String::from_utf8(content).ok()
    }

    fn mtime(&self, path: &str) -> Option<i64> {
        self.state.lock().unwrap().nodes.get(path).map(|n| n.mtime)
    }

    fn checksum(&self, path: &str) -> Option<String> {
        self.state
            .lock()
            .unwrap()
            .nodes
            .get(path)
            .and_then(|n| n.checksum.clone())
    }

    fn set_patch_fail_after(&self, bytes: usize) {
        self.state.lock().unwrap().patch_fail_after = Some(bytes);
    }

    fn fail_post(&self, status: u16) {
        self.state.lock().unwrap().post_status = Some(status);
    }

    fn fail_patch(&self, status: u16) {
        self.state.lock().unwrap().patch_status = Some(status);
    }

    fn truncate_local_on_post(&self, path: PathBuf) {
        self.state.lock().unwrap().truncate_on_post = Some(path);
    }

    fn post_count(&self) -> usize {
        self.state.lock().unwrap().post_count
    }

    fn patch_count(&self) -> usize {
        self.state.lock().unwrap().patch_count
    }

    fn patch_lengths(&self) -> Vec<usize> {
        self.state.lock().unwrap().patch_lengths.clone()
    }

    fn empty_patch_count(&self) -> usize {
        self.state.lock().unwrap().empty_patch_count
    }
}

impl Drop for OpenCloudServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.url.trim_start_matches("http://"));
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn serve(mut stream: TcpStream, shared: &Mutex<State>) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut line = String::new();
    if reader.read_line(&mut line).unwrap_or(0) == 0 {
        return;
    }
    let mut words = line.split_whitespace();
    let method = words.next().unwrap().to_string();
    let raw_target = words.next().unwrap_or("/").to_string();
    let target = native_engine::http::percent_decode(&raw_target);
    let mut headers = BTreeMap::new();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let Some((name, value)) = line.trim_end().split_once(':') else {
            break;
        };
        headers.insert(name.to_lowercase(), value.trim().to_string());
    }
    let mut body = Vec::new();
    if let Some(length) = headers.get("content-length") {
        body.resize(length.parse().unwrap(), 0);
        reader.read_exact(&mut body).unwrap();
    }
    let response = respond(
        &mut shared.lock().unwrap(),
        &method,
        &target,
        &headers,
        body,
    );
    if std::mem::take(&mut shared.lock().unwrap().hang_up) {
        return;
    }
    let mut out = format!(
        "HTTP/1.1 {} Test\r\nContent-Length: {}\r\nConnection: close\r\n",
        response.status,
        response.body.len()
    );
    for (name, value) in &response.headers {
        out.push_str(&format!("{name}: {value}\r\n"));
    }
    out.push_str("\r\n");
    let _ = stream.write_all(out.as_bytes());
    if method != "HEAD" {
        let _ = stream.write_all(&response.body);
    }
}

fn propfind_xml(state: &State, rel: &str, deep: bool) -> Option<String> {
    let node = state.nodes.get(rel)?;
    if node.content.is_some() {
        return None;
    }
    let mut xml = String::from(
        "<?xml version=\"1.0\"?><d:multistatus xmlns:d=\"DAV:\" xmlns:oc=\"http://owncloud.org/ns\">",
    );
    for (name, node) in &state.nodes {
        let include = name == rel || (deep && parent(name) == rel && name != rel);
        if !include {
            continue;
        }
        let href = if name.is_empty() {
            format!("{PREFIX}/")
        } else {
            format!("{PREFIX}/{}", percent_encode_path(name))
        };
        let (slash, kind) = match &node.content {
            Some(content) => (
                "",
                format!(
                    "<d:resourcetype/><d:getcontentlength>{}</d:getcontentlength>",
                    content.len()
                ),
            ),
            None => (
                "/",
                "<d:resourcetype><d:collection/></d:resourcetype>".to_string(),
            ),
        };
        xml.push_str(&format!(
            "<d:response><d:href>{href}{slash}</d:href><d:propstat><d:prop>\
             <d:getetag>\"e{}\"</d:getetag><d:getlastmodified>{MODIFIED}</d:getlastmodified>\
             <oc:fileid>{}</oc:fileid>{kind}</d:prop>\
             <d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>",
            node.etag, node.id
        ));
    }
    xml.push_str("</d:multistatus>");
    Some(xml)
}

fn respond(
    state: &mut State,
    method: &str,
    target: &str,
    headers: &BTreeMap<String, String>,
    body: Vec<u8>,
) -> Response {
    if let Some(id) = target.strip_prefix(TUS_PREFIX) {
        let Ok(id) = id.trim_matches('/').parse::<u64>() else {
            return Response::empty(404);
        };
        return match method {
            "HEAD" => match state.uploads.get(&id) {
                Some(upload) => Response::empty(200)
                    .with_header("Tus-Resumable", "1.0.0")
                    .with_header("Upload-Offset", upload.data.len().to_string()),
                None => Response::empty(404),
            },
            "PATCH" => {
                if let Some(status) = state.patch_status {
                    state.refused_patches += 1;
                    return Response::empty(status);
                }
                let Some(expected) = headers
                    .get("upload-offset")
                    .and_then(|value| value.parse::<usize>().ok())
                else {
                    return Response::empty(400);
                };
                state.patch_count += 1;
                state.patch_lengths.push(body.len());
                if body.is_empty() {
                    state.empty_patch_count += 1;
                    return Response::empty(400);
                }
                let Some(upload) = state.uploads.get_mut(&id) else {
                    return Response::empty(404);
                };
                if expected != upload.data.len() {
                    return Response::empty(409);
                }
                if let Some(cut) = state.patch_fail_after.take() {
                    let cut = cut.min(body.len());
                    upload.data.extend_from_slice(&body[..cut]);
                    return Response::empty(500)
                        .with_header("Upload-Offset", upload.data.len().to_string());
                }
                if upload.data.len() + body.len() > upload.length {
                    return Response::empty(413);
                }
                upload.data.extend_from_slice(&body);
                let offset = upload.data.len();
                let finished = offset == upload.length;
                if finished {
                    let upload = state.uploads.remove(&id).unwrap();
                    let id_number = state.clock + 1;
                    let existing_id = state
                        .nodes
                        .get(&upload.path)
                        .map_or(id_number, |node| node.id);
                    state.nodes.insert(
                        upload.path.clone(),
                        Node {
                            content: Some(upload.data),
                            etag: 0,
                            id: existing_id,
                            mtime: upload.mtime,
                            checksum: upload.checksum,
                        },
                    );
                    state.touch(&upload.path);
                    state.hang_up = std::mem::take(&mut state.lose_answer);
                }
                Response::empty(204)
                    .with_header("Tus-Resumable", "1.0.0")
                    .with_header("Upload-Offset", offset.to_string())
            }
            _ => Response::empty(405),
        };
    }

    let Some(rel) = rel_from_target(target) else {
        return Response::empty(404);
    };

    match method {
        "PROPFIND" => {
            let deep = headers.get("depth").map(String::as_str) == Some("1");
            match propfind_xml(state, &rel, deep) {
                Some(xml) => Response::body(207, xml),
                None => Response::empty(404),
            }
        }
        "GET" => {
            let Some(node) = state.nodes.get(&rel) else {
                return Response::empty(404);
            };
            match &node.content {
                Some(content) => Response::body(200, content.clone()),
                None => Response::empty(405),
            }
        }
        "MKCOL" => {
            if state.nodes.contains_key(&rel) {
                return Response::empty(405);
            }
            let parent_exists = rel.is_empty()
                || state
                    .nodes
                    .get(&parent(&rel))
                    .is_some_and(|node| node.content.is_none());
            if !parent_exists {
                return Response::empty(409);
            }
            state.put(&rel, None, MODIFIED_EPOCH, None);
            Response::empty(201)
        }
        "POST" => {
            if let Some(status) = state.post_status {
                state.refused_posts += 1;
                return Response::empty(status);
            }
            if headers.get("tus-resumable").map(String::as_str) != Some("1.0.0") {
                return Response::empty(412);
            }
            let Some(length) = headers
                .get("upload-length")
                .and_then(|value| value.parse::<usize>().ok())
            else {
                return Response::empty(412);
            };
            let meta = headers
                .get("upload-metadata")
                .map(|value| parse_metadata(value))
                .unwrap_or_default();
            let Some(filename) = meta.get("filename").filter(|name| !name.is_empty()) else {
                return Response::empty(400);
            };
            let path = filename.trim_start_matches('/').to_string();
            // If-Match: refuse to replace a version that changed since the
            // listing (#414). reva compares the ETag with the quotes included.
            if let Some(expected) = headers.get("if-match") {
                let current = state
                    .nodes
                    .get(&path)
                    .map(|node| format!("\"e{}\"", node.etag));
                if current.as_deref() != Some(expected.as_str()) {
                    return Response::empty(412);
                }
            }
            let parent_ok = match path.rsplit_once('/') {
                Some((dir, _)) => state
                    .nodes
                    .get(dir)
                    .is_some_and(|node| node.content.is_none()),
                None => true,
            };
            if !parent_ok {
                return Response::empty(412);
            }
            let mtime = meta
                .get("mtime")
                .and_then(|value| value.parse::<i64>().ok())
                .unwrap_or(0);
            let checksum = meta.get("checksum").and_then(|value| {
                value
                    .split_once(' ')
                    .map(|(algorithm, digest)| format!("{} {digest}", algorithm.to_lowercase()))
            });
            state.post_count += 1;
            let upload_id = state.next_upload;
            state.next_upload += 1;
            state.uploads.insert(
                upload_id,
                Upload {
                    path,
                    length,
                    data: Vec::new(),
                    mtime,
                    checksum,
                },
            );
            if let Some(local) = state.truncate_on_post.take() {
                let _ = std::fs::write(local, b"");
            }
            Response::empty(201)
                .with_header("Tus-Resumable", "1.0.0")
                .with_header("Location", format!("{TUS_PREFIX}{upload_id}"))
        }
        _ => Response::empty(405),
    }
}

fn config(server: &OpenCloudServer, root: &Path) -> EngineConfig {
    let mut cfg = EngineConfig::new(
        Provider::OpenCloud,
        server.url.clone(),
        "user",
        "secret",
        root,
        "",
    );
    cfg.space_id = Some("space".into());
    cfg.chunk_threshold = 1;
    cfg.max_retries = 0;
    cfg
}

fn sync(server: &OpenCloudServer, root: &Path) -> SyncSummary {
    Engine::new(config(server, root))
        .run(&NullSink, &CancelToken::new())
        .unwrap()
}

fn set_mtime(path: &Path, mtime: i64) {
    filetime::set_file_mtime(path, filetime::FileTime::from_unix_time(mtime, 0)).unwrap();
}

fn direct_upload(
    server: &OpenCloudServer,
    local: &Path,
    rel: &str,
    mtime: i64,
    max_retries: u32,
) -> native_engine::Result<Option<String>> {
    let client = HttpClient::new(&HttpOptions {
        base_url: server.url.clone(),
        username: "user".into(),
        password: "secret".into(),
        trust_invalid_certificates: false,
        proxy: None,
        timeout: Duration::from_secs(30),
    })
    .unwrap();
    let space_root = format!("{}/dav/spaces/space", server.url);
    let dest_url = format!("{space_root}/{}", percent_encode_path(rel));
    upload(
        &client,
        local,
        &dest_url,
        Provider::OpenCloud,
        &space_root,
        &space_root,
        mtime,
        None,
        1,
        max_retries,
        &CancelToken::new(),
        &NullSink,
        rel,
        &|_| Ok(()),
    )
}

/// #420: a new TUS file with a space and an accent keeps its own name, and
/// the next run has nothing left to upload or download.
#[test]
fn new_tus_file_keeps_its_name_on_opencloud() {
    let server = OpenCloudServer::start();
    let temp = tempfile::tempdir().unwrap();
    let local = temp.path().join("my vídeo.mp4");
    std::fs::write(&local, b"video content").unwrap();
    set_mtime(&local, 1_700_000_000);

    let first = sync(&server, temp.path());
    assert_eq!((first.uploaded, first.downloaded, first.errors), (1, 0, 0));
    assert_eq!(
        server.read("my vídeo.mp4").as_deref(),
        Some("video content")
    );
    assert!(!server.exists("my%20v%C3%ADdeo.mp4"));
    assert_eq!(server.mtime("my vídeo.mp4"), Some(1_700_000_000));
    let expected = format!("sha1 {}", sha1_hex_bytes(b"video content"));
    assert_eq!(
        server.checksum("my vídeo.mp4").as_deref(),
        Some(expected.as_str())
    );

    let second = sync(&server, temp.path());
    assert_eq!(
        (
            second.downloaded,
            second.uploaded,
            second.deleted_local,
            second.deleted_remote,
            second.conflicts,
            second.errors
        ),
        (0, 0, 0, 0, 0, 0)
    );
    assert!(!temp.path().join("my%20v%C3%ADdeo.mp4").exists());
}

/// #420: editing a TUS file that already exists updates the right name on the
/// server, so the edit survives instead of landing in an encoded copy.
#[test]
fn edited_tus_file_updates_its_name_on_opencloud() {
    let name = "nota final á.txt";
    let server = OpenCloudServer::start();
    server.seed(name, "old", MODIFIED_EPOCH);
    let temp = tempfile::tempdir().unwrap();

    let first = sync(&server, temp.path());
    assert_eq!((first.downloaded, first.uploaded, first.errors), (1, 0, 0));

    let local = temp.path().join(name);
    std::fs::write(&local, b"new content").unwrap();
    set_mtime(&local, MODIFIED_EPOCH + 120);
    let second = sync(&server, temp.path());
    assert_eq!(
        (second.downloaded, second.uploaded, second.errors),
        (0, 1, 0)
    );
    assert_eq!(server.read(name).as_deref(), Some("new content"));
    assert!(!server.exists("nota%20final%20%C3%A1.txt"));
    assert_eq!(server.mtime(name), Some(MODIFIED_EPOCH + 120));
    assert_eq!(
        std::fs::read_to_string(&local).unwrap(),
        "new content",
        "the local edit must survive"
    );

    let third = sync(&server, temp.path());
    assert_eq!(
        (
            third.downloaded,
            third.uploaded,
            third.deleted_local,
            third.deleted_remote,
            third.conflicts,
            third.errors
        ),
        (0, 0, 0, 0, 0, 0)
    );
}

/// Writes a newer version on the server the moment the TUS upload of
/// `race.txt` starts, after the listing but before the creation POST (#414).
struct ChangeBeforeTusUpload<'a>(&'a OpenCloudServer);

impl native_engine::ProgressSink for ChangeBeforeTusUpload<'_> {
    fn event(&self, p: native_engine::Progress) {
        if p.action == "upload"
            && p.path == "race.txt"
            && p.bytes_done == 0
            && self.0.read("race.txt").as_deref() == Some("base")
        {
            self.0.seed("race.txt", "theirs", MODIFIED_EPOCH + 240);
        }
    }
}

/// #414: a TUS upload is guarded by the listed ETag on its creation POST, so a
/// version another client saved after the listing survives.
#[test]
fn tus_upload_does_not_replace_a_version_saved_after_listing() {
    let server = OpenCloudServer::start();
    server.seed("race.txt", "base", MODIFIED_EPOCH);
    let temp = tempfile::tempdir().unwrap();

    let first = sync(&server, temp.path());
    assert_eq!((first.downloaded, first.uploaded, first.errors), (1, 0, 0));

    let local = temp.path().join("race.txt");
    std::fs::write(&local, b"mine").unwrap();
    set_mtime(&local, MODIFIED_EPOCH + 120);

    let second = Engine::new(config(&server, temp.path()))
        .run(&ChangeBeforeTusUpload(&server), &CancelToken::new())
        .unwrap();

    assert_eq!(
        (second.downloaded, second.uploaded, second.errors),
        (0, 0, 1)
    );
    assert_eq!(server.read("race.txt").as_deref(), Some("theirs"));

    let third = sync(&server, temp.path());
    assert_eq!(third.conflicts, 1);
    assert_eq!(server.read("race.txt").as_deref(), Some("theirs"));
}

/// A retry keeps the upload URL and resumes from the offset the server has.
#[test]
fn tus_retry_reuses_the_upload_url() {
    let server = OpenCloudServer::start();
    server.set_patch_fail_after(2);
    let temp = tempfile::tempdir().unwrap();
    let local = temp.path().join("retry.bin");
    std::fs::write(&local, b"abcde").unwrap();
    set_mtime(&local, 1_700_000_000);

    direct_upload(&server, &local, "retry.bin", 1_700_000_000, 1).unwrap();

    assert_eq!(server.post_count(), 1, "one upload URL for the whole run");
    assert_eq!(server.patch_count(), 2, "the failed chunk is sent again");
    assert_eq!(server.read("retry.bin").as_deref(), Some("abcde"));
}

/// If the file shrinks during the upload, reading nothing is an error and no
/// empty PATCH is sent.
#[test]
fn tus_empty_read_is_an_error() {
    let server = OpenCloudServer::start();
    let temp = tempfile::tempdir().unwrap();
    let local = temp.path().join("shrunk.bin");
    std::fs::write(&local, b"0123456789").unwrap();
    set_mtime(&local, 1_700_000_000);
    server.truncate_local_on_post(local.clone());

    let result = direct_upload(&server, &local, "shrunk.bin", 1_700_000_000, 0);

    assert!(result.is_err());
    assert_eq!(
        server.empty_patch_count(),
        0,
        "an empty read must not become an empty PATCH"
    );
}

/// TUS chunks stay within the 10,000,000 bytes the server announces.
#[test]
fn tus_chunks_respect_the_server_limit() {
    let server = OpenCloudServer::start();
    let temp = tempfile::tempdir().unwrap();
    let local = temp.path().join("big.bin");
    let size = SERVER_MAX_CHUNK + 1;
    std::fs::write(&local, vec![7u8; size]).unwrap();
    set_mtime(&local, 1_700_000_000);

    direct_upload(&server, &local, "big.bin", 1_700_000_000, 0).unwrap();

    let chunks = server.patch_lengths();
    assert_eq!(chunks, vec![SERVER_MAX_CHUNK, 1]);
    assert!(chunks.iter().all(|&length| length <= SERVER_MAX_CHUNK));
    assert_eq!(server.size("big.bin"), Some(size));
}

/// #415: a 403 on the TUS creation POST means this one upload is not allowed,
/// not that the account was rejected.
#[test]
fn a_forbidden_tus_create_is_a_per_item_failure() {
    let server = OpenCloudServer::start();
    server.fail_post(403);
    let temp = tempfile::tempdir().unwrap();
    let local = temp.path().join("f.bin");
    std::fs::write(&local, b"abc").unwrap();

    let result = direct_upload(&server, &local, "f.bin", MODIFIED_EPOCH, 0);

    match result {
        Err(native_engine::Error::Http { status: 403, .. }) => {}
        other => panic!("expected a 403 per-item failure, got {other:?}"),
    }
}

/// #415: a 401 on the TUS creation POST is a rejection.
#[test]
fn an_unauthorized_tus_create_is_a_rejection() {
    let server = OpenCloudServer::start();
    server.fail_post(401);
    let temp = tempfile::tempdir().unwrap();
    let local = temp.path().join("f.bin");
    std::fs::write(&local, b"abc").unwrap();

    let result = direct_upload(&server, &local, "f.bin", MODIFIED_EPOCH, 0);

    assert!(
        matches!(result, Err(native_engine::Error::Auth(_))),
        "{result:?}"
    );
}

/// #415: a 401 in a later TUS PATCH is a lost session, so it must end the run
/// as a rejection instead of being retried as an ordinary chunk error.
#[test]
fn an_unauthorized_tus_patch_is_a_rejection() {
    let server = OpenCloudServer::start();
    server.fail_patch(401);
    let temp = tempfile::tempdir().unwrap();
    let local = temp.path().join("f.bin");
    std::fs::write(&local, b"abc").unwrap();

    let result = direct_upload(&server, &local, "f.bin", MODIFIED_EPOCH, 0);

    assert!(
        matches!(result, Err(native_engine::Error::Auth(_))),
        "{result:?}"
    );
}

/// The server stored the file, and neither an ETag nor, with a cut, any answer
/// came back. Only the contents tell it from a file of someone else (#382).
#[test]
fn a_tus_upload_without_an_etag_is_known_by_its_contents() {
    for lost in [false, true] {
        for edited_again in [false, true] {
            for theirs in [false, true] {
                let case = format!("lost: {lost}, edited: {edited_again}, theirs: {theirs}");
                let root = tempfile::tempdir().unwrap();
                let server = OpenCloudServer::start();
                let file = root.path().join("a.txt");
                std::fs::write(&file, "mine!!").unwrap();
                set_mtime(&file, MODIFIED_EPOCH);
                server.state.lock().unwrap().lose_answer = lost;
                let _ =
                    Engine::new(config(&server, root.path())).run(&NullSink, &CancelToken::new());
                assert_eq!(server.read("a.txt").as_deref(), Some("mine!!"), "{case}");
                if theirs {
                    server.seed("a.txt", "theirs", MODIFIED_EPOCH);
                }
                let mine = if edited_again {
                    "again, longer"
                } else {
                    "mine!!"
                };
                if edited_again {
                    std::fs::write(&file, mine).unwrap();
                    set_mtime(&file, MODIFIED_EPOCH + 60);
                }
                sync(&server, root.path());
                sync(&server, root.path());
                let copies: Vec<_> = std::fs::read_dir(root.path())
                    .unwrap()
                    .map(|entry| entry.unwrap().path())
                    .filter(|path| path.to_string_lossy().contains("conflicted"))
                    .collect();
                let winner = if theirs { "theirs" } else { mine };
                assert_eq!(server.read("a.txt").as_deref(), Some(winner), "{case}");
                assert_eq!(std::fs::read_to_string(&file).unwrap(), winner, "{case}");
                assert_eq!(copies.len(), usize::from(theirs), "{case}");
                for copy in copies {
                    assert_eq!(std::fs::read_to_string(copy).unwrap(), mine, "{case}");
                }
            }
        }
    }
}

/// #391: a full quota is asked once, however many retries there are.
#[test]
fn a_full_quota_is_not_retried_by_tus() {
    for patch in [false, true] {
        let server = OpenCloudServer::start();
        if patch {
            server.fail_patch(507);
        } else {
            server.fail_post(507);
        }
        let temp = tempfile::tempdir().unwrap();
        let local = temp.path().join("f.bin");
        std::fs::write(&local, b"abc").unwrap();

        let result = direct_upload(&server, &local, "f.bin", MODIFIED_EPOCH, 2);

        assert!(
            matches!(&result, Err(e) if e.is_over_quota()),
            "{patch} {result:?}"
        );
        let state = server.state.lock().unwrap();
        assert_eq!(state.post_count + state.refused_posts, 1, "{patch}");
        assert_eq!(state.refused_patches, usize::from(patch), "{patch}");
    }
}

/// #391: reva reads a negative date as a number without sign and fails.
#[test]
fn tus_sends_no_date_the_server_cannot_store() {
    for date in [-5, 86_400] {
        let server = OpenCloudServer::start();
        let temp = tempfile::tempdir().unwrap();
        let local = temp.path().join("old.txt");
        std::fs::write(&local, b"old").unwrap();
        set_mtime(&local, date);
        for uploaded in [1, 0] {
            let summary = sync(&server, temp.path());
            assert_eq!((summary.errors, summary.uploaded), (0, uploaded));
            assert_eq!(summary.downloaded, 0);
        }
        // What the fake server stores when none came.
        assert_eq!(server.mtime("old.txt"), Some(0));
    }
}
