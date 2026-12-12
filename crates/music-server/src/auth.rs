//! WerrOzan Membership, Admin Approval, Per-User API Keys & Public Demo Endpoints.
//!
//! Security model:
//! - Public registration (`POST /v1/auth/register`) creates a `pending` row with
//!   `key_hash = NULL` and notifies `WERROZAN_ADMIN_EMAIL` (`pcworm@pcworm.net`).
//! - NO API key is ever created unless an admin explicitly approves via either
//!   the single-use signed review link (`/v1/auth/decide` GET->POST) or the
//!   Master-Key-authenticated Admin API (`/v1/admin/users/{id}/approve`).
//! - Raw user keys (`woz_...`, 244-bit CSPRNG UUIDv4) are emailed once on approval
//!   and persisted strictly as SHA-256 hashes + 12-char prefixes.

use std::{
    collections::HashMap,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
};

use anyhow::{Context, Result};
use axum::{
    extract::{ConnectInfo, Extension, Form, Path as AxumPath, Query, Request, State},
    http::{header, HeaderMap, StatusCode},
    response::{Html, IntoResponse, Response},
    Json,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tower::ServiceExt;
use tower_http::services::ServeFile;
use uuid::Uuid;

use crate::{api_error, mailer, remote::AuthPrincipal, studio_data_root, ApiError, AppState};

const APPROVAL_TTL_SECS: i64 = 72 * 3600;
const RESEND_COOLDOWN_SECS: i64 = 300;
const IP_WINDOW_SECS: i64 = 900;
const IP_MAX_ATTEMPTS: usize = 6;

const DEFAULT_DEMO_SONG_ID: &str = "01a1e4ec-a26c-7400-8db4-2867250ef268";
const DEFAULT_DEMO_FILENAME: &str = "mavi-gecelerde-werrozan.flac";

#[derive(Debug, Clone, Serialize)]
pub struct UserRecord {
    pub id: String,
    pub email: String,
    pub name: String,
    pub note: String,
    pub status: String,
    pub key_prefix: Option<String>,
    pub approved_by: Option<String>,
    pub decision_note: Option<String>,
    pub created_at: i64,
    pub decided_at: Option<i64>,
    pub last_used_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct OutboxRecord {
    pub id: i64,
    pub to_email: String,
    pub subject: String,
    pub text_body: String,
    pub kind: String,
    pub transport: String,
    pub delivered: bool,
    pub error_message: Option<String>,
    pub created_at: i64,
}

#[derive(Debug, Clone)]
pub struct AuthenticatedMember {
    pub id: String,
    pub email: String,
    pub name: String,
    pub key_prefix: String,
}

#[derive(Clone)]
pub struct AuthStore {
    conn: Arc<Mutex<Connection>>,
    rate_limits: Arc<Mutex<HashMap<String, Vec<i64>>>>,
}

static GLOBAL_AUTH: OnceLock<AuthStore> = OnceLock::new();

pub fn init_global(data_root: &Path) -> Result<()> {
    let store = AuthStore::open(&data_root.join("membership.sqlite"))?;
    let _ = GLOBAL_AUTH.set(store);
    Ok(())
}

pub fn global() -> Option<&'static AuthStore> {
    GLOBAL_AUTH.get()
}

pub fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub fn sha256_hex(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub fn normalize_and_validate_email(raw: &str) -> Result<String, String> {
    let email = raw.trim().to_ascii_lowercase();
    if email.len() < 5 || email.len() > 160 {
        return Err("Geçerli bir e-posta adresi girin (5–160 karakter).".into());
    }
    if email.bytes().any(|b| b <= 32 || b == 127 || matches!(b, b'<' | b'>' | b',' | b';' | b'"' | b'\\')) {
        return Err("E-posta adresi geçersiz karakterler içeriyor.".into());
    }
    let Some((local, domain)) = email.split_once('@') else {
        return Err("E-posta adresinde '@' bulunmalıdır.".into());
    };
    if local.is_empty() || domain.contains('@') || !domain.contains('.') {
        return Err("Geçerli bir e-posta alan adı girin.".into());
    }
    if local.starts_with('.') || local.ends_with('.') || local.contains("..") {
        return Err("E-posta yerel adı geçersiz.".into());
    }
    if domain.starts_with('.') || domain.ends_with('.') || domain.contains("..") {
        return Err("E-posta alan adı geçersiz.".into());
    }
    let labels: Vec<&str> = domain.split('.').collect();
    if labels.last().is_none_or(|tld| tld.len() < 2 || !tld.bytes().all(|b| b.is_ascii_alphabetic())) {
        return Err("E-posta üst alan adı geçersiz.".into());
    }
    for label in labels {
        if label.is_empty()
            || label.starts_with('-')
            || label.ends_with('-')
            || !label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err("E-posta alan adı biçimi geçersiz.".into());
        }
    }
    Ok(email)
}

fn sanitize_text_field(raw: &str, max_chars: usize) -> String {
    raw.chars()
        .filter(|c| !c.is_control() || *c == ' ')
        .collect::<String>()
        .trim()
        .chars()
        .take(max_chars)
        .collect()
}

pub fn client_ip_label(peer: &std::net::SocketAddr, headers: &HeaderMap) -> String {
    if let Some(cf) = headers.get("cf-connecting-ip").and_then(|v| v.to_str().ok()) {
        let trimmed = cf.trim();
        if !trimmed.is_empty() {
            return trimmed.chars().take(64).collect();
        }
    }
    if let Some(xff) = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok()) {
        if let Some(first) = xff.split(',').next().map(str::trim).filter(|s| !s.is_empty()) {
            return first.chars().take(64).collect();
        }
    }
    peer.ip().to_string()
}

