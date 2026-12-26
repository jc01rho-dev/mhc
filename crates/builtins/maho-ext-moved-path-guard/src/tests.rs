use std::fs;
use std::io;
use std::net::{Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::Duration;

use serde_json::json;

#[cfg(unix)]
use crate::command_paths::is_own_stream;
use crate::network::{HostResolver, bound_here, without_lookup};
use crate::{MovedPathGuard, STOPPED, unless_stopped};

struct Fixture {
    _root: tempfile::TempDir,
    home: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().expect("root");
        let home = fs::canonicalize(root.path()).expect("real home");
        // A verbatim `\\?\` home keeps the runner's short name (`RUNNER~1`), which Windows refuses to
        // open under that prefix; the guard receives the home as spelled, without it.
        #[cfg(windows)]
        let home = match home.to_string_lossy().strip_prefix(r"\\?\") {
            Some(spelled) => PathBuf::from(spelled),
            None => home,
        };
        Self { _root: root, home }
    }

    /// A home whose `~/.t3` data the desktop moved to `~/.omo/desktop`.
    fn moved() -> Self {
        let fixture = Self::new();
        let (old, new) = (fixture.old(), fixture.new_root());
        private_dir(&old);
        private_dir(&new);
        breadcrumb(&old, &new, "home-a", &["userdata", "worktrees/project"]);
        marker(&new, "home-a");
        fixture
    }

    fn old(&self) -> PathBuf {
        self.home.join(".t3")
    }

    fn new_root(&self) -> PathBuf {
        self.home.join(".omo").join("desktop")
    }

    fn guard(&self) -> MovedPathGuard {
        MovedPathGuard::new(self.home.clone())
    }

    async fn bash(&self, guard: &MovedPathGuard, command: String) -> Option<String> {
        guard
            .check_call("bash", &json!({ "command": command }), &self.home)
            .await
    }

    fn moved_to(&self, rest: &str) -> String {
        format!("Use {}.", under(self.new_root(), rest).display())
    }
}

/// The breadcrumb at `root` for the folders `moved` to `moved_to`.
fn breadcrumb(root: &Path, moved_to: &Path, home_id: &str, moved: &[&str]) {
    private_file(
        &root.join("omo-desktop-moved.json"),
        &json!({
            "kind": "omo-desktop-moved", "schemaVersion": 1, "homeId": home_id,
            "movedTo": moved_to, "moved": moved,
        })
        .to_string(),
    );
}

/// The ownership marker of the data home at `home`.
fn marker(home: &Path, home_id: &str) {
    private_file(
        &home.join("omo-desktop-home.json"),
        &json!({
            "kind": "omo-desktop-data-home", "schemaVersion": 1, "appId": "com.omo.desktop",
            "homeId": home_id,
        })
        .to_string(),
    );
}

/// `root` joined name by name: a `/` inside a `\\?\` path, as the real home is spelled on Windows, is no
/// separator there.
fn under(root: PathBuf, names: &str) -> PathBuf {
    names.split('/').fold(root, |path, name| path.join(name))
}

fn private_dir(path: &Path) {
    fs::create_dir_all(path).expect("directory");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).expect("mode");
    }
}

fn private_file(path: &Path, text: &str) {
    fs::write(path, text).expect("file");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).expect("mode");
    }
}

#[tokio::test]
async fn file_tools_refuse_writes_and_missing_reads_below_a_moved_folder() {
    let fixture = Fixture::moved();
    let guard = fixture.guard();
    let gone = under(fixture.old(), "userdata/db");
    let read = guard.check_path(&gone, false).await.expect("refused");
    assert!(read.ends_with(&fixture.moved_to("userdata/db")), "{read}");
    private_dir(&fixture.old().join("userdata"));
    private_file(&gone, "old");
    assert_eq!(guard.check_path(&gone, false).await, None);
    assert!(guard.check_path(&gone, true).await.is_some());
    private_dir(&under(fixture.old(), "worktrees/project/.git"));
    let reused = under(fixture.old(), "worktrees/project/src");
    assert_eq!(guard.check_path(&reused, true).await, None);
}

