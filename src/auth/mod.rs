//! Credentials for outbound requests: what a run presents, which level decides
//! it, and how a fetched token is kept.
//!
//! Three levels may declare `auth` — the environment, a suite, a step — and the
//! narrowest one that speaks wins. `auth: none` is a level speaking: it says
//! *present nothing*, which is exactly what a login endpoint or a public probe
//! needs, and it cannot be expressed by leaving the block out.
//!
//! Everything produced here is registered as a secret before it is returned. A
//! credential is a credential whether it arrived through `${ENV_VAR}` or was
//! typed into the file, and neither belongs in a report.

use crate::secrets::record_secret;
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use serde::{Deserialize, Serialize, Serializer};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Clock skew and travel time deducted from a token's advertised lifetime, so
/// the run never presents a credential that expires in flight.
const EXPIRY_MARGIN_SECS: u64 = 30;

/// How the client identifies itself to the token endpoint. RFC 6749 requires a
/// server to accept HTTP Basic and lets it accept the body; the body is what
/// most providers document, so it is the default and Basic is available for
/// the ones that insist.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ClientAuth {
    #[default]
    Body,
    Basic,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuth2Config {
    pub token_url: String,
    pub client_id: String,
    pub client_secret: String,
    pub scopes: Vec<String>,
    pub client_auth: ClientAuth,
}

/// What one level of the spec says about credentials.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthSpec {
    /// `auth: none` — present nothing, and inherit nothing.
    None,
    Bearer { token: String },
    Basic { username: String, password: String },
    OAuth2(OAuth2Config),
}

impl AuthSpec {
    pub fn scheme_name(&self) -> &'static str {
        match self {
            AuthSpec::None => "none",
            AuthSpec::Bearer { .. } => "bearer",
            AuthSpec::Basic { .. } => "basic",
            AuthSpec::OAuth2(_) => "oauth2",
        }
    }

    /// A copy with `{{...}}` expanded by `render`.
    ///
    /// Credentials are templated for the same reason URLs are: a token handed
    /// out by a login step is read from the variable it was bound to.
    pub fn rendered(&self, render: impl Fn(&str) -> String) -> AuthSpec {
        match self {
            AuthSpec::None => AuthSpec::None,
            AuthSpec::Bearer { token } => AuthSpec::Bearer {
                token: render(token),
            },
            AuthSpec::Basic { username, password } => AuthSpec::Basic {
                username: render(username),
                password: render(password),
            },
            AuthSpec::OAuth2(cfg) => AuthSpec::OAuth2(OAuth2Config {
                token_url: render(&cfg.token_url),
                client_id: render(&cfg.client_id),
                client_secret: render(&cfg.client_secret),
                scopes: cfg.scopes.iter().map(|s| render(s)).collect(),
                client_auth: cfg.client_auth,
            }),
        }
    }
}

/// The credentials in force for one step, and the level that declared them.
///
/// The origin travels with the spec because a token request that fails has to
/// name the block a reader must go and fix.
#[derive(Debug, Clone)]
pub struct EffectiveAuth {
    pub spec: AuthSpec,
    pub origin: String,
}

impl EffectiveAuth {
    pub fn new(spec: AuthSpec, origin: impl Into<String>) -> Self {
        Self {
            spec,
            origin: origin.into(),
        }
    }

    pub fn is_oauth2(&self) -> bool {
        matches!(self.spec, AuthSpec::OAuth2(_))
    }

    pub fn rendered(&self, render: impl Fn(&str) -> String) -> EffectiveAuth {
        EffectiveAuth {
            spec: self.spec.rendered(render),
            origin: self.origin.clone(),
        }
    }
}

// ---------------------------------------------------------------------------
// Parsing
// ---------------------------------------------------------------------------

