//! Real plugin executable, socket transport and endpoint registration.
//! Set SLOTSTREAM_E2E_BINARY and SLOTSTREAM_E2E_MODEL_DIR for real inference.
use anyhow::{Context, Result, bail};
use mesh_llm_plugin::{
    LocalListener, LocalStream, PROTOCOL_VERSION, bind_side_stream, proto, read_envelope,
    write_envelope,
};
use std::{process::Stdio, time::Duration};
use tokio::{process::Command, time::timeout};

async fn exchange(
    stream: &mut LocalStream,
    id: u64,
    payload: proto::envelope::Payload,
) -> Result<proto::envelope::Payload> {
    write_envelope(
        stream,
        &proto::Envelope {
            protocol_version: PROTOCOL_VERSION,
            plugin_id: "slotstream".into(),
            request_id: id,
            payload: Some(payload),
        },
    )
    .await?;
    let response = timeout(Duration::from_secs(10), read_envelope(stream)).await??;
    assert_eq!(response.request_id, id);
    response.payload.context("response payload")
}

async fn initialize(stream: &mut LocalStream, settings_json: &str) -> Result<String> {
    let response = exchange(
        stream,
        1,
        proto::envelope::Payload::InitializeRequest(proto::InitializeRequest {
            host_protocol_version: PROTOCOL_VERSION,
            host_version: "slotstream-protocol-test".into(),
            settings_json: settings_json.into(),
            ..Default::default()
        }),
    )
    .await?;
    let proto::envelope::Payload::InitializeResponse(response) = response else {
        bail!("unexpected init response: {response:?}");
    };
    assert_eq!(response.plugin_protocol_version, PROTOCOL_VERSION);
    let manifest = response.manifest.context("manifest")?;
    assert_eq!(manifest.endpoints.len(), 1);
    manifest.endpoints[0]
        .address
        .clone()
        .context("endpoint address")
}

async fn host_listener() -> Result<LocalListener> {
    let unique = tempfile::tempdir()?;
    let stream_id = unique
        .path()
        .file_name()
        .and_then(|name| name.to_str())
        .context("test listener ID")?;
    bind_side_stream("slotstream-test", stream_id).await
}

fn plugin_command(listener: &LocalListener) -> Command {
    let mut command = Command::new(
        std::env::var("SLOTSTREAM_TEST_PLUGIN")
            .unwrap_or_else(|_| env!("CARGO_BIN_EXE_mesh-slotstream").to_string()),
    );
    command
        .env("MESH_LLM_PLUGIN_ENDPOINT", listener.endpoint())
        .env_remove("MESH_LLM_PLUGIN_TRANSPORT")
        .env_remove("MESH_LLM_PLUGIN_URL")
        .stdin(Stdio::null())
        .kill_on_drop(true);
    command
}

