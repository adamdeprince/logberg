use std::env;

use anyhow::{Context, ensure};
use axum::{
    Json, Router,
    body::Body,
    extract::{Path, RawQuery, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::{get, post, put},
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    App, Error, Web,
    access::{self, Access, Definition, Permission, Rule},
    ai, auth, block, file_from_body,
    model::{self, Account, Document, Draft, DraftStatus, Role, WidgetBody},
    public,
    store::{self, Operation},
    workflow::{self, Proposed},
};

pub fn router() -> Router<App> {
    Router::new()
        .merge(crate::preview::router())
        .merge(crate::provenance::router())
        .merge(crate::emergency::admin_router())
        .route("/", get(shell))
        .route("/assets/admin.js", get(script))
        .route("/api/login", post(login))
        .route("/api/logout", post(logout))
        .route("/api/state", get(state))
        .route("/api/design/google-fonts", get(google_fonts))
        .route("/api/locale", put(locale))
        .route("/api/accounts", post(account))
        .route("/api/accounts/{user}", put(update_account))
        .route("/api/roles", post(create_role))
        .route("/api/roles/{id}", put(update_role).delete(delete_role))
        .route("/api/drafts", post(create))
        .route("/api/drafts/{id}", get(get_draft).put(edit))
        .route("/api/drafts/{id}/resolve", post(resolve_conflict))
        .route(
            "/api/drafts/{id}/history",
            get(download_draft_history).post(keep_work),
        )
        .route("/api/drafts/{id}/{action}", post(action))
        .route("/api/uploads", post(upload))
        .route("/api/uploads/space", get(upload_space))
        .route("/api/uploads/{digest}/text", get(extract_text))
        .route("/media/{digest}", get(media))
        .route("/api/ai", post(assistant))
        .route("/api/ai/agent", post(agent))
        .route(
            "/api/ai/connections",
            get(connections).put(configure_connection),
        )
        .route(
            "/api/ai/connections/{provider}",
            axum::routing::delete(disconnect_connection),
        )
        .route("/api/ai/connections/{provider}/test", post(test_connection))
        .route(
            "/api/ai/personal-connections",
            get(personal_connections).put(configure_personal_connection),
        )
        .route(
            "/api/ai/personal-connections/{provider}",
            axum::routing::delete(remove_personal_connection),
        )
        .route(
            "/api/ai/personal-connections/{provider}/test",
            post(test_personal_connection),
        )
        .route("/api/requests", post(request))
        .route(
            "/api/requests/with-attachments",
            post(request_with_attachments),
        )
        .route(
            "/api/requests/{id}/attachments/{attachment}",
            get(private_request_attachment),
        )
        .route("/api/requests/{id}/close", post(close_request))
}

async fn shell() -> Html<&'static str> {
    Html(
        r##"<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>Sovereignty administration</title>
  <link rel="stylesheet" href="/assets/site.css">
  <script type="module" src="/assets/admin.js"></script>
</head>
<body class="admin">
  <a class="skip" href="#main">Skip to content</a>
  <div id="app"></div>
  <div id="announcements" class="visually-hidden" role="status" aria-live="polite"></div>
  <noscript><p>The administration editor needs JavaScript.</p></noscript>
</body>
</html>
"##,
    )
}
async fn script() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        include_str!("../target/ui/admin.js"),
    )
}

pub(crate) fn identity(app: &App, headers: &HeaderMap) -> Web<(String, Account)> {
    app.auth
        .identify(&app.store, headers)
        .map_err(|_| Error(StatusCode::UNAUTHORIZED, "Sign in to continue".into()))
}

async fn google_fonts(
    State(app): State<App>,
    headers: HeaderMap,
) -> Web<Json<crate::design::GoogleCatalog>> {
    identity(&app, &headers)?;
    Ok(Json(crate::design::google_catalog(&app.http).await))
}

fn permitted(app: &App, headers: &HeaderMap, permission: Permission) -> Web<String> {
    let (user, _) = identity(app, headers)?;
    Access::load(&app.store.read()?, &user)?
        .require(permission)
        .map_err(Error::administrative)?;
    Ok(user)
}

fn administrator(app: &App, headers: &HeaderMap) -> Web<String> {
    let (user, _) = identity(app, headers)?;
    Access::load(&app.store.read()?, &user)?
        .require_admin()
        .map_err(Error::administrative)?;
    Ok(user)
}

#[derive(Deserialize)]
struct Login {
    username: String,
    password: String,
}

