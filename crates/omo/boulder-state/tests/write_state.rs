//! Port of `src/write-state.test.ts`: a failed write keeps the previous `boulder.json`
//! and the typed write error reaches the caller.

use std::path::Path;

use boulder_state::{
    BOULDER_STATE_PATH, BoulderStateError, WorkOwner, create_boulder_state, write_boulder_state,
};
use pretty_assertions::assert_eq;

fn sorted_entries(directory: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(directory)
        .expect("read dir")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    names.sort();
    names
}

#[cfg(unix)]
#[test]
fn a_failed_rewrite_keeps_the_previous_boulder_json_and_reports_the_write_error() {
    use std::os::unix::fs::PermissionsExt;

    // given
    let directory = tempfile::tempdir().expect("tempdir");
    let first = create_boulder_state(".omo/plans/plan-a.md", "session-a", &WorkOwner::default());
    write_boulder_state(directory.path(), &first).expect("first write");
    let path = directory.path().join(BOULDER_STATE_PATH);
    let before = std::fs::read(&path).expect("read");
    let boulder_directory = path.parent().expect("parent").to_path_buf();
    // The write lands in a temp file beside `boulder.json` and is renamed over it, so a
    // read-only directory is what stops it.
    std::fs::set_permissions(&boulder_directory, std::fs::Permissions::from_mode(0o555))
        .expect("readonly directory");
    assert!(
        std::fs::write(boulder_directory.join("probe"), b"x").is_err(),
        "fixture requires an unprivileged CI user"
    );

    // when
    let second = create_boulder_state(".omo/plans/plan-b.md", "session-b", &WorkOwner::default());
    let result = write_boulder_state(directory.path(), &second);

    // then
    assert_eq!(std::fs::read(&path).expect("read"), before);
    assert_eq!(
        sorted_entries(&boulder_directory),
        vec![".gitignore".to_string(), "boulder.json".to_string()]
    );
    std::fs::set_permissions(&boulder_directory, std::fs::Permissions::from_mode(0o755))
        .expect("restore");
    let error = result.expect_err("the write error reaches the caller");
    assert!(matches!(&error, BoulderStateError::Write { .. }));
    assert_eq!(error.path(), path.as_path());
}

#[test]
fn a_failed_rename_removes_its_temp_file() {
    // given
    let directory = tempfile::tempdir().expect("tempdir");
    let path = directory.path().join(BOULDER_STATE_PATH);
    std::fs::create_dir_all(&path).expect("directory where the file goes");
    let state = create_boulder_state(".omo/plans/plan-a.md", "session-a", &WorkOwner::default());

    // when
    let result = write_boulder_state(directory.path(), &state);

    // then
    let error = result.expect_err("the rename over a directory fails");
    assert!(matches!(&error, BoulderStateError::Write { .. }));
    assert_eq!(error.path(), path.as_path());
    assert_eq!(
        sorted_entries(path.parent().expect("parent")),
        vec!["boulder.json".to_string()]
    );
}
