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
use tokio::{net::TcpListener, sync::Semaphore, time::timeout};
use uuid::Uuid;

use crate::agent_config::{
    self, Agent, EditError, EditResult, FetchResult, KeyChanges, Profile, SaveResult, Store,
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
#[serde(rename_all = "camelCase")]
struct FetchRequest {
    agent: Agent,
    base_url: String,
    keys: KeyChanges,
    revision: Option<Uuid>,
}

#[derive(Deserialize, Serialize)]
struct SaveRequest {
    profile: Profile,
    keys: KeyChanges,
    revision: Option<Uuid>,
}

#[derive(Deserialize, Serialize)]
struct AvailabilityRequest {
    agent: Agent,
    enabled: bool,
    revision: Option<Uuid>,
}

#[derive(Deserialize, Serialize)]
enum WorkerRequest {
    Models(FetchRequest),
    Save(SaveRequest),
    Availability(AvailabilityRequest),
    Recover,
}

impl WorkerRequest {
    fn execute(self, store: &Store) -> EditResult<WorkerReply> {
        match self {
            Self::Models(input) => store
                .fetch(
                    input.agent,
                    &input.base_url,
                    input.keys,
                    input.revision,
                    std::time::Instant::now() + MODEL_TIMEOUT,
                )
                .map(WorkerReply::Models),
            Self::Save(input) => store
                .save(input.profile, input.keys, input.revision)
                .map(WorkerReply::Saved),
            Self::Availability(input) => store
                .set_enabled(input.agent, input.enabled, input.revision)
                .map(WorkerReply::Saved),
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
    Saved(SaveResult),
    Recovered,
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

pub async fn listen(
    store: Store,
    port: u16,
) -> Result<(String, impl Future<Output = Result<(), &'static str>>), &'static str> {
    let model_timeout = operation_timeout("ANEW_MODEL_TIMEOUT_MS", MODEL_TIMEOUT)?;
    let write_timeout = operation_timeout("ANEW_WRITE_TIMEOUT_MS", WRITE_TIMEOUT)?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port))
        .await
        .map_err(|_| "无法启动本地 Agent 面板")?;
    let address = listener.local_addr().map_err(|_| "无法读取本地面板地址")?;
    let server = async move {
        let store = Arc::new(store);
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
        accept(listener, store, model_timeout, write_timeout)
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

async fn accept(
    listener: TcpListener,
    store: Arc<Store>,
    model_timeout: Duration,
    write_timeout: Duration,
) -> io::Result<()> {
    let address = listener.local_addr()?;
    let state = Arc::new(Panel {
        store,
        hosts: [address.to_string(), format!("localhost:{}", address.port())],
        models: Semaphore::new(MAX_MODEL_JOBS),
        model_timeout,
        writes: Semaphore::new(MAX_WRITE_JOBS),
        write_timeout,
    });
    let connections = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    loop {
        let (stream, _) = listener.accept().await?;
        let Ok(permit) = Arc::clone(&connections).try_acquire_owned() else {
            continue;
        };
        let state = Arc::clone(&state);
        tokio::spawn(async move {
            let _permit = permit;
            let connection = http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(IO_TIMEOUT)
                .keep_alive(false)
                .serve_connection(
                    TokioIo::new(stream),
                    service_fn(move |request| {
                        let state = Arc::clone(&state);
                        async move { Ok::<_, Infallible>(state.handle(request).await) }
                    }),
                );
            // Also closes a client connection that never reads a completed response.
            let _ = timeout(MODEL_TIMEOUT + IO_TIMEOUT + IO_TIMEOUT, connection).await;
        });
    }
}

impl Panel {
    async fn handle(&self, request: Request<Incoming>) -> Reply {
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
            (&Method::GET, "/api/profiles") => {
                let store = Arc::clone(&self.store);
                json(blocking(move || store.list().map_err(EditError::from)).await)
            }
            (&Method::POST, "/api/models") => json(self.models(request.into_body()).await),
            (&Method::POST, "/api/profiles") => {
                json(self.write(request.into_body(), WorkerRequest::Save).await)
            }
            (&Method::POST, "/api/availability") => json(
                self.write(request.into_body(), WorkerRequest::Availability)
                    .await,
            ),
            _ => text(
                StatusCode::NOT_FOUND,
                "text/plain; charset=utf-8",
                "未找到页面",
            ),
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

    async fn write<T: DeserializeOwned>(
        &self,
        body: Incoming,
        action: impl FnOnce(T) -> WorkerRequest,
    ) -> EditResult<SaveResult> {
        let input = read_json(body).await?;
        let _permit = self
            .writes
            .try_acquire()
            .map_err(|_| "正在处理配置，请稍后再试")?;
        let deadline = tokio::time::Instant::now() + self.write_timeout;
        let WorkerReply::Saved(mut result) =
            run_worker(&self.store, action(input), deadline).await?
        else {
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

async fn blocking<T: Send + 'static>(
    action: impl FnOnce() -> EditResult<T> + Send + 'static,
) -> EditResult<T> {
    tokio::task::spawn_blocking(action)
        .await
        .map_err(|_| EditError::from("无法处理配置请求"))?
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

fn text(code: StatusCode, content_type: &'static str, body: impl Into<Bytes>) -> Reply {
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

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn saves_and_reloads_a_credential_free_profile_through_the_panel_api() {
        let directory = tempfile::tempdir().unwrap();
        let (origin, panel) = start(Store::for_test(directory.path().to_owned()));
        let client = client();
        tokio::task::block_in_place(|| {
            let endpoint = "/api/profiles";
            let mut request = json!({
                "profile": {
                    "agent": "gpt", "name": "API fixture", "baseUrl": "https://demo.invalid/v1",
                    "models": [
                        {"id": "a", "name": "First", "upstreamContext": 200000},
                        {"id": "b", "name": "Second"}, {"id": "c", "name": "Unselected"}
                    ],
                    "selected": [{"id": "a"}, {"id": "b", "contextOverride": 64000}]
                },
                "keys": {"add": [{"id": Uuid::new_v4(), "secret": "fixture-key-one"},
                                 {"id": Uuid::new_v4(), "secret": "fixture-key-two"}]}
            });
            let rejected = client
                .post(format!("{origin}{endpoint}"))
                .header("Origin", "https://other.invalid")
                .header("Content-Type", "application/json")
                .send("")
                .unwrap();
            assert_eq!(rejected.status().as_u16(), 403);
            let duplicate = Uuid::new_v4();
            let first = request["keys"]["add"][0].clone();
            let second = request["keys"]["add"][1].clone();
            request["keys"]["add"][1] = json!({"id": duplicate, "secret": "  fixture-key-one  "});
            assert_eq!(
                post(&client, &origin, endpoint, &origin, &request),
                (400, json!({"error":"这把密钥已存在", "key":duplicate}))
            );
            request["keys"]["add"][1] = second;
            let (status, saved) = post(&client, &origin, endpoint, &origin, &request);
            assert_eq!(status, 200, "{saved}");
            let revision = &saved["saved"]["revision"];
            let keys = json!({"add": [first]});
            let save =
                json!({"profile": saved["saved"]["profile"], "keys":keys, "revision":revision});
            let fetch = json!({"agent":"gpt", "baseUrl":"https://demo.invalid/v1", "keys":keys, "revision":revision});
            let expected = json!({"error":"这把密钥已存在", "key":first["id"]});
            for (path, request) in [(endpoint, &save), ("/api/models", &fetch)] {
                assert_eq!(
                    post(&client, &origin, path, &origin, request),
                    (400, expected.clone())
                );
            }
            assert_eq!(
                post(
                    &client,
                    &origin,
                    "/api/availability",
                    &origin,
                    &json!({"agent":"gpt", "enabled":true, "revision":revision})
                )
                .0,
                200
            );
            for (path, request) in [(endpoint, &save), ("/api/models", &fetch)] {
                let (status, conflict) = post(&client, &origin, path, &origin, request);
                assert_eq!(status, 409);
                assert_eq!(conflict["conflict"], true);
            }
        });
        panel.abort();
        let (origin, panel) = start(Store::for_test(directory.path().to_owned()));
        tokio::task::block_in_place(|| {
            let mut response = client.get(format!("{origin}/api/profiles")).call().unwrap();
            assert_eq!(response.status().as_u16(), 200);
            assert_eq!(response.headers()["Cache-Control"], "no-store");
            let text = response.body_mut().read_to_string().unwrap();
            let profiles: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(profiles.as_array().unwrap().len(), 1);
            assert_eq!(profiles[0]["enabled"], true);
            assert_eq!(profiles[0]["needsRestart"], true);
            assert_eq!(profiles[0]["keyIds"].as_array().unwrap().len(), 2);
            assert_eq!(
                profiles[0]["profile"]["models"].as_array().unwrap().len(),
                2
            );
            assert_eq!(
                profiles[0]["profile"]["models"][0]["upstreamContext"],
                200000
            );
            assert_eq!(
                profiles[0]["profile"]["selected"][1]["contextOverride"],
                64000
            );
            assert!(!text.contains("fixture-key") && !text.contains("key_scope"));
        });
        panel.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn slow_catalogs_do_not_block_profile_reads_or_exceed_job_limit() {
        let directory = tempfile::tempdir().unwrap();
        let (origin, panel) = start(Store::for_test(directory.path().to_owned()));
        let upstream = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let request = json!({"agent":"gpt", "baseUrl":format!("http://{}", upstream.server_addr()),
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
                        .get(format!("{origin}/api/profiles"))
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
