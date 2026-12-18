//! Where a `thread_create` lands, on this device or another.
//!
//! Upstream counterpart: `thread/remote/plan-create.ts`, the folder and fork steps of `remote/cross-device.ts`
//! `planCreate`, and `existingHere` of `control/create.ts`.

use std::path::Path;

use maho_thread_address_core::{HERE, ParsedAddress, parse_address};
use serde_json::{Value, json};

use crate::thread::address::{
    ResolveContext, ResolveOptions as AddressResolveOptions, ResolvedWhere, ladder,
    resolve_address, target_device,
};
use crate::thread::addressing::{ThreadAddressEntry, to_thread_address_entries};
use crate::thread::contracts_create_params::ThreadCreateInput;
use crate::thread::contracts_results::{ThreadResultSummary, ThreadStatus};
use crate::thread::errors::{ThreadToolFailure, thread_tool_failure};
use crate::thread::remote::ports::{
    RemoteCommandOutcome, RemoteThreadSurface, row_folder, row_status,
};
use crate::thread::remote::remote_ops::{remote_ready, reply_data};
use crate::thread::thread_row::opened_result;

use super::create_folder::place_folder;
use super::locate::{RemoteControlLocator, ThreadCall, send_address_book};
use super::operations::error_json;
use super::port::{ControlError, SessionOpenRequest};
use super::relay_session_host::displayed_thread;
use super::session_host::{OPEN_SESSION_FORK, session_summary};

/// The fields of an open that placement decides.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OpenFields {
    pub cwd: Option<String>,
    pub session_path: Option<String>,
    pub fork_from: Option<String>,
    /// The account device whose engine opens, when placement sent the open past this device.
    pub remote: Option<String>,
    /// The session that device reopens by, for a reopen of a thread it holds and this one does not.
    pub remote_session: Option<String>,
}

/// What this device answers for an existing thread named to `thread_create`.
#[derive(Debug)]
pub enum LocalExisting {
    Live(Box<ThreadResultSummary>),
    File {
        session_path: String,
        name: Option<String>,
        cwd: Option<String>,
    },
    Error(Box<ThreadToolFailure>),
}

/// `Open`: the host opens `request` (`creates` is false for an existing thread's file); `Done`: a refusal, or an existing
/// thread that is live already and needs no open (`deduplicated`).
#[derive(Debug)]
pub enum CreatePlan {
    Open {
        request: OpenFields,
        creates: bool,
        previous_name: Option<String>,
        reopened_id: Option<String>,
        local_alias: Option<&'static str>,
    },
    Done {
        result: Value,
        thread: Option<Box<ThreadResultSummary>>,
    },
}

impl CreatePlan {
    pub fn done(result: Value) -> Self {
        Self::Done {
            result,
            thread: None,
        }
    }
}

fn invalid(message: &str, next_action: &str) -> CreatePlan {
    CreatePlan::done(error_json(thread_tool_failure(
        "invalid_arguments",
        message,
        next_action,
        None,
    )))
}

fn already_live(thread: Box<ThreadResultSummary>) -> CreatePlan {
    CreatePlan::Done {
        result: opened_result(&thread, true),
        thread: Some(thread),
    }
}