#[tokio::test]
async fn a_breadcrumb_moves_nothing_unless_its_home_is_proven() {
    let outside = Fixture::new();
    for case in [
        "no marker",
        "other home",
        "outside the home",
        "inside the old root",
    ] {
        let fixture = Fixture::moved();
        let guard = fixture.guard();
        let gone = under(fixture.old(), "userdata/db");
        assert!(guard.check_path(&gone, true).await.is_some(), "{case}");
        match case {
            "no marker" => {
                fs::remove_file(fixture.new_root().join("omo-desktop-home.json")).expect("marker");
            }
            "other home" => marker(&fixture.new_root(), "home-b"),
            _ => {
                let moved_to = if case == "outside the home" {
                    outside.home.join("desktop")
                } else {
                    fixture.old().join("desktop")
                };
                private_dir(&moved_to);
                marker(&moved_to, "home-a");
                breadcrumb(&fixture.old(), &moved_to, "home-a", &["userdata"]);
            }
        }
        assert_eq!(guard.check_path(&gone, true).await, None, "{case}");
    }
}

#[tokio::test]
async fn a_breadcrumb_that_lists_nothing_leaves_network_paths_alone() {
    let fixture = Fixture::moved();
    breadcrumb(&fixture.old(), &fixture.new_root(), "home-a", &[]);
    let mut guard = fixture.guard();
    guard.windows = true;
    guard.hosts = another_server;
    let reason = fixture
        .bash(&guard, "cat //localhost/share/x".to_owned())
        .await;
    assert_eq!(reason, None);
}

#[cfg(unix)]
#[tokio::test]
async fn a_breadcrumb_others_can_write_or_that_is_a_link_is_ignored() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let fixture = Fixture::moved();
    let guard = fixture.guard();
    let gone = under(fixture.old(), "userdata/db");
    let file = fixture.old().join("omo-desktop-moved.json");
    fs::set_permissions(&file, fs::Permissions::from_mode(0o620)).expect("mode");
    assert_eq!(guard.check_path(&gone, true).await, None);
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).expect("mode");
    assert!(guard.check_path(&gone, true).await.is_some());
    let real = fixture.home.join("breadcrumb.json");
    fs::rename(&file, &real).expect("moved away");
    symlink(&real, &file).expect("link");
    assert_eq!(guard.check_path(&gone, true).await, None);
}

#[tokio::test]
async fn a_folder_that_moved_twice_is_followed_to_the_end() {
    let fixture = Fixture::moved();
    let guard = fixture.guard();
    let last = fixture.home.join("third");
    private_dir(&last);
    marker(&last, "home-b");
    breadcrumb(&fixture.new_root(), &last, "home-b", &["userdata"]);
    let gone = under(fixture.old(), "userdata/db");
    let reason = guard.check_path(&gone, true).await.expect("refused");
    let expected = format!("Use {}.", under(last, "userdata/db").display());
    assert!(reason.ends_with(&expected), "{reason}");
}

#[tokio::test]
async fn image_tools_are_judged_for_what_they_write_and_miss() {
    let fixture = Fixture::moved();
    let guard = fixture.guard();
    let kept = under(fixture.old(), "userdata/kept");
    private_dir(&fixture.old().join("userdata"));
    private_file(&kept, "old");
    let gone = under(fixture.old(), "userdata/gone");
    for (tool, input, refused) in [
        ("generate_image", json!({ "output_path": kept }), true),
        (
            "generate_image",
            json!({ "reference_image_paths": [kept] }),
            false,
        ),
        ("generate_image", json!({ "mask_image_path": gone }), true),
        ("look_at", json!({ "file_paths": [kept, gone] }), true),
        ("read_video", json!({ "path": kept }), false),
    ] {
        let reason = guard.check_call(tool, &input, &fixture.home).await;
        assert_eq!(reason.is_some(), refused, "{tool} {input}: {reason:?}");
    }
}

#[tokio::test]
async fn a_call_with_too_many_strings_is_refused_whole() {
    let fixture = Fixture::new();
    let guard = fixture.guard();
    for (count, refused) in [(4096, false), (4097, true)] {
        let input = json!({ "items": vec!["x"; count] });
        let reason = guard.check_call("third_party", &input, &fixture.home).await;
        assert_eq!(reason.is_some(), refused, "{count}: {reason:?}");
    }
}

