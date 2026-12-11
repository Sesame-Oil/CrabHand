use crate::{
    provider::ToolCall,
    session::{ACP_MCP_ENV, write_atomic},
};
use anyhow::{Context, Result};
use std::{path::Path, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
    time::timeout,
};

const MODEL_LIMIT: usize = 40_000;
const CAPTURE_LIMIT: usize = 4_000_000;

#[cfg(unix)]
struct ProcessGroup(u32);
#[cfg(unix)]
impl Drop for ProcessGroup {
    fn drop(&mut self) {
        // SAFETY: a negative PID addresses the child's process group created below; no pointers are involved.
        unsafe {
            libc::kill(-(self.0 as i32), libc::SIGKILL);
        }
    }
}

async fn collect(mut pipe: impl AsyncRead + Unpin) -> Result<(Vec<u8>, bool)> {
    let mut buffer = [0u8; 8192];
    let mut out = Vec::new();
    let mut truncated = false;
    loop {
        let n = pipe.read(&mut buffer).await?;
        if n == 0 {
            break;
        }
        let copy = n.min(CAPTURE_LIMIT - out.len());
        out.extend_from_slice(&buffer[..copy]);
        truncated |= copy < n;
    }
    Ok((out, truncated))
}

pub async fn run(
    call: &ToolCall,
    cwd: &Path,
    output_file: &Path,
    default_timeout: u64,
    api_key_env: &str,
    acp_mcp: Option<&Path>,
) -> String {
    if call.name != "bash" {
        return format!("unknown tool: {}", call.name);
    }
    let Some(command) = call.args["command"].as_str() else {
        return "bash requires a command string".into();
    };
    let requested = call.args.get("timeout_s");
    if requested.is_some_and(|v| v.as_u64().is_none_or(|s| s == 0)) {
        return "timeout_s must be a positive integer".into();
    }
    let seconds = requested
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(default_timeout)
        .clamp(1, 86400);
    match exec(command, cwd, seconds, api_key_env, acp_mcp).await {
        Ok(Some((out, tag))) => {
            if let Err(e) = write_atomic(output_file, out.as_bytes()) {
                return format!("{out}\n{tag}\nlog write failed: {e}");
            }
            let mut short: String = out.chars().take(MODEL_LIMIT).collect();
            if short.len() < out.len() {
                short.push_str(&format!(
                    "\n[output shortened; see {}]",
                    output_file.display()
                ));
            }
            format!("{short}\n{tag}")
        }
        Ok(None) => format!("[timed out after {seconds}s; command process group stopped]"),
        Err(e) => format!("[could not run bash: {e:#}]"),
    }
}

async fn exec(
    command: &str,
    cwd: &Path,
    seconds: u64,
    api_key_env: &str,
    acp_mcp: Option<&Path>,
) -> Result<Option<(String, String)>> {
    let mut cmd = Command::new("bash");
    cmd.args(["-lc", command])
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .env_remove(ACP_MCP_ENV);
    if let Some(path) = acp_mcp {
        cmd.env(ACP_MCP_ENV, path);
    }
    for name in [
        api_key_env,
        "OPENAI_API_KEY",
        "ANTHROPIC_API_KEY",
        "GITHUB_TOKEN",
        "GH_TOKEN",
        "COPILOT_GITHUB_TOKEN",
        "GITHUB_COPILOT_API_TOKEN",
    ] {
        cmd.env_remove(name);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.as_std_mut().process_group(0);
    }
    let mut child = cmd.spawn().context("start bash")?;
    #[cfg(unix)]
    let group = ProcessGroup(child.id().context("missing child process ID")?);
    let out = child.stdout.take().context("missing stdout pipe")?;
    let err = child.stderr.take().context("missing stderr pipe")?;
    let result = timeout(Duration::from_secs(seconds), async {
        tokio::try_join!(
            async { Ok(child.wait().await?) },
            collect(out),
            collect(err)
        )
    })
    .await;
    if result.is_err() {
        #[cfg(unix)]
        drop(group);
        let _ = child.kill().await;
        return Ok(None);
    }
    let (status, (out, out_cut), (err, err_cut)) = result??;
    #[cfg(unix)]
    std::mem::forget(group);
    let mut text = String::from_utf8_lossy(&out).into_owned();
    if !err.is_empty() {
        text.push_str(&format!("\n[stderr]\n{}", String::from_utf8_lossy(&err)));
    }
    if out_cut || err_cut {
        text.push_str("\n[output capture limit reached]");
    }
    Ok(Some((
        text,
        format!(
            "[exit {}]",
            status
                .code()
                .map_or_else(|| "signal".into(), |code| code.to_string())
        ),
    )))
}
