//! OAuth for a named, user-configured Streamable HTTP server. Never share a grant
//! with an ACP-supplied server, another address or an explicit Authorization header.
use super::*;
use crate::config::{freehand_home, load_settings, save_settings};
use crate::oauth::generate_pkce_pair;
use reqwest::{Client, RequestBuilder, Response};
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{sleep, timeout};
use url::Url;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Options {
    pub client_id: String,
    pub client_secret: String,
    pub scope: String,
    pub issuer: String,
}

#[derive(Clone, Serialize, Deserialize, Default)]
#[serde(default)]
struct Grant {
    resource: String,
    endpoint: String,
    client_id: String,
    registered_secret: String,
    access_token: String,
    refresh_token: String,
    expires: u64,
    revision: u64,
}

fn now() -> u64 {
    crate::session::now_unix() as u64
}

fn endpoint(raw: &str) -> Result<Url> {
    let url = Url::parse(raw).map_err(|_| anyhow!("Invalid MCP OAuth URL"))?;
    if raw
        .chars()
        .any(|c| c.is_control() || c.is_whitespace() || c == '\\')
        || !url.has_host()
        || url.fragment().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port() == Some(0)
        || !(url.scheme() == "https" || loopback(&url))
    {
        bail!("MCP OAuth requires HTTPS except on the loopback interface");
    }
    Ok(url)
}

fn loopback(url: &Url) -> bool {
    url.scheme() == "http" && matches!(url.host_str(), Some("127.0.0.1" | "[::1]"))
}

fn discovered(resource: &Url, raw: &str) -> Result<Url> {
    let url = endpoint(raw)?;
    if !loopback(resource) && loopback(&url) {
        bail!("Remote OAuth metadata cannot point to local HTTP endpoints");
    }
    Ok(url)
}

fn required<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    v[key]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| anyhow!("Missing OAuth {key}"))
}

async fn fetch(req: RequestBuilder) -> Result<(u16, Value)> {
    let mut res = req
        .header("Accept", "application/json")
        .send()
        .await
        .map_err(|_| anyhow!("MCP OAuth connection failed"))?;
    let status = res.status().as_u16();
    if res.status().is_redirection() {
        bail!("MCP OAuth redirects are not followed");
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = res
        .chunk()
        .await
        .map_err(|_| anyhow!("Incomplete MCP OAuth response"))?
    {
        if bytes.len() + chunk.len() > 1024 * 1024 {
            bail!("MCP OAuth response too large");
        }
        bytes.extend(chunk);
    }
    Ok((status, serde_json::from_slice(&bytes).unwrap_or_default()))
}

fn http() -> Result<Client> {
    Ok(Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(30))
        .build()?)
}

pub(super) fn challenge(response: &Response) -> Option<String> {
    response
        .headers()
        .get_all("WWW-Authenticate")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find_map(|s| {
            let (scheme, rest) = s.split_once(' ').unwrap_or((s, ""));
            scheme
                .eq_ignore_ascii_case("bearer")
                .then(|| rest.to_owned())
        })
}

fn parameter<'a>(header: &'a str, key: &str) -> Option<&'a str> {
    header.split(',').find_map(|part| {
        let (k, v) = part.trim().split_once('=')?;
        k.trim()
            .eq_ignore_ascii_case(key)
            .then(|| v.trim().trim_matches('"'))
    })
}

