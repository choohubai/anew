use std::{
    io::{self, Read},
    net::SocketAddrV4,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use http_body_util::{BodyExt, Limited, combinators::UnsyncBoxBody};
use hyper::{
    Method, Request, Response, StatusCode,
    body::{Body, Bytes, Frame, Incoming},
    header,
};
use serde::Serialize;
use serde_json::Value;
use tokio::{
    net::TcpListener,
    sync::{Semaphore, mpsc},
    task::JoinHandle,
    time::timeout,
};

use crate::{
    agent_config::{
        Agent, EditError, EditResult, HarnessProfile, Store, provider_client, provider_url,
    },
    panel,
};

const BODY_TIMEOUT: Duration = Duration::from_secs(5);
const UPSTREAM_TIMEOUT: Duration = Duration::from_secs(300);
const MAX_INFERENCE_BYTES: usize = 32 * 1024 * 1024;
const MAX_UPSTREAM_REQUESTS: usize = 16;
const UPSTREAM_SLOT_WAIT: Duration = Duration::from_secs(30);
const HEALTH_PATH: &str = "/health";
const HEALTH_TIMEOUT: Duration = Duration::from_secs(2);

/// Checks the saved endpoint before either launcher changes client files.
/// The caller holds the store lock, so gateway settings cannot change during preparation.
pub(crate) fn launch_profile(store: &Store, agent: Agent) -> EditResult<HarnessProfile> {
    let profile = store.harness_profile(agent)?;
    let scope = store.gateway_scope()?;
    let client: ureq::Agent = ureq::Agent::config_builder()
        .proxy(None)
        .max_redirects(0)
        .timeout_global(Some(HEALTH_TIMEOUT))
        .build()
        .into();
    let ready = client
        .get(format!("http://{}{HEALTH_PATH}", profile.address))
        .call()
        .ok()
        .filter(|response| response.status() == StatusCode::OK)
        .and_then(|mut response| {
            response
                .body_mut()
                .with_config()
                .limit(512)
                .read_json::<Value>()
                .ok()
        })
        .is_some_and(|health| health == health_status(&scope));
    if !ready {
        return Err(format!(
            "当前配置的本地网关未在 {} 运行。请在 anew 桌面 App 中应用监听设置后再启动客户端",
            profile.address
        )
        .into());
    }
    Ok(profile)
}

/// Identifies the listening gateway without returning the config path or a secret.
fn health_status(scope: &str) -> Value {
    serde_json::json!({"status":"listening", "scope":scope})
}

type GatewayReply = Response<UnsyncBoxBody<Bytes, io::Error>>;

pub(crate) struct Gateway {
    listener: Option<(SocketAddrV4, JoinHandle<std::io::Result<()>>)>,
    error: Option<String>,
    upstream_slots: Arc<Semaphore>,
}

impl Default for Gateway {
    fn default() -> Self {
        Self {
            listener: None,
            error: None,
            upstream_slots: Arc::new(Semaphore::new(MAX_UPSTREAM_REQUESTS)),
        }
    }
}

#[derive(Serialize)]
pub(crate) struct GatewayStatus {
    address: Option<SocketAddrV4>,
    error: Option<String>,
}

impl Gateway {
    /// Reports live listener state separately from saved configuration.
    pub(crate) fn status(&self) -> GatewayStatus {
        let address = self
            .listener
            .as_ref()
            .and_then(|(address, task)| (!task.is_finished()).then_some(*address));
        GatewayStatus {
            address,
            error: self.error.clone().or_else(|| {
                (self.listener.is_some() && address.is_none()).then(|| "网关监听已停止".into())
            }),
        }
    }

    /// Starts the saved listener without changing the configuration file.
    pub(crate) async fn start(&mut self, store: Arc<Store>) {
        let result: EditResult<()> = async {
            let address = store.gateway()?.settings.validate()?.address();
            let candidate = self.prepare(address).await?;
            self.activate(address, candidate, store).await;
            Ok(())
        }
        .await;
        self.error = result.err().map(|error| error.to_string());
    }

    /// Holds a candidate socket without replacing the current listener.
    pub(crate) async fn prepare(&self, address: SocketAddrV4) -> EditResult<Option<TcpListener>> {
        if self.status().address == Some(address) {
            return Ok(None);
        }
        TcpListener::bind(address)
            .await
            .map(Some)
            .map_err(|error| EditError::from(format!("无法在 {address} 启动网关：{error}")))
    }

    /// Publishes a prepared listener, releasing the old socket after the swap.
    pub(crate) async fn activate(
        &mut self,
        address: SocketAddrV4,
        candidate: Option<TcpListener>,
        store: Arc<Store>,
    ) {
        self.error = None;
        let Some(listener) = candidate else { return };
        let upstream_slots = Arc::clone(&self.upstream_slots);
        let task = tokio::spawn(panel::accept_http(
            listener,
            UPSTREAM_TIMEOUT + Duration::from_secs(30),
            move |request| {
                handle(
                    request,
                    address,
                    Arc::clone(&store),
                    Arc::clone(&upstream_slots),
                )
            },
        ));
        if let Some((_, previous)) = self.listener.replace((address, task)) {
            previous.abort();
            let _ = previous.await;
        }
    }
}

/// Dispatches only supported native endpoints, with no implicit upstream selection.
async fn handle(
    request: Request<Incoming>,
    address: SocketAddrV4,
    store: Arc<Store>,
    slots: Arc<Semaphore>,
) -> GatewayReply {
    let host = single_header(request.headers(), header::HOST);
    if !host.is_some_and(|host| {
        host == address.to_string() || host == format!("localhost:{}", address.port())
    }) {
        return error(StatusCode::FORBIDDEN, "请求来源无效");
    }
    let (agent, operation) = match (request.method(), request.uri().path()) {
        (&Method::GET, HEALTH_PATH) => {
            // A fresh installation can listen before a configuration directory exists.
            let health = match store.gateway_scope() {
                Ok(scope) => health_status(&scope),
                Err(_) => serde_json::json!({"status":"listening"}),
            };
            return fixed(StatusCode::OK, health.to_string());
        }
        (&Method::POST, "/v1/messages") => (Agent::Claude, "messages"),
        (&Method::POST, "/v1/messages/count_tokens") => (Agent::Claude, "messages/count_tokens"),
        (&Method::POST, "/v1/responses") => (Agent::Gpt, "responses"),
        _ => return error(StatusCode::NOT_FOUND, "网关不支持此请求"),
    };
    let header_name = match agent {
        Agent::Claude => header::HeaderName::from_static("x-api-key"),
        Agent::Gpt => header::AUTHORIZATION,
    };
    let token = single_header(request.headers(), header_name).and_then(|value| match agent {
        Agent::Claude => Some(value),
        Agent::Gpt => value.strip_prefix("Bearer "),
    });
    let Some(token) = token
        .filter(|value| uuid::Uuid::parse_str(value).is_ok())
        .map(str::to_owned)
    else {
        return error(StatusCode::UNAUTHORIZED, "本地网关凭据无效");
    };
    let permit = match timeout(UPSTREAM_SLOT_WAIT, Arc::clone(&slots).acquire_owned()).await {
        Ok(Ok(permit)) => permit,
        Ok(Err(_)) | Err(_) => {
            return error(StatusCode::SERVICE_UNAVAILABLE, "网关请求过多");
        }
    };
    let (parts, body) = request.into_parts();
    let Ok(Ok(body)) = timeout(
        BODY_TIMEOUT,
        Limited::new(body, MAX_INFERENCE_BYTES).collect(),
    )
    .await
    else {
        return error(
            StatusCode::BAD_REQUEST,
            "无法读取网关请求，或请求体超过限制",
        );
    };
    let Ok(Value::Object(mut payload)) = serde_json::from_slice(&body.to_bytes()) else {
        return error(StatusCode::BAD_REQUEST, "网关请求必须是 JSON 对象");
    };
    let Some(alias) = payload.get("model").and_then(Value::as_str) else {
        return error(StatusCode::BAD_REQUEST, "请求必须指定模型");
    };
    let route = match panel::resolve_gateway_route(&store, agent, alias.into(), token).await {
        Ok(Some(route)) => route,
        Ok(None) => return error(StatusCode::UNAUTHORIZED, "本地网关凭据无效"),
        Err(reason) => return error(StatusCode::BAD_REQUEST, &reason.to_string()),
    };
    payload.insert("model".into(), Value::String(route.model));
    let mut endpoint = match provider_url(&route.base_url) {
        Ok(url) => url,
        Err(reason) => return error(StatusCode::BAD_REQUEST, reason),
    };
    if endpoint.port_or_known_default() == Some(address.port())
        && endpoint
            .host_str()
            .is_some_and(|host| host == "localhost" || host == address.ip().to_string())
    {
        return error(StatusCode::BAD_REQUEST, "供应商不能指向当前网关");
    }
    endpoint
        .path_segments_mut()
        .expect("validated provider URL")
        .extend(operation.split('/'));
    endpoint.set_query(parts.uri.query());
    let (chunks, body) = mpsc::channel(4);
    let mut upstream = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        open_upstream(agent, &endpoint, &route.secret, &parts.headers, payload)
    });
    let opened = tokio::select! {
        result = &mut upstream => result,
        _ = chunks.closed() => {
            upstream.abort();
            return error(StatusCode::BAD_GATEWAY, "未收到供应商响应");
        }
    };
    let opened = match opened {
        Ok(opened) => opened,
        Err(_) => return error(StatusCode::BAD_GATEWAY, "未收到供应商响应"),
    };
    let opened = match opened {
        Ok(opened) => opened,
        Err(()) => return error(StatusCode::BAD_GATEWAY, "无法连接所选供应商"),
    };
    let code = opened.status();
    if !code.is_success() {
        let code = if code.is_client_error() || code.is_server_error() {
            code
        } else {
            StatusCode::BAD_GATEWAY
        };
        return error(code, "所选供应商未成功处理请求");
    }
    let kind = opened
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok());
    let content_type =
        if kind.is_some_and(|kind| kind.split(';').next() == Some("text/event-stream")) {
            "text/event-stream"
        } else {
            "application/json"
        };
    tokio::task::spawn_blocking(move || {
        let mut reader = opened.body_mut().as_reader();
        let mut buffer = [0; 8192];
        while !chunks.is_closed() {
            let item = match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(len) => Ok(Bytes::copy_from_slice(&buffer[..len])),
                Err(_) => {
                    let _ = chunks.blocking_send(Err(io::Error::other("供应商响应中断")));
                    break;
                }
            };
            if chunks.blocking_send(item).is_err() {
                break;
            }
        }
    });
    panel::text(code, content_type, Bytes::new()).map(|_| ChunkBody(body).boxed_unsync())
}

