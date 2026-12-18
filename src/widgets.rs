use std::{
    collections::{BTreeMap, BTreeSet},
    sync::LazyLock,
};

use anyhow::{Context, Result, ensure};
use regex::{Captures, Regex};
use rusqlite::Connection;
use serde_json::Value;

use crate::{
    model::{self, Edit, FieldType, Link, MenuItem, Page, Text, Widget, WidgetBody},
    store,
};

pub type Pages = BTreeMap<String, Page>;
pub type Edits = BTreeMap<(String, String), Edit>;

pub fn published_pages(conn: &Connection) -> Result<Pages> {
    let mut pages = Pages::new();
    store::for_each(conn, "page", |id, value| {
        pages.insert(id.to_owned(), model::decode(value, "page")?);
        Ok(())
    })?;
    Ok(pages)
}

pub fn overlay<'a>(pages: &mut Pages, edits: impl Iterator<Item = &'a Edit>) -> Result<()> {
    for edit in edits {
        if edit.kind != "page" {
            continue;
        }
        if let Some(value) = &edit.value {
            pages.insert(edit.target.clone(), model::decode(value.clone(), "page")?);
        } else {
            pages.remove(&edit.target);
        }
    }
    Ok(())
}

pub fn synchronize(
    conn: &Connection,
    draft: &str,
    before: Pages,
    pending: &mut Edits,
    changed: &mut BTreeSet<(String, String)>,
) -> Result<()> {
    let mut after = before.clone();
    overlay(
        &mut after,
        changed.iter().filter_map(|key| pending.get(key)),
    )?;
    let mut seen = BTreeSet::new();
    let shared: BTreeSet<_> = after
        .values()
        .flat_map(|page| page.rows.iter().flatten())
        .filter_map(|widget| (!seen.insert(&widget.id)).then_some(&widget.id))
        .collect();
    if shared.is_empty() {
        return Ok(());
    }
    let previous: BTreeMap<_, _> = before
        .values()
        .flat_map(|page| page.rows.iter().flatten())
        .filter(|widget| shared.contains(&widget.id))
        .map(|widget| Ok((&widget.id, widget.definition()?)))
        .collect::<Result<_>>()?;
    let mut updates = BTreeMap::new();
    for (_, id) in changed.iter().filter(|(kind, _)| kind == "page") {
        if let Some(page) = after.get(id) {
            for widget in page
                .rows
                .iter()
                .flatten()
                .filter(|widget| shared.contains(&widget.id))
            {
                let definition = widget.definition()?;
                if previous.get(&widget.id) == Some(&definition) {
                    continue;
                }
                if let Some(existing) = updates.insert(widget.id.clone(), definition.clone()) {
                    ensure!(
                        existing == definition,
                        "Two placements of the same widget contain different edits"
                    );
                }
            }
        }
    }
    for (id, mut page) in after {
        let mut updated = false;
        for widget in page.rows.iter_mut().flatten() {
            if let Some(definition) = updates.get(&widget.id)
                && widget.definition()? != *definition
            {
                let mut shared: Widget = model::decode(definition.clone(), "widget")?;
                shared.placement.clone_from(&widget.placement);
                *widget = shared;
                updated = true;
            }
        }
        if !updated {
            continue;
        }
        let key = ("page".to_owned(), id.clone());
        let base = match pending.get(&key) {
            Some(edit) => edit.base,
            None => store::object(conn, "page", &id)?.map(|page| page.revision),
        };
        pending.insert(
            key.clone(),
            Edit {
                draft: draft.into(),
                kind: key.0.clone(),
                target: id,
                base,
                value: Some(model::validate("page", serde_json::to_value(page)?)?),
            },
        );
        changed.insert(key);
    }
    Ok(())
}

// The markup comes from the rich-text sanitizer. Match whole quoted attributes
// so link-like text in a title or label never becomes a destination.
static ANCHOR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"<a(?:\s(?:[^>"']|"[^"]*"|'[^']*')*)?>"#).unwrap());
static ATTR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"([a-zA-Z_:-][a-zA-Z0-9_:.\-]*)\s*=\s*(?:"([^"]*)"|'([^']*)')"#).unwrap()
});

fn target(tag: &str) -> Option<String> {
    let mut href = None;
    for attr in ATTR.captures_iter(tag) {
        let value = attr.get(2).or_else(|| attr.get(3)).unwrap().as_str();
        match &attr[1] {
            "data-target" => return link_ref(value),
            "href" => href = Some(value),
            _ => {}
        }
    }
    href.and_then(link_ref)
}

pub fn render_links(
    html: &str,
    resolve: impl Fn(&str) -> Option<String>,
) -> std::borrow::Cow<'_, str> {
    if !html.contains("placement") {
        return html.into();
    }
    ANCHOR.replace_all(html, |anchor: &Captures<'_>| {
        let tag = &anchor[0];
        let Some(target) = target(tag).filter(|value| value.starts_with("placement:")) else {
            return tag.to_owned();
        };
        let Some(href) = resolve(&target) else {
            return tag.to_owned();
        };
        let mut has_href = false;
        let href = crate::public::esc(&href);
        let tag = ATTR.replace_all(tag, |attr: &Captures<'_>| {
            if &attr[1] == "href" {
                has_href = true;
                format!(r#"href="{href}""#)
            } else {
                attr[0].to_owned()
            }
        });
        if has_href {
            tag.into_owned()
        } else {
            format!(r#"<a href="{href}"{}"#, &tag[2..])
        }
    })
}

