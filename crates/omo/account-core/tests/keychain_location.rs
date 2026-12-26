//! The ported cases of `location.test.ts`: which helper copies exist, and which of them pass the
//! signature check (design 1, addendum rows 9 and 10).

use std::path::{Path, PathBuf};

use account_core::keychain_helper::creator_handoff::desktop_runtime_candidates;
use account_core::keychain_helper::location::{
    HelperLocation, bundle_candidates, executable_candidates, locate_helper, machine_candidates,
    store_candidates,
};
use account_core::keychain_helper::signature::SignatureVerdict;

fn verdicts(
    table: &'static [(&'static str, SignatureVerdict)],
) -> impl Fn(&Path) -> SignatureVerdict {
    move |path: &Path| {
        table
            .iter()
            .find(|(name, _)| Path::new(name) == path)
            .map_or(SignatureVerdict::Missing, |(_, verdict)| *verdict)
    }
}

#[test]
fn bundle_candidates_look_two_levels_up_from_the_bundles_own_file() {
    let bundled = Path::new("/tmp/pkg/omo-ai/dist/lib/service-auth.generated.js");
    assert_eq!(
        bundle_candidates(bundled),
        vec![
            PathBuf::from("/tmp/pkg/omo-ai/bin/darwin/omo-keychain"),
            PathBuf::from("/tmp/pkg/omo-ai/omo-keychain"),
        ]
    );
}

#[test]
fn machine_candidates_start_with_the_app_bundle_and_never_come_from_path() {
    let listed = machine_candidates("/Users/someone", "arm64");
    assert_eq!(
        listed[0],
        "/Applications/OmO.app/Contents/Resources/omo-runtime/darwin-arm64/omo-keychain"
    );
    assert!(listed[1].starts_with("/Users/someone/Applications/OmO.app/"));
    assert!(
        listed[2].starts_with("/Users/someone/.bun/install/global/node_modules/omo-ai/bin/darwin/")
    );
    assert!(listed.iter().all(|path| path.starts_with('/')));
}

#[test]
fn any_other_architecture_reads_the_x64_runtime_directory() {
    assert!(machine_candidates("/Users/someone", "x64")[0].contains("darwin-x64"));
    assert!(machine_candidates("/Users/someone", "ia32")[0].contains("darwin-x64"));
}

#[test]
fn the_rust_name_for_apple_silicon_reads_the_arm64_runtime_directory() {
    // std::env::consts::ARCH spells Apple Silicon `aarch64` and Intel `x86_64`, where upstream reads
    // process.arch's `arm64` and `x64`; both spellings must name the same directory.
    assert!(machine_candidates("/Users/someone", "aarch64")[0].contains("darwin-arm64"));
    assert!(machine_candidates("/Users/someone", "x86_64")[0].contains("darwin-x64"));
    assert!(
        desktop_runtime_candidates("/Users/someone", "aarch64")
            .iter()
            .all(|runtime| runtime.runtime.contains("darwin-arm64"))
    );
}

