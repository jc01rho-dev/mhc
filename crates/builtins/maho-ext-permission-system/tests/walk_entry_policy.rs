//! Port of test/permission/walk-entry-policy.test.ts and the walk cases of
//! test/suite/regressions/search-deny-every-entry.test.ts (senpi#7687).

use maho_ext_api::FilesystemPolicy;
use maho_ext_permission_system::{
    events::PermissionEventEmitter,
    service::PermissionService,
    types::{Action, Rule},
    walk_entry_policy::{WalkEntrySource, create_walk_entry_policy},
};
use maho_tools::filesystem_policy::compose_walk_entry_filter;
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

struct Tree {
    _dir: tempfile::TempDir,
    root: PathBuf,
}
fn tree() -> Tree {
    let dir = tempfile::tempdir().expect("tree");
    let root = std::fs::canonicalize(dir.path()).expect("canonical root");
    std::fs::create_dir_all(root.join("vault/inner")).expect("vault");
    std::fs::write(root.join("vault/secret.txt"), "synthetic\n").expect("secret");
    std::fs::write(root.join("vault/inner/genesis.json"), "synthetic\n").expect("genesis");
    std::fs::create_dir(root.join("allowed")).expect("allowed");
    std::fs::write(root.join("plain.txt"), "synthetic\n").expect("plain");
    Tree { _dir: dir, root }
}
fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}
fn deny(permission: &str, pattern: &str) -> Rule {
    Rule {
        preset: false,
        narrow_only: false,
        permission: permission.into(),
        pattern: pattern.into(),
        action: Action::Deny,
    }
}
fn service(rules: Vec<Rule>) -> PermissionService {
    PermissionService::new(rules, vec![], PermissionEventEmitter::default())
}
fn source(service: Option<PermissionService>, cwd: &Path) -> WalkEntrySource {
    let state = Arc::new(Mutex::new(service));
    let cwd = cwd.to_path_buf();
    Arc::new(
        move |judge: &mut dyn FnMut(&PermissionService, Option<&Path>) -> bool| {
            state
                .lock()
                .expect("service lock")
                .as_ref()
                .map(|service| judge(service, Some(cwd.as_path())))
        },
    )
}
fn prunes(policy: &FilesystemPolicy, root: &Path, tool: &str) -> bool {
    (policy.prunes_below.as_ref().expect("prunes_below"))(root, tool)
}
fn excludes(policy: &FilesystemPolicy, entry: &Path, tool: &str) -> bool {
    (policy.excludes_entry.as_ref().expect("excludes_entry"))(entry, tool)
}
/// Every rule spelling the upstream regression denies a directory with.
fn deny_directory(permissions: &[&str], directory: &str) -> Vec<Rule> {
    permissions
        .iter()
        .flat_map(|permission| {
            [
                directory.to_owned(),
                format!("{directory}/*"),
                format!("{directory}/**"),
            ]
            .map(|pattern| deny(permission, &pattern))
        })
        .collect()
}

#[test]
fn an_unbound_service_prunes_and_leaves_out_every_entry() {
    let tree = tree();
    let policy = create_walk_entry_policy(source(None, &tree.root));
    assert!(prunes(&policy, &tree.root, "grep"));
    assert!(prunes(&policy, &tree.root, "ls"));
    for tool in ["grep", "find", "glob", "ls"] {
        assert!(
            excludes(&policy, &tree.root.join("plain.txt"), tool),
            "{tool}"
        );
    }
}

#[test]
fn without_a_deny_rule_nothing_is_pruned_or_left_out() {
    let tree = tree();
    let policy = create_walk_entry_policy(source(Some(service(vec![])), &tree.root));
    assert!(!prunes(&policy, &tree.root, "grep"));
    assert!(!prunes(&policy, &tree.root, "find"));
    assert!(!excludes(
        &policy,
        &tree.root.join("vault/secret.txt"),
        "grep"
    ));
    let roots = vec![tree.root.clone()];
    assert!(compose_walk_entry_filter(&[policy], &roots, "grep").is_none());
}

