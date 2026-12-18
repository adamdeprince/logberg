use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
};

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    model::{self, Account, Draft, DraftStatus, Edit, Role},
    store, workflow,
};

#[derive(Debug)]
pub struct Denied(String);

impl fmt::Display for Denied {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Denied {}

pub fn check(allowed: bool, message: impl Into<String>) -> Result<()> {
    ensure!(allowed, Denied(message.into()));
    Ok(())
}

macro_rules! permissions {
    ($($name:ident => ($label:literal, $scoped:literal)),+ $(,)?) => {
        #[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
        #[serde(rename_all = "snake_case")]
        pub enum Permission { $($name),+ }

        impl Permission {
            const ALL: &'static [Self] = &[$(Self::$name),+];

            pub fn label(self) -> &'static str {
                match self { $(Self::$name => $label),+ }
            }

            fn pending_workflow(self) -> bool {
                matches!(self, Self::RequestDestruction | Self::ApproveDestruction)
            }

            fn scoped(self) -> bool {
                match self { $(Self::$name => $scoped),+ }
            }
        }

        pub fn catalog() -> Value {
            serde_json::json!(Permission::ALL.iter().map(|&permission| serde_json::json!({
                "id": permission, "label": permission.label(), "scoped": permission.scoped(),
                "pending_workflow": permission.pending_workflow()
            })).collect::<Vec<_>>())
        }
    };
}

permissions! {
    EditContent => ("Edit published content in a change set", true),
    Upload => ("Upload files and extract PDF text", false),
    Submit => ("Submit a change set for review", false),
    Publish => ("Review and publish change sets", true),
    Withdraw => ("Remove content from the public site", true),
    RequestDestruction => ("Request permanent destruction", true),
    ApproveDestruction => ("Approve permanent destruction requested by another employee", true),
    DesignLanguage => ("Edit the town design palette", false),
    Emergency => ("Manage the emergency message and activation", false),
    SiteSettings => ("Edit site settings and languages", false),
    ApprovalPolicy => ("Configure independent publication approval", false),
    WorkingMetadata => ("Change Providence retention", false),
    EditorialProvenance => ("Enable or disable Full Editorial Provenance", false),
    ViewWorkingHistory => ("Download another employee’s working history", false),
    ViewWithdrawn => ("Read retained withdrawn files", false),
    UseCodex => ("Use Codex / OpenAI", false),
    UseClaude => ("Use Claude", false),
    UseGrok => ("Use Grok", false),
    AiConnections => ("Manage AI connections", false),
    FeatureRequest => ("Submit public feature requests", false),
    SupportRequest => ("Submit public technical support requests", false),
    PrivateRequest => ("Submit private administrative work requests", false),
    ManageRequests => ("Read and close other employees’ requests", false),
    ViewSubmissions => ("Read submissions from public forms", false),
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Page,
    Document,
    Record,
    OrdinanceItem,
}

impl Kind {
    fn from_object(kind: &str) -> Option<Self> {
        Some(match kind {
            "page" => Self::Page,
            "document" => Self::Document,
            "record" => Self::Record,
            "ordinance_item" => Self::OrdinanceItem,
            _ => return None,
        })
    }