/// Parsed by hand rather than by a derive.
///
/// `auth` is either the bare word `none` or a mapping discriminated by `type`,
/// and the two shapes together are exactly what serde's untagged enums report
/// as "data did not match any variant". A misspelled `tokenUrl` in a block
/// holding a client secret deserves better than that.
impl<'de> Deserialize<'de> for AuthSpec {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = serde_yaml::Value::deserialize(deserializer)?;
        AuthSpec::from_yaml(&value).map_err(serde::de::Error::custom)
    }
}

/// Only the scheme name is written out. This type is part of `Step`, `Step` is
/// serialisable, and a credential that can be serialised is a credential that
/// can end up in a file.
impl Serialize for AuthSpec {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.scheme_name())
    }
}

fn as_str(value: &serde_yaml::Value) -> Option<&str> {
    value.as_str()
}

fn required_str(
    map: &serde_yaml::Mapping,
    key: &str,
    scheme: &str,
) -> Result<String, String> {
    match map.get(serde_yaml::Value::String(key.to_string())).and_then(as_str) {
        Some(s) if !s.trim().is_empty() => Ok(s.to_string()),
        Some(_) => Err(format!("auth: '{key}' must not be empty for type '{scheme}'")),
        None => Err(format!("auth: '{key}' is required for type '{scheme}'")),
    }
}

fn reject_unknown_keys(
    map: &serde_yaml::Mapping,
    scheme: &str,
    allowed: &[&str],
) -> Result<(), String> {
    for key in map.keys() {
        let Some(name) = key.as_str() else {
            return Err("auth: keys must be strings".to_string());
        };
        if name != "type" && !allowed.contains(&name) {
            return Err(format!(
                "auth: unknown field '{name}' for type '{scheme}' (expected {})",
                allowed.join(", ")
            ));
        }
    }
    Ok(())
}

/// A value that is still a template cannot be checked yet; it is checked again
/// once rendered, just before the token request goes out.
fn is_template(value: &str) -> bool {
    value.contains("{{")
}

fn check_token_url(url: &str) -> Result<(), String> {
    if is_template(url) || url.starts_with("http://") || url.starts_with("https://") {
        Ok(())
    } else {
        Err(format!(
            "auth: 'tokenUrl' must be an absolute http(s) URL (got '{url}')"
        ))
    }
}

impl AuthSpec {
    pub fn from_yaml(value: &serde_yaml::Value) -> Result<AuthSpec, String> {
        match value {
            serde_yaml::Value::String(s) if s == "none" => Ok(AuthSpec::None),
            serde_yaml::Value::String(s) => Err(format!(
                "auth: expected 'none' or a mapping with a 'type' (got '{s}')"
            )),
            serde_yaml::Value::Mapping(map) => {
                let scheme = map
                    .get(serde_yaml::Value::String("type".to_string()))
                    .and_then(as_str)
                    .ok_or_else(|| {
                        "auth: 'type' is required (bearer, basic, oauth2 or none)".to_string()
                    })?
                    .to_string();
                match scheme.as_str() {
                    "none" => {
                        reject_unknown_keys(map, "none", &[])?;
                        Ok(AuthSpec::None)
                    }
                    "bearer" => {
                        reject_unknown_keys(map, "bearer", &["token"])?;
                        Ok(AuthSpec::Bearer {
                            token: required_str(map, "token", "bearer")?,
                        })
                    }
                    "basic" => {
                        reject_unknown_keys(map, "basic", &["username", "password"])?;
                        Ok(AuthSpec::Basic {
                            username: required_str(map, "username", "basic")?,
                            password: required_str(map, "password", "basic")?,
                        })
                    }
                    "oauth2" => {
                        reject_unknown_keys(
                            map,
                            "oauth2",
                            &["tokenUrl", "clientId", "clientSecret", "scopes", "clientAuth"],
                        )?;
                        let token_url = required_str(map, "tokenUrl", "oauth2")?;
                        check_token_url(&token_url)?;
                        let scopes = match map.get(serde_yaml::Value::String("scopes".to_string())) {
                            None | Some(serde_yaml::Value::Null) => Vec::new(),
                            Some(serde_yaml::Value::Sequence(items)) => items
                                .iter()
                                .map(|i| {
                                    as_str(i).map(str::to_string).ok_or_else(|| {
                                        "auth: 'scopes' must be a list of strings".to_string()
                                    })
                                })
                                .collect::<Result<Vec<_>, _>>()?,
                            Some(_) => {
                                return Err("auth: 'scopes' must be a list of strings".to_string())
                            }
                        };
                        let client_auth =
                            match map.get(serde_yaml::Value::String("clientAuth".to_string())) {
                                None | Some(serde_yaml::Value::Null) => ClientAuth::Body,
                                Some(v) => match as_str(v) {
                                    Some("body") => ClientAuth::Body,
                                    Some("basic") => ClientAuth::Basic,
                                    _ => {
                                        return Err(
                                            "auth: 'clientAuth' must be 'body' or 'basic'"
                                                .to_string(),
                                        )
                                    }
                                },
                            };
                        Ok(AuthSpec::OAuth2(OAuth2Config {
                            token_url,
                            client_id: required_str(map, "clientId", "oauth2")?,
                            client_secret: required_str(map, "clientSecret", "oauth2")?,
                            scopes,
                            client_auth,
                        }))
                    }
                    other => Err(format!(
                        "auth: unsupported type '{other}' (expected bearer, basic, oauth2 or none)"
                    )),
                }
            }
            _ => Err("auth: expected 'none' or a mapping with a 'type'".to_string()),
        }
    }
}

