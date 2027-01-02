//! Streaming downloads and uploads, with retries and chunking.

use crate::http::HttpClient;
use crate::{CancelToken, Error, Progress, ProgressSink, Result};
use sha1::{Digest, Sha1};
use std::fs::Permissions;
use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

const CHUNK: u64 = 10 * 1024 * 1024;
/// OpenCloud announces a maximum TUS chunk of 10,000,000 bytes by default.
const TUS_CHUNK: u64 = 10_000_000;
const CHECKSUM_LIMIT: u64 = 100 * 1024 * 1024;

/// Emits byte-level progress at most every 250 ms so the UI can show how much
/// is copied and how much is left without flooding the channel.
pub struct ProgressReporter<'a> {
    sink: &'a dyn ProgressSink,
    action: &'static str,
    path: String,
    total: u64,
    done: u64,
    last: std::time::Instant,
}

impl<'a> ProgressReporter<'a> {
    pub fn new(sink: &'a dyn ProgressSink, action: &'static str, path: &str, total: u64) -> Self {
        let mut reporter = Self {
            sink,
            action,
            path: path.to_string(),
            total,
            done: 0,
            last: std::time::Instant::now(),
        };
        reporter.emit();
        reporter
    }

    /// Continue from bytes already on disk (resumed downloads).
    pub fn resume_from(&mut self, done: u64) {
        self.done = done;
        self.emit();
    }

    pub fn add(&mut self, bytes: u64) {
        self.done += bytes;
        if self.last.elapsed() >= Duration::from_millis(250) {
            self.emit();
        }
    }

    pub fn finish(&mut self) {
        self.done = self.done.max(self.total);
        self.emit();
    }

    fn emit(&mut self) {
        self.sink
            .event(Progress::new(self.action, self.path.clone()).with_bytes(self.done, self.total));
        self.last = std::time::Instant::now();
    }
}

/// What a finished download left on disk, read before the rename so a later
/// move or deletion cannot make the journal record the wrong thing.
pub struct DownloadedMeta {
    pub size: u64,
    pub mtime: i64,
    pub inode: u64,
}

#[allow(clippy::too_many_arguments)]
pub fn download(
    client: &HttpClient,
    url: &str,
    dest: &Path,
    expected_etag: Option<&str>,
    expected_checksum: Option<&str>,
    mtime: Option<i64>,
    total: u64,
    max_retries: u32,
    cancel: &CancelToken,
    sink: &dyn ProgressSink,
    path: &str,
    multipart_threshold: u64,
    multipart_streams: u32,
    // What the local scan saw at `dest`: `Some((size, mtime))` when the file
    // existed, `None` when it did not. The download is only renamed over it
    // while it still matches, so an edit made during the run is kept.
    scanned: Option<(u64, i64)>,
    // The local copy that made way for this download, if any: the new file
    // gets its permissions (#390).
    set_aside: Option<&Path>,
) -> Result<DownloadedMeta> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = temp_path(dest);
    adopt_old_part(dest, &tmp);
    let mut reporter = ProgressReporter::new(sink, "download", path, total);
    let mut last_err = None;
    let mut in_ranges = multipart_streams > 1 && total >= multipart_threshold;
    for attempt in 0..=max_retries {
        if cancel.is_cancelled() {
            discard_part(&tmp);
            return Err(Error::Cancelled);
        }
        let by_ranges = if in_ranges {
            ranges_supported(client, url, &tmp, expected_etag)
        } else {
            Ok(false)
        };
        let outcome = match by_ranges {
            Ok(true) => try_download_ranges(
                client,
                url,
                &tmp,
                total,
                multipart_streams,
                expected_etag,
                &mut reporter,
            ),
            Ok(false) => try_download(client, url, &tmp, total, expected_etag, &mut reporter),
            Err(e) => Err(e),
        };
        match outcome {
            Ok(()) => {
                if let Some(expected) = expected_checksum {
                    let actual = sha1_hex(&tmp)?;
                    if !actual.eq_ignore_ascii_case(expected) {
                        discard_part(&tmp);
                        last_err = Some(Error::Transport("checksum mismatch".into()));
                        if attempt == max_retries {
                            break;
                        }
                        backoff(attempt);
                        continue;
                    }
                }
                set_mtime(&tmp, mtime)?;
                // The plan came from the scan at the start of the run. Refuse
                // to replace a file that changed on disk since: the next run
                // resolves it as a conflict instead of losing the edit.
                if !dest_unchanged(dest, scanned) {
                    discard_part(&tmp);
                    return Err(Error::LocalChanged(
                        "changed on disk since it was scanned".into(),
                    ));
                }
                // The version marker got the mode of any new file here.
                match (scanned, set_aside) {
                    (Some(_), _) => copy_mode(dest, &tmp),
                    (None, Some(copy)) => copy_mode(copy, &tmp),
                    (None, None) => copy_mode(&version_sidecar(&tmp), &tmp),
                }
                // Read what the download wrote before the rename, so a later
                // move or deletion cannot make the journal read stale or
                // missing metadata.
                let meta = std::fs::symlink_metadata(&tmp)?;
                let downloaded = DownloadedMeta {
                    size: meta.len(),
                    mtime: mtime_of(&meta),
                    inode: inode_of(&meta),
                };
                replace_file(&tmp, dest)?;
                // The download is finished: the range bookkeeping is stale
                // and, left behind, it would upload as a stray file (#272).
                let _ = std::fs::remove_file(ranges_sidecar(&tmp));
                let _ = std::fs::remove_file(version_sidecar(&tmp));
                return Ok(downloaded);
            }
            Err(e) => {
                // The bytes that arrived are good: the next attempt, in this
                // run or in a later one, goes on from there (#419). A rejected
                // password ends the run but says nothing about them (#454).
                // After any other error they are useless.
                let mut retry = retryable(&e);
                if !retry && !matches!(e, Error::Auth(_)) {
                    discard_part(&tmp);
                }
                if matches!(e, Error::Http { status: 412, .. }) {
                    // Ranges of two versions: only one stream gets just one.
                    in_ranges = false;
                    retry = true;
                }
                last_err = Some(e);
                if !retry || attempt == max_retries {
                    break;
                }
                backoff(attempt);
            }
        }
    }
    Err(last_err.unwrap_or_else(|| Error::Transport("download failed".into())))
}

