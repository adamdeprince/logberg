use std::fmt::Write as _;

use anyhow::{Context, Result, ensure};
use axum::{
    Form, Json, Router,
    extract::{Path, Query},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
};
use ring::rand::{SecureRandom, SystemRandom};
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    App, Error, Web,
    access::{self, Access, ChangeAccess},
    auth, block, mail,
    model::{self, Document, Edit},
    public::{Search, Site, esc, local_url, template, tr},
    store::{self, Operation, Store},
};

const COOKIE: &str = "muni-citizen";
const SESSION_SECONDS: u64 = 28_800;
const EMAIL_INTERVAL: u64 = 60;

#[derive(Default, Serialize, Deserialize)]
struct Citizen {
    credential: Option<Credential>,
    challenge: Option<Challenge>,
}

#[derive(Serialize, Deserialize)]
struct Credential {
    salt: String,
    hash: String,
}

#[derive(Serialize, Deserialize)]
struct Challenge {
    id: String,
    hash: String,
    expires: u64,
    issued: u64,
    recovery: bool,
}

#[derive(Serialize, Deserialize)]
struct Session {
    email: String,
    salt: String,
    expires: u64,
}

#[derive(Serialize, Deserialize)]
struct Suggestion {
    citizen: String,
    document: String,
    title: String,
    lang: String,
    asset: String,
    base: String,
    text: String,
    status: String,
    updated: String,
}

pub fn router() -> Router<App> {
    Router::new()
        .route("/account", get(account))
        .route("/account/login", post(login))
        .route("/account/logout", post(logout))
        .route("/account/register", get(register).post(request_register))
        .route("/account/recover", get(recover).post(request_recovery))
        .route(
            "/account/email/{id}/{secret}",
            get(password_page).post(set_password),
        )
        .route(
            "/documents/{id}/suggest-transcript",
            get(suggest).post(submit_suggestion),
        )
        .route(
            "/account/suggestions/{id}",
            get(revise).post(revise_suggestion),
        )
        .route("/account/suggestions/{id}/retract", post(retract))
}

pub fn staff_router() -> Router<App> {
    Router::new()
        .route("/api/transcript-suggestions", get(staff_suggestions))
        .route(
            "/api/transcript-suggestions/{id}/{action}",
            post(staff_review),
        )
}

fn same_origin(app: &App, headers: &HeaderMap) -> Web<()> {
    if headers
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
        != Some(&app.public_origin)
    {
        return Err(Error::forbidden("Submit this form from the public site"));
    }
    Ok(())
}

fn identify(app: &App, headers: &HeaderMap) -> Result<String> {
    let token = headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .find_map(|cookie| cookie.trim().strip_prefix("muni-citizen="))
        .context("Sign in to continue")?;
    let session: Session = app.auth.unseal(COOKIE, token)?;
    ensure!(session.expires > auth::epoch()?, "Session expired");
    let account: Citizen = store::object(&app.store.read()?, "citizen", &session.email)?
        .context("Account unavailable")?
        .decode("citizen")?;
    ensure!(
        account
            .credential
            .is_some_and(|credential| credential.salt == session.salt),
        "Session expired"
    );
    Ok(session.email)
}

fn cookie(app: &App, value: &str, age: u64) -> Result<HeaderValue> {
    let secure = if app.public_origin.starts_with("https://") {
        "; Secure"
    } else {
        ""
    };
    Ok(HeaderValue::from_str(&format!(
        "{COOKIE}={value}; Path=/; HttpOnly; SameSite=Lax; Max-Age={age}{secure}"
    ))?)
}

#[derive(Default, Deserialize)]
struct AccountQuery {
    lang: Option<String>,
    next: Option<String>,
}

fn next_page(next: Option<&str>, lang: &str) -> String {
    next.filter(|value| {
        value
            .strip_prefix("/documents/")
            .and_then(|path| path.strip_suffix("/suggest-transcript"))
            .is_some_and(model::identifier)
    })
    .map_or_else(|| local_url("/account", lang), |path| local_url(path, lang))
}

fn hidden(name: &str, value: &str) -> String {
    format!(
        r#"<input type="hidden" name="{name}" value="{}">"#,
        esc(value)
    )
}

fn form(action: &str, content: &str, button: &str) -> String {
    format!(
        r#"<form class="stack" method="post" action="{}">{content}<div><button class="primary">{button}</button></div></form>"#,
        esc(action)
    )
}

fn page(
    app: &App,
    lang: Option<&str>,
    title: &str,
    route: &str,
    body: String,
) -> Web<Html<String>> {
    let site = Site::for_store(&app.store.read()?, &app.store)?;
    let lang = site.lang(lang);
    let title = tr(lang, title);
    Ok(template(
        &site,
        lang,
        title,
        route,
        format!("<h1>{}</h1>{body}", esc(title)),
    ))
}

