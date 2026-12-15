use serde_json::Value;
use std::borrow::Cow;
use std::{collections::HashMap, path::Path, sync::Arc, time::Duration};

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use sha2::{Digest, Sha256};
use unicode_categories::UnicodeCategories;
use unicode_normalization::UnicodeNormalization;

use crate::{
    embedding::{self, Bge},
    model::{self, Document, Link, OrdinanceItem, Record, Text, Widget, WidgetBody},
    ordinance::Outline,
    public::{Site, tr},
    store::{self, Store},
};

#[derive(Clone, Default)]
pub struct SearchIndex {
    engine: Option<Arc<Bge>>,
}

pub struct Hit {
    pub title: String,
    pub url: String,
    pub snippet: String,
}

impl SearchIndex {
    pub fn with_model(path: &Path) -> Result<Self> {
        Ok(Self {
            engine: Some(Arc::new(Bge::load(path)?)),
        })
    }

    pub fn load() -> Result<Self> {
        if let Some(path) = std::env::var_os("MUNI_SEARCH_MODEL") {
            return Self::with_model(Path::new(&path));
        }
        let path = Path::new(embedding::DEFAULT_PATH);
        if path.is_dir() && path.join("model.safetensors").is_file() {
            Self::with_model(path)
        } else {
            tracing::info!(
                "BGE model files are missing. Run make search-model to enable semantic search."
            );
            Ok(Self::default())
        }
    }

    pub fn start(&self, store: Store) {
        if self.engine.is_none() {
            return;
        }
        let index = self.clone();
        tokio::spawn(async move {
            loop {
                let (index, store) = (index.clone(), store.clone());
                match crate::block(move || index.index_next(&store)).await {
                    Ok(true) => (),
                    Ok(false) => tokio::time::sleep(Duration::from_millis(750)).await,
                    Err(error) => {
                        tracing::warn!(%error, "Search index worker will retry");
                        tokio::time::sleep(Duration::from_secs(5)).await;
                    }
                }
            }
        });
    }

