//! Compare public semantic units. Keep machine values out of prose, including
//! when an image, document or internal link changes but its label stays put.
use super::{Text, Value, esc, local_url, tr};
use anyhow::Result;
use html5ever::tokenizer::{BufferQueue, TagKind, Token, TokenSink, TokenSinkResult, Tokenizer};
use similar::{Algorithm, ChangeTag, DiffTag, TextDiff, capture_diff_slices};
use std::{cell::RefCell, collections::HashSet, fmt::Write as _, ops::Range};

#[derive(Default, PartialEq, Eq, Ord, PartialOrd, Hash, Debug)]
struct Line {
    label: &'static str,
    text: String,
    key: String,
}

#[derive(Default)]
pub(super) struct Lines(Vec<Line>);

impl Lines {
    pub(super) fn push(&mut self, text: String) {
        self.field("", text)
    }
    pub(super) fn extend(&mut self, items: impl IntoIterator<Item = String>) {
        for s in items {
            self.push(s)
        }
    }
    pub(super) fn field(&mut self, label: &'static str, text: String) {
        for part in text.lines() {
            let text = part.split_whitespace().collect::<Vec<_>>().join(" ");
            if !text.is_empty() {
                self.0.push(Line {
                    label,
                    text,
                    key: String::new(),
                });
            }
        }
    }
    pub(super) fn resolve_pages(&mut self, site: &super::Site, lang: &str) {
        for line in &mut self.0 {
            if line.label != "Link destination" {
                continue;
            }
            if let Some(dest) = line.key.strip_prefix("page:") {
                let (id, anchor) = dest.split_once('#').unwrap_or((dest, ""));
                if let Some(page) = site.pages.get(id) {
                    line.text = crate::layout::path(site, page, lang);
                    if !anchor.is_empty() {
                        line.text.push('#');
                        line.text.push_str(anchor);
                    }
                }
            } else if !line.key.is_empty() {
                line.text = tr(lang, "Internal link").into();
            }
        }
    }

    pub(super) fn component(&mut self, id: &str, text: String) {
        self.0.push(Line {
            label: "Page section",
            text,
            key: id.into(),
        });
    }
    pub(super) fn reference(&mut self, label: &'static str, id: &str) {
        self.0.push(Line {
            label,
            key: id.into(),
            text: String::new(),
        });
    }
    pub(super) fn destination(&mut self, target: &str) {
        if target.split_once(':').is_some_and(|(k, _)| {
            matches!(
                k,
                "page" | "document" | "placement" | "widget" | "ordinance_item"
            )
        }) {
            self.reference("Link destination", target);
        } else {
            self.field("Link destination", target.into())
        }
    }
    pub(super) fn layout(&mut self, b: &crate::layout::Block, local: &impl Fn(&Text) -> String) {
        let label = match b.kind.as_str() {
            "heading" | "title" | "subheading" => "Heading",
            "paragraph" => "Paragraph",
            "link" => "Link text",
            _ => "",
        };
        self.field(label, local(&b.text));
        self.field("Accessible name", local(&b.label));
        if b.kind == "link" {
            self.destination(&b.target)
        }
        if b.kind == "image" {
            self.reference("Image", &b.asset);
            self.field("Alternative text", local(&b.alt));
        }
        for child in &b.children {
            self.layout(child, local)
        }
    }

    pub(super) fn rich(&mut self, html: &str) {
        #[derive(Default)]
        struct Rich {
            lines: Lines,
            label: &'static str,
            text: String,
        }
        impl Rich {
            fn flush(&mut self) {
                self.lines.field(self.label, std::mem::take(&mut self.text));
            }
        }
        #[derive(Default)]
        struct Sink(RefCell<Rich>);
        impl TokenSink for Sink {
            type Handle = ();
            fn process_token(&self, token: Token, _: u64) -> TokenSinkResult<()> {
                let mut r = self.0.borrow_mut();
                match token {
                    Token::CharacterTokens(text) => r.text.push_str(&text),
                    Token::TagToken(tag) => {
                        let start = tag.kind == TagKind::StartTag;
                        let attr = |name: &str| {
                            tag.attrs
                                .iter()
                                .find(|a| &*a.name.local == name)
                                .map(|a| a.value.as_ref())
                        };
                        match tag.name.as_ref() {
                            "p" | "li" | "br" | "td" | "th" | "blockquote" | "pre" | "div"
                            | "figcaption" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                                r.flush();
                                r.label = if start && tag.name.starts_with('h') {
                                    "Heading"
                                } else {
                                    "Paragraph"
                                };
                            }
                            "a" if start => {
                                r.flush();
                                if let Some(dest) = attr("data-target").or_else(|| attr("href")) {
                                    r.lines.destination(dest)
                                }
                                if let Some(label) = attr("aria-label") {
                                    r.lines.field("Accessible name", label.into())
                                }
                            }
                            "img" if start => {
                                r.flush();
                                if let Some(src) = attr("src") {
                                    r.lines.reference("Image", src)
                                }
                                if let Some(alt) = attr("alt") {
                                    r.lines.field("Alternative text", alt.into())
                                }
                            }
                            _ => (),
                        }
                    }
                    _ => (),
                }
                TokenSinkResult::Continue
            }
        }
        let input = BufferQueue::default();
        input.push_back(html.into());
        let parser = Tokenizer::new(Sink::default(), Default::default());
        let _ = parser.feed(&input);
        parser.end();
        let mut r = parser.sink.0.into_inner();
        r.flush();
        self.0.extend(r.lines.0);
    }
}

