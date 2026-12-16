//! The control API (`[api]` in config.toml): HTTP on 127.0.0.1, so another
//! program (a control surface, an agent) can drive the app.
//!
//! This side only listens, checks the token and hands each request to the
//! page, which holds the commands (src/lib/remote.ts) and answers through
//! `api_reply`. Commands act as the matching clicks and keys do, so the page
//! is the one place they are defined, and `GET /api/commands` lists them.

use crate::config::{self, ApiConfig};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::io::Read;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;
use tauri::{AppHandle, Emitter};

type Reply = Result<Value, (u16, String)>;

pub struct Control {
    handle: AppHandle,
    /// The running server and the settings it was started with.
    server: Mutex<Option<(ApiConfig, Arc<tiny_http::Server>)>>,
    pending: Mutex<HashMap<u64, mpsc::Sender<Reply>>>,
    next: AtomicU64,
}

/// Longest request body accepted.
const MAX_BODY: u64 = 1 << 20;
/// How long the page has to answer an ordinary command. Creating a session
/// can wait for ssh.
const DEFAULT_WAIT: Duration = Duration::from_secs(60);

pub fn token_path() -> std::path::PathBuf {
    config::data_dir().join("api-token")
}

/// The token requests must carry; made on first use.
fn load_or_create_token() -> std::io::Result<String> {
    let path = token_path();
    if let Ok(t) = std::fs::read_to_string(&path) {
        let t = t.trim().to_string();
        if t.len() >= 16 {
            return Ok(t);
        }
    }
    let bytes: [u8; 24] = rand::random();
    let t: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    std::fs::create_dir_all(config::data_dir())?;
    std::fs::write(&path, &t)?;
    Ok(t)
}

impl Control {
    pub fn new(handle: AppHandle) -> Arc<Self> {
        Arc::new(Control { handle, server: Mutex::new(None), pending: Mutex::new(HashMap::new()), next: AtomicU64::new(1) })
    }

    /// Starts, stops or moves the server to match the settings. Returns why
    /// it could not start (port in use, token not writable).
    pub fn apply(self: &Arc<Self>, cfg: &ApiConfig) -> Option<String> {
        let mut cur = self.server.lock().unwrap();
        if cur.as_ref().map(|(c, _)| c) == Some(cfg) {
            return None;
        }
        if let Some((_, s)) = cur.take() {
            s.unblock();
        }
        if !cfg.enabled {
            return None;
        }
        let token = match load_or_create_token() {
            Ok(t) => t,
            Err(e) => return Some(format!("[api]: cannot write {}: {e}", token_path().display())),
        };
        let server = match tiny_http::Server::http(("127.0.0.1", cfg.port)) {
            Ok(s) => Arc::new(s),
            Err(e) => return Some(format!("[api] port = {}: {e}", cfg.port)),
        };
        *cur = Some((cfg.clone(), server.clone()));
        let me = self.clone();
        std::thread::spawn(move || {
            // Ends when the server is unblocked (turned off or moved).
            for req in server.incoming_requests() {
                let me = me.clone();
                let token = token.clone();
                std::thread::spawn(move || me.handle(req, &token));
            }
        });
        None
    }

    /// The page's answer to request `id`.
    pub fn reply(&self, id: u64, result: Value, error: Option<String>, status: Option<u16>) {
        if let Some(tx) = self.pending.lock().unwrap().remove(&id) {
            let _ = tx.send(match error {
                Some(e) => Err((status.unwrap_or(400), e)),
                None => Ok(result),
            });
        }
    }

    fn handle(&self, mut req: tiny_http::Request, token: &str) {
        let url = req.url().to_string();
        let (path, query) = url.split_once('?').unwrap_or((&url, ""));
        let path = path.trim_end_matches('/');
        let mut params = parse_query(query);

        if path.is_empty() {
            let port = self.server.lock().unwrap().as_ref().map(|(c, _)| c.port).unwrap_or(0);
            return respond_text(req, 200, &help_text(port));
        }
        let Some(command) = path.strip_prefix("/api").map(|c| c.trim_start_matches('/')) else {
            return respond(req, Err((404, "Not found. GET / describes the API.".into())));
        };
        let command = if command.is_empty() { "commands" } else { command }.to_string();

        // The list of commands is no secret; everything else needs the token.
        if command != "commands" {
            let bearer = req
                .headers()
                .iter()
                .find(|h| h.field.equiv("Authorization"))
                .and_then(|h| h.value.as_str().strip_prefix("Bearer ").map(|t| t.trim().to_string()));
            let given = bearer.or_else(|| params.get("token").and_then(|v| v.as_str()).map(String::from));
            if !given.is_some_and(|g| same(&g, token)) {
                let msg = format!(
                    "Missing or wrong token. Send \"Authorization: Bearer <token>\" (or ?token=<token>); the token is in {}",
                    token_path().display()
                );
                return respond(req, Err((401, msg)));
            }
        }
        params.remove("token");

        // A JSON object body adds to (and overrides) the query's arguments.
        if *req.method() == tiny_http::Method::Post {
            let mut body = String::new();
            if let Err(e) = req.as_reader().take(MAX_BODY).read_to_string(&mut body) {
                return respond(req, Err((400, format!("Could not read the body: {e}"))));
            }
            if !body.trim().is_empty() {
                match serde_json::from_str::<Value>(&body) {
                    Ok(Value::Object(m)) => params.extend(m),
                    Ok(_) => return respond(req, Err((400, "The body must be a JSON object of arguments".into()))),
                    Err(e) => return respond(req, Err((400, format!("The body is not JSON: {e}")))),
                }
            }
        }

        let wait = if command == "wait" {
            // The page waits up to timeout_s itself; allow for that.
            let t = params.get("timeout_s").and_then(|v| v.as_f64().or_else(|| v.as_str()?.parse().ok()));
            Duration::from_secs_f64(t.unwrap_or(60.0).clamp(1.0, 600.0) + 15.0)
        } else {
            DEFAULT_WAIT
        };
        let r = self.call(&command, Value::Object(params), wait);
        respond(req, r);
    }

