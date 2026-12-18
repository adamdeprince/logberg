mod pdf;
pub(crate) mod transcript;

use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
};

use anyhow::{Context, Result};
use axum::{
    Form, Router,
    extract::{Path, Query, RawQuery},
    http::{HeaderMap, HeaderValue, Uri, header},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
};
use rusqlite::{Connection, params};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    App, Error, Web, block,
    design::{self, SiteFont},
    file_body,
    model::{
        self, AccessMode, Document, Field, FieldType, Link, OrdinanceItem, Page, Record, Settings,
        Text, Widget, WidgetBody,
    },
    ordinance::Outline,
    store::{self, Operation},
    traffic, workflow,
};

#[derive(Default, Deserialize)]
pub struct Search {
    pub lang: Option<String>,
    pub q: Option<String>,
    pub scope: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct PageQuery {
    lang: Option<String>,
    pub q: Option<String>,
    // Each placement keeps its own view when another calendar changes months.
    #[serde(flatten)]
    pub views: BTreeMap<String, String>,
}

pub struct Site {
    pub settings: Settings,
    pub pages: BTreeMap<String, Page>,
    placements: BTreeMap<String, String>,
    record_viewers: BTreeMap<String, (String, usize, usize)>,
    fonts: RefCell<BTreeSet<String>>,
    calendar_copy: Cell<bool>,
    pub(crate) traffic: Option<traffic::Counters>,
    traffic_hostname: Option<String>,
}

impl Site {
    fn for_request(conn: &Connection, app: &App) -> Result<Self> {
        let mut site = Self::for_store(conn, &app.store)?;
        site.traffic = Some(app.traffic.clone());
        if app.traffic.host != traffic::Host::Unscoped {
            site.traffic_hostname = url::Url::parse(&app.public_origin)?
                .host_str()
                .map(str::to_owned);
        }
        Ok(site)
    }

    pub fn for_store(conn: &Connection, store: &store::Store) -> Result<Self> {
        let mut site = Self::load(conn)?;
        if let Some(host) = &store.virtual_host {
            site.settings.home = Some(host.home.clone());
            // No inheritance. A host with no icon has no icon link.
            site.settings.favicon = host.favicon.clone();
        }
        Ok(site)
    }

    pub fn load(conn: &Connection) -> Result<Self> {
        let mut pages = crate::widgets::published_pages(conn)?;
        let settings = workflow::settings(conn)?;
        for widget in pages
            .values_mut()
            .flat_map(|page| page.rows.iter_mut().flatten())
        {
            widget.resolve_calendar(&settings);
        }
        let mut record_viewers = BTreeMap::new();
        for (page_id, page) in &pages {
            for (row, widgets) in page.rows.iter().enumerate() {
                for (column, widget) in widgets.iter().enumerate() {
                    if matches!(
                        widget.body,
                        WidgetBody::Records { .. } | WidgetBody::Calendar { .. }
                    ) {
                        for source in widget.record_sources() {
                            record_viewers.insert(source.clone(), (page_id.clone(), row, column));
                        }
                    }
                }
            }
        }
        let placements = pages
            .iter()
            .flat_map(|(id, page)| {
                page.rows
                    .iter()
                    .flatten()
                    .filter(|widget| widget.body.placeable())
                    .map(move |widget| (widget.placement_id().to_owned(), id.clone()))
            })
            .collect();
        Ok(Self {
            settings,
            pages,
            placements,
            record_viewers,
            fonts: RefCell::default(),
            calendar_copy: Cell::default(),
            traffic: None,
            traffic_hostname: None,
        })
    }

    pub fn lang<'a>(&'a self, desired: Option<&str>) -> &'a str {
        desired
            .and_then(|lang| self.settings.languages.iter().find(|value| *value == lang))
            .map_or(self.settings.default_language.as_str(), String::as_str)
    }

    pub fn record_viewer(&self, source: &str) -> Option<&Widget> {
        let (page, row, column) = self.record_viewers.get(source)?;
        self.pages.get(page)?.rows.get(*row)?.get(*column)
    }

    pub fn widget(&self, id: &str) -> Option<&Widget> {
        self.widget_with_page(id).map(|(_, widget)| widget)
    }

    pub fn widgets(&self) -> impl Iterator<Item = &Widget> {
        let mut seen = BTreeSet::new();
        self.pages
            .values()
            .flat_map(|page| page.rows.iter().flatten())
            .filter(move |widget| seen.insert(widget.id.as_str()))
    }

    pub(crate) fn enable_calendar_copy(&self) {
        self.calendar_copy.set(true);
    }

    fn font_attributes(&self, font: Option<&SiteFont>) -> String {
        let Some(font) = font else {
            return String::new();
        };
        if let Some(family) = font.google_family() {
            self.fonts.borrow_mut().insert(family.to_owned());
        }
        font.attribute()
    }

    fn font(&self, widget: &Widget) -> String {
        self.font_attributes(
            widget
                .font
                .as_ref()
                .or_else(|| self.settings.design_language.fonts.get(widget.body.kind())),
        )
    }

    fn widget_with_page(&self, id: &str) -> Option<(&Page, &Widget)> {
        let mut first = None;
        for page in self.pages.values() {
            for widget in page.rows.iter().flatten().filter(|widget| widget.id == id) {
                if widget.placement_id() == id {
                    return Some((page, widget));
                }
                first.get_or_insert((page, widget));
            }
        }
        first
    }

    fn placement_widget(&self, id: &str) -> Option<&Widget> {
        self.pages
            .get(self.placements.get(id)?)?
            .rows
            .iter()
            .flatten()
            .find(|widget| widget.placement_id() == id)
    }

    pub fn path(&self, id: &str) -> Option<String> {
        let page = self.pages.get(id)?;
        Some(if self.settings.home.as_deref() == Some(id) {
            "/".into()
        } else {
            format!("/pages/{}", page.slug)
        })
    }

    pub fn visible_doc(&self, doc: &Document) -> bool {
        doc.viewers.iter().any(|id| {
            self.widget(id)
                .is_some_and(|widget| matches!(widget.body, WidgetBody::Documents))
        })
    }

    pub fn target(&self, target: &str) -> Option<String> {
        if let Some(id) = target.strip_prefix("page:") {
            if let Some((page, anchor)) = id.split_once('#') {
                return self.path(page).map(|p| format!("{p}#{anchor}"));
            }
            return self.path(id);
        }
        if let Some(id) = target.strip_prefix("widget:") {
            return self.widget(id).map(|_| format!("/widgets/{id}"));
        }
        if let Some(id) = target.strip_prefix("placement:") {
            let page = self.placements.get(id)?;
            let fragment = self.placement_widget(id)?.fragment();
            return self.path(page).map(|path| format!("{path}#{fragment}"));
        }
        if let Some(id) = target.strip_prefix("document:") {
            return Some(format!("/documents/{id}"));
        }
        if let Some(id) = target.strip_prefix("ordinance_item:") {
            return Some(format!("/ordinances/{id}"));
        }
        model::link_target(target).then(|| target.to_owned())
    }
}

pub fn esc(value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => output.push_str("&amp;"),
            '<' => output.push_str("&lt;"),
            '>' => output.push_str("&gt;"),
            '"' => output.push_str("&quot;"),
            '\'' => output.push_str("&#39;"),
            _ => output.push(ch),
        }
    }
    output
}

pub fn local_url(path: &str, lang: &str) -> String {
    if path.starts_with('#') {
        return path.to_owned();
    }
    if path.starts_with('/') && !path.starts_with("//") {
        let (path, anchor) = path
            .split_once('#')
            .map_or((path, ""), |(path, anchor)| (path, anchor));
        format!(
            "{path}{}lang={lang}{}",
            if path.contains('?') { "&" } else { "?" },
            if anchor.is_empty() {
                String::new()
            } else {
                format!("#{anchor}")
            }
        )
    } else {
        path.into()
    }
}

pub(crate) fn label(site: &Site, value: &Text, lang: &str) -> String {
    let (value, actual) = model::localized(value, lang, &site.settings.default_language);
    if !actual.is_empty() && actual != lang {
        format!(
            "<span lang=\"{}\" dir=\"auto\">{}</span>",
            esc(actual),
            esc(value)
        )
    } else {
        esc(value)
    }
}

fn lines(value: &str) -> String {
    value
        .split("\n\n")
        .filter(|part| !part.trim().is_empty())
        .map(|part| format!("<p>{}</p>", esc(part.trim()).replace('\n', "<br>")))
        .collect()
}

fn localized_lines(site: &Site, value: &Text, lang: &str) -> String {
    let (value, actual) = model::localized(value, lang, &site.settings.default_language);
    let html = lines(value);
    if html.is_empty() {
        html
    } else {
        format!("<div lang=\"{}\" dir=\"auto\">{html}</div>", esc(actual))
    }
}

fn localized_html(site: &Site, value: &Text, lang: &str) -> String {
    let (html, actual) = model::localized(value, lang, &site.settings.default_language);
    let html = crate::widgets::render_links(html, |target| {
        site.target(target).map(|path| local_url(&path, lang))
    });
    let html = crate::image_delivery::responsive_markup(&html);
    format!(
        "<div class=\"widget-rich\" lang=\"{}\" dir=\"auto\">{html}</div>",
        esc(if actual.is_empty() { lang } else { actual })
    )
}

pub fn router() -> Router<App> {
    view_router().route("/forms/{id}", post(submit))
}

pub fn view_router() -> Router<App> {
    Router::new()
        .merge(crate::layout::router())
        .fallback(get(alias))
        .route("/", get(home))
        .route("/emergency", get(emergency_page))
        .route("/assets/emergency.js", get(emergency_script))
        .route("/traffic/today.json", get(traffic::today))
        .route("/assets/traffic.js", get(traffic::script))
        .route(
            crate::calendar::COPY_SCRIPT,
            get(crate::calendar::copy_script),
        )
        .route("/pages/{slug}", get(page))
        .route("/widgets/{id}", get(widget))
        .route("/blogs/{id}/posts/{post}", get(blog_post))
        .merge(crate::blog::feed_router())
        .route("/documents/{id}", get(document))
        .route("/trust/protocol.html", get(transcript::manual))
        .route("/trust/traffic.html", get(transcript::manual))
        .route(
            "/assets/deploy/examples.tar",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "application/x-tar")],
                    include_bytes!(concat!(env!("OUT_DIR"), "/examples.tar")).as_slice(),
                )
            }),
        )
        .route("/ordinances/{id}", get(ordinance_item))
        .route("/ordinances/{id}/inline", get(ordinance_section_inline))
        .route(
            "/ordinances/collections/{id}/inline",
            get(ordinance_collection_inline),
        )
        .route("/records/{id}", get(record))
        .route("/go/{kind}/{id}", get(go))
        .route("/favicon.ico", get(favicon))
        .route("/media/{digest}", get(media))
        .route("/media/{digest}/screen/{width}", get(screen_image))
        .route("/documents/{id}/original", get(original))
        .route("/search", get(search))
}

pub fn template(site: &Site, lang: &str, title: &str, route: &str, body: String) -> Html<String> {
    if !(route.starts_with("/trust")
        || route.starts_with("/search?")
        || route == "/exports"
        || route.starts_with("/documents/")
        || route.starts_with("/records/")
        || route.starts_with("/ordinances/"))
    {
        return themed_template(site, lang, title, route, body, None, true);
    }
    let home = site
        .settings
        .home
        .as_ref()
        .and_then(|id| site.pages.get(id));
    let home_url = home.map_or_else(
        || local_url("/", lang),
        |page| crate::layout::path(site, page, lang),
    );
    let body = format!(
        r#"<div class="public-utility"><p class="publisher-link"><a href="{}">← {}</a></p>{body}</div>"#,
        esc(&home_url),
        label(site, &site.settings.name, lang)
    );
    let Some(home) = home.filter(|p| p.presentation.is_some()) else {
        return themed_template(site, lang, title, route, body, None, true);
    };
    // Give language switches a route of their own. Only share the navigation,
    // never the homepage's SEO metadata, widgets or dialog scripts.
    let mut frame = Frame {
        page: home,
        utility: true,
        before: String::new(),
        after: String::new(),
    };
    let slots = BTreeMap::new();
    let render = crate::layout::Render {
        site,
        page: home,
        utility_route: Some(route),
        lang,
        slots: &slots,
    };
    for widget in home.rows.iter().flatten() {
        if let WidgetBody::Layout { block } = &widget.body
            && matches!(
                (block.region.as_str(), block.kind.as_str()),
                ("before", "header" | "navigation") | ("after", "footer")
            )
            && let Ok(html) = render.render(block, widget.placement_id())
        {
            let target = if block.region == "before" {
                &mut frame.before
            } else {
                &mut frame.after
            };
            target.push_str(&html);
        }
    }
    framed_template(site, lang, title, route, body, None, true, Some(frame))
}

fn themed_template(
    site: &Site,
    lang: &str,
    title: &str,
    route: &str,
    body: String,
    background: Option<&str>,
    utilities: bool,
) -> Html<String> {
    framed_template(site, lang, title, route, body, background, utilities, None)
}

struct Frame<'a> {
    utility: bool,
    page: &'a Page,
    before: String,
    after: String,
}

