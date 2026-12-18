//! Read-only, publisher-side inspection. No witness list or receipt service.
use super::{Site, esc, local_url, time, tr};
use crate::{audit, model};
use anyhow::{Context, Result, ensure};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use muni_audit_protocol::{CHECKPOINT_CONTEXT, Checkpoint, PublicKey, event_digest};
use rusqlite::Connection;
use std::{fmt::Write as _, sync::Mutex};

struct Checked {
    key: PublicKey,
    canonical: Vec<u8>,
    signature: Vec<u8>,
    at: String,
}

fn check(key: &PublicKey, canonical: Vec<u8>, signature: Vec<u8>) -> Result<String> {
    // OpenSSL is a subprocess. Reuse a successful result only while every
    // input is byte-identical and always display the actual verification time.
    static LAST: Mutex<Option<Checked>> = Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(c) = last.as_ref()
        && c.key == *key
        && c.canonical == canonical
        && c.signature == signature
    {
        return Ok(c.at.clone());
    }
    audit::provider().verify(key, CHECKPOINT_CONTEXT, &canonical, &signature)?;
    let at = model::now();
    *last = Some(Checked {
        key: *key,
        canonical,
        signature,
        at: at.clone(),
    });
    Ok(at)
}

const FAILED: &str = "The publisher could not verify the checkpoint. Check the key, signature and event digest independently.";
fn state(conn: &Connection, site: &Site, lang: &str) -> Result<String> {
    let t = |s| tr(lang, s);
    let Some((identity, key)) = audit::identity(conn)? else {
        ensure!(audit::head(conn)?.is_none(), "Missing signing identity");
        return Ok(format!(
            "<p><strong>{}</strong> {}</p>",
            t("Signing disabled."),
            t("There are no signed checkpoints for this site.")
        ));
    };
    let zone = site.settings.calendar_time_zone.as_deref();
    let (n, digest) = audit::head(conn)?.context("Missing head")?;
    let (genesis, start): (i64, String) = conn.query_row(
        "SELECT revision,json_extract(e.event,'$.time') FROM audit_events
         JOIN events e ON revision=e.seq WHERE sequence=zeroblob(8)",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let mut out = format!(
        r#"<p><strong>{} · ML-DSA-87</strong> · {} {}</p>"#,
        t("Signing enabled"),
        t("Signing began"),
        time(&start, zone, lang)
    );
    if conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM public_history WHERE sequence<?1)",
        [genesis],
        |r| r.get::<_, bool>(0),
    )? {
        let _ = write!(
            out,
            "<p>{}</p>",
            t("Earlier publications predate signing and are outside its coverage.")
        );
    }
    // Deployment disclosure only. This is neither a receipt nor a liveness check.
    if let Ok(operator) = std::env::var("MUNI_PUBLISHER_WITNESS_OPERATOR")
        && !operator.trim().is_empty()
    {
        let _ = write!(
            out,
            "<p>{} · {}</p>",
            t("Operator of the publisher’s own witness"),
            esc(operator.trim())
        );
    }
    let verified = (|| -> Result<_> {
        let (bytes, sig, event): (Vec<u8>, Vec<u8>, Vec<u8>) = conn.query_row(
            "SELECT c.canonical,c.signature,e.canonical FROM audit_checkpoints c
             JOIN audit_events e USING(sequence) WHERE sequence=?1",
            [n.to_be_bytes()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        let cp = Checkpoint::parse(&bytes)?;
        ensure!(
            cp.identity == identity
                && cp.sequence == n
                && cp.event == digest
                && event_digest(&event) == digest,
            "Inconsistent checkpoint"
        );
        check(&key, bytes, sig)
    })();
    let _ = write!(
        out,
        r#"<p><a href="/audit/checkpoints/{n}">{} {n}</a> · "#,
        t("Latest checkpoint")
    );
    match verified {
        Ok(at) => {
            let _ = write!(
                out,
                "{} {}",
                t("Signature checked by this publisher at"),
                time(&at, zone, lang)
            );
        }
        Err(_) => out.push_str(t(FAILED)),
    }
    let _ = write!(
        out,
        r#"</p><details><summary>{}</summary><dl><dt>{} · SHA3-512</dt><dd><code>{}</code></dd><dt>{}</dt><dd><code>{}</code></dd></dl><p>{}</p><p class="history-actions"><a href="/audit/head">{}</a><a href="/audit/genesis">{}</a><a href="/audit/export">{}</a></p></details>"#,
        t("Public key and verification files"),
        t("Municipal key fingerprint"),
        hex::encode(identity.key),
        t("Event digest"),
        hex::encode(digest),
        t("Confirm this fingerprint through a separate municipal channel before trusting it."),
        t("Signed audit head"),
        t("Genesis record"),
        t("Download signed history")
    );
    Ok(out)
}

pub(super) fn summary(conn: &Connection, site: &Site, lang: &str, expanded: bool) -> String {
    let t = |s| tr(lang, s);
    let open = if expanded { " open" } else { "" };
    let status = state(conn, site, lang).unwrap_or_else(|_| format!("<p>{}</p>", t(FAILED)));
    format!(
        r#"<section class="integrity" id="integrity"><h2>{}</h2>{status}
        <p>{}</p><p>{}</p>
        <details id="verify"{open}><summary>{}</summary><p>{}</p>
        <p><a href="/trust/witness.tar">{}</a></p>
        <pre><code>tar -xf sovereignty-witness.tar
cd sovereignty-witness
cargo build --release -p muni-witness
target/release/witnessd wss://HOST/audit/stream witness.sqlite3 MUNICIPALITY_UUID CHAIN_UUID KEY_FINGERPRINT --once
target/release/witnessctl verify witness.sqlite3
target/release/witnessctl event witness.sqlite3 SEQUENCE</code></pre>
        <p>{}</p></details>
        <div class="history-actions"><a href="{}">{}</a><a href="https://github.com/adamdeprince/sovereignty">{}</a></div></section>"#,
        t("Publication integrity"),
        t(
            "Publication times come from the publisher. A signature alone cannot establish when a witness saw a publication."
        ),
        t(
            "Independent observation is unknown. Witnesses can keep their own records without reporting back."
        ),
        t("Verify this publication independently"),
        t(
            "For signed sites, use Rust and OpenSSL with ML-DSA-87 support. Review the source before building. Replace HOST with the site host. Obtain the municipality ID, chain ID and key fingerprint from the signed head and confirm them separately. Use a new local database. No account is required."
        ),
        t("Download matching witness source (TAR)"),
        t(
            "Use the checkpoint number for SEQUENCE. Compare the digest with your own copy. A local signature check cannot establish independent observation or the completeness of the historical record."
        ),
        esc(&local_url("/trust/protocol.html", lang)),
        t("Audit protocol (English)"),
        t("Witness software")
    )
}

pub(super) fn reference(
    db: &Connection,
    revision: i64,
    encoded: Option<&str>,
    lang: &str,
) -> Result<String> {
    let t = |s| tr(lang, s);
    let Some(encoded) = encoded else {
        return Ok(format!(
            "<p class=\"signature\">{}</p>",
            t("Unsigned publication")
        ));
    };
    let Some(bytes) = URL_SAFE_NO_PAD.decode(encoded).ok() else {
        return Ok(format!("<p>{}</p>", t(FAILED)));
    };
    let Ok(cp) = Checkpoint::parse(&bytes) else {
        return Ok(format!("<p>{}</p>", t(FAILED)));
    };
    let n = cp.sequence;
    let exists: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM audit_checkpoints c JOIN audit_events e USING(sequence)
         WHERE c.sequence=?1 AND c.canonical=?2 AND e.digest=?3 AND e.revision=?4)",
        rusqlite::params![n.to_be_bytes(), bytes, cp.event, revision],
        |r| r.get(0),
    )?;
    if !exists {
        return Ok(format!("<p>{}</p>", t(FAILED)));
    }
    Ok(format!(
        r#"<details class="technical"><summary>{} · {}</summary><p class="history-actions"><a href="/audit/checkpoints/{n}">{} {n}</a><a href="/audit/events/{n}">{} {n}</a><a href="{}">{}</a></p><p>{} · SHA3-512 <code>{}</code></p></details>"#,
        t("Signed publication"),
        t("Signature references"),
        t("Signed checkpoint"),
        t("Audit event"),
        esc(&local_url("/trust?verify=true#verify", lang)),
        t("Verify this publication independently"),
        t("Event digest"),
        hex::encode(cp.event)
    ))
}