#[tokio::test]
async fn executable_handshake_and_clean_shutdown() -> Result<()> {
    let listener = host_listener().await?;
    let mut child = plugin_command(&listener).spawn()?;
    let mut stream = timeout(Duration::from_secs(10), listener.accept()).await??;
    assert_eq!(
        initialize(&mut stream, r#"{"url":"http://127.0.0.1:11434/v1"}"#).await?,
        "http://127.0.0.1:11434/v1"
    );
    let health = exchange(
        &mut stream,
        2,
        proto::envelope::Payload::HealthRequest(proto::HealthRequest {}),
    )
    .await?;
    assert!(matches!(
        health,
        proto::envelope::Payload::HealthResponse(_)
    ));
    let response = exchange(
        &mut stream,
        3,
        proto::envelope::Payload::ShutdownRequest(proto::ShutdownRequest {
            reason: "test complete".into(),
        }),
    )
    .await?;
    assert!(matches!(
        response,
        proto::envelope::Payload::ShutdownResponse(_)
    ));
    drop(stream);
    assert!(
        timeout(Duration::from_secs(10), child.wait())
            .await??
            .success()
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires separately installed Slotstream and downloaded model; see README"]
async fn real_slotstream_managed_inference() -> Result<()> {
    let binary = std::env::var("SLOTSTREAM_E2E_BINARY").context("SLOTSTREAM_E2E_BINARY")?;
    let model = std::env::var("SLOTSTREAM_E2E_MODEL_DIR").context("SLOTSTREAM_E2E_MODEL_DIR")?;
    let listener = host_listener().await?;
    let mut command = plugin_command(&listener);
    if binary != "bundled" {
        command.args(["--backend-command", &binary]);
    }
    let mut child = command
        .args([
            "--",
            "--model",
            &model,
            "--memory-gb",
            "22",
            "--max-context",
            "32768",
        ])
        .spawn()?;
    let mut stream = timeout(Duration::from_secs(10), listener.accept()).await??;
    let base = initialize(&mut stream, "{}").await?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(180))
        .build()?;
    let model_id = timeout(Duration::from_secs(240), async {
        loop {
            if let Ok(response) = client.get(format!("{base}/models")).send().await
                && response.status().is_success()
                && let Ok(value) = response.json::<serde_json::Value>().await
                && let Some(id) = value.pointer("/data/0/id").and_then(|id| id.as_str())
            {
                break id.to_string();
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    })
    .await
    .context("model readiness")?;
    let request = serde_json::json!({"model":model_id, "messages":[{"role":"user","content":"Reply with only the word hello."}], "max_tokens":64, "temperature":0, "stream":false});
    let response = client
        .post(format!("{base}/chat/completions"))
        .json(&request)
        .send()
        .await?
        .error_for_status()?
        .json::<serde_json::Value>()
        .await?;
    let content = response
        .pointer("/choices/0/message/content")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    assert!(!content.trim().is_empty(), "empty answer: {response}");
    eprintln!("REAL_SLOTSTREAM model={model_id} response={response}");
    let mut streaming = request.clone();
    streaming["stream"] = serde_json::json!(true);
    let body = client
        .post(format!("{base}/chat/completions"))
        .json(&streaming)
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    assert!(
        body.contains("data: [DONE]"),
        "SSE missing terminal marker: {body}"
    );
    let mut answer = String::new();
    for line in body.lines().filter_map(|line| line.strip_prefix("data: ")) {
        if line == "[DONE]" {
            continue;
        }
        let chunk: serde_json::Value = serde_json::from_str(line)?;
        if let Some(content) = chunk
            .pointer("/choices/0/delta/content")
            .and_then(|v| v.as_str())
        {
            answer.push_str(content);
        }
    }
    assert!(!answer.trim().is_empty(), "streaming answer empty: {body}");
    eprintln!("REAL_SLOTSTREAM streaming_answer={answer}");

    let response = exchange(
        &mut stream,
        2,
        proto::envelope::Payload::ShutdownRequest(proto::ShutdownRequest {
            reason: "real inference complete".into(),
        }),
    )
    .await?;
    assert!(matches!(
        response,
        proto::envelope::Payload::ShutdownResponse(_)
    ));
    drop(stream);
    assert!(
        timeout(Duration::from_secs(10), child.wait())
            .await??
            .success()
    );
    // The exact owned endpoint must become unreachable after plugin shutdown.
    timeout(Duration::from_secs(10), async {
        loop {
            if client.get(format!("{base}/models")).send().await.is_err() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .context("managed endpoint teardown")?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn explicit_pull_forwards_model_and_failure_without_serving() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir()?;
    let backend = dir.path().join("backend");
    let receipt = dir.path().join("args");
    std::fs::write(
        &backend,
        "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$RECEIPT\"\nexit 7\n",
    )?;
    std::fs::set_permissions(&backend, std::fs::Permissions::from_mode(0o700))?;
    let status = std::process::Command::new(env!("CARGO_BIN_EXE_mesh-slotstream"))
        .env("RECEIPT", &receipt)
        .args([
            "--backend-command",
            backend.to_str().unwrap(),
            "--pull-model",
            "fixture-model",
        ])
        .status()?;
    assert_eq!(status.code(), Some(7));
    assert_eq!(std::fs::read_to_string(receipt)?, "pull\nfixture-model\n");
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn selected_model_download_failure_does_not_start_server() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir()?;
    let backend = dir.path().join("backend");
    let receipt = dir.path().join("args");
    std::fs::write(
        &backend,
        "#!/bin/sh\nprintf '%s\\n' \"$@\" >> \"$RECEIPT\"\nexit 7\n",
    )?;
    std::fs::set_permissions(&backend, std::fs::Permissions::from_mode(0o700))?;
    let listener = host_listener().await?;
    let mut child = plugin_command(&listener)
        .env("RECEIPT", &receipt)
        .args([
            "--backend-command",
            backend.to_str().unwrap(),
            "--model",
            "fixture-model",
        ])
        .spawn()?;
    let mut stream = timeout(Duration::from_secs(10), listener.accept()).await??;
    let _ = initialize(&mut stream, "{}").await;
    let status = timeout(Duration::from_secs(10), child.wait()).await??;
    assert!(!status.success());
    assert_eq!(std::fs::read_to_string(receipt)?, "pull\nfixture-model\n");
    Ok(())
}
