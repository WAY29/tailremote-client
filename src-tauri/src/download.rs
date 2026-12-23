use reqwest::{
    header::{HeaderMap, HeaderValue, ACCEPT_ENCODING, CONTENT_RANGE, COOKIE, RANGE},
    redirect::Policy,
    Client, StatusCode,
};
use rfd::FileDialog;
use serde::Serialize;
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tauri::{
    webview::{DownloadEvent, Webview},
    AppHandle, Emitter, Manager, Runtime,
};
use tokio::{
    io::{AsyncSeekExt, AsyncWriteExt, SeekFrom},
    sync::Semaphore,
    time::timeout,
};
use url::Url;

const MAX_RETRIES: u32 = 4;
const CHUNK_TIMEOUT: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const RETRY_CAP: Duration = Duration::from_secs(16);
const PARALLEL_THRESHOLD: u64 = 16 * 1024 * 1024;
const MAX_SEGMENTS: usize = 4;

#[derive(Clone)]
pub struct DownloadManager {
    next_id: Arc<AtomicU64>,
    tasks: Arc<Mutex<HashMap<u64, TaskControl>>>,
    slots: Arc<Semaphore>,
    dialogs: Arc<Mutex<()>>,
}

#[derive(Clone)]
struct TaskControl {
    owner: String,
    cancelled: Arc<AtomicBool>,
}

impl Default for DownloadManager {
    fn default() -> Self {
        Self {
            next_id: Arc::new(AtomicU64::new(1)),
            tasks: Arc::new(Mutex::new(HashMap::new())),
            slots: Arc::new(Semaphore::new(2)),
            dialogs: Arc::new(Mutex::new(())),
        }
    }
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct DownloadUpdate {
    id: u64,
    name: String,
    state: &'static str,
    completed_bytes: u64,
    total_bytes: Option<u64>,
    speed_bytes_per_sec: u64,
    retry_count: u32,
    error: Option<String>,
}

struct DownloadRequest {
    id: u64,
    owner: String,
    url: Url,
    suggested: PathBuf,
    name: String,
    cancelled: Arc<AtomicBool>,
}

#[derive(Clone)]
struct Auth {
    cookie: Option<String>,
}

#[derive(Clone, Copy)]
struct Probe {
    total: Option<u64>,
    range: bool,
}

#[derive(Debug)]
enum DownloadError {
    Cancelled,
    Authenticated,
    NotFound,
    InvalidRange,
    Http(StatusCode),
    Network(String),
    Io(String),
    Invalid(String),
}

impl DownloadError {
    fn message(&self) -> String {
        match self {
            Self::Cancelled => "已取消".into(),
            Self::Authenticated => "远程会话认证已失效，请重新连接".into(),
            Self::NotFound => "远程文件已不可用".into(),
            Self::InvalidRange => "远程主机不支持可靠的分段下载".into(),
            Self::Http(status) => format!("远程下载失败（HTTP {}）", status.as_u16()),
            Self::Network(message) => format!("网络错误：{message}"),
            Self::Io(message) => format!("保存文件失败：{message}"),
            Self::Invalid(message) => message.clone(),
        }
    }

    fn retryable(&self) -> bool {
        match self {
            Self::Network(_) => true,
            Self::Http(status) => matches!(
                *status,
                StatusCode::REQUEST_TIMEOUT
                    | StatusCode::TOO_EARLY
                    | StatusCode::TOO_MANY_REQUESTS
                    | StatusCode::INTERNAL_SERVER_ERROR
                    | StatusCode::BAD_GATEWAY
                    | StatusCode::SERVICE_UNAVAILABLE
                    | StatusCode::GATEWAY_TIMEOUT
            ),
            _ => false,
        }
    }
}

impl DownloadManager {
    pub fn start<R: Runtime>(
        &self,
        app: AppHandle<R>,
        owner: String,
        url: Url,
        suggested: PathBuf,
    ) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let cancelled = Arc::new(AtomicBool::new(false));
        self.tasks.lock().unwrap().insert(
            id,
            TaskControl {
                owner: owner.clone(),
                cancelled: cancelled.clone(),
            },
        );
        let name = safe_filename(
            suggested
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("download"),
        );
        let request = DownloadRequest {
            id,
            owner,
            url,
            suggested,
            name,
            cancelled,
        };
        let manager = self.clone();
        tauri::async_runtime::spawn(async move {
            run_download(app, manager, request).await;
        });
        id
    }

