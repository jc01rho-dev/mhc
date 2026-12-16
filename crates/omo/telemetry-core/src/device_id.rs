//! Rust port of `packages/telemetry-core/src/device-id.ts` (omo #16379, fixes #12151).
//!
//! The OS writes one random identifier per installation of itself: `IOPlatformUUID` on macOS,
//! `/etc/machine-id` on Linux, `MachineGuid` on Windows. None of them is derived from a person, a
//! hostname, a user name or a path, so a hash of one cannot be confirmed by guessing, while it stays
//! the same across updates, reinstalls and agent-dir overrides. Only `sha256(domain + id)` leaves the
//! process; the raw id is read on the send path, after every consent check, and never written anywhere.

use std::sync::OnceLock;

use sha2::Digest;
use sha2::Sha256;
use utils::process_tree::ProcessTreeRunOptions;
use utils::process_tree::run_process_with_tree_timeout;

use crate::types::TelemetryEnv;

pub const TELEMETRY_DEVICE_ID_ENV: &str = "OMO_TELEMETRY_DEVICE_ID";

/// Domain separation: the same machine id hashed by another product or purpose yields an unrelated value.
const DEVICE_HASH_DOMAIN: &str = "omo:device:v1\u{0}";
const DISABLE_VALUES: [&str; 5] = ["0", "false", "no", "none", "off"];
const LINUX_MACHINE_ID_FILES: [&str; 2] = ["/etc/machine-id", "/var/lib/dbus/machine-id"];
/// A slow or stuck `ioreg`/`reg` never holds a send: past this bound the child tree is killed and
/// the ping falls back to the install id (upstream `COMMAND_TIMEOUT_MS`).
const COMMAND_TIMEOUT_MS: u64 = 2_000;
const COMMAND_MAX_OUTPUT_BYTES: usize = 1024 * 1024;
const COMMAND_TERMINATION_GRACE_MS: u64 = 100;

/// Reads a file's text; `None` when it cannot be read.
pub type ReadFileFn = dyn Fn(&str) -> Option<String>;
/// Runs a command with arguments and returns its trimmed stdout; `None` on failure.
pub type RunCommandFn = dyn Fn(&str, &[&str]) -> Option<String>;

/// The OS boundary the device id is read through; a test injects its own readers.
#[derive(Clone, Copy, Default)]
pub struct TelemetryDeviceIdDeps<'a> {
    /// `None` reads the process environment.
    pub env: Option<&'a TelemetryEnv>,
    /// `None` reads the host platform (`linux`, `darwin`, `win32`, ...).
    pub platform: Option<&'a str>,
    /// `None` reads the file system.
    pub read_file: Option<&'a ReadFileFn>,
    /// `None` runs the platform command with the process runner.
    pub run_command: Option<&'a RunCommandFn>,
}

impl TelemetryDeviceIdDeps<'_> {
    /// An injected dependency bypasses the process cache, as in the TS original.
    fn is_injected(&self) -> bool {
        self.platform.is_some() || self.read_file.is_some() || self.run_command.is_some()
    }
}

fn process_platform() -> String {
    match std::env::consts::OS {
        "macos" => "darwin".to_string(),
        "windows" => "win32".to_string(),
        other => other.to_string(),
    }
}

fn os_read_file(path: &str) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

fn os_run_command(program: &str, args: &[&str]) -> Option<String> {
    run_bounded_command(program, args, COMMAND_TIMEOUT_MS)
}

/// Trimmed stdout of a zero exit; `None` when the command cannot start, fails, overflows the
/// output cap or outlives `timeout_ms` (its process tree is then terminated).
fn run_bounded_command(program: &str, args: &[&str], timeout_ms: u64) -> Option<String> {
    let result = run_process_with_tree_timeout(&ProcessTreeRunOptions {
        command: program.to_string(),
        args: args.iter().map(|arg| (*arg).to_string()).collect(),
        cwd: std::env::current_dir().unwrap_or_else(|_| ".".into()),
        // `vars()` panics on a non-UTF-8 variable; a best-effort read only skips it.
        env: std::env::vars_os()
            .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)))
            .collect(),
        max_buffer: COMMAND_MAX_OUTPUT_BYTES,
        timeout_ms,
        termination_grace_ms: Some(COMMAND_TERMINATION_GRACE_MS),
        termination_wait_ms: None,
        on_termination_report: None,
    });
    (!result.timed_out && result.signal.is_none() && result.exit_code == 0)
        .then(|| result.stdout.trim().to_string())
}

