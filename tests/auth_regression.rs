//! End-to-end cover for the `auth` block (speq-tms/speq-docs#61).
//!
//! The unit tests pin each scheme and the cache on their own. What only a whole
//! run can show is the part the issue was actually about: that a protected API
//! is testable without a token ever touching the repository, that the run buys
//! one token and not one per step, that a 401 buys exactly one more, and that
//! none of it can be read back out of the report afterwards.

use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

const CLIENT_SECRET: &str = "cs-9f3a7c1e-not-in-the-repo";
const BEARER_TOKEN: &str = "bt-4d21b8e0-not-in-the-repo";

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "speq-auth-{name}-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("time")
            .as_nanos()
    ));
    fs::create_dir_all(&dir).expect("create scratch dir");
    dir
}

#[derive(Debug, Clone)]
struct Seen {
    line: String,
    authorization: Option<String>,
}

/// A stub identity provider and the API behind it.
///
/// `POST /token` issues `tok-1`, `tok-2`, ... in order. `GET /protected`
/// refuses `tok-1` with a 401 — a token revoked before its advertised expiry,
/// which is the case the refresh path exists for — and accepts anything later.
struct Idp {
    base_url: String,
    seen: Arc<Mutex<Vec<Seen>>>,
}

/// `token_status` is the status the token endpoint answers with; a non-2xx one
/// stands in for wrong credentials.
fn spawn_idp(requests: usize, token_status: u16) -> Idp {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&seen);

    std::thread::spawn(move || {
        let mut issued = 0usize;
        let mut served = 0usize;
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let head = read_request(&mut stream);
            let line = head.lines().next().unwrap_or_default().to_string();
            let authorization = header_of(&head, "authorization");
            sink.lock().expect("lock").push(Seen {
                line: line.clone(),
                authorization: authorization.clone(),
            });

            let (status, body) = if line.starts_with("POST /token") {
                if token_status >= 300 {
                    (token_status, r#"{"error":"invalid_client"}"#.to_string())
                } else {
                    issued += 1;
                    (
                        200,
                        format!(
                            r#"{{"access_token":"tok-{issued}","token_type":"Bearer","expires_in":3600}}"#
                        ),
                    )
                }
            } else if line.starts_with("GET /protected") {
                match authorization.as_deref() {
                    Some("Bearer tok-1") => (401, r#"{"error":"token revoked"}"#.to_string()),
                    Some(_) => (200, r#"{"ok":true}"#.to_string()),
                    None => (401, r#"{"error":"no credentials"}"#.to_string()),
                }
            } else {
                (200, r#"{"ok":true}"#.to_string())
            };

            let _ = stream.write_all(
                format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            );
            served += 1;
            if served >= requests {
                break;
            }
        }
    });

    Idp {
        base_url: format!("http://127.0.0.1:{port}"),
        seen,
    }
}

/// Reads one request whole: the head, and the body the `Content-Length`
/// promises. A form body split across packets would otherwise be half-read.
fn read_request(stream: &mut std::net::TcpStream) -> String {
    let mut raw: Vec<u8> = Vec::new();
    let mut buf = [0u8; 2048];
    loop {
        let read = stream.read(&mut buf).unwrap_or(0);
        if read == 0 {
            break;
        }
        raw.extend_from_slice(&buf[..read]);
        let text = String::from_utf8_lossy(&raw).to_string();
        let Some(head_end) = text.find("\r\n\r\n") else {
            continue;
        };
        let length: usize = header_of(&text, "content-length")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        if raw.len() >= head_end + 4 + length {
            break;
        }
    }
    String::from_utf8_lossy(&raw).to_string()
}

fn header_of(head: &str, name: &str) -> Option<String> {
    head.lines()
        .take_while(|l| !l.is_empty())
        .find_map(|line| {
            let (key, value) = line.split_once(':')?;
            (key.trim().eq_ignore_ascii_case(name)).then(|| value.trim().to_string())
        })
}

fn write_project(root: &Path, base_url: &str) {
    fs::write(
        root.join("manifest.yaml"),
        "version: \"1\"\nproject: auth\ndefaultEnvironment: ci\n\
         http:\n  timeoutMs: 5000\n  connectTimeoutMs: 3000\n",
    )
    .expect("manifest");

    // Not one credential is written here: the file names environment variables
    // and the token endpoint. This is the whole point of the block.
    fs::create_dir_all(root.join("environments")).expect("env dir");
    fs::write(
        root.join("environments/ci.yaml"),
        format!(
            "name: ci\nbaseUrl: {base_url}\nauth:\n  type: oauth2\n  \
             tokenUrl: {base_url}/token\n  clientId: ${{SPEQ_TEST_CLIENT_ID}}\n  \
             clientSecret: ${{SPEQ_TEST_CLIENT_SECRET}}\n  scopes: [orders.read]\n"
        ),
    )
    .expect("env file");

    fs::create_dir_all(root.join("suites")).expect("suites dir");

    // Two steps, one token: the second must not buy its own.
    fs::write(
        root.join("suites/protected.yaml"),
        "id: auth.protected\ntitle: the API behind the token\ntags: [auth]\nsteps:\n\
         \x20 - type: api\n    name: read it\n    method: GET\n    url: /protected\n\
         \x20   assert:\n      - type: status\n        expected: 200\n\
         \x20 - type: api\n    name: read it again\n    method: GET\n    url: /protected\n\
         \x20   assert:\n      - type: status\n        expected: 200\n",
    )
    .expect("protected suite");

    // A public probe opts out. Sending it credentials would be the bug.
    fs::write(
        root.join("suites/public.yaml"),
        "id: auth.public\ntitle: the probe that must stay anonymous\ntags: [auth]\nsteps:\n\
         \x20 - type: api\n    name: probe\n    method: GET\n    url: /public\n\
         \x20   auth: none\n    assert:\n      - type: status\n        expected: 200\n",
    )
    .expect("public suite");

    // A suite narrowing the environment to a static token of its own.
    fs::create_dir_all(root.join("suites/bearer")).expect("bearer dir");
    fs::write(
        root.join("suites/bearer/init.yaml"),
        "suite:\n  auth:\n    type: bearer\n    token: ${SPEQ_TEST_BEARER}\n",
    )
    .expect("bearer init");
    fs::write(
        root.join("suites/bearer/echo.yaml"),
        "id: auth.bearer\ntitle: a suite with credentials of its own\ntags: [auth]\nsteps:\n\
         \x20 - type: api\n    name: echo\n    method: GET\n    url: /echo\n\
         \x20   assert:\n      - type: status\n        expected: 200\n",
    )
    .expect("bearer suite");
}

fn run_speq(root: &Path) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_speq"))
        .args(["run", "--env", "ci", "--report", "all"])
        .arg("--speq-root")
        .arg(root)
        .env("SPEQ_TEST_CLIENT_ID", "speq-examples")
        .env("SPEQ_TEST_CLIENT_SECRET", CLIENT_SECRET)
        .env("SPEQ_TEST_BEARER", BEARER_TOKEN)
        .output()
        .expect("run speq binary")
}

fn read_json(path: &Path) -> serde_json::Value {
    let raw = fs::read_to_string(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    serde_json::from_str(&raw).unwrap_or_else(|e| panic!("parse {}: {e}", path.display()))
}

/// Every byte the run wrote for a human to read.
fn everything_written(root: &Path) -> String {
    let mut all = fs::read_to_string(root.join("reports/results/summary.json")).unwrap_or_default();
    let allure = root.join("reports/allure");
    for entry in fs::read_dir(&allure).expect("allure dir").flatten() {
        all.push_str(&fs::read_to_string(entry.path()).unwrap_or_default());
    }
    all
}

#[test]
fn a_run_buys_one_token_presents_it_everywhere_and_leaks_none_of_it() {
    // token, 401, token again, 200, the cached second read, the public probe,
    // the bearer suite.
    let idp = spawn_idp(7, 200);
    let root = scratch("happy");
    write_project(&root, &idp.base_url);

    let output = run_speq(&root);
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    assert!(
        output.status.success(),
        "every test authenticates and passes; stdout={stdout} stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );

    let summary = read_json(&root.join("reports/results/summary.json"));
    assert_eq!(summary["totals"]["passed"], 3, "totals: {}", summary["totals"]);
    assert_eq!(summary["totals"]["failed"], 0, "totals: {}", summary["totals"]);

    let seen = idp.seen.lock().expect("lock").clone();
    let token_requests = seen.iter().filter(|s| s.line.starts_with("POST /token")).count();
    assert_eq!(
        token_requests, 2,
        "one token for the run and exactly one more to answer the 401, not one per step: {seen:#?}"
    );

    let protected: Vec<Option<String>> = seen
        .iter()
        .filter(|s| s.line.starts_with("GET /protected"))
        .map(|s| s.authorization.clone())
        .collect();
    assert_eq!(
        protected,
        vec![
            Some("Bearer tok-1".to_string()),
            Some("Bearer tok-2".to_string()),
            Some("Bearer tok-2".to_string()),
        ],
        "the revoked token is replaced once and the replacement is then reused: {seen:#?}"
    );

    let public = seen
        .iter()
        .find(|s| s.line.starts_with("GET /public"))
        .expect("the probe ran");
    assert_eq!(
        public.authorization, None,
        "'auth: none' means the request goes out bare, not with the inherited token"
    );

    let echo = seen
        .iter()
        .find(|s| s.line.starts_with("GET /echo"))
        .expect("the bearer suite ran");
    assert_eq!(
        echo.authorization.as_deref(),
        Some(format!("Bearer {BEARER_TOKEN}").as_str()),
        "a suite's own credentials replace the environment's"
    );

    // The other half of the promise: none of it can be read back out.
    let written = everything_written(&root);
    for secret in [CLIENT_SECRET, BEARER_TOKEN, "tok-1", "tok-2"] {
        assert!(
            !written.contains(secret),
            "'{secret}' reached a report; a credential must not survive the run"
        );
    }
    assert!(
        written.contains("Authorization"),
        "the header is still reported — redacted, not dropped, so a reader can \
         see that credentials were sent"
    );
}

#[test]
fn credentials_the_idp_rejects_error_the_step_and_name_the_block_to_fix() {
    // The rejected token request, plus the bearer suite and the public probe,
    // which never ask the token endpoint for anything and pass regardless.
    let idp = spawn_idp(3, 401);
    let root = scratch("bad-credentials");
    write_project(&root, &idp.base_url);

    let output = run_speq(&root);
    assert!(
        !output.status.success(),
        "a run that cannot authenticate must not report success"
    );

    let summary = read_json(&root.join("reports/results/summary.json"));
    let totals = &summary["totals"];
    // `error`, not `failed`: the service never got the chance to answer wrongly.
    // Only the two oauth2 tests are affected — the bearer suite and the public
    // probe never touch the token endpoint.
    assert_eq!(totals["error"], 1, "totals: {totals}");
    assert_eq!(totals["passed"], 2, "totals: {totals}");

    let by_id: HashMap<&str, &serde_json::Value> = summary["tests"]
        .as_array()
        .expect("tests")
        .iter()
        .map(|t| (t["id"].as_str().unwrap_or_default(), t))
        .collect();
    let failing = by_id["auth.protected"];
    assert_eq!(failing["status"], "error");
    let message = failing["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("auth_error:"),
        "an assertion failure and a credential problem must not read alike: {message}"
    );
    assert!(
        message.contains("environment 'ci'"),
        "the message has to name the block to go and fix: {message}"
    );
    assert!(
        !everything_written(&root).contains(CLIENT_SECRET),
        "a rejected secret is still a secret"
    );
}
