//! Process-level tests against a local scanner control-server fixture.
#![cfg(unix)]

use std::{
    fs,
    io::{BufRead, BufReader},
    path::PathBuf,
    process::{Child, Command, ExitStatus, Stdio},
    thread,
    time::{Duration, Instant},
};

const SERVER: &str = r#"
import http.server, json, pathlib, ssl, sys, time
marker, mode, cert, key = sys.argv[1:]
class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args): pass
    def do_GET(self):
        if mode == 'upload-reject' and self.path.startswith('/api/task/current') and not pathlib.Path(marker).with_name('task-failure').exists():
            body = json.dumps({'task_id': '019c0000-0000-7000-8000-000000000003',
                'task_target': ['192.0.2.1'], 'task_port': '80', 'lease_ttl_ms': 90000}).encode()
            self.send_response(200); self.send_header('Content-Length', str(len(body)))
            self.end_headers(); self.wfile.write(body); return
        self.send_response(204); self.end_headers()
    def do_POST(self):
        payload = self.rfile.read(int(self.headers.get('Content-Length', '0')))
        if self.path == '/api/scanner/heartbeat':
            path = pathlib.Path(marker)
            count = int(path.read_text() or '0') + 1 if path.exists() else 1
            path.write_text(str(count))
            if mode == 'storage':
                deadline = time.monotonic() + 12
                while not path.with_name('continue').exists() and time.monotonic() < deadline:
                    time.sleep(0.01)
            if mode == 'truncate' and count == 1:
                self.send_response(200)
                self.send_header('Content-Length', '100')
                self.end_headers()
                self.wfile.write(b'{')
                self.close_connection = True
                return
            status = 401 if mode == 'reject' else 200
            response = {'command': None, 'lease': None}
            if mode == 'diagnostics-http':
                response['diagnostics_enabled'] = True
                response['diagnostic_requests'] = [{
                    'job_id': '019c0000-0000-7000-8000-000000000002',
                    'type': 'list_logs', 'protocol_version': 1, 'source_file_ids': [],
                    'expires_at': time.strftime('%Y-%m-%dT%H:%M:%SZ', time.gmtime(time.time() + 60)),
                }]
            body = json.dumps(response).encode()
        elif mode == 'upload-reject' and self.path == '/api/scanner/result':
            path = pathlib.Path(marker).with_name('upload-attempts')
            path.write_text(str(int(path.read_text()) + 1 if path.exists() else 1))
            status, body = 400, b'{"code":"bad_request"}'
        elif mode == 'upload-reject' and self.path == '/api/scanner/task/fail':
            path = pathlib.Path(marker).with_name('failure-attempts')
            count = int(path.read_text()) + 1 if path.exists() else 1
            path.write_text(str(count))
            if count == 1:
                status, body = 503, b'{}'
            else:
                pathlib.Path(marker).with_name('task-failure').write_bytes(payload)
                status, body = 200, b'{}'
        elif self.path == '/api/scanner/diagnostics/events':
            confirmed = [event['fields']['event_id'] for event in json.loads(payload)['events']]
            status, body = 200, json.dumps({'confirmed': confirmed}).encode()
        elif self.path == '/api/scanner/diagnostics/manifest':
            manifest = pathlib.Path(marker).with_name('diagnostics-manifest')
            temporary = manifest.with_suffix('.tmp')
            temporary.write_bytes(payload)
            temporary.replace(manifest)
            status, body = 200, b'{}'
        else:
            status, body = 200, b'{}'
        self.send_response(status)
        self.send_header('Content-Length', str(len(body)))
        self.end_headers()
        self.wfile.write(body)
server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), Handler)
if mode != 'diagnostics-http':
    ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    ctx.load_cert_chain(cert, key)
    server.socket = ctx.wrap_socket(server.socket, server_side=True)
print(server.server_address[1], flush=True)
server.serve_forever()
"#;

struct Fixture {
    root: PathBuf,
    server: Child,
    scanner: Child,
    port: u16,
}

