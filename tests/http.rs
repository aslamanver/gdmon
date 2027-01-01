//! The real HTTP code against a small scripted server on this computer.

use gdmon::auth::Auth;
use gdmon::drive::{Drive, HttpDrive, Update};
use gdmon::error::Error;
use gdmon::progress::{carry, Progress};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::thread::JoinHandle;
use std::time::Duration;

struct Seen {
    line: String,
    headers: String,
    body: Vec<u8>,
}

impl Seen {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
    fn target(&self) -> String {
        url::Url::parse("http://x").unwrap().join(self.line.split(' ').nth(1).unwrap()).unwrap()
            .query_pairs().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("&")
    }
}

/// Answer one request per scripted reply, then return what was received.
/// "{BASE}" in a reply becomes the server's address.
fn serve(replies: Vec<String>) -> (HttpDrive, JoinHandle<Vec<Seen>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let mut drive = HttpDrive::with_base(Auth::fixed("secret"), &base);
    (drive.pause, drive.chunk) = (Duration::from_millis(1), 4 << 20);
    let server = std::thread::spawn(move || {
        replies.into_iter().map(|reply| {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream);
            let (mut line, mut headers, mut length) = (String::new(), String::new(), 0);
            reader.read_line(&mut line).unwrap();
            loop {
                let mut h = String::new();
                reader.read_line(&mut h).unwrap();
                if h.trim().is_empty() { break; }
                if let Some(n) = h.to_lowercase().strip_prefix("content-length:") { length = n.trim().parse().unwrap(); }
                headers += &h.to_lowercase();
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            reader.into_inner().write_all(reply.replace("{BASE}", &base).as_bytes()).unwrap();
            Seen { line, headers, body }
        }).collect()
    });
    (drive, server)
}

fn reply(status: &str, headers: &str, body: &str) -> String {
    format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n{headers}\r\n{body}", body.len())
}
fn ok(body: &str) -> String {
    reply("200 OK", "", body)
}

const FILE: &str = r#"{"id":"f1","name":"a.txt","mimeType":"text/plain","md5Checksum":"ABC","size":"12","parents":["p"],"trashed":false}"#;

