//! An in-memory WebDAV server with Nextcloud's ETag rules (a change moves the
//! ETag of every ancestor) and injectable failures, so whole engine runs can
//! be tested without a real server.
#![allow(dead_code)] // every test binary uses a different part of it

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

const USER_ENDPOINT: &str = "/ocs/v2.php/cloud/user";
const GRAPH_ENDPOINT: &str = "/graph/v1.0/me";
/// `getlastmodified` of every file, unless told otherwise.
pub const MODIFIED_EPOCH: i64 = 784_111_777;

struct Node {
    content: Option<Vec<u8>>,
    etag: u64,
    id: u64,
    mtime: i64,
    /// Listed instead of `mtime`, whatever it says.
    modified: Option<String>,
    processing: bool,
}

struct Failure {
    method: &'static str,
    path: String,
    status: u16,
    left: usize,
}

struct Hook {
    method: &'static str,
    path: String,
    run: Box<dyn FnOnce() + Send>,
}

/// A whole HTTP response, sent as it is.
struct Canned {
    method: &'static str,
    path: String,
    response: Vec<u8>,
    /// Wait between the five pieces the response is sent in.
    pause: std::time::Duration,
}

#[derive(Default)]
struct State {
    /// The user id. Paths of any other user answer 404, as Nextcloud does
    /// since 35.0.4 even when the other name is this user's email (#380).
    user: String,
    /// How the user endpoint answers, and how often it was asked.
    user_status: u16,
    user_lookups: usize,
    /// What it answers instead of the user, with a 200.
    user_answer: Option<String>,
    /// The folders of other users are there and empty, without an ETag, as the
    /// `RootCollection` of Nextcloud shows them.
    others_look_empty: bool,
    /// Answer as OpenCloud, with this space as the personal one.
    space: Option<String>,
    /// Chunks of unfinished uploads, by `<transfer>/<chunk>`.
    chunks: BTreeMap<String, Vec<u8>>,
    canned: Vec<Canned>,
    nodes: BTreeMap<String, Node>,
    clock: u64,
    failures: Vec<Failure>,
    hooks: Vec<Hook>,
    log: Vec<String>,
    /// How long each PROPFIND takes, and how many overlapped at most.
    delay: std::time::Duration,
    listing: usize,
    peak: usize,
    pace: Option<Pace>,
    /// How long a PUT waits for its answer.
    answer_delay: std::time::Duration,
    /// A MOVE gives the file a new ETag.
    moves_change_etags: bool,
    /// A change only moves the ETag of the entry and of its folder.
    etags_stay_below: bool,
    /// Files keep the date sent with them, as on a real server.
    keeps_dates: bool,
    /// An upload is answered without its ETag.
    hides_upload_etags: bool,
    /// An upload stays in post-processing until told otherwise.
    processes_uploads: bool,
    /// How every PROPFIND is answered once a file has been uploaded.
    listings_after_upload: Option<u16>,
    uploaded: bool,
    /// Listings leave out the ETag of this file.
    without_etag: Option<String>,
    /// The next upload is stored, but its answer never arrives.
    loses_upload_answer: bool,
    /// How the next chunked upload to be assembled is refused.
    assembly_failure: Option<u16>,
    /// The `Destination` of every file moved, as it was sent.
    destinations: Vec<String>,
    /// The `X-OC-Mtime` of every file that was stored.
    dates: Vec<Option<String>>,
    /// Bytes left for new files, and whether a chunk counts too.
    room: Option<usize>,
    chunks_take_space: bool,
}

/// How the body of a GET leaves the server.
#[derive(Clone, Copy)]
pub struct Pace {
    pub piece: usize,
    pub gap: std::time::Duration,
    /// Go silent, with the connection open, after this many bytes.
    pub silent_after: Option<usize>,
}

impl State {
    /// The folder of the user, below which every file is.
    fn root(&self) -> String {
        match &self.space {
            Some(space) => format!("/dav/spaces/{space}"),
            None => format!("/remote.php/dav/files/{}", self.user),
        }
    }

