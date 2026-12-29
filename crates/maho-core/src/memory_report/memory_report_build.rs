//! Port of senpi packages/coding-agent/src/core/memory-report/memory-report-build.ts.
//!
//! NATIVE-DIVERGENCE(senpi `mainThreadMemory`): a native process has no JS heap; `main` reports the process
//! footprint only (`heapUsed`/`external` are the JS engine's and have no native counterpart, so they are 0), and the
//! TUI frame-line figure is never published by a native renderer.
use serde_json::{Map, Value, json};

use super::kernel_registry_read::read_codemode_kernel_listings;
use super::memory_report_regions::FootprintRegionsReading;
use super::memory_report_registry::{
    MemoryReportSessionSource, RESERVED_MEMORY_REPORT_KEYS, tui_render_cache_totals,
};

/// What one report request shares across its sessions: one reading of the process footprint, one heap snapshot (never written natively) and one region
/// reading (darwin, with the regions flag).
#[derive(Debug, Default, Clone, Copy)]
pub struct MemoryReportShared<'a> {
    pub main: Option<&'a Value>,
    pub heap_snapshot: Option<&'a str>,
    pub regions: Option<&'a FootprintRegionsReading>,
}

/// The process footprint; each report written changes it, so one request reads it once.
pub fn read_main_memory() -> Value {
    let footprint = crate::process_footprint::read_own_footprint();
    json!({"heapUsed":0,"external":0,"footprint":{"bytes":footprint.bytes,"measure":footprint.measure.as_str()}})
}

/// One report: the core sections plus one section per extension reporter, keyed by the reporter's name.
pub fn build_memory_report(
    source: &dyn MemoryReportSessionSource,
    shared: MemoryReportShared<'_>,
    taken_at: &str,
) -> Value {
    let (sections, errors) = reporter_sections(&source.reporters());
    let mut report = sections;
    let resident = source.resident_store();
    report.insert("sessionId".into(), source.session_id().into());
    report.insert("takenAt".into(), taken_at.into());
    report.insert("pid".into(), std::process::id().into());
    report.insert(
        "main".into(),
        shared.main.cloned().unwrap_or_else(read_main_memory),
    );
    report.insert(
        "kernels".into(),
        Value::Array(
            read_codemode_kernel_listings()
                .into_iter()
                .map(|kernel| {
                    let mut row = json!({"id":kernel.id,"sessionId":kernel.session_id,"language":kernel.language,"measure":kernel.measure,"stale":kernel.stale});
                    if let Some(bytes) = kernel.last_live_bytes {
                        row["lastLiveBytes"] = bytes.into();
                    }
                    if let Some(pid) = kernel.pid {
                        row["pid"] = pid.into();
                    }
                    row
                })
                .collect(),
        ),
    );
    report.insert(
        "residentStore".into(),
        json!({"entries":resident.entries,"approxBytes":resident.approx_bytes,"utf8Bytes":resident.utf8_bytes}),
    );
    let messages = source.runtime_messages();
    report.insert(
        "runtimeMessages".into(),
        json!({"count":messages.count,"utf16Units":messages.utf16_units,"representationBytes":messages.representation_bytes}),
    );
    let index = source.session_index();
    report.insert(
        "sessionIndex".into(),
        json!({"fileEntries":index.file_entries,"indexedEntries":index.indexed_entries}),
    );
    if let Some(totals) = tui_render_cache_totals() {
        report.insert(
            "tuiRenderCache".into(),
            json!({"components":totals.components,"cachedLines":totals.cached_lines,"images":totals.images,"finishedCards":totals.finished_cards,"cachedLinesBytes":totals.cached_lines_bytes,"resultBytes":totals.result_bytes}),
        );
    }
    if let Some(regions) = shared.regions {
        report.insert("regions".into(), regions.to_json());
    }
    if let Some(snapshot) = shared.heap_snapshot {
        report.insert("heapSnapshot".into(), snapshot.into());
    }
    if !errors.is_empty() {
        report.insert("reporterErrors".into(), Value::Object(errors));
    }
    Value::Object(report)
}

