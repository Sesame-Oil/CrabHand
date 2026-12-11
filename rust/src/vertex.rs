use crate::config::{self, Provider};
use anyhow::{Context, Result, ensure};
use reqwest::Url;
use serde_json::{Value, json};
use std::{path::Path, process::Stdio, time::Duration};
use tokio::{process::Command, time::timeout};

fn part(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
        && !matches!(value, "." | "..")
}

pub fn validate(url: &Url, provider: Provider, model: &str) -> Result<()> {
    let host = url.host_str().unwrap_or_default();
    let google = host == "aiplatform.googleapis.com"
        || host
            .strip_suffix("-aiplatform.googleapis.com")
            .is_some_and(|region| {
                !region.is_empty()
                    && region
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            });
    let loopback = matches!(host, "127.0.0.1" | "[::1]" | "localhost");
    ensure!(
        (google && url.scheme() == "https" && url.port().is_none()) || loopback,
        "Google Cloud credentials may only be sent to Vertex AI HTTPS endpoints or loopback"
    );
    let path = url.path().trim_end_matches('/').trim_start_matches('/');
    let pieces: Vec<_> = path.split('/').collect();
    let base = matches!(&pieces[..pieces.len().min(5)], ["v1", "projects", project, "locations", location]
        if part(project) && part(location));
    match provider {
        Provider::OpenaiChat => ensure!(
            base && pieces.get(5..) == Some(&["endpoints", "openapi"]),
            "Vertex Gemini needs a /v1/projects/PROJECT/locations/LOCATION/endpoints/openapi API base"
        ),
        Provider::Anthropic => {
            ensure!(
                base && pieces.len() == 5,
                "Vertex Claude needs a /v1/projects/PROJECT/locations/LOCATION API base"
            );
            ensure!(
                part(model)
                    || model
                        .split_once('@')
                        .is_some_and(|(name, version)| part(name) && part(version)),
                "invalid Vertex Claude model ID"
            );
        }
        _ => anyhow::bail!("Google Cloud sign-in requires the openai-chat or anthropic provider"),
    }
    Ok(())
}

pub fn configure(home: &Path, claude: bool, project: &str, location: &str) -> Result<()> {
    let project = project.as_bytes();
    ensure!(
        (6..=30).contains(&project.len())
            && project.first().is_some_and(u8::is_ascii_lowercase)
            && project.last().is_some_and(u8::is_ascii_alphanumeric)
            && project
                .iter()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-'),
        "use a Google Cloud project ID such as my-project"
    );
    ensure!(
        !location.is_empty()
            && location.len() <= 40
            && location
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            && location
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_lowercase)
            && location
                .as_bytes()
                .last()
                .is_some_and(u8::is_ascii_alphanumeric),
        "invalid Vertex location"
    );
    let project = std::str::from_utf8(project)?;
    let (provider, model, tail) = if claude {
        (Provider::Anthropic, "claude-opus-5-5", "")
    } else {
        (
            Provider::OpenaiChat,
            "google/gemini-4-neon",
            "/endpoints/openapi",
        )
    };
    let origin = if location == "global" {
        "aiplatform.googleapis.com".into()
    } else {
        format!("{location}-aiplatform.googleapis.com")
    };
    let base = format!("https://{origin}/v1/projects/{project}/locations/{location}{tail}");
    config::edit_document(home, |data| {
        data.insert("provider".into(), json!(provider));
        data.insert("auth".into(), json!("google"));
        data.insert("model".into(), json!(model));
        data.insert("api_base".into(), json!(base));
        data.remove("api_key_env");
        data.remove("reasoning_effort");
        data.remove("gateway");
        data.remove("active_connection");
        Ok(())
    })
}

pub async fn access_token() -> Result<String> {
    #[cfg(windows)]
    let exe = "gcloud.cmd";
    #[cfg(not(windows))]
    let exe = "gcloud";
    let mut command = Command::new(exe);
    command
        .args([
            "auth",
            "application-default",
            "print-access-token",
            "--quiet",
        ])
        .env("CLOUDSDK_CORE_DISABLE_PROMPTS", "1")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let output = timeout(Duration::from_secs(30), command.output())
        .await
        .context("gcloud timed out")?
        .context("install gcloud and run `gcloud auth application-default login`")?;
    ensure!(
        output.status.success(),
        "Google credentials not available; run `gcloud auth application-default login`"
    );
    let token = std::str::from_utf8(&output.stdout)
        .context("gcloud returned an invalid access token")?
        .trim();
    ensure!(
        !token.is_empty() && token.len() <= 8192 && token.bytes().all(|b| b.is_ascii_graphic()),
        "gcloud returned an invalid access token"
    );
    Ok(token.to_owned())
}

pub fn wire_body(mut body: Value) -> Value {
    if let Some(map) = body.as_object_mut() {
        map.remove("model");
        map.insert("anthropic_version".into(), json!("vertex-2023-10-16"));
    }
    body
}
