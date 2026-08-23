use crate::auth::{AuthSpec, EffectiveAuth};
use crate::cli::discovery::discover_speq_root;
use crate::cli::files::{collect_suite_init_files, collect_yaml_files, relative_unix};
use crate::coverage::{compute_coverage, load_openapi_endpoints, CoverageReport};
use crate::manifest::{read_manifest, HttpConfig, Manifest};
use crate::parser::{
    parse_and_validate_suite_init, parse_and_validate_test, ImportSpec, Step, SuiteInitSpec, TestSpec,
};
use crate::runner::{
    build_http_runtime, run_test, worse_status, HttpRuntime, RuntimePaths, StepRunResult,
    TestRunResult, STATUS_ERROR, STATUS_FAILED, STATUS_PENDING, STATUS_SKIPPED,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone)]
pub enum ReportMode {
    All,
    Summary,
    Allure,
}

#[derive(Debug, Clone)]
pub struct RunOptions {
    pub speq_root_override: Option<String>,
    pub env_name: Option<String>,
    pub test_path: Option<String>,
    pub suite_path: Option<String>,
    pub tags: Vec<String>,
    pub report_mode: ReportMode,
    pub summary_output: Option<String>,
    /// CLI flag: --coverage (enables coverage even if not set in manifest)
    pub coverage_enabled: bool,
    /// CLI flag: --openapi <path> (overrides manifest coverage.openapi)
    pub openapi_path: Option<String>,
}

#[derive(Debug, Deserialize)]
struct EnvYaml {
    #[serde(default, rename = "baseUrl")]
    base_url: Option<String>,
    /// Headers sent on every request of the run; a step's own header of the
    /// same name wins.
    #[serde(default)]
    headers: BTreeMap<String, String>,
    /// Transport policy narrowing the manifest's `http` block.
    #[serde(default)]
    http: Option<HttpConfig>,
    /// Credentials for every request of the run. Declared here and not among
    /// the variables below, which is why the field has to be named: `extra`
    /// would otherwise swallow it and turn a credential into a template value.
    #[serde(default)]
    auth: Option<AuthSpec>,
    #[serde(flatten)]
    extra: BTreeMap<String, serde_yaml::Value>,
}

/// Everything the selected environment file contributes to a run.
struct EnvConfig {
    base_url: String,
    headers: BTreeMap<String, String>,
    vars: BTreeMap<String, serde_json::Value>,
    http: Option<HttpConfig>,    auth: Option<AuthSpec>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SummaryTestRecord {
    pub id: String,
    pub status: String,
    pub duration_ms: u128,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SummaryTotals {
    pub passed: usize,
    pub failed: usize,
    pub total: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<usize>,
    /// Steps that never ran because something before them did not pass. This
    /// counts *steps*, not tests — every other field here counts tests — so it
    /// is named for what it counts and changes nothing about `passed`/`failed`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skipped_steps: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SummaryReport {
    pub status: String,
    pub started_at_ms: u128,
    pub duration_ms: u128,
    pub totals: SummaryTotals,
    pub tests: Vec<SummaryTestRecord>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coverage: Option<CoverageReport>,
}

#[derive(Debug, Clone)]
struct SuiteExecutionContext {
    suite_key: String,
    /// Credentials the nearest enclosing suite declared, if any.
    suite_auth: Option<AuthSpec>,
    suite_variables: BTreeMap<String, serde_json::Value>,
    suite_imports: Vec<ImportSpec>,
    before_all: Vec<Step>,
    before_each: Vec<Step>,
    after_each: Vec<Step>,
    after_all: Vec<Step>,
}

#[derive(Debug, Clone)]
struct HookExecutionResult {
    status: String,
    message: String,
    steps: Vec<StepRunResult>,
}

/// True when a hook's outcome stops the test it guards. A hook that could not
/// reach the service (`error`) blocks just as surely as one whose assertion did
/// not hold (`failed`).
fn hook_blocked(status: &str) -> bool {
    status == STATUS_FAILED || status == STATUS_ERROR
}

/// Allure has its own vocabulary. A test whose expectation was not met is
/// `failed`; one that could not be judged at all is `broken`. That is the same
/// line `error` draws, so map it there rather than filing a runtime fault as an
/// assertion failure.
fn allure_status(status: &str) -> &str {
    match status {
        // Allure has one word for "did not run" and SPEQ has two: `pending`
        // (not written yet) and `skipped` (something before it went wrong).
        // Both land on `skipped`; the step's message keeps them apart.
        STATUS_PENDING | STATUS_SKIPPED => "skipped",
        STATUS_ERROR => "broken",
        other => other,
    }
}

fn now_ms() -> Result<u128, String> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|x| x.as_millis())
        .map_err(|e| format!("internal: failed to read time: {e}"))
}

pub fn parse_tags_csv(input: &str) -> Vec<String> {
    input
        .split(',')
        .map(|x| x.trim().to_string())
        .filter(|x| !x.is_empty())
        .collect()
}

