use std::{convert::Infallible, io, net::Ipv4Addr, sync::Arc, time::Duration};

use http_body_util::{BodyExt, Full, Limited};
use hyper::{
    Method, Request, Response, StatusCode,
    body::{Bytes, Incoming},
    header,
    server::conn::http1,
    service::service_fn,
};
use hyper_util::rt::{TokioIo, TokioTimer};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::{
    net::TcpListener,
    sync::{Mutex, Semaphore},
    task::JoinSet,
    time::timeout,
};

use crate::gateway::{Gateway, GatewayStatus};
use uuid::Uuid;

use crate::agent_config::{
    self, Agent, AgentSelection, EditError, EditResult, FetchResult, GatewayRoute,
    GatewaySaveResult, KeyChanges, ModelRef, SaveResult, SavedGateway, SavedSupplier, Store,
    Supplier,
};

const INDEX: &str = include_str!("panel/index.html");
const STYLE: &str = include_str!("panel/panel.css");
const SCRIPT: &str = include_str!("panel/panel.js");
const CLAUDE_ICON: &str = include_str!("panel/icons/claude.svg");
const GPT_ICON: &str = include_str!("panel/icons/gpt.svg");
const MAX_MODEL_JOBS: usize = 2;
const MAX_WRITE_JOBS: usize = 4;
const MAX_CONNECTIONS: usize = 32;
const IO_TIMEOUT: Duration = Duration::from_secs(5);
const MODEL_TIMEOUT: Duration = Duration::from_secs(30);
const WRITE_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct FetchRequest {
    id: Uuid,
    base_url: String,
    keys: KeyChanges,
    revision: Option<Uuid>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SaveRequest {
    id: Uuid,
    supplier: Supplier,
    keys: KeyChanges,
    revision: Option<Uuid>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RemoveSupplierRequest {
    id: Uuid,
    revision: Uuid,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SelectionRequest {
    agent: Agent,
    selected: Vec<ModelRef>,
    revision: Option<Uuid>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct AvailabilityRequest {
    agent: Agent,
    enabled: bool,
    revision: Option<Uuid>,
}

#[derive(Deserialize, Serialize)]
enum WorkerRequest {
    Models(FetchRequest),
    SaveSupplier(SaveRequest),
    RemoveSupplier(RemoveSupplierRequest),
    SaveSelection(SelectionRequest),
    Availability(AvailabilityRequest),
    Gateway(SavedGateway),
    GatewayRoute {
        agent: Agent,
        alias: String,
        token: String,
    },
    Recover,
}

impl WorkerRequest {
    /// Runs a bounded panel operation inside the configuration worker.
    fn execute(self, store: &Store) -> EditResult<WorkerReply> {
        match self {
            Self::Models(input) => store
                .fetch_supplier(
                    input.id,
                    &input.base_url,
                    input.keys,
                    input.revision,
                    std::time::Instant::now() + MODEL_TIMEOUT,
                )
                .map(WorkerReply::Models),
            Self::SaveSupplier(input) => store
                .save_supplier(input.id, input.supplier, input.keys, input.revision)
                .map(WorkerReply::SupplierSaved),
            Self::RemoveSupplier(input) => store
                .remove_supplier(input.id, input.revision)
                .map(WorkerReply::SupplierRemoved),
            Self::SaveSelection(input) => store
                .save_assignment(input.agent, Some(input.selected), None, input.revision)
                .map(WorkerReply::SelectionSaved),
            Self::Availability(input) => store
                .save_assignment(input.agent, None, Some(input.enabled), input.revision)
                .map(WorkerReply::SelectionSaved),
            Self::Gateway(input) => store
                .save_gateway(input.settings, input.revision)
                .map(WorkerReply::GatewaySaved),
            Self::GatewayRoute {
                agent,
                alias,
                token,
            } => {
                if store.gateway_token(agent).ok().as_deref() != Some(token.as_str()) {
                    Ok(WorkerReply::GatewayRoute(None))
                } else {
                    store
                        .gateway_route(agent, &alias)
                        .map(|route| WorkerReply::GatewayRoute(Some(route)))
                        .map_err(EditError::from)
                }
            }
            Self::Recover => store
                .recover()
                .map(|()| WorkerReply::Recovered)
                .map_err(EditError::from),
        }
    }
}

#[derive(Deserialize, Serialize)]
enum WorkerReply {
    Models(FetchResult),
    SupplierSaved(SaveResult<SavedSupplier>),
    SupplierRemoved(SaveResult<Vec<AgentSelection>>),
    SelectionSaved(SaveResult<AgentSelection>),
    GatewaySaved(GatewaySaveResult),
    GatewayRoute(Option<GatewayRoute>),
    Recovered,
}

#[derive(Serialize)]
struct GatewayUpdate {
    #[serde(flatten)]
    result: GatewaySaveResult,
    runtime: Option<GatewayStatus>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Limits {
    selected: usize,
    keys: usize,
    key_bytes: usize,
    name_bytes: usize,
    url_bytes: usize,
    request_bytes: usize,
}

struct Panel {
    store: Arc<Store>,
    gateway: Option<Mutex<Gateway>>,
    hosts: [String; 2],
    models: Semaphore,
    model_timeout: Duration,
    writes: Semaphore,
    write_timeout: Duration,
}

type Reply = Response<Full<Bytes>>;

#[tokio::main]
pub async fn serve(store: Store, port: u16) -> Result<(), &'static str> {
    let (url, server) = listen(store, port).await?;
    println!("Agent 配置面板：{url}");
    server.await
}

/// Starts the browser-only configuration panel without a gateway listener.
pub async fn listen(
    store: Store,
    port: u16,
) -> Result<(String, impl Future<Output = Result<(), &'static str>>), &'static str> {
    listen_panel(store, port, false).await
}

/// Starts the native App's panel and attempts the saved gateway listener.
pub async fn listen_desktop(
    store: Store,
) -> Result<(String, impl Future<Output = Result<(), &'static str>>), &'static str> {
    listen_panel(store, 0, true).await
}

/// Builds the shared panel while keeping the gateway on its own address.
async fn listen_panel(
    store: Store,
    port: u16,
    desktop: bool,
) -> Result<(String, impl Future<Output = Result<(), &'static str>>), &'static str> {
    let model_timeout = operation_timeout("ANEW_MODEL_TIMEOUT_MS", MODEL_TIMEOUT)?;
    let write_timeout = operation_timeout("ANEW_WRITE_TIMEOUT_MS", WRITE_TIMEOUT)?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port))
        .await
        .map_err(|_| "无法启动本地 Agent 面板")?;
    let address = listener.local_addr().map_err(|_| "无法读取本地面板地址")?;
    let store = Arc::new(store);
    let gateway = if desktop {
        let mut gateway = Gateway::default();
        gateway.start(Arc::clone(&store)).await;
        Some(Mutex::new(gateway))
    } else {
        None
    };
    let server = async move {
        let startup = Arc::clone(&store);
        tokio::spawn(async move {
            if let Err(error) = run_worker(
                &startup,
                WorkerRequest::Recover,
                tokio::time::Instant::now() + write_timeout,
            )
            .await
            {
                eprintln!("{error}");
            }
        });
        accept(listener, store, model_timeout, write_timeout, gateway)
            .await
            .map_err(|_| "无法接受面板连接")
    };
    Ok((format!("http://{address}"), server))
}

fn operation_timeout(name: &str, default: Duration) -> Result<Duration, &'static str> {
    match std::env::var(name) {
        Ok(value) => value
            .parse::<u64>()
            .ok()
            .map(Duration::from_millis)
            .filter(|&duration| !duration.is_zero() && duration <= default)
            .ok_or("面板超时设置必须是正整数，且不能超过默认毫秒数"),
        Err(std::env::VarError::NotPresent) => Ok(default),
        Err(_) => Err("无法读取面板超时设置"),
    }
}

/// Serves panel requests while holding the desktop gateway for the panel's lifetime.
async fn accept(
    listener: TcpListener,
    store: Arc<Store>,
    model_timeout: Duration,
    write_timeout: Duration,
    gateway: Option<Mutex<Gateway>>,
) -> io::Result<()> {
    let address = listener.local_addr()?;
    let state = Arc::new(Panel {
        store,
        gateway,
        hosts: [address.to_string(), format!("localhost:{}", address.port())],
        models: Semaphore::new(MAX_MODEL_JOBS),
        model_timeout,
        writes: Semaphore::new(MAX_WRITE_JOBS),
        write_timeout,
    });
    accept_http(
        listener,
        MODEL_TIMEOUT + IO_TIMEOUT + IO_TIMEOUT,
        move |request| {
            let state = Arc::clone(&state);
            async move { state.handle(request).await }
        },
    )
    .await
}

/// Shares bounded HTTP connections; dropping the listener task also aborts its connections.
pub(crate) async fn accept_http<F, R, B>(
    listener: TcpListener,
    connection_timeout: Duration,
    handle: F,
) -> io::Result<()>
where
    F: Fn(Request<Incoming>) -> R + Clone + Send + 'static,
    R: Future<Output = Response<B>> + Send + 'static,
    B: hyper::body::Body<Data = Bytes> + Send + 'static,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let mut connections = JoinSet::new();
    loop {
        let (stream, _) = tokio::select! {
            stream = listener.accept(), if connections.len() < MAX_CONNECTIONS => stream?,
            _ = connections.join_next(), if !connections.is_empty() => continue,
        };
        let handle = handle.clone();
        connections.spawn(async move {
            let connection = http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(IO_TIMEOUT)
                .keep_alive(false)
                .serve_connection(
                    TokioIo::new(stream),
                    service_fn(move |request| {
                        let response = handle(request);
                        async move { Ok::<_, Infallible>(response.await) }
                    }),
                );
            // Also closes a client connection that never reads a completed response.
            let _ = timeout(connection_timeout, connection).await;
        });
    }
}

impl Panel {
    async fn handle(self: &Arc<Self>, request: Request<Incoming>) -> Reply {
        let mut hosts = request.headers().get_all(header::HOST).iter();
        let host = hosts.next().and_then(|value| value.to_str().ok());
        let Some(host) = host.filter(|host| {
            hosts.next().is_none() && self.hosts.iter().any(|allowed| allowed == host)
        }) else {
            return text(
                StatusCode::FORBIDDEN,
                "text/plain; charset=utf-8",
                "请求来源无效",
            );
        };
        let origin = format!("http://{host}");
        let is_own_post = [
            (header::ORIGIN, origin.as_str()),
            (header::CONTENT_TYPE, "application/json"),
        ]
        .iter()
        .all(|(name, expected)| {
            let mut values = request.headers().get_all(name).iter();
            values.next().is_some_and(|value| value == *expected) && values.next().is_none()
        });
        if request.method() == Method::POST && !is_own_post {
            return text(
                StatusCode::FORBIDDEN,
                "text/plain; charset=utf-8",
                "请求来源无效",
            );
        }
        match (request.method(), request.uri().path()) {
            (&Method::GET, "/") => text(StatusCode::OK, "text/html; charset=utf-8", INDEX),
            (&Method::GET, "/panel.css") => text(StatusCode::OK, "text/css; charset=utf-8", STYLE),
            (&Method::GET, "/panel.js") => {
                text(StatusCode::OK, "text/javascript; charset=utf-8", SCRIPT)
            }
            (&Method::GET, "/icons/claude.svg") => {
                text(StatusCode::OK, "image/svg+xml", CLAUDE_ICON)
            }
            (&Method::GET, "/icons/gpt.svg") => text(StatusCode::OK, "image/svg+xml", GPT_ICON),
            (&Method::GET, "/api/limits") => json(Ok(Limits {
                selected: agent_config::MAX_SELECTED,
                keys: agent_config::MAX_KEYS,
                key_bytes: agent_config::MAX_KEY_BYTES,
                name_bytes: agent_config::MAX_NAME_BYTES,
                url_bytes: agent_config::MAX_URL_BYTES,
                request_bytes: agent_config::MAX_REQUEST_BYTES,
            })),
            (&Method::GET, "/api/config") => {
                let store = Arc::clone(&self.store);
                json(blocking(move || store.panel_config().map_err(EditError::from)).await)
            }
            (&Method::GET, "/api/gateway/status") => json(self.gateway_status().await),
            (&Method::GET, "/api/gateway") => {
                let store = Arc::clone(&self.store);
                json(blocking(move || store.gateway().map_err(EditError::from)).await)
            }
            (&Method::POST, "/api/gateway") => json(self.save_gateway(request.into_body()).await),
            (&Method::POST, "/api/models") => json(self.models(request.into_body()).await),
            (&Method::POST, "/api/suppliers") => json(
                self.write(
                    request.into_body(),
                    WorkerRequest::SaveSupplier,
                    |reply| match reply {
                        WorkerReply::SupplierSaved(result) => Some(result),
                        _ => None,
                    },
                )
                .await,
            ),
            (&Method::POST, "/api/suppliers/remove") => json(
                self.write(
                    request.into_body(),
                    WorkerRequest::RemoveSupplier,
                    |reply| match reply {
                        WorkerReply::SupplierRemoved(result) => Some(result),
                        _ => None,
                    },
                )
                .await,
            ),
            (&Method::POST, "/api/agents") => json(
                self.write(
                    request.into_body(),
                    WorkerRequest::SaveSelection,
                    selection_saved,
                )
                .await,
            ),
            (&Method::POST, "/api/availability") => json(
                self.write(
                    request.into_body(),
                    WorkerRequest::Availability,
                    selection_saved,
                )
                .await,
            ),
            _ => text(
                StatusCode::NOT_FOUND,
                "text/plain; charset=utf-8",
                "未找到页面",
            ),
        }
    }

    /// Returns null in the browser-only panel, which does not own a listener.
    async fn gateway_status(&self) -> EditResult<Option<GatewayStatus>> {
        match &self.gateway {
            Some(gateway) => Ok(Some(gateway.lock().await.status())),
            None => Ok(None),
        }
    }

    async fn models(&self, body: Incoming) -> EditResult<FetchResult> {
        let deadline = tokio::time::Instant::now() + self.model_timeout;
        let input = read_json(body).await?;
        let _permit = self
            .models
            .try_acquire()
            .map_err(|_| "正在获取模型的请求过多，请稍后再试")?;
        match run_worker(&self.store, WorkerRequest::Models(input), deadline).await? {
            WorkerReply::Models(result) => Ok(result),
            _ => Err("模型程序返回了错误的结果类型".into()),
        }
    }

    /// Shares request bounds, write slots and worker timeouts across settings.
    async fn write_request<T: DeserializeOwned>(
        &self,
        body: Incoming,
        action: impl FnOnce(T) -> WorkerRequest,
    ) -> EditResult<(
        WorkerReply,
        tokio::time::Instant,
        tokio::sync::SemaphorePermit<'_>,
    )> {
        let input = read_json(body).await?;
        let permit = self
            .writes
            .try_acquire()
            .map_err(|_| "正在处理配置，请稍后再试")?;
        let deadline = tokio::time::Instant::now() + self.write_timeout;
        let reply = run_worker(&self.store, action(input), deadline).await?;
        Ok((reply, deadline, permit))
    }

    /// Applies desktop edits as one operation; browser mode only saves the settings.
    async fn save_gateway(self: &Arc<Self>, body: Incoming) -> EditResult<GatewayUpdate> {
        let input: SavedGateway = read_json(body).await?;
        let panel = Arc::clone(self);
        // Finish the save and listener swap even if the HTTP client disconnects.
        tokio::spawn(async move {
            let _permit = panel
                .writes
                .try_acquire()
                .map_err(|_| "正在处理配置，请稍后再试")?;
            if let Some(gateway) = &panel.gateway {
                let mut gateway = gateway.lock().await;
                let address = input.settings.validate()?.address();
                let candidate = gateway.prepare(address).await?;
                let store = Arc::clone(&panel.store);
                let result =
                    blocking(move || store.save_gateway(input.settings, input.revision)).await?;
                gateway
                    .activate(address, candidate, Arc::clone(&panel.store))
                    .await;
                return Ok(GatewayUpdate {
                    result,
                    runtime: Some(gateway.status()),
                });
            }
            let deadline = tokio::time::Instant::now() + panel.write_timeout;
            match run_worker(&panel.store, WorkerRequest::Gateway(input), deadline).await? {
                WorkerReply::GatewaySaved(result) => Ok(GatewayUpdate {
                    result,
                    runtime: None,
                }),
                _ => Err("配置程序返回了错误的结果类型".into()),
            }
        })
        .await
        .map_err(|_| EditError::from("无法处理网关配置请求"))?
    }

    async fn write<T: DeserializeOwned, R>(
        &self,
        body: Incoming,
        action: impl FnOnce(T) -> WorkerRequest,
        extract: impl FnOnce(WorkerReply) -> Option<SaveResult<R>>,
    ) -> EditResult<SaveResult<R>> {
        let (reply, deadline, _permit) = self.write_request(body, action).await?;
        let Some(mut result) = extract(reply) else {
            return Err("配置程序返回了错误的结果类型".into());
        };
        if result.cleanup_pending {
            result.cleanup_pending = false;
            if let Err(error) = run_worker(&self.store, WorkerRequest::Recover, deadline).await {
                result.warning = Some(format!("凭据清理未完成：{error}"));
            }
        }
        Ok(result)
    }
}

fn selection_saved(reply: WorkerReply) -> Option<SaveResult<AgentSelection>> {
    match reply {
        WorkerReply::SelectionSaved(result) => Some(result),
        _ => None,
    }
}

async fn blocking<T: Send + 'static>(
    action: impl FnOnce() -> EditResult<T> + Send + 'static,
) -> EditResult<T> {
    tokio::task::spawn_blocking(action)
        .await
        .map_err(|_| EditError::from("无法处理配置请求"))?
}

/// Resolves one authenticated gateway request using the existing bounded credential worker.
pub(crate) async fn resolve_gateway_route(
    store: &Store,
    agent: Agent,
    alias: String,
    token: String,
) -> EditResult<Option<GatewayRoute>> {
    let deadline = tokio::time::Instant::now() + WRITE_TIMEOUT;
    match run_worker(
        store,
        WorkerRequest::GatewayRoute {
            agent,
            alias,
            token,
        },
        deadline,
    )
    .await?
    {
        WorkerReply::GatewayRoute(route) => Ok(route),
        _ => Err("网关工作程序返回了错误的结果类型".into()),
    }
}

async fn read_json<T: DeserializeOwned>(body: Incoming) -> EditResult<T> {
    let bytes = timeout(
        IO_TIMEOUT,
        Limited::new(body, agent_config::MAX_REQUEST_BYTES).collect(),
    )
    .await
    .map_err(|_| "读取配置请求超时")?
    .map_err(|_| "无法读取配置请求，或请求体超过限制")?
    .to_bytes();
    serde_json::from_slice(&bytes).map_err(|_| "配置请求格式不正确".into())
}

fn json<T: Serialize>(result: EditResult<T>) -> Reply {
    let (code, body) = match result {
        Ok(value) => (StatusCode::OK, serde_json::to_string(&value)),
        Err(error) => (
            if error.conflict {
                StatusCode::CONFLICT
            } else {
                StatusCode::BAD_REQUEST
            },
            serde_json::to_string(&error),
        ),
    };
    match body {
        Ok(body) => text(code, "application/json; charset=utf-8", body),
        Err(_) => text(
            StatusCode::INTERNAL_SERVER_ERROR,
            "application/json; charset=utf-8",
            r#"{"error":"无法编码响应"}"#,
        ),
    }
}

pub(crate) fn text(code: StatusCode, content_type: &'static str, body: impl Into<Bytes>) -> Reply {
    Response::builder().status(code).header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, "no-store")
        .header("X-Content-Type-Options", "nosniff")
        .header("Referrer-Policy", "no-referrer")
        .header("Content-Security-Policy", "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self'; connect-src 'self'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'")
        .body(Full::new(body.into())).expect("fixed response headers")
}

/// The system vault may wait indefinitely for user consent; a process, unlike a thread, can be stopped.
#[cfg(not(test))]
async fn run_worker(
    _: &Store,
    input: WorkerRequest,
    deadline: tokio::time::Instant,
) -> EditResult<WorkerReply> {
    use std::process::Stdio;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    const MAX_REPLY_BYTES: usize = 4 * 1024 * 1024;
    let timed_out = match input {
        WorkerRequest::Models(_) => "获取模型超时",
        WorkerRequest::Recover => "清理系统凭据超时",
        _ => "配置操作超时，请重新读取配置以确认是否已保存",
    };
    if tokio::time::Instant::now() >= deadline {
        return Err(timed_out.into());
    }
    let executable = std::env::current_exe().map_err(|_| "无法定位配置工作程序")?;
    let payload = serde_json::to_vec(&input).map_err(|_| "无法编码配置请求")?;
    if payload.len() > agent_config::MAX_REQUEST_BYTES + 32 {
        return Err("配置请求超过工作程序容量限制".into());
    }
    let mut command = tokio::process::Command::new(executable);
    command
        .arg("--panel-worker")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x08000000); // CREATE_NO_WINDOW
    #[cfg(windows)]
    let job = windows_worker_job::create().map_err(|_| "无法创建配置工作进程的退出保护")?;
    let mut worker = command.spawn().map_err(|_| "无法启动配置工作程序")?;
    #[cfg(windows)]
    windows_worker_job::assign(&job, &worker).map_err(|_| "无法绑定配置工作进程的退出保护")?;
    // Do not send a request until the worker belongs to the job. If the
    // panel exits before assignment, the child gets EOF without a request.
    let exchange = async {
        let mut stdin = worker.stdin.take().expect("piped stdin");
        let mut stdout = worker
            .stdout
            .take()
            .expect("piped stdout")
            .take((MAX_REPLY_BYTES + 1) as u64);
        stdin.write_all(&payload).await?;
        drop(stdin);
        let mut data = Vec::new();
        stdout.read_to_end(&mut data).await?;
        if data.len() > MAX_REPLY_BYTES || !worker.wait().await?.success() {
            return Err(io::Error::other("model worker failed"));
        }
        Ok::<_, io::Error>(data)
    };
    match tokio::time::timeout_at(deadline, exchange).await {
        Ok(Ok(data)) => serde_json::from_slice(&data).map_err(|_| "无法读取模型获取结果")?,
        Ok(Err(_)) => {
            let _ = worker.kill().await;
            Err("配置工作程序异常退出".into())
        }
        Err(_) => {
            let _ = worker.kill().await;
            Err(timed_out.into())
        }
    }
}

