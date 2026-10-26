//! A loopback GitHub host that serves git over smart HTTP and answers REST
//! calls, recording the `Host` of every request.
//!
//! A publisher that clones a tap, pushes a branch and opens a pull request
//! talks to two services on one host: git (`/<owner>/<repo>.git/…`, through
//! `git http-backend`) and the REST API (`/api/v3/…`). A test points
//! `github_urls.api` at `http://<addr>/api/v3` and `github_urls.download`
//! at `http://<addr>`, runs the publisher, and asserts every request reached
//! this host: a request built from another source goes elsewhere and is
//! missing here.
//!
//! ```no_run
//! use anodizer_core::test_helpers::git_forge::spawn_git_forge;
//!
//! let forge = spawn_git_forge(&[("acme/homebrew-tap", "main")], |method, path| {
//!     (method == "POST" && path.ends_with("/pulls"))
//!         .then(|| (201, r#"{"html_url":"http://forge/pull/1"}"#.to_string()))
//! });
//! // … run the publisher against forge.api_base() / forge.web_base() …
//! assert!(forge.requests().iter().all(|r| r.header("host") == Some(&forge.host())));
//! ```

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub use super::scripted_responder::RequestLog;

/// The REST answer for a `(method, path)`: a status and a JSON body, or
/// `None` for a `404`.
pub type ApiRoutes = dyn Fn(&str, &str) -> Option<(u16, String)> + Send + Sync;

/// A running forge. Its repositories live under a temporary directory that
/// is removed when the forge drops.
pub struct GitForge {
    addr: SocketAddr,
    log: Arc<Mutex<Vec<RequestLog>>>,
    root: tempfile::TempDir,
}

impl GitForge {
    /// `127.0.0.1:<port>`, the `Host` every request to this forge carries.
    pub fn host(&self) -> String {
        self.addr.to_string()
    }

    /// The `github_urls.api` that names this forge.
    pub fn api_base(&self) -> String {
        format!("http://{}/api/v3", self.addr)
    }

    /// The `github_urls.download` that names this forge.
    pub fn web_base(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// The bare repository `owner/name` on disk.
    pub fn repo_path(&self, slug: &str) -> PathBuf {
        self.root.path().join(format!("{slug}.git"))
    }

    /// Every request served so far, in arrival order.
    pub fn requests(&self) -> Vec<RequestLog> {
        self.log.lock().map(|l| l.clone()).unwrap_or_default()
    }
}

/// Start a forge holding a bare repository per `(owner/name, branch)`, each
/// seeded with one commit (`README`) on `branch` and open to pushes, and
/// answering REST calls through `api`.
pub fn spawn_git_forge(
    repos: &[(&str, &str)],
    api: impl Fn(&str, &str) -> Option<(u16, String)> + Send + Sync + 'static,
) -> GitForge {
    let root = tempfile::tempdir().expect("forge root");
    for (slug, branch) in repos {
        seed_bare(&root.path().join(format!("{slug}.git")), branch);
    }
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    let addr = listener.local_addr().expect("local_addr");
    let log = Arc::new(Mutex::new(Vec::new()));
    let api: Arc<ApiRoutes> = Arc::new(api);
    let served_log = Arc::clone(&log);
    let project_root = root.path().to_path_buf();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { break };
            let log = Arc::clone(&served_log);
            let api = Arc::clone(&api);
            let project_root = project_root.clone();
            std::thread::spawn(move || {
                let _ = serve(stream, &project_root, &log, api.as_ref());
            });
        }
    });
    GitForge { addr, log, root }
}

fn git(dir: &Path, args: &[&str]) {
    super::git_test_ok(dir, args);
}

fn seed_bare(bare: &Path, branch: &str) {
    std::fs::create_dir_all(bare).expect("bare dir");
    git(bare, &["init", "--bare", "-b", branch]);
    git(bare, &["config", "http.receivepack", "true"]);
    let seed = tempfile::tempdir().expect("seed dir");
    git(seed.path(), &["init", "-b", branch]);
    std::fs::write(seed.path().join("README"), "seed\n").expect("seed file");
    git(seed.path(), &["add", "README"]);
    git(seed.path(), &["commit", "-m", "seed"]);
    let bare_text = bare.to_string_lossy().into_owned();
    git(seed.path(), &["push", &bare_text, branch]);
}

