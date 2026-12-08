//! Browser sign-in for the first-party Atlassian MCP v2 resource.

use std::fmt;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::blocking::{Client, RequestBuilder, Response};
use reqwest::{StatusCode, Url};
use serde::{Deserialize, Deserializer, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

const RESOURCE: &str = "https://mcp.atlassian.com/v2/mcp";
const RESOURCE_METADATA: &str =
    "https://mcp.atlassian.com/.well-known/oauth-protected-resource/v2/mcp";
const SCOPES: &str = "read:me read:account read:jira:agent-interface search:jira:agent-interface";
const OFFLINE_ACCESS: &str = "offline_access";
const CALLBACK_PATH: &str = "/oauth/callback";
const HTTP_TIMEOUT: Duration = Duration::from_secs(15);
const CALLBACK_TIMEOUT: Duration = Duration::from_secs(180);
const CONNECTION_TIMEOUT: Duration = Duration::from_secs(2);
const POLL_INTERVAL: Duration = Duration::from_millis(25);
const MAX_JSON: usize = 64 * 1024;
const MAX_CALLBACK_HEADERS: usize = 8 * 1024;

pub struct Authorization {
    pub access_token: Zeroizing<String>,
    pub refresh: Option<RefreshCredential>,
}

/// A public-client refresh credential bound to its issuer and the fixed MCP v2 resource.
pub struct RefreshCredential {
    issuer: String,
    client_id: String,
    scope: String,
    refresh_token: Zeroizing<String>,
}

impl RefreshCredential {
    /// Encode the credential for secret storage. The result contains the refresh token.
    pub fn encode(&self) -> Result<Zeroizing<Vec<u8>>> {
        self.validate()?;
        // Versioned record; validated fields cannot contain the newline separator.
        let mut bytes = Zeroizing::new(Vec::with_capacity(self.encoded_len()));
        bytes.extend_from_slice(b"1\n");
        bytes.extend_from_slice(self.issuer.as_bytes());
        bytes.push(b'\n');
        bytes.extend_from_slice(self.client_id.as_bytes());
        bytes.push(b'\n');
        bytes.extend_from_slice(self.scope.as_bytes());
        bytes.push(b'\n');
        bytes.extend_from_slice(self.refresh_token.as_bytes());
        Ok(bytes)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        ensure!(
            bytes.len() <= MAX_JSON,
            "OAuth refresh credential too large"
        );
        let record =
            std::str::from_utf8(bytes).map_err(|_| anyhow!("invalid OAuth refresh credential"))?;
        let mut fields = record.splitn(5, '\n');
        let [
            Some("1"),
            Some(issuer),
            Some(client_id),
            Some(scope),
            Some(refresh_token),
        ] = std::array::from_fn(|_| fields.next())
        else {
            bail!("invalid OAuth refresh credential");
        };
        let credential = Self {
            issuer: issuer.to_owned(),
            client_id: client_id.to_owned(),
            scope: scope.to_owned(),
            refresh_token: Zeroizing::new(refresh_token.to_owned()),
        };
        credential.validate()?;
        Ok(credential)
    }

    fn validate(&self) -> Result<()> {
        ensure!(
            valid_credential_field(&self.issuer)
                && valid_credential_field(&self.client_id)
                && self.scope.bytes().all(|b| (b' '..=b'~').contains(&b))
                && scopes_are_subset(&self.scope, SCOPES, true)
                && valid_credential_field(&self.refresh_token),
            "invalid OAuth refresh credential"
        );
        ensure!(
            self.encoded_len() <= MAX_JSON,
            "OAuth refresh credential too large"
        );
        auth_url(&self.issuer)?;
        Ok(())
    }

    fn encoded_len(&self) -> usize {
        5 + self.issuer.len() + self.client_id.len() + self.scope.len() + self.refresh_token.len()
    }
}

fn valid_credential_field(value: &str) -> bool {
    !value.trim().is_empty() && value.bytes().all(|b| (b' '..=b'~').contains(&b))
}

#[derive(Debug)]
pub enum RefreshError {
    Rejected,
    UnusableResponse(anyhow::Error),
    Other(anyhow::Error),
}

impl fmt::Display for RefreshError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Rejected => f.write_str("Atlassian OAuth refresh credential rejected"),
            Self::Other(error) | Self::UnusableResponse(error) => fmt::Display::fmt(error, f),
        }
    }
}

impl std::error::Error for RefreshError {}

impl From<anyhow::Error> for RefreshError {
    fn from(error: anyhow::Error) -> Self {
        Self::Other(error)
    }
}

#[derive(Deserialize)]
struct ResourceMetadata {
    resource: String,
    authorization_servers: Vec<String>,
    #[serde(default)]
    scopes_supported: Vec<String>,
}

#[derive(Deserialize)]
struct AuthorizationMetadata {
    issuer: String,
    authorization_endpoint: Option<String>,
    token_endpoint: String,
    registration_endpoint: Option<String>,
    #[serde(default)]
    code_challenge_methods_supported: Vec<String>,
    #[serde(default)]
    token_endpoint_auth_methods_supported: Vec<String>,
    #[serde(default)]
    grant_types_supported: Vec<String>,
    #[serde(default)]
    scopes_supported: Vec<String>,
}

struct Endpoints {
    issuer: String,
    authorize: Url,
    token: Url,
    register: Url,
    refresh_supported: bool,
    offline_access_supported: bool,
}

#[derive(Serialize)]
struct RegistrationRequest<'a> {
    client_name: &'static str,
    redirect_uris: [&'a str; 1],
    grant_types: &'static [&'static str],
    response_types: [&'static str; 1],
    token_endpoint_auth_method: &'static str,
    scope: &'a str,
}