/// Whether the server honours byte ranges (issue #272). A failure that may
/// pass says nothing about that, and one stream would throw away the ranges
/// that are already here, so with any of them it is an error (#454).
fn ranges_supported(
    client: &HttpClient,
    url: &str,
    tmp: &Path,
    expected_etag: Option<&str>,
) -> Result<bool> {
    match client.get_range(url, 0, 0) {
        Ok(probe) => Ok(probe.status == 206),
        Err(e)
            if (retryable(&e) || matches!(e, Error::Auth(_)))
                && version_of(tmp).as_deref() == expected_etag
                && !completed_ranges(tmp).is_empty() =>
        {
            Err(e)
        }
        Err(_) => Ok(false),
    }
}

/// Download `url` as parallel byte ranges into `tmp`, skipping the ranges a
/// previous attempt already finished (issue #272).
fn try_download_ranges(
    client: &HttpClient,
    url: &str,
    tmp: &Path,
    total: u64,
    streams: u32,
    expected_etag: Option<&str>,
    reporter: &mut ProgressReporter,
) -> Result<()> {
    let plan = split_ranges(total, streams);
    // Bytes from another version of the file must never be mixed in (#272).
    if version_of(tmp).as_deref() != expected_etag {
        discard_part(tmp);
    }
    // A ranged download reserves the full size before anything else, so a
    // shorter part comes from one stream: it is good from the start up to its
    // length, and no list of ranges can be about it (#454).
    let part = std::fs::metadata(tmp).map(|m| m.len()).unwrap_or(0);
    let mut prefix = 0;
    if part < total {
        prefix = part;
        let _ = std::fs::remove_file(ranges_sidecar(tmp));
    }
    let mut done = completed_ranges(tmp);
    let file = part_options().truncate(false).open(tmp)?;
    file.set_len(total)?;
    remember_version(tmp, expected_etag)?;

    let mut already = 0u64;
    // Each range that is missing bytes, and where they start.
    let mut pending: Vec<((u64, u64), u64)> = Vec::new();
    for range in plan {
        let (start, end) = range;
        if end < prefix {
            mark_range_complete(tmp, range)?;
            done.push(range);
        }
        if done.contains(&range) {
            already += end - start + 1;
        } else {
            let from = start.max(prefix);
            already += from - start;
            pending.push((range, from));
        }
    }
    if already > 0 {
        reporter.resume_from(already);
    }

    let failure: std::sync::Mutex<Option<Error>> = std::sync::Mutex::new(None);
    std::thread::scope(|scope| {
        for (range, from) in pending {
            let file = &file;
            let failure = &failure;
            scope.spawn(move || {
                if failure.lock().map(|slot| slot.is_some()).unwrap_or(true) {
                    return;
                }
                if let Err(error) = fetch_range(client, url, tmp, file, expected_etag, range, from)
                {
                    if let Ok(mut slot) = failure.lock() {
                        if slot.is_none() {
                            *slot = Some(error);
                        }
                    }
                }
            });
        }
    });
    if let Some(error) = failure.into_inner().unwrap_or(None) {
        return Err(error);
    }
    file.sync_all()?;
    reporter.add(total.saturating_sub(already));
    Ok(())
}

/// Fetch one byte range straight into its offset inside the part file. What
/// it has before `start` is already there.
fn fetch_range(
    client: &HttpClient,
    url: &str,
    tmp: &Path,
    file: &std::fs::File,
    expected_etag: Option<&str>,
    range: (u64, u64),
    start: u64,
) -> Result<()> {
    use std::os::unix::fs::FileExt;

    let end = range.1;
    let mut fetched = client.get_range(url, start, end)?;
    if fetched.is_other_version(expected_etag) {
        return Err(Error::Http {
            status: 412,
            url: url.to_string(),
            body: "changed on the server since it was listed".into(),
        });
    }
    if fetched.status != 206 {
        return Err(Error::Transport(format!(
            "server ignored the byte range {start}-{end}"
        )));
    }
    let mut buffer = vec![0u8; 64 * 1024];
    let mut offset = start;
    loop {
        let read = fetched.reader.read(&mut buffer).map_err(interrupted)?;
        if read == 0 {
            break;
        }
        file.write_all_at(&buffer[..read], offset)?;
        offset += read as u64;
    }
    if offset != end + 1 {
        return Err(Error::Transport(format!(
            "range {start}-{end} came back short"
        )));
    }
    mark_range_complete(tmp, range)?;
    Ok(())
}