fn email_field(lang: &str) -> String {
    format!(
        r#"<label>{}<input type="email" name="email" autocomplete="email" required></label>"#,
        tr(lang, "Email address"),
    )
}

async fn account(
    app: App,
    Query(query): Query<AccountQuery>,
    headers: HeaderMap,
) -> Web<Html<String>> {
    let site = Site::load(&app.store.read()?)?;
    let lang = site.lang(query.lang.as_deref());
    if let Ok(email) = identify(&app, &headers) {
        return dashboard(&app, &site, lang, &email);
    }
    login_page(&app, lang, query.next.as_deref(), None)
}

fn login_page(app: &App, lang: &str, next: Option<&str>, error: Option<&str>) -> Web<Html<String>> {
    let fields = format!(
        r#"{}<label>{}<input type="password" name="password" autocomplete="current-password" required></label>{}{}"#,
        email_field(lang),
        tr(lang, "Password"),
        hidden("lang", lang),
        hidden("next", next.unwrap_or_default())
    );
    let body = format!(
        r#"{}{}<p class="row"><a href="{}">{}</a><a href="{}">{}</a></p>"#,
        error.map_or_else(String::new, |error| format!(
            r#"<p role="alert">{}</p>"#,
            esc(tr(lang, error))
        )),
        form("/account/login", &fields, tr(lang, "Log in")),
        esc(&local_url("/account/register", lang)),
        tr(lang, "Create an account"),
        esc(&local_url("/account/recover", lang)),
        tr(lang, "Forgot your password?")
    );
    page(app, Some(lang), "Log in", "/account", body)
}

#[derive(Deserialize)]
struct SignIn {
    email: String,
    password: String,
    lang: Option<String>,
    next: Option<String>,
}

async fn login(app: App, headers: HeaderMap, Form(input): Form<SignIn>) -> Web<Response> {
    same_origin(&app, &headers)?;
    let site = Site::load(&app.store.read()?)?;
    let lang = site.lang(input.lang.as_deref());
    let path = next_page(input.next.as_deref(), lang);
    let store = app.store.clone();
    let session = block(move || {
        let email = mail::address(&input.email).context("Invalid email or password")?;
        let account: Citizen = store::object(&store.read()?, "citizen", &email)?
            .map(|value| value.decode("citizen"))
            .transpose()?
            .unwrap_or_default();
        let credential = account
            .credential
            .as_ref()
            .map(|item| (item.salt.as_str(), item.hash.as_str()));
        ensure!(
            auth::verify_password(credential, &input.password)?,
            "Invalid email or password"
        );
        Ok(Session {
            email,
            salt: account.credential.unwrap().salt,
            expires: auth::epoch()?
                .checked_add(SESSION_SECONDS)
                .context("Session expiration overflow")?,
        })
    })
    .await;
    let Ok(session) = session else {
        return Ok((
            StatusCode::UNAUTHORIZED,
            login_page(
                &app,
                lang,
                input.next.as_deref(),
                Some("Invalid email or password. Verify your email before logging in."),
            )?,
        )
            .into_response());
    };
    let token = app.auth.seal(COOKIE, &session)?;
    Ok((
        [(header::SET_COOKIE, cookie(&app, &token, SESSION_SECONDS)?)],
        Redirect::to(&path),
    )
        .into_response())
}

async fn logout(app: App, Query(query): Query<AccountQuery>, headers: HeaderMap) -> Web<Response> {
    same_origin(&app, &headers)?;
    let site = Site::load(&app.store.read()?)?;
    Ok((
        [(header::SET_COOKIE, cookie(&app, "", 0)?)],
        Redirect::to(&local_url("/account", site.lang(query.lang.as_deref()))),
    )
        .into_response())
}

async fn register(app: App, Query(query): Query<AccountQuery>) -> Web<Html<String>> {
    email_form(&app, query, false)
}
async fn recover(app: App, Query(query): Query<AccountQuery>) -> Web<Html<String>> {
    email_form(&app, query, true)
}

fn email_form(app: &App, query: AccountQuery, recovery: bool) -> Web<Html<String>> {
    let site = Site::load(&app.store.read()?)?;
    let lang = site.lang(query.lang.as_deref());
    let (title, route) = if recovery {
        ("Recover your password", "/account/recover")
    } else {
        ("Create a citizen account", "/account/register")
    };
    let body = if mail::available() {
        form(
            route,
            &format!("{}{}", email_field(lang), hidden("lang", lang)),
            tr(lang, "Email me a link"),
        )
    } else {
        format!(
            "<p>{}</p>",
            tr(lang, "Citizen account email is currently unavailable.")
        )
    };
    page(app, Some(lang), title, route, body)
}

#[derive(Deserialize)]
struct EmailForm {
    email: String,
    lang: Option<String>,
}

