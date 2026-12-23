use super::*;

const ATTEMPT: u32 = 1;
const HARD_DEADLINE_AT: f64 = 2_000.0;

#[test]
fn the_two_enforcers_share_one_deadline_only_for_the_admitted_attempt() {
    let dir = tempfile::Builder::new()
        .prefix("memory-run-deadline-")
        .tempdir()
        .expect("temp dir");
    let supervisor = SupervisorDeadline::new(dir.path(), ATTEMPT, HARD_DEADLINE_AT);
    let bootstrap = SupervisorDeadline::new(dir.path(), ATTEMPT, HARD_DEADLINE_AT);
    assert!(!bootstrap.fired().expect("fired"));
    supervisor.record().expect("supervisor record");
    assert!(bootstrap.fired().expect("fired"));
    bootstrap.record().expect("bootstrap record");
    assert!(
        SupervisorDeadline::new(dir.path(), ATTEMPT, HARD_DEADLINE_AT)
            .fired()
            .expect("fired")
    );
    assert!(
        !SupervisorDeadline::new(dir.path(), 2, HARD_DEADLINE_AT)
            .fired()
            .expect("fired")
    );
    assert!(
        !SupervisorDeadline::new(dir.path(), ATTEMPT, 2_001.0)
            .fired()
            .expect("fired")
    );
    let names: Vec<_> = std::fs::read_dir(dir.path())
        .expect("read dir")
        .collect::<Result<_, _>>()
        .expect("entries");
    assert_eq!(names.len(), 1);
    assert_eq!(
        names[0].file_name().to_string_lossy(),
        "deadline-1-2000.reached"
    );
    let marker = std::fs::metadata(names[0].path()).expect("marker metadata");
    assert_eq!(marker.len(), 0);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(marker.permissions().mode() & 0o077, 0);
    }
}

#[test]
fn an_inaccessible_deadline_record_is_not_evidence_of_an_in_time_exit() {
    let deadline =
        SupervisorDeadline::new(Path::new("invalid\0directory"), ATTEMPT, HARD_DEADLINE_AT);
    assert!(deadline.record().is_err());
    assert!(deadline.fired().is_err());
}
