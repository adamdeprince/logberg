use std::fmt::Write as _;

use anyhow::Context as _;
use axum::{
    Router,
    extract::{Path, Query},
    http::header,
    response::{IntoResponse, Response},
    routing::get,
};
use chrono::{DateTime, NaiveDate, SecondsFormat, Utc};

use crate::{
    App, Error, Web, exports,
    model::{self, BlogPost, WidgetBody},
    public::{Search, Site, esc, label, local_url, rich_content, tr},
    websub::element,
};

#[derive(Clone, Copy)]
enum Feed {
    Rss,
    Atom,
}

impl Feed {
    fn file(self) -> &'static str {
        match self {
            Self::Rss => "feed.rss",
            Self::Atom => "feed.atom",
        }
    }

    fn mime(self) -> &'static str {
        match self {
            Self::Rss => "application/rss+xml",
            Self::Atom => "application/atom+xml",
        }
    }
}

pub(crate) fn feed_router() -> Router<App> {
    Router::new()
        .route(
            "/blogs/{id}/feed.rss",
            get(|app: App, Path(id), Query(query)| feed(app, id, query, Feed::Rss)),
        )
        .route(
            "/blogs/{id}/feed.atom",
            get(|app: App, Path(id), Query(query)| feed(app, id, query, Feed::Atom)),
        )
}

pub(crate) fn post_path(id: &str, post: &str) -> String {
    format!("/blogs/{id}/posts/{post}")
}

fn ordered(posts: &[BlogPost]) -> Vec<&BlogPost> {
    // Later additions appear first when multiple posts share a publication date.
    let mut ordered: Vec<_> = posts.iter().rev().collect();
    ordered.sort_by_key(|post| std::cmp::Reverse(post.date));
    ordered
}

