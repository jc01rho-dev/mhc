use serde_json::Value;
use std::{
    collections::BTreeMap,
    fs,
    path::{Component, Path, PathBuf},
};
#[derive(Debug, thiserror::Error)]
#[error("{reason}: {detail}")]
pub struct HostLaunchSpecError {
    pub reason: &'static str,
    pub detail: String,
}
fn refusal(reason: &'static str, detail: impl Into<String>) -> HostLaunchSpecError {
    HostLaunchSpecError {
        reason,
        detail: detail.into(),
    }
}
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HostLifecyclePolicyInput {
    pub idle_exit_ms: Option<f64>,
    pub cold_start: Option<String>,
}
#[derive(Debug, Clone, PartialEq)]
pub struct HostLaunchSpec {
    pub session_runtime: String,
    pub extensions: Vec<String>,
    /// senpi#8586: the host runs `--no-extensions`, so its sessions load `extensions` and nothing discovered.
    pub no_extensions: bool,
    pub tunables: HostLifecyclePolicyInput,
    pub env: BTreeMap<String, String>,
}
#[derive(Debug, Default, PartialEq)]
pub struct ResolvedHostLaunchSpec {
    pub host_args: Vec<String>,
    pub policy: HostLifecyclePolicyInput,
    pub env: BTreeMap<String, String>,
}
/// senpi `HostLaunchSpecCore`: the launch-profile core a spec names; `multi_session` is always true, a spec that
/// says otherwise is refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostLaunchSpecCore {
    pub session_runtime: String,
    pub multi_session: bool,
    pub extensions: Vec<String>,
    pub no_extensions: bool,
}
impl HostLaunchSpec {
    pub fn core(&self) -> HostLaunchSpecCore {
        HostLaunchSpecCore {
            session_runtime: self.session_runtime.clone(),
            multi_session: true,
            extensions: self.extensions.clone(),
            no_extensions: self.no_extensions,
        }
    }
}
/// senpi `taskHostLaunchSpec` (senpi#8586): the spec a TASK host runs, the shipped spec without extension discovery. A
/// task host serves task children only, so a child on it loads only the spec's extensions, exactly as an in-process
/// or per-child RPC child does. The shipped file itself stays discovering, because `mhc host ensure` and Desktop
/// thread hosts serve user sessions from it.
pub fn task_host_launch_spec(spec: &HostLaunchSpec) -> HostLaunchSpec {
    HostLaunchSpec {
        no_extensions: true,
        ..spec.clone()
    }
}
/// senpi `HostLaunchSpecRefusal`: every `reason` a [`HostLaunchSpecError`] carries.
pub const HOST_LAUNCH_SPEC_REFUSALS: [&str; 6] = [
    "launch_spec_unreadable",
    "launch_spec_invalid",
    "launch_spec_insecure",
    "launch_spec_path_escape",
    "launch_spec_env_denied",
    "launch_spec_missing_extension",
];
/// senpi `DEFAULT_HOST_LAUNCH_SPEC`: no host args, no policy, no env.
pub fn default_host_launch_spec() -> ResolvedHostLaunchSpec {
    ResolvedHostLaunchSpec::default()
}
pub fn parse_host_launch_spec(text: &str) -> Result<HostLaunchSpec, HostLaunchSpecError> {
    let value: Value = serde_json::from_str(text)
        .map_err(|error| refusal("launch_spec_invalid", error.to_string()))?;
    let object = value
        .as_object()
        .ok_or_else(|| refusal("launch_spec_invalid", "the spec is not a JSON object"))?;
    if object.get("spec_version").and_then(Value::as_f64) != Some(1.) {
        return Err(refusal("launch_spec_invalid", "unsupported spec_version"));
    }
    let core = object
        .get("core")
        .and_then(Value::as_object)
        .ok_or_else(|| refusal("launch_spec_invalid", "core must be an object"))?;
    let runtime = core
        .get("session_runtime")
        .and_then(Value::as_str)
        .filter(|v| matches!(*v, "in-process" | "worker"))
        .ok_or_else(|| {
            refusal(
                "launch_spec_invalid",
                "core.session_runtime must be in-process or worker",
            )
        })?;
    if core.get("multi_session") != Some(&Value::Bool(true)) {
        return Err(refusal(
            "launch_spec_invalid",
            "core.multi_session must be true",
        ));
    }
    let extensions = core
        .get("extensions")
        .and_then(Value::as_array)
        .and_then(|entries| {
            entries
                .iter()
                .map(|v| v.as_str().map(str::to_owned))
                .collect::<Option<Vec<_>>>()
        })
        .ok_or_else(|| {
            refusal(
                "launch_spec_invalid",
                "core.extensions must be an array of strings",
            )
        })?;
    // senpi#8586: `no_extensions` is the literal `true` or absent; anything else is refused.
    let no_extensions = match core.get("no_extensions") {
        None => false,
        Some(Value::Bool(true)) => true,
        Some(_) => {
            return Err(refusal(
                "launch_spec_invalid",
                "core.no_extensions must be true when set",
            ));
        }
    };
    let mut tunables = HostLifecyclePolicyInput::default();
    if let Some(fields) = object.get("tunables").and_then(Value::as_object) {
        tunables.idle_exit_ms = fields
            .get("idleExitMs")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v > 0.);
        tunables.cold_start = fields
            .get("coldStart")
            .and_then(Value::as_str)
            .filter(|v| matches!(*v, "transient" | "persistent"))
            .map(str::to_owned);
    }
    let mut env = BTreeMap::new();
    if let Some(fields) = object.get("env").and_then(Value::as_object) {
        for (name, value) in fields {
            let value = value.as_str().ok_or_else(|| {
                refusal(
                    "launch_spec_invalid",
                    format!("env.{name} must be a string"),
                )
            })?;
            env.insert(name.clone(), value.into());
        }
    }
    Ok(HostLaunchSpec {
        session_runtime: runtime.into(),
        extensions,
        no_extensions,
        tunables,
        env,
    })
}
fn normalize(path: &Path) -> PathBuf {
    let mut result = PathBuf::new();
    for part in path.components() {
        match part {
            Component::ParentDir => {
                result.pop();
            }
            Component::CurDir => {}
            _ => result.push(part.as_os_str()),
        }
    }
    result
}
fn escapes(root: &Path, target: &Path) -> bool {
    target.strip_prefix(root).is_err()
        || target
            .strip_prefix(root)
            .ok()
            .and_then(|step| step.components().next())
            .is_some_and(|part| part.as_os_str().to_string_lossy().starts_with(".."))
}
pub fn load_host_launch_spec(
    path: &Path,
    platform: &str,
) -> Result<ResolvedHostLaunchSpec, HostLaunchSpecError> {
    let absolute = normalize(&if path.is_absolute() {
        path.into()
    } else {
        std::env::current_dir()
            .map_err(|error| refusal("launch_spec_unreadable", error.to_string()))?
            .join(path)
    });
    if platform != "win32" {
        #[cfg(unix)]
        {
            let stats = fs::metadata(&absolute)
                .map_err(|error| refusal("launch_spec_unreadable", error.to_string()))?;
            use std::os::unix::fs::MetadataExt;
            let uid = rustix::process::getuid().as_raw();
            if stats.uid() != uid {
                return Err(refusal(
                    "launch_spec_insecure",
                    format!(
                        "{} is owned by uid {}, not {uid}",
                        absolute.display(),
                        stats.uid()
                    ),
                ));
            }
            if stats.mode() & 0o022 != 0 {
                return Err(refusal(
                    "launch_spec_insecure",
                    format!(
                        "{} is group/world writable (mode {:o})",
                        absolute.display(),
                        stats.mode() & 0o777
                    ),
                ));
            }
        }
    }
    let text = fs::read_to_string(&absolute)
        .map_err(|error| refusal("launch_spec_unreadable", error.to_string()))?;
    let spec = parse_host_launch_spec(&text)?;
    for name in spec.env.keys() {
        let allowed = ["SENPI_", "OMO_", "PI_"].iter().any(|prefix| {
            name.strip_prefix(prefix).is_some_and(|suffix| {
                !suffix.is_empty()
                    && suffix
                        .bytes()
                        .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == b'_')
            })
        });
        if !allowed {
            return Err(refusal(
                "launch_spec_env_denied",
                format!("{name} is outside ^(SENPI|OMO|PI)_[A-Z0-9_]+$"),
            ));
        }
    }
    let root = absolute.parent().unwrap_or(Path::new("/"));
    let root_real = fs::canonicalize(root).unwrap_or_else(|_| root.into());
    let no_extensions = spec.no_extensions;
    let mut host_args = vec!["--session-runtime".into(), spec.session_runtime];
    for entry in spec.extensions {
        let target = normalize(&root.join(&entry));
        if escapes(root, &target) {
            return Err(refusal(
                "launch_spec_path_escape",
                format!("{entry} resolves outside {}", root.display()),
            ));
        }
        let real = fs::canonicalize(&target).map_err(|_| {
            refusal(
                "launch_spec_missing_extension",
                format!("{} does not exist", target.display()),
            )
        })?;
        if escapes(&root_real, &real) {
            return Err(refusal(
                "launch_spec_path_escape",
                format!("{entry} links outside {}", root.display()),
            ));
        }
        host_args.push("--extension".into());
        host_args.push(real.to_string_lossy().into_owned());
    }
    if no_extensions {
        host_args.push("--no-extensions".into());
    }
    Ok(ResolvedHostLaunchSpec {
        host_args,
        policy: spec.tunables,
        env: spec.env,
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    fn spec(extensions: Value) -> Value {
        serde_json::json!({"spec_version":1,"core":{"session_runtime":"in-process","multi_session":true,"extensions":extensions}})
    }
    #[test]
    fn keeps_core_tunables_and_env() {
        let mut value = spec(serde_json::json!(["a.js"]));
        value["tunables"] = serde_json::json!({"idleExitMs":1000,"coldStart":"persistent"});
        value["env"] = serde_json::json!({"SENPI_X":"1"});
        let parsed = parse_host_launch_spec(&value.to_string()).unwrap();
        assert_eq!(parsed.extensions, vec!["a.js"]);
        assert_eq!(parsed.tunables.idle_exit_ms, Some(1000.));
        assert_eq!(parsed.env["SENPI_X"], "1");
    }
    /// senpi#8586: `core.no_extensions` is the literal `true` or absent, and launches the host with `--no-extensions`.
    #[test]
    fn no_extensions_is_accepted_only_as_true_and_appends_the_flag() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let extension = root.join("probe.js");
        fs::write(&extension, "").unwrap();
        let mut value = spec(serde_json::json!(["probe.js"]));
        value["core"]["no_extensions"] = serde_json::json!(true);
        let parsed = parse_host_launch_spec(&value.to_string()).unwrap();
        assert!(parsed.no_extensions);
        assert!(parsed.core().no_extensions);
        let discovering =
            parse_host_launch_spec(&spec(serde_json::json!(["probe.js"])).to_string()).unwrap();
        assert!(!discovering.no_extensions);
        assert!(task_host_launch_spec(&discovering).no_extensions);
        let path = root.join("launch.json");
        write(&path, &value);
        assert_eq!(
            load_host_launch_spec(&path, "linux").unwrap().host_args,
            vec![
                "--session-runtime",
                "in-process",
                "--extension",
                extension.to_str().unwrap(),
                "--no-extensions"
            ]
        );
        for invalid in [serde_json::json!(false), serde_json::json!("true")] {
            let mut refused = spec(serde_json::json!([]));
            refused["core"]["no_extensions"] = invalid;
            assert_eq!(
                parse_host_launch_spec(&refused.to_string())
                    .unwrap_err()
                    .reason,
                "launch_spec_invalid"
            );
        }
    }
    #[test]
    fn rejects_invalid_documents() {
        let base = spec(serde_json::json!([]));
        let mut cases = vec![
            Value::Null,
            serde_json::json!({"spec_version":2,"core":base["core"]}),
            serde_json::json!({"spec_version":1,"core":"in-process"}),
            spec(serde_json::json!([7])),
        ];
        for (key, value) in [
            ("session_runtime", serde_json::json!("threads")),
            ("multi_session", serde_json::json!(false)),
        ] {
            let mut document = base.clone();
            document["core"][key] = value;
            cases.push(document);
        }
        let mut document = base;
        document["env"] = serde_json::json!({"SENPI_X":7});
        cases.push(document);
        for case in cases {
            assert_eq!(
                parse_host_launch_spec(&case.to_string())
                    .unwrap_err()
                    .reason,
                "launch_spec_invalid"
            );
        }
        assert_eq!(
            parse_host_launch_spec("not json").unwrap_err().reason,
            "launch_spec_invalid"
        );
    }
    fn write(path: &Path, value: &Value) {
        use std::io::Write;
        let mut options = fs::OpenOptions::new();
        options.create(true).truncate(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(path).unwrap();
        write!(file, "{value}").unwrap();
    }
    #[test]
    fn absolute_extension_args_and_symlink_escape() {
        let temp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let extension = root.join("probe.js");
        fs::write(&extension, "").unwrap();
        let path = root.join("launch.json");
        write(&path, &spec(serde_json::json!(["probe.js"])));
        assert_eq!(
            load_host_launch_spec(&path, "linux").unwrap().host_args,
            vec![
                "--session-runtime",
                "in-process",
                "--extension",
                extension.to_str().unwrap()
            ]
        );
        fs::remove_file(&extension).unwrap();
        fs::write(outside.path().join("evil.js"), "").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(outside.path().join("evil.js"), extension).unwrap();
        #[cfg(not(unix))]
        fs::copy(outside.path().join("evil.js"), &extension).unwrap();
        if cfg!(unix) {
            assert_eq!(
                load_host_launch_spec(&path, "linux").unwrap_err().reason,
                "launch_spec_path_escape"
            );
        }
    }
    #[cfg(unix)]
    #[test]
    fn rejects_permissions_missing_extension_and_env_denial() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("launch.json");
        write(&path, &spec(serde_json::json!(["missing.js"])));
        assert_eq!(
            load_host_launch_spec(&path, "linux").unwrap_err().reason,
            "launch_spec_missing_extension"
        );
        let mut value = spec(serde_json::json!([]));
        value["env"] = serde_json::json!({"PATH":"/bin"});
        write(&path, &value);
        assert_eq!(
            load_host_launch_spec(&path, "linux").unwrap_err().reason,
            "launch_spec_env_denied"
        );
        fs::set_permissions(&path, fs::Permissions::from_mode(0o666)).unwrap();
        assert_eq!(
            load_host_launch_spec(&path, "linux").unwrap_err().reason,
            "launch_spec_insecure"
        );
    }
}
#[cfg(test)]
mod core_tests {
    use super::*;
    #[test]
    fn the_core_and_default_spec_match_upstream() {
        let spec=parse_host_launch_spec(r#"{"spec_version":1,"core":{"session_runtime":"worker","multi_session":true,"extensions":["a"]}}"#).expect("spec");
        assert_eq!(
            spec.core(),
            HostLaunchSpecCore {
                session_runtime: "worker".into(),
                multi_session: true,
                extensions: vec!["a".into()],
                no_extensions: false,
            }
        );
        assert_eq!(
            default_host_launch_spec(),
            ResolvedHostLaunchSpec {
                host_args: vec![],
                policy: HostLifecyclePolicyInput::default(),
                env: BTreeMap::new()
            }
        );
        let refused = parse_host_launch_spec("{").expect_err("invalid");
        assert!(HOST_LAUNCH_SPEC_REFUSALS.contains(&refused.reason));
    }
    #[test]
    fn core_no_extensions_parses_validates_and_forwards_the_flag() {
        let omitted = parse_host_launch_spec(
            r#"{"spec_version":1,"core":{"session_runtime":"in-process","multi_session":true,"extensions":[]}}"#,
        )
        .expect("omitted");
        assert!(!omitted.no_extensions);
        assert!(!omitted.core().no_extensions);

        let enabled = parse_host_launch_spec(
            r#"{"spec_version":1,"core":{"session_runtime":"in-process","multi_session":true,"extensions":[],"no_extensions":true}}"#,
        )
        .expect("true");
        assert!(enabled.no_extensions);
        assert!(enabled.core().no_extensions);

        for bad in ["false", r#""yes""#, "1", "null"] {
            let doc = format!(
                r#"{{"spec_version":1,"core":{{"session_runtime":"in-process","multi_session":true,"extensions":[],"no_extensions":{bad}}}}}"#
            );
            assert_eq!(
                parse_host_launch_spec(&doc).expect_err(bad).reason,
                "launch_spec_invalid"
            );
        }

        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("isolated.json");
        {
            use std::io::Write;
            let mut options = fs::OpenOptions::new();
            options.create(true).truncate(true).write(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.open(&path).expect("open");
            write!(
                file,
                r#"{{"spec_version":1,"core":{{"session_runtime":"in-process","multi_session":true,"extensions":[],"no_extensions":true}}}}"#
            )
            .expect("write");
        }
        assert_eq!(
            load_host_launch_spec(&path, "linux")
                .expect("load")
                .host_args,
            vec!["--session-runtime", "in-process", "--no-extensions"]
        );
    }
}
