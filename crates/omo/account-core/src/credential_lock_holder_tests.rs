//! `win32-process-image.ts` (omo#16863): only a live process's image names a lock holder, and
//! only the file name of that image does, never the path.

use super::*;

#[test]
fn only_a_live_image_names_the_holder() {
    let path = "C:\\fixtures\\테스트 helper.exe";
    let cases = [
        ("live", true, ImageWait::Running, Some("테스트 helper.exe")),
        ("exited during lookup", true, ImageWait::Exited, None),
        ("wait failed", true, ImageWait::Failed, None),
        ("image unavailable", false, ImageWait::Running, None),
    ];
    for (case, read, wait, expected) in cases {
        assert_eq!(
            live_image_name(read, wait, path).as_deref(),
            expected,
            "{case}"
        );
    }
}

#[test]
fn an_image_path_names_its_file_with_either_separator() {
    assert_eq!(
        image_basename("C:\\fixtures\\helper.exe").as_deref(),
        Some("helper.exe")
    );
    assert_eq!(
        image_basename("C:/fixtures/helper.exe").as_deref(),
        Some("helper.exe")
    );
    assert_eq!(image_basename("helper.exe").as_deref(), Some("helper.exe"));
    assert_eq!(
        image_basename("C:\\fixtures\\").as_deref(),
        Some("fixtures")
    );
}

#[test]
fn an_empty_image_path_names_nothing() {
    assert_eq!(image_basename(""), None);
    assert_eq!(image_basename("\\\\"), None);
    assert_eq!(live_image_name(true, ImageWait::Running, ""), None);
}

#[test]
fn the_wait_answer_reads_the_two_documented_codes() {
    assert_eq!(image_wait(258), ImageWait::Running);
    assert_eq!(image_wait(0), ImageWait::Exited);
    assert_eq!(image_wait(0xffff_ffff), ImageWait::Failed);
}

/// The idle process has no image to name; `OpenProcess` rejects pid 0, so the read is never
/// attempted for it. A `u32` pid cannot wrap the way a JavaScript number can.
#[cfg(target_os = "windows")]
#[test]
fn the_idle_process_names_nothing() {
    assert_eq!(windows_image_name(0), None);
}

#[cfg(target_os = "windows")]
#[test]
fn a_live_process_is_named_without_a_tasklist_launch() {
    let expected = std::env::current_exe()
        .expect("test binary path")
        .file_name()
        .expect("test binary file name")
        .to_string_lossy()
        .into_owned();
    let name = windows_image_name(std::process::id()).expect("this process is alive");
    // The image path the kernel keeps is the one the loader was given, so only its file name
    // is compared, and Windows paths are case-insensitive.
    assert!(!name.contains(['\\', '/']), "{name}");
    assert_eq!(name.to_lowercase(), expected.to_lowercase());
}