pub(crate) fn render(
    site: &Site,
    id: &str,
    posts: &[BlogPost],
    selected: Option<&BlogPost>,
    lang: &str,
) -> String {
    let ordered = ordered(posts);
    let current = selected.or_else(|| ordered.first().copied());
    let mut out = String::from(r#"<div class="blog-layout">"#);
    if let Some(post) = current {
        let path = esc(&local_url(&post_path(id, &post.id), lang));
        let title = label(site, &post.title, lang);
        let heading = if selected.is_some() {
            format!("<h1>{title}</h1>")
        } else {
            format!(r#"<h3><a href="{path}">{title}</a></h3>"#)
        };
        let _ = write!(
            out,
            r#"<article class="blog-post">{heading}<p class="muted"><time datetime="{date}">{date}</time></p>{}</article>"#,
            rich_content(site, &post.html, &post.images, lang),
            date = post.date,
        );
    } else {
        let _ = write!(out, "<p>{}</p>", tr(lang, "No articles yet"));
    }
    out.push_str(r#"<aside class="blog-sidebar">"#);
    if let Some(post) = current.filter(|_| ordered.len() > 1) {
        let archive = tr(lang, "Past articles");
        let level = if selected.is_some() { "h2" } else { "h3" };
        let _ = write!(
            out,
            r#"<nav aria-label="{archive}"><{level}>{archive}</{level}><ul class="blog-archive">"#
        );
        for previous in ordered
            .into_iter()
            .filter(|previous| previous.id != post.id)
        {
            let _ = write!(
                out,
                r#"<li><a href="{}">{}</a><time class="muted" datetime="{date}">{date}</time></li>"#,
                esc(&local_url(&post_path(id, &previous.id), lang)),
                label(site, &previous.title, lang),
                date = previous.date,
            );
        }
        out.push_str("</ul></nav>");
    }
    let _ = write!(
        out,
        r#"<div class="row">{}</div></aside></div>"#,
        feed_links(id, lang)
    );
    out
}

pub(crate) fn feed_links(id: &str, lang: &str) -> String {
    let mut links = String::new();
    for (format, title) in [(Feed::Rss, "RSS"), (Feed::Atom, "Atom")] {
        let path = esc(&local_url(&format!("/blogs/{id}/{}", format.file()), lang));
        let _ = write!(
            links,
            r#"<a href="{path}" rel="alternate" type="{}">{title}</a>"#,
            format.mime()
        );
    }
    links
}

fn midnight(date: NaiveDate) -> DateTime<Utc> {
    date.and_time(chrono::NaiveTime::MIN).and_utc()
}

async fn feed(app: App, id: String, query: Search, format: Feed) -> Web<Response> {
    let site = {
        let mut conn = app.store.read()?;
        let tx = conn.transaction().map_err(anyhow::Error::from)?;
        Site::load(&tx)?
    };
    let widget = site
        .widget(&id)
        .filter(|widget| matches!(widget.body, WidgetBody::Blog { .. }))
        .ok_or_else(|| Error::missing("Blog not found"))?;
    let lang = site.lang(query.lang.as_deref()).to_owned();
    let default = &site.settings.default_language;
    let (title, _) = model::localized(&widget.title, &lang, default);
    let title = if title.is_empty() {
        tr(&lang, "Blog")
    } else {
        title
    }
    .to_owned();
    let origin = app.public_origin.trim_end_matches('/').to_owned();
    let landing = format!("{origin}{}", local_url(&format!("/widgets/{id}"), &lang));
    let alternate = format!(
        "{origin}{}",
        local_url(&format!("/blogs/{id}/{}", format.file()), &lang)
    );
    let body = exports::stream_bytes(move |output| {
        let widget = site.widget(&id).context("Missing blog in feed snapshot")?;
        let WidgetBody::Blog { posts } = &widget.body else {
            anyhow::bail!("Expected blog in feed snapshot")
        };
        let posts = ordered(posts);
        let default = &site.settings.default_language;
        let (author, _) = model::localized(&site.settings.name, &lang, default);
        let updated = posts
            .first()
            .map_or(DateTime::UNIX_EPOCH, |post| midnight(post.date));
        let mut xml = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
        match format {
            Feed::Rss => {
                xml.push_str(
                    r#"<rss version="2.0" xmlns:atom="http://www.w3.org/2005/Atom"><channel>"#,
                );
                element(&mut xml, "title", &title);
                element(&mut xml, "link", &landing);
                element(&mut xml, "description", &format!("{title} · {author}"));
                element(&mut xml, "language", &lang);
                let _ = write!(
                    xml,
                    r#"<atom:link rel="self" href="{}" type="{}"/>"#,
                    esc(&alternate),
                    format.mime()
                );
            }
            Feed::Atom => {
                let _ = write!(
                    xml,
                    r#"<feed xmlns="http://www.w3.org/2005/Atom" xml:lang="{}">"#,
                    esc(&lang)
                );
                element(&mut xml, "id", &alternate);
                element(&mut xml, "title", &title);
                element(
                    &mut xml,
                    "updated",
                    &updated.to_rfc3339_opts(SecondsFormat::Secs, true),
                );
                xml.push_str("<author>");
                element(&mut xml, "name", author);
                xml.push_str("</author>");
                let _ = write!(
                    xml,
                    r#"<link rel="self" href="{}"/><link rel="alternate" href="{}"/>"#,
                    esc(&alternate),
                    esc(&landing)
                );
            }
        }
        output.write_all(xml.as_bytes())?;
        for post in posts {
            xml.clear();
            let (title, _) = model::localized(&post.title, &lang, default);
            let (content, _) = model::localized(&post.html, &lang, default);
            let content = model::html_text(content);
            let path = post_path(&id, &post.id);
            let url = format!("{origin}{}", local_url(&path, &lang));
            let stable_id = format!("{origin}{path}");
            let published = midnight(post.date);
            match format {
                Feed::Rss => {
                    xml.push_str("<item>");
                    element(&mut xml, "title", title);
                    element(&mut xml, "link", &url);
                    element(&mut xml, "guid", &stable_id);
                    element(&mut xml, "pubDate", &published.to_rfc2822());
                    element(&mut xml, "description", &content);
                    xml.push_str("</item>\n");
                }
                Feed::Atom => {
                    xml.push_str("<entry>");
                    element(&mut xml, "id", &stable_id);
                    element(&mut xml, "title", title);
                    element(
                        &mut xml,
                        "updated",
                        &published.to_rfc3339_opts(SecondsFormat::Secs, true),
                    );
                    let _ = write!(xml, r#"<link href="{}"/>"#, esc(&url));
                    element(&mut xml, "content", &content);
                    xml.push_str("</entry>\n");
                }
            }
            output.write_all(xml.as_bytes())?;
        }
        output.write_all(match format {
            Feed::Rss => b"</channel></rss>\n",
            Feed::Atom => b"</feed>\n",
        })?;
        Ok(())
    })
    .await?;
    Ok((
        [(
            header::CONTENT_TYPE,
            format!("{}; charset=utf-8", format.mime()),
        )],
        body,
    )
        .into_response())
}
