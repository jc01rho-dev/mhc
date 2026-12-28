//! The `dots_task` tool of omo-nyang `src/dots-tool.ts`. Which worker takes a piece, and when the fleet takes it instead, is
//! decided by that script alone; this module only runs `dots-tool.ts run` and hands back its answer.

use maho_agent::types::AgentToolResult;
use maho_ai::utils::abort::AbortSignal;
use maho_ext_api::{ExtensionApi, ExtensionFailure};
use maho_tools::definition::{ToolDefinition, ToolError};
use serde::Deserialize;
use serde_json::{Value, json};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::Arc;
use tokio::io::AsyncWriteExt;

pub const TOOL_NAME: &str = "dots_task";

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct PieceReply {
    pub text: String,
    pub error: bool,
}

pub type PieceFuture = Pin<Box<dyn Future<Output = Result<PieceReply, String>> + Send>>;
pub type PieceCall = Arc<dyn Fn(Value, Option<AbortSignal>) -> PieceFuture + Send + Sync>;

pub fn dots_tool_script(directory: &Path) -> PathBuf {
    directory.join("dots-tool.ts")
}

/// Runs the script with the input as the first line of its stdin, which is then held open. Closing it is how the script learns that nobody wants the answer any more, so an
/// aborted call, a dropped future and a dead engine all end in the script cancelling the job it had started.
pub fn piece_call(bun: String, script: PathBuf) -> PieceCall {
    Arc::new(move |input, signal| {
        let (bun, script) = (bun.clone(), script.clone());
        Box::pin(async move {
            let mut child = tokio::process::Command::new(bun)
                .arg(&script)
                .arg("run")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|error| error.to_string())?;
            let mut wanted = child.stdin.take();
            if let Some(stdin) = &mut wanted {
                // A script that ended before reading says why on stderr, which is reported below.
                let _ = stdin.write_all(format!("{input}\n").as_bytes()).await;
            }
            let mut finished = Box::pin(child.wait_with_output());
            let output = match &signal {
                Some(signal) => tokio::select! {
                    biased;
                    () = signal.cancelled() => None,
                    output = &mut finished => Some(output),
                },
                None => Some(finished.as_mut().await),
            };
            drop(wanted);
            let Some(output) = output else {
                // The script still has to send the cancellation; it is waited for so that it leaves no zombie.
                tokio::spawn(finished);
                return Err("dots task cancelled".into());
            };
            let output = output.map_err(|error| error.to_string())?;
            if !output.status.success() {
                let detail = String::from_utf8_lossy(&output.stderr);
                let tail: Vec<char> = detail.trim().chars().rev().take(500).collect();
                return Err(format!(
                    "dots-tool failed: {}",
                    tail.into_iter().rev().collect::<String>()
                ));
            }
            let out = String::from_utf8_lossy(&output.stdout);
            serde_json::from_str(out.trim().lines().last().unwrap_or(""))
                .map_err(|error| format!("dots-tool answer is not readable: {error}"))
        })
    })
}

pub async fn run_piece(
    call: &PieceCall,
    input: Value,
    signal: Option<AbortSignal>,
) -> Result<AgentToolResult, ExtensionFailure> {
    let reply = call(input, signal).await.map_err(ExtensionFailure::new)?;
    let mut result = AgentToolResult::text(reply.text);
    if reply.error {
        result.is_error = Some(true);
    }
    Ok(result)
}

fn parameters() -> Value {
    json!({
        "type": "object",
        "properties": {
            "prompt": { "type": "string", "description": "Complete standalone assignment" },
            "project": { "type": "string", "description": "Absolute path of a checkout of the project; its origin is what the worker gets" },
            "title": { "type": "string", "description": "Short task title" },
            "timeout_minutes": { "type": "integer", "minimum": 1, "maximum": 240, "description": "Turn limit, default 40" },
            "branch": { "type": "string", "description": "Pushed branch to start from; omit for the project's usual one" },
            "dot": { "type": "string", "description": "Only when the owner asked for a dot: its number or account name, or \"any\". Omit otherwise; the fleet then takes over when no dot is free" }
        },
        "required": ["prompt", "project", "title"],
        "additionalProperties": false
    })
}