fn try_download(
    client: &HttpClient,
    url: &str,
    tmp: &Path,
    total: u64,
    expected_etag: Option<&str>,
    reporter: &mut ProgressReporter,
) -> Result<()> {
    // Bytes from another version of the file must never be mixed in, and a
    // part that already has every byte leaves nothing to ask for: the server
    // answers 416 to a range that starts at the end of the file. Its length
    // alone does not prove it is intact (a ranged download reserves the full
    // size up front), so it starts over (#360).
    let part = std::fs::metadata(tmp).map(|m| m.len()).unwrap_or(0);
    if part >= total || version_of(tmp).as_deref() != expected_etag {
        discard_part(tmp);
    }
    remember_version(tmp, expected_etag)?;
    // Resume a partial download when a previous attempt left bytes behind.
    let mut offset = std::fs::metadata(tmp).map(|m| m.len()).unwrap_or(0);
    let mut fetched = client.get_reader_from(url, offset)?;
    if offset > 0 && fetched.is_other_version(expected_etag) {
        // It changed since it was listed. Joining both would make a file that
        // never existed.
        offset = 0;
        reporter.resume_from(0);
        fetched = client.get_reader_from(url, 0)?;
    }
    let mut out = if offset > 0 && fetched.status == 206 {
        reporter.resume_from(offset);
        std::fs::OpenOptions::new().append(true).open(tmp)?
    } else {
        if offset > 0 {
            reporter.resume_from(0);
        }
        part_options().truncate(true).open(tmp)?
    };
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = fetched.reader.read(&mut buf).map_err(interrupted)?;
        if n == 0 {
            break;
        }
        out.write_all(&buf[..n])?;
        reporter.add(n as u64);
    }
    out.sync_all()?;
    // A WebDAV server answers `GET` on a collection with an HTML page rather
    // than an error. Writing that page as the file content replaces a folder
    // with a 114-byte file, and every child of it then fails with ENOTDIR.
    let len = std::fs::metadata(tmp).map(|m| m.len()).unwrap_or(0);
    if len < 512 {
        if let Ok(bytes) = std::fs::read(tmp) {
            if is_webdav_banner(&bytes) {
                discard_part(tmp);
                return Err(Error::Transport(
                    "the server returned its WebDAV page instead of file content (collection?)"
                        .to_string(),
                ));
            }
        }
    }
    Ok(())
}

/// True for the HTML page WebDAV servers return when a collection is fetched
/// as if it were a file.
pub fn is_webdav_banner(bytes: &[u8]) -> bool {
    const MARKER: &[u8] = b"This is the WebDAV interfac";
    bytes.len() < 512 && bytes.windows(MARKER.len()).any(|window| window == MARKER)
}

#[allow(clippy::too_many_arguments)]
pub fn upload(
    client: &HttpClient,
    local: &Path,
    dest_url: &str,
    provider: crate::Provider,
    upload_root: &str,
    space_root: &str,
    mtime: i64,
    // The ETag the listing showed for this path, `None` when the path was not
    // listed. Sent as a precondition so the upload cannot replace a version
    // another client saved after the listing (#414).
    listed_etag: Option<&str>,
    threshold: u64,
    max_retries: u32,
    cancel: &CancelToken,
    sink: &dyn ProgressSink,
    path: &str,
    // Called with the SHA-1 of the file right before each request that can
    // publish it. An error stops the upload (#382).
    sending: &dyn Fn(&str) -> Result<()>,
) -> Result<Option<String>> {
    let size = std::fs::metadata(local)?.len();
    let mut reporter = ProgressReporter::new(sink, "upload", path, size);
    // A new file was not listed; a known ETag guards an existing one. An empty
    // ETag is unknown and carries no condition (#414).
    let create = listed_etag.is_none();
    let if_match = quoted_etag(listed_etag);
    if size >= threshold {
        // Neither chunked v2 nor TUS takes the plain PUT precondition, so ask.
        if create && exists(client, dest_url)? {
            return Err(Error::Http {
                status: 412,
                url: dest_url.to_string(),
                body: "appeared on the server since it was listed".into(),
            });
        }
        match provider {
            crate::Provider::Nextcloud => chunked_v2(
                client,
                local,
                upload_root,
                dest_url,
                mtime,
                if_match.as_deref(),
                max_retries,
                cancel,
                &mut reporter,
                sending,
            ),
            crate::Provider::OpenCloud => tus(
                client,
                local,
                space_root,
                dest_url,
                mtime,
                if_match.as_deref(),
                max_retries,
                cancel,
                &mut reporter,
                sending,
            ),
        }
    } else {
        // On OpenCloud reva ignores `If-None-Match: *`, so a new file has to
        // be checked the same way the chunked path checks it (#414).
        if create && provider == crate::Provider::OpenCloud && exists(client, dest_url)? {
            return Err(Error::Http {
                status: 412,
                url: dest_url.to_string(),
                body: "appeared on the server since it was listed".into(),
            });
        }
        let mut last = None;
        for attempt in 0..=max_retries {
            if cancel.is_cancelled() {
                return Err(Error::Cancelled);
            }
            let sha1 = sha1_hex(local)?;
            sending(&sha1)?;
            let cs = (size < CHECKSUM_LIMIT).then(|| format!("SHA1:{sha1}"));
            match client.put_file(
                dest_url,
                local,
                date_to_send(mtime),
                cs.as_deref(),
                create,
                if_match.as_deref(),
            ) {
                Ok(etag) => {
                    reporter.finish();
                    return Ok(etag);
                }
                Err(e) => {
                    let retry = retry_now(&e);
                    last = Some(e);
                    if !retry || attempt == max_retries {
                        break;
                    }
                    backoff(attempt);
                }
            }
        }
        Err(last.unwrap_or_else(|| Error::Transport("upload failed".into())))
    }
}

