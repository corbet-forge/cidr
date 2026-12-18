//! A forge in memory that speaks the release interface over a loopback socket, so the real `cidr` binary can be run
//! against it: releases and their files, tags, branches, commit statuses. A draft's files are readable with the read
//! token only (the write token gets a 404, as on the real forge). An upload can be made to break off half way.
#![allow(dead_code)]

use serde_json::{json, Value};
use std::collections::{BTreeMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};

pub const SHA: &str = "0123456789abcdef0123456789abcdef01234567";
pub const WRITE: &str = "wtok-wtok";
pub const READ: &str = "rtok-rtok";
/// The credential that writes the package-manager repository `o/tap` (and only that).
pub const TAP: &str = "tap-tok-1";

/// The files of a release: name and bytes.
pub type Files = Vec<(String, Vec<u8>)>;

pub struct StoredFile {
    pub id: u64,
    pub name: String,
    pub bytes: Vec<u8>,
}

pub struct StoredRelease {
    pub id: u64,
    pub tag: String,
    pub target: String,
    pub draft: bool,
    pub prerelease: bool,
    pub title: String,
    pub notes: String,
    pub files: Vec<StoredFile>,
}

#[derive(Default)]
pub struct State {
    pub releases: Vec<StoredRelease>,
    pub tags: BTreeMap<String, String>,
    pub branches: BTreeMap<String, String>,
    /// context -> (state, description), newest first
    pub statuses: BTreeMap<String, Vec<(String, String)>>,
    /// The commit of every status that was set, in order, with its context.
    pub status_writes: Vec<(String, String)>,
    pub next: u64,
    /// The next uploads store this many bytes and drop the connection without an answer.
    pub break_uploads: VecDeque<usize>,
    pub log: Vec<String>,
    /// The files of the package-manager repository `o/tap`: path -> (blob id, bytes).
    pub tap_files: BTreeMap<String, (String, Vec<u8>)>,
    /// One entry per commit to `o/tap`: (path, message, branch, author).
    pub tap_commits: Vec<(String, String, String, String)>,
}

pub struct Fake {
    pub port: u16,
    pub state: Arc<Mutex<State>>,
}

impl Fake {
    pub fn start() -> Fake {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new(Mutex::new(State {
            next: 100,
            ..State::default()
        }));
        state
            .lock()
            .unwrap()
            .branches
            .insert("main".into(), SHA.into());
        let shared = state.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let state = shared.clone();
                std::thread::spawn(move || serve(stream, port, state));
            }
        });
        Fake { port, state }
    }

    pub fn base(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    pub fn with<T>(&self, f: impl FnOnce(&mut State) -> T) -> T {
        f(&mut self.state.lock().unwrap())
    }

    pub fn release(&self, tag: &str) -> Option<(bool, Files)> {
        self.with(|s| {
            s.releases.iter().find(|r| r.tag == tag).map(|r| {
                (
                    r.draft,
                    r.files
                        .iter()
                        .map(|f| (f.name.clone(), f.bytes.clone()))
                        .collect(),
                )
            })
        })
    }

    pub fn tags(&self) -> Vec<String> {
        self.with(|s| s.tags.keys().cloned().collect())
    }

    pub fn count(&self, prefix: &str) -> usize {
        self.with(|s| s.log.iter().filter(|l| l.starts_with(prefix)).count())
    }
}

fn view(r: &StoredRelease, port: u16) -> Value {
    json!({
        "id": r.id, "tag_name": r.tag, "target_commitish": r.target, "draft": r.draft, "prerelease": r.prerelease,
        "name": r.title, "body": r.notes,
        "assets": r.files.iter().map(|f| json!({
            "id": f.id, "name": f.name, "size": f.bytes.len(),
            "browser_download_url": format!("http://127.0.0.1:{port}/o/r/releases/download/{}/{}", r.tag, f.name)
        })).collect::<Vec<_>>()
    })
}

