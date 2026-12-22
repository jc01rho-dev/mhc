use super::*;
use serde_json::json;

// senpi#7944 `persona.grants`: present, only the listed grants hold; a malformed list is refused, and
// sameness is order-insensitive like every other persona name list.
#[test]
fn persona_grants_are_validated_and_part_of_sameness() {
    assert_eq!(
        session_persona_error(Some(&json!({"grants":["context.files","skills"]}))),
        None
    );
    assert_eq!(session_persona_error(Some(&json!({"grants":[]}))), None);
    assert!(session_persona_error(Some(&json!({"grants":"skills"}))).is_some());
    assert!(session_persona_error(Some(&json!({"grants":[" skills"]}))).is_some());
    assert!(session_persona_error(Some(&json!({"grants":[""] }))).is_some());
    let too_many: Vec<String> = (0..257).map(|i| format!("g{i}")).collect();
    assert!(session_persona_error(Some(&json!({"grants": too_many}))).is_some());

    let held =
        parse_session_persona(Some(&json!({"grants":["skills","files.write:/srv"]}))).unwrap();
    let reordered =
        parse_session_persona(Some(&json!({"grants":["files.write:/srv","skills"]}))).unwrap();
    assert!(!attach_persona_mismatch(Some(&reordered), Some(&held)));
    let other = parse_session_persona(Some(&json!({"grants":["skills"]}))).unwrap();
    assert!(attach_persona_mismatch(Some(&other), Some(&held)));
    // Only `grants` differs below, so each answer is the grants comparison itself (a differing `tools` list would
    // refuse the attach on its own).
    let open = parse_session_persona(Some(&json!({}))).unwrap();
    let nothing_granted = parse_session_persona(Some(&json!({"grants":[]}))).unwrap();
    assert!(attach_persona_mismatch(Some(&held), Some(&open)));
    assert!(attach_persona_mismatch(Some(&open), Some(&held)));
    assert!(attach_persona_mismatch(Some(&nothing_granted), Some(&open)));
    assert!(attach_persona_mismatch(Some(&open), Some(&nothing_granted)));
    assert!(!attach_persona_mismatch(
        Some(&nothing_granted),
        Some(&nothing_granted)
    ));
    assert!(!attach_persona_mismatch(Some(&open), Some(&open)));
}

fn names(list: &[&str]) -> Option<Vec<String>> {
    Some(list.iter().map(|name| (*name).to_owned()).collect())
}

// senpi#7570 `sessionPersonaError`: a malformed persona is refused, a well-formed one passes.
#[test]
fn a_malformed_persona_is_refused_and_a_well_formed_one_passes() {
    assert_eq!(session_persona_error(None), None);
    assert_eq!(
        session_persona_error(Some(
            &json!({"appendSystemPrompt":"be brief","tools":["read"],"excludeTools":[]})
        )),
        None
    );
    assert_eq!(session_persona_error(Some(&json!({}))), None);
    for malformed in [
        json!("read"),
        json!(["read"]),
        json!({"tools":"read"}),
        json!({"tools":[" write"]}),
        json!({"excludeTools":[""]}),
        json!({"appendSystemPrompt":""}),
        json!({"appendSystemPrompt":7}),
        json!({"other":true}),
    ] {
        assert!(
            session_persona_error(Some(&malformed)).is_some(),
            "{malformed} is refused"
        );
    }
    let long = "x".repeat(MAX_SESSION_PERSONA_PROMPT_BYTES + 1);
    assert!(session_persona_error(Some(&json!({ "appendSystemPrompt": long }))).is_some());
    let many: Vec<String> = (0..=MAX_SESSION_PERSONA_TOOLS)
        .map(|n| format!("t{n}"))
        .collect();
    assert!(session_persona_error(Some(&json!({ "tools": many }))).is_some());
}

// senpi#7570: an attach naming another persona is refused; the same one (in any order) or none attaches.
#[test]
fn an_attach_naming_another_persona_is_refused() {
    let held = SessionPersona {
        exclude_tools: Some(vec![]),
        ..Default::default()
    };
    let unrestricted = SessionPersona::default();
    assert!(attach_persona_mismatch(Some(&unrestricted), Some(&held)));
    assert!(!attach_persona_mismatch(Some(&held), Some(&held)));
    assert!(!attach_persona_mismatch(None, Some(&held)));
    assert!(attach_persona_mismatch(Some(&held), None));
    let ordered = SessionPersona {
        tools: names(&["read", "grep"]),
        ..Default::default()
    };
    let reordered = SessionPersona {
        tools: names(&["grep", "read", "read"]),
        ..Default::default()
    };
    assert!(!attach_persona_mismatch(Some(&reordered), Some(&ordered)));
    assert_eq!(persona_mismatch_detail()["reason"], "persona_mismatch");
}

