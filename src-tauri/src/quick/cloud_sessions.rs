//! Cloud sessions through Quick's data plane.
//!
//! Quick's renderer reaches session storage through an `invokeAgent` qbs-event
//! on the tenant data plane. The request is signed with the account's OIDC
//! access token — the same one the quota calls use — so this module refreshes
//! the account's stored credential itself (see `api::refresh_blob`) instead of
//! starting `quickwork-agent`:
//!
//! 1. reads the account's credential blob (the vault, else Quick's own copy),
//! 2. refreshes it with the refresh token when the access token is missing or
//!    about to expire, and writes the rotated blob back,
//! 3. calls `invokeAgent` (`api/sessions`, `store/sessions/<id>/messages`, ...),
//! 4. keeps the token until the account changes, `invalidate`, or it expires.
//!
//! Quick 1.2.5120 no longer accepts this from a copied profile: a
//! `quickwork-agent --outpost-only` started on a temporary `QUICKWORK_BASE`
//! answers `/auth/sncs-session` with 401 `session_expired`
//! (`ensure_fresh: cause=no_refresh_token`), while the data plane accepts the
//! OIDC access token directly. The old spawn-an-outpost route was replaced by
//! the token read below, which needs no subprocess and no copy of the profile.
//!
//! Listing, previewing and exporting only read. The writes are explicit: moving
//! sessions to another account (new sessions there, the source untouched) and
//! deleting sessions the user picked. Local writes are the export files.

use super::api;
use super::credstore;
use super::desktop;
use super::profiles;
use super::switcher;
use super::vault;
use crate::error::AppError;
use reqwest::Client;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

#[derive(Debug, thiserror::Error)]
pub enum CloudError {
    #[error("没有这个账号：{0}")]
    NoAccount(String),
    #[error("这个账号还没有 Quick 数据目录，先在 Quick 里登录一次")]
    NoProfile,
    #[error("找不到 quickwork-agent，先启动一次 Quick 再试")]
    NoAgent,
    #[error("启动 Quick 后台失败：{0}")]
    Spawn(String),
    #[error("Quick 后台没有就绪：{0}")]
    NotReady(String),
    #[error("读取 Quick 登录会话失败：{0}")]
    Session(String),
    #[error("云端请求失败：{0}")]
    Api(String),
    #[error("云端拒绝了登录凭据：{0}")]
    Unauthorized(String),
    #[error("会话 id 不合法：{0}")]
    BadId(String),
    #[error("没有可导出的会话")]
    NothingToExport,
    #[error("没有选择要导入的会话")]
    NothingSelected,
    #[error("会话 {0} 没有可导入的事件")]
    NoEvents(String),
    #[error("没有可上传的事件")]
    NothingUploaded,
    #[error("转入中途失败（已转入 {done} 个）：{detail}")]
    ImportFailed { done: usize, left_behind: Option<String>, detail: String },
    #[error("写导出文件失败：{0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, Serialize)]
pub struct CloudSession {
    pub id: String,
    pub title: String,
    pub created_at: f64,
    pub updated_at: f64,
    pub message_count: i64,
    pub archived: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct CloudExport {
    pub path: String,
    pub sessions: usize,
    pub messages: usize,
    /// sessions whose messages may be cut off at the page limit
    pub truncated: Vec<String>,
}

/// Sessions per page, and a guard against a cursor that never ends.
const PAGE_SIZE: &str = "100";
const MAX_PAGES: usize = 500;
/// Messages read per session (that endpoint isn't paged here).
const MESSAGE_LIMIT: usize = 100;

/// Keeps the account's access token between requests so paging through a
/// conversation does not refresh it per page.
const AGENT_IDLE: Duration = Duration::from_secs(5 * 60);

struct CachedAgent {
    account_id: String,
    generation: u64,
    /// the token was refused even after a refresh; reload it next time
    stale: bool,
    access_token: String,
    tenant: String,
    usable_until: f64,
    last_used: Instant,
}

static AGENT: OnceLock<tokio::sync::Mutex<Option<CachedAgent>>> = OnceLock::new();
/// Bumped when an account's sign-in changes; a token read under an older
/// generation is reloaded on its next use.
static GENERATION: AtomicU64 = AtomicU64::new(0);
/// Events uploaded and planned in the import that is running (0, 0 when idle).
static IMPORT_DONE: AtomicU64 = AtomicU64::new(0);
static IMPORT_TOTAL: AtomicU64 = AtomicU64::new(0);

/// Progress of the import in flight: (events uploaded, events planned).
pub fn import_progress() -> (u64, u64) {
    (IMPORT_DONE.load(Ordering::SeqCst), IMPORT_TOTAL.load(Ordering::SeqCst))
}

fn cache() -> &'static tokio::sync::Mutex<Option<CachedAgent>> {
    AGENT.get_or_init(|| tokio::sync::Mutex::new(None))
}

fn now_secs() -> f64 {
    chrono::Utc::now().timestamp() as f64
}

/// Whether the stored access token is missing or close enough to its expiry
/// that it should be refreshed before use.
fn needs_refresh(v: &Value, now: f64) -> bool {
    let expiry = v.get("access_token_expiry").and_then(Value::as_f64).unwrap_or(0.0);
    let missing = v.get("access_token").and_then(Value::as_str).unwrap_or("").is_empty();
    missing || expiry <= now + 60.0
}

/// Unix seconds from seconds, milliseconds or an RFC 3339 string; 0 when unknown.
fn as_secs(v: Option<&Value>) -> f64 {
    let n = match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => {
            let s = s.trim();
            s.parse::<f64>()
                .ok()
                .or_else(|| chrono::DateTime::parse_from_rfc3339(s).ok().map(|t| t.timestamp_millis() as f64 / 1000.0))
                .unwrap_or(0.0)
        }
        _ => 0.0,
    };
    // no date in seconds is this large; it is milliseconds
    if n > 1e12 { n / 1000.0 } else { n }
}