async fn request_register(
    app: App,
    headers: HeaderMap,
    Form(input): Form<EmailForm>,
) -> Web<Html<String>> {
    send_email(app, headers, input, false).await
}
async fn request_recovery(
    app: App,
    headers: HeaderMap,
    Form(input): Form<EmailForm>,
) -> Web<Html<String>> {
    send_email(app, headers, input, true).await
}

async fn send_email(
    app: App,
    headers: HeaderMap,
    input: EmailForm,
    recovery: bool,
) -> Web<Html<String>> {
    same_origin(&app, &headers)?;
    if !mail::available() {
        return Err(Error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Citizen account email is currently unavailable".into(),
        ));
    }
    let email =
        mail::address(&input.email).ok_or_else(|| Error::invalid("Enter a valid email address"))?;
    let site = Site::load(&app.store.read()?)?;
    let lang = site.lang(input.lang.as_deref()).to_owned();
    let store = app.store.clone();
    let origin = app.public_origin.clone();
    let request_lang = lang.clone();
    block(move || {
        let result = issue(&store, &email, recovery)?;
        if let Some((id, secret)) = result {
            let path = local_url(&format!("/account/email/{id}/{secret}"), &request_lang);
            let subject = if recovery { "Reset your citizen account password" } else { "Verify your citizen account email" };
            let body = format!("{subject} using this link:\n\n{origin}{path}\n\nIf you did not request this, you can ignore this message.");
            if let Err(error) = mail::send(&email, subject, &body) { tracing::warn!(%error, "Citizen email delivery failed"); }
        }
        Ok(())
    }).await?;
    page(
        &app,
        Some(&lang),
        "Check your email",
        "/account",
        format!(
            "<p>{}</p>",
            tr(
                &lang,
                "If your address is eligible, you’ll receive a link to continue."
            )
        ),
    )
}

fn issue(store: &Store, email: &str, recovery: bool) -> Result<Option<(String, String)>> {
    store.change("citizen-email", "issue citizen email link", |tx| {
        let mut account: Citizen = store::object(tx, "citizen", email)?
            .map(|object| object.decode("citizen"))
            .transpose()?
            .unwrap_or_default();
        let now = auth::epoch()?;
        if account.credential.is_some() != recovery
            || account
                .challenge
                .as_ref()
                .is_some_and(|challenge| now.saturating_sub(challenge.issued) < EMAIL_INTERVAL)
        {
            return Ok((Vec::new(), None));
        }
        let mut secret = [0; 32]; // Verification and recovery links use 256 bits of entropy.
        SystemRandom::new()
            .fill(&mut secret)
            .map_err(|_| anyhow::anyhow!("Generate citizen email token"))?;
        let secret = hex::encode(secret);
        let id = model::id();
        account.challenge = Some(Challenge {
            id: id.clone(),
            hash: hex::encode(Sha256::digest(secret.as_bytes())),
            issued: now,
            expires: now
                .checked_add(if recovery { 1200 } else { 3600 })
                .context("Email link expiration overflow")?,
            recovery,
        });
        Ok((
            vec![Operation::put("citizen", email, account)?],
            Some((id, secret)),
        ))
    })
}

fn challenge(conn: &Connection, id: &str, secret: &str) -> Result<Option<(String, Citizen)>> {
    if !model::identifier(id) || !model::digest(secret) {
        return Ok(None);
    }
    let value: Option<(String, String)> = conn.query_row(
        "SELECT id,value FROM objects WHERE kind='citizen' AND json_type(value,'$.challenge.id')='text' AND json_extract(value,'$.challenge.id')=?1",
        [id], |row| Ok((row.get(0)?, row.get(1)?)),
    ).optional()?;
    let Some((email, value)) = value else {
        return Ok(None);
    };
    let account: Citizen = serde_json::from_str(&value)?;
    let now = auth::epoch()?;
    let valid = account.challenge.as_ref().is_some_and(|token| {
        token.hash == hex::encode(Sha256::digest(secret.as_bytes()))
            && token.expires > now
            && token.recovery == account.credential.is_some()
    });
    Ok(valid.then_some((email, account)))
}

async fn password_page(
    app: App,
    Path((id, secret)): Path<(String, String)>,
    Query(query): Query<AccountQuery>,
) -> Web<Response> {
    password_form(&app, &id, &secret, query.lang.as_deref(), None)
}