impl AuthStore {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).with_context(|| format!("create auth db parent {}", parent.display()))?;
        }
        let conn = Connection::open(path).with_context(|| format!("open membership db {}", path.display()))?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA busy_timeout=5000;
             PRAGMA foreign_keys=ON;
             CREATE TABLE IF NOT EXISTS users (
               id TEXT PRIMARY KEY,
               email TEXT NOT NULL UNIQUE,
               name TEXT NOT NULL DEFAULT '',
               note TEXT NOT NULL DEFAULT '',
               status TEXT NOT NULL CHECK(status IN ('pending','approved','rejected','revoked')),
               request_token TEXT NOT NULL UNIQUE,
               key_hash TEXT UNIQUE,
               key_prefix TEXT,
               approved_by TEXT,
               decision_note TEXT,
               request_ip TEXT,
               created_at INTEGER NOT NULL,
               decided_at INTEGER,
               last_used_at INTEGER
             );
             CREATE TABLE IF NOT EXISTS approval_tokens (
               token_hash TEXT PRIMARY KEY,
               user_id TEXT NOT NULL,
               created_at INTEGER NOT NULL,
               expires_at INTEGER NOT NULL,
               used_at INTEGER,
               action_taken TEXT
             );
             CREATE TABLE IF NOT EXISTS mail_outbox (
               id INTEGER PRIMARY KEY AUTOINCREMENT,
               to_email TEXT NOT NULL,
               subject TEXT NOT NULL,
               text_body TEXT NOT NULL,
               kind TEXT NOT NULL,
               transport TEXT NOT NULL,
               delivered INTEGER NOT NULL DEFAULT 0,
               error_message TEXT,
               created_at INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS user_songs (
               id TEXT PRIMARY KEY,
               owner_id TEXT NOT NULL,
               owner_email TEXT,
               title TEXT NOT NULL,
               style TEXT NOT NULL,
               lyrics TEXT NOT NULL DEFAULT '',
               prompt_description TEXT NOT NULL DEFAULT '',
               locale TEXT NOT NULL DEFAULT 'tr',
               cot TEXT NOT NULL DEFAULT 'full',
               steps INTEGER NOT NULL DEFAULT 16,
               duration_seconds REAL NOT NULL,
               format TEXT NOT NULL DEFAULT 'flac',
               library_song_id TEXT NOT NULL DEFAULT '',
               file_path TEXT NOT NULL,
               share_token TEXT NOT NULL UNIQUE,
               cover_path TEXT,
               cover_token TEXT,
               created_at INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_user_songs_owner ON user_songs(owner_id, created_at);
             CREATE TABLE IF NOT EXISTS user_koma_variants (
               id TEXT PRIMARY KEY,
               song_id TEXT NOT NULL REFERENCES user_songs(id) ON DELETE CASCADE,
               owner_id TEXT NOT NULL,
               makam_id TEXT NOT NULL,
               makam_name TEXT NOT NULL,
               strength REAL NOT NULL,
               file_path TEXT NOT NULL,
               share_token TEXT NOT NULL UNIQUE,
               peaks_shifted INTEGER NOT NULL DEFAULT 0,
               mean_cent_correction REAL NOT NULL DEFAULT 0.0,
               created_at INTEGER NOT NULL,
               UNIQUE(song_id, makam_id)
             );
             CREATE TABLE IF NOT EXISTS song_likes (
               song_id TEXT NOT NULL REFERENCES user_songs(id) ON DELETE CASCADE,
               voter_key TEXT NOT NULL,
               created_at INTEGER NOT NULL,
               PRIMARY KEY(song_id, voter_key)
             );
             CREATE INDEX IF NOT EXISTS idx_song_likes_song ON song_likes(song_id);
             CREATE TABLE IF NOT EXISTS key_reset_tokens (
               token_hash TEXT PRIMARY KEY,
               user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
               created_at INTEGER NOT NULL,
               expires_at INTEGER NOT NULL,
               used_at INTEGER
             );
             CREATE TABLE IF NOT EXISTS partners (
               id TEXT PRIMARY KEY,
               name TEXT NOT NULL,
               key_hash TEXT NOT NULL UNIQUE,
               key_prefix TEXT NOT NULL,
               webhook_url TEXT,
               webhook_secret TEXT NOT NULL,
               revenue_share_pct REAL NOT NULL DEFAULT 0.0,
               active INTEGER NOT NULL DEFAULT 1,
               created_at INTEGER NOT NULL,
               last_used_at INTEGER
             );
             CREATE TABLE IF NOT EXISTS partner_usage_ledger (
               id INTEGER PRIMARY KEY AUTOINCREMENT,
               partner_id TEXT NOT NULL,
               external_user_id TEXT,
               job_id TEXT,
               event_type TEXT NOT NULL,
               duration_seconds REAL NOT NULL DEFAULT 0.0,
               steps INTEGER NOT NULL DEFAULT 0,
               makam TEXT,
               status TEXT NOT NULL DEFAULT 'queued',
               created_at INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS user_playlists (
               id TEXT PRIMARY KEY,
               owner_id TEXT NOT NULL UNIQUE,
               name TEXT NOT NULL DEFAULT 'Listem',
               created_at INTEGER NOT NULL,
               updated_at INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS user_playlist_items (
               playlist_id TEXT NOT NULL REFERENCES user_playlists(id) ON DELETE CASCADE,
               song_id TEXT NOT NULL REFERENCES user_songs(id) ON DELETE CASCADE,
               position INTEGER NOT NULL,
               added_at INTEGER NOT NULL,
               PRIMARY KEY(playlist_id, song_id)
             );
             CREATE INDEX IF NOT EXISTS idx_user_playlist_items_pos ON user_playlist_items(playlist_id, position, added_at);
             CREATE INDEX IF NOT EXISTS idx_partner_usage_pid ON partner_usage_ledger(partner_id, created_at);",
        )?;
        let _ = conn.execute("ALTER TABLE user_songs ADD COLUMN cover_path TEXT", []);
        let _ = conn.execute("ALTER TABLE user_songs ADD COLUMN cover_token TEXT", []);
        let _ = conn.execute("ALTER TABLE user_songs ADD COLUMN likes_count INTEGER NOT NULL DEFAULT 0", []);
        let _ = conn.execute("ALTER TABLE users ADD COLUMN email_notifications_enabled INTEGER NOT NULL DEFAULT 1", []);
        let _ = conn.execute(
            "CREATE UNIQUE INDEX IF NOT EXISTS idx_user_songs_cover_token ON user_songs(cover_token) WHERE cover_token IS NOT NULL",
            [],
        );
        let _ = conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_user_songs_public_sort ON user_songs(likes_count DESC, created_at DESC)",
            [],
        );
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            rate_limits: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    fn check_rate_limit(&self, ip_key: &str, now: i64) -> Result<(), String> {
        let mut map = self.rate_limits.lock().unwrap_or_else(|p| p.into_inner());
        if map.len() > 2048 {
            map.retain(|_, ts| ts.iter().any(|t| now - *t <= IP_WINDOW_SECS));
        }
        let entries = map.entry(ip_key.to_string()).or_default();
        entries.retain(|t| now - *t <= IP_WINDOW_SECS);
        if entries.len() >= IP_MAX_ATTEMPTS {
            return Err("Çok fazla başvuru denemesi; lütfen 15 dakika sonra tekrar deneyin.".into());
        }
        entries.push(now);
        Ok(())
    }

    pub fn verify_active_key(&self, raw_key: &str) -> Option<AuthenticatedMember> {
        let trimmed = raw_key.trim();
        if !trimmed.starts_with("woz_") || trimmed.len() < 32 {
            return None;
        }
        let hash = sha256_hex(trimmed);
        let now = now_unix();
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let row: Option<(String, String, String, String)> = conn
            .query_row(
                "SELECT id, email, name, COALESCE(key_prefix, 'woz_***') FROM users WHERE key_hash = ?1 AND status = 'approved'",
                params![hash],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()
            .ok()
            .flatten();
        if let Some((id, email, name, key_prefix)) = row {
            let _ = conn.execute("UPDATE users SET last_used_at = ?1 WHERE id = ?2", params![now, id]);
            Some(AuthenticatedMember {
                id,
                email,
                name,
                key_prefix,
            })
        } else {
            None
        }
    }

    pub fn register_applicant(
        &self,
        email: &str,
        name: &str,
        note: &str,
        ip: &str,
    ) -> Result<RegisterOutcome, (StatusCode, String)> {
        let now = now_unix();
        self.check_rate_limit(ip, now)
            .map_err(|msg| (StatusCode::TOO_MANY_REQUESTS, msg))?;

        let mut conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let existing: Option<(String, String, String, i64)> = conn
            .query_row(
                "SELECT id, status, request_token, created_at FROM users WHERE email = ?1",
                params![email],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

        if let Some((user_id, status, req_token, created_at)) = existing {
            match status.as_str() {
                "approved" => {
                    return Err((
                        StatusCode::CONFLICT,
                        "Bu e-posta zaten onaylı üyedir (her e-posta ile tek üyelik açılır). API anahtarınızı kaybettiyseniz '🔑 Anahtarımı Unuttum' sekmesinden yeni anahtar isteyebilirsiniz.".into(),
                    ));
                }
                "rejected" | "revoked" => {
                    return Err((
                        StatusCode::FORBIDDEN,
                        "Bu e-posta adresi için üyelik başvurusu onaylanmamış veya iptal edilmiştir.".into(),
                    ));
                }
                _ => {
                    let last_tok_at: Option<i64> = conn
                        .query_row(
                            "SELECT MAX(created_at) FROM approval_tokens WHERE user_id = ?1",
                            params![user_id],
                            |r| r.get(0),
                        )
                        .optional()
                        .ok()
                        .flatten()
                        .flatten();
                    let recent = last_tok_at.unwrap_or(created_at);
                    if now - recent < RESEND_COOLDOWN_SECS {
                        return Ok(RegisterOutcome {
                            request_token: req_token,
                            approval_token: None,
                        });
                    }
                    let tx = conn.transaction().map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
                    tx.execute(
                        "UPDATE users SET name = CASE WHEN ?1 <> '' THEN ?1 ELSE name END, note = CASE WHEN ?2 <> '' THEN ?2 ELSE note END, request_ip = ?3 WHERE id = ?4",
                        params![name, note, ip, user_id],
                    )
                    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
                    let approval_token = format!("apr_{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
                    let tok_hash = sha256_hex(&approval_token);
                    tx.execute(
                        "INSERT INTO approval_tokens (token_hash, user_id, created_at, expires_at) VALUES (?1, ?2, ?3, ?4)",
                        params![tok_hash, user_id, now, now + APPROVAL_TTL_SECS],
                    )
                    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
                    tx.commit().map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
                    return Ok(RegisterOutcome {
                        request_token: req_token,
                        approval_token: Some(approval_token),
                    });
                }
            }
        }

        let user_id = Uuid::new_v4().to_string();
        let request_token = format!("req_{}", Uuid::new_v4().simple());
        let approval_token = format!("apr_{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let tok_hash = sha256_hex(&approval_token);

        let tx = conn.transaction().map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        tx.execute(
            "INSERT INTO users (id, email, name, note, status, request_token, key_hash, key_prefix, request_ip, created_at)
             VALUES (?1, ?2, ?3, ?4, 'pending', ?5, NULL, NULL, ?6, ?7)",
            params![user_id, email, name, note, request_token, ip, now],
        )
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        tx.execute(
            "INSERT INTO approval_tokens (token_hash, user_id, created_at, expires_at) VALUES (?1, ?2, ?3, ?4)",
            params![tok_hash, user_id, now, now + APPROVAL_TTL_SECS],
        )
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        tx.commit().map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

        Ok(RegisterOutcome {
            request_token,
            approval_token: Some(approval_token),
        })
    }

    pub fn status_by_request_token(&self, request_token: &str) -> Result<Option<UserRecord>> {
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let rec = conn
            .query_row(
                "SELECT id, email, name, note, status, key_prefix, approved_by, decision_note, created_at, decided_at, last_used_at
                 FROM users WHERE request_token = ?1",
                params![request_token.trim()],
                row_to_user_record,
            )
            .optional()?;
        Ok(rec)
    }

    pub fn lookup_approval_token(&self, raw_token: &str) -> Result<Option<TokenPreview>> {
        let tok_hash = sha256_hex(raw_token.trim());
        let now = now_unix();
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let row: Option<(String, i64, Option<i64>, UserRecord)> = conn
            .query_row(
                "SELECT t.user_id, t.expires_at, t.used_at,
                        u.id, u.email, u.name, u.note, u.status, u.key_prefix, u.approved_by, u.decision_note, u.created_at, u.decided_at, u.last_used_at
                 FROM approval_tokens t
                 JOIN users u ON u.id = t.user_id
                 WHERE t.token_hash = ?1",
                params![tok_hash],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        UserRecord {
                            id: r.get(3)?,
                            email: r.get(4)?,
                            name: r.get(5)?,
                            note: r.get(6)?,
                            status: r.get(7)?,
                            key_prefix: r.get(8)?,
                            approved_by: r.get(9)?,
                            decision_note: r.get(10)?,
                            created_at: r.get(11)?,
                            decided_at: r.get(12)?,
                            last_used_at: r.get(13)?,
                        },
                    ))
                },
            )
            .optional()?;
        Ok(row.map(|(_, expires_at, used_at, user)| TokenPreview {
            expired: now > expires_at,
            used: used_at.is_some(),
            user,
        }))
    }

    pub fn decide_by_token(
        &self,
        raw_token: &str,
        approve: bool,
        decision_note: &str,
    ) -> Result<DecisionResult, (StatusCode, String)> {
        let tok_hash = sha256_hex(raw_token.trim());
        let now = now_unix();
        let mut conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let tx = conn.transaction().map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

        let tok_row: Option<(String, i64, Option<i64>)> = tx
            .query_row(
                "SELECT user_id, expires_at, used_at FROM approval_tokens WHERE token_hash = ?1",
                params![tok_hash],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

        let Some((user_id, expires_at, used_at)) = tok_row else {
            return Err((StatusCode::NOT_FOUND, "Onay bağlantısı geçersiz veya bulunamadı.".into()));
        };
        if used_at.is_some() {
            return Err((StatusCode::CONFLICT, "Bu onay bağlantısı daha önce kullanılmış.".into()));
        }
        if now > expires_at {
            return Err((StatusCode::GONE, "Bu onay bağlantısının süresi dolmuş (72 saat).".into()));
        }

        let res = apply_decision_tx(
            &tx,
            &user_id,
            approve,
            "email_link",
            decision_note,
            now,
        )?;
        tx.commit().map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        Ok(res)
    }

    pub fn decide_by_user_id(
        &self,
        user_id: &str,
        approve: bool,
        actor: &str,
        decision_note: &str,
    ) -> Result<DecisionResult, (StatusCode, String)> {
        let now = now_unix();
        let mut conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let tx = conn.transaction().map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let res = apply_decision_tx(&tx, user_id, approve, actor, decision_note, now)?;
        tx.commit().map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        Ok(res)
    }

    pub fn revoke_user(&self, user_id: &str, actor: &str) -> Result<UserRecord, (StatusCode, String)> {
        let now = now_unix();
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let changed = conn
            .execute(
                "UPDATE users SET status = 'revoked', key_hash = NULL, decided_at = ?1, approved_by = ?2 WHERE id = ?3",
                params![now, actor, user_id],
            )
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        if changed == 0 {
            return Err((StatusCode::NOT_FOUND, "Kullanıcı bulunamadı.".into()));
        }
        let rec = conn
            .query_row(
                "SELECT id, email, name, note, status, key_prefix, approved_by, decision_note, created_at, decided_at, last_used_at
                 FROM users WHERE id = ?1",
                params![user_id],
                row_to_user_record,
            )
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        Ok(rec)
    }

    pub fn email_notifications_enabled_for_user(&self, user_id: &str) -> bool {
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        conn.query_row(
            "SELECT COALESCE(email_notifications_enabled, 1) FROM users WHERE id = ?1 LIMIT 1",
            params![user_id],
            |r| r.get::<_, i64>(0),
        )
        .ok()
        .map(|v| v != 0)
        .unwrap_or(true)
    }

    pub fn email_notifications_enabled_for_email(&self, email: &str) -> bool {
        let norm = email.trim().to_lowercase();
        if norm.is_empty() {
            return true;
        }
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        conn.query_row(
            "SELECT COALESCE(email_notifications_enabled, 1) FROM users WHERE lower(email) = ?1 LIMIT 1",
            params![norm],
            |r| r.get::<_, i64>(0),
        )
        .ok()
        .map(|v| v != 0)
        .unwrap_or(true)
    }

    pub fn set_email_notifications(&self, user_id: &str, enabled: bool) -> Result<bool, (StatusCode, String)> {
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let val = if enabled { 1i64 } else { 0i64 };
        let changed = conn
            .execute(
                "UPDATE users SET email_notifications_enabled = ?1 WHERE id = ?2",
                params![val, user_id],
            )
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        if changed == 0 {
            return Err((StatusCode::NOT_FOUND, "Kullanıcı bulunamadı.".into()));
        }
        Ok(enabled)
    }

    pub fn rotate_approved_member_key(&self, user_id: &str) -> Result<(UserRecord, String), (StatusCode, String)> {
        let now = now_unix();
        let raw_key = format!("woz_{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let key_hash = sha256_hex(&raw_key);
        let key_prefix: String = raw_key.chars().take(12).collect();
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let changed = conn
            .execute(
                "UPDATE users SET key_hash = ?1, key_prefix = ?2, last_used_at = ?3 WHERE id = ?4 AND status = 'approved'",
                params![key_hash, key_prefix, now, user_id],
            )
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        if changed == 0 {
            return Err((StatusCode::FORBIDDEN, "Yalnızca onaylı üyeler API anahtarını yenileyebilir.".into()));
        }
        let rec = conn
            .query_row(
                "SELECT id, email, name, note, status, key_prefix, approved_by, decision_note, created_at, decided_at, last_used_at
                 FROM users WHERE id = ?1",
                params![user_id],
                row_to_user_record,
            )
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        Ok((rec, raw_key))
    }

    pub fn create_key_reset_token(&self, email: &str) -> Result<Option<(UserRecord, String)>, (StatusCode, String)> {
        let now = now_unix();
        let norm = email.trim().to_lowercase();
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let user: Option<UserRecord> = conn
            .query_row(
                "SELECT id, email, name, note, status, key_prefix, approved_by, decision_note, created_at, decided_at, last_used_at
                 FROM users WHERE lower(email) = ?1 LIMIT 1",
                params![norm],
                row_to_user_record,
            )
            .optional()
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let Some(user) = user else {
            return Ok(None);
        };
        if user.status != "approved" {
            return Ok(None);
        }
        let last_at: Option<i64> = conn
            .query_row(
                "SELECT MAX(created_at) FROM key_reset_tokens WHERE user_id = ?1",
                params![user.id],
                |r| r.get(0),
            )
            .optional()
            .ok()
            .flatten()
            .flatten();
        if let Some(prev) = last_at {
            if now - prev < 10 * 60 {
                return Err((
                    StatusCode::TOO_MANY_REQUESTS,
                    "Bu e-posta için yakın zamanda anahtar yenileme bağlantısı gönderildi. Lütfen gelen kutunuzu kontrol edin veya 10 dakika sonra tekrar deneyin.".into(),
                ));
            }
        }
        let raw_token = format!("rst_{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let tok_hash = sha256_hex(&raw_token);
        conn.execute(
            "INSERT INTO key_reset_tokens (token_hash, user_id, created_at, expires_at) VALUES (?1, ?2, ?3, ?4)",
            params![tok_hash, user.id, now, now + 30 * 60],
        )
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        Ok(Some((user, raw_token)))
    }

    pub fn lookup_key_reset_token(&self, raw_token: &str) -> Result<Option<(UserRecord, bool, bool)>, (StatusCode, String)> {
        let now = now_unix();
        let tok_hash = sha256_hex(raw_token.trim());
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let row: Option<(i64, Option<i64>, UserRecord)> = conn
            .query_row(
                "SELECT t.expires_at, t.used_at,
                        u.id, u.email, u.name, u.note, u.status, u.key_prefix, u.approved_by, u.decision_note, u.created_at, u.decided_at, u.last_used_at
                 FROM key_reset_tokens t JOIN users u ON u.id = t.user_id
                 WHERE t.token_hash = ?1",
                params![tok_hash],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        UserRecord {
                            id: r.get(2)?,
                            email: r.get(3)?,
                            name: r.get(4)?,
                            note: r.get(5)?,
                            status: r.get(6)?,
                            key_prefix: r.get(7)?,
                            approved_by: r.get(8)?,
                            decision_note: r.get(9)?,
                            created_at: r.get(10)?,
                            decided_at: r.get(11)?,
                            last_used_at: r.get(12)?,
                        },
                    ))
                },
            )
            .optional()
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        Ok(row.map(|(exp, used, u)| (u, now > exp, used.is_some())))
    }

    pub fn consume_key_reset_token(&self, raw_token: &str) -> Result<(UserRecord, String), (StatusCode, String)> {
        let now = now_unix();
        let tok_hash = sha256_hex(raw_token.trim());
        let mut conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let tx = conn.transaction().map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let row: Option<(String, i64, Option<i64>)> = tx
            .query_row(
                "SELECT user_id, expires_at, used_at FROM key_reset_tokens WHERE token_hash = ?1",
                params![tok_hash],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let Some((user_id, expires_at, used_at)) = row else {
            return Err((StatusCode::NOT_FOUND, "Anahtar yenileme bağlantısı geçersiz.".into()));
        };
        if used_at.is_some() {
            return Err((StatusCode::CONFLICT, "Bu bağlantı daha önce kullanılmış.".into()));
        }
        if now > expires_at {
            return Err((StatusCode::GONE, "Bu bağlantının süresi dolmuş (30 dakika).".into()));
        }
        let raw_key = format!("woz_{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let key_hash = sha256_hex(&raw_key);
        let key_prefix: String = raw_key.chars().take(12).collect();
        let changed = tx
            .execute(
                "UPDATE users SET key_hash = ?1, key_prefix = ?2 WHERE id = ?3 AND status = 'approved'",
                params![key_hash, key_prefix, user_id],
            )
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        if changed == 0 {
            return Err((StatusCode::FORBIDDEN, "Üyelik durumu onaylı değil.".into()));
        }
        tx.execute(
            "UPDATE key_reset_tokens SET used_at = ?1 WHERE token_hash = ?2",
            params![now, tok_hash],
        )
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let rec = tx
            .query_row(
                "SELECT id, email, name, note, status, key_prefix, approved_by, decision_note, created_at, decided_at, last_used_at
                 FROM users WHERE id = ?1",
                params![user_id],
                row_to_user_record,
            )
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        tx.commit().map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        Ok((rec, raw_key))
    }

    pub fn list_users(&self) -> Result<Vec<UserRecord>> {
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let mut stmt = conn.prepare(
            "SELECT id, email, name, note, status, key_prefix, approved_by, decision_note, created_at, decided_at, last_used_at
             FROM users ORDER BY created_at DESC LIMIT 200",
        )?;
        let rows = stmt.query_map([], row_to_user_record)?;
        let mut out = Vec::new();
        for item in rows {
            out.push(item?);
        }
        Ok(out)
    }

    pub fn record_outbox(&self, to_email: &str, subject: &str, text_body: &str, kind: &str, delivery: &mailer::MailDeliveryResult) {
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let redacted = mailer::redact_woz_keys(text_body);
        let to_with_bcc = if delivery.bcc_delivered.is_empty() {
            to_email.to_string()
        } else {
            format!("{to_email} (BCC: {})", delivery.bcc_delivered.join(", "))
        };
        let _ = conn.execute(
            "INSERT INTO mail_outbox (to_email, subject, text_body, kind, transport, delivered, error_message, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                to_with_bcc,
                subject,
                redacted,
                kind,
                delivery.transport,
                if delivery.delivered { 1 } else { 0 },
                delivery.error,
                now_unix(),
            ],
        );
    }

    pub fn list_outbox(&self) -> Result<Vec<OutboxRecord>> {
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        let mut stmt = conn.prepare(
            "SELECT id, to_email, subject, text_body, kind, transport, delivered, error_message, created_at
             FROM mail_outbox ORDER BY id DESC LIMIT 50",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(OutboxRecord {
                id: r.get(0)?,
                to_email: r.get(1)?,
                subject: r.get(2)?,
                text_body: r.get(3)?,
                kind: r.get(4)?,
                transport: r.get(5)?,
                delivered: r.get::<_, i64>(6)? != 0,
                error_message: r.get(7)?,
                created_at: r.get(8)?,
            })
        })?;
        let mut out = Vec::new();
        for item in rows {
            out.push(item?);
        }
        Ok(out)
    }
}

fn row_to_user_record(r: &rusqlite::Row<'_>) -> rusqlite::Result<UserRecord> {
    Ok(UserRecord {
        id: r.get(0)?,
        email: r.get(1)?,
        name: r.get(2)?,
        note: r.get(3)?,
        status: r.get(4)?,
        key_prefix: r.get(5)?,
        approved_by: r.get(6)?,
        decision_note: r.get(7)?,
        created_at: r.get(8)?,
        decided_at: r.get(9)?,
        last_used_at: r.get(10)?,
    })
}

fn apply_decision_tx(
    tx: &rusqlite::Transaction<'_>,
    user_id: &str,
    approve: bool,
    actor: &str,
    decision_note: &str,
    now: i64,
) -> Result<DecisionResult, (StatusCode, String)> {
    let existing: Option<UserRecord> = tx
        .query_row(
            "SELECT id, email, name, note, status, key_prefix, approved_by, decision_note, created_at, decided_at, last_used_at
             FROM users WHERE id = ?1",
            params![user_id],
            row_to_user_record,
        )
        .optional()
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let Some(user) = existing else {
        return Err((StatusCode::NOT_FOUND, "Kullanıcı kaydı bulunamadı.".into()));
    };
    if user.status == "approved" {
        return Err((StatusCode::CONFLICT, "Bu kullanıcı zaten onaylanmış.".into()));
    }
    if user.status == "rejected" && !approve {
        return Err((StatusCode::CONFLICT, "Bu kullanıcı zaten reddedilmiş.".into()));
    }

    let note_clean = sanitize_text_field(decision_note, 240);
    let action_label = if approve { "approved" } else { "rejected" };

    let issued_raw_key = if approve {
        let raw_key = format!("woz_{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let key_hash = sha256_hex(&raw_key);
        let key_prefix: String = raw_key.chars().take(12).collect();
        tx.execute(
            "UPDATE users SET status = 'approved', key_hash = ?1, key_prefix = ?2, approved_by = ?3, decision_note = ?4, decided_at = ?5 WHERE id = ?6",
            params![key_hash, key_prefix, actor, note_clean, now, user_id],
        )
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        Some(raw_key)
    } else {
        tx.execute(
            "UPDATE users SET status = 'rejected', key_hash = NULL, key_prefix = NULL, approved_by = ?1, decision_note = ?2, decided_at = ?3 WHERE id = ?4",
            params![actor, note_clean, now, user_id],
        )
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        None
    };

    tx.execute(
        "UPDATE approval_tokens SET used_at = COALESCE(used_at, ?1), action_taken = COALESCE(action_taken, ?2) WHERE user_id = ?3",
        params![now, action_label, user_id],
    )
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let updated: UserRecord = tx
        .query_row(
            "SELECT id, email, name, note, status, key_prefix, approved_by, decision_note, created_at, decided_at, last_used_at
             FROM users WHERE id = ?1",
            params![user_id],
            row_to_user_record,
        )
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    Ok(DecisionResult {
        user: updated,
        issued_raw_key,
    })
}

pub struct RegisterOutcome {
    pub request_token: String,
    pub approval_token: Option<String>,
}

pub struct TokenPreview {
    pub expired: bool,
    pub used: bool,
    pub user: UserRecord,
}

pub struct DecisionResult {
    pub user: UserRecord,
    pub issued_raw_key: Option<String>,
}

fn require_store() -> Result<&'static AuthStore, (StatusCode, Json<ApiError>)> {
    global().ok_or_else(|| api_error(StatusCode::SERVICE_UNAVAILABLE, "Membership store is not initialized".into()))
}

