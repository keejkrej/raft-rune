//! Local Raft HTTP/1.1 REST API server, bearer token auth, and remote workspace sync client.
//! Pure stdlib `std::net` implementation with `#![forbid(unsafe_code)]`.

use std::{
    collections::HashMap,
    error::Error,
    io::{self, BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use percent_encoding::percent_decode_str;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::workspace::{HistorySlice, MessageSearch, SearchDates, SearchSort, Workspace};

pub const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS api_tokens (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        name TEXT NOT NULL,
        member_id INTEGER NOT NULL REFERENCES members(id) ON DELETE CASCADE,
        token_hash TEXT NOT NULL UNIQUE,
        created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
        revoked_at TEXT
    );
    CREATE TABLE IF NOT EXISTS remote_server_config (
        singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
        url TEXT NOT NULL,
        token TEXT NOT NULL DEFAULT '',
        updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
    );
    CREATE TABLE IF NOT EXISTS remote_synced_messages (
        remote_url TEXT NOT NULL,
        remote_message_id INTEGER NOT NULL,
        local_message_id INTEGER NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
        PRIMARY KEY(remote_url, remote_message_id)
    );";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ApiTokenInfo {
    pub id: i64,
    pub name: String,
    pub member_id: i64,
    pub member_name: String,
    pub created_at: String,
    pub revoked: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RemoteServerConfig {
    pub url: String,
    pub token: String,
    pub updated_at: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncReport {
    pub channels_created: usize,
    pub messages_imported: usize,
    pub tasks_imported: usize,
}

fn sha256_hex(input: &str) -> String {
    let digest = Sha256::digest(input.as_bytes());
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn generate_token(name: &str, member_id: i64) -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let pid = std::process::id();
    let seed = format!("raft-tok:{pid}:{seq}:{nanos}:{member_id}:{name}");
    let hash = blake3::hash(seed.as_bytes());
    format!("raft_tok_{}", &hash.to_hex()[..40])
}

impl Workspace {
    pub fn create_api_token(&self, member_id: i64, name: &str) -> rusqlite::Result<(i64, String)> {
        let name = name.trim();
        let label = if name.is_empty() { "default" } else { name };
        let raw = generate_token(label, member_id);
        let hash = sha256_hex(&raw);
        let id: i64 = self.0.query_row(
            "INSERT INTO api_tokens(name, member_id, token_hash) VALUES (?1, ?2, ?3) RETURNING id",
            params![label, member_id, hash],
            |row| row.get(0),
        )?;
        Ok((id, raw))
    }

    pub fn list_api_tokens(&self) -> rusqlite::Result<Vec<ApiTokenInfo>> {
        self.0
            .prepare(
                "SELECT t.id, t.name, t.member_id, m.display_name, t.created_at, t.revoked_at IS NOT NULL
                 FROM api_tokens t JOIN members m ON m.id = t.member_id
                 ORDER BY t.id DESC",
            )?
            .query_map([], |row| {
                Ok(ApiTokenInfo {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    member_id: row.get(2)?,
                    member_name: row.get(3)?,
                    created_at: row.get(4)?,
                    revoked: row.get(5)?,
                })
            })?
            .collect()
    }

    pub fn revoke_api_token(&self, id: i64) -> rusqlite::Result<bool> {
        let changed = self.0.execute(
            "UPDATE api_tokens SET revoked_at = CURRENT_TIMESTAMP WHERE id = ?1 AND revoked_at IS NULL",
            [id],
        )?;
        Ok(changed == 1)
    }

    pub fn has_any_api_tokens(&self) -> rusqlite::Result<bool> {
        self.0
            .query_row("SELECT EXISTS(SELECT 1 FROM api_tokens)", [], |row| {
                row.get(0)
            })
    }

    pub fn authenticate_bearer_token(&self, token: &str) -> rusqlite::Result<Option<i64>> {
        let hash = sha256_hex(token.trim());
        self.0
            .query_row(
                "SELECT member_id FROM api_tokens WHERE token_hash = ?1 AND revoked_at IS NULL",
                [hash],
                |row| row.get(0),
            )
            .optional()
    }

    pub fn save_remote_server(&self, url: &str, token: &str) -> rusqlite::Result<()> {
        let url = url.trim().trim_end_matches('/');
        self.0.execute(
            "INSERT INTO remote_server_config(singleton, url, token, updated_at)
             VALUES (1, ?1, ?2, CURRENT_TIMESTAMP)
             ON CONFLICT(singleton) DO UPDATE SET
                 url = excluded.url,
                 token = excluded.token,
                 updated_at = CURRENT_TIMESTAMP",
            params![url, token.trim()],
        )?;
        Ok(())
    }

    pub fn remote_server(&self) -> rusqlite::Result<Option<RemoteServerConfig>> {
        self.0
            .query_row(
                "SELECT url, token, updated_at FROM remote_server_config WHERE singleton = 1",
                [],
                |row| {
                    Ok(RemoteServerConfig {
                        url: row.get(0)?,
                        token: row.get(1)?,
                        updated_at: row.get(2)?,
                    })
                },
            )
            .optional()
    }

    pub fn clear_remote_server(&self) -> rusqlite::Result<()> {
        self.0
            .execute("DELETE FROM remote_server_config WHERE singleton = 1", [])?;
        Ok(())
    }

    fn remote_message_already_synced(
        &self,
        remote_url: &str,
        remote_message_id: i64,
    ) -> rusqlite::Result<bool> {
        self.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM remote_synced_messages WHERE remote_url = ?1 AND remote_message_id = ?2)",
            params![remote_url, remote_message_id],
            |row| row.get(0),
        )
    }

    fn record_remote_synced_message(
        &self,
        remote_url: &str,
        remote_message_id: i64,
        local_message_id: i64,
    ) -> rusqlite::Result<()> {
        self.0.execute(
            "INSERT OR IGNORE INTO remote_synced_messages(remote_url, remote_message_id, local_message_id)
             VALUES (?1, ?2, ?3)",
            params![remote_url, remote_message_id, local_message_id],
        )?;
        Ok(())
    }
}

pub struct RaftHttpServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl RaftHttpServer {
    pub fn start(
        workspace_path: PathBuf,
        bind: &str,
        static_token: Option<String>,
    ) -> io::Result<Self> {
        let listener = TcpListener::bind(bind)?;
        listener.set_nonblocking(true)?;
        let addr = listener.local_addr()?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = stop.clone();
        let handle = thread::spawn(move || {
            while !stop_flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
                        let ws_path = workspace_path.clone();
                        let token = static_token.clone();
                        thread::spawn(move || {
                            let _ = handle_connection(&mut stream, &ws_path, token.as_deref());
                        });
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(15));
                    }
                    Err(_) => break,
                }
            }
        });
        Ok(Self {
            addr,
            stop,
            handle: Some(handle),
        })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for RaftHttpServer {
    fn drop(&mut self) {
        self.stop();
    }
}