/// Passes only native protocol headers and replaces the local token with the selected upstream key.
fn open_upstream(
    agent: Agent,
    endpoint: &url::Url,
    secret: &str,
    headers: &header::HeaderMap,
    payload: serde_json::Map<String, Value>,
) -> Result<ureq::http::Response<ureq::Body>, ()> {
    let client = provider_client(endpoint);
    let mut request = client
        .post(endpoint.as_str())
        .config()
        .timeout_global(Some(UPSTREAM_TIMEOUT))
        .build();
    match agent {
        Agent::Claude => {
            request = request.header("x-api-key", secret).header(
                "anthropic-version",
                single_header(
                    headers,
                    header::HeaderName::from_static("anthropic-version"),
                )
                .unwrap_or("2023-06-01"),
            );
            for beta in headers.get_all("anthropic-beta") {
                request = request.header("anthropic-beta", beta);
            }
        }
        Agent::Gpt => request = request.header(header::AUTHORIZATION, format!("Bearer {secret}")),
    }
    request.send_json(payload).map_err(|_| ())
}

/// Extracts one header without accepting ambiguous duplicate credentials or host values.
fn single_header(headers: &header::HeaderMap, name: header::HeaderName) -> Option<&str> {
    let mut values = headers.get_all(name).iter();
    values
        .next()
        .filter(|_| values.next().is_none())?
        .to_str()
        .ok()
}

