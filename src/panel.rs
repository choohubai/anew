use std::io::Read;

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tiny_http::{Header, Method, Request, Response, Server};
#[cfg(test)]
use uuid::Uuid;

use crate::agent_config::{Agent, EditError, EditResult, KeyChanges, Profile, Store};

const INDEX: &str = include_str!("panel/index.html");
const STYLE: &str = include_str!("panel/panel.css");
const SCRIPT: &str = include_str!("panel/panel.js");
const CLAUDE_ICON: &str = include_str!("panel/icons/claude.svg");
const GPT_ICON: &str = include_str!("panel/icons/gpt.svg");
const MAX_REQUEST_BYTES: u64 = 1024 * 1024;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FetchRequest {
    agent: Agent,
    base_url: String,
    keys: KeyChanges,
}

#[derive(Deserialize)]
struct SaveRequest {
    profile: Profile,
    keys: KeyChanges,
}

#[derive(Deserialize)]
struct AvailabilityRequest {
    agent: Agent,
    enabled: bool,
}

/// Serves the Agent editor locally, without starting or editing a Harness.
pub fn serve(store: Store, port: u16) -> Result<(), &'static str> {
    let server = Server::http((std::net::Ipv4Addr::LOCALHOST, port))
        .map_err(|_| "无法启动本地 Agent 面板")?;
    let address = server.server_addr().to_ip().ok_or("无法读取本地面板地址")?;
    let hosts = [address.to_string(), format!("localhost:{}", address.port())];
    println!("Agent 配置面板：http://{address}");
    for request in server.incoming_requests() {
        handle(request, &store, &hosts);
    }
    Ok(())
}

/// Keeps the browser API on its own loopback origin and dispatches the editor's actions.
fn handle(mut request: Request, store: &Store, hosts: &[String; 2]) {
    let Some(host) =
        header(&request, "Host").filter(|host| hosts.iter().any(|allowed| allowed == host))
    else {
        respond(request, 403, "text/plain; charset=utf-8", "请求来源无效");
        return;
    };
    let origin = format!("http://{host}");
    let is_own_post = header(&request, "Origin") == Some(origin.as_str())
        && header(&request, "Content-Type") == Some("application/json");
    if *request.method() == Method::Post && !is_own_post {
        respond(request, 403, "text/plain; charset=utf-8", "请求来源无效");
        return;
    }
    match (request.method(), request.url()) {
        (&Method::Get, "/") => respond(request, 200, "text/html; charset=utf-8", INDEX),
        (&Method::Get, "/panel.css") => respond(request, 200, "text/css; charset=utf-8", STYLE),
        (&Method::Get, "/panel.js") => {
            respond(request, 200, "text/javascript; charset=utf-8", SCRIPT)
        }
        (&Method::Get, "/icons/claude.svg") => respond(request, 200, "image/svg+xml", CLAUDE_ICON),
        (&Method::Get, "/icons/gpt.svg") => respond(request, 200, "image/svg+xml", GPT_ICON),
        (&Method::Get, "/api/profiles") => {
            let result = store.list().map_err(EditError::from);
            respond_json(request, result);
        }
        (&Method::Post, "/api/models") => {
            let result = read_json::<FetchRequest>(&mut request)
                .and_then(|input| store.fetch(input.agent, &input.base_url, input.keys));
            respond_json(request, result);
        }
        (&Method::Post, "/api/profiles") => {
            let result = read_json::<SaveRequest>(&mut request)
                .and_then(|input| store.save(input.profile, input.keys));
            respond_json(request, result);
        }
        (&Method::Post, "/api/availability") => {
            let result = read_json::<AvailabilityRequest>(&mut request).and_then(|input| {
                store
                    .set_enabled(input.agent, input.enabled)
                    .map_err(EditError::from)
            });
            respond_json(request, result);
        }
        _ => respond(request, 404, "text/plain; charset=utf-8", "未找到页面"),
    }
}

/// Reads one non-ambiguous request header.
fn header<'a>(request: &'a Request, name: &'static str) -> Option<&'a str> {
    let mut values = request
        .headers()
        .iter()
        .filter(|header| header.field.equiv(name));
    let value = values.next()?.value.as_str();
    values.next().is_none().then_some(value)
}

/// Decodes a bounded input without including request bodies in errors.
fn read_json<T: DeserializeOwned>(request: &mut Request) -> EditResult<T> {
    let mut bytes = Vec::new();
    request
        .as_reader()
        .take(MAX_REQUEST_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "无法读取配置请求")?;
    if bytes.len() as u64 > MAX_REQUEST_BYTES {
        return Err("配置请求过大".into());
    }
    serde_json::from_slice(&bytes).map_err(|_| "配置请求格式不正确".into())
}