// ---------- Email Builders ----------

async fn dispatch_applicant_received_email(
    store: &AuthStore,
    email: &str,
    name: &str,
    request_token: &str,
) -> mailer::MailDeliveryResult {
    let web_url = mailer::public_web_url();
    let bcc_to = mailer::bcc_email();
    let display_name = if name.is_empty() { email } else { name };

    let subject = "WerrOzan Üyelik Başvurunuz Alındı";
    let text = format!(
        "Merhaba {display_name},\n\n\
         WerrOzan ({web_url}) üyelik başvurunuz alınmıştır.\n\n\
         Başvurunuz yönetici incelemesindedir. Yönetici onayladığında size özel API erişim anahtarınız (woz_...) otomatik olarak üretilecek ve e-posta ile tarafınıza bildirilecektir.\n\
         Onaylanmadığı sürece herhangi bir API anahtarı oluşturulmaz.\n\n\
         Başvuru Takip Kodunuz: {request_token}\n\
         Stüdyo & İlk Demo Şarkı: {web_url}\n"
    );
    let html = format!(
        "<div style=\"font-family:system-ui,-apple-system,sans-serif;background:#0b1020;color:#e5e7eb;padding:24px;border-radius:12px;max-width:600px\">\
         <h2 style=\"margin:0 0 12px;color:#f59e0b\">WerrOzan Üyelik Başvurunuz Alındı</h2>\
         <p style=\"color:#cbd5e1;margin:0 0 14px\">Merhaba <strong>{}</strong>, WerrOzan Hibrit AI Müzik, Güneş Dili ve 53-Koma Stüdyosu üyelik başvurunuz başarıyla alınmıştır.</p>\
         <div style=\"background:#111827;border:1px solid #334155;padding:14px;border-radius:8px;margin:16px 0;color:#f8fafc;font-size:14px\">\
           Başvurunuz yönetici onayına iletilmiştir. <strong>Onaylandığında size özel API erişim anahtarınız üretilerek bu e-posta adresinize gönderilecektir.</strong> Onaylanmadığı sürece anahtar oluşturulmaz.\
         </div>\
         <p style=\"font-size:13px;color:#94a3b8;margin:0 0 16px\">Başvuru Takip Kodunuz: <code>{}</code></p>\
         <a href=\"{}\" style=\"display:inline-block;padding:11px 18px;background:#38bdf8;color:#082f49;font-weight:700;text-decoration:none;border-radius:8px\">WerrOzan Stüdyosu &amp; İlk Demo Şarkıyı Dinle</a>\
         </div>",
        mailer::html_escape(display_name),
        mailer::html_escape(request_token),
        mailer::html_escape(&web_url),
    );

    let delivery = mailer::send_email(&mailer::EmailPayload {
        to: email.to_string(),
        bcc: vec![bcc_to],
        subject: subject.to_string(),
        text: text.clone(),
        html,
    })
    .await;
    store.record_outbox(email, subject, &text, "user_signup_ack", &delivery);
    delivery
}

async fn dispatch_admin_signup_email(
    store: &AuthStore,
    email: &str,
    name: &str,
    note: &str,
    ip: &str,
    approval_token: &str,
) -> mailer::MailDeliveryResult {
    let admin_to = mailer::admin_email();
    let decide_url = format!("{}/v1/auth/decide?token={}", mailer::public_api_url(), approval_token);
    let web_url = mailer::public_web_url();
    let display_name = if name.is_empty() { "-" } else { name };
    let display_note = if note.is_empty() { "-" } else { note };

    let subject = format!("[WerrOzan] Yeni Üyelik Başvurusu: {email}");
    let text = format!(
        "WerrOzan yeni üyelik başvurusu:\n\n\
         E-posta: {email}\n\
         Ad / Sanatçı: {display_name}\n\
         Kullanım Amacı: {display_note}\n\
         İstek IP: {ip}\n\n\
         Onaylamak veya reddetmek için (72 saat geçerli tek kullanımlık bağlantı):\n\
         {decide_url}\n\n\
         Not: Siz onaylamadığınız sürece HİÇBİR API erişim anahtarı üretilmez.\n\
         Yönetim Paneli: {web_url}\n"
    );
    let html = format!(
        "<div style=\"font-family:system-ui,-apple-system,sans-serif;background:#0b1020;color:#e5e7eb;padding:24px;border-radius:12px;max-width:600px\">\
         <h2 style=\"margin:0 0 12px;color:#38bdf8\">WerrOzan Yeni Üyelik Başvurusu</h2>\
         <p style=\"color:#cbd5e1;margin:0 0 16px\">Aşağıdaki hesap e-posta ile WerrOzan Stüdyosu'na başvuruda bulundu. Onaylamanız hâlinde benzersiz bir API anahtarı üretilip kullanıcının e-postasına gönderilecektir.</p>\
         <table style=\"width:100%;border-collapse:collapse;background:#111827;border-radius:8px;margin-bottom:20px\">\
         <tr><td style=\"padding:8px 12px;color:#94a3b8\">E-posta</td><td style=\"padding:8px 12px;color:#fff;font-weight:600\">{}</td></tr>\
         <tr><td style=\"padding:8px 12px;color:#94a3b8\">Ad / Sanatçı</td><td style=\"padding:8px 12px;color:#fff\">{}</td></tr>\
         <tr><td style=\"padding:8px 12px;color:#94a3b8\">Not</td><td style=\"padding:8px 12px;color:#fff\">{}</td></tr>\
         <tr><td style=\"padding:8px 12px;color:#94a3b8\">IP</td><td style=\"padding:8px 12px;color:#94a3b8\">{}</td></tr>\
         </table>\
         <a href=\"{}\" style=\"display:inline-block;padding:12px 20px;background:#10b981;color:#052e16;font-weight:700;text-decoration:none;border-radius:8px\">Başvuruyu İncele &amp; Onayla / Reddet</a>\
         <p style=\"font-size:12px;color:#94a3b8;margin-top:18px\">Bu bağlantıya tıklamak tek başına onay vermez; açılan sayfada Onayla veya Reddet butonunu seçersiniz. Onaylamazsanız API anahtarı oluşturulmaz.</p>\
         </div>",
        mailer::html_escape(email),
        mailer::html_escape(display_name),
        mailer::html_escape(display_note),
        mailer::html_escape(ip),
        mailer::html_escape(&decide_url),
    );

    let delivery = mailer::send_email(&mailer::EmailPayload {
        to: admin_to.clone(),
        bcc: Vec::new(),
        subject: subject.clone(),
        text: text.clone(),
        html,
    })
    .await;
    store.record_outbox(&admin_to, &subject, &text, "admin_signup_notice", &delivery);
    mailer::notify_admin_webhook(email, display_name, &decide_url).await;
    delivery
}

async fn dispatch_user_approved_email(
    store: &AuthStore,
    user: &UserRecord,
    raw_key: &str,
) -> mailer::MailDeliveryResult {
    let web_url = mailer::public_web_url();
    let api_url = mailer::public_api_url();
    let bcc_to = mailer::bcc_email();
    let magic_link = format!("{web_url}/#key={raw_key}");
    let display_name = if user.name.is_empty() { user.email.as_str() } else { user.name.as_str() };

    let subject = "WerrOzan Üyeliğiniz Onaylandı — API Erişim Anahtarınız";
    let text = format!(
        "Merhaba {display_name},\n\n\
         WerrOzan (ozan.werr.io) üyelik başvurunuz yönetici tarafından onaylandı.\n\n\
         Size özel API Erişim Anahtarınız (kimseyle paylaşmayın):\n\
         {raw_key}\n\n\
         Tek tıkla stüdyoya bağlanmak için:\n\
         {magic_link}\n\n\
         API Sunucusu: {api_url}\n\
         Not: Güneş Dili, WERR Z/9Z ve 53-Koma özellikleriyle AI şarkı üretimini kullanabilirsiniz.\n"
    );
    let html = format!(
        "<div style=\"font-family:system-ui,-apple-system,sans-serif;background:#0b1020;color:#e5e7eb;padding:24px;border-radius:12px;max-width:600px\">\
         <h2 style=\"margin:0 0 12px;color:#10b981\">WerrOzan Üyeliğiniz Onaylandı</h2>\
         <p style=\"color:#cbd5e1\">Merhaba <strong>{}</strong>, başvurunuz onaylandı ve size özel API erişim anahtarınız oluşturuldu.</p>\
         <div style=\"background:#111827;border:1px solid #334155;padding:14px;border-radius:8px;margin:16px 0;font-family:monospace;font-size:13px;word-break:break-all;color:#f8fafc\">{}</div>\
         <a href=\"{}\" style=\"display:inline-block;padding:12px 20px;background:#38bdf8;color:#082f49;font-weight:700;text-decoration:none;border-radius:8px\">Stüdyoyu Aç &amp; Otomatik Bağlan</a>\
         <p style=\"font-size:12px;color:#94a3b8;margin-top:18px\">Bu anahtar yalnızca size özeldir ve sunucuda yalnızca özet (SHA-256) biçiminde tutulur. Güvenliğiniz için paylaşmayın.</p>\
         </div>",
        mailer::html_escape(display_name),
        mailer::html_escape(raw_key),
        mailer::html_escape(&magic_link),
    );

    let delivery = mailer::send_email(&mailer::EmailPayload {
        to: user.email.clone(),
        bcc: vec![bcc_to],
        subject: subject.to_string(),
        text: text.clone(),
        html,
    })
    .await;
    store.record_outbox(&user.email, subject, &text, "user_api_key", &delivery);
    delivery
}

// ---------- HTTP Handlers ----------

#[derive(Debug, Deserialize)]
pub struct RegisterRequest {
    pub email: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub recaptcha_token: Option<String>,
}

pub async fn verify_recaptcha_v3(token: Option<&str>, client_ip: &str) -> Result<(), (StatusCode, String)> {
    let secret = std::env::var("WERROZAN_RECAPTCHA_SECRET")
        .or_else(|_| std::env::var("RECAPTCHA_SECRET"))
        .unwrap_or_default();
    let secret = secret.trim().to_string();
    if secret.is_empty() {
        return Ok(());
    }
    let Some(tok) = token.map(str::trim).filter(|t| !t.is_empty() && t.len() <= 4096) else {
        return Err((
            StatusCode::BAD_REQUEST,
            "Güvenlik doğrulaması (reCAPTCHA v3) eksik. Lütfen sayfayı yenileyip tekrar deneyin.".into(),
        ));
    };
    let min_score: f64 = std::env::var("RECAPTCHA_MIN_SCORE")
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0.3);

    let client = reqwest::Client::new();
    let resp = match client
        .post("https://www.google.com/recaptcha/api/siteverify")
        .query(&[
            ("secret", secret.as_str()),
            ("response", tok),
            ("remoteip", client_ip),
        ])
        .timeout(std::time::Duration::from_secs(6))
        .send()
        .await
    {
        Ok(r) => r,
        Err(err) => {
            eprintln!("[WARN] reCAPTCHA siteverify unreachable ({err}); allowing registration");
            return Ok(());
        }
    };
    let raw = resp.text().await.unwrap_or_default();
    let Ok(body) = serde_json::from_str::<Value>(&raw) else {
        eprintln!("[WARN] reCAPTCHA siteverify invalid JSON; allowing registration");
        return Ok(());
    };
    let success = body.get("success").and_then(Value::as_bool).unwrap_or(false);
    let score = body.get("score").and_then(Value::as_f64).unwrap_or(0.0);
    let action = body.get("action").and_then(Value::as_str).unwrap_or("");
    let hostname = body.get("hostname").and_then(Value::as_str).unwrap_or("");
    let host_ok = matches!(hostname, "ozan.werr.io" | "werr.io" | "localhost" | "127.0.0.1");

    if success && action == "werrozan_register" && host_ok && score >= min_score {
        Ok(())
    } else {
        Err((
            StatusCode::FORBIDDEN,
            "reCAPTCHA güvenlik doğrulaması başarısız oldu. Lütfen tekrar deneyin.".into(),
        ))
    }
}

pub async fn register(
    ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>,
    headers: HeaderMap,
    Json(req): Json<RegisterRequest>,
) -> Result<Json<Value>, (StatusCode, Json<ApiError>)> {
    let store = require_store()?;
    let email = normalize_and_validate_email(&req.email)
        .map_err(|msg| api_error(StatusCode::BAD_REQUEST, msg))?;
    let name = sanitize_text_field(&req.name, 80);
    let note = sanitize_text_field(&req.note, 400);
    let ip = client_ip_label(&peer, &headers);
    verify_recaptcha_v3(req.recaptcha_token.as_deref(), &ip)
        .await
        .map_err(|(code, msg)| api_error(code, msg))?;

    let outcome = store
        .register_applicant(&email, &name, &note, &ip)
        .map_err(|(code, msg)| api_error(code, msg))?;

    let (user_delivery, admin_delivery) = if let Some(approval_token) = &outcome.approval_token {
        tokio::join!(
            dispatch_applicant_received_email(store, &email, &name, &outcome.request_token),
            dispatch_admin_signup_email(store, &email, &name, &note, &ip, approval_token),
        )
    } else {
        let dedup = mailer::MailDeliveryResult {
            delivered: true,
            transport: "cooldown_dedup".to_string(),
            bcc_delivered: Vec::new(),
            error: None,
        };
        (dedup.clone(), dedup)
    };

    Ok(Json(json!({
        "ok": true,
        "status": "pending",
        "request_id": outcome.request_token,
        "user_notified": user_delivery.delivered,
        "admin_notified": admin_delivery.delivered,
        "message": if admin_delivery.delivered || user_delivery.delivered {
            "Başvurunuz alındı ve e-posta adresinize bilgilendirme gönderildi. Yönetici onayladığında API anahtarınız e-postanıza iletilecektir."
        } else {
            "Başvurunuz bekleme sırasına alındı (key oluşturulmadı). Yönetici onayladığında anahtar üretilecektir."
        }
    })))
}

