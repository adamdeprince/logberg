// Exercise the real signal handler and Tokio runtime teardown in a child process.
#![cfg(unix)]

use anyhow::{Context, Result, ensure};
use rusqlite::Connection;
use std::{env, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::Command,
    time::{sleep, timeout},
};

async fn initialize(path: &std::path::Path) -> Result<()> {
    let mut init = Command::new(env!("CARGO_BIN_EXE_sovereignty"));
    for (key, _) in env::vars_os() {
        if key.to_string_lossy().starts_with("MUNI_") {
            init.env_remove(key);
        }
    }
    ensure!(
        init.arg("--db")
            .arg(path)
            .arg("init-sovereignty")
            .status()
            .await?
            .success()
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires loopback listeners and the BGE model installed by make search-model"]
async fn ctrl_c_stops_in_flight_indexing() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("site.sqlite3");
    initialize(&path).await?;
    {
        // Give the worker a single document that takes many passes through BGE.
        let db = Connection::open(&path)?;
        db.execute_batch(
            "DELETE FROM search_dirty; DELETE FROM search_entries; DELETE FROM search_vectors;",
        )?;
        db.execute(
            "INSERT INTO search_entries VALUES ('page', 'test', 'en', 'Town', ?1, 'pending')",
            ["Public meeting minutes. ".repeat(10_000)],
        )?;
    }
    let mut server = Command::new(env!("CARGO_BIN_EXE_sovereignty"));
    for (key, _) in env::vars_os() {
        if key.to_string_lossy().starts_with("MUNI_") && key != "MUNI_SEARCH_MODEL" {
            server.env_remove(key);
        }
    }
    let mut child = server
        .arg("--db")
        .arg(&path)
        .arg("serve")
        .env(
            "MUNI_SEARCH_MODEL",
            env::var_os("MUNI_SEARCH_MODEL")
                .unwrap_or_else(|| "data/models/bge-small-en-v1.5".into()),
        )
        .env("MUNI_PUBLIC_BIND", "127.0.0.1:0")
        .env("MUNI_ADMIN_BIND", "127.0.0.1:0")
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut log = BufReader::new(child.stdout.take().unwrap()).lines();
    timeout(Duration::from_secs(60), async {
        let (mut listening, mut ready) = (false, false);
        while !listening || !ready {
            let line = log
                .next_line()
                .await?
                .context("Server exited before indexing")?;
            listening |= line.contains("Admin HTTP listening");
            ready |= line.contains("Semantic search ready");
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    // Allow the blocking worker to enter the first forward pass.
    sleep(Duration::from_millis(250)).await;
    let signal = Command::new("kill")
        .arg("-INT")
        .arg(child.id().unwrap().to_string())
        .status()
        .await?;
    ensure!(signal.success(), "Failed to interrupt test server");
    let status = timeout(Duration::from_secs(5), child.wait())
        .await
        .context("Ctrl-C left the server running")??;
    ensure!(status.success(), "Unclean shutdown: {status}");
    let db = Connection::open(path)?;
    assert_eq!(
        db.query_row("PRAGMA quick_check", [], |r| r.get::<_, String>(0))?,
        "ok"
    );
    assert_eq!(
        db.query_row("SELECT count(*) FROM search_vectors", [], |r| r
            .get::<_, i64>(0))?,
        0
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires loopback listeners and mkfifo"]
async fn stalled_search_load_allows_serving_signals_and_traffic_recovery() -> Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("traffic-site.sqlite3");
    // No writer will open the pipe. The model loader cannot finish, even
    // on fast filesystems. The web server and shutdown must still work.
    ensure!(
        Command::new("mkfifo")
            .arg(dir.path().join("vocab.txt"))
            .status()
            .await?
            .success()
    );
    initialize(&path).await?;
    for (index, signal) in ["-INT", "-TERM"].iter().enumerate() {
        let mut server = Command::new(env!("CARGO_BIN_EXE_sovereignty"));
        for (key, _) in env::vars_os() {
            if key.to_string_lossy().starts_with("MUNI_") && key != "MUNI_SEARCH_MODEL" {
                server.env_remove(key);
            }
        }
        let mut child = server
            .arg("--db")
            .arg(&path)
            .arg("serve")
            .env("MUNI_PUBLIC_BIND", "127.0.0.1:0")
            .env("MUNI_ADMIN_BIND", "127.0.0.1:0")
            .env("MUNI_SEARCH_MODEL", dir.path())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let mut log = BufReader::new(child.stdout.take().unwrap()).lines();
        let address = timeout(Duration::from_secs(10), async {
            let mut address = None;
            let mut loading = false;
            let mut admin = false;
            loop {
                let line = log
                    .next_line()
                    .await?
                    .context("Server exited before binding")?;
                if line.contains("Public HTTP listening") {
                    let (_, port) = line
                        .split_once("127.0.0.1:")
                        .context("Missing public address")?;
                    let port: String = port.chars().take_while(char::is_ascii_digit).collect();
                    address = Some(format!("127.0.0.1:{port}"));
                }
                loading |= line.contains("Loading semantic search model");
                admin |= line.contains("Admin HTTP listening");
                if admin
                    && loading
                    && let Some(addr) = address.take()
                {
                    return Ok::<_, anyhow::Error>(addr);
                }
            }
        })
        .await
        .context("Stalled model load blocked HTTP startup")??;
        let mut socket = tokio::net::TcpStream::connect(&address).await?;
        socket
            .write_all(
                format!(
                    "GET /traffic.html HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n"
                )
                .as_bytes(),
            )
            .await?;
        let mut response = Vec::new();
        timeout(Duration::from_secs(10), socket.read_to_end(&mut response)).await??;
        ensure!(response.starts_with(b"HTTP/1.1 200"), "Traffic page failed");
        let html = std::str::from_utf8(&response)?;
        ensure!(
            html.contains(&format!(r#"data-counter="pages">{index}</dd>"#)),
            "Running totals did not resume"
        );
        ensure!(html.contains("Example week · Fictional counts"));
        let status = Command::new("kill")
            .arg(signal)
            .arg(child.id().unwrap().to_string())
            .status()
            .await?;
        ensure!(status.success(), "Failed to signal server");
        let exit = timeout(Duration::from_secs(10), child.wait()).await??;
        ensure!(exit.success(), "Server failed during shutdown");
        let report = Command::new(env!("CARGO_BIN_EXE_sovereignty"))
            .arg("--db")
            .arg(&path)
            .arg("traffic-report")
            .output()
            .await?;
        ensure!(report.status.success(), "Traffic report failed");
        let csv = String::from_utf8(report.stdout)?;
        let sum = csv
            .lines()
            .skip(1)
            .map(|line| line.rsplit(',').next().unwrap().parse::<usize>())
            .sum::<Result<usize, _>>()?;
        assert_eq!(sum, index + 1, "{csv}");
    }
    Ok(())
}
