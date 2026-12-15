use std::{path::Path, time::Duration};

use anyhow::{Context, Result};
use muni_audit_protocol::Identity;
use muni_witness::{Log, payload, sync};
use uuid::Uuid;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let usage = "Usage: witnessd URL LOG.sqlite3 MUNICIPALITY_UUID CHAIN_UUID KEY_FINGERPRINT [--with-payload] [--once]";
    let url = args.next().context(usage)?;
    let path = args.next().context(usage)?;
    let municipality = Uuid::parse_str(&args.next().context(usage)?)?;
    let chain = Uuid::parse_str(&args.next().context(usage)?)?;
    let key = hex::decode(args.next().context(usage)?)?
        .try_into()
        .ok()
        .context("Expected SHA3-512 key fingerprint")?;
    let mut once = false;
    let mut with_payload = false;
    for arg in args {
        match arg.as_str() {
            "--once" if !once => once = true,
            "--with-payload" if !with_payload => with_payload = true,
            _ => anyhow::bail!("{usage}"),
        }
    }
    let payload_client = with_payload
        .then(|| payload::Client::new(&url))
        .transpose()?;
    let payload_dir = payload::directory(Path::new(&path));
    let mut log = Log::open_write(
        Path::new(&path),
        Identity {
            municipality,
            chain,
            key,
        },
    )?;
    log.verify()?;
    let mut delay = 1_u64;
    loop {
        let mut error_event = "witness_disconnected";
        let synced = async {
            sync(&mut log, &url, once || with_payload).await?;
            if let Some(client) = &payload_client {
                error_event = "witness_payload_sync_delayed";
                client
                    .sync_with_warnings(&log, &payload_dir, |warning| eprintln!("{warning}"))
                    .await?;
            }
            anyhow::Ok(())
        }
        .await;
        match synced {
            Ok(()) => {
                println!("{}", log.status()?);
                if once {
                    return Ok(());
                }
                delay = 1;
            }
            Err(error) => {
                eprintln!(
                    "{}",
                    serde_json::json!({
                        "event":error_event, "chain":chain, "error":format!("{error:#}")
                    })
                );
                if once {
                    return Err(error);
                }
            }
        }
        // Add independent OS entropy to reconnect times to avoid synchronized retries.
        let mut random = [0; 8];
        getrandom::fill(&mut random).map_err(|err| anyhow::anyhow!("OS entropy failure: {err}"))?;
        let jitter = Duration::from_nanos(u64::from_ne_bytes(random) % 1_000_000_000);
        tokio::time::sleep(Duration::from_secs(delay) + jitter).await;
        delay = (delay * 2).min(60);
    }
}