async fn discover(
    client: &Client,
    resource: &Url,
    header: &str,
    options: &Options,
) -> Result<(Value, String)> {
    let root = resource.origin().ascii_serialization();
    let path = resource.path().trim_end_matches('/');
    let mut issuer = root.clone();
    let mut scope = parameter(header, "scope").unwrap_or_default().to_owned();
    let mut urls = Vec::new();
    if let Some(raw) = parameter(header, "resource_metadata") {
        urls.push(raw.to_owned());
    }
    if !path.is_empty() {
        urls.push(format!("{root}/.well-known/oauth-protected-resource{path}"));
    }
    urls.push(format!("{root}/.well-known/oauth-protected-resource"));
    for raw in urls {
        let (status, doc) = fetch(client.get(discovered(resource, &raw)?)).await?;
        if status != 200 {
            continue;
        }
        if let Some(id) = doc["resource"].as_str() {
            let id = endpoint(id)?;
            if id.origin() != resource.origin() || id.path().trim_end_matches('/') != path {
                bail!("MCP resource metadata does not match the server");
            }
        }
        if let Some(url) = doc["authorization_servers"][0].as_str() {
            issuer = url.into();
        } else {
            continue;
        }
        if scope.is_empty() {
            if let Some(scopes) = doc["scopes_supported"].as_array() {
                scope = scopes
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(" ");
            }
        }
        break;
    }
    let url = discovered(resource, &issuer)?;
    if url.query().is_some() || (!options.issuer.is_empty() && issuer != options.issuer) {
        bail!("Unexpected MCP OAuth issuer");
    }
    let host = url.origin().ascii_serialization();
    let path = url.path().trim_end_matches('/');
    let mut seen = HashSet::new();
    for raw in [
        format!("{host}/.well-known/oauth-authorization-server{path}"),
        format!("{host}/.well-known/openid-configuration{path}"),
        format!("{host}{path}/.well-known/openid-configuration"),
        format!("{host}/.well-known/oauth-authorization-server"),
    ] {
        if !seen.insert(raw.clone()) {
            continue;
        }
        let (status, doc) = fetch(client.get(raw)).await?;
        if status != 200 || doc["authorization_endpoint"].is_null() {
            continue;
        }
        if doc["issuer"] != issuer {
            bail!("MCP OAuth issuer mismatch");
        }
        for field in ["authorization_endpoint", "token_endpoint"] {
            discovered(resource, required(&doc, field)?)?;
        }
        if let Some(methods) = doc.get("code_challenge_methods_supported") {
            if !methods
                .as_array()
                .is_some_and(|a| a.iter().any(|x| x == "S256"))
            {
                bail!("MCP server does not support PKCE S256");
            }
        }
        if !options.scope.is_empty() {
            scope = options.scope.clone();
        }
        return Ok((doc, scope));
    }
    bail!("No MCP authorization server metadata found")
}

fn store_path(name: &str) -> PathBuf {
    let key = hex::encode(Sha256::digest(name.trim().as_bytes()));
    freehand_home()
        .join("mcp-oauth")
        .join(format!("{key}.json"))
}

async fn lock(path: &Path, kind: &str) -> Result<fs::File> {
    crate::config::ensure_dir_0700(path.parent().unwrap())?;
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path.with_extension(kind))?;
    let wait = async {
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(file),
                Err(fs::TryLockError::WouldBlock) if kind == "login" => {
                    bail!("An MCP sign-in is already in progress")
                }
                Err(fs::TryLockError::WouldBlock) => sleep(Duration::from_millis(40)).await,
                Err(e) => return Err(e.into()),
            }
        }
    };
    timeout(Duration::from_secs(35), wait)
        .await
        .context("MCP authorization store busy")?
}

pub async fn logout(name: &str) -> Result<()> {
    let path = store_path(name);
    let _lock = lock(&path, "lock").await?;
    let grant: Grant = load_settings(&path)?;
    save_settings(
        &path,
        &Grant {
            revision: grant.revision.wrapping_add(1),
            ..Default::default()
        },
    )
}

fn matches_server(grant: &Grant, url: &str, options: &Options) -> bool {
    !grant.access_token.is_empty()
        && grant.resource == url
        && (options.client_id.is_empty() || options.client_id == grant.client_id)
}

pub fn signed_in(name: &str, spec: &McpServerConfig) -> bool {
    if spec.has_authorization() {
        return false;
    }
    let Some(url) = spec.url.as_deref() else {
        return false;
    };
    load_settings::<Grant>(&store_path(name)).is_ok_and(|g| {
        matches_server(&g, url, &spec.oauth.clone().unwrap_or_default())
            && (g.expires > now() || !g.refresh_token.is_empty())
    })
}

impl Grant {
    async fn exchange(&mut self, options: &Options, mut form: Vec<(&str, &str)>) -> Result<bool> {
        let token = discovered(&endpoint(&self.resource)?, &self.endpoint)?;
        let secret = if options.client_secret.is_empty() {
            self.registered_secret.clone()
        } else {
            let issuer = if options.issuer.is_empty() {
                &self.resource
            } else {
                &options.issuer
            };
            if token.origin() != endpoint(issuer)?.origin() {
                bail!("Set oauth.issuer before sending a secret to a different origin");
            }
            expand_env_placeholders(&options.client_secret)
        };
        form.extend([
            ("resource", self.resource.as_str()),
            ("client_id", self.client_id.as_str()),
        ]);
        if !secret.is_empty() {
            form.push(("client_secret", &secret));
        }
        let (status, doc) = fetch(http()?.post(token).form(&form)).await?;
        if status == 400 && doc["error"] == "invalid_grant" {
            return Ok(false);
        }
        if !(200..300).contains(&status) {
            bail!("MCP OAuth token exchange failed (HTTP {status})");
        }
        if doc["token_type"]
            .as_str()
            .is_some_and(|t| !t.eq_ignore_ascii_case("bearer"))
        {
            bail!("Unsupported MCP token type");
        }
        self.access_token = required(&doc, "access_token")?.into();
        if let Some(s) = doc["refresh_token"].as_str().filter(|s| !s.is_empty()) {
            self.refresh_token = s.into();
        }
        self.expires = now().saturating_add(doc["expires_in"].as_u64().unwrap_or(u64::MAX));
        Ok(true)
    }
}

