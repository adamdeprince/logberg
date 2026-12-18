use std::{
    collections::BTreeSet,
    fs::File,
    io::{BufReader, BufWriter, IsTerminal, Write, stdout},
    path::Path,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use crossterm::event::{self, KeyCode, KeyEventKind};
use muni_audit_protocol::{Action, Event, Identity, MANIFEST_CONTEXT, Manifest};
use muni_witness::{Log, openssl, payload};
use ratatui::{
    layout::Constraint,
    widgets::{Block, Paragraph, Wrap},
};
use serde_json::{Value, json};

fn main() -> std::process::ExitCode {
    match run() {
        Ok(conflict) => {
            if conflict {
                std::process::ExitCode::from(2)
            } else {
                std::process::ExitCode::SUCCESS
            }
        }
        Err(error) => {
            eprintln!("{error:#}");
            std::process::ExitCode::FAILURE
        }
    }
}

fn run() -> Result<bool> {
    let mut args = std::env::args().skip(1);
    let usage = "Usage: witnessctl <view|status|warnings|verify|event|traffic|editorial|evidence|compare|verify-document|recover|export|import> LOG [arguments]";
    let command = args.next().context(usage)?;
    let path = args.next().context(usage)?;
    if command == "import" {
        let usage =
            "Usage: witnessctl import LOG BUNDLE MUNICIPALITY_UUID CHAIN_UUID KEY_FINGERPRINT";
        let archive = BufReader::new(File::open(args.next().context(usage)?)?);
        let municipality = args.next().context(usage)?.parse()?;
        let chain = args.next().context(usage)?.parse()?;
        let key = hex::decode(args.next().context(usage)?)?
            .try_into()
            .ok()
            .context("Expected SHA3-512 key fingerprint")?;
        let mut log = Log::open_write(
            Path::new(&path),
            Identity {
                municipality,
                chain,
                key,
            },
        )?;
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(muni_witness::import(&mut log, archive))?;
        print(&log.status()?)?;
        return Ok(false);
    }
    let log = Log::open_read(Path::new(&path))?;
    match command.as_str() {
        "view" => view(&log)?,
        "status" => print(&log.status()?)?,
        "warnings" => payload::list_warnings(&log, |warning| {
            writeln!(stdout().lock(), "{warning}")?;
            Ok(())
        })?,
        "recover" => {
            let point = args
                .next()
                .context("Supply an audit sequence or RFC 3339 time")?;
            let destination = args
                .next()
                .context("Supply the recovery JSON output path")?;
            let sequence = match point.parse() {
                Ok(sequence) => sequence,
                Err(_) => payload::sequence_at(&log, &point)?,
            };
            let checkpoint = payload::recover(
                &log,
                &payload::directory(Path::new(&path)),
                sequence,
                Path::new(&destination),
            )?;
            print(&json!({"checkpoint":checkpoint.to_string(),"site":destination}))?;
        }
        "export" => {
            let mut output = BufWriter::new(stdout().lock());
            log.export(&mut output)?;
            output.flush()?;
        }
        "verify" => {
            log.verify()?;
            print(&log.status()?)?;
        }
        "event" => {
            let seq = args.next().context("Supply the event sequence")?.parse()?;
            print(&event_view(&log, seq)?)?;
        }
        "traffic" => {
            let mut output = BufWriter::new(stdout().lock());
            use muni_audit_protocol::traffic::Host;
            let scope = match args.next().as_deref() {
                None | Some("unscoped") => Host::Unscoped,
                Some("primary") => Host::Primary,
                Some(id) => Host::Virtual(
                    id.parse()
                        .context("Use primary, unscoped or a virtual host UUID")?,
                ),
            };
            muni_witness::traffic_report_for(&log, &mut output, scope)?;
            output.flush()?;
        }
        "editorial" => {
            let seq = args
                .next()
                .context("Supply the sequence of the first editorial batch record")?
                .parse()?;
            let mut output = BufWriter::new(stdout().lock());
            editorial_batch(&log, seq, &mut output)?;
            writeln!(output)?;
            output.flush()?;
        }
        "evidence" => {
            let id = args
                .next()
                .context("Supply the discrepancy record ID")?
                .parse()?;
            print(&log.evidence_export(id)?)?;
        }
        "compare" => {
            let peer = args
                .next()
                .context("Supply the independently collected peer database path")?;
            let samples = args.next().map(|count| count.parse()).transpose()?;
            let peer_log = Log::open_read(Path::new(&peer))?;
            return compare(&log, &peer_log, &path, &peer, samples);
        }
        "verify-document" => {
            let document = args.next().context("Supply the original document file")?;
            let proof = args
                .next()
                .context("Supply the downloaded verification JSON")?;
            verify_document(&log, Path::new(&document), Path::new(&proof))?;
        }
        _ => anyhow::bail!("{usage}"),
    }
    Ok(false)
}

fn print(value: &Value) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

fn event_view(log: &Log, sequence: u64) -> Result<Value> {
    let (event, digest) = log.event(sequence)?.context("Event is unavailable")?;
    let parsed = Event::parse(&event)?;
    let checkpoint = log.checkpoint(sequence)?;
    Ok(json!({
        "sequence": sequence.to_string(), "digest": hex::encode(digest),
        "event_id": parsed.id, "actor": parsed.employee, "utc_millis": parsed.utc_millis,
        "operation": action_label(&parsed.action),
        "canonical": URL_SAFE_NO_PAD.encode(event),
        "checkpoint": checkpoint.map(|env| json!({"canonical":URL_SAFE_NO_PAD.encode(env.canonical),
            "signature":URL_SAFE_NO_PAD.encode(env.signature)})),
    }))
}

fn action_label(action: &Action) -> String {
    match action {
        Action::DailyTraffic {
            day,
            part,
            last,
            data,
        } => format!(
            "Daily traffic, UTC day {day}, part {part}, {} bytes{}",
            data.len(),
            if *last { " (last part)" } else { "" }
        ),
        Action::EditorialMode { epoch, enabled } => format!(
            "Full Editorial Provenance {} ({epoch})",
            if *enabled { "enabled" } else { "disabled" }
        ),
        Action::EditorialBatch {
            batch,
            part,
            last,
            data,
        } => {
            format!(
                "Editorial batch {batch}, part {part}, {} bytes{}",
                data.len(),
                if *last { " (last part)" } else { "" }
            )
        }
        other => format!("{other:?}"),
    }
}

fn editorial_batch(log: &Log, mut sequence: u64, output: &mut impl Write) -> Result<()> {
    let mut original = None;
    let mut expected = 0u64;
    loop {
        let (canonical, _) = log
            .event(sequence)?
            .context("Missing editorial batch record")?;
        let Action::EditorialBatch {
            batch,
            part,
            last,
            data,
        } = Event::parse(&canonical)?.action
        else {
            anyhow::bail!("Expected an editorial batch record");
        };
        ensure!(
            part == expected && *original.get_or_insert(batch) == batch,
            "Start at part 0 of one complete editorial batch"
        );
        output.write_all(&data)?;
        if last {
            return Ok(());
        }
        sequence = sequence.checked_add(1).context("Audit sequence overflow")?;
        expected = expected
            .checked_add(1)
            .context("Editorial batch part overflow")?;
    }
}

fn view(log: &Log) -> Result<()> {
    if !stdout().is_terminal()
        || !std::io::stdin().is_terminal()
        || std::env::var("TERM").as_deref() == Ok("dumb")
    {
        return print(&log.status()?);
    }
    let mut terminal = ratatui::try_init()?;
    let result = (|| -> Result<()> {
        let mut selected = log.head()?.map_or(0, |(sequence, _)| sequence);
        let mut offset = 0u16;
        loop {
            let status = log.status()?;
            let status_text = format!(
                "Municipality {}\nChain {}\nKey fingerprint {}\nHead {}   Signature covered {}\nRecords {}   Discrepancies {}   Payload warnings {}\nLast successful sync {}\nLatest digest {}",
                status["municipality"].as_str().unwrap_or(""),
                status["chain"].as_str().unwrap_or(""),
                status["pinned_fingerprint"].as_str().unwrap_or(""),
                status["head_sequence"].as_str().unwrap_or("empty"),
                status["signature_covered_sequence"]
                    .as_str()
                    .unwrap_or("empty"),
                status["records"].as_str().unwrap_or("0"),
                status["discrepancies"],
                status["site_payloads"]["warnings"],
                status["last_successful_sync"].as_str().unwrap_or("never"),
                status["head_digest"].as_str().unwrap_or("none"),
            );
            let current = log.event(selected)?.map(|(canonical, digest)| -> Result<String> {
                let event = Event::parse(&canonical)?;
                Ok(format!(
                    "Event {}\nID {}\nUTC milliseconds {}\nActor {}\nOperation {}\nSHA3-512 {}\nPrevious {}\nSigned checkpoint here: {}",
                    event.sequence, event.id, event.utc_millis,
                    event.employee.map_or_else(|| "System".into(), |id| id.to_string()),
                    action_label(&event.action), hex::encode(digest), hex::encode(event.previous),
                    if log.checkpoint(selected)?.is_some() { "yes" } else { "no" },
                ))
            }).transpose()?.unwrap_or_else(|| "Waiting for genesis".into());
            terminal.draw(|frame| {
                let [summary, details, controls] = ratatui::layout::Layout::vertical([
                    Constraint::Percentage(48), Constraint::Min(3), Constraint::Length(2)
                ]).areas(frame.area());
                frame.render_widget(Paragraph::new(status_text).wrap(Wrap { trim: false })
                    .block(Block::bordered().title("Municipal witness")), summary);
                frame.render_widget(Paragraph::new(current).wrap(Wrap { trim: false }).scroll((offset, 0))
                    .block(Block::bordered().title("Event history")), details);
                frame.render_widget(Paragraph::new("↑ ↓ event    Home genesis    End latest    PageUp/PageDown scroll    Q quit")
                    .wrap(Wrap { trim: true }), controls);
            })?;
            if event::poll(Duration::from_millis(500))?
                && let event::Event::Key(key) = event::read()?
                && key.kind == KeyEventKind::Press
            {
                match key.code {
                    KeyCode::Char('q') | KeyCode::Esc => return Ok(()),
                    KeyCode::Up => {
                        selected = selected.saturating_sub(1);
                        offset = 0;
                    }
                    KeyCode::Down => {
                        if let Some((head, _)) = log.head()? {
                            selected = selected.saturating_add(1).min(head);
                        }
                        offset = 0;
                    }
                    KeyCode::Home => {
                        selected = 0;
                        offset = 0;
                    }
                    KeyCode::End => {
                        selected = log.head()?.map_or(0, |(sequence, _)| sequence);
                        offset = 0;
                    }
                    KeyCode::PageUp => offset = offset.saturating_sub(1),
                    KeyCode::PageDown => offset = offset.saturating_add(1),
                    _ => {}
                }
            }
        }
    })();
    let restore = ratatui::try_restore();
    result?;
    restore?;
    Ok(())
}

fn verify_document(log: &Log, document: &Path, proof: &Path) -> Result<()> {
    let head = log
        .verify()?
        .context("The witness log does not contain signed history")?;
    let key = log
        .key
        .as_ref()
        .context("The witness does not have a pinned key")?;
    let proof: Value = serde_json::from_reader(File::open(proof)?)?;
    let artifact = |path| -> Result<Vec<u8>> {
        let text = proof
            .pointer(path)
            .and_then(Value::as_str)
            .context("Missing proof artifact")?;
        Ok(URL_SAFE_NO_PAD.decode(text)?)
    };
    let content = artifact("/manifest/canonical")?;
    let signature = artifact("/manifest/signature")?;
    let manifest = Manifest::parse(&content)?;
    ensure!(
        manifest.identity == log.pin,
        "Manifest does not identify the pinned municipal history"
    );
    openssl().verify(key, MANIFEST_CONTEXT, &content, &signature)?;
    let event = artifact("/event/canonical")?;
    ensure!(
        manifest.sequence <= head.0
            && log
                .event(manifest.sequence)?
                .is_some_and(|(bytes, _)| bytes == event),
        "The independently verified chain does not contain that publication"
    );
    manifest.verify_document(&mut File::open(document)?, &event)?;
    print(&json!({
        "verified":true, "document":manifest.document, "version":manifest.version, "chain":log.pin.chain,
        "document_sha3_512":hex::encode(manifest.bytes.digest), "event_sequence":manifest.sequence.to_string(),
        "signature_covered_through":head.0.to_string(),
        "limitations":"Authenticates the exact document bytes and publication commitment under the pinned identity."
    }))
}

fn uniform_through(max: u64) -> Result<u64> {
    let range = u128::from(max) + 1;
    let space = u128::from(u64::MAX) + 1;
    let through = space - space % range;
    loop {
        let mut random = [0; 8];
        getrandom::fill(&mut random).map_err(|err| anyhow::anyhow!("OS entropy failure: {err}"))?;
        let choice = u128::from(u64::from_ne_bytes(random));
        if choice < through {
            return Ok((choice % range) as u64);
        }
    }
}

fn samples(last: u64, count: u64) -> Result<BTreeSet<u64>> {
    let range = u128::from(last) + 1;
    ensure!(
        u128::from(count) <= range,
        "Sample size exceeds the common interval"
    );
    let mut selected = BTreeSet::new();
    if count != 0 {
        // Floyd's selection samples distinct positions without shuffling the history.
        for end in (range - u128::from(count)) as u64..=last {
            let candidate = uniform_through(end)?;
            if !selected.insert(candidate) {
                selected.insert(end);
            }
        }
    }
    Ok(selected)
}

fn compare(
    local: &Log,
    peer: &Log,
    local_path: &str,
    peer_path: &str,
    sample_count: Option<u64>,
) -> Result<bool> {
    ensure!(
        local.pin == peer.pin,
        "Independent pins identify different municipal histories"
    );
    let (lh, _) = local.verify()?.context("Local history is empty")?;
    let (ph, _) = peer.verify()?.context("Peer history is empty")?;
    let common = lh.min(ph);
    let local_head = local.event(common)?.context("Local history has a gap")?.1;
    let peer_head = peer.event(common)?.context("Peer history has a gap")?.1;
    let chain_conflict = local_head != peer_head;
    let (payloads_compared, payload_conflict) = if chain_conflict {
        (0, None)
    } else {
        payload::compare(local, peer, common)?
    };
    let conflict = chain_conflict || payload_conflict.is_some();
    let mut checked = Vec::new();
    if let Some(count) = sample_count {
        for sequence in samples(common, count)? {
            let a = local
                .event(sequence)?
                .context("Local historical record unavailable")?
                .1;
            let b = peer
                .event(sequence)?
                .context("Peer historical record unavailable")?
                .1;
            checked.push(json!({
                "sequence":sequence.to_string(), "local":hex::encode(a), "peer":hex::encode(b), "match":a == b
            }));
        }
    }
    print(&json!({
        "mode": if sample_count.is_some() { "authenticated sampling" } else { "complete chain comparison" },
        "time": chrono::Utc::now().to_rfc3339(), "municipality":local.pin.municipality, "chain":local.pin.chain,
        "key_fingerprint":hex::encode(local.pin.key), "trust":"independently supplied matching identity pins",
        "local_log":local_path,"peer_log":peer_path, "local_coverage":lh.to_string(),"peer_coverage":ph.to_string(),
        "highest_comparable_sequence":common.to_string(),
        "status":if conflict {"authenticated discrepancy"} else if ph < lh {"peer lagging"} else if lh < ph {"local lagging"} else {"matched"},
        "sample_count":sample_count.unwrap_or(0), "samples":checked,
        "site_payloads_compared":payloads_compared, "site_payload_discrepancy":payload_conflict,
        "proof_material":{"local": event_view(local, lh)?, "peer": event_view(peer, ph)?},
        "limitations":"Agreement authenticates observed chain history. It does not establish the completeness, legality or factual accuracy of published records."
    }))?;
    Ok(conflict)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn samples_distinct_positions_and_handles_full_u64_interval() -> Result<()> {
        assert_eq!(samples(12, 13)?, (0..=12).collect());
        assert_eq!(samples(u64::MAX, 128)?.len(), 128);
        assert!(samples(3, 5).is_err());
        Ok(())
    }
}
