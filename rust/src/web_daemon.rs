//! Background web service discovery and reuse. Check the published endpoint and build before
//! reusing a daemon so a new CLI does not attach to the wrong service.

use anyhow::{Context, Result, bail, ensure};
use freehand_rs::session;
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    env,
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};
use tokio::time::{Instant, sleep};

#[derive(Serialize, Deserialize)]
struct Endpoint {
    url: String,
    backend: String,
    #[serde(default)]
    version: String,
    #[serde(default)]
    reused: bool,
    #[serde(default)]
    stale: bool,
}

#[derive(Deserialize)]
struct Health {
    #[serde(default)]
    build: String,
    #[serde(default)]
    version: String,
    busy: bool,
}

pub fn build() -> &'static str {
    static BUILD: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    BUILD.get_or_init(|| {
        if let Ok(value) =
            env::var("FREEHAND_RUST_WEB_BUILD").or_else(|_| env::var("FREEHAND_WEB_BUILD"))
        {
            return value;
        }
        let identity = env::current_exe()
            .ok()
            .and_then(|path| path.metadata().ok())
            .and_then(|metadata| {
                let value = metadata
                    .modified()
                    .ok()?
                    .duration_since(std::time::UNIX_EPOCH)
                    .ok()?;
                Some(format!("{}-{}", metadata.len(), value.as_nanos()))
            })
            .unwrap_or_default();
        format!("{}-{identity}", env!("CARGO_PKG_VERSION"))
    })
}

fn root(home: &Path, cwd: &Path) -> PathBuf {
    let hash = Sha256::digest(cwd.as_os_str().as_encoded_bytes());
    home.join("rust-web").join(
        hash[..16]
            .iter()
            .map(|v| format!("{v:02x}"))
            .collect::<String>(),
    )
}

pub fn publish(home: &Path, cwd: &Path, url: String) -> Result<PathBuf> {
    let folder = root(home, cwd);
    session::private_dir(&folder)?;
    let filename = folder.join("endpoint.json");
    session::write_json(
        &filename,
        &Endpoint {
            url,
            backend: "rust".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            reused: false,
            stale: false,
        },
    )?;
    Ok(filename)
}

async fn read(folder: &Path, client: &Client) -> Option<(Endpoint, Url, String, Health)> {
    let endpoint: Endpoint =
        serde_json::from_slice(&fs::read(folder.join("endpoint.json")).ok()?).ok()?;
    if endpoint.backend != "rust" {
        return None;
    }
    let url = Url::parse(&endpoint.url).ok()?;
    if url.scheme() != "http"
        || url.host_str() != Some("127.0.0.1")
        || url.port().is_none()
        || url.path() != "/"
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    let token = url
        .query_pairs()
        .find(|(k, v)| k == "token" && v.len() == 64)?
        .1
        .into_owned();
    let ping = url.join("api/ping").ok()?;
    let health = client
        .get(ping)
        .bearer_auth(&token)
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?
        .json()
        .await
        .ok()?;
    Some((endpoint, url, token, health))
}

// Serialize concurrent launchers so they agree on one service to reuse or replace.
pub async fn start(home: &Path, cwd: &Path) -> Result<()> {
    let folder = root(home, cwd);
    session::private_dir(&folder)?;
    let lock = session::private_file(&folder.join("start.lock"), false)?;
    let until = Instant::now() + Duration::from_secs(20);
    loop {
        match fs2::FileExt::try_lock_exclusive(&lock) {
            Ok(()) => break,
            Err(e)
                if e.raw_os_error() == fs2::lock_contended_error().raw_os_error()
                    && Instant::now() < until =>
            {
                sleep(Duration::from_millis(60)).await;
            }
            Err(e) => return Err(e).context("lock Rust web startup"),
        }
    }
    let client = Client::builder()
        .no_proxy()
        .timeout(Duration::from_millis(350))
        .build()?;
    if let Some((mut endpoint, url, token, health)) = read(&folder, &client).await {
        endpoint.reused = true;
        endpoint.version = health.version;
        if health.build == build() || health.busy {
            endpoint.stale = health.build != build();
            println!("{}", serde_json::to_string(&endpoint)?);
            return Ok(());
        }
        let response = client
            .post(url.join("api/shutdown")?)
            .bearer_auth(token)
            .json(&serde_json::json!({}))
            .send()
            .await;
        if let Ok(response) = response {
            if response.status() == reqwest::StatusCode::CONFLICT {
                endpoint.stale = true;
                println!("{}", serde_json::to_string(&endpoint)?);
                return Ok(());
            }
            response.error_for_status()?;
        }
        // The old process may have closed the listener before sending the reply.
        while Instant::now() < until && read(&folder, &client).await.is_some() {
            sleep(Duration::from_millis(60)).await;
        }
        ensure!(
            Instant::now() < until,
            "previous Rust web service did not shut down"
        );
    }
    let args = env::args_os().skip(1).map(|arg| {
        if arg == OsStr::new("--background") {
            "--daemon".into()
        } else {
            arg
        }
    });
    let mut child = Command::new(env::current_exe()?)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn_detached()?;
    while Instant::now() < until {
        if let Some((endpoint, _, _, health)) = read(&folder, &client).await {
            if health.build == build() {
                println!("{}", serde_json::to_string(&endpoint)?);
                return Ok(());
            }
        }
        ensure!(child.try_wait()?.is_none(), "Rust web server did not start");
        sleep(Duration::from_millis(60)).await;
    }
    let _ = child.kill();
    let _ = child.wait();
    bail!("Rust web server startup timed out")
}

trait Detach {
    fn spawn_detached(&mut self) -> std::io::Result<std::process::Child>;
}
impl Detach for Command {
    fn spawn_detached(&mut self) -> std::io::Result<std::process::Child> {
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // SAFETY: setsid is async-signal-safe and receives no borrowed data.
            unsafe {
                self.pre_exec(|| {
                    if libc::setsid() < 0 {
                        Err(std::io::Error::last_os_error())
                    } else {
                        Ok(())
                    }
                });
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            self.creation_flags(0x0000_0008 | 0x0000_0200);
        }
        self.spawn()
    }
}
