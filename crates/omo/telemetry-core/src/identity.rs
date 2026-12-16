//! Rust port of `packages/telemetry-core/src/identity.ts` (omo #16379, fixes #12151).

use std::path::Path;

use crate::device_id::TelemetryDeviceIdDeps;
use crate::device_id::get_telemetry_device_hash;
use crate::install_id::get_telemetry_install_distinct_id;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TelemetryIdScheme {
    Device,
    Install,
}

impl TelemetryIdScheme {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Device => "device",
            Self::Install => "install",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TelemetryIdentity {
    pub distinct_id: String,
    pub install_hash: String,
    pub id_scheme: TelemetryIdScheme,
}

#[derive(Clone, Copy, Default)]
pub struct TelemetryIdentityInput<'a> {
    /// Wins over `device_id.env`; with both `None` the process environment is read.
    pub env: Option<&'a crate::types::TelemetryEnv>,
    pub device_id: TelemetryDeviceIdDeps<'a>,
}

/// The identity of one daily-active ping: the device hash when the OS exposes a machine id, else the
/// install-id hash that shipped alone before. The install hash travels with every ping either way, so a
/// device's install-era ids can be folded into it. Call only on a send path that has passed every
/// consent check: the first call creates the install-id file.
pub fn get_telemetry_identity(
    state_dir: &Path,
    input: &TelemetryIdentityInput<'_>,
) -> TelemetryIdentity {
    let install_hash = get_telemetry_install_distinct_id(state_dir);
    let device_deps = TelemetryDeviceIdDeps {
        env: input.env.or(input.device_id.env),
        ..input.device_id
    };
    match get_telemetry_device_hash(&device_deps) {
        None => TelemetryIdentity {
            distinct_id: install_hash.clone(),
            install_hash,
            id_scheme: TelemetryIdScheme::Install,
        },
        Some(device_hash) => TelemetryIdentity {
            distinct_id: device_hash,
            install_hash,
            id_scheme: TelemetryIdScheme::Device,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device_id::TELEMETRY_DEVICE_ID_ENV;
    use crate::device_id::hash_device_id;
    use crate::types::TelemetryEnv;

    fn env(pairs: &[(&str, &str)]) -> TelemetryEnv {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect()
    }

    #[test]
    fn the_os_machine_id_becomes_the_distinct_id_and_the_install_hash_still_travels() {
        let dir = tempfile::tempdir().expect("temp dir");
        let pinned = env(&[(TELEMETRY_DEVICE_ID_ENV, "0123456789abcdef0123456789abcdef")]);
        let identity = get_telemetry_identity(
            dir.path(),
            &TelemetryIdentityInput {
                env: Some(&pinned),
                ..TelemetryIdentityInput::default()
            },
        );
        assert_eq!(
            identity.distinct_id,
            hash_device_id("0123456789abcdef0123456789abcdef")
        );
        assert_eq!(identity.id_scheme, TelemetryIdScheme::Device);
        assert_eq!(identity.install_hash.len(), 64);
        assert_ne!(identity.install_hash, identity.distinct_id);
        assert_eq!(
            get_telemetry_install_distinct_id(dir.path()),
            identity.install_hash
        );
    }

    #[test]
    fn without_a_device_id_the_install_hash_is_the_distinct_id() {
        let dir = tempfile::tempdir().expect("temp dir");
        let off = env(&[(TELEMETRY_DEVICE_ID_ENV, "off")]);
        let identity = get_telemetry_identity(
            dir.path(),
            &TelemetryIdentityInput {
                env: Some(&off),
                ..TelemetryIdentityInput::default()
            },
        );
        assert_eq!(identity.distinct_id, identity.install_hash);
        assert_eq!(identity.id_scheme, TelemetryIdScheme::Install);
        assert_eq!(identity.id_scheme.as_str(), "install");
    }

    #[test]
    fn the_device_id_env_is_honored_when_the_top_level_env_is_unset() {
        let dir = tempfile::tempdir().expect("temp dir");
        let off = env(&[(TELEMETRY_DEVICE_ID_ENV, "off")]);
        let identity = get_telemetry_identity(
            dir.path(),
            &TelemetryIdentityInput {
                env: None,
                device_id: TelemetryDeviceIdDeps {
                    env: Some(&off),
                    ..TelemetryDeviceIdDeps::default()
                },
            },
        );
        assert_eq!(identity.id_scheme, TelemetryIdScheme::Install);
        assert_eq!(identity.distinct_id, identity.install_hash);
    }

    #[test]
    fn one_device_keeps_one_id_across_agent_dirs() {
        let first = tempfile::tempdir().expect("temp dir");
        let second = tempfile::tempdir().expect("temp dir");
        let pinned = env(&[(TELEMETRY_DEVICE_ID_ENV, "0123456789abcdef0123456789abcdef")]);
        let input = TelemetryIdentityInput {
            env: Some(&pinned),
            ..TelemetryIdentityInput::default()
        };
        let a = get_telemetry_identity(first.path(), &input);
        let b = get_telemetry_identity(second.path(), &input);
        assert_eq!(a.distinct_id, b.distinct_id);
        assert_ne!(a.install_hash, b.install_hash);
    }
}
