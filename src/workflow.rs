use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    access::{self, Access, ChangeAccess, Permission},
    model::{
        self, Account, Document, Draft, DraftStatus, Edit, Page, Record, Role, Settings, Widget,
        WidgetBody,
    },
    ordinance,
    store::{self, Object, Operation, Store},
    widgets,
};

pub fn settings(conn: &Connection) -> Result<Settings> {
    let mut settings = base_settings(conn)?;
    if let Some(published) = store::object(conn, "emergency", "site")? {
        let published: crate::emergency::Publication = published.decode("emergency")?;
        settings.emergency = Some(published.message);
        settings.emergency_revision = Some(published.revision);
    } else {
        let published: Option<String> = conn
            .query_row(
                "SELECT value FROM main.objects WHERE kind='settings' AND id='site'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        let published = published
            .as_deref()
            .map(serde_json::from_str::<Settings>)
            .transpose()?
            .unwrap_or_default();
        settings.emergency = published.emergency;
        settings.emergency_revision = published.emergency_revision;
    }
    Ok(settings)
}

fn base_settings(conn: &Connection) -> Result<Settings> {
    store::object(conn, "settings", "site")?
        .map(|item| item.decode("settings"))
        .transpose()
        .map(|settings| settings.unwrap_or_default())
}

pub fn bootstrap(store: &Store, username: &str, password: Option<&str>) -> Result<()> {
    if store.position()?.role != "primary" {
        return Ok(());
    }
    {
        let conn = store.lock()?;
        if store::object(&conn, "settings", "site")?.is_some() {
            return Ok(());
        }
    }
    let account = crate::auth::account(
        username.into(),
        password.context("Set MUNI_BOOTSTRAP_PASSWORD to initialize the owner account")?,
        Role::Owner,
    )?;
    let page_id = model::id();
    let page = Page {
        slug: "home".into(),
        title: BTreeMap::from([("en".into(), "Home".into())]),
        rows: Vec::new(),
        presentation: None,
        background: None,
    };
    let settings = Settings {
        home: Some(page_id.clone()),
        ..Settings::default()
    };
    store.change("system", "initialize site", |tx| {
        if store::object(tx, "settings", "site")?.is_some() {
            return Ok((Vec::new(), ()));
        }
        Ok((
            vec![
                Operation::put("settings", "site", settings)?,
                Operation::put("account", username, account)?,
                Operation::put("page", &page_id, page)?,
            ],
            (),
        ))
    })
}

pub fn new_draft(store: &Store, user: &str, title: String) -> Result<String> {
    ensure!(!title.trim().is_empty(), "Enter a change set title");
    let id = model::id();
    let draft = Draft {
        title,
        author: user.into(),
        status: DraftStatus::Open,
        updated: model::now(),
        approved_by: None,
        public_author: String::new(),
        public_approver: String::new(),
    };
    store.change(user, "create change set", |tx| {
        access::check(
            Access::load(tx, user)?.can_edit(),
            "This account cannot create change sets",
        )?;
        Ok((vec![Operation::put("draft", &id, draft)?], id.clone()))
    })
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Proposed {
    pub kind: String,
    pub target: String,
    pub value: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_revision: Option<i64>,
}

pub fn save(
    store: &Store,
    user: &str,
    draft_id: &str,
    proposals: Vec<Proposed>,
    expected: i64,
) -> Result<i64> {
    save_edits(store, user, draft_id, proposals, expected, None)
}

pub fn save_from_agent(
    store: &Store,
    user: &str,
    draft_id: &str,
    proposals: Vec<Proposed>,
    expected: i64,
    provider: crate::ai::Provider,
) -> Result<i64> {
    save_edits(store, user, draft_id, proposals, expected, Some(provider))
}

fn save_edits(
    store: &Store,
    user: &str,
    draft_id: &str,
    proposals: Vec<Proposed>,
    expected: i64,
    provider: Option<crate::ai::Provider>,
) -> Result<i64> {
    ensure!(!proposals.is_empty(), "Add a change");
    store.change(user, "edit change set", |tx| {
        let actor = Access::load(tx, user)?;
        access::check(actor.can_edit(), "This account cannot edit change sets")?;
        if let Some(provider) = provider {
            actor.require(provider.permission())?;
        }
        let original = draft(tx, draft_id)?;
        let original_revision = original.revision;
        let mut draft: Draft = original.decode("draft")?;
        access::check(
            draft.author == user && draft.status == DraftStatus::Open,
            "Only the author can edit an open change set",
        )?;
        ensure!(
            original_revision == expected,
            "This change set has changed. Reload it before editing"
        );
        let mut changes = Vec::new();
        let mut targets = BTreeSet::new();
        let site = settings(tx)?;
        let retain = site.save_metadata;
        let mut pending: BTreeMap<_, _> = store::edits(tx, draft_id)?
            .into_iter()
            .map(|edit| ((edit.kind.clone(), edit.target.clone()), edit))
            .collect();
        let before = if proposals
            .iter()
            .any(|entry| entry.kind == "page" && entry.value.is_some())
        {
            let mut pages = widgets::published_pages(tx)?;
            widgets::overlay(&mut pages, pending.values())?;
            Some(pages)
        } else {
            None
        };
        for request in proposals {
            let Proposed {
                kind,
                target,
                value,
                observed_revision,
            } = request;
            ensure!(
                targets.insert((kind.clone(), target.clone())),
                "Duplicate object in change set update"
            );
            ensure!(
                matches!(
                    kind.as_str(),
                    "page" | "document" | "record" | "settings" | "ordinance_item" | "virtual_host"
                ),
                "Unsupported object type"
            );
            if kind == "settings" {
                ensure!(
                    target == "site" && value.is_some(),
                    "Site settings cannot be removed"
                );
            } else {
                ensure!(model::identifier(&target), "Invalid object identifier");
            }
            enforce_home_withdrawal(&site, &kind, &target, value.is_some())?;
            let id = format!("{draft_id}/{kind}/{target}");
            let existing = store::object(tx, "edit", &id)?;
            let base = match existing {
                Some(object) => object.decode::<Edit>("edit")?.base,
                None => {
                    let revision = store::object(tx, &kind, &target)?.map(|item| item.revision);
                    ensure!(
                        observed_revision.is_none() || revision == observed_revision,
                        "The published {kind} changed after it was inspected"
                    );
                    revision
                }
            };
            ensure!(
                value.is_some() || base.is_some(),
                "Withdraw an existing published item"
            );
            let value = match value {
                Some(mut value) => {
                    if kind == "settings"
                        && let Some(settings) = value.as_object_mut()
                    {
                        settings.remove("emergency");
                        settings.remove("emergency_revision");
                        ensure!(
                            settings
                                .get("home")
                                .and_then(Value::as_str)
                                .is_some_and(model::identifier),
                            "Select an existing home page in settings"
                        );
                    }
                    Some(model::validate(&kind, value)?)
                }
                None => None,
            };
            let edit = Edit {
                draft: draft_id.into(),
                kind,
                target,
                base,
                value,
            };
            pending.insert((edit.kind.clone(), edit.target.clone()), edit);
        }
        if let Some(before) = before {
            widgets::synchronize(tx, draft_id, before, &mut pending, &mut targets)?;
        }
        let pending = pending.into_values().collect::<Vec<_>>();
        access::edits(tx, &actor, &pending, ChangeAccess::Author)?;
        if pending.iter().any(|edit| {
            edit.kind == "virtual_host" || (edit.kind == "page" && edit.value.is_none())
        }) {
            let mut pages = widgets::published_pages(tx)?;
            widgets::overlay(&mut pages, pending.iter())?;
            crate::virtual_hosts::validate(tx, &pending, &pages)?;
        }
        for edit in &pending {
            if targets.contains(&(edit.kind.clone(), edit.target.clone())) {
                check_assets(tx, user, edit)?;
                if retain {
                    changes.push(retained_edit(
                        draft_id,
                        "stage",
                        serde_json::to_value(&edit)?,
                    )?);
                }
                let id = format!("{draft_id}/{}/{}", edit.kind, edit.target);
                changes.push(Operation::put("edit", &id, edit)?);
            }
        }
        draft.updated = model::now();
        changes.push(Operation::put("draft", draft_id, draft)?);
        let revision = store::local(tx, "checkpoint")?
            .context("Missing draft journal position")?
            .parse::<i64>()?
            .checked_add(1)
            .context("Draft revision overflow")?;
        Ok((changes, revision))
    })
}

pub fn action(store: &Store, user: &str, id: &str, action: &str) -> Result<()> {
    store.change(user, action, |tx| {
        let actor = Access::load(tx, user)?;
        let mut draft: Draft = draft(tx, id)?.decode("draft")?;
        let mut changes = Vec::new();
        match action {
            "discard" => {
                access::check(draft.author == user && matches!(draft.status, DraftStatus::Open | DraftStatus::Submitted),
                    "Only the author can discard an unpublished change set")?;
                let retained: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM objects WHERE kind='draft_history' AND json_extract(value,'$.draft')=?1)",
                    [id], |row| row.get(0),
                )?;
                if settings(tx)?.save_metadata || retained {
                    changes.push(retained_edit(id, "discard", Value::Null)?);
                } else {
                    discard_uploads(tx, id, &mut changes)?;
                }
                draft.status = DraftStatus::Discarded;
            }
            "submit" => {
                access::check(
                    draft.author == user && draft.status == DraftStatus::Open,
                    "Only the author can submit an open change set",
                )?;
                actor.require(Permission::Submit)?;
                let edits = store::edits(tx, id)?;
                ensure!(!edits.is_empty(), "Add changes before submitting");
                access::edits(tx, &actor, &edits, ChangeAccess::Author)?;
                draft.status = DraftStatus::Submitted;
            }
            "reopen" => {
                access::check(
                    draft.status == DraftStatus::Submitted
                        && (draft.author == user || access::can_review(tx, &actor, id)?),
                    "This change set cannot be reopened",
                )?;
                draft.status = DraftStatus::Open;
            }
            "approve" => {
                access::check(draft.status == DraftStatus::Submitted, "Only submitted change sets can be approved")?;
                let current_settings = base_settings(tx)?;
                ensure!(
                    !current_settings.independent_approval || draft.author != user,
                    "This site requires a different approver"
                );
                let edits = store::edits(tx, id)?;
                access::edits(tx, &actor, &edits, ChangeAccess::Review)?;
                let author = Access::load(tx, &draft.author)?;
                author.require(Permission::Submit)?;
                access::edits(tx, &author, &edits, ChangeAccess::Author)?;
                validate_publication(tx, &edits, current_settings.clone())?;
                for edit in edits {
                    let actual =
                        store::object(tx, &edit.kind, &edit.target)?.map(|item| item.revision);
                    ensure!(
                        actual == edit.base,
                        "The published {} changed while this change set was open",
                        edit.kind
                    );
                    check_assets(tx, &draft.author, &edit)?;
                    match edit.value {
                        Some(value) if edit.kind == "settings" => {
                            let mut next: Settings = model::decode(value, "settings")?;
                            next.emergency = current_settings.emergency.clone();
                            next.emergency_revision = current_settings.emergency_revision.clone();
                            changes.push(Operation::put("settings", "site", next)?);
                        }
                        Some(value) => {
                            changes.push(Operation::put(&edit.kind, &edit.target, value)?)
                        }
                        None => changes.push(Operation::delete(&edit.kind, &edit.target)),
                    }
                }
                draft.status = DraftStatus::Approved;
                draft.approved_by = Some(user.into());
                let attribution = |name| -> Result<String> {
                    Ok(store::object(tx, "account", name)?
                        .map(|account| account.decode::<Account>("account"))
                        .transpose()?
                        .map_or_else(String::new, |account| account.public_attribution))
                };
                draft.public_author = attribution(&draft.author)?;
                draft.public_approver = attribution(user)?;
            }
            _ => anyhow::bail!("Unknown change set action"),
        }
        draft.updated = model::now();
        changes.push(Operation::put("draft", id, draft)?);
        Ok((changes, ()))
    })
}