#[test]
fn listing_follows_pages_and_quotes_names() {
    let (drive, server) = serve(vec![
        ok(&format!(r#"{{"nextPageToken":"t2","files":[{FILE}]}}"#)), ok(&format!(r#"{{"files":[{FILE}]}}"#))]);
    let found = drive.children("p", Some(r"it's \ ok")).unwrap();
    assert_eq!((found.len(), found[0].size, found[0].md5.as_deref()), (2, 12, Some("abc")));
    let seen = server.join().unwrap();
    assert!(seen[0].target().contains(r"q='p' in parents and trashed = false and name = 'it\'s \\ ok'"));
    assert!(seen[0].headers.contains("authorization: bearer secret"));
    assert!(seen[1].target().contains("pageToken=t2"));
}

#[test]
fn storage_may_have_no_limit() {
    let (drive, server) = serve(vec![
        ok(r#"{"storageQuota":{"limit":"16106127360","usage":"9720000000"}}"#), ok(r#"{"storageQuota":{"usage":"5"}}"#), ok("{}")]);
    assert_eq!(drive.storage().unwrap(), (9_720_000_000, Some(16_106_127_360)));
    assert_eq!(drive.storage().unwrap(), (5, None));
    assert!(drive.storage().is_err());
    assert!(server.join().unwrap()[0].target().contains("fields=storageQuota(limit,usage)"));
}

#[test]
fn several_folders_are_listed_with_one_request() {
    let (drive, server) = serve(vec![ok(&format!(r#"{{"files":[{FILE}]}}"#))]);
    assert_eq!(drive.children_of(&["p".into(), "q".into()]).unwrap().len(), 1);
    assert!(server.join().unwrap()[0].target().contains("q=('p' in parents or 'q' in parents) and trashed = false"));
}

#[test]
fn incomplete_listing_is_not_trusted() {
    let (drive, server) = serve(vec![ok(r#"{"incompleteSearch":true,"files":[]}"#)]);
    assert!(matches!(drive.children("p", None), Err(Error::Temporary(_))));
    server.join().unwrap();
}

#[test]
fn retries_temporary_errors_but_not_refusals() {
    let limited = r#"{"error":{"errors":[{"reason":"userRateLimitExceeded"}]}}"#;
    let (drive, server) = serve(vec![
        reply("503 Busy", "", ""), reply("403 No", "", limited), reply("429 Slow", "", ""), ok(FILE)]);
    assert_eq!(drive.get("f1").unwrap().unwrap().name, "a.txt");
    server.join().unwrap();
    let (drive, server) = serve(vec![reply("403 No", "", r#"{"error":{"message":"storage is full"}}"#)]);
    assert!(matches!(drive.get("f1"), Err(Error::Http(403, m)) if m == "storage is full"));
    server.join().unwrap();
    let (drive, server) = serve(vec![reply("404 No", "", "{}")]);
    assert!(drive.get("f1").unwrap().is_none());
    server.join().unwrap();
}

#[test]
fn creating_is_never_repeated() {
    // A second request would find no server and fail differently.
    let (drive, server) = serve(vec![reply("503 Busy", "", "")]);
    assert!(matches!(drive.create_folder("n1", "d", "p"), Err(Error::Temporary(m)) if m == "HTTP 503"));
    let seen = server.join().unwrap();
    assert!(seen[0].text().contains(r#""parents":["p"]"#));
}

#[test]
fn dates_come_with_the_folder() {
    let (drive, server) = serve(vec![
        ok(r#"{"id":"d","name":"D","mimeType":"application/vnd.google-apps.folder","createdTime":"2024-05-03T12:00:00.000Z","modifiedTime":"2025-06-04T12:00:00.000Z"}"#),
        reply("404 Not Found", "", "{}"),
    ]);
    let (folder, dates) = drive.get_dated("d").unwrap().unwrap();
    assert!(folder.is_folder() && dates == ["2024-05-03T12:00:00.000Z", "2025-06-04T12:00:00.000Z"]);
    assert!(drive.get_dated("d").unwrap().is_none());
    assert!(server.join().unwrap()[0].target().contains(",createdTime,modifiedTime"));
}

#[test]
fn new_items_get_reserved_ids() {
    let (drive, server) = serve(vec![ok(r#"{"ids":["x1","x2"]}"#), ok(FILE), ok(r#"{"ids":["x3"]}"#)]);
    let ids = [drive.new_id().unwrap(), drive.new_id().unwrap()];
    drive.create_folder(&ids[0], "d", "p").unwrap();
    assert_eq!((ids.map(|id| id.len()), drive.new_id().unwrap().as_str()), ([2, 2], "x3"));
    let seen = server.join().unwrap();
    assert!(seen[0].line.starts_with("GET /drive/v3/files/generateIds?count=1000"));
    assert!(seen[1].text().contains(r#""id":"x"#), "{}", seen[1].text());
}

#[test]
fn rate_limited_create_is_repeated() {
    // Drive refused it outright, so there is no risk of a duplicate.
    let (drive, server) = serve(vec![reply("429 Slow", "", ""), ok(FILE)]);
    assert_eq!(drive.create_folder("n1", "d", "p").unwrap().id, "f1");
    server.join().unwrap();
}

#[test]
fn only_the_refused_request_waits() {
    let slow = r#"{"error":{"message":"Slow down.","errors":[{"reason":"userRateLimitExceeded"}]}}"#;
    let (mut drive, server) = serve(vec![reply("403 No", "", slow), ok(FILE), ok(FILE), ok(FILE)]);
    let dir = tempfile::tempdir().unwrap();
    (drive.pause, drive.log) = (Duration::from_millis(800), Some((dir.path().join("log"), "Local folder: /x\n".into())));
    let begun = std::time::Instant::now();
    std::thread::scope(|s| {
        let refused = s.spawn(|| { drive.get("f1").unwrap(); begun.elapsed() });
        std::thread::sleep(Duration::from_millis(200));
        assert!(!drive.mood().refusing.is_zero());
        drive.get("f1").unwrap();
        drive.get("f1").unwrap();
        assert!(begun.elapsed() < Duration::from_millis(700), "the others go on");
        assert!(drive.mood().refusing.is_zero());
        assert!(refused.join().unwrap() >= Duration::from_millis(800));
    });
    let log = std::fs::read_to_string(dir.path().join("log")).unwrap();
    assert!(log.starts_with("Local folder: /x\n\n2"), "{log}");
    assert!(log.contains("GET: 1 refused") && log.contains("403 userRateLimitExceeded: Slow down."), "{log}");
    server.join().unwrap();
}

/// Not only once Drive has confirmed them, which takes minutes on a slow line.
#[test]
fn bytes_are_counted_while_they_are_sent() {
    let dir = tempfile::tempdir().unwrap();
    for size in [4 << 20, 12 << 20] {
        let large = size > 5 << 20;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let mut drive = HttpDrive::with_base(Auth::fixed("secret"), &base);
        (drive.chunk, drive.patience) = (16 << 20, Duration::from_secs(5));
        std::fs::write(dir.path().join("f"), vec![b'x'; size]).unwrap();
        let mut progress = Progress::new(Box::new(|_| ()), Box::new(|| (80, 24)));
        let file = progress.start("k", "f", size as u64);
        assert_eq!(file.is_some(), large);
        std::thread::scope(|s| {
            let upload = s.spawn(|| {
                carry(file.clone());
                drive.create_file("f1", &dir.path().join("f"), "f", "p").unwrap()
            });
            let accept = || {
                let (stream, _) = listener.accept().unwrap();
                let (mut reader, mut headers) = (BufReader::new(stream), String::new());
                while !headers.ends_with("\r\n\r\n") {
                    reader.read_line(&mut headers).unwrap();
                }
                let headers = headers.to_lowercase();
                assert!(!headers.contains("transfer-encoding"), "{headers}");
                let length = headers.split("\ncontent-length: ").nth(1).unwrap().lines().next().unwrap();
                (reader, vec![0; length.parse().unwrap()])
            };
            if large {
                let (mut reader, mut body) = accept();
                reader.read_exact(&mut body).unwrap();
                reader.get_mut().write_all(reply("200 OK", &format!("Location: {base}/s\r\n"), "").as_bytes()).unwrap();
            }
            let (mut reader, mut body) = accept();
            let half = body.len() / 2;
            reader.read_exact(&mut body[..half]).unwrap();
            let mood = drive.mood();
            assert!(mood.sent as usize >= half && drive.mood().unanswered as usize >= if large { 0 } else { half });
            assert!(file.as_ref().is_none_or(|f| f.done() as usize >= half), "the bar goes on");
            reader.read_exact(&mut body[half..]).unwrap();
            reader.get_mut().write_all(ok(FILE).as_bytes()).unwrap();
            assert_eq!(upload.join().unwrap().id, "f1");
            assert_eq!(body.iter().filter(|b| **b == b'x').count() / 1000, size / 1000, "all of it arrives");
            assert_eq!(drive.mood().unanswered, 0);
        });
    }
}

/// A connection that is used again and then dies without a word.
#[test]
fn a_dead_connection_does_not_hold_up_forever() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut drive = HttpDrive::with_base(Auth::fixed("secret"), &format!("http://{}", listener.local_addr().unwrap()));
    (drive.pause, drive.patience) = (Duration::from_millis(1), Duration::from_millis(300));
    let server = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        while line != "\r\n" {
            line.clear();
            reader.read_line(&mut line).unwrap();
        }
        let answer = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{FILE}", FILE.len());
        reader.get_mut().write_all(answer.as_bytes()).unwrap();
        // Take the second request, but never answer.
        let mut rest = Vec::new();
        let _ = reader.read_to_end(&mut rest);
        String::from_utf8_lossy(&rest).into_owned()
    });
    drive.get("f1").unwrap();
    let begun = std::time::Instant::now();
    assert!(matches!(drive.create_folder("n1", "new", "p"), Err(Error::Temporary(_))));
    assert!(begun.elapsed() < Duration::from_secs(3), "{:?}", begun.elapsed());
    drop(drive);
    assert!(server.join().unwrap().starts_with("POST"), "the connection was used again");
}

/// Many open connections die at once, as when the network changes.
#[test]
fn dead_connections_are_not_tried_one_after_another() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
    use std::sync::Arc;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut drive = HttpDrive::with_base(Auth::fixed("secret"), &format!("http://{}", listener.local_addr().unwrap()));
    (drive.pause, drive.patience) = (Duration::from_millis(1), Duration::from_millis(400));
    let (dead, opened) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicUsize::new(0)));
    let (died, count) = (dead.clone(), opened.clone());
    std::thread::spawn(move || for stream in listener.incoming() {
        let (old, died) = (!died.load(SeqCst), died.clone());
        count.fetch_add(1, SeqCst);
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stream.unwrap());
            loop {
                let mut line = String::new();
                while line.trim() != "" || line.is_empty() {
                    line.clear();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 { return }
                }
                if old && died.load(SeqCst) { continue } // never answers again
                std::thread::sleep(Duration::from_millis(100));
                let body = r#"{"startPageToken":"7"}"#;
                write!(reader.get_mut(), "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
            }
        });
    });
    std::thread::scope(|s| for _ in 0..12 { s.spawn(|| drive.start_cursor().unwrap()); });
    assert_eq!(opened.load(SeqCst), 12);
    dead.store(true, SeqCst);
    let begun = std::time::Instant::now();
    assert_eq!(drive.start_cursor().unwrap(), "7");
    assert!(begun.elapsed() < Duration::from_millis(900), "one dead connection, then a new one: {:?}", begun.elapsed());
}

#[test]
fn unreachable_server_is_temporary() {
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let mut drive = HttpDrive::with_base(Auth::fixed("x"), &format!("http://127.0.0.1:{port}"));
    drive.pause = Duration::from_millis(1);
    assert!(matches!(drive.get("f"), Err(Error::Temporary(_))));
}

#[test]
fn changes_and_updates() {
    let (drive, server) = serve(vec![
        ok(&format!(r#"{{"newStartPageToken":"9","changes":[{{"fileId":"f1","file":{FILE}}},{{"fileId":"f2","removed":true}},{{"changeType":"drive"}}]}}"#)),
        ok(FILE)]);
    let page = drive.changes("5").unwrap();
    assert_eq!((page.items.len(), page.items[1].1.is_none(), page.cursor.as_str(), page.more), (2, true, "9", false));
    drive.update("f1", Update { name: Some("é"), add_parent: Some("n"), remove_parents: Some("p"), trash: false }).unwrap();
    let seen = server.join().unwrap();
    assert!(seen[1].line.starts_with("PATCH /drive/v3/files/f1?"));
    assert!(seen[1].target().contains("addParents=n&removeParents=p"));
    assert_eq!(seen[1].text(), r#"{"name":"é"}"#);
}

#[test]
fn small_upload_sends_name_and_content() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.txt");
    std::fs::write(&path, "hello\0world").unwrap();
    let (drive, server) = serve(vec![ok(FILE)]);
    assert_eq!(drive.create_file("n1", &path, "a.txt", "p").unwrap().id, "f1");
    let seen = server.join().unwrap();
    assert!(seen[0].line.starts_with("POST /upload/drive/v3/files?"));
    let body = seen[0].text();
    assert!(body.contains(r#""name":"a.txt""#) && body.contains("Content-Type: text/plain\r\n\r\nhello\0world\r\n--"));
}

#[test]
fn large_upload_resumes_where_drive_left_off() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("big.bin");
    let data: Vec<u8> = (0..10usize << 20).map(|i| (i / 1000) as u8).collect();
    std::fs::write(&path, &data).unwrap();
    let more = |last: usize| reply("308 Resume", &format!("Range: bytes=0-{last}\r\n"), "");
    let mb = 1usize << 20;
    let (drive, server) = serve(vec![
        reply("200 OK", "Location: {BASE}/session\r\n", ""),
        more(4 * mb - 1),
        reply("503 Busy", "", ""), // this piece only partly arrived
        more(5 * mb - 1),          // the answer to "how much do you have?"
        more(9 * mb - 1),
        ok(FILE),
    ]);
    let followed = Progress::new(Box::new(|_| ()), Box::new(|| (80, 24))).start("big", "big.bin", data.len() as u64);
    carry(followed.clone());
    assert_eq!(drive.update_content("f1", &path).unwrap().id, "f1");
    carry(None);
    assert_eq!(followed.unwrap().done(), 10 * mb as u64, "what was sent twice counts once");
    let seen = server.join().unwrap();
    assert!(seen[0].line.starts_with("PATCH /upload/drive/v3/files/f1?"));
    assert!(seen[3].headers.contains(&format!("content-range: bytes */{}", data.len())));
    let mut stored = seen[1].body.clone();
    stored.extend_from_slice(&seen[2].body[..mb]);
    stored.extend_from_slice(&seen[4].body);
    stored.extend_from_slice(&seen[5].body);
    assert!(stored == data, "pieces do not add up to the file");
}

/// Google may refuse a session once and then for good.
#[test]
fn a_refused_upload_session_is_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("big.bin");
    let data: Vec<u8> = (0..6usize << 20).map(|i| (i / 1000) as u8).collect();
    std::fs::write(&path, &data).unwrap();
    let slow = r#"{"error":{"errors":[{"reason":"userRateLimitExceeded"}]}}"#;
    let first = format!("Range: bytes=0-{}\r\n", (4 << 20) - 1);
    let (drive, server) = serve(vec![
        reply("200 OK", "Location: {BASE}/one\r\n", ""), reply("308 Resume", &first, ""),
        reply("403 No", "", slow), reply("403 No", "", slow), // the piece, and the question after it
        reply("200 OK", "Location: {BASE}/two\r\n", ""), reply("308 Resume", &first, ""),
        reply("403 No", "", slow), reply("308 Resume", &first, ""), // refused only for a moment
        ok(FILE),
    ]);
    assert_eq!(drive.create_file("n1", &path, "big.bin", "p").unwrap().id, "f1");
    let seen = server.join().unwrap();
    assert!(seen[3].line.starts_with("PUT /one") && seen[5].line.starts_with("PUT /two"));
    assert!([&seen[5].body[..], &seen[8].body[..]].concat() == data, "the second session holds the whole file");

    let mut always = Vec::new();
    for _ in 0..4 {
        always.extend([reply("200 OK", "Location: {BASE}/x\r\n", ""), reply("403 No", "", slow), reply("403 No", "", slow)]);
    }
    let (drive, server) = serve(always);
    assert!(matches!(drive.create_file("n1", &path, "big.bin", "p"), Err(Error::Item(_))), "affects this file only");
    server.join().unwrap();
}

#[test]
fn interrupted_download_continues() {
    let cut = "HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\n01234".to_string();
    let (drive, server) = serve(vec![cut, reply("206 Partial", "", "56789")]);
    let mut out = Vec::new();
    drive.download("f1", &mut out).unwrap();
    assert_eq!(out, b"0123456789");
    let seen = server.join().unwrap();
    assert!(seen[1].headers.contains("range: bytes=5-"));
}

#[test]
fn rejected_login_is_reported() {
    let (drive, server) = serve(vec![reply("401 No", "", "{}")]);
    assert!(matches!(drive.get("f1"), Err(Error::Auth(_))));
    server.join().unwrap();
}