#[derive(Deserialize)]
struct Registration {
    client_id: String,
    redirect_uris: Vec<String>,
    token_endpoint_auth_method: String,
    grant_types: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct Token {
    #[serde(deserialize_with = "deserialize_token")]
    access_token: Zeroizing<String>,
    #[serde(default, deserialize_with = "deserialize_optional_token")]
    refresh_token: Option<Zeroizing<String>>,
    token_type: String,
    scope: Option<String>,
}

fn deserialize_token<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Zeroizing<String>, D::Error> {
    String::deserialize(deserializer).map(Zeroizing::new)
}

fn deserialize_optional_token<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Zeroizing<String>>, D::Error> {
    Option::<String>::deserialize(deserializer).map(|token| token.map(Zeroizing::new))
}

/// Obtain an Atlassian MCP v2 authorization without persisting credentials here.
pub fn sign_in(
    cancelled: &AtomicBool,
    saved_token_env: Option<&str>,
    remember: bool,
) -> Result<Authorization> {
    check_cancelled(cancelled)?;
    let http = oauth_client()?;
    let (metadata, offline_access) = discover(&http, cancelled, None)?;
    let endpoints = sign_in_endpoints(metadata, offline_access)?;
    authorize(&http, endpoints, cancelled, remember, |url| {
        open_browser(url, saved_token_env)
    })
}

/// Exchange a stored credential at the rediscovered, issuer-pinned token endpoint.
pub fn refresh(
    credential: RefreshCredential,
    cancelled: &AtomicBool,
) -> std::result::Result<Authorization, RefreshError> {
    check_cancelled(cancelled)?;
    credential.validate()?;
    let http = oauth_client()?;
    let (metadata, _) = discover(&http, cancelled, Some(&credential.issuer))?;
    let token_endpoint = auth_url(&metadata.token_endpoint)?;
    exchange_refresh(&http, token_endpoint, credential, cancelled)
}

fn authorize(
    http: &Client,
    endpoints: Endpoints,
    cancelled: &AtomicBool,
    remember: bool,
    launch: impl FnOnce(&Url) -> Result<()>,
) -> Result<Authorization> {
    check_cancelled(cancelled)?;
    let request_refresh = remember && endpoints.refresh_supported;
    let scope = if request_refresh && endpoints.offline_access_supported {
        format!("{SCOPES} {OFFLINE_ACCESS}")
    } else {
        SCOPES.to_owned()
    };
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).context("bind OAuth callback")?;
    listener
        .set_nonblocking(true)
        .context("configure OAuth callback")?;
    let port = listener
        .local_addr()
        .context("read OAuth callback address")?
        .port();
    let callback_host = format!("127.0.0.1:{port}");
    let redirect = Url::parse(&format!("http://{callback_host}{CALLBACK_PATH}"))
        .context("build OAuth callback URL")?;
    let state = random_value()?;
    let verifier = random_value()?;
    let challenge = pkce_challenge(&verifier);
    let grant_types: &[_] = if request_refresh {
        &["authorization_code", "refresh_token"]
    } else {
        &["authorization_code"]
    };
    let registration = register(
        http,
        endpoints.register,
        RegistrationRequest {
            client_name: "Workgents",
            redirect_uris: [redirect.as_str()],
            grant_types,
            response_types: ["code"],
            token_endpoint_auth_method: "none",
            scope: &scope,
        },
        cancelled,
    )?;

    // Honor an explicit downgrade; if DCR omits grants, token issuance decides.
    let request_refresh = request_refresh
        && registration
            .grant_types
            .as_ref()
            .is_none_or(|grants| grants.iter().any(|g| g == "refresh_token"));
    let scope = if request_refresh {
        scope.as_str()
    } else {
        SCOPES
    };
    let authorize = authorization_url(
        endpoints.authorize,
        &registration.client_id,
        redirect.as_str(),
        &state,
        &challenge,
        scope,
    );
    check_cancelled(cancelled)?;
    launch(&authorize)?;
    let code = wait_for_callback(
        listener,
        &redirect,
        &callback_host,
        &endpoints.issuer,
        &state,
        cancelled,
        Instant::now() + CALLBACK_TIMEOUT,
    )?;
    check_cancelled(cancelled)?;
    let token: Token = fetch_json(
        http.post(endpoints.token).form(&[
            ("grant_type", "authorization_code"),
            ("client_id", registration.client_id.as_str()),
            ("redirect_uri", redirect.as_str()),
            ("code", code.as_str()),
            ("code_verifier", verifier.as_str()),
            ("resource", RESOURCE),
        ]),
        "OAuth token exchange",
    )?;
    check_cancelled(cancelled)?;
    validate_token(&token, scope)?;
    let refresh = if request_refresh {
        token.refresh_token.map(|refresh_token| RefreshCredential {
            issuer: endpoints.issuer,
            client_id: registration.client_id,
            scope: token
                .scope
                .as_deref()
                .unwrap_or(scope)
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" "),
            refresh_token,
        })
    } else {
        None
    };
    if let Some(credential) = &refresh {
        credential.validate()?;
    }
    Ok(Authorization {
        access_token: token.access_token,
        refresh,
    })
}

fn check_cancelled(cancelled: &AtomicBool) -> Result<()> {
    ensure!(
        !cancelled.load(Ordering::Relaxed),
        "OAuth sign-in cancelled"
    );
    Ok(())
}

fn oauth_client() -> Result<Client> {
    Client::builder()
        .use_rustls_tls()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .connect_timeout(Duration::from_secs(5))
        .timeout(HTTP_TIMEOUT)
        .build()
        .map_err(|_| anyhow!("could not initialize OAuth HTTP client"))
}

fn send(request: RequestBuilder, stage: &str) -> Result<Response> {
    // Never attach request/response errors, URLs, or response bodies to diagnostics.
    request
        .header(reqwest::header::ACCEPT, "application/json")
        .timeout(HTTP_TIMEOUT)
        .send()
        .map_err(|_| anyhow!("{stage}: HTTP request failed"))
}