impl CachedAgent {
    async fn refresh_if_needed(&mut self) -> Result<(), CloudError> {
        if now_secs() + 60.0 < self.usable_until {
            return Ok(());
        }
        self.refresh().await
    }

    /// Re-read the account's credential and get a fresh access token, whatever
    /// its stored expiry says (the server may have refused it early).
    async fn refresh(&mut self) -> Result<(), CloudError> {
        let (access_token, tenant, usable_until) = access_for(&self.account_id, true).await?;
        self.access_token = access_token;
        self.tenant = tenant;
        self.usable_until = usable_until;
        Ok(())
    }

    /// Run a request with the current token. When the cloud refuses it, get
    /// a new token and try once more; refused again, the token is reloaded on
    /// the next request.
    async fn call<T, F, Fut>(&mut self, f: F) -> Result<T, CloudError>
    where
        F: Fn(String, String) -> Fut,
        Fut: Future<Output = Result<T, CloudError>>,
    {
        match f(self.access_token.clone(), self.tenant.clone()).await {
            Err(CloudError::Unauthorized(_)) => {
                self.refresh().await?;
                let again = f(self.access_token.clone(), self.tenant.clone()).await;
                if matches!(again, Err(CloudError::Unauthorized(_))) {
                    self.stale = true;
                }
                again
            }
            other => other,
        }
    }
}

/// The account's stored credential blob: the tool's vault first, else the
/// copy Quick keeps in the OS credential store.
fn stored_blob(account_id: &str) -> Result<String, CloudError> {
    let store = credstore::system();
    if let Some(blob) = vault::get_blob(store.as_ref(), account_id).map_err(|e| CloudError::Session(e.to_string()))? {
        return Ok(blob);
    }
    let manifest = profiles::read(&profiles::base_dir()).map_err(|e| CloudError::Api(e.to_string()))?;
    let entry = manifest.entries.iter().find(|e| e.id == account_id).ok_or_else(|| CloudError::NoAccount(account_id.to_string()))?;
    credstore::read_session_text(store.as_ref(), &profiles::credential_target(entry))
        .map_err(|e| CloudError::Session(e.to_string()))?
        .ok_or_else(|| CloudError::Session("没有这个账号的登录凭据，先在 Quick 里登录一次".into()))
}

/// Access token and tenant for a data-plane request.
///
/// The token is refreshed with the stored refresh token when it is missing or
/// about to expire, or when `force` is set (a call the server refused). The
/// refreshed blob is written back to the vault, and to Quick's own credential
/// when Quick is closed so the next account sync doesn't put the older token
/// back (same as `account_usage`).
async fn access_for(account_id: &str, force: bool) -> Result<(String, String, f64), CloudError> {
    let id = account_id.to_string();
    let original = tokio::task::spawn_blocking(move || stored_blob(&id)).await.map_err(|e| CloudError::Api(e.to_string()))??;
    let mut blob = original.clone();
    let mut v: Value = serde_json::from_str(&blob).map_err(|e| CloudError::Session(format!("登录凭据不是 JSON：{e}")))?;
    let can_refresh = !v.get("refresh_token").and_then(Value::as_str).unwrap_or("").is_empty();
    if force || needs_refresh(&v, now_secs()) {
        if !can_refresh {
            return Err(CloudError::Session("登录凭据里没有 refresh_token，请重新登录这个账号".into()));
        }
        blob = api::refresh_blob(&api::client(), &original).await.map_err(|e| match e {
            api::ApiError::Auth(message) => CloudError::Unauthorized(message),
            api::ApiError::Http(message) => CloudError::Api(message),
        })?;
        let id = account_id.to_string();
        let saved = blob.clone();
        // file locks, the credential store and a process lookup: all blocking
        let _ = tokio::task::spawn_blocking(move || {
            let store = credstore::system();
            let _ = vault::upsert(&vault::dir(), store.as_ref(), &id, &saved);
            if let Ok(_guard) = switcher::lock_desktop_writes()
                && matches!(desktop::find_recent(), Ok(None))
            {
                let _ = switcher::write_desktop_blob(&profiles::base_dir(), store.as_ref(), &id, &saved);
            }
        })
        .await;
        v = serde_json::from_str(&blob).map_err(|e| CloudError::Session(format!("登录凭据不是 JSON：{e}")))?;
    }
    let access_token = v.get("access_token").and_then(Value::as_str).unwrap_or("").to_string();
    let tenant = v.get("tenant_url").and_then(Value::as_str).unwrap_or("").trim_end_matches('/').to_string();
    let expiry = v.get("access_token_expiry").and_then(Value::as_f64).unwrap_or(0.0);
    if access_token.is_empty() || tenant.is_empty() {
        return Err(CloudError::Session("登录凭据缺少 access_token 或 tenant_url".into()));
    }
    Ok((access_token, tenant, expiry.max(now_secs() + 60.0)))
}