    fn touch(&mut self, path: &str) {
        self.clock += 1;
        let etag = self.clock;
        let mut current = path.to_string();
        loop {
            if let Some(node) = self.nodes.get_mut(&current) {
                node.etag = etag;
            }
            if current.is_empty() || (self.etags_stay_below && current != path) {
                break;
            }
            current = parent(&current);
        }
    }

    fn put(&mut self, path: &str, content: Option<Vec<u8>>) {
        self.clock += 1;
        let id = self.nodes.get(path).map_or(self.clock, |node| node.id);
        let etag = 0;
        let node = Node {
            content,
            etag,
            id,
            mtime: MODIFIED_EPOCH,
            modified: None,
            processing: false,
        };
        self.nodes.insert(path.to_string(), node);
        self.touch(path);
    }

    /// Store an uploaded file. Nextcloud looks at the date last: with one of
    /// the first day of 1970 or before, the answer is an error although the
    /// file is already in place (`File.php`, `MtimeSanitizer.php`).
    fn store(&mut self, path: &str, body: Vec<u8>, headers: &BTreeMap<String, String>) -> u16 {
        let date = headers.get("x-oc-mtime").cloned();
        let refused = date
            .as_ref()
            .is_some_and(|date| date.parse::<i64>().unwrap() <= 24 * 60 * 60);
        self.dates.push(date);
        self.put(path, Some(body));
        self.uploaded = true;
        let (dates, processing) = (self.keeps_dates, self.processes_uploads);
        let node = self.nodes.get_mut(path).unwrap();
        node.processing = processing;
        if let Some(date) = headers.get("x-oc-mtime").filter(|_| dates) {
            node.mtime = date.parse().unwrap();
        }
        if refused {
            500
        } else {
            201
        }
    }

    fn is_full(&self, size: usize) -> bool {
        self.room.is_some_and(|room| size > room)
    }

    fn is_folder(&self, path: &str) -> bool {
        self.nodes.get(path).is_some_and(|n| n.content.is_none())
    }

    fn remove(&mut self, path: &str) {
        let below = format!("{path}/");
        self.nodes
            .retain(|name, _| name != path && !name.starts_with(&below));
        self.touch(&parent(path));
    }
}

fn parent(path: &str) -> String {
    path.rsplit_once('/')
        .map(|(dir, _)| dir.to_string())
        .unwrap_or_default()
}