// ---------------------------------------------------------------------------
// Token cache
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct CachedToken {
    header: String,
    /// `None` when the endpoint advertised no lifetime: the token is then held
    /// for the whole run, since guessing an expiry would be worse than trusting
    /// the 401 path to notice.
    expires_at: Option<Instant>,
}

/// Access tokens obtained during one run, keyed by the credential set that
/// bought them.
///
/// Shared by every clone of the runtime, so narrowing auth for a suite does not
/// make the run pay for a token it already holds.
#[derive(Debug, Clone, Default)]
pub struct TokenCache(Arc<Mutex<HashMap<String, CachedToken>>>);

impl TokenCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// The lock is never held across an await: a poisoned or contended cache
    /// must never be able to stall a request.
    fn get(&self, key: &str) -> Option<String> {
        let map = self.0.lock().ok()?;
        let entry = map.get(key)?;
        match entry.expires_at {
            Some(at) if Instant::now() >= at => None,
            _ => Some(entry.header.clone()),
        }
    }

    fn put(&self, key: String, header: String, ttl: Option<Duration>) {
        if let Ok(mut map) = self.0.lock() {
            map.insert(
                key,
                CachedToken {
                    header,
                    expires_at: ttl.map(|d| Instant::now() + d),
                },
            );
        }
    }

    fn invalidate(&self, key: &str) {
        if let Ok(mut map) = self.0.lock() {
            map.remove(key);
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.0.lock().map(|m| m.len()).unwrap_or(0)
    }
}

fn cache_key(cfg: &OAuth2Config) -> String {
    // Never printed, never written: this string exists only to tell one
    // credential set from another inside the process.
    format!(
        "{}\u{1}{}\u{1}{}\u{1}{}\u{1}{:?}",
        cfg.token_url,
        cfg.client_id,
        cfg.client_secret,
        cfg.scopes.join(" "),
        cfg.client_auth
    )
}

fn basic_value(username: &str, password: &str) -> String {
    format!("Basic {}", BASE64.encode(format!("{username}:{password}")))
}

/// Registers a finished header value so redaction can find it later.
///
/// A value that still holds a placeholder is not registered: it is not a
/// credential, it is a mistake about to be reported, and redacting it would
/// hide the report.
fn remember(value: &str) -> String {
    if !is_template(value) {
        record_secret(value);
    }
    value.to_string()
}