/// Reuse the account's access token; reload it for another account, after
/// `invalidate`, when it was refused, or after the idle window.
async fn acquire(account_id: &str) -> Result<tokio::sync::MutexGuard<'static, Option<CachedAgent>>, CloudError> {
    let generation = GENERATION.load(Ordering::SeqCst);
    let mut slot = cache().lock().await;
    let replace = match slot.as_ref() {
        None => true,
        Some(c) => c.account_id != account_id || c.generation != generation || c.stale || c.last_used.elapsed() >= AGENT_IDLE,
    };
    if replace {
        let (access_token, tenant, usable_until) = access_for(account_id, false).await?;
        *slot = Some(CachedAgent {
            account_id: account_id.to_string(),
            generation,
            stale: false,
            access_token,
            tenant,
            usable_until,
            last_used: Instant::now(),
        });
    }
    let cached = slot.as_mut().expect("just inserted");
    cached.refresh_if_needed().await?;
    cached.last_used = Instant::now();
    Ok(slot)
}

/// Forget the cached token.
pub async fn shutdown() {
    cache().lock().await.take();
}

/// An account was switched, signed in again, removed or restored: the cached
/// token may belong to the old sign-in, so the next request reads it again.
pub fn invalidate() {
    GENERATION.fetch_add(1, Ordering::SeqCst);
}

/// For app exit: clear the cache without waiting for a request that holds it.
pub fn shutdown_now() {
    if let Some(lock) = AGENT.get()
        && let Ok(mut slot) = lock.try_lock()
    {
        slot.take();
    }
}

/// `api/sessions` for the first page, `api/sessions/page/<cursor>` after.
fn page_path(cursor: Option<&str>) -> String {
    match cursor {
        None => "api/sessions".into(),
        Some(c) => format!("api/sessions/page/{}", url::form_urlencoded::byte_serialize(c.as_bytes()).collect::<String>()),
    }
}

/// The cursor for the next page; none (null, empty or missing) on the last.
fn next_cursor(body: &Value) -> Option<String> {
    body.get("nextCursor").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string)
}

fn session_of(item: &Value) -> Option<CloudSession> {
    let id = item.get("id").and_then(Value::as_str).filter(|s| !s.is_empty())?.to_string();
    Some(CloudSession {
        id,
        title: item.get("title").and_then(Value::as_str).unwrap_or_default().to_string(),
        created_at: item.get("created_at").and_then(Value::as_f64).unwrap_or(0.0),
        updated_at: item.get("updated_at").and_then(Value::as_f64).unwrap_or(0.0),
        message_count: item.get("message_count").and_then(Value::as_i64).unwrap_or(0),
        archived: item.get("archived").and_then(Value::as_bool).unwrap_or(false),
    })
}

/// The sessions of one page: `sessions` plus `completeSections`, de-duplicated
/// by id. Sessions that live in a folder are not in `sessions`; Quick's own
/// renderer merges `completeSections` (first page only) the same way.
fn sessions_in(body: &Value) -> Vec<CloudSession> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for key in ["sessions", "completeSections"] {
        for item in body.get(key).and_then(Value::as_array).into_iter().flatten() {
            if let Some(s) = session_of(item)
                && seen.insert(s.id.clone())
            {
                out.push(s);
            }
        }
    }
    out
}

/// Every session of the account, following `nextCursor` until it runs out.
/// The API reports neither a total nor a "has more" flag.
async fn list_all(client: &Client, token: &str, tenant: &str) -> Result<Vec<CloudSession>, CloudError> {
    let mut out = Vec::new();
    let mut ids = HashSet::new();
    let mut cursors = HashSet::new();
    let mut cursor: Option<String> = None;
    for _ in 0..MAX_PAGES {
        let body = invoke(client, token, tenant, &page_path(cursor.as_deref()), json!({ "_method": "GET", "limit": PAGE_SIZE }), json!({})).await?;
        for s in sessions_in(&body) {
            if ids.insert(s.id.clone()) {
                out.push(s);
            }
        }
        match next_cursor(&body) {
            // a cursor seen before would loop forever
            Some(c) if cursors.insert(c.clone()) => cursor = Some(c),
            _ => break,
        }
    }
    Ok(out)
}

fn body_of(resp: &Value) -> Result<Value, CloudError> {
    let mut current = resp.clone();
    if let Value::String(text) = &current {
        current = serde_json::from_str(text).map_err(|e| CloudError::Api(e.to_string()))?;
    }
    if let Some(inner) = current.get("eventResponse").and_then(|e| e.get("invokeAgentResponse")) {
        current = inner.clone();
        if let Value::String(text) = &current {
            current = serde_json::from_str(text).map_err(|e| CloudError::Api(e.to_string()))?;
        }
    }
    if current.get("type").and_then(Value::as_str) == Some("api_response") {
        let status = current.get("status").and_then(Value::as_u64).unwrap_or(200);
        let body = current.get("body").cloned().unwrap_or(Value::Null);
        let body = match body {
            Value::String(text) => serde_json::from_str(&text).unwrap_or(Value::String(text)),
            other => other,
        };
        if status >= 400 {
            let text = format!("HTTP {status}: {}", serde_json::to_string(&body).unwrap_or_default().chars().take(300).collect::<String>());
            return Err(if status == 401 || status == 403 { CloudError::Unauthorized(text) } else { CloudError::Api(text) });
        }
        return Ok(body);
    }
    Ok(current)
}