    pub fn index_next(&self, store: &Store) -> Result<bool> {
        let Some(engine) = &self.engine else {
            return Ok(false);
        };
        reconcile(store)?;
        let candidate: Option<(String, String, String)> = store
            .read()?
            .query_row(
                "SELECT e.fingerprint, e.title, e.body FROM search_entries e
             WHERE NOT EXISTS (
                 SELECT 1 FROM search_vectors v WHERE v.fingerprint=e.fingerprint AND v.model=?1
             ) ORDER BY e.kind, e.id, e.language LIMIT 1",
                [embedding::CACHE_MODEL],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((fingerprint, title, body)) = candidate else {
            return Ok(false);
        };
        let vectors = engine.passages(&title, &body)?;
        let mut bytes = Vec::new();
        if let Some(vector) = vectors.first() {
            let size = vectors
                .len()
                .checked_mul(vector.len())
                .and_then(|count| count.checked_mul(size_of::<f32>()))
                .context("Search vector data is too large")?;
            bytes.try_reserve_exact(size)?;
        }
        for vector in vectors {
            for value in vector {
                bytes.extend_from_slice(&value.to_le_bytes());
            }
        }
        store.lock()?.execute(
            "INSERT OR IGNORE INTO search_vectors(fingerprint,model,embedding)
             SELECT ?1,?2,?3 WHERE EXISTS (SELECT 1 FROM search_entries WHERE fingerprint=?1)",
            params![fingerprint, embedding::CACHE_MODEL, bytes],
        )?;
        Ok(true)
    }

    pub fn search(
        &self,
        store: &Store,
        language: Option<&str>,
        query: &str,
        scope: Option<&str>,
    ) -> Result<Vec<Hit>> {
        let query_words = terms(query);
        if query_words.is_empty() {
            return Ok(Vec::new());
        }
        let mut lexical_words: Vec<_> = query_words
            .iter()
            .filter(|word| !connector(word))
            .cloned()
            .collect();
        if lexical_words.is_empty() {
            lexical_words = query_words;
        }
        lexical_words.sort_unstable();
        lexical_words.dedup();

        if store.is_preview() {
            let mut conn = store.read()?;
            let tx = conn.transaction()?;
            tx.execute_batch(
                "CREATE TEMP TABLE search_entries AS SELECT * FROM main.search_entries WHERE 0;
                 CREATE TEMP TABLE search_dirty AS SELECT * FROM main.search_dirty WHERE 0;
                 CREATE TEMP TABLE search_vectors AS SELECT * FROM main.search_vectors WHERE 0;
                 INSERT INTO search_dirty(kind,id) VALUES ('settings','site');",
            )?;
            refresh_entries(&tx)?;
            return search_snapshot(&tx, store, language, scope, &lexical_words, &[]);
        }

        let query_vectors = match &self.engine {
            Some(engine) => engine.query(query)?,
            None => Vec::new(),
        };
        // Query projections and resolve ownership inside a single read snapshot.
        // Reconcile only when that snapshot shows pending index updates.
        let mut conn = store.read()?;
        loop {
            let tx = conn.transaction()?;
            if !dirty(&tx)? {
                return search_snapshot(
                    &tx,
                    store,
                    language,
                    scope,
                    &lexical_words,
                    &query_vectors,
                );
            }
            tx.rollback()?;
            reconcile(store)?;
        }
    }
}

fn dirty(conn: &Connection) -> Result<bool> {
    Ok(
        conn.query_row("SELECT EXISTS(SELECT 1 FROM search_dirty)", [], |row| {
            row.get(0)
        })?,
    )
}

fn reconcile(store: &Store) -> Result<()> {
    if !dirty(&store.read()?)? {
        return Ok(());
    }
    let mut conn = store.lock()?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    refresh_entries(&tx)?;
    tx.commit()?;
    Ok(())
}

fn search_snapshot(
    conn: &Connection,
    store: &Store,
    language: Option<&str>,
    scope: Option<&str>,
    lexical_words: &[String],
    query_vectors: &[Vec<f32>],
) -> Result<Vec<Hit>> {
    let site = Site::for_store(conn, store)?;
    let language = site.lang(language);
    let widgets = widget_owners(&site);
    if let Some(scope) = scope {
        ensure!(
            widgets.get(scope).is_some_and(|(_, widget)| matches!(
                widget.body,
                WidgetBody::Documents
                    | WidgetBody::Records { .. }
                    | WidgetBody::Calendar { .. }
                    | WidgetBody::Ordinances
            )),
            "Search collection not found"
        );
    }
    let mut scored = Vec::new();
    let mut word_cache = HashMap::new();
    let mut outlines = HashMap::new();
    {
        let mut stmt = conn.prepare(
            "SELECT e.kind,e.id,e.title,e.body,v.embedding FROM search_entries e
                 LEFT JOIN search_vectors v ON v.fingerprint=e.fingerprint AND v.model=?1
                 WHERE e.language=?2",
        )?;
        let cached_model = if query_vectors.is_empty() {
            ""
        } else {
            embedding::CACHE_MODEL
        };
        let mut rows = stmt.query(params![cached_model, language])?;
        while let Some(row) = rows.next()? {
            let kind: &str = row.get_ref(0)?.as_str()?;
            let id: &str = row.get_ref(1)?.as_str()?;
            let scoped_url = if scope.is_some() && kind != "ordinance_item" {
                let Some(url) = resolve(conn, &site, &widgets, kind, id, scope)? else {
                    continue;
                };
                Some(url)
            } else {
                None
            };
            let title: &str = row.get_ref(2)?.as_str()?;
            let body: &str = row.get_ref(3)?.as_str()?;
            let semantic = if let Some(bytes) = row.get_ref(4)?.as_blob_or_null()? {
                best_similarity(query_vectors, bytes)
            } else {
                0.0
            };
            let lexical = lexical_score(lexical_words, title, body, &mut word_cache);
            // A semantic match can retrieve synonyms by itself; an exact or fuzzy match
            // also gets a score even when the CPU has yet to embed its current revision.
            if lexical == 0.0 && semantic < 0.54 {
                continue;
            }
            let (title, url) = if kind == "ordinance_item" {
                let Some(object) = store::object(conn, kind, id)? else {
                    continue;
                };
                let item: OrdinanceItem = object.decode(kind)?;
                let Some(widget) = ordinance_widget(&widgets, &item, scope) else {
                    continue;
                };
                let outline = match outlines.entry(widget.id.as_str()) {
                    std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        entry.insert(Outline::load(conn, &widget.id)?)
                    }
                };
                let collection = search_text(&widget.title, language);
                let section = format!(
                    "{collection} · {} {}",
                    tr(language, "Section"),
                    outline.number(id)
                );
                let heading = if title.is_empty() {
                    section
                } else {
                    format!("{section}. {title}")
                };
                (heading, format!("/ordinances/{id}"))
            } else {
                let url = match scoped_url {
                    Some(url) => url,
                    None => {
                        let Some(url) = resolve(conn, &site, &widgets, kind, id, None)? else {
                            continue;
                        };
                        url
                    }
                };
                let title = if title.is_empty() && kind == "widget" {
                    let (page, widget) = widgets[id];
                    format!(
                        "{} · {}",
                        search_text(&site.pages[page].title, language),
                        widget.body.kind()
                    )
                } else {
                    title.to_owned()
                };
                (title, url)
            };
            let score = lexical + (semantic - 0.48).max(0.0) * 5.0;
            scored.push((
                score,
                Hit {
                    title,
                    url,
                    snippet: excerpt(body, lexical_words),
                },
            ));
        }
    }
    scored.sort_by(|(a, a_hit), (b, b_hit)| {
        b.total_cmp(a)
            .then_with(|| a_hit.title.cmp(&b_hit.title))
            .then_with(|| a_hit.url.cmp(&b_hit.url))
    });
    Ok(scored.into_iter().map(|(_, hit)| hit).collect())
}