#[test]
fn standalone_release_runtimes_follow_the_app_and_npm_copies_newest_first() {
    // omo#13749 (4ade2924be): a dev build's own helper is unsigned, so each provisioned runtime's
    // signed helper is a copy it can use, newest release first.
    let home = tempfile::tempdir().expect("tempdir");
    let runtime_dir = home.path().join(".omo").join("binary-runtime");
    std::fs::create_dir_all(&runtime_dir).expect("runtime dir");
    for version in [
        "5.1.80",
        ".prune-5.1.70-12",
        "5.1.83",
        "notes",
        "5.1.83-beta.1",
    ] {
        std::fs::create_dir(runtime_dir.join(version)).expect("runtime version dir");
    }
    let listed = machine_candidates(&home.path().to_string_lossy(), "arm64");
    let strip = |path: &str| path.strip_prefix(r"\\?\").unwrap_or(path).to_owned();
    let prefix = format!(
        "{}{}",
        strip(&runtime_dir.display().to_string()),
        std::path::MAIN_SEPARATOR
    );
    let standalone: Vec<String> = listed
        .iter()
        .map(|path| strip(path))
        .filter(|path| path.starts_with(&prefix))
        .collect();
    let helper = |version: &str| {
        strip(
            &runtime_dir
                .join(version)
                .join("omo-keychain")
                .to_string_lossy(),
        )
    };
    assert_eq!(
        standalone,
        [helper("5.1.83"), helper("5.1.83-beta.1"), helper("5.1.80"),]
    );
    // The app and npm copies still lead the list.
    assert!(listed[0].starts_with("/Applications/OmO.app/"));
    assert!(listed[2].contains(".bun/install/global/node_modules/omo-ai"));
}

#[test]
fn a_missing_first_candidate_falls_through_to_the_next_valid_copy() {
    let found = locate_helper(&["/a", "/b"], verdicts(&[("/b", SignatureVerdict::Valid)]));
    assert_eq!(
        found,
        HelperLocation::Found {
            path: PathBuf::from("/b")
        }
    );
}

#[test]
fn a_candidate_failing_its_signature_check_is_never_used() {
    let found = locate_helper(
        &["/bad", "/good"],
        verdicts(&[
            ("/bad", SignatureVerdict::Invalid),
            ("/good", SignatureVerdict::Valid),
        ]),
    );
    assert_eq!(
        found,
        HelperLocation::Found {
            path: PathBuf::from("/good")
        }
    );
    let refused = locate_helper(
        &["/bad", "/missing"],
        verdicts(&[("/bad", SignatureVerdict::Invalid)]),
    );
    assert_eq!(
        refused,
        HelperLocation::Invalid {
            rejected: vec![PathBuf::from("/bad")]
        }
    );
}

#[test]
fn no_candidate_on_the_machine_means_the_helper_is_missing() {
    assert_eq!(
        locate_helper(&["/a", "/b"], verdicts(&[])),
        HelperLocation::Missing
    );
}

#[cfg(unix)]
#[test]
fn a_compiled_bundle_without_registered_candidates_finds_the_helper_beside_the_executable_before_machine_copies()
 {
    let exec_path = std::path::Path::new("/opt/omo/runtime/omo");
    let beside = std::path::PathBuf::from("/opt/omo/runtime/omo-keychain");
    let candidates = store_candidates(
        &[],
        std::path::Path::new("/$bunfs/root/omo.js"),
        Some(exec_path),
        "/Users/someone",
        "arm64",
    );
    // The beside-executable candidate is present...
    let beside_index = candidates
        .iter()
        .position(|path| path == &beside)
        .expect("helper beside the executable is a candidate");
    // ...and is searched before the first machine-wide copy.
    let machine = machine_candidates("/Users/someone", "arm64");
    let first_machine = std::path::PathBuf::from(&machine[0]);
    let machine_index = candidates
        .iter()
        .position(|path| path == &first_machine)
        .expect("first machine candidate is present");
    assert!(beside_index < machine_index);

    // Only that copy verifies: locate_helper returns it, skipping the bundle and machine copies.
    let found = locate_helper(
        &candidates,
        verdicts(&[("/opt/omo/runtime/omo-keychain", SignatureVerdict::Valid)]),
    );
    assert_eq!(found, HelperLocation::Found { path: beside });
}

#[test]
fn a_registered_entry_candidate_still_comes_first() {
    let registered = vec![std::path::PathBuf::from("/entry/omo-keychain")];
    let candidates = store_candidates(
        &registered,
        std::path::Path::new("/mod/omo.js"),
        Some(std::path::Path::new("/exec/omo")),
        "/Users/someone",
        "arm64",
    );
    assert_eq!(
        candidates[0],
        std::path::PathBuf::from("/entry/omo-keychain")
    );
}

// omo#13749 (4ade2924be): an unsigned helper is named as the cause, not a reinstall of a healthy omo.
#[test]
fn an_unsigned_helper_is_named_as_the_cause_without_a_reinstall_notice() {
    use std::sync::Arc;

    use account_core::keychain_helper::access::HelperAccess;
    use account_core::keychain_helper::darwin_backend::{EmptySecrets, KeychainHelperOptions};
    use account_core::keychain_helper::darwin_backend::{
        ROW_9B_DEFAULT, guard_helperless_read_with_found,
    };
    use account_core::keychain_helper::owner_marker::MarkerVerdict;
    use account_core::keychain_helper::store_binding::{BindInput, bind_keychain_helper};

    let owned: account_core::keychain_helper::darwin_backend::MarkerProbe =
        Arc::new(|_: &str, _: &str| MarkerVerdict::HelperOwned);
    let missing = guard_helperless_read_with_found("svc", "acct", ROW_9B_DEFAULT, &owned, false)
        .expect_err("helper-owned item without a helper refuses");
    let unsigned = guard_helperless_read_with_found("svc", "acct", ROW_9B_DEFAULT, &owned, true)
        .expect_err("helper-owned item with only an unsigned helper refuses");
    assert_ne!(unsigned.to_string(), missing.to_string());
    assert!(!unsigned.to_string().contains("Reinstall omo"));
    assert!(unsigned.to_string().contains("not signed by OmO"));

    // Through the binding, the found kind comes from the same resolution the backend used.
    for (access, expect_unsigned_notice) in [
        (HelperAccess::Missing, false),
        (
            HelperAccess::Invalid {
                rejected: vec![PathBuf::from("/dev/omo-keychain")],
            },
            true,
        ),
    ] {
        let binding = bind_keychain_helper(BindInput {
            platform: "darwin".to_string(),
            namespace: "omo-cli".to_string(),
            secrets: Arc::new(EmptySecrets),
            service: "svc".to_string(),
            name: "acct".to_string(),
            background: false,
            origin: "https://accounts.example.com".to_string(),
            notice: Arc::new(|_: &str| {}),
            module_file: PathBuf::from("/mod/file.rs"),
            injected_secrets: false,
            options: Some(KeychainHelperOptions {
                access: Some(Arc::new(move || access.clone())),
                owner_marker: Some(owned.clone()),
                ..KeychainHelperOptions::default()
            }),
        });
        let error = binding
            .guard_helperless()
            .expect_err("helper-owned refuses");
        if expect_unsigned_notice {
            assert!(error.to_string().contains("not signed by OmO"), "{error}");
            assert!(!error.to_string().contains("Reinstall omo"), "{error}");
        } else {
            assert!(error.to_string().contains("Reinstall omo"), "{error}");
        }
    }
}

// PR #292 merge-gate M2: the binding's verdict cache only ever holds Ready. A Ready seen first,
// then a helper replaced on disk (Invalid), must not leave a stale verdict behind: backend()
// resolves fresh and clears the cache on a non-Ready verdict, so the guard re-resolves, and a
// helper reinstalled afterwards is seen again instead of a cached Invalid.
#[test]
fn a_replaced_helper_never_leaves_a_stale_cached_verdict() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex as StdMutex};

    use account_core::keychain_helper::access::{HelperAccess, HelperCallFn};
    use account_core::keychain_helper::client::{HelperCall, HelperLease, HelperProtocolError};
    use account_core::keychain_helper::darwin_backend::{EmptySecrets, KeychainHelperOptions};
    use account_core::keychain_helper::owner_marker::MarkerVerdict;
    use account_core::keychain_helper::store_binding::{BindInput, bind_keychain_helper};

    let call: Arc<HelperCallFn> = Arc::new(|_: &HelperCall, _: Option<&dyn HelperLease>| {
        Err(HelperProtocolError("unused in this test".to_string()))
    });
    let ready = HelperAccess::Ready {
        path: PathBuf::from("/pinned/omo-keychain"),
        call,
    };
    let invalid = HelperAccess::Invalid {
        rejected: vec![PathBuf::from("/dev/omo-keychain")],
    };
    let current = Arc::new(StdMutex::new(ready.clone()));
    let resolutions = Arc::new(AtomicUsize::new(0));
    let owned = Arc::new(|_: &str, _: &str| MarkerVerdict::HelperOwned);
    let binding = bind_keychain_helper(BindInput {
        platform: "darwin".to_string(),
        namespace: "omo-cli".to_string(),
        secrets: Arc::new(EmptySecrets),
        service: "svc".to_string(),
        name: "acct".to_string(),
        background: false,
        origin: "https://accounts.example.com".to_string(),
        notice: Arc::new(|_: &str| {}),
        module_file: PathBuf::from("/mod/file.rs"),
        injected_secrets: false,
        options: Some(KeychainHelperOptions {
            access: Some({
                let current = Arc::clone(&current);
                let resolutions = Arc::clone(&resolutions);
                Arc::new(move || {
                    resolutions.fetch_add(1, Ordering::SeqCst);
                    current.lock().expect("current verdict").clone()
                })
            }),
            owner_marker: Some(owned),
            ..KeychainHelperOptions::default()
        }),
    });

    // 1. Ready: the guard resolves once and caches it.
    let first = binding
        .guard_helperless()
        .expect_err("helper-owned refuses");
    assert!(!first.to_string().contains("not signed by OmO"), "{first}");
    assert_eq!(resolutions.load(Ordering::SeqCst), 1);

    // 2. The helper is replaced on disk: backend() resolves fresh, finds Invalid, offers no
    //    backend, and clears the cached Ready.
    *current.lock().expect("current verdict") = invalid;
    assert!(binding.backend().expect("non-dedicated store").is_none());
    assert_eq!(resolutions.load(Ordering::SeqCst), 2);

    // 3. The guard re-resolves (nothing stale cached) and names the unsigned helper.
    let second = binding
        .guard_helperless()
        .expect_err("helper-owned refuses");
    assert_eq!(
        resolutions.load(Ordering::SeqCst),
        3,
        "no stale verdict served"
    );
    assert!(second.to_string().contains("not signed by OmO"), "{second}");

    // 4. A signed helper is reinstalled: the guard sees it, not a cached Invalid.
    *current.lock().expect("current verdict") = ready;
    let third = binding
        .guard_helperless()
        .expect_err("helper-owned refuses");
    assert_eq!(resolutions.load(Ordering::SeqCst), 4);
    assert!(!third.to_string().contains("not signed by OmO"), "{third}");
}

#[test]
fn executable_candidates_with_none_rejects_without_searching_cwd() {
    assert_eq!(executable_candidates(None), Vec::<PathBuf>::new());
}

#[test]
fn executable_candidates_rejects_nonabsolute_empty_and_root_paths() {
    assert_eq!(
        executable_candidates(Some(Path::new("omo"))),
        Vec::<PathBuf>::new()
    );
    assert_eq!(
        executable_candidates(Some(Path::new(""))),
        Vec::<PathBuf>::new()
    );
    assert_eq!(
        executable_candidates(Some(Path::new("/"))),
        Vec::<PathBuf>::new()
    );
    assert_eq!(
        executable_candidates(Some(Path::new("relative/omo-keychain"))),
        Vec::<PathBuf>::new()
    );
}

#[cfg(unix)]
#[test]
fn executable_candidates_names_helper_next_to_absolute_exec() {
    assert_eq!(
        executable_candidates(Some(Path::new("/opt/omo/runtime/omo"))),
        vec![PathBuf::from("/opt/omo/runtime/omo-keychain")]
    );
}