/// An existing thread this device is asked to open: live in the view, a session file the address book names, or neither.
pub async fn existing_here(call: &ThreadCall, address: &str, caller_id: &str) -> LocalExisting {
    let book_for = |part: &str| -> Vec<ThreadAddressEntry> {
        to_thread_address_entries(&send_address_book(call, part, true))
    };
    let text = match parse_address(address) {
        ParsedAddress::Device { device, thread, .. } if device == HERE => thread,
        _ => address.to_owned(),
    };
    let local = book_for(&text);
    let context = ResolveContext {
        remote: None,
        caller_workspace_root: &call.caller_workspace_root,
        local: &local,
        local_for: None,
        caller_id,
    };
    let options = AddressResolveOptions {
        all_scope: true,
        ..AddressResolveOptions::default()
    };
    let resolved = match ladder(&context, &local, &text, &options) {
        Ok((entry, _)) => entry,
        Err(refusal) => return LocalExisting::Error(refusal),
    };
    if let Some(session) = call.view.target_session(&resolved.thread_id) {
        return LocalExisting::Live(Box::new(session_summary(session, &call.now)));
    }
    let book = send_address_book(call, &resolved.thread_id, true);
    let found = book
        .iter()
        .find(|candidate| candidate.thread_id == resolved.thread_id)
        .and_then(|entry| {
            entry
                .session_path
                .clone()
                .map(|session_path| (entry, session_path))
        });
    let Some((entry, session_path)) = found else {
        return LocalExisting::Error(Box::new(thread_tool_failure(
            "not_resumable",
            "The thread has no session file on this device to open.",
            "Call thread_list (tool.thread_list() in an eval cell) and pick a thread it lists.",
            None,
        )));
    };
    let name = entry
        .name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned);
    let cwd = Some(entry.cwd.clone()).filter(|cwd| Path::new(cwd).is_absolute());
    LocalExisting::File {
        session_path,
        name,
        cwd,
    }
}

/// The open of a session file here: it names the folder the file records (#14296).
pub fn file_open(session_path: &str, cwd: Option<&str>) -> SessionOpenRequest {
    SessionOpenRequest {
        session_path: Some(session_path.to_owned()),
        cwd: cwd.map(str::to_owned),
        ..SessionOpenRequest::default()
    }
}

async fn open_here(call: &ThreadCall, address: &str, caller_id: &str) -> CreatePlan {
    match existing_here(call, address, caller_id).await {
        LocalExisting::Error(failure) => CreatePlan::done(error_json(*failure)),
        LocalExisting::Live(thread) => already_live(thread),
        LocalExisting::File {
            session_path,
            name,
            cwd,
        } => CreatePlan::Open {
            request: OpenFields {
                cwd,
                session_path: Some(session_path),
                fork_from: None,
                ..OpenFields::default()
            },
            creates: false,
            previous_name: name,
            reopened_id: None,
            local_alias: None,
        },
    }
}

async fn resolve_across_account(
    call: &ThreadCall,
    remote: &RemoteThreadSurface,
    address: &str,
    caller_id: &str,
) -> Result<crate::thread::address::Resolved, ThreadToolFailure> {
    let book_for = |part: &str| -> Vec<ThreadAddressEntry> {
        to_thread_address_entries(&send_address_book(call, part, true))
    };
    let local = book_for(address);
    let context = ResolveContext {
        remote: Some(remote),
        caller_workspace_root: &call.caller_workspace_root,
        local: &local,
        local_for: Some(&book_for),
        caller_id,
    };
    let options = AddressResolveOptions {
        all_scope: true,
        probe: true,
        ..AddressResolveOptions::default()
    };
    resolve_address(&context, address, &options)
        .await
        .map_err(|refusal| *refusal)
}

fn relay_host_unsupported(
    message: impl Into<String>,
    next_action: &str,
    device: Option<&str>,
) -> CreatePlan {
    let mut details = serde_json::Map::new();
    details.insert("reason".to_owned(), json!("relay_session_host_unsupported"));
    if let Some(device) = device {
        details.insert("device".to_owned(), json!(device));
    }
    CreatePlan::done(error_json(thread_tool_failure(
        "unsupported",
        message,
        next_action,
        Some(Value::Object(details)),
    )))
}

/// `fork_from` on an engine that does not fork on open (#13031).
pub fn fork_unsupported(source: &str, device: Option<&str>) -> Value {
    let mut details = serde_json::Map::new();
    details.insert("reason".to_owned(), json!("fork_unsupported"));
    details.insert("thread".to_owned(), json!(source));
    if let Some(device) = device {
        details.insert("device".to_owned(), json!(device));
    }
    error_json(thread_tool_failure(
        "unsupported",
        "fork_from cannot fork here: this engine opens a blank session instead of a fork, so no thread was created.",
        "Update omo on the device that holds the source so its engine forks, or create the thread without fork_from and hand it the source's context with thread_send; thread_read reads the source (tool.thread_send() and tool.thread_read() in an eval cell).",
        Some(Value::Object(details)),
    ))
}