    pub fn cancel(&self, owner: &str, id: u64) -> Result<(), String> {
        let tasks = self.tasks.lock().unwrap();
        let Some(task) = tasks.get(&id) else {
            return Err("下载任务不存在或已经结束".into());
        };
        if task.owner != owner {
            return Err("不能操作其他会话的下载任务".into());
        }
        task.cancelled.store(true, Ordering::Release);
        Ok(())
    }

    pub fn cancel_owner(&self, owner: &str) {
        for task in self.tasks.lock().unwrap().values() {
            if task.owner == owner {
                task.cancelled.store(true, Ordering::Release);
            }
        }
    }

    fn remove(&self, id: u64) {
        self.tasks.lock().unwrap().remove(&id);
    }
}

/// Intercept only TailRemote's own file endpoint. Other WebView downloads keep
/// the platform default behavior.
pub fn handle<R: Runtime>(
    app: &AppHandle<R>,
    webview: &Webview<R>,
    origin: &str,
    event: DownloadEvent<'_>,
) -> bool {
    let DownloadEvent::Requested { url, destination } = event else {
        return true;
    };
    if !is_allowed_download(&url, origin) {
        return true;
    }
    let owner = webview.label().to_owned();
    let suggested = destination.clone();
    let manager = app.state::<DownloadManager>().inner().clone();
    manager.start(app.clone(), owner, url, suggested);
    // The native manager owns the request and will use the WebView cookie store.
    false
}

pub fn is_allowed_download(url: &Url, origin: &str) -> bool {
    if url.origin().ascii_serialization() != origin
        || !matches!(url.scheme(), "http" | "https")
        || url.path() != "/api/files/download"
        || url.username().is_empty() == false
        || url.password().is_some()
    {
        return false;
    }
    url.query_pairs()
        .any(|(key, value)| key == "token" && !value.is_empty())
}

async fn run_download<R: Runtime>(
    app: AppHandle<R>,
    manager: DownloadManager,
    request: DownloadRequest,
) {
    let started = Instant::now();
    report(&app, &request, "queued", 0, None, started, 0, None);

    let destination = match choose_destination(&manager, &request).await {
        Ok(Some(path)) => path,
        Ok(None) => {
            report(&app, &request, "cancelled", 0, None, started, 0, None);
            manager.remove(request.id);
            return;
        }
        Err(err) => {
            report(
                &app,
                &request,
                "failed",
                0,
                None,
                started,
                0,
                Some(err.message()),
            );
            manager.remove(request.id);
            return;
        }
    };
    if request.cancelled.load(Ordering::Acquire) {
        report(&app, &request, "cancelled", 0, None, started, 0, None);
        manager.remove(request.id);
        return;
    }

    let _permit = manager.slots.clone().acquire_owned().await.unwrap();
    let result = download_with_retries(&app, &request, &destination, started).await;
    match result {
        Ok(()) => report(
            &app,
            &request,
            "completed",
            file_size(&destination).unwrap_or(0),
            file_size(&destination),
            started,
            0,
            None,
        ),
        Err(DownloadError::Cancelled) => {
            let _ = fs::remove_file(temp_path(&destination, request.id));
            report(&app, &request, "cancelled", 0, None, started, 0, None);
        }
        Err(err) => {
            let _ = fs::remove_file(temp_path(&destination, request.id));
            report(
                &app,
                &request,
                "failed",
                0,
                None,
                started,
                0,
                Some(err.message()),
            );
        }
    }
    manager.remove(request.id);
}

async fn choose_destination(
    manager: &DownloadManager,
    request: &DownloadRequest,
) -> Result<Option<PathBuf>, DownloadError> {
    let dialogs = manager.dialogs.clone();
    let suggested = request.suggested.clone();
    let name = request.name.clone();
    let cancelled = request.cancelled.clone();
    tokio::task::spawn_blocking(move || {
        let _guard = dialogs.lock().unwrap();
        if cancelled.load(Ordering::Acquire) {
            return Ok(None);
        }
        let mut dialog = FileDialog::new().set_file_name(name);
        if let Some(parent) = suggested.parent().filter(|path| path.is_dir()) {
            dialog = dialog.set_directory(parent);
        }
        Ok(dialog.save_file())
    })
    .await
    .map_err(|err| DownloadError::Io(err.to_string()))?
}