fn password_form(
    app: &App,
    id: &str,
    secret: &str,
    lang: Option<&str>,
    error: Option<&str>,
) -> Web<Response> {
    let (_, account) = challenge(&app.store.read()?, id, secret)?
        .ok_or_else(|| Error::missing("This email link is invalid or expired"))?;
    let site = Site::for_store(&app.store.read()?, &app.store)?;
    let lang = site.lang(lang);
    let title = if account.credential.is_some() {
        "Set a new password"
    } else {
        "Verify email and set your password"
    };
    let fields = format!(
        r#"<label>{}<input type="password" name="password" autocomplete="new-password" minlength="12" required></label><label>{}<input type="password" name="confirmation" autocomplete="new-password" required></label>{}"#,
        tr(lang, "Password"),
        tr(lang, "Confirm password"),
        hidden("lang", lang)
    );
    let mut body = form(
        &format!("/account/email/{id}/{secret}"),
        &fields,
        tr(lang, "Set password"),
    );
    if let Some(error) = error {
        body.insert_str(
            0,
            &format!(r#"<p role="alert">{}</p>"#, esc(tr(lang, error))),
        );
    }
    let mut response = page(app, Some(lang), title, "/account", body)?.into_response();
    response.headers_mut().insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    Ok(response)
}

#[derive(Deserialize)]
struct NewPassword {
    password: String,
    confirmation: String,
    lang: Option<String>,
}

async fn set_password(
    app: App,
    Path((id, secret)): Path<(String, String)>,
    headers: HeaderMap,
    Form(input): Form<NewPassword>,
) -> Web<Response> {
    same_origin(&app, &headers)?;
    let error = if input.password != input.confirmation {
        Some("Passwords do not match")
    } else if input.password.chars().count() < 12 {
        Some("Use a password of at least 12 characters")
    } else {
        None
    };
    if let Some(error) = error {
        let mut response = password_form(&app, &id, &secret, input.lang.as_deref(), Some(error))?;
        *response.status_mut() = StatusCode::BAD_REQUEST;
        return Ok(response);
    }
    if challenge(&app.store.read()?, &id, &secret)?.is_none() {
        return Err(Error::missing("This email link is invalid or expired"));
    }
    let store = app.store.clone();
    block(move || {
        let (salt, hash) = auth::password_hash(&input.password)?;
        store.change("citizen-email", "set citizen password", |tx| {
            let (email, mut account) =
                challenge(tx, &id, &secret)?.context("This email link is invalid or expired")?;
            account.credential = Some(Credential { salt, hash });
            account.challenge = None;
            Ok((vec![Operation::put("citizen", &email, account)?], ()))
        })
    })
    .await
    .map_err(Error::invalid)?;
    let site = Site::load(&app.store.read()?)?;
    Ok((
        [(header::SET_COOKIE, cookie(&app, "", 0)?)],
        Redirect::to(&local_url("/account", site.lang(input.lang.as_deref()))),
    )
        .into_response())
}

fn document(conn: &Connection, site: &Site, id: &str) -> Result<Option<Document>> {
    let doc = store::object(conn, "document", id)?
        .map(|value| value.decode::<Document>("document"))
        .transpose()?;
    Ok(doc.filter(|doc| site.visible_doc(doc)))
}

fn current<'a>(doc: &'a Document, lang: &str) -> &'a str {
    doc.accessibility
        .transcription
        .get(lang)
        .map_or("", String::as_str)
}

fn basis(doc: &Document, lang: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(doc.asset.as_bytes());
    hash.update([0]);
    hash.update(current(doc, lang).as_bytes());
    hex::encode(hash.finalize())
}

pub fn document_link(id: &str, lang: &str, transcript_lang: &str) -> String {
    format!(
        r#"<p><a href="{}">{}</a></p>"#,
        esc(&local_url(
            &format!("/documents/{id}/suggest-transcript"),
            transcript_lang
        )),
        crate::public::tr(lang, "Suggest a transcript edit")
    )
}

fn suggestion_fields(doc: &Document, lang: &str, proposed: &str) -> String {
    format!(
        r#"{}{}<label>{}<textarea name="text" rows="16" required>{}</textarea></label>"#,
        hidden("lang", lang),
        hidden("base", &basis(doc, lang)),
        tr(lang, "Proposed transcript"),
        esc(proposed)
    )
}

async fn suggest(
    app: App,
    Path(id): Path<String>,
    Query(query): Query<Search>,
    headers: HeaderMap,
) -> Web<Response> {
    let conn = app.store.read()?;
    let site = Site::load(&conn)?;
    let lang = site.lang(query.lang.as_deref());
    let doc = document(&conn, &site, &id)?.ok_or_else(|| Error::missing("Document not found"))?;
    let path = format!("/documents/{id}/suggest-transcript");
    if identify(&app, &headers).is_err() {
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("next", &path)
            .append_pair("lang", lang)
            .finish();
        return Ok(Redirect::to(&format!("/account?{query}")).into_response());
    }
    Ok(page(
        &app,
        Some(lang),
        "Suggest a transcript edit",
        &path,
        form(
            &path,
            &suggestion_fields(&doc, lang, current(&doc, lang)),
            tr(lang, "Send suggestion to the clerk"),
        ),
    )?
    .into_response())
}

