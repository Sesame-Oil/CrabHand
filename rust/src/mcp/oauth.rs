//! Browser OAuth for named remote MCP servers. Never forward MCP headers to discovery,
//! registration or token endpoints, and never replay a tools/call request.
use super::{Connection, Spec};
use crate::{auth, session};
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::{Client, Url, header::HeaderMap};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{net::TcpListener, time};

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Options {
    client_id: Option<String>,
    scope: Option<String>,
}

#[derive(Debug)]
pub(super) struct Challenge(Option<String>);
impl std::fmt::Display for Challenge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MCP server answered HTTP 401 Unauthorized; check authentication or use `crabhand mcp login NAME`")
    }
}
impl std::error::Error for Challenge {}

pub(super) fn challenge(headers: &HeaderMap) -> Challenge {
    let metadata = headers.get_all("www-authenticate").iter().find_map(|v| {
        let (scheme, fields) = v.to_str().ok()?.trim().split_once(' ')?;
        if !scheme.eq_ignore_ascii_case("bearer") {
            return None;
        }
        fields.split(',').find_map(|field| {
            let (key, value) = field.split_once('=')?;
            key.trim()
                .eq_ignore_ascii_case("resource_metadata")
                .then(|| value.trim().trim_matches('"').to_owned())
        })
    });
    Challenge(metadata)
}

fn endpoint(raw: &str) -> Result<Url> {
    let url = Url::parse(raw).context("invalid OAuth endpoint")?;
    let local = matches!(url.host_str(), Some("127.0.0.1" | "[::1]" | "localhost"));
    ensure!(
        (url.scheme() == "https" || (local && url.scheme() == "http"))
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none(),
        "OAuth requires HTTPS or loopback HTTP"
    );
    Ok(url)
}

fn field<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    value[key]
        .as_str()
        .filter(|s| !s.is_empty())
        .with_context(|| format!("missing OAuth {key}"))
}

async fn document(request: reqwest::RequestBuilder) -> Result<Value> {
    let mut response = request.send().await.map_err(|e| e.without_url())?;
    ensure!(
        response.status().is_success(),
        "OAuth request failed (HTTP {})",
        response.status()
    );
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|e| e.without_url())? {
        ensure!(
            bytes.len() + chunk.len() <= 1024 * 1024,
            "oversized OAuth reply"
        );
        bytes.extend(chunk);
    }
    serde_json::from_slice(&bytes).context("invalid OAuth JSON")
}

#[derive(Serialize, Deserialize)]
struct Grant {
    binding: String,
    client: String,
    token_url: String,
    access: String,
    refresh: Option<String>,
    expires: Option<f64>,
}
impl Grant {
    fn update(&mut self, response: Value) -> Result<()> {
        ensure!(
            field(&response, "token_type")?.eq_ignore_ascii_case("bearer"),
            "expected a bearer token"
        );
        let access = field(&response, "access_token")?;
        // Header configuration supports environment expansion; opaque grants must never trigger it.
        ensure!(
            access
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._~+/=".contains(&b)),
            "invalid OAuth bearer format"
        );
        self.access = access.to_owned();
        if let Some(refresh) = response["refresh_token"].as_str() {
            self.refresh = Some(refresh.to_owned());
        }
        self.expires = response["expires_in"]
            .as_u64()
            .map(|seconds| session::now() + seconds as f64);
        Ok(())
    }
}

fn path(home: &Path, name: &str) -> PathBuf {
    home.join("mcp-oauth")
        .join(format!("{:x}.json", Sha256::digest(name.as_bytes())))
}
async fn lock(path: &Path) -> Result<fs::File> {
    session::private_dir(path.parent().unwrap())?;
    let file = session::private_file(&path.with_extension("lock"), false)?;
    time::timeout(Duration::from_secs(120), async {
        loop {
            match fs2::FileExt::try_lock_exclusive(&file) {
                Ok(()) => return Ok(file),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    time::sleep(Duration::from_millis(100)).await
                }
                Err(e) => return Err(e.into()),
            }
        }
    })
    .await
    .context("another MCP login is in progress")?
}

pub async fn logout(home: &Path, name: &str) -> Result<()> {
    let path = path(home, name);
    if !path.try_exists()? {
        return Ok(());
    }
    let _lock = lock(&path).await?;
    if path.try_exists()? {
        fs::remove_file(path)?;
    }
    Ok(())
}

