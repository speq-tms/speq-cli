use crate::auth::AuthSpec;
use crate::generator::{validate_gen_in_value, validate_gen_in_variables};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WaitConfig {
    pub timeout_ms: u64,
    pub interval_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConditionConfig {
    #[serde(rename = "type")]
    pub condition_type: String,
    pub path: String,
    pub equals: Value,
    #[serde(default)]
    pub wait: Option<WaitConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BodyFromFixture {
    pub r#ref: String,
    #[serde(default)]
    pub overrides: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TestSpec {
    pub id: String,
    pub title: String,
    #[serde(default, alias = "markers")]
    pub tags: Vec<String>,
    #[serde(default)]
    pub variables: BTreeMap<String, Value>,
    #[serde(default)]
    pub imports: Vec<ImportSpec>,
    #[serde(default)]
    pub setup: Vec<Step>,
    #[serde(default)]
    pub steps: Vec<Step>,
    #[serde(default)]
    pub cleanup: Vec<Step>,
    #[serde(default)]
    pub status: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Step {
    #[serde(rename = "type")]
    pub step_type: String,
    #[serde(default)]
    pub id: Option<String>,
    pub name: String,
    #[serde(default)]
    pub method: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub body: Option<Value>,
    #[serde(default, rename = "bodyFromFixture")]
    pub body_from_fixture: Option<BodyFromFixture>,
    #[serde(default)]
    pub r#ref: Option<String>,
    #[serde(default)]
    pub action: Option<String>,
    #[serde(default)]
    pub properties: BTreeMap<String, Value>,
    #[serde(default, rename = "as")]
    pub r#as: Option<String>,
    #[serde(default, rename = "assert")]
    pub assertions: Vec<Assertion>,
    #[serde(default)]
    pub condition: Option<ConditionConfig>,
    /// Narrowest level of the request timeout: overrides the manifest and
    /// environment `http.timeoutMs` for this step only.
    #[serde(default, rename = "timeoutMs")]
    pub timeout_ms: Option<u64>,
    /// Credentials for this step alone, overriding whatever the suite or the
    /// environment set. `auth: none` opts out entirely -- a login endpoint must
    /// not be sent the credentials it is being asked to issue.
    #[serde(default)]
    pub auth: Option<AuthSpec>,
    /// Keep the group running past this step's failure. The step is still
    /// recorded as failed and the test still fails -- this only says that the
    /// steps after it are still worth running.
    #[serde(default, rename = "continueOnError")]
    pub continue_on_error: bool,
    #[serde(default)]
    pub status: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportSpec {
    pub module: String,
    #[serde(default)]
    pub alias: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Assertion {
    #[serde(rename = "type")]
    pub assertion_type: String,
    #[serde(default)]
    pub path: Option<String>,
    /// `value` is accepted as a spelling of `expected`, the way `markers`
    /// aliases `tags`. Writing both in one assertion is a parse error.
    #[serde(default, alias = "value")]
    pub expected: Option<Value>,
    #[serde(default)]
    pub r#ref: Option<String>,
    #[serde(default)]
    pub inline: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReusableSpec {
    #[serde(default)]
    pub steps: Vec<Step>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct SuiteSection {
    #[serde(default)]
    pub variables: BTreeMap<String, Value>,
    #[serde(default)]
    pub imports: Vec<ImportSpec>,
    /// Credentials for every test under this suite, overriding the
    /// environment and overridden by a step.
    #[serde(default)]
    pub auth: Option<AuthSpec>,
    #[serde(default, rename = "beforeAll")]
    pub before_all: Vec<Step>,
    #[serde(default, rename = "beforeEach")]
    pub before_each: Vec<Step>,
    #[serde(default, rename = "afterEach")]
    pub after_each: Vec<Step>,
    #[serde(default, rename = "afterAll")]
    pub after_all: Vec<Step>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct SuiteInitSpec {
    #[serde(default)]
    pub suite: SuiteSection,
}

fn valid_http_method(method: &str) -> bool {
    matches!(
        method.to_ascii_uppercase().as_str(),
        "GET" | "POST" | "PUT" | "PATCH" | "DELETE" | "HEAD" | "OPTIONS"
    )
}

fn validate_assertion(assertion: &Assertion, file_path: &str, idx: usize) -> Result<(), String> {
    let allowed = [
        "status",
        "json",
        "contains",
        "notcontains",
        "exists",
        "regex",
        "schema",
    ];
    if !allowed.contains(&assertion.assertion_type.as_str()) {
        return Err(format!(
            "unsupported assertion type '{}' in {} assert[{}]",
            assertion.assertion_type, file_path, idx
        ));
    }

    if assertion.assertion_type == "schema" {
        let has_ref = assertion
            .r#ref
            .as_ref()
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false);
        let has_inline = assertion.inline.is_some();
        if !has_ref && !has_inline {
            return Err(format!(
                "schema assertion requires 'ref' or 'inline' in {} assert[{}]",
                file_path, idx
            ));
        }
    }

    Ok(())
}

pub(crate) fn validate_step(step: &Step, file_path: &str, idx: usize) -> Result<(), String> {
    if step.name.trim().is_empty() {
        return Err(format!("step name is required in {} step[{}]", file_path, idx));
    }

    if let Some(ref s) = step.status {
        if s != "pending" {
            return Err(format!("unsupported step status '{}' in {} step[{}] (only 'pending' is allowed)", s, file_path, idx));
        }
    }

    if let Some(0) = step.timeout_ms {
        return Err(format!(
            "step timeoutMs must be > 0 in {} step[{}]",
            file_path, idx
        ));
    }

    match step.step_type.as_str() {
        "api" => {
            if !valid_http_method(&step.method) {
                return Err(format!(
                    "unsupported HTTP method '{}' in {} step[{}]",
                    step.method, file_path, idx
                ));
            }
            if step.url.trim().is_empty() {
                return Err(format!("step url is required for api step in {} step[{}]", file_path, idx));
            }
            if step.body.is_some() && step.body_from_fixture.is_some() {
                return Err(format!(
                    "step cannot have both 'body' and 'bodyFromFixture' in {} step[{}]",
                    file_path, idx
                ));
            }
            if let Some(body) = &step.body {
                let gen_errors = validate_gen_in_value(body, "body", file_path);
                if !gen_errors.is_empty() {
                    return Err(format!(
                        "gen validation failed in {} step[{}]: {}",
                        file_path, idx, gen_errors.join("; ")
                    ));
                }
            }
            if let Some(bff) = &step.body_from_fixture {
                if bff.r#ref.trim().is_empty() {
                    return Err(format!(
                        "bodyFromFixture.ref is required in {} step[{}]",
                        file_path, idx
                    ));
                }
                if let Some(overrides) = &bff.overrides {
                    if !overrides.is_object() {
                        return Err(format!(
                            "bodyFromFixture.overrides must be an object in {} step[{}]",
                            file_path, idx
                        ));
                    }
                }
            }
        }
        "use" => {
            let has_ref = step
                .r#ref
                .as_ref()
                .map(|x| !x.trim().is_empty())
                .unwrap_or(false);
            let has_action = step
                .action
                .as_ref()
                .map(|x| !x.trim().is_empty())
                .unwrap_or(false);
            if !has_ref && !has_action {
                return Err(format!(
                    "step action or ref is required for use step in {} step[{}]",
                    file_path, idx
                ));
            }
            if let Some(as_id) = &step.r#as {
                let valid = !as_id.is_empty()
                    && as_id.chars().all(|c| c.is_alphanumeric() || c == '_');
                if !valid {
                    return Err(format!(
                        "'as' must be a valid identifier (alphanumeric and underscore only) in {} step[{}]",
                        file_path, idx
                    ));
                }
            }
        }
        other => {
            return Err(format!(
                "unsupported step type '{}' in {} step[{}]",
                other, file_path, idx
            ));
        }
    }

    for (assert_idx, assertion) in step.assertions.iter().enumerate() {
        validate_assertion(assertion, file_path, assert_idx)?;
    }

    if let Some(condition) = &step.condition {
        let allowed_condition_types = ["jsonpath"];
        if !allowed_condition_types.contains(&condition.condition_type.as_str()) {
            return Err(format!(
                "unsupported condition type '{}' in {} step[{}]",
                condition.condition_type, file_path, idx
            ));
        }
        if condition.path.trim().is_empty() {
            return Err(format!(
                "condition.path is required in {} step[{}]",
                file_path, idx
            ));
        }
        if let Some(wait) = &condition.wait {
            if wait.timeout_ms < wait.interval_ms {
                return Err(format!(
                    "condition.wait.timeoutMs must be >= intervalMs in {} step[{}]",
                    file_path, idx
                ));
            }
        }
    }

    Ok(())
}

pub fn parse_and_validate_test(content: &str, file_path: &str) -> Result<TestSpec, String> {
    let parsed = crate::secrets::parse_and_resolve::<TestSpec, _>(content, file_path, |e| {
        format!("YAML parse error in {}: {}", file_path, e)
    })?;

    if parsed.id.trim().is_empty() {
        return Err(format!("'id' is required in {}", file_path));
    }
    if parsed.title.trim().is_empty() {
        return Err(format!("'title' is required in {}", file_path));
    }
    if let Some(ref s) = parsed.status {
        if s != "pending" {
            return Err(format!("unsupported test status '{}' in {} (only 'pending' is allowed)", s, file_path));
        }
    }
    if parsed.steps.is_empty() && parsed.setup.is_empty() && parsed.cleanup.is_empty() {
        return Err(format!(
            "add at least one step in 'setup', 'steps' or 'cleanup' in {}",
            file_path
        ));
    }

    for (import_idx, import) in parsed.imports.iter().enumerate() {
        if import.module.trim().is_empty() {
            return Err(format!(
                "imports[{}].module is required in {}",
                import_idx, file_path
            ));
        }
    }

    let gen_var_errors = validate_gen_in_variables(&parsed.variables, file_path);
    if !gen_var_errors.is_empty() {
        return Err(gen_var_errors.join("; "));
    }

    for (i, step) in parsed.setup.iter().enumerate() {
        validate_step(step, file_path, i)?;
    }
    for (i, step) in parsed.steps.iter().enumerate() {
        validate_step(step, file_path, i)?;
    }
    for (i, step) in parsed.cleanup.iter().enumerate() {
        validate_step(step, file_path, i)?;
    }

    Ok(parsed)
}

pub fn parse_reusable_steps(content: &str, file_path: &str) -> Result<Vec<Step>, String> {
    let parsed = crate::secrets::parse_and_resolve::<ReusableSpec, _>(content, file_path, |e| {
        format!("YAML parse error in {}: {}", file_path, e)
    })?;
    if parsed.steps.is_empty() {
        return Err(format!("'steps' is required in reusable file {}", file_path));
    }
    for (i, step) in parsed.steps.iter().enumerate() {
        if step.step_type == "use" {
            return Err(format!(
                "nested 'use' is not supported in reusable file {} step[{}]",
                file_path, i
            ));
        }
        validate_step(step, file_path, i)?;
    }
    Ok(parsed.steps)
}

pub fn parse_and_validate_suite_init(content: &str, file_path: &str) -> Result<SuiteInitSpec, String> {
    let parsed = crate::secrets::parse_and_resolve::<SuiteInitSpec, _>(content, file_path, |e| {
        format!("YAML parse error in {}: {}", file_path, e)
    })?;

    for (import_idx, import) in parsed.suite.imports.iter().enumerate() {
        if import.module.trim().is_empty() {
            return Err(format!(
                "suite.imports[{}].module is required in {}",
                import_idx, file_path
            ));
        }
    }

    for (i, step) in parsed.suite.before_all.iter().enumerate() {
        validate_step(step, file_path, i)?;
    }
    for (i, step) in parsed.suite.before_each.iter().enumerate() {
        validate_step(step, file_path, i)?;
    }
    for (i, step) in parsed.suite.after_each.iter().enumerate() {
        validate_step(step, file_path, i)?;
    }
    for (i, step) in parsed.suite.after_all.iter().enumerate() {
        validate_step(step, file_path, i)?;
    }

    Ok(parsed)
}
