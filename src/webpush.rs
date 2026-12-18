use std::{env, fs, io::Write, path::Path, time::Duration};

use anyhow::{Context, Result, ensure};
use axum::{
    Json, Router,
    extract::Query,
    http::{HeaderMap, StatusCode, header},
    response::{Html, IntoResponse},
    routing::{get, put},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use futures_util::{StreamExt, stream};
use ring::{
    aead, agreement, hkdf,
    rand::{SecureRandom, SystemRandom},
    signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair},
};
use rusqlite::params;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Notify;
use url::Url;

use crate::{
    App, Error, Web, block,
    public::{Search, Site, esc, local_url, template, tr},
    store,
};

const TTL: u64 = 900;
const TOPIC: &str = "municipal-emergency";

pub struct Push {
    key: EcdsaKeyPair,
    contact: String,
    wake: Notify,
}

impl Push {
    pub fn configured() -> Result<Option<Self>> {
        let Some(path) = env::var_os("MUNI_WEB_PUSH_KEY") else {
            return Ok(None);
        };
        let contact = env::var("MUNI_WEB_PUSH_CONTACT")
            .context("Set MUNI_WEB_PUSH_CONTACT to a municipal HTTPS URL or mailto address")?;
        let uri = Url::parse(&contact)?;
        ensure!(
            (uri.scheme() == "https"
                && uri.has_host()
                && uri.username().is_empty()
                && uri.password().is_none())
                || (uri.scheme() == "mailto" && !uri.path().is_empty()),
            "Invalid Web Push contact"
        );
        let material = fs::read(path).context("Read the Web Push key file")?;
        let key = EcdsaKeyPair::from_pkcs8(
            &ECDSA_P256_SHA256_FIXED_SIGNING,
            &material,
            &SystemRandom::new(),
        )
        .map_err(|_| {
            anyhow::anyhow!("Invalid Web Push key file. Generate a key with web-push-keygen.")
        })?;
        Ok(Some(Self {
            key,
            contact,
            wake: Notify::new(),
        }))
    }

    fn authorization(&self, endpoint: &Url, now: i64) -> Result<String> {
        // RFC 8292 uses JOSE ES256 with a fixed-width r || s signature.
        let header = B64.encode(br#"{"typ":"JWT","alg":"ES256"}"#);
        let claims = B64.encode(serde_json::to_vec(&json!({
            "aud": endpoint.origin().ascii_serialization(),
            "exp": now + 12 * 60 * 60,
            "sub": self.contact,
        }))?);
        let unsigned = format!("{header}.{claims}");
        let signature = self
            .key
            .sign(&SystemRandom::new(), unsigned.as_bytes())
            .map_err(|_| anyhow::anyhow!("Sign the VAPID token"))?;
        Ok(format!(
            "vapid t={unsigned}.{}, k={}",
            B64.encode(signature.as_ref()),
            B64.encode(self.key.public_key())
        ))
    }
}

pub fn keygen(path: &Path) -> Result<()> {
    let material =
        EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &SystemRandom::new())
            .map_err(|_| anyhow::anyhow!("Generate Web Push key material"))?;
    let parent = path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    file.write_all(material.as_ref())?;
    file.as_file().sync_all()?;
    file.persist_noclobber(path)
        .context("Install Web Push key without overwriting an existing key")?;
    Ok(())
}

pub fn router() -> Router<App> {
    Router::new()
        .route("/subscribe", get(page))
        .route("/subscribe/config.json", get(config))
        .route("/subscribe/push", put(subscribe).delete(unsubscribe))
        .route(
            "/assets/subscribe.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../assets/subscribe.js"),
                )
            }),
        )
        .route(
            "/emergency-push-sw.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../assets/emergency-push-sw.js"),
                )
            }),
        )
        .route("/alerts/manifest.webmanifest", get(manifest))
}

async fn manifest(app: App) -> Web<impl IntoResponse> {
    let settings = crate::workflow::settings(&app.store.read()?)?;
    let name = model_name(&settings);
    let body = json!({
        "id":"/subscribe", "name": format!("{name} emergency notifications"),
        "short_name":"Town alerts", "start_url":"/subscribe", "scope":"/", "display":"standalone"
    })
    .to_string();
    Ok(([(header::CONTENT_TYPE, "application/manifest+json")], body))
}