pub fn draft(conn: &Connection, id: &str) -> Result<Object> {
    store::object(conn, "draft", id)?.context("Change set not found")
}

#[derive(Serialize)]
pub struct Conflict {
    pub kind: String,
    pub target: String,
    pub published_revision: Option<i64>,
    pub published: Option<Value>,
}

pub fn conflicts(conn: &Connection, id: &str) -> Result<Vec<Conflict>> {
    let mut conflicts = Vec::new();
    for edit in store::edits(conn, id)? {
        let published = store::object(conn, &edit.kind, &edit.target)?;
        let published_revision = published.as_ref().map(|object| object.revision);
        if published_revision != edit.base {
            conflicts.push(Conflict {
                kind: edit.kind,
                target: edit.target,
                published_revision,
                published: published.map(|object| object.value),
            });
        }
    }
    Ok(conflicts)
}

#[derive(Deserialize)]
pub struct Resolution {
    pub kind: String,
    pub target: String,
    pub draft_revision: i64,
    pub published_revision: Option<i64>,
    pub keep_draft: bool,
}

pub fn resolve(store: &Store, user: &str, id: &str, input: Resolution) -> Result<()> {
    store.change(user, "resolve change set conflict", |tx| {
        let actor = Access::load(tx, user)?;
        let draft_object = draft(tx, id)?;
        let draft_revision = draft_object.revision;
        let mut draft: Draft = draft_object.decode("draft")?;
        access::check(
            draft.author == user
                && actor.can_edit()
                && matches!(draft.status, DraftStatus::Open | DraftStatus::Submitted),
            "Only the author can resolve an unpublished change set",
        )?;
        ensure!(
            draft_revision == input.draft_revision,
            "The change set changed. Review it again."
        );
        let mut edits = store::edits(tx, id)?;
        let index = edits
            .iter()
            .position(|edit| edit.kind == input.kind && edit.target == input.target)
            .context("Change set item not found")?;
        let published =
            store::object(tx, &input.kind, &input.target)?.map(|object| object.revision);
        ensure!(
            published == input.published_revision && published != edits[index].base,
            "The published item changed. Review the conflict again."
        );
        let edit_id = format!("{id}/{}/{}", input.kind, input.target);
        let change = if input.keep_draft && (published.is_some() || edits[index].value.is_some()) {
            edits[index].base = published;
            check_assets(tx, user, &edits[index])?;
            Operation::put("edit", &edit_id, &edits[index])?
        } else {
            edits.remove(index);
            Operation::delete("edit", &edit_id)
        };
        access::edits(tx, &actor, &edits, ChangeAccess::Author)?;
        draft.status = DraftStatus::Open;
        draft.updated = model::now();
        Ok((vec![change, Operation::put("draft", id, draft)?], ()))
    })
}