#[test]
fn a_denied_directory_prunes_the_walk_below_it() {
    let tree = tree();
    let vault = text(&tree.root.join("vault"));
    // Only the directory itself is denied: everything below it goes with it.
    let policy = create_walk_entry_policy(source(
        Some(service(vec![deny("list", &vault)])),
        &tree.root,
    ));
    assert!(prunes(&policy, &tree.root, "find"));
    assert!(excludes(&policy, &tree.root.join("vault"), "find"));
    assert!(!excludes(&policy, &tree.root.join("plain.txt"), "find"));
    let roots = vec![tree.root.clone()];
    let walk = compose_walk_entry_filter(&[policy], &roots, "find").expect("walk filter");
    assert!(walk.excludes_below(&tree.root, &tree.root.join("vault/inner/genesis.json")));
    assert!(walk.excludes_below(&tree.root, &tree.root.join("vault/secret.txt")));
    assert!(!walk.excludes_below(&tree.root, &tree.root.join("plain.txt")));
    assert!(!walk.excludes_below(&tree.root, &tree.root.join("allowed")));
}

#[test]
fn a_denied_file_is_left_out_under_the_permissions_the_walk_uses() {
    let tree = tree();
    let secret = text(&tree.root.join("vault/secret.txt"));
    let policy = create_walk_entry_policy(source(
        Some(service(vec![deny("read", &secret)])),
        &tree.root,
    ));
    // grep reads what it walks; the listing tools only name it.
    assert!(prunes(&policy, &tree.root, "grep"));
    assert!(excludes(
        &policy,
        &tree.root.join("vault/secret.txt"),
        "grep"
    ));
    assert!(!excludes(&policy, &tree.root.join("plain.txt"), "grep"));
    assert!(!prunes(&policy, &tree.root, "find"));
    assert!(!excludes(
        &policy,
        &tree.root.join("vault/secret.txt"),
        "find"
    ));
}

#[test]
fn a_relative_rule_matches_the_cwd_relative_spelling() {
    let tree = tree();
    let policy = create_walk_entry_policy(source(
        Some(service(vec![deny("list", "vault/*")])),
        &tree.root,
    ));
    assert!(excludes(&policy, &tree.root.join("vault/secret.txt"), "ls"));
    assert!(!excludes(&policy, &tree.root.join("plain.txt"), "ls"));
}

/// A direct call on the entry is refused whatever spelling the rule uses (senpi#4391), so the walk leaves it out too.
#[test]
fn a_rule_in_another_spelling_of_the_directory_reaches_the_walk() {
    let tree = tree();
    let mut spellings = vec!["./vault".to_owned(), "allowed/../vault".to_owned()];
    if cfg!(windows) {
        // The rule names no drive; the walk is on the drive of the session's folder.
        let vault = tree.root.join("vault");
        let bare: PathBuf = vault.components().skip(1).collect();
        spellings.extend([text(&bare), text(&bare).replace('\\', "/")]);
    }
    for directory in spellings {
        let rules = deny_directory(&["read", "list"], &directory);
        let policy = create_walk_entry_policy(source(Some(service(rules)), &tree.root));
        for tool in ["grep", "find", "glob", "ls"] {
            for walked in ["vault", "vault/secret.txt", "vault/inner/genesis.json"] {
                assert!(
                    excludes(&policy, &tree.root.join(walked), tool),
                    "{tool} {walked} beside a rule on {directory}"
                );
            }
            assert!(
                !excludes(&policy, &tree.root.join("plain.txt"), tool),
                "{tool} beside a rule on {directory}"
            );
        }
    }
}