    fn object_kind(self) -> &'static str {
        match self {
            Self::Page => "page",
            Self::Document => "document",
            Self::Record => "record",
            Self::OrdinanceItem => "ordinance_item",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Scope {
    Site,
    Page { id: String },
    Kind { kind: Kind },
    Resource { kind: Kind, id: String },
}

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    pub permission: Permission,
    pub scope: Scope,
    #[serde(default)]
    pub deny: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Definition {
    pub name: String,
    pub rules: Vec<Rule>,
}

pub fn validate_rules(rules: &[Rule]) -> Result<()> {
    let mut seen = BTreeSet::new();
    for rule in rules {
        ensure!(
            rule.permission.scoped() || rule.scope == Scope::Site,
            "{} is a site-wide permission",
            rule.permission.label()
        );
        ensure!(
            seen.insert((rule.permission, &rule.scope)),
            "A permission and scope may appear only once"
        );
        let target = match &rule.scope {
            Scope::Page { id } | Scope::Resource { id, .. } => Some(id),
            _ => None,
        };
        if let Some(id) = target {
            ensure!(
                model::identifier(id),
                "Select a valid page or resource identifier"
            );
        }
    }
    Ok(())
}

fn defaults(role: &Role) -> Vec<Rule> {
    use Permission::*;
    let permissions = match role {
        Role::Owner => Permission::ALL.to_vec(),
        Role::Editor => vec![
            EditContent,
            Upload,
            Submit,
            Withdraw,
            UseCodex,
            UseClaude,
            UseGrok,
            FeatureRequest,
            SupportRequest,
            PrivateRequest,
            ViewSubmissions,
        ],
        Role::Approver => vec![Publish, FeatureRequest, SupportRequest, PrivateRequest],
        Role::Support => vec![
            EditContent,
            Upload,
            Submit,
            Withdraw,
            UseCodex,
            UseClaude,
            UseGrok,
            FeatureRequest,
            SupportRequest,
            PrivateRequest,
            ManageRequests,
        ],
        Role::Custom(_) => Vec::new(),
    };
    permissions
        .into_iter()
        .map(|permission| Rule {
            permission,
            scope: Scope::Site,
            deny: false,
        })
        .collect()
}

pub const BUILTINS: &[(Role, &str)] = &[
    (Role::Owner, "Administrator"),
    (Role::Editor, "Editor"),
    (Role::Approver, "Approver"),
    (Role::Support, "Support"),
];

pub fn role_options(conn: &Connection) -> Result<Vec<Value>> {
    let mut roles: Vec<_> = BUILTINS
        .iter()
        .map(|(role, name)| {
            serde_json::json!({
                "id": role.id(), "name": name, "rules": defaults(role), "builtin": true,
            })
        })
        .collect();
    for object in store::list(conn, "role")? {
        let id = object.id.clone();
        let role: Definition = object.decode("role")?;
        roles.push(
            serde_json::json!({"id": id, "name": role.name, "rules": role.rules, "builtin": false}),
        );
    }
    Ok(roles)
}

pub fn validate_assignment(conn: &Connection, account: &Account) -> Result<()> {
    if let Role::Custom(id) = &account.role {
        ensure!(
            store::object(conn, "role", id)?.is_some(),
            "Select an existing role"
        );
    }
    ensure!(
        account.role != Role::Owner || account.permission_overrides.is_empty(),
        "Administrator accounts have all permissions"
    );
    validate_rules(&account.permission_overrides)
}

pub struct Access {
    pub admin: bool,
    pub rules: Vec<Rule>,
}

impl Access {
    pub fn load(conn: &Connection, user: &str) -> Result<Self> {
        let account = store::object(conn, "account", user)?
            .ok_or_else(|| Denied("Staff account unavailable".into()))?
            .decode("account")?;
        Self::for_account(conn, &account, None)
    }

    pub fn for_account(
        conn: &Connection,
        account: &Account,
        replacing: Option<(&str, &Definition)>,
    ) -> Result<Self> {
        let mut rules = match &account.role {
            Role::Custom(id) => match replacing {
                Some((target, role)) if target == id => role.rules.clone(),
                _ => store::object(conn, "role", id)?
                    .map(|object| object.decode::<Definition>("role"))
                    .transpose()?
                    .map_or_else(Vec::new, |role| role.rules),
            },
            role => defaults(role),
        };
        let admin = account.role == Role::Owner;
        if !admin {
            rules.extend(account.permission_overrides.iter().cloned());
        }
        Ok(Self { admin, rules })
    }

    fn matches(&self, permission: Permission, predicate: impl Fn(&Scope) -> bool) -> bool {
        let mut granted = false;
        for rule in self
            .rules
            .iter()
            .filter(|rule| rule.permission == permission && predicate(&rule.scope))
        {
            if rule.deny {
                return false;
            }
            granted = true;
        }
        granted
    }

    pub fn global(&self, permission: Permission) -> bool {
        self.matches(permission, |scope| *scope == Scope::Site)
    }

    pub fn any(&self, permission: Permission) -> bool {
        let rules = self
            .rules
            .iter()
            .filter(|rule| rule.permission == permission);
        !rules
            .clone()
            .any(|rule| rule.deny && rule.scope == Scope::Site)
            && rules.clone().any(|rule| {
                !rule.deny
                    && !rules
                        .clone()
                        .any(|other| other.deny && other.scope == rule.scope)
            })
    }

    pub fn require(&self, permission: Permission) -> Result<()> {
        check(
            self.global(permission),
            format!("Permission required: {}", permission.label()),
        )
    }

    pub fn require_admin(&self) -> Result<()> {
        check(
            self.admin,
            "Only an administrator can manage employee accounts and roles",
        )
    }

    pub fn can_edit(&self) -> bool {
        self.any(Permission::EditContent)
            || self.any(Permission::Withdraw)
            || [
                Permission::DesignLanguage,
                Permission::Emergency,
                Permission::SiteSettings,
                Permission::WorkingMetadata,
                Permission::ApprovalPolicy,
                Permission::Upload,
            ]
            .into_iter()
            .any(|permission| self.global(permission))
    }

    fn target(&self, permission: Permission, kind: Kind, id: &str, pages: &BTreeSet<&str>) -> bool {
        let applies = |scope: &Scope| match scope {
            Scope::Site => true,
            Scope::Kind { kind: which } => *which == kind,
            Scope::Resource {
                kind: which,
                id: target,
            } => *which == kind && target == id,
            Scope::Page { id } => pages.contains(id.as_str()),
        };
        // A denial on any owning page overrides broader grants. Each owning page
        // needs a grant; one viewer cannot authorize edits to another viewer's document.
        self.matches(permission, applies)
            && pages.iter().all(|page| {
                self.matches(permission, |scope| match scope {
                    Scope::Page { id } => id == page,
                    _ => applies(scope),
                })
            })
    }

    fn require_target(
        &self,
        permission: Permission,
        kind: Kind,
        id: &str,
        pages: &BTreeSet<&str>,
    ) -> Result<()> {
        check(
            self.target(permission, kind, id, pages),
            format!(
                "Permission required for this resource: {}",
                permission.label()
            ),
        )
    }
}

pub fn require_approvers(
    conn: &Connection,
    replacing_account: Option<(&str, &Account)>,
    replacing_role: Option<(&str, &Definition)>,
) -> Result<()> {
    let mut count = 0;
    for object in store::list(conn, "account")? {
        let access = match replacing_account {
            Some((id, account)) if id == object.id => {
                Access::for_account(conn, account, replacing_role)?
            }
            _ => Access::for_account(conn, &object.decode("account")?, replacing_role)?,
        };
        if access.any(Permission::Publish) {
            count += 1;
            if count == 2 {
                return Ok(());
            }
        }
    }
    anyhow::bail!("Independent approval requires two employees with publishing permission")
}

#[derive(Default)]
struct Widgets(BTreeMap<String, BTreeMap<String, String>>);

impl Widgets {
    fn insert_page(&mut self, id: &str, page: &Value) {
        if let Some(rows) = page["rows"].as_array() {
            for widget in rows.iter().filter_map(Value::as_array).flatten() {
                if let (Some(widget_id), Some(kind)) =
                    (widget["id"].as_str(), widget["type"].as_str())
                {
                    let sources = widget["calendar_sources"]
                        .as_array()
                        .filter(|ids| !ids.is_empty());
                    for source in sources
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .chain(sources.is_none().then_some(widget_id))
                    {
                        self.0
                            .entry(source.to_owned())
                            .or_default()
                            .insert(id.to_owned(), kind.to_owned());
                    }
                }
            }
        }
    }

    fn pages<'a>(&'a self, kind: Kind, id: &'a str, value: Option<&'a Value>) -> BTreeSet<&'a str> {
        if kind == Kind::Page {
            return BTreeSet::from([id]);
        }
        value
            .into_iter()
            .flat_map(|value| self.placements(kind, value))
            .map(|(_, page)| page)
            .collect()
    }

