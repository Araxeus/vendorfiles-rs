//! A local HTTP server for tests that need real statuses, redirects and headers.

use std::fmt::Write as _;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The placeholder a route writes for the server's base URL.
const BASE: &str = concat!("{", "base", "}");

/// One canned answer, chosen by exact request target (query included).
pub struct Route {
    pub path: &'static str,
    pub status: u16,
    /// Extra response headers, each ending in `\r\n`.
    pub headers: &'static str,
    pub body: Vec<u8>,
}

pub fn route(path: &'static str, status: u16, headers: &'static str, body: &[u8]) -> Route {
    Route {
        path,
        status,
        headers,
        body: body.to_vec(),
    }
}

/// Serves `routes` until the test process ends and returns the base URL. Unknown targets get a
/// 404.
///
/// `{base}` in a route's headers or body becomes the base URL, so a route can link to another.
/// A `HEAD` gets the headers alone, and a `Range: bytes=a-b` on a `200` route gets a `206` with
/// those bytes.
pub fn serve(routes: Vec<Route>) -> String {
    serve_counted(routes).0
}

/// As [`serve`], with a count of the requests received.
pub fn serve_counted(routes: Vec<Route>) -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a free port");
    let port = listener.local_addr().expect("a bound address").port();
    let base = format!("http://127.0.0.1:{port}");
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&hits);
    let served = base.clone();
    std::thread::spawn(move || {
        let base = served;
        for mut socket in listener.incoming().flatten() {
            counter.fetch_add(1, Ordering::SeqCst);
            let request = read_head(&mut socket);
            let target = request.split_whitespace().nth(1).unwrap_or_default();
            let (mut status, headers, body) = routes
                .iter()
                .find(|r| r.path == target)
                .map_or((404, "", &[][..]), |r| (r.status, r.headers, &r.body[..]));
            let mut headers = headers.replace(BASE, &base);
            let mut body = match std::str::from_utf8(body) {
                Ok(text) if text.contains(BASE) => text.replace(BASE, &base).into_bytes(),
                _ => body.to_vec(),
            };
            if status == 200
                && let Some((start, end)) = range(&request, body.len())
            {
                status = 206;
                let _ = write!(
                    headers,
                    "Content-Range: bytes {start}-{}/{}\r\n",
                    end - 1,
                    body.len()
                );
                body = body[start..end].to_vec();
            }
            let head = format!(
                "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n{headers}\r\n",
                body.len()
            );
            let _ = socket.write_all(head.as_bytes());
            if !request.starts_with("HEAD ") {
                let _ = socket.write_all(&body);
            }
        }
    });
    (base, hits)
}

/// The span a `Range: bytes=a-b` header asks for, as `start..end`, when it fits in `len`.
fn range(request: &str, len: usize) -> Option<(usize, usize)> {
    let value = request.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("range").then(|| value.trim())
    })?;
    let (start, last) = value.strip_prefix("bytes=")?.split_once('-')?;
    let (start, last): (usize, usize) = (start.parse().ok()?, last.parse().ok()?);
    (start <= last && last < len).then_some((start, last + 1))
}

/// Accepts connections and never answers, and returns the base URL.
pub fn serve_silence() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a free port");
    let port = listener.local_addr().expect("a bound address").port();
    std::thread::spawn(move || {
        // Held, not dropped: a closed socket would answer with an error.
        let _held: Vec<TcpStream> = listener.incoming().flatten().collect();
    });
    format!("http://127.0.0.1:{port}")
}

/// Reads the request head: the request line and the headers.
fn read_head(socket: &mut TcpStream) -> String {
    let mut head = Vec::new();
    let mut buffer = [0u8; 1024];
    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
        match socket.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(n) => head.extend_from_slice(&buffer[..n]),
        }
    }
    String::from_utf8_lossy(&head).into_owned()
}

/// A release JSON as GitHub serves it, with one asset per `(name, id, size, digest)`.
///
/// Each asset's `browser_download_url` is `{base}/download/<name>`.
pub fn release_json(tag: &str, assets: &[(&str, u64, usize, Option<&str>)]) -> Vec<u8> {
    let assets: Vec<serde_json::Value> = assets
        .iter()
        .map(|(name, id, size, digest)| {
            serde_json::json!({
                "url": format!("{{base}}/repos/o/r/releases/assets/{id}"),
                "browser_download_url": format!("{{base}}/download/{name}"),
                "id": id,
                "node_id": "A",
                "name": name,
                "label": null,
                "state": "uploaded",
                "content_type": "application/octet-stream",
                "size": size,
                "digest": digest,
                "download_count": 0,
                "created_at": "2024-01-01T00:00:00Z",
                "updated_at": "2024-01-01T00:00:00Z",
                "uploader": null,
            })
        })
        .collect();
    serde_json::json!({
        "url": "{base}/repos/o/r/releases/1",
        "html_url": "{base}/o/r/releases/tag/v1",
        "assets_url": "{base}/repos/o/r/releases/1/assets",
        "upload_url": "{base}/upload",
        "tarball_url": null,
        "zipball_url": null,
        "id": 1,
        "node_id": "R",
        "tag_name": tag,
        "target_commitish": "main",
        "name": tag,
        "body": null,
        "draft": false,
        "prerelease": false,
        "created_at": null,
        "published_at": null,
        "author": null,
        "assets": assets,
    })
    .to_string()
    .into_bytes()
}
