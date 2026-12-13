//! `retire_session` (senpi `modes/rpc/retire-session.ts`, oh-my-openagent#15268): retires a session this host holds
//! only as a FILE, by its durable id, without opening it, so a controller on another device can retire a thread
//! nothing runs. A session an engine of this host holds is refused `session_live`: the caller closes it with
//! `close_session { retire: true }`, which drains its turn first.
//!
//! The retire is the retirement marker alone ([`maho_core::session_retirement`]): no file is opened, claimed,
//! unloaded or rewritten, and the session's transcript is left byte for byte as it was. A later `open_session` of the
//! same file is refused `session_retired` and `find_session` reports the retirement.
use crate::rpc_types::{
    RPC_ERROR_INVALID_ARGUMENT, RPC_ERROR_RETIRE_SESSION_UNSUPPORTED, RPC_ERROR_SESSION_AMBIGUOUS,
    RPC_ERROR_SESSION_LIVE, RPC_ERROR_SESSION_NOT_FOUND,
};
use maho_core::session_retirement::{RetirementFault, RetirementLock, RetirementReason};
use serde_json::{Map, Value, json};
use std::path::Path;

/// The one durable-id lookup this verb shares with `find_session` and `open_session { forkFrom }`: the file and the
/// folder its header names, or the refusal naming why there is no one file.
async fn find_one(
    agent_dir: &Path,
    durable_session_id: &str,
    hosted: &[Value],
) -> Result<(String, String, bool), (&'static str, String)> {
    match crate::host_session_find::lookup_session_file(agent_dir, durable_session_id, hosted).await
    {
        Ok(crate::host_session_find::SessionFileLookup::Found {
            session_path,
            cwd,
            open,
        }) => Ok((session_path, cwd, open)),
        Ok(crate::host_session_find::SessionFileLookup::Unknown) => Err((
            RPC_ERROR_SESSION_NOT_FOUND,
            "No session file of this host carries that id.".to_owned(),
        )),
        Ok(crate::host_session_find::SessionFileLookup::Ambiguous) => Err((
            RPC_ERROR_SESSION_AMBIGUOUS,
            "Two session files of this host carry that id.".to_owned(),
        )),
        Err(detail) => Err((
            crate::host_session_find::RPC_ERROR_FIND_SESSION_TOO_MANY,
            detail,
        )),
    }
}

fn envelope(command: &Value) -> Map<String, Value> {
    let mut response = Map::new();
    if let Some(id) = command.get("id").filter(|id| !id.is_null()) {
        response.insert("id".into(), id.clone());
    }
    response.insert("type".into(), "response".into());
    response.insert("command".into(), "retire_session".into());
    response
}

fn refusal(command: &Value, code: &str, detail: &str) -> Value {
    let mut response = envelope(command);
    response.insert("success".into(), false.into());
    response.insert("error".into(), code.into());
    response.insert("errorCode".into(), code.into());
    response.insert("errorData".into(), json!({ "detail": detail }));
    Value::Object(response)
}

fn retired_answer(command: &Value, retirement: Value, already_retired: bool) -> Value {
    let mut response = envelope(command);
    response.insert("success".into(), true.into());
    response.insert(
        "data".into(),
        json!({"retirement": retirement, "alreadyRetired": already_retired}),
    );
    Value::Object(response)
}

/// senpi `retireSessionById`: the RPC face. `agent_dir` is this host's own folder (the only one searched), and
/// `hosted` the host's live session rows (the `list_sessions` rows, workers included).
pub async fn retire_session(agent_dir: Option<&Path>, hosted: &[Value], command: &Value) -> Value {
    let durable_session_id = command
        .get("durableSessionId")
        .and_then(Value::as_str)
        .filter(|id| !id.trim().is_empty());
    let Some(durable_session_id) = durable_session_id else {
        return refusal(
            command,
            RPC_ERROR_INVALID_ARGUMENT,
            "retire_session needs durableSessionId, the session's own id.",
        );
    };
    let Some(agent_dir) = agent_dir else {
        return refusal(
            command,
            RPC_ERROR_RETIRE_SESSION_UNSUPPORTED,
            "This host keeps no session files.",
        );
    };
    let found = match find_one(agent_dir, durable_session_id, hosted).await {
        Ok(found) => found,
        Err((code, detail)) => return refusal(command, code, &detail),
    };
    if found.2 {
        return refusal(
            command,
            RPC_ERROR_SESSION_LIVE,
            "An engine of this host holds the session; close it with retire: true.",
        );
    }
    // The identity's own lock holds the read and the record together, so the answer's `alreadyRetired` is the record
    // this call read, and a marker another process wrote after it is not overwritten (senpi `recordRetirement`).
    let lock = match RetirementLock::acquire(agent_dir.to_path_buf(), durable_session_id.to_owned())
        .await
    {
        Ok(lock) => lock,
        Err(fault) => return retirement_fault_refusal(command, &fault),
    };
    let previous = match lock.read() {
        Ok(previous) => previous,
        Err(fault) => {
            let _released = lock.release();
            return retirement_fault_refusal(command, &fault);
        }
    };
    let retirement = match lock.record(RetirementReason::Requested) {
        Ok(retirement) => retirement,
        Err(fault) => {
            let _released = lock.release();
            return retirement_fault_refusal(command, &fault);
        }
    };
    let _released = lock.release();
    // An open admitted before the mark holds the identity until it is resident; it is live now, not file-only.
    if hosted
        .iter()
        .any(|row| row.get("durableSessionId").and_then(Value::as_str) == Some(durable_session_id))
    {
        return refusal(
            command,
            RPC_ERROR_SESSION_LIVE,
            "An engine of this host holds the session; close it with retire: true.",
        );
    }
    let retirement = serde_json::to_value(retirement).unwrap_or(Value::Null);
    retired_answer(command, retirement, previous.is_some())
}