pub struct Server {
    pub url: String,
    state: Arc<Mutex<State>>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Server {
    pub fn start() -> Self {
        Self::start_for("user")
    }

    /// A server whose only account has the user id `user`.
    pub fn start_for(user: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let state = Arc::new(Mutex::new(State {
            user: user.to_string(),
            user_status: 200,
            ..State::default()
        }));
        state.lock().unwrap().put("", None);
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

    /// Answer the user endpoint with `status` from now on.
    pub fn user_endpoint(&self, status: u16) {
        self.state.lock().unwrap().user_status = status;
    }

    /// Answer the user endpoint with `body`, as if it were not the server.
    pub fn user_answer(&self, body: Option<&str>) {
        self.state.lock().unwrap().user_answer = body.map(str::to_string);
    }

    /// How often the user id was asked for.
    pub fn user_lookups(&self) -> usize {
        self.state.lock().unwrap().user_lookups
    }

    /// Where files were asked to be moved to, still encoded.
    pub fn destinations(&self) -> Vec<String> {
        self.state.lock().unwrap().destinations.clone()
    }

    /// The dates that came with the files stored so far.
    pub fn dates(&self) -> Vec<Option<String>> {
        self.state.lock().unwrap().dates.clone()
    }

    /// List `path` with this `getlastmodified`.
    pub fn set_modified(&self, path: &str, date: &str) {
        let mut state = self.state.lock().unwrap();
        state.nodes.get_mut(path).unwrap().modified = Some(date.to_string());
    }

    /// Answer 507 to any file larger than `room`, and to the chunks of one
    /// if `chunks` is set. Otherwise only the final `MOVE` finds out.
    pub fn set_room(&self, room: Option<usize>, chunks: bool) {
        let mut state = self.state.lock().unwrap();
        state.room = room;
        state.chunks_take_space = chunks;
    }

    pub fn set_user(&self, user: &str) {
        self.state.lock().unwrap().user = user.to_string();
    }

    /// Show the folders of other users as empty ones instead of answering 404.
    pub fn show_others_as_empty(&self) {
        self.state.lock().unwrap().others_look_empty = true;
    }

    /// Answer as OpenCloud from now on, with `space` as the personal space.
    pub fn set_space(&self, space: &str) {
        self.state.lock().unwrap().space = Some(space.to_string());
    }

    pub fn mkdir(&self, path: &str) {
        self.state.lock().unwrap().put(path, None);
    }

    pub fn write(&self, path: &str, content: &str) {
        self.state
            .lock()
            .unwrap()
            .put(path, Some(content.as_bytes().to_vec()));
    }

    /// Whether to keep the date of every upload from now on.
    pub fn keep_dates(&self, keep: bool) {
        self.state.lock().unwrap().keeps_dates = keep;
    }

    /// Set the date of a file, as the upload of another client would.
    pub fn set_date(&self, path: &str, mtime: i64) {
        let mut state = self.state.lock().unwrap();
        state.nodes.get_mut(path).unwrap().mtime = mtime;
    }

    /// Answer uploads without an ETag from now on.
    pub fn hide_upload_etags(&self) {
        self.state.lock().unwrap().hides_upload_etags = true;
    }

    /// Answer every PROPFIND with `status` once a file has been uploaded, or
    /// as usual again with `None`.
    pub fn fail_listings_after_upload(&self, status: Option<u16>) {
        let mut state = self.state.lock().unwrap();
        state.listings_after_upload = status;
        state.uploaded = false;
    }

    /// Leave every upload in post-processing from now on, as OpenCloud does.
    pub fn process_uploads(&self) {
        self.state.lock().unwrap().processes_uploads = true;
    }

    /// While a file is in post-processing, OpenCloud lists it with `425 TOO
    /// EARLY` and answers 425 to a GET. Its ETag does not change afterwards.
    pub fn set_processing(&self, path: &str, processing: bool) {
        let mut state = self.state.lock().unwrap();
        state.nodes.get_mut(path).unwrap().processing = processing;
    }

    /// Delete a file or a whole collection, as another client would.
    pub fn remove(&self, path: &str) {
        self.state.lock().unwrap().remove(path);
    }

    /// Rename a file or a whole collection, keeping the file ids.
    pub fn rename(&self, from: &str, to: &str) {
        let mut state = self.state.lock().unwrap();
        let below = format!("{from}/");
        let old: Vec<String> = state
            .nodes
            .keys()
            .filter(|name| *name == from || name.starts_with(&below))
            .cloned()
            .collect();
        for name in old {
            let node = state.nodes.remove(&name).unwrap();
            state
                .nodes
                .insert(format!("{to}{}", &name[from.len()..]), node);
        }
        state.touch(&parent(from));
        state.touch(to);
    }

    pub fn exists(&self, path: &str) -> bool {
        self.state.lock().unwrap().nodes.contains_key(path)
    }

    pub fn read(&self, path: &str) -> Option<String> {
        let state = self.state.lock().unwrap();
        let content = state.nodes.get(path)?.content.clone()?;
        Some(String::from_utf8(content).unwrap())
    }

    pub fn etag(&self, path: &str) -> String {
        format!("e{}", self.state.lock().unwrap().nodes[path].etag)
    }

    /// List `path` with the file id of `other`, as if both were one file.
    pub fn share_id(&self, path: &str, other: &str) {
        let mut state = self.state.lock().unwrap();
        let id = state.nodes[other].id;
        state.nodes.get_mut(path).unwrap().id = id;
    }

    /// Answer the next `times` requests for `method` on `path` with `status`.
    pub fn fail(&self, method: &'static str, path: &str, status: u16, times: usize) {
        self.state.lock().unwrap().failures.push(Failure {
            method,
            path: path.to_string(),
            status,
            left: times,
        });
    }

    /// List this file, if any, without its ETag from now on.
    pub fn hide_listed_etag(&self, path: Option<&str>) {
        self.state.lock().unwrap().without_etag = path.map(str::to_string);
    }

    /// Store the next upload and hang up without an answer.
    pub fn lose_the_next_upload_answer(&self) {
        self.state.lock().unwrap().loses_upload_answer = true;
    }

    /// Refuse to assemble the next chunked upload, with `status`.
    pub fn fail_next_assembly(&self, status: u16) {
        self.state.lock().unwrap().assembly_failure = Some(status);
    }

    /// Answer every `method` on `path` with these bytes, status line and all.
    pub fn answer_raw(&self, method: &'static str, path: &str, response: Vec<u8>) {
        let mut state = self.state.lock().unwrap();
        state
            .canned
            .retain(|c| c.method != method || c.path != path);
        state.canned.push(Canned {
            method,
            path: path.to_string(),
            response,
            pause: Default::default(),
        });
    }

    /// Send what `answer_raw` set up in five pieces, `pause` apart.
    pub fn trickle(&self, pause: std::time::Duration) {
        for canned in &mut self.state.lock().unwrap().canned {
            canned.pause = pause;
        }
    }

    /// Answer every `method` on `path` with this status and body.
    pub fn answer(&self, method: &'static str, path: &str, status: u16, body: impl AsRef<[u8]>) {
        let body = body.as_ref();
        let mut response = format!(
            "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        response.extend_from_slice(body);
        self.answer_raw(method, path, response);
    }

    /// Call `run` once, when the next `method` on `path` arrives.
    pub fn on(&self, method: &'static str, path: &str, run: impl FnOnce() + Send + 'static) {
        self.state.lock().unwrap().hooks.push(Hook {
            method,
            path: path.to_string(),
            run: Box::new(run),
        });
    }

    /// Send every file like this from now on.
    pub fn pace(&self, pace: Option<Pace>) {
        self.state.lock().unwrap().pace = pace;
    }

    /// Nextcloud and OpenCloud keep the ETag of a moved file. Stop doing so.
    pub fn change_etags_on_move(&self) {
        self.state.lock().unwrap().moves_change_etags = true;
    }

    /// Stop telling the folders further up about a change, as can happen with
    /// storage that is changed behind the server's back.
    pub fn keep_etags_above(&self) {
        self.state.lock().unwrap().etags_stay_below = true;
    }

    pub fn id(&self, path: &str) -> u64 {
        self.state.lock().unwrap().nodes[path].id
    }

    pub fn slow_answers(&self, delay: std::time::Duration) {
        self.state.lock().unwrap().answer_delay = delay;
    }

    /// Make every PROPFIND take this long, like a server far away.
    pub fn slow_listings(&self, delay: std::time::Duration) {
        self.state.lock().unwrap().delay = delay;
    }

    /// The most PROPFINDs that were ever in progress at once.
    pub fn peak_listings(&self) -> usize {
        self.state.lock().unwrap().peak
    }

    /// `METHOD path` of every request since the last call.
    pub fn take_log(&self) -> Vec<String> {
        std::mem::take(&mut self.state.lock().unwrap().log)
    }
}

impl Drop for Server {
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
    let target = native_engine::http::percent_decode(words.next().unwrap());
    let path = target
        .strip_prefix(&shared.lock().unwrap().root())
        .filter(|rest| rest.is_empty() || rest.starts_with('/'))
        .unwrap_or(&target)
        .trim_matches('/')
        .to_string();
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
    } else if headers.contains_key("transfer-encoding") {
        loop {
            let mut size = String::new();
            reader.read_line(&mut size).unwrap();
            let size = usize::from_str_radix(size.trim(), 16).unwrap();
            let mut chunk = vec![0; size + 2];
            reader.read_exact(&mut chunk).unwrap();
            if size == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..size]);
        }
    }