type WidgetOwners<'a> = HashMap<&'a str, (&'a str, &'a Widget)>;

fn widget_owners(site: &Site) -> WidgetOwners<'_> {
    let mut owners = HashMap::new();
    for (page, data) in &site.pages {
        for widget in data.rows.iter().flatten() {
            if widget.placement_id() == widget.id {
                owners.insert(widget.id.as_str(), (page.as_str(), widget));
            } else {
                owners
                    .entry(widget.id.as_str())
                    .or_insert((page.as_str(), widget));
            }
        }
    }
    owners
}

fn visible_document(widgets: &WidgetOwners<'_>, document: &Document, scope: Option<&str>) -> bool {
    document.viewers.iter().any(|id| {
        scope.is_none_or(|scope| scope == id)
            && widgets
                .get(id.as_str())
                .is_some_and(|(_, widget)| matches!(widget.body, WidgetBody::Documents))
    })
}

fn ordinance_widget<'a>(
    widgets: &WidgetOwners<'a>,
    item: &OrdinanceItem,
    scope: Option<&str>,
) -> Option<&'a Widget> {
    if scope.is_some_and(|scope| scope != item.widget) {
        return None;
    }
    widgets
        .get(item.widget.as_str())
        .map(|(_, widget)| *widget)
        .filter(|widget| matches!(widget.body, WidgetBody::Ordinances))
}

fn fields(widget: &Widget) -> Option<&[model::Field]> {
    match &widget.body {
        WidgetBody::Records { fields } | WidgetBody::Calendar { fields } => Some(fields),
        _ => None,
    }
}

fn resolve(
    conn: &Connection,
    site: &Site,
    widgets: &WidgetOwners<'_>,
    kind: &str,
    id: &str,
    scope: Option<&str>,
) -> Result<Option<String>> {
    Ok(match kind {
        "settings" if id == "site" && scope.is_none() => site
            .settings
            .active_emergency()
            .map(|_| "/emergency".into()),
        "page" if scope.is_none() => site.path(id),
        "blog_post" if scope.is_none() => id.split_once('/').and_then(|(id, post)| {
            let (_, widget) = widgets.get(id)?;
            let WidgetBody::Blog { posts } = &widget.body else {
                return None;
            };
            posts
                .iter()
                .any(|item| item.id == post)
                .then(|| crate::blog::post_path(id, post))
        }),
        "widget" if scope.is_none() => widgets.get(id).and_then(|(page, widget)| {
            if let WidgetBody::Notice { starts, ends, .. } = &widget.body {
                let today = chrono::Utc::now().date_naive().to_string();
                if (!starts.is_empty() && starts > &today) || (!ends.is_empty() && ends < &today) {
                    return None;
                }
            }
            site.path(page)
                .map(|path| format!("{path}#widget-{}", widget.placement_id()))
        }),
        "document" => {
            let Some(object) = store::object(conn, kind, id)? else {
                return Ok(None);
            };
            let document: Document = object.decode(kind)?;
            visible_document(widgets, &document, scope).then(|| format!("/documents/{id}"))
        }
        "record" => {
            let Some(object) = store::object(conn, kind, id)? else {
                return Ok(None);
            };
            let record: Record = object.decode(kind)?;
            let visible = scope.is_none_or(|scope| scope == record.widget)
                && widgets
                    .get(record.widget.as_str())
                    .and_then(|(_, widget)| fields(widget))
                    .is_some();
            visible.then(|| format!("/records/{id}"))
        }
        _ => None,
    })
}