    /// Hands a command to the page and waits for its answer.
    fn call(&self, command: &str, args: Value, wait: Duration) -> Reply {
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = mpsc::channel();
        self.pending.lock().unwrap().insert(id, tx);
        let sent = self.handle.emit_to("main", "api-request", json!({ "id": id, "command": command, "args": args }));
        let r = match sent {
            Err(e) => Err((503, format!("The MyTerm window is not available: {e}"))),
            Ok(()) => rx.recv_timeout(wait).unwrap_or_else(|_| {
                Err((504, "The MyTerm window did not answer in time (still starting, or busy)".into()))
            }),
        };
        self.pending.lock().unwrap().remove(&id);
        r
    }
}

/// Compares tokens in time that does not depend on where they differ.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// `a=1&b=x%20y` as string arguments; the page converts them to the types
/// each command expects.
fn parse_query(q: &str) -> Map<String, Value> {
    q.split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            (percent_decode(k), Value::String(percent_decode(v)))
        })
        .collect()
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len() && b[i + 1].is_ascii_hexdigit() && b[i + 2].is_ascii_hexdigit() => {
                let hex = std::str::from_utf8(&b[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok());
                match hex {
                    Some(v) => {
                        out.push(v);
                        i += 3;
                        continue;
                    }
                    None => out.push(b'%'),
                }
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn respond(req: tiny_http::Request, r: Reply) {
    let (status, body) = match r {
        Ok(v) => (200, json!({ "ok": true, "result": v })),
        Err((s, e)) => (s, json!({ "ok": false, "error": e })),
    };
    let header = tiny_http::Header::from_bytes(&b"Content-Type"[..], &b"application/json; charset=utf-8"[..]).unwrap();
    let resp = tiny_http::Response::from_string(body.to_string()).with_status_code(status).with_header(header);
    let _ = req.respond(resp);
}

fn respond_text(req: tiny_http::Request, status: u16, text: &str) {
    let header = tiny_http::Header::from_bytes(&b"Content-Type"[..], &b"text/plain; charset=utf-8"[..]).unwrap();
    let _ = req.respond(tiny_http::Response::from_string(text).with_status_code(status).with_header(header));
}

fn help_text(port: u16) -> String {
    format!(
        "MyTerm control API

Every command is /api/<name>. Arguments go in a JSON object body (POST) or in
the query string (GET), e.g. for a button that can only open a URL.

  GET  /api/commands                  every command, its arguments and what it does (no token needed)
  POST /api/list_sessions
  POST /api/new_session   {{\"host\": \"local\", \"kind\": \"shell\"}}
  POST /api/send_text     {{\"target\": \"build\", \"text\": \"make test\"}}
  GET  /api/select_next?token=<token>

Requests other than /api/commands need the token, in a header
  Authorization: Bearer <token>
or as ?token=<token>. The token is in
  {}

Answers are JSON: {{\"ok\": true, \"result\": ...}} or {{\"ok\": false, \"error\": \"...\"}}.

Example:
  curl -s -H \"Authorization: Bearer $(cat '{}')\" http://127.0.0.1:{port}/api/list_sessions
",
        token_path().display(),
        token_path().display(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_decoding() {
        let q = parse_query("target=my%20build&text=a+b%26c&enter=false&x");
        assert_eq!(q["target"], "my build");
        assert_eq!(q["text"], "a b&c");
        assert_eq!(q["enter"], "false");
        assert_eq!(q["x"], "");
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_decode("%e2%9c%93"), "✓");
        assert_eq!(percent_decode("%zz"), "%zz");
    }

    #[test]
    fn token_compare() {
        assert!(same("abc", "abc"));
        assert!(!same("abc", "abd"));
        assert!(!same("abc", "abcd"));
    }
}
