use std::{
    collections::{HashMap, hash_map::RandomState},
    hash::BuildHasher,
    net::{IpAddr, SocketAddr},
    num::NonZeroU32,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, ensure};
use axum::http::{HeaderMap, header};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ring::{
    hmac, pbkdf2,
    rand::{SecureRandom, SystemRandom},
};
use serde::{Deserialize, Serialize};

use crate::{
    model::{Account, Role, decode},
    store::{Store, object},
};

const COOKIE: &str = "muni-session";
// PBKDF2-HMAC-SHA256 uses a 256-bit output. This work factor is an authentication cost.
const ITERATIONS: NonZeroU32 = NonZeroU32::new(600_000).unwrap();

#[derive(Clone)]
pub struct Auth {
    key: hmac::Key,
    logins: Arc<Mutex<Logins>>,
    pub secure: bool,
}

// Budget expensive password checks across all workers, including attempts with
// unknown usernames. A guessed username must never lock out its real owner.
#[derive(Default)]
struct Logins {
    hasher: RandomState,
    sources: HashMap<u64, Instant>,
    site: Option<Instant>,
}

impl Logins {
    fn admit(&mut self, now: Instant, address: IpAddr) -> bool {
        // Allow five quick retries, then one per ten seconds per IPv4 or IPv6 /64.
        // Across sources allow ten immediately and two per second thereafter.
        // Prune before lookup. Only admitted requests can allocate a new entry.
        self.sources.retain(|_, end| *end > now);
        let source = match address.to_canonical() {
            IpAddr::V4(v4) => self.hasher.hash_one(v4),
            IpAddr::V6(v6) => self.hasher.hash_one(&v6.octets()[..8]),
        };
        let next = self.sources.get(&source).copied().unwrap_or(now) + Duration::from_secs(10);
        let site = self.site.unwrap_or(now).max(now) + Duration::from_millis(500);
        if next > now + Duration::from_secs(50) || site > now + Duration::from_secs(5) {
            return false;
        }
        self.sources.insert(source, next);
        self.site = Some(site);
        true
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Session {
    pub user: String,
    expires: u64,
    password_version: String,
}

#[test]
fn login_budgets_refill_and_ignore_rejected_sources() {
    let now = Instant::now();
    let mut budget = Logins::default();
    for suffix in 1..=5 {
        assert!(budget.admit(now, format!("2001:db8::{suffix}").parse().unwrap()));
    }
    let first = "2001:db8::1".parse().unwrap();
    assert!(!budget.admit(now, first));
    for suffix in 1..=5 {
        assert!(budget.admit(now, format!("192.0.2.{suffix}").parse().unwrap()));
    }
    assert!(!budget.admit(now, "192.0.2.6".parse().unwrap()));
    assert_eq!(budget.sources.len(), 6);
    assert!(!budget.admit(now + Duration::from_secs(9), first));
    assert!(budget.admit(now + Duration::from_secs(10), first));
    assert_eq!(budget.sources.len(), 1);
}

impl Auth {
    pub(crate) fn seal(&self, scope: &str, value: &impl Serialize) -> Result<String> {
        let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(value)?);
        let tag = hmac::sign(&self.key, format!("{scope}.{payload}").as_bytes());
        Ok(format!(
            "{payload}.{}",
            URL_SAFE_NO_PAD.encode(tag.as_ref())
        ))
    }

    pub(crate) fn unseal<T: serde::de::DeserializeOwned>(
        &self,
        scope: &str,
        token: &str,
    ) -> Result<T> {
        let (payload, tag) = token.split_once('.').context("Invalid session")?;
        hmac::verify(
            &self.key,
            format!("{scope}.{payload}").as_bytes(),
            &URL_SAFE_NO_PAD.decode(tag)?,
        )
        .map_err(|_| anyhow::anyhow!("Invalid session"))?;
        Ok(serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload)?)?)
    }

    pub fn new(secret: Option<String>, secure: bool) -> Result<Self> {
        let bytes = if let Some(secret) = secret {
            let bytes = hex::decode(secret).context("MUNI_SESSION_KEY must contain hex bytes")?;
            ensure!(
                bytes.len() >= 32,
                "MUNI_SESSION_KEY needs at least 32 random bytes"
            );
            bytes
        } else {
            let mut bytes = vec![0; 32];
            SystemRandom::new()
                .fill(&mut bytes)
                .map_err(|_| anyhow::anyhow!("Could not generate a session key"))?;
            bytes
        };
        Ok(Self {
            key: hmac::Key::new(hmac::HMAC_SHA256, &bytes),
            logins: Default::default(),
            secure,
        })
    }

    pub fn admit_login(&self, request: &axum::extract::Request) -> crate::Web<()> {
        use axum::extract::ConnectInfo;
        let peer = request
            .extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .map(|info| info.0.ip().to_canonical())
            .unwrap_or(IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED));
        // Only a local reverse proxy can supply this header. nginx overwrites
        // it with its socket peer, ignoring any value provided by the browser.
        let source = if peer.is_loopback() {
            request
                .headers()
                .get("x-real-ip")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse().ok())
                .unwrap_or(peer)
        } else {
            peer
        };
        let mut logins = self.logins.lock().unwrap_or_else(|err| err.into_inner());
        if !logins.admit(Instant::now(), source) {
            return Err(crate::Error(
                axum::http::StatusCode::TOO_MANY_REQUESTS,
                "Too many sign-in attempts. Wait ten seconds and try again.".into(),
            ));
        }
        Ok(())
    }

    pub fn login(&self, store: &Store, user: &str, password: &str) -> Result<String> {
        let account: Option<Account> = {
            let conn = store.lock()?;
            object(&conn, "account", user)?
                .map(|item| item.decode("account"))
                .transpose()?
        };
        let credential = account
            .as_ref()
            .map(|account| (account.salt.as_str(), account.password_hash.as_str()));
        ensure!(
            verify_password(credential, password)?,
            "Invalid username or password"
        );
        let account = account.context("Invalid username or password")?;
        let session = Session {
            user: user.into(),
            expires: epoch()?
                .checked_add(28_800)
                .context("Session expiration overflow")?,
            password_version: account.salt,
        };
        let body = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&session)?);
        let tag = URL_SAFE_NO_PAD.encode(hmac::sign(&self.key, body.as_bytes()).as_ref());
        Ok(self.cookie(&format!("{body}.{tag}"), 28_800))
    }

    pub fn identify(&self, store: &Store, headers: &HeaderMap) -> Result<(String, Account)> {
        let cookie = headers
            .get(header::COOKIE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("");
        let value = cookie
            .split(';')
            .find_map(|entry| {
                entry
                    .trim()
                    .strip_prefix(COOKIE)
                    .and_then(|entry| entry.strip_prefix('='))
            })
            .context("Sign in to continue")?;
        let (payload, tag) = value.split_once('.').context("Invalid session")?;
        hmac::verify(&self.key, payload.as_bytes(), &URL_SAFE_NO_PAD.decode(tag)?)
            .map_err(|_| anyhow::anyhow!("Invalid session"))?;
        let session: Session = decode(
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload)?)?,
            "session",
        )?;
        ensure!(session.expires > epoch()?, "Session expired");
        let conn = store.lock()?;
        let account: Account = object(&conn, "account", &session.user)?
            .context("Account unavailable")?
            .decode("account")?;
        ensure!(account.salt == session.password_version, "Session expired");
        Ok((session.user, account))
    }

    pub fn cookie(&self, value: &str, age: u64) -> String {
        format!(
            "{COOKIE}={value}; Path=/; HttpOnly; SameSite=Strict; Max-Age={age}{}",
            if self.secure { "; Secure" } else { "" }
        )
    }
}

