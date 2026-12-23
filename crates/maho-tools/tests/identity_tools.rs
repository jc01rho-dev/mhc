use maho_tools::edit::{EditOperations, LocalEditOperations};
use maho_tools::edit_diff::compute_edits_diff;
use maho_tools::read::{LocalReadOperations, ReadOperations};
use maho_tools::write::{LocalWriteOperations, WriteOperations, read_local_write_baseline_checked};

#[tokio::test]
async fn local_read_write_edit_and_diff_refuse_identity_files() {
    let temp = tempfile::tempdir().expect("tempdir");
    let secret_dir = temp.path().join("identity");
    std::fs::create_dir_all(&secret_dir).expect("secret dir");
    let identity = secret_dir.join("device-identity.json");
    std::fs::write(&identity, r#"{"signing":"secret"}"#).expect("identity");
    let identity_str = identity.to_string_lossy().into_owned();

    maho_machine_ops::with_device_identity_directory(Some(secret_dir), async {
        let read_ops = LocalReadOperations;
        for (label, err) in [
            (
                "read_file",
                read_ops
                    .read_file(&identity)
                    .await
                    .expect_err("read_file refused"),
            ),
            (
                "read_access",
                read_ops
                    .access(&identity)
                    .await
                    .expect_err("access refused"),
            ),
            (
                "detect_image_mime_type",
                read_ops
                    .detect_image_mime_type(&identity)
                    .await
                    .expect_err("detect_image_mime_type refused"),
            ),
        ] {
            assert!(
                err.to_string().contains("IDENTITY_FILE_REFUSED"),
                "{label}: {err}"
            );
        }

        let write_ops = LocalWriteOperations;
        let write_err = write_ops
            .write_file(&identity, "overwrite")
            .await
            .expect_err("write_file refused");
        assert!(
            write_err.to_string().contains("IDENTITY_FILE_REFUSED"),
            "{write_err}"
        );
        let baseline_err = read_local_write_baseline_checked(&identity)
            .await
            .expect_err("write baseline refused");
        assert!(
            baseline_err.to_string().contains("IDENTITY_FILE_REFUSED"),
            "{baseline_err}"
        );

        let edit_ops = LocalEditOperations;
        for (label, err) in [
            (
                "edit_read",
                edit_ops
                    .read_file(&identity)
                    .await
                    .expect_err("edit read_file refused"),
            ),
            (
                "edit_write",
                edit_ops
                    .write_file(&identity, "overwrite")
                    .await
                    .expect_err("edit write_file refused"),
            ),
            (
                "edit_access",
                edit_ops
                    .access(&identity)
                    .await
                    .expect_err("edit access refused"),
            ),
            (
                "compute_edits_diff",
                compute_edits_diff(&identity_str, &[], temp.path())
                    .await
                    .expect_err("compute_edits_diff refused"),
            ),
        ] {
            assert!(
                err.to_string().contains("IDENTITY_FILE_REFUSED"),
                "{label}: {err}"
            );
        }
    })
    .await;

    assert_eq!(
        std::fs::read_to_string(&identity).expect("identity intact"),
        r#"{"signing":"secret"}"#
    );
}
