use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    num::NonZeroU32,
};

use anyhow::{Context, Result, ensure};
use chrono::{Datelike as _, Timelike as _};
use html5ever::tokenizer::{BufferQueue, Token, TokenSink, TokenSinkResult, Tokenizer};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::design::{self, DesignLanguage};

pub type Text = BTreeMap<String, String>;

pub fn id() -> String {
    uuid::Uuid::new_v4().to_string()
}

pub fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

pub fn localized<'a>(text: &'a Text, language: &str, default: &str) -> (&'a str, &'a str) {
    text.get_key_value(language)
        .filter(|(_, value)| !value.is_empty())
        .or_else(|| {
            text.get_key_value(default)
                .filter(|(_, value)| !value.is_empty())
        })
        .or_else(|| text.iter().find(|(_, value)| !value.is_empty()))
        .map_or(("", ""), |(key, value)| (value.as_str(), key.as_str()))
}

pub fn identifier(value: &str) -> bool {
    uuid::Uuid::parse_str(value).is_ok_and(|id| id.to_string() == value)
}

pub fn slug(value: &str) -> bool {
    !value.is_empty()
        && value.split('-').all(|part| !part.is_empty())
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

pub fn language(value: &str) -> bool {
    let mut subtags = value.split('-');
    subtags.next().is_some_and(|tag| {
        (2..=8).contains(&tag.len()) && tag.bytes().all(|b| b.is_ascii_alphabetic())
    }) && subtags
        .all(|tag| (1..=8).contains(&tag.len()) && tag.bytes().all(|b| b.is_ascii_alphanumeric()))
}

pub fn date(value: &str) -> bool {
    chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d")
        .is_ok_and(|date| date.format("%Y-%m-%d").to_string() == value)
}

pub fn clean_html(input: &str) -> String {
    let mut builder = ammonia::Builder::default();
    builder.add_tags(["caption", "del", "section", "s", "u"]);
    builder.add_tag_attributes("span", ["style"]);
    builder.add_tag_attributes("img", ["style"]);
    clean_with(builder, input)
}

fn clean_ordinance_html(input: &str) -> String {
    let mut builder = ammonia::Builder::default();
    builder.tags(
        [
            "p",
            "br",
            "strong",
            "b",
            "em",
            "i",
            "u",
            "s",
            "del",
            "blockquote",
            "ol",
            "ul",
            "li",
            "a",
            "table",
            "colgroup",
            "col",
            "caption",
            "thead",
            "tbody",
            "tfoot",
            "tr",
            "th",
            "td",
        ]
        .into_iter()
        .collect(),
    );
    clean_with(builder, input)
}

fn clean_with(mut builder: ammonia::Builder<'_>, input: &str) -> String {
    builder.add_tags(["colgroup", "col"]);
    builder.add_tag_attributes("td", ["colspan", "rowspan", "data-colwidth"]);
    builder.add_tag_attributes("th", ["colspan", "rowspan", "scope", "data-colwidth"]);
    builder.add_tag_attributes("col", ["style"]);
    builder.add_tag_attributes("table", ["data-resized"]);
    builder.add_tag_attributes("ol", ["start"]);
    builder.add_generic_attributes(["lang", "dir"]);
    builder.attribute_filter(|element, name, value| {
        if element == "img" && matches!(name, "srcset" | "sizes" | "loading" | "decoding") {
            return None;
        }
        if name == "style" {
            return design::html_style(element, value).map(Into::into);
        }
        if name == "data-colwidth" {
            return value
                .split(',')
                .all(|part| part.parse::<u32>().is_ok())
                .then(|| value.into());
        }
        if name == "data-resized" {
            return (value == "true").then(|| value.into());
        }
        if element == "img" && name == "src" {
            return value
                .strip_prefix("/media/")
                .filter(|value| asset_digest(value))
                .map(|_| value.into());
        }
        // Link targets are resolved server-side when the composer uses its object picker.
        if element == "a" && name == "data-target" {
            return link_target(value).then(|| value.into());
        }
        Some(value.into())
    });
    builder.add_tag_attributes("a", ["data-target", "aria-label"]);
    builder.clean(input).to_string()
}

pub fn html_text(html: &str) -> String {
    struct TextSink(RefCell<String>);
    impl TokenSink for TextSink {
        type Handle = ();
        fn process_token(&self, token: Token, _: u64) -> TokenSinkResult<()> {
            let mut output = self.0.borrow_mut();
            match token {
                Token::CharacterTokens(text) => output.push_str(&text),
                Token::TagToken(tag)
                    if matches!(
                        tag.name.as_ref(),
                        "br" | "p"
                            | "li"
                            | "td"
                            | "th"
                            | "h2"
                            | "h3"
                            | "blockquote"
                            | "pre"
                            | "div"
                            | "figcaption"
                    ) =>
                {
                    output.push(' ')
                }
                _ => (),
            }
            TokenSinkResult::Continue
        }
    }
    let input = BufferQueue::default();
    input.push_back(html.into());
    let tokenizer = Tokenizer::new(TextSink(RefCell::new(String::new())), Default::default());
    let _ = tokenizer.feed(&input);
    tokenizer.end();
    tokenizer.sink.0.into_inner()
}

pub fn digest(value: &str) -> bool {
    value.len() == 64 && asset_digest(value)
}

pub fn asset_digest(value: &str) -> bool {
    matches!(value.len(), 64 | 128)
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub fn link_target(value: &str) -> bool {
    if let Some(anchor) = value.strip_prefix('#') {
        return slug(anchor);
    }
    if let Some((id, anchor)) = value.strip_prefix("page:").and_then(|v| v.split_once('#')) {
        return identifier(id) && slug(anchor);
    }
    if let Some((kind, target)) = value.split_once(':')
        && matches!(
            kind,
            "page" | "widget" | "placement" | "document" | "ordinance_item"
        )
    {
        return identifier(target);
    }
    if value.contains(['\r', '\n', '\\']) || value.chars().any(char::is_control) {
        return false;
    }
    if value.starts_with('/') {
        return !value.starts_with("//");
    }
    url::Url::parse(value).is_ok_and(|url| match url.scheme() {
        "https" | "http" => url.has_host() && url.username().is_empty() && url.password().is_none(),
        "tel" | "sms" | "mailto" => !url.path().is_empty(),
        _ => false,
    })
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Settings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub favicon: Option<Icon>,
    pub name: Text,
    pub default_language: String,
    pub languages: Vec<String>,
    pub independent_approval: bool,
    #[serde(default)]
    pub home: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub copyright_notice: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calendar_time_zone: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub calendars: BTreeMap<String, Text>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub calendar_fields: Vec<Field>,
    #[serde(default, skip_serializing_if = "DesignLanguage::is_default")]
    pub design_language: DesignLanguage,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub save_metadata: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emergency: Option<Emergency>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emergency_revision: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Emergency {
    pub active: bool,
    #[serde(default)]
    pub title: Text,
    #[serde(default)]
    pub summary: Text,
    #[serde(default)]
    pub html: Text,
    #[serde(default)]
    pub images: Vec<ImageUse>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires: Option<chrono::DateTime<chrono::Utc>>,
    #[serde(default, skip_serializing_if = "AlertDetails::is_default")]
    pub cap: AlertDetails,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlertDetails {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub urgency: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub severity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub certainty: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub area: Text,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub polygon: Option<String>,
}

impl AlertDetails {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }

    fn validate(&mut self) -> Result<()> {
        for (field, choices) in [
            (
                &mut self.urgency,
                &["Immediate", "Expected", "Future", "Past", "Unknown"][..],
            ),
            (
                &mut self.severity,
                &["Extreme", "Severe", "Moderate", "Minor", "Unknown"][..],
            ),
            (
                &mut self.certainty,
                &["Observed", "Likely", "Possible", "Unlikely", "Unknown"][..],
            ),
        ] {
            ensure!(
                field
                    .as_deref()
                    .is_none_or(|value| choices.contains(&value)),
                "Invalid CAP alert level"
            );
        }
        self.area.retain(|_, value| !value.trim().is_empty());
        ensure!(
            self.area.keys().all(|lang| language(lang)),
            "Invalid affected area language"
        );
        if let Some(value) = &mut self.polygon {
            let coordinates = value
                .split_whitespace()
                .map(|pair| {
                    let (lat, lon) = pair
                        .split_once(',')
                        .context("Use latitude,longitude pairs for the affected area")?;
                    let (lat, lon) = (lat.parse::<f64>()?, lon.parse::<f64>()?);
                    ensure!(
                        (-90.0..=90.0).contains(&lat) && (-180.0..=180.0).contains(&lon),
                        "Affected area coordinate out of range"
                    );
                    Ok((lat, lon))
                })
                .collect::<Result<Vec<_>>>()?;
            ensure!(
                coordinates.len() >= 4 && coordinates.first() == coordinates.last(),
                "Use at least four coordinate pairs, with the first pair repeated at the end"
            );
            ensure!(!self.area.is_empty(), "Describe the affected area");
            *value = coordinates
                .iter()
                .map(|(lat, lon)| format!("{lat},{lon}"))
                .collect::<Vec<_>>()
                .join(" ");
        }
        Ok(())
    }
}

impl Settings {
    pub fn active_emergency(&self) -> Option<&Emergency> {
        self.emergency.as_ref().filter(|message| {
            message.active
                && message
                    .expires
                    .is_none_or(|until| until > chrono::Utc::now())
        })
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            name: BTreeMap::from([("en".into(), "Municipal website".into())]),
            default_language: "en".into(),
            languages: vec!["en".into()],
            independent_approval: false,
            home: None,
            favicon: None,
            copyright_notice: false,
            calendar_time_zone: None,
            calendars: BTreeMap::new(),
            calendar_fields: Vec::new(),
            design_language: DesignLanguage::default(),
            save_metadata: false,
            emergency: None,
            emergency_revision: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Page {
    pub slug: String,
    pub title: Text,
    #[serde(default)]
    pub rows: Vec<Vec<Widget>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presentation: Option<crate::layout::Presentation>,
}

impl Page {
    pub fn verify_colors(&self) -> Result<()> {
        let background = self.background.as_deref().unwrap_or(design::PAPER);
        ensure!(
            design::normalized(background).is_some(),
            "Enter a six-digit page background color"
        );
        let check = |html: &Text, background: &str| {
            for value in html.values() {
                design::verify_html(value, background)
                    .with_context(|| format!("Text contrast on page {}", self.slug))?;
            }
            Ok::<_, anyhow::Error>(())
        };
        for widget in self.rows.iter().flatten() {
            match &widget.body {
                WidgetBody::Content { html, .. } => check(html, background)?,
                WidgetBody::Blog { posts } => {
                    for post in posts {
                        check(&post.html, background)?;
                    }
                }
                WidgetBody::Menu {
                    links,
                    colors,
                    button_colors,
                    ..
                } => {
                    for colors in [colors, button_colors].into_iter().flatten() {
                        ensure!(
                            design::normalized(&colors.foreground).is_some()
                                && design::normalized(&colors.background).is_some(),
                            "Enter six-digit menu colors"
                        );
                        design::verify_pair(&colors.foreground, &colors.background)?;
                    }
                    let background = colors
                        .as_ref()
                        .map_or(background, |colors| &colors.background);
                    for item in links {
                        if let MenuItem::Html { html, .. } = item {
                            check(html, background)?;
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Widget {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placement: Option<String>,
    pub title: Text,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub font: Option<design::SiteFont>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calendar_slug: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub calendar_month_view: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub calendar_sources: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub meeting_materials: bool,
    #[serde(flatten)]
    pub body: WidgetBody,
}

impl Widget {
    // Older calendars and ordinary record viewers own their records directly.
    // Keep the existing Record.widget wire key for stable snapshots and event IDs.
    pub fn record_sources(&self) -> &[String] {
        if self.calendar_sources.is_empty() {
            std::slice::from_ref(&self.id)
        } else {
            &self.calendar_sources
        }
    }

    pub fn resolve_calendar(&mut self, settings: &Settings) {
        if !self.calendar_sources.is_empty()
            && let WidgetBody::Calendar { fields } = &mut self.body
        {
            fields.clone_from(&settings.calendar_fields);
        }
    }

    pub fn fragment(&self) -> String {
        if let WidgetBody::Layout { block } = &self.body
            && !block.anchor.is_empty()
        {
            return block.anchor.clone();
        }
        format!("widget-{}", self.placement_id())
    }

    pub fn placement_id(&self) -> &str {
        self.placement.as_deref().unwrap_or(&self.id)
    }

    pub fn definition(&self) -> Result<Value> {
        let mut value = serde_json::to_value(self)?;
        value.as_object_mut().unwrap().remove("placement");
        Ok(value)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WidgetBody {
    Layout {
        block: Box<crate::layout::Block>,
    },
    Content {
        html: Text,
        #[serde(default)]
        images: Vec<ImageUse>,
    },
    Banner {
        #[serde(default)]
        text: Text,
        #[serde(default)]
        image: Option<ImageUse>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        height_px: Option<NonZeroU32>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        search: bool,
    },
    Menu {
        #[serde(default)]
        links: Vec<MenuItem>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        grid: Option<MenuGrid>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        width: Option<MenuWidth>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        separators: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        colors: Option<MenuColors>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        button_colors: Option<MenuColors>,
    },
    Documents,
    Ordinances,
    Blog {
        #[serde(default)]
        posts: Vec<BlogPost>,
    },
    Records {
        #[serde(default)]
        fields: Vec<Field>,
    },
    Calendar {
        #[serde(default)]
        fields: Vec<Field>,
    },
    Notice {
        text: Text,
        #[serde(default)]
        starts: String,
        #[serde(default)]
        ends: String,
    },
    Contact {
        text: Text,
        #[serde(default)]
        links: Vec<Link>,
    },
    ServiceGuide {
        #[serde(flatten)]
        guide: ServiceGuide,
    },
    Form {
        #[serde(default)]
        fields: Vec<Field>,
    },
    Search,
    CitizenAccount,
    Traffic {
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        text: Text,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        sample: bool,
    },
    Weather {
        zip: String,
    },
    Embed {
        url: String,
    },
}

impl WidgetBody {
    pub fn placeable(&self) -> bool {
        matches!(
            self,
            Self::Layout { .. }
                | Self::Content { .. }
                | Self::Traffic { .. }
                | Self::Documents
                | Self::Ordinances
                | Self::Blog { .. }
                | Self::Records { .. }
                | Self::Calendar { .. }
                | Self::Contact { .. }
                | Self::ServiceGuide { .. }
                | Self::Form { .. }
                | Self::Embed { .. }
        )
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Self::Layout { .. } => "layout",
            Self::Content { .. } => "content",
            Self::Banner { .. } => "banner",
            Self::Menu { .. } => "menu",
            Self::Documents => "documents",
            Self::Ordinances => "ordinances",
            Self::Blog { .. } => "blog",
            Self::Records { .. } => "records",
            Self::Calendar { .. } => "calendar",
            Self::Notice { .. } => "notice",
            Self::Contact { .. } => "contact",
            Self::ServiceGuide { .. } => "service_guide",
            Self::Form { .. } => "form",
            Self::Traffic { .. } => "traffic",
            Self::Search => "search",
            Self::CitizenAccount => "citizen_account",
            Self::Weather { .. } => "weather",
            Self::Embed { .. } => "embed",
        }
    }

    pub fn images(&self) -> impl Iterator<Item = &ImageUse> {
        let images = match self {
            Self::Content { images, .. } => images,
            Self::Banner { image, .. } => image.as_slice(),
            _ => &[],
        };
        let items = match self {
            Self::Menu { links, .. } => links.as_slice(),
            _ => &[],
        };
        let posts = match self {
            Self::Blog { posts } => posts.as_slice(),
            _ => &[],
        };
        images
            .iter()
            .chain(items.iter().flat_map(|item| match item {
                MenuItem::Html { images, .. } => images.as_slice(),
                _ => &[],
            }))
            .chain(posts.iter().flat_map(|post| &post.images))
    }

    pub fn image_assets(&self) -> impl Iterator<Item = &str> {
        let mut links: Vec<_> = match self {
            Self::Menu { links, .. } => links.iter().rev().filter_map(MenuItem::link).collect(),
            _ => Vec::new(),
        };
        self.images()
            .map(|image| image.asset.as_str())
            .chain(
                match self {
                    Self::Layout { block } => Some(block.assets()),
                    _ => None,
                }
                .into_iter()
                .flatten(),
            )
            .chain(std::iter::from_fn(move || {
                while let Some(link) = links.pop() {
                    links.extend(link.children.iter().rev());
                    if let Some(icon) = &link.icon {
                        return Some(icon.asset.as_str());
                    }
                }
                None
            }))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BlogPost {
    pub id: String,
    pub title: Text,
    pub date: chrono::NaiveDate,
    #[serde(default)]
    pub html: Text,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ImageUse>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MenuGrid {
    pub columns: u32,
    pub rows: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MenuWidth {
    Full,
    Centered,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MenuColors {
    pub foreground: String,
    pub background: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum MenuItem {
    Link(Link),
    Spacer {
        spacer: MenuSpacer,
    },
    Html {
        html: Text,
        #[serde(default)]
        images: Vec<ImageUse>,
    },
}

impl MenuItem {
    pub fn link(&self) -> Option<&Link> {
        match self {
            Self::Link(link) => Some(link),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MenuSpacer {
    Stretch,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Link {
    pub label: Text,
    pub target: String,
    #[serde(default)]
    pub children: Vec<Link>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<Icon>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ServiceGuide {
    pub summary: Text,
    pub office: Text,
    pub fees: Text,
    pub requirements: Vec<Text>,
    pub steps: Vec<ServiceStep>,
    pub actions: Vec<Link>,
}

impl ServiceGuide {
    pub fn texts(&self) -> impl Iterator<Item = &Text> {
        [&self.summary, &self.office, &self.fees]
            .into_iter()
            .chain(&self.requirements)
            .chain(
                self.steps
                    .iter()
                    .flat_map(|step| [&step.title, &step.description]),
            )
    }

    fn validate(&mut self) -> Result<()> {
        for text in [&mut self.summary, &mut self.office, &mut self.fees]
            .into_iter()
            .chain(self.requirements.iter_mut())
            .chain(
                self.steps
                    .iter_mut()
                    .flat_map(|step| [&mut step.title, &mut step.description]),
            )
        {
            ensure!(
                text.keys().all(|lang| language(lang)),
                "Invalid service guide language"
            );
            text.retain(|_, value| !value.trim().is_empty());
        }
        for requirement in &self.requirements {
            ensure!(!requirement.is_empty(), "Enter a service requirement");
        }
        for step in &self.steps {
            ensure!(!step.title.is_empty(), "Enter a service step title");
        }
        verify_links(&self.actions, false)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ServiceStep {
    pub title: Text,
    #[serde(default)]
    pub description: Text,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Icon {
    pub asset: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageUse {
    pub asset: String,
    pub accessibility: Accessibility,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_width: Option<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Accessibility {
    pub mode: AccessMode,
    #[serde(default)]
    pub description: Text,
    #[serde(default)]
    pub transcription: Text,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AccessMode {
    Checked,
    Decorative,
    Manual,
    Ai,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Document {
    pub title: Text,
    pub date: String,
    pub asset: String,
    pub filename: String,
    pub viewers: Vec<String>,
    pub accessibility: Accessibility,
    /// Only explicitly marked transcripts use Markdown. Each language maps
    /// source-relative references to their destinations on the public site.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub markdown_transcripts: BTreeMap<String, BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_width: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub translations: BTreeMap<String, String>,
}

impl Document {
    pub fn in_language(&self, lang: &str) -> bool {
        self.language
            .as_deref()
            .is_none_or(|language| language == lang)
    }

    pub fn searchable_in(&self, lang: &str) -> bool {
        if let Some(language) = &self.language {
            return language == lang;
        }
        // Old uploads with no declared language are classified by their readable
        // content first. A translated title alone cannot change that language.
        [
            &self.accessibility.transcription,
            &self.accessibility.description,
            &self.title,
        ]
        .into_iter()
        .find(|text| text.values().any(|value| !value.trim().is_empty()))
        .and_then(|text| exact_text(text, lang))
        .is_some()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OrdinanceItem {
    pub widget: String,
    #[serde(default)]
    pub parent: Option<String>,
    pub position: i64,
    #[serde(default)]
    pub title: Text,
    #[serde(default)]
    pub html: Text,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Field {
    pub name: String,
    pub label: Text,
    #[serde(rename = "type")]
    pub kind: FieldType,
    #[serde(default)]
    pub required: bool,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FieldType {
    Text,
    LongText,
    Number,
    Boolean,
    Date,
    Link,
    Email,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Record {
    pub widget: String,
    pub title: Text,
    #[serde(default)]
    pub date: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub occurred_time: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cancelled: bool,
    #[serde(default)]
    pub fields: BTreeMap<String, Value>,
}

impl Record {
    pub fn occurrence(&self) -> std::borrow::Cow<'_, str> {
        match &self.occurred_time {
            Some(time) => format!("{} {time}", self.date).into(),
            None => self.date.as_str().into(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(from = "String", into = "String")]
pub enum Role {
    Owner,
    Editor,
    Approver,
    Support,
    Custom(String),
}

impl Role {
    pub fn id(&self) -> &str {
        match self {
            Self::Owner => "owner",
            Self::Editor => "editor",
            Self::Approver => "approver",
            Self::Support => "support",
            Self::Custom(id) => id,
        }
    }
}

impl From<String> for Role {
    fn from(id: String) -> Self {
        match id.as_str() {
            "owner" => Self::Owner,
            "editor" => Self::Editor,
            "approver" => Self::Approver,
            "support" => Self::Support,
            _ => Self::Custom(id),
        }
    }
}

impl From<Role> for String {
    fn from(role: Role) -> Self {
        match role {
            Role::Custom(id) => id,
            role => role.id().to_owned(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Account {
    pub name: String,
    pub salt: String,
    pub password_hash: String,
    pub role: Role,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub permission_overrides: Vec<crate::access::Rule>,
    #[serde(default = "english")]
    pub locale: String,
    #[serde(default)]
    pub public_attribution: String,
    #[serde(default)]
    pub audit_actor: Option<uuid::Uuid>,
}

fn english() -> String {
    "en".into()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Draft {
    pub title: String,
    pub author: String,
    pub status: DraftStatus,
    pub updated: String,
    pub approved_by: Option<String>,
    #[serde(default)]
    pub public_author: String,
    #[serde(default)]
    pub public_approver: String,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DraftStatus {
    Open,
    Submitted,
    Approved,
    Discarded,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Edit {
    pub draft: String,
    pub kind: String,
    pub target: String,
    pub base: Option<i64>,
    pub value: Option<Value>,
}

pub fn validate(kind: &str, input: Value) -> Result<Value> {
    match kind {
        "virtual_host" => {
            let mut host: crate::virtual_hosts::VirtualHost = serde_json::from_value(input)?;
            host.hostname = crate::virtual_hosts::hostname(&host.hostname)?;
            ensure!(
                host.favicon
                    .as_ref()
                    .is_none_or(|icon| asset_digest(&icon.asset)),
                "Invalid favicon"
            );
            ensure!(identifier(&host.home), "Select a home page");
            Ok(serde_json::to_value(host)?)
        }
        "settings" => {
            let mut item: Settings = serde_json::from_value(input)?;
            ensure!(
                item.favicon
                    .as_ref()
                    .is_none_or(|icon| asset_digest(&icon.asset)),
                "Invalid favicon"
            );
            ensure!(
                item.languages.iter().all(|value| language(value)),
                "Invalid language tag"
            );
            ensure!(
                item.languages.iter().collect::<BTreeSet<_>>().len() == item.languages.len(),
                "Duplicate languages"
            );
            ensure!(
                item.languages.contains(&item.default_language),
                "Choose a default from the publication languages"
            );
            ensure!(
                item.home.as_deref().is_none_or(identifier),
                "Invalid home page"
            );
            title(&item.name)?;
            for (id, name) in &item.calendars {
                ensure!(identifier(id), "Invalid calendar ID");
                title(name)?;
            }
            verify_fields(&item.calendar_fields)?;
            item.calendar_time_zone = item
                .calendar_time_zone
                .take()
                .map(|name| name.trim().to_owned())
                .filter(|name| !name.is_empty());
            if let Some(name) = &item.calendar_time_zone {
                jiff::tz::TimeZone::get(name)
                    .context("Enter an IANA calendar time zone such as America/New_York")?;
            }
            item.design_language.validate()?;
            item.emergency_revision = None;
            if let Some(emergency) = &mut item.emergency {
                emergency.cap.validate()?;
                for text in [&emergency.title, &emergency.summary, &emergency.html] {
                    ensure!(
                        text.keys().all(|key| language(key)),
                        "Invalid emergency language tag"
                    );
                }
                validate_content(&mut emergency.html, &mut emergency.images)?;
                for value in emergency.html.values() {
                    design::verify_html(value, design::PAPER)?;
                }
                if emergency.active {
                    let default = &item.default_language;
                    ensure!(
                        emergency
                            .title
                            .get(default)
                            .is_some_and(|text| !text.trim().is_empty())
                            && emergency
                                .summary
                                .get(default)
                                .is_some_and(|text| !text.trim().is_empty())
                            && emergency
                                .html
                                .get(default)
                                .is_some_and(|html| !html_text(html).trim().is_empty()),
                        "Enter an emergency title, short description, and message in {default}"
                    );
                }
            }
            Ok(serde_json::to_value(item)?)
        }
        "page" => {
            let mut item: Page = serde_json::from_value(input)?;
            ensure!(slug(&item.slug), "Use a lowercase URL slug with hyphens");
            title(&item.title)?;
            if let Some(background) = &mut item.background {
                *background = design::normalized(background)
                    .context("Enter a six-digit page background color")?;
            }
            let mut ids = BTreeSet::new();
            for row in &mut item.rows {
                ensure!(!row.is_empty(), "A row needs a widget");
                for widget in row {
                    ensure!(
                        identifier(&widget.id)
                            && identifier(widget.placement_id())
                            && ids.insert(widget.placement_id().to_owned()),
                        "Invalid or duplicate widget placement ID"
                    );
                    ensure!(
                        widget.placement.is_none() || widget.body.placeable(),
                        "This widget type cannot have a separate placement"
                    );
                    if let Some(font) = &mut widget.font {
                        font.validate()?;
                    }
                    ensure!(
                        !widget.calendar_month_view
                            || matches!(widget.body, WidgetBody::Calendar { .. }),
                        "Month view requires a calendar"
                    );
                    if !widget.calendar_sources.is_empty() {
                        ensure!(
                            matches!(&widget.body, WidgetBody::Calendar { fields } if fields.is_empty()),
                            "Shared calendars use the event fields in Settings"
                        );
                        ensure!(
                            widget
                                .calendar_sources
                                .iter()
                                .collect::<BTreeSet<_>>()
                                .len()
                                == widget.calendar_sources.len(),
                            "Select each calendar only once"
                        );
                    }
                    if let Some(path) = &widget.calendar_slug {
                        ensure!(
                            matches!(widget.body, WidgetBody::Calendar { .. }) && slug(path),
                            "Enter a lowercase URL slug for the calendar"
                        );
                    }
                    ensure!(
                        !widget.meeting_materials || matches!(widget.body, WidgetBody::Documents),
                        "Meeting materials require a document viewer"
                    );
                    match &mut widget.body {
                        WidgetBody::Layout { block } => block.validate()?,
                        WidgetBody::Content { html, images } => {
                            validate_content(html, images)?;
                        }
                        WidgetBody::Banner { image, .. } => {
                            title(&widget.title)?;
                            if let Some(image) = image {
                                ensure!(asset_digest(&image.asset), "Invalid banner image");
                                access(&image.accessibility, false, true)?;
                                verify_image_width(image.display_width)?;
                            }
                        }
                        WidgetBody::Ordinances => title(&widget.title)?,
                        WidgetBody::Blog { posts } => {
                            let mut ids = BTreeSet::new();
                            for post in posts {
                                ensure!(
                                    identifier(&post.id) && ids.insert(&post.id),
                                    "Invalid or duplicate blog post ID"
                                );
                                // HTML and the feed date formats need an unsigned four-digit year.
                                ensure!(
                                    (1..=9999).contains(&post.date.year()),
                                    "Enter a four-digit blog post year"
                                );
                                title(&post.title)?;
                                ensure!(
                                    post.html.keys().all(|lang| language(lang)),
                                    "Invalid blog post language"
                                );
                                validate_content(&mut post.html, &mut post.images)?;
                            }
                        }
                        WidgetBody::Menu {
                            links,
                            grid,
                            colors,
                            button_colors,
                            ..
                        } => {
                            if let Some(grid) = grid {
                                ensure!(
                                    grid.columns > 0 && grid.rows > 0,
                                    "Menu grid columns and rows must be positive whole numbers"
                                );
                                let capacity = u64::from(grid.columns) * u64::from(grid.rows);
                                ensure!(
                                    links.len() as u64 <= capacity,
                                    "The menu grid needs room for every top-level link"
                                );
                            }
                            for (colors, target) in
                                [(colors, "menu"), (button_colors, "menu button")]
                            {
                                let Some(colors) = colors else { continue };
                                colors.foreground = design::normalized(&colors.foreground)
                                    .with_context(|| {
                                        format!("Enter a six-digit {target} text color")
                                    })?;
                                colors.background = design::normalized(&colors.background)
                                    .with_context(|| {
                                        format!("Enter a six-digit {target} background color")
                                    })?;
                            }
                            for item in links {
                                match item {
                                    MenuItem::Link(link) => {
                                        verify_links(std::slice::from_ref(link), true)?
                                    }
                                    MenuItem::Html { html, images } => {
                                        validate_content(html, images)?
                                    }
                                    MenuItem::Spacer { .. } => {}
                                }
                            }
                        }
                        WidgetBody::Contact { links, .. } => {
                            verify_links(links, false)?;
                        }
                        WidgetBody::ServiceGuide { guide } => {
                            title(&widget.title)?;
                            guide.validate()?;
                        }
                        WidgetBody::Calendar { fields }
                        | WidgetBody::Records { fields }
                        | WidgetBody::Form { fields } => verify_fields(fields)?,
                        WidgetBody::Notice { starts, ends, .. } => {
                            ensure!(
                                starts.is_empty() || date(starts),
                                "Invalid notice start date"
                            );
                            ensure!(ends.is_empty() || date(ends), "Invalid notice end date");
                            ensure!(
                                starts.is_empty() || ends.is_empty() || starts <= ends,
                                "Invalid notice date range"
                            );
                        }
                        WidgetBody::Embed { url } => {
                            ensure!(
                                url.starts_with("https://") && link_target(url),
                                "Enter an HTTPS embed URL"
                            );
                        }
                        WidgetBody::Weather { zip } => {
                            *zip = zip.trim().to_owned();
                            ensure!(
                                crate::weather::supports(zip),
                                "Enter a five-digit ZIP code with a geographic Census area"
                            );
                        }
                        _ => {}
                    }
                }
            }
            crate::layout::validate_page(&item)?;
            item.verify_colors()?;
            Ok(serde_json::to_value(item)?)
        }
        "document" => {
            let item: Document = serde_json::from_value(input)?;
            title(&item.title)?;
            ensure!(
                item.language.as_deref().is_none_or(language)
                    && item
                        .translations
                        .iter()
                        .all(|(lang, id)| language(lang) && identifier(id))
                    && (item.translations.is_empty() || item.language.is_some()),
                "Invalid document language or translation"
            );
            verify_image_width(item.display_width)?;
            ensure!(
                item.date.is_empty() || date(&item.date),
                "Invalid document date"
            );
            ensure!(
                asset_digest(&item.asset) && !item.filename.trim().is_empty(),
                "Upload a document"
            );
            ensure!(
                !item.viewers.is_empty() && item.viewers.iter().all(|id| identifier(id)),
                "Select at least one document viewer"
            );
            Ok(serde_json::to_value(item)?)
        }
        "record" => {
            let item: Record = serde_json::from_value(input)?;
            title(&item.title)?;
            ensure!(identifier(&item.widget), "Select a record widget");
            ensure!(
                item.date.is_empty() || date(&item.date),
                "Invalid record date"
            );
            if let Some(time) = &item.occurred_time {
                ensure!(
                    !item.date.is_empty(),
                    "Enter the date when the record occurred"
                );
                ensure!(
                    ["%H:%M", "%H:%M:%S"].into_iter().any(|format| {
                        chrono::NaiveTime::parse_from_str(time, format).is_ok_and(|parsed| {
                            parsed.nanosecond() == 0 && parsed.format(format).to_string() == *time
                        })
                    }),
                    "Enter the local time as HH:MM or HH:MM:SS"
                );
            }
            Ok(serde_json::to_value(item)?)
        }
        "ordinance_item" => {
            let mut item: OrdinanceItem = serde_json::from_value(input)?;
            ensure!(identifier(&item.widget), "Select an ordinances widget");
            ensure!(
                item.parent.as_deref().is_none_or(identifier),
                "Select a valid parent section"
            );
            ensure!(
                item.position > 0,
                "Use a positive order for the ordinance item"
            );
            ensure!(
                item.title
                    .keys()
                    .chain(item.html.keys())
                    .all(|lang| language(lang)),
                "Use valid publication languages for the ordinance item"
            );
            for html in item.html.values_mut() {
                *html = clean_ordinance_html(html);
                if html_text(html).trim().is_empty() {
                    html.clear();
                }
            }
            item.title.retain(|_, value| !value.trim().is_empty());
            ensure!(
                !item.title.is_empty() || item.html.values().any(|html| !html.is_empty()),
                "Enter a heading or legal text"
            );
            Ok(serde_json::to_value(item)?)
        }
        _ => anyhow::bail!("Unsupported object type"),
    }
}

fn validate_content(html: &mut Text, images: &mut Vec<ImageUse>) -> Result<()> {
    for value in html.values_mut() {
        *value = clean_html(value);
    }
    images.retain(|image| {
        let attribute = format!(r#"src="/media/{}""#, image.asset);
        html.values().any(|value| value.contains(&attribute))
    });
    for image in images {
        ensure!(asset_digest(&image.asset), "Invalid image");
        access(&image.accessibility, false, true)?;
        verify_image_width(image.display_width)?;
    }
    Ok(())
}

pub fn access(value: &Accessibility, pdf: bool, image: bool) -> Result<()> {
    let has_text = |text: &Text| text.values().any(|text| !text.trim().is_empty());
    match value.mode {
        AccessMode::Checked => ensure!(pdf, "PDF verification requires a PDF"),
        AccessMode::Decorative => ensure!(image, "Only an image can be marked decorative"),
        AccessMode::Manual | AccessMode::Ai => {
            ensure!(
                (image && has_text(&value.description)) || has_text(&value.transcription),
                "Provide a description or transcription to review"
            );
            if pdf {
                ensure!(
                    has_text(&value.transcription),
                    "Provide a readable transcription of the PDF"
                );
            }
        }
    }
    Ok(())
}

fn verify_image_width(value: Option<u8>) -> Result<()> {
    ensure!(
        value.is_none_or(design::image_width),
        "Image width must be between 1% and 100%"
    );
    Ok(())
}

fn title(value: &Text) -> Result<()> {
    ensure!(
        value.iter().all(|(lang, _)| language(lang))
            && value.values().any(|title| !title.trim().is_empty()),
        "Enter a title and its language"
    );
    Ok(())
}

fn verify_links(items: &[Link], allow_icons: bool) -> Result<()> {
    let mut links: Vec<_> = items.iter().collect();
    while let Some(item) = links.pop() {
        title(&item.label)?;
        ensure!(link_target(&item.target), "Invalid link target");
        if let Some(icon) = &item.icon {
            ensure!(
                allow_icons && asset_digest(&icon.asset),
                "Invalid menu icon"
            );
        }
        links.extend(&item.children);
    }
    Ok(())
}

fn verify_fields(items: &[Field]) -> Result<()> {
    let mut names = BTreeSet::new();
    for field in items {
        ensure!(
            slug(&field.name) && names.insert(&field.name),
            "Field names must be unique lowercase URL slugs"
        );
        title(&field.label)?;
    }
    Ok(())
}

pub fn verify_values(fields: &[Field], values: &BTreeMap<String, Value>) -> Result<()> {
    ensure!(
        values
            .keys()
            .all(|key| fields.iter().any(|field| field.name == *key)),
        "Unexpected field"
    );
    for field in fields {
        let value = values
            .get(&field.name)
            .filter(|value| !value.is_null() && value.as_str() != Some(""));
        let Some(value) = value else {
            ensure!(!field.required, "Enter a value for {}", field.name);
            continue;
        };
        let valid = match field.kind {
            FieldType::Text | FieldType::LongText => {
                value.is_string()
                    || value.as_object().is_some_and(|text| {
                        text.iter()
                            .all(|(lang, value)| language(lang) && value.is_string())
                            && (!field.required
                                || text.values().any(|value| {
                                    value.as_str().is_some_and(|text| !text.trim().is_empty())
                                }))
                    })
            }
            FieldType::Number => value.is_number(),
            FieldType::Boolean => value.is_boolean(),
            FieldType::Date => value.as_str().is_some_and(date),
            FieldType::Link => value.as_str().is_some_and(link_target),
            FieldType::Email => value.as_str().is_some_and(|email| {
                email
                    .split_once('@')
                    .is_some_and(|(a, b)| !a.is_empty() && !b.is_empty())
                    && !email.chars().any(char::is_whitespace)
            }),
        };
        ensure!(valid, "Invalid value for {}", field.name);
    }
    Ok(())
}

pub fn localized_field<'a>(
    value: &'a Value,
    lang: &str,
    default: &str,
) -> Option<(&'a str, &'a str)> {
    if let Some(text) = value.as_str() {
        return Some((text, ""));
    }
    let text = value.as_object()?;
    let translation = |language: &str| {
        text.get_key_value(language).and_then(|(tag, value)| {
            let value = value.as_str()?;
            (!value.trim().is_empty()).then_some((value, tag.as_str()))
        })
    };
    translation(lang)
        .or_else(|| translation(default))
        .or_else(|| text.keys().find_map(|language| translation(language)))
}

pub fn exact_text<'a>(text: &'a Text, lang: &str) -> Option<&'a str> {
    text.get(lang)
        .map(String::as_str)
        .filter(|value| !value.trim().is_empty())
}

pub fn record_text_in<'a>(value: &'a Value, lang: &str, default: &str) -> Option<&'a str> {
    if let Some(text) = value.as_str() {
        return (lang == default && !text.trim().is_empty()).then_some(text);
    }
    value
        .get(lang)?
        .as_str()
        .filter(|value| !value.trim().is_empty())
}

pub fn decode<T: serde::de::DeserializeOwned>(value: Value, kind: &str) -> Result<T> {
    serde_json::from_value(value).with_context(|| format!("Invalid {kind} stored in the database"))
}
