use std::{
    cell::RefCell,
    collections::BTreeMap,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use html5ever::tokenizer::{BufferQueue, Token, TokenSink, TokenSinkResult, Tokenizer};
use serde::{Deserialize, Serialize};
use unicode_normalization::char::is_combining_mark;

pub const PAPER: &str = "#ffffff";
const CONTENT_BACKGROUND: &str = "var(--content-background,#fff)";

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct DesignLanguage {
    pub palette: Vec<ColorPair>,
    #[serde(
        default,
        alias = "sovereignty",
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub logberg: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub theme_colors: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub fonts: BTreeMap<String, SiteFont>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SiteFont {
    SystemSans,
    SystemSerif,
    SystemMono,
    IbmPlexSans,
    IbmPlexMono,
    NotoSans,
    Google(String),
}

impl SiteFont {
    pub fn google_family(&self) -> Option<&str> {
        match self {
            Self::IbmPlexSans => Some("IBM Plex Sans"),
            Self::IbmPlexMono => Some("IBM Plex Mono"),
            Self::NotoSans => Some("Noto Sans"),
            Self::Google(name) if valid_google_family(name.trim()) => Some(name.trim()),
            _ => None,
        }
    }

    pub fn validate(&mut self) -> Result<()> {
        if let Self::Google(name) = self {
            *name = name.trim().to_owned();
            ensure!(
                valid_google_family(name),
                "Enter a Google Fonts family name"
            );
        }
        Ok(())
    }

    pub fn attribute(&self) -> String {
        if let Some(family) = self.google_family() {
            let quoted = format!("'{}'", family.replace('\'', "\\27 "));
            return format!(
                r#" data-site-font="google" style="--google-font:{}""#,
                crate::public::esc(&quoted)
            );
        }
        match self {
            Self::SystemSans => " data-site-font=\"system_sans\"",
            Self::SystemSerif => " data-site-font=\"system_serif\"",
            Self::SystemMono => " data-site-font=\"system_mono\"",
            _ => "",
        }
        .into()
    }
}

fn valid_google_family(name: &str) -> bool {
    name.chars().any(char::is_alphabetic)
        && name.chars().all(|ch| {
            ch.is_alphanumeric()
                || is_combining_mark(ch)
                || matches!(ch, ' ' | '-' | '.' | '+' | '&' | '\'')
        })
}

pub fn google_stylesheet(family: &str) -> url::Url {
    let mut url =
        url::Url::parse("https://fonts.googleapis.com/css2").expect("Google Fonts CSS endpoint");
    url.query_pairs_mut()
        .append_pair("family", family)
        .append_pair("display", "swap");
    url
}

#[derive(Clone, Serialize)]
pub struct GoogleCatalog {
    families: Vec<String>,
}

static GOOGLE_CATALOG: tokio::sync::Mutex<Option<(Instant, GoogleCatalog)>> =
    tokio::sync::Mutex::const_new(None);

pub async fn google_catalog(client: &reqwest::Client) -> GoogleCatalog {
    #[derive(Deserialize)]
    struct Family {
        family: String,
    }
    #[derive(Deserialize)]
    struct Catalog {
        items: Vec<Family>,
    }

    let mut cached = GOOGLE_CATALOG.lock().await;
    if let Some((expires, catalog)) = cached.as_ref()
        && Instant::now() < *expires
    {
        return catalog.clone();
    }
    let fallback = [
        "Atkinson Hyperlegible Next",
        "IBM Plex Mono",
        "IBM Plex Sans",
        "Inter",
        "Lora",
        "Noto Sans",
        "Noto Serif",
        "Roboto",
        "Source Sans 3",
    ];
    let mut catalog = cached.as_ref().map_or_else(
        || GoogleCatalog {
            families: fallback.into_iter().map(str::to_owned).collect(),
        },
        |(_, previous)| previous.clone(),
    );
    let retrieved = if let Ok(key) = std::env::var("MUNI_GOOGLE_FONTS_API_KEY") {
        match client
            .get("https://www.googleapis.com/webfonts/v1/webfonts")
            .query(&[
                ("key", key.as_str()),
                ("sort", "alpha"),
                ("fields", "items(family)"),
            ])
            .timeout(Duration::from_secs(8))
            .send()
            .await
        {
            Ok(response) if response.status().is_success() => response.json::<Catalog>().await.ok(),
            _ => None,
        }
    } else {
        None
    };
    let mut freshness = Duration::from_secs(300);
    if let Some(result) = retrieved {
        let mut families: Vec<_> = result
            .items
            .into_iter()
            .map(|item| item.family)
            .filter(|name| valid_google_family(name))
            .collect();
        families.sort_unstable();
        families.dedup();
        if !families.is_empty() {
            catalog = GoogleCatalog { families };
            freshness = Duration::from_secs(86400);
        }
    }
    *cached = Some((Instant::now() + freshness, catalog.clone()));
    catalog
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ColorPair {
    pub name: String,
    pub foreground: String,
    pub background: String,
}

impl Default for DesignLanguage {
    fn default() -> Self {
        serde_json::from_str(include_str!("../assets/design-language.json"))
            .expect("valid built-in design language")
    }
}

impl DesignLanguage {
    pub fn is_default(&self) -> bool {
        self == &Self::default()
    }

    pub fn validate(&mut self) -> Result<()> {
        ensure!(
            self.fonts.keys().all(|kind| matches!(
                kind.as_str(),
                "site"
                    | "layout"
                    | "content"
                    | "banner"
                    | "blog"
                    | "menu"
                    | "documents"
                    | "ordinances"
                    | "records"
                    | "calendar"
                    | "notice"
                    | "contact"
                    | "form"
                    | "search"
                    | "citizen_account"
                    | "weather"
                    | "service_guide"
                    | "embed"
            )),
            "Unknown design language component"
        );
        for (key, value) in &mut self.theme_colors {
            ensure!(
                matches!(
                    key.as_str(),
                    "navy"
                        | "night"
                        | "paper"
                        | "ink"
                        | "red"
                        | "pine"
                        | "rule"
                        | "gold"
                        | "parchment"
                ),
                "Unknown theme color"
            );
            *value = normalized(value).context("Invalid theme color")?;
        }
        let color = |key: &str, default: &str| {
            self.theme_colors
                .get(key)
                .cloned()
                .unwrap_or_else(|| default.to_owned())
        };
        for (key, default) in [
            ("navy", "#182f49"),
            ("night", "#102338"),
            ("red", "#983b35"),
            ("ink", "#202926"),
        ] {
            verify_pair(&color(key, default), &color("paper", "#f8f5ec"))?;
        }
        for font in self.fonts.values_mut() {
            font.validate()?;
        }
        let mut names = std::collections::BTreeSet::new();
        for pair in &mut self.palette {
            pair.name = pair.name.trim().to_owned();
            ensure!(
                !pair.name.is_empty() && names.insert(pair.name.to_lowercase()),
                "Give each color pair a unique name"
            );
            pair.foreground =
                normalized(&pair.foreground).context("Enter a six-digit foreground color")?;
            pair.background =
                normalized(&pair.background).context("Enter a six-digit background color")?;
            verify_pair(&pair.foreground, &pair.background)
                .with_context(|| format!("Palette color pair {}", pair.name))?;
        }
        Ok(())
    }
}

pub fn normalized(color: &str) -> Option<String> {
    let digits = color.strip_prefix('#')?;
    (digits.len() == 6 && digits.bytes().all(|x| x.is_ascii_hexdigit()))
        .then(|| color.to_ascii_lowercase())
}

fn luminance(color: &str) -> f64 {
    let channel = |start| {
        let value =
            u8::from_str_radix(&color[start..start + 2], 16).expect("validated RGB") as f64 / 255.;
        if value <= 0.04045 {
            value / 12.92
        } else {
            ((value + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * channel(1) + 0.7152 * channel(3) + 0.0722 * channel(5)
}

fn contrast(foreground: &str, background: &str) -> f64 {
    let a = luminance(foreground);
    let b = luminance(background);
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

pub fn ink(background: &str) -> &'static str {
    if contrast("#000000", background) >= contrast(PAPER, background) {
        "#000000"
    } else {
        PAPER
    }
}

pub fn verify_pair(foreground: &str, background: &str) -> Result<()> {
    let ratio = contrast(foreground, background);
    ensure!(
        ratio >= 4.5,
        "Text color {foreground} on {background} requires at least 4.5:1 contrast"
    );
    Ok(())
}

fn colors(style: &str) -> Option<(String, Option<String>)> {
    let style = style.trim().trim_end_matches(';');
    let (ink, paper) = style.split_once(';').unwrap_or((style, ""));
    let ink = css_color(ink.strip_prefix("color:")?.trim())?;
    let paper = if paper.is_empty() {
        None
    } else {
        let paper = paper.trim().strip_prefix("background-color:")?.trim();
        if paper
            .strip_prefix("var(--content-background,")
            .and_then(|value| value.strip_suffix(')'))
            .is_some_and(|value| value.trim() == "#fff")
        {
            None
        } else {
            Some(css_color(paper)?)
        }
    };
    Some((ink, paper))
}

fn css_color(color: &str) -> Option<String> {
    normalized(color).or_else(|| {
        let mut channels = color.strip_prefix("rgb(")?.strip_suffix(')')?.split(',');
        let mut channel = || channels.next()?.trim().parse::<u8>().ok();
        let (red, green, blue) = (channel()?, channel()?, channel()?);
        channels
            .next()
            .is_none()
            .then(|| format!("#{red:02x}{green:02x}{blue:02x}"))
    })
}

pub fn image_width(width: u8) -> bool {
    (1..=100).contains(&width)
}

pub fn image_style(width: Option<u8>) -> String {
    width
        .filter(|width| image_width(*width))
        .map_or_else(String::new, |width| format!(r#" style="width:{width}%""#))
}

// Only these typed declarations survive author HTML sanitization.
pub fn html_style(element: &str, value: &str) -> Option<String> {
    let value = value.trim().trim_end_matches(';');
    match element {
        "span" => {
            let (foreground, background) = colors(value)?;
            Some(format!(
                "color:{foreground};background-color:{}",
                background.as_deref().unwrap_or(CONTENT_BACKGROUND)
            ))
        }
        "img" => {
            let width = value
                .strip_prefix("width:")?
                .trim()
                .strip_suffix('%')?
                .parse::<u8>()
                .ok()?;
            image_width(width).then(|| format!("width:{width}%"))
        }
        "col" => {
            let text = value.strip_prefix("width:")?.trim().strip_suffix('%')?;
            if text.is_empty()
                || !text
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || byte == b'.')
            {
                return None;
            }
            let width = text.parse::<f64>().ok()?;
            (width > 0. && width <= 100.).then(|| format!("width:{width}%"))
        }
        _ => None,
    }
}

pub fn verify_html(html: &str, background: &str) -> Result<()> {
    struct PaletteCheck<'a> {
        background: &'a str,
        result: RefCell<Result<()>>,
    }
    impl TokenSink for PaletteCheck<'_> {
        type Handle = ();
        fn process_token(&self, token: Token, _: u64) -> TokenSinkResult<()> {
            if let Token::TagToken(tag) = token
                && &*tag.name == "span"
                && let Some((foreground, background)) = tag
                    .attrs
                    .iter()
                    .find(|attr| &*attr.name.local == "style")
                    .and_then(|attr| colors(&attr.value))
            {
                let mut result = self.result.borrow_mut();
                if result.is_ok() {
                    *result = verify_pair(
                        &foreground,
                        background.as_deref().unwrap_or(self.background),
                    );
                }
            }
            TokenSinkResult::Continue
        }
    }
    let input = BufferQueue::default();
    input.push_back(html.into());
    let check = Tokenizer::new(
        PaletteCheck {
            background,
            result: RefCell::new(Ok(())),
        },
        Default::default(),
    );
    let _ = check.feed(&input);
    check.end();
    check.sink.result.into_inner()
}