async fn login(State(app): State<App>, Json(input): Json<Login>) -> Web<Response> {
    let cookie = block(move || {
        app.auth
            .login(&app.store, input.username.trim(), &input.password)
    })
    .await
    .map_err(|_| {
        Error(
            StatusCode::UNAUTHORIZED,
            "Invalid username or password".into(),
        )
    })?;
    let mut response = Json(json!({"signed_in":true})).into_response();
    response.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_str(&cookie).map_err(anyhow::Error::from)?,
    );
    Ok(response)
}

async fn logout(State(app): State<App>) -> Web<Response> {
    let mut response = StatusCode::NO_CONTENT.into_response();
    response.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_str(&app.auth.cookie("", 0)).map_err(anyhow::Error::from)?,
    );
    Ok(response)
}

async fn state(State(app): State<App>, headers: HeaderMap) -> Web<Json<Value>> {
    let (user, _) = identity(&app, &headers)?;
    let mut conn = app.store.read()?;
    let tx = conn.transaction().map_err(anyhow::Error::from)?;
    let account: Account = store::object(&tx, "account", &user)?
        .ok_or_else(|| Error::forbidden("Staff account unavailable"))?
        .decode("account")?;
    let access = Access::for_account(&tx, &account, None)?;
    let mut drafts = Vec::new();
    for item in store::list(&tx, "draft")? {
        let draft: Draft = model::decode(item.value.clone(), "draft")?;
        if access::can_read_draft(&tx, &access, &user, &item.id, &draft)? {
            drafts.push(item);
        }
    }
    let accounts = if access.admin {
        store::list(&tx, "account")?
            .into_iter()
            .map(|item| {
                json!({
                    "id":item.id,"name":item.value["name"],"role":item.value["role"],
                    "public_attribution":item.value["public_attribution"],
                    "permission_overrides":item.value["permission_overrides"]
                })
            })
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let requests = store::list(&tx, "request")?
        .into_iter()
        .filter(|item| {
            access.global(Permission::ManageRequests)
                || item.value["author"].as_str() == Some(&user)
        })
        .collect::<Vec<_>>();
    let submissions = if access.global(Permission::ViewSubmissions) {
        store::list(&tx, "submission")?
    } else {
        Vec::new()
    };
    let mut documents = store::list(&tx, "document")?;
    let mut records = store::list(&tx, "record")?;
    let mut ordinance_items = store::list(&tx, "ordinance_item")?;
    if !access.global(Permission::ViewWithdrawn) {
        let site = public::Site::load(&tx)?;
        let mut visible = Vec::new();
        for item in documents {
            let document: Document = model::decode(item.value.clone(), "document")?;
            if site.visible_doc(&document) {
                visible.push(item);
            }
        }
        documents = visible;
        records.retain(|item| {
            item.value["widget"]
                .as_str()
                .and_then(|id| site.widget(id))
                .is_some_and(|widget| {
                    matches!(
                        widget.body,
                        WidgetBody::Records { .. } | WidgetBody::Calendar { .. }
                    )
                })
        });
        ordinance_items.retain(|item| {
            item.value["widget"]
                .as_str()
                .and_then(|id| site.widget(id))
                .is_some_and(|widget| matches!(widget.body, WidgetBody::Ordinances))
        });
    }
    Ok(Json(json!({
        "user": {"id":user,"name":account.name,"role":account.role,"locale":account.locale,
                 "admin":access.admin,"rules":access.rules,"can_edit":access.can_edit()},
        "settings": workflow::settings(&tx)?,
        "virtual_hosts": store::list(&tx, "virtual_host")?,
        "provenance": crate::provenance::mode(&tx)?,
        "public_signing": crate::audit::identity(&tx)?.is_some(),
        "pages": store::list(&tx, "page")?,
        "documents": documents, "records": records, "ordinance_items": ordinance_items,
        "drafts": drafts, "accounts": accounts, "requests":requests, "submissions":submissions,
        "providers": ai::Provider::available(&tx, &user)?.into_iter()
            .filter(|provider| access.global(provider.permission())).collect::<Vec<_>>(),
        "roles": if access.admin { access::role_options(&tx)? } else { Vec::new() },
        "permission_catalog": if access.admin { access::catalog() } else { Value::Null },
        "origin": &*app.public_origin,
    })))
}

#[derive(Deserialize)]
struct Locale {
    language: String,
}
async fn locale(
    State(app): State<App>,
    headers: HeaderMap,
    Json(input): Json<Locale>,
) -> Web<StatusCode> {
    let (user, _) = identity(&app, &headers)?;
    if !matches!(input.language.as_str(), "en" | "es") {
        return Err(Error::invalid("Unsupported admin language"));
    }
    app.store
        .change(&user, "update interface language", |tx| {
            let mut account: Account = store::object(tx, "account", &user)?
                .context("Account unavailable")?
                .decode("account")?;
            account.locale = input.language;
            Ok((vec![Operation::put("account", &user, account)?], ()))
        })
        .map_err(Error::invalid)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct NewAccount {
    username: String,
    name: String,
    password: String,
    role: Role,
    #[serde(default)]
    public_attribution: String,
    #[serde(default)]
    permission_overrides: Vec<Rule>,
}

fn public_attribution(value: &str) -> anyhow::Result<String> {
    ensure!(
        !value.chars().any(char::is_control),
        "Public attribution must be a single line"
    );
    Ok(value.trim().to_owned())
}
async fn account(
    State(app): State<App>,
    headers: HeaderMap,
    Json(input): Json<NewAccount>,
) -> Web<StatusCode> {
    let user = administrator(&app, &headers)?;
    block(move || {
        let username = input.username.trim();
        ensure!(
            model::slug(username),
            "Use a lowercase username with hyphens"
        );
        let mut account = auth::account(input.name, &input.password, input.role)?;
        account.public_attribution = public_attribution(&input.public_attribution)?;
        account.permission_overrides = input.permission_overrides;
        app.store.change(&user, "create account", |tx| {
            Access::load(tx, &user)?.require_admin()?;
            access::validate_assignment(tx, &account)?;
            ensure!(
                store::object(tx, "account", username)?.is_none(),
                "Username already exists"
            );
            Ok((vec![Operation::put("account", username, account)?], ()))
        })
    })
    .await
    .map_err(Error::administrative)?;
    Ok(StatusCode::CREATED)
}

#[derive(Deserialize)]
struct UpdateAccount {
    name: String,
    #[serde(default)]
    password: String,
    role: Role,
    #[serde(default)]
    public_attribution: Option<String>,
    #[serde(default)]
    permission_overrides: Option<Vec<Rule>>,
}

async fn update_account(
    State(app): State<App>,
    Path(target): Path<String>,
    headers: HeaderMap,
    Json(input): Json<UpdateAccount>,
) -> Web<StatusCode> {
    let user = administrator(&app, &headers)?;
    block(move || {
        ensure!(!input.name.trim().is_empty(), "Enter a name");
        let replacement = if input.password.is_empty() {
            None
        } else {
            Some(auth::account(
                input.name.clone(),
                &input.password,
                input.role.clone(),
            )?)
        };
        app.store.change(&user, "update account", |tx| {
            Access::load(tx, &user)?.require_admin()?;
            let mut current: Account = store::object(tx, "account", &target)?
                .context("Account unavailable")?
                .decode("account")?;
            if let Some(replacement) = replacement {
                current.salt = replacement.salt;
                current.password_hash = replacement.password_hash;
            }
            current.name = input.name;
            current.role = input.role;
            if let Some(rules) = input.permission_overrides {
                current.permission_overrides = rules;
            }
            access::validate_assignment(tx, &current)?;
            if let Some(attribution) = input.public_attribution {
                current.public_attribution = public_attribution(&attribution)?;
            }
            if current.role != Role::Owner {
                let other: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM objects WHERE kind='account'
                     AND id<>?1 AND json_extract(value,'$.role')='owner')",
                    [&target],
                    |row| row.get(0),
                )?;
                ensure!(other, "Keep at least one administrator");
            }
            if workflow::settings(tx)?.independent_approval {
                access::require_approvers(tx, Some((&target, &current)), None)?;
            }
            Ok((vec![Operation::put("account", &target, current)?], ()))
        })
    })
    .await
    .map_err(Error::administrative)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn create_role(
    State(app): State<App>,
    headers: HeaderMap,
    Json(input): Json<Definition>,
) -> Web<(StatusCode, Json<Value>)> {
    let user = administrator(&app, &headers)?;
    let id = model::id();
    save_role(&app, &user, &id, input, true)?;
    Ok((StatusCode::CREATED, Json(json!({"id": id}))))
}

async fn update_role(
    State(app): State<App>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(input): Json<Definition>,
) -> Web<StatusCode> {
    let user = administrator(&app, &headers)?;
    save_role(&app, &user, &id, input, false)?;
    Ok(StatusCode::NO_CONTENT)
}

fn save_role(app: &App, user: &str, id: &str, mut input: Definition, create: bool) -> Web<()> {
    app.store
        .change(
            user,
            if create { "create role" } else { "update role" },
            |tx| {
                Access::load(tx, user)?.require_admin()?;
                input.name = input.name.trim().to_owned();
                ensure!(
                    !input.name.is_empty() && !input.name.chars().any(char::is_control),
                    "Enter a role name"
                );
                access::validate_rules(&input.rules)?;
                ensure!(
                    create || store::object(tx, "role", id)?.is_some(),
                    "Custom role not found"
                );
                if workflow::settings(tx)?.independent_approval {
                    access::require_approvers(tx, None, Some((id, &input)))?;
                }
                Ok((vec![Operation::put("role", id, input)?], ()))
            },
        )
        .map_err(Error::administrative)
}

async fn delete_role(
    State(app): State<App>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Web<StatusCode> {
    let user = administrator(&app, &headers)?;
    app.store.change(&user, "delete role", |tx| {
        Access::load(tx, &user)?.require_admin()?;
        ensure!(store::object(tx, "role", &id)?.is_some(), "Custom role not found");
        let assigned: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM objects WHERE kind='account' AND json_extract(value,'$.role')=?1)",
            [&id], |row| row.get(0),
        )?;
        ensure!(!assigned, "Reassign employees before deleting this role");
        Ok((vec![Operation::delete("role", &id)], ()))
    }).map_err(Error::administrative)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct NewDraft {
    title: String,
}

async fn create(
    State(app): State<App>,
    headers: HeaderMap,
    Json(input): Json<NewDraft>,
) -> Web<Json<Value>> {
    let (user, _) = identity(&app, &headers)?;
    let draft =
        workflow::new_draft(&app.store, &user, input.title).map_err(Error::administrative)?;
    Ok(Json(json!({"id":draft})))
}

async fn get_draft(
    State(app): State<App>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Web<Json<Value>> {
    let (user, _) = identity(&app, &headers)?;
    let mut read = app.store.read()?;
    let conn = read.transaction().map_err(anyhow::Error::from)?;
    let actor = Access::load(&conn, &user)?;
    let object = workflow::draft(&conn, &id).map_err(|_| Error::missing("Change set not found"))?;
    let draft: Draft = object.clone().decode("draft")?;
    if !access::can_read_draft(&conn, &actor, &user, &id, &draft)? {
        return Err(Error::forbidden(
            "This change set belongs to another staff member",
        ));
    }
    let has_history: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM objects WHERE kind='draft_history' AND json_extract(value,'$.draft')=?1)",
        [&id], |row| row.get(0),
    ).map_err(anyhow::Error::from)?;
    Ok(Json(json!({
        "draft": object, "edits": store::edits(&conn, &id)?,
        "conflicts": if draft.author == user && matches!(draft.status, DraftStatus::Open | DraftStatus::Submitted) {
            workflow::conflicts(&conn, &id)?
        } else { Vec::new() },
        "has_history": has_history && (draft.author == user || actor.global(Permission::ViewWorkingHistory)),
        "can_review": draft.status == DraftStatus::Submitted && access::can_review(&conn, &actor, &id)?,
    })))
}