/// Trimmed, lower-cased, matching `pattern`, and not an all-zero id: a cloned or unprovisioned
/// image writes zeros, which identify no device.
fn normalize_device_id(value: &str, hex_length: usize, uuid: bool) -> Option<String> {
    let normalized = value.trim().to_lowercase();
    let shaped = if uuid {
        is_uuid(&normalized)
    } else {
        is_lower_hex(&normalized, hex_length)
    };
    if !shaped {
        return None;
    }
    let digits: String = normalized.chars().filter(|c| *c != '-').collect();
    (!digits.bytes().all(|b| b == b'0')).then_some(normalized)
}

fn is_lower_hex(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_uuid(value: &str) -> bool {
    let groups: Vec<&str> = value.split('-').collect();
    groups.len() == 5
        && groups
            .iter()
            .copied()
            .zip([8usize, 4, 4, 4, 12])
            .all(|(group, length)| is_lower_hex(group, length))
}

/// `"IOPlatformUUID" = "<uuid>"` out of an `ioreg -rd1 -c IOPlatformExpertDevice` dump; the key,
/// `=` and the quoted value must share one line.
pub fn parse_darwin_platform_uuid(ioreg_output: &str) -> Option<String> {
    ioreg_output.lines().find_map(|line| {
        let (_, rest) = line.split_once("\"IOPlatformUUID\"")?;
        let value = rest
            .trim_start()
            .strip_prefix('=')?
            .trim_start()
            .strip_prefix('"')?;
        let (raw, _) = value.split_once('"')?;
        normalize_device_id(raw, 0, true)
    })
}

/// The `MachineGuid    REG_SZ    <uuid>` row of a `reg query ... /v MachineGuid` dump: exactly
/// three whitespace-separated fields, the value name matched case-insensitively as `reg` does.
pub fn parse_windows_machine_guid(reg_output: &str) -> Option<String> {
    reg_output.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        let (Some(name), Some(kind), Some(value), None) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            return None;
        };
        if !name.eq_ignore_ascii_case("MachineGuid") || !kind.starts_with("REG_") {
            return None;
        }
        normalize_device_id(value, 0, true)
    })
}

/// `%SystemRoot%\System32\reg.exe`, so a writable directory early on `PATH` cannot stand in for
/// it; the bare `reg` only when `SystemRoot` is unset.
fn windows_reg_program(env: Option<&TelemetryEnv>) -> String {
    crate::env::read_env(env, "SystemRoot")
        .map(|root| root.trim().trim_end_matches(['\\', '/']).to_string())
        .filter(|root| !root.is_empty())
        .map_or_else(
            || "reg".to_string(),
            |root| format!("{root}\\System32\\reg.exe"),
        )
}

fn read_raw_device_id(deps: &TelemetryDeviceIdDeps<'_>) -> Option<String> {
    let platform = deps
        .platform
        .map(str::to_string)
        .unwrap_or_else(process_platform);
    let read_file: &dyn Fn(&str) -> Option<String> = deps.read_file.unwrap_or(&os_read_file);
    let run_command: &dyn Fn(&str, &[&str]) -> Option<String> =
        deps.run_command.unwrap_or(&os_run_command);
    match platform.as_str() {
        "linux" => LINUX_MACHINE_ID_FILES.iter().find_map(|path| {
            // Missing on minimal images; the next candidate or the install id covers it.
            read_file(path).and_then(|value| normalize_device_id(&value, 32, false))
        }),
        "darwin" => parse_darwin_platform_uuid(&run_command(
            "/usr/sbin/ioreg",
            &["-rd1", "-c", "IOPlatformExpertDevice"],
        )?),
        "win32" => parse_windows_machine_guid(&run_command(
            &windows_reg_program(deps.env),
            &[
                "query",
                "HKLM\\SOFTWARE\\Microsoft\\Cryptography",
                "/v",
                "MachineGuid",
            ],
        )?),
        _ => None,
    }
}

enum DeviceIdOverride {
    Unset,
    Off,
    Id(String),
}

fn read_env_override(env: Option<&TelemetryEnv>) -> DeviceIdOverride {
    let raw = crate::env::read_env(env, TELEMETRY_DEVICE_ID_ENV).unwrap_or_default();
    let raw = raw.trim().to_lowercase();
    if raw.is_empty() {
        return DeviceIdOverride::Unset;
    }
    if DISABLE_VALUES.contains(&raw.as_str()) {
        return DeviceIdOverride::Off;
    }
    let value = normalize_device_id(&raw, 0, true)
        .or_else(|| normalize_device_id(&raw, 32, false))
        .or_else(|| normalize_device_id(&raw, 64, false));
    // A malformed override is ignored rather than honored: identity never follows an arbitrary string.
    match value {
        Some(value) => DeviceIdOverride::Id(value),
        None => DeviceIdOverride::Unset,
    }
}