pub fn definition() -> ToolDefinition {
    let mut tool = ToolDefinition::new(
        TOOL_NAME,
        "Delegate a self-contained project task to an already-running Dots worker; with none available it runs on the existing fleet. \
The worker starts from the newest pushed commit of the project's branch, has no network and cannot push; its commits come back as a ref to review. \
Never retry an uncertain assignment.",
        parameters(),
        Arc::new(|_call| {
            Box::pin(async {
                Err(ToolError::Message(
                    "dots_task runs through its extension executor".into(),
                ))
            })
        }),
    );
    tool.label = "Dots task".into();
    tool.prompt_snippet = Some(
        "Give a self-contained code piece to one of the owner's Dots workers and get its commits back".into(),
    );
    tool.prompt_guidelines = Some(vec![
        "Every separable code piece of any project, even a single one, goes to dots_task first, before in-session `task` children or the fleet; \
send several in one eval parallel(). Review and test each returned ref before using it. \
Keep work that needs the network, a private value, another machine or commits not pushed yet; for pushed ones pass `branch`.".into(),
        "When the owner asks for a dot, pass `dot`: the one he names (DOT-2, dot3, or an account name), or \"any\" when he only says to use a dot (\"닷으로 해줘\"). \
A refusal is then told to him, not sent elsewhere. If the work is something a dot cannot do, tell him why first.".into(),
    ]);
    tool
}

pub fn register_dots_tool(api: &mut ExtensionApi, call: PieceCall) -> Result<(), ExtensionFailure> {
    // A fleet session never hands its own work on again.
    if std::env::var_os("OMOMEOW_FLEET_RUN").is_some_and(|v| !v.is_empty()) {
        return Ok(());
    }
    api.register_tool_with_extension_context(
        definition(),
        Arc::new(move |_, params, signal, _, _| {
            let call = Arc::clone(&call);
            Box::pin(async move { run_piece(&call, params, signal).await })
        }),
    )
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use maho_ai::utils::abort::AbortController;

    fn script(body: &str) -> (PathBuf, PieceCall) {
        let path = std::env::temp_dir().join(format!("dots-tool-{}.sh", uuid::Uuid::new_v4()));
        std::fs::write(&path, body).expect("the stand-in script is written");
        let call = piece_call("sh".into(), path.clone());
        (path, call)
    }

    #[tokio::test]
    async fn the_last_line_of_the_script_is_the_answer() {
        let (path, call) = script(
            "[ \"$1\" = run ] || exit 3\nread -r line\n[ \"$line\" = '{\"prompt\":\"p\"}' ] || exit 4\necho log line\nprintf '{\"text\":\"%s\",\"error\":true}\\n' ok\n",
        );
        let reply = call(json!({"prompt": "p"}), None).await.unwrap();
        assert_eq!(
            reply,
            PieceReply {
                text: "ok".into(),
                error: true
            }
        );
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn a_script_that_fails_reports_its_error() {
        let (path, call) = script("echo broken >&2\nexit 1\n");
        let error = call(json!({}), None).await.unwrap_err();
        assert_eq!(error, "dots-tool failed: broken");
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn an_aborted_call_closes_the_pipe_so_the_script_can_cancel_its_job() {
        let fifo = std::env::temp_dir().join(format!("dots-tool-{}.fifo", uuid::Uuid::new_v4()));
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        // `cat` ends only when stdin closes; the word written after it is the cancellation.
        let (path, call) = script(&format!(
            "cat >/dev/null\necho cancelled >'{}'\n",
            fifo.display()
        ));
        let controller = AbortController::new();
        let running = tokio::spawn(call(json!({}), Some(controller.signal())));
        controller.abort(None);
        assert_eq!(running.await.unwrap().unwrap_err(), "dots task cancelled");
        let read = fifo.clone();
        let said = tokio::task::spawn_blocking(move || std::fs::read_to_string(read))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(said, "cancelled\n");
        std::fs::remove_file(path).unwrap();
        std::fs::remove_file(fifo).unwrap();
    }
}
