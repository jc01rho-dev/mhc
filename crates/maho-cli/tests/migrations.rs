use maho_cli::migrations::{migrate_brand_dir_state, run_migrations};
use std::collections::HashMap;
use std::fs;
fn fixture() -> (
    tempfile::TempDir,
    std::path::PathBuf,
    std::path::PathBuf,
    std::path::PathBuf,
) {
    let root = tempfile::tempdir().expect("tempdir");
    let home = root.path().join("home");
    let cwd = root.path().join("project");
    let agent = home.join(".omo/agent");
    fs::create_dir_all(&agent).expect("mkdir");
    fs::create_dir_all(&cwd).expect("mkdir");
    (root, home, cwd, agent)
}
#[test]
fn first_run_moves_sessions_and_records_completed_scans() {
    let (_root, home, cwd, agent) = fixture();
    fs::write(
        agent.join("planted.jsonl"),
        "{\"type\":\"session\",\"cwd\":\"/tmp/marker-planted-cwd\"}\n",
    )
    .expect("write");
    fs::create_dir(cwd.join(".pi")).expect("mkdir");
    fs::write(cwd.join(".pi/settings.json"), "{}").expect("write");
    run_migrations(&cwd, &home, &agent).expect("migrate");
    assert!(
        agent
            .join("sessions/--tmp-marker-planted-cwd--/planted.jsonl")
            .exists()
    );
    assert!(cwd.join(".omo/settings.json").exists());
    assert!(cwd.join(".pi/settings.json").exists());
    assert_eq!(
        maho_cli::migrations_state::read_completed_scan_migrations(&agent).len(),
        3
    );
}
#[test]
fn second_run_skips_scans_when_marker_is_present() {
    let (_root, home, cwd, agent) = fixture();
    maho_cli::migrations_state::write_completed_scan_migrations(
        &maho_cli::migrations_state::SCAN_MIGRATIONS,
        &agent,
    )
    .expect("marker");
    fs::write(
        agent.join("planted.jsonl"),
        "{\"type\":\"session\",\"cwd\":\"/tmp/example\"}\n",
    )
    .expect("write");
    run_migrations(&cwd, &home, &agent).expect("migrate");
    assert!(agent.join("planted.jsonl").exists());
}
#[test]
fn malformed_marker_runs_scans_when_schema_is_unknown() {
    let (_root, home, cwd, agent) = fixture();
    fs::write(
        agent.join("migrations-state.json"),
        "{\"schemaVersion\":999,\"completed\":[]}",
    )
    .expect("marker");
    fs::write(
        agent.join("planted.jsonl"),
        "{\"type\":\"session\",\"cwd\":\"/tmp/example\"}\n",
    )
    .expect("write");
    run_migrations(&cwd, &home, &agent).expect("migrate");
    assert!(!agent.join("planted.jsonl").exists());
    assert!(
        agent
            .join("sessions/--tmp-example--/planted.jsonl")
            .exists()
    );
}
#[test]
fn a_session_with_a_very_long_cwd_moves_to_the_folder_sessions_are_read_from() {
    let (_root, home, cwd, agent) = fixture();
    let long = format!("/work/{}", "x".repeat(300));
    fs::write(
        agent.join("planted.jsonl"),
        format!("{{\"type\":\"session\",\"cwd\":\"{long}\"}}\n"),
    )
    .expect("write");
    run_migrations(&cwd, &home, &agent).expect("migrate");
    let folder =
        maho_core::session_manager::get_default_session_dir_path(&long, &agent.to_string_lossy());
    assert!(!agent.join("planted.jsonl").exists());
    assert!(std::path::Path::new(&folder).join("planted.jsonl").exists());
}
#[test]
fn preserves_existing_files_when_merging_nested_legacy_config() {
    let (_root, home, cwd, agent) = fixture();
    fs::write(agent.join("settings.json"), "{}").expect("write");
    let old = home.join(".omo/.pi/agent");
    fs::create_dir_all(&old).expect("mkdir");
    fs::write(old.join("settings.json"), "legacy").expect("write");
    fs::write(old.join("models.json"), "{}").expect("write");
    run_migrations(&cwd, &home, &agent).expect("migrate");
    assert_eq!(fs::read(agent.join("settings.json")).expect("read"), b"{}");
    assert!(agent.join("models.json").exists());
    assert!(old.join("settings.json").exists());
}
#[test]
fn copies_brand_state_without_overwriting_or_copying_cache() {
    let root = tempfile::tempdir().expect("tempdir");
    let old = root.path().join("old");
    let new = root.path().join("new");
    fs::create_dir_all(old.join("cache")).expect("mkdir");
    fs::write(old.join("models.json"), "{}").expect("write");
    let result = maho_cli::brand_dir_migration::migrate_engine_state_to_brand_dir(&old, &new)
        .expect("migrate");
    assert!(result.migrated);
    assert!(old.join("models.json").exists());
    assert!(new.join("models.json").exists());
    assert!(!new.join("cache").exists());
}