// senpi#7570 `withSessionPersona`: an allowlist intersects the host's, a denylist unions, an empty allowlist means none.
#[test]
fn a_persona_narrows_the_host_tool_flags_and_never_widens_them() {
    let host = PersonaToolFlags::default();
    let allowed = SessionPersona {
        tools: names(&["read", "grep"]),
        ..Default::default()
    };
    assert_eq!(
        with_session_persona(host.clone(), Some(&allowed)).tools,
        names(&["read", "grep"])
    );
    let restricted = PersonaToolFlags {
        tools: names(&["read"]),
        ..Default::default()
    };
    let asking = SessionPersona {
        tools: names(&["read", "write"]),
        ..Default::default()
    };
    assert_eq!(
        with_session_persona(restricted, Some(&asking)).tools,
        names(&["read"])
    );
    let none = SessionPersona {
        tools: Some(vec![]),
        ..Default::default()
    };
    let narrowed = with_session_persona(host.clone(), Some(&none));
    assert!(narrowed.no_tools);
    assert_eq!(narrowed.tools, None);
    let denying = SessionPersona {
        exclude_tools: names(&["write"]),
        ..Default::default()
    };
    let host_denying = PersonaToolFlags {
        exclude_tools: names(&["bash"]),
        ..Default::default()
    };
    assert_eq!(
        with_session_persona(host_denying, Some(&denying)).exclude_tools,
        names(&["bash", "write"])
    );
    assert_eq!(with_session_persona(host.clone(), None), host);
}

// senpi#7580: only the session's own empty allowlist disables its tools.
#[test]
fn only_an_empty_persona_allowlist_disables_the_sessions_tools() {
    assert!(session_tools_disabled(Some(&SessionPersona {
        tools: Some(vec![]),
        ..Default::default()
    })));
    assert!(!session_tools_disabled(Some(&SessionPersona {
        tools: names(&["read"]),
        ..Default::default()
    })));
    assert!(!session_tools_disabled(Some(&SessionPersona::default())));
    assert!(!session_tools_disabled(None));
}

// senpi#7570 review L2: an allowlist on a host whose built-in defaults are restricted without its own list is refused.
#[test]
fn a_persona_allowlist_on_a_host_with_restricted_defaults_is_unsupported() {
    let allow = SessionPersona {
        tools: names(&["read", "write"]),
        ..Default::default()
    };
    let deny_only = SessionPersona {
        exclude_tools: names(&["write"]),
        ..Default::default()
    };
    assert!(persona_tools_unsupported(Some(&allow), None, true));
    assert!(!persona_tools_unsupported(Some(&deny_only), None, true));
    assert!(!persona_tools_unsupported(Some(&allow), None, false));
    let host_tools = vec!["read".to_owned()];
    assert!(!persona_tools_unsupported(
        Some(&allow),
        Some(&host_tools),
        true
    ));
}

// senpi#7979: the first `session-persona` record decides; a malformed one is `persona_record_invalid`.
#[test]
fn the_first_persona_record_of_the_history_decides() {
    let record = |persona: serde_json::Value, cwd: &str| json!({"type":"custom","customType":SESSION_PERSONA_ENTRY_TYPE,"data":{"persona":persona,"cwd":cwd}});
    assert!(recorded_session_persona(&[json!({"type":"message"})]).is_none());
    let entries = [
        json!({"type":"message"}),
        record(json!({"excludeTools":["write"]}), "/w"),
        record(json!({"tools":[]}), "/other"),
    ];
    let (persona, cwd) = recorded_session_persona(&entries).unwrap().unwrap();
    assert_eq!(persona.exclude_tools, names(&["write"]));
    assert_eq!(cwd, "/w");
    let invalid = [record(json!({"tools":"read"}), "/w")];
    assert!(
        recorded_session_persona(&invalid)
            .unwrap()
            .unwrap_err()
            .starts_with("persona_record_invalid")
    );
    let no_folder = [record(json!({}), "")];
    assert!(recorded_session_persona(&no_folder).unwrap().is_err());
    let mut folded = (FIRST_PERSONA_RECORD.initial)();
    for entry in [
        json!({"type":"message"}),
        record(json!({"tools":"read"}), "/w"),
        record(json!({"excludeTools":["write"]}), "/w"),
    ] {
        (FIRST_PERSONA_RECORD.add)(&mut folded, &entry);
    }
    assert_eq!(folded, RecordedPersona::Invalid);
}

// Review LOW 3: a persona record whose entry write fails is refused `persona_record_unwritten`, never run in memory.
#[test]
fn a_persona_record_that_cannot_be_written_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    // The header write creates a missing parent folder, so a merely missing folder is no write failure. A session
    // path taken by a non-empty directory cannot be replaced by a file on any platform.
    let path = dir.path().join("s.jsonl");
    let mut manager = maho_core::session_manager::SessionManager::open(
        &path.to_string_lossy(),
        None,
        Some(dir.path().to_string_lossy().as_ref()),
        None,
    )
    .unwrap_or_else(|error| panic!("the open of a not-yet-written session failed: {error}"));
    // The open of a directory path is refused, so the directory takes the path only after the session was opened.
    std::fs::create_dir(&path).unwrap();
    std::fs::write(path.join("occupant"), b"x").unwrap();
    let persisted = manager.is_persisted();
    let outcome = durable_session_persona(
        &mut manager,
        Some(&SessionPersona {
            exclude_tools: names(&["write"]),
            ..Default::default()
        }),
        dir.path().to_string_lossy().as_ref(),
    );
    let error = match outcome {
        Err(error) => error,
        Ok(recorded) => panic!(
            "the record was accepted: {recorded:?} (persisted={persisted}, file_exists={}, parent_exists={})",
            path.exists(),
            path.parent().is_some_and(std::path::Path::exists)
        ),
    };
    assert!(error.starts_with("persona_record_unwritten"), "{error}");
}
