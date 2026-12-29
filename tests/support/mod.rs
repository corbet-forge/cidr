//! A forge in memory that speaks the release interface over a loopback socket, so the real `cidr` binary can be run
//! against it: releases and their files, tags, branches, commit statuses. A draft's files are readable with the read
//! token only (the write token gets a 404, as on the real forge). An upload can be made to break off half way.
#![allow(dead_code)]

pub mod oci;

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
/// The credentials of the registries the fake serves.
pub const CRATES: &str = "crates-tok";
/// The credential a JSR upload carries on the fake (`Authorization: Bearer <token>`).
pub const JSR: &str = "jsr-tok-1";
pub const DEB: &str = "deb-tok-1";

/// The files of a release: name and bytes.
pub type Files = Vec<(String, Vec<u8>)>;

/// Write `body` as an executable file at `path` (creating its parent directory), for a test to run.
///
/// A child writes it, never this process: while a thread of this test binary forks (another test probing a tool),
/// the child briefly inherits this process's descriptors before it execs, and a descriptor open for writing on
/// the file then makes exec answer `ETXTBSY` ("text file busy"), which a probing caller reads as "not there".
/// A child that writes and exits leaves no descriptor of ours on the file, so it can be run at once.
pub fn write_executable(path: &std::path::Path, body: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut child = std::process::Command::new("sh")
        .args(["-c", "cat > \"$1\" && chmod -- 755 \"$1\"", "sh"])
        .arg(path)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(body.as_bytes())
        .unwrap();
    assert!(child.wait().unwrap().success());
}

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
    /// The address the forge gives as its own when it is not the one it is reached at.
    pub public: Option<String>,
    pub releases: Vec<StoredRelease>,
    pub tags: BTreeMap<String, String>,
    /// The commits of `o/r`, newest first: (message, parents, touched paths, the tags that already hold it).
    pub commits: Vec<(String, usize, Vec<String>, Vec<String>)>,
    pub branches: BTreeMap<String, String>,
    /// context -> (state, description), newest first
    pub statuses: BTreeMap<String, Vec<(String, String)>>,
    /// The count the forge claims for a statuses listing (`X-Total-Count`); none sends no header.
    pub status_total: Option<u64>,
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
    /// Annotated tags: name -> (tag object id, verified, reason).
    pub annotated: BTreeMap<String, (String, bool, String)>,
    /// Commits that are ancestors of the tip of main.
    pub ancestors: std::collections::BTreeSet<String>,
    /// The files of a commit of `o/r`: commit -> (path -> blob id).
    pub trees: BTreeMap<String, BTreeMap<String, String>>,
    /// Files of the repository `o/r` read as data (`.ci/release.toml`).
    pub repo_files: BTreeMap<String, Vec<u8>>,
    /// Released files and the container registry (see [`oci`]).
    pub oci: oci::Oci,
    /// Generic packages: `pkg/version/file` -> bytes.
    pub packages: BTreeMap<String, Vec<u8>>,
    /// crates.io: (name, version) -> sha256 of the .crate; and the uploads that were made.
    pub crates: BTreeMap<(String, String), String>,
    pub crate_uploads: usize,
    /// The next crates.io uploads answer 429.
    pub crates_rate_limit: bool,
    /// JSR: `(scope, package)` known packages, and `(scope, package, version)` -> the version's manifest
    /// (`path -> sha256 hex`, as the version metadata serves it).
    pub jsr_packages: std::collections::BTreeSet<(String, String)>,
    pub jsr_versions: BTreeMap<(String, String, String), BTreeMap<String, String>>,
    /// The JSR uploads that were made, and whether the next one answers 429 / loses its answer.
    pub jsr_uploads: usize,
    pub jsr_rate_limit: bool,
    pub jsr_lose_answer: bool,
    /// How many task polls answer `processing` before `success`.
    pub jsr_task_waits: usize,
    pub jsr_task_polls: BTreeMap<String, usize>,
    /// The Debian registry: `name/version/arch` -> bytes.
    pub debs: BTreeMap<String, Vec<u8>>,
    /// The repository `o/r` is private: the forge answers 404 to a request with no credential, as Forgejo does.
    pub private: bool,
    /// The repository `o/r` does not exist (or is not visible to anybody): every request under it answers 404.
    pub repo_gone: bool,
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
    respond_with(stream, status, &[], body)
}

