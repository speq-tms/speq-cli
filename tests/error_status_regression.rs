//! End-to-end cover for the `error` status (speq-tms/speq-docs#64).
//!
//! The unit tests pin the classification. What they cannot show is the thing a
//! developer actually reads: that one run containing both an unreachable
//! service and a wrong expectation reports them as two different things, in
//! `summary.json` and in Allure, and still exits non-zero.

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "speq-error-status-{name}-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("time")
            .as_nanos()
    ));
    fs::create_dir_all(&dir).expect("create scratch dir");
    dir
}

/// Answers 200 to everything. Reachable, so anything that goes wrong against it
/// is the answer being wrong, never the connection.
fn spawn_server(requests: usize) -> (String, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let handle = std::thread::spawn(move || {
        for stream in listener.incoming().take(requests) {
            let Ok(mut stream) = stream else { continue };
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let body = "{\"ok\":true}";
            let _ = stream.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            );
        }
    });
    (format!("http://127.0.0.1:{port}"), handle)
}

/// A port nothing is listening on: bind it, read the number, drop the listener.
fn closed_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    listener.local_addr().expect("addr").port()
}

fn write_project(root: &Path, base_url: &str, dead_port: u16) {
    fs::write(
        root.join("manifest.yaml"),
        "version: \"1\"\nproject: error-status\ndefaultEnvironment: ci\n\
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

    // Nothing is listening: the request never produces a response.
    fs::write(
        root.join("suites/unreachable.yaml"),
        format!(
            "id: error.unreachable\ntitle: the service is not running\nsteps:\n  \
             - type: api\n    name: probe a dead port\n    method: GET\n    \
             url: \"http://127.0.0.1:{dead_port}/orders\"\n    \
             assert:\n      - type: status\n        expected: 200\n"
        ),
    )
    .expect("unreachable test");

    // The service answers; the expectation is simply wrong.
    fs::write(
        root.join("suites/wrong_expectation.yaml"),
        "id: error.wrong-expectation\ntitle: the answer does not match\nsteps:\n  \
         - type: api\n    name: probe a live service\n    method: GET\n    url: /orders\n    \
         assert:\n      - type: status\n        expected: 418\n",
    )
    .expect("wrong expectation test");
}

fn speq(root: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_speq"))
        .args(args)
        .arg("--speq-root")
        .arg(root)
        .output()
        .expect("run speq binary")
}

fn read_json(path: &Path) -> serde_json::Value {
    serde_json::from_str(&fs::read_to_string(path).expect("read json")).expect("parse json")
}

#[test]
fn an_unreachable_service_is_an_error_and_a_wrong_answer_is_a_failure() {
    let (base_url, server) = spawn_server(1);
    let root = scratch("both");
    write_project(&root, &base_url, closed_port());

    let output = speq(&root, &["run", "--env", "ci", "--report", "all"]);
    let _ = server.join();

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    assert!(
        !output.status.success(),
        "a run containing an error must exit non-zero; stdout={stdout}"
    );

    let summary = read_json(&root.join("reports/results/summary.json"));
    let totals = &summary["totals"];
    assert_eq!(totals["error"], 1, "summary totals: {totals}");
    assert_eq!(totals["failed"], 1, "summary totals: {totals}");
    assert_eq!(totals["passed"], 0, "summary totals: {totals}");

    // The overall run status stays `failed` -- the results contract allows only
    // `passed` and `failed` there, and the distinction lives in the counters.
    assert_eq!(summary["status"], "failed");

    let mut by_id: Vec<(String, String)> = summary["tests"]
        .as_array()
        .expect("tests array")
        .iter()
        .map(|t| {
            (
                t["id"].as_str().unwrap_or_default().to_string(),
                t["status"].as_str().unwrap_or_default().to_string(),
            )
        })
        .collect();
    by_id.sort();
    assert_eq!(
        by_id,
        vec![
            ("error.unreachable".to_string(), "error".to_string()),
            ("error.wrong-expectation".to_string(), "failed".to_string()),
        ]
    );

    // Allure calls an unjudgeable test `broken`, which is where `error` belongs.
    let mut allure_statuses: Vec<String> = Vec::new();
    for entry in fs::read_dir(root.join("reports/allure")).expect("allure dir") {
        let path = entry.expect("dir entry").path();
        let name = path.file_name().unwrap_or_default().to_string_lossy().to_string();
        if !name.ends_with("-result.json") {
            continue;
        }
        allure_statuses.push(
            read_json(&path)["status"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
        );
    }
    allure_statuses.sort();
    assert_eq!(
        allure_statuses,
        vec!["broken".to_string(), "failed".to_string()],
        "the unreachable test must be broken, not failed"
    );
}