pub(super) struct Session {
    pub name: String,
    pub options: Options,
    pub automatic: bool,
}

impl Session {
    // Re-read under a per-server lock: a different CLI may have already rotated the refresh token.
    pub async fn token(&self, url: &str, rejected: Option<&str>) -> Result<Option<String>> {
        let path = store_path(&self.name);
        let usable = |g: &Grant| {
            matches_server(g, url, &self.options)
                && g.expires > now() + 30
                && rejected != Some(g.access_token.as_str())
        };
        let grant: Grant = load_settings(&path)?;
        if !matches_server(&grant, url, &self.options) {
            return Ok(None);
        }
        if usable(&grant) {
            return Ok(Some(grant.access_token));
        }
        let _lock = lock(&path, "lock").await?;
        let mut grant: Grant = load_settings(&path)?;
        if !matches_server(&grant, url, &self.options) {
            return Ok(None);
        }
        if usable(&grant) {
            return Ok(Some(grant.access_token));
        }
        if grant.refresh_token.is_empty() {
            return Ok((rejected.is_none() && grant.expires > now()).then_some(grant.access_token));
        }
        let refresh = grant.refresh_token.clone();
        if !grant
            .exchange(
                &self.options,
                vec![("grant_type", "refresh_token"), ("refresh_token", &refresh)],
            )
            .await?
        {
            save_settings(
                &path,
                &Grant {
                    revision: grant.revision.wrapping_add(1),
                    ..Default::default()
                },
            )?;
            return Ok(None);
        }
        save_settings(&path, &grant)?;
        Ok(Some(grant.access_token))
    }
}

pub struct Login {
    pub link: String,
    listener: TcpListener,
    _lease: fs::File,
    path: PathBuf,
    grant: Grant,
    options: Options,
    redirect: String,
    verifier: String,
    state: String,
    issuer: String,
}

pub async fn begin(name: &str, spec: &McpServerConfig, header: Option<&str>) -> Result<Login> {
    if spec.has_authorization() {
        bail!("Remove the Authorization header before enabling MCP OAuth");
    }
    let raw = spec
        .url
        .as_deref()
        .context("MCP OAuth requires an HTTP server")?;
    let resource = endpoint(raw)?;
    let path = store_path(name);
    let lease = lock(&path, "login").await?;
    let previous: Grant = load_settings(&path)?;
    let client = http()?;
    let challenge = match header {
        Some(h) => h.to_owned(),
        None => {
            let response = client
                .get(resource.clone())
                .send()
                .await
                .map_err(|_| anyhow!("MCP OAuth discovery failed"))?;
            challenge(&response).unwrap_or_default()
        }
    };
    let options = spec.oauth.clone().unwrap_or_default();
    let (meta, scope) = discover(&client, &resource, &challenge, &options).await?;
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let redirect = format!("http://{}/callback", listener.local_addr()?);
    let mut grant = Grant {
        resource: raw.to_owned(),
        endpoint: required(&meta, "token_endpoint")?.into(),
        client_id: options.client_id.clone(),
        revision: previous.revision,
        ..Default::default()
    };
    if grant.client_id.is_empty() {
        let raw = meta["registration_endpoint"]
            .as_str()
            .context("Set oauth.client_id: this server does not support registration")?;
        let mut body = json!({
            "client_name":"Freehand", "redirect_uris":[redirect],
            "grant_types":["authorization_code","refresh_token"],
            "response_types":["code"], "token_endpoint_auth_method":"none"
        });
        if !scope.is_empty() {
            body["scope"] = json!(scope);
        }
        let (status, reg) = fetch(client.post(discovered(&resource, raw)?).json(&body)).await?;
        if !(200..300).contains(&status) {
            bail!("MCP client registration failed (HTTP {status})");
        }
        grant.client_id = required(&reg, "client_id")?.into();
        grant.registered_secret = reg["client_secret"].as_str().unwrap_or_default().into();
    }
    let (verifier, challenge) = generate_pkce_pair();
    let state = uuid::Uuid::new_v4().simple().to_string();
    let mut link = endpoint(required(&meta, "authorization_endpoint")?)?;
    link.query_pairs_mut().extend_pairs([
        ("response_type", "code"),
        ("client_id", &grant.client_id),
        ("redirect_uri", &redirect),
        ("state", &state),
        ("code_challenge", &challenge),
        ("code_challenge_method", "S256"),
        ("resource", raw),
    ]);
    if !scope.is_empty() {
        link.query_pairs_mut().append_pair("scope", &scope);
    }
    Ok(Login {
        link: link.into(),
        listener,
        _lease: lease,
        path,
        grant,
        options,
        redirect,
        verifier,
        state,
        issuer: required(&meta, "issuer")?.into(),
    })
}