fn refresh_entries(conn: &Connection) -> Result<()> {
    let rebuild: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM search_dirty WHERE kind IN ('page','settings'))",
        [],
        |row| row.get(0),
    )?;
    if !rebuild {
        let dirty: bool =
            conn.query_row("SELECT EXISTS(SELECT 1 FROM search_dirty)", [], |row| {
                row.get(0)
            })?;
        if !dirty {
            return Ok(());
        }
    }
    let site = Site::load(conn)?;
    let widgets = widget_owners(&site);
    if rebuild {
        // A page or settings edit can enable, move, or disable any of its widgets.
        // Rebuild projections while keeping vectors whose content fingerprints remain in use.
        conn.execute("DELETE FROM search_entries", [])?;
        if let Some(message) = site.settings.active_emergency() {
            for lang in &site.settings.languages {
                let title = search_text(&message.title, lang);
                let body = format!(
                    "{} {}",
                    search_text(&message.summary, lang),
                    model::html_text(search_text(&message.html, lang))
                );
                entry(conn, "settings", "site", lang, title, &body)?;
            }
        }
        for (id, page) in &site.pages {
            for lang in &site.settings.languages {
                let title = search_text(&page.title, lang);
                entry(conn, "page", id, lang, title, "")?;
            }
        }
        for widget in site.widgets() {
            for lang in &site.settings.languages {
                index_widget(conn, widget, lang)?;
            }
        }
        for kind in ["document", "record", "ordinance_item"] {
            store::for_each(conn, kind, |id, value| {
                index_object(conn, &site, &widgets, kind, id, value)
            })?;
        }
    } else {
        let mut stmt = conn.prepare("SELECT kind,id FROM search_dirty")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let kind = row.get_ref(0)?.as_str()?;
            let id = row.get_ref(1)?.as_str()?;
            conn.execute(
                "DELETE FROM search_entries WHERE kind=?1 AND id=?2",
                params![kind, id],
            )?;
            if let Some(object) = store::object(conn, kind, id)? {
                index_object(conn, &site, &widgets, kind, id, object.value)?;
            }
        }
    }
    conn.execute("DELETE FROM search_dirty", [])?;
    conn.execute(
        "DELETE FROM search_vectors AS v WHERE NOT EXISTS (SELECT 1 FROM search_entries e WHERE e.fingerprint=v.fingerprint)",
        [],
    )?;
    Ok(())
}

fn search_text<'a>(text: &'a Text, language: &str) -> &'a str {
    model::exact_text(text, language).unwrap_or_default()
}

fn entry(
    conn: &Connection,
    kind: &str,
    id: &str,
    language: &str,
    title: &str,
    body: &str,
) -> Result<()> {
    if title.trim().is_empty() && body.trim().is_empty() {
        return Ok(());
    }
    let mut hasher = Sha256::new();
    hasher.update((title.len() as u64).to_le_bytes());
    hasher.update(title.as_bytes());
    hasher.update(body.as_bytes());
    let fingerprint = hex::encode(hasher.finalize());
    conn.execute(
        "INSERT INTO search_entries VALUES (?1,?2,?3,?4,?5,?6)",
        params![kind, id, language, title, body, fingerprint],
    )?;
    Ok(())
}

fn link_labels<'a>(links: &'a [Link], language: &str, output: &mut Vec<&'a str>) {
    let mut pending: Vec<&Link> = links.iter().rev().collect();
    while let Some(link) = pending.pop() {
        output.push(search_text(&link.label, language));
        pending.extend(link.children.iter().rev());
    }
}