fn resource(spec: &Spec) -> Result<Url> {
    ensure!(
        !spec
            .headers
            .keys()
            .any(|key| key.eq_ignore_ascii_case("authorization")),
        "remove the configured Authorization header before using OAuth"
    );
    let url = endpoint(
        spec.url
            .as_deref()
            .context("OAuth requires a remote server")?,
    )?;
    ensure!(
        url.query().is_none(),
        "OAuth resource URLs must not contain query parameters"
    );
    Ok(url)
}

async fn authorize(
    client: &Client,
    url: &Url,
    options: &Options,
    metadata: Option<&str>,
    no_browser: bool,
    binding: String,
) -> Result<Grant> {
    let discovery = match metadata {
        Some(raw) => endpoint(raw)?,
        None => url.join(&format!(
            "/.well-known/oauth-protected-resource{}",
            url.path().trim_end_matches('/')
        ))?,
    };
    ensure!(
        discovery.origin() == url.origin(),
        "MCP metadata must be on the resource origin"
    );
    let resource = document(client.get(discovery)).await?;
    ensure!(
        endpoint(field(&resource, "resource")?)? == *url,
        "OAuth resource does not match MCP URL"
    );
    let issuer = endpoint(
        resource["authorization_servers"][0]
            .as_str()
            .context("no OAuth issuer")?,
    )?;
    ensure!(
        issuer.query().is_none() && (url.scheme() != "https" || issuer.scheme() == "https"),
        "invalid OAuth issuer"
    );
    let discovery = issuer.join(&format!(
        "/.well-known/oauth-authorization-server{}",
        issuer.path().trim_end_matches('/')
    ))?;
    let server = document(client.get(discovery)).await?;
    ensure!(
        endpoint(field(&server, "issuer")?)? == issuer,
        "OAuth issuer mismatch"
    );
    let trusted = |key| -> Result<Url> {
        let ep = endpoint(field(&server, key)?)?;
        ensure!(
            ep.origin() == issuer.origin(),
            "OAuth endpoint outside issuer origin"
        );
        Ok(ep)
    };
    let mut authorize = trusted("authorization_endpoint")?;
    ensure!(
        authorize.query().is_none(),
        "unexpected query in OAuth authorization endpoint"
    );
    let token = trusted("token_endpoint")?;
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let redirect = format!(
        "http://127.0.0.1:{}/auth/callback",
        listener.local_addr()?.port()
    );
    let id = if let Some(id) = &options.client_id {
        id.clone()
    } else {
        let registration = trusted("registration_endpoint")
            .context("configure oauth.client_id for this server")?;
        let reply = document(
            client
                .post(registration)
                .json(&json!({"client_name":"CrabHand",
            "redirect_uris":[redirect],"token_endpoint_auth_method":"none",
            "grant_types":["authorization_code","refresh_token"],"response_types":["code"]})),
        )
        .await?;
        field(&reply, "client_id")?.to_owned()
    };
    let state = auth::secret();
    let verifier = auth::secret();
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    authorize.query_pairs_mut().extend_pairs([
        ("client_id", id.as_str()),
        ("response_type", "code"),
        ("redirect_uri", &redirect),
        ("state", &state),
        ("code_challenge_method", "S256"),
        ("code_challenge", &challenge),
        ("resource", url.as_str()),
    ]);
    if let Some(scope) = &options.scope {
        authorize.query_pairs_mut().append_pair("scope", scope);
    }
    eprintln!(
        "Continue in a browser to authorize {}:\n{authorize}",
        url.origin().ascii_serialization()
    );
    if !no_browser {
        auth::open_browser(authorize.as_str());
    }
    let (code, _) = time::timeout(Duration::from_secs(300), auth::callback(listener, &state))
        .await
        .context("MCP login timed out")??;
    let reply = document(client.post(token.clone()).form(&[
        ("grant_type", "authorization_code"),
        ("client_id", &id),
        ("code", &code),
        ("redirect_uri", &redirect),
        ("code_verifier", &verifier),
        ("resource", url.as_str()),
    ]))
    .await?;
    let mut grant = Grant {
        binding,
        client: id,
        token_url: token.into(),
        access: String::new(),
        refresh: None,
        expires: None,
    };
    grant.update(reply)?;
    Ok(grant)
}

