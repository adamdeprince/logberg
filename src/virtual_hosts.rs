use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use anyhow::{Context, Result, ensure};
use axum::{
    extract::{FromRequestParts, Request},
    http::{StatusCode, header, request::Parts, uri::Authority},
};
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use url::Url;

use crate::{
    App, Error, Web,
    model::{self, Edit, Page},
    store::{self, Store},
};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct VirtualHost {
    pub hostname: String,
    pub home: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub favicon: Option<model::Icon>,
}

pub fn hostname(input: &str) -> Result<String> {
    let name = input.trim().to_ascii_lowercase();
    // DNS names must also work as SNI names and certificate directory names.
    ensure!(
        !name.ends_with('.')
            && !name.contains('_')
            && rustls::pki_types::DnsName::try_from(name.as_str()).is_ok()
            && matches!(url::Host::parse(&name), Ok(url::Host::Domain(ref domain)) if domain == &name),
        "Enter a DNS hostname without a scheme, port or path"
    );
    Ok(name)
}

pub fn origin(base: &str, name: &str) -> Result<String> {
    let mut url = Url::parse(base)?;
    url.set_host(Some(name))?;
    Ok(url.origin().ascii_serialization())
}

pub fn configure(store: &Store, origins: &[&str]) -> Result<()> {
    let mut names = BTreeSet::new();
    for origin in origins {
        let url = Url::parse(origin)?;
        names.insert(
            url.host_str()
                .context("Missing hostname")?
                .trim_end_matches('.')
                .to_owned(),
        );
    }
    let conn = store.lock()?;
    for name in &names {
        ensure!(
            lookup(&conn, name)?.is_none(),
            "Virtual host {name} conflicts with a deployment hostname"
        );
    }
    store::set(&conn, "reserved_hostnames", serde_json::to_string(&names)?)
}

pub fn validate(conn: &Connection, edits: &[Edit], pages: &BTreeMap<String, Page>) -> Result<()> {
    let mut hosts = BTreeMap::new();
    store::for_each(conn, "virtual_host", |id, value| {
        hosts.insert(
            id.to_owned(),
            model::decode::<VirtualHost>(value, "virtual_host")?,
        );
        Ok(())
    })?;
    for edit in edits.iter().filter(|edit| edit.kind == "virtual_host") {
        if let Some(value) = &edit.value {
            hosts.insert(
                edit.target.clone(),
                model::decode(value.clone(), "virtual_host")?,
            );
        } else {
            hosts.remove(&edit.target);
        }
    }
    let mut names: BTreeSet<String> = store::local(conn, "reserved_hostnames")?
        .map(|value| serde_json::from_str(&value))
        .transpose()?
        .unwrap_or_default();
    for host in hosts.into_values() {
        ensure!(
            pages.contains_key(&host.home),
            "Select an existing home page for {}",
            host.hostname
        );
        ensure!(
            names.insert(host.hostname.clone()),
            "Hostname {} is already in use",
            host.hostname
        );
    }
    Ok(())
}

fn lookup(conn: &Connection, name: &str) -> Result<Option<(uuid::Uuid, VirtualHost)>> {
    let value: Option<(String,String)> = conn.query_row(
        "SELECT id,value FROM objects WHERE kind='virtual_host' AND json_extract(value,'$.hostname')=?1",
        [name], |row| Ok((row.get(0)?,row.get(1)?))
    ).optional()?;
    value
        .map(|(id, value)| Ok((uuid::Uuid::parse_str(&id)?, serde_json::from_str(&value)?)))
        .transpose()
}

fn misdirected() -> Error {
    Error(
        StatusCode::MISDIRECTED_REQUEST,
        "Unknown or invalid hostname".into(),
    )
}

// Select only published hosts. Never construct a public origin from an untrusted header.
pub fn select(app: &mut App, request: &Request, admin: bool) -> Web<()> {
    let conn = app.store.read()?;
    if !admin
        && request.uri().path() != "/health"
        && store::local(&conn, "role")?.as_deref() != Some("primary")
    {
        return Err(Error(
            StatusCode::SERVICE_UNAVAILABLE,
            "This server is the standby".into(),
        ));
    }
    crate::validators::check_alert(request, &conn);
    // Single-site installations historically allowed arbitrary proxy hostnames.
    // Keep checking after the last removal so a retired name cannot serve the default home.
    let enabled: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM public_history WHERE kind='virtual_host')",
            [],
            |row| row.get(0),
        )
        .map_err(anyhow::Error::from)?;
    if !enabled {
        return Ok(());
    }
    let mut fields = request.headers().get_all(header::HOST).iter();
    let authority = fields
        .next()
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<Authority>().ok())
        .ok_or_else(misdirected)?;
    if fields.next().is_some()
        || authority.as_str().contains('@')
        || (authority.as_str() != authority.host() && authority.port_u16().is_none())
        || request
            .uri()
            .authority()
            .is_some_and(|uri| uri != &authority)
    {
        return Err(misdirected());
    }
    let name = authority.host().to_ascii_lowercase();
    let base = if admin {
        &app.admin_origin
    } else {
        &app.public_origin
    };
    if Url::parse(base).map_err(anyhow::Error::from)?.host_str() == Some(&name) {
        app.traffic.host = crate::traffic::Host::Primary;
        return Ok(());
    }
    if admin {
        return Err(misdirected());
    }
    let (id, host) = lookup(&conn, &name)?.ok_or_else(misdirected)?;
    app.traffic.host = crate::traffic::Host::Virtual(id);
    app.public_origin = origin(base, &host.hostname)?.into();
    app.store.virtual_host = Some(Arc::new(host));
    Ok(())
}

// Public handlers use this extractor to see the request's selected origin and home.
// Direct preview routes have no host override and use their own application state.
impl FromRequestParts<App> for App {
    type Rejection = std::convert::Infallible;
    async fn from_request_parts(parts: &mut Parts, state: &App) -> Result<Self, Self::Rejection> {
        Ok(parts
            .extensions
            .remove::<App>()
            .unwrap_or_else(|| state.clone()))
    }
}
