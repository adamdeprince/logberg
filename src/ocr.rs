use std::{
    collections::HashMap,
    env,
    fs::File,
    io::{BufRead, BufReader, Read, Write},
    path::{Path as FsPath, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::{Arc, Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use axum::{
    Json, Router,
    body::Body,
    extract::{Path, Request, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use futures_util::{SinkExt, StreamExt};
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;
use tokio::sync::watch;
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{
        Message,
        handshake::server::create_response_with_body,
        protocol::{Role, WebSocketConfig},
    },
};

use crate::{
    App, Error, Web,
    access::{self, Access, Permission},
    block, file_body, model, store,
};

#[derive(Clone, Copy, Default, Serialize)]
pub struct Status {
    remaining_pages: usize,
    average_seconds: Option<f64>,
}

#[derive(Clone)]
pub struct Queue {
    shared: Arc<Shared>,
    sender: Arc<Mutex<Option<mpsc::Sender<Job>>>>,
}

struct Shared {
    state: Mutex<QueueState>,
    updates: watch::Sender<Status>,
}

#[derive(Default)]
struct QueueState {
    status: Status,
    jobs: HashMap<String, Progress>,
}

struct Progress {
    user: String,
    remaining: usize,
    total: usize,
    result: Option<Result<NamedTempFile>>,
}

struct Job {
    id: String,
    file: NamedTempFile,
    pdf: bool,
    pages: usize,
    python: PathBuf,
}

impl Queue {
    pub fn new() -> Self {
        let (updates, _) = watch::channel(Status::default());
        Self {
            shared: Arc::new(Shared {
                state: Mutex::default(),
                updates,
            }),
            sender: Arc::new(Mutex::new(None)),
        }
    }

    fn submit(
        &self,
        user: String,
        file: NamedTempFile,
        pdf: bool,
        pages: usize,
        python: PathBuf,
    ) -> Result<Enqueued> {
        let mut sender = self
            .sender
            .lock()
            .map_err(|_| anyhow::anyhow!("OCR sender lock failed"))?;
        if sender.is_none() {
            let (tx, rx) = mpsc::channel();
            let shared = self.shared.clone();
            thread::Builder::new()
                .name("document-ocr".into())
                .spawn(move || worker(&shared, rx))?;
            *sender = Some(tx);
        }
        let mut state = self
            .shared
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("OCR queue lock failed"))?;
        let id = model::id();
        let ahead = state.status.remaining_pages;
        let remaining = ahead
            .checked_add(pages)
            .context("OCR page count overflow")?;
        state.jobs.insert(
            id.clone(),
            Progress {
                user,
                remaining: pages,
                total: pages,
                result: None,
            },
        );
        if sender
            .as_ref()
            .unwrap()
            .send(Job {
                id: id.clone(),
                file,
                pdf,
                pages,
                python,
            })
            .is_err()
        {
            state.jobs.remove(&id);
            *sender = None;
            anyhow::bail!("OCR worker is unavailable");
        }
        state.status.remaining_pages = remaining;
        self.shared.updates.send_replace(state.status);
        Ok(Enqueued {
            id,
            pages_ahead: ahead,
            estimated_wait_seconds: state.status.average_seconds.map(|rate| rate * ahead as f64),
        })
    }
}

struct Paddle {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    python: PathBuf,
}

impl Paddle {
    fn start(python: &FsPath) -> Result<Self> {
        let mut child = Command::new(python)
            .args(["-u", "-c", include_str!("../scripts/paddle-ocr-worker.py")])
            .env("OMP_NUM_THREADS", "1")
            .env("OPENBLAS_NUM_THREADS", "1")
            .env("MKL_NUM_THREADS", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .context("Start the PaddleOCR-VL-1.8 environment")?;
        let input = child.stdin.take().context("Open OCR worker input")?;
        let output = BufReader::new(child.stdout.take().context("Open OCR worker output")?);
        Ok(Self {
            child,
            input,
            output,
            python: python.into(),
        })
    }

    fn page(&mut self, path: &FsPath) -> Result<String> {
        serde_json::to_writer(&mut self.input, &serde_json::json!({"path":path}))?;
        self.input.write_all(b"\n")?;
        self.input.flush()?;
        let mut line = String::new();
        ensure!(
            self.output.read_line(&mut line)? != 0,
            "PaddleOCR-VL-1.8 exited during processing"
        );
        #[derive(Deserialize)]
        struct Reply {
            text: Option<String>,
            error: Option<String>,
        }
        let reply: Reply = serde_json::from_str(&line).context("Read the OCR worker response")?;
        reply.text.with_context(|| {
            reply
                .error
                .unwrap_or_else(|| "OCR returned no result".into())
        })
    }
}

impl Drop for Paddle {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn worker(shared: &Shared, receiver: mpsc::Receiver<Job>) {
    let mut paddle = None;
    while let Ok(job) = receiver.recv() {
        let result = process(shared, &job, &mut paddle);
        if result.is_err() {
            paddle.take();
        }
        let Ok(mut state) = shared.state.lock() else {
            break;
        };
        if let Some(progress) = state.jobs.get_mut(&job.id) {
            let remaining = progress.remaining;
            progress.remaining = 0;
            progress.result = Some(result);
            state.status.remaining_pages -= remaining;
        }
        shared.updates.send_replace(state.status);
    }
}

fn process(shared: &Shared, job: &Job, paddle: &mut Option<Paddle>) -> Result<NamedTempFile> {
    let dir = tempfile::tempdir()?;
    let mut transcript = NamedTempFile::new()?;
    for number in 1..=job.pages {
        let start = Instant::now();
        if paddle
            .as_ref()
            .is_none_or(|paddle| paddle.python != job.python)
        {
            paddle.take();
            *paddle = Some(Paddle::start(&job.python)?);
        }
        let page = if job.pdf {
            let prefix = dir.path().join("page");
            let number = number.to_string();
            let status = Command::new("pdftoppm")
                .args([
                    "-q",
                    "-f",
                    &number,
                    "-l",
                    &number,
                    "-r",
                    "180",
                    "-png",
                    "-singlefile",
                ])
                .arg(job.file.path())
                .arg(&prefix)
                .status()
                .context("Render the PDF page with Poppler")?;
            ensure!(status.success(), "Could not render PDF page {number}");
            prefix.with_extension("png")
        } else {
            job.file.path().to_owned()
        };
        let text = paddle.as_mut().unwrap().page(&page)?;
        if number > 1 {
            writeln!(transcript)?;
        }
        writeln!(transcript, "{text}")?;
        let mut state = shared
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("OCR queue lock failed"))?;
        state
            .jobs
            .get_mut(&job.id)
            .context("OCR job vanished")?
            .remaining -= 1;
        state.status.remaining_pages -= 1;
        let elapsed = start.elapsed().as_secs_f64();
        state.status.average_seconds = Some(
            state
                .status
                .average_seconds
                .map_or(elapsed, |old| old * 0.8 + elapsed * 0.2),
        );
        shared.updates.send_replace(state.status);
    }
    Ok(transcript)
}

fn python() -> Option<PathBuf> {
    env::var_os("MUNI_PADDLE_OCR_PYTHON")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn browser_root() -> PathBuf {
    env::var_os("MUNI_BROWSER_OCR_DIR").map_or_else(|| "target/ui/ocr".into(), PathBuf::from)
}

fn employee(app: &App, headers: &HeaderMap) -> Web<String> {
    let (user, _) = app
        .auth
        .identify(&app.store, headers)
        .map_err(|_| Error(StatusCode::UNAUTHORIZED, "Sign in to use OCR".into()))?;
    Access::load(&app.store.read()?, &user)?
        .require(Permission::Upload)
        .map_err(Error::administrative)?;
    Ok(user)
}

pub fn router() -> Router<App> {
    Router::new()
        .route("/api/ocr/config", get(config))
        .route("/api/ocr/updates", get(updates))
        .route("/api/ocr/jobs", post(enqueue))
        .route("/api/ocr/jobs/{id}", get(job_status).delete(acknowledge))
        .route("/assets/ocr/{file}", get(browser_asset))
}

async fn config(State(app): State<App>, headers: HeaderMap) -> Web<Json<serde_json::Value>> {
    employee(&app, &headers)?;
    let server = python().is_some();
    let browser = [
        "browser.js",
        "recognize.js",
        "pdf.worker.mjs",
        "medium-det.tar",
        "medium-rec.tar",
    ]
    .iter()
    .all(|path| browser_root().join(path).is_file());
    Ok(Json(serde_json::json!({"server":server,"browser":browser})))
}

async fn browser_asset(
    State(app): State<App>,
    headers: HeaderMap,
    Path(file): Path<String>,
) -> Web<Response> {
    employee(&app, &headers)?;
    let mime = match file.as_str() {
        "browser.js" | "recognize.js" | "pdf.worker.mjs" | "openjpeg_nowasm_fallback.js" => {
            "text/javascript; charset=utf-8"
        }
        "medium-det.tar" | "medium-rec.tar" => "application/octet-stream",
        "jbig2.wasm" | "openjpeg.wasm" | "qcms_bg.wasm" => "application/wasm",
        name if name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
            && (name.ends_with(".bcmap") || name.ends_with(".pfb") || name.ends_with(".ttf")) =>
        {
            "application/octet-stream"
        }
        name if name.starts_with("ort-wasm-")
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
            && name.ends_with(".wasm") =>
        {
            "application/wasm"
        }
        name if name.starts_with("ort-wasm-")
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
            && name.ends_with(".mjs") =>
        {
            "text/javascript; charset=utf-8"
        }
        _ => return Err(Error::missing("OCR asset not found")),
    };
    let policy = match file.as_str() {
        // OpenCV's Embind glue constructs wrapper functions inside this worker.
        "recognize.js" => Some(
            "default-src 'none'; script-src 'self' 'unsafe-eval'; connect-src 'self' data:; worker-src 'self' blob:",
        ),
        "pdf.worker.mjs" => {
            Some("default-src 'none'; script-src 'self' 'wasm-unsafe-eval'; connect-src 'self'")
        }
        _ => None,
    };
    let file = File::open(browser_root().join(file))
        .map_err(|_| Error::missing("OCR asset not installed"))?;
    let mut response = ([(header::CONTENT_TYPE, mime)], file_body(file)?).into_response();
    if let Some(policy) = policy {
        response
            .headers_mut()
            .insert(header::CONTENT_SECURITY_POLICY, policy.parse().unwrap());
    }
    Ok(response)
}

#[derive(Deserialize)]
struct Upload {
    asset: String,
}

#[derive(Serialize)]
struct Enqueued {
    id: String,
    pages_ahead: usize,
    estimated_wait_seconds: Option<f64>,
}

async fn enqueue(
    State(app): State<App>,
    headers: HeaderMap,
    Json(input): Json<Upload>,
) -> Web<Json<Enqueued>> {
    let user = employee(&app, &headers)?;
    let python = python().ok_or_else(|| {
        Error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Server OCR is not configured".into(),
        )
    })?;
    if !model::asset_digest(&input.asset) {
        return Err(Error::invalid("Invalid document asset"));
    }
    Ok(Json(
        block(move || {
            let mut conn = app.store.read()?;
            let tx = conn.transaction()?;
            access::require_asset(&tx, &user, &input.asset)?;
            let mime =
                store::asset_mime(&tx, &input.asset)?.context("Document asset is unavailable")?;
            let suffix = match mime.as_str() {
                "application/pdf" => ".pdf",
                "image/jpeg" => ".jpg",
                "image/png" => ".png",
                "image/webp" => ".webp",
                "image/gif" => ".gif",
                _ => anyhow::bail!("Choose a PDF or an image"),
            };
            let file = tempfile::Builder::new().suffix(suffix).tempfile()?;
            store::copy_asset_from(&tx, &input.asset, file.as_file())?;
            let pdf = mime == "application/pdf";
            let pages = if pdf {
                let metadata = Command::new("pdfinfo")
                    .env("LC_ALL", "C")
                    .arg(file.path())
                    .output()
                    .context("Read the PDF page count with Poppler")?;
                ensure!(
                    metadata.status.success(),
                    "Could not read the PDF page count"
                );
                String::from_utf8_lossy(&metadata.stdout)
                    .lines()
                    .find_map(|line| line.strip_prefix("Pages:"))
                    .context("The PDF page count is unavailable")?
                    .trim()
                    .parse::<usize>()?
            } else {
                1
            };
            ensure!(pages > 0, "The PDF has no pages");
            app.ocr.submit(user, file, pdf, pages, python)
        })
        .await
        .map_err(Error::administrative)?,
    ))
}

async fn job_status(
    State(app): State<App>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Web<Json<serde_json::Value>> {
    let user = employee(&app, &headers)?;
    let result = {
        let state = app
            .ocr
            .shared
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("OCR queue lock failed"))?;
        let job = state
            .jobs
            .get(&id)
            .filter(|job| job.user == user)
            .ok_or_else(|| Error::missing("OCR job not found"))?;
        match &job.result {
            Some(Ok(file)) => file.reopen().map_err(anyhow::Error::from)?,
            Some(Err(error)) => {
                return Ok(Json(
                    serde_json::json!({"error":error.to_string(),"remaining":0}),
                ));
            }
            None => {
                return Ok(Json(
                    serde_json::json!({"remaining":job.remaining,"total":job.total}),
                ));
            }
        }
    };
    Ok(Json(
        block(move || {
            let mut text = String::new();
            BufReader::new(result).read_to_string(&mut text)?;
            Ok(serde_json::json!({"text":text,"remaining":0}))
        })
        .await?,
    ))
}

async fn acknowledge(
    State(app): State<App>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Web<StatusCode> {
    let user = employee(&app, &headers)?;
    let mut state = app
        .ocr
        .shared
        .state
        .lock()
        .map_err(|_| anyhow::anyhow!("OCR queue lock failed"))?;
    if state
        .jobs
        .get(&id)
        .is_some_and(|job| job.user == user && job.result.is_some())
    {
        state.jobs.remove(&id);
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn updates(State(app): State<App>, mut request: Request) -> Web<Response> {
    let headers = request.headers().clone();
    employee(&app, &headers)?;
    if headers
        .get(header::ORIGIN)
        .and_then(|origin| origin.to_str().ok())
        != Some(&app.admin_origin)
    {
        return Err(Error::forbidden("Open OCR status from the staff editor"));
    }
    let response = create_response_with_body(&request, Body::empty).map_err(Error::invalid)?;
    let upgrade = hyper::upgrade::on(&mut request);
    tokio::spawn(async move {
        let run = async {
            let connection = tokio::time::timeout(Duration::from_secs(10), upgrade).await??;
            let config = WebSocketConfig::default()
                .max_message_size(Some(0))
                .max_frame_size(Some(125));
            let mut socket = WebSocketStream::from_raw_socket(
                TokioIo::new(connection),
                Role::Server,
                Some(config),
            )
            .await;
            let mut status = app.ocr.shared.updates.subscribe();
            let mut heartbeat = tokio::time::interval(Duration::from_secs(20));
            loop {
                employee(&app, &headers).map_err(|_| anyhow::anyhow!("OCR session expired"))?;
                let payload = serde_json::to_string(&*status.borrow_and_update())?;
                tokio::time::timeout(
                    Duration::from_secs(10),
                    socket.send(Message::Text(payload.into())),
                )
                .await??;
                tokio::select! {
                    update = status.changed() => { update?; },
                    _ = heartbeat.tick() => { socket.send(Message::Ping(Default::default())).await?; },
                    frame = socket.next() => match frame {
                        Some(Ok(Message::Pong(_))) => {},
                        Some(Ok(Message::Ping(_))) => socket.flush().await?,
                        _ => break,
                    },
                }
            }
            Ok::<_, anyhow::Error>(())
        };
        let _ = run.await;
    });
    Ok(response)
}