impl Fixture {
    fn start(mode: &str) -> Self {
        let root = std::env::temp_dir().join(format!("scanner-exit-{}", uuid::Uuid::now_v7()));
        fs::create_dir(&root).unwrap();
        let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("src/scan/engines/encrypted_dns_fixtures");
        let mut server = Command::new("python3")
            .arg("-u")
            .arg("-c")
            .arg(SERVER)
            .arg(root.join("heartbeat"))
            .arg(mode)
            .arg(fixtures.join("server.pem"))
            .arg(fixtures.join("server.key"))
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("python3 is required for the local HTTPS fixture");
        let mut port = String::new();
        BufReader::new(server.stdout.take().unwrap())
            .read_line(&mut port)
            .unwrap();
        let port: u16 = port.trim().parse().expect("fixture did not start");
        let scheme = if mode == "diagnostics-http" {
            "http"
        } else {
            "https"
        };
        // Keep this fixture independent of deployment examples: Docker builds
        // replace config.toml with their own public defaults before testing.
        let config = format!(
            r#"[scanner]
c_server = "127.0.0.1"
c_port = {port}
server_scheme = "{scheme}"
rate = 1000
verify_tls = false
scanner_path = "/bin/true"
scanner_id = "019c0000-0000-7000-8000-000000000001"
runtime_token = "fixture-token"
reconnect_initial_delay_seconds = 1
reconnect_max_delay_seconds = 1
active_task_reconnect_max_delay_seconds = 1
heartbeat_interval_seconds = 5

[network]
ipv4_enabled = false
ipv6_enabled = false

[service_detection]
enabled = false

[dns]
enabled = false

[nuclei]
enabled = false

[upload]
endpoint = "{scheme}://127.0.0.1:{port}/api/scanner/result"
"#
        );
        fs::write(root.join("config.toml"), config).unwrap();
        if mode == "upload-reject" {
            fs::write(
                root.join("scanner-state.json"),
                serde_json::json!({
                    "task_id":"019c0000-0000-7000-8000-000000000003",
                    "upload_id":"019c0000-0000-7000-8000-000000000004",
                    "next_batch_index":0,
                    "observations":[{"kind":"port","ip":"192.0.2.1","port":80,
                        "protocol":"tcp","state":"open","source":"fixture","observed_at":1}]
                })
                .to_string(),
            )
            .unwrap();
        }
        let log = fs::File::create(root.join("process.log")).unwrap();
        let scanner = Command::new(env!("CARGO_BIN_EXE_scanner-rs"))
            .current_dir(&root)
            .arg("--config")
            .arg(root.join("config.toml"))
            .env("NO_PROXY", "127.0.0.1,localhost")
            .env("no_proxy", "127.0.0.1,localhost")
            .stdout(Stdio::from(log.try_clone().unwrap()))
            .stderr(Stdio::from(log))
            .spawn()
            .unwrap();
        Self {
            root,
            server,
            scanner,
            port,
        }
    }

    fn wait_for_heartbeat(&mut self) {
        self.wait_for_heartbeats(1);
    }