#[derive(Deserialize)]
struct Proposal {
    lang: String,
    base: String,
    text: String,
}

fn update_suggestion(
    app: &App,
    email: &str,
    id: &str,
    existing: Option<&str>,
    input: Proposal,
) -> Result<()> {
    ensure!(!input.text.trim().is_empty(), "Enter a proposed transcript");
    app.store
        .change("citizen", "submit transcript suggestion", |tx| {
            let site = Site::load(tx)?;
            let (document_id, lang) = if let Some(id) = existing {
                let entry: Suggestion = store::object(tx, "transcript_suggestion", id)?
                    .context("Suggestion not found")?
                    .decode("transcript_suggestion")?;
                ensure!(
                    entry.citizen == email && entry.status == "pending",
                    "Suggestion is not editable"
                );
                (entry.document, entry.lang)
            } else {
                (id.to_owned(), input.lang.clone())
            };
            let doc = document(tx, &site, &document_id)?.context("Document not found")?;
            ensure!(
                site.settings.languages.contains(&lang) && doc.in_language(&lang),
                "Choose an available document language"
            );
            ensure!(
                basis(&doc, &lang) == input.base,
                "The transcript changed. Review the current version and try again."
            );
            ensure!(
                input.text.trim() != current(&doc, &lang).trim(),
                "The proposed transcript matches the published version"
            );
            let title = model::localized(&doc.title, &lang, &site.settings.default_language)
                .0
                .to_owned();
            let suggestion = Suggestion {
                citizen: email.into(),
                document: document_id,
                title,
                lang,
                asset: doc.asset,
                base: input.base,
                text: input.text,
                status: "pending".into(),
                updated: model::now(),
            };
            let id = existing.map_or_else(model::id, str::to_owned);
            Ok((
                vec![Operation::put("transcript_suggestion", &id, suggestion)?],
                (),
            ))
        })
}

fn signed_in(app: &App, headers: &HeaderMap) -> Web<String> {
    identify(app, headers)
        .map_err(|_| Error(StatusCode::UNAUTHORIZED, "Sign in to continue".into()))
}

async fn submit_suggestion(
    app: App,
    Path(id): Path<String>,
    headers: HeaderMap,
    Form(input): Form<Proposal>,
) -> Web<Redirect> {
    same_origin(&app, &headers)?;
    let email = signed_in(&app, &headers)?;
    let site = Site::load(&app.store.read()?)?;
    let path = local_url("/account", site.lang(Some(&input.lang)));
    block(move || update_suggestion(&app, &email, &id, None, input))
        .await
        .map_err(Error::invalid)?;
    Ok(Redirect::to(&path))
}

fn status(suggestion: &Suggestion, doc: Option<&Document>) -> &'static str {
    match suggestion.status.as_str() {
        "accepted" => "Accepted",
        "declined" => "Declined",
        "retracted" => "Retracted",
        _ if doc.is_none_or(|doc| {
            !published(suggestion, doc) && basis(doc, &suggestion.lang) != suggestion.base
        }) =>
        {
            "Conflict"
        }
        _ => "Awaiting review",
    }
}

fn published(suggestion: &Suggestion, doc: &Document) -> bool {
    doc.asset == suggestion.asset && current(doc, &suggestion.lang).trim() == suggestion.text.trim()
}

fn dashboard(app: &App, site: &Site, lang: &str, email: &str) -> Web<Html<String>> {
    let conn = app.store.read()?;
    let mut stmt = conn.prepare("SELECT id,value FROM objects WHERE kind='transcript_suggestion' AND json_extract(value,'$.citizen')=?1 ORDER BY revision DESC").map_err(anyhow::Error::from)?;
    let mut rows = stmt.query([email]).map_err(anyhow::Error::from)?;
    let mut out = format!(
        r#"{}<h2>{}</h2><ul class="items">"#,
        form(&local_url("/account/logout", lang), "", tr(lang, "Log out")),
        tr(lang, "Your transcript suggestions")
    );
    while let Some(row) = rows.next().map_err(anyhow::Error::from)? {
        let id: String = row.get(0).map_err(anyhow::Error::from)?;
        let value: String = row.get(1).map_err(anyhow::Error::from)?;
        let entry: Suggestion = serde_json::from_str(&value).map_err(anyhow::Error::from)?;
        let doc = document(&conn, site, &entry.document)?;
        let state = status(&entry, doc.as_ref());
        let _ = write!(
            out,
            "<li><h3>{}</h3><p>{} · {}</p><details><summary>{}</summary><pre>{}</pre></details>",
            esc(&entry.title),
            tr(lang, state),
            esc(&entry.updated),
            tr(lang, "View proposed text"),
            esc(&entry.text)
        );
        if entry.status == "pending" {
            if doc.is_some() {
                let _ = write!(
                    out,
                    r#"<p><a href="{}">{}</a></p>"#,
                    esc(&local_url(&format!("/account/suggestions/{id}"), lang)),
                    tr(
                        lang,
                        if state == "Conflict" {
                            "Resolve conflict"
                        } else {
                            "Revise suggestion"
                        }
                    )
                );
            }
            out.push_str(&form(
                &local_url(&format!("/account/suggestions/{id}/retract"), lang),
                "",
                tr(lang, "Retract suggestion"),
            ));
        }
        out.push_str("</li>");
    }
    out.push_str("</ul>");
    page(app, Some(lang), "Citizen account", "/account", out)
}

