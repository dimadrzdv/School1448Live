//! Admin access by secret code: Argon2id hash, rate-limited login, server-side sessions.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use argon2::password_hash::phc::PasswordHash;
use argon2::password_hash::{PasswordHasher, PasswordVerifier};
use argon2::Argon2;
use axum::extract::FromRequestParts;
use axum::http::header::{COOKIE, ORIGIN};
use axum::http::request::Parts;
use axum::http::{HeaderMap, Method};
use sha2::{Digest, Sha256};

use crate::api::{ApiError, AppState};
use crate::db;
use crate::util::{ip_bucket, is_local_ip, now_ms, secret_token};

pub const COOKIE_NAME: &str = "sl_admin";
pub const SESSION_TTL: Duration = Duration::from_secs(12 * 3600);

const WINDOW: Duration = Duration::from_secs(15 * 60);
const MAX_PER_IP: usize = 5;
const MAX_GLOBAL: usize = 50;
/// Addresses with a recent successful login skip the global limit.
const TRUSTED_FOR: Duration = Duration::from_secs(30 * 24 * 3600);
/// Argon2 needs ~19 MiB per check; this bounds memory and the guessing rate.
const MAX_PARALLEL_VERIFY: usize = 2;

pub fn hash_code(code: &str) -> Result<String> {
    Argon2::default()
        .hash_password(code.as_bytes())
        .map(|h| h.to_string())
        .map_err(|e| anyhow!("argon2: {e}"))
}

pub fn is_valid_hash(hash: &str) -> bool {
    PasswordHash::new(hash).is_ok()
}

pub fn verify_code(hash: &str, code: &str) -> bool {
    let Ok(parsed) = PasswordHash::new(hash) else {
        return false;
    };
    Argon2::default().verify_password(code.as_bytes(), &parsed).is_ok()
}

pub fn token_hash(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

/// Login attempts per client (IPv6: per /64) and in total, in a sliding window.
///
/// An attempt is reserved before the code is checked, so parallel requests cannot
/// slip past the limit while Argon2 runs. The global limit (against distributed
/// guessing) does not apply to the local network or to addresses that logged in
/// successfully recently, so outsiders cannot lock the administration out.
pub struct LoginLimiter {
    inner: Mutex<LimiterState>,
    verify: tokio::sync::Semaphore,
}

impl Default for LoginLimiter {
    fn default() -> Self {
        LoginLimiter { inner: Mutex::default(), verify: tokio::sync::Semaphore::new(MAX_PARALLEL_VERIFY) }
    }
}

#[derive(Default)]
struct LimiterState {
    per_ip: HashMap<IpAddr, Vec<Instant>>,
    global: Vec<Instant>,
    trusted: HashMap<IpAddr, Instant>,
}

/// A reserved attempt; pass it back to [`LoginLimiter::success`] if the code was right.
pub struct Attempt {
    at: Instant,
    global: bool,
}

impl LoginLimiter {
    /// Reserves an attempt, or returns seconds to wait if the client is blocked.
    pub fn begin(&self, ip: IpAddr) -> Result<Attempt, u64> {
        let key = ip_bucket(ip);
        let mut s = self.inner.lock().unwrap();
        let now = Instant::now();
        s.global.retain(|t| now.duration_since(*t) < WINDOW);
        s.per_ip.retain(|_, v| {
            v.retain(|t| now.duration_since(*t) < WINDOW);
            !v.is_empty()
        });
        s.trusted.retain(|_, t| now.duration_since(*t) < TRUSTED_FOR);

        let wait = |first: Instant| WINDOW.saturating_sub(now.duration_since(first)).as_secs().max(1);
        if let Some(list) = s.per_ip.get(&key)
            && list.len() >= MAX_PER_IP
        {
            return Err(wait(list[0]));
        }
        let global = !is_local_ip(ip) && !s.trusted.contains_key(&key);
        if global && s.global.len() >= MAX_GLOBAL {
            return Err(wait(s.global[0]));
        }
        s.per_ip.entry(key).or_default().push(now);
        if global {
            s.global.push(now);
        }
        Ok(Attempt { at: now, global })
    }

    /// The code was right: the attempt is not counted and the address is trusted.
    pub fn success(&self, ip: IpAddr, attempt: Attempt) {
        let key = ip_bucket(ip);
        let mut s = self.inner.lock().unwrap();
        s.per_ip.remove(&key);
        if attempt.global
            && let Some(i) = s.global.iter().position(|t| *t == attempt.at)
        {
            s.global.remove(i);
        }
        s.trusted.insert(key, Instant::now());
    }

    /// Waits for a free Argon2 slot.
    pub async fn verify_slot(&self) -> tokio::sync::SemaphorePermit<'_> {
        self.verify.acquire().await.expect("semaphore is never closed")
    }
}

/// Creates a session and returns the `Set-Cookie` value.
pub async fn create_session(db: &db::Db, secure: bool) -> Result<String> {
    let token = secret_token();
    db::insert_session(db, &token_hash(&token), now_ms() + SESSION_TTL.as_millis() as i64).await?;
    Ok(session_cookie(&token, SESSION_TTL.as_secs(), secure))
}