async fn download_with_retries<R: Runtime>(
    app: &AppHandle<R>,
    request: &DownloadRequest,
    destination: &Path,
    started: Instant,
) -> Result<(), DownloadError> {
    if destination.exists() {
        return Err(DownloadError::Invalid(
            "目标文件已存在，请在另存为对话框中选择其他文件名".into(),
        ));
    }
    let temp = temp_path(destination, request.id);
    let client = Client::builder()
        .no_proxy()
        .redirect(Policy::none())
        .connect_timeout(CONNECT_TIMEOUT)
        .build()
        .map_err(|err| DownloadError::Network(err.to_string()))?;
    let mut retry = 0;
    loop {
        if request.cancelled.load(Ordering::Acquire) {
            return Err(DownloadError::Cancelled);
        }
        report(app, request, "probing", 0, None, started, retry, None);
        let auth = read_auth(app, &request.owner, &request.url).await?;
        match probe(&client, request, &auth).await {
            Ok(probe) => {
                let result = if probe.range && probe.total.unwrap_or(0) >= PARALLEL_THRESHOLD {
                    download_parallel(
                        app,
                        request,
                        &client,
                        &auth,
                        &temp,
                        probe.total.unwrap(),
                        started,
                        retry,
                    )
                    .await
                } else {
                    download_single(
                        app,
                        request,
                        &client,
                        &auth,
                        &temp,
                        probe.total,
                        started,
                        retry,
                    )
                    .await
                };
                match result {
                    Ok(()) => {
                        fs::rename(&temp, destination)
                            .map_err(|err| DownloadError::Io(err.to_string()))?;
                        return Ok(());
                    }
                    Err(DownloadError::Authenticated) if retry == 0 => {
                        retry += 1;
                        report(
                            app,
                            request,
                            "retrying",
                            0,
                            probe.total,
                            started,
                            retry,
                            None,
                        );
                        retry_wait(retry, request.cancelled.clone()).await?;
                    }
                    Err(err) if err.retryable() && retry < MAX_RETRIES => {
                        retry += 1;
                        report(
                            app,
                            request,
                            "retrying",
                            0,
                            probe.total,
                            started,
                            retry,
                            None,
                        );
                        retry_wait(retry, request.cancelled.clone()).await?;
                    }
                    Err(err) => return Err(err),
                }
            }
            Err(DownloadError::Authenticated) if retry == 0 => {
                retry += 1;
                report(app, request, "retrying", 0, None, started, retry, None);
                retry_wait(retry, request.cancelled.clone()).await?;
            }
            Err(err) if err.retryable() && retry < MAX_RETRIES => {
                retry += 1;
                report(app, request, "retrying", 0, None, started, retry, None);
                retry_wait(retry, request.cancelled.clone()).await?;
            }
            Err(err) => return Err(err),
        }
    }
}

async fn read_auth<R: Runtime>(
    app: &AppHandle<R>,
    owner: &str,
    url: &Url,
) -> Result<Auth, DownloadError> {
    let Some(window) = app.get_webview_window(owner) else {
        return Err(DownloadError::Invalid("远程窗口已关闭".into()));
    };
    let url = url.clone();
    let cookies = tokio::task::spawn_blocking(move || window.cookies_for_url(url))
        .await
        .map_err(|err| DownloadError::Io(err.to_string()))?
        .map_err(|err| DownloadError::Io(err.to_string()))?;
    let cookie = cookies
        .iter()
        .filter(|cookie| matches!(cookie.name(), "tr_direct" | "tr_auth"))
        .map(|cookie| format!("{}={}", cookie.name(), cookie.value()))
        .collect::<Vec<_>>()
        .join("; ");
    Ok(Auth {
        cookie: (!cookie.is_empty()).then_some(cookie),
    })
}

async fn probe(
    client: &Client,
    request: &DownloadRequest,
    auth: &Auth,
) -> Result<Probe, DownloadError> {
    let mut headers = auth_headers(auth)?;
    headers.insert(RANGE, HeaderValue::from_static("bytes=0-0"));
    headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
    let response = request_with_headers(client, &request.url, headers).await?;
    match response.status() {
        StatusCode::PARTIAL_CONTENT => {
            let total = response
                .headers()
                .get(CONTENT_RANGE)
                .and_then(|value| value.to_str().ok())
                .and_then(parse_content_range)
                .map(|(_, _, total)| total)
                .ok_or(DownloadError::InvalidRange)?;
            Ok(Probe {
                total: Some(total),
                range: true,
            })
        }
        StatusCode::OK => Ok(Probe {
            total: response.content_length(),
            range: false,
        }),
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Err(DownloadError::Authenticated),
        StatusCode::NOT_FOUND => Err(DownloadError::NotFound),
        status if status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS => {
            Err(DownloadError::Http(status))
        }
        status => Err(DownloadError::Http(status)),
    }
}

