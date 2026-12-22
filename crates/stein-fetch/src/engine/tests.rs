#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;
use std::io::{Read as _, Write as _};
use std::net::TcpListener;
use std::time::Instant;

use stein_io::driver::Storage as IoStorage;

const LIMIT: Duration = Duration::from_secs(10);

/// An engine and the storage it borrows, in the caller's scope.
macro_rules! engine {
    ($name:ident, $cfg:expr) => {
        let io = Io::new(IoStorage::new(64, 64), 4096).expect("driver");
        let mut _hs = stein_http::HeapStorage::new(8, 8, 64 * 1024, 16 * 1024);
        let http =
            stein_http::Client::new(stein_http::Config::default(), _hs.view()).expect("client");
        let mut $name = Fetch::new(io, http, $cfg);
    };
}

/// Serve `replies` in order, one per connection, then stop.
///
/// A thread rather than the engine's own loop, because the point is to test
/// the client against something that behaves like a server and not against
/// itself.
fn serve(replies: Vec<Vec<u8>>) -> (String, std::thread::JoinHandle<Vec<String>>) {
    let l = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = l.local_addr().expect("addr");
    let url = format!("http://127.0.0.1:{}", addr.port());
    let h = std::thread::spawn(move || {
        let mut seen = Vec::new();
        for reply in replies {
            let Ok((mut s, _)) = l.accept() else {
                break;
            };
            seen.push(read_head(&mut s));
            let _ = s.write_all(&reply);
            let _ = s.flush();
        }
        seen
    });
    (url, h)
}

/// Read up to the blank line that ends a request head.
fn read_head(s: &mut std::net::TcpStream) -> String {
    let mut got = Vec::new();
    let mut byte = [0u8; 1];
    while got.len() < 8192 {
        match s.read(&mut byte) {
            Ok(0) | Err(_) => break,
            Ok(_) => got.push(byte[0]),
        }
        if got.ends_with(b"\r\n\r\n") {
            break;
        }
    }
    String::from_utf8_lossy(&got).to_string()
}

fn reply(status: &str, headers: &[(&str, &str)], body: &[u8]) -> Vec<u8> {
    let mut out = format!("HTTP/1.1 {status}\r\n");
    out.push_str(&format!("Content-Length: {}\r\n", body.len()));
    for (k, v) in headers {
        out.push_str(&format!("{k}: {v}\r\n"));
    }
    out.push_str("Connection: close\r\n\r\n");
    let mut bytes = out.into_bytes();
    bytes.extend_from_slice(body);
    bytes
}

/// Drive until one fetch finishes.
fn settle(f: &mut Fetch<'_>) -> Done {
    let start = Instant::now();
    loop {
        if let Some(d) = f.next_done() {
            return d;
        }
        assert!(start.elapsed() < LIMIT, "nothing ever finished");
        f.poll(Some(Duration::from_millis(20))).expect("poll");
    }
}

#[test]
fn a_body_comes_back() {
    let (url, server) = serve(vec![reply("200 OK", &[], b"hello feed")]);
    engine!(f, Config::default());
    f.get(&url).expect("get");
    let d = settle(&mut f);
    let r = d.result.expect("a response");
    assert_eq!(r.status, 200);
    assert_eq!(r.body, b"hello feed");
    let seen = server.join().expect("server");
    assert!(seen[0].starts_with("GET / HTTP/1.1"), "{}", seen[0]);
}

/// The request has to name the host, or a virtual host serves the wrong site.
#[test]
fn the_request_carries_host_and_path() {
    let (url, server) = serve(vec![reply("200 OK", &[], b"ok")]);
    engine!(f, Config::default());
    f.get(&format!("{url}/feed.xml?since=1")).expect("get");
    let d = settle(&mut f);
    assert!(d.result.is_ok());
    let head = &server.join().expect("server")[0];
    assert!(head.starts_with("GET /feed.xml?since=1 "), "{head}");
    assert!(head.to_lowercase().contains("host: 127.0.0.1"), "{head}");
}

/// A 404 is an answer, not a failure. Only the caller knows whether it matters.
#[test]
fn a_not_found_is_a_response_not_an_error() {
    let (url, server) = serve(vec![reply("404 Not Found", &[], b"gone")]);
    engine!(f, Config::default());
    f.get(&url).expect("get");
    let r = settle(&mut f).result.expect("a response");
    assert_eq!(r.status, 404);
    assert_eq!(r.body, b"gone");
    let _ = server.join();
}