fn exists(client: &HttpClient, url: &str) -> Result<bool> {
    match client.propfind(url, "0") {
        Ok(_) => Ok(true),
        Err(Error::NotFound(_)) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Reading the body failed: that is the connection, not the local disk.
fn interrupted(e: std::io::Error) -> Error {
    Error::Transport(e.to_string())
}

/// Whether the same transfer may work later without the file changing.
pub(crate) fn retryable(e: &Error) -> bool {
    match e {
        Error::Http { status, .. } => {
            // 423 is a temporary lock; 5xx includes 507, a full quota.
            *status >= 500 || matches!(*status, 408 | 423 | 425 | 429)
        }
        Error::Transport(_) => true,
        _ => false,
    }
}

/// Whether to try again in this same run. A full quota stays full (#391).
fn retry_now(e: &Error) -> bool {
    retryable(e) && !e.is_over_quota()
}

/// The date to send with a file, if the server can store it. Nextcloud answers
/// with an error to one of the first day of 1970 or before, after it has put
/// the file in place (`MtimeSanitizer.php`), so every run would find a conflict.
/// From 2106 on, the official client refuses to download the file (nc-desktop
/// `src/libsync/discovery.cpp`). Without a date the server takes the current
/// one, and the file here keeps its own (#391).
fn date_to_send(mtime: i64) -> Option<i64> {
    (24 * 60 * 60 + 1..0xFFFF_FFFF)
        .contains(&mtime)
        .then_some(mtime)
}

fn backoff(attempt: u32) {
    let secs = 1u64 << attempt.min(4);
    std::thread::sleep(Duration::from_secs(secs));
}

/// Remove a partial file together with its range bookkeeping (issue #272).
fn discard_part(part: &Path) {
    let _ = std::fs::remove_file(part);
    let _ = std::fs::remove_file(ranges_sidecar(part));
    let _ = std::fs::remove_file(version_sidecar(part));
}

/// Remove what unfinished downloads left in `dir`. The version marker tells a
/// part file of the engine from one of the user.
pub(crate) fn discard_leftovers(dir: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path.to_string_lossy().ends_with(".part.etag") {
            discard_part(&path.with_extension(""));
        }
    }
    Ok(())
}

/// Where the bytes of `dest` wait until all of them are here. The name is our
/// own, because `<name>.part` may be a file of the user, and short, because
/// that one does not fit next to a long name (#386). It depends on nothing but
/// the name, so a later run finds it, and ends in `.part`, so it is not synced.
pub fn temp_path(dest: &Path) -> PathBuf {
    let name = dest.file_name().unwrap_or_default();
    let hash = sha1_hex_bytes(name.as_encoded_bytes());
    dest.with_file_name(format!(".nextsync-{hash}.part"))
}

/// Go on with a download that an earlier version left in `<name>.part`. Its
/// bookkeeping files tell it from a `.part` of the user, which is not touched.
fn adopt_old_part(dest: &Path, tmp: &Path) {
    let mut name = dest.file_name().unwrap_or_default().to_os_string();
    name.push(".part");
    let old = dest.with_file_name(name);
    let (ranges, version) = (ranges_sidecar(&old), version_sidecar(&old));
    if !is_file(&ranges) && !is_file(&version) {
        return;
    }
    // The part goes first: cut short here, it has no version and starts over.
    if is_file(&old) && !is_file(tmp) && std::fs::rename(&old, tmp).is_ok() {
        let _ = std::fs::set_permissions(tmp, Permissions::from_mode(0o600));
        let _ = std::fs::rename(&ranges, ranges_sidecar(tmp));
        let _ = std::fs::rename(&version, version_sidecar(tmp));
    } else {
        discard_part(&old);
    }
}

fn is_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file())
}

/// Whether the file at `dest` is still the one the run scanned, so renaming
/// the download over it cannot take an edit made since. `scanned` is the size
/// and date the local scan saw, or `None` when there was no file at scan time.
fn dest_unchanged(dest: &Path, scanned: Option<(u64, i64)>) -> bool {
    let meta = match std::fs::symlink_metadata(dest) {
        Ok(meta) => meta,
        // Gone now: fine only when there was nothing to begin with.
        Err(_) => return scanned.is_none(),
    };
    match scanned {
        // Something exists where the scan saw nothing.
        None => false,
        Some((size, mtime)) => meta.is_file() && meta.len() == size && mtime_of(&meta) == mtime,
    }
}

/// How to create a part: only for its owner, because the file it will replace
/// may be private (#390).
fn part_options() -> std::fs::OpenOptions {
    let mut options = std::fs::OpenOptions::new();
    options.create(true).read(true).write(true).mode(0o600);
    options
}

/// Give a finished part the permissions of `from` (#390). A file system that
/// refuses leaves it as it was created, which is never open to more users.
fn copy_mode(from: &Path, part: &Path) {
    if let Ok(meta) = std::fs::symlink_metadata(from) {
        let mode = meta.permissions().mode() & 0o777;
        let _ = std::fs::set_permissions(part, Permissions::from_mode(mode));
    }
}

/// Move the finished download over `dest` without ever deleting `dest` first:
/// if the second attempt fails too, the copy that was there must survive.
fn replace_file(tmp: &Path, dest: &Path) -> Result<()> {
    if std::fs::rename(tmp, dest).is_err() {
        std::fs::rename(tmp, dest)?;
    }
    Ok(())
}

fn mtime_of(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(unix)]
fn inode_of(meta: &std::fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    meta.ino()
}

#[cfg(not(unix))]
fn inode_of(_meta: &std::fs::Metadata) -> u64 {
    0
}