struct HttpRequest {
    method: String,
    path: String,
    query: HashMap<String, String>,
    headers: HashMap<String, String>,
    body: String,
}

fn parse_query(raw: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in raw.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        let key = percent_decode_str(&k.replace('+', " "))
            .decode_utf8_lossy()
            .into_owned();
        let val = percent_decode_str(&v.replace('+', " "))
            .decode_utf8_lossy()
            .into_owned();
        map.insert(key, val);
    }
    map
}

fn read_http_request(stream: &mut TcpStream) -> io::Result<Option<HttpRequest>> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line)? == 0 {
        return Ok(None);
    }
    let parts: Vec<&str> = request_line.split_whitespace().collect();
    if parts.len() < 2 {
        return Ok(None);
    }
    let method = parts[0].to_uppercase();
    let (raw_path, raw_query) = parts[1].split_once('?').unwrap_or((parts[1], ""));
    let path = raw_path.to_owned();
    let query = parse_query(raw_query);
    let mut headers = HashMap::new();
    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_owned();
            if key == "content-length" {
                content_length = val.parse().unwrap_or(0).min(4 * 1024 * 1024);
            }
            headers.insert(key, val);
        }
    }
    let mut body_bytes = vec![0u8; content_length];
    if content_length > 0 {
        reader.read_exact(&mut body_bytes)?;
    }
    let body = String::from_utf8_lossy(&body_bytes).into_owned();
    Ok(Some(HttpRequest {
        method,
        path,
        query,
        headers,
        body,
    }))
}