async fn revise(app: App, Path(id): Path<String>, headers: HeaderMap) -> Web<Html<String>> {
    let email = signed_in(&app, &headers)?;
    let conn = app.store.read()?;
    let entry: Suggestion = store::object(&conn, "transcript_suggestion", &id)?
        .ok_or_else(|| Error::missing("Suggestion not found"))?
        .decode("transcript_suggestion")?;
    if entry.citizen != email || entry.status != "pending" {
        return Err(Error::missing("Suggestion not editable"));
    }
    let site = Site::load(&conn)?;
    let doc = document(&conn, &site, &entry.document)?
        .ok_or_else(|| Error::missing("Document not found"))?;
    let path = format!("/account/suggestions/{id}");
    let fields = format!(
        r#"<details open><summary>{}</summary><pre>{}</pre></details>{}"#,
        tr(&entry.lang, "Current published transcript"),
        esc(current(&doc, &entry.lang)),
        suggestion_fields(&doc, &entry.lang, &entry.text)
    );
    page(
        &app,
        Some(&entry.lang),
        "Revise your transcript suggestion",
        &path,
        form(&path, &fields, tr(&entry.lang, "Send revised suggestion")),
    )
}

async fn revise_suggestion(
    app: App,
    Path(id): Path<String>,
    headers: HeaderMap,
    Form(input): Form<Proposal>,
) -> Web<Redirect> {
    same_origin(&app, &headers)?;
    let email = signed_in(&app, &headers)?;
    let site = Site::load(&app.store.read()?)?;
    let path = local_url("/account", site.lang(Some(&input.lang)));
    block(move || update_suggestion(&app, &email, "", Some(&id), input))
        .await
        .map_err(Error::invalid)?;
    Ok(Redirect::to(&path))
}

async fn retract(
    app: App,
    Path(id): Path<String>,
    Query(query): Query<AccountQuery>,
    headers: HeaderMap,
) -> Web<Redirect> {
    same_origin(&app, &headers)?;
    let email = signed_in(&app, &headers)?;
    let site = Site::load(&app.store.read()?)?;
    let path = local_url("/account", site.lang(query.lang.as_deref()));
    block(move || {
        app.store
            .change("citizen", "retract transcript suggestion", |tx| {
                let mut suggestion: Suggestion = store::object(tx, "transcript_suggestion", &id)?
                    .context("Suggestion not found")?
                    .decode("transcript_suggestion")?;
                ensure!(
                    suggestion.citizen == email && suggestion.status == "pending",
                    "Suggestion cannot be retracted"
                );
                suggestion.status = "retracted".into();
                suggestion.updated = model::now();
                Ok((
                    vec![Operation::put("transcript_suggestion", &id, suggestion)?],
                    (),
                ))
            })
    })
    .await
    .map_err(Error::invalid)?;
    Ok(Redirect::to(&path))
}

fn can_review(conn: &Connection, actor: &Access, id: &str, doc: &Document) -> Result<()> {
    let edit = Edit {
        draft: String::new(),
        kind: "document".into(),
        target: id.into(),
        base: None,
        value: Some(serde_json::to_value(doc)?),
    };
    access::edits(conn, actor, &[edit], ChangeAccess::Author)
}

async fn staff_suggestions(app: App, headers: HeaderMap) -> Web<Json<Vec<serde_json::Value>>> {
    let user = app
        .auth
        .identify(&app.store, &headers)
        .map_err(|_| Error(StatusCode::UNAUTHORIZED, "Sign in to continue".into()))?
        .0;
    Ok(Json(block(move || {
        let conn = app.store.read()?;
        let actor = Access::load(&conn, &user)?;
        let site = Site::load(&conn)?;
        let mut items = Vec::new();
        store::for_each(&conn, "transcript_suggestion", |id, value| {
            let entry: Suggestion = model::decode(value, "transcript_suggestion")?;
            if entry.status != "pending" { return Ok(()) }
            if let Some(doc) = document(&conn, &site, &entry.document)? && can_review(&conn, &actor, &entry.document, &doc).is_ok() {
                let published = published(&entry, &doc);
                items.push(serde_json::json!({"id":id,"document":entry.document,"lang":entry.lang,"title":entry.title,"text":entry.text,
                    "current":current(&doc, &entry.lang),"published":published,
                    "conflict":!published && entry.base != basis(&doc, &entry.lang),"updated":entry.updated}));
            }
            Ok(())
        })?;
        items.sort_by(|a, b| b["updated"].as_str().cmp(&a["updated"].as_str()));
        Ok(items)
    }).await?))
}