struct Region {
    left: Range<usize>,
    right: Range<usize>,
}
// Shared per-request work budget for both block alignment and word edits.
// Myers uses linear scratch space, but disjoint sequences can still take
// quadratic time. Charge the squared frontier bound before doing any work.
// The fallback always shows both complete unmatched slices.
const WORK: usize = 4_000_000;
fn fits(a: usize, b: usize, budget: &mut usize) -> bool {
    let cost = a.checked_add(b).and_then(|n| n.checked_mul(n));
    if let Some(rest) = cost.and_then(|n| budget.checked_sub(n)) {
        *budget = rest;
        true
    } else {
        false
    }
}
fn regions(a: &[Line], b: &[Line], budget: &mut usize) -> (Vec<Region>, bool) {
    let start = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let end = a[start..]
        .iter()
        .rev()
        .zip(b[start..].iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    let left = start..a.len() - end;
    let right = start..b.len() - end;
    if left.is_empty() && right.is_empty() {
        return (vec![], false);
    }
    if left.is_empty() || right.is_empty() {
        return (vec![Region { left, right }], false);
    }
    if !fits(left.len(), right.len(), budget) {
        return (vec![Region { left, right }], true);
    }
    let offset = |r: Range<usize>| r.start + start..r.end + start;
    let ops = capture_diff_slices(Algorithm::Myers, &a[left], &b[right]);
    (
        ops.into_iter()
            .filter(|op| op.tag() != DiffTag::Equal)
            .map(|op| Region {
                left: offset(op.old_range()),
                right: offset(op.new_range()),
            })
            .collect(),
        false,
    )
}

fn marked(text: &str, added: bool, lang: &str) -> String {
    let (tag, label) = if added {
        ("ins", "Added text")
    } else {
        ("del", "Removed text")
    };
    format!(
        r#"<{tag}><span class="visually-hidden">{} </span>{}</{tag}>"#,
        tr(lang, label),
        esc(text)
    )
}
fn words(left: &str, right: &str, lang: &str, budget: &mut usize, full: bool) -> (String, String) {
    if !fits(left.len(), right.len(), budget) {
        // An edit to the last word of a book-sized paragraph must still
        // be near the top. Trim common words in linear time, on UTF-8 boundaries.
        let prefix = left
            .split_inclusive(' ')
            .zip(right.split_inclusive(' '))
            .take_while(|(a, b)| a == b)
            .map(|(a, _)| a.len())
            .sum::<usize>();
        let suffix = left[prefix..]
            .split_inclusive(' ')
            .rev()
            .zip(right[prefix..].split_inclusive(' ').rev())
            .take_while(|(a, b)| a == b)
            .map(|(a, _)| a.len())
            .sum::<usize>();
        let side = |s: &str, add| {
            let end = s.len() - suffix;
            let fold = |part: &str| {
                if full || part.is_empty() {
                    esc(part)
                } else {
                    format!(
                        r#"<details class="unchanged"><summary>{}</summary>{}</details>"#,
                        tr(lang, "Unchanged content"),
                        esc(part)
                    )
                }
            };
            format!(
                "{}{}{}",
                fold(&s[..prefix]),
                marked(&s[prefix..end], add, lang),
                fold(&s[end..])
            )
        };
        return (side(left, false), side(right, true));
    }
    let (mut a, mut b) = (String::new(), String::new());
    for c in TextDiff::from_words(left, right).iter_all_changes() {
        match c.tag() {
            ChangeTag::Equal => {
                a.push_str(&esc(c.value()));
                b.push_str(&esc(c.value()))
            }
            ChangeTag::Delete => a.push_str(&marked(c.value(), false, lang)),
            ChangeTag::Insert => b.push_str(&marked(c.value(), true, lang)),
        }
    }
    (a, b)
}
fn line(l: &Line, lang: &str, text: String) -> String {
    let label = tr(lang, l.label);
    let sep = if !label.is_empty() && !text.is_empty() {
        " · "
    } else {
        ""
    };
    format!(r#"<div class="edit-line" dir="auto"><strong>{label}</strong>{sep}{text}</div>"#)
}
fn unchanged(
    out: &mut String,
    lines: &[Line],
    leading: bool,
    trailing: bool,
    full: bool,
    lang: &str,
) {
    // One complete semantic unit of context on each adjacent edge.
    let first = usize::from(!leading);
    let last = lines.len().saturating_sub(usize::from(!trailing));
    let fold = last > first;
    for (i, l) in lines.iter().enumerate() {
        if fold && i == first {
            let open = if full { " open" } else { "" };
            let _ = write!(
                out,
                r#"<details class="unchanged"{open}><summary>{} ({})</summary>"#,
                tr(lang, "Unchanged content"),
                last - first
            );
        }
        out.push_str(&line(l, lang, esc(&l.text)));
        if fold && i + 1 == last {
            out.push_str("</details>")
        }
    }
}

pub(super) fn render(
    out: &mut String,
    left: &Lines,
    right: &Lines,
    lang: &str,
    route: &str,
    full: bool,
    different: bool,
) {
    let (a, b) = (&left.0, &right.0);
    let mut budget = WORK;
    let (changes, fallback) = regions(a, b, &mut budget);
    let metadata = changes.is_empty() && different;
    let n = changes.len() + usize::from(metadata);
    let toggle = if full {
        route.into()
    } else {
        format!("{route}?full=true")
    };
    let _ = write!(
        out,
        r#"<div class="history-actions"><strong>{} · {n}</strong><a href="{}">{}</a></div>"#,
        tr(lang, "Changed regions"),
        esc(&local_url(&toggle, lang)),
        tr(
            lang,
            if full {
                "Show changes first"
            } else {
                "Show complete comparison"
            }
        )
    );
    if n == 0 {
        let _ = write!(
            out,
            "<p>{}</p>",
            tr(
                lang,
                "No visible change in this language. See the technical comparison for other changes."
            )
        );
    } else {
        let _ = write!(
            out,
            r##"<nav class="history-actions" aria-label="{}"><a href="#change-1">{}</a>"##,
            tr(lang, "Changed regions"),
            tr(lang, "Jump to first change")
        );
        for i in 1..=n {
            let _ = write!(
                out,
                r##"<a href="#change-{i}" aria-label="{} {i}">{i}</a>"##,
                tr(lang, "Change")
            );
        }
        out.push_str("</nav>");
    }
    if fallback {
        let _ = write!(
            out,
            "<p>{}</p>",
            tr(
                lang,
                "Large comparison. The entire changed span is shown as one replacement."
            )
        );
    }
    let old: HashSet<_> = changes.iter().flat_map(|r| &a[r.left.clone()]).collect();
    let new: HashSet<_> = changes.iter().flat_map(|r| &b[r.right.clone()]).collect();
    let mut pos = 0;
    out.push_str(r#"<div class="comparison">"#);
    if metadata {
        let _ = write!(
            out,
            r##"<section id="change-1" tabindex="-1"><h2>{} 1 · {}</h2><p>{}</p></section>"##,
            tr(lang, "Change"),
            tr(lang, "Metadata or other languages"),
            tr(
                lang,
                "No visible change in this language. See the technical comparison for other changes."
            )
        );
    }
    for (index, r) in changes.iter().enumerate() {
        let i = index + 1;
        unchanged(out, &a[pos..r.left.start], index == 0, false, full, lang);
        pos = r.left.end;
        let (before, after) = (&a[r.left.clone()], &b[r.right.clone()]);
        let label =
            if before.iter().any(|l| new.contains(l)) || after.iter().any(|l| old.contains(l)) {
                "Reordered content"
            } else if before.is_empty() {
                "Addition"
            } else if after.is_empty() {
                "Removal"
            } else if before.iter().any(|l| l.label == "Document file") {
                "Document replaced"
            } else {
                "Edit"
            };
        let _ = write!(
            out,
            r#"<section id="change-{i}" tabindex="-1"><div class="history-actions"><h2>{} {i} · {}</h2>"#,
            tr(lang, "Change"),
            tr(lang, label)
        );
        if i > 1 {
            let _ = write!(
                out,
                r##"<a href="#change-{}">{}</a>"##,
                i - 1,
                tr(lang, "Previous change")
            );
        }
        if i < n {
            let _ = write!(
                out,
                r##"<a href="#change-{}">{}</a>"##,
                i + 1,
                tr(lang, "Next change")
            );
        }
        out.push_str(r#"</div><div class="history-versions">"#);
        let mut sides = [String::new(), String::new()];
        for j in 0..before.len().max(after.len()) {
            match (before.get(j), after.get(j)) {
                (Some(x), Some(y)) if x.label == y.label && x.key == y.key && x.text != y.text => {
                    let (l, r) = words(&x.text, &y.text, lang, &mut budget, full);
                    sides[0].push_str(&line(x, lang, l));
                    sides[1].push_str(&line(y, lang, r));
                }
                (x, y) => {
                    for (side, l) in [x, y].into_iter().enumerate() {
                        if let Some(l) = l {
                            let text = if l.text.is_empty() {
                                tr(lang, l.label)
                            } else {
                                &l.text
                            };
                            let markup = marked(text, side == 1, lang);
                            sides[side].push_str(&if l.text.is_empty() {
                                format!("<p>{markup}</p>")
                            } else {
                                line(l, lang, markup)
                            });
                        }
                    }
                }
            }
        }
        for (label, side) in ["Before", "After"].into_iter().zip(sides) {
            let _ = write!(
                out,
                r#"<section class="panel"><h3>{}</h3><div class="history-text">{}</div></section>"#,
                tr(lang, label),
                if side.is_empty() {
                    tr(lang, "No published content.")
                } else {
                    &side
                }
            );
        }
        out.push_str("</div></section>");
    }
    unchanged(out, &a[pos..], changes.is_empty(), true, full, lang);
    out.push_str("</div>");
}

// Only the published resource, never the surrounding operation, private
// change set, user data or an inactive emergency message.
pub(super) fn technical(
    out: &mut String,
    kind: &str,
    a: Option<&Value>,
    b: Option<&Value>,
    lang: &str,
) -> Result<()> {
    let _ = write!(
        out,
        r#"<details class="technical"><summary>{}</summary><div class="history-versions">"#,
        tr(lang, "Technical comparison")
    );
    let published = |version: Option<&Value>| {
        let mut value = version.cloned().unwrap_or_default();
        if kind == "settings"
            && let Some(map) = value.as_object_mut()
        {
            map.remove("emergency");
        }
        if kind == "emergency" {
            let msg = value.get("message").unwrap_or(&value["emergency"]);
            value = if msg["active"] == true {
                msg.clone()
            } else {
                Value::Null
            };
        }
        value
    };
    let mut old = published(a);
    let mut new = published(b);
    // Remove identical branches in tandem. For arrays, preserve indices
    // using sparse objects only when both sides have the same length.
    fn changes(old: &mut Value, new: &mut Value) {
        match (old, new) {
            (Value::Object(a), Value::Object(b)) => {
                a.retain(|k, left| {
                    if let Some(right) = b.get_mut(k) {
                        if left == right {
                            b.remove(k);
                            return false;
                        }
                        changes(left, right);
                    }
                    true
                });
            }
            (a @ Value::Array(_), b @ Value::Array(_)) => {
                let (Some(l), Some(r)) = (a.as_array_mut(), b.as_array_mut()) else {
                    return;
                };
                if l.len() != r.len() {
                    return;
                }
                let (mut before, mut after) = (serde_json::Map::new(), serde_json::Map::new());
                for (i, (x, y)) in l.iter_mut().zip(r).enumerate() {
                    if x != y {
                        changes(x, y);
                        before.insert(i.to_string(), x.take());
                        after.insert(i.to_string(), y.take());
                    }
                }
                *a = Value::Object(before);
                *b = Value::Object(after);
            }
            _ => {}
        }
    }
    changes(&mut old, &mut new);
    for (label, value) in [("Before", old), ("After", new)] {
        let _ = write!(
            out,
            "<div><h2>{}</h2><pre><code>{}</code></pre></div>",
            tr(lang, label),
            esc(&serde_json::to_string_pretty(&value)?)
        );
    }
    out.push_str("</div></details>");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn compare(a: &str, b: &str, full: bool) -> String {
        let (mut left, mut right) = (Lines::default(), Lines::default());
        left.rich(a);
        right.rich(b);
        let mut out = String::new();
        render(
            &mut out,
            &left,
            &right,
            "en",
            "/trust/1/page/test",
            full,
            false,
        );
        out
    }
    #[test]
    fn semantic_links_alt_text_and_headings() {
        let a = r#"<h2>Hours</h2><p><a href="/one">Go</a></p><img src="/a" alt="Log">"#;
        let b = r#"<h2>Dates</h2><p><a href="/two">Go</a></p><img src="/b" alt="Map">"#;
        let html = compare(a, b, false);
        for s in [
            "Heading",
            "Link destination",
            "/one",
            "/two",
            "Image",
            "Alternative text",
            "Log",
            "Map",
            "Next change",
            "Previous change",
            "id=\"change-2\"",
            "href=\"#change-1\"",
            "<ins>",
            "<del>",
        ] {
            assert!(html.contains(s), "{s}: {html}");
        }
        assert!(!html.contains("<img"));
        assert!(
            compare("<p>one   two</p>", "<p>one two</p>", false).contains("Changed regions · 0")
        );
    }
    #[test]
    fn insert_remove_replace_reorder_and_context() {
        let a = "<p>a</p><p>b</p><p>c</p><p>d</p><p>e</p><p>f</p><p>g</p>";
        let b = "<p>z</p><p>a</p><p>b</p><p>c</p><p>x</p><p>e</p><p>f</p>";
        let html = compare(a, b, false);
        for s in [
            "Addition",
            "Removal",
            "Edit",
            "Changed regions · 3",
            "<details class=\"unchanged\">",
            "<section id=\"change-3\"",
            "Added text",
            "Removed text",
        ] {
            assert!(html.contains(s), "{s}: {html}");
        }
        assert!(compare(a, b, true).contains("class=\"unchanged\" open"));
        assert!(
            compare("<p>A</p><p>B</p>", "<p>B</p><p>A</p>", false).contains("Reordered content")
        );
    }
    #[test]
    fn long_prefix_is_folded_before_budget_and_fallback_is_complete() {
        let prefix = "<p>unchanged</p>".repeat(12000);
        let html = compare(
            &format!("{prefix}<p>last old</p>"),
            &format!("{prefix}<p>last new</p>"),
            false,
        );
        assert!(html.contains("Unchanged content (11999)") && html.contains("Changed regions · 1"));
        assert!(html.contains("old</del>") && html.contains("new</ins>"));
        assert!(!html.contains("Large comparison"));
        let fallback = compare(
            &"<p>apple</p>".repeat(6000),
            &"<p>cherry</p>".repeat(6100),
            false,
        );
        assert!(fallback.contains("Large comparison"));
        assert_eq!(fallback.matches("apple").count(), 6000);
        assert_eq!(fallback.matches("cherry").count(), 6100);
        assert!(!fits(usize::MAX, 1, &mut 100));
    }
    #[test]
    fn single_long_paragraph_and_file_replacement() {
        let prefix = "Québec ".repeat(10000);
        let html = compare(
            &format!("<p>{prefix}one</p>"),
            &format!("<p>{prefix}two</p>"),
            false,
        );
        assert!(
            html.contains("</details><del>")
                && html.contains("one</del>")
                && html.contains("two</ins>")
        );
        let (mut a, mut b) = (Lines::default(), Lines::default());
        a.reference("Document file", "digest-a");
        b.reference("Document file", "digest-b");
        let mut out = String::new();
        render(&mut out, &a, &b, "en", "/trust", false, true);
        assert!(out.contains("Document replaced"));
        assert!(!out.contains("digest-a"));
    }

    #[test]
    fn metadata_only_and_inactive_alert() {
        let mut out = String::new();
        let a = serde_json::json!({"title":{"en":"Same"},"background":"#eeeeee"});
        let b = serde_json::json!({"title":{"en":"Same"},"background":"#ffffff"});
        render(
            &mut out,
            &Lines::default(),
            &Lines::default(),
            "en",
            "/trust",
            false,
            true,
        );
        assert!(out.contains("Metadata or other languages") && out.contains("id=\"change-1\""));
        technical(&mut out, "page", Some(&a), Some(&b), "es").unwrap();
        assert!(
            out.contains("Comparación técnica")
                && out.contains("#eeeeee")
                && out.contains("#ffffff")
        );
        let alert = serde_json::json!({"message":{"active":false,"title":{"en":"secret"}}});
        technical(&mut out, "emergency", None, Some(&alert), "en").unwrap();
        assert!(!out.contains("secret"));
    }
}