#[cfg(unix)]
#[test]
fn brand_copy_preserves_symbolic_links_instead_of_dereferencing() {
    let root = tempfile::tempdir_in(".").expect("isolated relative tree");
    let old = root.path().join("old");
    let new = root.path().join("new");
    fs::create_dir(&old).expect("legacy directory");
    fs::write(root.path().join("external"), "external fixture").expect("external fixture");
    std::os::unix::fs::symlink("../external", old.join("linked")).expect("relative link");
    maho_cli::brand_dir_migration::migrate_engine_state_to_brand_dir(&old, &new)
        .expect("migration");
    assert!(
        fs::symlink_metadata(new.join("linked"))
            .expect("destination metadata")
            .file_type()
            .is_symlink()
    );
    assert!(
        fs::read_link(new.join("linked"))
            .expect("link target")
            .is_absolute()
    );
    assert_eq!(
        fs::canonicalize(new.join("linked")).expect("target"),
        fs::canonicalize(root.path().join("external")).expect("source path")
    );
    assert_eq!(
        fs::read_to_string(root.path().join("external")).expect("source"),
        "external fixture"
    );
}

#[test]
fn brand_copy_skips_desktop_reserved_directories_case_insensitively() {
    let root = tempfile::tempdir().expect("tempdir");
    let old = root.path().join("old");
    let new = root.path().join("new");
    fs::create_dir_all(old.join("Desktop.init-test")).expect("desktop init dir");
    fs::create_dir_all(old.join("desktop")).expect("desktop dir");
    fs::write(old.join("Desktop.init-test/state"), "desktop").expect("desktop content");
    fs::write(old.join("desktop/state"), "desktop").expect("desktop content");
    maho_cli::brand_dir_migration::migrate_engine_state_to_brand_dir(&old, &new).expect("migrate");
    // senpi `isDesktopReserved` folds case only on darwin/win32 (case-insensitive filesystems).
    assert_eq!(
        new.join("Desktop.init-test").exists(),
        !cfg!(any(target_os = "macos", target_os = "windows"))
    );
    assert!(!new.join("desktop").exists());
}