#[cfg(unix)]
fn set_mtime(path: &Path, mtime: Option<i64>) -> Result<()> {
    if let Some(m) = mtime {
        let ft = filetime::FileTime::from_unix_time(m, 0);
        filetime::set_file_mtime(path, ft).map_err(Error::Io)?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn set_mtime(_path: &Path, _mtime: Option<i64>) -> Result<()> {
    Ok(())
}

/// The `Upload-Metadata` header OpenCloud expects: comma-separated
/// `key base64value` pairs, as built by the official client
/// (`opencloud-desktop src/libsync/propagateuploadtus.cpp:70-77`).
pub fn tus_metadata(rel: &str, mtime: i64) -> String {
    tus_metadata_with_checksum(rel, Some(mtime), None)
}

fn tus_metadata_with_checksum(rel: &str, mtime: Option<i64>, checksum: Option<&str>) -> String {
    let mut parts = vec![format!(
        "filename {}",
        crate::http::base64_encode(rel.as_bytes())
    )];
    if let Some(checksum) = checksum {
        parts.push(format!(
            "checksum {}",
            crate::http::base64_encode(checksum.as_bytes())
        ));
    }
    if let Some(mtime) = mtime {
        parts.push(format!(
            "mtime {}",
            crate::http::base64_encode(mtime.to_string().as_bytes())
        ));
    }
    parts.join(", ")
}

pub fn sha1_hex_bytes(data: &[u8]) -> String {
    use sha1::{Digest, Sha1};
    let mut hasher = Sha1::new();
    hasher.update(data);
    format!("{:x}", hasher.finalize())
}

fn sha1_hex(path: &Path) -> Result<String> {
    let mut f = std::fs::File::open(path)?;
    let mut hasher = Sha1::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

/// The quoted ETag for an `If-Match` precondition, `None` when it is empty or
/// unknown. The official clients never send the header for an empty ETag
/// (nextcloud-desktop `propagateupload.cpp`, `empty_etag`) (#414).
pub(crate) fn quoted_etag(etag: Option<&str>) -> Option<String> {
    etag.filter(|etag| !etag.is_empty())
        .map(|etag| format!("\"{etag}\""))
}

/// The path of a URL, everything after the host. The `If` header names the
/// destination of a chunked MOVE this way (#414).
fn url_path(url: &str) -> &str {
    match url.find("://") {
        Some(scheme_end) => {
            let rest = &url[scheme_end + 3..];
            match rest.find('/') {
                Some(slash) => &rest[slash..],
                None => "/",
            }
        }
        None => url,
    }
}

/// The `If` header a chunked MOVE sends to guard its destination: a tagged
/// list whose resource is the destination path and whose condition is the
/// already-quoted ETag the listing showed
/// (nextcloud-desktop `propagateuploadng.cpp`, `finishUpload`) (#414).
fn if_header_for(dest_url: &str, quoted_etag: &str) -> String {
    format!("<{}> ([{}])", url_path(dest_url), quoted_etag)
}

#[allow(clippy::too_many_arguments)]
fn chunked_v2(
    client: &HttpClient,
    local: &Path,
    upload_root: &str,
    dest_url: &str,
    mtime: i64,
    if_match: Option<&str>,
    max_retries: u32,
    cancel: &CancelToken,
    reporter: &mut ProgressReporter,
    sending: &dyn Fn(&str) -> Result<()>,
) -> Result<Option<String>> {
    // A deterministic id keeps the same server-side upload folder across
    // attempts, so a retry can skip the chunks that already landed instead of
    // starting over.
    let size = std::fs::metadata(local)?.len();
    let seed = format!("{dest_url}|{size}|{mtime}");
    let transfer = sha1_hex_bytes(seed.as_bytes())[..16].to_string();
    let base = format!("{}/{}/", upload_root.trim_end_matches('/'), transfer);
    client.mkcol(&base)?;
    // Chunks already present on the server from a previous attempt.
    let mut present: Vec<String> = client
        .propfind(&base, "1")
        .unwrap_or_default()
        .into_iter()
        .filter_map(|e| e.path.rsplit('/').next().map(str::to_string))
        .collect();
    let mut f = std::fs::File::open(local)?;
    let mut idx = 1u32;
    let mut buf = vec![0u8; CHUNK as usize];
    loop {
        if cancel.is_cancelled() {
            let _ = client.delete(&base);
            return Err(Error::Cancelled);
        }
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        let name = format!("{:05}", idx);
        let url = format!("{base}{name}");
        if present.contains(&name) {
            present.retain(|p| *p != name);
            reporter.add(n as u64);
            idx += 1;
            continue;
        }
        let mut last = None;
        let mut ok = false;
        for attempt in 0..=max_retries {
            match client.put_bytes(&url, &buf[..n], &[]) {
                Ok(_) => {
                    ok = true;
                    break;
                }
                Err(e) => {
                    let retry = retry_now(&e);
                    last = Some(e);
                    if !retry || attempt == max_retries {
                        break;
                    }
                    backoff(attempt);
                }
            }
        }
        if !ok {
            // Keep the upload folder: the next attempt resumes from here.
            return Err(last.unwrap_or_else(|| Error::Transport("chunk failed".into())));
        }
        reporter.add(n as u64);
        idx += 1;
    }
    let src = format!("{base}.file");
    let total = std::fs::metadata(local)?.len().to_string();
    let mt = date_to_send(mtime).map(|mtime| mtime.to_string());
    // A resumed upload can mix chunks from an earlier run whose content has
    // since changed (same size and mtime, different bytes). The server
    // validates this checksum on MOVE and rejects the file instead of
    // publishing corrupt content.
    let sha1 = sha1_hex(local)?;
    let checksum = format!("SHA1:{sha1}");
    let if_header;
    let mut move_headers: Vec<(&str, &str)> = vec![
        ("Destination", dest_url),
        ("Overwrite", "T"),
        ("OC-Total-Length", &total),
        ("OC-Checksum", &checksum),
    ];
    if let Some(mt) = &mt {
        move_headers.push(("X-OC-Mtime", mt));
    }
    if let Some(etag) = if_match {
        // `If-Match` on a MOVE addresses the source; the destination needs the
        // same condition as an `If` header (#414).
        if_header = if_header_for(dest_url, etag);
        move_headers.push(("If", &if_header));
    }
    sending(&sha1)?;
    let moved = client.request_raw("MOVE", &src, &move_headers, None)?;
    let etag = crate::http::response_etag(&moved);
    let status = moved.status().as_u16();
    if !(200..=299).contains(&status) {
        // Without this check a failed MOVE reported a successful upload and
        // left the file only as loose chunks on the server.
        return Err(Error::Http {
            status,
            url: dest_url.to_string(),
            body: "chunked move".into(),
        });
    }
    reporter.finish();
    Ok(etag)
}

#[allow(clippy::too_many_arguments)]
fn tus(
    client: &HttpClient,
    local: &Path,
    space_root: &str,
    dest_url: &str,
    mtime: i64,
    if_match: Option<&str>,
    max_retries: u32,
    cancel: &CancelToken,
    reporter: &mut ProgressReporter,
    sending: &dyn Fn(&str) -> Result<()>,
) -> Result<Option<String>> {
    // The destination URL is percent-encoded, but reva uses the decoded value
    // in Upload-Metadata as the file path inside the space (#420).
    let rel = crate::http::percent_decode(
        dest_url
            .strip_prefix(space_root.trim_end_matches('/'))
            .unwrap_or(dest_url)
            .trim_start_matches('/'),
    );
    let size = std::fs::metadata(local)?.len();
    let mut sha1 = None;
    if size < CHECKSUM_LIMIT {
        sha1 = Some(sha1_hex(local)?);
    }
    let checksum = sha1.as_ref().map(|sha1| format!("SHA1 {sha1}"));
    let meta = tus_metadata_with_checksum(&rel, date_to_send(mtime), checksum.as_deref());
    let len = size.to_string();
    let mut last = None;
    let mut location: Option<String> = None;
    for attempt in 0..=max_retries {
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        if location.is_none() {
            let mut headers: Vec<(&str, &str)> = vec![
                ("Tus-Resumable", "1.0.0"),
                ("Upload-Length", &len),
                ("Upload-Metadata", &meta),
                ("Content-Length", "0"),
            ];
            // reva compares `If-Match` on the creation POST with the quotes
            // included (opencloud-desktop `propagateuploadtus.cpp`) (#414).
            if let Some(etag) = if_match {
                headers.push(("If-Match", etag));
            }
            let resp = client.request_raw("POST", space_root, &headers, None);
            let resp = match resp {
                Ok(r) => r,
                Err(e) => {
                    let retry = retry_now(&e);
                    last = Some(e);
                    if !retry || attempt == max_retries {
                        break;
                    }
                    backoff(attempt);
                    continue;
                }
            };
            let status = resp.status().as_u16();
            // A 401 means the account was rejected; a 403 means this one upload
            // is not allowed where it was sent, not that the credentials failed
            // (#415).
            if status == 401 {
                return Err(Error::Auth(format!("tus create {status}")));
            }
            if status == 403 {
                return Err(Error::Http {
                    status,
                    url: space_root.to_string(),
                    body: "tus create".into(),
                });
            }
            if !(200..=299).contains(&status) {
                let e = Error::Http {
                    status,
                    url: space_root.to_string(),
                    body: "tus create".into(),
                };
                let retry = retry_now(&e);
                last = Some(e);
                if !retry || attempt == max_retries {
                    break;
                }
                backoff(attempt);
                continue;
            }
            let Some(created) = resp
                .headers()
                .get("Location")
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
            else {
                return Err(Error::Transport("tus: missing Location".into()));
            };
            location = Some(absolute(space_root, &created));
        }
        let location_url = location.clone().unwrap();
        let mut offset = match head_offset(client, &location_url) {
            Ok((status, offset)) if (200..=299).contains(&status) => offset.unwrap_or(0),
            Ok((status, _)) if matches!(status, 403 | 404 | 410) => {
                // The upload URL expired or was discarded: start a new one.
                location = None;
                last = Some(Error::Http {
                    status,
                    url: location_url,
                    body: "tus head".into(),
                });
                if attempt == max_retries {
                    break;
                }
                backoff(attempt);
                continue;
            }
            Ok((status, _)) => {
                let e = Error::Http {
                    status,
                    url: location_url,
                    body: "tus head".into(),
                };
                let retry = retry_now(&e);
                last = Some(e);
                if !retry || attempt == max_retries {
                    break;
                }
                backoff(attempt);
                continue;
            }
            Err(e) => {
                let retry = retry_now(&e);
                last = Some(e);
                if !retry || attempt == max_retries {
                    break;
                }
                backoff(attempt);
                continue;
            }
        };
        // Past the end there is nothing left to send, which would pass for done.
        if offset > size {
            return Err(Error::Response(format!(
                "upload offset {offset} is past the {size} bytes of the file"
            )));
        }
        let mut f = std::fs::File::open(local)?;
        if offset > 0 {
            std::io::Seek::seek(&mut f, std::io::SeekFrom::Start(offset))?;
        }
        let mut buf = vec![0u8; TUS_CHUNK as usize];
        let mut failed = None;
        let mut etag: Option<String> = None;
        while offset < size {
            if cancel.is_cancelled() {
                return Err(Error::Cancelled);
            }
            let want = std::cmp::min(TUS_CHUNK, size - offset) as usize;
            let mut read = 0;
            while read < want {
                let n = f.read(&mut buf[read..want])?;
                if n == 0 {
                    return Err(Error::Io(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "file changed while uploading",
                    )));
                }
                read += n;
            }
            if offset + read as u64 == size {
                let sha1 = match sha1.take() {
                    Some(sha1) => sha1,
                    None => sha1_hex(local)?,
                };
                sending(&sha1)?;
            }
            let off = offset.to_string();
            let cl = read.to_string();
            let res = client.request_raw(
                "PATCH",
                &location_url,
                &[
                    ("Tus-Resumable", "1.0.0"),
                    ("Upload-Offset", &off),
                    ("Content-Type", "application/offset+octet-stream"),
                    ("Content-Length", &cl),
                ],
                Some(&buf[..read]),
            );
            match res {
                Ok(r) if (200..=299).contains(&r.status().as_u16()) => {
                    offset += read as u64;
                    reporter.add(read as u64);
                    etag = crate::http::response_etag(&r);
                }
                Ok(r) => {
                    let status = r.status().as_u16();
                    // A 401 half way through the upload is a lost session, not
                    // a chunk problem: it ends the run as a rejection (#415).
                    if status == 401 {
                        return Err(Error::Auth(format!("tus patch {status}")));
                    }
                    if matches!(status, 403 | 404 | 410) {
                        location = None;
                    }
                    failed = Some(Error::Http {
                        status,
                        url: location_url.clone(),
                        body: "tus patch".into(),
                    });
                    break;
                }
                Err(e) => {
                    failed = Some(e);
                    break;
                }
            }
        }
        if failed.is_none() && offset >= size {
            reporter.finish();
            return Ok(etag);
        }
        let full = failed.as_ref().is_some_and(Error::is_over_quota);
        last = failed;
        if full || attempt == max_retries {
            break;
        }
        backoff(attempt);
    }
    Err(last.unwrap_or_else(|| Error::Transport("tus upload failed".into())))
}

fn head_offset(client: &HttpClient, url: &str) -> Result<(u16, Option<u64>)> {
    let resp = client.request_raw("HEAD", url, &[("Tus-Resumable", "1.0.0")], None)?;
    let status = resp.status().as_u16();
    if !(200..=299).contains(&status) {
        return Ok((status, None));
    }
    let offset = resp
        .headers()
        .get("Upload-Offset")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse().ok());
    Ok((status, offset))
}

fn absolute(base: &str, location: &str) -> String {
    if location.starts_with("http://") || location.starts_with("https://") {
        return location.to_string();
    }
    if let Some(idx) = base.find("://") {
        let rest = &base[idx + 3..];
        let host_end = rest.find('/').map(|i| idx + 3 + i).unwrap_or(base.len());
        if location.starts_with('/') {
            return format!("{}{}", &base[..host_end], location);
        }
    }
    format!("{}/{}", base.trim_end_matches('/'), location)
}

#[allow(dead_code)]
fn write_all(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut f = std::fs::File::create(path)?;
    f.write_all(bytes)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha1_of_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.txt");
        std::fs::write(&p, b"abc").unwrap();
        assert_eq!(
            sha1_hex(&p).unwrap(),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
    }

    #[test]
    fn temp_path_is_stable_so_a_restart_can_resume() {
        let p = Path::new("/tmp/foto.jpg");
        let t = temp_path(p);
        let name = t.file_name().unwrap().to_string_lossy().to_string();
        assert!(name.starts_with(".nextsync-"));
        assert!(name.ends_with(".part"));
        assert_eq!(t, temp_path(p));
        assert_eq!(t.parent(), p.parent());
        assert_ne!(t, temp_path(Path::new("/tmp/Foto.jpg")));
    }

    #[test]
    fn absolute_location() {
        assert_eq!(
            absolute("https://h:9200/dav/spaces/x", "/dav/x/1"),
            "https://h:9200/dav/x/1"
        );
        assert_eq!(
            absolute("https://h:9200/dav/spaces/x", "https://o/p"),
            "https://o/p"
        );
    }

    #[test]
    fn a_known_etag_is_quoted_for_the_precondition() {
        assert_eq!(quoted_etag(Some("e1")).as_deref(), Some("\"e1\""));
    }

    #[test]
    fn an_empty_or_unknown_etag_sends_no_precondition() {
        assert_eq!(quoted_etag(None), None);
        assert_eq!(quoted_etag(Some("")), None);
    }

    #[test]
    fn the_chunked_if_header_names_the_destination() {
        assert_eq!(
            if_header_for("http://h:8080/remote.php/dav/files/user/a.txt", "\"e1\""),
            "</remote.php/dav/files/user/a.txt> ([\"e1\"])"
        );
    }

    #[test]
    fn url_path_keeps_everything_after_the_host() {
        assert_eq!(
            url_path("http://h:8080/remote.php/dav/files/user/a%20b.txt"),
            "/remote.php/dav/files/user/a%20b.txt"
        );
        assert_eq!(url_path("http://h"), "/");
    }

    #[test]
    fn a_failed_rename_never_deletes_the_destination() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("a.txt");
        // A directory at the destination makes every rename fail.
        std::fs::create_dir(&dest).unwrap();
        let tmp = dir.path().join("a.txt.part");
        std::fs::write(&tmp, b"new").unwrap();

        let result = replace_file(&tmp, &dest);

        assert!(result.is_err(), "the rename onto a directory must fail");
        assert!(dest.is_dir(), "the destination must survive the failure");
        assert!(tmp.exists(), "the downloaded part must survive too");
    }
}

