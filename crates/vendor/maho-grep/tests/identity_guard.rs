//! senpi#7528: a recursive search neither reports nor counts a protected identity file or a hard link to it.
#![cfg(unix)]

use maho_grep::{search_guarded, walk_entries, CancelToken, GrepOptions};
use std::fs;
use std::ops::ControlFlow;

#[test]
fn search_guarded_drops_an_identity_and_its_hard_link_before_it_counts_the_walk() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    fs::create_dir(root.join("svc")).unwrap();
    let identity = root.join("svc/device-identity.json");
    fs::write(&identity, "needle in the identity\n").unwrap();
    fs::hard_link(&identity, root.join("alias.txt")).unwrap();
    fs::write(root.join("plain.txt"), "needle in a normal file\n").unwrap();
    let identities = vec![identity.to_str().unwrap().to_owned()];
    let root = root.to_str().unwrap().to_owned();
    let options = GrepOptions {
        pattern: "needle".into(),
        paths: vec![root.clone()],
        cwd: root,
        ..GrepOptions::default()
    };

    let result = search_guarded(&options, &CancelToken::new(None), &identities, &[]).unwrap();

    let paths: Vec<_> = result.matches.iter().map(|row| row.path.as_str()).collect();
    assert_eq!(paths, ["plain.txt"]);
    assert_eq!((result.files_searched, result.files_total), (1, Some(1)));
    assert!(result.warnings.is_empty());
}

#[test]
fn protected_directory_is_pruned_through_real_and_aliased_roots_and_refused_as_root() {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let tree = root.join("tree");
    let protected = tree.join("protected");
    fs::create_dir_all(&protected).unwrap();
    fs::write(protected.join("secret.txt"), "needle\n").unwrap();
    fs::write(tree.join("public.txt"), "needle\n").unwrap();
    let alias = root.join("alias");
    std::os::unix::fs::symlink(&tree, &alias).unwrap();
    let excluded = vec![protected.to_str().unwrap().to_owned()];

    for search_root in [&tree, &alias] {
        let options = GrepOptions {
            pattern: "needle".into(),
            paths: vec![search_root.to_str().unwrap().to_owned()],
            cwd: search_root.to_str().unwrap().to_owned(),
            ..GrepOptions::default()
        };
        let result = search_guarded(&options, &CancelToken::new(None), &[], &excluded).unwrap();
        assert_eq!(
            result
                .matches
                .iter()
                .map(|row| row.path.as_str())
                .collect::<Vec<_>>(),
            ["public.txt"]
        );
        assert_eq!((result.files_searched, result.files_total), (1, Some(1)));
    }

    for search_root in [protected, alias.join("protected")] {
        let options = GrepOptions {
            pattern: "needle".into(),
            paths: vec![search_root.to_str().unwrap().to_owned()],
            cwd: root.to_str().unwrap().to_owned(),
            ..GrepOptions::default()
        };
        let error = search_guarded(&options, &CancelToken::new(None), &[], &excluded).unwrap_err();
        assert!(error.to_string().contains("IDENTITY_FILE_REFUSED"));
    }
}

#[test]
fn walk_entries_leaves_out_excluded_directories_through_a_link_to_the_root() {
    let dir = tempfile::tempdir().unwrap();
    let base = fs::canonicalize(dir.path()).unwrap();
    let real = base.join("real");
    for name in ["svc", ".git", "out"] {
        fs::create_dir_all(real.join(name)).unwrap();
        fs::write(real.join(name).join("inner.txt"), "").unwrap();
    }
    fs::write(real.join(".ignore"), "out/\n").unwrap();
    fs::write(real.join("plain.txt"), "").unwrap();
    let link = base.join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let walked = |limit: usize| {
        let mut seen = Vec::new();
        walk_entries(&link, &[real.join("svc")], true, |path, is_dir| {
            seen.push((path.to_path_buf(), is_dir));
            if seen.len() == limit {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        })
        .unwrap();
        seen
    };

    let all = [(link.join(".ignore"), false), (link.join("plain.txt"), false)];
    assert_eq!(walked(usize::MAX), all);
    assert_eq!(walked(1), all[..1]);
}

#[test]
fn walk_entries_skips_a_root_inside_an_excluded_directory() {
    let dir = tempfile::tempdir().unwrap();
    let base = fs::canonicalize(dir.path()).unwrap();
    let svc = base.join("svc");
    fs::create_dir_all(svc.join("nested")).unwrap();
    fs::write(svc.join("inner.txt"), "").unwrap();
    fs::write(svc.join("nested").join("deep.txt"), "").unwrap();
    let mut seen = 0;
    walk_entries(&svc, std::slice::from_ref(&svc), true, |_, _| {
        seen += 1;
        ControlFlow::Continue(())
    })
    .unwrap();
    assert_eq!(seen, 0);
    let mut seen_nested = 0;
    walk_entries(&svc.join("nested"), &[svc], true, |_, _| {
        seen_nested += 1;
        ControlFlow::Continue(())
    })
    .unwrap();
    assert_eq!(seen_nested, 0);
}
