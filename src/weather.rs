use std::{
    collections::{BTreeSet, HashMap},
    sync::{Arc, LazyLock},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, FixedOffset, Utc};
use reqwest::{Client, Response, StatusCode, header};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use crate::{
    model::{Page, WidgetBody},
    store::{self, Store},
};

const NWS: &str = "https://api.weather.gov";
const REFRESH_SECONDS: i64 = 15 * 60;
static ZIP_POINTS: LazyLock<HashMap<&'static str, (&'static str, &'static str)>> =
    LazyLock::new(|| {
        include_str!("../assets/us-zcta-2026.csv")
            .lines()
            .map(|line| {
                let (zip, point) = line.split_once(',').expect("Census ZIP and coordinates");
                (
                    zip,
                    point
                        .split_once(',')
                        .expect("Census latitude and longitude"),
                )
            })
            .collect()
    });

pub fn supports(zip: &str) -> bool {
    ZIP_POINTS.contains_key(zip)
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Grid {
    grid_id: String,
    grid_x: i32,
    grid_y: i32,
}

impl Grid {
    fn url(&self) -> Result<String> {
        ensure!(
            !self.grid_id.is_empty()
                && self
                    .grid_id
                    .bytes()
                    .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit()),
            "The weather service returned an invalid office code"
        );
        Ok(format!(
            "{NWS}/gridpoints/{}/{},{}/forecast",
            self.grid_id, self.grid_x, self.grid_y
        ))
    }
}

#[derive(Deserialize)]
struct Properties<T> {
    properties: T,
}

