use std::collections::{BTreeMap, HashMap};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;

use super::layout::{Layout, Output};
use super::outputs::parse_cast_outputs_value;

const IPC_LIMIT: u64 = 4 * 1024 * 1024;

pub(super) fn niri_socket_path() -> Option<std::ffi::OsString> {
    std::env::var_os("NIRI_SOCKET").filter(|s| !s.is_empty())
}

#[derive(Deserialize)]
enum IpcOutputsReply {
    Ok {
        #[serde(rename = "Outputs")]
        outputs: BTreeMap<String, Output>,
    },
    Err(String),
}

#[derive(Deserialize)]
enum IpcCastsReply {
    Ok {
        #[serde(rename = "Casts")]
        casts: serde_json::Value,
    },
    Err(String),
}

#[derive(Deserialize)]
enum IpcOutputConfigReply {
    Ok {
        #[serde(rename = "OutputConfigChanged")]
        changed: String,
    },
    Err(String),
}

fn parse_ipc_outputs_reply(bytes: &[u8]) -> Result<BTreeMap<String, Output>> {
    match serde_json::from_slice::<IpcOutputsReply>(bytes)
        .context("parsing niri IPC Outputs reply")?
    {
        IpcOutputsReply::Ok { outputs } => Ok(outputs),
        IpcOutputsReply::Err(msg) => anyhow::bail!("niri IPC Outputs error: {msg}"),
    }
}

pub(super) fn parse_ipc_casts_reply(bytes: &[u8]) -> Result<HashMap<u32, String>> {
    match serde_json::from_slice::<IpcCastsReply>(bytes).context("parsing niri IPC Casts reply")? {
        IpcCastsReply::Ok { casts } => Ok(parse_cast_outputs_value(&casts)),
        IpcCastsReply::Err(msg) => anyhow::bail!("niri IPC Casts error: {msg}"),
    }
}

fn parse_ipc_output_config_reply(bytes: &[u8]) -> Result<()> {
    match serde_json::from_slice::<IpcOutputConfigReply>(bytes)
        .context("parsing niri IPC Output reply")?
    {
        IpcOutputConfigReply::Ok { changed } if changed == "Applied" => Ok(()),
        IpcOutputConfigReply::Ok { changed } => {
            anyhow::bail!("niri IPC output change: {changed}")
        }
        IpcOutputConfigReply::Err(msg) => anyhow::bail!("niri IPC Output error: {msg}"),
    }
}

pub(super) fn ipc_request_via_socket(
    socket_path: &std::ffi::OsStr,
    request_line: &[u8],
) -> Result<Vec<u8>> {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::os::unix::net::UnixStream;
    use std::time::Duration;
    let mut stream = UnixStream::connect(socket_path).context("connecting to NIRI_SOCKET")?;
    let timeout = Some(Duration::from_secs(2));
    stream.set_read_timeout(timeout)?;
    stream.set_write_timeout(timeout)?;
    stream
        .write_all(request_line)
        .context("writing niri IPC request")?;
    let mut reader = BufReader::new(stream).take(IPC_LIMIT + 1);
    let mut line = Vec::new();
    reader
        .read_until(b'\n', &mut line)
        .context("reading niri IPC reply")?;
    ensure!(line.len() as u64 <= IPC_LIMIT, "niri IPC reply too large");
    Ok(line)
}

fn ipc_output_action_via_socket(
    socket_path: &std::ffi::OsStr,
    output: &str,
    action: serde_json::Value,
) -> Result<()> {
    let mut req = serde_json::to_vec(&serde_json::json!({
        "Output": { "output": output, "action": action }
    }))
    .context("encoding niri IPC Output request")?;
    req.push(b'\n');
    let reply = ipc_request_via_socket(socket_path, &req)?;
    parse_ipc_output_config_reply(&reply)
}

pub(super) fn try_ipc_output_action(output: &str, action: serde_json::Value) -> bool {
    let Some(sock) = niri_socket_path() else {
        return false;
    };
    match ipc_output_action_via_socket(&sock, output, action) {
        Ok(()) => true,
        Err(err) => {
            tracing::debug!(output, %err, "NIRI_SOCKET output action failed; falling back to niri msg");
            false
        }
    }
}

pub(super) fn query_via_socket(socket_path: &std::ffi::OsStr) -> Result<Layout> {
    let line = ipc_request_via_socket(socket_path, b"\"Outputs\"\n")?;
    Ok(Layout::from_outputs(parse_ipc_outputs_reply(&line)?))
}

#[cfg(native_qsv)]
pub(super) async fn query_via_socket_async(
    socket_path: &std::ffi::OsStr,
    stop: &tokio::sync::watch::Receiver<bool>,
) -> Result<Layout> {
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    let mut stop = stop.clone();
    let path = socket_path.to_owned();
    tokio::select! {
        biased;
        _ = stop.wait_for(|quit| *quit) => Err(anyhow::anyhow!("display probe stopped")),
        _ = tokio::time::sleep(Duration::from_secs(2)) => Err(anyhow::anyhow!("display probe timed out")),
        result = async move {
            let mut stream = tokio::net::UnixStream::connect(&path)
                .await
                .context("connecting to NIRI_SOCKET")?;
            stream
                .write_all(b"\"Outputs\"\n")
                .await
                .context("writing niri IPC Outputs request")?;
            let mut reader = BufReader::new(stream).take(IPC_LIMIT + 1);
            let mut line = Vec::new();
            reader
                .read_until(b'\n', &mut line)
                .await
                .context("reading niri IPC Outputs reply")?;
            ensure!(line.len() as u64 <= IPC_LIMIT, "niri IPC reply too large");
            Ok(Layout::from_outputs(parse_ipc_outputs_reply(&line)?))
        } => result,
    }
}