#[test]
fn legacy_merge_copies_without_removing_and_skips_regenerable_entries() {
    let root = tempfile::tempdir().expect("tempdir");
    let old = root.path().join("old");
    let new = root.path().join("new");
    fs::create_dir_all(old.join("cache")).expect("cache");
    fs::create_dir_all(old.join("nested")).expect("nested");
    fs::write(old.join("cache/item"), "cache").expect("cache item");
    fs::write(old.join("nested/settings.json"), "legacy").expect("nested settings");
    maho_cli::legacy_senpi_dir_migration::migrate_path_preserving_existing(&old, &new, "test")
        .expect("migrate");
    assert!(old.join("nested/settings.json").exists());
    assert_eq!(
        fs::read(new.join("nested/settings.json")).expect("copied setting"),
        b"legacy"
    );
    assert!(!new.join("cache").exists());
}
// senpi keybindings-migration.test.ts: runMigrations rewrites old key names in keybindings.json.
#[test]
fn upstream_keybindings_old_names_are_rewritten_to_namespaced_ids() {
    let (_root, home, cwd, agent) = fixture();
    fs::write(
        agent.join("keybindings.json"),
        "{\n  \"cursorUp\": [\"up\", \"ctrl+p\"],\n  \"expandTools\": \"ctrl+x\"\n}\n",
    )
    .expect("write");
    run_migrations(&cwd, &home, &agent).expect("migrate");
    let migrated: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(agent.join("keybindings.json")).unwrap()).unwrap();
    assert_eq!(
        migrated,
        serde_json::json!({"tui.editor.cursorUp": ["up", "ctrl+p"], "app.tools.expand": "ctrl+x"})
    );
}
#[test]
fn upstream_keybindings_keep_the_namespaced_value_when_both_names_exist() {
    let (_root, home, cwd, agent) = fixture();
    fs::write(
        agent.join("keybindings.json"),
        "{\"expandTools\": \"ctrl+x\", \"app.tools.expand\": \"ctrl+y\"}",
    )
    .expect("write");
    run_migrations(&cwd, &home, &agent).expect("migrate");
    let migrated: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(agent.join("keybindings.json")).unwrap()).unwrap();
    assert_eq!(migrated, serde_json::json!({"app.tools.expand": "ctrl+y"}));
}
// senpi config-value-migration.test.ts: migrations never rewrite credential values and never fail
// on an unreadable models.json.
#[test]
fn upstream_uppercase_auth_values_stay_unchanged() {
    let (_root, home, cwd, agent) = fixture();
    let auth = serde_json::json!({
        "anthropic": {"type": "api_key", "key": "ANTHROPIC_API_KEY"},
        "openai": {"type": "api_key", "key": "$OPENAI_API_KEY"},
        "opencode": {"type": "api_key", "key": "public"},
        "github": {"type": "oauth", "access": "ACCESS_TOKEN", "refresh": "REFRESH_TOKEN", "expires": 1},
    });
    fs::write(
        agent.join("auth.json"),
        format!("{}\n", serde_json::to_string_pretty(&auth).unwrap()),
    )
    .expect("write");
    run_migrations(&cwd, &home, &agent).expect("migrate");
    let migrated: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(agent.join("auth.json")).unwrap()).unwrap();
    assert_eq!(migrated, auth);
}
#[test]
fn upstream_malformed_or_blank_models_json_survives_migrations_byte_identical() {
    for content in ["{\n  \"providers\": {\n", ""] {
        let (_root, home, cwd, agent) = fixture();
        fs::write(agent.join("models.json"), content).expect("write");
        run_migrations(&cwd, &home, &agent).expect("migrations do not fail");
        assert_eq!(
            fs::read_to_string(agent.join("models.json")).unwrap(),
            content
        );
    }
}

#[test]
fn malformed_auth_sources_are_preserved_without_partial_migration() {
    for (oauth, settings) in [
        (
            r#"{"provider":"#,
            r#"{"apiKeys":{"other":"synthetic-key"}}"#,
        ),
        (
            r#"{"provider":{"access":"synthetic-token"}}"#,
            r#"{"apiKeys":"#,
        ),
        (
            r#"{"provider":7}"#,
            r#"{"apiKeys":{"other":"synthetic-key"}}"#,
        ),
    ] {
        let (_root, _home, _cwd, agent) = fixture();
        fs::write(agent.join("oauth.json"), oauth).expect("oauth fixture");
        fs::write(agent.join("settings.json"), settings).expect("settings fixture");

        assert!(maho_cli::migrations::migrate_auth_to_auth_json(&agent).is_err());
        assert_eq!(fs::read_to_string(agent.join("oauth.json")).unwrap(), oauth);
        assert_eq!(
            fs::read_to_string(agent.join("settings.json")).unwrap(),
            settings
        );
        assert!(!agent.join("auth.json").exists());
        assert!(!agent.join("oauth.json.migrated").exists());
        assert!(!agent.join(".auth-migration-in-progress").exists());
    }
}