pub fn matches_tag_filter(test_tags: &[String], filter_tags: &[String]) -> bool {
    if filter_tags.is_empty() {
        return true;
    }
    test_tags
        .iter()
        .any(|tag| filter_tags.iter().any(|f| f == tag))
}

pub fn resolve_report_mode(raw: Option<String>) -> Result<ReportMode, String> {
    match raw.as_deref() {
        None => Ok(ReportMode::Allure),
        Some("all") => Ok(ReportMode::All),
        Some("summary") => Ok(ReportMode::Summary),
        Some("allure") => Ok(ReportMode::Allure),
        Some(other) => Err(format!(
            "unsupported report mode '{}', expected all|summary|allure",
            other
        )),
    }
}

fn read_env_config(
    speq_root: &Path,
    manifest: &Manifest,
    env_name: &str,
) -> Result<EnvConfig, String> {
    let env_path = speq_root
        .join(manifest.environments_dir_or_default())
        .join(format!("{}.yaml", env_name));
    let content = fs::read_to_string(&env_path)
        .map_err(|e| format!("failed to read env file {}: {e}", env_path.display()))?;
    let env_label = env_path.display().to_string();
    let parsed = crate::secrets::parse_and_resolve::<EnvYaml, _>(&content, &env_label, |e| {
        format!("invalid env yaml {}: {e}", env_path.display())
    })?;

    let base_url = parsed.base_url.unwrap_or_default();
    let mut vars = BTreeMap::new();
    for (k, v) in parsed.extra {
        let json_value = serde_json::to_value(v).unwrap_or(serde_json::Value::Null);
        vars.insert(k, json_value);
    }
    vars.insert("baseUrl".to_string(), serde_json::Value::String(base_url.clone()));
    if let Some(http) = &parsed.http {
        http.validate(&env_path.display().to_string())?;
    }
    Ok(EnvConfig {
        base_url,
        headers: parsed.headers,
        vars,
        http: parsed.http,
        auth: parsed.auth,
    })
}

fn suite_key_for_test(suites_root: &Path, test_file: &Path) -> String {
    let parent = test_file.parent().unwrap_or(suites_root);
    relative_unix(suites_root, parent)
}

fn collect_suite_init_chain(suites_root: &Path, test_file: &Path) -> Vec<PathBuf> {
    let mut chain = Vec::new();
    let mut current = test_file.parent();
    while let Some(dir) = current {
        if !dir.starts_with(suites_root) {
            break;
        }
        let init_yaml = dir.join("init.yaml");
        let init_yml = dir.join("init.yml");
        if init_yaml.is_file() {
            chain.push(init_yaml);
        } else if init_yml.is_file() {
            chain.push(init_yml);
        }
        if dir == suites_root {
            break;
        }
        current = dir.parent();
    }
    chain.reverse();
    chain
}

fn load_suite_init_cache(suites_root: &Path) -> Result<HashMap<PathBuf, SuiteInitSpec>, String> {
    let mut cache = HashMap::new();
    for init_file in collect_suite_init_files(suites_root) {
        let content = fs::read_to_string(&init_file)
            .map_err(|e| format!("failed to read suite init {}: {e}", init_file.display()))?;
        let parsed = parse_and_validate_suite_init(&content, &init_file.to_string_lossy())?;
        cache.insert(init_file, parsed);
    }
    Ok(cache)
}

fn build_suite_execution_context(
    suites_root: &Path,
    test_file: &Path,
    init_cache: &HashMap<PathBuf, SuiteInitSpec>,
) -> SuiteExecutionContext {
    let chain = collect_suite_init_chain(suites_root, test_file);
    let mut variables = BTreeMap::new();
    let mut before_each = Vec::new();
    let mut after_each = Vec::new();
    let mut imports = Vec::new();
    let mut suite_auth = None;

    for init_path in &chain {
        if let Some(spec) = init_cache.get(init_path) {
            for (k, v) in &spec.suite.variables {
                variables.insert(k.clone(), v.clone());
            }
            // The chain runs root to leaf, so the nearest suite that speaks wins.
            if spec.suite.auth.is_some() {
                suite_auth = spec.suite.auth.clone();
            }
            imports.extend(spec.suite.imports.clone());
            before_each.extend(spec.suite.before_each.clone());
            after_each.extend(spec.suite.after_each.clone());
        }
    }

    let (before_all, after_all) = if let Some(last) = chain.last() {
        if let Some(spec) = init_cache.get(last) {
            (spec.suite.before_all.clone(), spec.suite.after_all.clone())
        } else {
            (Vec::new(), Vec::new())
        }
    } else {
        (Vec::new(), Vec::new())
    };

    after_each.reverse();

    SuiteExecutionContext {
        suite_key: suite_key_for_test(suites_root, test_file),
        suite_auth,
        suite_variables: variables,
        suite_imports: imports,
        before_all,
        before_each,
        after_each,
        after_all,
    }
}

