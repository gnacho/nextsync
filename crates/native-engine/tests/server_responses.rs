//! What the engine does with listings that are huge (#388), broken or carry
//! names that cannot exist here (#389).

mod support;

use native_engine::http::{parse_multistatus, HttpClient, HttpOptions};
use native_engine::transfer::upload;
use native_engine::{Engine, EngineConfig, Error, NullSink, Provider, StateDb, SyncSummary};
use std::path::Path;
use support::Server;

const PREFIX: &str = "/remote.php/dav/files/user";

fn config(server: &Server, root: &Path) -> EngineConfig {
    let mut cfg = EngineConfig::new(
        Provider::Nextcloud,
        server.url.clone(),
        "user",
        "secret",
        root,
        "",
    );
    cfg.delete_guard.enabled = false;
    cfg.max_retries = 0;
    cfg
}

fn try_sync(server: &Server, root: &Path) -> native_engine::Result<SyncSummary> {
    Engine::new(config(server, root)).run(&NullSink, &Default::default())
}

fn sync(server: &Server, root: &Path) -> SyncSummary {
    try_sync(server, root).unwrap()
}

/// `docs/a.txt`, `docs/b.txt` and `other.txt`, synchronized.
fn synced() -> (Server, tempfile::TempDir) {
    let server = Server::start();
    server.mkdir("docs");
    server.write("docs/a.txt", "a");
    server.write("docs/b.txt", "b");
    server.write("other.txt", "other");
    let root = tempfile::tempdir().unwrap();
    assert_eq!(sync(&server, root.path()).downloaded, 3);
    (server, root)
}

fn multistatus(responses: &str) -> String {
    format!("<?xml version=\"1.0\"?><d:multistatus xmlns:d=\"DAV:\" xmlns:oc=\"http://owncloud.org/ns\">{responses}</d:multistatus>")
}

/// One entry below the synced root; a name ending in `/` is a folder.
fn response(name: &str) -> String {
    let kind = if name.ends_with('/') || name.is_empty() {
        "<d:resourcetype><d:collection/></d:resourcetype>"
    } else {
        "<d:resourcetype/><d:getcontentlength>1</d:getcontentlength>"
    };
    format!(
        "<d:response><d:href>{PREFIX}/{name}</d:href><d:propstat><d:prop><d:getetag>\"x\"</d:getetag>{kind}</d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>"
    )
}

/// `docs` is listed again, answers `response`, and nothing of it is lost here
/// nor is the run taken for a clean one.
fn docs_survive(break_it: impl FnOnce(&Server)) {
    let (server, root) = synced();
    server.write("docs/new.txt", "new");
    std::fs::remove_file(root.path().join("other.txt")).unwrap();
    break_it(&server);

    let summary = sync(&server, root.path());
    assert_eq!(summary.errors, 1, "{summary:?}");
    assert_eq!(summary.deleted_local, 0, "{summary:?}");
    assert_eq!(summary.deleted_remote, 0, "{summary:?}");
    assert!(root.path().join("docs/a.txt").exists());
    assert!(root.path().join("docs/b.txt").exists());
}

// #388

#[test]
fn a_listing_larger_than_ten_mebibytes_is_synced() {
    let server = Server::start();
    server.mkdir("photos");
    server.write("photos/a.txt", "a");
    let padding = format!("<!--{}-->", "x".repeat(11 << 20));
    server.answer(
        "PROPFIND",
        "photos",
        207,
        multistatus(&format!(
            "{padding}{}{}",
            response("photos/"),
            response("photos/a.txt")
        )),
    );
    let root = tempfile::tempdir().unwrap();

    let summary = sync(&server, root.path());
    assert_eq!((summary.errors, summary.downloaded), (0, 1), "{summary:?}");
}

/// A gzip body of one repeated byte, `blocks * 258` bytes once expanded. The
/// trailer is not right, which only matters to whoever reads to the end.
fn gzip_bomb(blocks: usize) -> Vec<u8> {
    let mut out = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff];
    let (mut bits, mut count) = (0u32, 0);
    let mut put = |out: &mut Vec<u8>, value: u32, width: u32| {
        bits |= value << count;
        count += width;
        while count >= 8 {
            out.push(bits as u8);
            bits >>= 8;
            count -= 8;
        }
    };
    // Final block, fixed Huffman codes (written most significant bit first).
    put(&mut out, 0b011, 3);
    let reversed = |code: u32, width: u32| code.reverse_bits() >> (32 - width);
    put(&mut out, reversed(0x30 + u32::from(b' '), 8), 8);
    for _ in 0..blocks {
        put(&mut out, reversed(0b1100_0101, 8), 8); // length 258
        put(&mut out, 0, 5); // distance 1
    }
    put(&mut out, 0, 7);
    put(&mut out, 0, 8);
    out
}