#[cfg(test)]
mod progress_tests {
    use super::*;
    use std::sync::Mutex;

    struct Recorder(Mutex<Vec<(u64, u64)>>);

    impl ProgressSink for Recorder {
        fn event(&self, p: Progress) {
            self.0.lock().unwrap().push((p.bytes_done, p.bytes_total));
        }
    }

    #[test]
    fn reporter_emits_start_add_and_finish() {
        let sink = Recorder(Mutex::new(Vec::new()));
        let mut reporter = ProgressReporter::new(&sink, "download", "Docs/big.bin", 1000);
        reporter.add(400);
        reporter.finish();
        let seen = sink.0.lock().unwrap().clone();
        assert_eq!(seen.first(), Some(&(0, 1000)));
        assert_eq!(seen.last(), Some(&(1000, 1000)));
    }

    #[test]
    fn reporter_resumes_from_bytes_already_on_disk() {
        let sink = Recorder(Mutex::new(Vec::new()));
        let mut reporter = ProgressReporter::new(&sink, "download", "Docs/big.bin", 1000);
        reporter.resume_from(600);
        reporter.add(400);
        reporter.finish();
        let seen = sink.0.lock().unwrap().clone();
        assert!(seen.contains(&(600, 1000)));
        assert_eq!(seen.last(), Some(&(1000, 1000)));
    }
}