fn write_json_response(stream: &mut TcpStream, status: u16, body: &Value) -> io::Result<()> {
    let reason = match status {
        200 => "OK",
        201 => "Created",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        _ => "Internal Server Error",
    };
    let payload = serde_json::to_string(body).unwrap_or_else(|_| "{}".into());
    write!(
        stream,
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        payload.len()
    )?;
    stream.flush()
}

fn authenticate(
    db: &Workspace,
    req: &HttpRequest,
    static_token: Option<&str>,
) -> Result<i64, (u16, &'static str)> {
    let bearer = req
        .headers
        .get("authorization")
        .and_then(|v| {
            v.strip_prefix("Bearer ")
                .or_else(|| v.strip_prefix("bearer "))
        })
        .map(str::trim);
    if let Some(expected) = static_token {
        if bearer == Some(expected) {
            return Ok(1);
        }
        if let Some(tok) = bearer
            && let Ok(Some(member)) = db.authenticate_bearer_token(tok)
        {
            return Ok(member);
        }
        return Err((401, "Invalid or missing bearer token."));
    }
    if let Some(tok) = bearer {
        return match db.authenticate_bearer_token(tok) {
            Ok(Some(member)) => Ok(member),
            _ => Err((401, "Invalid or revoked bearer token.")),
        };
    }
    if db.has_any_api_tokens().unwrap_or(false) {
        return Err((401, "Missing Authorization: Bearer token."));
    }
    Ok(db.active_human_id().unwrap_or(1))
}

fn handle_connection(
    stream: &mut TcpStream,
    workspace_path: &PathBuf,
    static_token: Option<&str>,
) -> io::Result<()> {
    let Some(req) = read_http_request(stream)? else {
        return Ok(());
    };
    if req.method == "GET" && req.path == "/api/v1/health" {
        return write_json_response(
            stream,
            200,
            &json!({ "ok": true, "service": "raft-rune", "version": env!("CARGO_PKG_VERSION") }),
        );
    }
    let db = match Workspace::open(workspace_path) {
        Ok(db) => db,
        Err(error) => {
            return write_json_response(stream, 500, &json!({ "error": error.to_string() }));
        }
    };
    let member = match authenticate(&db, &req, static_token) {
        Ok(member) => member,
        Err((code, msg)) => {
            return write_json_response(stream, code, &json!({ "error": msg }));
        }
    };
    let (status, payload) = route_request(&db, member, &req);
    write_json_response(stream, status, &payload)
}

