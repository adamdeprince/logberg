use std::{
    collections::BTreeSet,
    env,
    future::Future,
    io::{Seek, SeekFrom},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use axum::{
    Extension, Json, Router,
    body::Body,
    extract::{DefaultBodyLimit, Path, State},
    http::{HeaderMap, StatusCode},
    routing::{get, post, put},
};
use hyper_util::{rt::TokioIo, service::TowerToHyperService};
use rustls::{ClientConfig, RootCertStore, ServerConfig, server::WebPkiClientVerifier};
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;

use crate::{
    Error, Web, block, file_from_body,
    https::{self, HybridAcceptor, certificates as certificate, private_key as key},
    model, required_header,
    store::{self, Event, Position, Store},
};

#[derive(Clone)]
struct Replication {
    store: Store,
    cluster: Arc<str>,
    client: reqwest::Client,
}

#[derive(Clone, Copy)]
struct AuthenticatedPeer;

fn authenticated(state: &Replication, headers: &HeaderMap) -> Result<i64> {
    ensure!(
        required_header(headers, "x-muni-cluster")? == &*state.cluster,
        "Wrong cluster"
    );
    let term: i64 = required_header(headers, "x-muni-term")?.parse()?;
    ensure!(term > 0, "Invalid primary term");
    Ok(term)
}

async fn position(
    State(state): State<Replication>,
    _: Extension<AuthenticatedPeer>,
    headers: HeaderMap,
) -> Web<Json<Position>> {
    authenticated(&state, &headers).map_err(Error::forbidden)?;
    Ok(Json(state.store.position()?))
}

async fn event(
    State(state): State<Replication>,
    _: Extension<AuthenticatedPeer>,
    headers: HeaderMap,
    Json(event): Json<Event>,
) -> Web<Json<i64>> {
    let term = authenticated(&state, &headers).map_err(Error::forbidden)?;
    let seq = block(move || state.store.receive(&event, term))
        .await
        .map_err(Error::invalid)?;
    Ok(Json(seq))
}

async fn snapshot(
    State(state): State<Replication>,
    _: Extension<AuthenticatedPeer>,
    headers: HeaderMap,
    body: Body,
) -> Web<Json<Position>> {
    let term = authenticated(&state, &headers).map_err(Error::forbidden)?;
    let file = file_from_body(body).await?;
    let position = block(move || state.store.seed(file.path(), term))
        .await
        .map_err(Error::invalid)?;
    Ok(Json(position))
}

async fn has_asset(
    State(state): State<Replication>,
    _: Extension<AuthenticatedPeer>,
    Path(digest): Path<String>,
    headers: HeaderMap,
) -> Web<StatusCode> {
    authenticated(&state, &headers).map_err(Error::forbidden)?;
    if !model::asset_digest(&digest) || state.store.asset_mime(&digest)?.is_none() {
        return Ok(StatusCode::NOT_FOUND);
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn asset(
    State(state): State<Replication>,
    _: Extension<AuthenticatedPeer>,
    Path(digest): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> Web<StatusCode> {
    let term = authenticated(&state, &headers).map_err(Error::forbidden)?;
    let position = state.store.position()?;
    if term < position.term || position.role != "spare" {
        return Err(Error::forbidden("Stale primary or invalid receiver"));
    }
    if !model::asset_digest(&digest) {
        return Err(Error::invalid("Invalid digest"));
    }
    let file = file_from_body(body).await?;
    block(move || {
        let mut reader = file.reopen()?;
        let mime = store::sniff(&mut reader)?;
        state
            .store
            .add_asset("replication", &mut reader, Some(&digest), mime)
    })
    .await
    .map_err(Error::invalid)?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn start(store: Store) -> Result<Option<impl Future<Output = ()>>> {
    let Ok(address) = env::var("MUNI_REPLICATION_BIND") else {
        return Ok(None);
    };
    let ca = certificate(&env::var("MUNI_REPLICATION_CA").context("Set MUNI_REPLICATION_CA")?)?;
    let cert =
        certificate(&env::var("MUNI_REPLICATION_CERT").context("Set MUNI_REPLICATION_CERT")?)?;
    let key_path = env::var("MUNI_REPLICATION_KEY").context("Set MUNI_REPLICATION_KEY")?;
    let allowed: Arc<BTreeSet<String>> = Arc::new(
        env::var("MUNI_REPLICATION_PEERS")
            .context("Set MUNI_REPLICATION_PEERS to the permitted client certificate fingerprints")?
            .split(',')
            .map(|value| value.trim().to_ascii_lowercase())
            .collect(),
    );
    ensure!(
        !allowed.is_empty() && allowed.iter().all(|value| model::digest(value)),
        "Invalid replication certificate fingerprints"
    );
    let cluster: Arc<str> = env::var("MUNI_CLUSTER").context("Set MUNI_CLUSTER")?.into();
    ensure!(!cluster.is_empty(), "Set MUNI_CLUSTER");
    let mut roots = RootCertStore::empty();
    for certificate in ca {
        roots.add(certificate)?;
    }
    let verifier =
        WebPkiClientVerifier::builder_with_provider(Arc::new(roots.clone()), https::provider())
            .build()?;
    let private_key = key(&key_path)?;
    let acceptor = HybridAcceptor::new(|provider| {
        Ok(ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_client_cert_verifier(verifier.clone())
            .with_single_cert(cert.clone(), private_key.clone_key())?)
    })?;
    let client_config = ClientConfig::builder_with_provider(https::provider())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_root_certificates(roots)
        .with_client_auth_cert(cert, key(&key_path)?)?;
    let client = reqwest::Client::builder()
        .use_preconfigured_tls(client_config)
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .build()?;
    let state = Replication {
        store,
        cluster,
        client,
    };
    let routes = Router::new()
        .route("/replication/position", get(position))
        .route("/replication/snapshot", put(snapshot))
        .route("/replication/events", post(event))
        .route("/replication/assets/{digest}", get(has_asset).put(asset))
        .layer(Extension(AuthenticatedPeer))
        .layer(DefaultBodyLimit::disable())
        .with_state(state.clone());
    let listener = TcpListener::bind(address).await?;
    tracing::info!(address = ?listener.local_addr()?, "Mutual TLS replication listening");
    Ok(Some(async move {
        tokio::spawn(async move {
            loop {
                if let Err(error) = sync(&state).await {
                    tracing::warn!(%error, "Replication will retry");
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        });
        loop {
            let (socket, _) = match listener.accept().await {
                Ok(value) => value,
                Err(error) => {
                    tracing::warn!(%error, "Could not accept replication connection");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                }
            };
            let (acceptor, allowed, routes) = (acceptor.clone(), allowed.clone(), routes.clone());
            tokio::spawn(serve_authenticated(socket, acceptor, allowed, routes));
        }
    }))
}

async fn serve_authenticated(
    socket: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    acceptor: HybridAcceptor,
    allowed: Arc<BTreeSet<String>>,
    routes: Router,
) {
    let Ok(Ok(tls)) = tokio::time::timeout(Duration::from_secs(15), acceptor.accept(socket)).await
    else {
        return;
    };
    let fingerprint = tls
        .get_ref()
        .1
        .peer_certificates()
        .and_then(|certs| certs.first())
        .map(|cert| hex::encode(Sha256::digest(cert.as_ref())));
    if !fingerprint.is_some_and(|value| allowed.contains(&value)) {
        return;
    }
    let _ = hyper::server::conn::http1::Builder::new()
        .serve_connection(TokioIo::new(tls), TowerToHyperService::new(routes))
        .await;
}

impl Replication {
    fn request(
        &self,
        method: reqwest::Method,
        peer: &str,
        path: &str,
        term: i64,
    ) -> reqwest::RequestBuilder {
        self.client
            .request(method, format!("{peer}/replication/{path}"))
            .header("X-Muni-Cluster", &*self.cluster)
            .header("X-Muni-Term", term)
    }
}

async fn sync(state: &Replication) -> Result<()> {
    let local = state.store.position()?;
    let Some(peer) = local.peer.as_deref().filter(|_| local.role == "primary") else {
        return Ok(());
    };
    let term = local.term;
    let mut remote: Position = state
        .request(reqwest::Method::GET, peer, "position", term)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    ensure!(
        remote.role == "spare" && remote.term <= term && remote.checkpoint <= local.checkpoint,
        "Peer is not a compatible spare"
    );
    ensure!(
        remote.schema >= local.schema,
        "Upgrade the spare before replicating newer site data"
    );
    let peer_can_read =
        |protocol| remote.protocol == protocol || remote.readable_protocols.contains(&protocol);
    ensure!(
        peer_can_read(store::PROTOCOL),
        "Peer replication protocol is unsupported"
    );
    if remote.checkpoint == 0 && local.checkpoint > 0 {
        let database = state.store.clone();
        let file = block(move || {
            let file = tempfile::NamedTempFile::new()?;
            database.make_snapshot(file.path())?;
            Ok(file)
        })
        .await?;
        let snapshot = tokio::fs::File::from_std(file.reopen()?);
        remote = state
            .request(reqwest::Method::PUT, peer, "snapshot", term)
            .body(reqwest::Body::wrap_stream(
                tokio_util::io::ReaderStream::new(snapshot),
            ))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
    }
    while remote.checkpoint < local.checkpoint {
        let current = state.store.position()?;
        if current.term != term
            || current.peer.as_deref() != Some(peer)
            || current.role != "primary"
        {
            break;
        }
        let next = state
            .store
            .next(remote.checkpoint)?
            .context("Primary delta history is missing")?;
        ensure!(
            remote.checkpoint.checked_add(1) == Some(next.seq),
            "Spare is missing its snapshot baseline"
        );
        ensure!(
            remote.protocol == next.protocol || remote.readable_protocols.contains(&next.protocol),
            "Spare cannot consume a retained replication delta"
        );
        for change in &next.changes {
            if let store::Operation::Asset { digest } = change {
                if next.expired_uploads.contains(digest) {
                    continue;
                }
                let location = format!("assets/{digest}");
                let response = state
                    .request(reqwest::Method::HEAD, peer, &location, term)
                    .send()
                    .await?;
                if response.status() == StatusCode::NOT_FOUND {
                    let database = state.store.clone();
                    let digest = digest.clone();
                    let file = block(move || {
                        let mut file = tempfile::tempfile()?;
                        database.copy_asset(&digest, &file)?;
                        file.seek(SeekFrom::Start(0))?;
                        Ok(file)
                    })
                    .await?;
                    state
                        .request(reqwest::Method::PUT, peer, &location, term)
                        .body(reqwest::Body::wrap_stream(
                            tokio_util::io::ReaderStream::new(tokio::fs::File::from_std(file)),
                        ))
                        .send()
                        .await?
                        .error_for_status()?;
                } else {
                    response.error_for_status()?;
                }
            }
        }
        let ack: i64 = state
            .request(reqwest::Method::POST, peer, "events", term)
            .json(&next)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        ensure!(ack == next.seq, "Unexpected replication acknowledgment");
        remote.checkpoint = ack;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{path::Path, process::Command};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_rustls::TlsConnector;

    use super::*;

    fn openssl(path: &Path, args: &[&str]) -> Result<()> {
        let output = Command::new("openssl")
            .current_dir(path)
            .args(args)
            .output()?;
        ensure!(
            output.status.success(),
            "openssl: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }

    #[tokio::test]
    async fn tls_requires_an_allowed_peer_certificate() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path();
        openssl(
            path,
            &[
                "req",
                "-x509",
                "-newkey",
                "rsa:2048",
                "-nodes",
                "-days",
                "1",
                "-subj",
                "/CN=Muni ephemeral test CA",
                "-keyout",
                "ca.key",
                "-out",
                "ca.pem",
            ],
        )?;
        for node in ["server", "replica"] {
            openssl(
                path,
                &[
                    "req",
                    "-new",
                    "-newkey",
                    "rsa:2048",
                    "-nodes",
                    "-subj",
                    &format!("/CN={node}"),
                    "-keyout",
                    &format!("{node}.key"),
                    "-out",
                    &format!("{node}.csr"),
                ],
            )?;
            std::fs::write(
                path.join("extensions"),
                format!("subjectAltName=DNS:{node}\nextendedKeyUsage=serverAuth,clientAuth\n"),
            )?;
            openssl(
                path,
                &[
                    "x509",
                    "-req",
                    "-days",
                    "1",
                    "-in",
                    &format!("{node}.csr"),
                    "-CA",
                    "ca.pem",
                    "-CAkey",
                    "ca.key",
                    "-CAcreateserial",
                    "-extfile",
                    "extensions",
                    "-out",
                    &format!("{node}.pem"),
                ],
            )?;
        }
        let read_certs = |name: &str| certificate(path.join(name).to_str().unwrap());
        let read_key = |name: &str| key(path.join(name).to_str().unwrap());
        let mut roots = RootCertStore::empty();
        roots.add(read_certs("ca.pem")?.remove(0))?;
        let verifier =
            WebPkiClientVerifier::builder_with_provider(Arc::new(roots.clone()), https::provider())
                .build()?;
        let server_chain = read_certs("server.pem")?;
        let server_key = read_key("server.key")?;
        let acceptor = HybridAcceptor::new(|provider| {
            Ok(ServerConfig::builder_with_provider(provider)
                .with_protocol_versions(&[&rustls::version::TLS13])?
                .with_client_cert_verifier(verifier.clone())
                .with_single_cert(server_chain.clone(), server_key.clone_key())?)
        })?;
        let trusted = read_certs("replica.pem")?;
        let fingerprint = hex::encode(Sha256::digest(trusted[0].as_ref()));
        let permitted = Arc::new(BTreeSet::from([fingerprint]));
        let routes = Router::new().route("/replication/test", get(|| async { "accepted" }));
        let trials = [
            (Some(("replica.pem", "replica.key")), true),
            (Some(("server.pem", "server.key")), false),
            (None, false),
        ];
        for (identity, accepted) in trials {
            let client = ClientConfig::builder_with_provider(https::provider())
                .with_protocol_versions(&[&rustls::version::TLS13])?
                .with_root_certificates(roots.clone());
            let client = match identity {
                Some((cert, key)) => {
                    client.with_client_auth_cert(read_certs(cert)?, read_key(key)?)?
                }
                None => client.with_no_client_auth(),
            };
            // The bounded transport provides flow control. HTTP data can span any number of writes.
            let (socket, user) = tokio::io::duplex(8192);
            let server = tokio::spawn(serve_authenticated(
                socket,
                acceptor.clone(),
                permitted.clone(),
                routes.clone(),
            ));
            let response = tokio::time::timeout(Duration::from_secs(5), async move {
                let mut tls = TlsConnector::from(Arc::new(client))
                    .connect(rustls::pki_types::ServerName::try_from("server")?, user)
                    .await?;
                tls.write_all(
                    b"GET /replication/test HTTP/1.1\r\nHost: server\r\nConnection: close\r\n\r\n",
                )
                .await?;
                let mut response = String::new();
                tls.read_to_string(&mut response).await?;
                Ok::<_, anyhow::Error>(response)
            })
            .await?;
            if accepted {
                assert!(response?.contains("accepted"));
            } else {
                assert!(!response.is_ok_and(|value| value.contains("accepted")));
            }
            server.await?;
        }
        Ok(())
    }
}