#[cfg(all(windows, not(test)))]
mod windows_worker_job {
    use std::{
        io, mem,
        os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
        ptr,
    };
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };

    pub(super) fn create() -> io::Result<OwnedHandle> {
        // An unnamed job with default attributes is not inherited by the worker.
        let handle = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: creation returned a valid, uniquely owned handle.
        let job = unsafe { OwnedHandle::from_raw_handle(handle) };
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: the type and size match JobObjectExtendedLimitInformation.
        if unsafe {
            SetInformationJobObject(
                job.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                ptr::from_ref(&info).cast(),
                mem::size_of_val(&info) as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(job)
    }

    pub(super) fn assign(job: &OwnedHandle, worker: &tokio::process::Child) -> io::Result<()> {
        let process = worker
            .raw_handle()
            .ok_or_else(|| io::Error::other("worker already exited"))?;
        // SAFETY: both owning values outlive the call.
        if unsafe { AssignProcessToJobObject(job.as_raw_handle(), process) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

#[cfg(test)]
async fn run_worker(
    store: &Store,
    input: WorkerRequest,
    _deadline: tokio::time::Instant,
) -> EditResult<WorkerReply> {
    tokio::task::block_in_place(|| input.execute(store))
}

pub fn worker() -> io::Result<()> {
    use io::Read;
    const MAX_INPUT: usize = agent_config::MAX_REQUEST_BYTES + 32;
    let mut data = Vec::new();
    io::stdin()
        .take((MAX_INPUT + 1) as u64)
        .read_to_end(&mut data)?;
    if data.len() > MAX_INPUT {
        return Err(io::Error::other("worker request too large"));
    }
    let input: WorkerRequest = serde_json::from_slice(&data)?;
    let store = Store::local().map_err(io::Error::other)?;
    serde_json::to_writer(io::stdout().lock(), &input.execute(&store))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn start(store: Store) -> (String, tokio::task::JoinHandle<io::Result<()>>) {
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        listener.set_nonblocking(true).unwrap();
        let listener = TcpListener::from_std(listener).unwrap();
        (
            origin,
            tokio::spawn(accept(
                listener,
                Arc::new(store),
                MODEL_TIMEOUT,
                WRITE_TIMEOUT,
                None,
            )),
        )
    }

    #[tokio::test]
    async fn panel_listener_serves_the_bound_loopback_url() {
        let root = tempfile::tempdir().unwrap();
        let (url, server) = listen(Store::for_test(root.path().to_owned()), 0)
            .await
            .unwrap();
        let addr: std::net::SocketAddr = url.strip_prefix("http://").unwrap().parse().unwrap();
        assert!(addr.ip().is_loopback());
        assert_ne!(addr.port(), 0);
        let task = tokio::spawn(server);
        let status =
            tokio::task::spawn_blocking(move || client().get(url).call().unwrap().status())
                .await
                .unwrap();
        assert_eq!(status, StatusCode::OK);
        task.abort();
    }

    fn client() -> ureq::Agent {
        ureq::Agent::config_builder()
            .proxy(None)
            .http_status_as_error(false)
            .timeout_global(Some(IO_TIMEOUT))
            .build()
            .into()
    }

    fn post(
        client: &ureq::Agent,
        address: &str,
        path: &str,
        origin: &str,
        body: &Value,
    ) -> (u16, Value) {
        let mut response = client
            .post(format!("{address}{path}"))
            .header("Origin", origin)
            .header("Content-Type", "application/json")
            .send_json(body)
            .unwrap();
        (
            response.status().as_u16(),
            response.body_mut().read_json().unwrap(),
        )
    }

    #[tokio::test]
    async fn desktop_gateway_does_not_start_with_a_saved_non_loopback_address() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("gateway.json");
        let original = br#"{"settings":{"host":"0.0.0.0","port":47123},"revision":null}"#;
        std::fs::write(&path, original).unwrap();
        let mut gateway = Gateway::default();
        gateway
            .start(Arc::new(Store::for_test(directory.path().to_owned())))
            .await;
        let status = serde_json::to_value(gateway.status()).unwrap();
        assert!(status["address"].is_null());
        assert!(status["error"].as_str().unwrap().contains("IPv4 回环地址"));
        assert_eq!(std::fs::read(&path).unwrap(), original);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn desktop_gateway_applies_saved_address_and_keeps_listener_on_failed_restart() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::for_test(directory.path().to_owned());
        let reserve = || std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let first = reserve();
        let first_addr = first.local_addr().unwrap();
        let second = reserve();
        let second_addr = second.local_addr().unwrap();
        let settings = |addr: std::net::SocketAddr| json!({"host": addr.ip().to_string(), "port": addr.port()});
        let revision = store
            .save_gateway(serde_json::from_value(settings(first_addr)).unwrap(), None)
            .unwrap()
            .saved
            .revision;
        drop(first);
        let (origin, server) = listen_desktop(store).await.unwrap();
        let panel = tokio::spawn(server);
        tokio::task::block_in_place(|| {
            let client = client();
            let status = || -> Value {
                client
                    .get(format!("{origin}/api/gateway/status"))
                    .call()
                    .unwrap()
                    .body_mut()
                    .read_json()
                    .unwrap()
            };
            let healthy = |addr| {
                client
                    .get(format!("http://{addr}/health"))
                    .call()
                    .unwrap()
                    .status()
            };
            let apply = |request| post(&client, &origin, "/api/gateway", &origin, request);
            let path = directory.path().join("gateway.json");
            let original = std::fs::read(&path).unwrap();
            let active =
                |addr: std::net::SocketAddr| json!({"address": addr.to_string(), "error": null});
            assert_eq!(status(), active(first_addr));
            assert_eq!(healthy(first_addr), StatusCode::OK);
            let invalid = json!({"settings":{"host":"0.0.0.0","port":second_addr.port()},"revision":revision});
            let (code, error) = apply(&invalid);
            assert_eq!(code, 400);
            assert!(error["error"].as_str().unwrap().contains("IPv4 回环地址"));
            assert_eq!(std::fs::read(&path).unwrap(), original);
            assert_eq!(status(), active(first_addr));
            let request = json!({"settings": settings(second_addr), "revision": revision});
            let (code, failed) = apply(&request);
            assert_eq!(code, 400);
            assert!(
                failed["error"]
                    .as_str()
                    .unwrap()
                    .contains(&second_addr.to_string())
            );
            assert_eq!(std::fs::read(&path).unwrap(), original);
            assert_eq!(status(), active(first_addr));
            assert_eq!(healthy(first_addr), StatusCode::OK);
            drop(second);
            let stale = json!({"settings": settings(second_addr), "revision": null});
            assert_eq!(apply(&stale).0, 409);
            assert_eq!(std::fs::read(&path).unwrap(), original);
            assert_eq!(status(), active(first_addr));
            let (code, updated) = apply(&request);
            assert_eq!(code, 200, "{updated}");
            assert_eq!(updated["runtime"], active(second_addr));
            assert_eq!(updated["saved"]["settings"], settings(second_addr));
            assert_eq!(status(), active(second_addr));
            assert_eq!(apply(&updated["saved"]).1["saved"], updated["saved"]);
            assert_eq!(
                serde_json::from_slice::<Value>(&std::fs::read(&path).unwrap()).unwrap(),
                updated["saved"]
            );
            assert_eq!(healthy(second_addr), StatusCode::OK);
            assert!(std::net::TcpStream::connect(first_addr).is_err());
        });
        panel.abort();
        assert!(panel.await.unwrap_err().is_cancelled());
        timeout(IO_TIMEOUT, async {
            while TcpListener::bind(second_addr).await.is_err() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("closing the panel must release the gateway listener");
    }

    /// Exercises native forwarding, exact supplier identity and a stopped gateway over HTTP.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gateway_routes_same_model_id_to_each_selected_supplier() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::for_test(directory.path().to_owned());
        let upstreams = [0, 1].map(|_| tiny_http::Server::http("127.0.0.1:0").unwrap());
        let upstream_ports = upstreams
            .each_ref()
            .map(|upstream| upstream.server_addr().to_ip().unwrap().port());
        let refs = upstreams.each_ref().map(|upstream| {
            let id = Uuid::new_v4();
            let port = upstream.server_addr().to_ip().unwrap().port();
            let supplier = serde_json::from_value(json!({
                "name": format!("Fixture {port}"), "baseUrl": format!("http://127.0.0.1:{port}/team/v1"),
                "models":[{"id":"same-id","name":"Same name"}], "selected":[{"id":"same-id"}]
            })).unwrap();
            let keys = serde_json::from_value(json!({"add":[{"id":Uuid::new_v4(),"secret":format!("fixture-{port}")}]})).unwrap();
            store.save_supplier(id, supplier, keys, None).unwrap();
            ModelRef { supplier_id: id, id: "same-id".into() }
        });
        for (agent, selected) in [
            (Agent::Gpt, refs.to_vec()),
            (Agent::Claude, vec![refs[0].clone()]),
        ] {
            let saved = store
                .save_assignment(agent, Some(selected), None, None)
                .unwrap()
                .saved;
            store
                .save_assignment(agent, None, Some(true), Some(saved.revision))
                .unwrap();
            store.ensure_gateway_token(agent).unwrap();
        }
        let gpt = store.harness_profile(Agent::Gpt).unwrap();
        let claude = store.harness_profile(Agent::Claude).unwrap();
        assert_ne!(gpt.models[0].alias, gpt.models[1].alias);
        let gpt_token = store.gateway_token(Agent::Gpt).unwrap();
        let claude_token = store.gateway_token(Agent::Claude).unwrap();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let std::net::SocketAddr::V4(address) = listener.local_addr().unwrap() else {
            unreachable!()
        };
        let origin = format!("http://{address}");
        let mut gateway = Gateway::default();
        gateway
            .activate(address, Some(listener), Arc::new(store))
            .await;
        let upstream_threads = upstreams.map(|upstream| {
            std::thread::spawn(move || {
                let port = upstream.server_addr().to_ip().unwrap().port();
                let count = if port == upstream_ports[0] { 2 } else { 1 };
                for _ in 0..count {
                    let mut request = upstream.recv_timeout(IO_TIMEOUT).unwrap().unwrap();
                    let header = |name: &str| {
                        request
                            .headers()
                            .iter()
                            .find(|row| row.field.as_str().as_str().eq_ignore_ascii_case(name))
                            .map(|row| row.value.as_str())
                    };
                    match request.url() {
                        "/team/v1/responses" => assert_eq!(
                            header("Authorization"),
                            Some(format!("Bearer fixture-{port}").as_str())
                        ),
                        "/team/v1/messages?beta=true" => {
                            assert_eq!(
                                header("x-api-key"),
                                Some(format!("fixture-{port}").as_str())
                            );
                            assert_eq!(header("anthropic-version"), Some("2023-06-01"));
                        }
                        other => panic!("unexpected upstream path: {other}"),
                    }
                    let body: Value = serde_json::from_reader(request.as_reader()).unwrap();
                    assert_eq!(body["model"], "same-id");
                    assert_eq!(body["stream"], true);
                    assert_eq!(body["fixture"], "preserved");
                    request
                        .respond(
                            tiny_http::Response::from_string(format!("data: {port}\n\n"))
                                .with_header(
                                    tiny_http::Header::from_bytes(
                                        "Content-Type",
                                        "text/event-stream",
                                    )
                                    .unwrap(),
                                ),
                        )
                        .unwrap();
                }
            })
        });
        let client = client();
        let payload = |alias: &str| json!({"model": alias, "stream": true, "fixture": "preserved"});
        tokio::task::block_in_place(|| {
            let send = |alias: &str, token: &str| {
                client
                    .post(format!("{origin}/v1/responses"))
                    .header("Authorization", format!("Bearer {token}"))
                    .send_json(payload(alias))
                    .unwrap()
            };
            assert_eq!(
                send(&gpt.models[0].alias, &claude_token).status(),
                StatusCode::UNAUTHORIZED
            );
            assert_eq!(
                send("same-id", &gpt_token).status(),
                StatusCode::BAD_REQUEST
            );
            for (model, port) in gpt.models.iter().zip(upstream_ports) {
                let mut response = send(&model.alias, &gpt_token);
                assert_eq!(response.status(), StatusCode::OK);
                assert_eq!(response.headers()["Content-Type"], "text/event-stream");
                assert_eq!(
                    response.body_mut().read_to_string().unwrap(),
                    format!("data: {port}\n\n")
                );
            }
            let mut response = client
                .post(format!("{origin}/v1/messages?beta=true"))
                .header("x-api-key", &claude_token)
                .send_json(payload(&claude.models[0].alias))
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                response.body_mut().read_to_string().unwrap(),
                format!("data: {}\n\n", upstream_ports[0])
            );
        });
        for upstream in upstream_threads {
            upstream.join().unwrap();
        }
        drop(gateway);
        timeout(IO_TIMEOUT, async {
            while TcpListener::bind(address).await.is_err() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(
            tokio::task::block_in_place(|| client
                .post(format!("{origin}/v1/responses"))
                .header("Authorization", format!("Bearer {gpt_token}"))
                .send_json(payload(&gpt.models[0].alias)))
            .is_err()
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn suppliers_and_agent_model_refs_round_trip_independently() {
        let directory = tempfile::tempdir().unwrap();
        let (origin, panel) = start(Store::for_test(directory.path().to_owned()));
        let client = client();
        let ids = [Uuid::new_v4(), Uuid::new_v4()];
        tokio::task::block_in_place(|| {
            let write = |path, request: &Value| post(&client, &origin, path, &origin, request);
            let endpoint = "/api/suppliers";
            let rejected = client
                .post(format!("{origin}{endpoint}"))
                .header("Origin", "https://other.invalid")
                .header("Content-Type", "application/json")
                .send("")
                .unwrap();
            assert_eq!(rejected.status().as_u16(), 403);
            let supplier = json!({"name":"Supplier fixture", "baseUrl":"https://demo.invalid/v1", "models":[
                {"id":"m", "name":"First", "upstreamContext":200000},
                {"id":"excluded", "name":"Unselected"}
            ], "selected":[{"id":"m", "contextOverride":64000, "compactPercent":80}]});
            let key = json!({"id":Uuid::new_v4(), "secret":"synthetic-supplier-key"});
            let invalid = |percent| {
                let mut supplier = supplier.clone();
                supplier["selected"][0]["compactPercent"] = json!(percent);
                json!({"id":ids[0], "supplier":supplier, "keys":{"add":[key]}})
            };
            for percent in [0, 101] {
                assert_eq!(write(endpoint, &invalid(percent)).0, 400);
            }
            let request = |id| json!({"id":id,"supplier":supplier,"keys":{"add":[key]}});
            let mut saved = None;
            for id in ids {
                let (code, reply) = write(endpoint, &request(id));
                assert_eq!(code, 200, "{reply}");
                if id == ids[0] {
                    saved = Some(reply["saved"].clone());
                }
            }
            let saved = saved.unwrap();
            let retry = json!({"id":ids[0],"supplier":saved["supplier"],"revision":saved["revision"],"keys":{"add":[key]}});
            let fetch = json!({"id":ids[0],"baseUrl":supplier["baseUrl"],"revision":saved["revision"],"keys":{"add":[key]}});
            for (path, input) in [(endpoint, &retry), ("/api/models", &fetch)] {
                assert_eq!(
                    write(path, input),
                    (400, json!({"error":"这把密钥已存在", "key":key["id"]}))
                );
            }
            let reference = |id, model| json!({"supplierId":id,"id":model});
            let one = reference(ids[0], "m");
            let two = reference(ids[1], "m");
            assert_eq!(
                write(
                    "/api/agents",
                    &json!({"agent":"gpt","selected":[reference(ids[0], "excluded")]})
                )
                .0,
                400
            );
            assert_eq!(
                write("/api/agents", &json!({"agent":"gpt","selected":[one,one]})).0,
                400
            );
            let both = json!({"agent":"gpt","selected":[one,two]});
            let (status, assignment) = write("/api/agents", &both);
            assert_eq!(status, 200, "{assignment}");
            assert_eq!(assignment["saved"]["selected"], both["selected"]);
            assert_eq!(write("/api/agents", &both).0, 409);
            let (code, enabled) = write(
                "/api/availability",
                &json!({"agent":"gpt","enabled":true,"revision":assignment["saved"]["revision"]}),
            );
            assert_eq!(code, 200, "{enabled}");
            let (code, claude) = write("/api/agents", &json!({"agent":"claude","selected":[two]}));
            assert_eq!(code, 200, "{claude}");
            let mut update = retry;
            update["keys"] = json!({});
            update["supplier"]["name"] = json!("Updated supplier");
            assert_eq!(write(endpoint, &update).0, 200);
            assert_eq!(write("/api/models", &fetch).0, 409);

            // Availability commits independently; a corrupt journal stays untouched and is reported.
            let journal = directory.path().join("agents-credentials.json");
            let broken = b"{invalid";
            std::fs::write(&journal, broken).unwrap();
            let mut revision = enabled["saved"]["revision"].clone();
            for enabled in [false, true] {
                let (code, reply) = write(
                    "/api/availability",
                    &json!({"agent":"gpt","enabled":enabled,"revision":revision}),
                );
                assert_eq!(code, 200, "{reply}");
                assert_eq!(reply["saved"]["enabled"], enabled);
                assert_eq!(reply["saved"]["selected"], both["selected"]);
                assert_ne!(reply["saved"]["revision"], revision);
                assert_eq!(
                    reply["warning"],
                    "凭据清理未完成：凭据事务记录损坏，未改动系统凭据"
                );
                assert_eq!(std::fs::read(&journal).unwrap(), broken);
                revision = reply["saved"]["revision"].clone();
            }
        });
        panel.abort();
        let (origin, panel) = start(Store::for_test(directory.path().to_owned()));
        tokio::task::block_in_place(|| {
            let mut response = client.get(format!("{origin}/api/config")).call().unwrap();
            assert_eq!(response.headers()["Cache-Control"], "no-store");
            let text = response.body_mut().read_to_string().unwrap();
            let config: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(config["agents"][0]["enabled"], true);
            assert_eq!(config["agents"][0]["selected"].as_array().unwrap().len(), 2);
            assert_eq!(
                config["agents"][1]["selected"][0]["supplierId"],
                json!(ids[1])
            );
            assert_eq!(
                config["suppliers"][0]["supplier"]["models"]
                    .as_array()
                    .unwrap()
                    .len(),
                1
            );
            assert_eq!(
                config["suppliers"][0]["supplier"]["selected"][0],
                json!({"id":"m","contextOverride":64000,"compactPercent":80})
            );
            assert!(!text.contains("synthetic-supplier-key") && !text.contains("key_scope"));
        });
        panel.abort();
    }

    /// Exercises a stale and then a confirmed removal with the same model ID across suppliers.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn removing_a_supplier_updates_only_its_model_references() {
        let directory = tempfile::tempdir().unwrap();
        let (origin, panel) = start(Store::for_test(directory.path().to_owned()));
        let client = client();
        tokio::task::block_in_place(|| {
            let write = |path, request: &Value| post(&client, &origin, path, &origin, request);
            let config = || -> Value {
                client
                    .get(format!("{origin}/api/config"))
                    .call()
                    .unwrap()
                    .body_mut()
                    .read_json()
                    .unwrap()
            };
            let supplier = |name| {
                let id = Uuid::new_v4();
                let (status, response) = write(
                    "/api/suppliers",
                    &json!({"id":id,
                        "supplier":{"name":name,"baseUrl":"https://fixture.invalid/v1",
                            "models":[{"id":"shared","name":"Shared"}],"selected":[{"id":"shared"}]},
                        "keys":{"add":[{"id":Uuid::new_v4(),"secret":"synthetic-test-key"}]}
                    }),
                );
                assert_eq!(status, 200, "{response}");
                response["saved"].clone()
            };
            let first = supplier("Remove");
            let second = supplier("Keep");
            let removed = json!({"supplierId":first["id"],"id":"shared"});
            let kept = json!({"supplierId":second["id"],"id":"shared"});
            let setup = |agent, selected| {
                let (status, reply) =
                    write("/api/agents", &json!({"agent":agent,"selected":selected}));
                assert_eq!(status, 200, "{reply}");
                let (status, reply) = write(
                    "/api/availability",
                    &json!({"agent":agent,"enabled":true,"revision":reply["saved"]["revision"]}),
                );
                assert_eq!(status, 200, "{reply}");
                reply["saved"]["revision"].clone()
            };
            let claude = setup("claude", vec![removed.clone()]);
            let gpt = setup("gpt", vec![kept.clone(), removed]);
            let before = config();
            let path = "/api/suppliers/remove";
            assert_eq!(
                write(path, &json!({"id":first["id"],"revision":Uuid::new_v4()})).0,
                409
            );
            assert_eq!(config(), before);
            let removal = json!({"id":first["id"],"revision":first["revision"]});
            let (status, reply) = write(path, &removal);
            assert_eq!(status, 200, "{reply}");
            assert!(reply["warning"].is_null());
            let after = config();
            assert_eq!(after["suppliers"], json!([second]));
            assert_eq!(after["agents"], reply["saved"]);
            assert_eq!(after["agents"][0]["selected"], json!([]));
            assert_eq!(after["agents"][0]["enabled"], false);
            assert_ne!(after["agents"][0]["revision"], claude);
            assert_eq!(after["agents"][1]["selected"], json!([kept]));
            assert_eq!(after["agents"][1]["enabled"], true);
            assert_eq!(
                write(
                    "/api/agents",
                    &json!({"agent":"gpt","selected":[kept],"revision":gpt})
                )
                .0,
                409
            );
            assert_eq!(write(path, &removal).0, 409);
            assert_eq!(config(), after);
        });
        panel.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn slow_catalogs_do_not_block_profile_reads_or_exceed_job_limit() {
        let directory = tempfile::tempdir().unwrap();
        let (origin, panel) = start(Store::for_test(directory.path().to_owned()));
        let upstream = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let request = json!({"id":Uuid::new_v4(), "baseUrl":format!("http://{}", upstream.server_addr()),
            "keys":{"add":[{"id":Uuid::new_v4(), "secret":"test-key"}]}});
        let client = client();
        let fetch = || post(&client, &origin, "/api/models", &origin, &request);
        tokio::task::block_in_place(|| {
            std::thread::scope(|scope| {
                let jobs: Vec<_> = (0..MAX_MODEL_JOBS).map(|_| scope.spawn(&fetch)).collect();
                let upstream_calls: Vec<_> = (0..MAX_MODEL_JOBS)
                    .map(|_| upstream.recv_timeout(IO_TIMEOUT).unwrap().unwrap())
                    .collect();
                assert_eq!(fetch().0, 400);
                assert_eq!(
                    client
                        .get(format!("{origin}/api/config"))
                        .call()
                        .unwrap()
                        .status()
                        .as_u16(),
                    200
                );
                for call in upstream_calls {
                    call.respond(tiny_http::Response::from_string(r#"{"data":[]}"#))
                        .unwrap();
                }
                for job in jobs {
                    assert_eq!(job.join().unwrap().0, 200);
                }
            })
        });
        panel.abort();
    }
}