fn check_assets(conn: &Connection, user: &str, edit: &Edit) -> Result<()> {
    let Some(value) = &edit.value else {
        return Ok(());
    };
    if matches!(edit.kind.as_str(), "settings" | "virtual_host") {
        if let Some(digest) = value.pointer("/favicon/asset").and_then(Value::as_str) {
            access::require_publication_asset(conn, user, digest)?;
            ensure!(
                store::asset_mime(conn, digest)?.is_some_and(|mime| mime.starts_with("image/")),
                "Choose an uploaded image for the favicon"
            );
        }
    } else if edit.kind == "document" {
        let document: Document = model::decode(value.clone(), "document")?;
        access::require_publication_asset(conn, user, &document.asset)?;
    } else if edit.kind == "page" {
        let page: Page = model::decode(value.clone(), "page")?;
        for asset in page
            .rows
            .iter()
            .flatten()
            .flat_map(|widget| widget.body.image_assets())
        {
            access::require_publication_asset(conn, user, asset)?;
        }
    }
    Ok(())
}

pub fn retained_edit(draft: &str, operation: &str, payload: Value) -> Result<Operation> {
    Operation::put(
        "draft_history",
        &model::id(),
        serde_json::json!({
            "draft":draft, "operation":operation, "time":model::now(), "value":payload,
        }),
    )
}