#[test]
fn an_empty_body_is_not_a_failure() {
    let (url, server) = serve(vec![reply("204 No Content", &[], b"")]);
    engine!(f, Config::default());
    f.get(&url).expect("get");
    let r = settle(&mut f).result.expect("a response");
    assert_eq!(r.status, 204);
    assert!(r.body.is_empty());
    let _ = server.join();
}

#[test]
fn a_large_body_arrives_whole() {
    let big: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    let (url, server) = serve(vec![reply("200 OK", &[], &big)]);
    engine!(f, Config::default());
    f.get(&url).expect("get");
    let r = settle(&mut f).result.expect("a response");
    assert_eq!(r.body.len(), big.len(), "the body was truncated");
    assert_eq!(r.body, big);
    let _ = server.join();
}

// ---- redirects -----------------------------------------------------------

#[test]
fn a_redirect_is_followed_to_the_end() {
    let l = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = l.local_addr().expect("addr").port();
    let url = format!("http://127.0.0.1:{port}");
    let hop = format!("http://127.0.0.1:{port}/second");
    let server = std::thread::spawn(move || {
        let mut paths = Vec::new();
        for reply_bytes in [
            reply("301 Moved", &[("Location", &hop)], b""),
            reply("200 OK", &[], b"arrived"),
        ] {
            let Ok((mut s, _)) = l.accept() else { break };
            paths.push(read_head(&mut s));
            let _ = s.write_all(&reply_bytes);
        }
        paths
    });

    engine!(f, Config::default());
    f.get(&url).expect("get");
    let r = settle(&mut f).result.expect("a response");
    assert_eq!(r.status, 200);
    assert_eq!(r.body, b"arrived");
    assert!(r.url.ends_with("/second"), "url was {}", r.url);
    let seen = server.join().expect("server");
    assert_eq!(seen.len(), 2, "the redirect was not followed");
    assert!(seen[1].starts_with("GET /second "), "{}", seen[1]);
}

/// A `Location` comes from whoever answered. Sending one to another host is
/// legal and is not something to follow without being asked.
#[test]
fn a_redirect_to_another_host_is_refused_by_default() {
    let (url, server) = serve(vec![reply(
        "302 Found",
        &[("Location", "http://evil.example/x")],
        b"",
    )]);
    engine!(f, Config::default());
    f.get(&url).expect("get");
    let e = settle(&mut f).result.expect_err("should not follow");
    assert!(matches!(e, FetchError::BadRedirect), "got {e}");
    let _ = server.join();
}

/// Including the scheme-relative form, which is the one that does not look
/// like it changes host.
#[test]
fn a_scheme_relative_redirect_is_still_a_host_change() {
    let (url, server) = serve(vec![reply(
        "302 Found",
        &[("Location", "//evil.example/x")],
        b"",
    )]);
    engine!(f, Config::default());
    f.get(&url).expect("get");
    let e = settle(&mut f).result.expect_err("should not follow");
    assert!(matches!(e, FetchError::BadRedirect), "got {e}");
    let _ = server.join();
}

#[test]
fn a_redirect_loop_ends() {
    let l = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = l.local_addr().expect("addr").port();
    let url = format!("http://127.0.0.1:{port}/");
    let here = url.clone();
    let server = std::thread::spawn(move || {
        let mut n = 0;
        // More than the limit, so the engine is what stops it.
        while n < 20 {
            let Ok((mut s, _)) = l.accept() else { break };
            let _ = read_head(&mut s);
            let _ = s.write_all(&reply("301 Moved", &[("Location", &here)], b""));
            n += 1;
        }
        n
    });

    engine!(f, Config::default());
    f.get(&url).expect("get");
    let e = settle(&mut f)
        .result
        .expect_err("a loop should not succeed");
    assert!(matches!(e, FetchError::TooManyRedirects), "got {e}");
    drop(server);
}

#[test]
fn a_redirect_without_a_location_is_refused() {
    let (url, server) = serve(vec![reply("301 Moved", &[], b"")]);
    engine!(f, Config::default());
    f.get(&url).expect("get");
    let e = settle(&mut f).result.expect_err("no location to follow");
    assert!(matches!(e, FetchError::BadRedirect), "got {e}");
    let _ = server.join();
}