// QSV workers own a stop watch. Do not let a stalled compositor pin a
// blocking worker or wait for a full stdout pipe before draining it.
#[cfg(native_qsv)]
pub(super) async fn capture_probe_output(
    mut child: tokio::process::Child,
    mut stop: tokio::sync::watch::Receiver<bool>,
    timeout: std::time::Duration,
) -> Result<Vec<u8>> {
    use tokio::io::AsyncReadExt;
    let result = tokio::select! {
        biased;
        _ = stop.wait_for(|quit| *quit) => Err(anyhow::anyhow!("display probe stopped")),
        _ = tokio::time::sleep(timeout) => Err(anyhow::anyhow!("display probe timed out")),
        result = async {
            let stdout = child.stdout.take().context("missing niri stdout")?;
            let mut bytes = Vec::new();
            stdout.take(IPC_LIMIT + 1).read_to_end(&mut bytes).await?;
            ensure!(bytes.len() as u64 <= IPC_LIMIT, "niri output too large");
            ensure!(child.wait().await?.success(), "niri msg outputs failed");
            Ok(bytes)
        } => result,
    };
    if result.is_err() {
        // A cancelled read or wait does not terminate the child. Explicitly
        // reap before the retry loop can launch a replacement.
        let _ = child.start_kill();
        child.wait().await.context("reaping niri probe")?;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(native_qsv)]
    #[tokio::test]
    async fn capture_probe_drains_large_output_and_reaps_on_timeout_stop_and_close() {
        use std::{process::Stdio, time::Duration};
        use tokio::{process::Command, sync::watch, time::timeout};
        let (_keep, stop) = watch::channel(false);
        let child = Command::new("head")
            .args(["-c", "262144", "/dev/zero"])
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let bytes = capture_probe_output(child, stop, Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(bytes.len(), 262144);

        for cancel in [None, Some(true), Some(false)] {
            let (quit, stop) = watch::channel(false);
            let child = Command::new("sleep")
                .arg("30")
                .stdout(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let pid = child.id().unwrap() as libc::pid_t;
            let deadline = if cancel.is_none() {
                Duration::from_millis(50)
            } else {
                Duration::from_secs(10)
            };
            let probe = capture_probe_output(child, stop, deadline);
            let (result, ()) = tokio::join!(timeout(Duration::from_secs(2), probe), async move {
                tokio::time::sleep(Duration::from_millis(10)).await;
                match cancel {
                    Some(true) => quit.send(true).unwrap(),
                    Some(false) => drop(quit),
                    None => tokio::time::sleep(Duration::from_millis(100)).await,
                }
            });
            let err = result.unwrap().unwrap_err();
            assert!(err.to_string().contains(if cancel.is_some() {
                "stopped"
            } else {
                "timed out"
            }));
            // Linux retains /proc entries for zombies until they are reaped.
            assert!(!std::path::Path::new(&format!("/proc/{pid}")).exists());
        }
    }

    #[test]
    fn parse_niri_ipc_outputs_reply_handles_ok_and_err() {
        let ok = br#"{"Ok":{"Outputs":{"DP-1":{"current_mode":0,"modes":[{"width":1920,"height":1080,"refresh_rate":60000}],"vrr_supported":false,"vrr_enabled":false,"logical":{"x":0,"y":0,"width":1920,"height":1080,"transform":"Normal"}}}}}"#;
        let parsed = parse_ipc_outputs_reply(ok).unwrap();
        assert!(parsed.contains_key("DP-1"));
        let err = br#"{"Err":"boom"}"#;
        assert!(parse_ipc_outputs_reply(err).is_err());
    }

    #[test]
    fn parse_niri_ipc_casts_and_output_config_replies() {
        let casts_ok = br#"{"Ok":{"Casts":[{"pw_node_id":42,"target":{"Output":{"name":"DP-2"}}},{"pw_node_id":99,"target":{"Window":{"id":7}}}]}}"#;
        assert_eq!(
            parse_ipc_casts_reply(casts_ok).unwrap(),
            HashMap::from([(42, String::from("DP-2"))])
        );
        assert!(parse_ipc_casts_reply(br#"{"Err":"unsupported"}"#).is_err());

        assert!(
            parse_ipc_output_config_reply(br#"{"Ok":{"OutputConfigChanged":"Applied"}}"#).is_ok()
        );
        assert!(
            parse_ipc_output_config_reply(br#"{"Ok":{"OutputConfigChanged":"OutputWasMissing"}}"#)
                .is_err()
        );
        assert!(parse_ipc_output_config_reply(br#"{"Err":"bad request"}"#).is_err());
    }

    #[test]
    fn niri_ipc_output_action_roundtrips_over_unix_socket() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("niri.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            let req: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(req["Output"]["output"], "Virtual-1");
            assert_eq!(req["Output"]["action"], "On");
            stream
                .write_all(b"{\"Ok\":{\"OutputConfigChanged\":\"Applied\"}}\n")
                .unwrap();
        });
        ipc_output_action_via_socket(sock.as_os_str(), "Virtual-1", serde_json::json!("On"))
            .unwrap();
        server.join().unwrap();
    }
}