#[test]
fn auth_migration_reads_commented_settings() {
    let (_root, _home, _cwd, agent) = fixture();
    fs::write(
        agent.join("settings.json"),
        "{\n  // user note\n  \"theme\": \"dark\",\n  \"apiKeys\": {\"other\": \"synthetic-key\"},\n}\n",
    )
    .expect("settings fixture");

    maho_cli::migrations::migrate_auth_to_auth_json(&agent).expect("migration");
    let auth: serde_json::Value =
        serde_json::from_slice(&fs::read(agent.join("auth.json")).unwrap()).unwrap();
    assert_eq!(auth["other"]["key"], "synthetic-key");
    let settings: serde_json::Value =
        serde_json::from_slice(&fs::read(agent.join("settings.json")).unwrap()).unwrap();
    assert_eq!(settings, serde_json::json!({"theme": "dark"}));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(agent.join("auth.json"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}

/// Another process that saves its settings must not lose them, and a busy file must not stop the start.
#[test]
fn keys_leave_the_settings_only_under_their_lock() {
    const KEYS: &str = r#"{"apiKeys":{"groq":"gsk","openai":"old"},"theme":"dark"}"#;
    let (_root, _home, _cwd, agent) = fixture();
    let settings = agent.join("settings.json");
    fs::write(&settings, KEYS).expect("settings fixture");
    let held = maho_core::lockfile_policy::acquire_lock_sync(&settings.to_string_lossy(), 0)
        .expect("settings lock");

    let migrated = maho_cli::migrations::migrate_auth_to_auth_json(&agent).expect("start goes on");
    assert_eq!(migrated, ["groq", "openai"]);
    assert_eq!(fs::read_to_string(&settings).unwrap(), KEYS);
    let stored: serde_json::Value =
        serde_json::from_slice(&fs::read(agent.join("auth.json")).unwrap()).unwrap();
    assert_eq!(stored["groq"]["key"], "gsk");
    assert_eq!(stored["openai"]["key"], "old");

    // Before the next start the user signs out of groq and changes the openai key in the settings.
    drop(held);
    let auth = r#"{"openai":{"type":"api_key","key":"old"}}"#;
    fs::write(agent.join("auth.json"), auth).expect("signed out");
    fs::write(&settings, KEYS.replace("old", "new")).expect("changed key");
    let migrated = maho_cli::migrations::migrate_auth_to_auth_json(&agent).expect("next start");
    assert!(migrated.is_empty());
    assert_eq!(fs::read_to_string(agent.join("auth.json")).unwrap(), auth);
    let cleaned: serde_json::Value = serde_json::from_slice(&fs::read(&settings).unwrap()).unwrap();
    assert_eq!(cleaned, serde_json::json!({"theme": "dark"}));
    // The changed key does not sign the user back in: it is kept aside, not used.
    let backup: serde_json::Value =
        serde_json::from_slice(&fs::read(agent.join("legacy-credentials.json")).unwrap()).unwrap();
    assert_eq!(
        backup,
        serde_json::json!([
            {"provider": "openai", "credential": {"type": "api_key", "key": "new"}}
        ])
    );
    assert!(!agent.join(".auth-migration-settings-cleanup").exists());
}

/// Any command creates an empty auth.json, also the start that could not read the settings.
#[test]
fn a_repaired_source_is_moved_into_an_existing_auth_json() {
    let (_root, home, cwd, agent) = fixture();
    const KEYS: &str = r#"{"apiKeys":{"groq":"gsk","openai":"sk"},"theme":"dark"}"#;
    fs::write(agent.join("auth.json"), "{}").expect("auth.json");
    for _ in 0..2 {
        fs::write(agent.join("settings.json"), &KEYS[..20]).expect("truncated settings");
        let result =
            maho_cli::migrations::run_migrations(&cwd, &home, &agent).expect("startup goes on");
        assert!(result.migrated_auth_providers.is_empty());
    }
    fs::write(agent.join("settings.json"), KEYS).expect("repaired settings");

    let migrated = maho_cli::migrations::migrate_auth_to_auth_json(&agent).expect("migrated");
    assert_eq!(migrated, ["groq", "openai"]);
    let auth: serde_json::Value =
        serde_json::from_slice(&fs::read(agent.join("auth.json")).unwrap()).unwrap();
    assert_eq!(
        auth,
        serde_json::json!({
            "groq": {"type": "api_key", "key": "gsk"},
            "openai": {"type": "api_key", "key": "sk"},
        })
    );
    let settings: serde_json::Value =
        serde_json::from_slice(&fs::read(agent.join("settings.json")).unwrap()).unwrap();
    assert_eq!(settings, serde_json::json!({"theme": "dark"}));
    let migrated = maho_cli::migrations::migrate_auth_to_auth_json(&agent).expect("nothing left");
    assert!(migrated.is_empty());
}

/// A legacy credential that lost must not come back when the user signs out of the one that won.
#[test]
fn a_displaced_credential_is_kept_aside_and_stays_unused_after_a_sign_out() {
    let (_root, _home, _cwd, agent) = fixture();
    fs::write(
        agent.join("auth.json"),
        r#"{"openai":{"type":"api_key","key":"new"},"groq":{"type":"api_key","key":"same"}}"#,
    )
    .expect("auth.json");
    fs::write(
        agent.join("oauth.json"),
        r#"{"anthropic":{"access":"a","refresh":"r","expires":1}}"#,
    )
    .expect("oauth.json");
    fs::write(
        agent.join("settings.json"),
        r#"{"apiKeys":{"openai":"old","groq":"same","anthropic":"key"},"theme":"dark"}"#,
    )
    .expect("settings.json");

    let migrated = maho_cli::migrations::migrate_auth_to_auth_json(&agent).expect("migrated");
    assert_eq!(migrated, ["anthropic"]);
    let backup = agent.join("legacy-credentials.json");
    let auth: serde_json::Value =
        serde_json::from_slice(&fs::read(agent.join("auth.json")).unwrap()).unwrap();
    assert_eq!(auth["openai"]["key"], "new");
    assert_eq!(auth["anthropic"]["access"], "a");
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&fs::read(&backup).unwrap()).unwrap(),
        serde_json::json!([
            {"provider": "openai", "credential": {"type": "api_key", "key": "old"}},
            {"provider": "anthropic", "credential": {"type": "api_key", "key": "key"}},
        ])
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&backup).expect("backup").permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    let settings: serde_json::Value =
        serde_json::from_slice(&fs::read(agent.join("settings.json")).unwrap()).unwrap();
    assert_eq!(settings, serde_json::json!({"theme": "dark"}));

    // What /logout leaves.
    fs::write(agent.join("auth.json"), "{}").expect("signed out");
    let migrated = maho_cli::migrations::migrate_auth_to_auth_json(&agent).expect("nothing left");
    assert!(migrated.is_empty());
    assert_eq!(fs::read_to_string(agent.join("auth.json")).unwrap(), "{}");
}