pub fn account(name: String, password: &str, role: Role) -> Result<Account> {
    ensure!(!name.trim().is_empty(), "Enter a name");
    let (salt, password_hash) = password_hash(password)?;
    Ok(Account {
        name,
        salt,
        password_hash,
        role,
        permission_overrides: Vec::new(),
        locale: "en".into(),
        public_attribution: String::new(),
        audit_actor: Some(uuid::Uuid::new_v4()),
    })
}

pub(crate) fn password_hash(password: &str) -> Result<(String, String)> {
    ensure!(
        password.chars().count() >= 12,
        "Use a password of at least 12 characters"
    );
    // These are the configured salt length and PBKDF2-HMAC-SHA256 output size.
    let mut salt = vec![0; 16];
    let mut hash = vec![0; 32];
    SystemRandom::new()
        .fill(&mut salt)
        .map_err(|_| anyhow::anyhow!("Could not generate a password salt"))?;
    pbkdf2::derive(
        pbkdf2::PBKDF2_HMAC_SHA256,
        ITERATIONS,
        &salt,
        password.as_bytes(),
        &mut hash,
    );
    Ok((hex::encode(salt), hex::encode(hash)))
}

pub(crate) fn verify_password(credential: Option<(&str, &str)>, password: &str) -> Result<bool> {
    let (salt, hash) = match credential {
        Some((salt, hash)) => (hex::decode(salt)?, hex::decode(hash)?),
        None => (vec![0; 16], vec![0; 32]),
    };
    Ok(pbkdf2::verify(
        pbkdf2::PBKDF2_HMAC_SHA256,
        ITERATIONS,
        &salt,
        password.as_bytes(),
        &hash,
    )
    .is_ok()
        && credential.is_some())
}

pub fn reset_password(store: &Store, username: &str, password: &str) -> Result<()> {
    store.change("system", "operator reset staff password", |tx| {
        let mut current: Account = object(tx, "account", username)?
            .context("Staff account not found")?
            .decode("account")?;
        let replacement = account(current.name.clone(), password, current.role.clone())?;
        current.salt = replacement.salt;
        current.password_hash = replacement.password_hash;
        Ok((
            vec![crate::store::Operation::put("account", username, current)?],
            (),
        ))
    })
}

pub(crate) fn epoch() -> Result<u64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())
}