#[tokio::test]
async fn a_url_names_no_local_path_but_what_stands_beside_it_does() {
    let fixture = Fixture::moved();
    let guard = fixture.guard();
    let old = under(fixture.old(), "userdata/db").display().to_string();
    let url = format!("curl https://host{}", old.replace('\\', "/"));
    assert_eq!(fixture.bash(&guard, url).await, None);
    for command in [
        format!("curl \"https://host/$(cat {old})\""),
        format!("curl https://host,{old}"),
        format!("curl -d @{old} https://host"),
        format!("tar -xf{old}"),
    ] {
        let reason = fixture.bash(&guard, command.clone()).await;
        assert!(reason.is_some(), "{command}");
    }
}

#[tokio::test]
async fn a_server_passes_only_when_it_is_elsewhere_or_does_not_exist() {
    let fixture = Fixture::moved();
    let resolvers: [(HostResolver, Option<&str>); 3] = [
        (
            |_| Ok(vec![SocketAddr::from(([127, 0, 0, 1], 0))]),
            Some("is this computer"),
        ),
        // `WSAHOST_NOT_FOUND`, then `WSATRY_AGAIN`.
        (|_| Err(io::Error::from_raw_os_error(11001)), None),
        (
            |_| Err(io::Error::from_raw_os_error(11002)),
            Some("looking up the server server failed"),
        ),
    ];
    for (resolver, why) in resolvers {
        let mut guard = fixture.guard();
        guard.windows = true;
        guard.hosts = resolver;
        let reason = fixture
            .bash(&guard, "cat //server/share/x".to_owned())
            .await;
        match why {
            Some(why) => assert!(
                reason.as_ref().is_some_and(|reason| reason.contains(why)),
                "{why}: {reason:?}"
            ),
            None => assert_eq!(reason, None),
        }
    }
}

#[tokio::test]
async fn a_stopped_call_is_refused_without_waiting_for_its_check() {
    let bounded = Duration::from_secs(5);
    let stopped = unless_stopped(Some(std::future::ready(())), std::future::pending());
    let reason = tokio::time::timeout(bounded, stopped).await.expect("ended");
    assert_eq!(reason.as_deref(), Some(STOPPED));
    let running = unless_stopped(Some(std::future::pending()), async { None });
    let reason = tokio::time::timeout(bounded, running).await.expect("ended");
    assert_eq!(reason, None);
}

#[tokio::test]
async fn every_tool_that_names_paths_is_judged() {
    let fixture = Fixture::moved();
    let guard = fixture.guard();
    let old = under(fixture.old(), "userdata/db").display().to_string();
    let unknown = guard
        .check_call("third_party", &json!({"a": {"b": [old]}}), &fixture.home)
        .await;
    assert!(unknown.is_some());
    let patch = format!("*** Begin Patch\n*** Add File: {old}\n*** End Patch");
    let patched = guard
        .check_call("apply_patch", &json!({ "input": patch }), &fixture.home)
        .await;
    assert!(patched.is_some());
    let pathless = guard
        .check_call("web_search", &json!({ "query": old }), &fixture.home)
        .await;
    assert_eq!(pathless, None);
}

#[tokio::test]
async fn quotes_in_two_arguments_do_not_hide_a_path_between_them() {
    let fixture = Fixture::moved();
    let guard = fixture.guard();
    let input = json!({ "a": "it's ok", "b": ".t3/userdata/db", "c": "that's fine" });
    let reason = guard.check_call("third_party", &input, &fixture.home).await;
    assert!(reason.is_some());
}