    if method == "PROPFIND" {
        let delay = {
            let mut state = shared.lock().unwrap();
            state.listing += 1;
            state.peak = state.peak.max(state.listing);
            state.delay
        };
        std::thread::sleep(delay);
        shared.lock().unwrap().listing -= 1;
    }
    let canned = {
        let mut state = shared.lock().unwrap();
        let found = state
            .canned
            .iter()
            .find(|c| c.method == method && c.path == path)
            .map(|c| (c.response.clone(), c.pause));
        if found.is_some() {
            state.log.push(format!("{method} {path}"));
        }
        found
    };
    if let Some((response, pause)) = canned {
        for piece in response.chunks(response.len().div_ceil(5).max(1)) {
            std::thread::sleep(pause);
            let _ = stream.write_all(piece);
        }
        return;
    }
    let (status, body) = respond(&mut shared.lock().unwrap(), &method, &path, &headers, body);
    let sent = method == "PUT" && !path.contains("dav/uploads/")
        || method == "MOVE" && path.ends_with("/.file");
    if sent && status < 300 {
        let mut state = shared.lock().unwrap();
        if std::mem::take(&mut state.loses_upload_answer) {
            return;
        }
    }
    let (etag, pace, answer_delay) = {
        let state = shared.lock().unwrap();
        // Nextcloud answers the MOVE that ends a chunked upload with the ETag
        // of the file too (`FilesPlugin.php`, `afterBind`).
        let target = if sent && method == "MOVE" {
            let target = native_engine::http::percent_decode(&headers["destination"]);
            let root = format!("/remote.php/dav/files/{}/", state.user);
            target.split_once(&root).map(|(_, to)| to.to_string())
        } else {
            matches!(method.as_str(), "GET" | "PUT").then(|| path.clone())
        };
        let etag = target.and_then(|path| state.nodes.get(&path).map(|node| node.etag));
        let etag = etag.filter(|_| !sent || !state.hides_upload_etags);
        (etag, state.pace, state.answer_delay)
    };
    if method == "PUT" {
        std::thread::sleep(answer_delay);
    }
    let etag = match etag {
        Some(etag) => format!("ETag: \"e{etag}\"\r\n"),
        None => String::new(),
    };
    let _ = write!(
        stream,
        "HTTP/1.1 {status} Test\r\n{etag}Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let Some(pace) = pace.filter(|_| method == "GET" && status < 300) else {
        let _ = stream.write_all(&body);
        return;
    };
    let mut sent = 0;
    for piece in body.chunks(pace.piece) {
        if pace.silent_after.is_some_and(|limit| sent >= limit) {
            std::thread::sleep(std::time::Duration::from_secs(20));
            return;
        }
        if stream.write_all(piece).is_err() {
            return;
        }
        sent += piece.len();
        std::thread::sleep(pace.gap);
    }
}