/// The start ended after the credential was noted down, before or after it left the settings.
#[test]
fn an_interrupted_move_into_an_existing_auth_json_is_finished_once() {
    for in_settings in [true, false] {
        let (_root, _home, _cwd, agent) = fixture();
        fs::write(agent.join("auth.json"), "{}").expect("auth.json");
        fs::write(
            agent.join(".legacy-credentials-moving.json"),
            r#"[{"provider":"groq","credential":{"type":"api_key","key":"gsk"}}]"#,
        )
        .expect("note");
        let settings = if in_settings {
            r#"{"apiKeys":{"groq":"gsk"}}"#
        } else {
            "{}"
        };
        fs::write(agent.join("settings.json"), settings).expect("settings.json");

        let migrated = maho_cli::migrations::migrate_auth_to_auth_json(&agent).expect("finished");
        assert_eq!(migrated, ["groq"]);
        let auth: serde_json::Value =
            serde_json::from_slice(&fs::read(agent.join("auth.json")).unwrap()).unwrap();
        assert_eq!(auth["groq"]["key"], "gsk");
        let settings: serde_json::Value =
            serde_json::from_slice(&fs::read(agent.join("settings.json")).unwrap()).unwrap();
        assert_eq!(settings, serde_json::json!({}));
        assert!(!agent.join(".legacy-credentials-moving.json").exists());
        fs::write(agent.join("auth.json"), "{}").expect("signed out");
        let migrated =
            maho_cli::migrations::migrate_auth_to_auth_json(&agent).expect("nothing left");
        assert!(migrated.is_empty());
    }
}

#[test]
fn auth_migration_without_credentials_clears_a_stale_marker() {
    let (_root, _home, _cwd, agent) = fixture();
    fs::write(agent.join(".auth-migration-in-progress"), "").expect("stale marker");

    maho_cli::migrations::migrate_auth_to_auth_json(&agent).expect("migration");
    assert!(!agent.join(".auth-migration-in-progress").exists());
    assert!(!agent.join("auth.json").exists());
}