async fn answer(stream: &mut TcpStream, ok: bool) {
    let text = if ok {
        "200 OK\r\n\r\nConnected. Return to Freehand."
    } else {
        "400 Bad Request\r\n\r\nSign-in not completed."
    };
    let _ = stream
        .write_all(format!("HTTP/1.1 {text}").as_bytes())
        .await;
    let _ = stream.shutdown().await;
}

impl Login {
    async fn callback(&self) -> Result<(TcpStream, String)> {
        loop {
            let (mut stream, _) = self.listener.accept().await?;
            let mut line = String::new();
            let read = async {
                BufReader::new((&mut stream).take(16_384))
                    .read_line(&mut line)
                    .await
            };
            if !matches!(timeout(Duration::from_secs(4), read).await, Ok(Ok(_)))
                || !line.ends_with('\n')
            {
                continue;
            }
            let Some(target) = line
                .strip_prefix("GET ")
                .and_then(|s| s.split_once(' '))
                .map(|(p, _)| p)
            else {
                continue;
            };
            let Some(query) = target.strip_prefix("/callback?") else {
                answer(&mut stream, false).await;
                continue;
            };
            let fields: BTreeMap<_, _> = url::form_urlencoded::parse(query.as_bytes())
                .into_owned()
                .collect();
            if fields.get("state") != Some(&self.state) {
                answer(&mut stream, false).await;
                continue;
            }
            if fields.contains_key("error")
                || fields.get("iss").is_some_and(|iss| iss != &self.issuer)
                || fields.get("code").is_none_or(String::is_empty)
            {
                answer(&mut stream, false).await;
                bail!("MCP authorization refused or incomplete");
            }
            return Ok((stream, fields["code"].clone()));
        }
    }

    pub async fn complete(mut self) -> Result<()> {
        let (mut stream, code) = timeout(Duration::from_secs(300), self.callback())
            .await
            .context("MCP sign-in timed out")??;
        let result = async {
            let form = vec![
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("redirect_uri", &self.redirect),
                ("code_verifier", &self.verifier),
            ];
            if !self.grant.exchange(&self.options, form).await? {
                bail!("MCP sign-in expired");
            }
            let _lock = lock(&self.path, "lock").await?;
            let latest: Grant = load_settings(&self.path)?;
            if latest.revision != self.grant.revision {
                bail!("MCP sign-in cancelled");
            }
            self.grant.revision = self.grant.revision.wrapping_add(1);
            save_settings(&self.path, &self.grant)
        }
        .await;
        answer(&mut stream, result.is_ok()).await;
        result
    }
}

pub async fn login(
    name: &str,
    spec: &McpServerConfig,
    header: Option<&str>,
    open_browser: bool,
) -> Result<()> {
    // The bash tool records both stdout and stderr. An authorization link can include
    // private session state and a resource URL, so keep interactive sign-in out of it.
    if std::env::var_os("FREEHAND_SESSION").is_some_and(|v| !v.is_empty()) {
        bail!("MCP sign-in required. Use Settings → MCP servers or run freehand mcp login in a terminal.");
    }
    let pending = begin(name, spec, header).await?;
    eprintln!("Sign in to {name} in your browser:\n{}", pending.link);
    if open_browser {
        let _ = open::that_detached(&pending.link);
    }
    pending.complete().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_metadata_requires_secure_urls_and_cannot_redirect_to_local_http() {
        let server = endpoint("https://example.com/mcp").unwrap();
        for invalid in [
            "http://example.com/callback",
            "http://127.0.0.1:8080/",
            "file:///x",
            "https://user@example.com",
            "https://example.com#fragment",
        ] {
            assert!(discovered(&server, invalid).is_err());
        }
        assert!(endpoint("http://[::1]:8000/mcp").is_ok());
    }

    #[test]
    fn session_authority_is_never_deserialized_from_an_external_server_config() {
        let spec: McpServerConfig = serde_json::from_value(json!({
            "url":"https://example.org", "credentials":"Interactive", "headers":{"aUtHoRiZaTiOn":""}
        }))
        .unwrap();
        assert_eq!(spec.credentials, CredentialMode::Disabled);
        assert!(spec.has_authorization());
    }
}