async fn download_single<R: Runtime>(
    app: &AppHandle<R>,
    request: &DownloadRequest,
    client: &Client,
    auth: &Auth,
    temp: &Path,
    total: Option<u64>,
    started: Instant,
    retry: u32,
) -> Result<(), DownloadError> {
    let mut headers = auth_headers(auth)?;
    headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
    let mut response = request_with_headers(client, &request.url, headers).await?;
    match response.status() {
        StatusCode::OK => {}
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
            return Err(DownloadError::Authenticated)
        }
        StatusCode::NOT_FOUND => return Err(DownloadError::NotFound),
        status => return Err(DownloadError::Http(status)),
    }
    let total = total.or(response.content_length());
    let mut file = tokio::fs::File::create(temp)
        .await
        .map_err(|err| DownloadError::Io(err.to_string()))?;
    let mut completed = 0;
    loop {
        if request.cancelled.load(Ordering::Acquire) {
            return Err(DownloadError::Cancelled);
        }
        let chunk = timeout(CHUNK_TIMEOUT, response.chunk())
            .await
            .map_err(|_| DownloadError::Network("读取超时".into()))?
            .map_err(|err| DownloadError::Network(err.to_string()))?;
        let Some(chunk) = chunk else { break };
        file.write_all(&chunk)
            .await
            .map_err(|err| DownloadError::Io(err.to_string()))?;
        completed += chunk.len() as u64;
        report(
            app,
            request,
            "downloading",
            completed,
            total,
            started,
            retry,
            None,
        );
    }
    file.flush()
        .await
        .map_err(|err| DownloadError::Io(err.to_string()))?;
    if let Some(total) = total.filter(|total| *total != completed) {
        return Err(DownloadError::Network(format!(
            "文件长度不完整（收到 {completed}，应为 {total}）"
        )));
    }
    Ok(())
}

async fn download_parallel<R: Runtime>(
    app: &AppHandle<R>,
    request: &DownloadRequest,
    client: &Client,
    auth: &Auth,
    temp: &Path,
    total: u64,
    started: Instant,
    retry: u32,
) -> Result<(), DownloadError> {
    let file = tokio::fs::File::create(temp)
        .await
        .map_err(|err| DownloadError::Io(err.to_string()))?;
    file.set_len(total)
        .await
        .map_err(|err| DownloadError::Io(err.to_string()))?;
    drop(file);

    let segments = MAX_SEGMENTS
        .min(total.div_ceil(PARALLEL_THRESHOLD) as usize)
        .max(2);
    let progress = Arc::new(Mutex::new(vec![0_u64; segments]));
    let finished = Arc::new(AtomicBool::new(false));
    let reporter = {
        let progress = progress.clone();
        let finished = finished.clone();
        let cancelled = request.cancelled.clone();
        let app = app.clone();
        let owner = request.owner.clone();
        let name = request.name.clone();
        let id = request.id;
        tokio::spawn(async move {
            while !finished.load(Ordering::Acquire) && !cancelled.load(Ordering::Acquire) {
                tokio::time::sleep(Duration::from_millis(200)).await;
                let completed = progress.lock().unwrap().iter().sum();
                emit_update(
                    &app,
                    &owner,
                    &DownloadUpdate {
                        id,
                        name: name.clone(),
                        state: "downloading",
                        completed_bytes: completed,
                        total_bytes: Some(total),
                        speed_bytes_per_sec: speed(completed, started),
                        retry_count: retry,
                        error: None,
                    },
                );
            }
        })
    };
    let mut workers = Vec::with_capacity(segments);
    for index in 0..segments {
        let start = total * index as u64 / segments as u64;
        let end = total * (index + 1) as u64 / segments as u64 - 1;
        let progress = progress.clone();
        let client = client.clone();
        let auth = auth.clone();
        let temp = temp.to_owned();
        let url = request.url.clone();
        let task_cancelled = request.cancelled.clone();
        workers.push(tokio::spawn(async move {
            download_segment(
                &client,
                &url,
                &auth,
                &temp,
                index,
                start,
                end,
                task_cancelled,
                progress.clone(),
            )
            .await
        }));
    }
    let mut first_error = None;
    for worker in workers {
        match worker.await {
            Ok(Ok(())) => {}
            Ok(Err(err)) if first_error.is_none() => first_error = Some(err),
            Ok(Err(_)) => {}
            Err(err) if first_error.is_none() => {
                first_error = Some(DownloadError::Network(err.to_string()))
            }
            Err(_) => {}
        }
    }
    finished.store(true, Ordering::Release);
    let _ = reporter.await;
    if let Some(err) = first_error {
        return Err(err);
    }
    Ok(())
}

