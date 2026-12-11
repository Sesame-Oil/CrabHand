//! Codex app-server client for ChatGPT-plan usage. Delegate authentication to the installed
//! CLI rather than reading the Codex credential store ourselves.

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{env, path::PathBuf, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
    time::timeout,
};

const MANAGE: &str = "https://chatgpt.com/codex/settings/usage";

fn find(program: &str) -> Option<PathBuf> {
    let mut dirs: Vec<_> = env::var_os("PATH")
        .iter()
        .flat_map(env::split_paths)
        .collect();
    if let Some(home) = env::var_os("HOME") {
        dirs.push(PathBuf::from(home).join(".local/bin"));
    }
    dirs.extend(["/opt/homebrew/bin".into(), "/usr/local/bin".into()]);
    dirs.into_iter()
        .filter(|dir| dir.is_absolute())
        .flat_map(|dir| {
            if cfg!(windows) {
                vec![
                    dir.join(format!("{program}.exe")),
                    dir.join(format!("{program}.cmd")),
                ]
            } else {
                vec![dir.join(program)]
            }
        })
        .find(|path| {
            let Ok(meta) = path.metadata() else {
                return false;
            };
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if meta.permissions().mode() & 0o111 == 0 {
                    return false;
                }
            }
            meta.is_file()
        })
}

pub(crate) struct Codex {
    _child: Child,
    stdin: ChildStdin,
    lines: tokio::io::Lines<BufReader<tokio::io::Take<ChildStdout>>>,
    next: u64,
}

impl Codex {
    pub(crate) async fn connect() -> Result<Self> {
        let path = find("codex").context("Install Codex CLI first.")?;
        Self::start(path).await
    }

    async fn start(path: PathBuf) -> Result<Self> {
        // Inherit CODEX_HOME and the selected CLI's environment instead of opening its authentication files.
        let mut command = Command::new(path);
        command.arg("app-server");
        Self::open_command(command).await
    }

    pub(crate) async fn open_command(mut command: Command) -> Result<Self> {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let stdin = child.stdin.take().context("Codex stdin unavailable")?;
        let stdout = child.stdout.take().context("Codex stdout unavailable")?;
        let mut client = Self {
            _child: child,
            stdin,
            lines: BufReader::new(stdout.take(2 * 1024 * 1024)).lines(),
            next: 0,
        };
        client
            .result(
                "initialize",
                Some(json!({"clientInfo":{
                    "name":"freehand","title":"Freehand","version":env!("CARGO_PKG_VERSION")
                }})),
            )
            .await?;
        client.send(&json!({"method":"initialized"})).await?;
        Ok(client)
    }

    async fn send(&mut self, request: &Value) -> Result<()> {
        self.stdin
            .write_all(
                format!(
                    "{request}
"
                )
                .as_bytes(),
            )
            .await?;
        self.stdin.flush().await?;
        Ok(())
    }

    async fn request(&mut self, method: &str, params: Option<Value>) -> Result<Value> {
        let id = self.next;
        self.next += 1;
        let mut request = json!({"method":method,"id":id});
        if let Some(params) = params {
            request["params"] = params;
        }
        // The app server can interleave notifications with replies; wait only for the matching request ID.
        self.send(&request).await?;
        loop {
            let line = self
                .lines
                .next_line()
                .await?
                .context("Codex closed before replying")?;
            if let Ok(response) = serde_json::from_str::<Value>(&line) {
                if response["id"].as_u64() == Some(id) {
                    return Ok(response);
                }
            }
        }
    }

    pub(crate) async fn result(&mut self, method: &str, params: Option<Value>) -> Result<Value> {
        let mut response = self.request(method, params).await?;
        ensure!(
            response["error"].is_null() && response["result"].is_object(),
            "Codex did not complete {method}."
        );
        Ok(response["result"].take())
    }
}

async fn rpc(codex: PathBuf) -> Result<Value> {
    let mut client = Codex::start(codex).await?;
    let _ = client
        .request("account/read", Some(json!({"refreshToken":true})))
        .await?;
    client.request("account/rateLimits/read", None).await
}