fn read_json_body(response: Response, stage: &str) -> Result<Zeroizing<Vec<u8>>> {
    let mut body = Zeroizing::new(Vec::with_capacity(MAX_JSON + 1));
    response
        .take((MAX_JSON + 1) as u64)
        .read_to_end(&mut body)
        .map_err(|_| anyhow!("{stage}: could not read HTTP response"))?;
    ensure!(body.len() <= MAX_JSON, "{stage}: HTTP response too large");
    Ok(body)
}

fn fetch_json<T: DeserializeOwned>(request: RequestBuilder, stage: &str) -> Result<T> {
    let response = send(request, stage)?;
    let status = response.status();
    ensure!(status.is_success(), "{stage}: HTTP {}", status.as_u16());
    let body = read_json_body(response, stage)?;
    serde_json::from_slice(&body).map_err(|_| anyhow!("{stage}: invalid JSON response"))
}

#[derive(Deserialize)]
struct TokenError {
    error: TokenErrorCode,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum TokenErrorCode {
    InvalidGrant,
    InvalidClient,
}

fn exchange_refresh(
    http: &Client,
    endpoint: Url,
    mut credential: RefreshCredential,
    cancelled: &AtomicBool,
) -> std::result::Result<Authorization, RefreshError> {
    const STAGE: &str = "OAuth token refresh";
    check_cancelled(cancelled)?;
    let response = send(
        http.post(endpoint).form(&[
            ("grant_type", "refresh_token"),
            ("client_id", credential.client_id.as_str()),
            ("refresh_token", credential.refresh_token.as_str()),
            ("resource", RESOURCE),
        ]),
        STAGE,
    )?;
    let status = response.status();
    if !status.is_success() {
        if matches!(status, StatusCode::BAD_REQUEST | StatusCode::UNAUTHORIZED) {
            let body = read_json_body(response, STAGE)?;
            if let Ok(TokenError {
                error: TokenErrorCode::InvalidGrant | TokenErrorCode::InvalidClient,
            }) = serde_json::from_slice(&body)
            {
                return Err(RefreshError::Rejected);
            }
        }
        return Err(anyhow!("{STAGE}: HTTP {}", status.as_u16()).into());
    }
    let body = read_json_body(response, STAGE).map_err(RefreshError::UnusableResponse)?;
    let token: Token = serde_json::from_slice(&body)
        .map_err(|_| RefreshError::UnusableResponse(anyhow!("{STAGE}: invalid JSON response")))?;
    validate_token(&token, &credential.scope).map_err(RefreshError::UnusableResponse)?;
    if let Some(replacement) = token.refresh_token {
        credential.refresh_token = replacement;
        credential
            .validate()
            .map_err(RefreshError::UnusableResponse)?;
    }
    // Once a refresh is sent, deliver its result even if cancelled: it may have rotated
    // the refresh token and invalidated the credential still in storage.
    Ok(Authorization {
        access_token: token.access_token,
        refresh: Some(credential),
    })
}

fn auth_url(value: &str) -> Result<Url> {
    let url = Url::parse(value).map_err(|_| anyhow!("invalid Atlassian OAuth URL"))?;
    ensure!(
        url.scheme() == "https"
            && url.host_str() == Some("auth.atlassian.com")
            && url.port_or_known_default() == Some(443)
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "untrusted Atlassian OAuth URL"
    );
    Ok(url)
}

fn issuer_from_resource(
    resource: ResourceMetadata,
    expected_issuer: Option<&str>,
) -> Result<String> {
    ensure!(
        resource.resource == RESOURCE,
        "unexpected Atlassian OAuth resource"
    );
    let [issuer]: [String; 1] = resource
        .authorization_servers
        .try_into()
        .map_err(|_| anyhow!("expected one Atlassian OAuth authorization server"))?;
    ensure!(
        expected_issuer.is_none_or(|expected| issuer == expected),
        "Atlassian OAuth issuer mismatch"
    );
    Ok(issuer)
}

fn issuer_metadata_url(issuer: &str) -> Result<Url> {
    let url = auth_url(issuer)?;
    // RFC 8414 inserts the well-known name before the issuer path.
    let path = format!(
        "/.well-known/oauth-authorization-server{}",
        url.path().trim_end_matches('/')
    );
    let mut metadata = url;
    metadata.set_path(&path);
    Ok(metadata)
}

fn sign_in_endpoints(
    metadata: AuthorizationMetadata,
    resource_offline_access: bool,
) -> Result<Endpoints> {
    ensure!(
        metadata
            .code_challenge_methods_supported
            .iter()
            .any(|m| m == "S256"),
        "Atlassian OAuth requires PKCE S256 support"
    );
    ensure!(
        metadata
            .token_endpoint_auth_methods_supported
            .iter()
            .any(|m| m == "none"),
        "Atlassian OAuth requires public client support"
    );
    Ok(Endpoints {
        issuer: metadata.issuer,
        authorize: auth_url(
            metadata
                .authorization_endpoint
                .as_deref()
                .context("missing OAuth authorization endpoint")?,
        )?,
        token: auth_url(&metadata.token_endpoint)?,
        register: auth_url(
            metadata
                .registration_endpoint
                .as_deref()
                .context("missing OAuth registration endpoint")?,
        )?,
        refresh_supported: metadata
            .grant_types_supported
            .iter()
            .any(|g| g == "refresh_token"),
        offline_access_supported: resource_offline_access
            || metadata
                .scopes_supported
                .iter()
                .any(|s| s == OFFLINE_ACCESS),
    })
}

fn discover(
    http: &Client,
    cancelled: &AtomicBool,
    expected_issuer: Option<&str>,
) -> Result<(AuthorizationMetadata, bool)> {
    let resource: ResourceMetadata = fetch_json(
        http.get(RESOURCE_METADATA),
        "OAuth protected resource discovery",
    )?;
    let offline_access = resource
        .scopes_supported
        .iter()
        .any(|s| s == OFFLINE_ACCESS);
    let issuer = issuer_from_resource(resource, expected_issuer)?;
    let url = issuer_metadata_url(&issuer)?;
    check_cancelled(cancelled)?;
    let metadata: AuthorizationMetadata =
        fetch_json(http.get(url), "OAuth authorization server discovery")?;
    ensure!(metadata.issuer == issuer, "Atlassian OAuth issuer mismatch");
    Ok((metadata, offline_access))
}

fn register(
    http: &Client,
    endpoint: Url,
    request: RegistrationRequest<'_>,
    cancelled: &AtomicBool,
) -> Result<Registration> {
    check_cancelled(cancelled)?;
    let registration: Registration = fetch_json(
        http.post(endpoint).json(&request),
        "OAuth client registration",
    )?;
    ensure!(
        !registration.client_id.trim().is_empty()
            && registration.redirect_uris == request.redirect_uris
            && registration.token_endpoint_auth_method == "none",
        "Atlassian OAuth registration did not confirm the public loopback client"
    );
    Ok(registration)
}

fn random_value() -> Result<Zeroizing<String>> {
    let mut bytes = Zeroizing::new([0u8; 32]);
    getrandom::fill(bytes.as_mut()).map_err(|_| anyhow!("could not generate OAuth randomness"))?;
    Ok(Zeroizing::new(URL_SAFE_NO_PAD.encode(bytes.as_ref())))
}

fn pkce_challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

fn authorization_url(
    mut endpoint: Url,
    client_id: &str,
    redirect: &str,
    state: &str,
    challenge: &str,
    scope: &str,
) -> Url {
    endpoint.query_pairs_mut().extend_pairs([
        ("response_type", "code"),
        ("client_id", client_id),
        ("redirect_uri", redirect),
        ("scope", scope),
        ("resource", RESOURCE),
        ("state", state),
        ("code_challenge", challenge),
        ("code_challenge_method", "S256"),
    ]);
    endpoint
}

fn scopes_are_subset(scope: &str, allowed: &str, allow_offline_access: bool) -> bool {
    scope.split_whitespace().all(|s| {
        (allow_offline_access && s == OFFLINE_ACCESS)
            || allowed.split_whitespace().any(|allowed| allowed == s)
    })
}

fn validate_token(token: &Token, allowed_scope: &str) -> Result<()> {
    ensure!(
        token.token_type.eq_ignore_ascii_case("Bearer")
            && !token.access_token.is_empty()
            && token.access_token.bytes().all(|b| b.is_ascii_graphic()),
        "Atlassian OAuth did not return a usable bearer token"
    );
    if let Some(scope) = &token.scope {
        ensure!(
            scopes_are_subset(scope, allowed_scope, false),
            "Atlassian OAuth returned an unrequested scope"
        );
    }
    Ok(())
}

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
fn open_browser(url: &Url, saved_token_env: Option<&str>) -> Result<()> {
    #[cfg(target_os = "macos")]
    let mut command = Command::new("/usr/bin/open");
    #[cfg(target_os = "linux")]
    let mut command = Command::new("xdg-open");
    #[cfg(target_os = "windows")]
    let mut command = {
        let mut command = Command::new("rundll32.exe");
        command.arg("url.dll,FileProtocolHandler");
        command
    };
    for name in crate::jira::DEFAULT_TOKEN_ENVS
        .into_iter()
        .chain(saved_token_env)
    {
        command.env_remove(name);
    }
    // The launcher can outlive us; its output must not expose the authorization URL.
    let mut child = command
        .arg(url.as_str())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|_| anyhow!("could not launch the default browser for OAuth"))?;
    // Detect quick failures without blocking on launchers that stay open with the browser.
    let deadline = Instant::now() + Duration::from_millis(250);
    while Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(_)) | Err(_) => bail!("could not open the default browser for OAuth"),
            Ok(None) => thread::sleep(POLL_INTERVAL),
        }
    }
    thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn open_browser(_: &Url, _: Option<&str>) -> Result<()> {
    bail!("default browser launch is unsupported on this platform");
}