pub async fn registration_status(
    AxumPath(request_id): AxumPath<String>,
) -> Result<Json<Value>, (StatusCode, Json<ApiError>)> {
    let store = require_store()?;
    let rec = store
        .status_by_request_token(&request_id)
        .map_err(|e| api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .ok_or_else(|| api_error(StatusCode::NOT_FOUND, "Başvuru kaydı bulunamadı.".into()))?;
    Ok(Json(json!({
        "status": rec.status,
        "email": rec.email,
        "name": rec.name,
        "key_prefix": rec.key_prefix,
        "created_at": rec.created_at,
        "decided_at": rec.decided_at,
    })))
}

#[derive(Debug, Deserialize)]
pub struct DecideQuery {
    pub token: String,
}

#[derive(Debug, Deserialize)]
pub struct DecideForm {
    pub token: String,
    pub decision: String,
    #[serde(default)]
    pub note: String,
}

pub async fn decide_page(Query(query): Query<DecideQuery>) -> Html<String> {
    let Some(store) = global() else {
        return Html(render_decide_html(
            "Servis Hazır Değil",
            "<p>Üyelik veritabanı henüz başlatılmadı.</p>",
        ));
    };
    let preview = match store.lookup_approval_token(&query.token) {
        Ok(Some(p)) => p,
        Ok(None) => {
            return Html(render_decide_html(
                "Geçersiz Bağlantı",
                "<p>Bu onay bağlantısı geçersiz veya bulunamadı.</p>",
            ));
        }
        Err(e) => {
            return Html(render_decide_html(
                "Hata",
                &format!("<p>{}</p>", mailer::html_escape(&e.to_string())),
            ));
        }
    };

    let u = &preview.user;
    let esc_email = mailer::html_escape(&u.email);
    let esc_name = mailer::html_escape(if u.name.is_empty() { "-" } else { &u.name });
    let esc_note = mailer::html_escape(if u.note.is_empty() { "-" } else { &u.note });
    let esc_tok = mailer::html_escape(&query.token);

    if preview.used || u.status != "pending" {
        let status_label = match u.status.as_str() {
            "approved" => "Onaylandı (API Key üretildi)",
            "rejected" => "Reddedildi (Key oluşturulmadı)",
            "revoked" => "İptal Edildi",
            other => other,
        };
        return Html(render_decide_html(
            "Başvuru Zaten İşlendi",
            &format!(
                "<p><strong>{esc_email}</strong> hesabı için güncel durum: <span class=\"pill\">{status_label}</span></p>\
                 <p class=\"muted\">Ad: {esc_name} · Not: {esc_note}</p>"
            ),
        ));
    }

    if preview.expired {
        return Html(render_decide_html(
            "Bağlantı Süresi Doldu",
            &format!(
                "<p><strong>{esc_email}</strong> için bu e-posta bağlantısının 72 saatlik süresi dolmuştur. Yönetici panelinden onaylayabilirsiniz.</p>"
            ),
        ));
    }

    let body = format!(
        "<p class=\"muted\">Aşağıdaki üyelik başvurusu için karar verin. <strong>Onayla</strong> seçilmediği sürece API anahtarı üretilmez.</p>\
         <div class=\"box\">\
           <div><span class=\"lbl\">E-posta:</span> <strong>{esc_email}</strong></div>\
           <div><span class=\"lbl\">Ad / Sanatçı:</span> {esc_name}</div>\
           <div><span class=\"lbl\">Açıklama:</span> {esc_note}</div>\
         </div>\
         <form method=\"post\" action=\"/v1/auth/decide\">\
           <input type=\"hidden\" name=\"token\" value=\"{esc_tok}\">\
           <input type=\"text\" name=\"note\" placeholder=\"İsteğe bağlı karar notu...\" maxlength=\"200\">\
           <div class=\"actions\">\
             <button type=\"submit\" name=\"decision\" value=\"approve\" class=\"btn ok\">Onayla &amp; API Key Üretip Gönder</button>\
             <button type=\"submit\" name=\"decision\" value=\"reject\" class=\"btn no\">Reddet (Key Oluşturma)</button>\
           </div>\
         </form>"
    );
    Html(render_decide_html("WerrOzan Üyelik Onayı", &body))
}

pub async fn decide_submit(Form(form): Form<DecideForm>) -> (StatusCode, Html<String>) {
    let Some(store) = global() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Html(render_decide_html("Servis Hazır Değil", "<p>Veritabanı başlatılmadı.</p>")),
        );
    };
    let approve = form.decision.trim().eq_ignore_ascii_case("approve");
    let reject = form.decision.trim().eq_ignore_ascii_case("reject");
    if !approve && !reject {
        return (
            StatusCode::BAD_REQUEST,
            Html(render_decide_html("Geçersiz İşlem", "<p>Onay veya Red seçilmelidir.</p>")),
        );
    }

    match store.decide_by_token(&form.token, approve, &form.note) {
        Ok(result) => {
            if let Some(raw_key) = &result.issued_raw_key {
                let delivery = dispatch_user_approved_email(store, &result.user, raw_key).await;
                let esc_email = mailer::html_escape(&result.user.email);
                let esc_prefix = mailer::html_escape(result.user.key_prefix.as_deref().unwrap_or("woz_"));
                let msg = if delivery.delivered {
                    format!(
                        "<p><strong>{esc_email}</strong> onaylandı. Benzersiz anahtar (<code>{esc_prefix}...</code>) üretildi ve kullanıcının e-posta adresine gönderildi.</p>"
                    )
                } else {
                    let esc_key = mailer::html_escape(raw_key);
                    format!(
                        "<p><strong>{esc_email}</strong> onaylandı ve anahtar üretildi, ancak canlı e-posta sunucusu henüz yapılandırılmadığı için otomatik gönderilemedi:</p>\
                         <div class=\"box\"><code>{esc_key}</code></div>\
                         <p class=\"muted\">Bu anahtarı buradan bir kez kopyalayıp kullanıcıya iletebilirsiniz veya `werrozan.env` içine SMTP / Resend anahtarı ekleyebilirsiniz.</p>"
                    )
                };
                (StatusCode::OK, Html(render_decide_html("Üyelik Onaylandı", &msg)))
            } else {
                let esc_email = mailer::html_escape(&result.user.email);
                (
                    StatusCode::OK,
                    Html(render_decide_html(
                        "Başvuru Reddedildi",
                        &format!("<p><strong>{esc_email}</strong> başvurusu reddedildi. Herhangi bir API anahtarı <strong>oluşturulmadı</strong>.</p>"),
                    )),
                )
            }
        }
        Err((code, msg)) => (
            code,
            Html(render_decide_html(
                "İşlem Tamamlanamadı",
                &format!("<p>{}</p>", mailer::html_escape(&msg)),
            )),
        ),
    }
}