#[cfg(unix)]
#[tokio::test]
async fn links_are_followed_before_and_across_a_dot_dot() {
    use std::os::unix::fs::symlink;
    let fixture = Fixture::moved();
    let guard = fixture.guard();
    private_dir(&fixture.old().join("userdata/sub"));
    private_dir(&fixture.home.join("work"));
    symlink(fixture.old().join("userdata"), fixture.home.join("alias")).expect("alias");
    symlink(
        fixture.old().join("userdata/sub"),
        fixture.home.join("work/link"),
    )
    .expect("link");
    // A `..` right below the root must not hide the link and the `..` after it.
    let above_root = format!("cat /..{}/work/link/../db", fixture.home.display());
    for command in [
        "rm ~/alias/db".to_owned(),
        "cat ~/work/link/../db".to_owned(),
        above_root,
    ] {
        let reason = fixture.bash(&guard, command.clone()).await;
        let reason = reason.expect(&command);
        assert!(
            reason.ends_with(&fixture.moved_to("userdata/db")),
            "{reason}"
        );
    }
}

#[tokio::test]
async fn a_lookup_that_does_not_answer_refuses_the_call() {
    let fixture = Fixture::new();
    let (release, held) = mpsc::channel::<()>();
    let held = Mutex::new(held);
    let mut guard = fixture.guard();
    guard.lookups.deadline = Duration::from_secs(1);
    guard.lookups.before = Some(Arc::new(move |path: &Path| {
        if path.ends_with("wedged") {
            // Held until the test drops the sender.
            let _released = held.lock().unwrap_or_else(PoisonError::into_inner).recv();
        }
    }));
    let reason = fixture.bash(&guard, "cat ~/wedged".to_owned()).await;
    let reason = reason.expect("refused");
    assert!(
        reason.contains("did not finish within 1 seconds"),
        "{reason}"
    );
    assert_eq!(fixture.bash(&guard, "cat ~/other".to_owned()).await, None);
    drop(release);
}

#[tokio::test]
async fn a_finished_lookup_does_not_forget_a_hanging_one_of_the_same_path() {
    let (release, held) = mpsc::channel::<()>();
    let held = Mutex::new(held);
    let (entered, mut first_entered) = tokio::sync::mpsc::unbounded_channel();
    let started = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&started);
    let mut guard = Fixture::new().guard();
    guard.lookups.deadline = Duration::from_secs(1);
    guard.lookups.before = Some(Arc::new(move |_: &Path| {
        if count.fetch_add(1, Ordering::SeqCst) == 0 {
            entered.send(()).ok();
            // Held until the test drops the sender.
            let _released = held.lock().unwrap_or_else(PoisonError::into_inner).recv();
        }
    }));
    let path = Path::new("wedged");
    let (hanging, quick) = tokio::join!(guard.lookups.ask(path, |_| Ok(())), async {
        first_entered.recv().await;
        guard.lookups.ask(path, |_| Ok(())).await
    });
    assert!(hanging.is_err());
    assert!(quick.is_ok());
    assert!(guard.lookups.ask(path, |_| Ok(())).await.is_err());
    assert_eq!(started.load(Ordering::SeqCst), 2);
    drop(release);
}

#[tokio::test]
async fn a_lookup_that_panics_is_not_left_in_flight() {
    let guard = Fixture::new().guard();
    let path = Path::new("broken");
    let answer = guard
        .lookups
        .ask(path, |_| -> io::Result<()> { panic!("broken lookup") })
        .await;
    assert!(answer.is_err());
    assert!(!guard.lookups.is_waiting_for(path));
}

#[cfg(unix)]
#[tokio::test]
async fn a_name_length_probe_that_does_not_answer_refuses_the_path() {
    let fixture = Fixture::new();
    let (release, held) = mpsc::channel::<()>();
    let held = Mutex::new(held);
    let mut guard = fixture.guard();
    guard.lookups.deadline = Duration::from_secs(1);
    guard.lookups.before = Some(Arc::new(move |path: &Path| {
        // Only the probes that measure the name alone are spelled with `/./`.
        if path.to_string_lossy().contains("/./") {
            // Held until the test drops the sender.
            let _released = held.lock().unwrap_or_else(PoisonError::into_inner).recv();
        }
    }));
    let long = fixture.home.join("n".repeat(600)).join("x");
    let reason = guard.check_path(&long, true).await.expect("refused");
    assert!(
        reason.contains("did not finish within 1 seconds"),
        "{reason}"
    );
    drop(release);
}