async fn invoke(client: &Client, id_token: &str, tenant: &str, path: &str, query: Value, body: Value) -> Result<Value, CloudError> {
    let payload = json!({
        "eventType": "invokeAgent",
        "eventBody": { "invokeAgent": { "path": path, "queryParams": query, "body": body } }
    });
    let url = format!("{tenant}/integration/quick-work/qbs-event");
    let r = client
        .post(&url)
        .bearer_auth(id_token)
        .header("Content-Type", "application/json")
        .header("x-amzn-qs-internal-trace-id", uuid_like())
        .json(&payload)
        .send()
        .await
        .map_err(|e| CloudError::Api(e.to_string()))?;
    let status = r.status();
    let text = r.text().await.unwrap_or_default();
    if !status.is_success() {
        let text = format!("qbs-event HTTP {status}: {}", text.chars().take(300).collect::<String>());
        let refused = status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN;
        return Err(if refused { CloudError::Unauthorized(text) } else { CloudError::Api(text) });
    }
    let value: Value = serde_json::from_str(&text).map_err(|e| CloudError::Api(e.to_string()))?;
    body_of(&value)
}

fn uuid_like() -> String {
    let mut b: [u8; 16] = rand::random();
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h = hex::encode(b);
    format!("{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..])
}

#[derive(Debug, Clone, Serialize)]
pub struct CloudSessionPage {
    pub sessions: Vec<CloudSession>,
    /// pass back for the next page; none on the last
    pub next_cursor: Option<String>,
}

/// One page of the account's sessions, newest first, for the list view.
pub async fn list_page(account_id: &str, cursor: Option<String>, limit: usize) -> Result<CloudSessionPage, CloudError> {
    let mut slot = acquire(account_id).await?;
    let cached = slot.as_mut().expect("acquire inserts");
    let client = Client::builder().timeout(Duration::from_secs(60)).build().map_err(|e| CloudError::Api(e.to_string()))?;
    let path = page_path(cursor.as_deref().filter(|c| !c.is_empty()));
    let query = json!({ "_method": "GET", "limit": limit.clamp(1, 100).to_string() });
    let body = cached
        .call(|token, tenant| {
            let (client, path, query) = (&client, path.clone(), query.clone());
            async move { invoke(client, &token, &tenant, &path, query, json!({})).await }
        })
        .await?;
    let sessions = sessions_in(&body);
    // a cursor that points back at itself would page forever
    let next_cursor = next_cursor(&body).filter(|c| Some(c.as_str()) != cursor.as_deref());
    Ok(CloudSessionPage { sessions, next_cursor })
}

pub async fn list(base: &Path, account_id: &str) -> Result<Vec<CloudSession>, CloudError> {
    let _ = base;
    let mut slot = acquire(account_id).await?;
    let cached = slot.as_mut().expect("acquire inserts");
    let client = Client::builder().timeout(Duration::from_secs(60)).build().map_err(|e| CloudError::Api(e.to_string()))?;
    cached
        .call(|token, tenant| {
            let client = &client;
            async move { list_all(client, &token, &tenant).await }
        })
        .await
}

fn message_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(items) => items.iter().map(message_text).filter(|s| !s.is_empty()).collect::<Vec<_>>().join("\n"),
        Value::Object(map) => {
            if let Some(text) = map.get("text").and_then(Value::as_str) {
                return text.to_string();
            }
            if let Some(text) = map.get("content").and_then(Value::as_str) {
                return text.to_string();
            }
            serde_json::to_string(content).unwrap_or_default()
        }
        _ => content.to_string(),
    }
}