// ---------------------------------------------------------------------------
// Producing the header
// ---------------------------------------------------------------------------

/// The `Authorization` value `auth` presents, fetching an OAuth2 token when the
/// run does not already hold a live one.
///
/// `force_refresh` discards the cached token first — the answer to a 401 from
/// an API that decided the token is no longer good.
pub async fn authorization_header(
    client: &reqwest::Client,
    cache: &TokenCache,
    auth: &EffectiveAuth,
    force_refresh: bool,
) -> Result<Option<String>, String> {
    match &auth.spec {
        AuthSpec::None => Ok(None),
        AuthSpec::Bearer { token } => Ok(Some(remember(&format!("Bearer {token}")))),
        AuthSpec::Basic { username, password } => {
            Ok(Some(remember(&basic_value(username, password))))
        }
        AuthSpec::OAuth2(cfg) => {
            let key = cache_key(cfg);
            if force_refresh {
                cache.invalidate(&key);
            } else if let Some(header) = cache.get(&key) {
                return Ok(Some(header));
            }
            if !cfg.token_url.starts_with("http://") && !cfg.token_url.starts_with("https://") {
                return Err(format!(
                    "auth_error: {}: 'tokenUrl' is not an absolute http(s) URL after rendering \
                     (got '{}')",
                    auth.origin, cfg.token_url
                ));
            }
            let (header, ttl) = fetch_token(client, cfg, &auth.origin).await?;
            cache.put(key, header.clone(), ttl);
            Ok(Some(header))
        }
    }
}

