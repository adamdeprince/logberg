use std::{
    collections::BTreeMap,
    fs::File,
    io::BufReader,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use axum::{
    Extension, Router,
    extract::Request,
    http::{StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
};
use hyper_util::{
    rt::{TokioIo, TokioTimer},
    service::TowerToHyperService,
};
use rustls::{
    NamedGroup, ServerConfig,
    crypto::CryptoProvider,
    pki_types::{CertificateDer, PrivateKeyDer},
    server::{Acceptor, ResolvesServerCertUsingSni},
    sign::CertifiedKey,
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpListener,
    sync::{OwnedSemaphorePermit, Semaphore},
};
use tokio_rustls::{LazyConfigAcceptor, server::TlsStream};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
// Polling also works with ACME clients that publish a new generation without sending signals.
const RELOAD_INTERVAL: Duration = Duration::from_secs(30);

pub fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

#[derive(Clone)]
pub struct HybridAcceptor {
    hybrid: Arc<ServerConfig>,
    compatibility: Arc<ServerConfig>,
}

impl HybridAcceptor {
    pub fn new(build: impl Fn(Arc<CryptoProvider>) -> Result<ServerConfig>) -> Result<Self> {
        let provider = provider();
        let mut hybrid = (*provider).clone();
        hybrid
            .kx_groups
            .retain(|group| group.name() == NamedGroup::X25519MLKEM768);
        ensure!(
            !hybrid.kx_groups.is_empty(),
            "The TLS provider is missing X25519MLKEM768"
        );
        Ok(Self {
            hybrid: Arc::new(build(Arc::new(hybrid))?),
            compatibility: Arc::new(build(provider)?),
        })
    }

    pub async fn accept<IO: AsyncRead + AsyncWrite + Unpin>(
        &self,
        io: IO,
    ) -> std::io::Result<TlsStream<IO>> {
        let handshake = LazyConfigAcceptor::new(Acceptor::default(), io).await?;
        // Rustls follows the client's group ordering when several groups are enabled.
        // Select a hybrid-only config when the client offers hybrid in its ClientHello.
        let config = if handshake
            .client_hello()
            .named_groups()
            .is_some_and(|groups| groups.contains(&NamedGroup::X25519MLKEM768))
        {
            &self.hybrid
        } else {
            &self.compatibility
        };
        handshake.into_stream(config.clone()).await
    }
}

pub fn certificates(path: impl AsRef<Path>) -> Result<Vec<CertificateDer<'static>>> {
    let path = path.as_ref();
    let file = File::open(path).with_context(|| format!("Reading {}", path.display()))?;
    let certs =
        rustls_pemfile::certs(&mut BufReader::new(file)).collect::<std::io::Result<Vec<_>>>()?;
    ensure!(!certs.is_empty(), "No certificates in {}", path.display());
    Ok(certs)
}

pub fn private_key(path: impl AsRef<Path>) -> Result<PrivateKeyDer<'static>> {
    let path = path.as_ref();
    let file = File::open(path).with_context(|| format!("Reading {}", path.display()))?;
    rustls_pemfile::private_key(&mut BufReader::new(file))?
        .with_context(|| format!("No private key in {}", path.display()))
}

#[derive(Clone)]
struct Host {
    name: String,
    port: u16,
}

impl Host {
    fn from_origin(origin: &str) -> Result<Self> {
        let url = url::Url::parse(origin)?;
        ensure!(
            url.scheme() == "https"
                && url.username().is_empty()
                && url.password().is_none()
                && url.path() == "/"
                && url.query().is_none()
                && url.fragment().is_none()
                && origin == url.origin().ascii_serialization(),
            "Use an HTTPS origin without credentials or a path: {origin}"
        );
        let Some(url::Host::Domain(name)) = url.host() else {
            anyhow::bail!("Configure a DNS hostname for native HTTPS: {origin}");
        };
        ensure!(
            !name.ends_with('.'),
            "Use a hostname without a trailing dot: {origin}"
        );
        Ok(Self {
            name: name.to_owned(),
            port: url.port().unwrap_or(443),
        })
    }

    fn matches(&self, authority: &str) -> bool {
        (self.port == 443 && authority.eq_ignore_ascii_case(&self.name))
            || authority.rsplit_once(':').is_some_and(|(name, port)| {
                name.eq_ignore_ascii_case(&self.name)
                    && port.bytes().all(|byte| byte.is_ascii_digit())
                    && port.parse::<u16>() == Ok(self.port)
            })
    }
}

async fn validate_authority(
    Extension(host): Extension<Host>,
    request: Request,
    next: Next,
) -> Response {
    let mut fields = request.headers().get_all(header::HOST).iter();
    let matching = fields
        .next()
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| host.matches(value));
    let uri_matches = request.uri().authority().is_none_or(|authority| {
        request.uri().scheme_str() == Some("https") && host.matches(authority.as_str())
    });
    if !matching || fields.next().is_some() || !uri_matches {
        return StatusCode::MISDIRECTED_REQUEST.into_response();
    }
    next.run(request).await
}