async fn download_segment(
    client: &Client,
    url: &Url,
    auth: &Auth,
    temp: &Path,
    index: usize,
    start: u64,
    end: u64,
    cancelled: Arc<AtomicBool>,
    progress: Arc<Mutex<Vec<u64>>>,
) -> Result<(), DownloadError> {
    let expected = end - start + 1;
    let mut retry = 0;
    loop {
        if cancelled.load(Ordering::Acquire) {
            return Err(DownloadError::Cancelled);
        }
        let mut headers = auth_headers(auth)?;
        headers.insert(
            RANGE,
            HeaderValue::try_from(format!("bytes={start}-{end}")).unwrap(),
        );
        headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
        let mut response = match request_with_headers(client, url, headers).await {
            Ok(response) => response,
            Err(err) if err.retryable() && retry < MAX_RETRIES => {
                retry += 1;
                retry_wait(retry, cancelled.clone()).await?;
                continue;
            }
            Err(err) => return Err(err),
        };
        if response.status() != StatusCode::PARTIAL_CONTENT {
            let error = match response.status() {
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => DownloadError::Authenticated,
                StatusCode::NOT_FOUND => DownloadError::NotFound,
                status if status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS => {
                    DownloadError::Http(status)
                }
                status => DownloadError::Invalid(format!(
                    "分段下载返回了 HTTP {}，服务器未保持 Range 语义",
                    status.as_u16()
                )),
            };
            if error.retryable() && retry < MAX_RETRIES {
                retry += 1;
                retry_wait(retry, cancelled.clone()).await?;
                continue;
            }
            return Err(error);
        }
        let Some((actual_start, actual_end, _)) = response
            .headers()
            .get(CONTENT_RANGE)
            .and_then(|value| value.to_str().ok())
            .and_then(parse_content_range)
        else {
            return Err(DownloadError::InvalidRange);
        };
        if actual_start != start || actual_end != end {
            return Err(DownloadError::InvalidRange);
        }
        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .open(temp)
            .await
            .map_err(|err| DownloadError::Io(err.to_string()))?;
        file.seek(SeekFrom::Start(start))
            .await
            .map_err(|err| DownloadError::Io(err.to_string()))?;
        let mut received = 0_u64;
        progress.lock().unwrap()[index] = 0;
        loop {
            if cancelled.load(Ordering::Acquire) {
                return Err(DownloadError::Cancelled);
            }
            let chunk = timeout(CHUNK_TIMEOUT, response.chunk())
                .await
                .map_err(|_| DownloadError::Network("读取超时".into()))?
                .map_err(|err| DownloadError::Network(err.to_string()))?;
            let Some(chunk) = chunk else { break };
            if received + chunk.len() as u64 > expected {
                return Err(DownloadError::InvalidRange);
            }
            file.write_all(&chunk)
                .await
                .map_err(|err| DownloadError::Io(err.to_string()))?;
            received += chunk.len() as u64;
            progress.lock().unwrap()[index] = received;
        }
        if received == expected {
            file.flush()
                .await
                .map_err(|err| DownloadError::Io(err.to_string()))?;
            return Ok(());
        }
        let error = DownloadError::Network(format!(
            "分段长度不完整（收到 {received}，应为 {expected}）"
        ));
        if !error.retryable() || retry >= MAX_RETRIES {
            return Err(error);
        }
        retry += 1;
        tokio::time::sleep(Duration::from_secs(1_u64 << retry.min(4))).await;
    }
}