struct Request {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

fn read_request(reader: &mut BufReader<TcpStream>) -> std::io::Result<Option<Request>> {
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Ok(None);
    }
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let target = parts.next().unwrap_or_default().to_string();
    let mut headers = Vec::new();
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h)? == 0 {
            break;
        }
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    let mut req = Request {
        method,
        target,
        headers,
        body: Vec::new(),
    };
    if req.header("expect").is_some() {
        reader
            .get_mut()
            .write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
    }
    if req
        .header("transfer-encoding")
        .is_some_and(|v| v.eq_ignore_ascii_case("chunked"))
    {
        loop {
            let mut size = String::new();
            reader.read_line(&mut size)?;
            let size = usize::from_str_radix(size.trim(), 16).unwrap_or(0);
            let mut chunk = vec![0; size + 2];
            reader.read_exact(&mut chunk)?;
            if size == 0 {
                break;
            }
            req.body.extend_from_slice(&chunk[..size]);
        }
    } else if let Some(len) = req.header("content-length").and_then(|v| v.parse().ok()) {
        let mut body = vec![0; len];
        reader.read_exact(&mut body)?;
        req.body = body;
    }
    Ok(Some(req))
}

fn serve(
    stream: TcpStream,
    project_root: &Path,
    log: &Mutex<Vec<RequestLog>>,
    api: &ApiRoutes,
) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream);
    let Some(req) = read_request(&mut reader)? else {
        return Ok(());
    };
    if let Ok(mut l) = log.lock() {
        l.push(RequestLog {
            method: req.method.clone(),
            path: req.target.clone(),
            body: String::from_utf8_lossy(&req.body).into_owned(),
            headers: req.headers.clone(),
        });
    }
    let (path, query) = req.target.split_once('?').unwrap_or((&req.target, ""));
    let response = if path.contains(".git/") {
        git_backend(project_root, &req, path, query)
    } else {
        let (status, body) = api(&req.method, &req.target).unwrap_or((404, "{}".to_string()));
        http_response(status, "application/json", body.into_bytes())
    };
    let mut stream = reader.into_inner();
    stream.write_all(&response)?;
    stream.flush()
}

fn http_response(status: u16, content_type: &str, body: Vec<u8>) -> Vec<u8> {
    let mut out = format!(
        "HTTP/1.1 {status} X\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    out.extend(body);
    out
}

/// One request through `git http-backend`, the CGI git ships for smart HTTP.
fn git_backend(project_root: &Path, req: &Request, path: &str, query: &str) -> Vec<u8> {
    let mut cmd = crate::git::git_command();
    cmd.current_dir(project_root)
        .arg("http-backend")
        .env("GIT_PROJECT_ROOT", project_root)
        .env("GIT_HTTP_EXPORT_ALL", "1")
        .env("PATH_INFO", path)
        .env("QUERY_STRING", query)
        .env("REQUEST_METHOD", &req.method)
        .env("REMOTE_USER", "forge")
        .env("REMOTE_ADDR", "127.0.0.1")
        .env(
            "CONTENT_TYPE",
            req.header("content-type").unwrap_or_default(),
        )
        .env("CONTENT_LENGTH", req.body.len().to_string())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    if let Some(enc) = req.header("content-encoding") {
        cmd.env("HTTP_CONTENT_ENCODING", enc);
    }
    if let Some(proto) = req.header("git-protocol") {
        cmd.env("GIT_PROTOCOL", proto);
    }
    let Ok(mut child) = cmd.spawn() else {
        return http_response(500, "text/plain", b"spawn".to_vec());
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(&req.body);
    }
    let Ok(out) = child.wait_with_output() else {
        return http_response(500, "text/plain", b"wait".to_vec());
    };
    cgi_to_http(&out.stdout)
}

/// A CGI answer (headers, a blank line, the body) as an HTTP response.
fn cgi_to_http(cgi: &[u8]) -> Vec<u8> {
    let (split, sep) = match cgi.windows(4).position(|w| w == b"\r\n\r\n") {
        Some(i) => (i, 4),
        None => match cgi.windows(2).position(|w| w == b"\n\n") {
            Some(i) => (i, 2),
            None => return http_response(500, "text/plain", cgi.to_vec()),
        },
    };
    let head = String::from_utf8_lossy(&cgi[..split]);
    let body = cgi[split + sep..].to_vec();
    let mut status = 200;
    let mut content_type = "application/octet-stream".to_string();
    for line in head.lines() {
        if let Some((k, v)) = line.split_once(':') {
            let v = v.trim();
            if k.eq_ignore_ascii_case("status") {
                status = v
                    .split_whitespace()
                    .next()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(500);
            } else if k.eq_ignore_ascii_case("content-type") {
                content_type = v.to_string();
            }
        }
    }
    http_response(status, &content_type, body)
}

#[cfg(test)]
mod tests;