async fn staff_review(
    app: App,
    Path((id, action)): Path<(String, String)>,
    headers: HeaderMap,
) -> Web<StatusCode> {
    let user = app
        .auth
        .identify(&app.store, &headers)
        .map_err(|_| Error(StatusCode::UNAUTHORIZED, "Sign in to continue".into()))?
        .0;
    block(move || {
        app.store
            .change(&user, "review transcript suggestion", |tx| {
                let mut entry: Suggestion = store::object(tx, "transcript_suggestion", &id)?
                    .context("Suggestion not found")?
                    .decode("transcript_suggestion")?;
                ensure!(entry.status == "pending", "Suggestion was already resolved");
                let site = Site::load(tx)?;
                let doc = document(tx, &site, &entry.document)?.context("Document not found")?;
                can_review(tx, &Access::load(tx, &user)?, &entry.document, &doc)?;
                entry.status = match action.as_str() {
                    "accept" => {
                        ensure!(
                            published(&entry, &doc),
                            "Publish the proposed transcript before marking it accepted"
                        );
                        "accepted"
                    }
                    "decline" => "declined",
                    _ => anyhow::bail!("Unknown review action"),
                }
                .into();
                entry.updated = model::now();
                Ok((
                    vec![Operation::put("transcript_suggestion", &id, entry)?],
                    (),
                ))
            })
    })
    .await
    .map_err(Error::administrative)?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use axum::{
        body::{Body, to_bytes},
        http::Request,
    };
    use serde_json::json;
    use tower::ServiceExt;

    use super::*;

    async fn submit(
        public: &Router,
        path: &str,
        cookie: &str,
        fields: &[(&str, &str)],
    ) -> Result<Response> {
        let body = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(fields.iter().copied())
            .finish();
        Ok(public
            .clone()
            .oneshot(
                Request::post(path)
                    .header(header::ORIGIN, "https://example.test")
                    .header(header::COOKIE, cookie)
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(body))?,
            )
            .await?)
    }

    #[tokio::test]
    async fn verification_recovery_and_transcript_conflicts() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path().join("town.sqlite3"), "primary")?;
        crate::workflow::bootstrap(&store, "admin", Some("test-muni-passphrase"))?;
        let app = crate::tests::app(store.clone())?;
        let admin_cookie = app.auth.login(&store, "admin", "test-muni-passphrase")?;
        let admin_cookie = admin_cookie.split(';').next().unwrap();
        let (public, admin) = crate::routers(app);
        let email = "clerk-reader@example.test";
        let password = "first passphrase";
        let login = [("email", email), ("password", password)];
        let set = |password| [("password", password), ("confirmation", password)];
        let (id, secret) = issue(&store, email, false)?.context("verification token")?;
        let verification = format!("/account/email/{id}/{secret}");
        assert_eq!(
            submit(&public, "/account/login", "", &login)
                .await?
                .status(),
            StatusCode::UNAUTHORIZED
        );
        assert!(issue(&store, email, true)?.is_none());
        assert_eq!(
            submit(&public, &verification, "", &set(password))
                .await?
                .status(),
            StatusCode::SEE_OTHER
        );
        assert_eq!(
            submit(&public, &verification, "", &set(password))
                .await?
                .status(),
            StatusCode::NOT_FOUND
        );
        let response = submit(&public, "/account/login", "", &login).await?;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let citizen_cookie = response.headers()[header::SET_COOKIE]
            .to_str()?
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        let admin_state = admin
            .clone()
            .oneshot(
                Request::get("/api/state")
                    .header(header::COOKIE, &citizen_cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(admin_state.status(), StatusCode::UNAUTHORIZED);
        let (id, secret) = issue(&store, email, true)?.context("recovery token")?;
        let recovery = format!("/account/email/{id}/{secret}");
        let fresh = "second passphrase";
        assert_eq!(
            submit(&public, &recovery, "", &set(fresh)).await?.status(),
            StatusCode::SEE_OTHER
        );
        assert_eq!(
            submit(&public, "/account/login", "", &login)
                .await?
                .status(),
            StatusCode::UNAUTHORIZED
        );
        let response = submit(
            &public,
            "/account/login",
            "",
            &[("email", email), ("password", fresh)],
        )
        .await?;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let fresh_cookie = response.headers()[header::SET_COOKIE]
            .to_str()?
            .split(';')
            .next()
            .unwrap()
            .to_owned();

        let home = crate::workflow::settings(&store.read()?)?.home.unwrap();
        let viewer = model::id();
        let document_id = model::id();
        let mut doc: Document = serde_json::from_value(json!({
            "title":{"en":"Minutes"}, "date":"2026-12-06", "asset":"test", "filename":"minutes.pdf", "viewers":[viewer],
            "accessibility":{"mode":"manual","transcription":{"en":"Original text"}}
        }))?;
        store.change("admin", "test published document", |_| {
            Ok((
                vec![
                    Operation::put(
                        "page",
                        &home,
                        json!({"slug":"home","title":{"en":"Home"},"rows":[
                            [{"id":viewer,"type":"documents","title":{"en":"Minutes"}}]
                        ]}),
                    )?,
                    Operation::put("document", &document_id, &doc)?,
                ],
                (),
            ))
        })?;
        let path = format!("/documents/{document_id}/suggest-transcript");
        let base = basis(&doc, "en");
        let proposed = [
            ("lang", "en"),
            ("base", base.as_str()),
            ("text", "Corrected text"),
        ];
        assert_eq!(
            submit(&public, &path, &citizen_cookie, &proposed)
                .await?
                .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            submit(&public, &path, &fresh_cookie, &proposed)
                .await?
                .status(),
            StatusCode::SEE_OTHER
        );
        let suggestion_id: String = store.read()?.query_row(
            "SELECT id FROM objects WHERE kind='transcript_suggestion'",
            [],
            |row| row.get(0),
        )?;
        doc.accessibility
            .transcription
            .insert("en".into(), "Updated text".into());
        store.change("admin", "test publication", |_| {
            Ok((vec![Operation::put("document", &document_id, &doc)?], ()))
        })?;
        let response = public
            .clone()
            .oneshot(
                Request::get("/account")
                    .header(header::COOKIE, &fresh_cookie)
                    .body(Body::empty())?,
            )
            .await?;
        let body = to_bytes(response.into_body(), usize::MAX).await?;
        assert!(std::str::from_utf8(&body)?.contains("Resolve conflict"));
        let revise = format!("/account/suggestions/{suggestion_id}");
        assert_eq!(
            submit(&public, &revise, &fresh_cookie, &proposed)
                .await?
                .status(),
            StatusCode::BAD_REQUEST
        );
        let base = basis(&doc, "en");
        let rebased = [
            ("lang", "en"),
            ("base", base.as_str()),
            ("text", "Updated and corrected text"),
        ];
        assert_eq!(
            submit(&public, &revise, &fresh_cookie, &rebased)
                .await?
                .status(),
            StatusCode::SEE_OTHER
        );
        assert_eq!(
            submit(&public, &format!("{revise}/retract"), &fresh_cookie, &[])
                .await?
                .status(),
            StatusCode::SEE_OTHER
        );
        let suggestion: Suggestion =
            store::object(&store.read()?, "transcript_suggestion", &suggestion_id)?
                .context("suggestion")?
                .decode("transcript_suggestion")?;
        assert_eq!(suggestion.status, "retracted");

        assert_eq!(
            submit(&public, &path, &fresh_cookie, &rebased)
                .await?
                .status(),
            StatusCode::SEE_OTHER
        );
        let review = admin
            .clone()
            .oneshot(
                Request::get("/api/transcript-suggestions")
                    .header(header::COOKIE, admin_cookie)
                    .body(Body::empty())?,
            )
            .await?;
        let items: Vec<serde_json::Value> =
            serde_json::from_slice(&to_bytes(review.into_body(), usize::MAX).await?)?;
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["published"], false);
        let pending_id = items[0]["id"].as_str().context("pending suggestion id")?;
        let accept = || async {
            Ok::<_, anyhow::Error>(
                admin
                    .clone()
                    .oneshot(
                        Request::post(format!("/api/transcript-suggestions/{pending_id}/accept"))
                            .header(header::COOKIE, admin_cookie)
                            .header("X-Muni-Request", "admin")
                            .body(Body::empty())?,
                    )
                    .await?
                    .status(),
            )
        };
        assert_eq!(accept().await?, StatusCode::BAD_REQUEST);
        doc.accessibility
            .transcription
            .insert("en".into(), rebased[2].1.into());
        store.change("admin", "test approval", |_| {
            Ok((vec![Operation::put("document", &document_id, &doc)?], ()))
        })?;
        assert_eq!(accept().await?, StatusCode::NO_CONTENT);
        let entry: Suggestion = store::object(&store.read()?, "transcript_suggestion", pending_id)?
            .context("accepted suggestion")?
            .decode("transcript_suggestion")?;
        assert_eq!(entry.status, "accepted");
        Ok(())
    }
}