fn respond_with(stream: &mut TcpStream, status: u16, headers: &[(&str, String)], body: &[u8]) {
    let extra: String = headers
        .iter()
        .map(|(name, value)| format!("{name}: {value}\r\n"))
        .collect();
    let head = format!(
        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
}

/// The value of `name` in a query, decoded; empty when absent.
fn queried(query: &str, name: &str) -> String {
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(key, _)| *key == name)
        .map_or(String::new(), |(_, value)| decode(value))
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
    if oci::serve(
        &mut stream,
        &mut s,
        port,
        &method,
        path,
        query,
        &auth,
        &body,
    ) {
        return;
    }
    // The registries the fake serves besides the forge: their own credentials, their own paths.
    if let Some(rest) = path.strip_prefix("/crates-index/") {
        let lines: Vec<String> = s
            .crates
            .iter()
            .filter(|((name, _), _)| {
                rest.ends_with(&format!("/{name}")) || rest == format!("1/{name}")
            })
            .map(|((name, vers), cksum)| {
                format!("{{\"name\":\"{name}\",\"vers\":\"{vers}\",\"cksum\":\"{cksum}\"}}")
            })
            .collect();
        return if lines.is_empty() {
            respond(&mut stream, 404, b"")
        } else {
            respond(
                &mut stream,
                200,
                format!("{}\n", lines.join("\n")).as_bytes(),
            )
        };
    }
    if path == "/crates-api/api/v1/crates/new" && method == "PUT" {
        if auth != CRATES {
            return respond(
                &mut stream,
                403,
                b"{\"errors\":[{\"detail\":\"bad token\"}]}",
            );
        }
        if s.crates_rate_limit {
            let head = "HTTP/1.1 429 X\r\nRetry-After: 120\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            let _ = stream.write_all(head.as_bytes());
            return;
        }
        let json_len = u32::from_le_bytes(body[..4].try_into().unwrap()) as usize;
        let meta: Value = serde_json::from_slice(&body[4..4 + json_len]).unwrap();
        let rest = &body[4 + json_len..];
        let crate_len = u32::from_le_bytes(rest[..4].try_into().unwrap()) as usize;
        let bytes = &rest[4..4 + crate_len];
        use sha2::{Digest, Sha256};
        let sum = hex::encode(Sha256::digest(bytes));
        s.crates.insert(
            (
                meta["name"].as_str().unwrap().to_owned(),
                meta["vers"].as_str().unwrap().to_owned(),
            ),
            sum,
        );
        s.crate_uploads += 1;
        return respond(&mut stream, 200, b"{\"warnings\":{}}");
    }
    // JSR, management API on the same fake socket: known packages, version metadata on the registry shape, the
    // version upload and its publishing task. The token is the file `jsr` of the unit's credentials.
    if let Some(rest) = path.strip_prefix("/jsr-api/") {
        let parts: Vec<&str> = rest.split('/').collect();
        match (method.as_str(), parts.as_slice()) {
            ("GET", ["scopes", scope, "packages", package]) => {
                return if s
                    .jsr_packages
                    .contains(&((*scope).to_owned(), (*package).to_owned()))
                {
                    respond(
                        &mut stream,
                        200,
                        json!({"scope": scope, "name": package})
                            .to_string()
                            .as_bytes(),
                    )
                } else {
                    respond(&mut stream, 404, b"{\"code\":\"packageNotFound\",\"message\":\"The requested package was not found.\"}")
                };
            }
            ("POST", ["scopes", scope, "packages", package, "versions", version]) => {
                if auth != format!("Bearer {JSR}") {
                    return respond(
                        &mut stream,
                        401,
                        b"{\"code\":\"unauthorized\",\"message\":\"bad token\"}",
                    );
                }
                if s.jsr_rate_limit {
                    return respond_with(
                        &mut stream,
                        429,
                        &[("Retry-After", "90".to_owned())],
                        b"{\"code\":\"rateLimited\",\"message\":\"slow down\"}",
                    );
                }
                s.jsr_uploads += 1;
                // The tarball's own per-file checksums, as the registry computes them for the version.
                let mut files = BTreeMap::new();
                {
                    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(&body[..]));
                    if let Ok(entries) = archive.entries() {
                        for entry in entries.flatten() {
                            let mut e = entry;
                            let mut contents = Vec::new();
                            use std::io::Read as _;
                            if e.read_to_end(&mut contents).is_ok() {
                                let path = e
                                    .path()
                                    .map(|p| {
                                        p.to_string_lossy()
                                            .trim_start_matches("./")
                                            .trim_start_matches('/')
                                            .to_owned()
                                    })
                                    .unwrap_or_default();
                                if !path.is_empty() && !path.ends_with('/') {
                                    use sha2::{Digest, Sha256};
                                    files.insert(path, hex::encode(Sha256::digest(&contents)));
                                }
                            }
                        }
                    }
                }
                s.jsr_versions.insert(
                    (
                        (*scope).to_owned(),
                        (*package).to_owned(),
                        (*version).to_owned(),
                    ),
                    files,
                );
                let id = format!("task{}", s.next);
                s.next += 1;
                s.jsr_task_polls.insert(id.clone(), 0);
                if s.jsr_lose_answer {
                    // The upload landed; the answer is lost on the wire.
                    return;
                }
                return respond(
                    &mut stream,
                    200,
                    json!({"id": id, "status": "pending"})
                        .to_string()
                        .as_bytes(),
                );
            }
            ("GET", ["publishing_tasks", id]) => {
                let count = s.jsr_task_polls.entry((*id).to_owned()).or_insert(0);
                let seen = *count;
                *count += 1;
                let status = if seen < s.jsr_task_waits {
                    "processing"
                } else {
                    "success"
                };
                return respond(
                    &mut stream,
                    200,
                    json!({"id": id, "status": status}).to_string().as_bytes(),
                );
            }
            _ => return respond(&mut stream, 404, b"{}"),
        }
    }
    if let Some(rest) = path.strip_prefix("/jsr-registry/") {
        // /@<scope>/<package>/<version>_meta.json
        let rest = rest.strip_prefix('@').unwrap_or(rest);
        let mut it = rest.splitn(3, '/');
        let scope = it.next().unwrap_or("");
        let package = it.next().unwrap_or("");
        let file = it.next().unwrap_or("");
        if let Some(version) = file.strip_suffix("_meta.json") {
            let key = (scope.to_owned(), package.to_owned(), version.to_owned());
            return match s.jsr_versions.get(&key) {
                Some(m) => {
                    let manifest: BTreeMap<String, Value> = m
                        .iter()
                        .map(|(p, sum)| {
                            (
                                format!("/{p}"),
                                json!({"size": 1, "checksum": format!("sha256-{sum}")}),
                            )
                        })
                        .collect();
                    respond(
                        &mut stream,
                        200,
                        json!({"manifest": manifest, "exports": {".": "./mod.ts"}})
                            .to_string()
                            .as_bytes(),
                    )
                }
                None => respond(&mut stream, 404, b""),
            };
        }
        return respond(&mut stream, 404, b"");
    }
    if let Some(rest) = path.strip_prefix("/api/packages/o/debian/pool/stable/main/") {
        if rest == "upload" && method == "PUT" {
            if auth != format!("token {DEB}") {
                return respond(&mut stream, 401, b"");
            }
            // The file name is not in the request: the test says which file the registry will hold.
            s.next += 1;
            let key = format!("pending/{}", s.next);
            s.debs.insert(key, body.clone());
            return respond(&mut stream, 201, b"");
        }
        return match s.debs.get(rest) {
            Some(bytes) => respond(&mut stream, 200, bytes),
            None => {
                // An upload becomes visible under the name the test declared for it.
                let pending: Vec<String> = s
                    .debs
                    .keys()
                    .filter(|k| k.starts_with("pending/"))
                    .cloned()
                    .collect();
                if let (Some(key), Some(want)) =
                    (pending.first(), s.debs.get("expect-name").cloned())
                {
                    if String::from_utf8_lossy(&want) == rest {
                        let bytes = s.debs.remove(key).unwrap();
                        s.debs.insert(rest.to_owned(), bytes.clone());
                        return respond(&mut stream, 200, &bytes);
                    }
                }
                respond(&mut stream, 404, b"")
            }
        };
    }
    if let Some(rest) = path.strip_prefix("/api/packages/o/generic/") {
        // A package of a public owner is read without a login; writing needs the token.
        let anonymous_read = auth.is_empty() && method == "GET" && !s.private;
        if auth != format!("Bearer {WRITE}")
            && auth != format!("token {WRITE}")
            && auth != format!("Bearer {READ}")
            && !anonymous_read
        {
            return respond(&mut stream, 401, b"");
        }
        return match method.as_str() {
            "PUT" => {
                if let Some(held) = s.packages.get(rest) {
                    let _ = held;
                    return respond(&mut stream, 409, b"");
                }
                s.packages.insert(rest.to_owned(), body.clone());
                respond(&mut stream, 201, b"")
            }
            _ => match s.packages.get(rest) {
                Some(bytes) => respond(&mut stream, 200, bytes),
                None => respond(&mut stream, 404, b""),
            },
        };
    }
    let writer = auth == format!("Bearer {WRITE}");
    let reader_ok = auth == format!("Bearer {READ}");
    // A repository that is gone, or a private one asked with no credential, is 404 for everything under it.
    let under_repo = path == "/api/v1/repos/o/r"
        || path.starts_with("/api/v1/repos/o/r/")
        || path.starts_with("/o/r/");
    if under_repo && (s.repo_gone || (s.private && auth.is_empty())) {
        return respond(&mut stream, 404, b"{\"message\":\"not found\"}");
    }
    // The forge is public to read: a request with no credential reads (the build unit has none), and writes nothing.
    let anonymous_read = auth.is_empty() && method == "GET";
    if !writer && !reader_ok && !anonymous_read && auth != format!("Bearer {TAP}") {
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
    if path == "/api/v1/repos/o/r" && method == "GET" {
        return respond(
            &mut stream,
            200,
            json!({"full_name": "o/r", "private": s.private, "archived": false, "empty": false,
                   "default_branch": "main", "description": "",
                   "html_url": format!("{}/o/r", s.public.as_deref().unwrap_or("http://127.0.0.1")),
                   "clone_url": "http://127.0.0.1/o/r.git",
                   "permissions": {"admin": false, "push": true, "pull": true}})
            .to_string()
            .as_bytes(),
        );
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
        ("GET", ["tags"]) => {
            let page = queried(query, "page");
            let names: Vec<Value> = if page == "1" {
                s.tags.keys().map(|name| json!({"name": name})).collect()
            } else {
                Vec::new()
            };
            respond(&mut stream, 200, json!(names).to_string().as_bytes())
        }
        ("GET", ["commits"]) => {
            let (not, under) = (queried(query, "not"), queried(query, "path"));
            let page: usize = queried(query, "page").parse().unwrap_or(1);
            let limit: usize = queried(query, "limit").parse().unwrap_or(50);
            let found: Vec<Value> = s
                .commits
                .iter()
                .filter(|(_, _, paths, held)| {
                    !held.contains(&not)
                        && (under.is_empty() || paths.iter().any(|p| p.starts_with(&format!("{under}/"))))
                })
                .skip((page - 1) * limit)
                .take(limit)
                .map(|(message, parents, ..)| {
                    json!({"parents": vec![json!({}); *parents], "commit": {"message": message}})
                })
                .collect();
            // Forgejo answers 404, not an empty list, when no commit at all matches a query with `path`.
            let any = s.commits.iter().any(|(_, _, paths, held)| {
                !held.contains(&not) && paths.iter().any(|p| p.starts_with(&format!("{under}/")))
            });
            if !under.is_empty() && !any {
                return respond(
                    &mut stream,
                    404,
                    br#"{"message":"FileCommitsCount","url":"x","errors":[]}"#,
                );
            }
            respond(&mut stream, 200, json!(found).to_string().as_bytes())
        }
        ("GET", ["tags", tag]) => match s.tags.get(*tag) {
            Some(sha) => respond(
                &mut stream,
                200,
                json!({"name": tag, "message": "", "id": s.annotated.get(*tag).map_or(sha.clone(), |a| a.0.clone()), "commit": {"sha": sha}})
                    .to_string()
                    .as_bytes(),
            ),
            None => respond(&mut stream, 404, b"{}"),
        },
        ("GET", ["git", "tags", id]) => match s.annotated.values().find(|a| a.0 == *id) {
            Some((_, verified, reason)) => respond(
                &mut stream,
                200,
                json!({"sha": id, "object": {"type": "commit"}, "verification": {"verified": verified, "reason": reason}}).to_string().as_bytes(),
            ),
            None => respond(&mut stream, 404, b"{}"),
        },
        ("GET", ["git", "commits", _sha]) => respond(
            &mut stream,
            200,
            json!({"commit": {"verification": {"verified": false, "reason": "gpg.error.not_signed_commit"}}}).to_string().as_bytes(),
        ),
        ("GET", ["git", "trees", commit]) => match s.trees.get(*commit) {
            Some(files) => {
                let tree: Vec<Value> = files
                    .iter()
                    .map(|(path, sha)| json!({"path": path, "mode": "100644", "type": "blob", "sha": sha}))
                    .collect();
                respond(
                    &mut stream,
                    200,
                    json!({"tree": tree, "truncated": false, "total_count": tree.len()})
                        .to_string()
                        .as_bytes(),
                )
            }
            None => respond(&mut stream, 404, b"{}"),
        },
        ("GET", ["compare", range]) => {
            // `<descendant>...<ancestor>`: the ancestor has no commit the descendant lacks when it is on main.
            let (_, ancestor) = range.split_once("...").unwrap_or(("", ""));
            let total = if s.ancestors.contains(ancestor) { 0 } else { 3 };
            respond(&mut stream, 200, json!({"total_commits": total}).to_string().as_bytes())
        }
        ("GET", ["actions", "runs"]) => respond(&mut stream, 200, b"{\"workflow_runs\":[]}"),
        ("GET", ["contents", rest @ ..]) => {
            let file = rest.join("/");
            match at_ref(&s, &file, query) {
                Some(_) => respond(&mut stream, 200, json!({"type": "file", "name": file}).to_string().as_bytes()),
                None => respond(&mut stream, 404, b"{}"),
            }
        }
        ("GET", ["raw", rest @ ..]) => match at_ref(&s, &rest.join("/"), query) {
            Some(bytes) => respond(&mut stream, 200, bytes),
            None => respond(&mut stream, 404, b""),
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
            match s.status_total {
                Some(total) => respond_with(
                    &mut stream,
                    200,
                    &[("X-Total-Count", total.to_string())],
                    body.to_string().as_bytes(),
                ),
                None => respond(&mut stream, 200, body.to_string().as_bytes()),
            }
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

/// A file of `o/r` at the commit the query names: `<commit>:<path>` where a test set one, else `<path>` at any commit.
fn at_ref<'a>(s: &'a State, path: &str, query: &str) -> Option<&'a Vec<u8>> {
    query
        .split('&')
        .find_map(|pair| pair.strip_prefix("ref="))
        .and_then(|commit| s.repo_files.get(&format!("{commit}:{path}")))
        .or_else(|| s.repo_files.get(path))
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
