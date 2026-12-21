use crate::{search_guarded, CancelToken, GrepError, GrepOptions};
use std::fs;

#[test]
fn prunes_excluded_directories_and_refuses_searching_them_directly() {
    let temp = tempfile::tempdir().expect("tempdir");
    let tree = temp.path().join("tree");
    let protected = tree.join("private[1]");
    let visible_dir = tree.join("elsewhere").join("private[1]");
    fs::create_dir_all(&protected).expect("protected dir");
    fs::create_dir_all(&visible_dir).expect("visible dir");
    fs::write(protected.join(".gitignore"), "*\n").expect("gitignore");
    fs::write(protected.join("not-for-discovery"), "needle\n").expect("hidden file");
    fs::write(visible_dir.join("visible"), "needle\n").expect("visible file");

    let excluded = vec![fs::canonicalize(&protected)
        .expect("canonical protected")
        .to_string_lossy()
        .into_owned()];
    let cwd = tree.to_string_lossy().into_owned();
    let options = GrepOptions {
        pattern: "needle".into(),
        cwd: cwd.clone(),
        paths: vec![cwd],
        ..Default::default()
    };
    let result = search_guarded(&options, &CancelToken::new(None), &[], &excluded).expect("search");
    let matched: Vec<&str> = result.matches.iter().map(|m| m.path.as_str()).collect();
    assert_eq!(matched, vec!["elsewhere/private[1]/visible"]);
    assert!(result.warnings.is_empty());

    let direct = GrepOptions {
        pattern: "needle".into(),
        cwd: protected.to_string_lossy().into_owned(),
        paths: vec![protected.to_string_lossy().into_owned()],
        ..Default::default()
    };
    let err = search_guarded(&direct, &CancelToken::new(None), &[], &excluded)
        .expect_err("direct search of excluded dir must be refused");
    match err {
        GrepError::EngineUnavailable(message) => {
            assert!(message.contains("IDENTITY_FILE_REFUSED"), "{message}");
        }
        other => panic!("expected EngineUnavailable, got {other:?}"),
    }
}

#[cfg(unix)]
#[test]
fn recursive_search_refuses_an_identity_hard_link() {
    let temp = tempfile::tempdir().expect("tempdir");
    let secret_dir = temp.path().join("secret");
    let tree = temp.path().join("tree");
    fs::create_dir_all(&secret_dir).expect("secret dir");
    fs::create_dir_all(&tree).expect("tree dir");
    let identity = secret_dir.join("device-identity.json");
    fs::write(&identity, r#"{"signing":"needle"}"#).expect("identity");
    fs::hard_link(&identity, tree.join("ordinary-name")).expect("hard link");

    let cwd = tree.to_string_lossy().into_owned();
    let options = GrepOptions {
        pattern: "needle".into(),
        cwd: cwd.clone(),
        paths: vec![cwd],
        ..Default::default()
    };
    let err = search_guarded(
        &options,
        &CancelToken::new(None),
        &[identity.to_string_lossy().into_owned()],
        &[],
    )
    .expect_err("hard link to identity file must be refused");
    match err {
        GrepError::EngineUnavailable(message) => {
            assert!(message.contains("IDENTITY_FILE_REFUSED"), "{message}");
        }
        other => panic!("expected EngineUnavailable, got {other:?}"),
    }
}

#[cfg(unix)]
#[test]
fn unreadable_sibling_file_warns_without_aborting_search() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().expect("tempdir");
    let tree = temp.path().join("tree");
    fs::create_dir_all(&tree).expect("tree dir");
    let readable = tree.join("good.txt");
    let unreadable = tree.join("locked.txt");
    fs::write(&readable, "needle\n").expect("readable");
    fs::write(&unreadable, "needle\n").expect("unreadable");
    fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o000)).expect("chmod 000");
    if fs::File::open(&unreadable).is_ok() {
        let _ = fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o644));
        return;
    }

    let cwd = tree.to_string_lossy().into_owned();
    let options = GrepOptions {
        pattern: "needle".into(),
        cwd: cwd.clone(),
        paths: vec![cwd],
        ..Default::default()
    };
    let outcome = search_guarded(&options, &CancelToken::new(None), &[], &[]);
    let _ = fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o644));
    let result = outcome.expect("unreadable sibling must warn, not abort search");
    let matched: Vec<&str> = result.matches.iter().map(|m| m.path.as_str()).collect();
    assert_eq!(matched, vec!["good.txt"]);
    assert!(
        result
            .warnings
            .iter()
            .any(|warning| warning.path.as_deref() == Some("locked.txt") && warning.code == "IO_ERROR"),
        "{:?}",
        result.warnings
    );
}