pub fn hash_device_id(raw_id: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(DEVICE_HASH_DOMAIN.as_bytes());
    hasher.update(raw_id.as_bytes());
    hex::encode(hasher.finalize())
}

fn cached_default_device_hash() -> &'static Option<String> {
    static CACHED: OnceLock<Option<String>> = OnceLock::new();
    CACHED.get_or_init(|| {
        read_raw_device_id(&TelemetryDeviceIdDeps::default()).map(|raw| hash_device_id(&raw))
    })
}

/// `sha256(domain + OS machine id)`, or `None` when the platform exposes no usable id (minimal
/// containers, unsupported platforms, a failed command). `OMO_TELEMETRY_DEVICE_ID` overrides the OS
/// read: a hex id pins a hosted or remote runtime to the device of the host that launched it, `off`
/// disables device identity. The OS read is done once per process.
pub fn get_telemetry_device_hash(deps: &TelemetryDeviceIdDeps<'_>) -> Option<String> {
    match read_env_override(deps.env) {
        DeviceIdOverride::Off => return None,
        DeviceIdOverride::Id(value) => return Some(hash_device_id(&value)),
        DeviceIdOverride::Unset => {}
    }
    if deps.is_injected() {
        return read_raw_device_id(deps).map(|raw| hash_device_id(&raw));
    }
    cached_default_device_hash().clone()
}

#[cfg(test)]
mod tests {
    use sha2::Digest;

    use super::*;

    fn env(pairs: &[(&str, &str)]) -> TelemetryEnv {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect()
    }

    #[test]
    fn a_linux_machine_id_hashes_with_the_domain_and_skips_the_dbus_fallback() {
        let read = |path: &str| match path {
            "/etc/machine-id" => Some("  0123456789ABCDEF0123456789abcdef\n".to_string()),
            _ => panic!("the first readable candidate wins: {path}"),
        };
        let empty = env(&[]);
        let deps = TelemetryDeviceIdDeps {
            env: Some(&empty),
            platform: Some("linux"),
            read_file: Some(&read),
            ..TelemetryDeviceIdDeps::default()
        };
        assert_eq!(
            get_telemetry_device_hash(&deps),
            Some(hash_device_id("0123456789abcdef0123456789abcdef"))
        );
    }

    #[test]
    fn the_dbus_file_covers_a_machine_without_etc_machine_id() {
        let read = |path: &str| match path {
            "/etc/machine-id" => None,
            "/var/lib/dbus/machine-id" => Some("fedcba9876543210fedcba9876543210".to_string()),
            other => panic!("unexpected path {other}"),
        };
        let empty = env(&[]);
        let deps = TelemetryDeviceIdDeps {
            env: Some(&empty),
            platform: Some("linux"),
            read_file: Some(&read),
            ..TelemetryDeviceIdDeps::default()
        };
        assert_eq!(
            get_telemetry_device_hash(&deps),
            Some(hash_device_id("fedcba9876543210fedcba9876543210"))
        );
    }

    #[test]
    fn a_linux_machine_without_either_machine_id_file_exposes_no_device_id() {
        let read = |path: &str| -> Option<String> {
            assert!(
                LINUX_MACHINE_ID_FILES.contains(&path),
                "unexpected path {path}"
            );
            None
        };
        let empty = env(&[]);
        let deps = TelemetryDeviceIdDeps {
            env: Some(&empty),
            platform: Some("linux"),
            read_file: Some(&read),
            ..TelemetryDeviceIdDeps::default()
        };
        assert_eq!(get_telemetry_device_hash(&deps), None);
    }

    #[test]
    fn a_zeroed_or_malformed_machine_id_is_not_a_device() {
        for machine_id in [
            "0".repeat(32),
            "not-a-machine-id".to_string(),
            String::new(),
        ] {
            let read = move |_: &str| Some(machine_id.clone());
            let empty = env(&[]);
            let deps = TelemetryDeviceIdDeps {
                env: Some(&empty),
                platform: Some("linux"),
                read_file: Some(&read),
                ..TelemetryDeviceIdDeps::default()
            };
            assert_eq!(get_telemetry_device_hash(&deps), None);
        }
    }

