use std::io::{self, Read, Seek, SeekFrom};
use std::ops::Range;

use anyhow::ensure;
use axum::{body::Body, http::StatusCode};

use super::*;

// Support one byte range. Ignore malformed and multipart headers, but
// distinguish a valid unsatisfiable range (416) from a full response.
fn range(headers: &HeaderMap, tag: &str, size: u64) -> Option<Range<u64>> {
    if headers
        .get(header::IF_RANGE)
        .is_some_and(|value| value != tag)
    {
        return None;
    }
    let mut ranges = headers.get_all(header::RANGE).iter();
    let (unit, spec) = ranges.next()?.to_str().ok()?.split_once('=')?;
    if !unit.eq_ignore_ascii_case("bytes") || ranges.next().is_some() {
        return None;
    }
    let (start, end) = spec.trim().split_once('-')?;
    let number = |s: &str| {
        // Decimal positions beyond u64 also exceed any SQLite BLOB.
        (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
            .then(|| s.parse::<u64>().unwrap_or(u64::MAX))
    };
    if start.is_empty() {
        return Some(size.saturating_sub(number(end)?)..size);
    }
    let start = number(start)?;
    if end.is_empty() {
        return Some(start..size);
    }
    let last = number(end)?;
    (last >= start).then(|| start..size.min(last.saturating_add(1)))
}

pub(super) async fn original(
    snapshot: Connection,
    row: i64,
    doc: Document,
    size: u64,
    headers: HeaderMap,
    head: bool,
) -> Web<Response> {
    let tag = format!("\"{}\"", doc.asset);
    let conditional = crate::read_precondition(&headers, &tag).is_some();
    let requested = if head || conditional {
        None
    } else {
        range(&headers, &tag, size)
    };
    let partial = requested.is_some();
    let span = requested.unwrap_or(0..size);
    let length = span.end.saturating_sub(span.start);
    let body = if head || conditional || length == 0 {
        Body::empty()
    } else {
        // Copy only the requested slice, releasing the SQLite snapshot before
        // handing a potentially slow reader the file.
        let start = span.start;
        let file = block(move || {
            let mut blob =
                snapshot.blob_open(rusqlite::DatabaseName::Main, "assets", "data", row, true)?;
            blob.seek(SeekFrom::Start(start))?;
            let mut file = tempfile::tempfile()?;
            ensure!(
                io::copy(&mut blob.take(length), &mut file)? == length,
                "Incomplete PDF range"
            );
            Ok(file)
        })
        .await?;
        file_body(file)?
    };
    let mut response = asset_response(
        body,
        &doc.asset,
        "application/pdf",
        length,
        Some(&doc.filename),
    )?;
    response
        .headers_mut()
        .insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    if partial {
        let value = if length == 0 {
            *response.status_mut() = StatusCode::RANGE_NOT_SATISFIABLE;
            format!("bytes */{size}")
        } else {
            *response.status_mut() = StatusCode::PARTIAL_CONTENT;
            format!("bytes {}-{}/{size}", span.start, span.end - 1)
        };
        response.headers_mut().insert(
            header::CONTENT_RANGE,
            HeaderValue::from_str(&value).map_err(anyhow::Error::from)?,
        );
    }
    Ok(response)
}
