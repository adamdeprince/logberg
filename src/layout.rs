//! Structured page composition. Element names and presentation presets come
//! from the bundled vocabulary, never from editor-supplied HTML or CSS.
use crate::{
    model::{self, Page, Text, WidgetBody},
    public::{Site, esc, local_url, tr},
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write,
    sync::LazyLock,
};

#[derive(Deserialize)]
struct Vocabulary {
    tags: BTreeMap<String, String>,
    styles: BTreeSet<String>,
}
static VOCABULARY: LazyLock<Vocabulary> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../assets/layout.json")).expect("layout vocabulary")
});

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Presentation {
    pub template: String,
    pub paths: Text,
    pub description: Text,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Variant {
    pub asset: String,
    pub width: u32,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Block {
    pub kind: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<Block>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub style: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub columns: Vec<f64>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub region: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub anchor: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub target: String,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub text: Text,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub label: Text,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub language: Text,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub labelled_by: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub described_by: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub accordion: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub scope: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub span: Option<u32>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub focus: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub ornamental: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub modal: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub asset: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub variants: Vec<Variant>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub sizes: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub priority: String,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub alt: Text,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub decorative: bool,
}

impl Block {
    pub fn walk(&self) -> impl Iterator<Item = &Self> {
        let mut pending = vec![self];
        std::iter::from_fn(move || {
            let node = pending.pop()?;
            pending.extend(node.children.iter().rev());
            Some(node)
        })
    }
    pub fn assets(&self) -> impl Iterator<Item = &str> {
        self.walk().flat_map(|b| {
            (!b.asset.is_empty())
                .then_some(b.asset.as_str())
                .into_iter()
                .chain(b.variants.iter().map(|v| v.asset.as_str()))
        })
    }
    pub fn plain(&self, lang: &str) -> String {
        self.walk()
            .flat_map(|b| [&b.text, &b.alt])
            .filter_map(|t| t.get(lang))
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(" ")
    }
    pub fn validate(&self) -> Result<()> {
        for b in self.walk() {
            ensure!(
                VOCABULARY.tags.contains_key(&b.kind),
                "Unknown layout block {}",
                b.kind
            );
            ensure!(
                b.style.iter().all(|s| VOCABULARY.styles.contains(s)),
                "Unknown layout style"
            );
            ensure!(
                matches!(b.region.as_str(), "" | "before" | "after"),
                "Unknown page region"
            );
            ensure!(
                b.anchor.is_empty() || model::slug(&b.anchor),
                "Enter a lowercase section anchor"
            );
            ensure!(
                b.columns.iter().all(|w| w.is_finite() && *w > 0.),
                "Use positive column proportions"
            );
            ensure!(
                [&b.text, &b.label, &b.alt, &b.language]
                    .iter()
                    .all(|t| t.keys().all(|l| model::language(l))),
                "Invalid translation language"
            );
            ensure!(
                matches!(b.scope.as_str(), "" | "row" | "col") && b.span != Some(0),
                "Invalid table cell"
            );
            ensure!(
                b.kind != "disclosure" || b.children.first().is_some_and(|c| c.kind == "summary"),
                "A disclosure needs a summary"
            );
            if matches!(
                b.kind.as_str(),
                "image" | "text" | "break" | "widget" | "languages"
            ) {
                ensure!(
                    b.children.is_empty(),
                    "This block cannot contain child blocks"
                );
            }
            if matches!(b.kind.as_str(), "text" | "widget") {
                ensure!(
                    b.anchor.is_empty() && b.style.is_empty(),
                    "Place anchors and styles on a containing block"
                );
            }
            if b.kind == "link" {
                ensure!(model::link_target(&b.target), "Invalid layout link");
            }
            if b.kind == "widget" {
                ensure!(model::identifier(&b.target), "Choose a widget placement");
            }
            if b.kind == "image" {
                let mut widths = BTreeSet::new();
                ensure!(
                    b.variants.iter().all(|v| widths.insert(v.width)),
                    "Each image source needs a distinct pixel width"
                );
                ensure!(
                    model::asset_digest(&b.asset)
                        && b.variants
                            .iter()
                            .all(|v| model::asset_digest(&v.asset) && v.width > 0),
                    "Choose a valid image"
                );
                ensure!(
                    b.decorative || b.alt.values().any(|s| !s.trim().is_empty()),
                    "Describe the image or mark it decorative"
                );
                ensure!(
                    b.width != Some(0) && b.height != Some(0),
                    "Image dimensions must be positive"
                );
            } else {
                ensure!(
                    b.asset.is_empty() && b.variants.is_empty(),
                    "Only images can include assets"
                );
            }
        }
        Ok(())
    }
}

pub fn nodes(page: &Page) -> impl Iterator<Item = &Block> {
    page.rows
        .iter()
        .flatten()
        .filter_map(|w| match &w.body {
            WidgetBody::Layout { block } => Some(block.walk()),
            _ => None,
        })
        .flatten()
}

pub fn validate_page(page: &Page) -> Result<()> {
    if let Some(meta) = &page.presentation {
        ensure!(
            matches!(meta.template.as_str(), "landing" | "article" | "municipal"),
            "Unknown page template"
        );
        for (lang, path) in &meta.paths {
            ensure!(
                model::language(lang)
                    && path
                        .strip_prefix('/')
                        .and_then(|p| p.strip_suffix(".html"))
                        .is_some_and(|p| p.split('/').all(model::slug)),
                "Enter an absolute page path ending in .html"
            );
        }
    }
    let mut ids = BTreeSet::from([
        "main".to_owned(),
        "top".to_owned(),
        "highlight-dialog-title".to_owned(),
    ]);
    for widget in page.rows.iter().flatten() {
        if !matches!(&widget.body,WidgetBody::Layout{block} if !block.anchor.is_empty()) {
            ids.insert(widget.fragment());
        }
    }
    let mut slots = BTreeSet::new();
    for node in nodes(page) {
        if !node.anchor.is_empty() {
            ensure!(
                ids.insert(node.anchor.clone()),
                "Duplicate section anchor {}",
                node.anchor
            );
        }
        if node.kind == "widget" {
            ensure!(
                slots.insert(&node.target)
                    && page
                        .rows
                        .iter()
                        .flatten()
                        .any(|w| w.placement_id() == node.target
                            && !matches!(w.body, WidgetBody::Layout { .. })),
                "A layout must refer to a unique ordinary widget on this page"
            );
        }
    }
    for node in nodes(page) {
        for id in [&node.labelled_by, &node.described_by]
            .into_iter()
            .flat_map(|v| v.split_whitespace())
        {
            ensure!(
                ids.contains(id),
                "Missing accessible label or description #{id}"
            );
        }
    }
    Ok(())
}

pub fn validate_site(pages: &crate::widgets::Pages) -> Result<()> {
    let mut paths = BTreeSet::new();
    for page in pages.values() {
        if let Some(meta) = &page.presentation {
            for path in meta.paths.values() {
                ensure!(paths.insert(path), "Duplicate public path {path}");
            }
        }
        for node in nodes(page).filter(|n| n.kind == "link") {
            let (dest, anchor) = node.target.split_once('#').unwrap_or((&node.target, ""));
            let target = if let Some(id) = dest.strip_prefix("page:") {
                pages.get(id).context("Missing linked page")?
            } else if dest.is_empty() {
                page
            } else {
                continue;
            };
            if !anchor.is_empty() {
                ensure!(
                    matches!(anchor, "main" | "top") || nodes(target).any(|n| n.anchor == anchor),
                    "Missing section #{anchor} on {}",
                    target.slug
                );
            }
        }
    }
    Ok(())
}

pub fn path(site: &Site, page: &Page, lang: &str) -> String {
    if let Some(path) = page.presentation.as_ref().and_then(|m| m.paths.get(lang)) {
        return path.clone();
    }
    let root = site
        .settings
        .home
        .as_ref()
        .and_then(|id| site.pages.get(id))
        .is_some_and(|p| p.slug == page.slug);
    if root {
        local_url("/", lang)
    } else {
        local_url(&format!("/pages/{}", page.slug), lang)
    }
}

pub struct Render<'a> {
    pub site: &'a Site,
    pub page: &'a Page,
    pub utility_route: Option<&'a str>,
    pub lang: &'a str,
    pub slots: &'a BTreeMap<String, String>,
}

impl Render<'_> {
    fn text<'a>(&self, values: &'a Text) -> &'a str {
        model::localized(values, self.lang, &self.site.settings.default_language).0
    }
    fn href(&self, target: &str) -> String {
        if target.starts_with('#') {
            if self.utility_route.is_some() && target != "#top" {
                return format!("{}{target}", path(self.site, self.page, self.lang));
            }
            return target.to_owned();
        }
        let (dest, anchor) = target.split_once('#').unwrap_or((target, ""));
        let mut url = if let Some(page) = dest
            .strip_prefix("page:")
            .and_then(|id| self.site.pages.get(id))
        {
            path(self.site, page, self.lang)
        } else {
            self.site
                .target(dest)
                .map(|url| local_url(&url, self.lang))
                .unwrap_or_default()
        };
        if !anchor.is_empty() {
            url.push('#');
            url.push_str(anchor);
        }
        url
    }
    pub fn render(&self, block: &Block, placement: &str) -> Result<String> {
        let mut html = String::new();
        self.node(block, &mut html, Some(placement), &[], 0)?;
        Ok(html)
    }
    fn node(
        &self,
        b: &Block,
        out: &mut String,
        placement: Option<&str>,
        headers: &[String],
        index: usize,
    ) -> Result<()> {
        let tag = VOCABULARY
            .tags
            .get(&b.kind)
            .context("Unknown layout block")?;
        if b.kind == "widget" {
            if let Some(body) = self.slots.get(&b.target) {
                out.push_str(body);
            }
            return Ok(());
        }
        if b.kind == "text" {
            out.push_str(&esc(self.text(&b.text)));
            return Ok(());
        }
        write!(out, "<{tag}")?;
        let attr = |out: &mut String, name: &str, value: &str| -> std::fmt::Result {
            if !value.is_empty() {
                write!(out, " {name}=\"{}\"", esc(value))?;
            }
            Ok(())
        };
        if b.anchor.is_empty() {
            if let Some(id) = placement {
                attr(out, "id", &format!("widget-{id}"))?;
            }
        } else {
            attr(out, "id", &b.anchor)?;
        }
        attr(out, "class", &b.style.join(" "))?;
        attr(out, "aria-label", self.text(&b.label))?;
        attr(out, "aria-labelledby", &b.labelled_by)?;
        attr(out, "aria-describedby", &b.described_by)?;
        attr(out, "lang", self.text(&b.language))?;
        if b.ornamental {
            out.push_str(" aria-hidden=\"true\"");
        }
        if b.focus {
            out.push_str(" tabindex=\"-1\"");
        }
        if b.kind == "columns" || !b.columns.is_empty() {
            let weights = if b.columns.is_empty() {
                vec![1.; b.children.len()]
            } else {
                b.columns.clone()
            };
            let tracks = weights
                .iter()
                .map(|w| format!("minmax(0,{w}fr)"))
                .collect::<Vec<_>>()
                .join(" ");
            write!(out, " data-columns style=\"--tracks:{tracks}\"")?;
        }
        match b.kind.as_str() {
            "link" => {
                attr(out, "href", &self.href(&b.target))?;
                if b.modal && b.target.starts_with("page:") {
                    attr(out, "data-modal", tr(self.lang, "Open printable page"))?;
                }
            }
            "disclosure" => {
                attr(out, "name", &b.accordion)?;
                if b.modal {
                    out.push_str(" data-modal");
                }
            }
            "heading_cell" | "cell" => {
                attr(out, "scope", &b.scope)?;
                if b.kind == "cell"
                    && let Some(label) = headers.get(index)
                {
                    attr(out, "data-label", label)?;
                }
                if let Some(n) = b.span {
                    write!(out, " colspan=\"{n}\"")?;
                }
            }
            "image" => {
                attr(out, "src", &format!("/media/{}", b.asset))?;
                write!(
                    out,
                    " alt=\"{}\"",
                    if b.decorative {
                        String::new()
                    } else {
                        esc(self.text(&b.alt))
                    }
                )?;
                if let Some(w) = b.width {
                    write!(out, " width=\"{w}\"")?;
                }
                if let Some(h) = b.height {
                    write!(out, " height=\"{h}\"")?;
                }
                if !b.variants.is_empty() {
                    let set = b
                        .variants
                        .iter()
                        .map(|v| format!("/media/{} {}w", v.asset, v.width))
                        .collect::<Vec<_>>()
                        .join(", ");
                    attr(out, "srcset", &set)?;
                    attr(out, "sizes", &b.sizes)?;
                }
                match b.priority.as_str() {
                    "high" => out.push_str(" fetchpriority=\"high\""),
                    "lazy" => out.push_str(" loading=\"lazy\""),
                    _ => {}
                }
            }
            _ => {}
        }
        out.push('>');
        if matches!(b.kind.as_str(), "image" | "break") {
            return Ok(());
        }
        if b.kind == "languages" {
            for lang in &self.site.settings.languages {
                if lang == self.lang {
                    continue;
                }
                let title = match lang.as_str() {
                    "en" => "English",
                    "es" => "Español",
                    "fr" | "fr-CA" => "Français",
                    other => other,
                };
                write!(
                    out,
                    "<a class=\"language-link\" href=\"{}\" hreflang=\"{}\" lang=\"{}\">{}</a>",
                    esc(&self.utility_route.map_or_else(
                        || path(self.site, self.page, lang),
                        |route| local_url(route, lang)
                    )),
                    esc(lang),
                    esc(lang),
                    esc(title)
                )?;
            }
        }
        out.push_str(&esc(self.text(&b.text)));
        let labels;
        let headers = if b.kind == "table" {
            labels = b
                .children
                .iter()
                .find(|b| b.kind == "table_head")
                .and_then(|head| head.children.last())
                .map(|row| {
                    row.children
                        .iter()
                        .map(|cell| cell.walk().map(|b| self.text(&b.text)).collect::<String>())
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            labels.as_slice()
        } else {
            headers
        };
        for (i, child) in b.children.iter().enumerate() {
            // A definition list can switch between stacked and inline at a breakpoint.
            if child.kind == "definition" && i > 0 && b.children[i - 1].kind == "term" {
                out.push(' ');
            }
            self.node(child, out, None, headers, i)?;
        }
        write!(out, "</{tag}>")?;
        Ok(())
    }
}

pub fn router() -> axum::Router<crate::App> {
    use axum::{Router, http::header::CONTENT_TYPE, routing::get};
    macro_rules! files {
        ($($url:literal => ($mime:literal,$path:literal)),*)=>{
            Router::new()$(.route($url,get(async || ([(CONTENT_TYPE,$mime)],include_bytes!($path).as_slice()))))*
        }
    }
    files!(
        "/assets/deploy/muni-native-https.conf"=>("text/plain; charset=utf-8","../deploy/muni-native-https.conf"),
        "/assets/deploy/muni-nginx.conf"=>("text/plain; charset=utf-8","../deploy/muni-nginx.conf"),
        "/assets/deploy/muni-certbot-hook.sh"=>("text/plain; charset=utf-8","../deploy/muni-certbot-hook.sh"),
        "/assets/layout.css"=>("text/css; charset=utf-8","../assets/layout.css"),
        "/assets/layout.js"=>("text/javascript; charset=utf-8","../assets/layout.js"),
        "/assets/sovereignty.css"=>("text/css; charset=utf-8","../assets/sovereignty/styles.css"),
        "/assets/sovereignty.ico"=>("image/x-icon","../assets/sovereignty/favicon.ico"),
        "/assets/fonts/OFL-SourceSerif4.md"=>("text/plain; charset=utf-8","../assets/sovereignty/fonts/OFL-SourceSerif4.md"),
        "/assets/fonts/OFL-NotoSans.txt"=>("text/plain; charset=utf-8","../assets/sovereignty/fonts/OFL-NotoSans.txt"),
        "/assets/fonts/SourceSerif4-Regular.woff2"=>("font/woff2","../assets/sovereignty/fonts/SourceSerif4-Regular.woff2"),
        "/assets/fonts/SourceSerif4-Bold.woff2"=>("font/woff2","../assets/sovereignty/fonts/SourceSerif4-Bold.woff2"),
        "/assets/fonts/SourceSerif4-It.woff2"=>("font/woff2","../assets/sovereignty/fonts/SourceSerif4-It.woff2"),
        "/assets/fonts/NotoSans.woff"=>("font/woff","../assets/sovereignty/fonts/NotoSans.woff")
    )
}