fn model_name(settings: &crate::model::Settings) -> &str {
    crate::model::localized(
        &settings.name,
        &settings.default_language,
        &settings.default_language,
    )
    .0
}

async fn page(app: App, Query(query): Query<Search>) -> Web<Html<String>> {
    let site = Site::load(&app.store.read()?)?;
    let lang = site.lang(query.lang.as_deref());
    let title = tr(lang, "Notifications and feeds");
    let mut body = format!("<h1>{title}</h1>");
    body.push_str(&format!(
        r#"<section class="panel stack"><h2>{}</h2>"#,
        tr(lang, "Emergency browser notifications")
    ));
    if app.push.is_some() && app.public_origin.starts_with("https://") {
        body.push_str(&format!(
            r#"<p>{}</p><div class="row"><button type="button" id="push-enable" hidden>{}</button><button type="button" id="push-disable" hidden>{}</button></div><p role="status" id="push-status" data-on="{}" data-off="{}" data-unavailable="{}" data-ios="{}" data-failed="{}" data-blocked="{}"></p><script type="module" src="/assets/subscribe.js"></script>"#,
            tr(lang, "Opt in to receive municipal emergency alerts even when the site is closed."),
            tr(lang, "Enable emergency notifications"),
            tr(lang, "Turn off emergency notifications"),
            tr(lang, "Emergency notifications are on."),
            tr(lang, "Emergency notifications are off."),
            tr(lang, "This browser does not support Web Push here."),
            tr(lang, "On iPhone or iPad, add this site to your Home Screen and open it from there to enable notifications."),
            tr(lang, "Could not change notification preferences. Try again."),
            tr(lang, "Your browser is blocking notifications for this site."),
        ));
    } else {
        body.push_str(&format!(
            "<p>{}</p>",
            tr(
                lang,
                "This site has not enabled browser push notifications."
            )
        ));
    }
    body.push_str(&format!(
        "<p>{}</p></section><h2>{}</h2><ul class=\"items\">",
        tr(
            lang,
            "Continue to follow your local emergency notification service."
        ),
        tr(lang, "Public feeds"),
    ));
    for (path, label) in crate::websub::TOPICS {
        body.push_str(&format!(
            r#"<li><a href="{}">{}</a></li>"#,
            esc(&local_url(path, lang)),
            tr(lang, label)
        ));
    }
    body.push_str(&format!(
        "<li>{}</li></ul>",
        crate::calendar::subscription_link(&site, None, lang)
    ));
    Ok(template(&site, lang, title, "/subscribe", body))
}

async fn config(app: App) -> Web<Json<Value>> {
    let push = app
        .push
        .as_ref()
        .filter(|_| app.public_origin.starts_with("https://"))
        .ok_or_else(|| Error::missing("Web Push is unavailable"))?;
    Ok(Json(
        json!({"public_key": B64.encode(push.key.public_key())}),
    ))
}

fn same_origin(app: &App, headers: &HeaderMap) -> Web<()> {
    if !app.public_origin.starts_with("https://") || app.push.is_none() {
        return Err(Error::missing("Web Push is unavailable"));
    }
    if headers
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
        != Some(&*app.public_origin)
        || !headers
            .get("X-Muni-Request")
            .is_some_and(|value| value == "web-push")
    {
        return Err(Error::forbidden(
            "Use the notification preferences on this site",
        ));
    }
    Ok(())
}

fn endpoint(value: &str) -> Result<Url> {
    let url = Url::parse(value)?;
    let host = url.domain().unwrap_or_default();
    let allowed = matches!(
        host,
        "fcm.googleapis.com"
            | "updates.push.services.mozilla.com"
            | "web.push.apple.com"
            | "wns.windows.com"
    ) || host.ends_with(".push.apple.com")
        || host.ends_with(".notify.windows.com");
    ensure!(
        allowed
            && url.scheme() == "https"
            && url.port().is_none()
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none(),
        "Unsupported browser push service"
    );
    Ok(url)
}

#[derive(Deserialize)]
struct Enrollment {
    endpoint: String,
    keys: Keys,
    language: Option<String>,
}

#[derive(Deserialize)]
struct Keys {
    p256dh: String,
    auth: String,
}