// ---- compression ---------------------------------------------------------

#[test]
fn a_gzip_body_is_decoded() {
    let plain = b"a compressed feed body, repeated. ".repeat(64);
    let packed = gzip(&plain);
    let (url, server) = serve(vec![reply(
        "200 OK",
        &[("Content-Encoding", "gzip")],
        &packed,
    )]);
    engine!(f, Config::default());
    f.get(&url).expect("get");
    let r = settle(&mut f).result.expect("a response");
    assert_eq!(r.body, plain, "the body was not decoded");
    let head = &server.join().expect("server")[0];
    assert!(
        head.to_lowercase().contains("accept-encoding: gzip"),
        "gzip was not asked for: {head}"
    );
}

#[test]
fn an_uncompressed_body_is_left_alone() {
    let (url, server) = serve(vec![reply("200 OK", &[], b"\x1f\x8b not really gzip")]);
    engine!(f, Config::default());
    f.get(&url).expect("get");
    let r = settle(&mut f).result.expect("a response");
    assert_eq!(r.body, b"\x1f\x8b not really gzip");
    let _ = server.join();
}

/// A body that claims gzip and is not must fail rather than deliver rubbish.
#[test]
fn a_broken_gzip_body_is_reported() {
    let (url, server) = serve(vec![reply(
        "200 OK",
        &[("Content-Encoding", "gzip")],
        b"not gzip at all",
    )]);
    engine!(f, Config::default());
    f.get(&url).expect("get");
    let e = settle(&mut f).result.expect_err("should not decode");
    assert!(matches!(e, FetchError::Encoding(_)), "got {e}");
    let _ = server.join();
}

// ---- conditional GET -----------------------------------------------------

#[test]
fn validators_are_kept_from_the_response() {
    let (url, server) = serve(vec![reply(
        "200 OK",
        &[
            ("ETag", "\"abc123\""),
            ("Last-Modified", "Wed, 21 Oct 2015 07:28:00 GMT"),
        ],
        b"feed",
    )]);
    engine!(f, Config::default());
    f.get(&url).expect("get");
    let r = settle(&mut f).result.expect("a response");
    assert_eq!(r.validators.etag.as_deref(), Some("\"abc123\""));
    assert_eq!(
        r.validators.last_modified.as_deref(),
        Some("Wed, 21 Oct 2015 07:28:00 GMT")
    );
    assert!(!r.not_modified);
    let _ = server.join();
}

/// The saving only happens if the validators actually go back out.
#[test]
fn validators_are_sent_back_verbatim() {
    let (url, server) = serve(vec![reply("200 OK", &[], b"x")]);
    engine!(f, Config::default());
    f.get_since(
        &url,
        Validators {
            etag: Some("W/\"weak-tag\"".into()),
            last_modified: Some("Wed, 21 Oct 2015 07:28:00 GMT".into()),
        },
    )
    .expect("get");
    settle(&mut f).result.expect("a response");
    let head = &server.join().expect("server")[0];
    let lower = head.to_lowercase();
    assert!(
        lower.contains("if-none-match: w/\"weak-tag\""),
        "etag not sent: {head}"
    );
    assert!(
        lower.contains("if-modified-since: wed, 21 oct 2015 07:28:00 gmt"),
        "date not sent: {head}"
    );
}

/// A poller with nothing cached must not send an empty conditional header,
/// which some servers answer with a 304 for a body the caller does not have.
#[test]
fn nothing_cached_sends_no_conditional_headers() {
    let (url, server) = serve(vec![reply("200 OK", &[], b"x")]);
    engine!(f, Config::default());
    f.get(&url).expect("get");
    settle(&mut f).result.expect("a response");
    let head = server.join().expect("server")[0].to_lowercase();
    assert!(!head.contains("if-none-match"), "{head}");
    assert!(!head.contains("if-modified-since"), "{head}");
}

/// The case a feed reader hits almost every time.
#[test]
fn a_not_modified_is_a_success_with_no_body() {
    let (url, server) = serve(vec![reply("304 Not Modified", &[], b"")]);
    engine!(f, Config::default());
    let sent = Validators {
        etag: Some("\"v1\"".into()),
        last_modified: None,
    };
    f.get_since(&url, sent.clone()).expect("get");
    let r = settle(&mut f).result.expect("304 is not a failure");
    assert_eq!(r.status, 304);
    assert!(r.not_modified);
    assert!(r.body.is_empty());
    // And the validators survive, or the next poll would be unconditional and
    // the saving would last exactly one round.
    assert_eq!(r.validators, sent);
    let _ = server.join();
}