struct ChunkBody(mpsc::Receiver<io::Result<Bytes>>);

impl Body for ChunkBody {
    type Data = Bytes;
    type Error = io::Error;

    /// Streams bounded chunks with backpressure and ends the connection on a read error.
    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<io::Result<Frame<Bytes>>>> {
        self.0
            .poll_recv(cx)
            .map(|item| item.map(|result| result.map(Frame::data)))
    }
}

/// Sends a small JSON response with the same safe headers as the panel.
fn fixed(code: StatusCode, body: impl Into<Bytes>) -> GatewayReply {
    panel::text(code, "application/json", body)
        .map(|body| body.map_err(|never| match never {}).boxed_unsync())
}

/// Reports local failures without including upstream response bodies or credentials.
fn error(code: StatusCode, message: &str) -> GatewayReply {
    fixed(
        code,
        serde_json::json!({"error":{"message":message}}).to_string(),
    )
}

/// Runs the production gateway on an isolated port for client launch tests.
#[cfg(test)]
pub(crate) fn test_listener(store: &Store) -> (Gateway, tokio::runtime::Runtime) {
    use crate::agent_config::GatewaySettings;

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap();
    let settings: GatewaySettings = serde_json::from_value(serde_json::json!({
        "host": address.ip(), "port": address.port()
    }))
    .unwrap();
    store
        .save_gateway(settings, store.gateway().unwrap().revision)
        .unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let mut gateway = Gateway::default();
    runtime.block_on(async {
        gateway
            .activate(
                settings.address(),
                Some(TcpListener::from_std(listener).unwrap()),
                Arc::new(Store::for_test(store.canonical_directory().unwrap())),
            )
            .await;
    });
    (gateway, runtime)
}

impl Drop for Gateway {
    fn drop(&mut self) {
        if let Some((_, task)) = &self.listener {
            task.abort();
        }
    }
}