fn route_request(db: &Workspace, member: i64, req: &HttpRequest) -> (u16, Value) {
    let segments: Vec<&str> = req
        .path
        .trim_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    match (req.method.as_str(), segments.as_slice()) {
        ("GET", ["api", "v1", "server"]) => {
            let Ok(profile) = db.workspace_profile() else {
                return (500, json!({ "error": "Failed to read workspace profile" }));
            };
            let id = db.artifact_workspace_id().unwrap_or_default();
            let channels = db.channels_as(member).unwrap_or_default();
            let agents = db.agent_identities().unwrap_or_default();
            let humans = db.human_accounts().unwrap_or_default();
            (
                200,
                json!({
                    "id": id,
                    "name": profile.name,
                    "channels": channels.iter().filter(|c| c.direct_handle.is_none() && !c.archived).count(),
                    "agents": agents.len(),
                    "humans": humans.len(),
                }),
            )
        }
        ("GET", ["api", "v1", "auth", "whoami"]) => match db.member_summary(member) {
            Ok(summary) => (
                200,
                json!({
                    "id": summary.member.id,
                    "display_name": summary.member.display_name,
                    "kind": summary.kind,
                    "handle": summary.handle,
                    "role": summary.role,
                    "workspace_id": db.artifact_workspace_id().unwrap_or_default(),
                }),
            ),
            Err(error) => (500, json!({ "error": error.to_string() })),
        },
        ("GET", ["api", "v1", "members"]) => {
            let humans: Vec<Value> = db
                .human_accounts()
                .unwrap_or_default()
                .into_iter()
                .map(|h| {
                    json!({
                        "id": h.member.id,
                        "display_name": h.member.display_name,
                        "handle": h.handle,
                        "role": h.role,
                        "kind": "human",
                    })
                })
                .collect();
            let agents: Vec<Value> = db
                .agent_identities()
                .unwrap_or_default()
                .into_iter()
                .map(|a| {
                    json!({
                        "id": a.member.id,
                        "display_name": a.member.display_name,
                        "handle": a.handle,
                        "description": a.description,
                        "kind": "agent",
                    })
                })
                .collect();
            (200, json!({ "humans": humans, "agents": agents }))
        }
        ("GET", ["api", "v1", "channels"]) => match db.channels_as(member) {
            Ok(channels) => {
                let items: Vec<Value> = channels
                    .into_iter()
                    .map(|c| {
                        json!({
                            "id": c.id,
                            "name": c.name,
                            "description": c.description,
                            "private": c.private,
                            "archived": c.archived,
                            "direct_handle": c.direct_handle,
                        })
                    })
                    .collect();
                (200, json!({ "channels": items }))
            }
            Err(error) => (500, json!({ "error": error.to_string() })),
        },
        ("POST", ["api", "v1", "channels"]) => {
            let Ok(body) = serde_json::from_str::<Value>(&req.body) else {
                return (400, json!({ "error": "Invalid JSON body" }));
            };
            let Some(name) = body.get("name").and_then(Value::as_str) else {
                return (400, json!({ "error": "Missing channel name" }));
            };
            let description = body
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let private = body
                .get("private")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            match db.create_channel_with_visibility(member, name, description, private) {
                Ok(id) => (
                    201,
                    json!({ "id": id, "name": name.trim(), "private": private }),
                ),
                Err(error) => (400, json!({ "error": error.to_string() })),
            }
        }
        ("GET", ["api", "v1", "channels", id_str, "messages"]) => {
            let Ok(channel_id) = id_str.parse::<i64>() else {
                return (400, json!({ "error": "Invalid channel id" }));
            };
            let limit = req
                .query
                .get("limit")
                .and_then(|v| v.parse::<i64>().ok())
                .unwrap_or(50)
                .clamp(1, 200);
            let slice = match req.query.get("after").and_then(|v| v.parse::<i64>().ok()) {
                Some(after) => HistorySlice::After(after),
                None => HistorySlice::Latest,
            };
            match db.read_history_as(member, channel_id, None, slice, limit) {
                Ok(messages) => {
                    let items: Vec<Value> = messages
                        .into_iter()
                        .map(|m| {
                            json!({
                                "id": m.id,
                                "author_id": m.author.id,
                                "author_name": m.author.display_name,
                                "body": m.body,
                                "time": m.time,
                                "replies": m.replies,
                                "deleted": m.deleted,
                            })
                        })
                        .collect();
                    (200, json!({ "channel_id": channel_id, "messages": items }))
                }
                Err(error) => (400, json!({ "error": error.to_string() })),
            }
        }
        ("POST", ["api", "v1", "channels", id_str, "messages"]) => {
            let Ok(channel_id) = id_str.parse::<i64>() else {
                return (400, json!({ "error": "Invalid channel id" }));
            };
            let Ok(body) = serde_json::from_str::<Value>(&req.body) else {
                return (400, json!({ "error": "Invalid JSON body" }));
            };
            let Some(text) = body.get("body").and_then(Value::as_str) else {
                return (400, json!({ "error": "Missing message body" }));
            };
            let parent_id = body.get("parent_id").and_then(Value::as_i64);
            match db.post_message_as(channel_id, parent_id, text, member) {
                Ok(id) => (201, json!({ "id": id, "channel_id": channel_id })),
                Err(error) => (400, json!({ "error": error.to_string() })),
            }
        }
        ("GET", ["api", "v1", "messages", "search"]) => {
            let query_text = req.query.get("q").map(String::as_str).unwrap_or_default();
            let limit = req
                .query
                .get("limit")
                .and_then(|v| v.parse::<u32>().ok())
                .unwrap_or(30)
                .clamp(1, 100);
            let dates = SearchDates::default();
            let search = MessageSearch {
                member,
                query: query_text,
                channel: None,
                thread: None,
                sender: None,
                dates: &dates,
                sort: SearchSort::Recent,
                limit,
                offset: 0,
                cursor: None,
            };
            match db.search_messages_filtered(&search) {
                Ok(page) => {
                    let hits: Vec<Value> = page
                        .hits
                        .into_iter()
                        .map(|h| {
                            json!({
                                "id": h.id,
                                "channel_id": h.channel_id,
                                "parent_id": h.parent_id,
                                "body": h.body,
                            })
                        })
                        .collect();
                    (200, json!({ "hits": hits }))
                }
                Err(error) => (400, json!({ "error": error.to_string() })),
            }
        }
        ("GET", ["api", "v1", "tasks"]) => match db.tasks_as(member, None) {
            Ok(tasks) => {
                let channels: HashMap<i64, String> = db
                    .channels_as(member)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|c| (c.id, c.name))
                    .collect();
                let items: Vec<Value> = tasks
                    .into_iter()
                    .map(|t| {
                        json!({
                            "id": t.id,
                            "channel_id": t.channel_id,
                            "channel_name": channels.get(&t.channel_id).cloned().unwrap_or_default(),
                            "title": t.title,
                            "description": t.description,
                            "status": t.status,
                            "assignee": t.assignee.map(|a| a.display_name),
                        })
                    })
                    .collect();
                (200, json!({ "tasks": items }))
            }
            Err(error) => (500, json!({ "error": error.to_string() })),
        },
        ("POST", ["api", "v1", "tasks"]) => {
            let Ok(body) = serde_json::from_str::<Value>(&req.body) else {
                return (400, json!({ "error": "Invalid JSON body" }));
            };
            let (Some(channel_id), Some(title)) = (
                body.get("channel_id").and_then(Value::as_i64),
                body.get("title").and_then(Value::as_str),
            ) else {
                return (400, json!({ "error": "Missing channel_id or title" }));
            };
            match db.create_task_as(channel_id, title, member) {
                Ok(id) => (
                    201,
                    json!({ "id": id, "channel_id": channel_id, "title": title }),
                ),
                Err(error) => (400, json!({ "error": error.to_string() })),
            }
        }
        ("PATCH", ["api", "v1", "tasks", ch_str, task_str]) => {
            let (Ok(channel_id), Ok(task_id)) = (ch_str.parse::<i64>(), task_str.parse::<i64>())
            else {
                return (400, json!({ "error": "Invalid channel or task id" }));
            };
            let Ok(body) = serde_json::from_str::<Value>(&req.body) else {
                return (400, json!({ "error": "Invalid JSON body" }));
            };
            let Some(status) = body.get("status").and_then(Value::as_str) else {
                return (400, json!({ "error": "Missing status" }));
            };
            let reason = body.get("reason").and_then(Value::as_str);
            match db.set_task_status_as(member, channel_id, task_id, status, reason) {
                Ok(()) => (200, json!({ "ok": true, "status": status })),
                Err(error) => (400, json!({ "error": error.to_string() })),
            }
        }
        ("GET", ["api", "v1", "artifacts"]) => match db.artifacts(member, None) {
            Ok(artifacts) => {
                let items: Vec<Value> = artifacts
                    .into_iter()
                    .map(|a| {
                        json!({
                            "id": a.id,
                            "title": a.title,
                            "latest": a.latest,
                            "workspace_wide": a.workspace_wide,
                            "settled": a.settlement.is_some(),
                        })
                    })
                    .collect();
                (200, json!({ "artifacts": items }))
            }
            Err(error) => (500, json!({ "error": error.to_string() })),
        },
        ("GET", ["api", "v1", "inbox"]) => {
            let unread: Vec<Value> = db
                .unread_conversations(member)
                .unwrap_or_default()
                .into_iter()
                .map(|u| {
                    json!({
                        "channel_id": u.channel_id,
                        "parent_id": u.parent_id,
                        "count": u.count,
                        "activity_count": u.activity_count,
                    })
                })
                .collect();
            let mentions: Vec<Value> = db
                .inbox_mentions(member, Some(50))
                .unwrap_or_default()
                .into_iter()
                .map(|m| {
                    json!({
                        "author": m.author,
                        "body": m.body,
                        "unread": m.unread,
                        "channel_id": m.channel_id,
                    })
                })
                .collect();
            (200, json!({ "unread": unread, "mentions": mentions }))
        }
        _ => (404, json!({ "error": "Endpoint not found" })),
    }
}