async fn resolve_conflict(
    State(app): State<App>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(input): Json<workflow::Resolution>,
) -> Web<StatusCode> {
    let (user, _) = identity(&app, &headers)?;
    block(move || workflow::resolve(&app.store, &user, &id, input))
        .await
        .map_err(Error::administrative)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct DraftUpdate {
    expected: i64,
    edits: Vec<Proposed>,
}

async fn edit(
    State(app): State<App>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(input): Json<DraftUpdate>,
) -> Web<StatusCode> {
    let (user, _) = identity(&app, &headers)?;
    block(move || workflow::save(&app.store, &user, &id, input.edits, input.expected))
        .await
        .map_err(Error::administrative)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn action(
    State(app): State<App>,
    Path((id, action)): Path<(String, String)>,
    headers: HeaderMap,
) -> Web<StatusCode> {
    let (user, _) = identity(&app, &headers)?;
    block(move || workflow::action(&app.store, &user, &id, &action))
        .await
        .map_err(Error::administrative)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct UploadContext {
    draft: Option<String>,
    #[serde(default)]
    optimize_jpeg: bool,
}

async fn upload_space(State(app): State<App>, headers: HeaderMap) -> Web<Json<Value>> {
    permitted(&app, &headers, Permission::Upload)?;
    let available = block(move || app.image_cache.storage_available(&app.store.path)).await?;
    Ok(Json(json!({"available_bytes": available})))
}

async fn upload(
    State(app): State<App>,
    axum::extract::Query(context): axum::extract::Query<UploadContext>,
    headers: HeaderMap,
    body: Body,
) -> Web<Json<Value>> {
    let user = permitted(&app, &headers, Permission::Upload)?;
    let file = file_from_body(body).await?;
    let (digest, mime) = block(move || {
        let mut file = file.reopen()?;
        let mime = store::sniff(&mut file)?;
        if context.optimize_jpeg {
            ensure!(
                mime == "image/jpeg",
                "Only JPEG uploads can be optimized with jpegtran"
            );
            file = crate::jpeg::optimize(&mut file)?;
        }
        let digest = app.store.add_asset_for_draft(
            &user,
            &mut file,
            None,
            mime,
            context.draft.as_deref(),
        )?;
        Ok((digest, mime))
    })
    .await
    .map_err(Error::administrative)?;
    Ok(Json(json!({"asset":digest,"mime":mime})))
}

async fn keep_work(
    State(app): State<App>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(value): Json<Value>,
) -> Web<StatusCode> {
    let (user, _) = identity(&app, &headers)?;
    block(move || workflow::retain_work(&app.store, &user, &id, value))
        .await
        .map_err(Error::administrative)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn download_draft_history(
    State(app): State<App>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Web<Response> {
    let (user, _) = identity(&app, &headers)?;
    let file = block(move || {
        use std::io::Write;
        let mut read = app.store.read()?;
        let conn = read.transaction()?;
        let draft: Draft = workflow::draft(&conn, &id)?.decode("draft")?;
        if draft.author != user {
            Access::load(&conn, &user)?.require(Permission::ViewWorkingHistory)?;
        }
        let mut statement = conn.prepare(
            "SELECT id,revision,value FROM objects WHERE kind='draft_history'
             AND json_extract(value,'$.draft')=?1 ORDER BY revision,id",
        )?;
        let mut rows = statement.query([id])?;
        let mut output = std::io::BufWriter::new(tempfile::tempfile()?);
        while let Some(row) = rows.next()? {
            let mut value: Value = serde_json::from_str(row.get_ref(2)?.as_str()?)?;
            value["id"] = json!(row.get_ref(0)?.as_str()?);
            value["revision"] = json!(row.get::<_, i64>(1)?);
            serde_json::to_writer(&mut output, &value)?;
            output.write_all(b"\n")?;
        }
        Ok(output.into_inner()?)
    })
    .await
    .map_err(Error::administrative)?;
    Ok((
        [
            (header::CONTENT_TYPE, "application/x-ndjson"),
            (
                header::CONTENT_DISPOSITION,
                "attachment; filename=working-history.ndjson",
            ),
        ],
        crate::file_body(file)?,
    )
        .into_response())
}

async fn media(
    State(app): State<App>,
    Path(digest): Path<String>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
) -> Web<Response> {
    let (user, _) = identity(&app, &headers)?;
    let id = digest.clone();
    let (snapshot, info) = block(move || {
        let snapshot = app.store.read()?;
        snapshot.execute_batch("BEGIN")?;
        access::require_asset(&snapshot, &user, &id)?;
        let (_, info) = store::asset_info(&snapshot, &id)?;
        Ok((snapshot, info))
    })
    .await
    .map_err(Error::administrative)?;
    let filename = (info.mime == "application/pdf").then_some("source.pdf");
    let mut response = public::stream_asset(
        app.image_cache,
        snapshot,
        digest,
        info,
        filename,
        crate::image_delivery::bypass_insert(query.as_deref()),
    )
    .await?;
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    Ok(response)
}

async fn extract_text(
    State(app): State<App>,
    Path(digest): Path<String>,
    headers: HeaderMap,
) -> Web<Json<Value>> {
    let user = permitted(&app, &headers, Permission::Upload)?;
    let text = block(move || {
        let mut read = app.store.read()?;
        let conn = read.transaction()?;
        Access::load(&conn, &user)?.require(Permission::Upload)?;
        access::require_asset(&conn, &user, &digest)?;
        let file = tempfile::NamedTempFile::new()?;
        let (mime, _) = store::copy_asset_from(&conn, &digest, file.as_file())?;
        ensure!(mime == "application/pdf", "The original must be a PDF");
        let pdf = lopdf::Document::load(file.path())?;
        let mut result = String::new();
        for page in pdf.get_pages().keys() {
            let text = pdf.extract_text(&[*page])?;
            if !text.trim().is_empty() {
                if !result.is_empty() {
                    result.push_str("\n\n");
                }
                result.push_str(text.trim());
            }
        }
        ensure!(
            !result.is_empty(),
            "The PDF has no extractable text. Provide a manual or AI transcription for search."
        );
        Ok(result)
    })
    .await
    .map_err(Error::administrative)?;
    Ok(Json(json!({"text": text})))
}

#[derive(Deserialize)]
struct AiRequest {
    provider: ai::Provider,
    #[serde(flatten)]
    task: ai::Task,
}

async fn assistant(
    State(app): State<App>,
    headers: HeaderMap,
    Json(input): Json<AiRequest>,
) -> Web<Json<Value>> {
    let user = permitted(&app, &headers, input.provider.permission())?;
    Ok(Json(
        ai::fulfill(&app, &user, input.provider, input.task)
            .await
            .map_err(ai_error)?,
    ))
}

fn ai_error(error: anyhow::Error) -> Error {
    if error.is::<access::Denied>() {
        Error::administrative(error)
    } else {
        Error::upstream(error)
    }
}

async fn agent(
    State(app): State<App>,
    headers: HeaderMap,
    Json(step): Json<crate::agent::Step>,
) -> Web<Json<Value>> {
    let user = permitted(&app, &headers, step.provider.permission())?;
    Ok(Json(
        crate::agent::next(&app, &user, step)
            .await
            .map_err(ai_error)?,
    ))
}

async fn connections(
    State(app): State<App>,
    headers: HeaderMap,
) -> Web<Json<Vec<ai::ConnectionStatus>>> {
    permitted(&app, &headers, Permission::AiConnections)?;
    Ok(Json(ai::connection_status(&app)?))
}

async fn configure_connection(
    State(app): State<App>,
    headers: HeaderMap,
    Json(input): Json<ai::Configure>,
) -> Web<StatusCode> {
    let user = permitted(&app, &headers, Permission::AiConnections)?;
    ai::configure(&app, &user, input).map_err(Error::administrative)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn disconnect_connection(
    State(app): State<App>,
    headers: HeaderMap,
    Path(provider): Path<ai::Provider>,
) -> Web<StatusCode> {
    let user = permitted(&app, &headers, Permission::AiConnections)?;
    ai::disconnect(&app, &user, provider).map_err(Error::administrative)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn test_connection(
    State(app): State<App>,
    headers: HeaderMap,
    Path(provider): Path<ai::Provider>,
) -> Web<StatusCode> {
    permitted(&app, &headers, Permission::AiConnections)?;
    ai::test_connection(&app, provider, None)
        .await
        .map_err(Error::upstream)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn personal_connections(
    State(app): State<App>,
    headers: HeaderMap,
) -> Web<Json<Vec<ai::ConnectionStatus>>> {
    let (user, _) = identity(&app, &headers)?;
    Ok(Json(ai::personal_status(&app, &user)?))
}

async fn configure_personal_connection(
    State(app): State<App>,
    headers: HeaderMap,
    Json(input): Json<ai::Configure>,
) -> Web<StatusCode> {
    let (user, _) = identity(&app, &headers)?;
    ai::configure_personal(&app, &user, input).map_err(Error::administrative)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn remove_personal_connection(
    State(app): State<App>,
    Path(provider): Path<ai::Provider>,
    headers: HeaderMap,
) -> Web<StatusCode> {
    let (user, _) = identity(&app, &headers)?;
    ai::disconnect_personal(&app, &user, provider).map_err(Error::administrative)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn test_personal_connection(
    State(app): State<App>,
    Path(provider): Path<ai::Provider>,
    headers: HeaderMap,
) -> Web<StatusCode> {
    let user = permitted(&app, &headers, provider.permission())?;
    ai::test_connection(&app, provider, Some(&user))
        .await
        .map_err(ai_error)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct Request {
    id: String,
    kind: String,
    title: String,
    body: String,
    #[serde(default)]
    body_html: Option<String>,
    #[serde(default)]
    public_confirmed: bool,
}

#[derive(serde::Serialize, Deserialize)]
struct Attachment {
    id: String,
    filename: String,
    digest: String,
}

async fn request(
    State(app): State<App>,
    headers: HeaderMap,
    Json(input): Json<Request>,
) -> Web<Json<Value>> {
    let user = identity(&app, &headers)?.0;
    submit_request(app, user, input, Vec::new()).await
}

async fn request_with_attachments(
    State(app): State<App>,
    headers: HeaderMap,
    body: Body,
) -> Web<Json<Value>> {
    use futures_util::TryStreamExt as _;
    use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _};

    #[derive(Deserialize)]
    struct FileInfo {
        filename: String,
        size: u64,
    }
    #[derive(Deserialize)]
    struct Submission {
        #[serde(flatten)]
        request: Request,
        attachments: Vec<FileInfo>,
    }

    let user = identity(&app, &headers)?.0;
    // A JSON line declares the files. Exactly that many raw bytes follow.
    let mut stream =
        tokio_util::io::StreamReader::new(body.into_data_stream().map_err(std::io::Error::other));
    let mut metadata = Vec::new();
    stream
        .read_until(b'\n', &mut metadata)
        .await
        .map_err(Error::invalid)?;
    let Submission {
        request,
        attachments,
    } = serde_json::from_slice(&metadata).map_err(Error::invalid)?;
    let (_, permission) = request_permission(&request)?;
    Access::load(&app.store.read()?, &user)?
        .require(permission)
        .map_err(Error::administrative)?;
    let mut files = Vec::new();
    for FileInfo { filename, size } in attachments {
        if filename.trim().is_empty() || filename.chars().any(char::is_control) {
            return Err(Error::invalid("Each attachment needs a filename"));
        }
        i32::try_from(size)
            .map_err(|_| Error::invalid("Attachment exceeds SQLite's BLOB address range"))?;
        let file = tempfile::tempfile().map_err(anyhow::Error::from)?;
        let mut output = tokio::io::BufWriter::new(tokio::fs::File::from_std(file));
        if tokio::io::copy(&mut (&mut stream).take(size), &mut output)
            .await
            .map_err(Error::invalid)?
            != size
        {
            return Err(Error::invalid("Attachment ended early"));
        }
        output.flush().await.map_err(anyhow::Error::from)?;
        let mut file = output.into_inner().into_std().await;
        files.push(
            block(move || {
                use std::io::{Seek as _, SeekFrom};
                file.seek(SeekFrom::Start(0))?;
                let (_, digest) = muni_audit_protocol::hash_reader(&mut file)?;
                Ok((
                    Attachment {
                        id: model::id(),
                        filename,
                        digest: hex::encode(digest),
                    },
                    file,
                ))
            })
            .await?,
        );
    }
    if !stream.fill_buf().await.map_err(Error::invalid)?.is_empty() {
        return Err(Error::invalid("Unexpected bytes after request attachments"));
    }
    submit_request(app, user, request, files).await
}

fn request_permission(input: &Request) -> Web<(bool, Permission)> {
    Ok(match input.kind.as_str() {
        "admin_work" => (true, Permission::PrivateRequest),
        "support" if input.public_confirmed => (false, Permission::SupportRequest),
        "feature" if input.public_confirmed => (false, Permission::FeatureRequest),
        _ => {
            return Err(Error::invalid(
                "Choose a request type and confirm public publication when applicable",
            ));
        }
    })
}

async fn submit_request(
    app: App,
    user: String,
    mut input: Request,
    files: Vec<(Attachment, std::fs::File)>,
) -> Web<Json<Value>> {
    if let Some(html) = &mut input.body_html {
        *html = model::clean_html(html);
        input.body = model::html_text(html).trim().to_owned();
    }
    if !model::identifier(&input.id)
        || input.title.trim().is_empty()
        || input.body.trim().is_empty()
    {
        return Err(Error::invalid("Enter a request title and details"));
    }
    let (private, permission) = request_permission(&input)?;
    Access::load(&app.store.read()?, &user)?
        .require(permission)
        .map_err(Error::administrative)?;
    let github = if private {
        None
    } else {
        let repo = env::var("MUNI_PUBLIC_ISSUE_REPO")
            .map_err(|_| Error::invalid("The public issue tracker is not configured"))?;
        let token = env::var("MUNI_GITHUB_TOKEN")
            .map_err(|_| Error::invalid("The public issue tracker credential is not configured"))?;
        let Some((owner, repository)) = repo.split_once('/') else {
            return Err(Error::invalid("Invalid issue repository"));
        };
        if ![owner, repository].iter().all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
                && !matches!(*part, "." | "..")
        }) {
            return Err(Error::invalid("Invalid issue repository"));
        }
        let repository: Value = app
            .http
            .get(format!("https://api.github.com/repos/{repo}"))
            .bearer_auth(&token)
            .send()
            .await
            .map_err(Error::upstream)?
            .error_for_status()
            .map_err(Error::upstream)?
            .json()
            .await
            .map_err(Error::upstream)?;
        if repository["private"] != false
            || repository["has_issues"] != true
            || repository["archived"] == true
        {
            return Err(Error::invalid(
                "Configure a public GitHub repository with issues enabled",
            ));
        }
        Some((repo, token))
    };
    let id = input.id;
    let mut value = json!({
        "kind":input.kind,"title":input.title,"body":input.body,"author":user,
        "time":model::now(),"visibility":if private {"private"} else {"public"},
        "status":if private {"open"} else {"sending"}
    });
    if let Some(html) = &input.body_html {
        value["body_html"] = json!(html);
    }
    value["attachments"] = json!(
        files
            .iter()
            .map(|(attachment, _)| attachment)
            .collect::<Vec<_>>()
    );
    let written = value.clone();
    let request_id = id.clone();
    let request_user = user.clone();
    let db = app.store.clone();
    let already = block(move || {
        db.change(&request_user, "submit request", |tx| {
            Access::load(tx, &request_user)?.require(permission)?;
            if let Some(existing) = store::object(tx, "request", &request_id)? {
                ensure!(
                    existing.value["author"].as_str() == Some(&request_user),
                    "Request belongs to another account"
                );
                return Ok((Vec::new(), Some(existing.value)));
            }
            let mut changes = Vec::new();
            for (attachment, mut file) in files {
                let mime = store::sniff(&mut file).unwrap_or("application/octet-stream");
                if store::write_asset(tx, &attachment.digest, mime, &mut file)? {
                    changes.push(Operation::Asset {
                        digest: attachment.digest,
                    });
                }
            }
            changes.push(Operation::put("request", &request_id, &written)?);
            Ok((changes, None))
        })
    })
    .await
    .map_err(Error::administrative)?;
    if let Some(value) = already {
        return Ok(Json(json!({"id":id,"request":value})));
    }
    if let Some((repo, token)) = github {
        let title = if input.kind == "feature" {
            format!("Feature request: {}", input.title)
        } else {
            format!("Technical support: {}", input.title)
        };
        let mut body = input.body_html.unwrap_or(input.body);
        if let Some(attachments) = value["attachments"].as_array() {
            for (index, attachment) in attachments.iter().enumerate() {
                let key = attachment["id"].as_str().context("Missing attachment ID")?;
                use std::fmt::Write as _;
                let _ = write!(
                    body,
                    "\n\n[Download attachment {}]({}/request-attachments/{id}/{key})",
                    index + 1,
                    app.public_origin
                );
            }
        }
        let result = app
            .http
            .post(format!("https://api.github.com/repos/{repo}/issues"))
            .bearer_auth(token)
            .header("Accept", "application/vnd.github+json")
            .json(&json!({"title":title,"body":format!("{body}\n\nMuni request: {id}")}))
            .send()
            .await;
        match result {
            Ok(response) if response.status().is_success() => {
                let body: Value = response.json().await.map_err(Error::upstream)?;
                value["url"] = body["html_url"].clone();
                value["status"] = json!("open");
            }
            Ok(response) => {
                value["status"] = json!("delivery_error");
                value["delivery_error"] =
                    json!(format!("Tracker returned HTTP {}", response.status()));
            }
            Err(_) => {
                value["status"] = json!("delivery_unknown");
                value["delivery_error"] = json!(
                    "Check the public tracker for the request reference before resubmitting."
                );
            }
        }
        app.store
            .change(&user, "record issue delivery", |_| {
                Ok((vec![Operation::put("request", &id, &value)?], ()))
            })
            .map_err(Error::invalid)?;
    }
    Ok(Json(json!({"id":id,"request":value})))
}

pub async fn public_request_attachment(
    State(app): State<App>,
    Path((id, key)): Path<(String, String)>,
) -> Web<Response> {
    request_attachment(app, &id, &key, None).await
}

async fn private_request_attachment(
    State(app): State<App>,
    Path((id, key)): Path<(String, String)>,
    headers: HeaderMap,
) -> Web<Response> {
    let user = identity(&app, &headers)?.0;
    request_attachment(app, &id, &key, Some(&user)).await
}

async fn request_attachment(app: App, id: &str, key: &str, user: Option<&str>) -> Web<Response> {
    let attachment = {
        let conn = app.store.read()?;
        let request = store::object(&conn, "request", id)?
            .ok_or_else(|| Error::missing("Attachment not found"))?;
        let allowed = match user {
            Some(user) => {
                request.value["author"] == user
                    || Access::load(&conn, user)?.global(Permission::ManageRequests)
            }
            None => request.value["visibility"] == "public" && request.value["status"] == "open",
        };
        if !allowed {
            return Err(Error::missing("Attachment not found"));
        }
        let value = request.value["attachments"]
            .as_array()
            .and_then(|items| items.iter().find(|item| item["id"] == key))
            .ok_or_else(|| Error::missing("Attachment not found"))?;
        model::decode::<Attachment>(value.clone(), "request attachment")?
    };
    let mut response =
        public::serve_asset(app, attachment.digest, Some(attachment.filename), false).await?;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    Ok(response)
}

async fn close_request(
    State(app): State<App>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Web<StatusCode> {
    let user = permitted(&app, &headers, Permission::ManageRequests)?;
    app.store
        .change(&user, "close private request", |tx| {
            Access::load(tx, &user)?.require(Permission::ManageRequests)?;
            let mut item = store::object(tx, "request", &id)?.context("Request not found")?;
            ensure!(
                item.value["visibility"] == "private",
                "Close this request in the public tracker"
            );
            item.value["status"] = json!("closed");
            item.value["closed_by"] = json!(user);
            Ok((vec![Operation::put("request", &id, item.value)?], ()))
        })
        .map_err(Error::administrative)?;
    Ok(StatusCode::NO_CONTENT)
}