/// The runtime a suite's tests run with: the run's own client and token cache,
/// presenting whatever credentials the suite narrowed to. A suite that declares
/// none inherits the environment's.
fn http_for_suite(base: &HttpRuntime, ctx: &SuiteExecutionContext) -> HttpRuntime {
    match &ctx.suite_auth {
        Some(spec) => base.with_auth(Some(EffectiveAuth::new(
            spec.clone(),
            format!("suite '{}'", ctx.suite_key),
        ))),
        None => base.clone(),
    }
}

async fn run_hook_steps(
    hook_name: &str,
    hook_scope: &str,
    steps: &[Step],
    test_file: &Path,
    suite_key: &str,
    base_url: &str,
    env_headers: &BTreeMap<String, String>,
    vars: &BTreeMap<String, serde_json::Value>,
    runtime_paths: &RuntimePaths,
    imports: &[ImportSpec],
    retry_config: Option<&crate::manifest::RetryConfig>,
    http: &HttpRuntime,
) -> Option<HookExecutionResult> {
    if steps.is_empty() {
        return None;
    }

    // A teardown hook is cleanup, and gets cleanup's semantics: a step that
    // fails does not stop the ones after it. A setup hook is a precondition and
    // stops at its first failure, like any other group.
    let is_teardown = hook_scope == "teardown";
    let hook_spec = TestSpec {
        id: format!("__hook.{}.{}", suite_key, hook_name),
        title: format!("{} hook ({})", hook_name, suite_key),
        tags: Vec::new(),
        variables: BTreeMap::new(),
        imports: imports.to_vec(),
        setup: Vec::new(),
        steps: if is_teardown { Vec::new() } else { steps.to_vec() },
        cleanup: if is_teardown { steps.to_vec() } else { Vec::new() },
        status: None,
    };
    let result = run_test(
        &hook_spec,
        test_file,
        format!("{}#{}", suite_key, hook_name),
        base_url,
        env_headers,
        vars,
        runtime_paths,
        retry_config,
        http,
    )
    .await;
    let prefixed_steps = result
        .steps
        .into_iter()
        .map(|mut s| {
            s.name = format!("[{}] {} :: {}", hook_scope, hook_name, s.name);
            s
        })
        .collect::<Vec<_>>();
    Some(HookExecutionResult {
        status: result.status,
        message: if result.errors.is_empty() {
            "hook completed".to_string()
        } else {
            result.errors.join("; ")
        },
        steps: prefixed_steps,
    })
}

pub fn collect_selected_files(
    speq_root: &Path,
    default_suites_dir: &str,
    test: Option<String>,
    suite: Option<String>,
) -> Result<Vec<PathBuf>, String> {
    if test.is_some() && suite.is_some() {
        return Err("use either --test or --suite, not both".to_string());
    }

    let resolve_path = |raw: String| {
        let p = PathBuf::from(&raw);
        if p.is_absolute() { p } else { speq_root.join(raw) }
    };

    let mut files = if let Some(test_path) = test {
        let p = resolve_path(test_path);
        if !p.is_file() {
            return Err(format!("test file does not exist: {}", p.display()));
        }
        vec![p]
    } else if let Some(suite_path) = suite {
        let p = resolve_path(suite_path);
        if !p.is_dir() {
            return Err(format!("suite path is not a directory: {}", p.display()));
        }
        collect_yaml_files(&p)
    } else {
        let suites_root = speq_root.join(default_suites_dir);
        if !suites_root.is_dir() {
            return Err(format!("suites directory does not exist: {}", suites_root.display()));
        }
        collect_yaml_files(&suites_root)
    };

    files.sort();
    if files.is_empty() {
        return Err("no tests selected for run".to_string());
    }
    Ok(files)
}

fn write_json(path: &Path, value: &serde_json::Value) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
    }
    let body = serde_json::to_string_pretty(value).map_err(|e| format!("internal: failed to encode json: {e}"))?;
    fs::write(path, crate::secrets::redact(&body))
        .map_err(|e| format!("failed to write {}: {e}", path.display()))
}

fn write_attachment_text(allure_dir: &Path, source: &str, content: &str) -> Result<(), String> {
    fs::write(allure_dir.join(source), crate::secrets::redact(content))
        .map_err(|e| format!("failed to write attachment {}: {e}", allure_dir.join(source).display()))
}

