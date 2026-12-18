//! Seed the editable Sovereignty site. Once published, the database owns
//! all content, translations, relationships, artwork and image variants.
use crate::{
    demo,
    layout::{Block, Presentation},
    model::{self, AccessMode, Accessibility, Document, Page, Text, Widget, WidgetBody},
    store::Store,
    workflow,
};
use anyhow::{Context, Result};
use serde::Deserialize;
use std::{collections::BTreeMap, io::Write, path::Path};

#[derive(Deserialize)]
struct Seed {
    headers: BTreeMap<String, Block>,
    after: Vec<Block>,
    pages: Vec<Source>,
}

fn seed() -> Result<Seed> {
    Ok(serde_json::from_str(include_str!(
        "../demos/sovereignty/site.json"
    ))?)
}

#[derive(Deserialize)]
struct Source {
    slug: String,
    title: Text,
    presentation: Presentation,
    blocks: Vec<Block>,
}

pub fn create(
    path: &Path,
    staff: &str,
    password: Option<&str>,
    signer: Option<muni_audit_protocol::Signer>,
) -> Result<()> {
    demo::create(
        path,
        staff,
        password,
        signer,
        "Goblin Reactor",
        "https://sovereignty.goblinreactor.com",
        publish,
    )
}

fn resolve(
    block: &mut Block,
    assets: &BTreeMap<&str, String>,
    pages: &BTreeMap<String, String>,
) -> Result<()> {
    if let Some(link) = block.target.strip_prefix("source:") {
        let (name, tail) = link
            .split_once('#')
            .map_or((link, String::new()), |(n, a)| (n, format!("#{a}")));
        block.target = format!(
            "page:{}{tail}",
            pages.get(name).context("Unknown source page")?
        );
    }
    if block.kind == "widget" {
        block.target = pages
            .get(&block.target)
            .context("Missing widget placement")?
            .clone();
    }
    if block.kind == "image" {
        for asset in
            std::iter::once(&mut block.asset).chain(block.variants.iter_mut().map(|v| &mut v.asset))
        {
            *asset = assets
                .get(asset.as_str())
                .with_context(|| format!("Missing artwork {asset}"))?
                .clone();
        }
    }
    for child in &mut block.children {
        resolve(child, assets, pages)?;
    }
    Ok(())
}

fn localized(en: &str, es: &str, fr: &str) -> Text {
    Text::from([
        ("en".into(), en.into()),
        ("es".into(), es.into()),
        ("fr-CA".into(), fr.into()),
    ])
}

pub(crate) fn https_transcript_links() -> BTreeMap<String, String> {
    BTreeMap::from([
        (
            "../README.md#virtual-hosts".into(),
            "https://github.com/adamdeprince/sovereignty/blob/main/README.md#virtual-hosts".into(),
        ),
        (
            "../deploy/muni-native-https.conf".into(),
            "/assets/deploy/muni-native-https.conf".into(),
        ),
        (
            "../deploy/muni-nginx.conf".into(),
            "/assets/deploy/muni-nginx.conf".into(),
        ),
        (
            "../deploy/muni-certbot-hook.sh".into(),
            "/assets/deploy/muni-certbot-hook.sh".into(),
        ),
    ])
}

pub(crate) fn witness_transcript_links(https_id: &str) -> BTreeMap<String, String> {
    BTreeMap::from([
        ("https-deployment.md".into(), format!("/documents/{https_id}")),
        ("../deploy/".into(), "/assets/deploy/examples.tar".into()),
        ("traffic.md".into(), "/trust/traffic.html".into()),
        ("../README.md#virtual-hosts".into(), "https://github.com/adamdeprince/sovereignty/blob/main/README.md#virtual-hosts".into()),
        ("../README.md#municipal-feeds-and-notifications".into(), "https://github.com/adamdeprince/sovereignty/blob/main/README.md#municipal-feeds-and-notifications".into()),
    ])
}

fn manuals(
    store: &Store,
    staff: &str,
    draft: &str,
    edits: &mut Vec<workflow::Proposed>,
) -> Result<Widget> {
    let id = model::id();
    let https_id = model::id();
    let date = chrono::Utc::now().date_naive().to_string();
    for (document_id, filename, title, source, links) in [
        (
            model::id(),
            "administrator-and-witness-guide.pdf",
            localized(
                "Administrator and witness guide",
                "Guía para administradores y testigos",
                "Guide des administrateurs et des témoins",
            ),
            include_str!("../docs/admin-and-witness.md"),
            witness_transcript_links(&https_id),
        ),
        (
            model::id(),
            "public-audit-v1.pdf",
            localized(
                "Public audit protocol, version 1",
                "Protocolo de auditoría pública, versión 1",
                "Protocole d’audit public, version 1",
            ),
            include_str!("../docs/public-audit-v1.md"),
            BTreeMap::new(),
        ),
        (
            https_id,
            "https-deployment.pdf",
            localized(
                "HTTPS deployment guide",
                "Guía de implementación de HTTPS",
                "Guide de déploiement HTTPS",
            ),
            include_str!("../docs/https-deployment.md"),
            https_transcript_links(),
        ),
    ] {
        let mut pdf = tempfile::tempfile()?;
        crate::exports::text_pdf(&mut pdf, &title["en"], "en", source)?;
        let asset =
            store.add_asset_for_draft(staff, &mut pdf, None, "application/pdf", Some(draft))?;
        let document = Document {
            markdown_transcripts: BTreeMap::from([("en".into(), links)]),
            accessibility: Accessibility {
                mode: AccessMode::Manual,
                description: title.clone(),
                transcription: Text::from([("en".into(), source.into())]),
            },
            asset,
            filename: filename.into(),
            title,
            date: date.clone(),
            viewers: vec![id.clone()],
            display_width: None,
            language: None,
            translations: Default::default(),
        };
        edits.push(demo::proposal("document", document_id, document)?);
    }
    Ok(Widget {
        id,
        placement: None,
        title: localized(
            "Guides and specifications",
            "Guías y especificaciones en inglés",
            "Guides et spécifications en anglais",
        ),
        font: None,
        calendar_slug: None,
        calendar_month_view: false,
        calendar_sources: vec![],
        meeting_materials: false,
        body: WidgetBody::Documents,
    })
}