/// One client-credentials exchange. Returns the finished header value and how
/// long it may be reused.
async fn fetch_token(
    client: &reqwest::Client,
    cfg: &OAuth2Config,
    origin: &str,
) -> Result<(String, Option<Duration>), String> {
    let scope = cfg.scopes.join(" ");
    let mut form: Vec<(&str, &str)> = vec![("grant_type", "client_credentials")];
    if !scope.is_empty() {
        form.push(("scope", scope.as_str()));
    }

    let mut request = client.post(&cfg.token_url);
    match cfg.client_auth {
        ClientAuth::Basic => {
            request = request.header(
                "authorization",
                remember(&basic_value(&cfg.client_id, &cfg.client_secret)),
            );
        }
        ClientAuth::Body => {
            form.push(("client_id", cfg.client_id.as_str()));
            form.push(("client_secret", cfg.client_secret.as_str()));
        }
    }

    let response = request
        .form(&form)
        .header("accept", "application/json")
        .send()
        .await
        .map_err(|e| {
            format!(
                "auth_error: {origin}: token request to {} failed: {e}",
                cfg.token_url
            )
        })?;

    let status = response.status().as_u16();
    let body = response.text().await.unwrap_or_default();
    if !(200..300).contains(&status) {
        return Err(format!(
            "auth_error: {origin}: token endpoint {} answered {status}: {}",
            cfg.token_url,
            excerpt(&body)
        ));
    }

    let parsed: serde_json::Value = serde_json::from_str(&body).map_err(|e| {
        format!(
            "auth_error: {origin}: token endpoint {} answered {status} with a body that is not \
             JSON: {e}",
            cfg.token_url
        )
    })?;

    let token = parsed
        .get("access_token")
        .and_then(|v| v.as_str())
        .filter(|t| !t.trim().is_empty())
        .ok_or_else(|| {
            format!(
                "auth_error: {origin}: token endpoint {} answered {status} without an \
                 'access_token'",
                cfg.token_url
            )
        })?;
    record_secret(token);

    let token_type = parsed
        .get("token_type")
        .and_then(|v| v.as_str())
        .filter(|t| !t.trim().is_empty())
        .unwrap_or("Bearer");
    // Providers spell it `bearer`, `Bearer` and `BEARER`; the header is
    // case-insensitive by the RFC but not by every server that reads it.
    let token_type = if token_type.eq_ignore_ascii_case("bearer") {
        "Bearer"
    } else {
        token_type
    };

    let ttl = parsed
        .get("expires_in")
        .and_then(|v| v.as_u64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
        .map(|secs| Duration::from_secs(secs.saturating_sub(EXPIRY_MARGIN_SECS).max(1)));

    Ok((remember(&format!("{token_type} {token}")), ttl))
}

/// Enough of a failing body to recognise the problem, not enough to paste a
/// page of HTML into a step message.
fn excerpt(body: &str) -> String {
    let flat = body.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() > 200 {
        format!("{}...", flat.chars().take(200).collect::<String>())
    } else {
        flat
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(yaml: &str) -> Result<AuthSpec, String> {
        let value: serde_yaml::Value = serde_yaml::from_str(yaml).expect("valid yaml");
        AuthSpec::from_yaml(&value)
    }

    #[test]
    fn the_three_schemes_and_the_opt_out_parse() {
        assert_eq!(parse("none").expect("bare none"), AuthSpec::None);
        assert_eq!(parse("type: none").expect("explicit none"), AuthSpec::None);
        assert_eq!(
            parse("type: bearer\ntoken: t-123").expect("bearer"),
            AuthSpec::Bearer { token: "t-123".to_string() }
        );
        assert_eq!(
            parse("type: basic\nusername: ada\npassword: lovelace").expect("basic"),
            AuthSpec::Basic {
                username: "ada".to_string(),
                password: "lovelace".to_string()
            }
        );
        assert_eq!(
            parse(
                "type: oauth2\ntokenUrl: https://id.example.com/token\nclientId: id\n\
                 clientSecret: sec\nscopes: [read, write]"
            )
            .expect("oauth2"),
            AuthSpec::OAuth2(OAuth2Config {
                token_url: "https://id.example.com/token".to_string(),
                client_id: "id".to_string(),
                client_secret: "sec".to_string(),
                scopes: vec!["read".to_string(), "write".to_string()],
                client_auth: ClientAuth::Body,
            })
        );
    }

    #[test]
    fn a_malformed_block_says_what_is_wrong_with_it() {
        // The reason this type is not an untagged derive: each of these would
        // otherwise read "data did not match any variant".
        assert!(parse("type: bearer").unwrap_err().contains("'token' is required"));
        assert!(parse("type: bearer\ntoken: ''").unwrap_err().contains("must not be empty"));
        assert!(parse("token: t").unwrap_err().contains("'type' is required"));
        assert!(parse("type: hawk").unwrap_err().contains("unsupported type 'hawk'"));
        assert!(parse("off").unwrap_err().contains("expected 'none'"));
        assert!(parse("type: basic\nusername: a").unwrap_err().contains("'password' is required"));

        let typo = parse(
            "type: oauth2\ntokenURL: https://id.example.com/token\nclientId: i\nclientSecret: s",
        )
        .unwrap_err();
        assert!(typo.contains("unknown field 'tokenURL'"), "unexpected: {typo}");

        let relative = parse("type: oauth2\ntokenUrl: /token\nclientId: i\nclientSecret: s")
            .unwrap_err();
        assert!(relative.contains("absolute http(s) URL"), "unexpected: {relative}");
    }

    #[test]
    fn a_templated_token_url_is_accepted_and_checked_after_rendering() {
        let spec = parse("type: oauth2\ntokenUrl: '{{authHost}}/token'\nclientId: i\nclientSecret: s")
            .expect("a template cannot be judged at parse time");
        let rendered = spec.rendered(|s| s.replace("{{authHost}}", "https://id.example.com"));
        assert_eq!(
            rendered,
            AuthSpec::OAuth2(OAuth2Config {
                token_url: "https://id.example.com/token".to_string(),
                client_id: "i".to_string(),
                client_secret: "s".to_string(),
                scopes: Vec::new(),
                client_auth: ClientAuth::Body,
            })
        );
    }

    #[tokio::test]
    async fn a_static_scheme_produces_its_header_and_hides_it_from_reports() {
        crate::secrets::reset_secrets_for_test();
        let client = reqwest::Client::new();
        let cache = TokenCache::new();

        let bearer = EffectiveAuth::new(
            AuthSpec::Bearer { token: "tok-abcdef".to_string() },
            "environment 'ci'",
        );
        let header = authorization_header(&client, &cache, &bearer, false)
            .await
            .expect("static schemes need no request")
            .expect("bearer presents a header");
        assert_eq!(header, "Bearer tok-abcdef");
        assert_eq!(
            crate::secrets::redact("authorization: Bearer tok-abcdef"),
            format!("authorization: {}", crate::secrets::REDACTED),
            "the header a report would show must already be redactable"
        );

        let basic = EffectiveAuth::new(
            AuthSpec::Basic {
                username: "ada".to_string(),
                password: "lovelace".to_string(),
            },
            "environment 'ci'",
        );
        let header = authorization_header(&client, &cache, &basic, false)
            .await
            .expect("static")
            .expect("basic presents a header");
        assert_eq!(header, "Basic YWRhOmxvdmVsYWNl");
        assert!(
            crate::secrets::redact("Basic YWRhOmxvdmVsYWNl").contains(crate::secrets::REDACTED),
            "the base64 blob is the credential on the wire, so it is what has to be hidden"
        );
    }

    #[tokio::test]
    async fn none_presents_nothing() {
        let client = reqwest::Client::new();
        let cache = TokenCache::new();
        let auth = EffectiveAuth::new(AuthSpec::None, "step 'log in'");
        assert_eq!(
            authorization_header(&client, &cache, &auth, false).await.expect("no request"),
            None
        );
        assert_eq!(cache.len(), 0);
    }

    #[test]
    fn credential_sets_are_told_apart_but_a_repeat_is_the_same_key() {
        let base = OAuth2Config {
            token_url: "https://id.example.com/token".to_string(),
            client_id: "id".to_string(),
            client_secret: "sec".to_string(),
            scopes: vec!["read".to_string()],
            client_auth: ClientAuth::Body,
        };
        let same = base.clone();
        let other_scope = OAuth2Config { scopes: vec!["write".to_string()], ..base.clone() };
        let other_secret = OAuth2Config { client_secret: "rotated".to_string(), ..base.clone() };

        assert_eq!(cache_key(&base), cache_key(&same));
        assert_ne!(cache_key(&base), cache_key(&other_scope));
        assert_ne!(
            cache_key(&base),
            cache_key(&other_secret),
            "a rotated secret must buy its own token, not reuse the old one"
        );
    }

    #[test]
    fn a_cached_token_is_returned_until_it_expires_and_never_after_invalidation() {
        let cache = TokenCache::new();
        cache.put("k".to_string(), "Bearer one".to_string(), Some(Duration::from_secs(60)));
        assert_eq!(cache.get("k").as_deref(), Some("Bearer one"));

        cache.put("k".to_string(), "Bearer two".to_string(), Some(Duration::from_millis(0)));
        assert_eq!(cache.get("k"), None, "an expired token is not handed out");

        cache.put("k".to_string(), "Bearer three".to_string(), None);
        assert_eq!(
            cache.get("k").as_deref(),
            Some("Bearer three"),
            "no advertised lifetime means hold it for the run"
        );
        cache.invalidate("k");
        assert_eq!(cache.get("k"), None, "a 401 throws the token away");
    }

    #[test]
    fn a_body_excerpt_stays_short_and_on_one_line() {
        assert_eq!(excerpt("  invalid_client\n  bad id  "), "invalid_client bad id");
        let long = "x".repeat(500);
        assert_eq!(excerpt(&long).chars().count(), 203);
    }
}