#[tokio::test]
async fn long_quoted_text_is_not_refused_but_a_long_moved_path_is() {
    let fixture = Fixture::moved();
    let guard = fixture.guard();
    let long = "y".repeat(5000);
    let text = format!(
        "git commit -m \"feat/{long}\" && echo '{}'",
        "a/".repeat(5000)
    );
    assert_eq!(fixture.bash(&guard, text).await, None);
    let moved = under(fixture.old(), "userdata").join(&long);
    let moved = format!("echo \"{}\"", moved.display());
    let reason = fixture.bash(&guard, moved).await.expect("refused");
    assert!(reason.starts_with("This folder moved to "), "{reason}");
}

#[tokio::test]
async fn the_number_of_paths_does_not_refuse_a_call() {
    let fixture = Fixture::moved();
    let guard = fixture.guard();
    let many = (0..200)
        .map(|index| format!("~/work/{index}"))
        .collect::<Vec<_>>()
        .join(" ");
    assert_eq!(fixture.bash(&guard, format!("cat {many}")).await, None);
    let last = fixture.bash(&guard, format!("cat {many} ~/.t3/userdata/db"));
    assert!(last.await.is_some());
}

#[tokio::test]
async fn a_moved_path_next_to_a_colon_or_a_bracket_is_refused() {
    let fixture = Fixture::moved();
    let guard = fixture.guard();
    let old = fixture.old().join("userdata").display().to_string();
    for command in [
        "PATH=/usr/bin:~/.t3/userdata/db env".to_owned(),
        format!("docker run -v /tmp:{old} image"),
        format!("docker run -v {old}:/data image"),
        "docker run -v .t3/userdata:/data image".to_owned(),
        format!("python -c \"os.listdir(['{old}'][0])\""),
    ] {
        let reason = fixture.bash(&guard, command.clone()).await;
        assert!(reason.is_some(), "{command}");
    }
}

#[tokio::test]
async fn a_url_in_nested_quotes_does_not_hide_the_path_after_it() {
    let fixture = Fixture::moved();
    let guard = fixture.guard();
    let old = under(fixture.old(), "userdata/db").display().to_string();
    for command in [
        format!("python -c \"u='https://x';open('{old}','w')\""),
        format!("echo '{{\"url\":\"https://x\",\"path\":\"{old}\"}}'"),
    ] {
        let reason = fixture.bash(&guard, command.clone()).await;
        assert!(reason.is_some(), "{command}");
    }
}

#[tokio::test]
async fn a_bare_cd_and_cd_options_are_followed() {
    let fixture = Fixture::moved();
    let guard = fixture.guard();
    let elsewhere = fixture.home.join("work");
    for command in [
        "cd && rm -rf .t3/userdata/db",
        "cd -- ~/.t3 && cat userdata/db",
        "cd -P ~/.t3 && cat userdata/db",
        "cd -L -- ~/.t3; cat userdata/db",
    ] {
        let reason = guard
            .check_call("bash", &json!({ "command": command }), &elsewhere)
            .await;
        assert!(reason.is_some(), "{command}");
    }
}

#[tokio::test]
async fn on_windows_a_bare_cd_may_also_stay_where_it_was() {
    let fixture = Fixture::moved();
    let mut guard = fixture.guard();
    guard.windows = true;
    let command = json!({ "command": "cd && cat userdata/db" });
    let reason = guard.check_call("bash", &command, &fixture.old()).await;
    assert!(reason.is_some());
}

#[cfg(unix)]
#[tokio::test]
async fn own_standard_streams_are_not_looked_up() {
    let fixture = Fixture::new();
    let looked = Arc::new(Mutex::new(Vec::new()));
    let mut guard = fixture.guard();
    let seen = Arc::clone(&looked);
    guard.lookups.before = Some(Arc::new(move |path: &Path| {
        seen.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(path.to_path_buf());
    }));
    let command = "cat /dev/stdin >/dev/stdout 2>/dev/stderr 3</dev/fd/3".to_owned();
    assert_eq!(fixture.bash(&guard, command).await, None);
    let looked = looked.lock().unwrap_or_else(PoisonError::into_inner);
    assert!(
        looked.iter().all(|path| !path.starts_with("/dev")),
        "{looked:?}"
    );
    assert!(!is_own_stream(Path::new("/dev/stdin/x")));
    assert!(!is_own_stream(Path::new("/dev/../dev/stdin")));
}