/// Servers echo the cached entity's length on a 304. Waiting for a body that
/// never comes would hang every conditional poll.
#[test]
fn a_not_modified_declaring_a_length_still_completes() {
    let (url, server) = serve(vec![
        b"HTTP/1.1 304 Not Modified\r\nContent-Length: 500\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n"
            .to_vec(),
    ]);
    engine!(f, Config::default());
    f.get_since(
        &url,
        Validators {
            etag: Some("\"v1\"".into()),
            last_modified: None,
        },
    )
    .expect("get");
    let r = settle(&mut f).result.expect("should complete");
    assert!(r.not_modified);
    assert!(r.body.is_empty());
    let _ = server.join();
}

/// A validator goes back into a request header, so a control byte in one is
/// an attempt at request splitting. The decoder refuses the whole response
/// before it ever reaches the engine, which is the stronger answer.
#[test]
fn a_response_with_a_poisoned_header_is_refused_outright() {
    let mut resp = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n".to_vec();
    resp.extend_from_slice(b"ETag: \"a\x01b\"\r\n");
    resp.extend_from_slice(b"Connection: close\r\n\r\nhi");
    let (url, server) = serve(vec![resp]);
    engine!(f, Config::default());
    f.get(&url).expect("get");
    let e = settle(&mut f).result.expect_err("should not parse");
    assert!(matches!(e, FetchError::Http(_)), "got {e}");
    let _ = server.join();
}

/// And the engine keeps its own guard, because it is what decides which bytes
/// go back out. The parser refusing them first is defence in depth, not a
/// reason to trust whatever reaches here.
#[test]
fn the_validator_guard_refuses_what_must_never_be_echoed() {
    assert!(keepable("\"ordinary\"").is_some());
    assert!(keepable("W/\"weak\"").is_some());
    assert_eq!(keepable("  \"padded\"  ").as_deref(), Some("\"padded\""));
    // Nothing that could split a request or end a header.
    assert!(keepable("a\rb").is_none());
    assert!(keepable("a\nb").is_none());
    assert!(keepable("a\u{0}b").is_none());
    assert!(keepable("a\u{7f}b").is_none());
    // Nor anything empty or absurd.
    assert!(keepable("").is_none());
    assert!(keepable("   ").is_none());
    assert!(keepable(&"x".repeat(400)).is_none());
}

#[test]
fn an_absurdly_long_validator_is_not_kept() {
    let tag = "x".repeat(400);
    let (url, server) = serve(vec![reply("200 OK", &[("ETag", &tag)], b"hi")]);
    engine!(f, Config::default());
    f.get(&url).expect("get");
    let r = settle(&mut f).result.expect("a response");
    assert!(r.validators.etag.is_none());
    let _ = server.join();
}

/// A feed at `/feed` that redirects to `/feed/` is entirely ordinary. If the
/// validators were dropped at the hop, every such feed would be fetched in
/// full for ever and conditional GET would do nothing at all.
#[test]
fn validators_survive_a_redirect_within_one_host() {
    let l = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = l.local_addr().expect("addr").port();
    let url = format!("http://127.0.0.1:{port}/");
    let hop = format!("http://127.0.0.1:{port}/next");
    let server = std::thread::spawn(move || {
        let mut heads = Vec::new();
        for r in [
            reply("301 Moved", &[("Location", &hop)], b""),
            reply("200 OK", &[], b"there"),
        ] {
            let Ok((mut s, _)) = l.accept() else { break };
            heads.push(read_head(&mut s));
            let _ = s.write_all(&r);
        }
        heads
    });

    engine!(f, Config::default());
    f.get_since(
        &url,
        Validators {
            etag: Some("\"old\"".into()),
            last_modified: None,
        },
    )
    .expect("get");
    let r = settle(&mut f).result.expect("a response");
    assert_eq!(r.body, b"there");
    let heads = server.join().expect("server");
    assert!(
        heads[0].to_lowercase().contains("if-none-match"),
        "the first request should have been conditional"
    );
    assert!(
        heads[1].to_lowercase().contains("if-none-match"),
        "validators were dropped at a same-host redirect: {}",
        heads[1]
    );
}