fn build_suite_labels(test_file: &str) -> Vec<serde_json::Value> {
    let normalized = test_file.replace('\\', "/");
    let parts = normalized.split('/').collect::<Vec<_>>();
    let mut dirs = if let Some(pos) = parts.iter().position(|x| *x == "suites") {
        parts[pos + 1..parts.len().saturating_sub(1)].to_vec()
    } else {
        parts[..parts.len().saturating_sub(1)].to_vec()
    };
    dirs.retain(|x| !x.is_empty());

    let mut labels = vec![json!({ "name": "framework", "value": "speq-cli" })];
    let package_value = if dirs.is_empty() {
        "suites".to_string()
    } else {
        format!("suites.{}", dirs.join("."))
    };
    labels.push(json!({
      "name": "package",
      "value": package_value
    }));

    match dirs.len() {
        0 => {
            labels.push(json!({ "name": "suite", "value": "suites" }));
        }
        1 => {
            labels.push(json!({ "name": "suite", "value": dirs[0] }));
        }
        2 => {
            labels.push(json!({ "name": "parentSuite", "value": dirs[0] }));
            labels.push(json!({ "name": "suite", "value": dirs[1] }));
        }
        _ => {
            labels.push(json!({ "name": "parentSuite", "value": dirs[0] }));
            labels.push(json!({ "name": "suite", "value": dirs[1] }));
            labels.push(json!({ "name": "subSuite", "value": dirs[2..].join("/") }));
        }
    }
    labels
}

fn encode_step_with_attachments(
    allure_dir: &Path,
    run_id: &str,
    test_idx: usize,
    step_idx: usize,
    scope: &str,
    step: &StepRunResult,
    attachment_seq: &mut usize,
) -> Result<serde_json::Value, String> {
    let mut attachments: Vec<serde_json::Value> = Vec::new();

    if let Some(request) = &step.request {
        *attachment_seq += 1;
        let source = format!("{run_id}-{test_idx}-{step_idx}-{scope}-req-{attachment_seq}.json");
        let payload = serde_json::to_string_pretty(request)
            .map_err(|e| format!("failed to encode request attachment: {e}"))?;
        write_attachment_text(allure_dir, &source, &payload)?;
        attachments.push(json!({
            "name": "request",
            "source": source,
            "type": "application/json"
        }));
    }

    if let Some(response) = &step.response {
        *attachment_seq += 1;
        let source = format!("{run_id}-{test_idx}-{step_idx}-{scope}-resp-{attachment_seq}.json");
        let payload = serde_json::to_string_pretty(response)
            .map_err(|e| format!("failed to encode response attachment: {e}"))?;
        write_attachment_text(allure_dir, &source, &payload)?;
        attachments.push(json!({
            "name": "response",
            "source": source,
            "type": "application/json"
        }));
    }

    if !step.assertions.is_empty() {
        *attachment_seq += 1;
        let source = format!("{run_id}-{test_idx}-{step_idx}-{scope}-assert-{attachment_seq}.json");
        let payload = serde_json::to_string_pretty(&step.assertions)
            .map_err(|e| format!("failed to encode assertions attachment: {e}"))?;
        write_attachment_text(allure_dir, &source, &payload)?;
        attachments.push(json!({
            "name": "assertions",
            "source": source,
            "type": "application/json"
        }));
    }

    Ok(json!({
      "name": step.name,
      "status": allure_status(&step.status),
      "stage": "finished",
      "statusDetails": { "message": step.message },
      "attachments": attachments
    }))
}

pub fn write_allure_results(allure_dir: &Path, run_id: &str, results: &[TestRunResult], coverage: Option<&CoverageReport>) -> Result<(), String> {
    fs::create_dir_all(allure_dir).map_err(|e| format!("failed to create {}: {e}", allure_dir.display()))?;
    for (idx, test) in results.iter().enumerate() {
        let test_idx = idx + 1;
        let mut attachment_seq = 0usize;
        let body_steps = test
            .steps
            .iter()
            .enumerate()
            .map(|(step_idx, step)| {
                encode_step_with_attachments(
                    allure_dir,
                    run_id,
                    test_idx,
                    step_idx + 1,
                    "body",
                    step,
                    &mut attachment_seq,
                )
            })
            .collect::<Result<Vec<_>, _>>()?;

        let setup_steps = test
            .setup_steps
            .iter()
            .enumerate()
            .map(|(step_idx, step)| {
                encode_step_with_attachments(
                    allure_dir,
                    run_id,
                    test_idx,
                    step_idx + 1,
                    "setup",
                    step,
                    &mut attachment_seq,
                )
            })
            .collect::<Result<Vec<_>, _>>()?;

        let teardown_steps = test
            .teardown_steps
            .iter()
            .enumerate()
            .map(|(step_idx, step)| {
                encode_step_with_attachments(
                    allure_dir,
                    run_id,
                    test_idx,
                    step_idx + 1,
                    "teardown",
                    step,
                    &mut attachment_seq,
                )
            })
            .collect::<Result<Vec<_>, _>>()?;

        let test_uuid = format!("{}-{}", run_id, test_idx);
        let test_allure_status = allure_status(&test.status);
        let allure_name = if test.status == "pending" {
            format!("[ATDD: pending] {}", test.title)
        } else {
            test.title.clone()
        };
        let payload = json!({
            "uuid": test_uuid,
            "historyId": format!("{}::{}", test.id, test.file),
            "name": allure_name,
            "status": test_allure_status,
            "stage": "finished",
            "statusDetails": if test.status == "pending" {
                json!({ "message": "[ATDD: pending] Test marked as pending — not yet implemented." })
            } else {
                json!({ "message": test.errors.first().unwrap_or(&String::new()) })
            },
            "labels": build_suite_labels(&test.file),
            "steps": body_steps
        });
        write_json(&allure_dir.join(format!("{}-result.json", test_idx)), &payload)?;

        let container_payload = json!({
            "uuid": format!("{}-{}-container", run_id, test_idx),
            "name": test.title,
            "children": [test_uuid],
            "befores": setup_steps,
            "afters": teardown_steps
        });
        write_json(
            &allure_dir.join(format!("{}-container.json", test_idx)),
            &container_payload,
        )?;
    }
    write_json(
        &allure_dir.join("executor.json"),
        &json!({
          "name": "speq-cli",
          "type": "custom",
          "buildName": run_id
        }),
    )?;
    // Write Allure environment.properties for API coverage.
    if let Some(cov) = coverage {
        let env_content = format!(
            "api_coverage_total={}\napi_coverage_covered={}\napi_coverage_pct={:.1}\n",
            cov.total_endpoints, cov.covered_endpoints, cov.percentage
        );
        fs::write(allure_dir.join("environment.properties"), env_content)
            .map_err(|e| format!("failed to write environment.properties: {e}"))?;
    }
    Ok(())
}