/// Encodes only public views and redacted errors for the browser.
fn respond_json<T: Serialize>(request: Request, result: EditResult<T>) {
    let (status, encoded) = match result {
        Ok(value) => (200, serde_json::to_string(&value)),
        Err(error) => (400, serde_json::to_string(&error)),
    };
    let (status, body) = encoded
        .map(|body| (status, body))
        .unwrap_or_else(|_| (500, r#"{"error":"无法编码响应"}"#.into()));
    respond(request, status, "application/json; charset=utf-8", &body);
}

/// Sends a non-cacheable response and allows only the bundled panel resources.
fn respond(request: Request, status: u16, content_type: &str, body: &str) {
    let mut response = Response::from_string(body).with_status_code(status);
    for (name, value) in [
        ("Content-Type", content_type),
        ("Cache-Control", "no-store"),
        ("X-Content-Type-Options", "nosniff"),
        ("Referrer-Policy", "no-referrer"),
        (
            "Content-Security-Policy",
            "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self'; connect-src 'self'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'",
        ),
    ] {
        response.add_header(Header::from_bytes(name, value).expect("fixed response header"));
    }
    // A browser navigating away can close the socket before it reads the response.
    let _ = request.respond(response);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// Exercises origin isolation, multi-model save, and public reload over loopback.
    #[test]
    fn saves_and_reloads_a_credential_free_profile_through_the_panel_api() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::for_test(directory.path().to_owned());
        let server = Server::http("127.0.0.1:0").unwrap();
        let host = server.server_addr().to_string();
        let port = server.server_addr().to_ip().unwrap().port();
        let origin = format!("http://{host}");
        let hosts = [host, format!("localhost:{port}")];
        let worker = std::thread::spawn(move || {
            for _ in 0..7 {
                let request = server
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap()
                    .unwrap();
                handle(request, &store, &hosts);
            }
        });
        let client: ureq::Agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(5)))
            .build()
            .into();
        let endpoint = format!("{origin}/api/profiles");
        let payload = serde_json::json!({
            "profile": {
                "agent": "gpt", "name": "API fixture", "baseUrl": "https://demo.invalid/v1",
                "models": [
                    {"id": "a", "name": "First", "upstreamContext": 200000},
                    {"id": "b", "name": "Second", "upstreamContext": null}
                ],
                "selected": [{"id": "a", "contextOverride": null}, {"id": "b", "contextOverride": 64000}]
            },
            "keys": {"add": [
                {"id": Uuid::new_v4(), "secret": "not-a-real-credential"},
                {"id": Uuid::new_v4(), "secret": "only-a-test-credential"}
            ]}
        });
        let forbidden = client
            .post(&endpoint)
            .header("Origin", "https://other.invalid")
            .header("Content-Type", "application/json")
            .send_json(&payload)
            .unwrap();
        assert_eq!(forbidden.status().as_u16(), 403);
        let duplicate_row = Uuid::new_v4();
        let mut duplicate = payload.clone();
        duplicate["keys"]["add"][1] = serde_json::json!({
            "id": duplicate_row,
            "secret": format!("  {}  ", payload["keys"]["add"][0]["secret"].as_str().unwrap())
        });
        let mut rejected = client
            .post(&endpoint)
            .header("Origin", &origin)
            .header("Content-Type", "application/json")
            .send_json(&duplicate)
            .unwrap();
        assert_eq!(rejected.status().as_u16(), 400);
        let error: serde_json::Value = rejected.body_mut().read_json().unwrap();
        assert_eq!(
            error,
            serde_json::json!({"error":"这把密钥已存在", "key":duplicate_row})
        );
        let saved = client
            .post(&endpoint)
            .header("Origin", &origin)
            .header("Content-Type", "application/json")
            .send_json(&payload)
            .unwrap();
        assert_eq!(saved.status().as_u16(), 200);
        let mut saved = saved;
        let profile: serde_json::Value = saved.body_mut().read_json().unwrap();
        let new_row = Uuid::new_v4();
        let changes = serde_json::json!({"add": [
            {"id": new_row, "secret": payload["keys"]["add"][0]["secret"]}
        ]});
        let update = serde_json::json!({"profile": profile["saved"]["profile"], "keys": changes});
        let fetch = serde_json::json!({
            "agent":"gpt", "baseUrl":"https://demo.invalid/v1", "keys":changes
        });
        for (path, body) in [("profiles", update), ("models", fetch)] {
            let mut rejected = client
                .post(format!("{origin}/api/{path}"))
                .header("Origin", &origin)
                .header("Content-Type", "application/json")
                .send_json(&body)
                .unwrap();
            assert_eq!(rejected.status().as_u16(), 400);
            let error: serde_json::Value = rejected.body_mut().read_json().unwrap();
            assert_eq!(
                error,
                serde_json::json!({"error":"这把密钥已存在", "key":new_row})
            );
        }
        let enabled = client
            .post(format!("{origin}/api/availability"))
            .header("Origin", &origin)
            .header("Content-Type", "application/json")
            .send_json(serde_json::json!({"agent":"gpt", "enabled":true}))
            .unwrap();
        assert_eq!(enabled.status().as_u16(), 200);
        let mut response = client.get(&endpoint).call().unwrap();
        let text = response.body_mut().read_to_string().unwrap();
        let profiles: serde_json::Value = serde_json::from_str(&text).unwrap();
        worker.join().unwrap();
        assert_eq!(profiles.as_array().unwrap().len(), 1);
        assert_eq!(profiles[0]["enabled"], true);
        assert_eq!(profiles[0]["needsRestart"], true);
        assert_eq!(profiles[0]["keyIds"].as_array().unwrap().len(), 2);
        assert_eq!(
            profiles[0]["profile"]["models"][0]["upstreamContext"],
            200000
        );
        assert_eq!(
            profiles[0]["profile"]["selected"][1]["contextOverride"],
            64000
        );
        assert!(!text.contains("test-credential") && !text.contains("real-credential"));
    }
}
