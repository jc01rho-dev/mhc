//! Port of senpi packages/coding-agent/src/core/engine-build-identity.ts.
//!
//! Build identity as an ORDINAL rather than a version string. Two hosts of the same protocol decide
//! which is newer by comparing the ordinal, never the version strings (CalVer -N is a post-release
//! increment, the opposite of a semver reading).

use std::sync::OnceLock;

static ENGINE_VERSION: OnceLock<&'static str> = OnceLock::new();

/// The engine's own CalVer-style version: the one the binary registered with [`set_engine_version`]
/// (`mhc` registers its release `MHC_BUILD_VERSION`, what `mhc --version` prints), else the crate
/// version. The binary supplies it at runtime instead of this crate reading the build environment,
/// so a new release version recompiles only the binary crate rather than maho-core and every crate
/// that depends on it.
pub fn engine_version() -> &'static str {
    registered_or_crate_version(&ENGINE_VERSION)
}

/// Registers the running binary's version. Call it before anything reads [`engine_version`]; the
/// first registration wins.
pub fn set_engine_version(version: &'static str) {
    register_version(&ENGINE_VERSION, version);
}

fn registered_or_crate_version(slot: &OnceLock<&'static str>) -> &'static str {
    slot.get().copied().unwrap_or(env!("CARGO_PKG_VERSION"))
}

fn register_version(slot: &OnceLock<&'static str>, version: &'static str) {
    if slot.set(version).is_err() {
        debug_assert!(slot.get().is_some());
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineOrdinalScheme {
    Epoch,
    Nodef,
}

/// [year, month, day, postReleaseIncrement, buildEpochSeconds].
pub type EngineOrdinal = [i64; 5];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineBuildIdentity {
    pub text: String,
    pub ordinal: EngineOrdinal,
    pub scheme: EngineOrdinalScheme,
}

#[derive(Debug, Clone, Default)]
pub struct EngineBuildInput {
    pub version: String,
    pub epoch: Option<i64>,
    pub sha7: Option<String>,
}

fn parse_calver(version: &str) -> Option<(i64, i64, i64, i64)> {
    let mut rest = version;
    let mut parts = [0i64; 4];
    for index in 0..4 {
        let take = rest
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(rest.len());
        if take == 0 {
            return None;
        }
        parts[index] = rest[..take].parse().ok()?;
        rest = &rest[take..];
        match index {
            0 | 1 => {
                rest = rest.strip_prefix('.')?;
            }
            _ => {
                if let Some(after) = rest.strip_prefix('-') {
                    let take = after
                        .find(|c: char| !c.is_ascii_digit())
                        .unwrap_or(after.len());
                    if take == 0 {
                        return None;
                    }
                    parts[3] = after[..take].parse().ok()?;
                }
                break;
            }
        }
    }
    Some((parts[0], parts[1], parts[2], parts[3]))
}

/// Builds an identity from explicit inputs. Never fails: an unparseable version is ordinal zero.
pub fn engine_build_identity_from(build: &EngineBuildInput) -> EngineBuildIdentity {
    let parsed = parse_calver(&build.version);
    let epoch = match build.epoch {
        Some(epoch) if epoch > 0 => epoch,
        _ => 0,
    };
    let sha7 = build.sha7.clone().unwrap_or_default();
    let text = if epoch == 0 {
        build.version.clone()
    } else if sha7.is_empty() {
        format!("{}+{epoch}", build.version)
    } else {
        format!("{}+{epoch}.{sha7}", build.version)
    };
    let (year, month, day, increment) = parsed.unwrap_or((0, 0, 0, 0));
    EngineBuildIdentity {
        text,
        ordinal: [year, month, day, increment, epoch],
        scheme: if epoch == 0 {
            EngineOrdinalScheme::Nodef
        } else {
            EngineOrdinalScheme::Epoch
        },
    }
}

fn built() -> &'static EngineBuildIdentity {
    static BUILT: OnceLock<EngineBuildIdentity> = OnceLock::new();
    BUILT.get_or_init(|| {
        let epoch = std::env::var("MAHO_BUILD_EPOCH")
            .ok()
            .and_then(|value| value.parse::<i64>().ok());
        let sha7 = std::env::var("MAHO_BUILD_SHA7")
            .ok()
            .filter(|value| !value.is_empty());
        engine_build_identity_from(&EngineBuildInput {
            version: engine_version().to_owned(),
            epoch,
            sha7,
        })
    })
}

/// Identity of the running engine build. Constant for the life of the process.
pub fn engine_build_identity() -> &'static EngineBuildIdentity {
    built()
}

/// No senpi release predates 2000, so a CalVer ordinal's first part is a year at or after it (senpi#7040).
pub const FIRST_CALVER_YEAR: i64 = 2000;

/// An omo dev build: its version carries the prerelease part `omob` (`0.0.0-omob.<omo>.<senpi>`, omo's own stamp, or a
/// dated base with an `-omob.` suffix). That version names no release position (senpi#7428).
fn is_dev_build(identity: &EngineBuildIdentity) -> bool {
    let version = identity.text.split('+').next().unwrap_or_default();
    version.split(['-', '.']).skip(1).any(|part| part == "omob")
}

/// A pair with a dev build is ordered by the engine-build epoch alone, and only when both sides carry one.
fn ordered_by_epoch(a: &EngineBuildIdentity, b: &EngineBuildIdentity) -> bool {
    (is_dev_build(a) || is_dev_build(b))
        && a.scheme == EngineOrdinalScheme::Epoch
        && b.scheme == EngineOrdinalScheme::Epoch
}

/// Two copies of one build. The ordinal alone does not show it: every unparseable version has the ordinal zero.
fn same_build(a: &EngineBuildIdentity, b: &EngineBuildIdentity) -> bool {
    a.text == b.text && a.ordinal == b.ordinal
}

/// Whether two builds name positions in one order: both senpi CalVer (senpi#7040), a dev build beside any build
/// when both carry a build epoch (senpi#7428), or two copies of one build, whatever its version says (senpi#7646).
pub fn comparable_engines(a: &EngineBuildIdentity, b: &EngineBuildIdentity) -> bool {
    same_build(a, b)
        || ordered_by_epoch(a, b)
        || (a.ordinal[0] >= FIRST_CALVER_YEAR && b.ordinal[0] >= FIRST_CALVER_YEAR)
}

/// A host's advertised version text and ordinal as an identity (senpi `engineIdentityOf`). The scheme follows the
/// epoch, as a built identity's does.
pub fn engine_identity_of(text: &str, ordinal: [f64; 5]) -> EngineBuildIdentity {
    let ordinal = ordinal.map(|part| part as i64);
    EngineBuildIdentity {
        text: text.to_owned(),
        ordinal,
        scheme: if ordinal[4] > 0 {
            EngineOrdinalScheme::Epoch
        } else {
            EngineOrdinalScheme::Nodef
        },
    }
}

/// Orders two builds: -1 older, 1 newer, 0 equal OR uncomparable. The build epoch breaks a tie ONLY
/// when BOTH sides carry one, so a build of unknown age can never outrank a known one.
/// A pair with an omo dev build is ordered by the build epoch alone (senpi#7428). Any other two different builds with an
/// ordinal outside senpi CalVer (an omo version, an unparseable version) are uncomparable (senpi#7040).
pub fn compare_engine_ordinal(a: &EngineBuildIdentity, b: &EngineBuildIdentity) -> i32 {
    if !comparable_engines(a, b) {
        return 0;
    }
    if ordered_by_epoch(a, b) {
        return match a.ordinal[4].cmp(&b.ordinal[4]) {
            std::cmp::Ordering::Greater => 1,
            std::cmp::Ordering::Less => -1,
            std::cmp::Ordering::Equal => 0,
        };
    }
    for index in 0..4 {
        if a.ordinal[index] != b.ordinal[index] {
            return if a.ordinal[index] > b.ordinal[index] {
                1
            } else {
                -1
            };
        }
    }
    if a.scheme != EngineOrdinalScheme::Epoch
        || b.scheme != EngineOrdinalScheme::Epoch
        || a.ordinal[4] == b.ordinal[4]
    {
        return 0;
    }
    if a.ordinal[4] > b.ordinal[4] { 1 } else { -1 }
}

/// Why handing `running` over to `successor` would DOWNGRADE it (senpi#7018), or `None` when it would not:
/// the successor is strictly older by [`compare_engine_ordinal`]. Equal builds, and builds uncomparable only for a
/// missing build epoch, are not older. Two different builds outside senpi CalVer cannot be proven not older, so they
/// are refused (senpi#7040): the running host keeps its engine, and an explicit downgrade is the only way past it.
pub fn older_engine_detail(
    successor: &EngineBuildIdentity,
    running: &EngineBuildIdentity,
) -> Option<String> {
    if !comparable_engines(successor, running) {
        return Some(format!(
            "the successor's engine {} [{}] cannot be ordered against the running host's {} [{}]: only two senpi CalVer engine ordinals are comparable",
            successor.text,
            successor.ordinal.map(|n| n.to_string()).join(","),
            running.text,
            running.ordinal.map(|n| n.to_string()).join(","),
        ));
    }
    (compare_engine_ordinal(successor, running) < 0).then(|| {
        format!(
            "the successor's engine {} is older than the running host's {}",
            successor.text, running.text
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity(version: &str, epoch: Option<i64>, sha7: Option<&str>) -> EngineBuildIdentity {
        engine_build_identity_from(&EngineBuildInput {
            version: version.to_owned(),
            epoch,
            sha7: sha7.map(str::to_owned),
        })
    }

    #[test]
    fn parses_a_plain_calver() {
        let built = identity("2026.9.16", None, None);
        assert_eq!(built.ordinal, [2026, 9, 16, 0, 0]);
        assert_eq!(built.scheme, EngineOrdinalScheme::Nodef);
        assert_eq!(built.text, "2026.9.16");
    }

    #[test]
    fn parses_a_post_release_increment() {
        assert_eq!(
            identity("2026.9.16-3", None, None).ordinal,
            [2026, 9, 16, 3, 0]
        );
    }

    #[test]
    fn an_epoch_and_sha7_decorate_the_text() {
        let built = identity("2026.9.16", Some(1000), Some("abc1234"));
        assert_eq!(built.text, "2026.9.16+1000.abc1234");
        assert_eq!(built.scheme, EngineOrdinalScheme::Epoch);
    }

    #[test]
    fn a_zero_or_absent_epoch_selects_nodef() {
        assert_eq!(
            identity("2026.9.16", Some(0), Some("abc")).scheme,
            EngineOrdinalScheme::Nodef
        );
        assert_eq!(
            identity("2026.9.16", Some(0), Some("abc")).text,
            "2026.9.16"
        );
    }

    #[test]
    fn an_unparseable_version_is_ordinal_zero() {
        assert_eq!(
            identity("not-a-version", None, None).ordinal,
            [0, 0, 0, 0, 0]
        );
    }

    #[test]
    fn post_release_sorts_after_the_base_release() {
        let base = identity("2026.9.16", None, None);
        let post = identity("2026.9.16-3", None, None);
        assert_eq!(compare_engine_ordinal(&base, &post), -1);
        assert_eq!(compare_engine_ordinal(&post, &base), 1);
    }

    // senpi#7040: an ordinal outside this scheme is never ordered against one inside it.
    #[test]
    fn an_ordinal_outside_the_scheme_is_uncomparable() {
        let omo = engine_identity_of("5.1.78", [5., 1., 78., 0., 0.]);
        let senpi = identity("2026.11.21-2", None, None);
        assert!(!comparable_engines(&senpi, &omo));
        assert!(!comparable_engines(&omo, &senpi));
        assert!(comparable_engines(
            &senpi,
            &identity("2026.9.16", None, None)
        ));
        assert_eq!(compare_engine_ordinal(&senpi, &omo), 0);
        assert_eq!(compare_engine_ordinal(&omo, &senpi), 0);
        assert_eq!(
            compare_engine_ordinal(&identity("5.1.79", None, None), &omo),
            0
        );
        assert!(
            older_engine_detail(&senpi, &omo)
                .as_deref()
                .is_some_and(|detail| detail.contains("5.1.78"))
        );
        assert!(
            older_engine_detail(&omo, &senpi)
                .as_deref()
                .is_some_and(|detail| detail.contains("5.1.78"))
        );
        assert!(older_engine_detail(&senpi, &identity("2026.9.16", None, None)).is_none());
        assert!(
            older_engine_detail(&identity("2026.9.16", None, None), &senpi)
                .as_deref()
                .is_some_and(|detail| detail.contains("is older than"))
        );
    }

    // senpi#7646: two copies of one build are the same engine, whatever its version says.
    #[test]
    fn two_copies_of_one_non_calver_build_are_comparable_and_not_older() {
        let running = engine_identity_of("5.1.78", [5., 1., 78., 0., 0.]);
        let successor = engine_identity_of("5.1.78", [5., 1., 78., 0., 0.]);
        assert!(comparable_engines(&successor, &running));
        assert_eq!(compare_engine_ordinal(&successor, &running), 0);
        assert!(older_engine_detail(&successor, &running).is_none());
        let other = engine_identity_of("5.1.79", [5., 1., 79., 0., 0.]);
        assert!(!comparable_engines(&other, &running));
        assert!(
            older_engine_detail(&other, &running)
                .as_deref()
                .is_some_and(|detail| detail.contains("cannot be ordered"))
        );
    }

    #[test]
    fn a_host_ordinal_becomes_an_identity_with_the_epoch_scheme() {
        let epoch = engine_identity_of("2026.9.16+1000", [2026., 9., 16., 0., 1000.]);
        assert_eq!(epoch.ordinal, [2026, 9, 16, 0, 1000]);
        assert_eq!(epoch.scheme, EngineOrdinalScheme::Epoch);
        assert_eq!(
            engine_identity_of("2026.9.16", [2026., 9., 16., 0., 0.]).scheme,
            EngineOrdinalScheme::Nodef
        );
    }

    #[test]
    fn an_epoch_breaks_a_tie_only_when_both_are_known() {
        let older = identity("2026.9.16", Some(1000), None);
        let newer = identity("2026.9.16", Some(2000), None);
        assert_eq!(compare_engine_ordinal(&older, &newer), -1);
        let unknown = identity("2026.9.16", None, None);
        assert_eq!(compare_engine_ordinal(&older, &unknown), 0);
        assert_eq!(compare_engine_ordinal(&unknown, &newer), 0);
        assert_eq!(compare_engine_ordinal(&older, &older), 0);
    }

    // senpi#7428: an omo dev build is stamped `0.0.0-omob.<omo sha>.<senpi sha>`, so its version names no release
    // position; a dated build outranked every one of them, and a later dev build was refused `older_engine`.
    fn dev_pair() -> (EngineBuildIdentity, EngineBuildIdentity) {
        (
            identity(
                "2026.11.19-2-1-omob.6d05a3b.1975499",
                Some(1_795_063_675),
                Some("1975499"),
            ),
            identity(
                "0.0.0-omob.2a41028.6cbd012",
                Some(1_795_530_578),
                Some("6cbd012"),
            ),
        )
    }

    #[test]
    fn a_dev_build_is_ordered_against_any_build_by_the_epoch_both_carry() {
        let (running, successor) = dev_pair();
        assert_eq!(
            running.text,
            "2026.11.19-2-1-omob.6d05a3b.1975499+1795063675.1975499"
        );
        assert_eq!(
            successor.text,
            "0.0.0-omob.2a41028.6cbd012+1795530578.6cbd012"
        );
        assert!(older_engine_detail(&successor, &running).is_none());
        assert_eq!(compare_engine_ordinal(&successor, &running), 1);
        assert!(
            older_engine_detail(&running, &successor)
                .is_some_and(|detail| detail.contains("is older than"))
        );
    }

    #[test]
    fn a_dev_build_is_ordered_by_the_epoch_read_back_from_a_hosts_advertised_ordinal() {
        let (running, successor) = dev_pair();
        let advertised = engine_identity_of(&running.text, running.ordinal.map(|part| part as f64));
        assert!(older_engine_detail(&successor, &advertised).is_none());
    }

    #[test]
    fn a_dev_build_without_an_epoch_stays_unordered_and_a_release_pair_orders_by_version() {
        let (running, _) = dev_pair();
        let unstamped = identity("0.0.0-omob.2a41028.6cbd012", None, None);
        assert_eq!(compare_engine_ordinal(&unstamped, &running), 0);
        assert!(
            older_engine_detail(&unstamped, &running)
                .is_some_and(|detail| detail.contains("cannot be ordered"))
        );
        let epoch = 1_795_000_000;
        assert_eq!(
            compare_engine_ordinal(
                &identity("2026.11.19", Some(epoch + 500_000), None),
                &identity("2026.11.19-2", Some(epoch), None)
            ),
            -1
        );
    }

    #[test]
    fn the_binary_registers_the_engine_version_at_runtime() {
        // A local slot, not the process-wide one: other tests in this binary read engine_version().
        let slot = OnceLock::new();
        assert_eq!(
            registered_or_crate_version(&slot),
            env!("CARGO_PKG_VERSION")
        );
        register_version(&slot, "2026.12.15-2");
        assert_eq!(registered_or_crate_version(&slot), "2026.12.15-2");
        register_version(&slot, "2026.12.15-3");
        assert_eq!(registered_or_crate_version(&slot), "2026.12.15-2");
    }
}