#[cfg(test)]
mod chunk_resume_tests {
    use super::*;

    /// Resumes a chunked v2 upload that already has its first chunk on the
    /// server. Needs a live Nextcloud:
    /// `NXS_E2E_NC_URL=http://127.0.0.1:8081 cargo test -- --ignored chunked_resume`
    #[test]
    #[ignore]
    fn chunked_resume_reuses_chunks_already_uploaded() {
        let base =
            std::env::var("NXS_E2E_NC_URL").unwrap_or_else(|_| "http://127.0.0.1:8081".into());
        let user = "admin";
        let pass = "admin1234";
        let opts = crate::http::HttpOptions {
            base_url: base.clone(),
            username: user.into(),
            password: pass.into(),
            trust_invalid_certificates: false,
            proxy: None,
            timeout: std::time::Duration::from_secs(60),
        };
        let client = crate::http::HttpClient::new(&opts).expect("client");
        let dir = tempfile::tempdir().expect("tempdir");
        let name = format!("resume-{}.bin", std::process::id());
        let local = dir.path().join(&name);
        let mut data = vec![0u8; CHUNK as usize + 4096];
        for (i, b) in data.iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        std::fs::write(&local, &data).expect("write");

        let mtime = 1_700_000_000i64;
        let dest = format!("{base}/remote.php/dav/files/{user}/nxs-resume/{name}");
        let upload_root = format!("{base}/remote.php/dav/uploads/{user}");
        let seed = format!("{dest}|{}|{mtime}", data.len());
        let id = sha1_hex_bytes(seed.as_bytes())[..16].to_string();
        let folder = format!("{upload_root}/{id}/");
        client.mkcol(&folder).expect("mkcol");
        let _ = client.mkcol(&format!("{base}/remote.php/dav/files/{user}/nxs-resume/"));
        client
            .put_bytes(&format!("{folder}00001"), &data[..CHUNK as usize], &[])
            .expect("seed first chunk");

        let sink = crate::NullSink;
        let cancel = crate::CancelToken::new();
        upload(
            &client,
            &local,
            &dest,
            crate::Provider::Nextcloud,
            &upload_root,
            &base,
            mtime,
            // An existing file with no listed ETag: no precondition.
            Some(""),
            CHUNK,
            0,
            &cancel,
            &sink,
            &name,
            &|_| Ok(()),
        )
        .expect("upload resumes");

        let mut reader = client.get_reader(&dest).expect("download");
        let mut out = Vec::new();
        std::io::copy(&mut reader, &mut out).expect("read");
        assert_eq!(out.len(), data.len(), "remote size matches");
        assert_eq!(out, data, "resumed upload is byte identical");
        let _ = client.delete(&dest);
    }
}

