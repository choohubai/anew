use std::{
    io::{BufRead, BufReader},
    process::{Child, Command, Stdio},
    time::Duration,
};

use serde_json::{Value, json};
use uuid::Uuid;

struct Panel(Child);

impl Drop for Panel {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Panel {
    fn start(root: &std::path::Path, timeout_ms: Option<u64>) -> (Self, String) {
        let mut command = Command::new(env!("CARGO_BIN_EXE_anew"));
        command
            .arg("panel")
            .env("XDG_CONFIG_HOME", root)
            .stdout(Stdio::piped());
        if let Some(ms) = timeout_ms {
            command.env("ANEW_MODEL_TIMEOUT_MS", ms.to_string());
        } else {
            command.env_remove("ANEW_MODEL_TIMEOUT_MS");
        }
        let mut panel = Self(command.spawn().unwrap());
        let mut line = String::new();
        BufReader::new(panel.0.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let origin = line[line.find("http://").expect("panel startup URL")..]
            .trim_end()
            .to_owned();
        assert!(origin.starts_with("http://127.0.0.1:"));
        (panel, origin)
    }
}

fn client() -> ureq::Agent {
    ureq::Agent::config_builder()
        .proxy(None)
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(10)))
        .build()
        .into()
}

fn model_request(client: &ureq::Agent, origin: &str, request: &Value) -> (u16, Value) {
    let mut response = client
        .post(format!("{origin}/api/models"))
        .header("Origin", origin)
        .header("Content-Type", "application/json")
        .send_json(request)
        .unwrap();
    (
        response.status().as_u16(),
        response.body_mut().read_json().unwrap(),
    )
}

#[test]
fn spawned_model_worker_fetches_catalog_using_an_unsaved_key() {
    let root = tempfile::tempdir().unwrap();
    let (_panel, origin) = Panel::start(root.path(), None);

    let upstream = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let request = json!({
        "agent":"gpt",
        "baseUrl":format!("http://{}", upstream.server_addr()),
        "keys":{"add":[{"id":Uuid::new_v4(), "secret":"synthetic-test-key"}]}
    });
    std::thread::scope(|scope| {
        let fixture = scope.spawn(|| {
            let call = upstream
                .recv_timeout(Duration::from_secs(10))
                .unwrap()
                .unwrap();
            assert_eq!(call.url(), "/v1/models");
            assert!(call.headers().iter().any(|header| {
                header.field.equiv("Authorization")
                    && header.value.as_str() == "Bearer synthetic-test-key"
            }));
            call.respond(tiny_http::Response::from_string(
                r#"{"data":[{"id":"fixture-model","context_length":200000}]}"#,
            ))
            .unwrap();
        });
        let (status, body) = model_request(&client(), &origin, &request);
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["models"][0]["id"], "fixture-model");
        assert_eq!(body["models"][0]["upstreamContext"], 200000);
        assert_eq!(body["successfulKeys"], 1);
        assert_eq!(body["failures"], json!([]));
        fixture.join().unwrap();
    });
    assert!(!root.path().join("anew").exists());
}

#[test]
fn real_model_workers_release_both_slots_on_timeout() {
    use std::io::{Read, Write};
    let root = tempfile::tempdir().unwrap();
    let (_panel, origin) = Panel::start(root.path(), Some(3_000));
    let upstream = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    upstream.set_nonblocking(true).unwrap();
    let input = json!({"agent":"gpt", "baseUrl":format!("http://{}", upstream.local_addr().unwrap()),
        "keys":{"add":[{"id":Uuid::new_v4(), "secret":"timeout-fixture-key"}]}});
    let accept = || {
        let end = std::time::Instant::now() + Duration::from_secs(6);
        loop {
            match upstream.accept() {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(6)))
                        .unwrap();
                    break stream;
                }
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        && std::time::Instant::now() < end =>
                {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("fixture did not receive a worker connection: {error}"),
            }
        }
    };
    let read_headers = |stream: &mut std::net::TcpStream| {
        let mut headers = Vec::new();
        while !headers.ends_with(b"\r\n\r\n") {
            let mut byte = [0];
            stream.read_exact(&mut byte).unwrap();
            headers.extend(byte);
        }
        assert!(headers.starts_with(b"GET /v1/models "));
    };
    let client = client();
    let fetch = || model_request(&client, &origin, &input);
    std::thread::scope(|scope| {
        let first = scope.spawn(&fetch);
        let second = scope.spawn(&fetch);
        let mut blocked = [accept(), accept()];
        for stream in &mut blocked {
            read_headers(stream);
        }
        assert_eq!(
            fetch(),
            (400, json!({"error":"正在获取模型的请求过多，请稍后再试"}))
        );
        for job in [first, second] {
            assert_eq!(job.join().unwrap(), (400, json!({"error":"获取模型超时"})));
        }
        for stream in &mut blocked {
            match stream.read(&mut [0]) {
                Ok(0) => {}
                Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => {}
                other => panic!("worker must close its upstream connection: {other:?}"),
            }
        }
        let retry = scope.spawn(&fetch);
        let mut stream = accept();
        read_headers(&mut stream);
        let body = r#"{"data":[{"id":"available"}]}"#;
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        let (status, reply) = retry.join().unwrap();
        assert_eq!(status, 200, "{reply}");
        assert_eq!(reply["models"][0]["id"], "available");
    });
}