fn decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn respond(stream: &mut TcpStream, status: u16, body: &[u8]) {
    let head = format!(
        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
}

fn serve(mut stream: TcpStream, port: u16, state: Arc<Mutex<State>>) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut line = String::new();
    if reader.read_line(&mut line).unwrap_or(0) == 0 {
        return;
    }
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("").to_owned();
    let target = parts.next().unwrap_or("").to_owned();
    let mut auth = String::new();
    let mut length = 0usize;
    loop {
        let mut header = String::new();
        reader.read_line(&mut header).unwrap();
        let header = header.trim_end().to_owned();
        if header.is_empty() {
            break;
        }
        if let Some((k, v)) = header.split_once(':') {
            match k.to_ascii_lowercase().as_str() {
                "content-length" => length = v.trim().parse().unwrap(),
                "authorization" => auth = v.trim().to_owned(),
                _ => {}
            }
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    let (path, query) = target.split_once('?').unwrap_or((&target, ""));
    let mut s = state.lock().unwrap();
    s.log.push(format!("{method} {path}"));
    let json_body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let writer = auth == format!("Bearer {WRITE}");
    let reader_ok = auth == format!("Bearer {READ}");
    if !writer && !reader_ok && auth != format!("Bearer {TAP}") {
        return respond(&mut stream, 401, b"{\"message\":\"no\"}");
    }
    if let Some(rest) = path.strip_prefix("/o/r/releases/download/") {
        let (tag, name) = rest.split_once('/').unwrap();
        let found = s.releases.iter().find(|r| r.tag == tag).and_then(|r| {
            r.files
                .iter()
                .find(|f| f.name == name)
                .map(|f| (r.draft, f.bytes.clone()))
        });
        return match found {
            // A credential that writes may not read the files of a draft.
            Some((true, _)) if !reader_ok => respond(&mut stream, 404, b""),
            Some((_, bytes)) => respond(&mut stream, 200, &bytes),
            None => respond(&mut stream, 404, b""),
        };
    }
    if path == "/api/v1/repos/o/tap" && method == "GET" {
        return respond(
            &mut stream,
            200,
            json!({"full_name": "o/tap", "private": false, "archived": false, "empty": s.tap_files.is_empty(),
                   "default_branch": "main", "description": "", "html_url": "http://127.0.0.1/o/tap",
                   "clone_url": "http://127.0.0.1/o/tap.git",
                   "permissions": {"admin": false, "push": true, "pull": true}})
            .to_string()
            .as_bytes(),
        );
    }
    if let Some(file) = path.strip_prefix("/api/v1/repos/o/tap/raw/") {
        return match s.tap_files.get(file) {
            Some((_, bytes)) => respond(&mut stream, 200, bytes),
            None => respond(&mut stream, 404, b""),
        };
    }
    if let Some(file) = path.strip_prefix("/api/v1/repos/o/tap/contents/") {
        return tap(&mut stream, &mut s, &method, file, query, &auth, &json_body);
    }
    let Some(api) = path.strip_prefix("/api/v1/repos/o/r/") else {
        return respond(&mut stream, 404, b"{}");
    };
    let parts: Vec<&str> = api.split('/').collect();
    let writes = matches!(method.as_str(), "POST" | "PATCH" | "DELETE");
    if writes && !writer {
        return respond(&mut stream, 403, b"{\"message\":\"read only\"}");
    }
    match (method.as_str(), parts.as_slice()) {
        ("GET", ["branches", name]) => match s.branches.get(*name) {
            Some(sha) => respond(
                &mut stream,
                200,
                json!({"name": name, "commit": {"id": sha}})
                    .to_string()
                    .as_bytes(),
            ),
            None => respond(&mut stream, 404, b"{}"),
        },
        ("GET", ["tags", tag]) => match s.tags.get(*tag) {
            Some(sha) => respond(
                &mut stream,
                200,
                json!({"name": tag, "message": "", "commit": {"sha": sha}})
                    .to_string()
                    .as_bytes(),
            ),
            None => respond(&mut stream, 404, b"{}"),
        },
        ("GET", ["commits", _sha, "statuses"]) => {
            let all: Vec<Value> = s
                .statuses
                .iter()
                .flat_map(|(context, list)| {
                    list.iter().map(move |(state, description)| {
                        json!({"status": state, "context": context, "description": description, "created_at": "1"})
                    })
                })
                .collect();
            let page = query
                .split('&')
                .find_map(|p| p.strip_prefix("page="))
                .unwrap_or("1");
            let body = if page == "1" { json!(all) } else { json!([]) };
            respond(&mut stream, 200, body.to_string().as_bytes())
        }
        ("POST", ["statuses", sha]) => {
            let context = json_body["context"].as_str().unwrap().to_owned();
            let state = json_body["state"].as_str().unwrap().to_owned();
            let description = json_body["description"].as_str().unwrap_or("").to_owned();
            s.status_writes.push((sha.to_string(), context.clone()));
            s.statuses
                .entry(context.clone())
                .or_default()
                .insert(0, (state.clone(), description.clone()));
            respond(
                &mut stream,
                201,
                json!({"status": state, "context": context, "description": description, "created_at": "1"})
                    .to_string()
                    .as_bytes(),
            )
        }
        ("GET", ["releases"]) => {
            let page = query
                .split('&')
                .find_map(|p| p.strip_prefix("page="))
                .unwrap_or("1");
            let all: Vec<Value> = if page == "1" {
                s.releases.iter().map(|r| view(r, port)).collect()
            } else {
                vec![]
            };
            respond(&mut stream, 200, json!(all).to_string().as_bytes())
        }
        ("POST", ["releases"]) => {
            s.next += 1;
            let id = s.next;
            s.releases.push(StoredRelease {
                id,
                tag: json_body["tag_name"].as_str().unwrap().into(),
                target: json_body["target_commitish"].as_str().unwrap().into(),
                draft: json_body["draft"].as_bool().unwrap(),
                prerelease: false,
                title: json_body["name"].as_str().unwrap_or("").into(),
                notes: json_body["body"].as_str().unwrap_or("").into(),
                files: vec![],
            });
            let view = view(s.releases.last().unwrap(), port);
            respond(&mut stream, 201, view.to_string().as_bytes())
        }
        ("PATCH", ["releases", id]) => {
            let id: u64 = id.parse().unwrap();
            let tag: String = json_body["tag_name"].as_str().unwrap().into();
            let draft = json_body["draft"].as_bool().unwrap();
            let release = s.releases.iter_mut().find(|r| r.id == id).unwrap();
            release.tag = tag.clone();
            release.draft = draft;
            release.prerelease = json_body["prerelease"].as_bool().unwrap_or(false);
            release.title = json_body["name"].as_str().unwrap_or("").into();
            release.notes = json_body["body"].as_str().unwrap_or("").into();
            let target = release.target.clone();
            let shown = view(release, port);
            if !draft {
                s.tags.insert(tag, target);
            }
            respond(&mut stream, 200, shown.to_string().as_bytes())
        }
        ("DELETE", ["releases", id]) => {
            let id: u64 = id.parse().unwrap();
            let before = s.releases.len();
            s.releases.retain(|r| r.id != id);
            let status = if s.releases.len() < before { 204 } else { 404 };
            respond(&mut stream, status, b"")
        }
        ("POST", ["releases", id, "assets"]) => {
            let id: u64 = id.parse().unwrap();
            let name = decode(query.strip_prefix("name=").unwrap());
            s.next += 1;
            let file_id = s.next;
            let cut = s.break_uploads.pop_front();
            let kept = cut.map_or(body.clone(), |n| body[..n.min(body.len())].to_vec());
            let Some(release) = s.releases.iter_mut().find(|r| r.id == id) else {
                return respond(&mut stream, 404, b"{}");
            };
            release.files.push(StoredFile {
                id: file_id,
                name: name.clone(),
                bytes: kept.clone(),
            });
            if cut.is_some() {
                // The connection breaks without an answer: the forge keeps what arrived.
                return;
            }
            respond(
                &mut stream,
                201,
                json!({"id": file_id, "name": name, "size": kept.len(), "browser_download_url": ""})
                    .to_string()
                    .as_bytes(),
            )
        }
        ("DELETE", ["releases", id, "assets", file]) => {
            let (id, file): (u64, u64) = (id.parse().unwrap(), file.parse().unwrap());
            let release = s.releases.iter_mut().find(|r| r.id == id).unwrap();
            let before = release.files.len();
            release.files.retain(|f| f.id != file);
            let status = if release.files.len() < before {
                204
            } else {
                404
            };
            respond(&mut stream, status, b"")
        }
        _ => respond(&mut stream, 404, b"{\"message\":\"no such route\"}"),
    }
}

/// The contents interface of the package-manager repository: read a file, create it, replace it by its blob.
fn tap(
    stream: &mut TcpStream,
    s: &mut State,
    method: &str,
    file: &str,
    query: &str,
    auth: &str,
    body: &Value,
) {
    let writer = auth == format!("Bearer {TAP}");
    let branch = query
        .split('&')
        .find_map(|p| p.strip_prefix("ref="))
        .unwrap_or("main")
        .to_owned();
    match method {
        "GET" => match s.tap_files.get(file) {
            Some((sha, bytes)) => respond(
                stream,
                200,
                json!({"type": "file", "name": file, "sha": sha, "encoding": "base64",
                       "content": cidf::url::base64(bytes).as_bytes().chunks(60)
                           .map(|c| String::from_utf8_lossy(c).into_owned()).collect::<Vec<_>>().join("\n")})
                .to_string()
                .as_bytes(),
            ),
            // The real forge answers a read in an EMPTY repository with an empty listing, not 404.
            None if s.tap_files.is_empty() => respond(stream, 200, b"[]"),
            None => respond(stream, 404, b"{}"),
        },
        "POST" | "PUT" if !writer => respond(stream, 403, b"{\"message\":\"this credential does not write the tap\"}"),
        "POST" | "PUT" => {
            let held = s.tap_files.get(file).map(|(sha, _)| sha.clone());
            let wanted = body.get("sha").and_then(Value::as_str).map(str::to_owned);
            let ok = match (method, &held, &wanted) {
                ("POST", None, None) => true,
                ("PUT", Some(held), Some(wanted)) => held == wanted,
                _ => false,
            };
            if !ok {
                return respond(stream, 409, b"{\"message\":\"sha does not match\"}");
            }
            let bytes = cidf::url::base64_decode(body["content"].as_str().unwrap_or("")).unwrap();
            s.next += 1;
            let sha = format!("blob-{}", s.next);
            s.tap_files.insert(file.to_owned(), (sha, bytes));
            let author = body
                .pointer("/author/name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let branch = body["branch"].as_str().map(str::to_owned).unwrap_or(branch);
            s.tap_commits.push((
                file.to_owned(),
                body["message"].as_str().unwrap_or("").to_owned(),
                branch,
                author,
            ));
            respond(stream, if method == "POST" { 201 } else { 200 }, b"{}")
        }
        _ => respond(stream, 405, b"{}"),
    }
}