#[test]
fn a_listing_over_the_limit_once_expanded_fails_and_says_why() {
    let body = gzip_bomb((300 << 20) / 258);
    let mut raw = format!(
        "HTTP/1.1 207 Test\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    raw.extend(body);
    let server = Server::start();
    server.answer_raw("PROPFIND", "", raw);
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("mine.txt"), "mine").unwrap();

    let error = try_sync(&server, root.path()).unwrap_err().to_string();
    assert!(error.contains("larger than 256 MiB"), "{error}");
    assert!(root.path().join("mine.txt").exists());
    assert!(!server.exists("mine.txt"));
}

#[test]
fn a_listing_cut_short_by_the_connection_deletes_nothing() {
    docs_survive(|server| {
        let body = multistatus(&(response("docs/") + &response("docs/new.txt")));
        let mut raw = format!(
            "HTTP/1.1 207 Test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len() + 500
        )
        .into_bytes();
        raw.extend(body.into_bytes());
        server.answer_raw("PROPFIND", "docs", raw);
    });
}

#[test]
fn a_listing_cut_between_two_entries_deletes_nothing() {
    docs_survive(|server| {
        let body = multistatus(&(response("docs/") + &response("docs/new.txt")));
        let body = body.strip_suffix("</d:multistatus>").unwrap();
        server.answer("PROPFIND", "docs", 207, body);
    });
}

#[test]
fn a_listing_may_take_longer_than_a_short_request_while_data_moves() {
    let server = Server::start();
    server.write("a.txt", "a");
    server.mkdir("photos");
    server.write("photos/b.txt", "b");
    let body = multistatus(&(response("photos/") + &response("photos/b.txt")));
    server.answer("PROPFIND", "photos", 207, body);
    server.trickle(std::time::Duration::from_millis(400));
    let root = tempfile::tempdir().unwrap();
    let mut cfg = config(&server, root.path());
    cfg.timeout = std::time::Duration::from_secs(1);

    let summary = Engine::new(cfg)
        .run(&NullSink, &Default::default())
        .unwrap();
    assert_eq!((summary.errors, summary.downloaded), (0, 2), "{summary:?}");
}

// #389

#[test]
fn a_percent_sign_before_a_multibyte_character_is_kept_as_text() {
    for name in ["%aé", "%é", "%+1", "a%", "%a"] {
        let entries = parse_multistatus(
            &multistatus(&response(name)),
            &format!("http://cloud.example.com{PREFIX}"),
        )
        .unwrap();
        assert_eq!(entries[0].path, name);
    }
}

