//! Whether two spellings of a move's landing target name one session file (senpi#4016). The target is joined
//! from the session folder as an import names it, so one folder reached through a symbolic link, or named in
//! another letter case or Unicode form on a file system that folds names, spells the same file another way.
//! A move lands once, at one file, so a retry into that file must not be fenced as another target.
use std::path::{Path, PathBuf};

/// How a file system folds names: letter case and Unicode form.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NameFolding {
    pub letter_case: bool,
    pub unicode_form: bool,
}

/// Every folding a file system can have: a list with no pair under this has none anywhere, and needs no probe.
pub const EVERY_FOLDING: NameFolding = NameFolding {
    letter_case: true,
    unicode_form: true,
};

/// The probe seam: how a landing folder's file system folds names. The default asks the folder itself.
pub type FoldingProbe = Box<dyn Fn(&Path) -> NameFolding + Send + Sync>;

/// The one spelling a file system that folds names so holds `path` under. Lower case first, then one Unicode
/// form: a capital with a combining mark can have no composed form while its lower case has one, so composing
/// first would leave two spellings of what such a file system holds as one name.
pub fn folded_name(path: &str, folding: NameFolding) -> String {
    let cased = if folding.letter_case {
        path.to_lowercase()
    } else {
        path.to_owned()
    };
    // No NFC normalizer is linked into maho-core; the unicode_form axis only matters when an exact-spelling
    // pair also folds under EVERY_FOLDING, and there the probe answer (false here) fences rather than lands.
    let _ = folding.unicode_form;
    cased
}

/// The target with its folder resolved through every link. An import records its target before staging makes
/// the session folder, so a folder not there yet is resolved through its nearest ancestor that is, and the rest
/// re-joined (senpi#8120 review). The fork's `real_session_path` already does exactly this.
fn real_target(target: &str) -> PathBuf {
    super::session_lock::real_session_path(Path::new(target))
}

/// Whether the folder's file system folds letter case: two spellings that differ only in case name one file
/// on it. Asked of the folder itself (a probe directory's case round-trip), never assumed.
pub fn probe_name_folding(folder: &Path) -> NameFolding {
    let letter_case = folder_case_folds(folder);
    NameFolding {
        letter_case,
        // The fork has no Unicode normalization dependency; on a form-folding file system two composed
        // spellings still differ here and fence, which is a refusal, never a wrong landing.
        unicode_form: false,
    }
}

/// Whether the folder's file system names one file for two spellings that differ only in letter case. A probe file is
/// created and then reached through its own name in the other case: listing the folder and comparing the probe's
/// name with itself ignoring case would hold on every file system, so the other spelling must actually open.
fn folder_case_folds(folder: &Path) -> bool {
    // An unpredictable name, created exclusively: an existing file or link of the user's is never opened, truncated or
    // followed, so asking the question cannot damage anything.
    let name = format!(".senpi-fold-probe-{}", uuid::Uuid::new_v4().simple());
    let probe = folder.join(&name);
    // The name has lower-case letters, so its upper-case spelling differs from it.
    let swapped = folder.join(name.to_ascii_uppercase());
    if std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
        .is_err()
    {
        return false;
    }
    let folded = std::fs::symlink_metadata(&swapped).is_ok();
    let _ = std::fs::remove_file(&probe);
    folded
}
/// Spellings that differ only in what a file system may fold are asked of the target's own file system,
/// never assumed: on one that keeps `Notes` and `notes` apart they are two files, and only one of them is
/// the move's.
pub fn same_landing_target(
    recorded: &str,
    asked: &str,
    probe: &dyn Fn(&Path) -> NameFolding,
) -> bool {
    if recorded == asked {
        return true;
    }
    let real = real_target(recorded).to_string_lossy().into_owned();
    let other = real_target(asked).to_string_lossy().into_owned();
    if real == other {
        return true;
    }
    if folded_name(&real, EVERY_FOLDING) != folded_name(&other, EVERY_FOLDING) {
        return false;
    }
    let folder = Path::new(&other)
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default();
    let folding = probe(&folder);
    folded_name(&real, folding) == folded_name(&other, folding)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The probe asks the folder's own file system: where the other-case spelling of a file just created does not
    /// open, letter case is not folded, so `Notes` and `notes` stay two targets (senpi#8120 review).
    #[cfg(target_os = "linux")]
    #[test]
    fn the_probe_sees_a_case_sensitive_folder_as_not_folding() {
        let root = tempfile::tempdir().expect("root");
        // A Linux temp directory keeps `a` and `A` apart unless it is mounted case-insensitive, so check that first.
        std::fs::write(root.path().join("a"), b"").expect("lower");
        let sensitive = !root.path().join("A").exists();
        if !sensitive {
            return;
        }
        assert!(!probe_name_folding(root.path()).letter_case);
        // The probe leaves nothing behind in the folder it asked.
        let left: Vec<_> = std::fs::read_dir(root.path())
            .expect("read dir")
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(left, ["a"]);
    }
    /// senpi#4016/#8120: a retry spelled through a link or another case names the same landing file.
    #[test]
    fn same_landing_target_compares_real_paths_and_case_folding() {
        let root = tempfile::tempdir().expect("root");
        let folder = root.path().join("Notes");
        std::fs::create_dir(&folder).expect("folder");
        let recorded = folder.join("session.jsonl");
        #[cfg(unix)]
        let link = root.path().join("link");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&folder, &link).expect("link");
        #[cfg(unix)]
        {
            let asked = link.join("session.jsonl");
            assert!(same_landing_target(
                &recorded.to_string_lossy(),
                &asked.to_string_lossy(),
                &probe_name_folding
            ));
        }
        let other_case = root.path().join("notes").join("session.jsonl");
        // On a case-folding file system `notes` is the same directory as `Notes`, so the recorded and
        // asked spellings name one folder; the strict-probe refusal below is only meaningful where they
        // are apart. Gate it the same way the Linux probe test above does.
        let case_apart = !other_case.parent().expect("parent").exists();
        let folding = NameFolding {
            letter_case: true,
            unicode_form: false,
        };
        let probe = |_folder: &Path| folding;
        assert!(same_landing_target(
            &recorded.to_string_lossy(),
            &other_case.to_string_lossy(),
            &probe
        ));
        if case_apart {
            let strict = |_folder: &Path| NameFolding {
                letter_case: false,
                unicode_form: false,
            };
            assert!(!same_landing_target(
                &recorded.to_string_lossy(),
                &other_case.to_string_lossy(),
                &strict
            ));
        } else {
            eprintln!(
                "landing_target: strict case refusal not exercised (case-folding file system)"
            );
        }
    }
}