#[derive(Deserialize)]
struct Forecast {
    updated: DateTime<FixedOffset>,
    periods: Vec<Period>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Period {
    name: String,
    temperature: Option<i32>,
    #[serde(default)]
    temperature_unit: String,
    short_forecast: String,
    detailed_forecast: String,
    end_time: DateTime<FixedOffset>,
}

#[derive(Deserialize, Serialize)]
pub struct Report {
    pub title: String,
    pub summary: String,
    pub details: String,
    pub temperature: Option<i32>,
    pub unit: String,
    pub updated: DateTime<FixedOffset>,
    pub ends: DateTime<FixedOffset>,
}

impl Forecast {
    fn report(self, now: i64) -> Result<Report> {
        let period = self
            .periods
            .into_iter()
            .find(|period| period.end_time.timestamp() > now)
            .context("No upcoming forecast period for this ZIP code")?;
        ensure!(
            period.temperature.is_none() || matches!(period.temperature_unit.as_str(), "F" | "C"),
            "Unknown temperature unit"
        );
        Ok(Report {
            title: period.name,
            summary: period.short_forecast,
            details: period.detailed_forecast,
            temperature: period.temperature,
            unit: period.temperature_unit,
            updated: self.updated,
            ends: period.end_time,
        })
    }
}

struct Attempt {
    grid: Option<Grid>,
    etag: Option<String>,
}

fn claim(store: &Store, zip: &str, now: i64) -> Result<Option<Attempt>> {
    let mut conn = store.lock()?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if store::local(&tx, "role")?.as_deref() != Some("primary") {
        return Ok(None);
    }
    // Record the next eligible time before any HTTP call. A crash or restart cannot
    // repeat an incomplete fetch immediately, including the initial ZIP lookup.
    let next = now
        .checked_add(REFRESH_SECONDS)
        .context("Weather poll time overflow")?;
    let attempt: Option<(Option<String>, Option<String>)> = tx.query_row(
        "INSERT INTO weather_cache(zip,next_attempt) VALUES (?1,?2)
         ON CONFLICT(zip) DO UPDATE SET next_attempt=excluded.next_attempt
         WHERE weather_cache.next_attempt<=?3 RETURNING grid,CASE WHEN unixepoch(json_extract(report,'$.ends'))>?3 THEN etag END",
        params![zip, next, now], |row| Ok((row.get(0)?, row.get(1)?)),
    ).optional()?;
    tx.commit()?;
    attempt
        .map(|(grid, etag)| {
            Ok(Attempt {
                grid: grid.map(|grid| serde_json::from_str(&grid)).transpose()?,
                etag,
            })
        })
        .transpose()
}

pub fn cached(conn: &Connection, zip: &str, now: i64) -> Result<Option<(Report, bool)>> {
    let stored: Option<(String, i64)> = conn.query_row(
        "SELECT report,checked_at FROM weather_cache WHERE zip=?1 AND report IS NOT NULL AND checked_at IS NOT NULL",
        [zip], |row| Ok((row.get(0)?, row.get(1)?)),
    ).optional()?;
    stored
        .map(|(report, checked)| {
            let report: Report = serde_json::from_str(&report)?;
            let stale = now.saturating_sub(checked) >= REFRESH_SECONDS * 2
                || report.ends.timestamp() <= now;
            Ok((report, stale))
        })
        .transpose()
}

fn update_zips(
    store: &Store,
    generation: &mut Option<i64>,
    zips: &mut BTreeSet<String>,
) -> Result<()> {
    let mut conn = store.read()?;
    let read = conn.transaction()?;
    if store::local(&read, "role")?.as_deref() != Some("primary") {
        *generation = None;
        zips.clear();
        return Ok(());
    }
    let revision: i64 = read.query_row(
        "SELECT COALESCE(MAX(sequence),0) FROM public_history WHERE kind='page'",
        [],
        |row| row.get(0),
    )?;
    if *generation != Some(revision) {
        let mut next = BTreeSet::new();
        store::for_each(&read, "page", |_, value| {
            let page: Page = crate::model::decode(value, "page")?;
            next.extend(
                page.rows
                    .into_iter()
                    .flatten()
                    .filter_map(|widget| match widget.body {
                        WidgetBody::Weather { zip } if supports(&zip) => Some(zip),
                        _ => None,
                    }),
            );
            Ok(())
        })?;
        *zips = next;
        *generation = Some(revision);
    }
    Ok(())
}

pub async fn run(store: Store, client: Client, origin: Arc<str>) {
    let agent = format!("Sovereignty/{} ({origin})", env!("CARGO_PKG_VERSION"));
    // Notice newly published widgets quickly. Per-ZIP admission remains durable.
    let mut tick = tokio::time::interval(Duration::from_secs(15));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut revision = None;
    let mut zips = BTreeSet::new();
    loop {
        tick.tick().await;
        if let Err(error) = update_zips(&store, &mut revision, &mut zips) {
            tracing::warn!(%error, "Could not load published weather widgets");
            continue;
        }
        for zip in &zips {
            if let Err(error) = refresh(&store, &client, &agent, zip).await {
                tracing::warn!(%zip, %error, "Weather refresh failed");
            }
        }
    }
}

async fn refresh(store: &Store, client: &Client, agent: &str, zip: &str) -> Result<()> {
    let Some(attempt) = claim(store, zip, Utc::now().timestamp())? else {
        return Ok(());
    };
    let request = |url: String| {
        client
            .get(url)
            .header(header::USER_AGENT, agent)
            .header(header::ACCEPT, "application/geo+json")
            .timeout(Duration::from_secs(15))
    };
    let grid = match attempt.grid {
        Some(grid) => grid,
        None => {
            let (lat, lon) = ZIP_POINTS
                .get(zip)
                .context("ZIP code has no geographic coordinates")?;
            let response = request(format!("{NWS}/points/{lat},{lon}")).send().await?;
            if !response.status().is_success() {
                honor_service_delay(store, zip, &response)?;
            }
            let grid = response
                .error_for_status()?
                .json::<Properties<Grid>>()
                .await?
                .properties;
            grid.url()?;
            store.lock()?.execute(
                "UPDATE weather_cache SET grid=?2,etag=NULL WHERE zip=?1",
                params![zip, serde_json::to_string(&grid)?],
            )?;
            grid
        }
    };
    let mut forecast = request(grid.url()?);
    if let Some(etag) = attempt.etag {
        forecast = forecast.header(header::IF_NONE_MATCH, etag);
    }
    let response = forecast.send().await?;
    honor_service_delay(store, zip, &response)?;
    let now = Utc::now().timestamp();
    match response.status() {
        StatusCode::NOT_MODIFIED => {
            store.lock()?.execute(
                "UPDATE weather_cache SET checked_at=?2 WHERE zip=?1 AND report IS NOT NULL",
                params![zip, now],
            )?;
        }
        StatusCode::NOT_FOUND | StatusCode::GONE => {
            store.lock()?.execute(
                "UPDATE weather_cache SET grid=NULL,etag=NULL WHERE zip=?1",
                [zip],
            )?;
            anyhow::bail!("The weather grid moved or is unavailable");
        }
        _ => {
            let etag = response
                .headers()
                .get(header::ETAG)
                .and_then(|etag| etag.to_str().ok())
                .map(str::to_owned);
            let report = response
                .error_for_status()?
                .json::<Properties<Forecast>>()
                .await?
                .properties
                .report(now)?;
            store.lock()?.execute(
                "UPDATE weather_cache SET report=?2,etag=?3,checked_at=?4 WHERE zip=?1",
                params![zip, serde_json::to_string(&report)?, etag, now],
            )?;
        }
    }
    Ok(())
}

fn honor_service_delay(store: &Store, zip: &str, response: &Response) -> Result<()> {
    let headers = response.headers();
    let now = Utc::now().timestamp();
    let time = |name| headers.get(name).and_then(|value| value.to_str().ok());
    let max_age = time(header::CACHE_CONTROL)
        .and_then(|value| {
            value
                .split(',')
                .find_map(|part| part.trim().strip_prefix("max-age="))
        })
        .and_then(|value| value.trim_matches('"').parse::<u32>().ok())
        .map(|age| {
            age.saturating_sub(
                time(header::AGE)
                    .and_then(|age| age.parse::<u32>().ok())
                    .unwrap_or(0),
            )
        });
    let retry = time(header::RETRY_AFTER).and_then(|retry| {
        retry
            .parse::<u32>()
            .ok()
            .map(|seconds| now + i64::from(seconds))
            .or_else(|| {
                DateTime::parse_from_rfc2822(retry)
                    .ok()
                    .map(|date| date.timestamp())
            })
    });
    let until = max_age
        .map(|seconds| now + i64::from(seconds))
        .into_iter()
        .chain(retry)
        .max();
    if let Some(until) = until {
        store.lock()?.execute(
            "UPDATE weather_cache SET next_attempt=max(next_attempt,?2) WHERE zip=?1",
            params![zip, until],
        )?;
    }
    Ok(())
}