pub fn retain_work(store: &Store, user: &str, id: &str, payload: Value) -> Result<()> {
    store.change(user, "save working metadata", |tx| {
        access::check(
            Access::load(tx, user)?.can_edit(),
            "This account cannot edit content",
        )?;
        let draft: Draft = draft(tx, id)?.decode("draft")?;
        ensure!(
            draft.author == user && draft.status == DraftStatus::Open,
            "Record work in your open change set"
        );
        if !settings(tx)?.save_metadata {
            return Ok((Vec::new(), ()));
        }
        Ok((vec![retained_edit(id, "work", payload)?], ()))
    })
}

fn discard_uploads(conn: &Connection, draft: &str, changes: &mut Vec<Operation>) -> Result<()> {
    for edit in store::edits(conn, draft)? {
        changes.push(Operation::delete(
            "edit",
            &format!("{draft}/{}/{}", edit.kind, edit.target),
        ));
    }
    let mut query = conn.prepare(
        "SELECT id,json_extract(value,'$.asset') FROM objects
         WHERE kind='draft_asset' AND json_extract(value,'$.draft')=?1",
    )?;
    let mut rows = query.query([draft])?;
    while let Some(row) = rows.next()? {
        let id = row.get_ref(0)?.as_str()?;
        let digest = row.get_ref(1)?.as_str()?;
        let keep: bool = conn.query_row(
            "SELECT EXISTS (
                SELECT 1 FROM objects AS o, json_tree(o.value) AS j
                WHERE o.kind IN ('page','document','settings','virtual_host','edit','draft_asset','draft_history')
                  AND NOT (o.kind IN ('edit','draft_asset') AND COALESCE(json_extract(o.value,'$.draft'),'')=?1)
                  AND j.key='asset' AND j.value=?2
            ) OR EXISTS (SELECT 1 FROM audit_payload_asset_refs WHERE digest=?2)
              OR EXISTS (SELECT 1 FROM published_asset_digests WHERE digest=?2)
              OR EXISTS (
                SELECT 1 FROM events AS e, json_each(e.event,'$.changes') AS change
                WHERE json_extract(e.event,'$.operation')='upload asset'
                  AND json_extract(change.value,'$.op')='asset'
                  AND json_extract(change.value,'$.digest')=?2
            )",
            params![draft, digest], |row| row.get(0),
        )?;
        changes.push(Operation::delete("draft_asset", id));
        if !keep {
            changes.push(Operation::delete("discarded_upload", digest));
        }
    }
    Ok(())
}

