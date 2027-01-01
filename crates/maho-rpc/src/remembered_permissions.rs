//! `list_remembered_permissions` / `remove_remembered_permission` (senpi `modes/rpc/remembered-permissions.ts`,
//! senpi#8870): the "Always allow" rules a project's person has given, for a settings screen. Both name the
//! project's folder and need no open session. The store is `maho_core::permission_storage`; every open session of the
//! project follows a removal on its next decision.
use std::path::Path;

use maho_core::permission_storage::{
    RememberedPermission, RememberedPermissionRemoval, list_remembered_permissions,
    remove_remembered_permissions,
};
use serde_json::{Map, Value, json};

/// A store that cannot be read, or that is a link, is refused with this code (senpi
/// `RPC_ERROR_REMEMBERED_PERMISSIONS_UNAVAILABLE`).
pub const RPC_ERROR_REMEMBERED_PERMISSIONS_UNAVAILABLE: &str = "remembered_permissions_unavailable";

fn envelope(command: &Value, kind: &str) -> Map<String, Value> {
    let mut response = Map::new();
    if let Some(id) = command.get("id").filter(|id| !id.is_null()) {
        response.insert("id".into(), id.clone());
    }
    response.insert("type".into(), "response".into());
    response.insert("command".into(), kind.into());
    response
}

fn refusal(command: &Value, kind: &str, code: &str, error: &str) -> Value {
    let mut response = envelope(command, kind);
    response.insert("success".into(), false.into());
    response.insert("error".into(), error.into());
    response.insert("errorCode".into(), code.into());
    Value::Object(response)
}

fn named(command: &Value) -> Option<RememberedPermissionRemoval> {
    let all = command.get("all");
    let raw_permission = command.get("permission");
    let raw_pattern = command.get("pattern");
    if all == Some(&Value::Bool(true)) {
        return (raw_permission.is_none() && raw_pattern.is_none())
            .then_some(RememberedPermissionRemoval::All);
    }
    if all.is_some() {
        return None;
    }
    Some(RememberedPermissionRemoval::One(RememberedPermission {
        permission: raw_permission.and_then(Value::as_str)?.to_owned(),
        pattern: raw_pattern.and_then(Value::as_str)?.to_owned(),
    }))
}