async fn request_with_headers(
    client: &Client,
    url: &Url,
    headers: HeaderMap,
) -> Result<reqwest::Response, DownloadError> {
    timeout(
        CHUNK_TIMEOUT,
        client.get(url.clone()).headers(headers).send(),
    )
    .await
    .map_err(|_| DownloadError::Network("请求超时".into()))?
    .map_err(|err| DownloadError::Network(err.to_string()))
}

fn auth_headers(auth: &Auth) -> Result<HeaderMap, DownloadError> {
    let mut headers = HeaderMap::new();
    if let Some(cookie) = &auth.cookie {
        headers.insert(
            COOKIE,
            HeaderValue::try_from(cookie).map_err(|err| DownloadError::Invalid(err.to_string()))?,
        );
    }
    Ok(headers)
}

async fn retry_wait(retry: u32, cancelled: Arc<AtomicBool>) -> Result<(), DownloadError> {
    let delay = Duration::from_secs(1_u64 << retry.min(4));
    let delay = delay.min(RETRY_CAP);
    let started = Instant::now();
    while started.elapsed() < delay {
        if cancelled.load(Ordering::Acquire) {
            return Err(DownloadError::Cancelled);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Ok(())
}

fn report<R: Runtime>(
    app: &AppHandle<R>,
    request: &DownloadRequest,
    state: &'static str,
    completed: u64,
    total: Option<u64>,
    started: Instant,
    retry_count: u32,
    error: Option<String>,
) {
    let update = DownloadUpdate {
        id: request.id,
        name: request.name.clone(),
        state,
        completed_bytes: completed,
        total_bytes: total,
        speed_bytes_per_sec: speed(completed, started),
        retry_count,
        error,
    };
    emit_update(app, &request.owner, &update);
}

fn emit_update<R: Runtime>(app: &AppHandle<R>, owner: &str, update: &DownloadUpdate) {
    let _ = app.emit_to(owner, "tr:download", update);
}

fn speed(completed: u64, started: Instant) -> u64 {
    let seconds = started.elapsed().as_secs_f64();
    if seconds <= 0.0 {
        0
    } else {
        (completed as f64 / seconds) as u64
    }
}

fn temp_path(destination: &Path, id: u64) -> PathBuf {
    let mut name = destination
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("download")
        .to_owned();
    name.push_str(&format!(".tailremote-{id}.part"));
    destination.with_file_name(name)
}

fn file_size(path: &Path) -> Option<u64> {
    fs::metadata(path).ok().map(|metadata| metadata.len())
}

fn safe_filename(name: &str) -> String {
    let mut value = name
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '/' | '\\'))
        .collect::<String>();
    while value.ends_with(['.', ' ']) {
        value.pop();
    }
    if value.is_empty()
        || matches!(
            value.to_ascii_uppercase().as_str(),
            "CON" | "PRN" | "AUX" | "NUL"
        )
    {
        "download".into()
    } else {
        value.chars().take(240).collect()
    }
}

fn parse_content_range(value: &str) -> Option<(u64, u64, u64)> {
    let rest = value.strip_prefix("bytes ")?;
    let (range, total) = rest.split_once('/')?;
    let (start, end) = range.split_once('-')?;
    Some((start.parse().ok()?, end.parse().ok()?, total.parse().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_same_origin_file_downloads_are_allowed() {
        let origin = "http://mac.local:7444";
        assert!(is_allowed_download(
            &Url::parse("http://mac.local:7444/api/files/download?token=abc").unwrap(),
            origin
        ));
        for url in [
            "http://other.local:7444/api/files/download?token=abc",
            "http://mac.local:7444/api/files/download",
            "http://mac.local:7444/api/status?token=abc",
            "https://mac.local:7444/api/files/download?token=abc",
        ] {
            assert!(
                !is_allowed_download(&Url::parse(url).unwrap(), origin),
                "{url}"
            );
        }
    }

    #[test]
    fn parses_content_range() {
        assert_eq!(parse_content_range("bytes 0-0/123"), Some((0, 0, 123)));
        assert_eq!(parse_content_range("bytes 10-19/100"), Some((10, 19, 100)));
        assert_eq!(parse_content_range("0-1/2"), None);
        assert_eq!(parse_content_range("bytes */100"), None);
    }

    #[test]
    fn sanitizes_remote_filenames() {
        assert_eq!(safe_filename("../secret.txt"), "..secret.txt");
        assert_eq!(safe_filename("CON"), "download");
        assert_eq!(safe_filename("测试.txt\n"), "测试.txt");
    }
}