/// Minimal HTTP/1.1 client for talking to a Raft HTTP server (`http://host:port/path`).
pub fn http_request(
    method: &str,
    url: &str,
    bearer_token: Option<&str>,
    json_body: Option<&Value>,
) -> Result<(u16, Value), Box<dyn Error>> {
    let rest = url
        .strip_prefix("http://")
        .ok_or("Only http:// Raft server URLs are supported by the built-in sync client.")?;
    let (host_port, path) = match rest.split_once('/') {
        Some((hp, p)) => (hp, format!("/{p}")),
        None => (rest, "/".to_owned()),
    };
    let addr = if host_port.contains(':') {
        host_port.to_owned()
    } else {
        format!("{host_port}:80")
    };
    let mut stream = TcpStream::connect(&addr)?;
    stream.set_read_timeout(Some(Duration::from_secs(15)))?;
    stream.set_write_timeout(Some(Duration::from_secs(15)))?;
    let body_str = json_body
        .map(serde_json::to_string)
        .transpose()?
        .unwrap_or_default();
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {host_port}\r\nConnection: close\r\nAccept: application/json\r\n"
    );
    if let Some(token) = bearer_token.filter(|t| !t.trim().is_empty()) {
        req.push_str(&format!("Authorization: Bearer {}\r\n", token.trim()));
    }
    if json_body.is_some() {
        req.push_str("Content-Type: application/json\r\n");
        req.push_str(&format!("Content-Length: {}\r\n", body_str.len()));
    }
    req.push_str("\r\n");
    req.push_str(&body_str);
    stream.write_all(req.as_bytes())?;
    stream.flush()?;

    let mut raw = String::new();
    stream.read_to_string(&mut raw)?;
    let (head, body) = raw
        .split_once("\r\n\r\n")
        .or_else(|| raw.split_once("\n\n"))
        .ok_or("Malformed HTTP response from Raft server.")?;
    let status: u16 = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .ok_or("Missing HTTP status code from Raft server.")?;
    let parsed: Value =
        serde_json::from_str(body.trim()).unwrap_or_else(|_| json!({ "raw": body }));
    Ok((status, parsed))
}