    fn placements<'a>(
        &'a self,
        kind: Kind,
        value: &'a Value,
    ) -> impl Iterator<Item = (&'a str, &'a str)> {
        referenced_widgets(kind, value).flat_map(move |id| {
            self.0
                .get(id)
                .into_iter()
                .flatten()
                .filter_map(move |(page, widget)| {
                    let matches = match kind {
                        Kind::Document => widget == "documents",
                        Kind::Record => matches!(widget.as_str(), "records" | "calendar"),
                        Kind::OrdinanceItem => widget == "ordinances",
                        Kind::Page => false,
                    };
                    matches.then_some((id, page.as_str()))
                })
        })
    }
}

fn referenced_widgets(kind: Kind, value: &Value) -> impl Iterator<Item = &str> {
    value["viewers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(move |_| kind == Kind::Document)
        .chain(
            value["widget"]
                .as_str()
                .filter(|_| matches!(kind, Kind::Record | Kind::OrdinanceItem)),
        )
}

pub enum ChangeAccess {
    Author,
    Review,
}

pub fn edits(conn: &Connection, actor: &Access, edits: &[Edit], mode: ChangeAccess) -> Result<()> {
    use Permission::*;
    if actor.admin {
        return Ok(());
    }
    let review = matches!(mode, ChangeAccess::Review);
    if review {
        check(
            actor.any(Publish),
            "This account cannot review or publish change sets",
        )?;
    }
    let old_settings = workflow::settings(conn)?;
    let mut before = Widgets::default();
    let mut after = Widgets::default();
    let changed_pages: BTreeMap<_, _> = edits
        .iter()
        .filter(|edit| edit.kind == "page")
        .map(|edit| (edit.target.as_str(), edit.value.as_ref()))
        .collect();
    for page in store::list(conn, "page")? {
        before.insert_page(&page.id, &page.value);
        if !changed_pages.contains_key(page.id.as_str()) {
            after.insert_page(&page.id, &page.value);
        }
    }
    for (id, value) in &changed_pages {
        if let Some(page) = value {
            after.insert_page(id, page);
        }
    }
    for edit in edits {
        if edit.kind == "virtual_host" {
            actor.require(if review { Publish } else { SiteSettings })?;
            continue;
        }
        if edit.kind == "settings" {
            if review {
                actor.require(Publish)?;
                continue;
            }
            let updated: model::Settings = model::decode(
                edit.value.clone().context("Site settings are required")?,
                "settings",
            )?;
            let mut required = Vec::new();
            if updated.design_language != old_settings.design_language {
                required.push(DesignLanguage);
            }
            if updated.save_metadata != old_settings.save_metadata {
                required.push(WorkingMetadata);
            }
            if updated.independent_approval != old_settings.independent_approval {
                required.push(ApprovalPolicy);
            }
            if updated.name != old_settings.name
                || updated.languages != old_settings.languages
                || updated.default_language != old_settings.default_language
                || updated.home != old_settings.home
                || updated.favicon != old_settings.favicon
                || updated.copyright_notice != old_settings.copyright_notice
                || updated.calendars != old_settings.calendars
                || updated.calendar_fields != old_settings.calendar_fields
                || updated.calendar_time_zone != old_settings.calendar_time_zone
            {
                required.push(SiteSettings);
            }
            if required.is_empty() {
                check(
                    [
                        DesignLanguage,
                        WorkingMetadata,
                        SiteSettings,
                        ApprovalPolicy,
                    ]
                    .into_iter()
                    .any(|permission| actor.global(permission)),
                    "This account cannot edit site settings",
                )?;
            }
            for permission in required {
                actor.require(permission)?;
            }
            continue;
        }
        let kind = Kind::from_object(&edit.kind).context("Unsupported type for authorization")?;
        let permission = if review {
            Publish
        } else if edit.value.is_none() {
            Withdraw
        } else {
            EditContent
        };
        let old = store::object(conn, &edit.kind, &edit.target)?;
        let mut pages = before.pages(kind, &edit.target, old.as_ref().map(|object| &object.value));
        if old.is_some() && pages.is_empty() {
            actor.require_target(permission, kind, &edit.target, &pages)?;
        }
        pages.extend(after.pages(kind, &edit.target, edit.value.as_ref()));
        actor.require_target(permission, kind, &edit.target, &pages)?;
    }
    let changed_widgets: BTreeSet<&str> = before
        .0
        .keys()
        .chain(after.0.keys())
        .filter(|id| before.0.get(*id) != after.0.get(*id))
        .map(String::as_str)
        .collect();
    if !changed_widgets.is_empty() {
        for kind in [Kind::Document, Kind::Record, Kind::OrdinanceItem] {
            store::for_each(conn, kind.object_kind(), |id, value| {
                if !referenced_widgets(kind, &value).any(|widget| changed_widgets.contains(widget))
                {
                    return Ok(());
                }
                let old: BTreeSet<_> = before.placements(kind, &value).collect();
                let new: BTreeSet<_> = after.placements(kind, &value).collect();
                let pages = old.union(&new).map(|&(_, page)| page).collect();
                if old.is_empty() && !new.is_empty() {
                    actor.require_target(
                        if review { Publish } else { EditContent },
                        kind,
                        id,
                        &BTreeSet::new(),
                    )?;
                }
                if review {
                    actor.require_target(Publish, kind, id, &pages)?;
                } else {
                    if !old.is_subset(&new) {
                        actor.require_target(Withdraw, kind, id, &pages)?;
                    }
                    if !new.is_subset(&old) {
                        actor.require_target(EditContent, kind, id, &pages)?;
                    }
                }
                Ok(())
            })?;
        }
    }
    Ok(())
}

pub fn can_review(conn: &Connection, actor: &Access, id: &str) -> Result<bool> {
    if !actor.any(Permission::Publish) {
        return Ok(false);
    }
    match edits(conn, actor, &store::edits(conn, id)?, ChangeAccess::Review) {
        Ok(()) => Ok(true),
        Err(error) if error.is::<Denied>() => Ok(false),
        Err(error) => Err(error),
    }
}

pub fn can_read_draft(
    conn: &Connection,
    actor: &Access,
    user: &str,
    id: &str,
    draft: &Draft,
) -> Result<bool> {
    Ok(draft.author == user
        || (draft.status == DraftStatus::Submitted && can_review(conn, actor, id)?)
        || (matches!(draft.status, DraftStatus::Approved | DraftStatus::Discarded)
            && actor.global(Permission::ViewWorkingHistory)))
}

pub fn require_asset(conn: &Connection, user: &str, digest: &str) -> Result<()> {
    asset_access(conn, user, digest, true)
}

pub fn require_publication_asset(conn: &Connection, user: &str, digest: &str) -> Result<()> {
    asset_access(conn, user, digest, false)
}

fn asset_access(conn: &Connection, user: &str, digest: &str, allow_review: bool) -> Result<()> {
    check(model::asset_digest(digest), "Invalid file identifier")?;
    let actor = Access::load(conn, user)?;
    let published: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM objects AS o,json_tree(o.value,'$.rows') AS j
                       WHERE o.kind='page' AND j.key='asset' AND j.value=?1)
         OR EXISTS(SELECT 1 FROM objects WHERE kind IN ('settings','virtual_host')
                   AND json_extract(value,'$.favicon.asset')=?1)
         OR EXISTS(
            SELECT 1 FROM objects AS s,json_each(s.value,'$.emergency.images') AS i
            WHERE s.kind='settings' AND s.id='site' AND json_extract(s.value,'$.emergency.active')=1
              AND json_extract(i.value,'$.asset')=?1
         )
         OR EXISTS(
            SELECT 1 FROM objects AS d, json_each(d.value,'$.viewers') AS v
            JOIN objects AS p ON p.kind='page'
            JOIN json_each(p.value,'$.rows') AS r
            JOIN json_each(r.value) AS w
            WHERE d.kind='document' AND json_extract(d.value,'$.asset')=?1
              AND json_extract(w.value,'$.type')='documents' AND json_extract(w.value,'$.id')=v.value
         )",
        [digest], |row| row.get(0),
    )?;
    if published {
        return Ok(());
    }
    if actor.global(Permission::Emergency)
        && workflow::settings(conn)?
            .emergency
            .is_some_and(|message| message.images.iter().any(|image| image.asset == digest))
    {
        return Ok(());
    }
    let can_read_withdrawn = actor.global(Permission::ViewWithdrawn);
    let old_public: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM published_asset_digests WHERE digest=?1)",
        [digest],
        |row| row.get(0),
    )?;
    if old_public {
        return check(
            can_read_withdrawn,
            "Permission required to read a withdrawn file",
        );
    }
    // Unattached uploads made through older clients retain their original owner.
    let owned: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM objects WHERE kind='account_asset' AND id=?1)
         OR EXISTS (
             SELECT 1 FROM events AS e, json_each(e.event,'$.changes') AS change
             WHERE json_extract(e.event,'$.operation')='upload asset'
               AND json_extract(e.event,'$.actor')=?2
               AND json_extract(change.value,'$.op')='asset'
               AND json_extract(change.value,'$.digest')=?3
         )",
        params![format!("{user}/{digest}"), user, digest],
        |row| row.get(0),
    )?;
    if owned {
        return Ok(());
    }
    let mut query = conn.prepare(
        "SELECT d.id,d.value FROM objects AS a JOIN objects AS d
         ON d.kind='draft' AND d.id=json_extract(a.value,'$.draft')
         WHERE a.kind='draft_asset' AND json_extract(a.value,'$.asset')=?1",
    )?;
    let mut rows = query.query([digest])?;
    while let Some(row) = rows.next()? {
        let draft: Draft = serde_json::from_str(row.get_ref(1)?.as_str()?)?;
        let id = row.get_ref(0)?.as_str()?;
        if (draft.author == user
            && (draft.status != DraftStatus::Discarded
                || actor.global(Permission::ViewWorkingHistory)))
            || (allow_review
                && draft.author != user
                && ((draft.status == DraftStatus::Submitted
                    && can_review(conn, &actor, id)?
                    && staged_asset(conn, id, digest)?)
                    || actor.global(Permission::ViewWorkingHistory)))
        {
            return Ok(());
        }
    }
    check(false, "You do not have access to this asset")
}

fn staged_asset(conn: &Connection, draft: &str, digest: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM objects AS o,json_tree(o.value,'$.value') AS j
                       WHERE o.kind='edit' AND json_extract(o.value,'$.draft')=?1
                         AND j.key='asset' AND j.value=?2)",
        params![draft, digest],
        |row| row.get(0),
    )?)
}