pub fn write_allure_from_summary(allure_dir: &Path, run_id: &str, summary: &SummaryReport) -> Result<(), String> {
    fs::create_dir_all(allure_dir).map_err(|e| format!("failed to create {}: {e}", allure_dir.display()))?;
    for (idx, test) in summary.tests.iter().enumerate() {
        let payload = json!({
            "uuid": format!("{}-{}", run_id, idx + 1),
            "historyId": test.id,
            "name": test.id,
            "status": allure_status(&test.status),
            "stage": "finished",
            "statusDetails": {
              "message": test.message.clone().unwrap_or_default()
            },
            "labels": [
              { "name": "framework", "value": "speq-cli" },
              { "name": "suite", "value": "api" }
            ]
        });
        write_json(&allure_dir.join(format!("{}-result.json", idx + 1)), &payload)?;
    }
    write_json(
        &allure_dir.join("executor.json"),
        &json!({
          "name": "speq-cli",
          "type": "custom",
          "buildName": run_id
        }),
    )?;
    Ok(())
}

pub fn build_run_options(
    speq_root_override: Option<String>,
    env_name: Option<String>,
    test_path: Option<String>,
    suite_path: Option<String>,
    tags_csv: Option<String>,
    report: Option<String>,
    summary_output: Option<String>,
    coverage_enabled: bool,
    openapi_path: Option<String>,
) -> Result<RunOptions, String> {
    let report_mode = resolve_report_mode(report)?;
    Ok(RunOptions {
        speq_root_override,
        env_name,
        test_path,
        suite_path,
        tags: tags_csv.map(|x| parse_tags_csv(&x)).unwrap_or_default(),
        report_mode,
        summary_output,
        coverage_enabled,
        openapi_path,
    })
}

fn collect_pending_items(results: &[TestRunResult]) -> Vec<String> {
    let mut items = Vec::new();
    for r in results {
        if r.status == "pending" {
            items.push(format!("[{}] {}", r.file, r.title));
        } else {
            for step in &r.steps {
                if step.status == "pending" {
                    items.push(format!("[{}#step:{}] {}", r.file, step.name, step.name));
                }
            }
        }
    }
    items
}

/// Steps that never ran because something before them did not pass, across the
/// test body, its setup and its teardown. Every skipped step stands behind a
/// step that did not pass, so a run reporting one is never a green run — this
/// counter says how much of the report is silence rather than evidence.
fn count_skipped_steps(results: &[TestRunResult]) -> usize {
    results
        .iter()
        .map(|r| {
            [&r.steps, &r.setup_steps, &r.teardown_steps]
                .iter()
                .map(|group| group.iter().filter(|s| s.status == STATUS_SKIPPED).count())
                .sum::<usize>()
        })
        .sum()
}

fn collect_executed_endpoints(results: &[TestRunResult]) -> HashSet<(String, String)> {
    let mut set = HashSet::new();
    for r in results {
        // Pending tests do not contribute to coverage.
        if r.status == "pending" {
            continue;
        }
        for step in &r.steps {
            if step.status == "pending" {
                continue;
            }
            if let Some(req) = &step.request {
                set.insert((req.method.clone(), req.url.clone()));
            }
        }
    }
    set
}