fn link_ref(value: &str) -> Option<String> {
    for (prefix, kind) in [
        ("placement:", "placement"),
        ("/go/placement/", "placement"),
        ("widget:", "widget"),
        ("/go/widget/", "widget"),
        ("/widgets/", "widget"),
    ] {
        if let Some(id) = value
            .strip_prefix(prefix)
            .and_then(|id| id.split(['?', '#']).next())
            .filter(|id| model::identifier(id))
        {
            return Some(format!("{kind}:{id}"));
        }
    }
    None
}

type Links = BTreeSet<String>;

fn from_html(html: &Text, found: &mut Links) {
    for value in html
        .values()
        .filter(|value| value.contains("placement") || value.contains("widget"))
    {
        found.extend(
            ANCHOR
                .find_iter(value)
                .filter_map(|tag| target(tag.as_str())),
        );
    }
}

fn from_links<'a>(links: impl Iterator<Item = &'a Link>, output: &mut Links) {
    let mut remaining: Vec<_> = links.collect();
    while let Some(link) = remaining.pop() {
        output.extend(link_ref(&link.target));
        remaining.extend(&link.children);
    }
}

fn from_page(page: &Page) -> Links {
    let mut found = Links::new();
    for widget in page.rows.iter().flatten() {
        match &widget.body {
            WidgetBody::Layout { block } => {
                found.extend(block.walk().filter_map(|b| link_ref(&b.target)))
            }
            WidgetBody::Content { html, .. } => from_html(html, &mut found),
            WidgetBody::Blog { posts } => posts
                .iter()
                .for_each(|post| from_html(&post.html, &mut found)),
            WidgetBody::Menu { links, .. } => {
                from_links(links.iter().filter_map(MenuItem::link), &mut found);
                for link in links {
                    if let MenuItem::Html { html, .. } = link {
                        from_html(html, &mut found);
                    }
                }
            }
            WidgetBody::Contact { links, .. } => from_links(links.iter(), &mut found),
            WidgetBody::ServiceGuide { guide } => from_links(guide.actions.iter(), &mut found),
            _ => {}
        }
    }
    found
}

fn destinations(pages: &Pages) -> Links {
    let widgets = pages.values().flat_map(|page| page.rows.iter().flatten());
    let mut destinations = Links::new();
    for widget in widgets {
        destinations.insert(format!("widget:{}", widget.id));
        if widget.body.placeable() {
            destinations.insert(format!("placement:{}", widget.placement_id()));
        }
    }
    destinations
}

pub fn validate_links(
    conn: &Connection,
    before: &Pages,
    after: &Pages,
    edits: &[Edit],
    settings: &model::Settings,
) -> Result<()> {
    let old = destinations(before);
    let new = destinations(after);
    let check = |links: Links, previous: Links, resource: &str| -> Result<()> {
        if let Some(missing) = links
            .difference(&new)
            .find(|target| old.contains(*target) || !previous.contains(*target))
        {
            anyhow::bail!("Repair the widget link in {resource} before publishing ({missing})");
        }
        Ok(())
    };
    for (id, page) in after {
        check(
            from_page(page),
            before.get(id).map(from_page).unwrap_or_default(),
            &format!("page {}", page.slug),
        )?;
    }
    let fields = |pages: &Pages, settings: &model::Settings| {
        let mut by_widget = BTreeMap::new();
        for widget in pages.values().flat_map(|page| page.rows.iter().flatten()) {
            if let WidgetBody::Records { fields } | WidgetBody::Calendar { fields } = &widget.body {
                let fields = if widget.calendar_sources.is_empty() {
                    fields
                } else {
                    &settings.calendar_fields
                };
                for source in widget.record_sources() {
                    by_widget.insert(
                        source.clone(),
                        fields
                            .iter()
                            .filter(|field| field.kind == FieldType::Link)
                            .map(|field| field.name.clone())
                            .collect::<Vec<_>>(),
                    );
                }
            }
        }
        by_widget
    };
    let old_fields = fields(before, &crate::workflow::settings(conn)?);
    let new_fields = fields(after, settings);
    for kind in ["record", "ordinance_item"] {
        let extract = |value: &Value,
                       schema: &BTreeMap<String, Vec<String>>,
                       visible: &Links|
         -> Result<Links> {
            let mut found = Links::new();
            if let Some(widget) = value["widget"].as_str() {
                if kind == "record" {
                    if let Some(fields) = schema.get(widget) {
                        found.extend(
                            fields
                                .iter()
                                .filter_map(|field| value["fields"][field].as_str())
                                .filter_map(link_ref),
                        );
                    }
                } else if visible.contains(&format!("widget:{widget}"))
                    && let Some(html) = value.get("html")
                {
                    from_html(&model::decode(html.clone(), "ordinance text")?, &mut found);
                }
            }
            Ok(found)
        };
        let staged: BTreeMap<_, _> = edits
            .iter()
            .filter(|edit| edit.kind == kind)
            .map(|edit| (edit.target.as_str(), edit.value.as_ref()))
            .collect();
        store::for_each(conn, kind, |id, value| {
            let next = staged.get(id).copied().unwrap_or(Some(&value));
            if let Some(next) = next {
                check(
                    extract(next, &new_fields, &new)?,
                    extract(&value, &old_fields, &old)?,
                    &format!("{kind} {id}"),
                )?;
            }
            Ok(())
        })?;
        for (id, value) in staged {
            if let Some(value) = value
                && store::object(conn, kind, id)?.is_none()
            {
                check(
                    extract(value, &new_fields, &new)?,
                    Links::new(),
                    &format!("{kind} {id}"),
                )?;
            }
        }
    }
    if let Some(message) = crate::workflow::settings(conn)?.active_emergency() {
        let mut found = Links::new();
        from_html(&message.html, &mut found);
        check(found.clone(), found, "the active emergency message")
            .context("Update the active alert before removing its destination")?;
    }
    Ok(())
}