struct Credentials {
    directory: PathBuf,
    hosts: Vec<Host>,
    public_store: Option<crate::Store>,
}

type Generations = BTreeMap<String, (PathBuf, CertifiedKey)>;

impl Credentials {
    fn generations(&self, current: &Generations) -> Result<Generations> {
        let mut next = Generations::new();
        for host in &self.hosts {
            next.insert(host.name.clone(), self.read(&host.name, current)?);
        }
        if let Some(store) = &self.public_store {
            crate::store::for_each(&store.read()?, "virtual_host", |_, value| {
                let host: crate::virtual_hosts::VirtualHost =
                    crate::model::decode(value, "virtual_host")?;
                let name = crate::virtual_hosts::hostname(&host.hostname)?;
                ensure!(!next.contains_key(&name), "Duplicate HTTPS hostname {name}");
                // Publishing a name can precede DNS and certificate provisioning.
                // A missing or invalid certificate must not disable other sites.
                match self.read(&name, current) {
                    Ok(pair) => {
                        next.insert(name, pair);
                    }
                    Err(error) => {
                        tracing::warn!(%name, %error, "Virtual host certificate unavailable");
                        if let Some(pair) = current.get(&name) {
                            next.insert(name, pair.clone());
                        }
                    }
                }
                Ok(())
            })?;
        }
        Ok(next)
    }

    fn read(&self, name: &str, current: &Generations) -> Result<(PathBuf, CertifiedKey)> {
        let path = self.directory.join(name);
        let generation = path
            .canonicalize()
            .with_context(|| format!("Reading {}", path.display()))?;
        if let Some(pair) = current.get(name).filter(|(path, _)| *path == generation) {
            return Ok(pair.clone());
        }
        let chain = certificates(generation.join("fullchain.pem"))?;
        let key = private_key(generation.join("privkey.pem"))?;
        let cert = CertifiedKey::from_der(chain, key, &provider())
            .with_context(|| format!("Checking the TLS private key for {name}"))?;
        ResolvesServerCertUsingSni::new()
            .add(name, cert.clone())
            .with_context(|| format!("Checking the TLS certificate for {name}"))?;
        Ok((generation, cert))
    }

    fn load(&self, generations: &Generations) -> Result<HybridAcceptor> {
        let mut resolver = ResolvesServerCertUsingSni::new();
        for (name, (_, cert)) in generations {
            resolver.add(name, cert.clone())?;
        }
        let resolver = Arc::new(resolver);
        HybridAcceptor::new(|provider| {
            let mut config = ServerConfig::builder_with_provider(provider)
                .with_protocol_versions(&[&rustls::version::TLS13])?
                .with_no_client_auth()
                .with_cert_resolver(resolver.clone());
            config.alpn_protocols = vec![b"http/1.1".to_vec()];
            Ok(config)
        })
    }

    fn reload(&self, current: &mut Generations, acceptor: &mut HybridAcceptor) -> Result<bool> {
        let next = self.generations(current)?;
        if current
            .iter()
            .map(|(name, pair)| (name, &pair.0))
            .eq(next.iter().map(|(name, pair)| (name, &pair.0)))
        {
            return Ok(false);
        }
        *acceptor = self.load(&next)?;
        *current = next;
        Ok(true)
    }
}

struct VirtualHosts {
    public: Option<(Host, Router)>,
    admin: (Host, Router),
}

#[derive(Clone, Copy)]
enum Endpoint {
    Shared,
    Public,
    Admin,
}

impl VirtualHosts {
    fn new(public_host: Option<Host>, admin_host: Host, public: Router, admin: Router) -> Self {
        Self {
            public: public_host
                .map(|host| (host, public.layer(middleware::from_fn(validate_authority)))),
            admin: (
                admin_host,
                admin.layer(middleware::from_fn(validate_authority)),
            ),
        }
    }

    // Only names with a certificate selected by our SNI resolver reach this point.
    fn router(&self, name: &str, endpoint: Endpoint) -> Option<(&Router, Host)> {
        if self.admin.0.name == name {
            return (!matches!(endpoint, Endpoint::Public))
                .then(|| (&self.admin.1, self.admin.0.clone()));
        }
        let (host, router) = self.public.as_ref()?;
        (!matches!(endpoint, Endpoint::Admin)).then(|| {
            (
                router,
                Host {
                    name: name.to_owned(),
                    port: host.port,
                },
            )
        })
    }