pub async fn command_run(options: RunOptions) -> Result<i32, String> {
    let discovered = discover_speq_root(options.speq_root_override)?;
    let manifest = read_manifest(&discovered.root)?;

    // Extract coverage settings before options fields are consumed.
    let coverage_enabled = options.coverage_enabled;
    let openapi_path_override = options.openapi_path.clone();
    let summary_output_path = options.summary_output.clone();
    let report_mode = options.report_mode.clone();

    let env_name = options
        .env_name
        .unwrap_or_else(|| manifest.default_environment.clone());
    let EnvConfig {
        base_url,
        headers: env_headers,
        vars: env_vars,
        http: env_http,
        auth: env_auth,
    } = read_env_config(&discovered.root, &manifest, &env_name)?;
    if base_url.trim().is_empty() {
        return Err("baseUrl is required in selected environment file".to_string());
    }

    let effective_http = manifest
        .http
        .clone()
        .unwrap_or_default()
        .merged_with(env_http.as_ref());
    let http_runtime = build_http_runtime(&effective_http, &discovered.root)?
        .with_auth(env_auth.map(|spec| EffectiveAuth::new(spec, format!("environment '{env_name}'"))));

    let suites_root = discovered.root.join(manifest.suites_dir_or_default());
    let runtime_paths = RuntimePaths {
        schemas_root: discovered.root.join(manifest.schemas_dir_or_default()),
        modules_root: discovered.root.join(manifest.modules_dir_or_default()),
        fixtures_root: discovered.root.join(manifest.fixtures_dir_or_default()),
    };
    let files = collect_selected_files(
        &discovered.root,
        &manifest.suites_dir_or_default(),
        options.test_path,
        options.suite_path,
    )?;
    let suite_init_cache = load_suite_init_cache(&suites_root)?;

    let started_at_ms = now_ms()?;
    let run_id = format!("run-{}", started_at_ms);
    let run_started = std::time::Instant::now();

    let mut results = Vec::new();
    let mut before_all_done = HashSet::new();
    let mut before_all_results: HashMap<String, HookExecutionResult> = HashMap::new();
    let mut suite_result_indexes: HashMap<String, Vec<usize>> = HashMap::new();
    for file in files {
        let content = fs::read_to_string(&file)
            .map_err(|e| format!("failed to read test file {}: {e}", file.display()))?;
        let parsed = parse_and_validate_test(&content, &file.to_string_lossy())?;

        if !matches_tag_filter(&parsed.tags, &options.tags) {
            continue;
        }

        let rel = relative_unix(&discovered.root, &file);
        let suite_ctx = build_suite_execution_context(&suites_root, &file, &suite_init_cache);
        let http_for_test = http_for_suite(&http_runtime, &suite_ctx);
        let mut effective_vars = env_vars.clone();
        for (k, v) in &suite_ctx.suite_variables {
            effective_vars.insert(k.clone(), v.clone());
        }

        let retry_cfg = manifest.retry.as_ref();

        if !before_all_done.contains(&suite_ctx.suite_key) {
            before_all_done.insert(suite_ctx.suite_key.clone());
            if let Some(step) = run_hook_steps(
                "beforeAll",
                "setup",
                &suite_ctx.before_all,
                &file,
                &suite_ctx.suite_key,
                &base_url,
                &env_headers,
                &effective_vars,
                &runtime_paths,
                &suite_ctx.suite_imports,
                retry_cfg,
                &http_for_test,
            )
            .await
            {
                before_all_results.insert(suite_ctx.suite_key.clone(), step);
            }
        }

        if let Some(before_all_exec) = before_all_results.get(&suite_ctx.suite_key) {
            if hook_blocked(&before_all_exec.status) {
                results.push(TestRunResult {
                    id: parsed.id,
                    title: parsed.title,
                    tags: parsed.tags,
                    file: rel,
                    status: before_all_exec.status.clone(),
                    duration_ms: 0,
                    errors: vec![format!("setup failure in beforeAll: {}", before_all_exec.message)],
                    steps: Vec::new(),
                    setup_steps: before_all_exec.steps.clone(),
                    teardown_steps: Vec::new(),
                });
                let idx = results.len() - 1;
                suite_result_indexes
                    .entry(suite_ctx.suite_key.clone())
                    .or_default()
                    .push(idx);
                continue;
            }
        }

        let before_each_exec = run_hook_steps(
            "beforeEach",
            "setup",
            &suite_ctx.before_each,
            &file,
            &suite_ctx.suite_key,
            &base_url,
            &env_headers,
            &effective_vars,
            &runtime_paths,
            &suite_ctx.suite_imports,
            retry_cfg,
            &http_for_test,
        )
        .await;

        let mut effective_imports = suite_ctx.suite_imports.clone();
        effective_imports.extend(parsed.imports.clone());

        let mut test_result = if let Some(exec) = before_each_exec.clone() {
            if hook_blocked(&exec.status) {
                TestRunResult {
                    id: parsed.id,
                    title: parsed.title,
                    tags: parsed.tags,
                    file: rel,
                    status: exec.status.clone(),
                    duration_ms: 0,
                    errors: vec![format!("setup failure in beforeEach: {}", exec.message)],
                    steps: Vec::new(),
                    setup_steps: exec.steps,
                    teardown_steps: Vec::new(),
                }
            } else {
                let mut parsed_for_run = parsed.clone();
                parsed_for_run.imports = effective_imports.clone();
                run_test(
                    &parsed_for_run,
                    &file,
                    rel,
                    &base_url,
                    &env_headers,
                    &effective_vars,
                    &runtime_paths,
                    retry_cfg,
                    &http_for_test,
                )
                .await
            }
        } else {
            let mut parsed_for_run = parsed.clone();
            parsed_for_run.imports = effective_imports.clone();
            run_test(
                &parsed_for_run,
                &file,
                rel,
                &base_url,
                &env_headers,
                &effective_vars,
                &runtime_paths,
                retry_cfg,
                &http_for_test,
            )
            .await
        };

        if let Some(exec) = before_each_exec {
            if !hook_blocked(&exec.status) {
                test_result.setup_steps.extend(exec.steps);
            }
        }

        if let Some(before_all_exec) = before_all_results.get(&suite_ctx.suite_key) {
            let mut combined = before_all_exec.steps.clone();
            combined.extend(test_result.setup_steps.clone());
            test_result.setup_steps = combined;
        }

        if let Some(after_each_exec) = run_hook_steps(
            "afterEach",
            "teardown",
            &suite_ctx.after_each,
            &file,
            &suite_ctx.suite_key,
            &base_url,
            &env_headers,
            &effective_vars,
            &runtime_paths,
            &suite_ctx.suite_imports,
            retry_cfg,
            &http_for_test,
        )
        .await
        {
            if hook_blocked(&after_each_exec.status) {
                test_result.status =
                    worse_status(&test_result.status, &after_each_exec.status).to_string();
                test_result
                    .errors
                    .push(format!("teardown failure in afterEach: {}", after_each_exec.message));
            }
            test_result.teardown_steps.extend(after_each_exec.steps);
        }

        results.push(test_result);
        let idx = results.len() - 1;
        suite_result_indexes
            .entry(suite_ctx.suite_key.clone())
            .or_default()
            .push(idx);
    }

    // Run afterAll once per suite and attach teardown status to all tests in that suite.
    let mut all_suites: Vec<String> = suite_result_indexes.keys().cloned().collect();
    all_suites.sort_by_key(|k| std::cmp::Reverse(k.matches('/').count()));
    for suite_key in all_suites {
        let representative = results
            .iter()
            .find(|r| {
                let p = discovered.root.join(&r.file);
                suite_key_for_test(&suites_root, &p) == suite_key
            })
            .map(|r| discovered.root.join(&r.file));
        let Some(test_path) = representative else {
            continue;
        };
        let suite_ctx = build_suite_execution_context(&suites_root, &test_path, &suite_init_cache);
        let http_for_test = http_for_suite(&http_runtime, &suite_ctx);
        let mut effective_vars = env_vars.clone();
        for (k, v) in &suite_ctx.suite_variables {
            effective_vars.insert(k.clone(), v.clone());
        }
        if let Some(after_all_exec) = run_hook_steps(
            "afterAll",
            "teardown",
            &suite_ctx.after_all,
            &test_path,
            &suite_ctx.suite_key,
            &base_url,
            &env_headers,
            &effective_vars,
            &runtime_paths,
            &suite_ctx.suite_imports,
            manifest.retry.as_ref(),
            &http_for_test,
        )
        .await
        {
            if let Some(indexes) = suite_result_indexes.get(&suite_key) {
                for idx in indexes {
                    if let Some(result) = results.get_mut(*idx) {
                        if hook_blocked(&after_all_exec.status) {
                            result.status =
                                worse_status(&result.status, &after_all_exec.status).to_string();
                            result
                                .errors
                                .push(format!("teardown failure in afterAll: {}", after_all_exec.message));
                        }
                        result.teardown_steps.extend(after_all_exec.steps.clone());
                    }
                }
            }
        }
    }

    if results.is_empty() {
        return Err("no tests matched selection/filter".to_string());
    }

    let passed = results.iter().filter(|x| x.status == "passed").count();
    let pending = results.iter().filter(|x| x.status == "pending").count();
    let failed = results.iter().filter(|x| x.status == "failed").count();
    let error_count = results.iter().filter(|x| x.status == "error").count();
    let skipped_steps = count_skipped_steps(&results);
    let duration_ms = run_started.elapsed().as_millis();
    let status = if failed == 0 && error_count == 0 { "passed" } else { "failed" };

    // Compute API coverage if enabled.
    let coverage_report = {
        let enabled = coverage_enabled
            || manifest.coverage.as_ref().map(|c| c.enabled).unwrap_or(false);
        if enabled {
            let path = openapi_path_override.clone()
                .or_else(|| manifest.coverage.as_ref().and_then(|c| c.openapi.clone()));
            if let Some(oapi_path) = path {
                match load_openapi_endpoints(&discovered.root, &oapi_path) {
                    Ok(endpoints) => {
                        let executed = collect_executed_endpoints(&results);
                        Some(compute_coverage(&endpoints, &executed, &base_url))
                    }
                    Err(e) => {
                        eprintln!("warning: {e}; skipping coverage report");
                        None
                    }
                }
            } else {
                eprintln!("warning: coverage enabled but no openapi file specified; skipping coverage report");
                None
            }
        } else {
            None
        }
    };

    // Check coverage fail_below threshold.
    let mut coverage_exit_failure = false;
    if let Some(ref report) = coverage_report {
        let fail_below = manifest.coverage.as_ref().and_then(|c| c.fail_below);
        if let Some(threshold) = fail_below {
            if report.percentage < threshold {
                eprintln!(
                    "\nCoverage gate failed: {:.1}% < {:.0}% threshold",
                    report.percentage, threshold
                );
                coverage_exit_failure = true;
            }
        }
    }

    let reports_root = discovered
        .root
        .join(manifest.reports_dir_or_default());
    let has_summary_output = summary_output_path.is_some();
    let summary_path = if let Some(raw_output) = summary_output_path {
        let p = PathBuf::from(raw_output);
        if p.is_absolute() {
            p
        } else {
            discovered.root.join(p)
        }
    } else {
        reports_root.join("results").join("summary.json")
    };
    let allure_dir = reports_root.join("allure");

    let summary_tests: Vec<SummaryTestRecord> = results
        .iter()
        .map(|r| SummaryTestRecord {
            id: r.id.clone(),
            status: r.status.clone(),
            duration_ms: r.duration_ms,
            message: r.errors.first().cloned(),
        })
        .collect();

    let summary_struct = SummaryReport {
        status: status.to_string(),
        started_at_ms,
        duration_ms,
        totals: SummaryTotals {
            passed,
            failed,
            total: results.len(),
            pending: if pending > 0 { Some(pending) } else { None },
            error: if error_count > 0 { Some(error_count) } else { None },
            skipped_steps: if skipped_steps > 0 { Some(skipped_steps) } else { None },
        },
        tests: summary_tests,
        coverage: coverage_report.clone(),
    };
    let summary_payload = serde_json::to_value(&summary_struct)
        .map_err(|e| format!("internal: failed to encode summary payload: {e}"))?;

    if matches!(report_mode, ReportMode::Allure) && has_summary_output {
        return Err("`--output` is supported only with --report summary|all".to_string());
    }

    let (summary_generated, allure_generated) = match report_mode {
        ReportMode::Summary => {
            write_json(&summary_path, &summary_payload)?;
            (true, false)
        }
        ReportMode::Allure => {
            write_allure_results(&allure_dir, &run_id, &results, coverage_report.as_ref())?;
            (false, true)
        }
        ReportMode::All => {
            write_json(&summary_path, &summary_payload)?;
            write_allure_results(&allure_dir, &run_id, &results, coverage_report.as_ref())?;
            (true, true)
        }
    };

    // Print PENDING section if there are any pending tests or steps.
    let pending_items = collect_pending_items(&results);
    if !pending_items.is_empty() {
        eprintln!("\nPENDING:");
        for item in &pending_items {
            eprintln!("  - {}", item);
        }
        eprintln!();
    }

    // Print API coverage console output.
    if let Some(ref report) = coverage_report {
        eprintln!(
            "\nAPI Coverage: {}/{} endpoints ({:.1}%)",
            report.covered_endpoints, report.total_endpoints, report.percentage
        );
        if !report.uncovered.is_empty() {
            eprintln!("\nNot covered ({}):", report.uncovered.len());
            for ep in &report.uncovered {
                eprintln!("  ✗ {:<8} {}", ep.method, ep.path);
            }
        }
        let covered_count = report.total_endpoints - report.uncovered.len();
        if covered_count > 0 {
            eprintln!("\nCovered ({}):", covered_count);
        }
        eprintln!();
    }

    println!(
        "{}",
        crate::secrets::redact(&serde_json::to_string_pretty(&json!({
          "ok": failed == 0 && error_count == 0 && !coverage_exit_failure,
          "status": status,
          "totals": {
            "passed": passed,
            "pending": pending,
            "failed": failed,
            "error": error_count,
            "skippedSteps": skipped_steps,
            "total": results.len()
          },
          "reports": {
            "summary": if summary_generated { Some(summary_path.to_string_lossy().to_string()) } else { None::<String> },
            "allure": if allure_generated { Some(allure_dir.to_string_lossy().to_string()) } else { None::<String> }
          }
        }))
        .map_err(|e| format!("internal: failed to encode json: {e}"))?)
    );

    Ok(if failed == 0 && error_count == 0 && !coverage_exit_failure { 0 } else { 1 })
}