#[cfg(unix)]
#[test]
fn auth_migration_archives_beside_a_dangling_archive_link() {
    let (_root, _home, _cwd, agent) = fixture();
    let oauth = r#"{"provider":{"access":"synthetic-token"}}"#;
    fs::write(agent.join("oauth.json"), oauth).expect("oauth fixture");
    std::os::unix::fs::symlink(agent.join("missing"), agent.join("oauth.json.migrated"))
        .expect("dangling archive link");

    maho_cli::migrations::migrate_auth_to_auth_json(&agent).expect("migration");
    assert!(
        fs::symlink_metadata(agent.join("oauth.json.migrated"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(
        fs::read_to_string(agent.join("oauth.json.migrated.1")).unwrap(),
        oauth
    );
}

#[test]
fn brand_migration_skips_a_destination_configured_with_settings_jsonc() {
    let root = tempfile::tempdir().expect("tempdir");
    let legacy = root.path().join("legacy");
    let target = root.path().join("target");
    fs::create_dir_all(&legacy).expect("legacy");
    fs::create_dir_all(&target).expect("target");
    fs::write(legacy.join("models.json"), "legacy").expect("legacy models");
    fs::write(target.join("settings.jsonc"), "{}").expect("jsonc settings");

    let result = maho_cli::brand_dir_migration::migrate_engine_state_to_brand_dir(&legacy, &target)
        .expect("migration");
    assert!(!result.migrated);
    assert!(!target.join("models.json").exists());
    assert!(!target.join(".migrated-from-senpi").exists());
}

#[cfg(unix)]
#[test]
fn brand_migration_preserves_existing_destination_entries() {
    let root = tempfile::tempdir().expect("tempdir");
    let legacy = root.path().join("legacy");
    let target = root.path().join("target");
    fs::create_dir_all(&legacy).expect("legacy");
    fs::create_dir_all(&target).expect("target");
    fs::write(legacy.join("models.json"), "legacy").expect("legacy models");
    fs::write(legacy.join("linked"), "legacy").expect("legacy linked");
    fs::write(legacy.join("auth.json"), "{}").expect("legacy auth");
    fs::write(target.join("models.json"), "kept").expect("existing models");
    std::os::unix::fs::symlink(root.path().join("missing"), target.join("linked"))
        .expect("dangling destination link");

    let result = maho_cli::brand_dir_migration::migrate_engine_state_to_brand_dir(&legacy, &target)
        .expect("migration");
    assert!(result.migrated);
    assert_eq!(result.copied, vec!["auth.json"]);
    assert_eq!(fs::read(target.join("models.json")).unwrap(), b"kept");
    assert!(
        fs::symlink_metadata(target.join("linked"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
}

#[test]
fn auth_migration_resumes_after_auth_json_was_published() {
    // Given: a run interrupted after publishing auth.json, before cleaning its sources.
    let (_root, _home, _cwd, agent) = fixture();
    let oauth = r#"{"provider":{"access":"synthetic-token"}}"#;
    fs::write(agent.join("oauth.json"), oauth).expect("oauth fixture");
    fs::write(
        agent.join("settings.json"),
        r#"{"apiKeys":{"other":"synthetic-key","invalid":7}}"#,
    )
    .expect("settings fixture");
    let published = r#"{"other":{"type":"api_key","key":"synthetic-key"},"provider":{"type":"oauth","access":"synthetic-token"}}"#;
    fs::write(agent.join("auth.json"), published).expect("published auth");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(agent.join("auth.json"), fs::Permissions::from_mode(0o600))
            .expect("auth mode");
    }
    fs::write(agent.join(".auth-migration-in-progress"), "").expect("pending marker");
    fs::write(agent.join("oauth.json.migrated"), "older archive").expect("older archive");

    // When
    maho_cli::migrations::migrate_auth_to_auth_json(&agent).expect("resumed migration");

    // Then: the sources are cleaned without touching auth.json or the older archive.
    assert_eq!(
        fs::read_to_string(agent.join("oauth.json.migrated")).unwrap(),
        "older archive"
    );
    assert_eq!(
        fs::read_to_string(agent.join("oauth.json.migrated.1")).unwrap(),
        oauth
    );
    let auth: serde_json::Value =
        serde_json::from_slice(&fs::read(agent.join("auth.json")).unwrap()).unwrap();
    assert_eq!(auth["provider"]["access"], "synthetic-token");
    assert_eq!(auth["other"]["key"], "synthetic-key");
    let settings: serde_json::Value =
        serde_json::from_slice(&fs::read(agent.join("settings.json")).unwrap()).unwrap();
    assert_eq!(settings["apiKeys"]["invalid"], 7);
    assert!(!agent.join("oauth.json").exists());
    assert!(!agent.join(".auth-migration-in-progress").exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(agent.join("auth.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
}

#[test]
fn auth_migration_rejects_changed_sources_on_retry() {
    let (_root, _home, _cwd, agent) = fixture();
    let oauth = r#"{"provider":{"access":"new-token"}}"#;
    let auth = r#"{"provider":{"type":"oauth","access":"old-token"}}"#;
    fs::write(agent.join("oauth.json"), oauth).expect("oauth fixture");
    fs::write(agent.join("auth.json"), auth).expect("existing auth");
    fs::write(agent.join(".auth-migration-in-progress"), "").expect("pending marker");

    assert!(maho_cli::migrations::migrate_auth_to_auth_json(&agent).is_err());
    assert_eq!(fs::read_to_string(agent.join("oauth.json")).unwrap(), oauth);
    assert_eq!(fs::read_to_string(agent.join("auth.json")).unwrap(), auth);
    assert!(agent.join(".auth-migration-in-progress").is_file());
}

#[cfg(unix)]
#[test]
fn brand_migration_retries_an_incomplete_subtree_without_losing_settings() {
    let root = tempfile::tempdir().expect("tempdir");
    let legacy = root.path().join("legacy");
    let target = root.path().join("target");
    fs::create_dir_all(legacy.join("nested")).expect("legacy tree");
    fs::write(legacy.join("settings.json"), "{}").expect("settings");
    fs::write(legacy.join("nested/complete"), "data").expect("nested file");
    let socket = legacy.join("nested/socket");
    let listener = std::os::unix::net::UnixListener::bind(&socket).expect("socket obstruction");

    assert!(
        maho_cli::brand_dir_migration::migrate_engine_state_to_brand_dir(&legacy, &target).is_err()
    );
    assert!(!target.join("nested").exists());
    assert!(target.join(".migrated-from-senpi.in-progress").is_file());

    drop(listener);
    fs::remove_file(socket).expect("remove obstruction");
    maho_cli::brand_dir_migration::migrate_engine_state_to_brand_dir(&legacy, &target)
        .expect("retry migration");
    assert_eq!(fs::read(target.join("settings.json")).unwrap(), b"{}");
    assert_eq!(fs::read(target.join("nested/complete")).unwrap(), b"data");
    assert!(target.join(".migrated-from-senpi").is_file());
    assert!(!target.join(".migrated-from-senpi.in-progress").exists());
    assert!(legacy.join("nested/complete").exists());
}

#[cfg(unix)]
#[test]
fn session_migration_skips_dangling_session_links() {
    let (_root, home, cwd, agent) = fixture();
    std::os::unix::fs::symlink(agent.join("missing.jsonl"), agent.join("dangling.jsonl"))
        .expect("dangling link");
    fs::write(
        agent.join("planted.jsonl"),
        "{\"type\":\"session\",\"cwd\":\"/tmp/linked\"}\n",
    )
    .expect("session fixture");

    run_migrations(&cwd, &home, &agent).expect("migration");
    assert!(
        agent
            .join("sessions/--tmp-linked--/planted.jsonl")
            .is_file()
    );
    assert!(
        fs::symlink_metadata(agent.join("dangling.jsonl"))
            .expect("link kept")
            .file_type()
            .is_symlink()
    );
}

#[test]
fn failed_session_migration_is_not_marked_complete_and_can_retry() {
    let (_root, home, cwd, agent) = fixture();
    let session = agent.join("planted.jsonl");
    fs::write(&session, "{\"type\":\"session\",\"cwd\":\"/tmp/retry\"}\n")
        .expect("session fixture");
    fs::write(agent.join("sessions"), "obstruction").expect("destination obstruction");

    assert!(run_migrations(&cwd, &home, &agent).is_err());
    assert!(session.exists());
    assert!(maho_cli::migrations_state::read_completed_scan_migrations(&agent).is_empty());

    fs::remove_file(agent.join("sessions")).expect("remove obstruction");
    run_migrations(&cwd, &home, &agent).expect("retry migration");
    assert!(agent.join("sessions/--tmp-retry--/planted.jsonl").is_file());
    assert!(!session.exists());
}

#[test]
fn brand_dir_copy_runs_for_the_flat_layout_and_skips_a_relocated_brand_home() {
    let root = tempfile::tempdir().expect("tempdir");
    let home = root.path().join("home");
    let legacy = home.join(".senpi/agent");
    fs::create_dir_all(&legacy).expect("legacy");
    fs::write(legacy.join("settings.json"), "{}").expect("settings");
    // A relocated brand home owns its own state: the user's legacy copy is not made.
    let relocated = HashMap::from([(
        maho_core::config::env_home_var(),
        root.path().join("app-home").to_string_lossy().into_owned(),
    )]);
    migrate_brand_dir_state(&home, true, &relocated).expect("skip");
    assert!(!home.join(maho_core::config::config_dir_name()).exists());
    // With no relocation the flat-layout copy-forward still runs.
    migrate_brand_dir_state(&home, true, &HashMap::new()).expect("migrate");
    assert_eq!(
        fs::read(
            home.join(maho_core::config::config_dir_name())
                .join("settings.json")
        )
        .expect("copied"),
        b"{}"
    );
}

#[cfg(unix)]
#[test]
fn moving_api_keys_keeps_a_symlinked_settings_file() {
    let (_root, home, cwd, agent) = fixture();
    let dotfile = home.join("settings-dotfile.json");
    fs::write(&dotfile, r#"{"theme":"dark","apiKeys":{"openai":"k"}}"#).expect("write");
    let link = agent.join("settings.json");
    std::os::unix::fs::symlink(&dotfile, &link).expect("symlink");
    run_migrations(&cwd, &home, &agent).expect("migrate");
    assert_eq!(fs::read_link(&link).expect("still a link"), dotfile);
    let settings: serde_json::Value =
        serde_json::from_slice(&fs::read(&dotfile).expect("read")).expect("json");
    assert_eq!(settings["theme"], "dark");
    assert!(settings.get("apiKeys").is_none());
}

#[test]
fn api_keys_move_out_of_a_utf16_settings_file_and_a_damaged_one_is_left_alone() {
    let (_root, home, cwd, agent) = fixture();
    let settings = agent.join("settings.json");
    let damaged = b"{\"apiKeys\":{\"openai\":\"k\xff\"}}";
    fs::write(&settings, damaged).expect("write");
    // A credential file that cannot be read no longer stops the start: the file stays, and the
    // credentials move once it is fixed.
    let result = run_migrations(&cwd, &home, &agent).expect("start with a damaged settings file");
    assert!(result.migrated_auth_providers.is_empty());
    assert_eq!(fs::read(&settings).expect("read"), damaged);
    assert!(!agent.join("auth.json").exists());

    let utf16: Vec<u8> = "\u{feff}{\"theme\":\"dark\",\"apiKeys\":{\"openai\":\"k\"}}"
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    fs::write(&settings, utf16).expect("write");
    run_migrations(&cwd, &home, &agent).expect("migrate");
    let auth: serde_json::Value =
        serde_json::from_slice(&fs::read(agent.join("auth.json")).expect("read")).expect("json");
    assert_eq!(auth["openai"]["key"], "k");
}

/// A credential file that cannot be read must not end the start; the credentials are moved once it is fixed.
#[test]
fn an_unreadable_credential_file_is_left_for_the_next_start() {
    let (_root, home, cwd, agent) = fixture();
    let oauth = b"{\"provider\":{\"access\":\"\xff\"}}";
    fs::write(agent.join("oauth.json"), oauth).expect("oauth fixture");
    fs::write(agent.join(".auth-migration-in-progress"), "").expect("stale marker");

    let result = run_migrations(&cwd, &home, &agent).expect("start");
    assert!(result.migrated_auth_providers.is_empty());
    assert_eq!(fs::read(agent.join("oauth.json")).unwrap(), oauth);
    assert!(!agent.join("auth.json").exists());
    assert!(!agent.join(".auth-migration-in-progress").exists());

    // Opening the store created `auth.json`, and the user signed in to another provider and again to one of the two.
    let signed_in = r#"{"again":{"type":"oauth","access":"new"},"other":{"type":"api_key","key":"synthetic-key"}}"#;
    fs::write(agent.join("auth.json"), signed_in).expect("signed in");
    run_migrations(&cwd, &home, &agent).expect("still unreadable");
    assert_eq!(
        fs::read_to_string(agent.join("auth.json")).unwrap(),
        signed_in
    );
    fs::write(
        agent.join("oauth.json"),
        r#"{"provider":{"access":"synthetic-token"},"again":{"access":"old"}}"#,
    )
    .expect("fixed file");
    let result = run_migrations(&cwd, &home, &agent).expect("next start");
    assert_eq!(result.migrated_auth_providers, ["provider"]);
    let auth: serde_json::Value =
        serde_json::from_slice(&fs::read(agent.join("auth.json")).unwrap()).unwrap();
    assert_eq!(auth["provider"]["access"], "synthetic-token");
    assert_eq!(auth["again"]["access"], "new");
    assert_eq!(auth["other"]["key"], "synthetic-key");
    assert!(!agent.join("oauth.json").exists());
    let result = run_migrations(&cwd, &home, &agent).expect("later start");
    assert!(result.migrated_auth_providers.is_empty());
}

#[test]
fn a_settings_file_that_is_not_utf8_does_not_end_the_start() {
    let (_root, home, cwd, agent) = fixture();
    let settings = b"{\"apiKeys\":{\"other\":\"\xff\"}}";
    fs::write(agent.join("settings.json"), settings).expect("settings fixture");
    run_migrations(&cwd, &home, &agent).expect("start");
    assert_eq!(fs::read(agent.join("settings.json")).unwrap(), settings);
}