fn enforce_home_withdrawal(
    settings: &Settings,
    kind: &str,
    id: &str,
    keeps_page: bool,
) -> Result<()> {
    access::check(
        keeps_page || kind != "page" || settings.home.as_deref() != Some(id),
        "The home page cannot be withdrawn",
    )
}

fn validate_publication(conn: &Connection, edits: &[Edit], mut settings: Settings) -> Result<()> {
    for edit in edits {
        enforce_home_withdrawal(&settings, &edit.kind, &edit.target, edit.value.is_some())?;
    }
    let before = widgets::published_pages(conn)?;
    let mut pages = before.clone();
    if let Some(edit) = edits.iter().find(|edit| edit.kind == "settings") {
        settings = model::decode(
            edit.value.clone().context("Site settings are required")?,
            "settings",
        )?;
        if settings.independent_approval {
            access::require_approvers(conn, None, None)?;
        }
    }
    widgets::overlay(&mut pages, edits.iter())?;
    crate::virtual_hosts::validate(conn, edits, &pages)?;
    ensure!(
        settings
            .home
            .as_ref()
            .is_some_and(|id| pages.contains_key(id)),
        "Select an existing home page in settings"
    );
    let mut slugs = BTreeSet::new();
    let mut calendar_slugs = BTreeSet::new();
    let mut widgets = BTreeMap::<&str, &Widget>::new();
    let mut placements = BTreeSet::new();
    let published_placements: BTreeMap<_, _> = before
        .values()
        .flat_map(|page| page.rows.iter().flatten())
        .map(|widget| (widget.placement_id(), widget.id.as_str()))
        .collect();
    for page in pages.values() {
        ensure!(slugs.insert(&page.slug), "Two pages use the same URL slug");
        page.verify_colors()?;
        ensure!(
            page.title
                .get(&settings.default_language)
                .is_some_and(|title| !title.trim().is_empty()),
            "Page {} needs a title in {}",
            page.slug,
            settings.default_language
        );
        for widget in page.rows.iter().flatten() {
            ensure!(
                placements.insert(widget.placement_id()),
                "Two widgets use the same placement ID"
            );
            ensure!(
                published_placements
                    .get(widget.placement_id())
                    .is_none_or(|id| *id == widget.id),
                "A placement must keep its widget identity"
            );
            if let Some(prior) = widgets.get(widget.id.as_str()) {
                ensure!(
                    widget.body.placeable() && prior.definition()? == widget.definition()?,
                    "Two placements of the same widget contain different settings"
                );
                continue;
            }
            widgets.insert(&widget.id, widget);
            if let Some(slug) = &widget.calendar_slug {
                ensure!(
                    calendar_slugs.insert(slug),
                    "Two calendars use the same URL slug"
                );
            }
            for asset in widget.body.image_assets() {
                let mime =
                    store::asset_mime(conn, asset)?.context("The uploaded image is missing")?;
                ensure!(
                    mime.starts_with("image/"),
                    "A widget image must be an image file"
                );
            }
        }
    }
    for id in settings.calendars.keys() {
        ensure!(
            !widgets.contains_key(id.as_str()),
            "Calendar and widget IDs must be distinct"
        );
    }
    for widget in widgets.values() {
        ensure!(
            widget
                .calendar_sources
                .iter()
                .all(|id| settings.calendars.contains_key(id)),
            "A selected calendar is missing"
        );
    }
    crate::layout::validate_site(&pages)?;
    widgets::validate_links(conn, &before, &pages, edits, &settings)?;
    ordinance::validate(conn, edits, &widgets)?;
    for edit in edits
        .iter()
        .filter_map(|edit| edit.value.as_ref().map(|value| (edit, value)))
    {
        let (edit, value) = edit;
        match edit.kind.as_str() {
            "document" => {
                let document: Document = model::decode(value.clone(), "document")?;
                let mime = store::asset_mime(conn, &document.asset)?
                    .context("The uploaded document is missing")?;
                ensure!(
                    document.display_width.is_none() || mime.starts_with("image/"),
                    "Display width applies to images"
                );
                model::access(
                    &document.accessibility,
                    mime == "application/pdf",
                    mime.starts_with("image/"),
                )?;
                ensure!(
                    document.viewers.iter().all(|id| matches!(
                        widgets.get(id.as_str()).map(|widget| &widget.body),
                        Some(WidgetBody::Documents)
                    )),
                    "Document viewer is missing or unpublished"
                );
            }
            "record" => {
                let record: Record = model::decode(value.clone(), "record")?;
                if settings.calendars.contains_key(&record.widget) {
                    ensure!(!record.date.is_empty(), "A calendar record needs a date");
                    model::verify_values(&settings.calendar_fields, &record.fields)?;
                    continue;
                }
                let widget = widgets
                    .get(record.widget.as_str())
                    .filter(|widget| widget.calendar_sources.is_empty())
                    .context("Record widget is missing or unpublished")?;
                match &widget.body {
                    WidgetBody::Records { fields } => {
                        ensure!(!record.cancelled, "Only meetings can be cancelled");
                        let already_timed = store::object(conn, "record", &edit.target)?
                            .map(|item| item.decode::<Record>("record"))
                            .transpose()?
                            .is_some_and(|item| item.occurred_time.is_some());
                        if edit.base.is_none() || already_timed {
                            ensure!(
                                !record.date.is_empty() && record.occurred_time.is_some(),
                                "A record needs the date and local time it occurred"
                            );
                        }
                        model::verify_values(fields, &record.fields)?;
                    }
                    WidgetBody::Calendar { fields } => {
                        ensure!(!record.date.is_empty(), "A calendar record needs a date");
                        model::verify_values(fields, &record.fields)?;
                    }
                    _ => anyhow::bail!("Record target is not a record widget"),
                }
            }
            _ => {}
        }
    }
    Ok(())
}