fn retirement_fault_refusal(command: &Value, fault: &RetirementFault) -> Value {
    let mut response = envelope(command);
    response.insert("success".into(), false.into());
    response.insert("error".into(), fault.code().into());
    response.insert("errorCode".into(), fault.code().into());
    response.insert("errorData".into(), fault.detail());
    Value::Object(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use maho_core::session_retirement::read_session_retirement;

    const ID: &str = "0197f6e4-4cf9-7f44-a2d8-f8f7f49ee9e5";
    const OTHER_ID: &str = "0197f6e4-4cf9-7f44-a2d8-f8f7f49ee9d7";

    fn session_file(agent_dir: &Path, folder: &str, id: &str) -> String {
        let dir = agent_dir.join("sessions").join(folder);
        std::fs::create_dir_all(&dir).expect("session folder");
        let file = dir.join(format!("2026-11-29T00-00-00-000Z_{id}.jsonl"));
        std::fs::write(
            &file,
            format!(
                "{}\n",
                json!({"type":"session","version":3,"id":id,"timestamp":"2026-11-29T00:00:00.000Z","cwd":dir})
            ),
        )
        .expect("session file");
        file.to_string_lossy().into_owned()
    }

    // senpi rpc-retire-session.test.ts: a file-only session is retired without being opened, a repeat answers the
    // first record, and the transcript is untouched.
    #[tokio::test]
    async fn a_file_only_session_is_retired_and_a_repeat_answers_the_first_record() {
        let temp = tempfile::tempdir().expect("tempdir");
        let agent = temp.path();
        let file = session_file(agent, "--repo--", ID);
        let before = std::fs::read_to_string(&file).expect("session");

        let first = retire_session(
            Some(agent),
            &[],
            &json!({"id":"rs","type":"retire_session","durableSessionId":ID}),
        )
        .await;
        assert_eq!(first["success"], true);
        assert_eq!(first["command"], "retire_session");
        assert_eq!(first["data"]["alreadyRetired"], false);
        assert_eq!(first["data"]["retirement"]["reason"], "requested");
        let recorded = read_session_retirement(agent, ID)
            .expect("read")
            .expect("retired");
        assert_eq!(
            first["data"]["retirement"],
            serde_json::to_value(&recorded).expect("json")
        );
        assert_eq!(std::fs::read_to_string(&file).expect("session"), before);

        let again = retire_session(
            Some(agent),
            &[],
            &json!({"type":"retire_session","durableSessionId":ID}),
        )
        .await;
        assert_eq!(again["success"], true);
        assert_eq!(again["data"]["alreadyRetired"], true);
        assert_eq!(again["data"]["retirement"], first["data"]["retirement"]);
    }

    // senpi rpc-retire-session.test.ts: a hosted session is refused `session_live` and nothing is recorded.
    #[tokio::test]
    async fn a_hosted_session_is_refused_session_live_and_records_nothing() {
        let temp = tempfile::tempdir().expect("tempdir");
        let agent = temp.path();
        let hosted = [json!({"sessionId":"rpc-1","durableSessionId":ID,"sessionPath":"/s.jsonl"})];
        let answer = retire_session(
            Some(agent),
            &hosted,
            &json!({"type":"retire_session","durableSessionId":ID}),
        )
        .await;
        assert_eq!(answer["success"], false);
        assert_eq!(answer["errorCode"], "session_live");
        assert_eq!(read_session_retirement(agent, ID).expect("read"), None);
    }

    // senpi rpc-retire-session.test.ts: no file carries the id refuses `session_not_found`, and a blank id is
    // `invalid_argument`; neither records anything.
    #[tokio::test]
    async fn an_unknown_id_and_a_blank_argument_record_nothing() {
        let temp = tempfile::tempdir().expect("tempdir");
        let agent = temp.path();
        for (command, code) in [
            (
                json!({"type":"retire_session","durableSessionId":OTHER_ID}),
                "session_not_found",
            ),
            (
                json!({"type":"retire_session","durableSessionId":""}),
                "invalid_argument",
            ),
            (json!({"type":"retire_session"}), "invalid_argument"),
        ] {
            let answer = retire_session(Some(agent), &[], &command).await;
            assert_eq!(answer["success"], false, "{command}");
            assert_eq!(answer["errorCode"], code, "{command}");
        }
        assert_eq!(
            read_session_retirement(agent, OTHER_ID).expect("read"),
            None
        );
    }

    // senpi `session_ambiguous`: two files of this host carry the id, so neither is retired.
    #[tokio::test]
    async fn two_files_carrying_the_id_are_ambiguous() {
        let temp = tempfile::tempdir().expect("tempdir");
        let agent = temp.path();
        session_file(agent, "--one--", ID);
        session_file(agent, "--two--", ID);
        let answer = retire_session(
            Some(agent),
            &[],
            &json!({"type":"retire_session","durableSessionId":ID}),
        )
        .await;
        assert_eq!(answer["errorCode"], "session_ambiguous");
        assert_eq!(read_session_retirement(agent, ID).expect("read"), None);
    }

    // senpi `retire_session_unsupported`: with no agent dir there are no session files at all.
    #[tokio::test]
    async fn a_host_with_no_agent_directory_is_unsupported() {
        let answer = retire_session(
            None,
            &[],
            &json!({"type":"retire_session","durableSessionId":ID}),
        )
        .await;
        assert_eq!(answer["errorCode"], "retire_session_unsupported");
    }
}