    #[test]
    fn an_unsupported_platform_exposes_no_device_id() {
        let empty = env(&[]);
        let deps = TelemetryDeviceIdDeps {
            env: Some(&empty),
            platform: Some("freebsd"),
            ..TelemetryDeviceIdDeps::default()
        };
        assert_eq!(get_telemetry_device_hash(&deps), None);
    }

    #[test]
    fn a_macos_platform_uuid_is_parsed_out_of_the_ioreg_dump() {
        let ioreg = concat!(
            "    | |   \"IOPlatformUUID\" = \"564D1234-ABCD-EF01-2345-6789ABCDEF01\"\n",
            "    | |   \"IOPlatformSerialNumber\" = \"XYZ\"\n",
        );
        let run = |program: &str, args: &[&str]| {
            assert_eq!(
                (program, args),
                (
                    "/usr/sbin/ioreg",
                    ["-rd1", "-c", "IOPlatformExpertDevice"].as_slice()
                )
            );
            Some(ioreg.to_string())
        };
        let empty = env(&[]);
        let deps = TelemetryDeviceIdDeps {
            env: Some(&empty),
            platform: Some("darwin"),
            run_command: Some(&run),
            ..TelemetryDeviceIdDeps::default()
        };
        assert_eq!(
            get_telemetry_device_hash(&deps),
            Some(hash_device_id("564d1234-abcd-ef01-2345-6789abcdef01"))
        );
        assert_eq!(
            parse_darwin_platform_uuid("no uuid here"),
            None,
            "a dump without the key yields no id"
        );
        assert_eq!(
            parse_darwin_platform_uuid(
                "\"IOPlatformUUID\" = \"00000000-0000-0000-0000-000000000000\""
            ),
            None,
            "a cloned image writes zeros"
        );
        assert_eq!(
            parse_darwin_platform_uuid(concat!(
                "    \"IOPlatformUUID\"\n",
                "    \"IOPlatformSerialNumber\" = \"564D1234-ABCD-EF01-2345-6789ABCDEF01\"\n",
            )),
            None,
            "the key and its value share one line"
        );
    }

    #[test]
    fn a_failed_platform_command_exposes_no_device_id() {
        let run = |_: &str, _: &[&str]| -> Option<String> { None };
        let empty = env(&[]);
        for platform in ["darwin", "win32"] {
            let deps = TelemetryDeviceIdDeps {
                env: Some(&empty),
                platform: Some(platform),
                run_command: Some(&run),
                ..TelemetryDeviceIdDeps::default()
            };
            assert_eq!(get_telemetry_device_hash(&deps), None, "{platform}");
        }
    }

