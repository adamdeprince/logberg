//! Forecasts and polling metadata are local operational state. Write only
//! weather_cache, never Store::change or the published weather widget.
use std::{
    collections::{BTreeSet, HashMap},
    sync::{Arc, LazyLock},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, FixedOffset, Utc};
use reqwest::{Client, RequestBuilder, Response, StatusCode, header};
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
            if let Err(error) = refresh(&store, &client, &agent, zip, RequestBuilder::send).await {
                tracing::warn!(%zip, %error, "Weather refresh failed");
            }
        }
    }
}

async fn refresh(
    store: &Store,
    client: &Client,
    agent: &str,
    zip: &str,
    mut send: impl AsyncFnMut(RequestBuilder) -> reqwest::Result<Response>,
) -> Result<()> {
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
            let response = send(request(format!("{NWS}/points/{lat},{lon}"))).await?;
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
    let response = send(forecast).await?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        audit, model,
        tests::{app, call},
        workflow,
    };
    use axum::{body::Body, http};
    use serde_json::{Value, json};

    #[tokio::test]
    async fn forecasts_and_cache_updates_stay_out_of_signed_history_and_payloads() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut store = Store::open(directory.path().join("site.sqlite3"), "primary")?;
        let key = audit::provider().generate(&directory.path().join("test.pem"))?;
        store.init_audit(&key, uuid::Uuid::new_v4())?;
        store.configure_audit_signer(Some(key))?;
        workflow::bootstrap(&store, "admin", Some("test-muni-passphrase"))?;
        let page = model::id();
        let zip = "05001";
        let widget = json!({"id":model::id(),"type":"weather","title":{"en":"Weather"},"zip":zip});
        let publish = || -> Result<u64> {
            let value = json!({"slug":"forecast","title":{"en":"Forecast"},"rows":[[widget]]});
            store.change("admin", "publish weather page", |_| {
                Ok((vec![store::Operation::put("page", &page, value)?], ()))
            })?;
            Ok(audit::head(&store.read()?)?.unwrap().0)
        };
        let first = publish()?;
        let app = app(store.clone())?;
        let client = app.http.clone();
        let (public, _) = crate::routers(app);
        let get = async |url: &str| -> Result<axum::body::Bytes> {
            let (status, _, body) = call(
                &public,
                "GET",
                url,
                None,
                Body::empty(),
                "application/octet-stream",
            )
            .await?;
            assert_eq!(status, StatusCode::OK, "{url}");
            Ok(body)
        };
        let payload = get(&format!("/audit/payloads/{first}/site.json")).await?;
        let metadata: Value = serde_json::from_slice(&payload)?;
        let published = metadata["pages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == page)
            .unwrap();
        assert_eq!(published["rows"][0][0], widget);
        let archive = get("/audit/export").await?;
        let export = get("/exports/site.json").await?;
        let position = store.position()?.checkpoint;

        // Exercise the actual polling and persistence paths with synthetic NWS
        // responses. Only the HTTP transport is replaced.
        let now = Utc::now();
        let etag = r#""cached-weather-only""#;
        refresh(
            &store,
            &client,
            "test",
            zip,
            async |request: RequestBuilder| {
                let request = request.build()?;
                let mut reply = http::Response::builder();
                let properties = if request.url().path().starts_with("/points/") {
                    json!({"gridId":"BTV","gridX":12,"gridY":34})
                } else {
                    assert_eq!(request.url().path(), "/gridpoints/BTV/12,34/forecast");
                    reply = reply.header(header::ETAG, etag);
                    json!({"updated":now, "periods":[{
                        "name":"Today","endTime":now + chrono::Duration::hours(6),
                        "shortForecast":"Snow","detailedForecast":"Flurries over the henhouse."
                    }]})
                };
                Ok(reply
                    .body(json!({"properties":properties}).to_string())
                    .unwrap()
                    .into())
            },
        )
        .await?;
        assert!(
            std::str::from_utf8(&get("/pages/forecast").await?)?
                .contains("Flurries over the henhouse.")
        );
        for status in [StatusCode::NOT_MODIFIED, StatusCode::TOO_MANY_REQUESTS] {
            // Make polling due without sleeping through a refresh interval.
            store.lock()?.execute(
                "UPDATE weather_cache SET next_attempt=0,checked_at=0 WHERE zip=?1",
                [zip],
            )?;
            let result = refresh(
                &store,
                &client,
                "test",
                zip,
                async |request: RequestBuilder| {
                    assert_eq!(request.build()?.headers()[header::IF_NONE_MATCH], etag);
                    let reply = http::Response::builder().status(status);
                    let reply = if status == StatusCode::NOT_MODIFIED {
                        reply.header(header::CACHE_CONTROL, "max-age=3600")
                    } else {
                        reply.header(header::RETRY_AFTER, "3600")
                    };
                    Ok(reply.body("").unwrap().into())
                },
            )
            .await;
            assert_eq!(result.is_ok(), status == StatusCode::NOT_MODIFIED);
            assert!(claim(&store, zip, now.timestamp() + 2 * REFRESH_SECONDS)?.is_none());
            let (_, stale) = cached(&store.read()?, zip, now.timestamp())?.unwrap();
            assert_eq!(stale, status == StatusCode::TOO_MANY_REQUESTS);
        }
        assert_eq!(store.position()?.checkpoint, position);
        assert_eq!(get("/audit/export").await?, archive);
        assert_eq!(get("/exports/site.json").await?, export);

        // A subsequent signed publication must also be independent of the
        // populated cache. Identical page configuration yields identical bytes.
        let next = publish()?;
        assert_eq!(next, first + 1);
        assert_eq!(
            get(&format!("/audit/payloads/{next}/site.json")).await?,
            payload
        );
        Ok(())
    }

    #[test]
    fn weather_claim_survives_restart_and_never_appends_publication_events() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("muni.sqlite3");
        assert!(supports("05001") && supports("85225") && !supports("99999"));
        let store = Store::open(path.clone(), "primary")?;
        assert!(claim(&store, "85225", 1000)?.is_some());
        let before = store.position()?.checkpoint;
        let report = serde_json::from_value::<Properties<Forecast>>(serde_json::json!({
            "properties":{
                "updated":"1970-01-01T00:16:40Z",
                "periods":[
                    {"name":"Expired","endTime":"1970-01-01T00:00:00Z",
                    "shortForecast":"","detailedForecast":""},
                    {"name":"Today","endTime":"1970-01-01T02:00:00Z","temperature":61,
                    "temperatureUnit":"F","shortForecast":"Sunny","detailedForecast":"Clear skies"}
                ]
            }
        }))?
        .properties
        .report(1000)?;
        store.lock()?.execute(
            "UPDATE weather_cache SET report=?1,checked_at=1000 WHERE zip='85225'",
            [serde_json::to_string(&report)?],
        )?;
        drop(store);
        let store = Store::open(path, "primary")?;
        let (cached, stale) =
            cached(&store.read()?, "85225", 1001)?.context("Missing saved forecast")?;
        assert_eq!(cached.temperature, Some(61));
        assert!(!stale);
        assert!(claim(&store, "85225", 1001)?.is_none());
        assert!(claim(&store, "85225", 1899)?.is_none());
        assert!(claim(&store, "85225", 1900)?.is_some());
        assert_eq!(store.position()?.checkpoint, before);
        let spare = Store::open(directory.path().join("spare.sqlite3"), "spare")?;
        assert!(claim(&spare, "85225", 1900)?.is_none());
        Ok(())
    }
}
