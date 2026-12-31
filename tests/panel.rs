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
    fn start(
        root: &std::path::Path,
        model_timeout_ms: Option<u64>,
        write_timeout_ms: Option<u64>,
    ) -> (Self, String) {
        let mut command = Command::new(env!("CARGO_BIN_EXE_anew"));
        command
            .arg("panel")
            .env("XDG_CONFIG_HOME", root)
            .stdout(Stdio::piped());
        for (name, milliseconds) in [
            ("ANEW_MODEL_TIMEOUT_MS", model_timeout_ms),
            ("ANEW_WRITE_TIMEOUT_MS", write_timeout_ms),
        ] {
            if let Some(ms) = milliseconds {
                command.env(name, ms.to_string());
            } else {
                command.env_remove(name);
            }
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

fn post(client: &ureq::Agent, origin: &str, path: &str, request: &Value) -> (u16, Value) {
    let mut response = client
        .post(format!("{origin}{path}"))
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
fn panel_has_no_client_operation_routes() {
    let root = tempfile::tempdir().unwrap();
    let (_panel, origin) = Panel::start(root.path(), None, None);
    for path in ["/api/harness/claude-desktop", "/api/harness/codex"] {
        let response = client()
            .post(format!("{origin}{path}"))
            .header("Origin", &origin)
            .header("Content-Type", "application/json")
            .send("")
            .unwrap();
        assert_eq!(response.status().as_u16(), 404);
    }
    assert!(!root.path().join("anew").exists());
}

#[test]
fn gateway_settings_persist_without_changing_agent_config_or_binding() {
    let root = tempfile::tempdir().unwrap();
    let (panel, origin) = Panel::start(root.path(), None, None);
    let client = client();
    let read_gateway = |origin: &str| -> Value {
        let mut response = client.get(format!("{origin}/api/gateway")).call().unwrap();
        assert_eq!(response.status().as_u16(), 200);
        response.body_mut().read_json().unwrap()
    };
    let path = root.path().join("anew/gateway.json");
    let defaults = read_gateway(&origin);
    assert_eq!(
        defaults,
        json!({"settings":{"host":"127.0.0.1","port":47123},"revision":null})
    );
    assert!(!path.exists());

    // A currently occupied port is valid to save: this endpoint does not start a listener.
    let occupied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = occupied.local_addr().unwrap().port();
    let edit = json!({"settings":{"host":"127.0.0.1","port":port},"revision":null});
    let (status, reply) = post(&client, &origin, "/api/gateway", &edit);
    assert_eq!(status, 200, "{reply}");
    let saved = &reply["saved"];
    assert_eq!(saved["settings"], edit["settings"]);
    assert!(saved["revision"].is_string());
    let contents = std::fs::read(&path).unwrap();
    assert_eq!(
        post(&client, &origin, "/api/gateway", saved).1["saved"],
        *saved
    );
    assert_eq!(post(&client, &origin, "/api/gateway", &edit).0, 409);
    for settings in [
        json!({"host":"localhost","port":port}),
        json!({"host":"127.0.0.1","port":1023}),
    ] {
        let invalid = json!({"settings":settings,"revision":saved["revision"]});
        assert_eq!(post(&client, &origin, "/api/gateway", &invalid).0, 400);
    }
    for host in ["0.0.0.0", "192.168.1.10"] {
        let invalid = json!({"settings":{"host":host,"port":port},"revision":saved["revision"]});
        let (code, error) = post(&client, &origin, "/api/gateway", &invalid);
        assert_eq!(code, 400);
        assert!(error["error"].as_str().unwrap().contains("IPv4 回环地址"));
    }
    assert_eq!(std::fs::read(&path).unwrap(), contents);
    assert!(!root.path().join("anew/agents.json").exists());
    assert!(!root.path().join("anew/agents-credentials.json").exists());
    drop(panel);
    let (_panel, new_origin) = Panel::start(root.path(), None, None);
    assert_eq!(read_gateway(&new_origin), *saved);

    // The old browser writer could persist a non-loopback address. It must stay editable.
    let mut legacy = saved.clone();
    legacy["settings"]["host"] = json!("0.0.0.0");
    std::fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();
    assert_eq!(read_gateway(&new_origin), legacy);
    let (code, repaired) = post(&client, &new_origin, "/api/gateway", saved);
    assert_eq!(code, 200);
    assert_eq!(read_gateway(&new_origin), repaired["saved"]);
    assert_eq!(repaired["saved"]["settings"], saved["settings"]);

    std::fs::write(&path, b"broken").unwrap();
    assert_eq!(post(&client, &new_origin, "/api/gateway", saved).0, 400);
    assert_eq!(std::fs::read(&path).unwrap(), b"broken");
}

#[test]
fn spawned_supplier_catalog_worker_uses_bearer_without_an_agent() {
    let root = tempfile::tempdir().unwrap();
    let (_panel, origin) = Panel::start(root.path(), None, None);
    let upstream = tiny_http::Server::http("127.0.0.1:0").unwrap();

    std::thread::scope(|scope| {
        let fixture = scope.spawn(|| {
            for _ in 0..2 {
                let call = upstream
                    .recv_timeout(Duration::from_secs(10))
                    .unwrap()
                    .unwrap();
                assert_eq!(call.url(), "/v1/models");
                assert!(call.headers().iter().any(|header| {
                    header.field.equiv("Authorization")
                        && header.value.as_str() == "Bearer synthetic-test-key"
                }));
                assert!(call.headers().iter().all(|header| {
                    !header.field.equiv("x-api-key") && !header.field.equiv("anthropic-version")
                }));
                call.respond(tiny_http::Response::from_string(
                    r#"{"data":[{"id":"fixture-model","context_length":200000}]}"#,
                ))
                .unwrap();
            }
        });
        for _ in 0..2 {
            let request = json!({
                "id":Uuid::new_v4(),
                "baseUrl":format!("http://{}", upstream.server_addr()),
                "keys":{"add":[{"id":Uuid::new_v4(), "secret":"synthetic-test-key"}]}
            });
            let (status, body) = post(&client(), &origin, "/api/models", &request);
            assert_eq!(status, 200, "{body}");
            assert_eq!(body["models"][0]["id"], "fixture-model");
            assert_eq!(body["models"][0]["upstreamContext"], 200000);
            assert_eq!(body["successfulKeys"], 1);
            assert_eq!(body["failures"], json!([]));
        }
        fixture.join().unwrap();
    });
    assert!(!root.path().join("anew").exists());
}

#[test]
fn real_model_workers_release_both_slots_on_timeout() {
    use std::io::{Read, Write};
    let root = tempfile::tempdir().unwrap();
    let (_panel, origin) = Panel::start(root.path(), Some(3_000), None);
    let upstream = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    upstream.set_nonblocking(true).unwrap();
    let input = json!({"id":Uuid::new_v4(), "baseUrl":format!("http://{}", upstream.local_addr().unwrap()),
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
    let fetch = || post(&client, &origin, "/api/models", &input);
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

fn availability_fixture() -> (tempfile::TempDir, std::fs::File, Value) {
    use std::fs::{self, OpenOptions};
    let root = tempfile::tempdir().unwrap();
    let directory = root.path().join("anew");
    fs::create_dir(&directory).unwrap();
    let revision = Uuid::new_v4();
    let config = json!({"agents":[{
        "profile":{"agent":"gpt", "name":"Lock fixture", "baseUrl":"https://fixture.invalid/v1", "models":[], "selected":[]},
        "keyIds":[], "enabled":false, "needsRestart":false, "revision":revision
    }]});
    fs::write(
        directory.join("agents.json"),
        serde_json::to_vec(&config).unwrap(),
    )
    .unwrap();
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(directory.join("agents.lock"))
        .unwrap();
    lock.lock().unwrap();
    (
        root,
        lock,
        json!({"agent":"gpt", "enabled":false, "revision":revision}),
    )
}

#[test]
fn real_write_workers_release_all_slots_after_waiting_for_a_lock() {
    let (root, lock, request) = availability_fixture();
    let (_panel, origin) = Panel::start(root.path(), None, Some(3_000));
    let client = client();
    let run = || post(&client, &origin, "/api/availability", &request);
    std::thread::scope(|scope| {
        let jobs: Vec<_> = (0..4).map(|_| scope.spawn(&run)).collect();
        for job in jobs {
            assert_eq!(
                job.join().unwrap(),
                (
                    400,
                    json!({"error":"配置操作超时，请重新读取配置以确认是否已保存"})
                )
            );
        }
    });
    drop(lock);
    let (status, reply) = run();
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["saved"]["revision"], request["revision"]);
    assert_eq!(reply["saved"]["enabled"], false);
}

#[cfg(windows)]
#[test]
fn stopping_the_panel_ends_a_worker_waiting_for_the_config_lock() {
    use std::{
        mem,
        os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
        time::Instant,
    };
    use windows_sys::Win32::{
        Foundation::WAIT_OBJECT_0,
        System::{
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
                TH32CS_SNAPPROCESS,
            },
            Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject},
        },
    };

    fn worker_of(parent: u32) -> Option<OwnedHandle> {
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        assert_ne!(
            snapshot,
            windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE
        );
        let snapshot = unsafe { OwnedHandle::from_raw_handle(snapshot) };
        let mut entry = PROCESSENTRY32W {
            dwSize: mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut ok = unsafe { Process32FirstW(snapshot.as_raw_handle(), &mut entry) };
        while ok != 0 {
            if entry.th32ParentProcessID == parent {
                let child = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, entry.th32ProcessID) };
                if !child.is_null() {
                    return Some(unsafe { OwnedHandle::from_raw_handle(child) });
                }
            }
            ok = unsafe { Process32NextW(snapshot.as_raw_handle(), &mut entry) };
        }
        None
    }

    let (root, _lock, request) = availability_fixture();
    let (mut panel, origin) = Panel::start(root.path(), None, None);
    let parent = panel.0.id();
    // Startup also uses a worker; wait for a request blocked on the lock to
    // remain pending before choosing its process handle.
    std::thread::scope(|scope| {
        let request = scope.spawn(|| {
            client()
                .post(format!("{origin}/api/availability"))
                .header("Origin", &origin)
                .header("Content-Type", "application/json")
                .send_json(&request)
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        let child = loop {
            if let Some(child) = worker_of(parent) {
                if unsafe { WaitForSingleObject(child.as_raw_handle(), 200) } != WAIT_OBJECT_0 {
                    break child;
                }
            }
            assert!(Instant::now() < deadline, "write worker did not start");
            std::thread::sleep(Duration::from_millis(10));
        };
        panel.0.kill().unwrap();
        panel.0.wait().unwrap();
        assert_eq!(
            unsafe { WaitForSingleObject(child.as_raw_handle(), 2_000) },
            WAIT_OBJECT_0
        );
        assert!(request.join().unwrap().is_err());
    });
}