pub fn session_cookie(value: &str, max_age: u64, secure: bool) -> String {
    format!(
        "{COOKIE_NAME}={value}; Path=/api; HttpOnly; SameSite=Strict; Max-Age={max_age}{}",
        if secure { "; Secure" } else { "" }
    )
}

pub fn cookie_token(headers: &HeaderMap) -> Option<String> {
    headers
        .get_all(COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|kv| kv.trim().split_once('='))
        .find(|(k, _)| *k == COOKIE_NAME)
        .map(|(_, v)| v.to_string())
}

/// Extractor that only succeeds for requests with a valid admin session.
/// Mutating requests must also come from an allowed origin.
pub struct Admin {
    pub token_hash: String,
}

impl FromRequestParts<AppState> for Admin {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        if parts.method != Method::GET && parts.method != Method::HEAD {
            check_origin(&parts.headers, &state.config.allowed_origins)?;
        }
        let token = cookie_token(&parts.headers).ok_or(ApiError::Unauthorized)?;
        let hash = token_hash(&token);
        if db::session_valid(&state.db, &hash).await? {
            Ok(Admin { token_hash: hash })
        } else {
            Err(ApiError::Unauthorized)
        }
    }
}

pub fn check_origin(headers: &HeaderMap, allowed: &[String]) -> Result<(), ApiError> {
    if allowed.is_empty() {
        return Ok(());
    }
    match headers.get(ORIGIN).and_then(|v| v.to_str().ok()) {
        Some(origin) if allowed.iter().any(|a| a == origin) => Ok(()),
        // Same-origin fetches from older Safari may omit Origin on non-CORS requests;
        // SameSite=Strict on the cookie still blocks cross-site use.
        None => Ok(()),
        Some(_) => Err(ApiError::Forbidden("Запрос с чужого сайта")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_and_verify() {
        let h = hash_code("школа-1448").unwrap();
        assert!(verify_code(&h, "школа-1448"));
        assert!(!verify_code(&h, "school-1448"));
        assert!(!verify_code("garbage", "x"));
    }

    #[test]
    fn limiter_blocks_after_five_attempts() {
        let l = LoginLimiter::default();
        let ip: IpAddr = "203.0.113.7".parse().unwrap();
        // Reserved up front: attempts still being checked count too.
        for _ in 0..MAX_PER_IP {
            assert!(l.begin(ip).is_ok());
        }
        assert!(l.begin(ip).is_err());
        assert!(l.begin("203.0.113.8".parse().unwrap()).is_ok());
        // The same IPv6 /64 is one client.
        let a: IpAddr = "2001:db8:1:2::1".parse().unwrap();
        for i in 0..MAX_PER_IP {
            assert!(l.begin(format!("2001:db8:1:2::{}", i + 10).parse().unwrap()).is_ok());
        }
        assert!(l.begin(a).is_err());
    }

    #[test]
    fn success_is_not_counted() {
        let l = LoginLimiter::default();
        let ip: IpAddr = "203.0.113.7".parse().unwrap();
        for _ in 0..3 {
            let a = l.begin(ip).unwrap();
            l.success(ip, a);
        }
        assert!(l.inner.lock().unwrap().global.is_empty());
        for _ in 0..MAX_PER_IP {
            assert!(l.begin(ip).is_ok());
        }
    }

    #[test]
    fn global_limit_does_not_lock_out_local_or_trusted() {
        let l = LoginLimiter::default();
        let admin: IpAddr = "198.51.100.1".parse().unwrap();
        let a = l.begin(admin).unwrap();
        l.success(admin, a);
        for i in 0..MAX_GLOBAL {
            let ip: IpAddr = format!("203.0.{}.{}", i / 200, i % 200 + 1).parse().unwrap();
            assert!(l.begin(ip).is_ok());
        }
        assert!(l.begin("192.0.2.99".parse().unwrap()).is_err(), "unknown address is blocked");
        assert!(l.begin("192.168.1.20".parse().unwrap()).is_ok(), "school network still works");
        assert!(l.begin(admin).is_ok(), "address with a recent login still works");
    }

    #[test]
    fn reads_cookie() {
        let mut h = HeaderMap::new();
        h.insert(COOKIE, "a=1; sl_admin=abc; b=2".parse().unwrap());
        assert_eq!(cookie_token(&h).as_deref(), Some("abc"));
    }

    #[test]
    fn origin_check() {
        let allowed = vec!["https://live.example".to_string()];
        let mut h = HeaderMap::new();
        assert!(check_origin(&h, &allowed).is_ok());
        h.insert(ORIGIN, "https://evil.example".parse().unwrap());
        assert!(check_origin(&h, &allowed).is_err());
        h.insert(ORIGIN, "https://live.example".parse().unwrap());
        assert!(check_origin(&h, &allowed).is_ok());
    }
}