    async fn serve(
        &self,
        tls: TlsStream<impl AsyncRead + AsyncWrite + Unpin + Send + 'static>,
        endpoint: Endpoint,
    ) {
        let session = tls.get_ref().1;
        let Some((router, host)) = session
            .server_name()
            .and_then(|name| self.router(name, endpoint))
        else {
            return;
        };
        tracing::trace!(server_name = session.server_name(), group = ?session.negotiated_key_exchange_group().map(|group| group.name()),
            "HTTPS handshake complete");
        let service = tower::ServiceBuilder::new()
            .layer(Extension(host))
            .service(router.clone());
        let _ = hyper::server::conn::http1::Builder::new()
            .timer(TokioTimer::new())
            .serve_connection(TokioIo::new(tls), TowerToHyperService::new(service))
            .with_upgrades()
            .await;
    }
}

pub struct Addresses<'a> {
    pub public: Option<&'a str>,
    pub admin: Option<&'a str>,
}

pub async fn serve(
    addresses: Addresses<'_>,
    directory: PathBuf,
    origins: [&str; 2],
    store: crate::Store,
    public: Router,
    admin: Router,
) -> Result<()> {
    let public_host = addresses
        .public
        .map(|_| Host::from_origin(origins[0]))
        .transpose()?;
    let admin_host = Host::from_origin(origins[1])?;
    ensure!(
        public_host
            .as_ref()
            .is_none_or(|host| host.name != admin_host.name),
        "Native HTTPS needs distinct public and admin DNS hostnames"
    );
    let hosts = public_host
        .iter()
        .cloned()
        .chain(std::iter::once(admin_host.clone()))
        .collect();
    let vhosts = Arc::new(VirtualHosts::new(public_host, admin_host, public, admin));
    let credentials = Credentials {
        directory,
        hosts,
        public_store: addresses.public.map(|_| store),
    };
    let mut current = credentials.generations(&Generations::new())?;
    let mut acceptor = credentials.load(&current)?;
    let pending = crate::env_value("MUNI_HTTPS_PENDING_HANDSHAKES", "128")
        .parse::<usize>()
        .context("Invalid MUNI_HTTPS_PENDING_HANDSHAKES")?;
    ensure!(
        (1..=Semaphore::MAX_PERMITS).contains(&pending),
        "Invalid MUNI_HTTPS_PENDING_HANDSHAKES"
    );
    let budget = Arc::new(Semaphore::new(pending));
    let (first, second) = match (addresses.public, addresses.admin) {
        (Some(public), Some(admin)) if public != admin => (
            bind(public, Endpoint::Public).await?,
            Some(bind(admin, Endpoint::Admin).await?),
        ),
        (Some(shared), _) => (bind(shared, Endpoint::Shared).await?, None),
        (None, Some(admin)) => (bind(admin, Endpoint::Admin).await?, None),
        (None, None) => anyhow::bail!("Configure a native HTTPS listener"),
    };
    let mut reload = tokio::time::interval_at(
        tokio::time::Instant::now() + RELOAD_INTERVAL,
        RELOAD_INTERVAL,
    );
    reload.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = reload.tick() => {
                match credentials.reload(&mut current, &mut acceptor) {
                    Ok(true) => tracing::info!("Reloaded native HTTPS certificates"),
                    Ok(false) => {}
                    Err(error) => tracing::warn!(%error, "Retaining the active HTTPS certificates after a reload error"),
                }
            }
            accepted = accept(&first, second.as_ref(), &budget) => match accepted {
                Ok((socket, permit, endpoint)) => {
                    let (vhosts, acceptor) = (vhosts.clone(), acceptor.clone());
                    tokio::spawn(async move {
                        let tls = tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(socket)).await;
                        drop(permit);
                        if let Ok(Ok(tls)) = tls {
                            vhosts.serve(tls, endpoint).await;
                        }
                    });
                }
                Err(error) => {
                    tracing::warn!(%error, "HTTPS listener could not accept a connection");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        }
    }
}

async fn bind(address: &str, endpoint: Endpoint) -> Result<(TcpListener, Endpoint)> {
    let listener = TcpListener::bind(address)
        .await
        .with_context(|| format!("Binding HTTPS listener at {address}"))?;
    let site = match endpoint {
        Endpoint::Shared => "public and staff",
        Endpoint::Public => "public",
        Endpoint::Admin => "staff",
    };
    tracing::info!(site, address = ?listener.local_addr()?, "Native TLS 1.3 listening");
    Ok((listener, endpoint))
}

async fn accept(
    first: &(TcpListener, Endpoint),
    second: Option<&(TcpListener, Endpoint)>,
    budget: &Arc<Semaphore>,
) -> Result<(tokio::net::TcpStream, OwnedSemaphorePermit, Endpoint)> {
    let permit = budget.clone().acquire_owned().await?;
    let read = async |(listener, endpoint): &(TcpListener, Endpoint)| {
        let (socket, _) = listener.accept().await?;
        Ok::<_, std::io::Error>((socket, *endpoint))
    };
    let (socket, endpoint) = if let Some(second) = second {
        tokio::select! { result = read(first) => result?, result = read(second) => result? }
    } else {
        read(first).await?
    };
    Ok((socket, permit, endpoint))
}