    fn wait_for_heartbeats(&mut self, expected: u32) {
        let deadline = Instant::now() + Duration::from_secs(15);
        while fs::read_to_string(self.root.join("heartbeat"))
            .ok()
            .and_then(|value| value.parse::<u32>().ok())
            .unwrap_or(0)
            < expected
        {
            assert!(
                self.scanner.try_wait().unwrap().is_none(),
                "scanner exited before heartbeat: {}",
                self.log()
            );
            assert!(
                Instant::now() < deadline,
                "heartbeat timed out: {}",
                self.log()
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn wait(&mut self) -> ExitStatus {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(status) = self.scanner.try_wait().unwrap() {
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "scanner did not exit: {}",
                self.log()
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn log(&self) -> String {
        fs::read_to_string(self.root.join("process.log")).unwrap_or_default()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.scanner.kill();
        let _ = self.scanner.wait();
        let _ = self.server.kill();
        let _ = self.server.wait();
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn rejected_upload_is_archived_and_reports_failure_without_restarting() {
    let mut fixture = Fixture::start("upload-reject");
    fixture.wait_for_heartbeats(2);
    let db = rusqlite::Connection::open(fixture.root.join("scanner-state.sqlite3")).unwrap();
    let archived: Vec<u8> = db
        .query_row(
            "SELECT payload FROM upload_archive WHERE reason='invalid_result_payload'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let archived: serde_json::Value = serde_json::from_slice(&archived).unwrap();
    assert_eq!(archived["observations"][0]["ip"], "192.0.2.1");
    assert_eq!(archived["next_batch_index"], 0);
    let pending: i64 = db
        .query_row("SELECT COUNT(*) FROM pending_upload", [], |r| r.get(0))
        .unwrap();
    assert_eq!(pending, 0);
    let failure: serde_json::Value =
        serde_json::from_slice(&fs::read(fixture.root.join("task-failure")).unwrap()).unwrap();
    assert_eq!(failure["retryable"], false);
    assert_eq!(
        fs::read_to_string(fixture.root.join("failure-attempts")).unwrap(),
        "2"
    );
    assert_eq!(
        fs::read_to_string(fixture.root.join("upload-attempts")).unwrap(),
        "1"
    );
    assert!(
        fixture.scanner.try_wait().unwrap().is_none(),
        "{}",
        fixture.log()
    );
    assert_eq!(
        unsafe { libc::kill(fixture.scanner.id() as i32, libc::SIGINT) },
        0
    );
    assert!(fixture.wait().success(), "{}", fixture.log());

    // A later ordinary restart must not resurrect the quarantined batch.
    let log = fs::OpenOptions::new()
        .append(true)
        .open(fixture.root.join("process.log"))
        .unwrap();
    fixture.scanner = Command::new(env!("CARGO_BIN_EXE_scanner-rs"))
        .current_dir(&fixture.root)
        .arg("--config")
        .arg(fixture.root.join("config.toml"))
        .env("NO_PROXY", "127.0.0.1,localhost")
        .env("no_proxy", "127.0.0.1,localhost")
        .stdout(Stdio::from(log.try_clone().unwrap()))
        .stderr(Stdio::from(log))
        .spawn()
        .unwrap();
    fixture.wait_for_heartbeats(5);
    assert_eq!(
        fs::read_to_string(fixture.root.join("upload-attempts")).unwrap(),
        "1"
    );
    assert!(
        fixture.scanner.try_wait().unwrap().is_none(),
        "{}",
        fixture.log()
    );
}

#[test]
fn heartbeat_auth_rejection_exits_with_failure() {
    let mut fixture = Fixture::start("reject");
    fixture.wait_for_heartbeat();
    let status = fixture.wait();
    assert!(
        !status.success(),
        "heartbeat rejection must fail the process: {}",
        fixture.log()
    );
}

#[test]
fn sigint_exits_successfully() {
    let mut fixture = Fixture::start("accept");
    fixture.wait_for_heartbeat();
    // The fixture has observed a real heartbeat, so the signal handler is installed.
    assert_eq!(
        unsafe { libc::kill(fixture.scanner.id() as i32, libc::SIGINT) },
        0
    );
    let status = fixture.wait();
    assert!(
        status.success(),
        "SIGINT should shut down cleanly: {}",
        fixture.log()
    );
}

#[test]
fn truncated_heartbeat_retries_and_scanner_stays_running() {
    let mut fixture = Fixture::start("truncate");
    fixture.wait_for_heartbeats(2);
    assert!(
        fixture.scanner.try_wait().unwrap().is_none(),
        "scanner stopped instead of retrying: {}",
        fixture.log()
    );
    assert_eq!(
        unsafe { libc::kill(fixture.scanner.id() as i32, libc::SIGINT) },
        0
    );
    assert!(
        fixture.wait().success(),
        "scanner did not shut down cleanly after retry: {}",
        fixture.log()
    );
}

#[test]
fn runtime_storage_failure_exits_with_failure() {
    let mut fixture = Fixture::start("storage");
    fixture.wait_for_heartbeat();
    let db = rusqlite::Connection::open(fixture.root.join("scanner-state.sqlite3")).unwrap();
    db.execute("DROP TABLE scan_retry", []).unwrap();
    drop(db);
    fs::write(fixture.root.join("continue"), "").unwrap();
    let status = fixture.wait();
    let log = fixture.log();
    assert!(
        log.contains("failed to load recovery failure report"),
        "unexpected failure path: {log}"
    );
    assert!(
        !status.success(),
        "storage failure must fail the process: {log}"
    );
}

#[test]
fn local_http_diagnostics_delivers_pending_events_and_log_manifests() {
    let mut fixture = Fixture::start("diagnostics-http");
    fixture.wait_for_heartbeat();

    // Simulate a queued event from HTTPS on the same address before a switch to HTTP.
    let db =
        rusqlite::Connection::open(fixture.root.join("scanner-state.diagnostics.sqlite3")).unwrap();
    db.busy_timeout(Duration::from_secs(3)).unwrap();
    let scope = format!(
        "https://127.0.0.1:{}|019c0000-0000-7000-8000-000000000001",
        fixture.port
    );
    let event_id = uuid::Uuid::now_v7().to_string();
    let payload = serde_json::json!({"level": "ERROR", "fields": {"event_id": event_id}});
    db.execute(
        "INSERT INTO outbox(scope,id,payload,level) VALUES(?1,?2,?3,'ERROR')",
        rusqlite::params![scope, event_id, payload.to_string()],
    )
    .unwrap();

    let manifest = fixture.root.join("diagnostics-manifest");
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let pending: bool = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM outbox WHERE scope=?1 AND id=?2)",
                rusqlite::params![scope, event_id],
                |row| row.get(0),
            )
            .unwrap();
        if !pending && manifest.is_file() {
            break;
        }
        assert!(
            Instant::now() < deadline && fixture.scanner.try_wait().unwrap().is_none(),
            "diagnostics did not send the stored event and manifest over HTTP: {}",
            fixture.log()
        );
        thread::sleep(Duration::from_millis(20));
    }
    let manifest: serde_json::Value = serde_json::from_slice(&fs::read(manifest).unwrap()).unwrap();
    assert_eq!(manifest["job_id"], "019c0000-0000-7000-8000-000000000002");
    assert_eq!(
        unsafe { libc::kill(fixture.scanner.id() as i32, libc::SIGINT) },
        0
    );
    assert!(fixture.wait().success(), "{}", fixture.log());
}