/// Split `size` bytes into the ranges a parallel download requests (#272).
/// Ranges are contiguous and cover the whole file; the last one takes the
/// remainder so no byte is left out.
pub fn split_ranges(size: u64, streams: u32) -> Vec<(u64, u64)> {
    if size == 0 {
        return Vec::new();
    }
    let streams = u64::from(streams.max(1)).min(size);
    let chunk = size / streams;
    let mut out = Vec::with_capacity(streams as usize);
    let mut start = 0;
    for index in 0..streams {
        let end = if index + 1 == streams {
            size - 1
        } else {
            start + chunk - 1
        };
        out.push((start, end));
        start = end + 1;
    }
    out
}

/// Ranges already written into `part`, read from its `<part>.ranges` sidecar.
/// A missing or unreadable sidecar means nothing was finished yet.
pub fn completed_ranges(part: &std::path::Path) -> Vec<(u64, u64)> {
    let Ok(text) = std::fs::read_to_string(ranges_sidecar(part)) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| {
            let (start, end) = line.split_once('-')?;
            Some((start.parse().ok()?, end.parse().ok()?))
        })
        .collect()
}

/// Remember a finished range so a restart does not fetch it again (#272).
pub fn mark_range_complete(part: &std::path::Path, range: (u64, u64)) -> std::io::Result<()> {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(ranges_sidecar(part))?;
    writeln!(file, "{}-{}", range.0, range.1)
}

fn ranges_sidecar(part: &std::path::Path) -> std::path::PathBuf {
    let mut name = part.as_os_str().to_owned();
    name.push(".ranges");
    std::path::PathBuf::from(name)
}

/// The etag a part file was started from, so a restart does not mix versions
/// of the same file (issue #272).
fn version_sidecar(part: &std::path::Path) -> std::path::PathBuf {
    let mut name = part.as_os_str().to_owned();
    name.push(".etag");
    std::path::PathBuf::from(name)
}

fn version_of(part: &std::path::Path) -> Option<String> {
    std::fs::read_to_string(version_sidecar(part))
        .ok()
        .map(|value| value.trim().to_string())
}

fn remember_version(part: &std::path::Path, etag: Option<&str>) -> std::io::Result<()> {
    std::fs::write(version_sidecar(part), etag.unwrap_or_default())
}

#[cfg(test)]
mod multipart_download_tests {
    use super::{completed_ranges, mark_range_complete, split_ranges};

    #[test]
    fn ranges_cover_the_whole_file_once() {
        assert_eq!(split_ranges(10, 3), vec![(0, 2), (3, 5), (6, 9)]);
        assert_eq!(split_ranges(1, 4), vec![(0, 0)]);
        assert!(split_ranges(0, 4).is_empty());
        let covered: u64 = split_ranges(1_000_000, 7)
            .iter()
            .map(|(start, end)| end - start + 1)
            .sum();
        assert_eq!(covered, 1_000_000);
    }

    #[test]
    fn a_finished_range_survives_in_the_sidecar() {
        let dir = std::env::temp_dir().join(format!("nextsync-ranges-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let part = dir.join("file.part");
        assert!(completed_ranges(&part).is_empty());

        mark_range_complete(&part, (0, 99)).unwrap();
        mark_range_complete(&part, (100, 199)).unwrap();

        assert_eq!(completed_ranges(&part), vec![(0, 99), (100, 199)]);
        std::fs::remove_dir_all(&dir).ok();
    }
}