    #[test]
    fn a_windows_machine_guid_is_parsed_out_of_the_reg_dump() {
        let reg = concat!(
            "\r\nHKEY_LOCAL_MACHINE\\SOFTWARE\\Microsoft\\Cryptography\r\n",
            "    MachineGuid    REG_SZ    564d1234-abcd-ef01-2345-6789abcdef01\r\n\r\n",
        );
        let run = |program: &str, args: &[&str]| {
            assert_eq!(program, r"C:\Windows\System32\reg.exe");
            assert_eq!(
                args,
                [
                    "query",
                    "HKLM\\SOFTWARE\\Microsoft\\Cryptography",
                    "/v",
                    "MachineGuid"
                ]
                .as_slice()
            );
            Some(reg.to_string())
        };
        let system_root = env(&[("SystemRoot", r"C:\Windows\")]);
        let deps = TelemetryDeviceIdDeps {
            env: Some(&system_root),
            platform: Some("win32"),
            run_command: Some(&run),
            ..TelemetryDeviceIdDeps::default()
        };
        assert_eq!(
            get_telemetry_device_hash(&deps),
            Some(hash_device_id("564d1234-abcd-ef01-2345-6789abcdef01"))
        );
        assert_eq!(
            parse_windows_machine_guid(
                "    machineguid    REG_SZ    564D1234-ABCD-EF01-2345-6789ABCDEF01"
            ),
            Some("564d1234-abcd-ef01-2345-6789abcdef01".to_string()),
            "the value name is case-insensitive"
        );
        for row in [
            "    MachineGuid    REG_SZ\n",
            "    MachineGuid    REG_SZ    00000000-0000-0000-0000-000000000000\n",
            "    MachineGuid    SZ    564d1234-abcd-ef01-2345-6789abcdef01\n",
            "    MachineGuidREG_SZ    564d1234-abcd-ef01-2345-6789abcdef01\n",
            "    MachineGuid    REG_SZ    564d1234-abcd-ef01-2345-6789abcdef01    extra\n",
        ] {
            assert_eq!(parse_windows_machine_guid(row), None, "{row:?}");
        }
    }

    #[test]
    fn reg_is_run_from_system_root_and_bare_only_without_it() {
        let system_root = env(&[("SystemRoot", r"D:\WINNT")]);
        assert_eq!(
            windows_reg_program(Some(&system_root)),
            r"D:\WINNT\System32\reg.exe"
        );
        assert_eq!(windows_reg_program(Some(&env(&[]))), "reg");
        assert_eq!(
            windows_reg_program(Some(&env(&[("SystemRoot", "  ")]))),
            "reg"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_command_that_outlives_the_bound_is_killed_and_yields_no_id() {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(run_bounded_command("tail", &["-f", "/dev/null"], 100));
        });
        let result = rx
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("a stuck command returns once the bound kills it");
        assert_eq!(result, None);
    }

    #[cfg(unix)]
    #[test]
    fn a_bounded_command_returns_trimmed_stdout_only_on_success() {
        assert_eq!(
            run_bounded_command("sh", &["-c", "printf '  id  \\n'"], COMMAND_TIMEOUT_MS),
            Some("id".to_string())
        );
        assert_eq!(
            run_bounded_command("sh", &["-c", "printf id; exit 3"], COMMAND_TIMEOUT_MS),
            None
        );
        assert_eq!(
            run_bounded_command("/nonexistent/omo-device-id-probe", &[], COMMAND_TIMEOUT_MS),
            None
        );
    }

    #[test]
    fn the_env_override_pins_a_device_and_off_disables_identity() {
        let read = |_: &str| -> Option<String> { panic!("an override must not touch the OS") };
        let pinned = env(&[(
            TELEMETRY_DEVICE_ID_ENV,
            " 0123456789ABCDEF0123456789abcdef ",
        )]);
        let deps = TelemetryDeviceIdDeps {
            env: Some(&pinned),
            platform: Some("linux"),
            read_file: Some(&read),
            ..TelemetryDeviceIdDeps::default()
        };
        assert_eq!(
            get_telemetry_device_hash(&deps),
            Some(hash_device_id("0123456789abcdef0123456789abcdef"))
        );
        for value in DISABLE_VALUES {
            let off = env(&[(TELEMETRY_DEVICE_ID_ENV, value)]);
            let deps = TelemetryDeviceIdDeps {
                env: Some(&off),
                platform: Some("linux"),
                read_file: Some(&read),
                ..TelemetryDeviceIdDeps::default()
            };
            assert_eq!(
                get_telemetry_device_hash(&deps),
                None,
                "{value} disables identity"
            );
        }
    }

    #[test]
    fn a_malformed_or_blank_override_falls_back_to_the_os_read() {
        let read = |_: &str| Some("0123456789abcdef0123456789abcdef".to_string());
        for value in [
            "",
            "   ",
            "my-laptop",
            "zzzzzzzz",
            "00000000000000000000000000000000",
            "00000000-0000-0000-0000-000000000000",
        ] {
            let env = env(&[(TELEMETRY_DEVICE_ID_ENV, value)]);
            let deps = TelemetryDeviceIdDeps {
                env: Some(&env),
                platform: Some("linux"),
                read_file: Some(&read),
                ..TelemetryDeviceIdDeps::default()
            };
            assert_eq!(
                get_telemetry_device_hash(&deps),
                Some(hash_device_id("0123456789abcdef0123456789abcdef")),
                "{value:?} must not become an identity"
            );
        }
    }

    #[test]
    fn a_uuid_or_64_hex_override_is_accepted() {
        for value in [
            "564d1234-abcd-ef01-2345-6789abcdef01",
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        ] {
            let env = env(&[(TELEMETRY_DEVICE_ID_ENV, value)]);
            let deps = TelemetryDeviceIdDeps {
                env: Some(&env),
                ..TelemetryDeviceIdDeps::default()
            };
            assert_eq!(
                get_telemetry_device_hash(&deps),
                Some(hash_device_id(value))
            );
        }
    }

    #[test]
    fn the_hash_is_domain_separated_and_stable() {
        let raw = "0123456789abcdef0123456789abcdef";
        let hashed = hash_device_id(raw);
        assert_eq!(hashed.len(), 64);
        assert_eq!(hashed, hash_device_id(raw));
        assert_ne!(hashed, hex::encode(Sha256::digest(raw.as_bytes())));
    }
}