enum Mode<'a> {
    Cached,
    Login(bool),
    Rejected(Option<&'a str>, Option<&'a str>),
}

async fn access(home: &Path, name: &str, spec: &Spec, mode: Mode<'_>) -> Result<Option<String>> {
    let path = path(home, name);
    if matches!(mode, Mode::Cached) && !path.try_exists()? {
        return Ok(None);
    }
    let _lock = lock(&path).await?;
    let url = resource(spec)?;
    let options = spec.oauth.clone().unwrap_or_default();
    let binding = format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&(url.as_str(), &options))?)
    );
    let client = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(20))
        .build()?;
    let mut saved = if path.try_exists()? {
        Some(serde_json::from_slice::<Grant>(&fs::read(&path)?)?)
    } else {
        None
    };
    if let Some(grant) = saved
        .as_mut()
        .filter(|g| g.binding == binding && !matches!(mode, Mode::Login(_)))
    {
        let rejected = matches!(mode, Mode::Rejected(Some(old), _) if old == grant.access);
        if !rejected && grant.expires.is_none_or(|at| at > session::now() + 30.0) {
            return Ok(Some(grant.access.clone()));
        }
        if let Some(refresh) = &grant.refresh {
            let reply = document(client.post(endpoint(&grant.token_url)?).form(&[
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh.as_str()),
                ("client_id", grant.client.as_str()),
                ("resource", url.as_str()),
            ]))
            .await
            .context("MCP renewal failed; use `crabhand mcp login NAME` to sign in again")?;
            grant.update(reply)?;
            session::write_json(&path, grant)?;
            return Ok(Some(grant.access.clone()));
        }
    }
    let (metadata, no_browser) = match mode {
        Mode::Cached => return Ok(None),
        Mode::Login(no_browser) => (None, no_browser),
        Mode::Rejected(_, Some(meta))
            if std::env::var("FREEHAND_MCP_AUTOLOGIN").as_deref() != Ok("0") =>
        {
            (Some(meta), false)
        }
        _ => return Ok(None),
    };
    let grant = authorize(&client, &url, &options, metadata, no_browser, binding).await?;
    session::write_json(&path, &grant)?;
    Ok(Some(grant.access))
}

pub async fn login(home: &Path, name: &str, spec: &Spec, no_browser: bool) -> Result<()> {
    access(home, name, spec, Mode::Login(no_browser)).await?;
    Ok(())
}

pub async fn open(
    home: &Path,
    name: &str,
    http: Client,
    spec: Spec,
    deadline: Duration,
) -> Result<Connection> {
    if spec.url.is_none()
        || spec
            .headers
            .keys()
            .any(|key| key.eq_ignore_ascii_case("authorization"))
    {
        return Connection::open(http, spec, deadline).await;
    }
    let connect = |access: Option<&str>| {
        let mut request = spec.clone();
        if let Some(token) = access {
            request
                .headers
                .insert("Authorization".into(), format!("Bearer {token}"));
        }
        Connection::open(http.clone(), request, deadline)
    };
    let cached = access(home, name, &spec, Mode::Cached).await?;
    let error = match connect(cached.as_deref()).await {
        Ok(connection) => return Ok(connection),
        Err(e) => e,
    };
    if let Some(challenge) = error.downcast_ref::<Challenge>()
        && let Some(token) = access(
            home,
            name,
            &spec,
            Mode::Rejected(cached.as_deref(), challenge.0.as_deref()),
        )
        .await?
    {
        return connect(Some(&token)).await;
    }
    Err(error)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn oauth_rejects_unsafe_urls_and_honors_explicit_auth() {
        for url in [
            "http://example.org/mcp",
            "https://user@example.org/mcp",
            "https://example.org/mcp#x",
        ] {
            assert!(endpoint(url).is_err());
        }
        let mut spec = Spec {
            url: Some("https://example.org/mcp".into()),
            ..Spec::default()
        };
        assert!(resource(&spec).is_ok());
        spec.headers.insert("authorization".into(), String::new());
        assert!(resource(&spec).is_err());
        let mut headers = HeaderMap::new();
        headers.insert(
            "www-authenticate",
            r#"Bearer resource_metadata="https://example.org/meta""#
                .parse()
                .unwrap(),
        );
        assert_eq!(
            challenge(&headers).0.as_deref(),
            Some("https://example.org/meta")
        );
    }
}