/// One section per reporter, skipping reserved and repeated names; a reporter that panics is named in the errors.
fn reporter_sections(
    reporters: &[maho_ext_api::NamedMemoryReporter],
) -> (Map<String, Value>, Map<String, Value>) {
    let mut sections = Map::new();
    let mut errors = Map::new();
    for named in reporters {
        let name = named.name.as_str();
        if RESERVED_MEMORY_REPORT_KEYS.contains(&name)
            || sections.contains_key(name)
            || errors.contains_key(name)
        {
            continue;
        }
        let reporter = named.reporter.clone();
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || reporter())) {
            Ok(figures) => {
                sections.insert(
                    name.to_owned(),
                    Value::Object(
                        figures
                            .into_iter()
                            .map(|(key, value)| (key, value.into()))
                            .collect(),
                    ),
                );
            }
            Err(panic) => {
                let message = panic
                    .downcast_ref::<&str>()
                    .map(|text| (*text).to_owned())
                    .or_else(|| panic.downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| "reporter failed".to_owned());
                errors.insert(name.to_owned(), message.into());
            }
        }
    }
    (sections, errors)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_resident_store_size::ResidentStoreSize;
    use std::sync::Arc;

    struct Source(Vec<maho_ext_api::NamedMemoryReporter>);
    impl MemoryReportSessionSource for Source {
        fn session_id(&self) -> String {
            "s1".into()
        }
        fn session_file(&self) -> Option<String> {
            None
        }
        fn resident_store(&self) -> ResidentStoreSize {
            ResidentStoreSize {
                entries: 2,
                approx_bytes: 10,
                utf8_bytes: 14,
            }
        }
        fn runtime_messages(&self) -> super::super::memory_report_registry::RuntimeMessageFigures {
            super::super::memory_report_registry::RuntimeMessageFigures {
                count: 3,
                utf16_units: 40,
                representation_bytes: 40,
            }
        }
        fn session_index(&self) -> super::super::memory_report_registry::SessionIndexFigures {
            super::super::memory_report_registry::SessionIndexFigures {
                file_entries: 5,
                indexed_entries: 4,
            }
        }
        fn reporters(&self) -> Vec<maho_ext_api::NamedMemoryReporter> {
            self.0.clone()
        }
    }

    /// senpi memory-report-build.ts: reporter sections never shadow a core key, the first of a repeated name wins,
    /// and the core sections carry the session's identity and resident store.
    #[test]
    fn reporter_sections_never_shadow_core_keys() {
        let reporter = |name: &str, figure: usize| maho_ext_api::NamedMemoryReporter {
            name: name.into(),
            reporter: Arc::new(move || [("n".to_owned(), figure)].into_iter().collect()),
        };
        let report = build_memory_report(
            &Source(vec![
                reporter("cache", 1),
                reporter("cache", 2),
                reporter("pid", 3),
            ]),
            MemoryReportShared::default(),
            "t",
        );
        assert_eq!(report["cache"], json!({"n":1}));
        assert_eq!(report["pid"], std::process::id());
        assert_eq!(report["sessionId"], "s1");
        assert_eq!(report["takenAt"], "t");
        assert_eq!(
            report["residentStore"],
            json!({"entries":2,"approxBytes":10,"utf8Bytes":14})
        );
        assert_eq!(
            report["runtimeMessages"],
            json!({"count":3,"utf16Units":40,"representationBytes":40})
        );
        assert_eq!(
            report["sessionIndex"],
            json!({"fileEntries":5,"indexedEntries":4})
        );
        assert!(report.get("reporterErrors").is_none());
    }

    #[test]
    fn a_region_reading_rides_the_report_when_the_request_shared_one() {
        let report = build_memory_report(
            &Source(Vec::new()),
            MemoryReportShared {
                main: None,
                heap_snapshot: None,
                regions: Some(
                    &super::super::memory_report_regions::FootprintRegionsReading::Error(
                        "no vmmap".into(),
                    ),
                ),
            },
            "t",
        );
        assert_eq!(report["regions"], json!({"error":"no vmmap"}));
    }
}
