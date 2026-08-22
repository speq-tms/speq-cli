//! End-to-end cover for the failure semantics (speq-tms/speq-docs#63).
//!
//! The unit tests pin each rule on its own. What they cannot show is the thing
//! the bug was actually about: that one real failure produces one finding in
//! the report a developer reads, that the requests behind it never went out,
//! and that cleanup ran anyway.

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "speq-failure-semantics-{name}-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("time")
            .as_nanos()
    ));
    fs::create_dir_all(&dir).expect("create scratch dir");
    dir
}

/// Answers 200 to everything and counts what it was asked for. Reachable, so a
/// step that does not pass against it did so because the answer was wrong --
/// never because the connection was.
struct Recorder {
    base_url: String,
    seen: Arc<std::sync::Mutex<Vec<String>>>,
    handle: std::thread::JoinHandle<()>,
}

fn spawn_recorder(requests: usize) -> Recorder {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = Arc::clone(&seen);
    let served = AtomicUsize::new(0);
    let handle = std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut buf = [0u8; 4096];
            let read = stream.read(&mut buf).unwrap_or(0);
            let head = String::from_utf8_lossy(&buf[..read]).to_string();
            if let Some(first) = head.lines().next() {
                sink.lock().expect("lock").push(first.to_string());
            }
            let body = "{\"id\":1}";
            let _ = stream.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            );
            if served.fetch_add(1, Ordering::SeqCst) + 1 >= requests {
                break;
            }
        }
    });
    Recorder {
        base_url: format!("http://127.0.0.1:{port}"),
        seen,
        handle,
    }
}

fn write_project(root: &Path, base_url: &str) {
    fs::write(
        root.join("manifest.yaml"),
        "version: \"1\"\nproject: failure-semantics\ndefaultEnvironment: ci\n\
         http:\n  timeoutMs: 3000\n  connectTimeoutMs: 2000\n",
    )
    .expect("manifest");

    fs::create_dir_all(root.join("environments")).expect("env dir");
    fs::write(
        root.join("environments/ci.yaml"),
        format!("name: ci\nbaseUrl: {base_url}\n"),
    )
    .expect("env file");

    fs::create_dir_all(root.join("suites")).expect("suites dir");

    // The precondition does not hold. The body must never run; cleanup must.
    fs::write(
        root.join("suites/setup_aborts.yaml"),
        "id: fail.setup-aborts\ntitle: a precondition that did not hold\nsetup:\n  \
         - type: api\n    name: seed\n    method: POST\n    url: /seed\n    \
         assert:\n      - type: status\n        expected: 201\n\
         steps:\n  \
         - type: api\n    name: the actual check\n    method: GET\n    url: /body\n\
         cleanup:\n  \
         - type: api\n    name: drop the fixture\n    method: DELETE\n    url: /teardown\n",
    )
    .expect("setup test");

    // A failure in the middle of a body ends it. The step after must not fly.
    fs::write(
        root.join("suites/body_aborts.yaml"),
        "id: fail.body-aborts\ntitle: one failure, one finding\nsteps:\n  \
         - type: api\n    name: first\n    method: GET\n    url: /first\n  \
         - type: api\n    name: middle\n    method: GET\n    url: /middle\n    \
         assert:\n      - type: status\n        expected: 418\n  \
         - type: api\n    name: last\n    method: GET\n    url: /last\n",
    )
    .expect("body test");

    // The author says this particular failure is not a reason to stop.
    fs::write(
        root.join("suites/tolerated.yaml"),
        "id: fail.tolerated\ntitle: a failure the author chose to tolerate\nsteps:\n  \
         - type: api\n    name: optional probe\n    method: GET\n    url: /optional\n    \
         continueOnError: true\n    \
         assert:\n      - type: status\n        expected: 418\n  \
         - type: api\n    name: the step that still matters\n    method: GET\n    url: /matters\n",
    )
    .expect("tolerated test");

    // Teardown is best effort: a failing cleanup step must not strand the rest.
    fs::write(
        root.join("suites/cleanup_is_best_effort.yaml"),
        "id: fail.cleanup-best-effort\ntitle: teardown does not give up halfway\nsteps:\n  \
         - type: api\n    name: nothing to see\n    method: GET\n    url: /noop\n\
         cleanup:\n  \
         - type: api\n    name: first teardown\n    method: DELETE\n    url: /first-teardown\n    \
         assert:\n      - type: status\n        expected: 418\n  \
         - type: api\n    name: second teardown\n    method: DELETE\n    url: /second-teardown\n",
    )
    .expect("cleanup test");
}