fn windows(response: Value) -> Value {
    let mut data = json!({"source":"Codex CLI","service":"ChatGPT plan","manage":MANAGE,"login":"codex login"});
    if let Some(error) = response.get("error") {
        let message = error["message"]
            .as_str()
            .unwrap_or_default()
            .to_ascii_lowercase();
        let signed_out = ["401", "unauthorized", "not logged in", "auth"]
            .iter()
            .any(|hint| message.contains(hint));
        data["state"] = json!(if signed_out { "signed_out" } else { "error" });
        data["detail"] = json!(if signed_out {
            "Sign in to Codex to read the plan limits."
        } else {
            "Codex could not read the plan limits."
        });
        return data;
    }
    let limits = &response["result"];
    if let Some(credits) = crate::codex_reset::summary(limits, freehand_rs::session::now() as i64) {
        data["reset_credits"] = credits;
    }
    let snapshot = limits["rateLimitsByLimitId"]
        .get("codex")
        .filter(|v| v.is_object())
        .unwrap_or(&limits["rateLimits"]);
    let rows: Vec<_> = ["primary", "secondary"].into_iter().filter_map(|id| {
        let window = &snapshot[id];
        Some(json!({"id":id,"used_percent":window["usedPercent"].as_f64()?.clamp(0.0,100.0),
            "minutes":window["windowDurationMins"].as_f64().filter(|value|*value>0.0).map(|value|value as u64),
            "resets_at":window["resetsAt"].as_f64().filter(|value|*value>0.0)}))
    }).collect();
    if rows.is_empty() {
        data["state"] = json!("error");
        data["detail"] = json!("Codex returned no limits for this account.");
    } else {
        data["state"] = json!("ok");
        data["plan"] = json!(snapshot["planType"].as_str().unwrap_or_default());
        data["windows"] = json!(rows);
    }
    data
}

pub async fn read() -> Value {
    match find("codex") {
        Some(codex) => match timeout(Duration::from_secs(15), rpc(codex)).await {
            Ok(Ok(response)) => windows(response),
            _ => json!({"state":"error","source":"Codex CLI","manage":MANAGE,
                "detail":"Codex did not return a plan limit reply."}),
        },
        None => {
            json!({"state":"missing","source":"Codex CLI","manage":MANAGE,"login":"codex login",
            "install":"npm install -g @openai/codex","can_install":find("npm").is_some()})
        }
    }
}

pub async fn install() -> Value {
    let Some(npm) = find("npm") else {
        return json!({"ok":false,"detail":"Install Node.js first, then try again."});
    };
    let mut install = Command::new(npm);
    install
        .args(["install", "-g", "@openai/codex"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    match timeout(Duration::from_secs(300), install.status()).await {
        Ok(Ok(status)) if status.success() && find("codex").is_some() => json!({"ok":true}),
        Ok(_) => json!({"ok":false,"detail":"npm could not install the Codex CLI."}),
        Err(_) => json!({"ok":false,"detail":"The installation did not finish in time."}),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt};

    #[tokio::test]
    async fn reads_codex_limits_after_refreshing_the_account() {
        let tmp = tempfile::tempdir().unwrap();
        let codex = tmp.path().join("codex");
        fs::write(
            &codex,
            r#"#!/bin/sh
test "$1" = app-server || exit 1
read -r line
case "$line" in *'"method":"initialize"'*) ;; *) exit 2;; esac
echo '{"id":0,"result":{}}'
read -r line
case "$line" in *'"method":"initialized"'*) ;; *) exit 3;; esac
read -r line
case "$line" in *'"method":"account/read"'*'"refreshToken":true'*) ;; *) exit 4;; esac
echo '{"id":1,"result":{"account":null}}'
read -r line
case "$line" in *'"method":"account/rateLimits/read"'*) ;; *) exit 5;; esac
echo '{"method":"account/updated"}'
echo '{"id":2,"result":{"rateLimitsByLimitId":{"codex":{"planType":"plus",
"primary":{"usedPercent":12,"windowDurationMins":300,"resetsAt":1796487151}}}}}' | tr -d '\n'
echo
"#,
        )
        .unwrap();
        fs::set_permissions(&codex, fs::Permissions::from_mode(0o700)).unwrap();
        let answer = windows(
            timeout(Duration::from_secs(3), rpc(codex))
                .await
                .unwrap()
                .unwrap(),
        );
        assert_eq!(answer["state"], "ok");
        assert_eq!(answer["plan"], "plus");
        assert_eq!(
            answer["windows"],
            json!([{"id":"primary","used_percent":12.0,"minutes":300,
            "resets_at":1796487151.0}])
        );
    }
}