async fn subscribe(
    app: App,
    headers: HeaderMap,
    Json(enrollment): Json<Enrollment>,
) -> Web<StatusCode> {
    same_origin(&app, &headers)?;
    let url = endpoint(&enrollment.endpoint).map_err(Error::invalid)?;
    let public = B64
        .decode(&enrollment.keys.p256dh)
        .map_err(Error::invalid)?;
    let auth = B64.decode(&enrollment.keys.auth).map_err(Error::invalid)?;
    if public.len() != 65 || public.first() != Some(&4) || auth.len() != 16 {
        return Err(Error::invalid("Invalid browser subscription keys"));
    }
    // Validate the encoded curve point before accepting the subscription.
    let ephemeral =
        agreement::EphemeralPrivateKey::generate(&agreement::ECDH_P256, &SystemRandom::new())
            .map_err(|_| anyhow::anyhow!("Generate Web Push validation key"))?;
    agreement::agree_ephemeral(
        ephemeral,
        &agreement::UnparsedPublicKey::new(&agreement::ECDH_P256, &public),
        |_| (),
    )
    .map_err(|_| Error::invalid("Invalid browser subscription public key"))?;
    let push = app.push.clone().context("Web Push is unavailable")?;
    block(move || {
        let mut conn = app.store.lock()?;
        let tx = conn.transaction()?;
        let settings = crate::workflow::settings(&tx)?;
        let language = enrollment.language.filter(|lang| settings.languages.contains(lang)).unwrap_or(settings.default_language.clone());
        let latest: i64 = tx.query_row(
            "SELECT COALESCE(MAX(sequence),0) FROM public_history WHERE kind='emergency' AND id='site'",
            [], |row| row.get(0),
        )?;
        let initial = if settings.active_emergency().is_some() { latest.saturating_sub(1) } else { latest };
        tx.execute(
            "INSERT INTO web_push_subscriptions(endpoint, public_key, auth, language, delivered_sequence) VALUES (?1,?2,?3,?4,?5)
             ON CONFLICT(endpoint) DO UPDATE SET public_key=excluded.public_key, auth=excluded.auth, language=excluded.language, retry_at=0",
            params![url.as_str(), public, auth, language, initial],
        )?;
        tx.commit()?;
        push.wake.notify_one();
        Ok(())
    }).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct Endpoint {
    endpoint: String,
}

async fn unsubscribe(app: App, headers: HeaderMap, Json(data): Json<Endpoint>) -> Web<StatusCode> {
    same_origin(&app, &headers)?;
    let url = endpoint(&data.endpoint).map_err(Error::invalid)?;
    block(move || {
        app.store.lock()?.execute(
            "DELETE FROM web_push_subscriptions WHERE endpoint=?1",
            [url.as_str()],
        )?;
        Ok(())
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

struct Recipient {
    endpoint: String,
    public: Vec<u8>,
    auth: Vec<u8>,
    language: String,
}

fn pending(app: &App) -> Result<(i64, Vec<Recipient>)> {
    let mut conn = app.store.read()?;
    let tx = conn.transaction()?;
    if store::local(&tx, "role")?.as_deref() != Some("primary") {
        return Ok((0, Vec::new()));
    }
    let sequence = tx.query_row(
        "SELECT COALESCE(MAX(sequence), 0) FROM public_history WHERE kind='emergency' AND id='site'",
        [], |row| row.get::<_, i64>(0),
    )?;
    let mut stmt = tx.prepare(
        "SELECT endpoint,public_key,auth,language FROM web_push_subscriptions
         WHERE delivered_sequence<?1 AND retry_at<=?2 ORDER BY retry_at,endpoint LIMIT 32",
    )?;
    let rows = stmt
        .query_map(params![sequence, chrono::Utc::now().timestamp()], |row| {
            Ok(Recipient {
                endpoint: row.get(0)?,
                public: row.get(1)?,
                auth: row.get(2)?,
                language: row.get(3)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok((sequence, rows))
}

enum Delivery {
    Sent,
    Gone,
    Retry(i64),
}

async fn deliver(app: &App, push: &Push, recipient: &Recipient) -> Result<Delivery> {
    let url = endpoint(&recipient.endpoint)?;
    let payload = serde_json::to_vec(&json!({"language": recipient.language}))?;
    let body = encrypt(&recipient.public, &recipient.auth, &payload)?;
    let now = chrono::Utc::now().timestamp();
    let response = app
        .http
        .post(url.clone())
        .timeout(Duration::from_secs(20))
        .header(header::AUTHORIZATION, push.authorization(&url, now)?)
        .header(header::CONTENT_ENCODING, "aes128gcm")
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header("TTL", TTL.to_string())
        .header("Urgency", "high")
        .header("Topic", TOPIC)
        .body(body)
        .send()
        .await
        .map_err(reqwest::Error::without_url)?;
    let status = response.status();
    if status.is_success() {
        Ok(Delivery::Sent)
    } else if matches!(status, StatusCode::GONE | StatusCode::NOT_FOUND) {
        Ok(Delivery::Gone)
    } else {
        let retry = response
            .headers()
            .get(header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| {
                value.parse::<i64>().ok().or_else(|| {
                    chrono::DateTime::parse_from_rfc2822(value)
                        .ok()
                        .map(|at| at.timestamp() - now)
                })
            })
            .unwrap_or(60)
            .max(30);
        tracing::warn!(%status, "Browser push provider rejected a delivery");
        Ok(Delivery::Retry(now.saturating_add(retry)))
    }
}

fn complete(
    store: &store::Store,
    recipient: Recipient,
    sequence: i64,
    delivery: Delivery,
) -> Result<()> {
    let conn = store.lock()?;
    // A changed subscription can have new credentials while a request is in flight.
    match delivery {
        Delivery::Sent => conn.execute(
            "UPDATE web_push_subscriptions SET delivered_sequence=MAX(delivered_sequence,?1),retry_at=0 WHERE endpoint=?2 AND public_key=?3 AND auth=?4",
            params![sequence, recipient.endpoint, recipient.public, recipient.auth],
        )?,
        Delivery::Gone => conn.execute(
            "DELETE FROM web_push_subscriptions WHERE endpoint=?1 AND public_key=?2 AND auth=?3",
            params![recipient.endpoint, recipient.public, recipient.auth],
        )?,
        Delivery::Retry(at) => conn.execute(
            "UPDATE web_push_subscriptions SET retry_at=?1 WHERE endpoint=?2 AND public_key=?3 AND auth=?4",
            params![at, recipient.endpoint, recipient.public, recipient.auth],
        )?,
    };
    Ok(())
}

pub async fn run(app: App) {
    let Some(push) = app.push.clone() else {
        return;
    };
    let mut updates = app.store.updates();
    loop {
        let pending = block({
            let app = app.clone();
            move || pending(&app)
        })
        .await;
        match pending {
            Ok((sequence, recipients)) if !recipients.is_empty() => {
                let failures = stream::iter(recipients)
                    .map(|recipient| async {
                        let delivery =
                            deliver(&app, &push, &recipient)
                                .await
                                .unwrap_or_else(|error| {
                                    tracing::warn!(%error, "Browser push delivery will retry");
                                    Delivery::Retry(chrono::Utc::now().timestamp() + 60)
                                });
                        let store = app.store.clone();
                        block(move || complete(&store, recipient, sequence, delivery)).await
                    })
                    .buffer_unordered(8)
                    .fold(0, |failures, result| async move {
                        if let Err(error) = result {
                            tracing::warn!(%error, "Record browser push delivery");
                            failures + 1
                        } else {
                            failures
                        }
                    })
                    .await;
                if failures == 0 {
                    continue;
                }
            }
            Ok(_) => {}
            Err(error) => tracing::warn!(%error, "Read pending browser push notifications"),
        }
        tokio::select! {
            _ = push.wake.notified() => {},
            _ = tokio::time::sleep(Duration::from_secs(30)) => {},
            result = updates.changed() => if result.is_err() { break; }
        }
    }
}

struct KeyLength(usize);
impl hkdf::KeyType for KeyLength {
    fn len(&self) -> usize {
        self.0
    }
}

fn expand(prk: &hkdf::Prk, info: &[&[u8]], output: &mut [u8]) -> Result<()> {
    prk.expand(info, KeyLength(output.len()))
        .and_then(|key| key.fill(output))
        .map_err(|_| anyhow::anyhow!("Derive the Web Push content key"))
}

fn content_keys(
    shared: &[u8],
    auth: &[u8],
    receiver: &[u8],
    sender: &[u8],
    salt: &[u8],
) -> Result<([u8; 16], [u8; 12])> {
    // RFC 8291 key derivation using ring's ECDH, HKDF-SHA256 and AES-GCM.
    let auth_prk = hkdf::Salt::new(hkdf::HKDF_SHA256, auth).extract(shared);
    let mut ikm = [0; 32];
    expand(&auth_prk, &[b"WebPush: info\0", receiver, sender], &mut ikm)?;
    let content_prk = hkdf::Salt::new(hkdf::HKDF_SHA256, salt).extract(&ikm);
    let (mut key, mut nonce) = ([0; 16], [0; 12]);
    expand(&content_prk, &[b"Content-Encoding: aes128gcm\0"], &mut key)?;
    expand(&content_prk, &[b"Content-Encoding: nonce\0"], &mut nonce)?;
    Ok((key, nonce))
}

fn encrypt(receiver: &[u8], auth: &[u8], payload: &[u8]) -> Result<Vec<u8>> {
    // RFC 8030 requires support for a 4096-octet body. The payload is a small
    // wake-up message and the service worker fetches the current alert from the CMS.
    const RECORD_BYTES: u32 = 4096;
    const OVERHEAD: usize = 16 + 4 + 1 + 65 + 1 + 16;
    ensure!(
        payload.len() <= RECORD_BYTES as usize - OVERHEAD,
        "Web Push payload exceeds the interoperable record size"
    );
    let rng = SystemRandom::new();
    let private = agreement::EphemeralPrivateKey::generate(&agreement::ECDH_P256, &rng)
        .map_err(|_| anyhow::anyhow!("Generate ephemeral Web Push key"))?;
    let sender = private
        .compute_public_key()
        .map_err(|_| anyhow::anyhow!("Encode the Web Push sender key"))?;
    let mut salt = [0; 16];
    rng.fill(&mut salt)
        .map_err(|_| anyhow::anyhow!("Generate Web Push salt"))?;
    let receiver_key = agreement::UnparsedPublicKey::new(&agreement::ECDH_P256, receiver);
    let (key, nonce) = agreement::agree_ephemeral(private, &receiver_key, |shared| {
        content_keys(shared, auth, receiver, sender.as_ref(), &salt)
    })
    .map_err(|_| anyhow::anyhow!("Invalid browser Web Push key"))??;
    let cipher = aead::UnboundKey::new(&aead::AES_128_GCM, &key)
        .map(aead::LessSafeKey::new)
        .map_err(|_| anyhow::anyhow!("Initialize the Web Push cipher"))?;
    let mut record = payload.to_vec();
    record.push(2); // RFC 8188 final record delimiter.
    cipher
        .seal_in_place_append_tag(
            aead::Nonce::assume_unique_for_key(nonce),
            aead::Aad::empty(),
            &mut record,
        )
        .map_err(|_| anyhow::anyhow!("Encrypt the Web Push record"))?;
    let mut body = salt.to_vec();
    body.extend_from_slice(&RECORD_BYTES.to_be_bytes());
    body.push(65);
    body.extend_from_slice(sender.as_ref());
    body.extend_from_slice(&record);
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    #[test]
    fn rfc8291_content_key_and_nonce() -> Result<()> {
        let (key, nonce) = content_keys(
            &B64.decode("kyrL1jIIOHEzg3sM2ZWRHDRB62YACZhhSlknJ672kSs")?,
            &B64.decode("BTBZMqHH6r4Tts7J_aSIgg")?,
            &B64.decode(concat!(
                "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcx",
                "aOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4"
            ))?,
            &B64.decode(concat!(
                "BP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIg",
                "Dll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A8"
            ))?,
            &B64.decode("DGv6ra1nlYgDCS1FRnbzlw")?,
        )?;
        assert_eq!(B64.encode(key), "oIhVW04MRdy2XN9CiKLxTg");
        assert_eq!(B64.encode(nonce), "4h_95klXJ5E_qnoN");
        Ok(())
    }

    #[tokio::test]
    async fn stores_opt_in_privately_and_schedules_only_published_alerts() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = store::Store::open(dir.path().join("push.sqlite3"), "primary")?;
        crate::workflow::bootstrap(&store, "admin", Some("test-muni-passphrase"))?;
        let mut app = crate::tests::app(store.clone())?;
        let rng = SystemRandom::new();
        let material =
            EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
        app.push = Some(std::sync::Arc::new(Push {
            key: EcdsaKeyPair::from_pkcs8(
                &ECDSA_P256_SHA256_FIXED_SIGNING,
                material.as_ref(),
                &rng,
            )
            .unwrap(),
            contact: "mailto:alerts@example.test".into(),
            wake: Notify::new(),
        }));
        let receiver =
            agreement::EphemeralPrivateKey::generate(&agreement::ECDH_P256, &rng).unwrap();
        let public = receiver.compute_public_key().unwrap();
        let auth = [7; 16];
        let address = "https://fcm.googleapis.com/fcm/send/test-endpoint";
        let value = json!({"endpoint":address,"keys":{"p256dh":B64.encode(public.as_ref()),"auth": B64.encode(auth)}});
        let (router, _) = crate::routers(app.clone());
        let change = |method, origin: &str, value: Value| {
            router.clone().oneshot(
                Request::builder()
                    .method(method)
                    .uri("/subscribe/push")
                    .header(header::ORIGIN, origin)
                    .header(header::CONTENT_TYPE, "application/json")
                    .header("X-Muni-Request", "web-push")
                    .body(Body::from(value.to_string()))
                    .unwrap(),
            )
        };
        assert_eq!(
            change("PUT", "https://wrong.test", value.clone())
                .await?
                .status(),
            StatusCode::FORBIDDEN
        );
        let mut invalid = value.clone();
        invalid["endpoint"] = json!("https://fcm.googleapis.com.wrong.test/a");
        assert_eq!(
            change("PUT", "https://example.test", invalid)
                .await?
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            change("PUT", "https://example.test", value.clone())
                .await?
                .status(),
            StatusCode::NO_CONTENT
        );
        assert!(pending(&app)?.1.is_empty());

        store.change("admin", "publish emergency alert", |_| Ok((vec![store::Operation::put(
            "emergency", "site", crate::emergency::Publication {
                revision: crate::model::id(),
                message: serde_json::from_value(json!({"active":true,"title":{"en":"Weather"},
                    "summary":{"en":"Public alert"},"html":{"en":"<p>Check travel conditions.</p>"}}))?,
                expired: false,
            })?], ())))?;
        let (sequence, mut recipients) = pending(&app)?;
        let recipient = recipients.pop().unwrap();
        assert!(recipients.is_empty());
        let cipher = encrypt(&recipient.public, &recipient.auth, b"example")?;
        let mut ciphertext = cipher[86..].to_vec();
        let (key, nonce) = agreement::agree_ephemeral(
            receiver,
            &agreement::UnparsedPublicKey::new(&agreement::ECDH_P256, &cipher[21..86]),
            |shared| {
                content_keys(
                    shared,
                    &auth,
                    public.as_ref(),
                    &cipher[21..86],
                    &cipher[..16],
                )
            },
        )
        .unwrap()?;
        let plain =
            aead::LessSafeKey::new(aead::UnboundKey::new(&aead::AES_128_GCM, &key).unwrap())
                .open_in_place(
                    aead::Nonce::assume_unique_for_key(nonce),
                    aead::Aad::empty(),
                    &mut ciphertext,
                )
                .unwrap();
        assert_eq!(plain, b"example\x02");
        complete(&store, recipient, sequence, Delivery::Sent)?;
        assert!(pending(&app)?.1.is_empty());
        let response = router
            .clone()
            .oneshot(Request::get("/exports/site.json").body(Body::empty())?)
            .await?;
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
        assert!(!std::str::from_utf8(&bytes)?.contains(address));
        assert_eq!(
            change(
                "DELETE",
                "https://example.test",
                json!({"endpoint":address})
            )
            .await?
            .status(),
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            store.read()?.query_row::<i64, _, _>(
                "SELECT COUNT(*) FROM web_push_subscriptions",
                [],
                |row| row.get(0)
            )?,
            0
        );
        Ok(())
    }
}