enum Callback {
    Code(Zeroizing<String>),
    Denied,
    Ignore,
}

fn wait_for_callback(
    listener: TcpListener,
    redirect: &Url,
    callback_host: &str,
    issuer: &str,
    state: &str,
    cancelled: &AtomicBool,
    deadline: Instant,
) -> Result<Zeroizing<String>> {
    loop {
        check_cancelled(cancelled)?;
        ensure!(Instant::now() < deadline, "OAuth callback timed out");
        match listener.accept() {
            Ok((mut stream, _)) => {
                let request = read_callback(
                    &mut stream,
                    cancelled,
                    deadline.min(Instant::now() + CONNECTION_TIMEOUT),
                );
                check_cancelled(cancelled)?;
                let callback = request.as_deref().map_or(Callback::Ignore, |headers| {
                    parse_callback(headers, redirect, callback_host, issuer, state)
                });
                respond(&mut stream, &callback);
                match callback {
                    Callback::Code(code) => return Ok(code),
                    Callback::Denied => bail!("Atlassian OAuth authorization was not granted"),
                    Callback::Ignore => continue,
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => thread::sleep(POLL_INTERVAL),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => bail!("could not accept OAuth callback"),
        }
    }
}

fn read_callback(
    stream: &mut TcpStream,
    cancelled: &AtomicBool,
    deadline: Instant,
) -> Option<Zeroizing<Vec<u8>>> {
    stream.set_nonblocking(true).ok()?;
    let mut headers = Zeroizing::new(Vec::with_capacity(MAX_CALLBACK_HEADERS));
    let mut chunk = Zeroizing::new([0u8; 1024]);
    while Instant::now() < deadline && !cancelled.load(Ordering::Relaxed) {
        match stream.read(chunk.as_mut()) {
            Ok(n) if n != 0 && headers.len() + n <= MAX_CALLBACK_HEADERS => {
                let start = headers.len().saturating_sub(3);
                headers.extend_from_slice(&chunk[..n]);
                if let Some(end) = headers[start..]
                    .windows(4)
                    .position(|bytes| bytes == b"\r\n\r\n")
                {
                    let end = start + end + 4;
                    // Reject pipelined requests or a body already in the buffer.
                    return (end == headers.len()).then_some(headers);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => thread::sleep(POLL_INTERVAL),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            _ => return None,
        }
    }
    None
}

fn parse_callback(
    headers: &[u8],
    redirect: &Url,
    callback_host: &str,
    issuer: &str,
    expected_state: &str,
) -> Callback {
    let Ok(headers) = std::str::from_utf8(headers) else {
        return Callback::Ignore;
    };
    let mut lines = headers.split("\r\n");
    let mut request_line = lines.next().unwrap_or_default().split(' ');
    let (Some("GET"), Some(target), Some("HTTP/1.1"), None) = (
        request_line.next(),
        request_line.next(),
        request_line.next(),
        request_line.next(),
    ) else {
        return Callback::Ignore;
    };
    let Some((path, query)) = target.split_once('?') else {
        return Callback::Ignore;
    };
    if path != redirect.path() || !query.bytes().all(|b| b.is_ascii_graphic() && b != b'#') {
        return Callback::Ignore;
    }
    let mut host = None;
    for line in lines.take_while(|line| !line.is_empty()) {
        let Some((name, value)) = line.split_once(':') else {
            return Callback::Ignore;
        };
        if name.eq_ignore_ascii_case("host") && host.replace(value.trim()).is_some() {
            return Callback::Ignore;
        }
    }
    if host != Some(callback_host) {
        return Callback::Ignore;
    }
    let mut url = redirect.clone();
    url.set_query(Some(query));
    let (mut state, mut code, mut error, mut response_issuer) = (None, None, None, None);
    for (key, value) in url.query_pairs() {
        let slot = match key.as_ref() {
            "state" => &mut state,
            "code" => &mut code,
            "error" => &mut error,
            "iss" => &mut response_issuer,
            _ => continue,
        };
        if slot.replace(Zeroizing::new(value.into_owned())).is_some() {
            return Callback::Ignore;
        }
    }
    if state.as_ref().map(|state| state.as_str()) != Some(expected_state)
        || response_issuer.is_some_and(|value| value.as_str() != issuer)
    {
        return Callback::Ignore;
    }
    match (code, error) {
        (Some(code), None) if !code.is_empty() => Callback::Code(code),
        (None, Some(error)) if !error.is_empty() => Callback::Denied,
        _ => Callback::Ignore,
    }
}

fn respond(stream: &mut TcpStream, callback: &Callback) {
    let (status, body) = match callback {
        Callback::Code(_) => (
            "200 OK",
            "Authorization received. You can close this tab and return to Workgents.",
        ),
        Callback::Denied => (
            "200 OK",
            "Authorization was not granted. You can close this tab and return to Workgents.",
        ),
        Callback::Ignore => ("400 Bad Request", "Not an expected OAuth callback."),
    };
    // Best effort on an already nonblocking socket; a slow browser must not hold up sign-in.
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\n\r\n{body}",
        body.len()
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::io::{BufRead, BufReader};

    use serde_json::{Value, json};

    const ISSUER: &str = "https://auth.atlassian.com/VCeDsk8ZHncYF1g234fKtc4lNipbBhu3";
    const HOST: &str = "127.0.0.1:12345";

    #[test]
    fn discovery_paths_and_origin() {
        assert_eq!(
            issuer_metadata_url(ISSUER).unwrap().as_str(),
            "https://auth.atlassian.com/.well-known/oauth-authorization-server/VCeDsk8ZHncYF1g234fKtc4lNipbBhu3"
        );
        assert!(auth_url("https://auth.atlassian.com:443/authorize").is_ok());
        for url in [
            "http://auth.atlassian.com/authorize",
            "https://auth.atlassian.com:8443/authorize",
            "https://auth.atlassian.com.evil.test/authorize",
            "https://user:pass@auth.atlassian.com/authorize",
            "https://auth.atlassian.com/authorize#fragment",
        ] {
            assert!(auth_url(url).is_err(), "accepted {url}");
        }
        assert!(
            issuer_from_resource(
                ResourceMetadata {
                    resource: format!("{RESOURCE}?site=example"),
                    authorization_servers: vec![ISSUER.into()],
                    scopes_supported: vec![],
                },
                Some(ISSUER),
            )
            .is_err()
        );
        let resource = || ResourceMetadata {
            resource: RESOURCE.into(),
            authorization_servers: vec![ISSUER.into()],
            scopes_supported: vec![],
        };
        assert_eq!(
            issuer_from_resource(resource(), Some(ISSUER)).unwrap(),
            ISSUER
        );
        assert!(
            issuer_from_resource(resource(), Some("https://auth.atlassian.com/other")).is_err()
        );
    }

    #[test]
    fn refresh_discovery_uses_grant_and_scope_metadata() -> Result<()> {
        for (grant_types, scope_on_resource, scope_on_issuer, expected) in [
            (None, false, false, (false, false)),
            (Some(vec!["authorization_code"]), true, false, (false, true)),
            (Some(vec!["refresh_token"]), true, false, (true, true)),
            (Some(vec!["refresh_token"]), false, true, (true, true)),
            (Some(vec!["refresh_token"]), false, false, (true, false)),
        ] {
            let mut metadata = json!({
                "issuer": ISSUER,
                "authorization_endpoint": "https://auth.atlassian.com/authorize",
                "token_endpoint": "https://auth.atlassian.com/oauth/token",
                "registration_endpoint": "https://auth.atlassian.com/dcr/register",
                "code_challenge_methods_supported": ["S256"],
                "token_endpoint_auth_methods_supported": ["none"],
            });
            if let Some(grants) = grant_types {
                metadata["grant_types_supported"] = json!(grants);
            }
            if scope_on_issuer {
                metadata["scopes_supported"] = json!([OFFLINE_ACCESS]);
            }
            let endpoints =
                sign_in_endpoints(serde_json::from_value(metadata)?, scope_on_resource)?;
            assert_eq!(
                (
                    endpoints.refresh_supported,
                    endpoints.offline_access_supported
                ),
                expected
            );
        }
        Ok(())
    }

    #[test]
    fn pkce_vector_and_authorization_parameters() {
        let challenge = pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk");
        assert_eq!(challenge, "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
        let redirect = format!("http://{HOST}{CALLBACK_PATH}");
        let url = authorization_url(
            auth_url("https://auth.atlassian.com/authorize").unwrap(),
            "test-client",
            &redirect,
            "test-state",
            &challenge,
            SCOPES,
        );
        let params: HashMap<_, _> = url.query_pairs().collect();
        assert_eq!(params.len(), 8);
        assert_eq!(params["response_type"], "code");
        assert_eq!(params["client_id"], "test-client");
        assert_eq!(params["redirect_uri"], redirect);
        assert_eq!(params["scope"], SCOPES);
        assert_eq!(params["resource"], RESOURCE);
        assert_eq!(params["state"], "test-state");
        assert_eq!(params["code_challenge"], challenge);
        assert_eq!(params["code_challenge_method"], "S256");
    }

    fn read_mock_post(conn: &mut TcpStream, path: &str) -> Result<Vec<u8>> {
        conn.set_read_timeout(Some(CONNECTION_TIMEOUT))?;
        let mut reader = BufReader::new(conn);
        let mut line = String::new();
        reader.read_line(&mut line)?;
        assert_eq!(line.trim_end(), format!("POST /{path} HTTP/1.1"));
        let mut len = 0;
        loop {
            line.clear();
            ensure!(reader.read_line(&mut line)? > 0, "incomplete mock request");
            if line == "\r\n" {
                break;
            }
            let (name, value) = line.split_once(':').context("malformed mock header")?;
            if name.eq_ignore_ascii_case("content-length") {
                len = value.trim().parse()?;
            }
            assert!(!name.eq_ignore_ascii_case("authorization"));
        }
        let mut body = vec![0; len];
        reader.read_exact(&mut body)?;
        Ok(body)
    }

    fn write_mock_response(conn: &mut TcpStream, status: &str, response: &str) -> Result<()> {
        write!(
            conn,
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
            response.len()
        )?;
        Ok(())
    }

    #[test]
    fn mock_sign_in_registers_and_exchanges_a_loopback_code() -> Result<()> {
        for (
            remember,
            supports_grant,
            supports_scope,
            registers_refresh,
            issues_refresh,
            expected_grant,
            expected_scope,
        ) in [
            (false, true, true, false, true, false, false),
            (true, false, true, false, false, false, false),
            (true, true, false, true, true, true, false),
            (true, true, true, false, false, true, true),
            (true, true, true, true, false, true, true),
            (true, true, true, true, true, true, true),
        ] {
            mock_sign_in(
                remember,
                supports_grant,
                supports_scope,
                registers_refresh,
                issues_refresh,
                expected_grant,
                expected_scope,
            )?;
        }
        Ok(())
    }

    fn mock_sign_in(
        remember: bool,
        supports_grant: bool,
        supports_scope: bool,
        registers_refresh: bool,
        issues_refresh: bool,
        expected_grant: bool,
        expected_scope: bool,
    ) -> Result<()> {
        use std::sync::mpsc;

        let registration_scope = if expected_scope {
            format!("{SCOPES} {OFFLINE_ACCESS}")
        } else {
            SCOPES.to_owned()
        };
        let expected_scope = if registers_refresh {
            registration_scope.as_str()
        } else {
            SCOPES
        }
        .to_owned();
        let response_scope = expected_scope.clone();

        let server = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let base = Url::parse(&format!("http://{}/", server.local_addr()?))?;
        let endpoints = Endpoints {
            issuer: ISSUER.into(),
            authorize: base.join("authorize")?,
            token: base.join("token")?,
            register: base.join("register")?,
            refresh_supported: supports_grant,
            offline_access_supported: supports_scope,
        };
        let (challenge_tx, challenge_rx) = mpsc::channel();
        let handler = thread::spawn(move || -> Result<()> {
            let mut registered_redirect = String::new();
            for path in ["register", "token"] {
                let (mut conn, _) = server.accept()?;
                let body = read_mock_post(&mut conn, path)?;
                let response = if path == "register" {
                    let args: Value = serde_json::from_slice(&body)?;
                    assert_eq!(args["scope"], registration_scope);
                    let grants = if expected_grant {
                        json!(["authorization_code", "refresh_token"])
                    } else {
                        json!(["authorization_code"])
                    };
                    assert_eq!(args["grant_types"], grants);
                    assert_eq!(args["token_endpoint_auth_method"], "none");
                    registered_redirect = args["redirect_uris"][0].as_str().unwrap().to_owned();
                    let mut response = json!({"client_id":"mock-client", "redirect_uris":[registered_redirect], "token_endpoint_auth_method":"none"});
                    if expected_grant && !registers_refresh {
                        response["grant_types"] = json!(["authorization_code"]);
                    }
                    response
                } else {
                    let mut query = Url::parse("http://localhost/")?;
                    query.set_query(Some(std::str::from_utf8(&body)?));
                    let form: HashMap<_, _> = query.query_pairs().collect();
                    assert_eq!(form["grant_type"], "authorization_code");
                    assert_eq!(form["client_id"], "mock-client");
                    assert_eq!(form["redirect_uri"], registered_redirect);
                    assert_eq!(form["resource"], RESOURCE);
                    assert_eq!(form["code"], "mock-code");
                    assert_eq!(pkce_challenge(&form["code_verifier"]), challenge_rx.recv_timeout(CONNECTION_TIMEOUT)?);
                    let mut token = json!({"access_token":"mock-access-token", "token_type":"Bearer", "scope": response_scope});
                    if issues_refresh {
                        token["refresh_token"] = json!("mock-refresh-token");
                    }
                    token
                }.to_string();
                write_mock_response(&mut conn, "200 OK", &response)?;
            }
            Ok(())
        });
        let authorization = authorize(
            &oauth_client()?,
            endpoints,
            &AtomicBool::new(false),
            remember,
            |url| {
                let params: HashMap<_, _> = url.query_pairs().collect();
                assert_eq!(params["scope"], expected_scope);
                assert_eq!(params["code_challenge_method"], "S256");
                challenge_tx.send(params["code_challenge"].to_string())?;
                let redirect = Url::parse(&params["redirect_uri"])?;
                let port = redirect.port().context("missing mock callback port")?;
                let mut callback = TcpStream::connect((Ipv4Addr::LOCALHOST, port))?;
                write!(
                    callback,
                    "GET {CALLBACK_PATH}?code=mock-code&state={} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n",
                    params["state"]
                )?;
                Ok(())
            },
        )?;
        handler.join().expect("mock OAuth server panicked")?;
        assert_eq!(authorization.access_token.as_str(), "mock-access-token");
        assert_eq!(
            authorization.refresh.is_some(),
            registers_refresh && issues_refresh
        );
        if let Some(credential) = authorization.refresh {
            assert_eq!(credential.issuer, ISSUER);
            assert_eq!(credential.client_id, "mock-client");
            assert_eq!(credential.scope, expected_scope);
            assert_eq!(credential.refresh_token.as_str(), "mock-refresh-token");
        }
        Ok(())
    }

    fn mock_credential() -> RefreshCredential {
        RefreshCredential {
            issuer: ISSUER.into(),
            client_id: "mock-client".into(),
            scope: "read:me offline_access".into(),
            refresh_token: Zeroizing::new("mock+refresh/token=1".into()),
        }
    }

    #[test]
    fn refresh_credential_round_trips_and_redacts_invalid_storage() -> Result<()> {
        let original = mock_credential();
        let encoded = original.encode()?;
        let decoded = RefreshCredential::decode(&encoded)?;
        assert_eq!(decoded.issuer, original.issuer);
        assert_eq!(decoded.client_id, original.client_id);
        assert_eq!(decoded.scope, original.scope);
        assert_eq!(*decoded.refresh_token, *original.refresh_token);
        assert_eq!(decoded.encode()?.as_slice(), encoded.as_slice());
        for invalid in [
            String::new(),
            format!("2\n{ISSUER}\nmock-client\nread:me\nsynthetic-secret"),
            format!("1\n{ISSUER}\n\nread:me\nsynthetic-secret"),
            format!("1\n{ISSUER}\nmock-client\nread:me\n"),
            format!("1\n{ISSUER}\nmock-client\nread:me\nsynthetic-secret\n"),
            format!("1\n{ISSUER}\nmock-client\nwrite:jira:agent-interface\nsynthetic-secret"),
            "1\nhttps://example.test/issuer\nmock-client\nread:me\nsynthetic-secret".into(),
        ] {
            let error = RefreshCredential::decode(invalid.as_bytes()).err().unwrap();
            assert!(!format!("{error:?}").contains("synthetic-secret"));
        }
        assert!(RefreshCredential::decode(&[0xff]).is_err());
        assert!(RefreshCredential::decode(&vec![b'a'; MAX_JSON + 1]).is_err());
        Ok(())
    }

    #[test]
    fn mock_refresh_keeps_or_rotates_credential() -> Result<()> {
        let initial = mock_credential();
        let original = initial.refresh_token.as_str().to_owned();
        let response = mock_refresh(
            initial,
            &original,
            "200 OK",
            r#"{"access_token":"new-access","token_type":"Bearer","scope":"read:me offline_access"}"#,
        )??;
        assert_eq!(response.access_token.as_str(), "new-access");
        let credential = response.refresh.context("missing refresh credential")?;
        assert_eq!(credential.refresh_token.as_str(), original);
        let response = mock_refresh(
            credential,
            &original,
            "200 OK",
            r#"{"access_token":"newer-access","token_type":"Bearer","refresh_token":"rotated"}"#,
        )??;
        assert_eq!(response.access_token.as_str(), "newer-access");
        let credential = response.refresh.context("missing rotated credential")?;
        assert_eq!(credential.issuer, ISSUER);
        assert_eq!(credential.client_id, "mock-client");
        assert_eq!(credential.refresh_token.as_str(), "rotated");
        Ok(())
    }

    #[test]
    fn mock_refresh_classifies_and_redacts_errors() -> Result<()> {
        for (status, body, rejected) in [
            (
                "400 Bad Request",
                r#"{"error":"invalid_grant","error_description":"synthetic-secret"}"#,
                true,
            ),
            (
                "401 Unauthorized",
                r#"{"error":"invalid_client","error_description":"synthetic-secret"}"#,
                true,
            ),
            ("401 Unauthorized", "synthetic-secret", false),
            (
                "400 Bad Request",
                r#"{"error":"unauthorized_client","error_description":"synthetic-secret"}"#,
                false,
            ),
            (
                "503 Service Unavailable",
                r#"{"error":"invalid_grant","error_description":"synthetic-secret"}"#,
                false,
            ),
            (
                "200 OK",
                r#"{"access_token":"synthetic-secret","token_type":"DPoP"}"#,
                false,
            ),
            (
                "200 OK",
                r#"{"access_token":"synthetic-secret","token_type":"Bearer","scope":"read:me read:account"}"#,
                false,
            ),
        ] {
            let error = mock_refresh(mock_credential(), "mock+refresh/token=1", status, body)?
                .err()
                .context("expected refresh failure")?;
            assert_eq!(matches!(error, RefreshError::Rejected), rejected);
            assert_eq!(
                matches!(error, RefreshError::UnusableResponse(_)),
                status == "200 OK"
            );
            assert!(!format!("{error:?} {error}").contains("synthetic-secret"));
        }
        Ok(())
    }

    fn mock_refresh(
        credential: RefreshCredential,
        expected_token: &str,
        status: &str,
        response: &str,
    ) -> Result<std::result::Result<Authorization, RefreshError>> {
        let server = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let endpoint = Url::parse(&format!("http://{}/token", server.local_addr()?))?;
        let http = oauth_client()?;
        thread::scope(|scope| {
            let handler = scope.spawn(move || -> Result<()> {
                let (mut conn, _) = server.accept()?;
                let body = read_mock_post(&mut conn, "token")?;
                let mut query = Url::parse("http://localhost/")?;
                query.set_query(Some(std::str::from_utf8(&body)?));
                let form: HashMap<_, _> = query.query_pairs().collect();
                assert_eq!(form.len(), 4);
                assert_eq!(form["grant_type"], "refresh_token");
                assert_eq!(form["client_id"], "mock-client");
                assert_eq!(form["refresh_token"], expected_token);
                assert_eq!(form["resource"], RESOURCE);
                write_mock_response(&mut conn, status, response)
            });
            let result = exchange_refresh(&http, endpoint, credential, &AtomicBool::new(false));
            handler.join().expect("mock OAuth server panicked")?;
            Ok(result)
        })
    }

    #[test]
    fn cancelled_refresh_does_not_start_discovery() {
        let cancelled = AtomicBool::new(true);
        let Err(RefreshError::Other(error)) = refresh(mock_credential(), &cancelled) else {
            panic!("expected refresh cancellation");
        };
        assert_eq!(error.to_string(), "OAuth sign-in cancelled");
    }

    #[test]
    fn callback_requires_exact_target_and_matching_state() {
        let redirect = Url::parse(&format!("http://{HOST}{CALLBACK_PATH}")).unwrap();
        let parse = |target, host| {
            let request = format!("GET {target} HTTP/1.1\r\nHost: {host}\r\n\r\n");
            parse_callback(request.as_bytes(), &redirect, HOST, ISSUER, "good-state")
        };
        let Callback::Code(code) = parse("/oauth/callback?code=a%2Bb&state=good-state", HOST)
        else {
            panic!("valid callback rejected")
        };
        assert_eq!(code.as_str(), "a+b");
        assert!(matches!(
            parse("/oauth/callback?error=access_denied&state=good-state", HOST),
            Callback::Denied
        ));
        assert!(matches!(
            parse("/oauth/callback?code=x&state=good-state", "localhost:12345"),
            Callback::Ignore
        ));
        for target in [
            "http://127.0.0.1:12345/oauth/callback?code=x&state=good-state",
            "/oauth/./callback?code=x&state=good-state",
            "/oauth/callback/?code=x&state=good-state",
            "/oauth/callback?code=x",
            "/oauth/callback?code=x&state=bad-state",
            "/oauth/callback?code=x&state=good-state&state=good-state",
            "/oauth/callback?code=x&code=y&state=good-state",
            "/oauth/callback?code=x&error=access_denied&state=good-state",
            "/oauth/callback?code=x&state=good-state&iss=https://auth.atlassian.com/wrong",
        ] {
            assert!(
                matches!(parse(target, HOST), Callback::Ignore),
                "accepted {target}"
            );
        }
    }

    #[test]
    fn cancellation_interrupts_stalled_callback() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let host = address.to_string();
        let redirect = Url::parse(&format!("http://{host}{CALLBACK_PATH}")).unwrap();
        let mut stream = TcpStream::connect(address).unwrap();
        stream.write_all(b"GET /oauth/callback").unwrap();
        let cancelled = AtomicBool::new(false);
        thread::scope(|scope| {
            scope.spawn(|| {
                thread::sleep(Duration::from_millis(50));
                cancelled.store(true, Ordering::Relaxed);
            });
            let error = wait_for_callback(
                listener,
                &redirect,
                &host,
                ISSUER,
                "state",
                &cancelled,
                Instant::now() + Duration::from_secs(1),
            )
            .err()
            .unwrap();
            assert_eq!(error.to_string(), "OAuth sign-in cancelled");
        });
    }

    #[test]
    fn token_only_accepts_requested_bearer_scopes() {
        let parse = |json, allowed_scope| {
            validate_token(&serde_json::from_str(json).unwrap(), allowed_scope)
        };
        parse(
            r#"{"access_token":"synthetic-token","token_type":"Bearer","scope":"read:me"}"#,
            SCOPES,
        )
        .unwrap();
        let offline = r#"{"access_token":"synthetic-token","token_type":"Bearer","scope":"read:me offline_access"}"#;
        let error = parse(offline, SCOPES).unwrap_err();
        assert!(parse(offline, "read:me offline_access").is_ok());
        assert_eq!(
            error.to_string(),
            "Atlassian OAuth returned an unrequested scope"
        );
        assert!(
            parse(
                r#"{"access_token":"synthetic-token","token_type":"DPoP"}"#,
                SCOPES
            )
            .is_err()
        );
    }

    #[test]
    fn http_rejects_redirects_and_redacts_response_details() {
        let http = oauth_client().unwrap();
        for (response, expected) in [
            (
                "302 Found\r\nLocation: /synthetic-secret\r\nContent-Length: 0\r\n\r\n",
                "mock: HTTP 302",
            ),
            (
                "200 OK\r\nContent-Length: 16\r\n\r\nsynthetic-secret",
                "mock: invalid JSON response",
            ),
        ] {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let addr = listener.local_addr().unwrap();
            thread::scope(|scope| {
                scope.spawn(move || {
                    let (mut stream, _) = listener.accept().unwrap();
                    let _ = read_callback(
                        &mut stream,
                        &AtomicBool::new(false),
                        Instant::now() + CONNECTION_TIMEOUT,
                    )
                    .unwrap();
                    stream.set_nonblocking(false).unwrap();
                    stream.set_write_timeout(Some(CONNECTION_TIMEOUT)).unwrap();
                    write!(stream, "HTTP/1.1 {response}").unwrap();
                });
                let result =
                    fetch_json::<serde_json::Value>(http.get(format!("http://{addr}/")), "mock");
                assert_eq!(result.unwrap_err().to_string(), expected);
            });
        }
    }
}