fn index_widget(conn: &Connection, widget: &Widget, language: &str) -> Result<()> {
    let title = search_text(&widget.title, language);
    let mut body = Vec::new();
    let mut custom = String::new();
    match &widget.body {
        WidgetBody::Content { html, .. } => {
            custom = model::html_text(search_text(html, language));
        }
        WidgetBody::Blog { posts } => {
            for post in posts {
                let mut text = model::html_text(search_text(&post.html, language));
                for image in &post.images {
                    text.push(' ');
                    text.push_str(search_text(&image.accessibility.description, language));
                    text.push(' ');
                    text.push_str(search_text(&image.accessibility.transcription, language));
                }
                entry(
                    conn,
                    "blog_post",
                    &format!("{}/{}", widget.id, post.id),
                    language,
                    search_text(&post.title, language),
                    &text,
                )?;
            }
        }
        WidgetBody::Banner { text, .. } => body.push(search_text(text, language)),
        WidgetBody::Menu { links, .. } => {
            for item in links {
                match item {
                    model::MenuItem::Link(link) => {
                        link_labels(std::slice::from_ref(link), language, &mut body)
                    }
                    model::MenuItem::Html { html, .. } => {
                        custom.push(' ');
                        custom.push_str(&model::html_text(search_text(html, language)));
                    }
                    model::MenuItem::Spacer { .. } => {}
                }
            }
        }
        WidgetBody::Contact { text, links } => {
            body.push(search_text(text, language));
            link_labels(links, language, &mut body);
        }
        WidgetBody::ServiceGuide { guide } => {
            body.extend(guide.texts().map(|text| search_text(text, language)));
            link_labels(&guide.actions, language, &mut body);
        }
        WidgetBody::Notice { text, .. } => body.push(search_text(text, language)),
        WidgetBody::Form { fields }
        | WidgetBody::Records { fields }
        | WidgetBody::Calendar { fields } => {
            body.extend(fields.iter().map(|f| search_text(&f.label, language)));
        }
        WidgetBody::Documents
        | WidgetBody::Ordinances
        | WidgetBody::Search
        | WidgetBody::CitizenAccount
        | WidgetBody::Weather { .. }
        | WidgetBody::Embed { .. } => {}
    }
    body.push(&custom);
    for image in widget.body.images() {
        body.push(search_text(&image.accessibility.description, language));
        body.push(search_text(&image.accessibility.transcription, language));
    }
    entry(conn, "widget", &widget.id, language, title, &joined(body))
}

fn index_object(
    conn: &Connection,
    site: &Site,
    widgets: &WidgetOwners<'_>,
    kind: &str,
    id: &str,
    value: serde_json::Value,
) -> Result<()> {
    if kind == "document" {
        let document: Document = model::decode(value, kind)?;
        if !visible_document(widgets, &document, None) {
            return Ok(());
        }
        for lang in &site.settings.languages {
            if !document.searchable_in(lang) {
                continue;
            }
            let title = search_text(&document.title, lang);
            let body = joined([
                &document.date,
                &document.filename,
                search_text(&document.accessibility.description, lang),
                search_text(&document.accessibility.transcription, lang),
            ]);
            entry(conn, kind, id, lang, title, &body)?;
        }
    } else if kind == "record" {
        let record: Record = model::decode(value, kind)?;
        let Some(fields) = widgets
            .get(record.widget.as_str())
            .and_then(|(_, widget)| fields(widget))
        else {
            return Ok(());
        };
        for lang in &site.settings.languages {
            let title = search_text(&record.title, lang);
            let default = &site.settings.default_language;
            let mut has_language = !title.is_empty();
            let mut body = record.occurrence().into_owned();
            for field in fields {
                if field.kind == model::FieldType::Link {
                    continue;
                }
                let Some(value) = record.fields.get(&field.name) else {
                    continue;
                };
                let text = match value {
                    Value::String(_) | Value::Object(_) => {
                        let Some(text) = model::record_text_in(value, lang, default) else {
                            continue;
                        };
                        has_language = true;
                        Cow::Borrowed(text)
                    }
                    Value::Number(_) | Value::Bool(_) => Cow::Owned(value.to_string()),
                    _ => continue,
                };
                body.push('\n');
                body.push_str(search_text(&field.label, lang));
                body.push(' ');
                body.push_str(&text);
            }
            if !has_language {
                continue;
            }
            entry(conn, kind, id, lang, title, &body)?;
        }
    } else if kind == "ordinance_item" {
        let item: OrdinanceItem = model::decode(value, kind)?;
        if ordinance_widget(widgets, &item, None).is_none() {
            return Ok(());
        }
        for lang in &site.settings.languages {
            let title = search_text(&item.title, lang);
            let body = model::html_text(search_text(&item.html, lang));
            entry(conn, kind, id, lang, title, &body)?;
        }
    }
    Ok(())
}