pub async fn export(base: &Path, account_id: &str, ids: &[String], format: &str, lang: &str) -> Result<CloudExport, CloudError> {
    let _ = base;
    let mut slot = acquire(account_id).await?;
    let cached = slot.as_mut().expect("acquire inserts");
    let client = Client::builder().timeout(Duration::from_secs(90)).build().map_err(|e| CloudError::Api(e.to_string()))?;
    let all = cached
        .call(|token, tenant| {
            let client = &client;
            async move { list_all(client, &token, &tenant).await }
        })
        .await?;
    let id_token = cached.access_token.clone();
    let tenant = cached.tenant.clone();
    let selected: Vec<CloudSession> = if ids.is_empty() {
        all
    } else {
        all.into_iter().filter(|s| ids.iter().any(|id| id == &s.id)).collect()
    };
    if selected.is_empty() {
        return Err(CloudError::NothingToExport);
    }

    let markdown = format != "json";
    let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%S").to_string();
    let dir = switcher::app_dir().join("exports").join(&stamp);
    fs::create_dir_all(&dir)?;
    let mut messages_total = 0usize;
    let mut truncated = Vec::new();
    let mut docs: Vec<(String, Value)> = Vec::new();

    for session in &selected {
        let body = invoke(
            &client,
            &id_token,
            &tenant,
            &format!("store/sessions/{}/messages", session.id),
            json!({ "_method": "GET", "limit": "100" }),
            json!({}),
        )
        .await?;
        let messages = body.get("messages").and_then(Value::as_array).cloned().unwrap_or_default();
        if next_cursor(&body).is_some() || messages.len() >= MESSAGE_LIMIT {
            truncated.push(session.id.clone());
        }
        messages_total += messages.len();
        docs.push((session.id.clone(), json!({ "session": session, "messages": messages })));
    }

    if markdown {
        let l = super::sessions::export_labels(lang);
        let mut text = String::new();
        for (_, doc) in &docs {
            let s = &doc["session"];
            text.push_str(&format!(
                "# {}\n\n- {}: {}\n- {}: {}\n- {}: {}\n\n",
                s.get("title").and_then(Value::as_str).filter(|t| !t.is_empty()).unwrap_or(l.untitled),
                l.session_id,
                s.get("id").and_then(Value::as_str).unwrap_or_default(),
                l.messages,
                s.get("message_count").and_then(Value::as_i64).unwrap_or(0),
                l.updated,
                super::sessions::fmt_secs(s.get("updated_at").and_then(Value::as_f64).unwrap_or(0.0)),
            ));
            for m in doc["messages"].as_array().cloned().unwrap_or_default() {
                let role = m.get("role").and_then(Value::as_str).unwrap_or("message");
                let content = m.get("content").cloned().unwrap_or(Value::Null);
                text.push_str(&format!("**{}**\n\n{}\n\n", role, message_text(&content)));
            }
            text.push_str("\n---\n\n");
        }
        fs::write(dir.join("sessions.md"), text)?;
        Ok(CloudExport { path: dir.join("sessions.md").display().to_string(), sessions: docs.len(), messages: messages_total, truncated })
    } else {
        let count = docs.len();
        let values: Vec<Value> = docs.into_iter().map(|(_, v)| v).collect();
        let path = dir.join("sessions.json");
        fs::write(&path, serde_json::to_string_pretty(&Value::Array(values)).unwrap_or_default())?;
        Ok(CloudExport { path: path.display().to_string(), sessions: count, messages: messages_total, truncated })
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct CloudImport {
    pub source_session_id: String,
    pub target_session_id: String,
    pub events: usize,
    pub messages: usize,
}

fn rewrite_event(mut event: Value, source: &str, target: &str) -> Option<Value> {
    let kind = event.get("type").and_then(Value::as_str).unwrap_or_default().to_string();
    if kind.is_empty() || kind == "session_created" {
        return None;
    }
    if let Some(obj) = event.as_object_mut() {
        if obj.get("session_id").and_then(Value::as_str) == Some(source) {
            obj.insert("session_id".into(), Value::String(target.into()));
        }
        if obj.get("thread_id").and_then(Value::as_str) == Some(source) {
            obj.insert("thread_id".into(), Value::String(target.into()));
        }
        if let Some(data) = obj.get_mut("data").and_then(Value::as_object_mut) {
            for key in ["thread_id", "storage_session_id", "session_id"] {
                if data.get(key).and_then(Value::as_str) == Some(source) {
                    data.insert(key.into(), Value::String(target.into()));
                }
            }
        }
        // the upload endpoint assigns its own id and sequence
        obj.remove("id");
        obj.remove("server_sequence_number");
    }
    Some(event)
}

async fn fetch_events(client: &Client, token: &str, tenant: &str, session_id: &str) -> Result<Vec<Value>, CloudError> {
    let body = invoke(
        client,
        token,
        tenant,
        &format!("store/sessions/{session_id}/events"),
        json!({ "_method": "GET" }),
        json!({}),
    )
    .await?;
    Ok(body
        .as_array()
        .cloned()
        .or_else(|| body.get("events").and_then(Value::as_array).cloned())
        .unwrap_or_default())
}

async fn create_session(client: &Client, token: &str, tenant: &str) -> Result<String, CloudError> {
    let body = invoke(client, token, tenant, "api/sessions", json!({ "_method": "POST" }), json!({})).await?;
    body.get("session_id")
        .or_else(|| body.get("id"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| CloudError::Api("creating a session returned no session_id".into()))
}

async fn delete_session(client: &Client, token: &str, tenant: &str, session_id: &str) -> Result<(), CloudError> {
    let _ = invoke(
        client,
        token,
        tenant,
        &format!("api/sessions/{session_id}"),
        json!({ "_method": "DELETE" }),
        json!({}),
    )
    .await?;
    Ok(())
}

async fn upload_event(client: &Client, token: &str, tenant: &str, session_id: &str, event: &Value) -> Result<(), CloudError> {
    let _ = invoke(
        client,
        token,
        tenant,
        &format!("store/sessions/{session_id}/events"),
        json!({ "_method": "POST" }),
        event.clone(),
    )
    .await?;
    Ok(())
}

async fn message_count(client: &Client, token: &str, tenant: &str, session_id: &str) -> Result<usize, CloudError> {
    let body = invoke(
        client,
        token,
        tenant,
        &format!("store/sessions/{session_id}/messages"),
        json!({ "_method": "GET", "limit": "100" }),
        json!({}),
    )
    .await?;
    Ok(body.get("messages").and_then(Value::as_array).map(|a| a.len()).unwrap_or(0))
}

/// Copy one session's events into a new session on the target. On failure
/// the half-built session is deleted; if that fails too, its id comes back
/// with the error so the user can be told to remove it.
async fn copy_one(client: &Client, token: &str, tenant: &str, source_id: &str, events: Vec<Value>) -> Result<CloudImport, (CloudError, Option<String>)> {
    let target_id = create_session(client, token, tenant).await.map_err(|e| (e, None))?;
    let mut uploaded = 0usize;
    let mut failed: Option<CloudError> = None;
    for event in events {
        let Some(event) = rewrite_event(event, source_id, &target_id) else {
            continue;
        };
        if let Err(e) = upload_event(client, token, tenant, &target_id, &event).await {
            failed = Some(e);
            break;
        }
        uploaded += 1;
        IMPORT_DONE.fetch_add(1, Ordering::SeqCst);
    }
    if failed.is_none() && uploaded == 0 {
        failed = Some(CloudError::NothingUploaded);
    }
    if let Some(e) = failed {
        let left = delete_session(client, token, tenant, &target_id).await.err().map(|_| target_id);
        return Err((e, left));
    }
    let messages = message_count(client, token, tenant, &target_id).await.unwrap_or(0);
    Ok(CloudImport { source_session_id: source_id.to_string(), target_session_id: target_id, events: uploaded, messages })
}

/// Copy sessions from one account to another. The target gets new session ids
/// and new message ids' container; the source sessions are not modified.
pub async fn import_to_account(
    source_account: &str,
    target_account: &str,
    ids: &[String],
) -> Result<Vec<CloudImport>, CloudError> {
    if ids.is_empty() {
        return Err(CloudError::NothingSelected);
    }
    for id in ids {
        check_id(id)?;
    }

    // read the source strictly read-only, then hand the cache to the target
    let mut source_slot = acquire(source_account).await?;
    let source = source_slot.as_mut().expect("acquire inserts");
    let client = Client::builder().timeout(Duration::from_secs(90)).build().map_err(|e| CloudError::Api(e.to_string()))?;
    let mut sources: Vec<(String, Vec<Value>)> = Vec::new();
    for id in ids {
        let events = fetch_events(&client, &source.access_token, &source.tenant, id).await?;
        if events.is_empty() {
            return Err(CloudError::NoEvents(id.clone()));
        }
        sources.push((id.clone(), events));
    }
    drop(source_slot);
    let total: u64 = sources
        .iter()
        .flat_map(|(_, events)| events)
        .filter(|e| e.get("type").and_then(Value::as_str).is_some_and(|t| !t.is_empty() && t != "session_created"))
        .count() as u64;
    IMPORT_DONE.store(0, Ordering::SeqCst);
    IMPORT_TOTAL.store(total, Ordering::SeqCst);

    // Take a copy of the target's token and let the cache go before uploading:
    // an import can run for minutes (hundreds of one-by-one event POSTs), and
    // holding the cache lock that long blocks every other list/preview call.
    let (target_token, target_tenant) = {
        let mut target_slot = acquire(target_account).await?;
        let target = target_slot.as_mut().expect("acquire inserts");
        (target.access_token.clone(), target.tenant.clone())
    };
    let result = async {
        let mut imports = Vec::new();
        for (source_id, events) in sources {
            match copy_one(&client, &target_token, &target_tenant, &source_id, events).await {
                Ok(done) => imports.push(done),
                // nothing moved and nothing left over: the plain error says it all
                Err((e, None)) if imports.is_empty() => return Err(e),
                Err((e, left_behind)) => {
                    return Err(CloudError::ImportFailed { done: imports.len(), left_behind, detail: e.to_string() });
                }
            }
        }
        Ok(imports)
    }
    .await;
    IMPORT_DONE.store(0, Ordering::SeqCst);
    IMPORT_TOTAL.store(0, Ordering::SeqCst);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_expiring_access_token_is_refreshed_before_use() {
        let fresh = json!({ "access_token": "a", "access_token_expiry": 2000.0 });
        assert!(!needs_refresh(&fresh, 1000.0));
        // inside the 60-second margin
        assert!(needs_refresh(&fresh, 1950.0));
        // a far-future expiry does not save a blob without an access token
        let missing = json!({ "access_token_expiry": 9999999999.0_f64 });
        assert!(needs_refresh(&missing, 1000.0));
    }

    #[test]
    fn folder_sessions_come_from_complete_sections_too() {
        let body = json!({
            "sessions": [{ "id": "a", "title": "A" }],
            "completeSections": [
                { "id": "b", "title": "B", "folder_id": "f1" },
                { "id": "a", "title": "A" }
            ]
        });
        let got = sessions_in(&body);
        assert_eq!(got.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(), vec!["a", "b"]);
    }

    /// Reads this machine's active account through the data plane; run with
    /// `cargo test --lib live_cloud -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn live_cloud_lists_the_active_accounts_sessions() {
        let manifest = profiles::read(&profiles::base_dir()).unwrap();
        let id = manifest.last_active.expect("no active account");
        let rt = tokio::runtime::Runtime::new().unwrap();
        let page = rt.block_on(list_page(&id, None, 5)).unwrap();
        println!("{}: {} sessions, next={:?}", id, page.sessions.len(), page.next_cursor);
        assert!(!page.sessions.is_empty());
        let first = page.sessions.first().unwrap().id.clone();
        let page = rt.block_on(messages(Path::new(""), &id, &first, None, 5)).unwrap();
        println!("first session {}: {} messages", first, page.messages.len());
    }

    #[test]
    fn messages_are_flattened_for_the_preview() {
        let m = json!({
            "id": "m1",
            "role": "assistant",
            "content": [{ "type": "text", "text": "hi" }, { "type": "text", "text": "there" }],
            "timestamp": 1_795_500_000_000u64,
            "toolCalls": [{}, {}]
        });
        let out = message_of(&m, "s1");
        assert_eq!((out.id.as_str(), out.content.as_str(), out.timestamp, out.tool_calls), ("m1", "hi\nthere", 1_795_500_000.0, 2));

        let plain = json!({ "role": "user", "content": "same", "timestamp": "2026-11-24T08:00:00Z" });
        let (a, b) = (message_of(&plain, "s1"), message_of(&plain, "s1"));
        assert_eq!(a.id, b.id);
        assert!(a.id.starts_with("s1-") && a.timestamp > 1_700_000_000.0);
        assert_eq!(message_of(&json!({ "role": "user", "content": null, "text": "t" }), "s1").content, "t");
        assert_eq!(as_secs(Some(&json!(1_795_500_000.5))), 1_795_500_000.5);
        assert_eq!(as_secs(None), 0.0);
    }

    #[test]
    fn session_ids_cannot_leave_their_path() {
        for good in ["sess-1a2b_C3", "a:b.c", "0f8fad5b-d9cb-469f-a165-70867728950e"] {
            assert!(check_id(good).is_ok(), "{good}");
        }
        for bad in ["", ".", "..", "a/b", "a\\b", "a?b", "a#b", "a%2Fb", "a b"] {
            assert!(check_id(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn page_paths_encode_the_cursor() {
        assert_eq!(page_path(None), "api/sessions");
        assert_eq!(page_path(Some("WzE3OTU+/w==")), "api/sessions/page/WzE3OTU%2B%2Fw%3D%3D");
    }

    #[test]
    fn paging_ends_on_a_null_empty_or_missing_cursor() {
        assert_eq!(next_cursor(&json!({ "nextCursor": "abc" })).as_deref(), Some("abc"));
        assert_eq!(next_cursor(&json!({ "nextCursor": null })), None);
        assert_eq!(next_cursor(&json!({ "nextCursor": "" })), None);
        assert_eq!(next_cursor(&json!({ "sessions": [] })), None);
    }

    #[test]
    fn sessions_need_an_id_and_untitled_ones_stay_untitled() {
        assert!(session_of(&json!({ "title": "x" })).is_none());
        let s = session_of(&json!({ "id": "s1", "message_count": 3 })).unwrap();
        assert_eq!((s.id.as_str(), s.title.as_str(), s.message_count), ("s1", "", 3));
    }

    #[test]
    fn events_are_pointed_at_the_new_session() {
        let event = json!({
            "id": "evt-1",
            "server_sequence_number": 7,
            "type": "message_user",
            "session_id": "src",
            "thread_id": "src",
            "message_id": "m-1",
            "data": { "thread_id": "src", "storage_session_id": "src", "session_id": "src", "content": "hi src" }
        });
        let out = rewrite_event(event, "src", "dst").unwrap();
        assert_eq!(out["session_id"], "dst");
        assert_eq!(out["thread_id"], "dst");
        for key in ["thread_id", "storage_session_id", "session_id"] {
            assert_eq!(out["data"][key], "dst", "{key}");
        }
        // ids the server assigns are dropped; everything else is kept as is
        assert!(out.get("id").is_none() && out.get("server_sequence_number").is_none());
        assert_eq!(out["message_id"], "m-1");
        assert_eq!(out["data"]["content"], "hi src");
    }

    #[test]
    fn session_created_and_untyped_events_are_skipped() {
        assert!(rewrite_event(json!({ "type": "session_created", "session_id": "src" }), "src", "dst").is_none());
        assert!(rewrite_event(json!({ "session_id": "src" }), "src", "dst").is_none());
        // ids of some other session are not touched
        let out = rewrite_event(json!({ "type": "x", "session_id": "other" }), "src", "dst").unwrap();
        assert_eq!(out["session_id"], "other");
    }
}

/// A message as the preview shows it: text flattened, time in unix seconds,
/// and always an id.
#[derive(Debug, Clone, Serialize)]
pub struct CloudMessage {
    pub id: String,
    pub role: String,
    pub content: String,
    pub timestamp: f64,
    pub attachments: usize,
    pub tool_calls: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct CloudMessagePage {
    pub messages: Vec<CloudMessage>,
    pub next_token: Option<String>,
    pub has_more: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct CloudDelete {
    pub session_id: String,
    pub success: bool,
    pub error: Option<AppError>,
}

impl CloudDelete {
    fn done(id: &str) -> Self {
        Self { session_id: id.to_string(), success: true, error: None }
    }

    fn failed(id: &str, error: AppError) -> Self {
        Self { session_id: id.to_string(), success: false, error: Some(error) }
    }
}

fn message_of(m: &Value, session_id: &str) -> CloudMessage {
    let role = m.get("role").and_then(Value::as_str).unwrap_or("message").to_string();
    let content = ["content", "full_content", "text"]
        .iter()
        .filter_map(|k| m.get(*k))
        .filter(|v| !v.is_null())
        .map(message_text)
        .find(|s| !s.trim().is_empty())
        .unwrap_or_default();
    let timestamp = as_secs(m.get("timestamp").or_else(|| m.get("created_at")));
    let id = ["id", "message_id"]
        .iter()
        .filter_map(|k| m.get(*k).and_then(Value::as_str))
        .find(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            // stable across pages, so a message seen twice is shown once
            use sha1::Digest;
            let digest = sha1::Sha1::digest(format!("{role}\0{timestamp}\0{content}").as_bytes());
            format!("{session_id}-{}", &hex::encode(digest)[..16])
        });
    let count = |keys: &[&str]| keys.iter().filter_map(|k| m.get(*k).and_then(Value::as_array)).map(Vec::len).max().unwrap_or(0);
    CloudMessage { id, role, content, timestamp, attachments: count(&["attachments"]), tool_calls: count(&["toolCalls", "tool_calls"]) }
}

/// Session ids go into request paths; anything that could step out of
/// `api/sessions/<id>` is refused.
fn check_id(id: &str) -> Result<(), CloudError> {
    let ok = !id.is_empty()
        && id.len() <= 200
        && !id.chars().all(|c| c == '.')
        && id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':'));
    if ok { Ok(()) } else { Err(CloudError::BadId(id.chars().take(80).collect())) }
}

/// One page of a conversation. `before` is the previous page's `next_token`.
pub async fn messages(
    _base: &Path,
    account_id: &str,
    session_id: &str,
    before: Option<String>,
    limit: usize,
) -> Result<CloudMessagePage, CloudError> {
    check_id(session_id)?;
    let mut slot = acquire(account_id).await?;
    let cached = slot.as_mut().expect("acquire inserts");
    let client = Client::builder().timeout(Duration::from_secs(45)).build().map_err(|e| CloudError::Api(e.to_string()))?;
    let mut query = json!({ "_method": "GET", "limit": limit.clamp(1, 100).to_string() });
    if let Some(before) = before.filter(|s| !s.is_empty()) {
        query["before"] = Value::String(before);
    }
    let path = format!("store/sessions/{session_id}/messages");
    let body = cached
        .call(|token, tenant| {
            let (client, path, query) = (&client, path.clone(), query.clone());
            async move { invoke(client, &token, &tenant, &path, query, json!({})).await }
        })
        .await?;
    Ok(CloudMessagePage {
        messages: body
            .get("messages")
            .and_then(Value::as_array)
            .map(|items| items.iter().map(|m| message_of(m, session_id)).collect())
            .unwrap_or_default(),
        next_token: body.get("next_token").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string),
        has_more: body.get("has_more").and_then(Value::as_bool).unwrap_or(false),
    })
}

/// Delete cloud sessions. Each session gets its own result. A reply without
/// a verdict is checked against the session list afterwards; nothing is
/// reported deleted that is still there.
pub async fn delete(_base: &Path, account_id: &str, ids: &[String]) -> Result<Vec<CloudDelete>, CloudError> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    for id in ids {
        check_id(id)?;
    }
    let mut slot = acquire(account_id).await?;
    let cached = slot.as_mut().expect("acquire inserts");
    let client = Client::builder().timeout(Duration::from_secs(45)).build().map_err(|e| CloudError::Api(e.to_string()))?;
    let mut out = Vec::new();
    let mut unconfirmed = Vec::new();
    for session_id in ids {
        let path = format!("api/sessions/{session_id}");
        let reply = cached
            .call(|token, tenant| {
                let (client, path) = (&client, path.clone());
                async move { invoke(client, &token, &tenant, &path, json!({ "_method": "DELETE" }), json!({})).await }
            })
            .await;
        match reply {
            Ok(body) => match body.get("success").and_then(Value::as_bool) {
                Some(true) => out.push(CloudDelete::done(session_id)),
                Some(false) => {
                    let detail = body.get("error").and_then(Value::as_str).unwrap_or_default();
                    out.push(CloudDelete::failed(
                        session_id,
                        AppError::new("sessions.delete_refused", format!("云端没有删除这个会话：{detail}")).with("detail", detail),
                    ));
                }
                None => {
                    unconfirmed.push(out.len());
                    out.push(CloudDelete::done(session_id));
                }
            },
            Err(e) => out.push(CloudDelete::failed(session_id, AppError::from(e))),
        }
    }
    if !unconfirmed.is_empty() {
        let listed = cached
            .call(|token, tenant| {
                let client = &client;
                async move { list_all(client, &token, &tenant).await }
            })
            .await;
        match listed {
            Ok(list) => {
                let remaining: HashSet<&str> = list.iter().map(|s| s.id.as_str()).collect();
                for i in unconfirmed {
                    if remaining.contains(out[i].session_id.as_str()) {
                        let id = out[i].session_id.clone();
                        out[i] = CloudDelete::failed(&id, AppError::new("sessions.delete_not_done", "删除请求已发送，但会话仍在云端列表里"));
                    }
                }
            }
            Err(e) => {
                let detail = AppError::from(e).message;
                for i in unconfirmed {
                    let id = out[i].session_id.clone();
                    out[i] = CloudDelete::failed(
                        &id,
                        AppError::new("sessions.delete_unconfirmed", format!("删除后没能确认结果，请刷新列表：{detail}"))
                            .with("detail", detail.clone()),
                    );
                }
            }
        }
    }
    Ok(out)
}