fn respond(
    state: &mut State,
    method: &str,
    path: &str,
    headers: &BTreeMap<String, String>,
    body: Vec<u8>,
) -> (u16, Vec<u8>) {
    if state.space.is_none() && format!("/{path}").starts_with(USER_ENDPOINT) {
        state.user_lookups += 1;
        let body = format!(
            r#"{{"ocs":{{"meta":{{"statuscode":200}},"data":{{"id":"{}"}}}}}}"#,
            state.user
        );
        return match headers.get("ocs-apirequest") {
            Some(_) if state.user_status == 200 => {
                (200, state.user_answer.clone().unwrap_or(body).into_bytes())
            }
            Some(_) => (state.user_status, Vec::new()),
            None => (412, Vec::new()),
        };
    }
    if format!("/{path}") == GRAPH_ENDPOINT {
        state.user_lookups += 1;
        let body = format!(r#"{{"id":"{}"}}"#, state.user);
        return match state.user_status {
            _ if state.space.is_none() => (404, Vec::new()),
            200 => (200, body.into_bytes()),
            status => (status, Vec::new()),
        };
    }
    state.log.push(format!("{method} {path}"));
    if let (Some(space), true) = (&state.space, path == "graph/v1.0/me/drives") {
        let body = format!(r#"{{"value":[{{"driveType":"personal","id":"{space}"}}]}}"#);
        return (200, body.into_bytes());
    }
    if let Some(index) = state
        .hooks
        .iter()
        .position(|hook| hook.method == method && hook.path == path)
    {
        (state.hooks.remove(index).run)();
    }
    if let Some(failure) = state
        .failures
        .iter_mut()
        .find(|f| f.left > 0 && f.method == method && f.path == path)
    {
        failure.left -= 1;
        return (failure.status, Vec::new());
    }
    let uploads = format!("remote.php/dav/uploads/{}/", state.user);
    if let Some(upload) = path.strip_prefix(&uploads) {
        return respond_upload(state, method, upload, headers, body);
    }
    if state.others_look_empty && path.starts_with("remote.php/dav/files/") {
        // Only the folder itself: nothing is inside, and nothing can be made.
        let inside = path.matches('/').count() > 3;
        return match method {
            "PROPFIND" if !inside => (
                207,
                format!(
                    "<?xml version=\"1.0\"?><d:multistatus xmlns:d=\"DAV:\"><d:response>\
                     <d:href>/{path}/</d:href><d:propstat><d:prop><d:resourcetype><d:collection/>\
                     </d:resourcetype></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat>\
                     </d:response></d:multistatus>"
                )
                .into_bytes(),
            ),
            "PROPFIND" => (404, Vec::new()),
            "MKCOL" if !inside => (405, Vec::new()),
            _ => (403, Vec::new()),
        };
    }
    if path.starts_with("remote.php/dav/")
        || state.space.is_some() && path.starts_with("dav/spaces/")
    {
        return (if method == "MKCOL" { 409 } else { 404 }, Vec::new());
    }
    match method {
        "PROPFIND" => {
            if let Some(status) = state.listings_after_upload.filter(|_| state.uploaded) {
                return (status, Vec::new());
            }
            if !state.nodes.contains_key(path) {
                return (404, Vec::new());
            }
            let deep = headers.get("depth").map(String::as_str) == Some("1");
            let root = native_engine::http::percent_encode_path(&state.root());
            let mut xml = String::from("<?xml version=\"1.0\"?><d:multistatus xmlns:d=\"DAV:\" xmlns:oc=\"http://owncloud.org/ns\">");
            for (name, node) in &state.nodes {
                let child = deep && !name.is_empty() && parent(name) == path;
                if name != path && !child {
                    continue;
                }
                let kind = match &node.content {
                    Some(content) => format!(
                        "<d:resourcetype/><d:getcontentlength>{}</d:getcontentlength>",
                        content.len()
                    ),
                    None => "<d:resourcetype><d:collection/></d:resourcetype>".to_string(),
                };
                let slash = if node.content.is_none() && !name.is_empty() {
                    "/"
                } else {
                    ""
                };
                let etag = if state.without_etag.as_ref() == Some(name) {
                    String::new()
                } else {
                    format!("<d:getetag>\"e{}\"</d:getetag>", node.etag)
                };
                let modified = (node.modified.clone()).unwrap_or_else(|| http_date(node.mtime));
                let status = if node.processing {
                    "425 TOO EARLY"
                } else {
                    "200 OK"
                };
                xml.push_str(&format!(
                    "<d:response><d:href>{root}/{name}{slash}</d:href><d:propstat><d:prop>\
                     {etag}<d:getlastmodified>{modified}</d:getlastmodified>\
                     <oc:fileid>{}</oc:fileid>{kind}</d:prop><d:status>HTTP/1.1 {status}</d:status></d:propstat></d:response>",
                    node.id
                ));
            }
            xml.push_str("</d:multistatus>");
            (207, xml.into_bytes())
        }
        "GET" => {
            if state.nodes.get(path).is_some_and(|n| n.processing) {
                return (425, Vec::new());
            }
            let Some(content) = state.nodes.get(path).and_then(|n| n.content.clone()) else {
                return (404, Vec::new());
            };
            let range = headers.get("range").and_then(|r| r.strip_prefix("bytes="));
            let range = range.and_then(|r| r.split_once('-'));
            let start = range.map(|(start, _)| start.parse::<usize>().unwrap());
            let end = range
                .and_then(|(_, end)| end.parse::<usize>().ok())
                .map_or(content.len(), |end| content.len().min(end + 1));
            match start {
                Some(start) if start >= content.len() => (416, Vec::new()),
                Some(start) => (206, content[start..end].to_vec()),
                None => (200, content),
            }
        }
        "PUT" => {
            if headers.get("if-none-match").map(String::as_str) == Some("*")
                && state.nodes.contains_key(path)
            {
                return (412, Vec::new());
            }
            // If-Match: refuse to replace a version that changed since the
            // listing (#414). The client sends the ETag with quotes.
            if let Some(expected) = headers.get("if-match") {
                let current = state
                    .nodes
                    .get(path)
                    .map(|node| format!("\"e{}\"", node.etag));
                if current.as_deref() != Some(expected.as_str()) {
                    return (412, Vec::new());
                }
            }
            if !state.is_folder(&parent(path)) {
                return (409, Vec::new());
            }
            if state.is_full(body.len()) {
                return (507, Vec::new());
            }
            (state.store(path, body, headers), Vec::new())
        }
        "MKCOL" => {
            if state.nodes.contains_key(path) {
                return (405, Vec::new());
            }
            state.put(path, None);
            (201, Vec::new())
        }
        "MOVE" => {
            state.destinations.push(headers["destination"].clone());
            let target = native_engine::http::percent_decode(&headers["destination"]);
            let root = format!("/remote.php/dav/files/{}/", state.user);
            let Some((_, to)) = target.split_once(&root) else {
                return (404, Vec::new());
            };
            let to = to.trim_matches('/').to_string();
            let Some(node) = state.nodes.get(path) else {
                return (404, Vec::new());
            };
            let current = format!("\"e{}\"", node.etag);
            if headers.get("if-match").is_some_and(|etag| *etag != current) {
                return (412, Vec::new());
            }
            if !state.is_folder(&parent(&to)) {
                return (409, Vec::new());
            }
            let replaces = state.nodes.contains_key(&to);
            if replaces && headers.get("overwrite").map(String::as_str) == Some("F") {
                return (412, Vec::new());
            }
            let node = state.nodes.remove(path).unwrap();
            state.nodes.insert(to.clone(), node);
            state.touch(&parent(path));
            let changed = if state.moves_change_etags {
                to
            } else {
                parent(&to)
            };
            state.touch(&changed);
            (201, Vec::new())
        }
        "DELETE" => {
            state.remove(path);
            (204, Vec::new())
        }
        _ => (405, Vec::new()),
    }
}

/// Chunked upload v2: a folder of chunks that a `MOVE` of `.file` assembles.
fn respond_upload(
    state: &mut State,
    method: &str,
    upload: &str,
    headers: &BTreeMap<String, String>,
    body: Vec<u8>,
) -> (u16, Vec<u8>) {
    match method {
        "MKCOL" => (201, Vec::new()),
        "PUT" => {
            if state.chunks_take_space && state.is_full(body.len()) {
                return (507, Vec::new());
            }
            state.chunks.insert(upload.to_string(), body);
            (201, Vec::new())
        }
        "MOVE" => {
            if let Some(status) = state.assembly_failure.take() {
                return (status, Vec::new());
            }
            let destination = native_engine::http::percent_decode(&headers["destination"]);
            let root = format!("/remote.php/dav/files/{}/", state.user);
            let Some((_, target)) = destination.split_once(&root) else {
                return (404, Vec::new());
            };
            let transfer = format!("{}/", parent(upload));
            if state.is_full(headers["oc-total-length"].parse().unwrap()) {
                return (507, Vec::new());
            }
            let mut content = Vec::new();
            state.chunks.retain(|name, chunk| {
                let mine = name.starts_with(&transfer);
                if mine {
                    content.append(chunk);
                }
                !mine
            });
            (state.store(target, content, headers), Vec::new())
        }
        _ => (404, Vec::new()),
    }
}

/// Without the name of the day, which nobody reads.
fn http_date(epoch: i64) -> String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let leap = |year: i64| (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    let (mut days, seconds) = (epoch.div_euclid(86_400), epoch.rem_euclid(86_400));
    let mut year = 1970;
    while days >= 365 + i64::from(leap(year)) {
        days -= 365 + i64::from(leap(year));
        year += 1;
    }
    let february = 28 + i64::from(leap(year));
    let lengths = [31, february, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    let mut month = 0;
    while days >= lengths[month] {
        days -= lengths[month];
        month += 1;
    }
    format!(
        "Day, {:02} {} {year} {:02}:{:02}:{:02} GMT",
        days + 1,
        MONTHS[month],
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60
    )
}