#[test]
fn deeply_nested_xml_is_an_error_and_not_a_stack_overflow() {
    let nested = format!("{}{}", "<a>".repeat(50_000), "</a>".repeat(50_000));
    let xml = multistatus(&nested);
    std::thread::Builder::new()
        .stack_size(2 << 20)
        .spawn(move || parse_multistatus(&xml, "").unwrap_err())
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn markup_inside_comments_and_attributes_does_not_count_as_depth() {
    let noise = format!(
        "<!--{0}--><x a=\"/>\" b='>'><![CDATA[{0}]]></x>{1}",
        "<a>".repeat(200),
        "<b/>".repeat(200)
    );
    let xml = multistatus(&(noise + &response("a.txt")));
    let url = format!("http://cloud.example.com{PREFIX}");
    assert_eq!(parse_multistatus(&xml, &url).unwrap().len(), 1);
}

#[test]
fn an_absurd_date_is_unknown_and_not_an_overflow() {
    for date in [
        "Sun, 06 Nov 9223372036854775807 08:49:37 GMT",
        "Sun, 9223372036854775807 Nov 1994 08:49:37 GMT",
        "Sun, 06 Nov 1994 9223372036854775807:49:37 GMT",
        "Sun, 06 Nov 1994 08:9223372036854775807:37 GMT",
        "Sun, 06 Nov 1994 08:49:9223372036854775807 GMT",
        "Sun, 06 Nov -9223372036854775808 08:49:37 GMT",
    ] {
        assert_eq!(native_engine::http::parse_http_date(date), None, "{date}");
    }
}

#[test]
fn a_page_that_is_not_a_listing_deletes_nothing() {
    // A single file asked about, where there is no folder to compare with.
    assert!(parse_multistatus("<html/>", "").is_err());
    for status in [200, 207] {
        docs_survive(|server| {
            server.answer(
                "PROPFIND",
                "docs",
                status,
                "<html><body>Back soon</body></html>",
            );
        });
    }
}

#[test]
fn an_entry_without_an_href_deletes_nothing() {
    docs_survive(|server| {
        let nameless = response("docs/a.txt").replace("d:href", "d:other");
        let body = multistatus(&(response("docs/") + &nameless + &response("docs/b.txt")));
        server.answer("PROPFIND", "docs", 207, body);
    });
}

#[test]
fn entries_of_another_folder_delete_nothing() {
    docs_survive(|server| {
        let body = multistatus(&response("docs/a.txt")).replace(PREFIX, "/elsewhere");
        server.answer("PROPFIND", "docs", 207, body);
    });
}

#[test]
fn a_name_that_leaves_the_folder_fails_the_listing() {
    docs_survive(|server| {
        let body = multistatus(&(response("docs/") + &response("docs/%2e%2e")));
        server.answer("PROPFIND", "docs", 207, body);
    });
}

#[test]
fn a_broken_listing_of_the_whole_folder_ends_the_run_with_the_reason() {
    let (server, root) = synced();
    server.write("new.txt", "new");
    server.answer("PROPFIND", "", 207, "<d:multistatus xmlns:d=\"DAV:\">");

    let error = try_sync(&server, root.path()).unwrap_err().to_string();
    assert!(error.contains("invalid xml"), "{error}");
    assert!(root.path().join("docs/a.txt").exists());
}

#[test]
fn an_upload_offset_past_the_end_of_the_file_is_not_a_finished_upload() {
    let server = Server::start();
    let created = "HTTP/1.1 201 Test\r\nLocation: /remote.php/dav/files/user/up\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    server.answer_raw("POST", "", created.into());
    let offset =
        "HTTP/1.1 200 Test\r\nUpload-Offset: 999\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    server.answer_raw("HEAD", "up", offset.into());
    let root = tempfile::tempdir().unwrap();
    let local = root.path().join("a.txt");
    std::fs::write(&local, "abc").unwrap();
    let http = HttpClient::new(&HttpOptions {
        base_url: server.url.clone(),
        username: "user".into(),
        password: "secret".into(),
        trust_invalid_certificates: false,
        proxy: None,
        timeout: std::time::Duration::from_secs(5),
    })
    .unwrap();
    let space = format!("{}{PREFIX}", server.url);

    let result = upload(
        &http,
        &local,
        &format!("{space}/a.txt"),
        Provider::OpenCloud,
        &space,
        &space,
        0,
        None,
        0,
        0,
        &Default::default(),
        &NullSink,
        "a.txt",
        &|_| Ok(()),
    );
    let error = result.unwrap_err().to_string();
    assert!(error.contains("past the 3 bytes"), "{error}");
}

// #389: a backslash is a legal name on some servers and not here.

#[test]
fn a_backslash_name_does_not_stop_local_deletions_from_reaching_the_server() {
    let (server, root) = synced();
    server.write("docs/x\\y.txt", "odd");
    std::fs::remove_file(root.path().join("docs/a.txt")).unwrap();

    let summary = sync(&server, root.path());
    assert_eq!(
        (summary.errors, summary.deleted_remote),
        (0, 1),
        "{summary:?}"
    );
    assert!(!server.exists("docs/a.txt"));
    assert_eq!(summary.not_synced, ["docs/x\\y.txt"]);

    // It is still there, so every later run says so.
    for _ in 0..3 {
        let summary = sync(&server, root.path());
        assert_eq!(summary.not_synced, ["docs/x\\y.txt"], "{summary:?}");
        assert_eq!(summary.deleted_remote, 0);
    }
    assert!(server.exists("docs/x\\y.txt"));
}

#[test]
fn a_backslash_name_does_not_stop_server_deletions_from_arriving() {
    let (server, root) = synced();
    server.write("x\\y.txt", "odd");
    server.remove("docs/a.txt");

    let summary = sync(&server, root.path());
    assert_eq!(summary.deleted_local, 1, "{summary:?}");
    assert!(!root.path().join("docs/a.txt").exists());
    assert!(summary.deletions_held_by.is_empty());
}

#[test]
fn a_folder_deleted_here_is_not_deleted_with_a_file_never_shown() {
    let (server, root) = synced();
    server.mkdir("docs/deep");
    server.write("docs/deep/x\\y.txt", "odd");
    sync(&server, root.path());
    std::fs::remove_dir_all(root.path().join("docs")).unwrap();

    for _ in 0..3 {
        sync(&server, root.path());
    }
    assert!(server.exists("docs/deep/x\\y.txt"));
    assert!(!server.exists("docs/a.txt"));
    assert!(!server.exists("docs/b.txt"));
}

#[test]
fn a_synced_file_renamed_to_a_backslash_name_keeps_its_local_copy() {
    let (server, root) = synced();
    server.rename("docs/a.txt", "docs/x\\a.txt");

    for _ in 0..3 {
        let summary = sync(&server, root.path());
        assert_eq!(summary.deleted_local, 0, "{summary:?}");
    }
    assert!(root.path().join("docs/a.txt").exists());
    assert!(!server.exists("docs/a.txt"), "not uploaded back either");
}

#[test]
fn a_backslash_folder_holds_server_deletions_back() {
    let (server, root) = synced();
    server.mkdir("x\\y");
    // It may have been moved in there, where nothing is listed.
    server.remove("docs/a.txt");
    std::fs::remove_file(root.path().join("docs/b.txt")).unwrap();

    let summary = sync(&server, root.path());
    assert_eq!(
        (summary.deleted_local, summary.deleted_remote),
        (0, 1),
        "{summary:?}"
    );
    assert!(!summary.deletions_held_by.is_empty());
    assert!(root.path().join("docs/a.txt").exists());

    server.remove("x\\y");
    let summary = sync(&server, root.path());
    assert_eq!(summary.deleted_local, 1, "{summary:?}");
    assert!(summary.not_synced.is_empty());
}

#[test]
fn a_run_rejected_at_the_end_does_not_settle_a_folder_with_a_hidden_name() {
    let (server, root) = synced();
    let server = std::sync::Arc::new(server);
    server.mkdir("docs/deep");
    server.write("docs/deep/x\\y.txt", "never shown");
    std::fs::write(root.path().join("z.txt"), "z").unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    server.on("PUT", "z.txt", move || {
        let _ = tx.send(());
    });
    server.slow_answers(std::time::Duration::from_millis(150));
    let other = std::sync::Arc::clone(&server);
    let rejecter = std::thread::spawn(move || {
        rx.recv().unwrap();
        other.fail("PROPFIND", "", 401, 1);
    });
    let run = Engine::new(config(&server, root.path())).run(&NullSink, &Default::default());
    assert!(matches!(run, Err(Error::Auth(_))), "{run:?}");
    rejecter.join().unwrap();

    sync(&server, root.path());
    sync(&server, root.path());
    std::fs::remove_dir_all(root.path().join("docs")).unwrap();
    sync(&server, root.path());
    assert!(server.exists("docs/deep/x\\y.txt"));
}

/// Journal these folders and the root as seen, with the walk after the update
/// still to be made.
fn store_as_an_older_version(server: &Server, root: &Path, dirs: &[&str]) {
    let db = StateDb::open(&native_engine::journal_path(root)).unwrap();
    for dir in dirs {
        db.set_etag(dir, server.etag(dir).trim_matches('"'))
            .unwrap();
    }
    db.set_meta("root_etag", server.etag("").trim_matches('"'))
        .unwrap();
    db.set_meta("full_walk", "").unwrap();
}

/// A journal left by the version before: folders with a name it could not use
/// were stored as seen and up to date.
#[test]
fn a_journal_written_while_blind_does_not_lose_the_hidden_file() {
    let (server, root) = synced();
    server.mkdir("docs/deep");
    server.write("docs/deep/x\\y.txt", "never shown");
    sync(&server, root.path());
    store_as_an_older_version(&server, root.path(), &["docs/deep", "docs"]);

    std::fs::remove_dir_all(root.path().join("docs")).unwrap();
    sync(&server, root.path());
    assert!(server.exists("docs/deep/x\\y.txt"));
}

#[test]
fn a_subfolder_that_cannot_be_listed_is_named_with_the_reason() {
    let (server, root) = synced();
    server.write("docs/new.txt", "new");
    server.answer("PROPFIND", "docs", 207, multistatus(""));

    let summary = sync(&server, root.path());
    assert_eq!(summary.errors, 1, "{summary:?}");
    assert_eq!(summary.unlisted.len(), 1, "{summary:?}");
    assert_eq!(summary.unlisted[0].0, "docs");
    assert!(
        summary.unlisted[0].1.contains("the listing is empty"),
        "{summary:?}"
    );
}

#[test]
fn a_hidden_folder_with_a_backslash_holds_nothing_back() {
    let (server, root) = synced();
    server.mkdir(".cache\\x");
    server.remove("other.txt");

    let summary = sync(&server, root.path());
    assert_eq!(summary.deleted_local, 1, "{summary:?}");
    assert!(summary.not_synced.is_empty(), "{summary:?}");
    assert!(summary.deletions_held_by.is_empty(), "{summary:?}");
}

#[test]
fn a_folder_kept_on_the_server_says_which_name_keeps_it() {
    let (server, root) = synced();
    server.write("docs/x\\y.txt", "never shown");
    sync(&server, root.path());
    std::fs::remove_dir_all(root.path().join("docs")).unwrap();

    let summary = sync(&server, root.path());
    assert_eq!(summary.deletions_held_by, ["docs/x\\y.txt"], "{summary:?}");
    assert!(server.exists("docs/x\\y.txt"));
}

#[test]
fn a_listing_is_trusted_only_for_the_folder_asked_for() {
    let url = format!("http://host{PREFIX}/docs");
    let beside = multistatus(&response("docs2/a.txt"));
    assert!(parse_multistatus(&beside, &url).is_err());
    assert!(parse_multistatus(&multistatus(""), &url).is_err());
    let absolute =
        multistatus(&response("docs/a.txt")).replace(PREFIX, &format!("http://other{PREFIX}"));
    assert_eq!(parse_multistatus(&absolute, &url).unwrap()[0].path, "a.txt");
}

#[test]
fn a_flood_of_attributes_is_refused() {
    let element = "<a b='' c='' d='' e='' f='' g='' h='' i='' j='' k=''/>";
    let xml = multistatus(&element.repeat(200_001));
    let error = parse_multistatus(&xml, "").unwrap_err().to_string();
    assert!(error.contains("too many attributes"), "{error}");
}

#[test]
fn a_folder_that_could_not_be_listed_after_the_update_is_still_looked_into() {
    let (server, root) = synced();
    server.mkdir("docs/deep");
    server.write("docs/deep/x\\y.txt", "never shown");
    sync(&server, root.path());
    let db = StateDb::open(&native_engine::journal_path(root.path())).unwrap();
    db.set_etag("docs/deep", server.etag("docs/deep").trim_matches('"'))
        .unwrap();
    db.set_meta("full_walk", "").unwrap();
    drop(db);

    server.fail("PROPFIND", "docs", 403, 1);
    assert_eq!(sync(&server, root.path()).errors, 1);
    sync(&server, root.path());
    std::fs::remove_dir_all(root.path().join("docs")).unwrap();
    sync(&server, root.path());
    assert!(server.exists("docs/deep/x\\y.txt"));
}

#[test]
fn a_folder_deleted_here_keeps_a_hidden_entry_it_never_showed() {
    let (server, root) = synced();
    server.mkdir("docs/.cache\\x");
    sync(&server, root.path());
    std::fs::remove_dir_all(root.path().join("docs")).unwrap();

    let summary = sync(&server, root.path());
    assert_eq!(summary.deletions_held_by, ["docs/.cache\\x"], "{summary:?}");
    assert!(server.exists("docs/.cache\\x"));
}

/// The run ends in the transfers, before any folder is settled: what an older
/// version stored has to be forgotten by then.
#[test]
fn a_run_rejected_while_uploading_forgets_what_an_older_version_stored() {
    let (server, root) = synced();
    server.mkdir("docs/deep");
    server.write("docs/deep/x\\y.txt", "never shown");
    sync(&server, root.path());
    store_as_an_older_version(&server, root.path(), &["docs/deep", "docs"]);
    std::fs::write(root.path().join("z.txt"), "z").unwrap();
    server.fail("PUT", "z.txt", 401, 1);
    let run = Engine::new(config(&server, root.path())).run(&NullSink, &Default::default());
    assert!(matches!(run, Err(Error::Auth(_))), "{run:?}");

    sync(&server, root.path());
    std::fs::remove_dir_all(root.path().join("docs")).unwrap();
    sync(&server, root.path());
    assert!(server.exists("docs/deep/x\\y.txt"));
}

#[test]
fn an_unlisted_folder_forgets_what_an_older_version_stored_for_it() {
    let (server, root) = synced();
    server.write("docs/x\\y.txt", "never shown");
    sync(&server, root.path());
    store_as_an_older_version(&server, root.path(), &["docs"]);

    server.fail("PROPFIND", "docs", 403, 1);
    assert_eq!(sync(&server, root.path()).errors, 1);
    sync(&server, root.path());
    std::fs::remove_dir_all(root.path().join("docs")).unwrap();
    sync(&server, root.path());
    assert!(server.exists("docs/x\\y.txt"));
}
