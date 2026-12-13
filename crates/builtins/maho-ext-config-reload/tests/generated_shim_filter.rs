use maho_ext_config_reload::generated_shim_filter::exclude_generated_extension_shims;
use std::fs;

/// The seed step's own shim for a natively linked default: the banner plus its single re-export.
fn seeded_shim(id: &str) -> String {
    format!(
        "{}export {{ default }} from \"builtin:{id}\";\n",
        maho_core::generated_shim_banner::generated_shim_banner()
    )
}

#[test]
fn generated_global_shim_is_dropped() {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir(root.path().join("extensions")).unwrap();
    let shim = root.path().join("extensions/diff.js");
    fs::write(&shim, seeded_shim("diff")).unwrap();
    assert!(exclude_generated_extension_shims(&[shim], root.path()).is_empty());
}

/// senpi test `2765-stale-generated-extension-shims.test.ts` (senpi#7625): the seed step writes only its own
/// re-export, so a banner file that re-exports a relative path is the person's own extension and stays watched.
#[test]
fn a_banner_file_with_a_relative_reexport_is_the_users_own_extension() {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir(root.path().join("extensions")).unwrap();
    let shim = root.path().join("extensions/diff.js");
    let relative = format!(
        "{}export {{ default }} from \"./my-diff.js\";\n",
        maho_core::generated_shim_banner::generated_shim_banner()
    );
    fs::write(&shim, &relative).unwrap();
    assert_eq!(
        exclude_generated_extension_shims(std::slice::from_ref(&shim), root.path()),
        [shim]
    );
    assert_eq!(
        fs::read_to_string(root.path().join("extensions/diff.js")).unwrap(),
        relative
    );
}
#[test]
fn user_extension_passes_through() {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir(root.path().join("extensions")).unwrap();
    let real = root.path().join("extensions/mine.js");
    fs::write(&real, "export default () => {};\n").unwrap();
    assert_eq!(
        exclude_generated_extension_shims(std::slice::from_ref(&real), root.path()),
        [real]
    );
}
#[test]
fn replaced_shim_is_watched_again() {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir(root.path().join("extensions")).unwrap();
    let replaced = root.path().join("extensions/tps.js");
    fs::write(&replaced, "export default () => {};\n").unwrap();
    assert_eq!(
        exclude_generated_extension_shims(std::slice::from_ref(&replaced), root.path()),
        [replaced]
    );
}
#[test]
fn a_removed_default_shim_is_dropped() {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir(root.path().join("extensions")).unwrap();
    let removed = root.path().join("extensions/files.js");
    assert!(
        exclude_generated_extension_shims(std::slice::from_ref(&removed), root.path()).is_empty()
    );
}
#[test]
fn a_removed_non_default_extension_is_still_watched() {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir(root.path().join("extensions")).unwrap();
    let removed = root.path().join("extensions/mine.js");
    assert_eq!(
        exclude_generated_extension_shims(std::slice::from_ref(&removed), root.path()),
        [removed]
    );
}
#[test]
fn an_existing_default_named_extension_still_passes_through() {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir(root.path().join("extensions")).unwrap();
    let mine = root.path().join("extensions/diff.js");
    fs::write(&mine, "export default () => {};\n").unwrap();
    assert_eq!(
        exclude_generated_extension_shims(std::slice::from_ref(&mine), root.path()),
        [mine]
    );
}
#[test]
fn paths_outside_extensions_are_never_dropped() {
    let root = tempfile::tempdir().unwrap();
    let settings = root.path().join("settings.json");
    fs::write(&settings, seeded_shim("diff")).unwrap();
    assert_eq!(
        exclude_generated_extension_shims(std::slice::from_ref(&settings), root.path()),
        [settings]
    );
}
#[test]
fn a_removed_default_shim_outside_extensions_is_never_dropped() {
    let root = tempfile::tempdir().unwrap();
    let stray = root.path().join("tps.js");
    assert_eq!(
        exclude_generated_extension_shims(std::slice::from_ref(&stray), root.path()),
        [stray]
    );
}