fn read_json(path: &Path) -> serde_json::Value {
    serde_json::from_str(&fs::read_to_string(path).expect("read json")).expect("parse json")
}

/// Every Allure step of every test, as (name, status).
fn allure_steps(allure_dir: &Path) -> Vec<(String, String)> {
    let mut steps = Vec::new();
    for entry in fs::read_dir(allure_dir).expect("allure dir") {
        let path = entry.expect("dir entry").path();
        let name = path.file_name().unwrap_or_default().to_string_lossy().to_string();
        if !name.ends_with("-result.json") {
            continue;
        }
        let doc = read_json(&path);
        for group in ["steps"] {
            for step in doc[group].as_array().unwrap_or(&Vec::new()) {
                steps.push((
                    step["name"].as_str().unwrap_or_default().to_string(),
                    step["status"].as_str().unwrap_or_default().to_string(),
                ));
            }
        }
    }
    steps.sort();
    steps
}

#[test]
fn one_failure_produces_one_finding_and_cleanup_still_runs() {
    // 1 setup + 1 teardown, 2 of the aborted body, 2 tolerated, 1 + 2 cleanup.
    let recorder = spawn_recorder(9);
    let root = scratch("all");
    write_project(&root, &recorder.base_url);

    let output = Command::new(env!("CARGO_BIN_EXE_speq"))
        .args(["run", "--env", "ci", "--report", "all"])
        .arg("--speq-root")
        .arg(&root)
        .output()
        .expect("run speq binary");
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    assert!(
        !output.status.success(),
        "every one of the four tests contains a failure, so the run must exit non-zero; stdout={stdout}"
    );

    let summary = read_json(&root.join("reports/results/summary.json"));
    let totals = &summary["totals"];
    // All four fail, including the last: tolerating a failure and letting
    // teardown finish are both about which *steps* still run. Neither hides the
    // failure itself.
    assert_eq!(totals["failed"], 4, "summary totals: {totals}");
    assert_eq!(totals["passed"], 0, "summary totals: {totals}");
    assert_eq!(
        totals["skippedSteps"], 2,
        "one step behind the failed setup, one behind the failed body step: {totals}"
    );

    let requests = recorder.seen.lock().expect("lock").clone();
    drop(recorder.handle);

    // The point of the whole issue: the steps behind a failure never flew.
    assert!(
        !requests.iter().any(|r| r.contains("/body")),
        "the body ran even though its precondition failed: {requests:?}"
    );
    assert!(
        !requests.iter().any(|r| r.contains("/last")),
        "the step after a failure still went out: {requests:?}"
    );

    // ... and the ones that must fly, did.
    for expected in [
        "/teardown",
        "/matters",
        "/first-teardown",
        "/second-teardown",
    ] {
        assert!(
            requests.iter().any(|r| r.contains(expected)),
            "{expected} never ran: {requests:?}"
        );
    }

    let steps = allure_steps(&root.join("reports/allure"));
    let skipped: Vec<&String> = steps
        .iter()
        .filter(|(_, status)| status == "skipped")
        .map(|(name, _)| name)
        .collect();
    assert_eq!(
        skipped,
        vec!["last", "the actual check"],
        "exactly the two steps behind a failure are reported skipped: {steps:?}"
    );
}