fn joined<'a>(parts: impl IntoIterator<Item = &'a str>) -> String {
    parts
        .into_iter()
        .filter(|part| !part.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn terms(input: &str) -> Vec<String> {
    let normalized: String = input
        .nfd()
        .filter(|ch| !ch.is_mark_nonspacing())
        .flat_map(char::to_lowercase)
        .collect();
    normalized
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_owned)
        .collect()
}

fn connector(word: &str) -> bool {
    matches!(
        word,
        "a" | "an"
            | "and"
            | "can"
            | "do"
            | "for"
            | "get"
            | "how"
            | "i"
            | "is"
            | "my"
            | "of"
            | "the"
            | "to"
            | "what"
            | "where"
            | "with"
    )
}

fn lexical_score(
    query: &[String],
    title: &str,
    body: &str,
    cache: &mut HashMap<String, Vec<f32>>,
) -> f32 {
    fn coverage(
        query: &[String],
        words: &[String],
        cache: &mut HashMap<String, Vec<f32>>,
    ) -> Vec<f32> {
        let mut scores = vec![0.0_f32; query.len()];
        for word in words {
            let matches = cache.entry(word.clone()).or_insert_with(|| {
                query
                    .iter()
                    .map(|target| word_match(target, word))
                    .collect()
            });
            for (best, candidate) in scores.iter_mut().zip(matches) {
                *best = best.max(*candidate);
            }
        }
        scores
    }
    let title_hits = coverage(query, &terms(title), cache);
    let body_hits = coverage(query, &terms(body), cache);
    title_hits
        .iter()
        .zip(body_hits)
        .map(|(a, b)| (a * 2.5).max(b))
        .sum::<f32>()
        / query.len() as f32
}

fn word_match(query: &str, term: &str) -> f32 {
    if query == term {
        return 1.0;
    }
    let length = query.chars().count();
    if length >= 3 && term.starts_with(query) {
        return 0.78;
    }
    let distance = if length >= 7 {
        2
    } else if length >= 3 {
        1
    } else {
        return 0.0;
    };
    if length.abs_diff(term.chars().count()) > distance {
        return 0.0;
    }
    let actual = strsim::osa_distance(query, term);
    if actual <= distance {
        if length == 3 {
            0.4
        } else {
            0.65 / actual as f32
        }
    } else {
        0.0
    }
}

fn best_similarity(queries: &[Vec<f32>], bytes: &[u8]) -> f32 {
    let Some(first) = queries.first() else {
        return 0.0;
    };
    let width = first.len() * size_of::<f32>();
    let mut best = 0.0_f32;
    for piece in bytes.chunks_exact(width) {
        for query in queries {
            let score = query
                .iter()
                .zip(piece.as_chunks::<4>().0)
                .map(|(value, bytes)| value * f32::from_le_bytes(*bytes))
                .sum::<f32>();
            best = best.max(score);
        }
    }
    best
}

fn excerpt(body: &str, query: &[String]) -> String {
    let start = body
        .char_indices()
        .find(|(_, ch)| !ch.is_whitespace())
        .map_or(0, |(i, _)| i);
    let relevant = body
        .split_inclusive('\n')
        .find(|part| {
            terms(part)
                .iter()
                .any(|word| query.iter().any(|term| word_match(term, word) > 0.0))
        })
        .unwrap_or(&body[start..]);
    // Only presentation of the excerpt is abbreviated. Full text is retained in the index.
    let mut chars = relevant.trim().chars();
    let mut snippet: String = chars.by_ref().take(180).collect();
    if chars.next().is_some() {
        snippet.push('…');
    }
    snippet
}
