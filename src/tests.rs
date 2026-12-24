use std::path::Path;

use anyhow::{Context, Result, ensure};
use axum::{
    Router,
    body::{Body, Bytes, to_bytes},
    http::{Request, StatusCode, header},
};
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::{
    App, auth, http_client, model, routers,
    store::{self, Operation, Store},
    workflow,
};

fn open(directory: &Path, name: &str, role: &str) -> Result<Store> {
    Store::open(directory.join(format!("{name}.sqlite3")), role)
}

pub(super) fn app(store: Store) -> Result<App> {
    Ok(App {
        traffic: crate::traffic::Counters::default(),
        image_cache: crate::image_delivery::Cache::new(
            store.path.with_extension("test-image-cache"),
            4 * 1024 * 1024,
            0,
        ),
        store,
        search: crate::search::SearchIndex::default(),
        auth: auth::Auth::new(None, false)?,
        http: http_client()?,
        admin_origin: "https://admin.example.test".into(),
        public_origin: "https://example.test".into(),
        push: None,
        websub_hub: None,
        ocr: crate::ocr::Queue::new(),
    })
}

#[tokio::test]
async fn jpeg_upload_hashes_the_selected_representation() -> Result<()> {
    use std::process::Command;

    let directory = tempfile::tempdir()?;
    let store = open(directory.path(), "jpeg-options", "primary")?;
    workflow::bootstrap(&store, "admin", Some("test-muni-passphrase"))?;
    let (_, admin) = routers(app(store.clone())?);
    let owner = login(&admin, "admin").await?;
    let draft = workflow::new_draft(&store, "admin", "JPEG choices".into())?;
    let upload = async |query: &str, bytes: &[u8]| {
        call(
            &admin,
            "POST",
            &format!("/api/uploads?draft={draft}{query}"),
            Some(&owner),
            Body::from(bytes.to_vec()),
            "image/jpeg",
        )
        .await
    };
    for invalid in [&b"%PDF-1.4"[..], &[0xff, 0xd8, 0xff, 0xd9]] {
        let (status, _, _) = upload("&optimize_jpeg=true", invalid).await?;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    // jpegtran is optional for deployments that accept only unmodified uploads.
    let source = match Command::new("jpegtran")
        .args([
            "-copy",
            "all",
            "-progressive",
            "demos/dogpelier-town-hall.jpg",
        ])
        .output()
    {
        Ok(output) => output,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    assert!(source.status.success());
    let path = directory.path().join("progressive.jpg");
    std::fs::write(&path, &source.stdout)?;
    let optimized = Command::new("jpegtran")
        .args(["-copy", "all", "-optimize", "-strict"])
        .arg(path)
        .output()?;
    assert!(optimized.status.success());
    assert_ne!(source.stdout, optimized.stdout);
    for (query, expected) in [
        ("", &source.stdout),
        ("&optimize_jpeg=true", &optimized.stdout),
    ] {
        let (status, _, bytes) = upload(query, &source.stdout).await?;
        assert_eq!(status, StatusCode::OK);
        let response: Value = serde_json::from_slice(&bytes)?;
        let id = hex::encode(muni_audit_protocol::hash_reader(&mut expected.as_slice())?.1);
        assert_eq!(response["asset"], id);
        crate::jpeg_storage::compress(&store, &id)?;
        let mut stored = Vec::new();
        store.copy_asset(&id, &mut stored)?;
        assert_eq!(&stored, expected);
    }
    Ok(())
}

#[tokio::test]
async fn jpeg_storage_preserves_originals_and_streams_cache_aware_renditions() -> Result<()> {
    use std::io::Write as _;

    let directory = tempfile::tempdir()?;
    let store = open(directory.path(), "jpeg", "primary")?;
    workflow::bootstrap(&store, "admin", Some("test-muni-passphrase"))?;
    let app = app(store.clone())?;
    let cache = app.image_cache.clone();
    let (public, admin) = routers(app);
    let owner = login(&admin, "admin").await?;
    let source = include_bytes!("../demos/dogpelier-town-hall.jpg");
    let draft = workflow::new_draft(&store, "admin", "Publish JPEG".into())?;
    let (status, _, bytes) = call(
        &admin,
        "POST",
        &format!("/api/uploads?draft={draft}"),
        Some(&owner),
        Body::from(&source[..]),
        "image/jpeg",
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let upload: Value = serde_json::from_slice(&bytes)?;
    let asset = upload["asset"].as_str().unwrap();
    assert!(!store::asset_info(&store.read()?, asset)?.1.lepton);
    let home = workflow::settings(&store.read()?)?.home.unwrap();
    let revision = workflow::draft(&store.read()?, &draft)?.revision;
    let viewer = model::id();
    let document = model::id();
    let image = json!({"asset":asset,"accessibility":{"mode":"decorative"}});
    workflow::save(
        &store,
        "admin",
        &draft,
        vec![
            workflow::Proposed {
                kind: "page".into(),
                target: home,
                observed_revision: None,
                value: Some(json!({"slug":"home","title":{"en":"Home"},"rows":[
                    [{"id":model::id(),"type":"banner","title":{"en":"Home"},"image":image}],
                    [{"id":viewer,"type":"documents","title":{"en":"Images"}}]
                ]})),
            },
            workflow::Proposed {
                kind: "document".into(),
                target: document.clone(),
                observed_revision: None,
                value: Some(
                    json!({"title":{"en":"Town Hall"},"date":"2026-12-04","asset":asset,"filename":"town.jpg","viewers":[viewer],"accessibility":{"mode":"manual","description":{"en":"Town Hall"}}}),
                ),
            },
        ],
        revision,
    )?;
    workflow::action(&store, "admin", &draft, "submit")?;
    workflow::action(&store, "admin", &draft, "approve")?;
    let checkpoint = store.position()?.checkpoint;
    crate::jpeg_storage::compress(&store, asset)?;
    assert!(store::asset_info(&store.read()?, asset)?.1.lepton);
    assert_eq!(store.position()?.checkpoint, checkpoint);
    let mut restored = Vec::new();
    assert_eq!(
        store.copy_asset(asset, &mut restored)?.1,
        source.len() as u64
    );
    assert_eq!(&restored, source);
    let original_hash = muni_audit_protocol::hash_reader(&mut &source[..])?;
    assert_eq!(store::hash_asset(&store.read()?, asset)?, original_hash);

    let snapshot = directory.path().join("image-snapshot.sqlite3");
    store.checkpoint_backup(&snapshot)?;
    let spare = open(directory.path(), "jpeg-spare", "spare")?;
    spare.seed(&snapshot, store.position()?.term)?;
    assert!(store::asset_info(&spare.read()?, asset)?.1.lepton);
    restored.clear();
    spare.copy_asset(asset, &mut restored)?;
    assert_eq!(&restored, source);

    let get =
        async |path: &str| call(&public, "GET", path, None, Body::empty(), "image/jpeg").await;
    let media = format!("/media/{asset}");
    let screen = format!("{media}/screen/160");
    let original_cache = cache.target(asset, None);
    let variant_cache = cache.target(asset, Some(160));
    let export: Value = serde_json::from_slice(&get("/exports/site.json").await?.2)?;
    let export_url = export["assets"][asset]["url"].as_str().unwrap();
    assert_eq!(export_url, format!("{media}?nocache"));
    let document_url = export["collections"][&viewer][0]["original"]
        .as_str()
        .unwrap();
    assert!(document_url.ends_with("/original?nocache"));
    let xml = get("/exports/site.xml").await?.2;
    assert!(std::str::from_utf8(&xml)?.contains(export_url));
    assert!(std::str::from_utf8(&xml)?.contains(document_url));
    assert_eq!(&get(document_url).await?.2[..], source);
    assert!(!original_cache.exists());
    assert_eq!(&get(&format!("{media}?nocache")).await?.2[..], source);
    assert!(!original_cache.exists());
    let (status, headers, resized) = get(&format!("{screen}?nocache")).await?;
    assert_eq!(status, StatusCode::OK);
    assert!(!headers.contains_key(header::CONTENT_LENGTH));
    assert_eq!(image::load_from_memory(&resized)?.width(), 160);
    assert!(!variant_cache.exists());
    assert!(!original_cache.exists());
    assert_eq!(&get(&screen).await?.2[..], &resized[..]);
    assert!(variant_cache.is_file());
    let (_, headers, hit) = get(&format!("{screen}?nocache")).await?;
    assert!(headers.contains_key(header::CONTENT_LENGTH));
    assert_eq!(hit, resized);
    assert_eq!(&get(&media).await?.2[..], source);
    assert!(original_cache.is_file());
    assert_eq!(
        &get(&format!("{media}/screen/3840?nocache")).await?.2[..],
        source
    );
    let (status, _, space) = call(
        &admin,
        "GET",
        "/api/uploads/space",
        Some(&owner),
        Body::empty(),
        "application/json",
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert!(
        serde_json::from_slice::<Value>(&space)?["available_bytes"]
            .as_u64()
            .unwrap()
            > 0
    );

    let mut invalid = tempfile::tempfile()?;
    invalid.write_all(&[0xff, 0xd8, 0xff, 0xd9])?;
    let invalid_digest = store.add_asset("admin", &mut invalid, None, "image/jpeg")?;
    crate::jpeg_storage::compress(&store, &invalid_digest)?;
    assert!(!store::asset_info(&store.read()?, &invalid_digest)?.1.lepton);
    Ok(())
}

pub(super) async fn call(
    router: &Router,
    method: &str,
    uri: &str,
    cookie: Option<&str>,
    body: Body,
    mime: &str,
) -> Result<(StatusCode, axum::http::HeaderMap, Bytes)> {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, mime);
    if let Some(cookie) = cookie {
        request = request
            .header(header::COOKIE, cookie)
            .header("X-Muni-Request", "admin");
    }
    let response = router.clone().oneshot(request.body(body)?).await?;
    let (parts, body) = response.into_parts();
    Ok((
        parts.status,
        parts.headers,
        to_bytes(body, usize::MAX).await?,
    ))
}

async fn json_call(
    router: &Router,
    method: &str,
    uri: &str,
    cookie: &str,
    value: Value,
    status: StatusCode,
) -> Result<Value> {
    let (code, _, bytes) = call(
        router,
        method,
        uri,
        Some(cookie),
        Body::from(serde_json::to_vec(&value)?),
        "application/json",
    )
    .await?;
    ensure!(
        code == status,
        "{method} {uri}: expected {status}, received {code}: {}",
        String::from_utf8_lossy(&bytes)
    );
    if bytes.is_empty() {
        return Ok(Value::Null);
    }
    Ok(serde_json::from_slice(&bytes)?)
}

async fn login(router: &Router, username: &str) -> Result<String> {
    let (status, headers, bytes) = call(
        router,
        "POST",
        "/api/login",
        Some(""),
        Body::from(json!({"username":username,"password":"test-muni-passphrase"}).to_string()),
        "application/json",
    )
    .await?;
    ensure!(
        status == StatusCode::OK,
        "Login failed: {}",
        String::from_utf8_lossy(&bytes)
    );
    Ok(headers[header::SET_COOKIE]
        .to_str()?
        .split(';')
        .next()
        .unwrap()
        .to_owned())
}

type TestSocket = tokio_tungstenite::WebSocketStream<tokio::io::DuplexStream>;

async fn socket(router: Router, path: &str, cookie: Option<&str>) -> Result<TestSocket> {
    socket_at(router, "admin.example.test", path, cookie).await
}

async fn socket_at(
    router: Router,
    host: &str,
    path: &str,
    cookie: Option<&str>,
) -> Result<TestSocket> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
    // Duplex capacity is flow control. Hyper and WebSocket frames can span many reads.
    let (server, client) = tokio::io::duplex(4096);
    tokio::spawn(async move {
        let _ = hyper::server::conn::http1::Builder::new()
            .serve_connection(
                hyper_util::rt::TokioIo::new(server),
                hyper_util::service::TowerToHyperService::new(router),
            )
            .with_upgrades()
            .await;
    });
    let mut request = format!("ws://{host}{path}").into_client_request()?;
    if let Some(cookie) = cookie {
        request
            .headers_mut()
            .insert(header::COOKIE, cookie.parse()?);
        request
            .headers_mut()
            .insert(header::ORIGIN, "https://admin.example.test".parse()?);
    }
    Ok(tokio_tungstenite::client_async(request, client).await?.0)
}

async fn update(socket: &mut TestSocket) -> Result<Value> {
    use anyhow::Context as _;
    use futures_util::StreamExt as _;
    let message = tokio::time::timeout(std::time::Duration::from_secs(5), socket.next())
        .await?
        .context("WebSocket closed before its state update")??;
    Ok(serde_json::from_str(message.to_text()?)?)
}

#[tokio::test]
async fn home_is_protected_and_public_pages_use_widgets_for_search_and_navigation() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = open(directory.path(), "home", "primary")?;
    workflow::bootstrap(&store, "admin", Some("test-muni-passphrase"))?;
    let (public, admin) = routers(app(store.clone())?);
    let owner = login(&admin, "admin").await?;
    let get = |path| call(&public, "GET", path, None, Body::empty(), "text/html");
    let (status, headers, blank) = get("/").await?;
    assert_eq!(status, StatusCode::OK);
    assert!(headers.contains_key(header::ETAG));
    assert!(
        std::str::from_utf8(&blank)?
            .contains(r#"<main id="main" class="public-main" tabindex="-1"></main>"#)
    );
    for absent in [
        "Municipal website",
        "<header",
        "<footer",
        "<nav",
        r#"role="search""#,
        "fonts.googleapis.com",
    ] {
        assert!(!std::str::from_utf8(&blank)?.contains(absent), "{absent}");
    }
    let mut settings = workflow::settings(&store.read()?)?;
    let home = settings.home.clone().unwrap();
    let draft = workflow::new_draft(&store, "admin", "Build home".into())?;
    let edit_path = format!("/api/drafts/{draft}");
    let revision = workflow::draft(&store.read()?, &draft)?.revision;
    json_call(
        &admin,
        "PUT",
        &edit_path,
        &owner,
        json!({"expected":revision,"edits":[{"kind":"page","target":home,"value":null}]}),
        StatusCode::FORBIDDEN,
    )
    .await?;
    let mut png = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(4, 4).write_to(&mut png, image::ImageFormat::Png)?;
    let (status, _, result) = call(
        &admin,
        "POST",
        &format!("/api/uploads?draft={draft}"),
        Some(&owner),
        Body::from(png.into_inner()),
        "image/png",
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let upload: Value = serde_json::from_slice(&result)?;
    let asset = upload["asset"].as_str().unwrap();
    let image = format!("/media/{asset}/screen/48");
    assert_eq!(get(&image).await?.0, StatusCode::NOT_FOUND);
    let menu = model::id();
    let banner = model::id();
    let search = model::id();
    let secondary = model::id();
    let mut items = json!([
        {"label":{"en":"Contact staff"},"target":"/pages/contact","icon":{"asset":asset}},
        {"label":{"en":"Records"},"target":"/exports"},
        {"spacer":"stretch"},
        {"html":{"en":format!(r#"<p>Town hall directions <span style="color:#000000;background-color:#ffffff">Hours</span></p><p><a href="/pages/contact" aria-label="Get directions"><img src="/media/{asset}" alt="" style="width:40%"></a></p>"#)},
         "images":[{"asset":asset,"accessibility":{"mode":"decorative","description":{},"transcription":{}}}]}
    ]);
    let mut page = json!({"slug":"home","title":{"en":"Home"},"background":"#efefef","rows":[
        [{"id":menu,"type":"menu","title":{"en":"Town menu"},"grid":{"columns":1,"rows":1},"links":items,
          "width":"full","separators":true,"colors":{"foreground":"#FFFFFF","background":"#132f25"}}],
        [{"id":banner,"type":"banner","title":{"en":"Welcome"},"search":true,"height_px":240,
          "action":{"label":{"en":"Retired banner action"},"target":"/retired"}}],
        [{"id":search,"type":"search","title":{"en":"Find a service"}}]
    ]});
    assert!(model::validate("page", page.clone()).is_err());
    page["rows"][0][0]["grid"]["columns"] = json!(5);
    items[0]["children"] = json!([{"label":{"en":"Home"},"target":"/"}]);
    page["rows"][0][0]["links"] = items;
    let mut invalid = page.clone();
    invalid["rows"][0][0]["button_colors"] = json!({"foreground":"#eeeeee","background":"#ffffff"});
    assert!(model::validate("page", invalid).is_err());
    let mut invalid = page.clone();
    invalid["rows"][1][0]["height_px"] = json!(0);
    assert!(model::validate("page", invalid).is_err());
    let mut invalid = page.clone();
    invalid["rows"][0][0]["links"][3]["html"]["en"] = json!(
        r#"<p><span style="color:#000000">Insufficient contrast against the menu</span></p>"#
    );
    assert!(model::validate("page", invalid).is_err());
    settings.name.insert("en".into(), "Town of Elm".into());
    settings.copyright_notice = true;
    settings.design_language.fonts.insert(
        "site".into(),
        crate::design::SiteFont::Google("Lora".into()),
    );
    let unused = crate::design::SiteFont::Google("Roboto".into());
    settings
        .design_language
        .fonts
        .insert("weather".into(), unused);
    json_call(&admin, "PUT", &edit_path, &owner, json!({
        "expected":revision,"edits":[
            {"kind":"page","target":home,"value":page},
            {"kind":"settings","target":"site","value":settings},
            {"kind":"page","target":secondary,"value":{"slug":"contact","title":{"en":"Contact"},"rows":[]}}
        ]
    }), StatusCode::NO_CONTENT).await?;
    let (status, _, preview) = call(
        &admin,
        "GET",
        &format!("/changeset/{draft}/"),
        Some(&owner),
        Body::empty(),
        "text/html",
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let preview = std::str::from_utf8(&preview)?;
    assert!(
        preview.contains("--banner-height:240px") && preview.contains("data-menu-width=\"full\"")
    );
    assert!(
        preview.contains(&format!("href=\"/changeset/{draft}/pages/contact\""))
            && preview.contains("aria-label=\"Get directions\"")
    );
    assert_eq!(get(&image).await?.0, StatusCode::NOT_FOUND);
    workflow::action(&store, "admin", &draft, "submit")?;
    workflow::action(&store, "admin", &draft, "approve")?;
    let (_, headers, body) = get("/").await?;
    let body = std::str::from_utf8(&body)?;
    assert!(body.find("municipal-banner").unwrap() < body.find("menu-grid").unwrap());
    assert!(body.contains(r#"data-custom-height style="--banner-height:240px""#));
    assert!(!body.contains("Retired banner action"));
    assert_eq!(body.matches(r#"role="search""#).count(), 2);
    assert!(body.contains("--menu-columns:5") && body.contains(r#"alt="" width="32" height="32""#));
    assert!(body.contains(r#"data-menu-width="full" data-menu-colors style="--content-foreground:#ffffff;--content-background:#132f25""#));
    assert!(body.contains(r#"class="menu-divider" aria-hidden="true">|</span>"#));
    assert!(body.contains(r#"class="menu-spacer" aria-hidden="true""#));
    assert!(body.contains(r#"<p>Town hall directions <span style="color:#000000;background-color:#ffffff">Hours</span>"#));
    assert!(body.contains("aria-label=\"Get directions\"") && body.contains("style=\"width:40%\""));
    assert!(body.contains("© ") && body.contains("Town of Elm"));
    assert!(body.contains(r#"href="https://logberg.goblinreactor.com/">Built to be free on the open-source Lögberg platform."#));
    assert!(body.contains("family=Lora&amp;display=swap") && !body.contains("family=Roboto"));
    assert!(body.contains(r#"<body class="themed-page" style="#));
    assert!(
        headers[header::CONTENT_SECURITY_POLICY]
            .to_str()?
            .contains("https://fonts.gstatic.com")
    );
    assert_eq!(get(&image).await?.0, StatusCode::OK);
    let export: Value = serde_json::from_slice(&get("/exports/site.json").await?.2)?;
    assert_eq!(export["assets"][asset]["mime"], "image/png");

    let restyle = workflow::new_draft(&store, "admin", "Restyle menu".into())?;
    page["rows"][0][0]["width"] = json!("centered");
    page["rows"][0][0]["colors"] = json!({"foreground":"#142c51","background":"#e8f1ff"});
    page["rows"][0][0]["button_colors"] = json!({"foreground":"#F5FFF7","background":"#132F25"});
    workflow::save(
        &store,
        "admin",
        &restyle,
        vec![workflow::Proposed {
            kind: "page".into(),
            target: home.clone(),
            value: Some(page),
            observed_revision: None,
        }],
        workflow::draft(&store.read()?, &restyle)?.revision,
    )?;
    workflow::action(&store, "admin", &restyle, "submit")?;
    workflow::action(&store, "admin", &restyle, "approve")?;
    let (_, _, body) = get("/").await?;
    let body = std::str::from_utf8(&body)?;
    assert!(body.contains(r#"data-menu-width="centered" data-menu-colors data-menu-button-colors style="--content-foreground:#142c51;--content-background:#e8f1ff;--menu-button-foreground:#f5fff7;--menu-button-background:#132f25""#));
    assert!(body.contains(r#"<p>Town hall directions <span style="color:#000000;background-color:#ffffff">Hours</span>"#));

    let pending = workflow::new_draft(&store, "admin", "Retire contact page".into())?;
    workflow::save(
        &store,
        "admin",
        &pending,
        vec![workflow::Proposed {
            kind: "page".into(),
            target: secondary.clone(),
            value: None,
            observed_revision: None,
        }],
        workflow::draft(&store.read()?, &pending)?.revision,
    )?;
    workflow::action(&store, "admin", &pending, "submit")?;
    let switch = workflow::new_draft(&store, "admin", "Change homepage".into())?;
    settings.home = Some(secondary);
    workflow::save(
        &store,
        "admin",
        &switch,
        vec![workflow::Proposed {
            kind: "settings".into(),
            target: "site".into(),
            value: Some(serde_json::to_value(settings)?),
            observed_revision: None,
        }],
        workflow::draft(&store.read()?, &switch)?.revision,
    )?;
    workflow::action(&store, "admin", &switch, "submit")?;
    workflow::action(&store, "admin", &switch, "approve")?;
    assert!(
        workflow::action(&store, "admin", &pending, "approve")
            .unwrap_err()
            .to_string()
            .contains("home page cannot be withdrawn")
    );
    let (status, headers, _) = get("/pages/contact?lang=en").await?;
    assert_eq!(status, StatusCode::PERMANENT_REDIRECT);
    assert_eq!(headers[header::LOCATION], "/?lang=en");
    assert_eq!(get("/pages/home").await?.0, StatusCode::OK);
    Ok(())
}

#[tokio::test]
async fn staff_preview_and_conflict_updates_use_the_working_site_without_publishing() -> Result<()>
{
    let directory = tempfile::tempdir()?;
    let store = open(directory.path(), "preview", "primary")?;
    workflow::bootstrap(&store, "admin", Some("test-muni-passphrase"))?;
    let clerk = auth::account(
        "Viewer".into(),
        "test-muni-passphrase",
        model::Role::Support,
    )?;
    store.change("admin", "add staff", |_| {
        Ok((vec![Operation::put("account", "viewer", clerk)?], ()))
    })?;
    let (public, admin) = routers(app(store.clone())?);
    let owner = login(&admin, "admin").await?;
    let viewer = login(&admin, "viewer").await?;
    let home = workflow::settings(&store.read()?)?.home.unwrap();
    let draft = workflow::new_draft(&store, "admin", "Share a working site".into())?;
    let preview = format!("/changeset/{draft}/");
    let old = workflow::draft(&store.read()?, &draft)?.revision;
    let mut stream = socket(admin.clone(), &format!("{preview}updates"), Some(&owner)).await?;
    let mut notifications = socket(admin.clone(), "/api/draft-updates", Some(&owner)).await?;
    assert_eq!(update(&mut notifications).await?["conflicts"], json!([]));
    let first = update(&mut stream).await?;
    assert_eq!(first["conflicts"], json!([]));
    assert_eq!(
        call(&admin, "GET", &preview, None, Body::empty(), "text/html")
            .await?
            .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        call(&public, "GET", &preview, None, Body::empty(), "text/html")
            .await?
            .0,
        StatusCode::NOT_FOUND
    );

    let widget = model::id();
    let working = json!({"slug":"home","title":{"en":"Working home"},"rows":[[
        {"id":widget,"type":"content","title":{"en":"Working title"},"font":"ibm_plex_sans","html":{"en":"<p>Unpublished salamander</p><a href=\"/pages/home\">Return home</a>"}}
    ]]});
    workflow::save(
        &store,
        "admin",
        &draft,
        vec![workflow::Proposed {
            kind: "page".into(),
            target: home.clone(),
            value: Some(working),
            observed_revision: None,
        }],
        old,
    )?;
    let staged = update(&mut stream).await?;
    assert_ne!(first["revision"], staged["revision"]);
    let (status, headers, body) = call(
        &admin,
        "GET",
        &preview,
        Some(&viewer),
        Body::empty(),
        "text/html",
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    let body = std::str::from_utf8(&body)?;
    assert!(
        body.contains("Unpublished salamander")
            && body.contains("data-site-font=\"google\"")
            && body.contains(
                "https://fonts.googleapis.com/css2?family=IBM+Plex+Sans&amp;display=swap"
            )
    );
    assert!(body.contains(&format!("href=\"{preview}pages/home\"")));
    let (status, headers, _) = call(
        &admin,
        "GET",
        &format!("{preview}pages/home?lang=en"),
        Some(&viewer),
        Body::empty(),
        "text/html",
    )
    .await?;
    assert_eq!(status, StatusCode::PERMANENT_REDIRECT);
    assert_eq!(headers[header::LOCATION], format!("{preview}?lang=en"));
    let (_, _, search) = call(
        &admin,
        "GET",
        &format!("{preview}search?q=salamander"),
        Some(&viewer),
        Body::empty(),
        "text/html",
    )
    .await?;
    assert!(std::str::from_utf8(&search)?.contains("Working title"));
    let (_, _, live) = call(&public, "GET", "/", None, Body::empty(), "text/html").await?;
    assert!(!std::str::from_utf8(&live)?.contains("Unpublished salamander"));

    let competing = workflow::new_draft(&store, "admin", "Competing publication".into())?;
    workflow::save(
        &store,
        "admin",
        &competing,
        vec![workflow::Proposed {
            kind: "page".into(),
            target: home.clone(),
            value: Some(json!({"slug":"home","title":{"en":"Competing edit"},"rows":[]})),
            observed_revision: None,
        }],
        workflow::draft(&store.read()?, &competing)?.revision,
    )?;
    workflow::action(&store, "admin", &competing, "submit")?;
    workflow::action(&store, "admin", &competing, "approve")?;
    let conflict = update(&mut stream).await?;
    assert_eq!(conflict["conflicts"][0]["target"], home);
    assert_eq!(
        update(&mut notifications).await?["conflicts"][0]["draft"],
        draft
    );
    let resolution = json!({
        "kind":"page","target":home,"draft_revision":workflow::draft(&store.read()?, &draft)?.revision,
        "published_revision":conflict["conflicts"][0]["published_revision"], "keep_draft":true,
    });
    json_call(
        &admin,
        "POST",
        &format!("/api/drafts/{draft}/resolve"),
        &viewer,
        resolution.clone(),
        StatusCode::FORBIDDEN,
    )
    .await?;
    json_call(
        &admin,
        "POST",
        &format!("/api/drafts/{draft}/resolve"),
        &owner,
        resolution,
        StatusCode::NO_CONTENT,
    )
    .await?;
    assert_eq!(update(&mut stream).await?["conflicts"], json!([]));
    assert_eq!(update(&mut notifications).await?["conflicts"], json!([]));
    workflow::action(&store, "admin", &draft, "submit")?;
    workflow::action(&store, "admin", &draft, "approve")?;
    assert_eq!(update(&mut stream).await?["closed"], true);
    Ok(())
}

#[tokio::test]
async fn draft_publication_documents_editor_html_and_exports() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = open(directory.path(), "primary", "primary")?;
    workflow::bootstrap(&store, "admin", Some("test-muni-passphrase"))?;
    let (public, admin) = routers(app(store.clone())?);
    let cookie = login(&admin, "admin").await?;
    let state = json_call(
        &admin,
        "GET",
        "/api/state",
        &cookie,
        Value::Null,
        StatusCode::OK,
    )
    .await?;
    let page = state["pages"][0]["id"].as_str().unwrap();
    let viewer = model::id();
    let content = model::id();
    let records = model::id();
    let doc = model::id();
    let record = model::id();

    let draft = json_call(
        &admin,
        "POST",
        "/api/drafts",
        &cookie,
        json!({"title":"Public records"}),
        StatusCode::OK,
    )
    .await?;
    let draft = draft["id"].as_str().unwrap();
    let url = format!("/api/drafts/{draft}");

    // A moderately large upload exceeds Axum's default JSON body limit.
    let mut original = Vec::from(b"%PDF-1.7\n");
    original.resize(3 * 1024 * 1024, b' ');
    let (status, _, bytes) = call(
        &admin,
        "POST",
        "/api/uploads",
        Some(&cookie),
        Body::from(original.clone()),
        "application/octet-stream",
    )
    .await?;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    let uploaded: Value = serde_json::from_slice(&bytes)?;

    let meta = json_call(&admin, "GET", &url, &cookie, Value::Null, StatusCode::OK).await?;
    json_call(&admin, "PUT", &url, &cookie, json!({
        "expected": meta["draft"]["revision"],
        "edits":[
          {"kind":"page","target":page,"value":{"title":{"en":"Town home"},"slug":"home","rows":[[
              {"id":content,"type":"content","title":{"en":"Welcome"},"html":{"en":"<ol><li>First</li></ol><ul><li>Second</li></ul><table><tr><th scope=\"col\">Service</th></tr><tr><td>Water</td></tr></table><script>Removed</script>"}},
              {"id":viewer,"type":"documents","title":{"en":"Water reports"}}
          ],[{"id":records,"type":"records","title":{"en":"Services"},"fields":[{"name":"result","label":{"en":"Result"},"type":"text","required":true}]}]]}},
          {"kind":"document","target":doc,"value":{"title":{"en":"December report"},"date":"2026-12-05","asset":uploaded["asset"],"filename":"water.pdf","viewers":[viewer],"accessibility":{"mode":"manual","transcription":{"en":"Hydrant readings and inspection notes."}}}},
          {"kind":"record","target":record,"value":{"title":{"en":"Inspection record"},"widget":records,"date":"2026-12-04","occurred_time":"10:45","fields":{"result":"complete"}}}
        ],
    }), StatusCode::NO_CONTENT).await?;
    let (status, _, _) = call(
        &public,
        "GET",
        &format!("/documents/{doc}"),
        None,
        Body::empty(),
        "text/html",
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);
    json_call(
        &admin,
        "POST",
        &format!("{url}/submit"),
        &cookie,
        Value::Null,
        StatusCode::NO_CONTENT,
    )
    .await?;
    json_call(
        &admin,
        "POST",
        &format!("{url}/approve"),
        &cookie,
        Value::Null,
        StatusCode::NO_CONTENT,
    )
    .await?;
    let (status, _, html) = call(&public, "GET", "/", None, Body::empty(), "text/html").await?;
    assert_eq!(status, StatusCode::OK);
    let html = String::from_utf8(html.to_vec())?;
    for markup in [
        "<ol>",
        "<ul>",
        "<table>",
        "<th scope=\"col\">",
        "Town home",
        "December report",
        "Inspection record",
        "datetime=\"2026-12-04T10:45\"",
    ] {
        assert!(html.contains(markup), "{markup} missing from {html}");
    }
    assert!(!html.contains("<script>Removed"));
    let (_, _, html) = call(
        &public,
        "GET",
        "/search?q=hydrant",
        None,
        Body::empty(),
        "text/html",
    )
    .await?;
    assert!(String::from_utf8_lossy(&html).contains("December report"));
    let asset_id = uploaded["asset"].as_str().unwrap();
    // Simulate an upload from before the SHA3-512 metadata cache.
    store
        .lock()?
        .execute("DELETE FROM asset_fingerprints WHERE digest=?1", [asset_id])?;
    let (_, _, bytes) = call(
        &public,
        "GET",
        &format!("/documents/{doc}/original"),
        None,
        Body::empty(),
        "text/html",
    )
    .await?;
    assert_eq!(&bytes[..], &original);
    for format in ["csv", "xml", "json", "pdf"] {
        let (status, headers, bytes) = call(
            &public,
            "GET",
            &format!("/exports/{records}/{format}"),
            None,
            Body::empty(),
            "text/html",
        )
        .await?;
        assert_eq!(
            status,
            StatusCode::OK,
            "{format}: {}",
            String::from_utf8_lossy(&bytes)
        );
        assert_eq!(
            headers[header::CONTENT_DISPOSITION].to_str()?,
            format!("attachment; filename=\"services.{format}\"")
        );
        if format == "pdf" {
            let pdf = lopdf::Document::load_mem(&bytes)?;
            assert!(pdf.catalog()?.get(b"StructTreeRoot").is_ok());
            let text = pdf.extract_text(&[1])?;
            assert!(text.contains("complete") && text.contains("2026-12-04 10:45"));
        } else {
            assert!(String::from_utf8_lossy(&bytes).contains("complete"));
            assert!(String::from_utf8_lossy(&bytes).contains("10:45"));
        }
    }
    let (_, _, schema) = call(
        &public,
        "GET",
        "/exports/schema.json",
        None,
        Body::empty(),
        "text/html",
    )
    .await?;
    let schema: Value = serde_json::from_slice(&schema)?;
    assert_eq!(
        schema["properties"]["collections"]["properties"][records]["items"]["properties"]["fields"]
            ["properties"]["result"]["oneOf"],
        json!([{"type":"string"},{"type":"object","additionalProperties":{"type":"string"}}])
    );
    let (_, _, bytes) = call(
        &public,
        "GET",
        "/exports/site.json",
        None,
        Body::empty(),
        "text/html",
    )
    .await?;
    let export: Value = serde_json::from_slice(&bytes)?;
    assert!(export.get("format_version").is_none());
    assert!(schema["properties"].get("format_version").is_none());
    assert!(bytes.len() < original.len());
    let asset = &export["assets"][asset_id];
    let (_, expected_hash) = muni_audit_protocol::hash_reader(&mut original.as_slice())?;
    let fingerprint = hex::encode(expected_hash);
    let cached: Vec<u8> = store.read()?.query_row(
        "SELECT sha3_512 FROM asset_fingerprints WHERE digest=?1",
        [asset_id],
        |row| row.get(0),
    )?;
    assert_eq!(cached, expected_hash);
    assert_eq!(asset["sha3_512"], fingerprint);
    assert!(asset.get("data").is_none());
    let row = &export["collections"][&viewer][0];
    assert_eq!(row["sha3_512"], fingerprint);
    assert_eq!(row["original"], asset["url"]);
    let old_version = asset["url"].as_str().unwrap();
    assert_eq!(
        old_version,
        format!(
            "/trust/{}/document/{doc}/original",
            store.position()?.checkpoint
        )
    );
    let (status, historical, history_original) = call(
        &public,
        "GET",
        old_version,
        None,
        Body::empty(),
        "application/pdf",
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(&history_original[..], &original);

    use futures_util::StreamExt as _;
    let response = public
        .clone()
        .oneshot(Request::get("/exports/site.xml").body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(!response.headers().contains_key(header::CONTENT_LENGTH));
    let mut stream = response.into_body().into_data_stream();
    let first = stream.next().await.unwrap()?;
    assert!(first.starts_with(b"<?xml"));

    let original_url = format!("/documents/{doc}/original");
    let live = public
        .clone()
        .oneshot(Request::head(&original_url).body(Body::empty())?)
        .await?;
    assert_eq!(live.headers()[header::ETAG], historical[header::ETAG]);
    // Complete the publication with the prior export paused after its first chunk.
    store.change("admin", "approve", |_| {
        Ok((vec![Operation::delete("document", &doc)], ()))
    })?;
    for url in [&*original_url, old_version] {
        let response = public
            .clone()
            .oneshot(
                Request::get(url)
                    .header(header::IF_NONE_MATCH, &historical[header::ETAG])
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
    let mut xml = first.to_vec();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        assert!(chunk.len() <= 64 * 1024);
        xml.extend_from_slice(&chunk);
    }
    assert!(xml.len() < original.len());
    let xml_text = std::str::from_utf8(&xml)?;
    assert!(xml_text.contains("<muni><settings>"));
    assert!(xml_text.contains(&format!(
        "<asset id=\"{asset_id}\" sha3-512=\"{fingerprint}\" mime=\"application/pdf\"><url>{old_version}</url></asset>"
    )));
    assert!(xml.ends_with(b"</assets></muni>"));
    let (_, _, latest) = call(
        &public,
        "GET",
        "/exports/site.xml",
        None,
        Body::empty(),
        "application/xml",
    )
    .await?;
    assert!(!std::str::from_utf8(&latest)?.contains(uploaded["asset"].as_str().unwrap()));

    let (status, _, _) = call(
        &public,
        "GET",
        old_version,
        None,
        Body::empty(),
        "application/pdf",
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);
    Ok(())
}

#[tokio::test]
async fn public_history_compares_publications_without_exposing_drafts_or_withdrawals() -> Result<()>
{
    let directory = tempfile::tempdir()?;
    let store = open(directory.path(), "history", "primary")?;
    workflow::bootstrap(&store, "admin", Some("test-muni-passphrase"))?;
    let (public, _) = routers(app(store.clone())?);
    let page = workflow::settings(&store.read()?)?.home.unwrap();
    let record = model::id();
    let viewer = model::id();
    let section = model::id();
    let publish = |heading: &str, include_record: bool| -> Result<i64> {
        store.change("admin", "approve", |_| {
            Ok((vec![
                Operation::put("page", &page, json!({"slug":"home","title":{"en":"Town home"},"rows":[[
                    {"id":section,"type":"content","title":{"en":"Services"},"html":{"en":format!("<p>{heading}</p>")}},
                    {"id":viewer,"type":"records","title":{"en":"Records"}}
                ]]}))?,
                if include_record {
                    Operation::put("record", &record, json!({"widget":viewer,"title":{"en":"Withdrawn incident"},"date":"2026-12-04","occurred_time":"10:45"}))?
                } else {
                    Operation::delete("record", &record)
                },
            ], ()))
        })?;
        Ok(store.position()?.checkpoint)
    };
    let first = publish("Water service closes on Tuesday", true)?;
    let second = publish("Water service closes on Friday", false)?;
    let path = format!("/trust/{second}/page/{page}?lang=en");
    let (_, _, listing) = call(&public, "GET", "/trust", None, Body::empty(), "text/html").await?;
    assert!(std::str::from_utf8(&listing)?.contains(&path));
    let (status, _, comparison) =
        call(&public, "GET", &path, None, Body::empty(), "text/html").await?;
    assert_eq!(status, StatusCode::OK);
    let html = std::str::from_utf8(&comparison)?;
    assert!(
        html.contains("<del><span class=\"visually-hidden\">Removed text </span>Tuesday</del>")
    );
    assert!(html.contains("<ins><span class=\"visually-hidden\">Added text </span>Friday</ins>"));

    let (_, _, withdrawn) = call(
        &public,
        "GET",
        &format!("/trust/{first}/record/{record}"),
        None,
        Body::empty(),
        "text/html",
    )
    .await?;
    let withdrawn = std::str::from_utf8(&withdrawn)?;
    assert!(withdrawn.contains("no longer publicly available"));
    assert!(!withdrawn.contains("Withdrawn incident"));

    let draft = workflow::new_draft(&store, "admin", "Confidential draft".into())?;
    let (status, _, response) = call(
        &public,
        "GET",
        &format!("/trust/{}/page/{page}", store.position()?.checkpoint),
        None,
        Body::empty(),
        "text/html",
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(!std::str::from_utf8(&response)?.contains(&draft));
    Ok(())
}

#[tokio::test]
async fn separate_approval_and_private_requests() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = open(directory.path(), "primary", "primary")?;
    workflow::bootstrap(&store, "admin", Some("test-muni-passphrase"))?;
    let (public, admin) = routers(app(store.clone())?);
    let owner = login(&admin, "admin").await?;
    json_call(&admin, "POST", "/api/accounts", &owner, json!({
        "username":"reviewer","name":"Reviewer","password":"test-muni-passphrase","role":"approver",
    }), StatusCode::CREATED).await?;
    let reviewer = login(&admin, "reviewer").await?;
    let attachment_request = model::id();
    let attachment = b"Private support attachment";
    let mut request = serde_json::to_vec(&json!({
        "id":attachment_request, "kind":"admin_work", "title":"Private attachment request",
        "body":"", "body_html":"<p><strong>Private</strong> request</p><script>hiddenScript()</script>",
        "attachments":[{"filename":"support.txt","size":attachment.len()}],
    }))?;
    request.push(b'\n');
    request.extend_from_slice(attachment);
    let (status, _, bytes) = call(
        &admin,
        "POST",
        "/api/requests/with-attachments",
        Some(&owner),
        Body::from(request),
        "application/octet-stream",
    )
    .await?;
    assert_eq!(status, StatusCode::OK, "{}", std::str::from_utf8(&bytes)?);
    let response: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(
        response["request"]["body_html"],
        "<p><strong>Private</strong> request</p>"
    );
    let file_id = response["request"]["attachments"][0]["id"]
        .as_str()
        .unwrap();
    let admin_file = format!("/api/requests/{attachment_request}/attachments/{file_id}");
    let public_file = format!("/request-attachments/{attachment_request}/{file_id}");
    let (status, headers, body) = call(
        &admin,
        "GET",
        &admin_file,
        Some(&owner),
        Body::empty(),
        "text/html",
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CONTENT_TYPE], "application/octet-stream");
    assert_eq!(body.as_ref(), attachment);
    assert_eq!(
        call(
            &admin,
            "GET",
            &admin_file,
            Some(&reviewer),
            Body::empty(),
            "text/html"
        )
        .await?
        .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        call(
            &public,
            "GET",
            &public_file,
            None,
            Body::empty(),
            "text/html"
        )
        .await?
        .0,
        StatusCode::NOT_FOUND
    );
    let mut settings = {
        let conn = store.lock()?;
        workflow::settings(&conn)?
    };
    settings.independent_approval = true;
    store.change("test", "enable independent approvals", |_| {
        Ok((vec![Operation::put("settings", "site", settings)?], ()))
    })?;
    let draft = json_call(
        &admin,
        "POST",
        "/api/drafts",
        &owner,
        json!({"title":"Ready for review"}),
        StatusCode::OK,
    )
    .await?;
    let draft = draft["id"].as_str().unwrap();
    let url = format!("/api/drafts/{draft}");
    let meta = json_call(&admin, "GET", &url, &owner, Value::Null, StatusCode::OK).await?;
    json_call(&admin, "PUT", &url, &owner, json!({
        "expected":meta["draft"]["revision"],
        "edits":[{"kind":"page","target":model::id(),"value":{"title":{"en":"Updates"},"slug":"updates","rows":[]}}]
    }), StatusCode::NO_CONTENT).await?;
    json_call(
        &admin,
        "POST",
        &format!("{url}/submit"),
        &owner,
        Value::Null,
        StatusCode::NO_CONTENT,
    )
    .await?;
    json_call(
        &admin,
        "POST",
        &format!("{url}/approve"),
        &owner,
        Value::Null,
        StatusCode::BAD_REQUEST,
    )
    .await?;
    json_call(
        &admin,
        "POST",
        &format!("{url}/approve"),
        &reviewer,
        Value::Null,
        StatusCode::NO_CONTENT,
    )
    .await?;
    json_call(&admin, "POST", "/api/requests", &owner, json!({
        "id":model::id(),"kind":"admin_work","title":"Private work","body":"Draft a staffing update"
    }), StatusCode::OK).await?;
    let data = json_call(
        &admin,
        "GET",
        "/api/state",
        &reviewer,
        Value::Null,
        StatusCode::OK,
    )
    .await?;
    assert_eq!(data["requests"], json!([]));
    let (status, _, bytes) = call(
        &public,
        "GET",
        "/exports/site.json",
        None,
        Body::empty(),
        "application/json",
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert!(!String::from_utf8_lossy(&bytes).contains("Private work"));
    Ok(())
}

#[test]
fn snapshot_deltas_promotion_and_replacement_spare() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let a = open(directory.path(), "a", "primary")?;
    let b = open(directory.path(), "b", "spare")?;
    workflow::bootstrap(&a, "admin", Some("test-muni-passphrase"))?;
    let seed = directory.path().join("seed.sqlite3");
    a.make_snapshot(&seed)?;
    b.seed(&seed, 1)?;
    assert_eq!(a.position()?.checkpoint, b.position()?.checkpoint);
    assert!(
        b.change("somebody", "attempted write", |_| Ok((Vec::new(), ())))
            .is_err()
    );

    a.change("admin", "test update", |_| {
        Ok((
            vec![Operation::put(
                "request",
                "one",
                json!({"title":"before promotion"}),
            )?],
            (),
        ))
    })?;
    let event = a.next(b.position()?.checkpoint)?.unwrap();
    assert_eq!(b.receive(&event, 1)?, event.seq);
    assert_eq!(b.receive(&event, 1)?, event.seq);
    drop(a);

    assert_eq!(b.promote()?.term, 2);
    b.change("admin", "test update", |_| {
        Ok((
            vec![Operation::put(
                "request",
                "two",
                json!({"title":"after promotion"}),
            )?],
            (),
        ))
    })?;
    let c = open(directory.path(), "c", "spare")?;
    let replacement = directory.path().join("replacement.sqlite3");
    b.make_snapshot(&replacement)?;
    c.seed(&replacement, 2)?;
    assert!(c.receive(&event, 1).is_err());
    b.change("admin", "test update", |_| {
        Ok((
            vec![Operation::put(
                "request",
                "three",
                json!({"title":"post snapshot"}),
            )?],
            (),
        ))
    })?;
    let event = b.next(c.position()?.checkpoint)?.unwrap();
    c.receive(&event, 2)?;
    assert_eq!(b.position()?.checkpoint, c.position()?.checkpoint);
    assert_eq!(b.position()?.role, "primary");
    assert_eq!(c.position()?.role, "spare");
    let conn = c.lock()?;
    assert_eq!(store::list(&conn, "request")?.len(), 3);
    Ok(())
}

#[tokio::test]
async fn fuzzy_search_follows_page_and_document_owners() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = open(directory.path(), "search", "primary")?;
    let viewer_a = model::id();
    let viewer_b = model::id();
    let banner = model::id();
    let page = model::id();
    let document = model::id();
    let page_value = |slug: &str, banner_first: bool| {
        let mut rows = json!([
            [{"id": viewer_a, "title":{"en":"Water reports"}, "type":"documents"}],
            [{"id": banner, "title":{"en":"Household recycling"}, "type":"banner","text":{"en":"Bin collection every Tuesday"},"action":{"label":{"en":"Collection dates"},"target":"https://example.test/secret-path"}}],
            [{"id": viewer_b, "title":{"en":"Drinking water archive"}, "type":"documents"}]
        ]);
        if banner_first {
            rows.as_array_mut().unwrap().swap(0, 1);
        }
        json!({"slug":slug,"title":{"en":"Utilities"},"rows":rows})
    };
    let document_value = |viewer: &str| {
        json!({
            "title":{"en":"Drinking Water Report"},"date":"2026-12-01","asset":"fixture","filename":"report.pdf",
            "viewers":[viewer],"accessibility":{"mode":"manual","transcription":{"en":"Turbidity and contaminant measurements."}}
        })
    };
    store.change("clerk", "publish fixtures", |_| {
        Ok((
            vec![
                Operation::put("page", &page, page_value("utilities", false))?,
                Operation::put("document", &document, document_value(&viewer_a))?,
                Operation::put(
                    "request",
                    "private",
                    json!({"title":"Private personnel matters"}),
                )?,
            ],
            (),
        ))
    })?;
    let (public, _) = routers(app(store.clone())?);
    let (status, _, bytes) = call(
        &public,
        "GET",
        "/search?q=recylcing",
        None,
        Body::empty(),
        "text/html",
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let html = String::from_utf8_lossy(&bytes);
    assert!(html.contains("Household recycling"), "{html}");
    assert!(
        html.contains(&format!("/pages/utilities?lang=en#widget-{banner}")),
        "{html}"
    );

    let fingerprints = |store: &Store| -> Result<(String, String)> {
        let conn = store.read()?;
        let load = |id: &str| {
            conn.query_row(
                "SELECT fingerprint FROM search_entries WHERE id=?1",
                [id],
                |row| row.get::<_, String>(0),
            )
        };
        Ok((load(&banner)?, load(&document)?))
    };
    let before = fingerprints(&store)?;
    let index = crate::search::SearchIndex::default();
    assert_eq!(
        index
            .search(&store, Some("en"), "trubidity", Some(&viewer_a))?
            .len(),
        1
    );
    assert!(
        index
            .search(&store, Some("en"), "trubidity", Some(&viewer_b))?
            .is_empty()
    );
    assert!(
        index
            .search(&store, Some("en"), "personnel", None)?
            .is_empty()
    );
    assert!(
        index
            .search(&store, Some("en"), "secret-path", None)?
            .is_empty()
    );

    store.change("clerk", "rename, reorder and refile", |_| {
        Ok((
            vec![
                Operation::put("page", &page, page_value("public-works", true))?,
                Operation::put("document", &document, document_value(&viewer_b))?,
            ],
            (),
        ))
    })?;
    let hit = index.search(&store, None, "recylcing", None)?.remove(0);
    assert_eq!(hit.url, format!("/pages/public-works#widget-{banner}"));
    assert_eq!(
        fingerprints(&store)?,
        before,
        "location changes must preserve the embedding key"
    );
    assert!(
        index
            .search(&store, None, "trubidity", Some(&viewer_a))?
            .is_empty()
    );
    assert_eq!(
        index.search(&store, None, "trubidity", Some(&viewer_b))?[0].url,
        format!("/documents/{document}")
    );
    Ok(())
}

#[test]
#[ignore = "uses the checked BAAI BGE model installed by make search-model"]
fn bge_cpu_search_reuses_sqlite_vectors_after_restart() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let model_path = std::env::var_os("MUNI_SEARCH_MODEL")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| crate::embedding::DEFAULT_PATH.into());
    let index = crate::search::SearchIndex::with_model(&model_path)?;
    let store = open(directory.path(), "semantic", "primary")?;
    let building = model::id();
    let sewer = model::id();
    let page = model::id();
    let value = |slug: &str| {
        json!({"slug":slug,"title":{"en":"Town services"},"rows":[
            [{"id":building,"title":{"en":"Building permits"},"type":"content","html":{"en":"<p>Apply for permits for new construction and residential renovations.</p>"}}],
            [{"id":sewer,"title":{"en":"Wastewater collection"},"type":"content","html":{"en":"<p>The sewer utility handles backups, septic issues and wastewater treatment.</p>"}}]
        ]})
    };
    store.change("clerk", "publish services", |_| {
        Ok((
            vec![Operation::put("page", &page, value("town-services"))?],
            (),
        ))
    })?;
    while index.index_next(&store)? {}
    let count: i64 = store
        .read()?
        .query_row("SELECT count(*) FROM search_vectors", [], |row| row.get(0))?;
    assert_eq!(count, 3);
    let hits = index.search(&store, None, "Permission to erect a structure", None)?;
    assert_eq!(
        hits.first().map(|hit| hit.title.as_str()),
        Some("Building permits")
    );
    drop(index);
    drop(store);

    let restarted = open(directory.path(), "semantic", "primary")?;
    let index = crate::search::SearchIndex::with_model(&model_path)?;
    assert!(
        !index.index_next(&restarted)?,
        "The persisted vectors must be reused"
    );
    restarted.change("clerk", "change friendly address", |_| {
        Ok((
            vec![Operation::put("page", &page, value("service-center"))?],
            (),
        ))
    })?;
    assert!(
        !index.index_next(&restarted)?,
        "An address change must not queue inference"
    );
    let hit = index
        .search(&restarted, None, "Permission to erect a structure", None)?
        .remove(0);
    assert_eq!(hit.url, format!("/pages/service-center#widget-{building}"));
    Ok(())
}

#[tokio::test]
async fn agent_edits_stay_in_draft_and_keys_remain_server_side() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = open(directory.path(), "agent", "primary")?;
    workflow::bootstrap(&store, "admin", Some("test-muni-passphrase"))?;
    let app = app(store.clone())?;
    let (public, admin) = routers(app);
    let admin_cookie = login(&admin, "admin").await?;
    json_call(
        &admin,
        "PUT",
        "/api/ai/connections",
        &admin_cookie,
        json!({
            "provider":"codex", "model":"configured-model", "token":"example-secret-credential"
        }),
        StatusCode::NO_CONTENT,
    )
    .await?;
    let settings = json_call(
        &admin,
        "GET",
        "/api/ai/connections",
        &admin_cookie,
        Value::Null,
        StatusCode::OK,
    )
    .await?;
    assert_eq!(settings[0]["source"], "saved");
    assert_eq!(settings[0]["model"], "configured-model");
    assert!(!settings.to_string().contains("example-secret"));
    {
        let conn = store.read()?;
        let value = store::object(&conn, "ai_connection", "codex")?
            .unwrap()
            .value;
        assert!(!value.to_string().contains("example-secret"));
    }
    let draft = workflow::new_draft(&store, "admin", "Agent draft".into())?;
    let expected = workflow::draft(&store.read()?, &draft)?.revision;
    let step = crate::agent::Step {
        provider: crate::ai::Provider::Codex,
        draft: draft.clone(),
        instruction: "Create a utilities page".into(),
        expected,
        history: Vec::new(),
    };
    let page = model::id();
    let stage = |slug: &str| crate::agent::Tool::Stage {
        summary: "Staged a utilities page".into(),
        edits: vec![workflow::Proposed {
            kind: "page".into(),
            target: page.clone(),
            value: Some(json!({"slug":slug,"title":{"en":"Utilities"},"rows":[]})),
            observed_revision: None,
        }],
    };
    let receipt = crate::agent::execute(&store, "admin", &step, stage("utilities"))?;
    assert_eq!(receipt["status"], "staged");
    assert!(crate::agent::execute(&store, "admin", &step, stage("another")).is_err());
    let (status, _, _) = call(
        &public,
        "GET",
        "/pages/utilities",
        None,
        Body::empty(),
        "text/html",
    )
    .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);
    workflow::action(&store, "admin", &draft, "submit")?;
    workflow::action(&store, "admin", &draft, "approve")?;
    let (status, _, _) = call(
        &public,
        "GET",
        "/pages/utilities",
        None,
        Body::empty(),
        "text/html",
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    Ok(())
}

#[tokio::test]
async fn ordinance_merge_updates_search_crawler_files_and_public_history() -> Result<()> {
    use workflow::Proposed;

    let directory = tempfile::tempdir()?;
    let store = open(directory.path(), "ordinances", "primary")?;
    workflow::bootstrap(&store, "admin", Some("test-muni-passphrase"))?;
    store.configure_public_files("https://example.test")?;
    let (public, admin) = routers(app(store.clone())?);
    let cookie = login(&admin, "admin").await?;
    json_call(
        &admin,
        "PUT",
        "/api/accounts/admin",
        &cookie,
        json!({"name":"Private directory name","role":"owner","public_attribution":"Town Clerk"}),
        StatusCode::NO_CONTENT,
    )
    .await?;

    let page = model::id();
    let widget = model::id();
    let other_widget = model::id();
    let root = model::id();
    let second = model::id();
    let line = model::id();
    let sibling = model::id();
    let subline = model::id();
    let ordinance = |id: &str, parent: Option<&String>, position: i64, title: &str, body: &str| {
        Proposed {
            kind: "ordinance_item".into(),
            target: id.into(),
            observed_revision: None,
            value: Some(
                json!({"widget":widget,"parent":parent,"position":position,"title":{"en":title},"html":{"en":body}}),
            ),
        }
    };
    let draft = workflow::new_draft(&store, "admin", "Internal project label".into())?;
    let revision = workflow::draft(&store.read()?, &draft)?.revision;
    workflow::save(
        &store,
        "admin",
        &draft,
        vec![
            Proposed {
                kind: "page".into(),
                target: page.clone(),
                observed_revision: None,
                value: Some(
                    json!({"slug":"municipal-code","title":{"en":"Municipal Code"},"rows":[
                        [{"id":widget,"title":{"en":"General ordinances"},"type":"ordinances"}],
                        [{"id":other_widget,"title":{"en":"Water ordinances"},"type":"ordinances"}],
                    ]}),
                ),
            },
            ordinance(&root, None, 1, "Public grounds", ""),
            ordinance(&second, None, 2, "Waterways", ""),
            ordinance(
                &line,
                Some(&root),
                1,
                "",
                r#"<p style="color:orange"><font color="red">Arboretum</font> permits require <strong>approval</strong>.</p><img src="https://example.test/vision.png"><script>secret()</script>"#,
            ),
            ordinance(
                &sibling,
                Some(&root),
                2,
                "Parks",
                "<p>Footbridges are closed after dusk.</p>",
            ),
            ordinance(
                &subline,
                Some(&line),
                1,
                "Exceptions",
                "<p>Maintenance crews are exempt.</p>",
            ),
        ],
        revision,
    )?;

    let get = |path: String| {
        let router = public.clone();
        async move {
            let (status, _, body) =
                call(&router, "GET", &path, None, Body::empty(), "text/plain").await?;
            anyhow::Ok((status, String::from_utf8(body.to_vec())?))
        }
    };
    workflow::action(&store, "admin", &draft, "submit")?;
    assert_eq!(
        get(format!("/ordinances/{line}")).await?.0,
        StatusCode::NOT_FOUND
    );
    assert!(!get("/llmsfull.txt".into()).await?.1.contains("Arboretum"));
    assert!(
        !get("/sitemap.xml".into())
            .await?
            .1
            .contains("municipal-code")
    );
    let before = get("/trust".into()).await?.1;
    assert!(!before.contains("Town Clerk"));

    workflow::action(&store, "admin", &draft, "approve")?;
    let (status, page_html) = get(format!("/ordinances/{line}")).await?;
    assert_eq!(status, StatusCode::OK);
    assert!(page_html.contains("Section 1.1"));
    assert!(page_html.contains("Section 1.1.1. Exceptions"));
    assert!(page_html.contains("<strong>approval</strong>"));
    assert!(page_html.contains(&format!("/ordinances/{root}?lang=en")));
    assert!(
        !page_html.contains("color:orange")
            && !page_html.contains("vision.png")
            && !page_html.contains("secret()")
    );

    let widget_page = get(format!("/widgets/{widget}")).await?.1;
    assert!(widget_page.contains(&format!("/ordinances/collections/{widget}/inline?lang=en")));
    assert!(page_html.contains(&format!("/ordinances/{line}/inline?lang=en")));

    let (_, collection) = get(format!("/ordinances/collections/{widget}/inline")).await?;
    assert!(collection.contains("Waterways"));
    assert!(collection.contains("Footbridges are closed after dusk."));
    assert!(collection.contains(&format!(
        "<h4 id=\"section-{subline}\">Section 1.1.1. Exceptions</h4>"
    )));
    let (_, section) = get(format!("/ordinances/{root}/inline")).await?;
    assert!(section.contains("Maintenance crews are exempt."));
    assert!(section.contains("Footbridges are closed after dusk."));
    assert!(!section.contains("Waterways"));
    let (_, subsection) = get(format!("/ordinances/{line}/inline")).await?;
    assert!(subsection.contains(&format!(
        "<h2 id=\"section-{subline}\">Section 1.1.1. Exceptions</h2>"
    )));
    assert!(subsection.contains("Maintenance crews are exempt."));
    assert!(!subsection.contains("Footbridges are closed after dusk."));

    let result = get("/search?q=arboretm".into()).await?.1;
    assert!(result.contains(&format!("/ordinances/{line}?lang=en")));
    assert!(!result.contains(&format!("/ordinances/{sibling}?lang=en")));
    assert!(
        !get(format!("/search?q=arboretm&scope={other_widget}"))
            .await?
            .1
            .contains(&line)
    );
    assert!(
        get(format!("/search?q=footbridges&scope={widget}"))
            .await?
            .1
            .contains(&sibling)
    );

    let sitemap = get("/sitemap.xml".into()).await?.1;
    assert!(sitemap.contains("<?xml-stylesheet type=\"text/css\" href=\"assets/site.css\"?>"));
    assert!(sitemap.contains(&format!("https://example.test/ordinances/{line}")));
    assert!(sitemap.contains("https://example.test/pages/municipal-code"));
    assert!(
        get("/llms.txt".into())
            .await?
            .1
            .contains("[Municipal Code]")
    );
    let full = get("/llmsfull.txt".into()).await?.1;
    assert!(full.contains("Arboretum permits require approval."));
    assert_eq!(get("/llms-full.txt".into()).await?.1, full);
    let trust = get("/trust".into()).await?.1;
    assert!(trust.contains("Prepared by Town Clerk"));
    assert!(trust.contains("Approved by Town Clerk (same account)"));
    assert!(trust.contains("Published ordinance item"));
    assert!(trust.contains("/exports/site.json") && trust.contains("/exports/site.xml"));
    assert!(
        !trust.contains("Internal project label")
            && !trust.contains("Private directory name")
            && !trust.contains("Arboretum")
    );

    let data: Value = serde_json::from_str(&get(format!("/exports/{widget}/json")).await?.1)?;
    assert_eq!(data.as_array().unwrap().len(), 5);
    assert_eq!(data[1]["id"], line);
    assert_eq!(data[2]["parent"], line);
    assert_eq!(data[2]["section"], "1.1.1");
    let whole: Value = serde_json::from_str(&get("/exports/site.json".into()).await?.1)?;
    assert_eq!(whole["collections"][&widget], data);

    let fingerprint = || -> Result<String> {
        Ok(store.read()?.query_row(
            "SELECT fingerprint FROM search_entries WHERE kind='ordinance_item' AND id=?1 AND language='en'",
            [&line], |row| row.get(0),
        )?)
    };
    let original_fingerprint = fingerprint()?;
    let move_draft = workflow::new_draft(&store, "admin", "Outline maintenance".into())?;
    let revision = workflow::draft(&store.read()?, &move_draft)?.revision;
    let conn = store.read()?;
    let mut item = store::object(&conn, "ordinance_item", &line)?
        .unwrap()
        .value;
    item["parent"] = json!(second);
    let change = Proposed {
        kind: "ordinance_item".into(),
        target: line.clone(),
        value: Some(item.clone()),
        observed_revision: None,
    };
    workflow::save(&store, "admin", &move_draft, vec![change], revision)?;
    workflow::action(&store, "admin", &move_draft, "submit")?;
    workflow::action(&store, "admin", &move_draft, "approve")?;
    assert!(
        get("/search?q=arboretm".into())
            .await?
            .1
            .contains("Section 2.1")
    );
    assert_eq!(fingerprint()?, original_fingerprint);

    // A bad hierarchy must leave the current public state and generated files untouched.
    let before = get("/llmsfull.txt".into()).await?.1;
    let bad_draft = workflow::new_draft(&store, "admin", "Unpublished cyclic edit".into())?;
    item["parent"] = json!(subline);
    let change = Proposed {
        kind: "ordinance_item".into(),
        target: line.clone(),
        value: Some(item),
        observed_revision: None,
    };
    let revision = workflow::draft(&store.read()?, &bad_draft)?.revision;
    workflow::save(&store, "admin", &bad_draft, vec![change], revision)?;
    workflow::action(&store, "admin", &bad_draft, "submit")?;
    assert!(workflow::action(&store, "admin", &bad_draft, "approve").is_err());
    assert_eq!(get("/llmsfull.txt".into()).await?.1, before);
    let public_item = store::object(&store.read()?, "ordinance_item", &line)?.unwrap();
    assert_eq!(public_item.value["parent"], second);
    Ok(())
}

#[tokio::test]
async fn widget_placements_share_content_and_keep_links_on_the_selected_page() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = open(directory.path(), "widget-placements", "primary")?;
    workflow::bootstrap(&store, "admin", Some("test-muni-passphrase"))?;
    let home = workflow::settings(&store.read()?)?.home.unwrap();
    let meetings = model::id();
    let resources = model::id();
    let calendar = model::id();
    let placement = model::id();
    let event = model::id();
    let calendar_widget =
        json!({"id":calendar,"type":"calendar","title":{"en":"Housing Commission"},"fields":[]});
    let mut calendar_copy = calendar_widget.clone();
    calendar_copy["placement"] = json!(placement);
    let page_link = |placement: &str| {
        json!({
            "slug":"resources", "title":{"en":"Resources"}, "rows":[
                [{"id":model::id(),"type":"content","title":{"en":"Housing information"},"html":{"en":
                    format!(r#"<p><a href="/go/placement/{placement}" data-target="placement:{placement}">Meeting schedule</a></p>"#)}}],
                [{"id":model::id(),"type":"menu","title":{},"links":[{"label":{"en":"Commission meetings"},"target":format!("placement:{placement}")}]}]
            ]
        })
    };
    let page = |target: &str, value: Value| workflow::Proposed {
        kind: "page".into(),
        target: target.into(),
        value: Some(value),
        observed_revision: None,
    };
    let draft = workflow::new_draft(&store, "admin", "Publish two placements".into())?;
    let revision = workflow::draft(&store.read()?, &draft)?.revision;
    workflow::save(
        &store,
        "admin",
        &draft,
        vec![
            page(
                &home,
                json!({"slug":"home","title":{"en":"Home"},"rows":[[calendar_widget]]}),
            ),
            page(
                &meetings,
                json!({"slug":"meetings","title":{"en":"Meetings"},"rows":[[calendar_copy]]}),
            ),
            page(&resources, page_link(&placement)),
            workflow::Proposed {
                kind: "record".into(),
                target: event.clone(),
                observed_revision: None,
                value: Some(
                    json!({"widget":calendar,"title":{"en":"December hearing"},"date":"2026-12-14","fields":{}}),
                ),
            },
        ],
        revision,
    )?;
    workflow::action(&store, "admin", &draft, "submit")?;
    workflow::action(&store, "admin", &draft, "approve")?;
    let (public, _) = routers(app(store.clone())?);
    let get = async |uri: &str| call(&public, "GET", uri, None, Body::empty(), "text/html").await;
    let (status, _, content) = get("/pages/resources").await?;
    assert_eq!(status, StatusCode::OK);
    let href = format!(r#"href="/pages/meetings?lang=en#widget-{placement}""#);
    assert_eq!(std::str::from_utf8(&content)?.matches(&href).count(), 2);
    let (status, headers, _) = get(&format!("/go/placement/{placement}")).await?;
    assert_eq!(status, StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(
        headers[header::LOCATION],
        format!("/pages/meetings?lang=en#widget-{placement}")
    );
    let home_html = get("/").await?.2;
    let meetings_html = get("/pages/meetings").await?.2;
    assert!(std::str::from_utf8(&home_html)?.contains(&format!(r#"id="widget-{calendar}""#)));
    assert!(std::str::from_utf8(&meetings_html)?.contains(&format!(r#"id="widget-{placement}""#)));
    let ics = get("/calendar.ics").await?.2;
    assert_eq!(
        std::str::from_utf8(&ics)?.matches("BEGIN:VEVENT").count(),
        1
    );
    let site_json = get("/exports/site.json").await?.2;
    assert_eq!(
        std::str::from_utf8(&site_json)?
            .matches(&format!(r#""{calendar}":["#))
            .count(),
        1
    );

    let load_page = |id: &str| -> Result<Value> {
        Ok(store::object(&store.read()?, "page", id)?.unwrap().value)
    };
    let draft = workflow::new_draft(&store, "admin", "Edit shared widget".into())?;
    let revision = workflow::draft(&store.read()?, &draft)?.revision;
    let mut home_page = load_page(&home)?;
    home_page["rows"][0][0]["title"]["en"] = json!("Housing and Homelessness Commission");
    workflow::save(
        &store,
        "admin",
        &draft,
        vec![page(&home, home_page)],
        revision,
    )?;
    let synchronized = store::edits(&store.read()?, &draft)?;
    assert_eq!(synchronized.len(), 2);
    let copy = synchronized
        .iter()
        .find(|edit| edit.target == meetings)
        .unwrap()
        .value
        .as_ref()
        .unwrap();
    assert_eq!(copy["rows"][0][0]["placement"], placement);
    assert_eq!(
        copy["rows"][0][0]["title"]["en"],
        "Housing and Homelessness Commission"
    );
    workflow::action(&store, "admin", &draft, "submit")?;
    workflow::action(&store, "admin", &draft, "approve")?;

    let draft = workflow::new_draft(&store, "admin", "Remove a placement".into())?;
    let revision = workflow::draft(&store.read()?, &draft)?.revision;
    let mut removed = load_page(&meetings)?;
    removed["rows"] = json!([]);
    workflow::save(
        &store,
        "admin",
        &draft,
        vec![page(&meetings, removed)],
        revision,
    )?;
    workflow::action(&store, "admin", &draft, "submit")?;
    let failure = workflow::action(&store, "admin", &draft, "approve").unwrap_err();
    assert!(format!("{failure:#}").contains("Repair the widget link in page resources"));
    workflow::action(&store, "admin", &draft, "reopen")?;
    let revision = workflow::draft(&store.read()?, &draft)?.revision;
    workflow::save(
        &store,
        "admin",
        &draft,
        vec![page(&resources, page_link(&calendar))],
        revision,
    )?;
    workflow::action(&store, "admin", &draft, "submit")?;
    workflow::action(&store, "admin", &draft, "approve")?;
    assert_eq!(
        get(&format!("/go/placement/{placement}")).await?.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get(&format!("/widgets/{calendar}")).await?.0,
        StatusCode::OK
    );
    let resources = get("/pages/resources").await?.2;
    assert_eq!(
        std::str::from_utf8(&resources)?
            .matches(&format!(r#"href="/?lang=en#widget-{calendar}""#))
            .count(),
        2
    );
    Ok(())
}

#[tokio::test]
async fn service_guides_publish_localized_steps_and_protect_action_destinations() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = open(directory.path(), "service-guide", "primary")?;
    workflow::bootstrap(&store, "admin", Some("test-muni-passphrase"))?;
    let mut settings = workflow::settings(&store.read()?)?;
    settings.languages.push("es".into());
    let home = settings.home.clone().unwrap();
    let services = model::id();
    let guide = model::id();
    let guide_placement = model::id();
    let form = model::id();
    let form_placement = model::id();
    let guide_value = json!({
        "id": guide, "type": "service_guide",
        "title": {"en":"Get a dog license","es":"Obtener una licencia para perros"},
        "summary": {"en":"Register your dog with the town."},
        "office": {"en":"Town Clerk","es":"Secretaría municipal"},
        "fees": {"en":"Fee waivers are available."},
        "requirements": [{"en":"Rabies vaccination certificate","es":"Certificado antirrábico"}],
        "steps": [
            {"title":{"en":"Gather your paperwork","es":"Reúna sus documentos"}},
            {"title":{"en":"Submit the application","es":"Envíe la solicitud"},
             "description":{"en":"Include proof of vaccination. <Check the date>."}}
        ],
        "actions": [
            {"label":{"en":"Apply online","es":"Solicitar en línea"},"target":format!("placement:{form_placement}")},
            {"label":{"en":"Email the clerk"},"target":"mailto:clerk@example.test"}
        ]
    });
    let mut guide_copy = guide_value.clone();
    guide_copy["placement"] = json!(guide_placement);
    let form_value = json!({"id":form,"type":"form","title":{"en":"Application"},"fields":[]});
    let mut form_copy = form_value.clone();
    form_copy["placement"] = json!(form_placement);
    let mut services_value = json!({
        "title":{"en":"Town services"},"slug":"services","rows":[[guide_copy],[form_copy]]
    });
    let page = |target: &str, value: Value| workflow::Proposed {
        kind: "page".into(),
        target: target.into(),
        value: Some(value),
        observed_revision: None,
    };
    let draft = workflow::new_draft(&store, "admin", "Publish dog licensing guide".into())?;
    let revision = workflow::draft(&store.read()?, &draft)?.revision;
    workflow::save(
        &store,
        "admin",
        &draft,
        vec![
            workflow::Proposed {
                kind: "settings".into(),
                target: "site".into(),
                value: Some(serde_json::to_value(settings)?),
                observed_revision: None,
            },
            page(
                &home,
                json!({"title":{"en":"Home"},"slug":"home","rows":[
                    [{"id":model::id(),"type":"menu","title":{"en":"Find Town Service"},"links":[
                        {"label":{"en":"Dog licensing"},"target":format!("placement:{guide_placement}")}
                    ]}],
                    [guide_value], [form_value]
                ]}),
            ),
            page(&services, services_value.clone()),
        ],
        revision,
    )?;
    workflow::action(&store, "admin", &draft, "submit")?;
    workflow::action(&store, "admin", &draft, "approve")?;
    let (public, _) = routers(app(store.clone())?);
    let get = async |uri: &str| {
        let (status, _, bytes) =
            call(&public, "GET", uri, None, Body::empty(), "text/html").await?;
        assert_eq!(status, StatusCode::OK, "{uri}");
        Ok::<_, anyhow::Error>(std::str::from_utf8(&bytes)?.to_owned())
    };
    let home_html = get("/").await?;
    assert!(home_html.contains(&format!("/pages/services?lang=en#widget-{guide_placement}")));
    let spanish = get("/pages/services?lang=es").await?;
    assert!(spanish.contains("<h3>Qué necesita</h3><ul><li>Certificado antirrábico</li>"));
    assert!(spanish.contains("<h3>Pasos</h3><ol"));
    assert!(
        spanish.find("Reúna sus documentos").unwrap() < spanish.find("Envíe la solicitud").unwrap()
    );
    assert!(spanish.contains(
        r#"<div lang="en" dir="auto"><p>Include proof of vaccination. &lt;Check the date&gt;."#
    ));
    assert!(spanish.contains(&format!("/pages/services?lang=es#widget-{form_placement}")));
    assert!(spanish.contains("mailto:clerk@example.test"));
    assert!(
        get(&format!("/widgets/{guide}"))
            .await?
            .contains("<h2>Steps</h2>")
    );
    assert!(
        get("/search?q=antirrabico&lang=es")
            .await?
            .contains("Obtener una licencia para perros")
    );
    let export = serde_json::from_str::<Value>(&get("/exports/site.json").await?)?;
    assert!(export["pages"].as_array().unwrap().iter().any(|page| {
        page["rows"][0][0]["placement"] == guide_placement
            && page["rows"][0][0]["requirements"][0]["es"] == "Certificado antirrábico"
    }));
    assert!(
        get("/exports/site.xml")
            .await?
            .contains("Certificado antirrábico")
    );

    let draft = workflow::new_draft(&store, "admin", "Remove application placement".into())?;
    let revision = workflow::draft(&store.read()?, &draft)?.revision;
    services_value["rows"].as_array_mut().unwrap().pop();
    workflow::save(
        &store,
        "admin",
        &draft,
        vec![page(&services, services_value)],
        revision,
    )?;
    workflow::action(&store, "admin", &draft, "submit")?;
    let failure = workflow::action(&store, "admin", &draft, "approve").unwrap_err();
    assert!(format!("{failure:#}").contains("Repair the widget link in page"));
    assert!(
        get("/pages/services")
            .await?
            .contains(&format!("#widget-{form_placement}"))
    );
    Ok(())
}

#[tokio::test]
async fn full_editorial_provenance_is_witnessed_and_stops_when_disabled() -> Result<()> {
    use muni_audit_protocol::{Action, Event};
    use muni_witness::{Log, import, payload};

    let directory = tempfile::tempdir()?;
    let mut store = open(directory.path(), "editorial", "primary")?;
    let signer = crate::audit::provider().generate(&directory.path().join("editorial.pem"))?;
    let identity = store.init_audit(&signer, uuid::Uuid::new_v4())?;
    store.configure_audit_signer(Some(signer))?;
    workflow::bootstrap(&store, "admin", Some("test-muni-passphrase"))?;
    let (public, admin) = routers(app(store.clone())?);
    let cookie = login(&admin, "admin").await?;
    let head = || Ok::<_, anyhow::Error>(crate::audit::head(&store.read()?)?.unwrap().0);
    let initial = head()?;
    let payloads = || {
        store
            .read()?
            .query_row("SELECT COUNT(*) FROM audit_payloads", [], |row| {
                row.get::<_, u64>(0)
            })
            .map_err(Into::<anyhow::Error>::into)
    };
    let original_payloads = payloads()?;
    let enabled = json_call(
        &admin,
        "PUT",
        "/api/provenance",
        &cookie,
        json!({"enabled":true,"expected":uuid::Uuid::nil()}),
        StatusCode::OK,
    )
    .await?;
    let enabled_seq = head()?;
    assert_eq!(enabled_seq, initial + 1);
    let id = uuid::Uuid::new_v4();
    let path = format!("/api/provenance/batches/{id}");
    let input = json!({"epoch":enabled["epoch"],"events":[
        {"type":"key","key":"A"},
        {"type":"input_intent","input":"insertText","text":"A"},
        {"type":"key","key":"Backspace"},
        {"type":"input_intent","input":"deleteContentBackward"},
        {"type":"input_intent","input":"insertFromPaste","text":"🌳 café ".repeat(1800)}
    ]});
    let send = async |path: &str, value: Value, code| {
        json_call(&admin, "POST", path, &cookie, value, code).await
    };
    send(&path, input.clone(), StatusCode::NO_CONTENT).await?;
    let batch_end = head()?;
    assert!(batch_end > enabled_seq + 1);
    send(&path, input.clone(), StatusCode::NO_CONTENT).await?;
    assert_eq!(head()?, batch_end);
    let draft = workflow::new_draft(
        &store,
        "admin",
        "Private name for the working change set".into(),
    )?;
    let revision = workflow::draft(&store.read()?, &draft)?.revision;
    let page = workflow::settings(&store.read()?)?.home.unwrap();
    workflow::save(
        &store,
        "admin",
        &draft,
        vec![workflow::Proposed {
            kind: "page".into(),
            target: page,
            observed_revision: None,
            value: Some(
                json!({"slug":"home","title":{"en":"A witnessed staged revision"},"rows":[]}),
            ),
        }],
        revision,
    )?;
    let staged = head()?;
    assert_eq!(staged, batch_end + 1);
    let disabled = json_call(
        &admin,
        "PUT",
        "/api/provenance",
        &cookie,
        json!({"enabled":false,"expected":enabled["epoch"]}),
        StatusCode::OK,
    )
    .await?;
    let disabled_seq = head()?;
    assert_eq!(disabled_seq, staged + 1);
    assert_ne!(disabled["epoch"], enabled["epoch"]);
    assert_eq!(payloads()?, original_payloads);
    let after = format!("/api/provenance/batches/{}", uuid::Uuid::new_v4());
    send(&after, input.clone(), StatusCode::CONFLICT).await?;
    assert_eq!(head()?, disabled_seq);

    let (status, _, archive) = call(
        &public,
        "GET",
        "/audit/export",
        None,
        Body::empty(),
        "application/octet-stream",
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let mut witness = Log::open_write(&directory.path().join("witness.sqlite3"), identity)?;
    import(&mut witness, archive.as_ref()).await?;
    assert_eq!(witness.verify()?.unwrap().0, disabled_seq);
    let record = |sequence| -> Result<Action> {
        let (canonical, _) = witness
            .event(sequence)?
            .context("Missing witnessed event")?;
        Ok(Event::parse(&canonical)?.action)
    };
    assert!(matches!(
        record(enabled_seq)?,
        Action::EditorialMode { enabled: true, .. }
    ));
    assert!(matches!(
        record(disabled_seq)?,
        Action::EditorialMode { enabled: false, .. }
    ));
    let mut decoded = Vec::new();
    for (part, sequence) in (enabled_seq + 1..=batch_end).enumerate() {
        let Action::EditorialBatch {
            batch,
            part: index,
            last,
            data,
        } = record(sequence)?
        else {
            anyhow::bail!("Expected editorial batch data");
        };
        assert_eq!(batch, id);
        assert_eq!(index, part as u64);
        assert_eq!(last, sequence == batch_end);
        decoded.extend(data);
    }
    assert_eq!(serde_json::from_slice::<Value>(&decoded)?, input);
    let Action::EditorialBatch { data, .. } = record(staged)? else {
        anyhow::bail!("Expected a staged edit");
    };
    let witnessed = std::str::from_utf8(&data)?;
    assert!(witnessed.contains("A witnessed staged revision"));
    assert!(!witnessed.contains("Private name for the working change set"));
    let payload_dir = directory.path().join("public-payloads");
    payload::collect(&witness, &payload_dir, async |path: String| {
        let sequence = path.split('/').nth(3).unwrap().parse::<u64>()?;
        assert!(
            sequence <= initial,
            "Editorial checkpoints have no site snapshot"
        );
        let (status, _, body) = call(
            &public,
            "GET",
            &path,
            None,
            Body::empty(),
            "application/json",
        )
        .await?;
        Ok(payload::Response {
            status: status.as_u16(),
            body: Box::pin(futures_util::stream::once(async { Ok(body) })),
        })
    })
    .await?;
    let recovered = directory.path().join("public-site.json");
    assert_eq!(
        payload::recover(&witness, &payload_dir, disabled_seq, &recovered)?,
        initial
    );
    Ok(())
}

#[tokio::test]
async fn signed_merge_two_witnesses_and_rollback_evidence() -> Result<()> {
    use std::io::Write;

    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use hyper_util::{rt::TokioIo, service::TowerToHyperService};
    use muni_audit_protocol::{MANIFEST_CONTEXT, Manifest, OpenSsl};
    use muni_witness::{Log, collect, payload};

    async fn sync(store: &Store, log: &mut Log) -> Result<()> {
        let (server_io, client_io) = tokio::io::duplex(32 * 1024);
        let (router, _) = routers(app(store.clone())?);
        let task = tokio::spawn(async move {
            hyper::server::conn::http1::Builder::new()
                .serve_connection(TokioIo::new(server_io), TowerToHyperService::new(router))
                .with_upgrades()
                .await
        });
        let (mut client, _) =
            tokio_tungstenite::client_async("ws://example.test/audit/stream", client_io).await?;
        let result = collect(log, &mut client, true).await;
        drop(client);
        task.await??;
        result
    }

    let directory = tempfile::tempdir()?;
    let mut store = open(directory.path(), "signed", "primary")?;
    let provider =
        OpenSsl::new(std::env::var_os("MUNI_OPENSSL").unwrap_or_else(|| "openssl".into()));
    let path = directory.path().join("private.pem");
    let signer = provider.generate(&path)?;
    let identity = store.init_audit(&signer, uuid::Uuid::new_v4())?;
    store.configure_audit_signer(Some(signer.clone()))?;
    workflow::bootstrap(&store, "admin", Some("test-muni-passphrase"))?;
    store.configure_public_files("https://example.test")?;
    let (public, admin) = routers(app(store.clone())?);
    let cookie = login(&admin, "admin").await?;
    let state = json_call(
        &admin,
        "GET",
        "/api/state",
        &cookie,
        Value::Null,
        StatusCode::OK,
    )
    .await?;
    let page = state["pages"][0]["id"].as_str().unwrap();
    let viewer = model::id();
    let doc = model::id();
    let mut original = b"%PDF-1.7\nExample document bytes\n".to_vec();
    original.extend(std::iter::repeat_n(b'a', 256 * 1024));
    let mut file = tempfile::tempfile()?;
    file.write_all(&original)?;
    let digest = store.add_asset("admin", &mut file, None, "application/pdf")?;
    let draft = workflow::new_draft(&store, "admin", "Confidential draft label".into())?;
    let revision = workflow::draft(&store.read()?, &draft)?.revision;
    let proposal = |kind: &str, target: &str, value: Value| workflow::Proposed {
        kind: kind.into(),
        target: target.into(),
        value: Some(value),
        observed_revision: None,
    };
    let before = crate::audit::head(&store.read()?)?;
    let snapshot = directory.path().join("pre-merge.sqlite3");
    store.make_snapshot(&snapshot)?;
    workflow::save(
        &store,
        "admin",
        &draft,
        vec![
            proposal(
                "page",
                page,
                json!({"slug":"home","title":{"en":"Home"},"rows":[[
                    {"id": viewer, "title":{"en":"Public documents"}, "type":"documents"}
                ]]}),
            ),
            proposal(
                "document",
                &doc,
                json!({
                    "title":{"en":"Example document"},"date":"2026-12-05","asset":digest,"filename":"example.pdf",
                    "viewers":[viewer], "accessibility":{"mode":"checked"}
                }),
            ),
        ],
        revision,
    )?;
    workflow::action(&store, "admin", &draft, "submit")?;
    assert_eq!(crate::audit::head(&store.read()?)?, before);
    let no_key = Store::open(store.path.clone(), "primary")?;
    assert!(workflow::action(&no_key, "admin", &draft, "approve").is_err());
    assert_eq!(crate::audit::head(&store.read()?)?, before);
    assert!(store::object(&store.read()?, "document", &doc)?.is_none());
    workflow::action(&store, "admin", &draft, "approve")?;
    let head = crate::audit::head(&store.read()?)?.unwrap();
    assert_eq!(head.0, before.unwrap().0 + 2);
    let mut first = Log::open_write(
        &directory.path().join("witness-one.sqlite3"),
        identity.clone(),
    )?;
    let mut second = Log::open_write(
        &directory.path().join("witness-two.sqlite3"),
        identity.clone(),
    )?;
    sync(&store, &mut first).await?;
    sync(&store, &mut second).await?;
    assert_eq!(first.verify()?, Some(head));
    assert_eq!(second.verify()?, Some(head));

    let get = |path: String| {
        let router = public.clone();
        async move {
            call(
                &router,
                "GET",
                &path,
                None,
                Body::empty(),
                "application/json",
            )
            .await
        }
    };
    let (status, _, proof) = get(format!("/documents/{doc}/verification")).await?;
    assert_eq!(status, StatusCode::OK);
    let proof: Value = serde_json::from_slice(&proof)?;
    let artifact =
        |pointer: &str| URL_SAFE_NO_PAD.decode(proof.pointer(pointer).unwrap().as_str().unwrap());
    let manifest = artifact("/manifest/canonical")?;
    let signature = artifact("/manifest/signature")?;
    provider.verify(signer.public_key(), MANIFEST_CONTEXT, &manifest, &signature)?;
    let manifest = Manifest::parse(&manifest)?;
    let commitment = artifact("/event/canonical")?;
    assert_eq!(first.event(manifest.sequence)?.unwrap().0, commitment);
    manifest.verify_document(&mut original.as_slice(), &commitment)?;
    assert!(
        manifest
            .verify_document(&mut b"tampered".as_slice(), &commitment)
            .is_err()
    );
    let (status, _, detached) = get(format!("/documents/{doc}/verification/manifest.sig")).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(detached.as_ref(), signature);
    assert!(!String::from_utf8_lossy(&commitment).contains("Confidential"));
    let (_, _, exported) = get("/exports/site.json".into()).await?;
    let exported: Value = serde_json::from_slice(&exported)?;
    assert_eq!(
        exported["collections"][&viewer][0]["verification"]["sha3_512"],
        proof["sha3_512"]
    );
    let (status, _, archive) = get("/audit/export".into()).await?;
    assert_eq!(status, StatusCode::OK);
    assert!(
        !archive
            .windows(original.len())
            .any(|window| window == original)
    );
    assert!(archive.len() < original.len());
    if let Some(path) = std::env::var_os("MUNI_DEMO_OUTPUT") {
        let path = std::path::PathBuf::from(path);
        let identity_json = serde_json::to_vec(&json!({
            "municipality":identity.municipality,"chain":identity.chain,
            "key_id":hex::encode(identity.key),
        }))?;
        for (name, content) in [
            ("original.pdf", original.as_slice()),
            ("verification.json", serde_json::to_vec(&proof)?.as_slice()),
            ("town.munaudit", archive.as_ref()),
            ("identity.json", identity_json.as_slice()),
        ] {
            std::fs::File::create_new(path.join(name))?.write_all(content)?;
        }
    }
    let mut offline = Log::open_write(&directory.path().join("offline.sqlite3"), identity.clone())?;
    muni_witness::import(&mut offline, archive.as_ref()).await?;
    muni_witness::import(&mut offline, archive.as_ref()).await?;
    assert_eq!(offline.verify()?, Some(head));
    let mut from_witness = Vec::new();
    offline.export(&mut from_witness)?;
    assert_eq!(from_witness.as_slice(), archive.as_ref());
    let mut missing_original = Log::open_write(
        &directory.path().join("missing-original.sqlite3"),
        identity.clone(),
    )?;
    muni_witness::import(&mut missing_original, archive.as_ref()).await?;

    drop(first);
    let first_path = directory.path().join("witness-one.sqlite3");
    let mut first = Log::open_write(&first_path, identity.clone())?;
    sync(&store, &mut first).await?;
    assert_eq!(first.verify()?, Some(head));
    let mut stale = Store::open(snapshot, "primary")?;
    assert!(sync(&stale, &mut first).await.is_err());
    assert_eq!(first.verify()?, Some(head));
    assert_eq!(first.status()?["discrepancies"], 1);
    assert!(
        first.evidence_export(1)?["reason"]
            .as_str()
            .unwrap()
            .contains("signed head")
    );

    // A server with a stolen key can sign a replacement suffix. A witness that
    // already accepted the original suffix retains it and saves the conflict.
    stale.configure_audit_signer(Some(signer))?;
    stale.change("admin", "publish alternative", |_| {
        let changes = ["alternative-one", "alternative-two"]
            .into_iter()
            .map(|slug| {
                Operation::put(
                    "page",
                    &model::id(),
                    json!({
                        "slug":slug, "title":{"en":"Alternative publication"},"rows":[]
                    }),
                )
            })
            .collect::<Result<Vec<_>>>()?;
        Ok((changes, ()))
    })?;
    let fork_head = crate::audit::head(&stale.read()?)?.unwrap();
    assert_eq!(fork_head.0, head.0);
    assert_ne!(fork_head.1, head.1);
    assert!(sync(&stale, &mut first).await.is_err());
    assert_eq!(first.verify()?, Some(head));
    assert_eq!(first.status()?["discrepancies"], 2);

    let spare = open(directory.path(), "signed-spare", "spare")?;
    let snapshot = directory.path().join("current.sqlite3");
    store.make_snapshot(&snapshot)?;
    spare.seed(&snapshot, store.position()?.term)?;
    assert_eq!(crate::audit::head(&spare.read()?)?, Some(head));

    let expired = Store::open(snapshot, "primary")?;
    expired
        .lock()?
        .execute("DELETE FROM assets WHERE digest=?1", [&digest])?;
    let (expired_site, _) = routers(app(expired)?);
    let (status, _, _) = call(
        &expired_site,
        "GET",
        &format!("/audit/payloads/{}/assets/{digest}", head.0),
        None,
        Body::empty(),
        "application/octet-stream",
    )
    .await?;
    assert_eq!(status, StatusCode::GONE);

    let fetch = |path: String| {
        let router = public.clone();
        async move {
            use futures_util::TryStreamExt;
            let response = router
                .oneshot(Request::get(path).body(Body::empty())?)
                .await?;
            Ok(payload::Response {
                status: response.status().as_u16(),
                body: Box::pin(
                    response
                        .into_body()
                        .into_data_stream()
                        .map_err(anyhow::Error::from),
                ),
            })
        }
    };
    assert_eq!(second.status()?["site_payloads"]["stored"], 0);
    let no_asset = |path: String, status| {
        let is_asset = path.contains("/assets/");
        let response = fetch(path);
        async move {
            if is_asset {
                return Ok(payload::Response {
                    status,
                    body: Box::pin(futures_util::stream::empty()),
                });
            }
            response.await
        }
    };
    let mut asset_warnings = Vec::new();
    let unavailable_dir = directory.path().join("missing-original.payloads");
    assert!(
        payload::collect_with_warnings(
            &missing_original,
            &unavailable_dir,
            |path| no_asset(path, 404),
            |warning| asset_warnings.push(warning),
        )
        .await
        .is_err()
    );
    assert_eq!(asset_warnings.len(), 1);
    assert_eq!(asset_warnings[0]["http_status"], 404);
    asset_warnings.clear();
    payload::collect_with_warnings(
        &missing_original,
        &unavailable_dir,
        |path| no_asset(path, 410),
        |warning| asset_warnings.push(warning),
    )
    .await?;
    assert_eq!(asset_warnings.len(), 1);
    assert_eq!(asset_warnings[0]["http_status"], 410);
    assert_eq!(asset_warnings[0]["kind"], "asset");
    assert_eq!(asset_warnings[0]["item_id"], digest);
    assert_eq!(missing_original.verify()?, Some(head));
    assert_eq!(missing_original.status()?["site_payloads"]["warnings"], 1);
    let payload_dir = payload::directory(&first_path);
    let corrupt = |path: String| {
        let response = fetch(path.clone());
        async move {
            let mut response = response.await?;
            if path.contains("/assets/") && response.status == 200 {
                response.body = Box::pin(futures_util::stream::once(async {
                    Ok(Bytes::from_static(b"broken"))
                }));
            }
            Ok(response)
        }
    };
    assert!(
        payload::collect(&first, &payload_dir, corrupt)
            .await
            .is_err()
    );
    assert_eq!(first.status()?["site_payloads"]["stored"], 2);
    payload::collect(&first, &payload_dir, fetch).await?;
    let target = directory.path().join("historical-site.json");
    assert_eq!(
        payload::recover(&first, &payload_dir, head.0, &target)?,
        head.0
    );
    let recovered: Value = serde_json::from_reader(std::fs::File::open(&target)?)?;
    assert_eq!(recovered["format_version"], 1);
    assert_eq!(recovered["pages"], exported["pages"]);
    let mut collections = exported["collections"].clone();
    let document = collections[&viewer][0].as_object_mut().unwrap();
    document.remove("sha3_512");
    document.insert(
        "original".into(),
        json!(format!("/documents/{doc}/original")),
    );
    assert_eq!(recovered["collections"], collections);
    let data = recovered["assets"][&digest]["data"].as_str().unwrap();
    assert_eq!(
        base64::engine::general_purpose::STANDARD.decode(data)?,
        original
    );
    assert!(recovered["settings"].get("independent_approval").is_none());
    assert!(!std::fs::read_to_string(&target)?.contains("Confidential draft label"));
    assert!(payload::recover(&first, &payload_dir, head.0, &target).is_err());

    let different_site =
        br#"{"format_version":1,"settings":{},"pages":[],"collections":{},"assets":{}}"#;
    let (length, digest_for_fork) =
        muni_audit_protocol::hash_reader(&mut different_site.as_slice())?;
    let checkpoint = first.checkpoint(head.0)?.unwrap();
    let alternate = muni_audit_protocol::SitePayload::from_checkpoint(
        &checkpoint.canonical,
        muni_audit_protocol::DocumentHash {
            length,
            digest: digest_for_fork,
        },
    )?
    .canonical()?;
    let alternate_sig = provider
        .signer(&path)?
        .sign(muni_audit_protocol::PAYLOAD_CONTEXT, &alternate)?;
    let fake_statement = Bytes::from(serde_json::to_vec(&json!({
        "canonical": URL_SAFE_NO_PAD.encode(alternate),
        "signature": URL_SAFE_NO_PAD.encode(alternate_sig)
    }))?);
    let conflict = |path: String| {
        let prefix = format!("/audit/payloads/{}", head.0);
        let content = if path == format!("{prefix}/manifest") {
            Some(fake_statement.clone())
        } else if path == format!("{prefix}/site.json") {
            Some(Bytes::from_static(different_site))
        } else {
            None
        };
        let fallback = fetch(path);
        async move {
            if let Some(content) = content {
                return Ok(payload::Response {
                    status: 200,
                    body: Box::pin(futures_util::stream::once(async { Ok(content) })),
                });
            }
            fallback.await
        }
    };
    payload::collect(
        &offline,
        &directory.path().join("alternate-payloads"),
        conflict,
    )
    .await?;
    let (compared, evidence) = payload::compare(&first, &offline, head.0)?;
    assert_eq!(compared, 3);
    assert_eq!(evidence.unwrap()["sequence"], head.0.to_string());

    let mut page_value = store::object(&store.read()?, "page", page)?.unwrap().value;
    let updated = "Updated title ".repeat(8_000);
    page_value["title"]["en"] = json!(updated);
    store.change("admin", "publish new heading", |_| {
        Ok((vec![Operation::put("page", page, page_value)?], ()))
    })?;
    let new_head = crate::audit::head(&store.read()?)?.unwrap();
    let delta = store.next(spare.position()?.checkpoint)?.unwrap();
    spare.receive(&delta, store.position()?.term)?;
    assert_eq!(crate::audit::head(&spare.read()?)?, Some(new_head));
    let replica_proof: Vec<u8> = spare.read()?.query_row(
        "SELECT canonical FROM audit_payloads WHERE sequence=?1",
        [new_head.0.to_be_bytes()],
        |row| row.get(0),
    )?;
    let (_, _, signed) = get(format!("/audit/payloads/{}/manifest", new_head.0)).await?;
    let signed: Value = serde_json::from_slice(&signed)?;
    assert_eq!(
        URL_SAFE_NO_PAD.decode(signed["canonical"].as_str().unwrap())?,
        replica_proof
    );
    sync(&store, &mut first).await?;
    // Metadata changes should not retrieve the unchanged original twice.
    let cached = |path: String| {
        assert!(
            !path.contains("/assets/"),
            "unexpected repeat asset download"
        );
        fetch(path)
    };
    payload::collect(&first, &payload_dir, cached).await?;
    let target = directory.path().join("latest-site.json");
    payload::recover(&first, &payload_dir, new_head.0, &target)?;
    let recovered: Value = serde_json::from_reader(std::fs::File::open(&target)?)?;
    assert_eq!(recovered["pages"][0]["title"]["en"], updated);

    store.change("admin", "remove public document", |_| {
        Ok((vec![Operation::delete("document", &doc)], ()))
    })?;
    let withdrawn_head = crate::audit::head(&store.read()?)?.unwrap();
    for which in [
        "manifest".to_owned(),
        "site.json".into(),
        format!("assets/{digest}"),
    ] {
        assert_eq!(
            get(format!("/audit/payloads/{}/{which}", head.0)).await?.0,
            StatusCode::GONE
        );
    }
    assert_eq!(
        get(format!("/documents/{doc}/original")).await?.0,
        StatusCode::NOT_FOUND
    );
    sync(&store, &mut second).await?;
    let late = payload::directory(&directory.path().join("witness-two.sqlite3"));
    let mut warnings = Vec::new();
    payload::collect_with_warnings(&second, &late, fetch, |warning| warnings.push(warning)).await?;
    assert_eq!(warnings.len(), 2);
    assert_eq!(warnings[0]["checkpoint"], head.0.to_string());
    assert_eq!(warnings[1]["checkpoint"], new_head.0.to_string());
    assert!(warnings.iter().all(|warning| warning["http_status"] == 410
        && warning["kind"] == "document"
        && warning["item_id"] == doc));
    assert_eq!(second.status()?["site_payloads"]["warnings"], 2);
    let mut recorded = Vec::new();
    payload::list_warnings(&second, |warning| {
        recorded.push(warning);
        Ok(())
    })?;
    assert_eq!(warnings, recorded);
    payload::collect_with_warnings(&second, &late, fetch, |_| panic!("duplicate warning")).await?;
    assert_eq!(
        payload::sequence_at(&second, "2100-01-01T00:00:00Z")?,
        withdrawn_head.0
    );
    assert_eq!(second.status()?["site_payloads"]["withdrawn"], 2);
    assert_eq!(second.status()?["discrepancies"], 0);
    assert!(
        payload::recover(
            &second,
            &late,
            head.0,
            &directory.path().join("withheld.json")
        )
        .is_err()
    );
    let restored = directory.path().join("already-witnessed.json");
    assert_eq!(
        payload::recover(&first, &payload_dir, head.0, &restored)?,
        head.0
    );
    assert_eq!(
        std::fs::read(restored)?,
        std::fs::read(directory.path().join("historical-site.json"))?
    );
    let current = directory.path().join("current-site.json");
    payload::recover(&second, &late, withdrawn_head.0, &current)?;
    let recovered: Value = serde_json::from_reader(std::fs::File::open(current)?)?;
    assert_eq!(recovered["collections"][viewer], json!([]));
    assert!(recovered["assets"].get(&digest).is_none());
    Ok(())
}

#[tokio::test]
async fn appearance_contrast_image_delivery_and_draft_asset_retention() -> Result<()> {
    use muni_audit_protocol::hash_reader;
    use std::io::Cursor;

    let directory = tempfile::tempdir()?;
    let store = open(directory.path(), "appearance", "primary")?;
    workflow::bootstrap(&store, "admin", Some("test-muni-passphrase"))?;
    let spare = open(directory.path(), "appearance-spare", "spare")?;
    let seed = directory.path().join("appearance-baseline.sqlite3");
    store.make_snapshot(&seed)?;
    spare.seed(&seed, store.position()?.term)?;
    let (public, admin) = routers(app(store.clone())?);
    let cookie = login(&admin, "admin").await?;
    let page = workflow::settings(&store.read()?)?.home.unwrap();
    let widget = model::id();
    let mut original = Cursor::new(Vec::new());
    let pixels = image::RgbImage::from_fn(640, 320, |x, y| {
        image::Rgb([
            (x ^ (y * 73)) as u8,
            (x * 3 + y * 27) as u8,
            (y ^ (x * 9)) as u8,
        ])
    });
    image::DynamicImage::ImageRgb8(pixels).write_to(&mut original, image::ImageFormat::Png)?;
    let original = original.into_inner();
    let (_, digest) = hash_reader(&mut original.as_slice())?;
    let digest = hex::encode(digest);
    let upload = |draft: &str| {
        let admin = admin.clone();
        let cookie = cookie.clone();
        let original = original.clone();
        let url = format!("/api/uploads?draft={draft}");
        async move {
            let (status, _, bytes) = call(
                &admin,
                "POST",
                &url,
                Some(&cookie),
                Body::from(original),
                "image/png",
            )
            .await?;
            assert_eq!(
                status,
                StatusCode::OK,
                "{}",
                String::from_utf8_lossy(&bytes)
            );
            serde_json::from_slice::<Value>(&bytes).map_err(anyhow::Error::from)
        }
    };
    let draft_a = workflow::new_draft(&store, "admin", "Unpublished upload".into())?;
    let draft_b = workflow::new_draft(&store, "admin", "Another use".into())?;
    assert_eq!(upload(&draft_a).await?["asset"], digest);
    assert_eq!(upload(&draft_b).await?["asset"], digest);
    workflow::action(&store, "admin", &draft_a, "discard")?;
    assert!(store.asset_mime(&digest)?.is_some());
    workflow::action(&store, "admin", &draft_b, "discard")?;
    assert!(store.asset_mime(&digest)?.is_none());
    let mut upload_cursor = 0;
    let mut saw_expired_original = false;
    while let Some(event) = store.next(upload_cursor)? {
        saw_expired_original |= event.expired_uploads.contains(&digest);
        upload_cursor = event.seq;
    }
    assert!(saw_expired_original);
    let mut cursor = spare.position()?.checkpoint;
    while let Some(event) = store.next(cursor)? {
        cursor = spare.receive(&event, store.position()?.term)?;
    }
    assert_eq!(spare.position()?.checkpoint, store.position()?.checkpoint);
    assert!(spare.asset_mime(&digest)?.is_none());

    let draft = workflow::new_draft(&store, "admin", "Publish appearance".into())?;
    upload(&draft).await?;
    let resized = format!(
        r#"<table data-resized="true"><colgroup><col style="width:30%"><col style="width:70%"></colgroup><tbody><tr><th scope="col" data-colwidth="120">Photo</th><th data-colwidth="280">Status</th></tr><tr><td data-colwidth="120"><p><img src="/media/{digest}" alt="Creek &gt; walkway" style="width:65%"></p></td><td data-colwidth="280"><p><span style="color:#ffffff;background-color:var(--content-background,#fff)">Accessible color</span></p></td></tr></tbody></table>"#
    );
    let page_value = |background: &str, html: &str| {
        json!({
            "slug":"home","title":{"en":"Home"},"background":background,
            "rows":[[{"id":widget,"type":"content","title":{"en":"Photos"},
              "html":{"en":html},"images":[{"asset":digest,"accessibility":{
                "mode":"manual","description":{"en":"Creek and walkway"},"transcription":{"en":"Park hours"}}}]}]]
        })
    };
    assert!(model::validate("page", page_value("#ffffff", &resized)).is_err());
    assert!(
        model::validate(
            "settings",
            json!({
                "name":{"en":"Town"},"languages":["en"],"default_language":"en",
                "independent_approval":false,"design_language":{"palette":[
                    {"name":"Low contrast","foreground":"#777777","background":"#ffffff"}]}
            })
        )
        .is_err()
    );
    let revision = workflow::draft(&store.read()?, &draft)?.revision;
    workflow::save(
        &store,
        "admin",
        &draft,
        vec![workflow::Proposed {
            kind: "page".into(),
            target: page,
            value: Some(page_value("#182938", &resized)),
            observed_revision: None,
        }],
        revision,
    )?;

    let screen = format!("/media/{digest}/screen/320");
    assert_eq!(
        call(&public, "GET", &screen, None, Body::empty(), "")
            .await?
            .0,
        StatusCode::NOT_FOUND
    );
    workflow::action(&store, "admin", &draft, "submit")?;
    workflow::action(&store, "admin", &draft, "approve")?;
    let (status, headers, body) = call(&public, "GET", "/", None, Body::empty(), "").await?;
    assert_eq!(status, StatusCode::OK);
    let html = String::from_utf8(body.to_vec())?;
    assert!(html.contains("--content-background:#182938"));
    assert!(html.contains("style=\"width:65%\""));
    assert!(html.contains("var(--content-background,#fff)"));
    assert!(html.contains("data-colwidth=\"120\"") && html.contains("width:30%"));
    assert!(html.contains(&format!("/media/{digest}/screen/320 320w")));
    assert!(html.contains("Image transcription") && html.contains("Park hours"));
    let cached_page = public
        .clone()
        .oneshot(
            Request::get("/")
                .header(header::IF_NONE_MATCH, headers[header::ETAG].clone())
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(cached_page.status(), StatusCode::NOT_MODIFIED);
    let (_, head, body) = call(&public, "HEAD", "/", None, Body::empty(), "").await?;
    assert_eq!(head[header::ETAG], headers[header::ETAG]);
    assert!(body.is_empty());
    let (status, headers, body) = call(&public, "GET", &screen, None, Body::empty(), "").await?;
    assert_eq!(status, StatusCode::OK);
    assert!(body.len() < original.len());
    assert_eq!(image::load_from_memory(&body)?.width(), 320);
    assert!(headers.contains_key(header::ETAG));
    let (_, _, full) = call(
        &public,
        "GET",
        &format!("/media/{digest}"),
        None,
        Body::empty(),
        "",
    )
    .await?;
    assert_eq!(full.as_ref(), &original);
    assert_eq!(
        std::fs::read_dir(store.path.with_extension("test-image-cache"))?.count(),
        1
    );

    let metadata = store.change("admin", "enable working metadata", |tx| {
        let mut settings = workflow::settings(tx)?;
        settings.save_metadata = true;
        Ok((vec![Operation::put("settings", "site", settings)?], ()))
    });
    metadata?;
    let draft = workflow::new_draft(&store, "admin", "Retained draft".into())?;
    let mut draft_original = original.clone();
    draft_original.push(0);
    let (_, draft_digest) = hash_reader(&mut draft_original.as_slice())?;
    let draft_digest = hex::encode(draft_digest);
    let (status, _, _) = call(
        &admin,
        "POST",
        &format!("/api/uploads?draft={draft}"),
        Some(&cookie),
        Body::from(draft_original),
        "image/png",
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    for text in ["first edit", "second edit", "undo to first edit"] {
        json_call(
            &admin,
            "POST",
            &format!("/api/drafts/{draft}/history"),
            &cookie,
            json!({"value":text}),
            StatusCode::NO_CONTENT,
        )
        .await?;
    }
    workflow::action(&store, "admin", &draft, "discard")?;
    assert!(store.asset_mime(&draft_digest)?.is_some());
    let (status, _, history) = call(
        &admin,
        "GET",
        &format!("/api/drafts/{draft}/history"),
        Some(&cookie),
        Body::empty(),
        "",
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let history = String::from_utf8(history.to_vec())?;
    assert!(history.contains("undo to first edit") && history.contains("second edit"));
    assert!(history.contains("\"operation\":\"discard\""));
    assert_eq!(
        call(
            &public,
            "GET",
            &format!("/api/drafts/{draft}/history"),
            None,
            Body::empty(),
            ""
        )
        .await?
        .0,
        StatusCode::NOT_FOUND
    );
    let (_, _, export) = call(
        &public,
        "GET",
        "/exports/site.json",
        None,
        Body::empty(),
        "",
    )
    .await?;
    assert!(!String::from_utf8(export.to_vec())?.contains("save_metadata"));
    Ok(())
}

#[tokio::test]
async fn staff_roles_enforce_scopes_and_revocation_through_the_admin_api() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let mut store = open(directory.path(), "permissions", "primary")?;
    let provider = muni_audit_protocol::OpenSsl::new(
        std::env::var_os("MUNI_OPENSSL").unwrap_or_else(|| "openssl".into()),
    );
    let signer = provider.generate(&directory.path().join("municipal.pem"))?;
    store.init_audit(&signer, uuid::Uuid::new_v4())?;
    store.configure_audit_signer(Some(signer))?;
    workflow::bootstrap(&store, "admin", Some("test-muni-passphrase"))?;
    let (public, admin) = routers(app(store.clone())?);
    let owner = login(&admin, "admin").await?;

    let parks = model::id();
    let clerk = model::id();
    let park_viewer = model::id();
    let clerk_viewer = model::id();
    store.change("system", "seed department pages", |_| {
        let page = |name: &str, viewer: &str| {
            json!({
                "slug":name,"title":{"en":name},
                "rows":[[{"id":viewer,"title":{"en":"Documents"},"type":"documents"}]],
            })
        };
        Ok((
            vec![
                Operation::put("page", &parks, page("parks", &park_viewer))?,
                Operation::put("page", &clerk, page("clerk", &clerk_viewer))?,
            ],
            (),
        ))
    })?;
    let published_head = crate::audit::head(&store.read()?)?;
    let site = |permission| json!({"permission":permission,"scope":{"type":"site"}});
    let scope =
        |permission, page: &str| json!({"permission":permission,"scope":{"type":"page","id":page}});
    let create_role = |name, rules| json!({"name":name,"rules":rules});
    let account = |name, role: &str| {
        json!({
            "username":name,"name":name,"password":"test-muni-passphrase","role":role
        })
    };
    let editor_rules = vec![
        scope("edit_content", &parks),
        site("submit"),
        site("upload"),
        site("design_language"),
        site("private_request"),
        site("use_codex"),
    ];
    let editor = json_call(
        &admin,
        "POST",
        "/api/roles",
        &owner,
        create_role("Parks editor", editor_rules.clone()),
        StatusCode::CREATED,
    )
    .await?;
    let editor_id = editor["id"].as_str().unwrap();
    let reviewer = json_call(
        &admin,
        "POST",
        "/api/roles",
        &owner,
        create_role("Parks reviewer", vec![scope("publish", &parks)]),
        StatusCode::CREATED,
    )
    .await?;
    let reviewer_id = reviewer["id"].as_str().unwrap();
    json_call(
        &admin,
        "POST",
        "/api/accounts",
        &owner,
        account("alex", editor_id),
        StatusCode::CREATED,
    )
    .await?;
    json_call(
        &admin,
        "POST",
        "/api/accounts",
        &owner,
        account("beth", reviewer_id),
        StatusCode::CREATED,
    )
    .await?;
    json_call(
        &admin,
        "POST",
        "/api/accounts",
        &owner,
        account("drew", "owner"),
        StatusCode::CREATED,
    )
    .await?;
    let alex = login(&admin, "alex").await?;
    let beth = login(&admin, "beth").await?;
    let drew = login(&admin, "drew").await?;

    let state = json_call(
        &admin,
        "GET",
        "/api/state",
        &alex,
        Value::Null,
        StatusCode::OK,
    )
    .await?;
    assert_eq!(state["user"]["role"], editor_id);
    assert_eq!(state["roles"], json!([]));
    assert_eq!(state["accounts"], json!([]));
    json_call(
        &admin,
        "POST",
        "/api/roles",
        &alex,
        create_role("Self promotion", vec![site("publish")]),
        StatusCode::FORBIDDEN,
    )
    .await?;
    json_call(
        &admin,
        "PUT",
        "/api/accounts/alex",
        &alex,
        account("alex", "owner"),
        StatusCode::FORBIDDEN,
    )
    .await?;
    json_call(
        &admin,
        "DELETE",
        &format!("/api/roles/{editor_id}"),
        &drew,
        Value::Null,
        StatusCode::BAD_REQUEST,
    )
    .await?;
    json_call(
        &admin,
        "DELETE",
        "/api/roles/owner",
        &drew,
        Value::Null,
        StatusCode::BAD_REQUEST,
    )
    .await?;
    json_call(
        &admin,
        "POST",
        "/api/ai",
        &alex,
        json!({"task":"translate","provider":"claude","text":"Test","source":"en","target":"es"}),
        StatusCode::FORBIDDEN,
    )
    .await?;
    json_call(
        &admin,
        "GET",
        "/api/ai/connections",
        &alex,
        Value::Null,
        StatusCode::FORBIDDEN,
    )
    .await?;
    json_call(
        &admin,
        "PUT",
        "/api/ai/personal-connections",
        &alex,
        json!({"provider":"codex","model":"municipal-test-model","token":"fake-personal-api-key"}),
        StatusCode::NO_CONTENT,
    )
    .await?;
    let personal = json_call(
        &admin,
        "GET",
        "/api/ai/personal-connections",
        &alex,
        Value::Null,
        StatusCode::OK,
    )
    .await?;
    assert_eq!(
        personal,
        json!([{"provider":"codex","model":"municipal-test-model","source":"saved"}])
    );
    let municipal = json_call(
        &admin,
        "GET",
        "/api/ai/connections",
        &owner,
        Value::Null,
        StatusCode::OK,
    )
    .await?;
    assert!(!municipal.to_string().contains("municipal-test-model"));
    json_call(
        &admin,
        "PUT",
        "/api/ai/personal-connections",
        &alex,
        json!({"provider":"claude","model":"test","token":"fake-other-key"}),
        StatusCode::FORBIDDEN,
    )
    .await?;
    for kind in ["feature", "support", "admin_work"] {
        let status = if kind == "admin_work" {
            StatusCode::OK
        } else {
            StatusCode::FORBIDDEN
        };
        json_call(&admin, "POST", "/api/requests", &alex, json!({
            "id":model::id(),"kind":kind,"title":"Staff request","body":"Some details","public_confirmed":true
        }), status).await?;
    }

    let draft = workflow::new_draft(&store, "alex", "Parks updates".into())?;
    let url = format!("/api/drafts/{draft}");
    let upload_url = format!("/api/uploads?draft={draft}");
    let body = || Body::from("%PDF-1.7\nworking document bytes");
    assert_eq!(
        call(
            &admin,
            "POST",
            &upload_url,
            Some(&beth),
            body(),
            "application/octet-stream"
        )
        .await?
        .0,
        StatusCode::FORBIDDEN
    );
    let (status, _, bytes) = call(
        &admin,
        "POST",
        &upload_url,
        Some(&alex),
        body(),
        "application/octet-stream",
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let asset = serde_json::from_slice::<Value>(&bytes)?["asset"]
        .as_str()
        .unwrap()
        .to_string();
    let media = format!("/media/{asset}");
    assert_eq!(
        call(
            &admin,
            "GET",
            &media,
            Some(&beth),
            Body::empty(),
            "application/pdf"
        )
        .await?
        .0,
        StatusCode::FORBIDDEN
    );
    let revision = workflow::draft(&store.read()?, &draft)?.revision;
    let document = model::id();
    let document_edit = |viewers: Vec<&str>| {
        json!({
            "kind":"document","target":document,"value":{
                "title":{"en":"Published report"},"asset":asset,"filename":"report.pdf","date":"2026-09-01","viewers":viewers,
                "accessibility":{"mode":"checked","transcription":{"en":"Park data"}}
            }
        })
    };
    let agent_step = serde_json::from_value(json!({
        "provider":"codex","draft":draft,"expected":revision,"instruction":"File this report"
    }))?;
    let tool = serde_json::from_value(json!({
        "tool":"stage","summary":"File this report in both departments",
        "edits":[document_edit(vec![&park_viewer, &clerk_viewer])]
    }))?;
    let denied = crate::agent::execute(&store, "alex", &agent_step, tool).unwrap_err();
    assert!(denied.is::<crate::access::Denied>());
    json_call(
        &admin,
        "PUT",
        &url,
        &alex,
        json!({"expected":revision,"edits":[document_edit(vec![&park_viewer, &clerk_viewer])]}),
        StatusCode::FORBIDDEN,
    )
    .await?;
    let edit = json!({"expected":revision,"edits":[document_edit(vec![&park_viewer])]});
    json_call(&admin, "PUT", &url, &alex, edit, StatusCode::NO_CONTENT).await?;
    json_call(
        &admin,
        "POST",
        &format!("{url}/submit"),
        &alex,
        Value::Null,
        StatusCode::NO_CONTENT,
    )
    .await?;
    assert_eq!(
        call(
            &admin,
            "GET",
            &media,
            Some(&beth),
            Body::empty(),
            "application/pdf"
        )
        .await?
        .0,
        StatusCode::OK
    );
    json_call(
        &admin,
        "POST",
        &format!("{url}/approve"),
        &alex,
        Value::Null,
        StatusCode::FORBIDDEN,
    )
    .await?;

    let role_url = format!("/api/roles/{editor_id}");
    json_call(
        &admin,
        "PUT",
        &role_url,
        &drew,
        create_role("Parks editor", vec![site("submit")]),
        StatusCode::NO_CONTENT,
    )
    .await?;
    json_call(
        &admin,
        "POST",
        &format!("{url}/approve"),
        &beth,
        Value::Null,
        StatusCode::FORBIDDEN,
    )
    .await?;
    assert!(store::object(&store.read()?, "document", &document)?.is_none());
    assert_eq!(published_head, crate::audit::head(&store.read()?)?);
    json_call(
        &admin,
        "PUT",
        &role_url,
        &drew,
        create_role("Parks editor", editor_rules),
        StatusCode::NO_CONTENT,
    )
    .await?;
    json_call(
        &admin,
        "POST",
        &format!("{url}/approve"),
        &beth,
        Value::Null,
        StatusCode::NO_CONTENT,
    )
    .await?;
    assert_ne!(published_head, crate::audit::head(&store.read()?)?);
    let original = format!("/documents/{document}/original");
    assert_eq!(
        call(
            &public,
            "GET",
            &original,
            None,
            Body::empty(),
            "application/pdf"
        )
        .await?
        .0,
        StatusCode::OK
    );

    let draft = workflow::new_draft(&store, "alex", "Design and access".into())?;
    let url = format!("/api/drafts/{draft}");
    let revision = workflow::draft(&store.read()?, &draft)?.revision;
    let mut settings = serde_json::to_value(workflow::settings(&store.read()?)?)?;
    settings["design_language"] =
        json!({"palette":[{"name":"Council","foreground":"#000000","background":"#ffffff"}]});
    let proposal = |settings: &Value| {
        json!({
            "expected":revision,"edits":[{"kind":"settings","target":"site","value":settings}]
        })
    };
    settings["save_metadata"] = json!(true);
    json_call(
        &admin,
        "PUT",
        &url,
        &alex,
        proposal(&settings),
        StatusCode::FORBIDDEN,
    )
    .await?;
    settings["save_metadata"] = json!(false);
    settings["copyright_notice"] = json!(true);
    json_call(
        &admin,
        "PUT",
        &url,
        &alex,
        proposal(&settings),
        StatusCode::FORBIDDEN,
    )
    .await?;
    settings["copyright_notice"] = json!(false);
    settings["emergency"] = json!({
        "active":true,"title":{"en":"Alert"},"summary":{"en":"Road closure"},"html":{"en":"<p>Road closed.</p>"}
    });
    json_call(
        &admin,
        "PUT",
        "/api/emergency",
        &alex,
        json!({"action":"publish","message":settings["emergency"]}),
        StatusCode::FORBIDDEN,
    )
    .await?;
    settings.as_object_mut().unwrap().remove("emergency");
    json_call(
        &admin,
        "PUT",
        &url,
        &alex,
        proposal(&settings),
        StatusCode::NO_CONTENT,
    )
    .await?;
    json_call(
        &admin,
        "POST",
        &format!("{url}/submit"),
        &alex,
        Value::Null,
        StatusCode::NO_CONTENT,
    )
    .await?;
    json_call(
        &admin,
        "GET",
        &url,
        &beth,
        Value::Null,
        StatusCode::FORBIDDEN,
    )
    .await?;
    json_call(
        &admin,
        "POST",
        &format!("{url}/approve"),
        &beth,
        Value::Null,
        StatusCode::FORBIDDEN,
    )
    .await?;
    json_call(
        &admin,
        "POST",
        &format!("{url}/approve"),
        &drew,
        Value::Null,
        StatusCode::NO_CONTENT,
    )
    .await?;

    let deny = json!({"permission":"edit_content","deny":true,"scope":{"type":"resource","kind":"page","id":parks}});
    json_call(
        &admin,
        "PUT",
        "/api/accounts/alex",
        &owner,
        json!({
            "name":"Alex","role":editor_id,"permission_overrides":[deny]
        }),
        StatusCode::NO_CONTENT,
    )
    .await?;
    let draft = workflow::new_draft(&store, "alex", "Denied direct edit".into())?;
    let revision = workflow::draft(&store.read()?, &draft)?.revision;
    let page = store::object(&store.read()?, "page", &parks)?
        .unwrap()
        .value;
    json_call(
        &admin,
        "PUT",
        &format!("/api/drafts/{draft}"),
        &alex,
        json!({
            "expected":revision,"edits":[{"kind":"page","target":parks,"value":page}]
        }),
        StatusCode::FORBIDDEN,
    )
    .await?;

    // A page grant cannot indirectly withdraw its viewer's published documents.
    let draft = workflow::new_draft(&store, "alex", "Remove viewer".into())?;
    let revision = workflow::draft(&store.read()?, &draft)?.revision;
    json_call(
        &admin,
        "PUT",
        "/api/accounts/alex",
        &owner,
        json!({
            "name":"Alex","role":editor_id,"permission_overrides":[]
        }),
        StatusCode::NO_CONTENT,
    )
    .await?;
    json_call(&admin, "PUT", &format!("/api/drafts/{draft}"), &alex, json!({
        "expected":revision,"edits":[{"kind":"page","target":parks,"value":{"slug":"parks","title":{"en":"Parks"},"rows":[]}}]
    }), StatusCode::FORBIDDEN).await?;
    json_call(
        &admin,
        "PUT",
        &format!("/api/drafts/{draft}"),
        &alex,
        json!({
            "expected":revision,"edits":[{"kind":"document","target":document,"value":null}]
        }),
        StatusCode::FORBIDDEN,
    )
    .await?;

    let draft = workflow::new_draft(&store, "drew", "Withdraw report".into())?;
    let revision = workflow::draft(&store.read()?, &draft)?.revision;
    workflow::save(
        &store,
        "drew",
        &draft,
        vec![workflow::Proposed {
            kind: "document".into(),
            target: document,
            value: None,
            observed_revision: None,
        }],
        revision,
    )?;
    workflow::action(&store, "drew", &draft, "submit")?;
    workflow::action(&store, "drew", &draft, "approve")?;
    assert_eq!(
        call(
            &public,
            "GET",
            &original,
            None,
            Body::empty(),
            "application/pdf"
        )
        .await?
        .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        call(
            &admin,
            "GET",
            &media,
            Some(&alex),
            Body::empty(),
            "application/pdf"
        )
        .await?
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call(
            &admin,
            "GET",
            &media,
            Some(&drew),
            Body::empty(),
            "application/pdf"
        )
        .await?
        .0,
        StatusCode::OK
    );
    assert!(store.asset_mime(&asset)?.is_some());
    Ok(())
}

#[tokio::test]
async fn emergency_publication_controls_the_modal_ribbon_and_witness_payload() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let mut store = open(directory.path(), "emergency", "primary")?;
    let signer = crate::audit::provider().generate(&directory.path().join("municipal.pem"))?;
    store.init_audit(&signer, uuid::Uuid::new_v4())?;
    store.configure_audit_signer(Some(signer))?;
    workflow::bootstrap(&store, "admin", Some("test-muni-passphrase"))?;
    store.configure_public_files("https://example.test")?;
    let (public, admin) = routers(app(store.clone())?);
    let owner = login(&admin, "admin").await?;
    let mut feed = socket(public.clone(), "/emergency/stream", None).await?;
    assert_eq!(update(&mut feed).await?["active"], false);

    let draft = workflow::new_draft(&store, "admin", "Boil water notice".into())?;
    let path = format!("/api/drafts/{draft}");
    let mut picture = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(4, 4).write_to(&mut picture, image::ImageFormat::Png)?;
    let (status, _, bytes) = call(
        &admin,
        "POST",
        "/api/uploads",
        Some(&owner),
        Body::from(picture.into_inner()),
        "application/octet-stream",
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let image = serde_json::from_slice::<Value>(&bytes)?["asset"]
        .as_str()
        .unwrap()
        .to_owned();
    let media = format!("/media/{image}");
    let mut settings = serde_json::to_value(workflow::settings(&store.read()?)?)?;
    settings["emergency"] = json!({
        "active":true,"title":{"en":"BOIL WATER ORDER"},"summary":{"en":"North district drinking water"},
        "html":{"en":format!("<p>Use bottled water at North district schools.</p><img src=\"{media}\" alt=\"Water district map\"><script>do_not_publish()</script>")},
        "images":[{"asset":image,"accessibility":{"mode":"manual","description":{"en":"Water district map"},"transcription":{"en":"All North district schools"}}}]
    });
    let message = settings["emergency"].clone();
    let revision = workflow::draft(&store.read()?, &draft)?.revision;
    let weather_page = model::id();
    let weather = model::id();
    json_call(&admin, "PUT", &path, &owner, json!({
        "expected":revision,
        "edits":[{"kind":"settings","target":"site","value":settings},
                 {"kind":"page","target":weather_page,"value":{"slug":"weather","title":{"en":"Town weather"},
                 "rows":[[{"id":weather,"type":"weather","title":{"en":"Local forecast"},"zip":"05001"}]]}}]
    }), StatusCode::NO_CONTENT).await?;
    let before_publish = crate::audit::head(&store.read()?)?;
    let public_page = |url: String| {
        let router = public.clone();
        async move { call(&router, "GET", &url, None, Body::empty(), "text/html").await }
    };
    let (status, original_headers, body) = public_page("/".into()).await?;
    assert_eq!(status, StatusCode::OK);
    assert!(!String::from_utf8_lossy(&body).contains("emergency-ribbon"));
    assert_eq!(public_page(media.clone()).await?.0, StatusCode::NOT_FOUND);
    json_call(
        &admin,
        "POST",
        &format!("{path}/submit"),
        &owner,
        Value::Null,
        StatusCode::NO_CONTENT,
    )
    .await?;
    assert_eq!(crate::audit::head(&store.read()?)?, before_publish);
    json_call(
        &admin,
        "POST",
        &format!("{path}/approve"),
        &owner,
        Value::Null,
        StatusCode::NO_CONTENT,
    )
    .await?;

    assert_eq!(
        public_page("/emergency".into()).await?.0,
        StatusCode::NOT_FOUND
    );
    assert!(store::edits(&store.read()?, &draft)?.iter().all(|edit| {
        edit.value
            .as_ref()
            .is_none_or(|value| value.get("emergency").is_none())
    }));
    let preset = model::id();
    let weather_head = crate::audit::head(&store.read()?)?;
    json_call(
        &admin,
        "PUT",
        "/api/emergency/presets",
        &owner,
        json!({"id":preset,"name":"Boil water","message":message}),
        StatusCode::NO_CONTENT,
    )
    .await?;
    assert_eq!(crate::audit::head(&store.read()?)?, weather_head);
    assert_eq!(
        public_page("/emergency".into()).await?.0,
        StatusCode::NOT_FOUND
    );
    json_call(
        &admin,
        "PUT",
        "/api/emergency",
        &owner,
        json!({"action":"publish","message":message}),
        StatusCode::NO_CONTENT,
    )
    .await?;
    let notification = update(&mut feed).await?;
    assert_eq!(notification["active"], true);
    assert_eq!(notification["title"]["en"], "BOIL WATER ORDER");
    let (status, headers, body) = public_page("/".into()).await?;
    assert_eq!(status, StatusCode::OK);
    assert_ne!(headers[header::ETAG], original_headers[header::ETAG]);
    let home = std::str::from_utf8(&body)?;
    assert!(home.contains("data-emergency-home") && home.contains("BOIL WATER ORDER"));
    assert!(
        home.contains("Emergency · Read this") && home.contains("North district drinking water")
    );
    assert!(!home.contains("do_not_publish"));
    let (alias, headers, _) = public_page("/pages/home?lang=en".into()).await?;
    assert_eq!(alias, StatusCode::PERMANENT_REDIRECT);
    assert_eq!(headers[header::LOCATION], "/?lang=en");
    assert_eq!(public_page(media.clone()).await?.0, StatusCode::OK);
    assert_eq!(public_page("/emergency".into()).await?.0, StatusCode::OK);
    let weather_page_markup = public_page("/pages/weather".into()).await?.2;
    let weather_markup = std::str::from_utf8(&weather_page_markup)?;
    assert!(
        weather_markup.contains("emergency-ribbon")
            && !weather_markup.contains("data-emergency-home")
    );
    assert!(
        weather_markup.contains("ZIP 05001") && weather_markup.contains("Forecast unavailable")
    );
    assert!(
        String::from_utf8_lossy(&public_page("/sitemap.xml".into()).await?.2)
            .contains("/emergency")
    );
    assert!(
        String::from_utf8_lossy(&public_page("/llmsfull.txt".into()).await?.2)
            .contains("North district schools")
    );
    assert!(
        crate::search::SearchIndex::default()
            .search(&store, None, "boil water", None)?
            .iter()
            .any(|hit| hit.url == "/emergency")
    );
    let public_export =
        serde_json::from_slice::<Value>(&public_page("/exports/site.json".into()).await?.2)?;
    let first_revision = public_export["settings"]["emergency_revision"].clone();
    assert!(first_revision.is_string());
    assert_eq!(public_export["settings"]["emergency"]["active"], true);
    assert_eq!(
        public_export["pages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|page| page["slug"] == "weather")
            .unwrap()["rows"][0][0]["zip"],
        "05001"
    );
    assert_eq!(public_export["assets"][&image]["mime"], "image/png");
    let (sequence, _) = crate::audit::head(&store.read()?)?.unwrap();
    assert_eq!(
        public_page(format!("/audit/payloads/{sequence}/assets/{image}"))
            .await?
            .0,
        StatusCode::OK
    );
    assert!(
        String::from_utf8_lossy(&public_page("/trust".into()).await?.2)
            .contains("Activated the emergency message")
    );

    let head = store.position()?.checkpoint;
    let now = chrono::Utc::now();
    let forecast = json!({"title":"Today","summary":"Mostly Sunny","details":"Clear through the afternoon.",
        "temperature":42,"unit":"F","updated":now,"ends":now + chrono::Duration::hours(6)});
    store.lock()?.execute(
        "INSERT INTO weather_cache(zip,next_attempt,report,checked_at) VALUES ('05001',?1,?2,?3)",
        rusqlite::params![now.timestamp() + 900, forecast.to_string(), now.timestamp()],
    )?;
    let markup = public_page(format!("/widgets/{weather}")).await?.2;
    assert!(String::from_utf8_lossy(&markup).contains("42°F"));
    assert_eq!(store.position()?.checkpoint, head);

    for active in [false, true] {
        let action = if active {
            json!({"action":"preset","id":preset})
        } else {
            json!({"action":"end"})
        };
        json_call(
            &admin,
            "PUT",
            "/api/emergency",
            &owner,
            action,
            StatusCode::NO_CONTENT,
        )
        .await?;
        assert_eq!(update(&mut feed).await?["active"], active);
        let export =
            serde_json::from_slice::<Value>(&public_page("/exports/site.json".into()).await?.2)?;
        if active {
            assert_ne!(export["settings"]["emergency_revision"], first_revision);
            assert_eq!(public_page(media.clone()).await?.0, StatusCode::OK);
        } else {
            assert_eq!(
                public_page("/emergency".into()).await?.0,
                StatusCode::NOT_FOUND
            );
            assert_eq!(public_page(media.clone()).await?.0, StatusCode::NOT_FOUND);
            assert!(export["settings"].get("emergency").is_none());
            assert!(export["assets"].get(&image).is_none());
            assert!(
                !String::from_utf8_lossy(&public_page("/".into()).await?.2)
                    .contains("emergency-ribbon")
            );
            assert!(
                String::from_utf8_lossy(&public_page("/trust".into()).await?.2)
                    .contains("Ended the emergency message")
            );
            assert!(
                !crate::search::SearchIndex::default()
                    .search(&store, None, "boil water", None)?
                    .iter()
                    .any(|hit| hit.url == "/emergency")
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn atom_and_cap_publish_emergency_corrections_and_an_all_clear() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = open(directory.path(), "cap", "primary")?;
    workflow::bootstrap(&store, "admin", Some("test-muni-passphrase"))?;
    let mut app = app(store.clone())?;
    app.websub_hub = Some("https://hub.example.test/publish".parse()?);
    let (public, admin) = routers(app);
    let owner = login(&admin, "admin").await?;
    let get = |path: String| {
        let public = public.clone();
        async move {
            call(
                &public,
                "GET",
                &path,
                None,
                Body::empty(),
                "application/xml",
            )
            .await
        }
    };
    let (status, _, blank) = get("/alerts.atom".into()).await?;
    assert_eq!(status, StatusCode::OK);
    let blank = roxmltree::Document::parse(std::str::from_utf8(&blank)?)?;
    assert_eq!(
        blank.root_element().tag_name().namespace(),
        Some("http://www.w3.org/2005/Atom")
    );
    assert!(!blank.descendants().any(|node| node.has_tag_name("entry")));

    let expires = chrono::Utc::now() + chrono::Duration::hours(1);
    let mut message = json!({"active":true,"title":{"en":"Water & ice","es":"Agua y hielo"},
        "summary":{"en":"North district only.","es":"Solo en el distrito norte."},
        "html":{"en":"<p>Follow the posted signs.</p>","es":"<p>Siga las señales.</p>"},
        "expires":expires, "cap":{"urgency":"Immediate","severity":"Severe","certainty":"Observed",
        "area":{"en":"North district","es":"Distrito norte"},"polygon":"44,-72 45,-72 45,-73 44,-72"}});
    let preset = model::id();
    json_call(
        &admin,
        "PUT",
        "/api/emergency/presets",
        &owner,
        json!({"id":preset,"name":"Private preset","message":message}),
        StatusCode::NO_CONTENT,
    )
    .await?;
    assert_eq!(
        get("/alerts.atom".into()).await?.2,
        blank.input_text().as_bytes()
    );

    json_call(
        &admin,
        "PUT",
        "/api/emergency",
        &owner,
        json!({"action":"publish","message":message}),
        StatusCode::NO_CONTENT,
    )
    .await?;
    // A timed alert can disappear before another commit. Never serve
    // an old homepage validator after its deadline.
    let (_, headers, _) = get("/".into()).await?;
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    let first = store.position()?.checkpoint;
    let (status, headers, raw) = get(format!("/alerts/{first}.xml")).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers[header::CONTENT_TYPE],
        "application/cap+xml; charset=utf-8"
    );
    let cap = roxmltree::Document::parse(std::str::from_utf8(&raw)?)?;
    assert_eq!(
        cap.root_element().tag_name().namespace(),
        Some("urn:oasis:names:tc:emergency:cap:1.2")
    );
    let value = |name| {
        cap.root_element()
            .children()
            .find(|node| node.has_tag_name(name))
            .and_then(|node| node.text())
            .unwrap()
    };
    assert_eq!(value("msgType"), "Alert");
    assert!(value("sent").ends_with("-00:00"));
    let reference = format!(
        "{},{},{}",
        value("sender"),
        value("identifier"),
        value("sent")
    );
    assert_eq!(
        cap.descendants()
            .filter(|node| node.has_tag_name("info"))
            .count(),
        2
    );
    for (name, text) in [
        ("severity", "Severe"),
        ("urgency", "Immediate"),
        ("certainty", "Observed"),
        ("headline", "Water & ice"),
        ("headline", "Agua y hielo"),
        ("polygon", "44,-72 45,-72 45,-73 44,-72"),
    ] {
        assert!(
            cap.descendants()
                .any(|node| node.has_tag_name(name) && node.text() == Some(text))
        );
    }
    assert!(cap.descendants().any(|node| node.has_tag_name("expires")));
    let active: Value = serde_json::from_slice(&get("/alerts/active.json".into()).await?.2)?;
    assert_eq!(active["active"], true);
    assert_eq!(
        active["cap_url"],
        format!("https://example.test/alerts/{first}.xml")
    );

    message["summary"]["en"] = json!("Updated boundary.");
    json_call(
        &admin,
        "PUT",
        "/api/emergency",
        &owner,
        json!({"action":"publish","message":message}),
        StatusCode::NO_CONTENT,
    )
    .await?;
    let second = store.position()?.checkpoint;
    let correction = get(format!("/alerts/{second}.xml")).await?.2;
    let correction = roxmltree::Document::parse(std::str::from_utf8(&correction)?)?;
    assert!(
        correction
            .descendants()
            .any(|node| node.has_tag_name("msgType") && node.text() == Some("Update"))
    );
    assert!(
        correction
            .descendants()
            .any(|node| node.has_tag_name("references") && node.text() == Some(&reference))
    );

    json_call(
        &admin,
        "PUT",
        "/api/emergency",
        &owner,
        json!({"action":"end"}),
        StatusCode::NO_CONTENT,
    )
    .await?;
    let third = store.position()?.checkpoint;
    let cancel = get(format!("/alerts/{third}.xml")).await?.2;
    let cancel = roxmltree::Document::parse(std::str::from_utf8(&cancel)?)?;
    assert!(
        cancel
            .descendants()
            .any(|node| node.has_tag_name("msgType") && node.text() == Some("Cancel"))
    );
    assert!(
        cancel
            .descendants()
            .any(|node| node.has_tag_name("references")
                && node.text().is_some_and(
                    |text| text.starts_with(&reference) && text.split_whitespace().count() == 2
                ))
    );
    assert!(!cancel.input_text().contains("Follow the posted signs."));
    assert_eq!(get(format!("/alerts/{first}.xml")).await?.2, raw);
    assert_eq!(
        get("/alerts/123456789.xml".into()).await?.0,
        StatusCode::NOT_FOUND
    );
    let (status, headers, feed) = get("/alerts.atom".into()).await?;
    assert_eq!(status, StatusCode::OK);
    assert!(
        headers[header::LINK]
            .to_str()?
            .contains("https://hub.example.test/publish")
    );
    let source = std::str::from_utf8(&feed)?;
    let atom = roxmltree::Document::parse(source)?;
    assert_eq!(
        atom.descendants()
            .filter(|node| node.has_tag_name("entry"))
            .count(),
        3
    );
    assert!(source.contains("All clear") && source.contains(&format!("/alerts/{third}.xml")));
    assert!(!source.contains("Private preset"));
    let response = public
        .clone()
        .oneshot(
            Request::get("/alerts.atom")
                .header(header::IF_NONE_MATCH, headers[header::ETAG].clone())
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::NOT_MODIFIED);

    let mut site = serde_json::to_value(workflow::settings(&store.read()?)?)?;
    site["name"] = json!({"en":"Renamed municipality"});
    store.change("admin", "rename municipality", |_| {
        Ok((vec![Operation::put("settings", "site", site)?], ()))
    })?;
    assert_eq!(get(format!("/alerts/{first}.xml")).await?.2, raw);

    message["expires"] = json!(chrono::Utc::now() - chrono::Duration::seconds(1));
    let expired = crate::emergency::Publication {
        revision: model::id(),
        message: serde_json::from_value(message)?,
        expired: false,
    };
    store.change("admin", "reopen expired alert fixture", |_| {
        Ok((vec![Operation::put("emergency", "site", expired)?], ()))
    })?;
    let active: Value = serde_json::from_slice(&get("/alerts/active.json".into()).await?.2)?;
    assert_eq!(active["active"], false);
    assert_eq!(active["expired"], true);
    let mut updates = store.updates();
    let expiration = tokio::spawn(crate::emergency::expire_alerts(store.clone()));
    let changed = tokio::time::timeout(std::time::Duration::from_secs(5), updates.changed()).await;
    expiration.abort();
    changed??;
    let ended = store.position()?.checkpoint;
    let cap = get(format!("/alerts/{ended}.xml")).await?.2;
    let cap = roxmltree::Document::parse(std::str::from_utf8(&cap)?)?;
    assert!(
        cap.descendants()
            .any(|node| node.has_tag_name("msgType") && node.text() == Some("Cancel"))
    );
    assert!(cap.input_text().contains("Emergency alert expired"));
    assert!(!cap.input_text().contains("All clear"));
    Ok(())
}

#[tokio::test]
async fn staff_authentication_precedes_body_parsing() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = open(directory.path(), "staff-login", "primary")?;
    let (_, admin) = routers(app(store)?);
    for (path, status) in [
        ("/api/drafts", StatusCode::UNAUTHORIZED),
        ("/api/accounts", StatusCode::UNAUTHORIZED),
        ("/api/uploads", StatusCode::UNAUTHORIZED),
    ] {
        let (code, _, _) = call(
            &admin,
            "POST",
            path,
            Some(""),
            Body::from("{"),
            "application/json",
        )
        .await?;
        assert_eq!(code, status);
    }
    for attempt in 1..=6 {
        let request = Request::post("/api/login")
            .extension(axum::extract::ConnectInfo(
                "192.0.2.1:443".parse::<std::net::SocketAddr>()?,
            ))
            .header("X-Real-IP", format!("192.0.2.{attempt}"))
            .header("X-Muni-Request", "admin")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from("{"))?;
        let response = admin.clone().oneshot(request).await?;
        let expected = if attempt <= 5 {
            StatusCode::BAD_REQUEST
        } else {
            StatusCode::TOO_MANY_REQUESTS
        };
        assert_eq!(response.status(), expected);
    }
    Ok(())
}

#[tokio::test]
async fn operator_password_reset_restores_admin_access_and_revokes_sessions() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = open(directory.path(), "staff", "primary")?;
    workflow::bootstrap(&store, "admin", Some("test-muni-passphrase"))?;
    let (_, admin) = routers(app(store.clone())?);
    let old_cookie = login(&admin, "admin").await?;

    auth::reset_password(&store, "admin", "new-muni-passphrase")?;
    let (status, _, _) = call(
        &admin,
        "GET",
        "/api/state",
        Some(&old_cookie),
        Body::empty(),
        "application/json",
    )
    .await?;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    for (password, expected) in [
        ("test-muni-passphrase", StatusCode::UNAUTHORIZED),
        ("new-muni-passphrase", StatusCode::OK),
    ] {
        let (status, headers, _) = call(
            &admin,
            "POST",
            "/api/login",
            Some(""),
            Body::from(json!({"username":"admin","password":password}).to_string()),
            "application/json",
        )
        .await?;
        assert_eq!(status, expected);
        assert_eq!(
            headers.contains_key(header::SET_COOKIE),
            status.is_success()
        );
    }

    let conn = store.lock()?;
    let account: model::Account = store::object(&conn, "account", "admin")?
        .unwrap()
        .decode("account")?;
    assert_eq!(account.role, model::Role::Owner);
    Ok(())
}

#[tokio::test]
async fn calendar_subscription_tracks_published_events_in_the_town_time_zone() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = open(directory.path(), "calendar", "primary")?;
    workflow::bootstrap(&store, "admin", Some("test-muni-passphrase"))?;
    let (public, admin) = routers(app(store.clone())?);
    let get =
        async |path: &str| call(&public, "GET", path, None, Body::empty(), "text/calendar").await;
    let mut settings = workflow::settings(&store.read()?)?;
    let home = settings.home.clone().unwrap();
    settings.calendar_time_zone = Some("America/New_York".into());
    settings.languages.push("fr".into());
    let widget = model::id();
    let other = model::id();
    let winter = model::id();
    let summer = model::id();
    let all_day = model::id();
    let calendar = format!("/exports/{widget}/calendar.ics?lang=fr");
    let non_calendar = format!("/exports/{other}/calendar.ics");
    let draft = workflow::new_draft(&store, "admin", "Publish calendar".into())?;
    let edit = |kind: &str, target: &str, value| workflow::Proposed {
        kind: kind.into(),
        target: target.into(),
        value,
        observed_revision: None,
    };
    let meeting = |date: &str, title: String| {
        json!({
            "widget": widget, "title":{"en":"Committee meeting","fr":title}, "date":date,
            "occurred_time":"18:00", "fields":{"place":{"en":"Town Hall","fr":"Hôtel de ville"}}
        })
    };
    workflow::save(
        &store,
        "admin",
        &draft,
        vec![
            edit("settings", "site", Some(serde_json::to_value(settings)?)),
            edit(
                "page",
                &home,
                Some(json!({
                    "slug":"home","title":{"en":"Home"},"rows":[[
                {"id":widget,"type":"calendar","calendar_slug":"planning","title":{"en":"Town calendar","fr":"Calendrier municipal"},
                 "fields":[{"name":"place","label":{"en":"Place"},"type":"text","required":false}]},
                        {"id":other,"type":"records","title":{"en":"Other records"}}
                    ]]
                })),
            ),
            edit(
                "record",
                &winter,
                Some(meeting("2027-01-14", "Conseil municipal".into())),
            ),
            edit(
                "record",
                &summer,
                Some(meeting(
                    "2027-07-15",
                    format!("Conseil municipal, été; {}\r\nBEGIN:VEVENT", "é".repeat(90)),
                )),
            ),
            edit(
                "record",
                &all_day,
                Some(json!({"widget":widget,"title":{"en":"Holiday"},"date":"2027-07-16"})),
            ),
        ],
        workflow::draft(&store.read()?, &draft)?.revision,
    )?;
    assert_eq!(get(&calendar).await?.0, StatusCode::NOT_FOUND);
    let owner = login(&admin, "admin").await?;
    let preview = async |path: &str| {
        call(
            &admin,
            "GET",
            path,
            Some(&owner),
            Body::empty(),
            "text/html",
        )
        .await
    };
    let script = crate::calendar::COPY_SCRIPT;
    let (_, _, page) = preview(&format!("/changeset/{draft}/?lang=fr")).await?;
    let page = std::str::from_utf8(&page)?;
    assert!(page.contains(&format!(r#"href="https://example.test{calendar}""#)));
    assert!(page.contains(&format!(r#"src="/changeset/{draft}{script}""#)));
    assert_eq!(
        preview(&format!("/changeset/{draft}{script}")).await?.0,
        StatusCode::OK
    );
    workflow::action(&store, "admin", &draft, "submit")?;
    workflow::action(&store, "admin", &draft, "approve")?;
    assert_eq!(get(&non_calendar).await?.0, StatusCode::NOT_FOUND);
    for (path, feed) in [
        ("/?lang=fr".into(), calendar.as_str()),
        (format!("/widgets/{widget}?lang=fr"), calendar.as_str()),
        ("/exports?lang=fr".into(), calendar.as_str()),
        ("/subscribe?lang=fr".into(), "/calendar.ics?lang=fr"),
    ] {
        let (status, _, html) = get(&path).await?;
        assert_eq!(status, StatusCode::OK);
        let html = std::str::from_utf8(&html)?;
        assert!(html.contains(&format!(r#"data-calendar-subscription><a href="{feed}""#)));
        assert!(html.contains("Copier l’URL"));
        assert_eq!(html.matches(&format!(r#"src="{script}""#)).count(), 1);
    }
    let (status, headers, _) = get(script).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers[header::CONTENT_TYPE],
        "text/javascript; charset=utf-8"
    );
    let (status, headers, bytes) = get(&calendar).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers[header::CONTENT_TYPE],
        "text/calendar; charset=utf-8"
    );
    let wire = std::str::from_utf8(&bytes)?;
    assert!(wire.split("\r\n").all(|line| line.len() <= 75));
    let feed = wire.replace("\r\n ", "");
    assert!(feed.starts_with("BEGIN:VCALENDAR\r\nVERSION:2.0\r\n"));
    assert!(feed.ends_with("END:VCALENDAR\r\n"));
    assert_eq!(feed.matches("\r\nBEGIN:VEVENT\r\n").count(), 3);
    for property in [
        "REFRESH-INTERVAL;VALUE=DURATION:PT3H",
        "NAME:Calendrier municipal",
        "DTSTART:20270114T230000Z",
        "DTSTART:20270715T220000Z",
        "DTSTART;VALUE=DATE:20270716",
        "LOCATION:Hôtel de ville",
        &format!("UID:{winter}"),
        &format!("URL:https://example.test/records/{winter}?lang=fr"),
        &format!(
            "SUMMARY:Conseil municipal\\, été\\; {}\\nBEGIN:VEVENT",
            "é".repeat(90)
        ),
    ] {
        assert!(feed.contains(property), "{property}: {feed}");
    }
    assert_eq!(get(&calendar).await?.2, bytes);
    assert_eq!(get("/calendar/planning.ics?lang=fr").await?.2, bytes);
    assert!(
        std::str::from_utf8(&get("/calendar.ics").await?.2)?.contains(&format!("UID:{winter}"))
    );
    assert!(
        std::str::from_utf8(&get("/meetings.atom").await?.2)?
            .contains(&format!("/records/{winter}"))
    );
    let update = workflow::new_draft(&store, "admin", "Reschedule and remove an event".into())?;
    workflow::save(
        &store,
        "admin",
        &update,
        vec![
            edit(
                "record",
                &winter,
                Some(meeting("2027-01-15", "Conseil municipal reporté".into())),
            ),
            edit("record", &all_day, None),
        ],
        workflow::draft(&store.read()?, &update)?.revision,
    )?;
    assert_eq!(get(&calendar).await?.2, bytes);
    workflow::action(&store, "admin", &update, "submit")?;
    workflow::action(&store, "admin", &update, "approve")?;
    let (_, _, latest) = get(&calendar).await?;
    let latest = std::str::from_utf8(&latest)?;
    assert!(latest.contains(&format!("UID:{winter}")));
    assert!(latest.contains("DTSTART:20270115T230000Z"));
    assert!(!latest.contains(&format!("UID:{all_day}")));
    let cancellation = workflow::new_draft(&store, "admin", "Cancel the meeting".into())?;
    let mut cancelled = meeting("2027-01-15", "Conseil municipal reporté".into());
    cancelled["cancelled"] = json!(true);
    workflow::save(
        &store,
        "admin",
        &cancellation,
        vec![edit("record", &winter, Some(cancelled))],
        workflow::draft(&store.read()?, &cancellation)?.revision,
    )?;
    workflow::action(&store, "admin", &cancellation, "submit")?;
    workflow::action(&store, "admin", &cancellation, "approve")?;
    let (_, _, latest) = get(&calendar).await?;
    let latest = std::str::from_utf8(&latest)?;
    let event = latest
        .split("BEGIN:VEVENT")
        .find(|event| event.contains(&format!("UID:{winter}")))
        .unwrap();
    assert!(event.contains("STATUS:CANCELLED"));
    Ok(())
}

#[tokio::test]
async fn dogpelier_demo_serves_department_records_and_searchable_ordinances() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("Dogpelier citizen demo.sqlite3");
    crate::dogpelier::create(&path, "demo-clerk", None, None)?;
    let snapshot =
        rusqlite::Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let integrity: String = snapshot.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
    assert_eq!(integrity, "ok");
    drop(snapshot);
    assert!(crate::dogpelier::create(&path, "demo-clerk", None, None).is_err());

    let store = Store::open(path, "primary")?;
    assert_eq!(store::list(&store.read()?, "record")?.len(), 75);
    let (public, _) = routers(app(store)?);
    let get = |path: String| {
        let public = public.clone();
        async move { call(&public, "GET", &path, None, Body::empty(), "text/html").await }
    };
    let (_, _, home) = get("/?lang=en".into()).await?;
    let home = std::str::from_utf8(&home)?;
    let (_, article) = home.split_once(r#"<article class="blog-post">"#).unwrap();
    let (article, archive) = article.split_once("</article>").unwrap();
    assert!(article.contains("Keeping winter walks safe"));
    assert!(!article.contains("What the town budget pays for"));
    let (_, archive) = archive.split_once(r#"<ul class="blog-archive">"#).unwrap();
    let (archive, _) = archive.split_once("</ul>").unwrap();
    assert_eq!(archive.matches("/posts/").count(), 4);
    let (_, post) = archive.rsplit_once(r#"<a href=""#).unwrap();
    let (path, _) = post.split_once('"').unwrap();
    let id = path.split('/').nth(2).unwrap();
    let (status, _, past) = get(path.replace("lang=en", "lang=fr")).await?;
    assert_eq!(status, StatusCode::OK);
    assert!(std::str::from_utf8(&past)?.contains("Ce que finance le budget municipal"));
    for (extension, mime, entry) in [
        ("rss", "application/rss+xml", "item"),
        ("atom", "application/atom+xml", "entry"),
    ] {
        let path = format!("/blogs/{id}/feed.{extension}?lang=es");
        let (status, headers, bytes) = get(path).await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            headers[header::CONTENT_TYPE],
            format!("{mime}; charset=utf-8")
        );
        let xml = roxmltree::Document::parse(std::str::from_utf8(&bytes)?)?;
        assert_eq!(
            xml.descendants()
                .filter(|node| node.has_tag_name(entry))
                .count(),
            5
        );
        assert!(
            xml.descendants().any(|node| node.has_tag_name("title")
                && node.text() == Some("Paseos seguros en invierno"))
        );
    }
    for (path, expected) in [
        ("/", "A golden retriever and a beagle"),
        ("/pages/police", "Human at large"),
        ("/pages/fire", "Cat on the library roof"),
        ("/pages/water", "Dog park fountain returned to service"),
        ("/pages/town-clerk", "Human walking permit application"),
        ("/pages/town-code", "Human control"),
        (
            "/search?q=humans+running+at+large",
            "Humans running at large",
        ),
        ("/trust", "Prepared by Biscuit"),
        ("/?lang=es", "Bienvenidos a Dogpelier"),
        ("/?lang=fr", "Bienvenue à Dogpelier"),
        ("/pages/police?lang=es", "La reunió con su terrier"),
        ("/pages/fire?lang=fr", "Le chat a refusé de commenter."),
        ("/pages/water?lang=fr", "bol à hauteur de chien"),
        (
            "/pages/town-clerk?lang=es",
            "Solicitud de permiso para pasear humanos",
        ),
        (
            "/pages/town-clerk?lang=fr",
            "Demande de permis de promenade pour humains",
        ),
        ("/pages/town-code?lang=fr", "Contrôle des humains"),
        ("/pages/boards?lang=es", "Comité Asesor de Accesibilidad"),
        (
            "/pages/town-council?lang=fr",
            "Calendrier du conseil municipal",
        ),
        ("/pages/boards?lang=fr", "Commission d’examen des projets"),
        (
            "/pages/parks-commission?lang=fr",
            "audience sur l’accès aux sentiers",
        ),
        (
            "/pages/finance?lang=es",
            "El presupuesto municipal de un vistazo",
        ),
        (
            "/pages/community-calendar?lang=fr",
            "Échange hivernal de biscuits",
        ),
        (
            "/pages/volunteer?lang=es",
            "Puesto suplente en Arte Público",
        ),
        ("/pages/public-records?lang=es", "Acta aprobada"),
        ("/search?q=humanos+sueltos&lang=es", "Humanos sueltos"),
        (
            "/search?q=humains+en+libert%C3%A9&lang=fr",
            "Humains en liberté",
        ),
        ("/exports?lang=fr", "Téléchargements publics"),
        ("/trust?lang=es", "Historial público de cambios"),
    ] {
        let (status, _, body) = get(path.into()).await?;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert!(
            std::str::from_utf8(&body)?.contains(expected),
            "{path} should show {expected}"
        );
    }
    let (_, _, body) = get("/exports/site.json".into()).await?;
    let export: Value = serde_json::from_slice(&body)?;
    assert_eq!(export["settings"]["name"]["en"], "Town of Dogpelier");
    assert_eq!(export["settings"]["languages"], json!(["en", "es", "fr"]));
    let pages = export["pages"].as_array().unwrap();
    assert_eq!(pages.len(), 36);
    for page in pages {
        for lang in ["en", "es", "fr"] {
            assert!(
                page["title"][lang]
                    .as_str()
                    .is_some_and(|title| !title.is_empty())
            );
        }
    }
    let council = pages
        .iter()
        .find(|page| page["slug"] == "town-council")
        .unwrap();
    let council_calendar = council["rows"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|row| row.as_array().unwrap())
        .find(|widget| widget["type"] == "calendar")
        .unwrap()["id"]
        .as_str()
        .unwrap();
    let (_, _, feed) = get(format!("/exports/{council_calendar}/calendar.ics?lang=fr")).await?;
    let feed = std::str::from_utf8(&feed)?.replace("\r\n ", "");
    assert_eq!(feed.matches("\r\nBEGIN:VEVENT\r\n").count(), 27);
    assert_eq!(feed.matches("SUMMARY:Conseil municipal · ").count(), 26);
    assert!(
        feed.contains("DESCRIPTION:Ordre du jour: ")
            && feed.contains("T230000Z\r\n")
            && feed.contains("T220000Z\r\n")
    );
    let dates: Vec<_> = feed
        .lines()
        .filter_map(|line| line.strip_prefix("DTSTART:"))
        .skip(1)
        .map(|date| chrono::NaiveDate::parse_from_str(&date[..8], "%Y%m%d"))
        .collect::<std::result::Result<_, _>>()?;
    assert!(
        dates
            .windows(2)
            .all(|pair| (pair[1] - pair[0]).num_days() == 14)
    );
    let (status, _, planning) = get("/calendar/planning.ics?lang=fr".into()).await?;
    assert_eq!(status, StatusCode::OK);
    let planning = std::str::from_utf8(&planning)?.replace("\r\n ", "");
    assert!(planning.contains("SUMMARY:Séance publique") && planning.contains("biscuiterie"));
    let (status, _, meetings) = get("/meetings.atom?lang=fr".into()).await?;
    assert_eq!(status, StatusCode::OK);
    assert!(std::str::from_utf8(&meetings)?.contains("/documents/"));
    let police = export["pages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|page| page["slug"] == "police")
        .unwrap();
    let blotter = police["rows"][1][0]["id"].as_str().unwrap();
    let (_, _, csv) = get(format!("/exports/{blotter}/csv")).await?;
    assert!(std::str::from_utf8(&csv)?.contains("Human at large"));
    let (_, _, csv) = get(format!("/exports/{blotter}/csv?lang=fr")).await?;
    assert!(std::str::from_utf8(&csv)?.contains("Humain en liberté"));
    let home = get("/?lang=fr".into()).await?.2;
    let home = std::str::from_utf8(&home)?;
    let (before_main, _) = home.split_once("<main").unwrap();
    let (_, language_header) = before_main
        .split_once(r#"<header class="public-header screen-only"><nav class="locales" aria-label="Langues">"#)
        .unwrap();
    assert!(language_header.contains(r#"<a href="/?lang=en" hreflang="en" lang="en">English</a>"#));
    assert!(language_header.contains(r#"<a href="/?lang=es" hreflang="es" lang="es">Español</a>"#));
    assert!(language_header.contains(r#"<a href="/?lang=fr" hreflang="fr" lang="fr" aria-current="page">Français</a></nav></header>"#));
    assert_eq!(home.matches(r#"class="locales""#).count(), 1);
    let documents: Vec<_> = export["collections"]
        .as_object()
        .unwrap()
        .values()
        .flat_map(|items| items.as_array().into_iter().flatten())
        .filter(|item| item.get("original").is_some())
        .collect();
    let editions: std::collections::BTreeSet<_> = documents
        .iter()
        .map(|doc| doc["id"].as_str().unwrap())
        .collect();
    assert_eq!(editions.len(), 54);
    let english = documents
        .iter()
        .find(|doc| doc["filename"] == "human-walking-permit.pdf")
        .unwrap();
    let english_id = english["id"].as_str().unwrap();
    let french_id = english["translations"]["fr"].as_str().unwrap();
    let (_, _, search) = get("/search?q=permis+promenade+humains&lang=fr".into()).await?;
    let search = std::str::from_utf8(&search)?;
    assert!(search.contains(&format!("/documents/{french_id}?lang=fr")));
    assert!(!search.contains(&format!("/documents/{english_id}")));
    let (_, _, search) = get("/search?q=human+walking+permit&lang=en".into()).await?;
    let search = std::str::from_utf8(&search)?;
    assert!(search.contains(&format!("/documents/{english_id}")));
    assert!(!search.contains(&format!("/documents/{french_id}")));
    for (lang, expected) in [("es", "Nombre del perro"), ("fr", "Nom du chien")] {
        let translated_id = english["translations"][lang].as_str().unwrap();
        let (status, headers, _) = get(format!("/documents/{english_id}?lang={lang}")).await?;
        assert_eq!(status, StatusCode::TEMPORARY_REDIRECT);
        let location = headers[header::LOCATION].to_str()?;
        assert_eq!(location, format!("/documents/{translated_id}?lang={lang}"));
        let (_, _, transcription) = get(location.into()).await?;
        assert!(std::str::from_utf8(&transcription)?.contains(expected));
        let (status, headers, pdf) = get(format!("/documents/{translated_id}/original")).await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CONTENT_TYPE], "application/pdf");
        let pdf = lopdf::Document::load_mem(&pdf)?;
        assert!(pdf.extract_text(&[1])?.contains(expected));
    }

    let mut legacy: model::Document = serde_json::from_value((*english).clone())?;
    legacy.language = None;
    legacy.translations.clear();
    legacy
        .title
        .insert("fr".into(), "Permis pour humains".into());
    assert!(legacy.searchable_in("en"));
    assert!(!legacy.searchable_in("fr"));
    Ok(())
}

#[tokio::test]
async fn virtual_hosts_share_content_exports_and_signed_history() -> Result<()> {
    use muni_audit_protocol::{Action, Event, Resource};
    let dir = tempfile::tempdir()?;
    let mut store = open(dir.path(), "hosts", "primary")?;
    let signer = crate::audit::provider().generate(&dir.path().join("hosts.pem"))?;
    let identity = store.init_audit(&signer, uuid::Uuid::new_v4())?;
    store.configure_audit_signer(Some(signer))?;
    workflow::bootstrap(&store, "admin", Some("test-muni-passphrase"))?;
    crate::virtual_hosts::configure(
        &store,
        &["https://example.test", "https://admin.example.test"],
    )?;
    store.configure_public_files("https://example.test")?;
    let (public, admin) = routers(app(store.clone())?);
    let cookie = login(&admin, "admin").await?;
    let get = async |name: &str, path: &str| -> Result<(StatusCode, String)> {
        let response = public
            .clone()
            .oneshot(
                Request::builder()
                    .uri(path)
                    .header(header::HOST, name)
                    .body(Body::empty())?,
            )
            .await?;
        Ok((
            response.status(),
            String::from_utf8(to_bytes(response.into_body(), usize::MAX).await?.to_vec())?,
        ))
    };
    let icon_response = async |host: &str, tag: Option<&str>| -> Result<_> {
        let mut request = Request::get("/favicon.ico").header(header::HOST, host);
        if let Some(tag) = tag {
            request = request.header(header::IF_NONE_MATCH, tag);
        }
        let response = public.clone().oneshot(request.body(Body::empty())?).await?;
        let (parts, body) = response.into_parts();
        Ok((
            parts.status,
            parts.headers,
            to_bytes(body, usize::MAX).await?,
        ))
    };
    assert_eq!(
        icon_response("example.test", None).await?.0,
        StatusCode::NOT_FOUND
    );
    assert!(!get("example.test", "/").await?.1.contains(r#"rel="icon""#));
    let home = workflow::settings(&store.read()?)?.home.unwrap();
    let library = model::id();
    let parks = model::id();
    let library_host = model::id();
    let parks_host = model::id();
    let widget = model::id();
    let draft = workflow::new_draft(&store, "admin", "Shared calendar".into())?;
    let save = |draft: &str, edits| {
        workflow::save(
            &store,
            "admin",
            draft,
            edits,
            workflow::draft(&store.read()?, draft)?.revision,
        )
    };
    let edit = |kind: &str, id: &str, value| workflow::Proposed {
        kind: kind.into(),
        target: id.into(),
        value,
        observed_revision: None,
    };
    let host = |id: &str, name: &str, page: &str| {
        edit(
            "virtual_host",
            id,
            Some(json!({"hostname":name,"home":page})),
        )
    };
    let page = |id: &str, slug: &str, title: &str| {
        edit(
            "page",
            id,
            Some(json!({
                "slug":slug, "title":{"en":title}, "rows":[[{"id":widget,"placement":model::id(),"type":"calendar","title":{"en":"Shared calendar"},"fields":[]}]]
            })),
        )
    };
    // Uploading an icon only stores the asset. The host or settings edit
    // publishes its digest after approval.
    let before_upload = crate::audit::head(&store.read()?)?;
    let upload = async |bytes: Vec<u8>, mime: &str| -> Result<String> {
        let (status, _, body) = call(
            &admin,
            "POST",
            &format!("/api/uploads?draft={draft}"),
            Some(&cookie),
            Body::from(bytes),
            mime,
        )
        .await?;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        let result = serde_json::from_slice::<Value>(&body)?;
        assert_eq!(result["mime"], mime);
        Ok(result["asset"].as_str().unwrap().into())
    };
    let ico = include_bytes!("../assets/logberg/favicon.ico");
    let mut png = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(32, 32).write_to(&mut png, image::ImageFormat::Png)?;
    let png = png.into_inner();
    let main_icon = upload(ico.to_vec(), "image/x-icon").await?;
    let parks_icon = upload(png.clone(), "image/png").await?;
    let pdf = upload(b"%PDF-1.7\nnot an icon".to_vec(), "application/pdf").await?;
    assert_eq!(crate::audit::head(&store.read()?)?, before_upload);
    let with_icon = |id: &str, asset: &str| {
        let mut item = host(id, "parks.test", &parks);
        item.value.as_mut().unwrap()["favicon"] = json!({"asset":asset});
        item
    };
    for bad in [
        &pdf,
        &"0".repeat(128),
        &"https://example.test/remote".to_string(),
    ] {
        assert!(
            save(
                &draft,
                vec![
                    page(&parks, "parks", "Town parks"),
                    with_icon(&parks_host, bad)
                ]
            )
            .is_err()
        );
    }
    let mut primary_settings = serde_json::to_value(workflow::settings(&store.read()?)?)?;
    primary_settings["favicon"] = json!({"asset":main_icon});
    for name in [
        "",
        "*.test",
        "localhost:3000",
        "https://foo",
        "a/b",
        "host.",
        "127.0.0.1",
        "a@b",
        "a..test",
        "EXAMPLE.TEST",
        "admin.example.test",
    ] {
        assert!(
            save(&draft, vec![host(&library_host, name, &home)]).is_err(),
            "{name}"
        );
    }
    assert!(save(&draft, vec![host(&library_host, "library.test", &library)]).is_err());
    assert!(
        save(
            &draft,
            vec![
                host(&library_host, "library.test", &home),
                host(&parks_host, "LIBRARY.test", &home)
            ]
        )
        .is_err()
    );
    let before = crate::audit::head(&store.read()?)?.unwrap();
    save(
        &draft,
        vec![
            page(&home, "home", "Town Hall"),
            page(&library, "library", "Library hours"),
            page(&parks, "parks", "Town parks"),
            edit(
                "record",
                &model::id(),
                Some(
                    json!({"widget":widget,"title":{"en":"Shared meeting"},"date":"2030-01-01","fields":{}}),
                ),
            ),
            host(&library_host, "Library.Test", &library),
            with_icon(&parks_host, &parks_icon),
            edit("settings", "site", Some(primary_settings.clone())),
        ],
    )?;
    assert_eq!(
        icon_response("example.test", None).await?.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get("example.test", &format!("/media/{parks_icon}"))
            .await?
            .0,
        StatusCode::NOT_FOUND
    );
    let preview = format!("/changeset/{draft}/hosts/{library_host}/");
    let (status, _, body) = call(
        &admin,
        "GET",
        &preview,
        Some(&cookie),
        Body::empty(),
        "text/html",
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let preview_html = String::from_utf8(body.to_vec())?;
    assert!(preview_html.contains("Library hours") && !preview_html.contains(r#"rel="icon""#));
    let (status, _, preview) = call(
        &admin,
        "GET",
        &format!("/changeset/{draft}/hosts/{parks_host}/"),
        Some(&cookie),
        Body::empty(),
        "text/html",
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert!(String::from_utf8(preview.to_vec())?.contains(&format!(
        "/changeset/{draft}/hosts/{parks_host}/media/{parks_icon}"
    )));
    assert!(!get("library.test", "/").await?.1.contains("Library hours"));
    workflow::action(&store, "admin", &draft, "submit")?;
    assert_eq!(crate::audit::head(&store.read()?)?, Some(before));
    workflow::action(&store, "admin", &draft, "approve")?;
    let head = crate::audit::head(&store.read()?)?.unwrap();
    let mut witnessed = std::collections::BTreeSet::new();
    for sequence in before.0 + 1..=head.0 {
        let bytes: Vec<u8> = store.read()?.query_row(
            "SELECT canonical FROM audit_events WHERE sequence=?1",
            [sequence.to_be_bytes()],
            |row| row.get(0),
        )?;
        if let Action::Publish {
            resource: Resource::VirtualHost,
            target,
            ..
        } = Event::parse(&bytes)?.action
        {
            witnessed.insert(target.to_string());
        }
    }
    assert_eq!(witnessed, [library_host.clone(), parks_host.clone()].into());
    let visits = async |host: &str| -> Result<u64> {
        let (status, json) = get(host, "/traffic/today.json").await?;
        assert_eq!(status, StatusCode::OK);
        Ok(serde_json::from_str::<Value>(&json)?["pages"]
            .as_str()
            .unwrap()
            .parse()?)
    };
    for host in ["example.test", "library.test", "parks.test"] {
        assert_eq!(visits(host).await?, 0);
    }
    for (hostname, asset, bytes, mime) in [
        ("example.test", &main_icon, ico.as_slice(), "image/x-icon"),
        ("parks.test", &parks_icon, png.as_slice(), "image/png"),
    ] {
        let (status, headers, body) = icon_response(hostname, None).await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CONTENT_TYPE], mime);
        assert_eq!(body.as_ref(), bytes);
        assert_eq!(
            icon_response(hostname, Some(headers[header::ETAG].to_str()?))
                .await?
                .0,
            StatusCode::NOT_MODIFIED
        );
        for path in ["/exports", "/trust", "/account"] {
            let (status, html) = get(hostname, path).await?;
            assert_eq!(status, StatusCode::OK, "{path}");
            assert!(
                html.contains(&format!(r#"<link rel="icon" href="/media/{asset}">"#)),
                "{hostname} {path}"
            );
        }
    }
    assert_eq!(
        icon_response("library.test", None).await?.0,
        StatusCode::NOT_FOUND
    );
    for (name, title, slug) in [
        ("example.test", "Town Hall", "home"),
        ("LIBRARY.TEST:443", "Library hours", "library"),
        ("parks.test", "Town parks", "parks"),
    ] {
        let (status, html) = get(name, "/").await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(html.contains(r#"rel="icon""#), name != "LIBRARY.TEST:443");
        assert!(
            html.contains(title) && html.contains("Shared meeting"),
            "{html}"
        );
        assert_eq!(
            get(name, &format!("/pages/{slug}")).await?.0,
            StatusCode::PERMANENT_REDIRECT
        );
    }
    assert!(
        get("parks.test", "/pages/home")
            .await?
            .1
            .contains("Town Hall")
    );
    for (session, n) in [(&cookie[..], 2), ("muni-session=forged", 3)] {
        let request = Request::get("/pages/home")
            .header(header::HOST, "parks.test")
            .header(header::COOKIE, session)
            .body(Body::empty())?;
        assert_eq!(
            public.clone().oneshot(request).await?.status(),
            StatusCode::OK
        );
        assert_eq!(visits("parks.test").await?, n);
    }
    assert_eq!(visits("library.test").await?, 1);
    assert_eq!(visits("example.test").await?, 1);
    assert!(
        get("library.test", "/sitemap.xml")
            .await?
            .1
            .contains("https://library.test/pages/home")
    );
    assert!(
        get("library.test", "/llms.txt")
            .await?
            .1
            .contains("[Library hours](https://library.test/)")
    );
    for name in [
        "unknown.test",
        "admin.example.test",
        "library.test:abc",
        "bad@library.test",
    ] {
        assert_eq!(get(name, "/").await?.0, StatusCode::MISDIRECTED_REQUEST);
    }
    assert_eq!(
        get("parks.test", "https://library.test/").await?.0,
        StatusCode::MISDIRECTED_REQUEST
    );
    let duplicate = Request::get("/")
        .header(header::HOST, "parks.test")
        .header(header::HOST, "library.test")
        .body(Body::empty())?;
    assert_eq!(
        public.clone().oneshot(duplicate).await?.status(),
        StatusCode::MISDIRECTED_REQUEST
    );
    for (host, expected) in [
        ("library.test", StatusCode::MISDIRECTED_REQUEST),
        ("admin.example.test", StatusCode::OK),
    ] {
        let request = Request::get("/api/state")
            .header(header::HOST, host)
            .header(header::COOKIE, &cookie)
            .body(Body::empty())?;
        assert_eq!(admin.clone().oneshot(request).await?.status(), expected);
    }
    let export = get("example.test", "/exports/site.json").await?.1;
    assert_eq!(get("parks.test", "/exports/site.json").await?.1, export);
    let data: Value = serde_json::from_str(&export)?;
    assert_eq!(data["settings"]["home"], home);
    assert_eq!(data["pages"].as_array().unwrap().len(), 3);
    assert_eq!(data["collections"][&widget].as_array().unwrap().len(), 1);
    assert_eq!(data["virtual_hosts"].as_array().unwrap().len(), 2);
    assert!(
        data["virtual_hosts"]
            .as_array()
            .unwrap()
            .contains(&json!({"id":library_host,"hostname":"library.test","home":library}))
    );
    let xml = get("library.test", "/exports/site.xml").await?.1;
    assert!(xml.contains("parks.test") && xml.contains("library.test"));
    let payload: Value = serde_json::from_str(
        &get(
            "parks.test",
            &format!("/audit/payloads/{}/site.json", head.0),
        )
        .await?
        .1,
    )?;
    assert_eq!(payload["virtual_hosts"], data["virtual_hosts"]);
    assert_eq!(payload["settings"]["favicon"]["asset"], main_icon);
    assert_eq!(payload["assets"][&main_icon]["length"], ico.len());
    assert_eq!(payload["assets"][&parks_icon]["sha3_512"], parks_icon);
    assert_eq!(data["assets"][&parks_icon]["mime"], "image/png");
    assert!(data["assets"].get(&pdf).is_none());
    let mut log = muni_witness::Log::open_write(&dir.path().join("witness.db"), identity)?;
    let mut stream = socket_at(public.clone(), "library.test", "/audit/stream", None).await?;
    muni_witness::collect(&mut log, &mut stream, true).await?;
    assert_eq!(log.verify()?, Some(head));
    let mut chain = Vec::new();
    log.export(&mut chain)?;
    for body in [ico.as_slice(), png.as_slice()] {
        assert!(!chain.windows(body.len()).any(|window| window == body));
    }
    let directory = dir.path().join("payloads");
    muni_witness::payload::collect(&log, &directory, async |path: String| {
        use futures_util::TryStreamExt;
        let response = public
            .clone()
            .oneshot(
                Request::get(path)
                    .header(header::HOST, "parks.test")
                    .body(Body::empty())?,
            )
            .await?;
        Ok(muni_witness::payload::Response {
            status: response.status().as_u16(),
            body: Box::pin(
                response
                    .into_body()
                    .into_data_stream()
                    .map_err(anyhow::Error::from),
            ),
        })
    })
    .await?;
    assert_eq!(std::fs::read(directory.join(&main_icon))?, ico.as_slice());
    assert_eq!(std::fs::read(directory.join(&parks_icon))?, png);
    let mut after_download = Vec::new();
    log.export(&mut after_download)?;
    assert_eq!(chain, after_download);
    let output = dir.path().join("recovered.json");
    assert_eq!(
        muni_witness::payload::recover(&log, &directory, head.0, &output)?,
        head.0
    );
    let recovered: Value = serde_json::from_reader(std::fs::File::open(output)?)?;
    for key in ["virtual_hosts", "pages", "collections"] {
        assert_eq!(recovered[key], data[key]);
    }
    let revision = store.position()?.checkpoint;
    assert!(
        get(
            "example.test",
            &format!("/trust/{revision}/virtual_host/{parks_host}")
        )
        .await?
        .1
        .contains("parks.test")
    );
    let library_visits = visits("library.test").await?;
    let draft = workflow::new_draft(&store, "admin", "Change library".into())?;
    assert!(save(&draft, vec![edit("page", &library, None)]).is_err());
    save(
        &draft,
        vec![
            host(&library_host, "books.test", &parks),
            edit("virtual_host", &parks_host, None),
        ],
    )?;
    workflow::action(&store, "admin", &draft, "submit")?;
    workflow::action(&store, "admin", &draft, "approve")?;
    assert_eq!(
        get("parks.test", "/").await?.0,
        StatusCode::MISDIRECTED_REQUEST
    );
    assert_eq!(
        get("library.test", "/").await?.0,
        StatusCode::MISDIRECTED_REQUEST
    );
    assert_eq!(visits("books.test").await?, library_visits);
    assert!(get("books.test", "/").await?.1.contains("Town parks"));
    assert_eq!(
        get("example.test", &format!("/media/{parks_icon}"))
            .await?
            .0,
        StatusCode::NOT_FOUND
    );
    let spare = open(dir.path(), "spare", "spare")?;
    for asset in [&main_icon, &parks_icon, &pdf] {
        let mut f = tempfile::tempfile()?;
        let (mime, _) = store.copy_asset(asset, &mut f)?;
        spare.add_asset("replication", &mut f, Some(asset), &mime)?;
    }
    while let Some(event) = store.next(spare.position()?.checkpoint)? {
        spare.receive(&event, event.term)?;
    }
    assert_eq!(
        crate::audit::head(&spare.read()?)?,
        crate::audit::head(&store.read()?)?
    );
    assert_eq!(
        store::list(&spare.read()?, "virtual_host")?[0].value["hostname"],
        "books.test"
    );
    let draft = workflow::new_draft(&store, "admin", "Remove last host".into())?;
    save(&draft, vec![edit("virtual_host", &library_host, None)])?;
    workflow::action(&store, "admin", &draft, "submit")?;
    workflow::action(&store, "admin", &draft, "approve")?;
    assert_eq!(
        get("books.test", "/").await?.0,
        StatusCode::MISDIRECTED_REQUEST
    );
    assert!(get("example.test", "/").await?.1.contains("Town Hall"));
    for icon in [Some(&parks_icon), None] {
        let draft = workflow::new_draft(&store, "admin", "Change icon".into())?;
        primary_settings["favicon"] = icon.map_or(Value::Null, |id| json!({"asset":id}));
        save(
            &draft,
            vec![edit("settings", "site", Some(primary_settings.clone()))],
        )?;
        workflow::action(&store, "admin", &draft, "submit")?;
        workflow::action(&store, "admin", &draft, "approve")?;
        let (status, _, bytes) =
            icon_response("example.test", Some(&format!("\"{main_icon}\""))).await?;
        if icon.is_some() {
            assert_eq!(status, StatusCode::OK);
            assert_eq!(bytes.as_ref(), png);
        } else {
            assert_eq!(status, StatusCode::NOT_FOUND);
        }
        let revision = store.position()?.checkpoint;
        let (_, html) = get("example.test", &format!("/trust/{revision}/settings/site")).await?;
        assert!(html.contains("Favicon"));
        assert_eq!(
            get("example.test", "/").await?.1.contains(r#"rel="icon""#),
            icon.is_some()
        );
    }
    Ok(())
}

#[tokio::test]
async fn calendar_month_view_includes_empty_dates_and_keeps_placements_independent() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = open(directory.path(), "month", "primary")?;
    workflow::bootstrap(&store, "admin", Some("test-muni-passphrase"))?;
    let mut settings = workflow::settings(&store.read()?)?;
    settings.calendar_time_zone = Some("America/New_York".into());
    settings.languages.push("es".into());
    let home = settings.home.as_deref().unwrap();
    let calendar = model::id();
    let other = model::id();
    let draft = workflow::new_draft(&store, "admin", "Calendar views".into())?;
    let edit = |kind: &str, id: &str, value| workflow::Proposed {
        kind: kind.into(),
        target: id.into(),
        value: Some(value),
        observed_revision: None,
    };
    let mut changes = vec![
        edit("settings", "site", json!(settings)),
        edit(
            "page",
            home,
            json!({"slug":"home","title":{"en":"Calendar"},"rows":[
                [{"type":"calendar","id":calendar,"title":{"en":"Town calendar"},"calendar_month_view":true}],
                [{"type":"calendar","id":other,"title":{"en":"Other events"}}]
            ]}),
        ),
    ];
    for (date, time, title, cancelled) in [
        ("2028-02-01", None, "Library open house", false),
        ("2028-02-10", Some("18:00"), "Planning board", true),
        ("2028-02-29", Some("19:00"), "Council meeting", false),
        ("2028-02-29", Some("09:00"), "Parks committee", false),
        ("2028-02-29", None, "Community day", false),
        ("2028-03-01", None, "March only", false),
    ] {
        changes.push(edit(
            "record",
            &model::id(),
            json!({"widget":calendar,"date":date,"occurred_time":time,
            "title":{"en":title},"cancelled":cancelled}),
        ));
    }
    workflow::save(
        &store,
        "admin",
        &draft,
        changes,
        workflow::draft(&store.read()?, &draft)?.revision,
    )?;
    let (public, admin) = routers(app(store.clone())?);
    let cookie = login(&admin, "admin").await?;
    let path = format!("/?cal-{calendar}=2028-02&cal-{other}=2027-12");
    let (_, _, preview) = call(
        &admin,
        "GET",
        &format!("/changeset/{draft}{path}"),
        Some(&cookie),
        Body::empty(),
        "text/html",
    )
    .await?;
    assert!(std::str::from_utf8(&preview)?.contains(&format!("/changeset/{draft}/records/")));
    workflow::action(&store, "admin", &draft, "submit")?;
    workflow::action(&store, "admin", &draft, "approve")?;
    let get = async |path: &str| -> Result<String> {
        let (status, _, bytes) =
            call(&public, "GET", path, None, Body::empty(), "text/html").await?;
        assert_eq!(status, StatusCode::OK);
        Ok(String::from_utf8(bytes.to_vec())?)
    };
    let root = get("/").await?;
    assert_eq!(root.matches("calendar-month").count(), 1);
    assert!(root.contains("aria-current=\"date\"") && root.contains("table-wrap"));
    let page = get(&path).await?;
    assert!(page.contains("February 2028") && page.contains("December 2027"));
    assert!(page.contains(&format!(
        "cal-{other}=2027-12&amp;cal-{calendar}=2028-03#widget-{calendar}"
    )));
    assert!(page.contains(&format!(
        "cal-{calendar}=2028-02&amp;cal-{other}=2028-01#widget-{other}"
    )));
    let grid = page
        .split_once("<tbody>")
        .unwrap()
        .1
        .split_once("</tbody>")
        .unwrap()
        .0;
    assert_eq!(grid.matches("<td>").count(), 35);
    assert!(grid.starts_with("<tr><td></td><td></td><td>"));
    assert!(grid.contains("2028-02-28") && grid.contains("2028-02-29"));
    assert!(!grid.contains("March only"));
    let morning = grid.find("Parks committee").unwrap();
    assert!(grid.find("Community day").unwrap() < morning);
    assert!(morning < grid.find("Council meeting").unwrap());
    assert!(grid.contains("09:00") && grid.contains("All day") && grid.contains("Cancelled"));
    let detail = get(&format!("/widgets/{calendar}?month=2028-02")).await?;
    assert!(detail.contains("month=2028-01") && detail.contains("month=2028-03"));
    assert!(detail.contains("calendar.ics") && detail.contains("/records/"));
    let filtered = get(&format!(
        "/widgets/{calendar}?month=2028-02&lang=es&q=Parks%20committee"
    ))
    .await?;
    assert!(
        filtered.contains("Febrero 2028")
            && filtered.contains("q=Parks+committee&amp;month=2028-03")
    );
    let matches = get(&format!("/widgets/{calendar}?month=2028-02&q=Parks")).await?;
    assert!(matches.contains("Parks committee") && !matches.contains("Council meeting"));
    let empty = get(&format!("/widgets/{calendar}?month=2029-02")).await?;
    assert!(
        empty.contains("No events this month")
            && empty.contains("2029-02-28")
            && !empty.contains("2029-02-29")
    );
    let list = get(&format!("/widgets/{calendar}?month=list")).await?;
    assert!(
        list.contains("March only")
            && list.contains("table-wrap")
            && !list.contains("calendar-month")
    );
    Ok(())
}

#[tokio::test]
async fn gullinkambi_calendars_merge_each_event_once_and_preserve_minutes() -> Result<()> {
    use std::collections::BTreeSet;
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("test.sqlite3");
    crate::gullinkambi::create(&path, "admin", None, None)?;
    let store = Store::open(path, "primary")?;
    let site = crate::public::Site::load(&store.read()?)?;
    let records = store::list(&store.read()?, "record")?;
    assert_eq!(site.settings.calendars.len(), 7);
    let start = records
        .iter()
        .map(|r| r.value["date"].as_str().unwrap())
        .min()
        .unwrap()
        .parse::<chrono::NaiveDate>()?;
    let middle = start + chrono::Months::new(12);
    let mut groups = 0;
    for calendar in site.settings.calendars.keys() {
        let mut dates = Vec::new();
        let mut minutes = 0;
        for event in records.iter().filter(|r| r.value["widget"] == *calendar) {
            let date = event.value["date"]
                .as_str()
                .unwrap()
                .parse::<chrono::NaiveDate>()?;
            dates.push(date);
            if let Some(link) = event.value["fields"]["minutes"].as_str() {
                let id = link.strip_prefix("document:").unwrap();
                let doc = store::object(&store.read()?, "document", id)?.unwrap();
                assert_eq!(doc.value["date"], event.value["date"]);
                assert!(date < middle);
                minutes += 1;
            }
        }
        dates.sort();
        assert!(
            dates
                .windows(2)
                .all(|pair| (pair[1] - pair[0]).num_days() <= 7)
        );
        let past = dates.partition_point(|date| *date < middle);
        assert!(past >= 52 && dates.len() - past >= 52);
        if minutes > 0 {
            assert!(
                dates
                    .windows(2)
                    .all(|pair| (pair[1] - pair[0]).num_days() == 7)
            );
            assert_eq!(minutes, past);
            groups += 1;
        }
    }
    assert_eq!(groups, 3);
    let merged = site
        .widgets()
        .find(|w| w.calendar_slug.as_deref() == Some("calendar"))
        .unwrap();
    let (public, _) = routers(app(store)?);
    let get = async |path: &str| -> Result<String> {
        let (status, _, bytes) =
            call(&public, "GET", path, None, Body::empty(), "text/html").await?;
        assert_eq!(status, StatusCode::OK, "{path}");
        Ok(String::from_utf8(bytes.to_vec())?)
    };
    for route in ["/calendar.ics", "/calendar/calendar.ics"] {
        let feed = get(route).await?;
        let ids: Vec<_> = feed
            .lines()
            .filter_map(|line| line.strip_prefix("UID:"))
            .collect();
        assert_eq!(ids.len(), records.len());
        assert_eq!(ids.iter().collect::<BTreeSet<_>>().len(), ids.len());
        assert!(feed.contains("CATEGORIES:Road Crew"));
    }
    let parade = get(&format!("/search?scope={}&q=parade", merged.id)).await?;
    assert!(parade.contains("Fourth of July parade"));
    let board = get("/search?q=selectboard").await?;
    assert!(
        board.contains("Meeting materials · Selectboard minutes")
            && board.contains("<time datetime=")
    );
    let plow = get("/search?q=sno+plowing").await?;
    assert!(plow.contains("town plow") && plow.contains("Calendar event · Selectboard"));
    let minutes = get("/search?q=liquid+assets").await?;
    assert!(minutes.contains("/documents/"));
    for page in site.pages.values() {
        let path = if page.slug == "home" {
            "/".to_owned()
        } else {
            format!("/pages/{}", page.slug)
        };
        assert!(get(&path).await?.contains("Gullinkambi"));
    }
    let meetings = get("/calendar/meetings.ics").await?;
    assert!(meetings.contains("CATEGORIES:Selectboard"));
    assert!(!meetings.contains("CATEGORIES:Road Crew"));
    let list = get(&format!("/widgets/{}?month=list", merged.id)).await?;
    assert_eq!(list.matches("<th scope=\"row\">").count(), records.len());
    let month = get(&format!(
        "/widgets/{}?month={}",
        merged.id,
        middle.format("%Y-%m")
    ))
    .await?;
    assert!(month.contains("Water Commission") && month.contains("Road Crew"));
    let exported: Vec<Value> =
        serde_json::from_str(&get(&format!("/exports/{}/json", merged.id)).await?)?;
    assert_eq!(exported.len(), records.len());
    let event = exported
        .iter()
        .find(|r| r["fields"]["minutes"].is_string())
        .unwrap();
    let detail = get(&format!("/records/{}", event["id"].as_str().unwrap())).await?;
    assert!(detail.contains("/documents/") && detail.contains("Meeting minutes"));
    Ok(())
}

#[test]
fn logberg_reads_the_previous_theme_setting() -> Result<()> {
    let theme: crate::design::DesignLanguage =
        serde_json::from_str(r#"{"palette":[],"sovereignty":true}"#)?;
    assert!(theme.logberg);
    assert_eq!(
        serde_json::to_value(theme)?,
        serde_json::json!({"palette": [], "logberg": true})
    );
    Ok(())
}

#[tokio::test]
async fn logberg_public_addresses_and_shared_layout_publication() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("site.sqlite3");
    crate::logberg::create(&path, "admin", None, None)?;
    let store = Store::open(path, "primary")?;
    store.configure_public_files("https://example.test")?;
    let site = crate::public::Site::load(&store.read()?)?;
    assert_eq!(site.pages.len(), 13);
    let manuals = site
        .pages
        .values()
        .find(|p| p.slug == "documentation")
        .context("Missing documentation page")?;
    let (public, _) = routers(app(store.clone())?);
    let get = async |path: &str| -> Result<String> {
        let (status, _, bytes) =
            call(&public, "GET", path, None, Body::empty(), "text/html").await?;
        assert_eq!(status, StatusCode::OK, "{path}");
        Ok(String::from_utf8(bytes.to_vec())?)
    };
    let collection = manuals
        .rows
        .iter()
        .flatten()
        .find(|w| matches!(w.body, model::WidgetBody::Documents))
        .unwrap();
    for (lang, heading) in [
        ("en", "Traffic on Lögberg"),
        ("es", "Tráfico de Lögberg"),
        ("fr-CA", "Fréquentation de Lögberg"),
    ] {
        let report = site.pages.values().find(|p| p.slug == "traffic").unwrap();
        let page = get(&report.presentation.as_ref().unwrap().paths[lang]).await?;
        assert!(page.contains(heading), "{lang}: {heading}");
        let url = format!("/exports/{}/pdf?lang={lang}", collection.id);
        let (status, _, bytes) =
            call(&public, "GET", &url, None, Body::empty(), "application/pdf").await?;
        assert_eq!(status, StatusCode::OK);
        let pdf = lopdf::Document::load_mem(&bytes)?;
        let mut tags = std::collections::BTreeSet::new();
        for object in pdf.objects.values() {
            let Ok(dict) = object.as_dict() else { continue };
            if let Ok(role) = dict.get(b"S").and_then(|v| v.as_name()) {
                tags.insert(std::str::from_utf8(role)?);
            }
            if dict.get(b"Subtype").and_then(|v| v.as_name()).ok() == Some(b"Link") {
                let action = dict.get(b"A")?.as_dict()?;
                tags.insert(std::str::from_utf8(action.get(b"S")?.as_name()?)?);
                let uri = action.get(b"URI")?.as_str()?;
                assert!(std::str::from_utf8(uri)?.starts_with("https://"));
            }
        }
        for role in [
            "H1", "H2", "H3", "Table", "TH", "TD", "LI", "Code", "Link", "URI",
        ] {
            assert!(tags.contains(role), "{lang}: {role}");
        }
        let text = pdf.extract_text(&pdf.get_pages().keys().copied().collect::<Vec<_>>())?;
        assert!(text.contains("MUNI_PUBLIC_ORIGIN=https://example.gov"));
        assert!(text.contains("Municipal publication audit protocol"));
        assert!(!text.contains("```") && !text.contains("**") && !text.contains("]("));
    }
    let sitemap = get("/sitemap.xml").await?;
    let mut media = std::collections::BTreeSet::new();
    let report = site
        .pages
        .values()
        .find(|p| p.slug == "traffic")
        .context("Missing traffic page")?;
    for page in site.pages.values() {
        let presentation = page
            .presentation
            .as_ref()
            .context("Missing page template")?;
        assert_eq!(presentation.paths.len(), 3);
        for (lang, path) in &presentation.paths {
            let published = get(path).await?;
            assert!(published.contains(&format!(r#"<html lang="{lang}""#)));
            assert!(published.contains(&crate::public::esc(&page.title[lang])));
            assert!(published.contains(r#"id="contact""#));
            assert_eq!(
                published.contains("class=\"traffic-live\""),
                page.slug == "traffic"
            );
            if matches!(page.slug.as_str(), "home" | "independent-audit") {
                let url = crate::layout::path(&site, report, lang);
                assert!(published.contains(&format!(r#"href="{url}""#)));
            }
            assert!(published.contains(&format!(r#"href="/trust?lang={lang}""#)));
            assert!(published.contains(&format!(r#"href="/exports?lang={lang}""#)));
            let link = crate::layout::path(&site, manuals, lang);
            assert!(
                published.matches(&format!(r#"href="{link}""#)).count() >= 2,
                "{path}"
            );
            if lang == "en" {
                assert!(published.contains("This site is self-hosted with Lögberg."));
            }
            assert!(
                sitemap.contains(&format!("https://example.test{path}</loc>")),
                "{path}"
            );
        }
        for w in page.rows.iter().flatten() {
            if let model::WidgetBody::Layout { block } = &w.body {
                media.extend(block.assets());
            }
        }
    }
    let audit = get("/features/independent-audit.html").await?;
    assert!(audit.contains(r#"id="documents""#));
    assert!(audit.contains(r#"href="/documentation.html""#));
    let docs = get("/documentation.html").await?;
    assert!(docs.contains("Search documents"));
    let documents = store::list(&store.read()?, "document")?;
    assert_eq!(documents.len(), 3);
    for document in documents {
        let url = format!("/documents/{}", document.id);
        assert!(!audit.contains(&url));
        assert!(docs.contains(&url));
        let doc: model::Document = document.decode("document")?;
        assert!(!doc.accessibility.transcription["en"].is_empty());
        let rendered = get(&url).await?;
        assert!(rendered.contains(&doc.filename));
        if doc.filename == "https-deployment.pdf" {
            assert_eq!(
                doc.markdown_transcripts["en"],
                crate::logberg::https_transcript_links()
            );
            for lang in ["en", "es", "fr-CA"] {
                let page = get(&format!("{url}?lang={lang}")).await?;
                assert!(page.contains(
                    r#"<section lang="en" dir="auto"><h2>Lögberg HTTPS deployment</h2>"#
                ));
                assert!(page.contains("<h3>Direct customer deployments</h3>"));
                assert!(page.contains("<code>/audit/stream</code>"));
                assert!(page.contains("<pre><code>MUNI_PUBLIC_ORIGIN=https://example.gov"));
                assert!(!page.contains("```") && !page.contains("](../deploy/"));
            }
            for path in doc.markdown_transcripts["en"].values() {
                assert!(rendered.contains(&format!(r#"href="{path}""#)));
                if path.starts_with('/') {
                    let (status, headers, body) =
                        call(&public, "GET", path, None, Body::empty(), "text/plain").await?;
                    assert_eq!(status, StatusCode::OK);
                    assert_eq!(headers["content-type"], "text/plain; charset=utf-8");
                    assert_eq!(
                        body.as_ref(),
                        std::fs::read(path.trim_start_matches("/assets/"))?
                    );
                }
            }
        } else {
            for lang in ["en", "es", "fr-CA"] {
                let page = get(&format!("{url}?lang={lang}")).await?;
                assert!(page.contains(r#"<section lang="en" dir="auto"><h2>"#));
                assert!(page.contains("<pre><code>") && !page.contains("```"));
                assert!(page.contains(r#"<th scope="col">"#));
                if doc.filename == "public-audit-v1.pdf" {
                    assert_eq!(page.matches("<table><tbody>").count(), 3);
                } else {
                    assert!(page.contains("<strong>Public attribution</strong>"));
                    assert_eq!(page.matches("<li><p>").count(), 3);
                    let https = &doc.markdown_transcripts["en"]["https-deployment.md"];
                    assert!(page.contains(&format!(r#"href="{https}?lang={lang}""#)));
                    assert!(get(https).await?.contains("https-deployment.pdf"));
                }
            }
        }
        let (status, _, pdf) = call(
            &public,
            "GET",
            &format!("{url}/original"),
            None,
            Body::empty(),
            "application/pdf",
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert!(pdf.starts_with(b"%PDF-"));
    }
    assert!(get("/exports").await?.contains("Guides and specifications"));
    let protocol = get("/trust/protocol.html").await?;
    assert!(protocol.contains("<h1>Municipal publication audit protocol v1</h1>"));
    assert!(protocol.contains("<h2>Daily traffic</h2>"));
    assert_eq!(protocol.matches("<table><tbody>").count(), 3);
    let traffic = get("/trust/traffic.html").await?;
    assert!(traffic.contains("<h1>Public traffic reports</h1>"));
    assert!(!traffic.contains("127.0.0.1:3000"));
    assert!(get("/trust").await?.contains("Public change history"));
    let (status, _, archive) = call(
        &public,
        "GET",
        "/trust/witness.tar",
        None,
        Body::empty(),
        "application/x-tar",
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        &archive[..],
        include_bytes!(concat!(env!("OUT_DIR"), "/witness.tar"))
    );
    assert_eq!(
        get("/trust/protocol").await?,
        include_str!("../docs/public-audit-v1.md")
    );
    for (lang, history, comparison, demo) in [
        (
            "en",
            "Public change history",
            "Changed regions",
            "already using Lögberg",
        ),
        (
            "es",
            "Historial público de cambios",
            "Secciones modificadas",
            "Ya está usando Lögberg",
        ),
        (
            "fr-CA",
            "Historique public",
            "Passages modifiés",
            "Vous utilisez déjà Lögberg",
        ),
    ] {
        let html = get(&format!("/trust?lang={lang}")).await?;
        assert!(html.contains(history) && html.contains("logberg.css"));
        assert!(html.contains(&format!(r#"href="/trust/protocol.html?lang={lang}""#)));
        let path = html
            .split("href=\"/trust/")
            .skip(1)
            .map(|s| s.split('"').next().unwrap())
            .find(|s| s.contains("/page/"))
            .unwrap();
        let html = get(&format!("/trust/{path}&full=true")).await?;
        assert!(html.contains(comparison) && html.contains("full=true&amp;lang="));
        assert!(html.contains("href=\"#change-1\"") && !html.contains("<script"));
        let home = &site.pages[site.settings.home.as_ref().unwrap()];
        let html = get(&crate::layout::path(&site, home, lang)).await?;
        assert!(html.contains(demo) && html.contains("id=\"availability-title\""));
        assert_eq!(html.matches("id=\"law-rock\"").count(), 1);
        assert!(html.contains("https://github.com/adamdeprince/logberg"));
        assert!(html.contains("href=\"https://gullinkambi-vermont.goblinreactor.com/\""));
        let scope = site
            .pages
            .values()
            .find(|p| p.slug == "implementation")
            .unwrap();
        let link = crate::layout::path(&site, scope, lang);
        assert!(html.contains(&format!("href=\"{link}\"")) && html.contains("data-modal="));
        let details = get(&link).await?;
        assert!(
            details.contains(&crate::public::esc(&scope.title[lang]))
                && details.matches("<li>").count() >= 29
        );
        assert!(
            html.find("promise-strip") < html.find("id=\"self-hosted\"")
                && html.find("id=\"self-hosted\"") < html.find("hero-highlights")
        );
        assert!(html.contains("<sup>8</sup>") && !html.contains("2^{8}"));
    }
    assert_eq!(media.len(), 6);
    for digest in media {
        let (status, _, bytes) = call(
            &public,
            "GET",
            &format!("/media/{digest}"),
            None,
            Body::empty(),
            "image/*",
        )
        .await?;
        assert_eq!(status, StatusCode::OK);
        assert!(!bytes.is_empty());
    }
    assert!(
        get("/features/accessibility-fr.html")
            .await?
            .contains(r#"href="/fr.html#pricing""#)
    );
    let home_id = site.settings.home.context("missing home")?;
    let mut home = site.pages[&home_id].clone();
    let contact = home
        .rows
        .iter_mut()
        .flatten()
        .find_map(|w| match &mut w.body {
            model::WidgetBody::Layout { block } if block.kind == "contact" => Some(block),
            _ => None,
        })
        .context("Missing shared contact section")?;
    contact.children[0].children[0]
        .text
        .insert("en".into(), "New <contact> heading".into());
    let draft = workflow::new_draft(&store, "admin", "Update shared contact".into())?;
    let revision = workflow::draft(&store.read()?, &draft)?.revision;
    workflow::save(
        &store,
        "admin",
        &draft,
        vec![crate::demo::proposal("page", home_id, home)?],
        revision,
    )?;
    assert!(!get("/").await?.contains("New &lt;contact&gt; heading"));
    workflow::action(&store, "admin", &draft, "submit")?;
    workflow::action(&store, "admin", &draft, "approve")?;
    for path in [
        "/",
        "/features/accessibility.html",
        "/features/site-search.html",
    ] {
        assert!(
            get(path).await?.contains("New &lt;contact&gt; heading"),
            "{path}"
        );
    }
    assert!(
        get("/fr.html")
            .await?
            .contains("Parlons de votre municipalité.")
    );
    Ok(())
}

#[test]
fn layout_validation_rejects_unsafe_content_and_invalid_section_links() -> Result<()> {
    let page = |block: Value| {
        model::validate(
            "page",
            json!({
                "title":{"en":"Layout"},"slug":"layout","rows":[[{"id":model::id(),"type":"layout","title":{"en":"Example"},"block":block}]]
            }),
        )
    };
    for bad in [
        json!({"kind":"script"}),
        json!({"kind":"link","target":"javascript:alert(1)"}),
        json!({"kind":"section","style":["position:fixed"]}),
        json!({"kind":"columns","columns":[1,-2]}),
        json!({"kind":"group","children":[{"kind":"paragraph","anchor":"services"},{"kind":"section","anchor":"services"}]}),
        json!({"kind":"widget","target":model::id()}),
    ] {
        assert!(page(bad.clone()).is_err(), "{bad}");
    }
    let id = model::id();
    let value = page(
        json!({"kind":"section","anchor":"services","children":[{"kind":"link","target":format!("page:{id}#services")}]}),
    )?;
    let mut pages = crate::widgets::Pages::from([(id.clone(), serde_json::from_value(value)?)]);
    crate::layout::validate_site(&pages)?;
    if let model::WidgetBody::Layout { block } = &mut pages.get_mut(&id).unwrap().rows[0][0].body {
        block.anchor.clear();
    }
    assert!(crate::layout::validate_site(&pages).is_err());
    Ok(())
}

#[tokio::test]
async fn layout_places_existing_widgets_once_and_labels_responsive_cells() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = open(dir.path(), "layout", "primary")?;
    workflow::bootstrap(&store, "admin", Some("test-muni-passphrase"))?;
    let draft = workflow::new_draft(&store, "admin", "Compose a service page".into())?;
    let revision = workflow::draft(&store.read()?, &draft)?.revision;
    let search = model::id();
    let page = json!({
        "slug":"services", "title":{"en":"Services"},
        "presentation":{"template":"landing","paths":{"en":"/services.html"}},
        "rows":[
            [{"id":search,"type":"search","title":{"en":"Find information"}}],
            [{"id":model::id(),"type":"layout","title":{},"block":{
                "kind":"columns","columns":[2,1,1],"children":[
                    {"kind":"column","children":[{"kind":"heading","text":{"en":"Search below"}},{"kind":"widget","target":search}]},
                    {"kind":"column","children":[{"kind":"table","children":[
                        {"kind":"table_head","children":[{"kind":"row","children":[{"kind":"heading_cell","text":{"en":"Price & tax"}}]}]},
                        {"kind":"table_body","children":[{"kind":"row","children":[{"kind":"cell","text":{"en":"$5"}}]}]}
                    ]}]},
                    {"kind":"column","children":[{"kind":"paragraph","text":{"en":"End of row"}}]}
                ]
            }}]
        ]
    });
    workflow::save(
        &store,
        "admin",
        &draft,
        vec![crate::demo::proposal("page", model::id(), page)?],
        revision,
    )?;
    workflow::action(&store, "admin", &draft, "submit")?;
    workflow::action(&store, "admin", &draft, "approve")?;
    let (public, _) = routers(app(store)?);
    let (status, _, bytes) = call(
        &public,
        "GET",
        "/services.html",
        None,
        Body::empty(),
        "text/html",
    )
    .await?;
    assert_eq!(status, StatusCode::OK);
    let html = std::str::from_utf8(&bytes)?;
    assert_eq!(html.matches(r#"role="search""#).count(), 1);
    assert!(html.contains("minmax(0,2fr) minmax(0,1fr) minmax(0,1fr)"));
    assert!(html.contains(r#"data-label="Price &amp; tax">$5</td>"#));
    assert!(html.find("Search below").unwrap() < html.find("Find information").unwrap());
    assert!(html.find("Find information").unwrap() < html.find("End of row").unwrap());
    Ok(())
}

#[tokio::test]
async fn publication_history_retains_grouped_titles_and_hides_private_identity() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let store = open(dir.path(), "timeline", "primary")?;
    workflow::bootstrap(&store, "admin", Some("test-muni-passphrase"))?;
    let (public, _) = routers(app(store.clone())?);
    let page = model::id();
    let second = model::id();
    let put = |id: &str, name: &str, slug: &str| {
        Operation::put(
            "page",
            id,
            json!({"slug":slug,"title":{"en":name},"rows":[]}),
        )
    };
    store.change("secret-login", "approve", |_| {
        Ok((
            vec![
                put(&page, "Old hall", "hall")?,
                put(&second, "Water rates", "water")?,
            ],
            (),
        ))
    })?;
    let first = store.position()?.checkpoint;
    store.change("secret-login", "approve", |_| {
        Ok((vec![put(&page, "New hall", "hall")?], ()))
    })?;
    let rename = store.position()?.checkpoint;
    store.change("secret-login", "approve", |_| {
        Ok((vec![Operation::delete("page", &page)], ()))
    })?;
    let deleted = store.position()?.checkpoint;
    let get = |path: String| {
        let p = public.clone();
        async move {
            let (status, _, bytes) =
                call(&p, "GET", &path, None, Body::empty(), "text/html").await?;
            assert_eq!(status, StatusCode::OK);
            anyhow::Ok(String::from_utf8(bytes.to_vec())?)
        }
    };
    let listing = get("/trust".into()).await?;
    assert!(listing.contains("Signing disabled.") && listing.contains("Unsigned publication"));
    assert_eq!(
        listing
            .matches(&format!("id=\"publication-{first}\""))
            .count(),
        1
    );
    let group = listing
        .split(&format!("id=\"publication-{first}\""))
        .nth(1)
        .unwrap()
        .split("</ul>")
        .next()
        .unwrap();
    assert!(group.contains("Old hall") && group.contains("Water rates"));
    assert!(listing.contains("Old hall → New hall") && listing.contains("Removed page"));
    assert!(listing.contains("Municipal staff") && !listing.contains("secret-login"));
    assert!(listing.contains("/pages/water?lang=en") && !listing.contains("/pages/hall?"));
    let html = get(format!("/trust/{rename}/page/{page}")).await?;
    assert!(html.contains("<h1>Old hall → New hall</h1>") && !html.contains("View current page"));
    let html = get(format!("/trust/{deleted}/page/{page}")).await?;
    assert!(html.contains("<h1>New hall</h1>") && html.contains("Removal"));
    Ok(())
}

#[tokio::test]
async fn public_integrity_reports_coverage_and_verification_failures() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut store = open(dir.path(), "coverage", "primary")?;
    workflow::bootstrap(&store, "admin", Some("test-muni-passphrase"))?;
    let signer = crate::audit::provider().generate(&dir.path().join("key.pem"))?;
    store.init_audit(&signer, uuid::Uuid::new_v4())?;
    store.configure_audit_signer(Some(signer))?;
    store.change("admin", "approve", |_| {
        Ok((
            vec![Operation::put(
                "page",
                &model::id(),
                json!({"slug":"water","title":{"en":"Water rates"},"rows":[]}),
            )?],
            (),
        ))
    })?;
    let (public, _) = routers(app(store.clone())?);
    let get = || async {
        let (status, _, bytes) =
            call(&public, "GET", "/trust", None, Body::empty(), "text/html").await?;
        assert_eq!(status, StatusCode::OK);
        anyhow::Ok(String::from_utf8(bytes.to_vec())?)
    };
    let html = get().await?;
    for s in [
        "Signing enabled",
        "Signature checked by this publisher",
        "Independent observation is unknown",
        "Earlier publications predate signing",
        "Signed publication",
        "Unsigned publication",
        "/audit/checkpoints/1",
        "/audit/head",
        "/audit/export",
        "witnessctl verify",
    ] {
        assert!(html.contains(s), "missing {s}");
    }
    // Corrupt only a disposable fixture to exercise error presentation and cache invalidation.
    store.lock()?.execute_batch("DROP TRIGGER audit_checkpoint_no_update; UPDATE audit_checkpoints SET signature=zeroblob(length(signature));")?;
    let html = get().await?;
    assert!(
        html.contains("could not verify") && !html.contains("Signature checked by this publisher")
    );
    Ok(())
}

#[test]
fn fresh_marketing_install_has_the_published_demonstration() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = dir.path().join("fresh.sqlite3");
    crate::logberg::create(&db, "clerk", None, None)?;
    let fresh = Store::open_existing(db)?;
    let site = crate::public::Site::load(&fresh.read()?)?;
    let home = &site.pages[site.settings.home.as_ref().unwrap()];
    let blocks = crate::layout::nodes(home).collect::<Vec<_>>();
    let demo = blocks.iter().find(|b| b.anchor == "self-hosted").unwrap();
    let links = demo.walk().filter(|b| b.kind == "link").collect::<Vec<_>>();
    assert_eq!(links.len(), 4);
    assert!(blocks.iter().any(|b| b.anchor == "availability-title"));
    assert!(links.iter().all(|link| {
        site.settings
            .languages
            .iter()
            .all(|l| link.text.contains_key(l))
    }));
    Ok(())
}

#[tokio::test]
async fn record_search_uses_public_metadata_and_localized_occurrence() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let store = open(directory.path(), "search", "primary")?;
    workflow::bootstrap(&store, "admin", Some("test-muni-passphrase"))?;
    let mut settings = workflow::settings(&store.read()?)?;
    settings.languages.extend(["es".into(), "fr-CA".into()]);
    let home = settings.home.clone().unwrap();
    let widget = model::id();
    let other = model::id();
    let first = model::id();
    let second = model::id();
    let draft = workflow::new_draft(&store, "admin", "Recurring hearings".into())?;
    let edit = |kind: &str, target: &str, value| workflow::Proposed {
        kind: kind.into(),
        target: target.into(),
        value: Some(value),
        observed_revision: None,
    };
    let meeting = |date: &str| {
        json!({
            "widget":widget, "date":date, "occurred_time":"18:00",
            "title":{"en":"Zoning hearing","es":"Audiencia","fr-CA":"Audience"},
            "fields":{"summary":{"en":format!("{} culvert <em>repair</em>","é ".repeat(400))}}
        })
    };
    workflow::save(
        &store,
        "admin",
        &draft,
        vec![
            edit("settings", "site", serde_json::to_value(settings)?),
            edit(
                "page",
                &home,
                json!({"slug":"home","title":{"en":"Home"},"rows":[[
                    {"id":widget,"type":"records","title":{"en":"Zoning board","es":"Junta","fr-CA":"Conseil"},
                     "fields":[{"name":"summary","type":"long_text","label":{"en":"Summary"},"required":false}]},
                    {"id":other,"type":"records","title":{"en":"Other"}}
                ]]}),
            ),
            edit("record", &first, meeting("2026-03-10")),
            edit("record", &second, meeting("2026-03-17")),
        ],
        workflow::draft(&store.read()?, &draft)?.revision,
    )?;
    let (public, _) = routers(app(store.clone())?);
    let get = async |path: &str| -> Result<String> {
        let (status, _, bytes) =
            call(&public, "GET", path, None, Body::empty(), "text/html").await?;
        assert_eq!(status, StatusCode::OK);
        Ok(String::from_utf8(bytes.to_vec())?)
    };
    workflow::action(&store, "admin", &draft, "submit")?;
    assert!(!get("/search?q=hearing").await?.contains(&first));
    workflow::action(&store, "admin", &draft, "approve")?;
    let html = get("/search?q=hearing").await?;
    assert_eq!(html.matches("Zoning hearing<span").count(), 2);
    assert!(html.contains("Record · Zoning board · <time"));
    for day in [10, 17] {
        assert!(html.contains(&format!(
            "datetime=\"2026-03-{day}T18:00\">March {day}, 2026, 6:00 PM"
        )));
    }
    assert!(
        get("/search?q=culvert")
            .await?
            .contains("culvert &lt;em&gt;repair&lt;/em&gt;")
    );
    let spanish = get("/search?q=audiencia&lang=es").await?;
    assert!(spanish.contains("Registro · Junta") && spanish.contains("17 de marzo de 2026, 18:00"));
    let french = get("/search?q=audience&lang=fr-CA").await?;
    assert!(french.contains("Fiche · Conseil") && french.contains("10 mars 2026 à 18 h 00"));
    assert!(
        !get(&format!("/search?q=hearing&scope={other}"))
            .await?
            .contains(&first)
    );
    // An undated document with an untitled viewer uses the page and publication time.
    let viewer = model::id();
    let document = model::id();
    store.change("clerk", "import", |_| Ok((vec![
        Operation::put("page",&model::id(),json!({"slug":"reports","title":{"en":"Roads"},
            "rows":[[{"id":viewer,"type":"documents","title":{}}]]}))?,
        Operation::put("document",&document,json!({"title":{"en":"Drainage study"},"asset":"fixture",
            "date":"","filename":"drainage.pdf","viewers":[viewer],
            "accessibility":{"mode":"manual","transcription":{"en":"Drainage text from the scan."}}}))?,
    ],())))?;
    let html = get("/search?q=drainage").await?;
    assert!(
        html.contains("Document · Roads · Published <time")
            && html.contains("Drainage text from the scan.")
    );
    assert!(!html.contains("datetime=\"\""));
    Ok(())
}