/// Pull public channels, unseen messages, and tasks from a remote Raft HTTP server
/// into the local SQLite workspace idempotently.
pub fn sync_pull(
    db: &Workspace,
    base_url: &str,
    token: Option<&str>,
) -> Result<SyncReport, Box<dyn Error>> {
    let base = base_url.trim().trim_end_matches('/');
    let (status, payload) = http_request("GET", &format!("{base}/api/v1/channels"), token, None)?;
    if status != 200 {
        return Err(format!("Remote server returned HTTP {status}: {payload}").into());
    }
    let mut report = SyncReport::default();
    let local_channels = db.channels()?;
    let mut local_by_name: HashMap<String, i64> = local_channels
        .into_iter()
        .filter(|c| c.direct_handle.is_none())
        .map(|c| (c.name.to_ascii_lowercase(), c.id))
        .collect();

    if let Some(remote_channels) = payload.get("channels").and_then(Value::as_array) {
        for ch in remote_channels {
            let is_dm = ch.get("direct_handle").and_then(Value::as_str).is_some();
            if is_dm {
                continue;
            }
            let Some(remote_id) = ch.get("id").and_then(Value::as_i64) else {
                continue;
            };
            let Some(name) = ch.get("name").and_then(Value::as_str) else {
                continue;
            };
            let desc = ch
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let key = name.to_ascii_lowercase();
            let local_channel_id = if let Some(&id) = local_by_name.get(&key) {
                id
            } else {
                let id = db.create_channel_with_visibility(1, name, desc, false)?;
                local_by_name.insert(key, id);
                report.channels_created += 1;
                id
            };

            let (m_status, m_payload) = http_request(
                "GET",
                &format!("{base}/api/v1/channels/{remote_id}/messages?after=0&limit=200"),
                token,
                None,
            )?;
            if m_status == 200
                && let Some(messages) = m_payload.get("messages").and_then(Value::as_array)
            {
                for msg in messages {
                    if msg.get("deleted").and_then(Value::as_bool).unwrap_or(false) {
                        continue;
                    }
                    let (Some(remote_msg_id), Some(body)) = (
                        msg.get("id").and_then(Value::as_i64),
                        msg.get("body").and_then(Value::as_str),
                    ) else {
                        continue;
                    };
                    if db.remote_message_already_synced(base, remote_msg_id)? {
                        continue;
                    }
                    let author = msg
                        .get("author_name")
                        .and_then(Value::as_str)
                        .unwrap_or("Remote");
                    let formatted = format!("[{author}] {body}");
                    let local_id = db.post_message(local_channel_id, None, &formatted)?;
                    db.record_remote_synced_message(base, remote_msg_id, local_id)?;
                    report.messages_imported += 1;
                }
            }
        }
    }

    let (t_status, t_payload) = http_request("GET", &format!("{base}/api/v1/tasks"), token, None)?;
    if t_status == 200
        && let Some(tasks) = t_payload.get("tasks").and_then(Value::as_array)
    {
        for task in tasks {
            let (Some(ch_name), Some(title)) = (
                task.get("channel_name").and_then(Value::as_str),
                task.get("title").and_then(Value::as_str),
            ) else {
                continue;
            };
            let Some(&local_channel_id) = local_by_name.get(&ch_name.to_ascii_lowercase()) else {
                continue;
            };
            let existing = db.tasks(local_channel_id)?;
            if existing.iter().any(|t| t.title == title) {
                continue;
            }
            let task_id = db.create_task(local_channel_id, title)?;
            if let Some(status) = task.get("status").and_then(Value::as_str)
                && status != "todo"
            {
                let _ = db.set_task_status(local_channel_id, task_id, status, Some("Synced"));
            }
            report.tasks_imported += 1;
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_server_serves_rest_api_with_bearer_auth_and_syncs_workspaces() {
        let dir = tempfile::tempdir().unwrap();
        let primary_path = dir.path().join("primary.sqlite3");
        let replica_path = dir.path().join("replica.sqlite3");

        let primary = Workspace::open(&primary_path).unwrap();
        let releases = primary.create_channel("releases").unwrap();
        primary
            .post_message(releases, None, "Ship v1.0 tonight")
            .unwrap();
        let task_id = primary.create_task(releases, "Verify Windows ZIP").unwrap();
        primary
            .set_task_status(releases, task_id, "in_progress", None)
            .unwrap();
        let (tok_id, raw_token) = primary.create_api_token(1, "sync-test").unwrap();
        assert_eq!(primary.list_api_tokens().unwrap().len(), 1);
        drop(primary);

        let mut server = RaftHttpServer::start(primary_path.clone(), "127.0.0.1:0", None).unwrap();
        let base = server.base_url();

        // Health works without auth
        let (status, body) =
            http_request("GET", &format!("{base}/api/v1/health"), None, None).unwrap();
        assert_eq!(status, 200);
        assert_eq!(body["ok"], true);

        // Protected endpoint rejects missing token
        let (status, _) =
            http_request("GET", &format!("{base}/api/v1/channels"), None, None).unwrap();
        assert_eq!(status, 401);

        // Valid bearer token authenticates and creates a message
        let (status, whoami) = http_request(
            "GET",
            &format!("{base}/api/v1/auth/whoami"),
            Some(&raw_token),
            None,
        )
        .unwrap();
        assert_eq!(status, 200);
        assert_eq!(whoami["id"], 1);

        let (status, posted) = http_request(
            "POST",
            &format!("{base}/api/v1/channels/{releases}/messages"),
            Some(&raw_token),
            Some(&json!({ "body": "Posted over HTTP" })),
        )
        .unwrap();
        assert_eq!(status, 201);
        assert!(posted["id"].as_i64().unwrap() > 0);

        // Pull sync into a fresh replica workspace (idempotent on second run)
        let replica = Workspace::open(&replica_path).unwrap();
        let report1 = sync_pull(&replica, &base, Some(&raw_token)).unwrap();
        assert_eq!(report1.channels_created, 1);
        assert_eq!(report1.messages_imported, 3);
        assert_eq!(report1.tasks_imported, 1);

        let report2 = sync_pull(&replica, &base, Some(&raw_token)).unwrap();
        assert_eq!(report2, SyncReport::default());

        // Revoking token immediately blocks access
        let primary = Workspace::open(&primary_path).unwrap();
        assert!(primary.revoke_api_token(tok_id).unwrap());
        drop(primary);
        let (status, _) = http_request(
            "GET",
            &format!("{base}/api/v1/channels"),
            Some(&raw_token),
            None,
        )
        .unwrap();
        assert_eq!(status, 401);

        server.stop();
    }
}