fn framed_template(
    site: &Site,
    lang: &str,
    title: &str,
    route: &str,
    body: String,
    background: Option<&str>,
    utilities: bool,
    frame: Option<Frame<'_>>,
) -> Html<String> {
    let mut colors = background.and_then(crate::design::normalized).map_or_else(String::new, |background| {
        let foreground = crate::design::ink(&background);
        format!(r#" class="themed-page" style="--content-background:{background};--content-foreground:{foreground}""#)
    });
    let font = if utilities || site.settings.active_emergency().is_some() {
        site.font_attributes(site.settings.design_language.fonts.get("site"))
    } else {
        String::new()
    };
    let mut font_links = String::new();
    for family in site.fonts.borrow().iter() {
        let _ = write!(
            font_links,
            r#"<link rel="stylesheet" href="{}" referrerpolicy="no-referrer">"#,
            esc(design::google_stylesheet(family).as_str())
        );
    }
    let mut header = String::new();
    if utilities && site.settings.languages.len() > 1 {
        let _ = write!(
            header,
            r#"<header class="public-header screen-only"><nav class="locales" aria-label="{}">"#,
            tr(lang, "Languages")
        );
        for option in &site.settings.languages {
            let _ = write!(
                header,
                "<a href=\"{}\" hreflang=\"{}\" lang=\"{}\"{}>{}</a>",
                esc(&frame.as_ref().filter(|f| !f.utility).map_or_else(
                    || local_url(route, option),
                    |frame| crate::layout::path(site, frame.page, option)
                )),
                esc(option),
                esc(option),
                if option == lang {
                    " aria-current=\"page\""
                } else {
                    ""
                },
                esc(match option.as_str() {
                    "en" => "English",
                    "es" => "Español",
                    "fr" | "fr-CA" => "Français",
                    value => value,
                })
            );
        }
        header.push_str("</nav></header>");
    }
    let (ribbon, dialog, script) = if route != "/emergency"
        && let Some(emergency) = site.settings.active_emergency()
    {
        let link = esc(&local_url("/emergency", lang));
        let ribbon = format!(
            "<a class=\"emergency-ribbon\" data-emergency-link href=\"{link}\"><strong>{}</strong><span>{}</span></a>",
            tr(lang, "Emergency · Read this"),
            label(site, &emergency.summary, lang)
        );
        let revision = site
            .settings
            .emergency_revision
            .as_deref()
            .unwrap_or("emergency");
        let start = if route == "/" {
            " data-emergency-home"
        } else {
            ""
        };
        let dialog = format!(
            r#"<dialog class="emergency-dialog" aria-modal="true" aria-labelledby="emergency-heading" data-emergency="{}"{start}>
               <div class="emergency-dialog-header row space"><h2 id="emergency-heading" tabindex="-1">{}</h2>
               <form method="dialog"><button>{}</button></form></div>
               <p>{}</p><div class="emergency-message">{}</div></dialog>"#,
            esc(revision),
            label(site, &emergency.title, lang),
            tr(lang, "Close emergency message"),
            label(site, &emergency.summary, lang),
            rich_content(site, &emergency.html, &emergency.images, lang),
        );
        (
            ribbon,
            dialog,
            "<script type=\"module\" src=\"/assets/emergency.js\"></script>",
        )
    } else {
        (String::new(), String::new(), "")
    };
    let emergency = if ribbon.is_empty() {
        String::new()
    } else {
        format!("<div class=\"emergency-bar\">{ribbon}</div>")
    };
    let (skip, footer) = if utilities || !ribbon.is_empty() {
        let skip = format!(
            "<a class=\"skip\" href=\"#main\">{}</a>",
            tr(lang, "Skip to content")
        );
        let footer = if utilities {
            let copyright = if site.settings.copyright_notice {
                format!("<span>© {}</span>", label(site, &site.settings.name, lang))
            } else {
                String::new()
            };
            format!(
                r#"<footer class="public-foot stack"><div class="row"><a href="{}">{}</a> <a href="{}">{}</a> <a href="{}">{}</a></div><div class="row">{copyright}<a href="https://sovereignty.goblinreactor.com/">{}</a></div></footer>"#,
                local_url("/exports", lang),
                tr(lang, "Public downloads"),
                local_url("/trust", lang),
                tr(lang, "Public change history"),
                local_url("/subscribe", lang),
                tr(lang, "Notifications and feeds"),
                tr(
                    lang,
                    "Built to be free on the open-source Sovereignty platform."
                )
            )
        } else {
            String::new()
        };
        (skip, footer)
    } else {
        (String::new(), String::new())
    };
    let manifest = if route == "/subscribe" {
        r#"<link rel="manifest" href="/alerts/manifest.webmanifest">"#
    } else {
        ""
    };
    let calendar_script = if site.calendar_copy.get() {
        format!(
            r#"<script type="module" src="{}"></script>"#,
            crate::calendar::COPY_SCRIPT
        )
    } else {
        String::new()
    };
    let mut head = String::new();
    if let Some(icon) = &site.settings.favicon {
        let _ = write!(
            head,
            r#"<link rel="icon" href="/media/{}">"#,
            esc(&icon.asset)
        );
    }
    let mut main_class = "public-main";
    let mut skip = skip;
    let mut footer = footer;
    let theme = &site.settings.design_language;
    let top = if frame.is_some() { r#" id="top""# } else { "" };
    let marketed = theme.sovereignty && frame.is_some();
    let ordinary = frame.as_ref().is_none_or(|f| {
        f.utility
            || f.page
                .rows
                .iter()
                .flatten()
                .any(|w| !matches!(w.body, WidgetBody::Layout { .. }))
    });
    if !marketed || ordinary || !emergency.is_empty() {
        head.push_str(r#"<link rel="stylesheet" href="/assets/site.css">"#);
    }
    if marketed {
        head.push_str(r#"<link rel="stylesheet" href="/assets/sovereignty.css">"#);
        let paper = theme
            .theme_colors
            .get("paper")
            .map_or("#f8f5ec", String::as_str);
        let _ = write!(
            head,
            r#"<meta name="theme-color" content="{}">"#,
            esc(paper)
        );
        let vars = theme
            .theme_colors
            .iter()
            .map(|(key, value)| format!("--{key}:{value};"))
            .collect::<String>();
        colors = format!(r#" data-sovereignty style="{}""#, esc(&vars));
        main_class = "wrap section";
    }
    if let Some(frame) = frame {
        head.push_str(r#"<link rel="stylesheet" href="/assets/layout.css">"#);
        if !frame.utility
            && let Some(meta) = &frame.page.presentation
        {
            let description =
                model::localized(&meta.description, lang, &site.settings.default_language).0;
            if !description.is_empty() {
                let _ = write!(
                    head,
                    r#"<meta name="description" content="{}">"#,
                    esc(description)
                );
            }
            for locale in &site.settings.languages {
                let _ = write!(
                    head,
                    r#"<link rel="alternate" hreflang="{}" href="{}">"#,
                    esc(locale),
                    esc(&crate::layout::path(site, frame.page, locale))
                );
            }
            if meta.template != "municipal" {
                main_class = if meta.template == "article" {
                    "wrap section feature-detail"
                } else {
                    "landing"
                };
                header.clear();
                footer.clear();
            }
        }
        if !frame.before.is_empty() {
            if frame.utility && !frame.before.contains("hreflang=") {
                header.push_str(&frame.before);
            } else {
                header = frame.before;
            }
        }
        if !frame.after.is_empty() {
            footer = frame.after;
        }
        if marketed {
            skip = format!(
                r##"<a class="skip-link" href="#main">{}</a>"##,
                if lang == "es" {
                    "Ir al contenido"
                } else {
                    tr(lang, "Skip to content")
                }
            );
        }
        if !frame.utility && crate::layout::nodes(frame.page).any(|b| b.modal) {
            head.push_str(r#"<script type="module" src="/assets/layout.js"></script>"#);
            let _ = write!(
                footer,
                r#"<dialog class="highlight-dialog" aria-labelledby="highlight-dialog-title" hidden><div class="dialog-heading"><h2 id="highlight-dialog-title" tabindex="-1"></h2><form method="dialog"><button type="submit" aria-label="{0}" title="{0}"><span aria-hidden="true">×</span></button></form></div><div class="dialog-copy"></div></dialog>"#,
                esc(tr(lang, "Close"))
            );
        }
    }
    let feed = esc(&local_url(crate::emergency::FEED, lang));
    Html(format!(
        r##"<!doctype html>
<html lang="{lang}" dir="{direction}"{font}>
<head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1"><title>{title}</title>{head}<link rel="alternate" type="application/atom+xml" href="{feed}">{manifest}{font_links}{script}{calendar_script}</head>
<body{top}{colors}>{skip}{header}{emergency}
<main id="main" class="{main_class}" tabindex="-1">{body}</main>
{footer}{dialog}</body></html>"##,
        lang = esc(lang),
        direction = if matches!(
            lang.split('-').next(),
            Some("ar" | "fa" | "he" | "ur" | "ps" | "yi" | "dv" | "sd")
        ) {
            "rtl"
        } else {
            "ltr"
        },
        title = esc(title),
    ))
}

pub fn tr<'a>(lang: &str, value: &'a str) -> &'a str {
    let index = match lang.split('-').next() {
        Some("es") => 0,
        Some("fr") => 1,
        _ => return value,
    };
    let choices = match value {
        "Ordinance" => ["Ordenanza", "Règlement municipal"],
        "Record" => ["Registro", "Fiche"],
        "Calendar event" => ["Evento del calendario", "Événement du calendrier"],
        "Meeting materials" => ["Documentos de reunión", "Documents de réunion"],
        "Document" => ["Documento", "Document"],
        "Open printable page" => ["Abrir página para imprimir", "Ouvrir la page imprimable"],
        "Traffic" => ["Tráfico del sitio", "Fréquentation du site"],
        "Traffic on this site" => ["Tráfico de este sitio", "Fréquentation de ce site"],
        "Traffic on" => ["Tráfico de", "Fréquentation de"],
        "Page views" => ["Vistas de páginas", "Pages consultées"],
        "Document views" => ["Fichas de documentos", "Fiches consultées"],
        "File reads" => ["Lecturas de archivos", "Lectures de fichiers"],
        "Witness" => ["Testigo", "Témoin"],
        "Earlier month" => ["Mes anterior", "Mois précédent"],
        "Later month" => ["Mes siguiente", "Mois suivant"],
        "Document traffic" => ["Tráfico de documentos", "Fréquentation des documents"],
        "Total" => ["Total", "Total"],
        "Last 7 days" => ["Últimos 7 días", "7 derniers jours"],
        "Last 30 days" => ["Últimos 30 días", "30 derniers jours"],
        "From" => ["Desde", "Du"],
        "Through" => ["Hasta", "Au"],
        "Show counts" => ["Mostrar cifras", "Afficher les totaux"],
        "All documents" => ["Todos los documentos", "Tous les documents"],
        "Document details" => ["Ficha del documento", "Fiche du document"],
        "Original file" => ["Archivo original", "Fichier original"],
        "Daily breakdown" => ["Desglose diario", "Détail par jour"],
        "Select a document title to see its daily counts." => [
            "Seleccione un título para ver sus cifras diarias.",
            "Choisissez un titre pour voir les totaux quotidiens.",
        ],
        "No published documents." => ["No hay documentos publicados.", "Aucun document publié."],
        "Choose a valid UTC date range." => [
            "Elija un intervalo de fechas UTC válido.",
            "Choisissez une période UTC valide.",
        ],
        "Document unavailable." => ["Documento no disponible.", "Document indisponible."],
        "No reported days in this period." => [
            "No hay informes en este intervalo.",
            "Aucun jour publié pour cette période.",
        ],
        "Fictional counts for published documents" => [
            "Cifras ficticias para documentos publicados",
            "Données fictives pour les documents publiés",
        ],
        "Refresh counts" => ["Actualizar cifras", "Actualiser les totaux"],
        "Today so far" => ["Hoy hasta ahora", "Aujourd’hui jusqu’à présent"],
        "Provisional" => ["Provisional", "Provisoire"],
        "Completed days" => ["Días completos", "Journées terminées"],
        "Example week · Fictional counts" => [
            "Semana de ejemplo · Cifras ficticias",
            "Semaine type · Données fictives",
        ],
        "These numbers illustrate a town’s traffic and are excluded from site totals and downloads." => {
            [
                "Estas cifras ilustran el tráfico de un municipio y se excluyen de los totales del sitio y las descargas.",
                "Ces chiffres illustrent la fréquentation d’un site municipal et sont exclus des totaux et des téléchargements.",
            ]
        }
        "Daily reports appear after midnight UTC." => [
            "Los informes diarios aparecen después de la medianoche UTC.",
            "Les rapports quotidiens paraissent après minuit UTC.",
        ],
        "Includes automated traffic. Rapid PDF ranges on one connection count as one read." => [
            "Incluye tráfico automático. Las solicitudes parciales de un PDF seguidas en una conexión cuentan como una lectura.",
            "Le trafic automatisé est inclus. Les requêtes partielles rapprochées du même PDF sur une connexion comptent pour une lecture.",
        ],
        "Daily totals by resource (CSV)" => [
            "Totales diarios por recurso (CSV)",
            "Totaux quotidiens par ressource (CSV)",
        ],
        "Pages" => ["Páginas", "Pages"],
        "Menu" => ["Menú", "Menu"],
        "Blog" => ["Blog", "Blogue"],
        "Responsible office" => ["Oficina responsable", "Service responsable"],
        "Fees" => ["Tarifas", "Frais"],
        "What you need" => ["Qué necesita", "Ce qu’il vous faut"],
        "Steps" => ["Pasos", "Étapes"],
        "Apply or get help" => [
            "Solicitar el servicio u obtener ayuda",
            "Faire une demande ou obtenir de l’aide",
        ],
        "Past articles" => ["Artículos anteriores", "Articles précédents"],
        "No articles yet" => ["Aún no hay artículos", "Aucun article pour le moment"],
        "Log in" => ["Iniciar sesión", "Se connecter"],
        "Create an account" => ["Crear una cuenta", "Créer un compte"],
        "Email address" => ["Dirección de correo electrónico", "Adresse courriel"],
        "Password" => ["Contraseña", "Mot de passe"],
        "Confirm password" => ["Confirmar contraseña", "Confirmer le mot de passe"],
        "Passwords do not match" => [
            "Las contraseñas no coinciden",
            "Les mots de passe ne correspondent pas",
        ],
        "Use a password of at least 12 characters" => [
            "Use una contraseña de al menos 12 caracteres",
            "Utilisez un mot de passe de 12 caractères ou plus",
        ],
        "Set password" => ["Establecer contraseña", "Définir le mot de passe"],
        "Forgot your password?" => ["¿Olvidó su contraseña?", "Mot de passe oublié?"],
        "Recover your password" => ["Recuperar su contraseña", "Récupérer votre mot de passe"],
        "Create a citizen account" => ["Crear una cuenta ciudadana", "Créer un compte citoyen"],
        "Email me a link" => ["Enviarme un enlace", "M’envoyer un lien"],
        "Check your email" => ["Revise su correo", "Vérifiez votre boîte courriel"],
        "Citizen account email is currently unavailable." => [
            "El correo para cuentas ciudadanas no está disponible en este momento.",
            "L’envoi de courriels pour les comptes citoyens est actuellement indisponible.",
        ],
        "If your address is eligible, you’ll receive a link to continue." => [
            "Si su dirección cumple los requisitos, recibirá un enlace para continuar.",
            "Si votre adresse est admissible, vous recevrez un lien pour continuer.",
        ],
        "Invalid email or password. Verify your email before logging in." => [
            "El correo o la contraseña no son válidos. Verifique su correo antes de iniciar sesión.",
            "Adresse courriel ou mot de passe invalide. Vérifiez votre adresse avant de vous connecter.",
        ],
        "Set a new password" => [
            "Establecer una nueva contraseña",
            "Définir un nouveau mot de passe",
        ],
        "Verify email and set your password" => [
            "Verificar el correo y establecer una contraseña",
            "Vérifier l’adresse courriel et définir un mot de passe",
        ],
        "Citizen account" => ["Cuenta ciudadana", "Compte citoyen"],
        "Log out" => ["Cerrar sesión", "Se déconnecter"],
        "Your transcript suggestions" => [
            "Sus sugerencias de transcripción",
            "Vos suggestions de transcription",
        ],
        "View proposed text" => ["Ver el texto propuesto", "Voir le texte proposé"],
        "Proposed transcript" => ["Transcripción propuesta", "Transcription proposée"],
        "Current published transcript" => [
            "Transcripción publicada actualmente",
            "Transcription actuellement publiée",
        ],
        "Send suggestion to the clerk" => [
            "Enviar sugerencia a la secretaría municipal",
            "Envoyer la suggestion au greffe",
        ],
        "Revise your transcript suggestion" => [
            "Revisar su sugerencia de transcripción",
            "Réviser votre suggestion de transcription",
        ],
        "Send revised suggestion" => [
            "Enviar sugerencia revisada",
            "Envoyer la suggestion révisée",
        ],
        "Resolve conflict" => ["Resolver conflicto", "Résoudre le conflit"],
        "Revise suggestion" => ["Revisar sugerencia", "Réviser la suggestion"],
        "Retract suggestion" => ["Retirar sugerencia", "Retirer la suggestion"],
        "Awaiting review" => ["Pendiente de revisión", "En attente de révision"],
        "Accepted" => ["Aceptada", "Acceptée"],
        "Declined" => ["Rechazada", "Refusée"],
        "Retracted" => ["Retirada", "Retirée"],
        "Conflict" => ["Conflicto", "Conflit"],
        "Suggest a transcript edit" => [
            "Sugerir una corrección de la transcripción",
            "Proposer une correction de la transcription",
        ],
        "Calendar" => ["Calendario", "Calendrier"],
        "List" => ["Lista", "Liste"],
        "Month" => ["Mes", "Mois"],
        "Today" => ["Hoy", "Aujourd’hui"],
        "Previous month" => ["Mes anterior", "Mois précédent"],
        "Next month" => ["Mes siguiente", "Mois suivant"],
        "All day" => ["Todo el día", "Toute la journée"],
        "No events this month" => ["No hay eventos este mes", "Aucun événement ce mois-ci"],
        "Emergency alerts" => ["Alertas de emergencia", "Alertes d’urgence"],
        "Emergency update" => ["Actualización de emergencia", "Mise à jour de l’alerte"],
        "All clear" => ["Fin de la alerta", "Fin de l’alerte"],
        "Emergency alert expired" => ["Alerta de emergencia vencida", "Alerte d’urgence expirée"],
        "This emergency alert reached its scheduled expiration. Check with the municipality for current instructions." => {
            [
                "Esta alerta de emergencia llegó a su vencimiento programado. Consulta al municipio para conocer las instrucciones vigentes.",
                "Cette alerte d’urgence est arrivée à échéance. Consultez la municipalité pour connaître les consignes en vigueur.",
            ]
        }
        "The municipality has ended this emergency alert." => [
            "El municipio ha dado por terminada esta alerta de emergencia.",
            "La municipalité a levé cette alerte d’urgence.",
        ],
        "Notifications and feeds" => ["Notificaciones y fuentes", "Notifications et flux"],
        "Public feeds" => ["Fuentes públicas", "Flux publics"],
        "Municipal news" => ["Noticias municipales", "Actualités municipales"],
        "Public meetings" => ["Reuniones públicas", "Séances publiques"],
        "Cancelled" => ["Cancelada", "Annulée"],
        "Changed items" => ["Elementos modificados", "Éléments modifiés"],
        "New publications" => ["Nuevas publicaciones", "Nouvelles publications"],
        "Emergency browser notifications" => [
            "Notificaciones de emergencia del navegador",
            "Notifications d’urgence du navigateur",
        ],
        "Opt in to receive municipal emergency alerts even when the site is closed." => [
            "Activa las alertas municipales de emergencia, incluso con el sitio cerrado.",
            "Activez les alertes municipales d’urgence, même lorsque le site est fermé.",
        ],
        "Enable emergency notifications" => [
            "Activar notificaciones de emergencia",
            "Activer les notifications d’urgence",
        ],
        "Turn off emergency notifications" => [
            "Desactivar notificaciones de emergencia",
            "Désactiver les notifications d’urgence",
        ],
        "Emergency notifications are on." => [
            "Las notificaciones de emergencia están activadas.",
            "Les notifications d’urgence sont activées.",
        ],
        "Emergency notifications are off." => [
            "Las notificaciones de emergencia están desactivadas.",
            "Les notifications d’urgence sont désactivées.",
        ],
        "This browser does not support Web Push here." => [
            "Este navegador no admite notificaciones push aquí.",
            "Ce navigateur ne prend pas en charge les notifications push ici.",
        ],
        "On iPhone or iPad, add this site to your Home Screen and open it from there to enable notifications." => {
            [
                "En iPhone o iPad, añade el sitio a tu pantalla de inicio y ábrelo desde allí para activar las notificaciones.",
                "Sur iPhone ou iPad, ajoutez ce site à votre écran d’accueil et ouvrez-le de là pour activer les notifications.",
            ]
        }
        "Could not change notification preferences. Try again." => [
            "No se pudieron cambiar las preferencias. Inténtalo de nuevo.",
            "Impossible de modifier les préférences. Réessayez.",
        ],
        "Your browser is blocking notifications for this site." => [
            "Tu navegador bloquea las notificaciones de este sitio.",
            "Votre navigateur bloque les notifications de ce site.",
        ],
        "This site has not enabled browser push notifications." => [
            "Este sitio no tiene activadas las notificaciones push.",
            "Ce site n’a pas activé les notifications push.",
        ],
        "Continue to follow your local emergency notification service." => [
            "Sigue consultando el servicio local de avisos de emergencia.",
            "Continuez à suivre le service local d’alerte d’urgence.",
        ],
        "Calendar time zone" => [
            "Zona horaria del calendario",
            "Fuseau horaire du calendrier",
        ],
        "Calendar subscription (.ics)" => [
            "Suscripción al calendario (.ics)",
            "Abonnement au calendrier (.ics)",
        ],
        "Copy URL" => ["Copiar URL", "Copier l’URL"],
        "Calendar URL copied." => [
            "Se copió la URL del calendario.",
            "L’URL du calendrier a été copiée.",
        ],
        "Could not copy. Copy the subscription link manually." => [
            "No se pudo copiar. Copia el enlace de suscripción manualmente.",
            "Impossible de copier. Copiez le lien d’abonnement manuellement.",
        ],
        "How to subscribe" => ["Cómo suscribirse", "Comment s’abonner"],
        "Copy the calendar subscription link and add it by URL in your calendar app. In Google Calendar on a computer, choose Other calendars, then From URL. Your calendar app decides when to check for updates." => {
            [
                "Copia el enlace de suscripción y agrégalo por URL en tu aplicación de calendario. En Google Calendar desde un ordenador, elige Otros calendarios y después Desde URL. Tu aplicación decide cuándo buscar actualizaciones.",
                "Copiez le lien d’abonnement et ajoutez-le par URL dans votre application de calendrier. Dans Google Agenda sur ordinateur, choisissez Autres agendas, puis À partir de l’URL. Votre application décide quand rechercher les mises à jour.",
            ]
        }
        "Menu spacer" => ["Espacio flexible del menú", "Espace flexible du menu"],
        "Banner height" => ["Altura del encabezado", "Hauteur du bandeau"],
        "Skip to content" => ["Saltar al contenido", "Aller au contenu"],
        "Close" => ["Cerrar", "Fermer"],
        "Languages" => ["Idiomas", "Langues"],
        "Search" => ["Buscar", "Rechercher"],
        "Public downloads" => ["Descargas públicas", "Téléchargements publics"],
        "Built to be free on the open-source Sovereignty platform." => [
            "Creado para ser libre en la plataforma de código abierto Sovereignty.",
            "Conçu pour être libre sur la plateforme open source Sovereignty.",
        ],
        "Open" => ["Abrir", "Ouvrir"],
        "Date" => ["Fecha", "Date"],
        "Date and time (local)" => ["Fecha y hora (local)", "Date et heure (locales)"],
        "Title" => ["Título", "Titre"],
        "No results" => ["Sin resultados", "Aucun résultat"],
        "Documents" => ["Documentos", "Documents"],
        "Records" => ["Registros", "Registres"],
        "Section" => ["Sección", "Section"],
        "Sections" => ["Secciones", "Sections"],
        "Subsections" => ["Subsecciones", "Sous-sections"],
        "Read all sections on one page" => [
            "Leer todas las secciones en una sola página",
            "Lire toutes les sections sur une seule page",
        ],
        "Read this section on one page" => [
            "Leer esta sección en una sola página",
            "Lire cette section sur une seule page",
        ],
        "Browse sections" => ["Explorar las secciones", "Parcourir les sections"],
        "Return to the section outline" => [
            "Volver al índice de esta sección",
            "Revenir au sommaire de cette section",
        ],
        "Ordinance contents" => [
            "Contenido de la ordenanza",
            "Table des matières du règlement",
        ],
        "Ordinances" => ["Ordenanzas", "Règlements municipaux"],
        "Public change history" => [
            "Historial público de cambios",
            "Historique public des modifications",
        ],
        "Download" => ["Descargar", "Télécharger"],
        "Download original" => ["Descargar el original", "Télécharger l’original"],
        "Entire site JSON" => ["Sitio completo (JSON)", "Site complet (JSON)"],
        "Entire site XML" => ["Sitio completo (XML)", "Site complet (XML)"],
        "Schema and field definitions" => [
            "Esquema y definición de los campos",
            "Schéma et définition des champs",
        ],
        "Download current site (JSON)" => [
            "Descargar el sitio actual (JSON)",
            "Télécharger le site actuel (JSON)",
        ],
        "Download current site (XML)" => [
            "Descargar el sitio actual (XML)",
            "Télécharger le site actuel (XML)",
        ],
        "Review changes published on this municipal website." => [
            "Consulta los cambios publicados en este sitio web municipal.",
            "Consultez les modifications publiées sur ce site municipal.",
        ],
        "Independent verification" => ["Verificación independiente", "Vérification indépendante"],
        "Municipal key fingerprint" => [
            "Huella de la clave municipal",
            "Empreinte de la clé municipale",
        ],
        "Confirm this fingerprint through a separate municipal channel before trusting it." => [
            "Confirma esta huella por otro canal oficial del municipio antes de confiar en ella.",
            "Confirmez cette empreinte par un autre canal officiel de la ville avant de lui faire confiance.",
        ],
        "Witnesses retain and verify signed checkpoints from this site independently. A checkpoint authenticates the history it covers. It cannot establish whether every real-world event was recorded." => {
            [
                "Los testigos conservan y verifican por su cuenta los puntos de control firmados de este sitio. Cada punto de control autentica el historial que abarca. No permite saber si se registraron todos los hechos.",
                "Les témoins conservent et vérifient de manière indépendante les points de contrôle signés de ce site. Chaque point de contrôle authentifie l’historique qu’il couvre. Il ne permet pas de savoir si tous les faits ont été consignés.",
            ]
        }
        "Witness collection is optional for this installation." => [
            "La recopilación por testigos es opcional en este sitio.",
            "La collecte par les témoins est facultative pour ce site.",
        ],
        "Signed audit head" => [
            "Último punto de auditoría firmado",
            "Dernier point d’audit signé",
        ],
        "Genesis record" => ["Registro inicial", "Enregistrement initial"],
        "Download signed history" => [
            "Descargar el historial firmado",
            "Télécharger l’historique signé",
        ],
        "Municipal staff" => ["Personal municipal", "Personnel municipal"],
        "Prepared by" => ["Preparado por", "Préparé par"],
        "Approved by" => ["Aprobado por", "Approuvé par"],
        "Published" => ["Publicación", "Publication"],
        "Removed" => ["Retirada", "Retrait"],
        "Updated" => ["Actualización", "Mise à jour"],
        "Activated" => ["Activación", "Activation"],
        "Ended" => ["Fin", "Fin"],
        "virtual host" => ["Host virtual", "Hôte virtuel"],
        "site settings" => ["Configuración del sitio", "Paramètres du site"],
        "the emergency message" => ["Aviso de emergencia", "Avis d’urgence"],
        "page" => ["Página", "Page"],
        "document" => ["Documento", "Document"],
        "record" => ["Registro", "Enregistrement"],
        "ordinance item" => ["Disposición de una ordenanza", "Disposition d’un règlement"],
        "No published changes on this page." => [
            "No hay cambios publicados en esta página.",
            "Aucune modification publiée sur cette page.",
        ],
        "Older changes" => ["Cambios anteriores", "Modifications antérieures"],
        "Internal link" => ["Enlace interno", "Lien interne"],
        "Metadata or other languages" => {
            ["Metadatos u otros idiomas", "Métadonnées ou autres langues"]
        }
        "same account" => ["misma cuenta", "même compte"],
        "Amended" => ["Modificación", "Modification"],
        "View current page" => ["Ver la página actual", "Voir la page actuelle"],
        "View current version" => ["Ver la versión actual", "Voir la version actuelle"],
        "View changes" => ["Ver los cambios", "Voir les modifications"],
        "Technical details" => ["Detalles técnicos", "Détails techniques"],
        "Publication" => ["Publicación", "Publication"],
        "Revision" => ["Revisión", "Révision"],
        "Object type" => ["Tipo de objeto", "Type d’objet"],
        "Object identifier" => ["Identificador del objeto", "Identifiant de l’objet"],
        "Withdrawn resource" => ["Recurso retirado", "Ressource retirée"],
        "Verify current document" => [
            "Verificar el documento actual",
            "Vérifier le document actuel",
        ],
        "Homepage" => ["Página de inicio", "Page d’accueil"],
        "Page address" => ["Dirección de la página", "Adresse de la page"],
        "Description" => ["Descripción", "Description"],
        "Image" => ["Imagen", "Image"],
        "Favicon" => ["Icono del sitio", "Icône du site"],
        "Alternative text" => ["Texto alternativo", "Texte de remplacement"],
        "Transcription" => ["Transcripción", "Transcription"],
        "Position" => ["Posición", "Position"],
        "Record field" => ["Campo del registro", "Champ de la fiche"],
        "File" => ["Archivo", "Fichier"],
        "Document file" => ["Archivo del documento", "Fichier du document"],
        "Link text" => ["Texto del enlace", "Texte du lien"],
        "Link destination" => ["Destino del enlace", "Destination du lien"],
        "Page section" => ["Sección de la página", "Section de page"],
        "Heading" => ["Encabezado", "Titre de section"],
        "Paragraph" => ["Párrafo", "Paragraphe"],
        "Accessible name" => ["Nombre accesible", "Nom accessible"],
        "Unchanged content" => ["Contenido sin cambios", "Contenu inchangé"],
        "Changed regions" => ["Secciones modificadas", "Passages modifiés"],
        "Show changes first" => [
            "Mostrar primero los cambios",
            "Afficher les modifications en premier",
        ],
        "Show complete comparison" => [
            "Mostrar la comparación completa",
            "Afficher la comparaison complète",
        ],
        "No visible change in this language. See the technical comparison for other changes." => [
            "No hay cambios visibles en este idioma. Consulte la comparación técnica para ver otros cambios.",
            "Aucune modification visible dans cette langue. Consultez la comparaison technique pour voir les autres changements.",
        ],
        "Jump to first change" => ["Ir al primer cambio", "Aller à la première modification"],
        "Change" => ["Cambio", "Modification"],
        "Large comparison. The entire changed span is shown as one replacement." => [
            "Comparación extensa. Todo el tramo modificado se muestra como una sola sustitución.",
            "Comparaison volumineuse. Tout le passage modifié est présenté en un seul remplacement.",
        ],
        "Reordered content" => ["Contenido reordenado", "Contenu réorganisé"],
        "Addition" => ["Adición", "Ajout"],
        "Removal" => ["Eliminación", "Suppression"],
        "Document replaced" => ["Documento reemplazado", "Document remplacé"],
        "Edit" => ["Edición", "Révision"],
        "Previous change" => ["Cambio anterior", "Modification précédente"],
        "Next change" => ["Cambio siguiente", "Modification suivante"],
        "Technical comparison" => ["Comparación técnica", "Comparaison technique"],
        "The publisher could not verify the checkpoint. Check the key, signature and event digest independently." => {
            [
                "El editor no pudo verificar el punto de control. Compruebe la clave, la firma y el resumen del evento por su cuenta.",
                "L’éditeur n’a pas pu vérifier le point de contrôle. Vérifiez vous-même la clé, la signature et l’empreinte de l’événement.",
            ]
        }
        "Signing disabled." => ["Firma desactivada.", "Signature désactivée."],
        "There are no signed checkpoints for this site." => [
            "Este sitio no tiene puntos de control firmados.",
            "Ce site n’a aucun point de contrôle signé.",
        ],
        "Operator of the publisher’s own witness" => [
            "Operador del testigo propio del editor",
            "Responsable du témoin de l’éditeur",
        ],
        "Signing enabled" => ["Firma activada", "Signature activée"],
        "Signing began" => ["Inicio de la firma", "Début de la signature"],
        "Earlier publications predate signing and are outside its coverage." => [
            "Las publicaciones anteriores al inicio de la firma quedan fuera de su cobertura.",
            "La signature ne couvre pas les publications antérieures à son activation.",
        ],
        "Latest checkpoint" => ["Último punto de control", "Dernier point de contrôle"],
        "Signature checked by this publisher at" => [
            "Firma verificada por este editor el",
            "Signature vérifiée par cet éditeur le",
        ],
        "Public key and verification files" => [
            "Clave pública y archivos de verificación",
            "Clé publique et fichiers de vérification",
        ],
        "Event digest" => ["Resumen del evento", "Empreinte de l’événement"],
        "Publication integrity" => [
            "Integridad de las publicaciones",
            "Intégrité des publications",
        ],
        "Publication times come from the publisher. A signature alone cannot establish when a witness saw a publication." => {
            [
                "El editor indica la hora de publicación. La firma por sí sola no establece cuándo un testigo vio la publicación.",
                "L’heure de publication est fournie par l’éditeur. La signature seule ne permet pas de savoir quand un témoin a vu la publication.",
            ]
        }
        "Independent observation is unknown. Witnesses can keep their own records without reporting back." => {
            [
                "Se desconoce si hubo observación independiente. Los testigos pueden conservar sus propios registros sin informar al editor.",
                "On ignore si des témoins indépendants ont observé la publication. Ils peuvent conserver leurs propres dossiers sans en aviser l’éditeur.",
            ]
        }
        "Verify this publication independently" => [
            "Verificar esta publicación de forma independiente",
            "Vérifier cette publication de façon indépendante",
        ],
        "For signed sites, use Rust and OpenSSL with ML-DSA-87 support. Review the source before building. Replace HOST with the site host. Obtain the municipality ID, chain ID and key fingerprint from the signed head and confirm them separately. Use a new local database. No account is required." => {
            [
                "Para sitios con firma, use Rust y OpenSSL con soporte para ML-DSA-87. Revise el código fuente antes de compilarlo. Sustituya HOST por el nombre del servidor. Obtenga de la cabecera firmada los identificadores del municipio y de la cadena y la huella de la clave. Confírmelos por otro medio. Use una base de datos local nueva. No necesita una cuenta.",
                "Pour les sites qui signent leurs publications, utilisez Rust et OpenSSL avec prise en charge de ML-DSA-87. Examinez le code source avant de le compiler. Remplacez HOST par le nom d’hôte du site. Relevez les identifiants de la municipalité et de la chaîne ainsi que l’empreinte de la clé dans l’en-tête signé. Confirmez-les par une autre voie. Utilisez une nouvelle base de données locale. Aucun compte requis.",
            ]
        }
        "Use the checkpoint number for SEQUENCE. Compare the digest with your own copy. A local signature check cannot establish independent observation or the completeness of the historical record." => {
            [
                "Sustituya SEQUENCE por el número del punto de control. Compare el resumen con su copia. Verificar la firma localmente no demuestra que hubo observación independiente ni que el historial esté completo.",
                "Remplacez SEQUENCE par le numéro du point de contrôle. Comparez l’empreinte avec votre copie. Une vérification locale de la signature ne prouve ni l’observation indépendante ni l’exhaustivité de l’historique.",
            ]
        }
        "Audit protocol (English)" => [
            "Protocolo de auditoría (inglés)",
            "Protocole d’audit (anglais)",
        ],
        "Download matching witness source (TAR)" => [
            "Descargar el código fuente del testigo para esta versión (TAR)",
            "Télécharger le code source du témoin pour cette version (TAR)",
        ],
        "Witness software" => ["Software de testigo", "Logiciel témoin"],
        "Unsigned publication" => ["Publicación sin firma", "Publication non signée"],
        "Signed publication" => ["Publicación firmada", "Publication signée"],
        "Signature references" => ["Referencias de la firma", "Références de signature"],
        "Signed checkpoint" => ["Punto de control firmado", "Point de contrôle signé"],
        "Audit event" => ["Evento de auditoría", "Événement d’audit"],
        "View change" => ["Ver el cambio", "Voir la modification"],
        "Published change" => ["Cambio publicado", "Modification publiée"],
        "Before" => ["Antes", "Avant"],
        "After" => ["Después", "Après"],
        "Page background" => ["Fondo de página", "Arrière-plan de la page"],
        "No text changed in this language." => [
            "No cambió el texto en este idioma.",
            "Le texte dans cette langue est inchangé.",
        ],
        "No published content." => ["No hay contenido publicado.", "Aucun contenu publié."],
        "The contents of this record are no longer publicly available." => [
            "El contenido de este registro ya no está disponible al público.",
            "Le contenu de ce document n’est plus accessible au public.",
        ],
        "Download this version" => ["Descargar esta versión", "Télécharger cette version"],
        "Removed text" => ["Texto eliminado", "Texte supprimé"],
        "Added text" => ["Texto añadido", "Texte ajouté"],
        "Verify this document" => ["Verificar este documento", "Vérifier ce document"],
        "Verification bundle (JSON)" => [
            "Paquete de verificación (JSON)",
            "Dossier de vérification (JSON)",
        ],
        "Canonical manifest (CBOR)" => ["Manifiesto canónico (CBOR)", "Manifeste canonique (CBOR)"],
        "Detached ML-DSA-87 signature" => {
            ["Firma ML-DSA-87 separada", "Signature ML-DSA-87 détachée"]
        }
        "Municipal public key" => ["Clave pública municipal", "Clé publique municipale"],
        "Readable text" => ["Versión en texto legible", "Version en texte lisible"],
        "Image transcription" => ["Transcripción de la imagen", "Transcription de l’image"],
        "Yes" => ["Sí", "Oui"],
        "No" => ["No", "Non"],
        "Submit" => ["Enviar", "Envoyer"],
        "Received" => ["Recibido", "Reçu"],
        "Search documents" => ["Buscar documentos", "Rechercher des documents"],
        "Search this widget" => [
            "Buscar en este componente",
            "Rechercher dans cette rubrique",
        ],
        "Emergency · Read this" => ["Emergencia · Leer aviso", "Urgence · Lire l’avis"],
        "Close emergency message" => ["Cerrar el aviso de emergencia", "Fermer l’avis d’urgence"],
        "Weather" => ["Pronóstico del tiempo", "Météo"],
        "Forecast unavailable" => ["Pronóstico no disponible", "Prévisions indisponibles"],
        "Last available forecast. An update is pending." => [
            "Último pronóstico disponible. La actualización está pendiente.",
            "Dernières prévisions disponibles. Une mise à jour est en attente.",
        ],
        "Forecast issued" => ["Pronóstico emitido", "Prévisions émises"],
        _ => return value,
    };
    choices[index]
}

async fn emergency_script() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        include_str!("../assets/emergency.js"),
    )
}

async fn emergency_page(app: App, Query(query): Query<Search>) -> Web<Html<String>> {
    let site = Site::for_store(&app.store.read()?, &app.store)?;
    let message = site
        .settings
        .active_emergency()
        .ok_or_else(|| Error::missing("There is no active emergency message"))?;
    let lang = site.lang(query.lang.as_deref());
    let (title, _) = model::localized(&message.title, lang, &site.settings.default_language);
    let body = format!(
        "<article class=\"panel\"><h1>{}</h1><p>{}</p><div class=\"emergency-message\">{}</div></article>",
        label(&site, &message.title, lang),
        label(&site, &message.summary, lang),
        rich_content(&site, &message.html, &message.images, lang),
    );
    Ok(template(&site, lang, title, "/emergency", body))
}

pub(crate) fn rich_content(
    site: &Site,
    html: &model::Text,
    images: &[model::ImageUse],
    lang: &str,
) -> String {
    let mut out = localized_html(site, html, lang);
    for image in images {
        let (value, _) = model::localized(
            &image.accessibility.transcription,
            lang,
            &site.settings.default_language,
        );
        if !value.is_empty() {
            let _ = write!(
                out,
                "<details><summary>{}</summary>{}</details>",
                tr(lang, "Image transcription"),
                lines(value)
            );
        }
    }
    out
}

fn weather_html(conn: &Connection, zip: &str, lang: &str) -> Result<String> {
    let mut out = format!("<p>ZIP {}</p>", esc(zip));
    let reading = crate::weather::cached(conn, zip, chrono::Utc::now().timestamp())?;
    if let Some((report, stale)) = reading {
        if stale {
            let _ = write!(
                out,
                "<p class=\"notice\">{}</p>",
                tr(lang, "Last available forecast. An update is pending.")
            );
        }
        let timestamp = report.updated.to_rfc3339();
        let temperature = report.temperature.map_or_else(String::new, |value| {
            format!(" · {value}°{}", esc(&report.unit))
        });
        let _ = write!(
            out,
            "<p lang=\"en\"><strong>{}</strong>{temperature} · {}</p><p lang=\"en\">{}</p><p class=\"muted\">{} <time datetime=\"{}\">{}</time></p>",
            esc(&report.title),
            esc(&report.summary),
            esc(&report.details),
            tr(lang, "Forecast issued"),
            esc(&timestamp),
            esc(&report.updated.format("%Y-%m-%d %H:%M %:z").to_string()),
        );
    } else {
        let _ = write!(out, "<p>{}</p>", tr(lang, "Forecast unavailable"));
    }
    out.push_str("<p class=\"muted\"><a lang=\"en\" href=\"https://www.weather.gov/\">National Weather Service</a></p>");
    Ok(out)
}

async fn alias(app: App, uri: Uri, Query(query): Query<PageQuery>) -> Web<Response> {
    let path = uri.path();
    if path.starts_with("/sitemap-") && path.ends_with(".xml") {
        return crate::publication::sitemap_part(app, path[1..].to_owned()).await;
    }
    if !path.ends_with(".html") {
        return Err(Error::missing("Page not found"));
    }
    let mut conn = app.store.read()?;
    let tx = conn.transaction().map_err(anyhow::Error::from)?;
    let site = Site::for_request(&tx, &app)?;
    for (id, page) in &site.pages {
        if let Some(meta) = &page.presentation
            && let Some((lang, _)) = meta.paths.iter().find(|(_, p)| *p == path)
        {
            return page_html(&tx, &site, page, site.lang(Some(lang)), path, &query)
                .map(|html| traffic::mark(html, id, "page"));
        }
    }
    Err(Error::missing("Page not found"))
}

async fn home(app: App, Query(query): Query<PageQuery>) -> Web<Response> {
    let mut conn = app.store.read()?;
    let tx = conn.transaction().map_err(anyhow::Error::from)?;
    let site = Site::for_request(&tx, &app)?;
    let lang = site.lang(query.lang.as_deref());
    let Some((id, page)) = site
        .settings
        .home
        .as_ref()
        .and_then(|id| site.pages.get_key_value(id))
    else {
        return Ok(
            themed_template(&site, lang, "Home", "/", String::new(), None, false).into_response(),
        );
    };
    page_html(&tx, &site, page, lang, "/", &query).map(|html| traffic::mark(html, id, "page"))
}

async fn page(
    app: App,
    Path(slug): Path<String>,
    Query(query): Query<PageQuery>,
    uri: Uri,
) -> Web<Response> {
    let mut conn = app.store.read()?;
    let tx = conn.transaction().map_err(anyhow::Error::from)?;
    let site = Site::for_request(&tx, &app)?;
    let (id, page) = site
        .pages
        .iter()
        .find(|(_, page)| page.slug == slug)
        .ok_or_else(|| Error::missing("Page not found"))?;
    if site.settings.home.as_ref() == Some(id) {
        let target = uri
            .query()
            .map_or_else(|| "/".into(), |query| format!("/?{query}"));
        return Ok(Redirect::permanent(&target).into_response());
    }
    let lang = site.lang(query.lang.as_deref());
    page_html(&tx, &site, page, lang, &format!("/pages/{slug}"), &query)
        .map(|html| traffic::mark(html, id, "page"))
}

fn page_html(
    conn: &Connection,
    site: &Site,
    page: &Page,
    lang: &str,
    path: &str,
    query: &PageQuery,
) -> Web<Response> {
    let rendered = |html: Html<String>| {
        crate::validators::widgets(html.into_response(), page.rows.iter().flatten())
    };
    let (title, _) = model::localized(&page.title, lang, &site.settings.default_language);
    if page.presentation.is_some()
        || site.settings.design_language.sovereignty
        || crate::layout::nodes(page).next().is_some()
    {
        let mut frame = Frame {
            utility: false,
            page,
            before: String::new(),
            after: String::new(),
        };
        let mut body = String::new();
        let mut slots = BTreeMap::new();
        let placed: BTreeSet<_> = crate::layout::nodes(page)
            .filter(|b| b.kind == "widget")
            .map(|b| b.target.as_str())
            .collect();
        for widget in page
            .rows
            .iter()
            .flatten()
            .filter(|w| !matches!(w.body, WidgetBody::Layout { .. }))
        {
            let content = widget_html(conn, site, widget, lang, query, false)?;
            let id = widget.placement_id();
            let html = if content.is_empty() {
                String::new()
            } else {
                format!(
                    r#"<section class="layout-widget" id="widget-{id}"{}>{content}</section>"#,
                    site.font(widget)
                )
            };
            slots.insert(id.to_owned(), html);
        }
        let render = crate::layout::Render {
            utility_route: None,
            site,
            page,
            lang,
            slots: &slots,
        };
        let has_heading = crate::layout::nodes(page).any(|n| n.kind == "title");
        if !has_heading {
            let _ = write!(body, r#"<h1 class="visually-hidden">{}</h1>"#, esc(title));
        }
        for row in &page.rows {
            let mut parts = Vec::new();
            for widget in row {
                let id = widget.placement_id();
                if let WidgetBody::Layout { block } = &widget.body {
                    let mut html = render.render(block, id)?;
                    let font = site.font(widget);
                    if !font.is_empty() {
                        html = format!(r#"<div class="layout-font"{font}>{html}</div>"#);
                    }
                    match block.region.as_str() {
                        "before" => frame.before.push_str(&html),
                        "after" => frame.after.push_str(&html),
                        _ => parts.push(html),
                    }
                } else if !placed.contains(id)
                    && let Some(html) = slots.get(id)
                {
                    parts.push(html.clone());
                }
            }
            if parts.len() > 1 {
                let _ = write!(
                    body,
                    r#"<div data-columns style="--tracks:repeat({},minmax(0,1fr))">{}</div>"#,
                    parts.len(),
                    parts.concat()
                );
            } else {
                body.push_str(&parts.concat());
            }
        }
        return Ok(rendered(framed_template(
            site,
            lang,
            title,
            path,
            body,
            page.background.as_deref(),
            true,
            Some(frame),
        )));
    }
    let mut banners = String::new();
    let mut rows = String::new();
    for row in &page.rows {
        let mut sections = String::new();
        for widget in row {
            let content = widget_html(conn, site, widget, lang, query, false)?;
            if content.is_empty() {
                continue;
            }
            let (out, class) = match widget.body {
                WidgetBody::Banner { .. } => (&mut banners, "page-banner"),
                WidgetBody::Notice { .. } => (&mut sections, "panel notice"),
                _ => (&mut sections, "panel"),
            };
            let _ = write!(
                out,
                r#"<section class="{class}" id="widget-{}" tabindex="-1"{}>{content}</section>"#,
                widget.placement_id(),
                site.font(widget)
            );
        }
        if !sections.is_empty() {
            let _ = write!(rows, r#"<div class="layout-row">{sections}</div>"#);
        }
    }
    let utilities = !banners.is_empty() || !rows.is_empty();
    let body = if utilities {
        format!(
            r#"<h1 class="visually-hidden">{}</h1><div class="public-widgets">{banners}{rows}</div>"#,
            label(site, &page.title, lang)
        )
    } else {
        String::new()
    };
    Ok(rendered(themed_template(
        site,
        lang,
        title,
        path,
        body,
        page.background.as_deref(),
        utilities,
    )))
}

async fn widget(app: App, Path(id): Path<String>, Query(query): Query<PageQuery>) -> Web<Response> {
    let mut conn = app.store.read()?;
    let tx = conn.transaction().map_err(anyhow::Error::from)?;
    let site = Site::for_request(&tx, &app)?;
    let (page, widget) = site
        .widget_with_page(&id)
        .ok_or_else(|| Error::missing("Widget not found"))?;
    let lang = site.lang(query.lang.as_deref());
    if matches!(widget.body, WidgetBody::Layout { .. }) {
        return page_html(&tx, &site, page, lang, &format!("/widgets/{id}"), &query);
    }
    let (title, _) = model::localized(&widget.title, lang, &site.settings.default_language);
    let title = if title.is_empty() {
        widget.body.kind()
    } else {
        title
    };
    let named;
    let title = if matches!(widget.body, WidgetBody::Traffic { .. }) {
        named = traffic_title(&site, widget, lang);
        named.as_str()
    } else {
        title
    };
    let html = widget_html(&tx, &site, widget, lang, &query, true)?;
    Ok(crate::validators::widgets(
        themed_template(
            &site,
            lang,
            title,
            &format!("/widgets/{id}"),
            format!(
                "<div{}><h1>{}</h1><div class=\"panel\">{html}</div></div>",
                site.font(widget),
                esc(title)
            ),
            page.background.as_deref(),
            true,
        )
        .into_response(),
        std::iter::once(widget),
    ))
}

async fn blog_post(
    app: App,
    Path((id, post)): Path<(String, String)>,
    Query(query): Query<Search>,
) -> Web<Html<String>> {
    let site = Site::for_store(&app.store.read()?, &app.store)?;
    let (page, widget) = site
        .widget_with_page(&id)
        .ok_or_else(|| Error::missing("Blog not found"))?;
    let WidgetBody::Blog { posts } = &widget.body else {
        return Err(Error::missing("Blog not found"));
    };
    let post = posts
        .iter()
        .find(|item| item.id == post)
        .ok_or_else(|| Error::missing("Blog post not found"))?;
    let lang = site.lang(query.lang.as_deref());
    let (title, _) = model::localized(&post.title, lang, &site.settings.default_language);
    let blog_title = label(&site, &widget.title, lang);
    let blog_title = if blog_title.is_empty() {
        tr(lang, "Blog")
    } else {
        &blog_title
    };
    let href = local_url(&format!("/widgets/{id}"), lang);
    let content = crate::blog::render(&site, &id, posts, Some(post), lang);
    Ok(themed_template(
        &site,
        lang,
        title,
        &crate::blog::post_path(&id, &post.id),
        format!(
            r#"<section class="panel"{}><p><a href="{}">{blog_title}</a></p>{content}</section>"#,
            site.font(widget),
            esc(&href)
        ),
        page.background.as_deref(),
        true,
    ))
}

fn links(site: &Site, items: &[Link], lang: &str) -> String {
    let mut html = String::from("<ul>");
    for item in items {
        write_link(&mut html, site, item, lang, "");
    }
    html.push_str("</ul>");
    html
}

fn write_link(out: &mut String, site: &Site, item: &Link, lang: &str, divider: &str) -> bool {
    let Some(target) = site.target(&item.target) else {
        return false;
    };
    let icon = item.icon.as_ref().map_or_else(String::new, |icon| {
        let asset = esc(&icon.asset);
        format!(r#"<img class="menu-icon" src="/media/{asset}/screen/48" srcset="/media/{asset}/screen/48 1x, /media/{asset}/screen/96 2x" alt="" width="32" height="32" decoding="async">"#)
    });
    let _ = write!(
        out,
        "<li>{divider}<a href=\"{}\">{icon}{}</a>",
        esc(&local_url(&target, lang)),
        label(site, &item.label, lang)
    );
    if !item.children.is_empty() {
        out.push_str(&links(site, &item.children, lang));
    }
    out.push_str("</li>");
    true
}

fn scoped_search(site: &Site, path: &str, lang: &str, q: &str) -> String {
    let scope = path.strip_prefix("/widgets/");
    search_form(site, lang, q, scope)
}

fn search_form(site: &Site, lang: &str, q: &str, scope: Option<&str>) -> String {
    let search = tr(lang, "Search");
    let scope_input = scope
        .map(|scope| {
            format!(
                "<input type=\"hidden\" name=\"scope\" value=\"{}\">",
                esc(scope)
            )
        })
        .unwrap_or_default();
    let label = if scope
        .and_then(|id| site.widget(id))
        .is_some_and(|w| matches!(w.body, WidgetBody::Documents))
    {
        tr(lang, "Search documents")
    } else if scope.is_some() {
        tr(lang, "Search this widget")
    } else {
        search
    };
    format!(
        "<form class=\"row actions search-form\" role=\"search\" aria-label=\"{label}\" action=\"/search\"><input type=\"hidden\" name=\"lang\" value=\"{}\">{scope_input}<label>{label} <input type=\"search\" name=\"q\" value=\"{}\"></label><button>{search}</button></form>",
        esc(lang),
        esc(q)
    )
}

fn traffic_title(site: &Site, widget: &Widget, lang: &str) -> String {
    let default = &site.settings.default_language;
    let name = site
        .traffic_hostname
        .as_deref()
        .unwrap_or_else(|| model::localized(&site.settings.name, lang, default).0);
    let (title, actual) = model::localized(&widget.title, lang, default);
    if title.is_empty()
        || title == tr(actual, "Traffic on this site")
        || title == tr(actual, "Traffic")
    {
        format!("{} {name}", tr(lang, "Traffic on"))
    } else {
        format!("{title} · {name}")
    }
}

fn widget_html(
    conn: &Connection,
    site: &Site,
    widget: &Widget,
    lang: &str,
    query: &PageQuery,
    detail: bool,
) -> Result<String> {
    let q = if detail {
        query.q.as_deref().unwrap_or("")
    } else {
        ""
    };
    let path = format!("/widgets/{}", widget.id);
    let mut out = String::new();
    let heading = if matches!(widget.body, WidgetBody::Traffic { .. }) {
        esc(&traffic_title(site, widget, lang))
    } else {
        label(site, &widget.title, lang)
    };
    if !detail && !heading.is_empty() && !matches!(widget.body, WidgetBody::Banner { .. }) {
        let _ = write!(out, "<h2>{heading}</h2>");
    }
    match &widget.body {
        WidgetBody::Layout { .. } => anyhow::bail!("Layout needs a page"),
        WidgetBody::Banner {
            text,
            image,
            height_px,
            search,
        } => {
            let (summary, actual) = model::localized(text, lang, &site.settings.default_language);
            let sizing = height_px.map_or_else(String::new, |height| {
                format!(r#" data-custom-height style="--banner-height:{height}px""#)
            });
            let _ = write!(
                out,
                r#"<div class="municipal-banner"{sizing}><div class="banner-copy">"#
            );
            if !detail {
                let _ = write!(out, "<h2>{heading}</h2>");
            }
            if !summary.is_empty() {
                let _ = write!(
                    out,
                    "<div lang=\"{}\" dir=\"auto\">{}</div>",
                    esc(actual),
                    lines(summary)
                );
            }
            if *search {
                out.push_str(&search_form(site, lang, q, None));
            }
            out.push_str("</div>");
            if let Some(image) = image {
                out.push_str(r#"<div class="banner-media">"#);
                let alt = if image.accessibility.mode == AccessMode::Decorative {
                    ""
                } else {
                    model::localized(
                        &image.accessibility.description,
                        lang,
                        &site.settings.default_language,
                    )
                    .0
                };
                let _ = write!(
                    out,
                    "<img src=\"/media/{}\" alt=\"{}\"{}{}>",
                    esc(&image.asset),
                    esc(alt),
                    crate::design::image_style(image.display_width),
                    crate::image_delivery::attributes(
                        &image.asset,
                        image.display_width.unwrap_or(100)
                    ),
                );
                out.push_str("</div>");
            }
            out.push_str("</div>");
            if let Some(image) = image {
                let (value, _) = model::localized(
                    &image.accessibility.transcription,
                    lang,
                    &site.settings.default_language,
                );
                if !value.is_empty() {
                    let _ = write!(
                        out,
                        "<details><summary>{}</summary>{}</details>",
                        tr(lang, "Image transcription"),
                        lines(value)
                    );
                }
            }
        }
        WidgetBody::Content { html, images } => {
            out.push_str(&rich_content(site, html, images, lang))
        }
        WidgetBody::Blog { posts } => {
            out.push_str(&crate::blog::render(site, &widget.id, posts, None, lang))
        }
        WidgetBody::Menu {
            links: entries,
            grid,
            width,
            separators,
            colors,
            button_colors,
        } => {
            let name = model::localized(&widget.title, lang, &site.settings.default_language).0;
            let width = match width {
                Some(model::MenuWidth::Full) => "full",
                Some(model::MenuWidth::Centered) => "centered",
                None => "standard",
            };
            let mut attributes = String::new();
            let mut style = String::new();
            for (pair, attribute, foreground, background) in [
                (
                    colors,
                    "data-menu-colors",
                    "--content-foreground",
                    "--content-background",
                ),
                (
                    button_colors,
                    "data-menu-button-colors",
                    "--menu-button-foreground",
                    "--menu-button-background",
                ),
            ] {
                if let Some((ink, paper)) = pair.as_ref().and_then(|colors| {
                    design::normalized(&colors.foreground)
                        .zip(design::normalized(&colors.background))
                }) {
                    let _ = write!(attributes, " {attribute}");
                    let _ = write!(style, "{foreground}:{ink};{background}:{paper};");
                }
            }
            if !style.is_empty() {
                let _ = write!(attributes, r#" style="{}""#, style.trim_end_matches(';'));
            }
            let _ = write!(
                out,
                r#"<nav class="menu-surface" data-menu-width="{width}"{attributes} aria-label="{}">"#,
                if name.is_empty() {
                    tr(lang, "Menu").to_owned()
                } else {
                    esc(name)
                },
            );
            let has_spacer = entries
                .iter()
                .any(|item| matches!(item, model::MenuItem::Spacer { .. }));
            if let Some(grid) = grid {
                let _ = write!(
                    out,
                    r#"<ul class="menu-grid" role="list" style="--menu-columns:{}">"#,
                    grid.columns
                );
            } else if width != "standard" || *separators || has_spacer {
                out.push_str(r#"<ul class="menu-bar" role="list">"#);
            } else {
                out.push_str("<ul>");
            }
            let mut previous = false;
            for item in entries {
                let divider = if *separators && previous {
                    r#"<span class="menu-divider" aria-hidden="true">|</span>"#
                } else {
                    ""
                };
                match item {
                    model::MenuItem::Link(item) => {
                        let rendered = write_link(&mut out, site, item, lang, divider);
                        previous |= rendered;
                    }
                    model::MenuItem::Spacer {
                        spacer: model::MenuSpacer::Stretch,
                    } => {
                        out.push_str(r#"<li class="menu-spacer" aria-hidden="true"></li>"#);
                        previous = false;
                    }
                    model::MenuItem::Html { html, images } => {
                        let _ = write!(
                            out,
                            r#"<li>{divider}{}</li>"#,
                            rich_content(site, html, images, lang)
                        );
                        previous = true;
                    }
                }
            }
            out.push_str("</ul></nav>");
        }
        WidgetBody::Contact {
            text,
            links: entries,
        } => {
            let (text, actual) = model::localized(text, lang, &site.settings.default_language);
            let _ = write!(
                out,
                "<div lang=\"{}\" dir=\"auto\">{}</div>",
                esc(if actual.is_empty() { lang } else { actual }),
                lines(text)
            );
            out.push_str(&links(site, entries, lang));
        }
        WidgetBody::ServiceGuide { guide } => {
            let level = if detail { 2 } else { 3 };
            out.push_str(&localized_lines(site, &guide.summary, lang));
            if !guide.office.is_empty() || !guide.fees.is_empty() {
                out.push_str("<dl class=\"service-guide-details\">");
                for (caption, value) in
                    [("Responsible office", &guide.office), ("Fees", &guide.fees)]
                {
                    if !value.is_empty() {
                        let _ = write!(
                            out,
                            "<dt>{}</dt><dd>{}</dd>",
                            tr(lang, caption),
                            localized_lines(site, value, lang)
                        );
                    }
                }
                out.push_str("</dl>");
            }
            if !guide.requirements.is_empty() {
                let _ = write!(
                    out,
                    "<h{level}>{}</h{level}><ul>",
                    tr(lang, "What you need")
                );
                for requirement in &guide.requirements {
                    let _ = write!(out, "<li>{}</li>", label(site, requirement, lang));
                }
                out.push_str("</ul>");
            }
            if !guide.steps.is_empty() {
                let _ = write!(
                    out,
                    "<h{level}>{}</h{level}><ol class=\"service-guide-steps\">",
                    tr(lang, "Steps")
                );
                for step in &guide.steps {
                    let _ = write!(
                        out,
                        "<li><strong>{}</strong>{}</li>",
                        label(site, &step.title, lang),
                        localized_lines(site, &step.description, lang)
                    );
                }
                out.push_str("</ol>");
            }
            let mut actions = String::new();
            for action in &guide.actions {
                write_link(&mut actions, site, action, lang, "");
            }
            if !actions.is_empty() {
                let _ = write!(
                    out,
                    "<h{level}>{}</h{level}><ul>{actions}</ul>",
                    tr(lang, "Apply or get help")
                );
            }
        }
        WidgetBody::Documents => {
            out.push_str(&scoped_search(site, &path, lang, q));
            let mut records = conn.prepare(
                "SELECT id, value FROM objects WHERE kind='document' AND EXISTS (SELECT 1 FROM json_each(json_extract(objects.value,'$.viewers')) WHERE value=?1) ORDER BY json_extract(value,'$.date') DESC, id",
            )?;
            let mut rows = records.query([&widget.id])?;
            let mut items = String::new();
            while let Some(row) = rows.next()? {
                let id = row.get_ref(0)?.as_str()?;
                let doc: Document = serde_json::from_str(row.get_ref(1)?.as_str()?)?;
                if doc.in_language(lang) && document_match(&doc, lang, &q.to_lowercase()) {
                    let _ = write!(
                        items,
                        "<li class=\"row space\"><a href=\"/documents/{id}?lang={lang}\">{}</a><time>{}</time></li>",
                        label(site, &doc.title, lang),
                        esc(&doc.date)
                    );
                }
            }
            show_list(&mut out, items, lang);
            out.push_str(&download_links(&widget.id, lang));
        }
        WidgetBody::Records { fields } | WidgetBody::Calendar { fields } => {
            out.push_str(&scoped_search(site, &path, lang, q));
            let calendar = matches!(widget.body, WidgetBody::Calendar { .. });
            if calendar
                && crate::calendar::month::render(
                    &mut out, conn, site, widget, lang, query, detail,
                )?
            {
                out.push_str(&download_links(&widget.id, lang));
                out.push_str(&crate::calendar::subscription(site, &widget.id, lang));
                return Ok(out);
            }
            let order = if calendar { "ASC" } else { "DESC" };
            let mut rows = conn.prepare(&format!("SELECT id,value FROM objects WHERE kind='record' AND json_extract(value,'$.widget') IN (SELECT value FROM json_each(?1)) ORDER BY json_extract(value,'$.date') {order},json_extract(value,'$.occurred_time') {order},id"))?;
            let mut records = rows.query([
                serde_json::to_string(widget.record_sources()).map_err(anyhow::Error::from)?
            ])?;
            let _ = write!(
                out,
                "<div class=\"table-wrap\" tabindex=\"0\" role=\"region\" aria-label=\"{}\"><table>",
                tr(lang, "Records")
            );
            let _ = write!(
                out,
                "<thead><tr><th scope=\"col\">{}</th>",
                tr(lang, "Title")
            );
            let _ = write!(
                out,
                "<th scope=\"col\">{}</th>",
                tr(lang, "Date and time (local)")
            );
            if widget.calendar_sources.len() > 1 {
                let _ = write!(out, "<th scope=\"col\">{}</th>", tr(lang, "Calendar"));
            }
            for field in fields {
                let _ = write!(
                    out,
                    "<th scope=\"col\">{}</th>",
                    label(site, &field.label, lang)
                );
            }
            out.push_str("</tr></thead><tbody>");
            while let Some(row) = records.next()? {
                let id = row.get_ref(0)?.as_str()?;
                let value: Record = serde_json::from_str(row.get_ref(1)?.as_str()?)?;
                if !record_match(&value, site, lang, &q.to_lowercase()) {
                    continue;
                }
                let _ = write!(
                    out,
                    "<tr><th scope=\"row\"><a href=\"/records/{id}?lang={lang}\">{}</a>{}</th>",
                    label(site, &value.title, lang),
                    if value.cancelled {
                        format!(" · {}", tr(lang, "Cancelled"))
                    } else {
                        String::new()
                    }
                );
                let _ = write!(out, "<td>{}</td>", occurrence(&value));
                if widget.calendar_sources.len() > 1 {
                    let _ = write!(
                        out,
                        "<td>{}</td>",
                        site.settings
                            .calendars
                            .get(&value.widget)
                            .map(|name| label(site, name, lang))
                            .unwrap_or_default()
                    );
                }
                for field in fields {
                    let _ = write!(
                        out,
                        "<td>{}</td>",
                        field_value(site, field, value.fields.get(&field.name), lang)
                    );
                }
                out.push_str("</tr>");
            }
            out.push_str("</tbody></table></div>");
            out.push_str(&download_links(&widget.id, lang));
            if calendar {
                out.push_str(&crate::calendar::subscription(site, &widget.id, lang));
            }
        }
        WidgetBody::Notice { text, starts, ends } => {
            let today = chrono::Utc::now().date_naive().to_string();
            if (!starts.is_empty() && starts > &today) || (!ends.is_empty() && ends < &today) {
                return Ok(String::new());
            }
            let (value, _) = model::localized(text, lang, &site.settings.default_language);
            out.push_str(&lines(value));
        }
        WidgetBody::Form { fields } => {
            let _ = write!(
                out,
                "<form class=\"stack\" action=\"/forms/{}\" method=\"post\"><input type=\"hidden\" name=\"_lang\" value=\"{}\">",
                widget.id,
                esc(lang)
            );
            for field in fields {
                let required = if field.required { " required" } else { "" };
                let _ = write!(out, "<label>{}", label(site, &field.label, lang));
                if field.kind == FieldType::LongText {
                    let _ = write!(
                        out,
                        "<textarea name=\"{}\" rows=\"4\"{required}></textarea>",
                        esc(&field.name)
                    );
                } else {
                    let kind = match field.kind {
                        FieldType::Number => "number",
                        FieldType::Boolean => "checkbox",
                        FieldType::Date => "date",
                        FieldType::Email => "email",
                        FieldType::Link => "url",
                        _ => "text",
                    };
                    let _ = write!(
                        out,
                        "<input name=\"{}\" type=\"{kind}\"{}{}>",
                        esc(&field.name),
                        if kind == "number" {
                            " step=\"any\""
                        } else {
                            ""
                        },
                        if kind == "checkbox" { "" } else { required }
                    );
                }
                out.push_str("</label>");
            }
            let _ = write!(
                out,
                "<div><button class=\"primary\">{}</button></div></form>",
                tr(lang, "Submit")
            );
        }
        WidgetBody::Ordinances => {
            let outline = Outline::load(conn, &widget.id)?;
            out.push_str(&search_form(site, lang, q, Some(&widget.id)));
            let _ = write!(
                out,
                "<p><a href=\"{}\">{}</a></p>",
                esc(&local_url(
                    &format!("/ordinances/collections/{}/inline", widget.id),
                    lang
                )),
                tr(lang, "Read all sections on one page")
            );
            out.push_str(&ordinance_children(site, &outline, None, lang));
            if outline.items.is_empty() {
                let _ = write!(out, "<p>{}</p>", tr(lang, "No results"));
            }
        }
        WidgetBody::Traffic { text, sample } => {
            out.push_str(&localized_lines(site, text, lang));
            out.push_str(&traffic::render(
                conn,
                site,
                lang,
                widget.placement_id(),
                &query.views,
                *sample,
            )?);
        }
        WidgetBody::Search => out.push_str(&scoped_search(site, "/search", lang, q)),
        WidgetBody::CitizenAccount => {
            let _ = write!(
                out,
                r#"<div class="row"><a class="button" href="{}">{}</a> <a class="button" href="{}">{}</a></div>"#,
                esc(&local_url("/account", lang)),
                tr(lang, "Log in"),
                esc(&local_url("/account/register", lang)),
                tr(lang, "Create an account")
            );
        }
        WidgetBody::Weather { zip } => {
            if !detail && heading.is_empty() {
                let _ = write!(out, "<h2>{}</h2>", tr(lang, "Weather"));
            }
            out.push_str(&weather_html(conn, zip, lang)?);
        }
        WidgetBody::Embed { url } => {
            let (title, _) = model::localized(&widget.title, lang, &site.settings.default_language);
            let _ = write!(
                out,
                "<p><a href=\"{}\">{} {}</a></p><iframe title=\"{}\" src=\"{}\" sandbox=\"allow-scripts allow-forms allow-popups\" loading=\"lazy\"></iframe>",
                esc(url),
                tr(lang, "Open"),
                esc(title),
                esc(title),
                esc(url)
            );
        }
    }
    if detail
        && !matches!(
            widget.body,
            WidgetBody::Documents
                | WidgetBody::Records { .. }
                | WidgetBody::Calendar { .. }
                | WidgetBody::Blog { .. }
                | WidgetBody::CitizenAccount
        )
    {
        out.push_str(&download_links(&widget.id, lang));
    }
    Ok(out)
}

fn show_list(output: &mut String, items: String, lang: &str) {
    if items.is_empty() {
        let _ = write!(output, "<p>{}</p>", tr(lang, "No results"));
    } else {
        let _ = write!(output, "<ul class=\"items\">{items}</ul>");
    }
}

fn field_value(site: &Site, field: &Field, value: Option<&Value>, lang: &str) -> String {
    match value {
        Some(Value::String(value)) if field.kind == FieldType::Link => {
            site.target(value).map_or_else(
                || esc(value),
                |target| {
                    let name = value
                        .strip_prefix("placement:")
                        .and_then(|id| site.placement_widget(id))
                        .map(|widget| {
                            model::localized(&widget.title, lang, &site.settings.default_language).0
                        })
                        .filter(|name| !name.is_empty())
                        .unwrap_or(value);
                    format!(
                        "<a href=\"{}\">{}</a>",
                        esc(&local_url(&target, lang)),
                        esc(name)
                    )
                },
            )
        }
        Some(Value::Bool(value)) => tr(lang, if *value { "Yes" } else { "No" }).into(),
        Some(value) => match model::localized_field(value, lang, &site.settings.default_language) {
            Some((value, actual)) if !actual.is_empty() && actual != lang => format!(
                "<span lang=\"{}\" dir=\"auto\">{}</span>",
                esc(actual),
                esc(value)
            ),
            Some((value, _)) => esc(value),
            None => esc(&value.to_string()),
        },
        None => String::new(),
    }
}

fn document_match(doc: &Document, lang: &str, query: &str) -> bool {
    query.is_empty()
        || doc.searchable_in(lang)
            && [
                &doc.title,
                &doc.accessibility.description,
                &doc.accessibility.transcription,
            ]
            .into_iter()
            .filter_map(|text| model::exact_text(text, lang))
            .any(|text| text.to_lowercase().contains(query))
}

pub(crate) fn record_match(record: &Record, site: &Site, lang: &str, query: &str) -> bool {
    if query.is_empty() {
        return true;
    }
    let title = model::exact_text(&record.title, lang);
    let texts: Vec<_> = record
        .fields
        .values()
        .filter_map(|value| model::record_text_in(value, lang, &site.settings.default_language))
        .collect();
    (title.is_some() || !texts.is_empty())
        && (site
            .settings
            .calendars
            .get(&record.widget)
            .and_then(|name| model::exact_text(name, lang))
            .is_some_and(|name| name.to_lowercase().contains(query))
            || record.occurrence().contains(query)
            || title
                .into_iter()
                .chain(texts)
                .any(|text| text.to_lowercase().contains(query))
            || record.fields.values().any(|value| {
                (value.is_number() || value.is_boolean()) && value.to_string().contains(query)
            }))
}

fn occurrence(record: &Record) -> String {
    if record.date.is_empty() {
        return String::new();
    }
    let datetime = match &record.occurred_time {
        Some(time) => format!("{}T{time}", record.date),
        None => record.date.clone(),
    };
    format!(
        "<time datetime=\"{}\">{}</time>",
        esc(&datetime),
        esc(&record.occurrence())
    )
}

async fn document(app: App, Path(id): Path<String>, Query(query): Query<Search>) -> Web<Response> {
    let mut conn = app.store.read()?;
    let tx = conn.transaction().map_err(anyhow::Error::from)?;
    let site = Site::for_store(&tx, &app.store)?;
    let doc = lookup_document(&tx, &site, &id)?;
    let lang = site.lang(query.lang.as_deref().or(doc.language.as_deref()));
    if !doc.in_language(lang)
        && let Some(target) = doc.translations.get(lang)
        && target != &id
        && let Some(object) = store::object(&tx, "document", target)?
    {
        let translated: Document = object.decode("document")?;
        if translated.language.as_deref() == Some(lang) && site.visible_doc(&translated) {
            return Ok(
                Redirect::temporary(&local_url(&format!("/documents/{target}"), lang))
                    .into_response(),
            );
        }
    }
    let (title, _) = model::localized(&doc.title, lang, &site.settings.default_language);
    let (text, actual) = model::localized(
        &doc.accessibility.transcription,
        lang,
        &site.settings.default_language,
    );
    let (description, _) = model::localized(
        &doc.accessibility.description,
        lang,
        &site.settings.default_language,
    );
    let mime = store::asset_mime(&tx, &doc.asset)?.context("Original document is missing")?;
    let font = doc
        .viewers
        .iter()
        .filter_map(|id| site.widget(id))
        .find(|widget| matches!(widget.body, WidgetBody::Documents))
        .map_or_else(String::new, |widget| site.font(widget));
    let mut body = format!(
        "<article{font}><h1>{}</h1><p><time>{}</time></p><p><a href=\"/documents/{id}/original\">{} · {}</a></p>",
        label(&site, &doc.title, lang),
        esc(&doc.date),
        tr(lang, "Download original"),
        esc(&doc.filename)
    );
    if let Some(object) = store::object(&tx, "document", &id)?
        && let Some(proof) = crate::audit::proof(&tx, &id, object.revision)?
        && let Some(digest) = proof["sha3_512"].as_str()
    {
        let _ = write!(
            body,
            "<details><summary>{}</summary>
            <p>SHA3-512 <code>{}</code></p><ul>
            <li><a href=\"/documents/{id}/verification\">{}</a></li>
            <li><a href=\"/documents/{id}/verification/manifest.cbor\">{}</a></li>
            <li><a href=\"/documents/{id}/verification/manifest.sig\">{}</a></li>
            <li><a href=\"/documents/{id}/verification/public-key.bin\">{}</a></li>
            </ul></details>",
            tr(lang, "Verify this document"),
            esc(digest),
            tr(lang, "Verification bundle (JSON)"),
            tr(lang, "Canonical manifest (CBOR)"),
            tr(lang, "Detached ML-DSA-87 signature"),
            tr(lang, "Municipal public key"),
        );
    }
    if mime.starts_with("image/") {
        let alt = if doc.accessibility.mode == AccessMode::Decorative {
            ""
        } else {
            description
        };
        let _ = write!(
            body,
            "<p><img src=\"/media/{}\" alt=\"{}\"{}{}></p>",
            doc.asset,
            esc(alt),
            crate::design::image_style(doc.display_width),
            crate::image_delivery::attributes(&doc.asset, doc.display_width.unwrap_or(100)),
        );
    }
    if !text.trim().is_empty() {
        let readable = doc
            .markdown_transcripts
            .get(actual)
            .and_then(|links| transcript::markdown(text, links, lang))
            .unwrap_or_else(|| lines(text));
        let _ = write!(body, "<section lang=\"{}\" dir=\"auto\">", esc(actual));
        if !readable.starts_with("<h2>") {
            let _ = write!(
                body,
                "<h2 lang=\"{}\">{}</h2>",
                esc(lang),
                tr(lang, "Readable text")
            );
        }
        body.push_str(&readable);
        body.push_str("</section>");
    }
    body.push_str(&crate::citizen::document_link(
        &id,
        lang,
        doc.language
            .as_deref()
            .unwrap_or(if text.trim().is_empty() { lang } else { actual }),
    ));
    body.push_str("</article>");
    Ok(traffic::mark(
        template(&site, lang, title, &format!("/documents/{id}"), body),
        &id,
        "document",
    ))
}

fn lookup_document(conn: &Connection, site: &Site, id: &str) -> Web<Document> {
    let object =
        store::object(conn, "document", id)?.ok_or_else(|| Error::missing("Document not found"))?;
    let document: Document = object.decode("document")?;
    if !site.visible_doc(&document) {
        return Err(Error::missing("Document not found"));
    }
    Ok(document)
}

fn ordinance_label(site: &Site, outline: &Outline, id: &str, lang: &str) -> String {
    let section = format!("{} {}", tr(lang, "Section"), outline.number(id));
    let heading = label(site, &outline.items[id].title, lang);
    if heading.is_empty() {
        section
    } else {
        format!("{section}. {heading}")
    }
}

fn ordinance_link(site: &Site, outline: &Outline, id: &str, lang: &str) -> String {
    format!(
        "<a href=\"{}\">{}</a>",
        local_url(&format!("/ordinances/{id}"), lang),
        ordinance_label(site, outline, id, lang)
    )
}

fn ordinance_children(site: &Site, outline: &Outline, parent: Option<&str>, lang: &str) -> String {
    let children = outline.children(parent);
    if children.is_empty() {
        return String::new();
    }
    let mut html = String::from("<ul class=\"items ordinance-sections\">");
    for id in children {
        let _ = write!(html, "<li>{}</li>", ordinance_link(site, outline, id, lang));
    }
    html.push_str("</ul>");
    html
}

fn lookup_ordinance<'a>(
    conn: &Connection,
    site: &'a Site,
    id: &str,
) -> Web<(OrdinanceItem, &'a Widget)> {
    let item: OrdinanceItem = store::object(conn, "ordinance_item", id)?
        .ok_or_else(|| Error::missing("Ordinance item not found"))?
        .decode("ordinance_item")?;
    let widget = site
        .widget(&item.widget)
        .filter(|widget| matches!(widget.body, WidgetBody::Ordinances))
        .ok_or_else(|| Error::missing("Ordinance item not found"))?;
    Ok((item, widget))
}

async fn ordinance_item(
    app: App,
    Path(id): Path<String>,
    Query(query): Query<Search>,
) -> Web<Html<String>> {
    render_ordinance_section(&app, &id, &query, false)
}

async fn ordinance_section_inline(
    app: App,
    Path(id): Path<String>,
    Query(query): Query<Search>,
) -> Web<Html<String>> {
    render_ordinance_section(&app, &id, &query, true)
}

fn render_ordinance_section(
    app: &App,
    id: &str,
    query: &Search,
    inline: bool,
) -> Web<Html<String>> {
    let mut conn = app.store.read()?;
    let tx = conn.transaction().map_err(anyhow::Error::from)?;
    let site = Site::for_store(&tx, &app.store)?;
    let (item, widget) = lookup_ordinance(&tx, &site, id)?;
    let outline = Outline::load(&tx, &widget.id)?;
    let lang = site.lang(query.lang.as_deref());
    let widget_title = label(&site, &widget.title, lang);
    let mut body = format!(
        "<nav aria-label=\"{}\" class=\"ordinance-contents\"><ol><li><a href=\"{}\">{}</a></li>",
        tr(lang, "Ordinance contents"),
        local_url(&format!("/widgets/{}", widget.id), lang),
        widget_title,
    );
    for parent in outline.ancestors(id) {
        let _ = write!(
            body,
            "<li>{}</li>",
            ordinance_link(&site, &outline, parent, lang)
        );
    }
    body.push_str("</ol></nav>");
    let path = format!("/ordinances/{id}");
    let inline_path = format!("{path}/inline");
    let (link, label) = if inline {
        (&path, "Return to the section outline")
    } else {
        (&inline_path, "Read this section on one page")
    };
    let _ = write!(
        body,
        "<p><a href=\"{}\">{}</a></p>",
        esc(&local_url(link, lang)),
        tr(lang, label)
    );
    let _ = write!(
        body,
        "<article class=\"ordinance-text\"{}><h1>{}</h1>{}",
        site.font(widget),
        ordinance_label(&site, &outline, id, lang),
        localized_html(&site, &item.html, lang),
    );
    if inline {
        inline_ordinance_sections(&mut body, &site, &outline, Some(id), lang)?;
    }
    body.push_str("</article>");
    if !inline && !outline.children(Some(id)).is_empty() {
        let _ = write!(
            body,
            "<h2>{}</h2>{}",
            tr(lang, "Subsections"),
            ordinance_children(&site, &outline, Some(id), lang)
        );
    }
    let (heading, _) = model::localized(&item.title, lang, &site.settings.default_language);
    let mut title = format!("{} {}", tr(lang, "Section"), outline.number(id));
    if !heading.is_empty() {
        let _ = write!(title, ". {heading}");
    }
    Ok(template(
        &site,
        lang,
        &title,
        if inline { &inline_path } else { &path },
        body,
    ))
}

async fn ordinance_collection_inline(
    app: App,
    Path(id): Path<String>,
    Query(query): Query<Search>,
) -> Web<Html<String>> {
    let mut conn = app.store.read()?;
    let tx = conn.transaction().map_err(anyhow::Error::from)?;
    let site = Site::for_store(&tx, &app.store)?;
    let lang = site.lang(query.lang.as_deref());
    let widget = site
        .widget(&id)
        .filter(|widget| matches!(widget.body, WidgetBody::Ordinances))
        .ok_or_else(|| Error::missing("Ordinances not found"))?;
    let outline = Outline::load(&tx, &id)?;
    let (title, _) = model::localized(&widget.title, lang, &site.settings.default_language);
    let title = if title.is_empty() {
        tr(lang, "Ordinances")
    } else {
        title
    };
    let mut body = format!(
        "<p><a href=\"{}\">{}</a></p><article class=\"ordinance-text\"{}><h1>{}</h1>",
        esc(&local_url(&format!("/widgets/{id}"), lang)),
        tr(lang, "Browse sections"),
        site.font(widget),
        esc(title)
    );
    if outline.children(None).is_empty() {
        let _ = write!(body, "<p>{}</p>", tr(lang, "No results"));
    }
    inline_ordinance_sections(&mut body, &site, &outline, None, lang)?;
    body.push_str("</article>");
    Ok(template(
        &site,
        lang,
        title,
        &format!("/ordinances/collections/{id}/inline"),
        body,
    ))
}

fn inline_ordinance_sections(
    body: &mut String,
    site: &Site,
    outline: &Outline,
    parent: Option<&str>,
    lang: &str,
) -> Result<()> {
    let mut sections: Vec<_> = outline
        .children(parent)
        .iter()
        .rev()
        .map(|id| (id, 2usize))
        .collect();
    while let Some((id, level)) = sections.pop() {
        let label = ordinance_label(site, outline, id, lang);
        if level <= 6 {
            let _ = write!(body, "<h{level} id=\"section-{id}\">{label}</h{level}>");
        } else {
            let _ = write!(
                body,
                "<div role=\"heading\" aria-level=\"{level}\" id=\"section-{id}\">{label}</div>"
            );
        }
        body.push_str(&localized_html(site, &outline.items[id].html, lang));
        let child_level = level
            .checked_add(1)
            .context("Ordinance heading depth overflow")?;
        sections.extend(
            outline
                .children(Some(id))
                .iter()
                .rev()
                .map(|id| (id, child_level)),
        );
    }
    Ok(())
}

async fn record(
    app: App,
    Path(id): Path<String>,
    Query(query): Query<Search>,
) -> Web<Html<String>> {
    let conn = app.store.read()?;
    let site = Site::for_store(&conn, &app.store)?;
    let item: Record = store::object(&conn, "record", &id)?
        .ok_or_else(|| Error::missing("Record not found"))?
        .decode("record")?;
    let widget = site
        .record_viewer(&item.widget)
        .ok_or_else(|| Error::missing("Record not found"))?;
    let (WidgetBody::Records { fields } | WidgetBody::Calendar { fields }) = &widget.body else {
        return Err(Error::missing("Record not found"));
    };
    let lang = site.lang(query.lang.as_deref());
    let (title, _) = model::localized(&item.title, lang, &site.settings.default_language);
    let mut body = format!(
        "<article{}><h1>{}</h1><p>{}{}</p><dl>",
        site.font(widget),
        label(&site, &item.title, lang),
        occurrence(&item),
        if item.cancelled {
            format!(" · {}", tr(lang, "Cancelled"))
        } else {
            String::new()
        }
    );
    if let Some(name) = site.settings.calendars.get(&item.widget) {
        let _ = write!(
            body,
            "<dt>{}</dt><dd>{}</dd>",
            tr(lang, "Calendar"),
            label(&site, name, lang)
        );
    }
    for field in fields {
        let _ = write!(
            body,
            "<dt>{}</dt><dd>{}</dd>",
            label(&site, &field.label, lang),
            field_value(&site, field, item.fields.get(&field.name), lang)
        );
    }
    body.push_str("</dl></article>");
    Ok(template(
        &site,
        lang,
        title,
        &format!("/records/{id}"),
        body,
    ))
}

async fn go(
    app: App,
    Path((kind, id)): Path<(String, String)>,
    Query(query): Query<Search>,
) -> Web<Redirect> {
    let conn = app.store.read()?;
    let site = Site::for_store(&conn, &app.store)?;
    let lang = site.lang(query.lang.as_deref());
    if !matches!(
        kind.as_str(),
        "page" | "widget" | "placement" | "document" | "ordinance_item"
    ) || !model::identifier(&id)
    {
        return Err(Error::missing("Link not found"));
    }
    if kind == "ordinance_item" {
        lookup_ordinance(&conn, &site, &id)?;
    }
    let target = site
        .target(&format!("{kind}:{id}"))
        .ok_or_else(|| Error::missing("Link not found"))?;
    Ok(Redirect::temporary(&local_url(&target, lang)))
}

pub async fn serve_asset(
    app: App,
    digest: String,
    filename: Option<String>,
    nocache: bool,
) -> Web<Response> {
    let id = digest.clone();
    let (snapshot, info) = block(move || {
        let snapshot = app.store.read()?;
        snapshot.execute_batch("BEGIN")?;
        let (_, info) = store::asset_info(&snapshot, &id)?;
        Ok((snapshot, info))
    })
    .await?;
    stream_asset(
        app.image_cache,
        snapshot,
        digest,
        info,
        filename.as_deref(),
        nocache,
    )
    .await
}

pub(crate) async fn stream_asset(
    cache: crate::image_delivery::Cache,
    snapshot: Connection,
    digest: String,
    info: store::AssetInfo,
    filename: Option<&str>,
    nocache: bool,
) -> Web<Response> {
    let id = digest.clone();
    let size = info.size;
    let mime = info.mime.clone();
    let body = if mime == "image/jpeg" {
        crate::exports::stream_bytes(move |output| {
            cache.original(&snapshot, &id, &info, nocache, output)
        })
        .await?
    } else {
        let file = block(move || {
            let file = tempfile::tempfile()?;
            store::copy_asset_from(&snapshot, &id, &file)?;
            Ok(file)
        })
        .await?;
        file_body(file)?
    };
    asset_response(body, &digest, &mime, size, filename)
}

fn asset_response(
    body: axum::body::Body,
    digest: &str,
    mime: &str,
    size: u64,
    filename: Option<&str>,
) -> Web<Response> {
    let validator = format!("\"{digest}\"");
    let mut response = body.into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::ETAG,
        HeaderValue::from_str(&validator).map_err(anyhow::Error::from)?,
    );
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(mime).map_err(anyhow::Error::from)?,
    );
    headers.insert(
        header::CONTENT_LENGTH,
        HeaderValue::from_str(&size.to_string()).map_err(anyhow::Error::from)?,
    );
    if let Some(filename) = filename {
        let encoded: String = url::form_urlencoded::byte_serialize(filename.as_bytes())
            .collect::<String>()
            .replace('+', "%20");
        let value = format!("attachment; filename*=UTF-8''{encoded}");
        headers.insert(
            header::CONTENT_DISPOSITION,
            HeaderValue::from_str(&value).map_err(anyhow::Error::from)?,
        );
    }
    Ok(response)
}

async fn original(
    app: App,
    Path(id): Path<String>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
    head: Option<axum::Extension<crate::Head>>,
) -> Web<Response> {
    let (snapshot, doc, row, info) = {
        let conn = app.store.read()?;
        conn.execute_batch("BEGIN").map_err(anyhow::Error::from)?;
        let site = Site::for_store(&conn, &app.store)?;
        let doc = lookup_document(&conn, &site, &id)?;
        let (row, info) = store::asset_info(&conn, &doc.asset)?;
        (conn, doc, row, info)
    };
    let response = if info.mime == "application/pdf" && !info.lepton {
        pdf::original(snapshot, row, doc, info.size, headers, head.is_some()).await?
    } else {
        stream_asset(
            app.image_cache,
            snapshot,
            doc.asset,
            info,
            Some(&doc.filename),
            crate::image_delivery::bypass_insert(query.as_deref()),
        )
        .await?
    };
    Ok(traffic::mark(response, &id, "original"))
}

// Browsers also probe this conventional path independently of the page head.
async fn favicon(app: App) -> Web<Response> {
    let icon = match &app.store.virtual_host {
        Some(host) => host.favicon.clone(),
        None => workflow::settings(&app.store.read()?)?.favicon,
    }
    .ok_or_else(|| Error::missing("Favicon not found"))?;
    serve_asset(app, icon.asset, None, false).await
}

async fn media(app: App, Path(digest): Path<String>, RawQuery(query): RawQuery) -> Web<Response> {
    media_type(&app.store, &digest)?;
    serve_asset(
        app,
        digest,
        None,
        crate::image_delivery::bypass_insert(query.as_deref()),
    )
    .await
}

async fn screen_image(
    app: App,
    Path((digest, width)): Path<(String, u32)>,
    RawQuery(query): RawQuery,
) -> Web<Response> {
    let mime = media_type(&app.store, &digest)?;
    if !crate::image_delivery::is_candidate(width) {
        return Err(Error::missing("Image rendition not found"));
    }
    let nocache = crate::image_delivery::bypass_insert(query.as_deref());
    let validator = format!(
        "W/\"{}-{digest}-{width}\"",
        crate::image_delivery::RENDITION
    );
    if mime == "image/jpeg" {
        let target = app.image_cache.target(&digest, Some(width));
        let cache = app.image_cache.clone();
        let cached = block(move || Ok(cache.hit(&target))).await?;
        let mut headers = HeaderMap::new();
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("image/jpeg"));
        headers.insert(
            header::ETAG,
            HeaderValue::from_str(&validator).map_err(anyhow::Error::from)?,
        );
        let body = if let Some(file) = cached {
            let size = file.metadata().map_err(anyhow::Error::from)?.len();
            headers.insert(
                header::CONTENT_LENGTH,
                HeaderValue::from_str(&size.to_string()).map_err(anyhow::Error::from)?,
            );
            file_body(file)?
        } else {
            crate::exports::stream_bytes(move |out| {
                app.image_cache
                    .jpeg_variant(&app.store, &digest, width, nocache, out)
            })
            .await?
        };
        return Ok((headers, body).into_response());
    }
    let worker = app.clone();
    let id = digest.clone();
    let variant_mime = mime.clone();
    let candidate = block(move || {
        worker
            .image_cache
            .variant(&worker.store, &id, width, &variant_mime, nocache)
    })
    .await;
    match candidate {
        Ok(Some(file)) => {
            let length = file.metadata().map_err(anyhow::Error::from)?.len();
            Ok((
                [
                    (header::CONTENT_TYPE, mime),
                    (header::CONTENT_LENGTH, length.to_string()),
                    (header::ETAG, validator),
                ],
                file_body(file)?,
            )
                .into_response())
        }
        Ok(None) => serve_asset(app, digest, None, nocache).await,
        Err(error) => {
            tracing::warn!(%error, "Serve original after image rendition failure");
            serve_asset(app, digest, None, nocache).await
        }
    }
}

fn media_type(store: &crate::store::Store, digest: &str) -> Web<String> {
    if !model::asset_digest(digest) {
        return Err(Error::missing("Image not found"));
    }
    {
        let conn = store.read()?;
        let site = Site::load(&conn)?;
        let content = site
            .pages
            .values()
            .flat_map(|page| page.rows.iter().flatten())
            .any(|widget| widget.body.image_assets().any(|asset| asset == digest));
        // Published media and whole-site exports are shared by all hosts.
        let mut published = content
            || site.settings.favicon.as_ref().is_some_and(|icon|icon.asset==digest)
            || conn.query_row("SELECT EXISTS(SELECT 1 FROM objects WHERE kind='virtual_host' AND json_extract(value,'$.favicon.asset')=?1)",[digest],|row|row.get::<_,bool>(0)).map_err(anyhow::Error::from)?
            || site.settings.active_emergency().is_some_and(|emergency| {
                emergency.images.iter().any(|image| image.asset == digest)
            });
        if !published {
            let mut stmt = conn.prepare("SELECT value FROM objects WHERE kind='document' AND json_extract(value, '$.asset')=?1").map_err(anyhow::Error::from)?;
            let mut rows = stmt.query(params![digest]).map_err(anyhow::Error::from)?;
            while let Some(row) = rows.next().map_err(anyhow::Error::from)? {
                let doc: Document =
                    serde_json::from_str(&row.get::<_, String>(0).map_err(anyhow::Error::from)?)
                        .map_err(anyhow::Error::from)?;
                if site.visible_doc(&doc) {
                    published = true;
                    break;
                }
            }
        }
        if published
            && let Some(mime) = store::asset_mime(&conn, digest)?
            && mime.starts_with("image/")
        {
            return Ok(mime);
        }
    }
    Err(Error::missing("Image not found"))
}

fn result_metadata(meta: &crate::search::Metadata, lang: &str, site: &Site) -> String {
    use chrono::Datelike;
    let mut parts = vec![tr(lang, meta.kind).to_owned()];
    if !meta.source.is_empty() {
        parts.push(esc(&meta.source));
    }
    if let Ok(day) = meta.date.parse::<chrono::NaiveDate>() {
        let month = crate::calendar::month::names(lang).0[day.month0() as usize];
        let locale = lang.split('-').next();
        let mut date = match locale {
            Some("es") => format!(
                "{} de {} de {}",
                day.day(),
                month.to_lowercase(),
                day.year()
            ),
            Some("fr") => format!("{} {} {}", day.day(), month.to_lowercase(), day.year()),
            _ => format!("{month} {}, {}", day.day(), day.year()),
        };
        let mut iso = meta.date.clone();
        if let Some(time) = meta
            .time
            .as_deref()
            .and_then(|t| chrono::NaiveTime::parse_from_str(t, "%H:%M").ok())
        {
            let fmt = match locale {
                Some("es") => ", %H:%M",
                Some("fr") => " à %H h %M",
                _ => ", %-I:%M %p",
            };
            date.push_str(&time.format(fmt).to_string());
            iso.push_str(&time.format("T%H:%M").to_string());
        }
        parts.push(format!(r#"<time datetime="{iso}">{date}</time>"#));
    } else if let Some(utc) = &meta.published {
        parts.push(format!(
            "{} {}",
            tr(lang, "Published"),
            crate::history::time(utc, site.settings.calendar_time_zone.as_deref(), lang)
        ));
    }
    parts.join(" · ")
}

async fn search(app: App, Query(query): Query<Search>) -> Web<Html<String>> {
    let site = Site::for_store(&app.store.read()?, &app.store)?;
    let lang = site.lang(query.lang.as_deref());
    let question = query.q.unwrap_or_default();
    let question = question.trim();
    let scope = query.scope;
    let results = if question.is_empty() {
        Vec::new()
    } else {
        let (words, language, scope) = (question.to_owned(), lang.to_owned(), scope.clone());
        block(move || {
            app.search
                .search(&app.store, Some(&language), &words, scope.as_deref())
        })
        .await?
    };
    let title = tr(lang, "Search");
    let mut body = format!(
        "<h1>{title}</h1>{}",
        search_form(&site, lang, question, scope.as_deref())
    );
    if !question.is_empty() {
        let mut items = String::new();
        for hit in results {
            let metadata = hit
                .metadata
                .as_ref()
                .map(|meta| result_metadata(meta, lang, &site));
            let _ = write!(
                items,
                "<li><a href=\"{}\">{}",
                esc(&local_url(&hit.url, lang)),
                esc(&hit.title)
            );
            if let Some(meta) = metadata {
                let _ = write!(items, r#"<span class="result-metadata">{meta}</span>"#);
            }
            items.push_str("</a>");
            if !hit.snippet.is_empty() {
                let _ = write!(items, "<p>{}</p>", esc(&hit.snippet));
            }
            items.push_str("</li>");
        }
        show_list(&mut body, items, lang);
    }
    let mut params = url::form_urlencoded::Serializer::new(String::new());
    params.append_pair("q", question);
    if let Some(scope) = scope {
        params.append_pair("scope", &scope);
    }
    Ok(template(
        &site,
        lang,
        title,
        &format!("/search?{}", params.finish()),
        body,
    ))
}

async fn submit(
    app: App,
    Path(id): Path<String>,
    headers: HeaderMap,
    Form(input): Form<BTreeMap<String, String>>,
) -> Web<Html<String>> {
    if headers
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|origin| origin != &*app.public_origin)
    {
        return Err(Error::forbidden("Submit from the municipal site"));
    }
    let site = {
        let conn = app.store.read()?;
        Site::for_store(&conn, &app.store)?
    };
    let lang = site.lang(input.get("_lang").map(String::as_str));
    let receipt = model::id();
    app.store
        .change("public", "form submission", |tx| {
            let site = Site::load(tx)?;
            let widget = site.widget(&id).context("Form not found")?;
            let WidgetBody::Form { fields } = &widget.body else {
                anyhow::bail!("Form not found");
            };
            let mut values = BTreeMap::new();
            for field in fields {
                let raw = input.get(&field.name).map_or("", String::as_str);
                let value = match field.kind {
                    FieldType::Boolean => Value::Bool(!raw.is_empty()),
                    FieldType::Number if !raw.is_empty() => {
                        let parsed: serde_json::Number =
                            raw.parse().context("Enter a valid number")?;
                        Value::Number(parsed)
                    }
                    _ => Value::String(raw.to_owned()),
                };
                values.insert(field.name.clone(), value);
            }
            model::verify_values(fields, &values)?;
            let entry =
                json!({"widget": id, "time": model::now(), "values": values, "language": lang});
            Ok((vec![Operation::put("submission", &receipt, entry)?], ()))
        })
        .map_err(Error::invalid)?;
    let title = tr(lang, "Received");
    Ok(template(
        &site,
        lang,
        title,
        &format!("/widgets/{id}"),
        format!("<h1>{title}</h1><p>{}</p>", esc(&receipt)),
    ))
}

fn download_links(id: &str, lang: &str) -> String {
    let mut output = String::from("<p class=\"row screen-only\">");
    for format in ["csv", "json", "xml", "pdf"] {
        let _ = write!(
            output,
            "<a href=\"/exports/{id}/{format}?lang={lang}\">{} {}</a>",
            tr(lang, "Download"),
            format.to_uppercase()
        );
    }
    output.push_str("</p>");
    output
}
