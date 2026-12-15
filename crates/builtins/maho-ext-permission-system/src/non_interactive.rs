use crate::{
    events::PermissionEventEmitter,
    types::{DENIAL_IS_FINAL, Reply, ReplyInput, Request},
};

/// Answers, with no UI to ask (print mode, unbound SDK), a request the permission service is still
/// asking about. The service has already applied every rule and found at least one pattern it must
/// ask about, so the answer is always a refusal with a reason, never an approval; a configured allow
/// or deny for the other patterns does not change that. `preset_bound` is set when the `auto`
/// preset is active.
/// senpi#7572 `NoUIOptions`: `no_answerer` is set while the run's designated answerer is not connected, so
/// nobody can answer the prompt.
pub fn handle_no_ui(
    request: &Request,
    preset_bound: bool,
    emitter: &PermissionEventEmitter,
) -> Result<ReplyInput, serde_json::Error> {
    handle_no_ui_with(request, preset_bound, emitter, false)
}

pub fn handle_no_ui_with(
    request: &Request,
    preset_bound: bool,
    emitter: &PermissionEventEmitter,
    no_answerer: bool,
) -> Result<ReplyInput, serde_json::Error> {
    emitter.emit_asked(request)?;
    let patterns = request.patterns.join(", ");
    let permission = &request.permission;
    // mhc divergence (docs/divergences.md SD-1): a headless external path names the guarded-preset
    // escape hatches instead of the generic flag hint. Still a refusal.
    // A system refusal, not the user's feedback: no user was asked (senpi#4401).
    let refusal = if no_answerer {
        format!(
            "Permission required for {permission} ({patterns}), and this run's designated answerer is not connected, so nobody can answer the prompt and the call did not run. {DENIAL_IS_FINAL} The client that opened the run can attach again with its answer key, or close and reopen the run to answer from there."
        )
    } else if permission == "external_directory" && !preset_bound {
        format!(
            "Permission required to access {patterns} outside the working directory. Allow it with --permission external_directory=allow, set permissionPreset to \"full-access\", or add a permission rule. {DENIAL_IS_FINAL}"
        )
    } else if preset_bound {
        format!(
            "Permission required for {permission} ({patterns}), and there is no UI to ask, so the call did not run. {DENIAL_IS_FINAL} Under the auto preset, allow rules do not widen what it approves; the user can run it interactively or choose another preset."
        )
    } else {
        format!(
            "Permission required for {permission} ({patterns}), and there is no UI to ask, so the call did not run. {DENIAL_IS_FINAL} The user can allow it with --permission {permission}=allow."
        )
    };
    Ok(ReplyInput {
        request_id: request.id.clone(),
        reply: Reply::Reject,
        always: None,
        message: None,
        refusal: Some(refusal),
    })
}