/// The folder of a rule is looked up once per walk, so the next walk follows a link that was re-pointed in between.
#[cfg(unix)]
#[test]
fn a_rule_written_through_a_link_reaches_the_walk_where_the_link_leads_now() {
    use std::os::unix::fs::symlink;
    let tree = tree();
    let link = tree.root.join("link");
    symlink("vault", &link).expect("link");
    let rules = vec![deny("list", "link/*")];
    let policy = create_walk_entry_policy(source(Some(service(rules)), &tree.root));
    let walk = || {
        assert!(prunes(&policy, &tree.root, "find"));
        ["vault/secret.txt", "allowed/new.txt"]
            .map(|walked| excludes(&policy, &tree.root.join(walked), "find"))
    };
    assert_eq!(walk(), [true, false]);
    std::fs::remove_file(&link).expect("unlink");
    symlink("allowed", &link).expect("relink");
    assert_eq!(walk(), [false, true]);
}

#[test]
fn a_deny_added_while_the_session_runs_holds_at_once() {
    let tree = tree();
    let state: Arc<Mutex<Option<PermissionService>>> = Arc::new(Mutex::new(Some(service(vec![]))));
    let live = Arc::clone(&state);
    let cwd = tree.root.clone();
    let policy = create_walk_entry_policy(Arc::new(
        move |judge: &mut dyn FnMut(&PermissionService, Option<&Path>) -> bool| {
            live.lock()
                .expect("service lock")
                .as_ref()
                .map(|service| judge(service, Some(cwd.as_path())))
        },
    ));
    assert!(!prunes(&policy, &tree.root, "grep"));
    let vault = text(&tree.root.join("vault"));
    *state.lock().expect("service lock") = Some(service(deny_directory(&["grep"], &vault)));
    assert!(prunes(&policy, &tree.root, "grep"));
    assert!(excludes(
        &policy,
        &tree.root.join("vault/secret.txt"),
        "grep"
    ));
    assert!(!excludes(&policy, &tree.root.join("plain.txt"), "grep"));
}

#[cfg(unix)]
#[test]
fn a_symlink_resolving_into_a_denied_directory_is_left_out() {
    use std::os::unix::fs::symlink;
    let tree = tree();
    let vault = tree.root.join("vault");
    symlink(&vault, tree.root.join("allowed/link-into-vault")).expect("link");
    symlink(
        tree.root.join("allowed/link-into-vault"),
        tree.root.join("allowed/two-level-link"),
    )
    .expect("two-level link");
    let rules = deny_directory(&["read", "list", "grep"], &text(&vault));
    let policy = create_walk_entry_policy(source(Some(service(rules)), &tree.root));
    for tool in ["grep", "find", "ls"] {
        for walked in [
            "allowed/link-into-vault",
            "allowed/link-into-vault/secret.txt",
            "allowed/two-level-link",
            "allowed/two-level-link/inner/genesis.json",
        ] {
            assert!(
                excludes(&policy, &tree.root.join(walked), tool),
                "{tool} {walked}"
            );
        }
        assert!(
            !excludes(&policy, &tree.root.join("plain.txt"), tool),
            "{tool}"
        );
    }
}

#[test]
fn a_rule_in_another_case_holds_on_a_case_folding_volume() {
    let tree = tree();
    if std::fs::create_dir(tree.root.join("VAULT")).is_ok() {
        // A case-sensitive volume: VAULT is another directory, so the rule does not name vault.
        return;
    }
    let rules = deny_directory(&["read", "list", "grep"], &text(&tree.root.join("VAULT")));
    let policy = create_walk_entry_policy(source(Some(service(rules)), &tree.root));
    for tool in ["grep", "ls"] {
        assert!(excludes(&policy, &tree.root.join("vault"), tool), "{tool}");
        assert!(
            excludes(&policy, &tree.root.join("vault/secret.txt"), tool),
            "{tool}"
        );
        assert!(
            !excludes(&policy, &tree.root.join("plain.txt"), tool),
            "{tool}"
        );
    }
}