/// senpi `answerRememberedPermissions`: the RPC face of the two host commands.
pub fn answer_remembered_permissions(agent_dir: Option<&Path>, command: &Value) -> Value {
    let kind = command
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let Some(cwd) = command
        .get("cwd")
        .and_then(Value::as_str)
        .filter(|cwd| Path::new(cwd).is_absolute())
    else {
        return refusal(
            command,
            kind,
            crate::rpc_types::RPC_ERROR_INVALID_ARGUMENT,
            &format!("{kind} needs cwd, the project's absolute folder."),
        );
    };
    let Some(agent_dir) = agent_dir else {
        return refusal(
            command,
            kind,
            RPC_ERROR_REMEMBERED_PERMISSIONS_UNAVAILABLE,
            "This host keeps no agent directory.",
        );
    };
    if kind == "list_remembered_permissions" {
        return match list_remembered_permissions(agent_dir, Path::new(cwd)) {
            Ok(rules) => {
                let rules: Vec<Value> = rules
                    .into_iter()
                    .map(|rule| json!({"permission": rule.permission, "pattern": rule.pattern}))
                    .collect();
                let mut response = envelope(command, kind);
                response.insert("success".into(), true.into());
                response.insert("data".into(), json!({ "rules": rules }));
                Value::Object(response)
            }
            Err(error) => refusal(
                command,
                kind,
                RPC_ERROR_REMEMBERED_PERMISSIONS_UNAVAILABLE,
                &error.to_string(),
            ),
        };
    }
    if kind != "remove_remembered_permission" {
        return refusal(
            command,
            kind,
            crate::rpc_types::RPC_ERROR_INVALID_ARGUMENT,
            &format!("Unknown remembered permissions command: {kind}"),
        );
    }
    let Some(removal) = named(command) else {
        return refusal(
            command,
            kind,
            crate::rpc_types::RPC_ERROR_INVALID_ARGUMENT,
            "Name either permission and pattern, or all: true.",
        );
    };
    match remove_remembered_permissions(agent_dir, Path::new(cwd), &removal) {
        Ok(removed) => {
            let mut response = envelope(command, kind);
            response.insert("success".into(), true.into());
            response.insert("data".into(), json!({ "removed": removed }));
            Value::Object(response)
        }
        Err(error) => refusal(
            command,
            kind,
            RPC_ERROR_REMEMBERED_PERMISSIONS_UNAVAILABLE,
            &error.to_string(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_relative_or_missing_cwd_and_a_partial_rule_are_invalid_arguments() {
        let agent = tempfile::tempdir().expect("agent dir");
        let list = answer_remembered_permissions(
            Some(agent.path()),
            &json!({"id": "l", "type": "list_remembered_permissions", "cwd": "relative"}),
        );
        assert_eq!(list["success"], false);
        assert_eq!(list["errorCode"], "invalid_argument");
        let remove = answer_remembered_permissions(
            Some(agent.path()),
            &json!({"id": "r", "type": "remove_remembered_permission", "cwd": "/tmp"}),
        );
        assert_eq!(remove["errorCode"], "invalid_argument");
        let both = answer_remembered_permissions(
            Some(agent.path()),
            &json!({
                "id": "b", "type": "remove_remembered_permission", "cwd": "/tmp",
                "permission": "bash", "pattern": "ls *", "all": true
            }),
        );
        assert_eq!(both["errorCode"], "invalid_argument");
        let typed = answer_remembered_permissions(
            Some(agent.path()),
            &json!({
                "id": "t", "type": "remove_remembered_permission", "cwd": "/tmp",
                "permission": 123, "all": true
            }),
        );
        assert_eq!(typed["success"], false);
        assert_eq!(typed["errorCode"], "invalid_argument");
    }

    #[test]
    fn rules_are_listed_and_removed_one_or_all() {
        use maho_core::permission_rules::{Action, Rule};
        use maho_core::permission_storage::append_approved;
        let agent = tempfile::tempdir().expect("agent dir");
        let project = tempfile::tempdir().expect("project dir");
        let cwd = project.path().to_string_lossy().into_owned();
        let rule = |pattern: &str| Rule {
            preset: false,
            narrow_only: false,
            permission: "bash".into(),
            pattern: pattern.into(),
            action: Action::Allow,
        };
        append_approved(agent.path(), project.path(), &[rule("git *"), rule("ls *")])
            .expect("seed store");
        let listed = answer_remembered_permissions(
            Some(agent.path()),
            &json!({"id": "l", "type": "list_remembered_permissions", "cwd": cwd}),
        );
        assert_eq!(
            listed["data"]["rules"],
            json!([
                {"permission": "bash", "pattern": "git *"},
                {"permission": "bash", "pattern": "ls *"}
            ])
        );
        let one = answer_remembered_permissions(
            Some(agent.path()),
            &json!({
                "id": "r1", "type": "remove_remembered_permission", "cwd": cwd,
                "permission": "bash", "pattern": "git *"
            }),
        );
        assert_eq!(one["success"], true);
        assert_eq!(one["data"]["removed"], 1);
        let all = answer_remembered_permissions(
            Some(agent.path()),
            &json!({"id": "r2", "type": "remove_remembered_permission", "cwd": cwd, "all": true}),
        );
        assert_eq!(all["success"], true);
        assert_eq!(all["data"]["removed"], 1);
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_or_unreadable_store_refuses_with_the_unavailable_code() {
        use std::os::unix::fs::symlink;
        let agent = tempfile::tempdir().expect("agent dir");
        let project = tempfile::tempdir().expect("project dir");
        let cwd = project.path().to_string_lossy().into_owned();
        let store =
            maho_core::permission_storage::approved_store_path(agent.path(), project.path());
        std::fs::create_dir_all(store.parent().expect("store parent")).expect("store dir");
        let target = project.path().join("elsewhere.jsonl");
        std::fs::write(&target, b"").expect("target");
        symlink(&target, &store).expect("symlink");
        let listed = answer_remembered_permissions(
            Some(agent.path()),
            &json!({"id": "l", "type": "list_remembered_permissions", "cwd": cwd}),
        );
        assert_eq!(listed["success"], false);
        assert_eq!(listed["errorCode"], "remembered_permissions_unavailable");
        let removed = answer_remembered_permissions(
            Some(agent.path()),
            &json!({"id": "r", "type": "remove_remembered_permission", "cwd": cwd, "all": true}),
        );
        assert_eq!(removed["success"], false);
        assert_eq!(removed["errorCode"], "remembered_permissions_unavailable");
        std::fs::remove_file(&store).expect("remove link");
        std::fs::create_dir(&store).expect("store as a directory");
        let listed = answer_remembered_permissions(
            Some(agent.path()),
            &json!({"id": "l", "type": "list_remembered_permissions", "cwd": cwd}),
        );
        assert_eq!(listed["success"], false);
        assert_eq!(listed["errorCode"], "remembered_permissions_unavailable");
    }

    #[test]
    fn a_project_without_rules_lists_none_and_removing_one_removes_nothing() {
        let agent = tempfile::tempdir().expect("agent dir");
        let project = tempfile::tempdir().expect("project dir");
        let cwd = project.path().to_string_lossy().into_owned();
        let listed = answer_remembered_permissions(
            Some(agent.path()),
            &json!({"id": "l", "type": "list_remembered_permissions", "cwd": cwd}),
        );
        assert_eq!(listed["success"], true);
        assert_eq!(listed["data"]["rules"], json!([]));
        let removed = answer_remembered_permissions(
            Some(agent.path()),
            &json!({
                "id": "r", "type": "remove_remembered_permission", "cwd": cwd,
                "permission": "bash", "pattern": "ls *"
            }),
        );
        assert_eq!(removed["success"], true);
        assert_eq!(removed["data"]["removed"], 0);
    }

    #[test]
    fn a_host_without_an_agent_directory_refuses_with_the_unavailable_code() {
        let answer = answer_remembered_permissions(
            None,
            &json!({"id": "l", "type": "list_remembered_permissions", "cwd": "/tmp"}),
        );
        assert_eq!(answer["success"], false);
        assert_eq!(answer["errorCode"], "remembered_permissions_unavailable");
    }
}