/// Across a host boundary they must not travel: the new server never issued
/// them and has no idea what they mean.
///
/// Both ends are loopback addresses so nothing has to be resolved, but they
/// are different host strings, which is what the rule is about.
#[test]
fn validators_do_not_cross_a_host_boundary() {
    let Ok(second) = TcpListener::bind("127.0.0.2:0") else {
        // Not every machine routes the whole loopback block.
        return;
    };
    let to = format!(
        "http://127.0.0.2:{}/",
        second.local_addr().expect("a").port()
    );
    let first = TcpListener::bind("127.0.0.1:0").expect("bind");
    let url = format!(
        "http://127.0.0.1:{}/",
        first.local_addr().expect("a").port()
    );

    let hop = std::thread::spawn(move || {
        let Ok((mut s, _)) = first.accept() else {
            return;
        };
        let _ = read_head(&mut s);
        let _ = s.write_all(&reply("301 Moved", &[("Location", &to)], b""));
    });
    let dest = std::thread::spawn(move || {
        let Ok((mut s, _)) = second.accept() else {
            return String::new();
        };
        let head = read_head(&mut s);
        let _ = s.write_all(&reply("200 OK", &[], b"elsewhere"));
        head
    });

    engine!(
        f,
        Config {
            cross_host_redirects: true,
            ..Config::default()
        }
    );
    f.get_since(
        &url,
        Validators {
            etag: Some("\"secret\"".into()),
            last_modified: None,
        },
    )
    .expect("get");
    let _ = settle(&mut f);
    let _ = hop.join();
    let head = dest.join().unwrap_or_default();
    assert!(
        !head.to_lowercase().contains("if-none-match"),
        "a validator leaked to another host: {head}"
    );
}

// ---- limits and failure --------------------------------------------------

#[test]
fn a_body_over_the_ceiling_is_refused() {
    let big = vec![b'x'; 200_000];
    let (url, server) = serve(vec![reply("200 OK", &[], &big)]);
    engine!(
        f,
        Config {
            max_body: 1024,
            ..Config::default()
        }
    );
    f.get(&url).expect("get");
    let e = settle(&mut f).result.expect_err("should refuse");
    assert!(matches!(e, FetchError::TooLarge), "got {e}");
    let _ = server.join();
}

#[test]
fn a_refused_connection_is_reported() {
    // Bind to learn a port, then drop it so nothing is listening.
    let l = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = l.local_addr().expect("addr").port();
    drop(l);
    engine!(f, Config::default());
    f.get(&format!("http://127.0.0.1:{port}/")).expect("get");
    let e = settle(&mut f).result.expect_err("nothing is listening");
    assert!(matches!(e, FetchError::Io(_)), "got {e}");
}

/// A connection cut mid-body must not look like a short but complete one.
#[test]
fn a_truncated_response_is_not_a_body() {
    let l = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = l.local_addr().expect("addr").port();
    let url = format!("http://127.0.0.1:{port}/");
    let server = std::thread::spawn(move || {
        let Ok((mut s, _)) = l.accept() else { return };
        let _ = read_head(&mut s);
        // Promise a hundred bytes, send ten, hang up.
        let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n0123456789");
        drop(s);
    });
    engine!(f, Config::default());
    f.get(&url).expect("get");
    let e = settle(&mut f).result.expect_err("a cut body is not a body");
    assert!(
        matches!(e, FetchError::Truncated | FetchError::Http(_)),
        "got {e}"
    );
    let _ = server.join();
}

#[test]
fn a_url_that_is_not_one_is_refused_at_the_door() {
    engine!(f, Config::default());
    assert!(f.get("not a url").is_err());
    assert!(f.get("ftp://example.com/x").is_err());
    assert_eq!(f.in_flight(), 0);
}

/// https without a configuration must fail rather than silently fetch in the
/// clear.
#[test]
fn https_without_tls_configured_fails() {
    engine!(f, Config::default());
    f.get("https://127.0.0.1:1/").expect("accepted");
    // It fails at connect or at the handshake; either way it is not a body.
    let d = settle(&mut f);
    assert!(d.result.is_err());
}

// ---- concurrency ---------------------------------------------------------