async fn relay_forks(remote: &RemoteThreadSurface, device: &str) -> bool {
    let info = remote
        .sessions
        .endpoint_command(
            device.to_owned(),
            json!({ "type": "get_protocol_info", "observe": true }),
        )
        .await;
    let RemoteCommandOutcome::Ok { response, .. } = info else {
        return false;
    };
    reply_data(&response)
        .get("capabilities")
        .and_then(Value::as_array)
        .is_some_and(|names| {
            names
                .iter()
                .any(|name| name.as_str() == Some(OPEN_SESSION_FORK))
        })
}

pub async fn plan_create(
    call: &ThreadCall,
    value: &ThreadCreateInput,
    caller_id: &str,
) -> CreatePlan {
    if value.worktree.is_some() && value.thread.is_some() {
        return invalid(
            "worktree creates a new thread's folder; thread opens an existing thread.",
            "Drop worktree to open the thread, or drop thread to create a new one in a worktree.",
        );
    }
    if value.thread.is_some() && value.device.is_some() {
        return invalid(
            "An existing thread is named by its id or alias only, never with a device.",
            "Drop device; the thread's device is found from the account's session list.",
        );
    }
    if value.thread.is_some() && value.fork_from.is_some() {
        return invalid(
            "thread opens an existing thread; fork_from creates a new one. Pass one of them.",
            "Pass thread to open it, or fork_from to fork it.",
        );
    }
    let caller_cwd: Option<&str> =
        Some(call.caller_workspace_root.as_str()).filter(|root| !root.trim().is_empty());
    let remote_surface = call
        .remote
        .as_deref()
        .and_then(RemoteControlLocator::remote_surface);
    let plan = if let Some(remote) = remote_surface {
        let mut local_alias: Option<&'static str> = None;
        let mut cached_target: Option<Result<crate::thread::address::Resolved, ThreadToolFailure>> =
            None;
        if let Some(alias) = value.alias.as_deref() {
            if let Some(registry) = &remote.aliases {
                match registry.resolve(alias.to_owned()).await {
                    Ok(holder) => {
                        let opens_holder = match value.thread.as_deref() {
                            None => false,
                            Some(thread) if thread == alias => true,
                            Some(thread) => {
                                let resolved =
                                    resolve_across_account(call, remote, thread, caller_id).await;
                                let matches = match &resolved {
                                    Ok(hit) => match &hit.where_ {
                                        ResolvedWhere::Device { row } => {
                                            row.device == holder.device
                                                && (row.durable_id.as_deref()
                                                    == Some(holder.session_id.as_str())
                                                    || row.session_id == holder.session_id)
                                        }
                                        ResolvedWhere::Here { .. } => {
                                            hit.thread == holder.session_id
                                        }
                                    },
                                    Err(_) => thread == holder.session_id,
                                };
                                cached_target = Some(resolved);
                                matches
                            }
                        };
                        if !opens_holder {
                            return CreatePlan::done(error_json(thread_tool_failure(
                                "alias_taken",
                                format!("The alias {alias} is held by another thread."),
                                "Choose another alias; the holder is named in details.",
                                Some(json!({
                                    "holder": {
                                        "thread": holder.session_id,
                                        "device": holder.device,
                                    }
                                })),
                            )));
                        }
                    }
                    Err(err) if err.code != "alias_not_found" => {
                        if value.thread.is_some() || !err.signed_out() {
                            let code = if err.signed_out() {
                                "device_unavailable"
                            } else {
                                err.code.as_str()
                            };
                            return CreatePlan::done(error_json(thread_tool_failure(
                                code,
                                err.message,
                                "Retry when the account service is reachable.",
                                None,
                            )));
                        }
                        local_alias = Some("sign_in");
                    }
                    Err(_) => {}
                }
            } else {
                if value.thread.is_some() {
                    return CreatePlan::done(error_json(thread_tool_failure(
                        "device_unavailable",
                        "Thread aliases need the account's alias registry, which this device cannot reach.",
                        "Create or address the thread by its id; retry the alias later.",
                        None,
                    )));
                }
                local_alias = Some("no_registry");
            }
        }
        if let Some(thread) = value.thread.as_deref() {
            let resolved = match cached_target {
                Some(cached) => cached,
                None => resolve_across_account(call, remote, thread, caller_id).await,
            };
            let hit = match resolved {
                Ok(hit) => hit,
                Err(failure) => return CreatePlan::done(error_json(failure)),
            };
            match hit.where_ {
                ResolvedWhere::Here { .. } => open_here(call, &hit.thread, caller_id).await,
                ResolvedWhere::Device { row } => {
                    if row_status(&row) == ThreadStatus::Live {
                        return already_live(Box::new(displayed_thread(&row, None)));
                    }
                    if call
                        .remote
                        .as_deref()
                        .and_then(|remote| remote.session_host(&row.device))
                        .is_none()
                    {
                        return relay_host_unsupported(
                            format!(
                                "Reopening a non-live thread on remote device {} needs a device this build can open sessions on (agentd); this device reaches it only through the relay, which cannot open one.",
                                row.device
                            ),
                            "Open the thread on that device.",
                            Some(&row.device),
                        );
                    }
                    let previous_name = (!row.title.is_empty()).then(|| row.title.clone());
                    let reopened_id = row.durable_id.clone().filter(|id| !id.is_empty());
                    return CreatePlan::Open {
                        request: OpenFields {
                            cwd: Some(row_folder(&row).to_owned())
                                .filter(|folder| folder != "unknown"),
                            session_path: row.session_file.clone(),
                            fork_from: None,
                            remote: Some(row.device.clone()),
                            remote_session: Some(
                                row.durable_id
                                    .clone()
                                    .unwrap_or_else(|| row.session_id.clone()),
                            ),
                        },
                        creates: false,
                        previous_name,
                        reopened_id,
                        local_alias: None,
                    };
                }
            }
        } else if let Some(fork_from) = value.fork_from.as_deref() {
            let hit = match resolve_across_account(call, remote, fork_from, caller_id).await {
                Ok(hit) => hit,
                Err(failure) => return CreatePlan::done(error_json(failure)),
            };
            match hit.where_ {
                ResolvedWhere::Device { row } => {
                    let source = row
                        .durable_id
                        .clone()
                        .unwrap_or_else(|| row.session_id.clone());
                    let forks = match call
                        .remote
                        .as_deref()
                        .and_then(|remote| remote.session_host(&row.device))
                    {
                        Some(host) => match host.forks().await {
                            Ok(forks) => forks,
                            Err(ControlError::Refused(failure)) => {
                                return CreatePlan::done(error_json(*failure));
                            }
                            Err(ControlError::Transport(message)) => {
                                return CreatePlan::done(error_json(thread_tool_failure(
                                    "device_unavailable",
                                    message,
                                    "Retry when that device answers.",
                                    None,
                                )));
                            }
                        },
                        None => relay_forks(remote, &row.device).await,
                    };
                    if !forks {
                        return CreatePlan::done(fork_unsupported(&source, Some(&row.device)));
                    }
                    if call
                        .remote
                        .as_deref()
                        .and_then(|remote| remote.session_host(&row.device))
                        .is_none()
                    {
                        return relay_host_unsupported(
                            format!(
                                "Forking a thread on remote device {} needs a device this build can open sessions on (agentd); this device reaches it only through the relay, which cannot fork there.",
                                row.device
                            ),
                            "Fork the thread on that device.",
                            Some(&row.device),
                        );
                    }
                    return CreatePlan::Open {
                        request: OpenFields {
                            cwd: value.cwd.clone(),
                            session_path: None,
                            fork_from: Some(source),
                            remote: Some(row.device.clone()),
                            remote_session: None,
                        },
                        creates: true,
                        previous_name: None,
                        reopened_id: None,
                        local_alias,
                    };
                }
                ResolvedWhere::Here { .. } => CreatePlan::Open {
                    request: OpenFields {
                        cwd: value.cwd.clone(),
                        session_path: None,
                        fork_from: Some(hit.thread),
                        ..OpenFields::default()
                    },
                    creates: true,
                    previous_name: None,
                    reopened_id: None,
                    local_alias,
                },
            }
        } else if let Some(device) = value.device.as_deref() {
            // Resolve typed device name/prefix/id through the account roster unless it is a direct peer id on the locator.
            let target_id = if call
                .remote
                .as_deref()
                .and_then(|loc| loc.session_host(device))
                .is_some()
            {
                Some(device.to_owned())
            } else {
                if let Err(refusal) = remote_ready(remote).await {
                    return CreatePlan::done(error_json(crate::thread::address::as_failure(
                        &refusal,
                    )));
                }
                match target_device(remote, device).await {
                    Ok(id) => id,
                    Err(failure) => return CreatePlan::done(error_json(failure)),
                }
            };
            match target_id {
                None => CreatePlan::Open {
                    request: OpenFields {
                        cwd: value.cwd.clone().or_else(|| caller_cwd.map(str::to_owned)),
                        session_path: None,
                        fork_from: None,
                        ..OpenFields::default()
                    },
                    creates: true,
                    previous_name: None,
                    reopened_id: None,
                    local_alias,
                },
                Some(resolved_device) => {
                    if call
                        .remote
                        .as_deref()
                        .and_then(|loc| loc.session_host(&resolved_device))
                        .is_none()
                    {
                        return relay_host_unsupported(
                            format!(
                                "Creating a new thread on remote device {resolved_device} needs a device this build can open sessions on (agentd); this device reaches it only through the relay, which cannot open one there."
                            ),
                            "Create the thread on that device directly.",
                            Some(&resolved_device),
                        );
                    }
                    CreatePlan::Open {
                        request: OpenFields {
                            cwd: value.cwd.clone(),
                            session_path: None,
                            fork_from: None,
                            remote: Some(resolved_device),
                            remote_session: None,
                        },
                        creates: true,
                        previous_name: None,
                        reopened_id: None,
                        local_alias,
                    }
                }
            }
        } else {
            CreatePlan::Open {
                request: OpenFields {
                    cwd: value.cwd.clone().or_else(|| caller_cwd.map(str::to_owned)),
                    session_path: None,
                    fork_from: None,
                    ..OpenFields::default()
                },
                creates: true,
                previous_name: None,
                reopened_id: None,
                local_alias,
            }
        }
    } else {
        if value.device.is_some() || (value.alias.is_some() && value.thread.is_some()) {
            return CreatePlan::done(error_json(thread_tool_failure(
                "device_unavailable",
                "Aliases and other devices need this device signed in to the account's device service.",
                "Sign in, or create the thread on this device without an alias.",
                None,
            )));
        }
        if let Some(thread) = value.thread.as_deref() {
            open_here(call, thread, caller_id).await
        } else {
            let cwd = if value.fork_from.is_some() {
                value.cwd.clone()
            } else {
                value.cwd.clone().or_else(|| caller_cwd.map(str::to_owned))
            };
            CreatePlan::Open {
                request: OpenFields {
                    cwd,
                    session_path: None,
                    fork_from: value.fork_from.clone(),
                    ..OpenFields::default()
                },
                creates: true,
                previous_name: None,
                reopened_id: None,
                local_alias: value.alias.as_ref().map(|_| "no_remote"),
            }
        }
    };
    let plan = place_folder(plan, value.worktree.as_ref(), caller_cwd);
    let creates_here = matches!(
        &plan,
        CreatePlan::Open {
            creates: true,
            request,
            ..
        } if request.remote.is_none()
    );
    if creates_here && value.worktree.is_some() {
        return CreatePlan::done(error_json(thread_tool_failure(
            "unsupported",
            "worktree cannot be created yet: this build does not make git worktrees for a new thread, so no thread was created.",
            "Create the thread in an existing folder (pass cwd) and make the worktree yourself, or drop worktree.",
            Some(json!({ "reason": "worktree_unsupported" })),
        )));
    }
    plan
}