fn render_decide_html(title: &str, body_html: &str) -> String {
    let esc_title = mailer::html_escape(title);
    format!(
        "<!doctype html><html lang=\"tr\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
         <title>{esc_title} — WerrOzan</title>\
         <style>\
         body{{font-family:system-ui,-apple-system,sans-serif;background:#080c17;color:#e2e8f0;display:grid;place-items:center;min-height:100vh;margin:0;padding:16px}}\
         .card{{background:#0f172a;border:1px solid #1e293b;border-radius:14px;padding:24px;max-width:540px;width:100%;box-shadow:0 20px 50px rgba(0,0,0,.5)}}\
         h1{{margin:0 0 14px;font-size:20px;color:#38bdf8}}\
         .box{{background:#111827;border:1px solid #334155;border-radius:10px;padding:14px;margin:14px 0;display:grid;gap:8px;font-size:14px;word-break:break-word}}\
         .lbl{{color:#94a3b8;margin-right:6px}}\
         .muted{{color:#94a3b8;font-size:13px}}\
         .pill{{display:inline-block;padding:3px 10px;border-radius:999px;background:#1e293b;color:#38bdf8;font-size:12px}}\
         input{{width:100%;box-sizing:border-box;padding:10px 12px;border-radius:8px;border:1px solid #334155;background:#090d16;color:#f8fafc;margin-bottom:12px}}\
         .actions{{display:flex;gap:10px;flex-wrap:wrap}}\
         .btn{{border:0;border-radius:9px;padding:11px 16px;font-weight:700;cursor:pointer;font-size:14px}}\
         .ok{{background:#10b981;color:#052e16}}\
         .no{{background:#ef4444;color:#fff}}\
         </style></head><body><!--email_off--><div class=\"card\"><h1>{esc_title}</h1>{body_html}</div><!--/email_off--></body></html>"
    )
}

pub fn should_send_notification_email(to_email: &str) -> bool {
    match global() {
        Some(store) => store.email_notifications_enabled_for_email(to_email),
        None => true,
    }
}

pub async fn me(Extension(principal): Extension<AuthPrincipal>) -> Json<Value> {
    let notif_enabled = match (global(), principal.user_id.as_deref()) {
        (Some(store), Some(uid)) => store.email_notifications_enabled_for_user(uid),
        _ => true,
    };
    Json(json!({
        "role": if principal.is_admin { "admin" } else { "member" },
        "is_admin": principal.is_admin,
        "user_id": principal.user_id,
        "email": principal.email,
        "name": principal.name,
        "key_prefix": principal.key_prefix,
        "email_notifications_enabled": notif_enabled,
    }))
}

#[derive(Debug, Deserialize)]
pub struct UpdatePreferencesRequest {
    pub email_notifications_enabled: bool,
}

pub async fn update_my_preferences_handler(
    Extension(principal): Extension<crate::remote::AuthPrincipal>,
    Json(req): Json<UpdatePreferencesRequest>,
) -> Result<Json<Value>, (StatusCode, Json<ApiError>)> {
    let store = require_store()?;
    let (owner_id, _, _) = principal_owner_info(&principal);
    if owner_id == "admin" {
        return Ok(Json(json!({
            "ok": true,
            "email_notifications_enabled": req.email_notifications_enabled,
        })));
    }
    let saved = store
        .set_email_notifications(&owner_id, req.email_notifications_enabled)
        .map_err(|(c, m)| api_error(c, m))?;
    Ok(Json(json!({
        "ok": true,
        "email_notifications_enabled": saved,
    })))
}

// ---------- Admin Endpoints ----------

pub async fn admin_list_users() -> Result<Json<Value>, (StatusCode, Json<ApiError>)> {
    let store = require_store()?;
    let users = store
        .list_users()
        .map_err(|e| api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(json!({
        "users": users,
        "mailer": mailer::config_summary(),
    })))
}

#[derive(Debug, Default, Deserialize)]
pub struct AdminDecisionBody {
    #[serde(default)]
    pub note: String,
}

pub async fn admin_approve_user(
    AxumPath(user_id): AxumPath<String>,
    body: Option<Json<AdminDecisionBody>>,
) -> Result<Json<Value>, (StatusCode, Json<ApiError>)> {
    let store = require_store()?;
    let note = body.map(|b| b.0.note).unwrap_or_default();
    let result = store
        .decide_by_user_id(&user_id, true, "admin_panel", &note)
        .map_err(|(c, m)| api_error(c, m))?;

    let raw_key = result.issued_raw_key.unwrap_or_default();
    let delivery = dispatch_user_approved_email(store, &result.user, &raw_key).await;

    Ok(Json(json!({
        "ok": true,
        "user": result.user,
        "email_delivered": delivery.delivered,
        "mail_transport": delivery.transport,
        "mail_error": delivery.error,
        // Returned to admin ONCE only if outbound mail is unconfigured/failed so admin can hand it over if testing without SMTP.
        "issued_key_once": if delivery.delivered { Value::Null } else { Value::String(raw_key) },
    })))
}

pub async fn admin_reject_user(
    AxumPath(user_id): AxumPath<String>,
    body: Option<Json<AdminDecisionBody>>,
) -> Result<Json<Value>, (StatusCode, Json<ApiError>)> {
    let store = require_store()?;
    let note = body.map(|b| b.0.note).unwrap_or_default();
    let result = store
        .decide_by_user_id(&user_id, false, "admin_panel", &note)
        .map_err(|(c, m)| api_error(c, m))?;
    Ok(Json(json!({
        "ok": true,
        "user": result.user,
        "key_created": false,
    })))
}

pub async fn admin_revoke_user(
    AxumPath(user_id): AxumPath<String>,
) -> Result<Json<Value>, (StatusCode, Json<ApiError>)> {
    let store = require_store()?;
    let user = store
        .revoke_user(&user_id, "admin_panel")
        .map_err(|(c, m)| api_error(c, m))?;
    Ok(Json(json!({
        "ok": true,
        "user": user,
    })))
}

pub async fn admin_outbox() -> Result<Json<Value>, (StatusCode, Json<ApiError>)> {
    let store = require_store()?;
    let items = store
        .list_outbox()
        .map_err(|e| api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(json!({
        "mailer": mailer::config_summary(),
        "items": items,
    })))
}

#[derive(Debug, Deserialize)]
pub struct RecoverKeyRequest {
    pub email: String,
    #[serde(default)]
    pub recaptcha_token: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct RecoverConfirmQuery {
    pub token: String,
}

fn render_recovery_html(title: &str, body: &str, ok: bool) -> Html<String> {
    let color = if ok { "#10b981" } else { "#ef4444" };
    Html(format!(
        "<!doctype html><html lang=\"tr\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>{title} — WerrOzan</title></head>\
        <body style=\"margin:0;background:#0b0f1a;color:#e5e7eb;font-family:Inter,Arial,sans-serif;display:grid;place-items:center;min-height:100vh;padding:24px\">\
        <div style=\"max-width:520px;width:100%;background:#111827;border:1px solid #374151;border-radius:14px;padding:24px\">\
        <h2 style=\"margin-top:0;color:{color}\">{title}</h2>\
        <div style=\"line-height:1.6;font-size:15px\">{body}</div>\
        <p style=\"margin-top:20px\"><a href=\"{}\" style=\"color:#f59e0b;text-decoration:none;font-weight:600\">← WerrOzan Stüdyoya Dön</a></p>\
        </div></body></html>",
        mailer::public_web_url()
    ))
}

pub async fn rotate_my_key_handler(
    Extension(principal): Extension<crate::remote::AuthPrincipal>,
) -> Result<Json<Value>, (StatusCode, Json<ApiError>)> {
    let store = require_store()?;
    let (owner_id, _, _) = principal_owner_info(&principal);
    if owner_id == "admin" {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "Master yönetici anahtarı sunucu ortam değişkeninden yönetilir; buradan yenilenemez.".into(),
        ));
    }
    let (user, new_key) = store
        .rotate_approved_member_key(&owner_id)
        .map_err(|(c, m)| api_error(c, m))?;
    let delivery = mailer::send_key_rotated_email(&user.email, &user.name, &new_key).await;
    store.record_outbox(
        &user.email,
        "[WerrOzan] Yeni API Anahtarınız Hazır",
        &format!("API anahtarı üye tarafından yenilendi (önek: {}).", user.key_prefix.as_deref().unwrap_or("-")),
        "key_rotated",
        &delivery,
    );
    Ok(Json(json!({
        "ok": true,
        "api_key": new_key,
        "key_prefix": user.key_prefix,
        "email": user.email,
        "mail_delivered": delivery.delivered,
    })))
}

pub async fn recover_key_request_handler(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Json(req): Json<RecoverKeyRequest>,
) -> Result<Json<Value>, (StatusCode, Json<ApiError>)> {
    let store = require_store()?;
    let ip = client_ip_label(&peer, &headers);
    let email = normalize_and_validate_email(&req.email)
        .map_err(|msg| api_error(StatusCode::BAD_REQUEST, msg))?;
    verify_recaptcha_v3(req.recaptcha_token.as_deref(), &ip)
        .await
        .map_err(|(c, m)| api_error(c, m))?;

    if let Some((user, raw_token)) = store
        .create_key_reset_token(&email)
        .map_err(|(c, m)| api_error(c, m))?
    {
        let confirm_url = format!("{}/v1/auth/recover-confirm?token={raw_token}", mailer::public_api_url());
        let delivery = mailer::send_key_recovery_link_email(&user.email, &user.name, &confirm_url).await;
        store.record_outbox(
            &user.email,
            "[WerrOzan] Yeni API Anahtarı Onay Bağlantısı",
            "30 dakikalık tek kullanımlık anahtar yenileme onay bağlantısı gönderildi.",
            "key_recovery_link",
            &delivery,
        );
    }

    Ok(Json(json!({
        "ok": true,
        "message": "Eğer bu e-posta adresi onaylı bir WerrOzan üyeliğine kayıtlıysa, 30 dakikalık yeni API anahtarı onay bağlantısı e-posta adresinize gönderildi."
    })))
}

pub async fn recover_key_confirm_page(
    Query(q): Query<RecoverConfirmQuery>,
) -> Html<String> {
    let Ok(store) = require_store() else {
        return render_recovery_html("Sistem Hazır Değil", "Üyelik deposu şu anda hazır değil.", false);
    };
    let token = q.token.trim().to_string();
    match store.lookup_key_reset_token(&token) {
        Ok(Some((user, expired, used))) => {
            if used {
                return render_recovery_html("Bağlantı Kullanılmış", "Bu anahtar yenileme bağlantısı daha önce kullanılmış.", false);
            }
            if expired {
                return render_recovery_html("Süresi Dolmuş", "Bu bağlantının 30 dakikalık geçerlilik süresi dolmuş. Stüdyodan yeni talep oluşturabilirsiniz.", false);
            }
            let safe_email = mailer::html_escape(&user.email);
            let safe_tok = token.replace('"', "");
            render_recovery_html(
                "Yeni API Anahtarı Oluşturma Onayı",
                &format!(
                    "<p><strong>{safe_email}</strong> hesabı için yeni bir <code>woz_...</code> API anahtarı oluşturmak üzeresiniz.</p>\
                    <p style=\"font-size:13px;color:#9ca3af\">Onayladığınızda eski anahtarınız geçersiz kalır; tüm şarkılarınız, kapaklarınız ve beğenileriniz hesabınızda aynen korunur.</p>\
                    <form method=\"POST\" action=\"/v1/auth/recover-confirm\">\
                    <input type=\"hidden\" name=\"token\" value=\"{safe_tok}\" />\
                    <button type=\"submit\" style=\"background:#10b981;color:#052e16;border:none;border-radius:10px;padding:12px 20px;font-weight:700;font-size:15px;cursor:pointer\">🔑 Evet, Yeni API Anahtarımı Oluştur</button>\
                    </form>"
                ),
                true,
            )
        }
        _ => render_recovery_html("Geçersiz Bağlantı", "Bu anahtar yenileme bağlantısı geçersiz veya bulunamadı.", false),
    }
}

pub async fn recover_key_confirm_submit(
    Form(form): Form<RecoverConfirmQuery>,
) -> Html<String> {
    let Ok(store) = require_store() else {
        return render_recovery_html("Sistem Hazır Değil", "Üyelik deposu şu anda hazır değil.", false);
    };
    match store.consume_key_reset_token(&form.token) {
        Ok((user, new_key)) => {
            let delivery = mailer::send_key_rotated_email(&user.email, &user.name, &new_key).await;
            store.record_outbox(
                &user.email,
                "[WerrOzan] Yeni API Anahtarınız Hazır",
                &format!("API anahtarı e-posta doğrulamasıyla yenilendi (önek: {}).", user.key_prefix.as_deref().unwrap_or("-")),
                "key_recovered",
                &delivery,
            );
            let login_url = format!("{}/#key={new_key}", mailer::public_web_url());
            render_recovery_html(
                "Yeni API Anahtarınız Hazır!",
                &format!(
                    "<p><strong>{}</strong> hesabınız için yeni anahtarınız oluşturuldu ve bir kopyası e-postanıza gönderildi:</p>\
                    <div style=\"background:#0b1020;border:1px solid #334155;border-radius:10px;padding:12px;font-family:monospace;font-size:13px;word-break:break-all;margin:14px 0;color:#6ee7b7\">{}</div>\
                    <p style=\"margin:18px 0\"><a href=\"{}\" style=\"display:inline-block;background:#38bdf8;color:#082f49;font-weight:700;text-decoration:none;padding:12px 20px;border-radius:10px\">🎹 Stüdyoyu Aç &amp; Otomatik Bağlan</a></p>",
                    mailer::html_escape(&user.email),
                    mailer::html_escape(&new_key),
                    mailer::html_escape(&login_url),
                ),
                true,
            )
        }
        Err((_, msg)) => render_recovery_html("İşlem Tamamlanamadı", &mailer::html_escape(&msg), false),
    }
}

// ---------- Public Demo Song Endpoints ----------

fn resolve_demo_audio_path(state: &AppState) -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("WERROZAN_DEMO_AUDIO") {
        let p = PathBuf::from(explicit.trim());
        if p.is_file() {
            return Some(p);
        }
    }
    let root = studio_data_root().unwrap_or_else(|| state.library.media_dir().to_path_buf());
    let candidate = root.join("media").join(format!("{DEFAULT_DEMO_SONG_ID}.flac"));
    if candidate.is_file() {
        return Some(candidate);
    }
    let direct = state.library.media_dir().join(format!("{DEFAULT_DEMO_SONG_ID}.flac"));
    if direct.is_file() {
        return Some(direct);
    }
    None
}

pub async fn demo_info(State(state): State<AppState>) -> Json<Value> {
    let path = resolve_demo_audio_path(&state);
    let size_bytes = path
        .as_ref()
        .and_then(|p| std::fs::metadata(p).ok())
        .map(|m| m.len())
        .unwrap_or(0);
    Json(json!({
        "title": "Mavi gecelerde yükselir sesim",
        "song_id": DEFAULT_DEMO_SONG_ID,
        "engine_id": "yue2-cpp",
        "profile_id": "light (Q5_K_M)",
        "duration_seconds": 30.0,
        "format": "flac",
        "size_bytes": size_bytes,
        "style": "Turkish, acoustic Anatolian folk ballad, warm vocal, gentle baglama and acoustic guitar, serene melody, 78 BPM",
        "lyrics": "[Verse 1]\nAkdeniz kıyısı sessiz ve serin\nYıldızlar parıldar gökyüzünde derin\n\n[Chorus]\nMavi gecelerde yükselir sesim\nUmutla uyanır yeni nefesim",
        "api_audio_url": format!("{}/v1/demo/audio", mailer::public_api_url()),
        "pages_audio_url": format!("{}/demo/{DEFAULT_DEMO_FILENAME}", mailer::public_web_url()),
        "available_on_server": path.is_some(),
    }))
}

pub async fn demo_audio(
    State(state): State<AppState>,
    request: Request,
) -> Result<Response, (StatusCode, Json<ApiError>)> {
    let path = resolve_demo_audio_path(&state)
        .ok_or_else(|| api_error(StatusCode::NOT_FOUND, "Demo ses dosyası sunucuda bulunamadı.".into()))?;
    let mut resp = ServeFile::new(&path).oneshot(request).await.into_response();
    resp.headers_mut().insert(
        header::CONTENT_DISPOSITION,
        header::HeaderValue::from_static("inline; filename=\"mavi-gecelerde-werrozan.flac\""),
    );
    Ok(resp)
}

fn is_safe_public_demo_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 120
        && name.ends_with(".flac")
        && !name.contains("..")
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

pub async fn demo_named_file(
    State(state): State<AppState>,
    axum::extract::Path(name): axum::extract::Path<String>,
    request: Request,
) -> Result<Response, (StatusCode, Json<ApiError>)> {
    if !is_safe_public_demo_name(&name) {
        return Err(api_error(StatusCode::BAD_REQUEST, "Geçersiz dosya adı.".into()));
    }
    let root = studio_data_root().unwrap_or_else(|| state.library.media_dir().to_path_buf());
    let path = root.join("public-demo").join(&name);
    if !path.is_file() {
        return Err(api_error(StatusCode::NOT_FOUND, "Paylaşılan ses dosyası bulunamadı.".into()));
    }
    let mut resp = ServeFile::new(&path).oneshot(request).await.into_response();
    if let Ok(val) = header::HeaderValue::from_str(&format!("inline; filename=\"{name}\"")) {
        resp.headers_mut().insert(header::CONTENT_DISPOSITION, val);
    }
    Ok(resp)
}

// ---------- Per-User Media Library (Max 30 Main Songs; 100 for WerrOzan System User) ----------

pub const MAX_USER_SONGS: usize = 30;
pub const MAX_SYSTEM_USER_SONGS: usize = 100;
pub const MAX_PARTNER_SONGS: usize = 1000;

pub fn max_songs_for_user(owner_id: &str, owner_email: &str) -> usize {
    if owner_id.starts_with("partner:") {
        MAX_PARTNER_SONGS
    } else if owner_id == "8f5c9257-1dd6-42d3-aee2-c45f186c0ca0"
        || owner_email.eq_ignore_ascii_case("ask@answerr.me")
    {
        MAX_SYSTEM_USER_SONGS
    } else {
        MAX_USER_SONGS
    }
}
pub const KOMA_TTL_SECS: i64 = 30 * 60;

#[derive(Debug, Clone, Serialize)]
pub struct UserKomaVariantRecord {
    pub id: String,
    pub song_id: String,
    pub owner_id: String,
    pub makam_id: String,
    pub makam_name: String,
    pub strength: f64,
    #[serde(skip_serializing)]
    pub file_path: String,
    pub share_token: String,
    pub share_url: String,
    pub peaks_shifted: i64,
    pub mean_cent_correction: f64,
    pub created_at: i64,
    pub expires_at: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct UserSongRecord {
    pub id: String,
    pub owner_id: String,
    pub owner_email: Option<String>,
    pub title: String,
    pub style: String,
    pub lyrics: String,
    pub prompt_description: String,
    pub locale: String,
    pub cot: String,
    pub steps: i64,
    pub duration_seconds: f64,
    pub format: String,
    pub library_song_id: String,
    #[serde(skip_serializing)]
    pub file_path: String,
    pub share_token: String,
    pub share_url: String,
    pub cover_url: Option<String>,
    pub likes_count: i64,
    pub created_at: i64,
    pub koma_variants: Vec<UserKomaVariantRecord>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PublicKomaVariant {
    pub makam_id: String,
    pub makam_name: String,
    pub strength: f64,
    pub share_url: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct PublicSongItem {
    pub id: String,
    pub title: String,
    pub author_name: String,
    pub style: String,
    pub lyrics: String,
    pub prompt_description: String,
    pub locale: String,
    pub cot: String,
    pub steps: i64,
    pub duration_seconds: f64,
    pub format: String,
    pub audio_url: String,
    pub cover_url: Option<String>,
    pub likes_count: i64,
    pub liked_by_me: bool,
    pub created_at: i64,
    pub koma_variants: Vec<PublicKomaVariant>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PublicSongsPage {
    pub items: Vec<PublicSongItem>,
    pub total: usize,
    pub total_likes: i64,
    pub page: usize,
    pub limit: usize,
    pub total_pages: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct UserPlaylistMeta {
    pub id: String,
    pub name: String,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct UserPlaylistView {
    pub playlist: Option<UserPlaylistMeta>,
    pub items: Vec<PublicSongItem>,
}

pub fn mask_author_name(name: Option<&str>, email: Option<&str>) -> String {
    if let Some(raw_name) = name.map(str::trim).filter(|s| !s.is_empty()) {
        if !raw_name.contains('@') {
            return raw_name.to_string();
        }
    }
    if let Some(raw_email) = email.map(str::trim).filter(|s| !s.is_empty()) {
        let local = raw_email.split('@').next().unwrap_or(raw_email);
        let chars: Vec<char> = local.chars().collect();
        let keep = chars.len().min(3).max(1);
        let prefix: String = chars[..keep].iter().collect();
        return format!("{prefix}***");
    }
    "WerrOzan Üyesi".to_string()
}

pub struct NewUserSong {
    pub id: String,
    pub owner_id: String,
    pub owner_email: Option<String>,
    pub title: String,
    pub style: String,
    pub lyrics: String,
    pub prompt_description: String,
    pub locale: String,
    pub cot: String,
    pub steps: i64,
    pub duration_seconds: f64,
    pub format: String,
    pub library_song_id: String,
    pub file_path: String,
}

pub struct NewKomaVariant {
    pub song_id: String,
    pub owner_id: String,
    pub makam_id: String,
    pub makam_name: String,
    pub strength: f64,
    pub file_path: String,
    pub peaks_shifted: i64,
    pub mean_cent_correction: f64,
}

pub fn share_url_for(token: &str, format: &str) -> String {
    let ext = format.trim().trim_start_matches('.').to_ascii_lowercase();
    let ext = if ext.is_empty() { "flac" } else { ext.as_str() };
    format!("{}/v1/media/share/{token}.{ext}", mailer::public_api_url())
}

pub fn cover_url_for(token: &str, cover_path: &str) -> String {
    let ext = Path::new(cover_path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| matches!(s.as_str(), "png" | "jpg" | "jpeg" | "webp" | "svg"))
        .unwrap_or_else(|| "svg".to_string());
    format!("{}/v1/media/cover/{token}.{ext}", mailer::public_api_url())
}

pub fn principal_owner_info(principal: &AuthPrincipal) -> (String, Option<String>, String) {
    if principal.is_admin {
        (
            "admin".to_string(),
            Some(mailer::admin_email()),
            "WerrOzan Yönetici".to_string(),
        )
    } else {
        (
            principal.user_id.clone().unwrap_or_else(|| "member".to_string()),
            principal.email.clone(),
            principal.name.clone().unwrap_or_else(|| "Üye".to_string()),
        )
    }
}

pub fn user_media_dir(owner_id: &str) -> PathBuf {
    let safe_owner: String = owner_id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    let root = studio_data_root().unwrap_or_else(|| PathBuf::from("."));
    root.join("user_media").join(safe_owner)
}

fn remove_file_if_exists(path: &str) {
    let p = Path::new(path);
    if p.is_file() {
        let _ = std::fs::remove_file(p);
    }
}

impl AuthStore {
    pub fn record_user_song(&self, item: NewUserSong) -> Result<UserSongRecord> {
        let now = now_unix();
        let share_token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let mut stale_files: Vec<String> = Vec::new();
        {
            let conn = self.conn.lock().unwrap();
            let mut stmt = conn.prepare(
                "SELECT id, file_path, cover_path FROM user_songs WHERE owner_id = ?1 ORDER BY created_at ASC, rowid ASC",
            )?;
            let existing: Vec<(String, String, Option<String>)> = stmt
                .query_map(params![&item.owner_id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            drop(stmt);

            let cap = max_songs_for_user(&item.owner_id, item.owner_email.as_deref().unwrap_or(""));
            let excess = (existing.len() + 1).saturating_sub(cap);
            for (old_id, old_path, old_cover) in existing.into_iter().take(excess) {
                let mut vstmt = conn.prepare("SELECT file_path FROM user_koma_variants WHERE song_id = ?1")?;
                let vpaths: Vec<String> = vstmt
                    .query_map(params![&old_id], |row| row.get(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                drop(vstmt);
                stale_files.extend(vpaths);
                stale_files.push(old_path);
                if let Some(cp) = old_cover {
                    stale_files.push(cp);
                }
                conn.execute("DELETE FROM user_songs WHERE id = ?1", params![&old_id])?;
            }

            conn.execute(
                "INSERT INTO user_songs (id, owner_id, owner_email, title, style, lyrics, prompt_description, locale, cot, steps, duration_seconds, format, library_song_id, file_path, share_token, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
                params![
                    &item.id,
                    &item.owner_id,
                    &item.owner_email,
                    &item.title,
                    &item.style,
                    &item.lyrics,
                    &item.prompt_description,
                    &item.locale,
                    &item.cot,
                    item.steps,
                    item.duration_seconds,
                    &item.format,
                    &item.library_song_id,
                    &item.file_path,
                    &share_token,
                    now,
                ],
            )?;
        }

        for p in stale_files {
            remove_file_if_exists(&p);
        }

        let share_url = share_url_for(&share_token, &item.format);
        Ok(UserSongRecord {
            id: item.id,
            owner_id: item.owner_id,
            owner_email: item.owner_email,
            title: item.title,
            style: item.style,
            lyrics: item.lyrics,
            prompt_description: item.prompt_description,
            locale: item.locale,
            cot: item.cot,
            steps: item.steps,
            duration_seconds: item.duration_seconds,
            format: item.format,
            library_song_id: item.library_song_id,
            file_path: item.file_path,
            share_token,
            share_url,
            cover_url: None,
            likes_count: 0,
            created_at: now,
            koma_variants: Vec::new(),
        })
    }

    pub fn upsert_koma_variant(&self, v: NewKomaVariant) -> Result<UserKomaVariantRecord> {
        let now = now_unix();
        let makam_id = v.makam_id.trim().to_ascii_lowercase();
        let id = Uuid::new_v4().to_string();
        let share_token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let mut old_path_to_remove: Option<String> = None;

        let (final_id, final_token) = {
            let conn = self.conn.lock().unwrap();
            let owned: Option<String> = conn
                .query_row(
                    "SELECT owner_id FROM user_songs WHERE id = ?1",
                    params![&v.song_id],
                    |row| row.get(0),
                )
                .optional()?;
            let Some(song_owner) = owned else {
                anyhow::bail!("Şarkı bulunamadı.");
            };
            if song_owner != v.owner_id {
                anyhow::bail!("Bu şarkı üzerinde işlem yetkiniz yok.");
            }

            let existing: Option<(String, String, String)> = conn
                .query_row(
                    "SELECT id, file_path, share_token FROM user_koma_variants WHERE song_id = ?1 AND makam_id = ?2",
                    params![&v.song_id, &makam_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()?;

            if let Some((ex_id, ex_path, ex_token)) = existing {
                if ex_path != v.file_path {
                    old_path_to_remove = Some(ex_path);
                }
                conn.execute(
                    "UPDATE user_koma_variants SET makam_name = ?1, strength = ?2, file_path = ?3, peaks_shifted = ?4, mean_cent_correction = ?5, created_at = ?6 WHERE id = ?7",
                    params![&v.makam_name, v.strength, &v.file_path, v.peaks_shifted, v.mean_cent_correction, now, &ex_id],
                )?;
                (ex_id, ex_token)
            } else {
                conn.execute(
                    "INSERT INTO user_koma_variants (id, song_id, owner_id, makam_id, makam_name, strength, file_path, share_token, peaks_shifted, mean_cent_correction, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                    params![
                        &id,
                        &v.song_id,
                        &v.owner_id,
                        &makam_id,
                        &v.makam_name,
                        v.strength,
                        &v.file_path,
                        &share_token,
                        v.peaks_shifted,
                        v.mean_cent_correction,
                        now,
                    ],
                )?;
                (id, share_token)
            }
        };

        if let Some(old_p) = old_path_to_remove {
            remove_file_if_exists(&old_p);
        }

        let share_url = share_url_for(&final_token, "flac");
        Ok(UserKomaVariantRecord {
            id: final_id,
            song_id: v.song_id,
            owner_id: v.owner_id,
            makam_id,
            makam_name: v.makam_name,
            strength: v.strength,
            file_path: v.file_path,
            share_token: final_token,
            share_url,
            peaks_shifted: v.peaks_shifted,
            mean_cent_correction: v.mean_cent_correction,
            created_at: now,
            expires_at: now + KOMA_TTL_SECS,
        })
    }

    pub fn purge_expired_koma_variants(&self) -> Result<usize> {
        let cutoff = now_unix() - KOMA_TTL_SECS;
        let stale: Vec<String> = {
            let conn = self.conn.lock().unwrap();
            let mut stmt = conn.prepare("SELECT file_path FROM user_koma_variants WHERE created_at <= ?1")?;
            let paths: Vec<String> = stmt
                .query_map(params![cutoff], |r| r.get(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            drop(stmt);
            conn.execute("DELETE FROM user_koma_variants WHERE created_at <= ?1", params![cutoff])?;
            paths
        };
        let count = stale.len();
        for p in stale {
            remove_file_if_exists(&p);
        }
        Ok(count)
    }

    pub fn list_user_songs(&self, owner_id: &str) -> Result<Vec<UserSongRecord>> {
        let _ = self.purge_expired_koma_variants();
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, owner_id, owner_email, title, style, lyrics, prompt_description, locale, cot, steps, duration_seconds, format, library_song_id, file_path, share_token, cover_path, cover_token, created_at, COALESCE(likes_count, 0)
             FROM user_songs WHERE owner_id = ?1 ORDER BY created_at DESC, rowid DESC",
        )?;
        let mut songs: Vec<UserSongRecord> = stmt
            .query_map(params![owner_id], |row| {
                let format: String = row.get(11)?;
                let share_token: String = row.get(14)?;
                let cover_path: Option<String> = row.get(15)?;
                let cover_token: Option<String> = row.get(16)?;
                let cover_url = match (cover_token.as_deref(), cover_path.as_deref()) {
                    (Some(tok), Some(cp)) if !tok.is_empty() && !cp.is_empty() => Some(cover_url_for(tok, cp)),
                    _ => None,
                };
                Ok(UserSongRecord {
                    id: row.get(0)?,
                    owner_id: row.get(1)?,
                    owner_email: row.get(2)?,
                    title: row.get(3)?,
                    style: row.get(4)?,
                    lyrics: row.get(5)?,
                    prompt_description: row.get(6)?,
                    locale: row.get(7)?,
                    cot: row.get(8)?,
                    steps: row.get(9)?,
                    duration_seconds: row.get(10)?,
                    format: format.clone(),
                    library_song_id: row.get(12)?,
                    file_path: row.get(13)?,
                    share_url: share_url_for(&share_token, &format),
                    share_token,
                    cover_url,
                    likes_count: row.get(18)?,
                    created_at: row.get(17)?,
                    koma_variants: Vec::new(),
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(stmt);

        let mut vstmt = conn.prepare(
            "SELECT id, song_id, owner_id, makam_id, makam_name, strength, file_path, share_token, peaks_shifted, mean_cent_correction, created_at
             FROM user_koma_variants WHERE song_id = ?1 ORDER BY created_at ASC",
        )?;
        for song in &mut songs {
            let vars: Vec<UserKomaVariantRecord> = vstmt
                .query_map(params![&song.id], |row| {
                    let share_token: String = row.get(7)?;
                    let created_at: i64 = row.get(10)?;
                    Ok(UserKomaVariantRecord {
                        id: row.get(0)?,
                        song_id: row.get(1)?,
                        owner_id: row.get(2)?,
                        makam_id: row.get(3)?,
                        makam_name: row.get(4)?,
                        strength: row.get(5)?,
                        file_path: row.get(6)?,
                        share_url: share_url_for(&share_token, "flac"),
                        share_token,
                        peaks_shifted: row.get(8)?,
                        mean_cent_correction: row.get(9)?,
                        created_at,
                        expires_at: created_at + KOMA_TTL_SECS,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            song.koma_variants = vars;
        }
        Ok(songs)
    }

    pub fn get_user_song_for_owner(&self, song_id: &str, owner_id: &str) -> Result<Option<UserSongRecord>> {
        let songs = self.list_user_songs(owner_id)?;
        Ok(songs.into_iter().find(|s| s.id == song_id))
    }

    pub fn get_user_song_by_id(&self, song_id: &str) -> Result<Option<UserSongRecord>> {
        let _ = self.purge_expired_koma_variants();
        let owner_id: Option<String> = {
            let conn = self.conn.lock().unwrap();
            conn.query_row(
                "SELECT owner_id FROM user_songs WHERE id = ?1 LIMIT 1",
                params![song_id],
                |row| row.get(0),
            )
            .optional()?
        };
        match owner_id {
            Some(oid) => self.get_user_song_for_owner(song_id, &oid),
            None => Ok(None),
        }
    }

    pub fn user_name_by_email(&self, email: &str) -> Option<String> {
        let normalized = email.trim().to_lowercase();
        if normalized.is_empty() {
            return None;
        }
        let conn = self.conn.lock().ok()?;
        let name: Option<String> = conn
            .query_row(
                "SELECT name FROM users WHERE lower(email) = ?1 LIMIT 1",
                params![normalized],
                |row| row.get(0),
            )
            .ok();
        name.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
    }

    pub fn list_public_songs(
        &self,
        page: usize,
        limit: usize,
        sort: &str,
        query: Option<&str>,
        voter_key: Option<&str>,
    ) -> Result<PublicSongsPage> {
        let _ = self.purge_expired_koma_variants();
        let limit = limit.clamp(1, 50);
        let page = page.max(1);
        let q = query
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| format!("%{}%", s.to_lowercase()));
        let order_clause = match sort {
            "newest" => "ORDER BY s.created_at DESC, s.rowid DESC",
            "random" => "ORDER BY RANDOM()",
            _ => "ORDER BY s.likes_count DESC, s.created_at DESC, s.rowid DESC",
        };

        let conn = self.conn.lock().unwrap();
        let (total, total_likes): (usize, i64) = if let Some(ref pat) = q {
            let cnt: i64 = conn.query_row(
                "SELECT COUNT(*) FROM user_songs s LEFT JOIN users u ON u.id = s.owner_id
                 WHERE lower(s.title) LIKE ?1 OR lower(s.style) LIKE ?1 OR lower(s.lyrics) LIKE ?1 OR lower(COALESCE(u.name, '')) LIKE ?1",
                params![pat],
                |row| row.get(0),
            )?;
            let likes_sum: i64 = conn.query_row(
                "SELECT COALESCE(SUM(s.likes_count), 0) FROM user_songs s",
                [],
                |row| row.get(0),
            )?;
            (cnt.max(0) as usize, likes_sum)
        } else {
            let (cnt, likes_sum): (i64, i64) = conn.query_row(
                "SELECT COUNT(*), COALESCE(SUM(likes_count), 0) FROM user_songs",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            (cnt.max(0) as usize, likes_sum)
        };

        let total_pages = if total == 0 { 1 } else { (total + limit - 1) / limit };
        let page = page.min(total_pages);
        let offset = (page - 1) * limit;
        let voter_param = voter_key.unwrap_or("");

        let sql = if q.is_some() {
            format!(
                "SELECT s.id, s.title, COALESCE(u.name, ''), COALESCE(NULLIF(s.owner_email, ''), u.email),
                        s.style, s.lyrics, s.prompt_description, s.locale, s.cot, s.steps,
                        s.duration_seconds, s.format, s.share_token, s.cover_path, s.cover_token,
                        s.likes_count, s.created_at,
                        EXISTS(SELECT 1 FROM song_likes l WHERE l.song_id = s.id AND l.voter_key = ?1)
                 FROM user_songs s
                 LEFT JOIN users u ON u.id = s.owner_id
                 WHERE lower(s.title) LIKE ?2 OR lower(s.style) LIKE ?2 OR lower(s.lyrics) LIKE ?2 OR lower(COALESCE(u.name, '')) LIKE ?2
                 {order_clause}
                 LIMIT ?3 OFFSET ?4"
            )
        } else {
            format!(
                "SELECT s.id, s.title, COALESCE(u.name, ''), COALESCE(NULLIF(s.owner_email, ''), u.email),
                        s.style, s.lyrics, s.prompt_description, s.locale, s.cot, s.steps,
                        s.duration_seconds, s.format, s.share_token, s.cover_path, s.cover_token,
                        s.likes_count, s.created_at,
                        EXISTS(SELECT 1 FROM song_likes l WHERE l.song_id = s.id AND l.voter_key = ?1)
                 FROM user_songs s
                 LEFT JOIN users u ON u.id = s.owner_id
                 {order_clause}
                 LIMIT ?2 OFFSET ?3"
            )
        };

        let mut stmt = conn.prepare(&sql)?;
        let map_row = |row: &rusqlite::Row| map_public_song_row(row, voter_param);

        let mut items: Vec<PublicSongItem> = if let Some(ref pat) = q {
            stmt.query_map(params![voter_param, pat, limit as i64, offset as i64], map_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        } else {
            stmt.query_map(params![voter_param, limit as i64, offset as i64], map_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        drop(stmt);

        hydrate_public_koma_variants(&conn, &mut items)?;

        Ok(PublicSongsPage {
            items,
            total,
            total_likes,
            page,
            limit,
            total_pages,
        })
    }

    pub fn get_user_playlist(&self, owner_id: &str, voter_key: Option<&str>) -> Result<UserPlaylistView> {
        let _ = self.purge_expired_koma_variants();
        let conn = self.conn.lock().unwrap();
        get_user_playlist_conn(&conn, owner_id, voter_key.unwrap_or(""))
    }

    pub fn add_song_to_user_playlist(
        &self,
        owner_id: &str,
        song_id: &str,
        voter_key: Option<&str>,
    ) -> Result<UserPlaylistView> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let song_exists: i64 = tx.query_row(
            "SELECT COUNT(*) FROM user_songs WHERE id = ?1",
            params![song_id],
            |row| row.get(0),
        )?;
        if song_exists == 0 {
            anyhow::bail!("song not found");
        }
        let pl = ensure_user_playlist_tx(&tx, owner_id, None)?;
        let already: i64 = tx.query_row(
            "SELECT COUNT(*) FROM user_playlist_items WHERE playlist_id = ?1 AND song_id = ?2",
            params![&pl.id, song_id],
            |row| row.get(0),
        )?;
        if already == 0 {
            let count: i64 = tx.query_row(
                "SELECT COUNT(*) FROM user_playlist_items WHERE playlist_id = ?1",
                params![&pl.id],
                |row| row.get(0),
            )?;
            if count >= 200 {
                anyhow::bail!("playlist limit reached (max 200 songs)");
            }
            let next_pos: i64 = tx.query_row(
                "SELECT COALESCE(MAX(position), -1) + 1 FROM user_playlist_items WHERE playlist_id = ?1",
                params![&pl.id],
                |row| row.get(0),
            )?;
            let now = now_unix();
            tx.execute(
                "INSERT INTO user_playlist_items (playlist_id, song_id, position, added_at) VALUES (?1, ?2, ?3, ?4)",
                params![&pl.id, song_id, next_pos, now],
            )?;
            tx.execute(
                "UPDATE user_playlists SET updated_at = ?1 WHERE id = ?2",
                params![now, &pl.id],
            )?;
        }
        tx.commit()?;
        get_user_playlist_conn(&conn, owner_id, voter_key.unwrap_or(""))
    }

    pub fn remove_song_from_user_playlist(
        &self,
        owner_id: &str,
        song_id: &str,
        voter_key: Option<&str>,
    ) -> Result<UserPlaylistView> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let pl_id: Option<String> = tx
            .query_row(
                "SELECT id FROM user_playlists WHERE owner_id = ?1",
                params![owner_id],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(pid) = pl_id {
            let deleted = tx.execute(
                "DELETE FROM user_playlist_items WHERE playlist_id = ?1 AND song_id = ?2",
                params![&pid, song_id],
            )?;
            if deleted > 0 {
                let remaining: Vec<String> = {
                    let mut stmt = tx.prepare(
                        "SELECT song_id FROM user_playlist_items WHERE playlist_id = ?1 ORDER BY position ASC, added_at ASC",
                    )?;
                    let rows = stmt
                        .query_map(params![&pid], |row| row.get(0))?
                        .collect::<rusqlite::Result<Vec<_>>>()?;
                    rows
                };
                for (idx, sid) in remaining.iter().enumerate() {
                    tx.execute(
                        "UPDATE user_playlist_items SET position = ?1 WHERE playlist_id = ?2 AND song_id = ?3",
                        params![idx as i64, &pid, sid],
                    )?;
                }
                tx.execute(
                    "UPDATE user_playlists SET updated_at = ?1 WHERE id = ?2",
                    params![now_unix(), &pid],
                )?;
            }
        }
        tx.commit()?;
        get_user_playlist_conn(&conn, owner_id, voter_key.unwrap_or(""))
    }

    pub fn update_user_playlist(
        &self,
        owner_id: &str,
        name: Option<&str>,
        song_ids: Option<&[String]>,
        voter_key: Option<&str>,
    ) -> Result<UserPlaylistView> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let clean_name = name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().take(80).collect::<String>());
        let pl = ensure_user_playlist_tx(&tx, owner_id, clean_name.as_deref())?;
        let now = now_unix();
        if let Some(ref nm) = clean_name {
            tx.execute(
                "UPDATE user_playlists SET name = ?1, updated_at = ?2 WHERE id = ?3",
                params![nm, now, &pl.id],
            )?;
        }
        if let Some(ids) = song_ids {
            if ids.len() > 200 {
                anyhow::bail!("playlist limit reached (max 200 songs)");
            }
            let existing_added: HashMap<String, i64> = {
                let mut stmt = tx.prepare(
                    "SELECT song_id, added_at FROM user_playlist_items WHERE playlist_id = ?1",
                )?;
                let rows = stmt
                    .query_map(params![&pl.id], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                rows.into_iter().collect()
            };
            tx.execute(
                "DELETE FROM user_playlist_items WHERE playlist_id = ?1",
                params![&pl.id],
            )?;
            let mut seen = std::collections::HashSet::new();
            let mut pos = 0i64;
            for sid in ids {
                if !seen.insert(sid.as_str()) {
                    continue;
                }
                let exists: i64 = tx.query_row(
                    "SELECT COUNT(*) FROM user_songs WHERE id = ?1",
                    params![sid],
                    |row| row.get(0),
                )?;
                if exists == 0 {
                    continue;
                }
                let added_at = existing_added.get(sid).copied().unwrap_or(now);
                tx.execute(
                    "INSERT INTO user_playlist_items (playlist_id, song_id, position, added_at) VALUES (?1, ?2, ?3, ?4)",
                    params![&pl.id, sid, pos, added_at],
                )?;
                pos += 1;
            }
            tx.execute(
                "UPDATE user_playlists SET updated_at = ?1 WHERE id = ?2",
                params![now, &pl.id],
            )?;
        }
        tx.commit()?;
        get_user_playlist_conn(&conn, owner_id, voter_key.unwrap_or(""))
    }

    pub fn delete_user_playlist(&self, owner_id: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "DELETE FROM user_playlists WHERE owner_id = ?1",
            params![owner_id],
        )?;
        Ok(())
    }

    pub fn toggle_song_like(&self, song_id: &str, voter_key: &str) -> Result<(i64, bool)> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let exists: i64 = tx.query_row(
            "SELECT COUNT(*) FROM user_songs WHERE id = ?1",
            params![song_id],
            |row| row.get(0),
        )?;
        if exists == 0 {
            anyhow::bail!("song not found");
        }
        let removed = tx.execute(
            "DELETE FROM song_likes WHERE song_id = ?1 AND voter_key = ?2",
            params![song_id, voter_key],
        )?;
        let liked = if removed > 0 {
            false
        } else {
            tx.execute(
                "INSERT INTO song_likes (song_id, voter_key, created_at) VALUES (?1, ?2, ?3)",
                params![song_id, voter_key, now_unix()],
            )?;
            true
        };
        tx.execute(
            "UPDATE user_songs SET likes_count = (SELECT COUNT(*) FROM song_likes WHERE song_id = ?1) WHERE id = ?1",
            params![song_id],
        )?;
        let count: i64 = tx.query_row(
            "SELECT likes_count FROM user_songs WHERE id = ?1",
            params![song_id],
            |row| row.get(0),
        )?;
        tx.commit()?;
        Ok((count, liked))
    }

    pub fn delete_user_song(&self, song_id: &str, owner_id: &str) -> Result<bool> {
        let mut to_remove: Vec<String> = Vec::new();
        let deleted = {
            let conn = self.conn.lock().unwrap();
            let row: Option<(String, String, Option<String>)> = conn
                .query_row(
                    "SELECT owner_id, file_path, cover_path FROM user_songs WHERE id = ?1",
                    params![song_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            let Some((song_owner, main_path, cover_path)) = row else {
                return Ok(false);
            };
            if song_owner != owner_id {
                return Ok(false);
            }
            let mut vstmt = conn.prepare("SELECT file_path FROM user_koma_variants WHERE song_id = ?1")?;
            let vpaths: Vec<String> = vstmt
                .query_map(params![song_id], |r| r.get(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            drop(vstmt);
            to_remove.extend(vpaths);
            to_remove.push(main_path);
            if let Some(cp) = cover_path {
                to_remove.push(cp);
            }
            let n = conn.execute("DELETE FROM user_songs WHERE id = ?1 AND owner_id = ?2", params![song_id, owner_id])?;
            n > 0
        };
        for p in to_remove {
            remove_file_if_exists(&p);
        }
        Ok(deleted)
    }

    pub fn set_user_song_cover(&self, song_id: &str, owner_id: &str, cover_path: &str) -> Result<Option<String>> {
        let conn = self.conn.lock().unwrap();
        let existing: Option<Option<String>> = conn
            .query_row(
                "SELECT cover_token FROM user_songs WHERE id = ?1 AND owner_id = ?2",
                params![song_id, owner_id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(maybe_token) = existing else {
            return Ok(None);
        };
        let token = maybe_token
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple()));
        conn.execute(
            "UPDATE user_songs SET cover_path = ?1, cover_token = ?2 WHERE id = ?3 AND owner_id = ?4",
            params![cover_path, &token, song_id, owner_id],
        )?;
        Ok(Some(cover_url_for(&token, cover_path)))
    }

    pub fn list_songs_missing_cover(&self) -> Result<Vec<(String, String, String, String, String)>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, owner_id, title, style, prompt_description FROM user_songs
             WHERE cover_path IS NULL OR cover_path = '' OR cover_token IS NULL OR cover_token = ''
             ORDER BY created_at DESC",
        )?;
        let rows = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn resolve_cover_token(&self, raw_token: &str) -> Result<Option<(String, PathBuf)>> {
        let trimmed = raw_token.trim();
        let token = [".png", ".jpg", ".jpeg", ".webp", ".svg"]
            .iter()
            .find_map(|ext| trimmed.strip_suffix(ext))
            .unwrap_or(trimmed);
        if token.is_empty() || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Ok(None);
        }
        let conn = self.conn.lock().unwrap();
        let row: Option<(String, String)> = conn
            .query_row(
                "SELECT title, cover_path FROM user_songs WHERE cover_token = ?1 AND cover_path IS NOT NULL",
                params![token],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((title, path_str)) = row else {
            return Ok(None);
        };
        let path = PathBuf::from(&path_str);
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_else(|| "svg".to_string());
        let slug: String = title
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let slug = slug.trim_matches('-');
        let fname = if slug.is_empty() {
            format!("werrozan-cover.{ext}")
        } else {
            format!("{slug}-cover.{ext}")
        };
        Ok(Some((fname, path)))
    }

    pub fn resolve_share_token(&self, raw_token: &str) -> Result<Option<(String, PathBuf)>> {
        let token = raw_token
            .trim()
            .strip_suffix(".flac")
            .or_else(|| raw_token.trim().strip_suffix(".wav"))
            .unwrap_or(raw_token.trim());
        if token.is_empty() || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Ok(None);
        }
        let _ = self.purge_expired_koma_variants();
        let conn = self.conn.lock().unwrap();
        if let Some((title, fmt, path)) = conn
            .query_row(
                "SELECT title, format, file_path FROM user_songs WHERE share_token = ?1",
                params![token],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)),
            )
            .optional()?
        {
            let slug: String = title
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
                .collect();
            let slug = slug.trim_matches('-');
            let fname = if slug.is_empty() {
                format!("werrozan-track.{fmt}")
            } else {
                format!("{slug}.{fmt}")
            };
            return Ok(Some((fname, PathBuf::from(path))));
        }
        if let Some((makam_id, path)) = conn
            .query_row(
                "SELECT makam_id, file_path FROM user_koma_variants WHERE share_token = ?1",
                params![token],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?
        {
            return Ok(Some((format!("werrozan-{makam_id}.flac"), PathBuf::from(path))));
        }
        Ok(None)
    }
}

pub async fn delete_user_library_song(
    Extension(principal): Extension<AuthPrincipal>,
    AxumPath(song_id): AxumPath<String>,
) -> Result<Json<Value>, (StatusCode, Json<ApiError>)> {
    let store = require_store()?;
    let (owner_id, _, _) = principal_owner_info(&principal);
    let deleted = store
        .delete_user_song(&song_id, &owner_id)
        .map_err(|e| api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    if !deleted {
        return Err(api_error(StatusCode::NOT_FOUND, "Şarkı bulunamadı veya size ait değil.".into()));
    }
    Ok(Json(json!({ "ok": true, "deleted_id": song_id })))
}

pub async fn share_media_file(
    AxumPath(token): AxumPath<String>,
    request: Request,
) -> Result<Response, (StatusCode, Json<ApiError>)> {
    let store = require_store()?;
    let Some((filename, path)) = store
        .resolve_share_token(&token)
        .map_err(|e| api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    else {
        return Err(api_error(StatusCode::NOT_FOUND, "Paylaşım bağlantısı bulunamadı.".into()));
    };
    if !path.is_file() {
        return Err(api_error(StatusCode::NOT_FOUND, "Ses dosyası diskte bulunamadı.".into()));
    }
    let mut resp = ServeFile::new(&path).oneshot(request).await.into_response();
    if let Ok(val) = header::HeaderValue::from_str(&format!("inline; filename=\"{filename}\"")) {
        resp.headers_mut().insert(header::CONTENT_DISPOSITION, val);
    }
    Ok(resp)
}

pub async fn share_cover_file(
    AxumPath(token): AxumPath<String>,
    request: Request,
) -> Result<Response, (StatusCode, Json<ApiError>)> {
    let store = require_store()?;
    let Some((filename, path)) = store
        .resolve_cover_token(&token)
        .map_err(|e| api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    else {
        return Err(api_error(StatusCode::NOT_FOUND, "Kapak görseli bulunamadı.".into()));
    };
    if !path.is_file() {
        return Err(api_error(StatusCode::NOT_FOUND, "Kapak dosyası diskte bulunamadı.".into()));
    }
    let mut resp = ServeFile::new(&path).oneshot(request).await.into_response();
    if path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("svg"))
    {
        resp.headers_mut().insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static("image/svg+xml; charset=utf-8"),
        );
    }
    if let Ok(val) = header::HeaderValue::from_str(&format!("inline; filename=\"{filename}\"")) {
        resp.headers_mut().insert(header::CONTENT_DISPOSITION, val);
    }
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("public, max-age=86400"),
    );
    Ok(resp)
}

// ---------- B2B Partner API (Multi-Tenant, Usage Metering & HMAC Webhooks) ----------

#[derive(Debug, Clone, Serialize)]
pub struct AuthenticatedPartner {
    pub id: String,
    pub name: String,
    pub key_prefix: String,
    pub webhook_url: Option<String>,
    pub webhook_secret: String,
    pub revenue_share_pct: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct PartnerRecord {
    pub id: String,
    pub name: String,
    pub key_prefix: String,
    pub webhook_url: Option<String>,
    pub revenue_share_pct: f64,
    pub active: bool,
    pub created_at: i64,
    pub last_used_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PartnerUsageRow {
    pub id: i64,
    pub partner_id: String,
    pub external_user_id: Option<String>,
    pub job_id: Option<String>,
    pub event_type: String,
    pub duration_seconds: f64,
    pub steps: i64,
    pub makam: Option<String>,
    pub status: String,
    pub created_at: i64,
}

#[derive(Debug, Clone)]
struct PendingPartnerWebhook {
    partner_id: String,
    external_user_id: Option<String>,
    webhook_url: Option<String>,
    webhook_secret: String,
}

fn partner_webhooks() -> &'static Mutex<HashMap<String, PendingPartnerWebhook>> {
    static HOOKS: OnceLock<Mutex<HashMap<String, PendingPartnerWebhook>>> = OnceLock::new();
    HOOKS.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn register_partner_job_webhook(
    job_id: &str,
    partner_id: &str,
    external_user_id: Option<String>,
    webhook_url: Option<String>,
    webhook_secret: String,
) {
    let mut map = partner_webhooks().lock().unwrap_or_else(|p| p.into_inner());
    map.insert(
        job_id.to_string(),
        PendingPartnerWebhook {
            partner_id: partner_id.to_string(),
            external_user_id,
            webhook_url,
            webhook_secret,
        },
    );
}

fn hmac_sha256_hex(secret: &[u8], data: &[u8]) -> String {
    let mut key_block = [0u8; 64];
    if secret.len() > 64 {
        let mut h = Sha256::new();
        h.update(secret);
        key_block[..32].copy_from_slice(&h.finalize());
    } else {
        key_block[..secret.len()].copy_from_slice(secret);
    }
    let mut o_pad = [0x5cu8; 64];
    let mut i_pad = [0x36u8; 64];
    for i in 0..64 {
        o_pad[i] ^= key_block[i];
        i_pad[i] ^= key_block[i];
    }
    let mut inner = Sha256::new();
    inner.update(&i_pad);
    inner.update(data);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(&o_pad);
    outer.update(&inner_hash);
    outer.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

pub fn notify_partner_job_done(
    job_id: &str,
    status: &str,
    title: Option<&str>,
    duration_seconds: f64,
    audio_url: Option<&str>,
    error_message: Option<&str>,
) {
    if let Some(store) = global() {
        let _ = store.mark_partner_job_status(job_id, status, duration_seconds);
    }
    let pending = {
        let mut map = partner_webhooks().lock().unwrap_or_else(|p| p.into_inner());
        map.remove(job_id)
    };
    let Some(hook) = pending else {
        return;
    };
    let Some(url) = hook.webhook_url.filter(|u| u.starts_with("https://") || u.starts_with("http://")) else {
        return;
    };
    let payload = json!({
        "event": if status == "completed" { "job.completed" } else { "job.failed" },
        "partner_id": hook.partner_id,
        "external_user_id": hook.external_user_id,
        "job_id": job_id,
        "status": status,
        "title": title,
        "duration_seconds": duration_seconds,
        "audio_url": audio_url,
        "error": error_message,
        "timestamp": now_unix(),
    });
    let body = payload.to_string();
    let sig = format!("sha256={}", hmac_sha256_hex(hook.webhook_secret.as_bytes(), body.as_bytes()));
    tokio::spawn(async move {
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(12))
            .build();
        if let Ok(c) = client {
            let _ = c
                .post(&url)
                .header("Content-Type", "application/json")
                .header("X-WerrOzan-Signature", sig)
                .body(body)
                .send()
                .await;
        }
    });
}

impl AuthStore {
    pub fn upsert_partner(
        &self,
        id: &str,
        name: &str,
        webhook_url: Option<&str>,
        revenue_share_pct: f64,
    ) -> Result<(PartnerRecord, String, String)> {
        let clean_id: String = id
            .trim()
            .to_lowercase()
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
            .take(48)
            .collect();
        if clean_id.is_empty() {
            anyhow::bail!("Geçerli bir partner kimliği (id) girin.");
        }
        let clean_name = sanitize_text_field(name, 80);
        let raw_key = format!("woz_partner_{}{}", Uuid::new_v4().simple(), &Uuid::new_v4().simple().to_string()[..12]);
        let key_hash = sha256_hex(&raw_key);
        let key_prefix = raw_key.chars().take(18).collect::<String>();
        let webhook_secret = format!("whsec_{}", Uuid::new_v4().simple());
        let now = now_unix();
        let clean_wh = webhook_url.map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);

        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO partners (id, name, key_hash, key_prefix, webhook_url, webhook_secret, revenue_share_pct, active, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1, ?8)
             ON CONFLICT(id) DO UPDATE SET
               name = excluded.name,
               key_hash = excluded.key_hash,
               key_prefix = excluded.key_prefix,
               webhook_url = COALESCE(excluded.webhook_url, partners.webhook_url),
               webhook_secret = excluded.webhook_secret,
               revenue_share_pct = excluded.revenue_share_pct,
               active = 1",
            params![&clean_id, &clean_name, &key_hash, &key_prefix, &clean_wh, &webhook_secret, revenue_share_pct, now],
        )?;
        let rec = PartnerRecord {
            id: clean_id,
            name: clean_name,
            key_prefix,
            webhook_url: clean_wh,
            revenue_share_pct,
            active: true,
            created_at: now,
            last_used_at: None,
        };
        Ok((rec, raw_key, webhook_secret))
    }

    pub fn verify_partner_key(&self, raw_key: &str) -> Option<AuthenticatedPartner> {
        if !raw_key.starts_with("woz_partner_") {
            return None;
        }
        let hash = sha256_hex(raw_key);
        let conn = self.conn.lock().unwrap();
        let row: Option<AuthenticatedPartner> = conn
            .query_row(
                "SELECT id, name, key_prefix, webhook_url, webhook_secret, revenue_share_pct
                 FROM partners WHERE key_hash = ?1 AND active = 1",
                params![&hash],
                |r| {
                    Ok(AuthenticatedPartner {
                        id: r.get(0)?,
                        name: r.get(1)?,
                        key_prefix: r.get(2)?,
                        webhook_url: r.get(3)?,
                        webhook_secret: r.get(4)?,
                        revenue_share_pct: r.get(5)?,
                    })
                },
            )
            .optional()
            .ok()
            .flatten();
        if let Some(ref p) = row {
            let _ = conn.execute("UPDATE partners SET last_used_at = ?1 WHERE id = ?2", params![now_unix(), &p.id]);
        }
        row
    }

    pub fn get_partner(&self, partner_id: &str) -> Option<AuthenticatedPartner> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT id, name, key_prefix, webhook_url, webhook_secret, revenue_share_pct
             FROM partners WHERE id = ?1 AND active = 1",
            params![partner_id],
            |r| {
                Ok(AuthenticatedPartner {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    key_prefix: r.get(2)?,
                    webhook_url: r.get(3)?,
                    webhook_secret: r.get(4)?,
                    revenue_share_pct: r.get(5)?,
                })
            },
        )
        .optional()
        .ok()
        .flatten()
    }

    pub fn list_partners(&self) -> Result<Vec<PartnerRecord>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, name, key_prefix, webhook_url, revenue_share_pct, active, created_at, last_used_at
             FROM partners ORDER BY created_at DESC",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok(PartnerRecord {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    key_prefix: r.get(2)?,
                    webhook_url: r.get(3)?,
                    revenue_share_pct: r.get(4)?,
                    active: r.get::<_, i64>(5)? != 0,
                    created_at: r.get(6)?,
                    last_used_at: r.get(7)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn update_partner_webhook(&self, partner_id: &str, webhook_url: Option<&str>) -> Result<()> {
        let clean = webhook_url.map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
        let conn = self.conn.lock().unwrap();
        conn.execute("UPDATE partners SET webhook_url = ?1 WHERE id = ?2", params![&clean, partner_id])?;
        Ok(())
    }

    pub fn record_partner_usage(
        &self,
        partner_id: &str,
        external_user_id: Option<&str>,
        job_id: Option<&str>,
        event_type: &str,
        duration_seconds: f64,
        steps: i64,
        makam: Option<&str>,
        status: &str,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO partner_usage_ledger (partner_id, external_user_id, job_id, event_type, duration_seconds, steps, makam, status, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![partner_id, external_user_id, job_id, event_type, duration_seconds, steps, makam, status, now_unix()],
        )?;
        Ok(())
    }

    pub fn mark_partner_job_status(&self, job_id: &str, status: &str, duration_seconds: f64) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE partner_usage_ledger SET status = ?1, duration_seconds = ?2 WHERE job_id = ?3",
            params![status, duration_seconds, job_id],
        )?;
        Ok(())
    }

    pub fn partner_usage_report(&self, partner_id: &str, limit: usize) -> Result<Value> {
        let conn = self.conn.lock().unwrap();
        let (total_events, completed_jobs, total_seconds): (i64, i64, f64) = conn.query_row(
            "SELECT COUNT(*),
                    COALESCE(SUM(CASE WHEN status = 'completed' THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN status = 'completed' THEN duration_seconds ELSE 0.0 END), 0.0)
             FROM partner_usage_ledger WHERE partner_id = ?1",
            params![partner_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        let mut stmt = conn.prepare(
            "SELECT id, partner_id, external_user_id, job_id, event_type, duration_seconds, steps, makam, status, created_at
             FROM partner_usage_ledger WHERE partner_id = ?1 ORDER BY id DESC LIMIT ?2",
        )?;
        let items: Vec<PartnerUsageRow> = stmt
            .query_map(params![partner_id, limit as i64], |r| {
                Ok(PartnerUsageRow {
                    id: r.get(0)?,
                    partner_id: r.get(1)?,
                    external_user_id: r.get(2)?,
                    job_id: r.get(3)?,
                    event_type: r.get(4)?,
                    duration_seconds: r.get(5)?,
                    steps: r.get(6)?,
                    makam: r.get(7)?,
                    status: r.get(8)?,
                    created_at: r.get(9)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(json!({
            "ok": true,
            "partner_id": partner_id,
            "summary": {
                "total_events": total_events,
                "completed_jobs": completed_jobs,
                "completed_duration_seconds": total_seconds,
            },
            "items": items,
        }))
    }
}

#[derive(Debug, Deserialize)]
pub struct UpsertPartnerRequest {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub webhook_url: Option<String>,
    #[serde(default)]
    pub revenue_share_pct: f64,
}

#[derive(Debug, Deserialize)]
pub struct UpdatePartnerWebhookRequest {
    pub webhook_url: Option<String>,
}

pub async fn admin_upsert_partner(
    Json(body): Json<UpsertPartnerRequest>,
) -> Result<Json<Value>, (StatusCode, Json<ApiError>)> {
    let store = require_store()?;
    let (rec, raw_key, wh_secret) = store
        .upsert_partner(&body.id, &body.name, body.webhook_url.as_deref(), body.revenue_share_pct)
        .map_err(|e| api_error(StatusCode::BAD_REQUEST, e.to_string()))?;
    Ok(Json(json!({
        "ok": true,
        "partner": rec,
        "issued_key_once": raw_key,
        "webhook_secret": wh_secret,
    })))
}

pub async fn admin_list_partners() -> Result<Json<Value>, (StatusCode, Json<ApiError>)> {
    let store = require_store()?;
    let partners = store.list_partners().map_err(|e| api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(json!({ "ok": true, "partners": partners })))
}

pub async fn partner_me(
    principal: Option<Extension<AuthPrincipal>>,
) -> Result<Json<Value>, (StatusCode, Json<ApiError>)> {
    let store = require_store()?;
    let Some(Extension(p)) = principal else {
        return Err(api_error(StatusCode::UNAUTHORIZED, "Kimlik doğrulama gerekli.".into()));
    };
    let Some(pid) = p.partner_id.as_deref() else {
        return Err(api_error(StatusCode::FORBIDDEN, "Bu uç nokta yalnızca B2B Partner anahtarları içindir.".into()));
    };
    let Some(partner) = store.get_partner(pid) else {
        return Err(api_error(StatusCode::NOT_FOUND, "Partner kaydı bulunamadı.".into()));
    };
    Ok(Json(json!({
        "ok": true,
        "partner_id": partner.id,
        "name": partner.name,
        "key_prefix": partner.key_prefix,
        "webhook_url": partner.webhook_url,
        "revenue_share_pct": partner.revenue_share_pct,
        "max_concurrent_jobs": 5,
        "max_library_songs": MAX_PARTNER_SONGS,
    })))
}

pub async fn partner_usage(
    principal: Option<Extension<AuthPrincipal>>,
) -> Result<Json<Value>, (StatusCode, Json<ApiError>)> {
    let store = require_store()?;
    let Some(Extension(p)) = principal else {
        return Err(api_error(StatusCode::UNAUTHORIZED, "Kimlik doğrulama gerekli.".into()));
    };
    let Some(pid) = p.partner_id.as_deref() else {
        return Err(api_error(StatusCode::FORBIDDEN, "Bu uç nokta yalnızca B2B Partner anahtarları içindir.".into()));
    };
    let report = store
        .partner_usage_report(pid, 100)
        .map_err(|e| api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(report))
}

pub async fn partner_update_webhook(
    principal: Option<Extension<AuthPrincipal>>,
    Json(body): Json<UpdatePartnerWebhookRequest>,
) -> Result<Json<Value>, (StatusCode, Json<ApiError>)> {
    let store = require_store()?;
    let Some(Extension(p)) = principal else {
        return Err(api_error(StatusCode::UNAUTHORIZED, "Kimlik doğrulama gerekli.".into()));
    };
    let Some(pid) = p.partner_id.as_deref() else {
        return Err(api_error(StatusCode::FORBIDDEN, "Bu uç nokta yalnızca B2B Partner anahtarları içindir.".into()));
    };
    store
        .update_partner_webhook(pid, body.webhook_url.as_deref())
        .map_err(|e| api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(Json(json!({ "ok": true, "partner_id": pid, "webhook_url": body.webhook_url })))
}

fn map_public_song_row(row: &rusqlite::Row, voter_param: &str) -> rusqlite::Result<PublicSongItem> {
    let author_raw: String = row.get(2)?;
    let email_raw: Option<String> = row.get(3)?;
    let format: String = row.get(11)?;
    let share_token: String = row.get(12)?;
    let cover_path: Option<String> = row.get(13)?;
    let cover_token: Option<String> = row.get(14)?;
    let cover_url = match (cover_token.as_deref(), cover_path.as_deref()) {
        (Some(tok), Some(cp)) if !tok.is_empty() && !cp.is_empty() => Some(cover_url_for(tok, cp)),
        _ => None,
    };
    let liked_int: i64 = row.get(17)?;
    Ok(PublicSongItem {
        id: row.get(0)?,
        title: row.get(1)?,
        author_name: mask_author_name(Some(&author_raw), email_raw.as_deref()),
        style: row.get(4)?,
        lyrics: row.get(5)?,
        prompt_description: row.get(6)?,
        locale: row.get(7)?,
        cot: row.get(8)?,
        steps: row.get(9)?,
        duration_seconds: row.get(10)?,
        format: format.clone(),
        audio_url: share_url_for(&share_token, &format),
        cover_url,
        likes_count: row.get(15)?,
        created_at: row.get(16)?,
        liked_by_me: liked_int != 0 && !voter_param.is_empty(),
        koma_variants: Vec::new(),
    })
}

fn hydrate_public_koma_variants(conn: &Connection, items: &mut [PublicSongItem]) -> Result<()> {
    let mut vstmt = conn.prepare(
        "SELECT makam_id, makam_name, strength, share_token
         FROM user_koma_variants WHERE song_id = ?1 ORDER BY created_at ASC",
    )?;
    for item in items {
        let vars = vstmt
            .query_map(params![&item.id], |row| {
                let share_token: String = row.get(3)?;
                Ok(PublicKomaVariant {
                    makam_id: row.get(0)?,
                    makam_name: row.get(1)?,
                    strength: row.get(2)?,
                    share_url: share_url_for(&share_token, "flac"),
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        item.koma_variants = vars;
    }
    Ok(())
}

fn ensure_user_playlist_tx(
    tx: &rusqlite::Transaction<'_>,
    owner_id: &str,
    default_name: Option<&str>,
) -> Result<UserPlaylistMeta> {
    if let Some(meta) = tx
        .query_row(
            "SELECT id, name, created_at, updated_at FROM user_playlists WHERE owner_id = ?1",
            params![owner_id],
            |row| {
                Ok(UserPlaylistMeta {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    created_at: row.get(2)?,
                    updated_at: row.get(3)?,
                })
            },
        )
        .optional()?
    {
        return Ok(meta);
    }
    let id = format!("pl_{}", Uuid::new_v4().simple());
    let name = default_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Listem")
        .chars()
        .take(80)
        .collect::<String>();
    let now = now_unix();
    tx.execute(
        "INSERT INTO user_playlists (id, owner_id, name, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![&id, owner_id, &name, now, now],
    )?;
    Ok(UserPlaylistMeta {
        id,
        name,
        created_at: now,
        updated_at: now,
    })
}

fn get_user_playlist_conn(
    conn: &Connection,
    owner_id: &str,
    voter_param: &str,
) -> Result<UserPlaylistView> {
    let playlist: Option<UserPlaylistMeta> = conn
        .query_row(
            "SELECT id, name, created_at, updated_at FROM user_playlists WHERE owner_id = ?1",
            params![owner_id],
            |row| {
                Ok(UserPlaylistMeta {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    created_at: row.get(2)?,
                    updated_at: row.get(3)?,
                })
            },
        )
        .optional()?;
    let Some(pl) = playlist else {
        return Ok(UserPlaylistView {
            playlist: None,
            items: Vec::new(),
        });
    };
    let mut stmt = conn.prepare(
        "SELECT s.id, s.title, COALESCE(u.name, ''), COALESCE(NULLIF(s.owner_email, ''), u.email),
                s.style, s.lyrics, s.prompt_description, s.locale, s.cot, s.steps,
                s.duration_seconds, s.format, s.share_token, s.cover_path, s.cover_token,
                s.likes_count, s.created_at,
                EXISTS(SELECT 1 FROM song_likes l WHERE l.song_id = s.id AND l.voter_key = ?1)
         FROM user_playlist_items pi
         JOIN user_songs s ON s.id = pi.song_id
         LEFT JOIN users u ON u.id = s.owner_id
         WHERE pi.playlist_id = ?2
         ORDER BY pi.position ASC, pi.added_at ASC",
    )?;
    let mut items = stmt
        .query_map(params![voter_param, &pl.id], |row| {
            map_public_song_row(row, voter_param)
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(stmt);
    hydrate_public_koma_variants(conn, &mut items)?;
    Ok(UserPlaylistView {
        playlist: Some(pl),
        items,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn email_validation_and_registration_create_no_key_until_approved() {
        assert!(normalize_and_validate_email("User@Example.COM").is_ok());
        assert_eq!(normalize_and_validate_email(" User@Example.COM ").unwrap(), "user@example.com");
        assert!(normalize_and_validate_email("bad\r\n@example.com").is_err());
        assert!(normalize_and_validate_email("noatsign.com").is_err());

        let tmp = tempfile::tempdir().unwrap();
        let store = AuthStore::open(&tmp.path().join("membership.sqlite")).unwrap();

        let reg = store
            .register_applicant("ozan.test@example.com", "Ozan", "Makam test", "127.0.0.1")
            .unwrap();
        assert!(reg.approval_token.is_some());

        // Pending user has NO API key
        let st = store.status_by_request_token(&reg.request_token).unwrap().unwrap();
        assert_eq!(st.status, "pending");
        assert!(st.key_prefix.is_none());

        // Rejecting creates NO key and blocks authentication
        let rej = store
            .register_applicant("reject.me@example.com", "Red", "", "127.0.0.2")
            .unwrap();
        let rej_res = store
            .decide_by_token(rej.approval_token.as_ref().unwrap(), false, "no")
            .unwrap();
        assert_eq!(rej_res.user.status, "rejected");
        assert!(rej_res.issued_raw_key.is_none());
        assert!(rej_res.user.key_prefix.is_none());

        // Approving generates woz_ key hashed in DB, active immediately, and revocable
        let app_res = store
            .decide_by_token(reg.approval_token.as_ref().unwrap(), true, "welcome")
            .unwrap();
        assert_eq!(app_res.user.status, "approved");
        let raw_key = app_res.issued_raw_key.expect("approved user receives key");
        assert!(raw_key.starts_with("woz_"));
        let member = store.verify_active_key(&raw_key).expect("active key authenticates");
        assert_eq!(member.email, "ozan.test@example.com");

        // Second reuse of same single-use approval token fails
        assert!(store
            .decide_by_token(reg.approval_token.as_ref().unwrap(), true, "replay")
            .is_err());

        // Revoking immediately invalidates key
        let revoked = store.revoke_user(&app_res.user.id, "admin").unwrap();
        assert_eq!(revoked.status, "revoked");
        assert!(store.verify_active_key(&raw_key).is_none());
    }

    #[test]
    fn user_song_quota_evicts_oldest_and_koma_variants_are_unique_per_makam() {
        let tmp = tempfile::tempdir().unwrap();
        let store = AuthStore::open(&tmp.path().join("membership.sqlite")).unwrap();

        // Create 21 songs for user-a; oldest (#1) must be evicted and #2..#21 kept
        for i in 1..=(MAX_USER_SONGS + 1) {
            let fpath = tmp.path().join(format!("song-{i}.flac"));
            std::fs::write(&fpath, format!("audio-{i}")).unwrap();
            store
                .record_user_song(NewUserSong {
                    id: format!("song-{i}"),
                    owner_id: "user-a".into(),
                    owner_email: Some("a@example.com".into()),
                    title: format!("Parca {i}"),
                    style: "Turkish folk".into(),
                    lyrics: "Soz".into(),
                    prompt_description: "Deneme".into(),
                    locale: "tr".into(),
                    cot: "full".into(),
                    steps: 16,
                    duration_seconds: 30.0,
                    format: "flac".into(),
                    library_song_id: format!("lib-{i}"),
                    file_path: fpath.to_string_lossy().into_owned(),
                })
                .unwrap();
        }

        let songs = store.list_user_songs("user-a").unwrap();
        assert_eq!(songs.len(), MAX_USER_SONGS);
        assert!(!songs.iter().any(|s| s.id == "song-1"));
        assert!(songs.iter().any(|s| s.id == "song-2"));
        assert!(songs.iter().any(|s| s.id == "song-21"));
        assert!(!tmp.path().join("song-1.flac").exists());

        // User B cannot see or delete User A's songs
        assert!(store.list_user_songs("user-b").unwrap().is_empty());
        assert!(!store.delete_user_song("song-21", "user-b").unwrap());

        // Upserting kurdi twice keeps 1 kurdi; adding ussak + huseyni keeps 3 total
        for (makam, name, idx) in [("kurdi", "Kürdî", 1), ("kurdi", "Kürdî", 2), ("ussak", "Uşşak", 1), ("huseyni", "Hüseynî", 1)] {
            let vpath = tmp.path().join(format!("song-21-{makam}-{idx}.flac"));
            std::fs::write(&vpath, b"koma").unwrap();
            store
                .upsert_koma_variant(NewKomaVariant {
                    song_id: "song-21".into(),
                    owner_id: "user-a".into(),
                    makam_id: makam.into(),
                    makam_name: name.into(),
                    strength: 0.85,
                    file_path: vpath.to_string_lossy().into_owned(),
                    peaks_shifted: 120,
                    mean_cent_correction: 11.4,
                })
                .unwrap();
        }

        let updated = store.get_user_song_for_owner("song-21", "user-a").unwrap().unwrap();
        assert_eq!(updated.koma_variants.len(), 3);
        assert_eq!(updated.koma_variants.iter().filter(|v| v.makam_id == "kurdi").count(), 1);

        // Backdate one variant past KOMA_TTL_SECS (30 min) and verify purge removes DB row + file
        {
            let conn = store.conn.lock().unwrap();
            let expired_ts = now_unix() - KOMA_TTL_SECS - 5;
            conn.execute(
                "UPDATE user_koma_variants SET created_at = ?1 WHERE song_id = 'song-21' AND makam_id = 'ussak'",
                params![expired_ts],
            )
            .unwrap();
        }
        assert_eq!(store.purge_expired_koma_variants().unwrap(), 1);
        assert!(!tmp.path().join("song-21-ussak-1.flac").exists());
        let after_purge = store.get_user_song_for_owner("song-21", "user-a").unwrap().unwrap();
        assert_eq!(after_purge.koma_variants.len(), 2);

        // Public playlist sorting (likes_count DESC, created_at DESC), masking, paging, and toggle_song_like dedup
        let p1 = store.list_public_songs(1, 25, "popular", None, Some("anon:v1")).unwrap();
        assert_eq!(p1.total, MAX_USER_SONGS);
        assert_eq!(p1.items[0].id, format!("song-{}", MAX_USER_SONGS + 1), "newest song should be first when all have 0 likes");
        assert!(!p1.items[0].author_name.contains('@'), "author_name must be masked: {}", p1.items[0].author_name);

        // Like song-2 and song-5 once; trying again toggles (removes) rather than double-counting
        let (c2, l2) = store.toggle_song_like("song-2", "anon:v1").unwrap();
        assert_eq!((c2, l2), (1, true));
        let (c2_b, l2_b) = store.toggle_song_like("song-2", "anon:v2").unwrap();
        assert_eq!((c2_b, l2_b), (2, true));
        // Duplicate toggle from anon:v1 unlikes
        let (c2_u, l2_u) = store.toggle_song_like("song-2", "anon:v1").unwrap();
        assert_eq!((c2_u, l2_u), (1, false));

        // Give song-5 1 like as well (song-5 is newer than song-2)
        let (c5, l5) = store.toggle_song_like("song-5", "anon:v3").unwrap();
        assert_eq!((c5, l5), (1, true));

        let pop = store.list_public_songs(1, 25, "popular", None, Some("anon:v2")).unwrap();
        assert_eq!(pop.items[0].id, "song-5", "tie on likes_count=1 must put newer song-5 before song-2");
        assert_eq!(pop.items[1].id, "song-2");
        assert!(pop.items[1].liked_by_me);
        assert!(!pop.items[0].liked_by_me);
        assert_eq!(pop.items[2].id, format!("song-{}", MAX_USER_SONGS + 1), "0-like songs follow liked songs in newest-first order");

        // Pagination check (limit=4 across MAX_USER_SONGS songs)
        let paged = store.list_public_songs(2, 4, "newest", None, None).unwrap();
        assert_eq!(paged.total_pages, (MAX_USER_SONGS + 3) / 4);
        assert_eq!(paged.items.len(), 4);
    }
}