/// The point of the whole exercise: many fetches, one thread, no threads per
/// request.
#[test]
fn several_fetches_run_together() {
    const N: usize = 6;
    let l = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = l.local_addr().expect("addr").port();
    let url = format!("http://127.0.0.1:{port}/");
    let server = std::thread::spawn(move || {
        for i in 0..N {
            let Ok((mut s, _)) = l.accept() else { break };
            let _ = read_head(&mut s);
            let body = format!("body {i}");
            let _ = s.write_all(&reply("200 OK", &[], body.as_bytes()));
        }
    });

    engine!(f, Config::default());
    for _ in 0..N {
        f.get(&url).expect("get");
    }
    assert_eq!(f.in_flight(), N);

    let mut bodies = Vec::new();
    let start = Instant::now();
    while bodies.len() < N {
        assert!(start.elapsed() < LIMIT, "only got {} of {N}", bodies.len());
        f.poll(Some(Duration::from_millis(20))).expect("poll");
        while let Some(d) = f.next_done() {
            bodies.push(d.result.expect("a response").body);
        }
    }
    assert_eq!(bodies.len(), N);
    bodies.sort();
    bodies.dedup();
    assert_eq!(bodies.len(), N, "two fetches got the same body");
    assert_eq!(f.in_flight(), 0);
    let _ = server.join();
}

/// Minimal gzip container around a stored deflate block, so the test needs no
/// compressor.
fn gzip(plain: &[u8]) -> Vec<u8> {
    let mut out = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff];
    for (i, chunk) in plain.chunks(0xffff).enumerate() {
        let last = u8::from((i + 1) * 0xffff >= plain.len());
        out.push(last);
        let n = chunk.len() as u16;
        out.extend_from_slice(&n.to_le_bytes());
        out.extend_from_slice(&(!n).to_le_bytes());
        out.extend_from_slice(chunk);
    }
    out.extend_from_slice(&stein_flate::crc32(stein_flate::wrap::CRC32_INIT, plain).to_le_bytes());
    out.extend_from_slice(&(plain.len() as u32).to_le_bytes());
    out
}

/// Run `hosts` as lookups one after another. Whether each finished in time.
fn lookups_finish(fetch: &mut Fetch<'_>, hosts: &[&str]) -> Vec<bool> {
    hosts
        .iter()
        .map(|host| {
            fetch.lookup(host);
            let start = Instant::now();
            while start.elapsed() < Duration::from_secs(1) {
                fetch.poll(Some(Duration::from_millis(10))).expect("poll");
                if let Some(found) = fetch.next_lookup() {
                    assert!(matches!(found.result, Err(FetchError::NoSuchHost)));
                    return true;
                }
            }
            false
        })
        .collect()
}

/// Answer `queries` with no such name, an empty datagram ahead of each.
fn resolver(socket: std::net::UdpSocket, queries: usize) -> std::thread::JoinHandle<()> {
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("timeout");
    std::thread::spawn(move || {
        let mut query = [0u8; 512];
        for _ in 0..queries {
            let Ok((len, from)) = socket.recv_from(&mut query) else {
                return;
            };
            socket.send_to(b"", from).expect("empty");
            // The question back as a response, recursion available, NXDOMAIN.
            (query[2], query[3]) = (0x81, 0x83);
            socket.send_to(&query[..len], from).expect("answer");
        }
    })
}

#[test]
fn lookups_go_on_after_an_empty_datagram() {
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind");
    let addr = socket.local_addr().expect("addr");
    let server = resolver(socket, 3);
    engine!(fetch, Config::default());
    fetch = fetch.with_servers(vec![addr]);
    let hosts = ["one.example", "two.example", "three.example"];
    assert_eq!(lookups_finish(&mut fetch, &hosts), [true; 3]);
    server.join().expect("resolver");
}

/// A resolver that is down refuses the query, which ends the shared receive with an error.
#[test]
fn lookups_go_on_once_a_refusing_resolver_is_back() {
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind");
    let addr = socket.local_addr().expect("addr");
    drop(socket);
    engine!(fetch, Config::default());
    fetch = fetch.with_servers(vec![addr]);
    assert_eq!(lookups_finish(&mut fetch, &["down.example"]), [false]);
    let socket = std::net::UdpSocket::bind(addr).expect("bind again");
    let server = resolver(socket, 1);
    assert_eq!(lookups_finish(&mut fetch, &["up.example"]), [true]);
    server.join().expect("resolver");
}
