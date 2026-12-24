//! A document's original transcript stays available for export, search and
//! corrections. Render only the subset that survives the content editor.
use super::{App, Query, Search, Site, Web, esc, local_url, model, template};
use axum::{http::Uri, response::Html};
use pulldown_cmark::{Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use std::{collections::BTreeMap, fmt::Write};

// Verification instructions must reflect the running software, even where
// the publisher has an earlier PDF edition or no document library at all.
pub(super) async fn manual(app: App, uri: Uri, Query(query): Query<Search>) -> Web<Html<String>> {
    let site = Site::for_store(&app.store.read()?, &app.store)?;
    let lang = site.lang(query.lang.as_deref());
    let mut links = BTreeMap::new();
    let (source, download) = if uri.path() == "/trust/protocol.html" {
        (
            include_str!("../../docs/public-audit-v1.md"),
            r#"<p><a href="/trust/protocol">Markdown</a></p>"#,
        )
    } else {
        let report = site.pages.values().find(|page| {
            page.rows
                .iter()
                .flatten()
                .any(|widget| matches!(widget.body, model::WidgetBody::Traffic { .. }))
        });
        links.insert(
            "http://127.0.0.1:3000/traffic.html".into(),
            report.map_or_else(
                || local_url("/exports", lang),
                |page| crate::layout::path(&site, page, lang),
            ),
        );
        links.insert(
            "../README.md#replication-and-promotion".into(),
            "https://github.com/adamdeprince/logberg/blob/main/README.md#replication-and-promotion"
                .into(),
        );
        links.insert(
            "public-audit-v1.md#daily-traffic".into(),
            "/trust/protocol.html".into(),
        );
        (include_str!("../../docs/traffic.md"), "")
    };
    let title = source
        .lines()
        .next()
        .unwrap_or_default()
        .trim_start_matches("# ");
    let content = render(source, &links, lang, 0).unwrap_or_else(|| super::lines(source));
    let body = format!(r#"<article lang="en">{content}{download}</article>"#);
    Ok(template(&site, lang, title, uri.path(), body))
}

pub(crate) fn markdown(
    source: &str,
    links: &BTreeMap<String, String>,
    lang: &str,
) -> Option<String> {
    // CMS document pages already have an h1 for the document title.
    render(source, links, lang, 1)
}

fn render(
    source: &str,
    links: &BTreeMap<String, String>,
    lang: &str,
    offset: usize,
) -> Option<String> {
    let mut out = String::new();
    let mut header = false;
    let mut in_step = false;
    for event in Parser::new_ext(source, Options::ENABLE_TABLES) {
        // Each step in a tight list is one paragraph in the editor. Avoid
        // turning a loose or nested list into invalid nested paragraphs.
        if in_step
            && matches!(event, Event::Start(ref tag) if !matches!(tag, Tag::Strong | Tag::Emphasis | Tag::Link {..}))
        {
            return None;
        }
        match event {
            Event::Start(Tag::Heading { level, .. }) => {
                let tag = HeadingLevel::try_from(level as usize + offset).ok()?;
                write!(out, "<{tag}>").unwrap();
            }
            Event::End(TagEnd::Heading(level)) => {
                let tag = HeadingLevel::try_from(level as usize + offset).ok()?;
                write!(out, "</{tag}>").unwrap();
            }
            Event::Start(Tag::Strong) => out.push_str("<strong>"),
            Event::End(TagEnd::Strong) => out.push_str("</strong>"),
            Event::Start(Tag::Emphasis) => out.push_str("<em>"),
            Event::End(TagEnd::Emphasis) => out.push_str("</em>"),
            Event::Start(Tag::List(Some(1))) => out.push_str("<ol>"),
            Event::End(TagEnd::List(true)) => out.push_str("</ol>"),
            Event::Start(Tag::Item) => {
                in_step = true;
                out.push_str("<li><p>");
            }
            Event::End(TagEnd::Item) => {
                in_step = false;
                out.push_str("</p></li>");
            }
            // Match the editor's single tbody, scoped column headers and
            // block content inside every cell.
            Event::Start(Tag::Table(_)) => out.push_str("<table><tbody>"),
            Event::End(TagEnd::Table) => out.push_str("</tbody></table>"),
            Event::Start(Tag::TableHead) => {
                header = true;
                out.push_str("<tr>");
            }
            Event::End(TagEnd::TableHead) => {
                header = false;
                out.push_str("</tr>");
            }
            Event::Start(Tag::TableRow) => out.push_str("<tr>"),
            Event::End(TagEnd::TableRow) => out.push_str("</tr>"),
            Event::Start(Tag::TableCell) if header => out.push_str(r#"<th scope="col"><p>"#),
            Event::End(TagEnd::TableCell) if header => out.push_str("</p></th>"),
            Event::Start(Tag::TableCell) => out.push_str("<td><p>"),
            Event::End(TagEnd::TableCell) => out.push_str("</p></td>"),
            Event::Start(Tag::Paragraph) => out.push_str("<p>"),
            Event::End(TagEnd::Paragraph) => out.push_str("</p>"),
            Event::Start(Tag::CodeBlock(_)) => out.push_str("<pre><code>"),
            Event::End(TagEnd::CodeBlock) => out.push_str("</code></pre>"),
            Event::Code(code) => write!(out, "<code>{}</code>", esc(&code)).unwrap(),
            Event::Text(text) => out.push_str(&esc(&text)),
            Event::SoftBreak => out.push(' '),
            Event::HardBreak => out.push_str("<br>"),
            Event::Start(Tag::Link {
                dest_url, title, ..
            }) => {
                let href = links
                    .get(dest_url.as_ref())
                    .map_or(dest_url.as_ref(), String::as_str);
                if !model::link_target(href)
                    || !["https://", "http://", "/"]
                        .iter()
                        .any(|prefix| href.starts_with(prefix))
                {
                    return None;
                }
                let href = if href.starts_with("/documents/") || href.starts_with("/trust/") {
                    local_url(href, lang)
                } else {
                    href.to_owned()
                };
                write!(out, r#"<a href="{}""#, esc(&href)).unwrap();
                if !title.is_empty() {
                    write!(out, r#" title="{}""#, esc(&title)).unwrap();
                }
                out.push('>');
            }
            Event::End(TagEnd::Link) => out.push_str("</a>"),
            _ => return None,
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn https_guide_uses_editor_markup() {
        let source = include_str!("../../docs/https-deployment.md");
        let html = markdown(source, &crate::logberg::https_transcript_links(), "en").unwrap();
        assert!(html.starts_with("<h2>Lögberg HTTPS deployment</h2>"));
        assert!(html.contains("<h3>Staff sign-in</h3>"));
        assert!(html.contains("<code>MUNI_HTTPS_CERT_DIR/&lt;hostname&gt;/</code>"));
        assert!(
            html.contains(r#"<a href="/assets/deploy/muni-certbot-hook.sh">the deploy hook</a>"#)
        );
        assert!(html.contains(" -verify_return_error &lt;/dev/null"));
        assert_eq!(html.matches("<pre><code>").count(), 5);
    }

    #[test]
    fn audit_and_witness_manuals_use_editor_markup() {
        let protocol = markdown(
            include_str!("../../docs/public-audit-v1.md"),
            &BTreeMap::new(),
            "en",
        )
        .unwrap();
        assert_eq!(protocol.matches("<table><tbody>").count(), 3);
        assert!(protocol.contains(r#"<th scope="col"><p>Type</p></th>"#));
        assert!(protocol.contains("<h3>Daily traffic</h3>"));
        let links = crate::logberg::witness_transcript_links("example");
        let witness = markdown(
            include_str!("../../docs/admin-and-witness.md"),
            &links,
            "fr-CA",
        )
        .unwrap();
        assert!(witness.contains("<ol><li><p>Choose"));
        assert_eq!(witness.matches("<li><p>").count(), 3);
        assert!(witness.contains("<h4>Staff roles and approvals</h4>"));
        assert!(witness.contains("<strong>Ordinances</strong>"));
        assert!(witness.contains(r#"href="/documents/example?lang=fr-CA""#));
        assert!(witness.contains(r#"href="/trust/traffic.html?lang=fr-CA""#));
        assert!(witness.contains(r#"<th scope="col"><p>Job</p></th>"#));
    }

    #[test]
    fn no_raw_html_or_unsafe_links() {
        let links = BTreeMap::new();
        for source in [
            "<script>alert(1)</script>",
            "[bad](javascript:alert)",
            "![image](/path)",
            "[missing](../file)",
        ] {
            assert!(markdown(source, &links, "en").is_none());
        }
        assert_eq!(
            markdown("`<a>` & text", &links, "en").unwrap(),
            "<p><code>&lt;a&gt;</code> &amp; text</p>"
        );
        let links = BTreeMap::from([("ref".into(), "//example.com".into())]);
        assert!(markdown("[bad](ref)", &links, "en").is_none());
    }
}