fn another_server(_host: &str) -> io::Result<Vec<SocketAddr>> {
    Ok(vec![SocketAddr::from(([203, 0, 113, 5], 0))])
}

#[test]
fn only_an_unavailable_address_is_another_computers() {
    assert!(bound_here(Ok(())).is_ok_and(|here| here));
    let unavailable = io::Error::from(io::ErrorKind::AddrNotAvailable);
    assert!(bound_here(Err(unavailable)).is_ok_and(|here| !here));
    for kind in [
        io::ErrorKind::PermissionDenied,
        io::ErrorKind::InvalidInput,
        io::ErrorKind::Other,
    ] {
        assert!(bound_here(Err(io::Error::from(kind))).is_err(), "{kind:?}");
    }
}

#[test]
fn an_ipv6_literal_name_keeps_its_zone() {
    let found = without_lookup("fe80--1s4.ipv6-literal.net").expect("literal");
    let [SocketAddr::V6(address)] = found.as_slice() else {
        panic!("{found:?}");
    };
    assert_eq!(address.scope_id(), 4);
    assert_eq!(
        *address.ip(),
        "fe80::1".parse::<Ipv6Addr>().expect("address")
    );
}

/// Binding a link-local address without its zone is an invalid argument there, which answers nothing.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_server_whose_address_cannot_be_judged_is_refused() {
    let fixture = Fixture::moved();
    let mut guard = fixture.guard();
    guard.windows = true;
    guard.hosts = |_| {
        Ok(vec![SocketAddr::from((
            Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1),
            0,
        ))])
    };
    let reason = fixture
        .bash(&guard, "cat //server/share/x".to_owned())
        .await;
    let reason = reason.expect("refused");
    assert!(reason.contains("server server"), "{reason}");
}

#[tokio::test]
async fn network_paths_back_to_this_computer_are_refused_only_after_a_move() {
    for (fixture, moved) in [(Fixture::new(), false), (Fixture::moved(), true)] {
        let mut guard = fixture.guard();
        guard.windows = true;
        guard.hosts = another_server;
        for path in [
            "//localhost/share/x",
            "//server/C$/x",
            "//?/UNC/server/share",
            "//?/GLOBALROOT/Device/Mup/localhost/share/x",
            "//?/Volume{01234567-89ab-cdef-0123-456789abcdef}/x",
            "//?//UNC/localhost/share/x",
        ] {
            // Synthetic NT device paths only reach the parser when Windows is simulated; on Windows
            // itself the OS rejects them before the guard can judge them.
            if cfg!(windows) && path.starts_with("//?/") {
                continue;
            }
            let reason = fixture.bash(&guard, format!("cat {path}")).await;
            assert_eq!(reason.is_some(), moved, "{path}: {reason:?}");
        }
        for command in [
            r#"powershell -c "Get-Content \\localhost\share\x""#,
            r#"cmd /c "type \\.\C:\Users\alice\.t3\userdata\db""#,
            r#"python -c "read(r'\\server\C$\x')""#,
        ] {
            let reason = fixture.bash(&guard, command.to_owned()).await;
            assert_eq!(reason.is_some(), moved, "{command}: {reason:?}");
        }
        let mut other_commands = vec!["cat //server/share/x"];
        // Windows treats the backslash-heavy regex argument as a path-shaped candidate that cannot
        // be stat-ed, so this shell-quoting case is only meaningful where backslash is not a separator.
        if !cfg!(windows) {
            other_commands.push(r"grep '\\s*\\w' notes");
        }
        other_commands.push(r#"cmd /c "type \\?\C:\Users\alice\notes""#);
        for command in other_commands {
            let other = fixture.bash(&guard, command.to_owned()).await;
            assert_eq!(other, None, "{command}");
        }
    }
}