fn traffic_widget() -> Widget {
    Widget {
        id: model::id(),
        placement: None,
        title: localized(
            "Traffic on this site",
            "Tráfico de este sitio",
            "Fréquentation de ce site",
        ),
        font: None,
        calendar_slug: None,
        calendar_month_view: false,
        calendar_sources: Vec::new(),
        meeting_materials: false,
        body: WidgetBody::Traffic {
            text: localized(
                "In the 1990s, we’d have put a hit counter here and cheered every time it ticked. Today it’s a demonstration of public transparency. Residents can see how often someone opens the town budget or downloads meeting minutes. Sovereignty counts those requests, including visits from bots, without keeping IP addresses or browser details.",
                "En los años noventa habríamos puesto aquí un contador de visitas y celebrado cada clic. Hoy mostramos la transparencia municipal en la práctica. ¿Cuántas veces se consulta el presupuesto o se descargan las actas? Sovereignty cuenta esas solicitudes, incluidas las de los robots, sin guardar direcciones IP ni datos del navegador.",
                "Dans les années 1990, on aurait mis ici un compteur de visites et fêté chaque clic. Aujourd’hui, on montre ce que la transparence municipale donne en pratique. Combien de fois consulte-t-on le budget ou télécharge-t-on les procès-verbaux? Sovereignty compte ces requêtes, y compris celles des robots, sans conserver les adresses IP ni les renseignements sur les navigateurs.",
            ),
            sample: true,
        },
    }
}

fn publish(store: &Store, staff: &str) -> Result<()> {
    let draft = workflow::new_draft(
        store,
        staff,
        "Publish Sovereignty in English, Spanish and Canadian French".into(),
    )?;
    let mut settings = workflow::settings(&store.read()?)?;
    settings.name = Text::from([("en".into(), "Sovereignty".into())]);
    settings.languages = vec!["en".into(), "es".into(), "fr-CA".into()];
    settings.design_language.sovereignty = true;
    let mut assets = BTreeMap::new();
    macro_rules! artwork {
        ($($path:literal),*)=>{$(
            let mut file=tempfile::tempfile()?;
            file.write_all(include_bytes!(concat!("../demos/sovereignty/",$path)))?;
            let mime=if $path.ends_with(".png"){"image/png"}else{"image/webp"};
            assets.insert($path,store.add_asset_for_draft(staff,&mut file,None,mime,Some(&draft))?);
        )*};
    }
    artwork!(
        "goblin-mark.png",
        "images/town-600.webp",
        "images/town-960.webp",
        "images/town-1536.webp",
        "images/ridge-960.webp",
        "images/ridge-1920.webp"
    );
    let Seed {
        pages,
        headers,
        after,
    } = seed()?;
    let mut ids: BTreeMap<_, _> = pages
        .iter()
        .map(|page| (page.slug.clone(), model::id()))
        .collect();
    ids.insert(
        "home".into(),
        settings.home.clone().context("Missing home page")?,
    );
    let mut shared = BTreeMap::new();
    let mut edits = vec![demo::proposal("settings", "site".into(), settings)?];
    let viewer = manuals(store, staff, &draft, &mut edits)?;
    let traffic = traffic_widget();
    ids.insert("manuals".into(), viewer.id.clone());
    for source in pages {
        let mut rows = Vec::new();
        let header = headers
            .get(&source.presentation.template)
            .context("Missing page header")?;
        for mut block in std::iter::once(header.clone())
            .chain(source.blocks)
            .chain(after.iter().cloned())
        {
            resolve(&mut block, &assets, &ids)?;
            let mut id = model::id();
            let mut placement = None;
            if !block.region.is_empty() {
                let canonical = shared
                    .entry(serde_json::to_string(&block)?)
                    .or_insert_with(|| id.clone());
                if canonical != &id {
                    placement = Some(id);
                    id = canonical.clone();
                }
            }
            let title = block
                .walk()
                .find(|b| {
                    matches!(b.kind.as_str(), "title" | "heading" | "subheading")
                        && !b.text.is_empty()
                })
                .map(|b| b.text.clone())
                .unwrap_or_else(|| {
                    Text::from([(
                        "en".into(),
                        block.style.first().unwrap_or(&block.kind).replace('-', " "),
                    )])
                });
            rows.push(vec![Widget {
                id,
                placement,
                title,
                font: None,
                calendar_slug: None,
                calendar_month_view: false,
                calendar_sources: Vec::new(),
                meeting_materials: false,
                body: WidgetBody::Layout {
                    block: Box::new(block),
                },
            }]);
        }
        if source.slug == "documentation" {
            rows.push(vec![viewer.clone()]);
        } else if source.slug == "traffic" {
            rows.push(vec![traffic.clone()]);
        }
        edits.push(demo::proposal(
            "page",
            ids[&source.slug].clone(),
            Page {
                slug: source.slug,
                title: source.title,
                rows,
                background: None,
                presentation: Some(source.presentation),
            },
        )?);
    }
    let revision = workflow::draft(&store.read()?, &draft)?.revision;
    workflow::save(store, staff, &draft, edits, revision)?;
    workflow::action(store, staff, &draft, "submit")?;
    workflow::action(store, staff, &draft, "approve")?;
    Ok(())
}
