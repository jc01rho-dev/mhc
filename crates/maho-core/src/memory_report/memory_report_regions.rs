//! Port of senpi `packages/coding-agent/src/core/memory-report/memory-report-regions.ts`.
//!
//! The footprint by VM region type, from `vmmap -summary` (darwin, behind `<ENV>_MEMORY_REPORT_REGIONS=1`): where
//! the memory the JavaScript heap figure does not explain sits (malloc zones, JIT code, mapped files).

use serde_json::{Value, json};

const TOP_REGIONS: usize = 12;
const VMMAP_TIMEOUT_MS: u64 = 60_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FootprintRegion {
    pub name: String,
    pub dirty_bytes: u64,
    pub swapped_bytes: u64,
    pub resident_bytes: u64,
    pub virtual_bytes: u64,
    pub region_count: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FootprintRegions {
    /// `Physical footprint` as vmmap states it.
    pub footprint_bytes: Option<u64>,
    /// Region types by dirty plus swapped bytes, largest first.
    pub top: Vec<FootprintRegion>,
}

/// The reading the report carries: the regions, or why they could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FootprintRegionsReading {
    Regions(FootprintRegions),
    Error(String),
}

impl FootprintRegionsReading {
    pub fn to_json(&self) -> Value {
        match self {
            Self::Regions(regions) => {
                let mut value = json!({
                    "top": regions
                        .top
                        .iter()
                        .map(|region| json!({
                            "name": region.name,
                            "dirtyBytes": region.dirty_bytes,
                            "swappedBytes": region.swapped_bytes,
                            "residentBytes": region.resident_bytes,
                            "virtualBytes": region.virtual_bytes,
                            "regionCount": region.region_count,
                        }))
                        .collect::<Vec<_>>(),
                });
                if let Some(bytes) = regions.footprint_bytes {
                    value["footprintBytes"] = bytes.into();
                }
                value
            }
            Self::Error(error) => json!({ "error": error }),
        }
    }
}

/// `vmmap -summary <pid>` bounded by [`VMMAP_TIMEOUT_MS`]; a spawn failure, a non-zero exit or a timeout is the
/// error the report records instead of taking it down.
pub async fn read_footprint_regions(pid: u32) -> FootprintRegionsReading {
    let output = tokio::time::timeout(
        std::time::Duration::from_millis(VMMAP_TIMEOUT_MS),
        tokio::process::Command::new("vmmap")
            .args(["-summary", &pid.to_string()])
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await;
    match output {
        Ok(Ok(output)) if output.status.success() => FootprintRegionsReading::Regions(
            parse_vmmap_summary(&String::from_utf8_lossy(&output.stdout)),
        ),
        Ok(Ok(output)) => {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            FootprintRegionsReading::Error(if stderr.is_empty() {
                format!("vmmap exited with {}", output.status)
            } else {
                stderr
            })
        }
        Ok(Err(error)) => FootprintRegionsReading::Error(error.to_string()),
        Err(_) => FootprintRegionsReading::Error("vmmap timed out".to_owned()),
    }
}

// vmmap prints sizes as `328`, `16K` or `64.0M`: binary units, plain bytes without one.
fn size_bytes(token: &str) -> Option<u64> {
    let split = token
        .find(|character: char| !(character.is_ascii_digit() || character == '.'))
        .unwrap_or(token.len());
    let (number, unit) = token.split_at(split);
    if number.is_empty() {
        return None;
    }
    let number: f64 = number.parse().ok()?;
    let multiplier: f64 = match unit {
        "" => 1.0,
        "K" => 1024.0,
        "M" => 1024f64.powi(2),
        "G" => 1024f64.powi(3),
        "T" => 1024f64.powi(4),
        "P" => 1024f64.powi(5),
        _ => return None,
    };
    Some((number * multiplier).round() as u64)
}

/// Parses the REGION TYPE table of `vmmap -summary`. The header line above `REGION TYPE` names the columns (VIRTUAL
/// RESIDENT DIRTY SWAPPED ... REGION); each row is a region name of any number of words, one value per column, and an
/// optional note such as `see MALLOC ZONE table below`.
pub fn parse_vmmap_summary(text: &str) -> FootprintRegions {
    let footprint_bytes = text
        .lines()
        .find_map(|line| line.strip_prefix("Physical footprint:"))
        .and_then(|value| value.split_whitespace().next())
        .and_then(size_bytes);
    let lines: Vec<&str> = text.lines().collect();
    let empty = || FootprintRegions {
        footprint_bytes,
        top: Vec::new(),
    };
    let Some(header) = lines
        .iter()
        .position(|line| line.starts_with("REGION TYPE"))
    else {
        return empty();
    };
    let columns: Vec<&str> = if header >= 1 {
        lines[header - 1].split_whitespace().collect()
    } else {
        Vec::new()
    };
    if columns.is_empty() {
        return empty();
    }
    let mut regions = Vec::new();
    for line in lines.iter().skip(header + 2) {
        if line.starts_with('=') {
            break;
        }
        let tokens: Vec<&str> = line.split_whitespace().collect();
        let Some((name, values)) = parse_row(&tokens, columns.len()) else {
            continue;
        };
        let value = |column: &str| -> u64 {
            columns
                .iter()
                .position(|candidate| *candidate == column)
                .and_then(|index| values.get(index).copied())
                .unwrap_or(0)
        };
        regions.push(FootprintRegion {
            name,
            dirty_bytes: value("DIRTY"),
            swapped_bytes: value("SWAPPED"),
            resident_bytes: value("RESIDENT"),
            virtual_bytes: value("VIRTUAL"),
            region_count: value("REGION"),
        });
    }
    regions.retain(|region| region.dirty_bytes.saturating_add(region.swapped_bytes) > 0);
    regions.sort_by_key(|region| {
        std::cmp::Reverse(region.dirty_bytes.saturating_add(region.swapped_bytes))
    });
    regions.truncate(TOP_REGIONS);
    FootprintRegions {
        footprint_bytes,
        top: regions,
    }
}

/// The last `count` size tokens of a row and the name before them, skipping any note after the values.
fn parse_row(tokens: &[&str], count: usize) -> Option<(String, Vec<u64>)> {
    let mut end = tokens.len();
    while end > count {
        let values: Option<Vec<u64>> = tokens[end - count..end]
            .iter()
            .map(|token| size_bytes(token))
            .collect();
        if let Some(values) = values {
            return Some((tokens[..end - count].join(" "), values));
        }
        end -= 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const SUMMARY: &str = "\
Physical footprint:         4G
Physical footprint (peak):  5G
                     VIRTUAL   RESIDENT    DIRTY   SWAPPED   REGION
REGION TYPE          SIZE      SIZE       SIZE    SIZE       SIZE
=============== ========== ========== ========== ========== ==========
MALLOC ZONES      512M       300M       280M       12M          12K
__TEXT            64M        16M        16M        0K            9K
MALLOC_NANO       1G        900M       900M        0K            3K
Kernel Alloc Once 4K          1K         1K       0K             1
=============== ========== ========== ========== ========== ==========
TOTAL             2G        1.2G       1.2G       12M          25K
";

    #[test]
    fn parses_the_region_table_largest_dirty_plus_swapped_first() {
        let regions = parse_vmmap_summary(SUMMARY);
        assert_eq!(regions.footprint_bytes, Some(4 * 1024 * 1024 * 1024));
        let names: Vec<&str> = regions.top.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(
            names,
            ["MALLOC_NANO", "MALLOC ZONES", "__TEXT", "Kernel Alloc Once"]
        );
        let zones = &regions.top[1];
        assert_eq!(zones.dirty_bytes, 280 * 1024 * 1024);
        assert_eq!(zones.swapped_bytes, 12 * 1024 * 1024);
        assert_eq!(zones.resident_bytes, 300 * 1024 * 1024);
        assert_eq!(zones.virtual_bytes, 512 * 1024 * 1024);
        assert_eq!(zones.region_count, 12 * 1024);
    }

    #[test]
    fn rows_with_a_note_keep_the_name_and_the_last_size_columns() {
        let with_notes = "Physical footprint:         2G
                     VIRTUAL   RESIDENT    DIRTY   SWAPPED   REGION
REGION TYPE          SIZE      SIZE       SIZE    SIZE       SIZE
=============== ========== ========== ========== ========== ==========
MALLOC ZONES      512M       300M       280M       12M          12K   see MALLOC ZONE table below
Kernel Alloc Once 4K          1K         1K       0K             1    see something else
";
        let regions = parse_vmmap_summary(with_notes);
        let names: Vec<&str> = regions.top.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["MALLOC ZONES", "Kernel Alloc Once"]);
        assert_eq!(regions.top[0].dirty_bytes, 280 * 1024 * 1024);
        assert_eq!(regions.top[0].swapped_bytes, 12 * 1024 * 1024);
        assert_eq!(regions.top[0].region_count, 12 * 1024);
        assert_eq!(regions.top[1].resident_bytes, 1024);
    }

    #[test]
    fn regions_without_dirty_or_swapped_bytes_are_dropped_and_only_the_top_are_kept() {
        let mut table = String::from(
            "Physical footprint:         1G\n                     VIRTUAL   RESIDENT    DIRTY   SWAPPED   REGION\nREGION TYPE          SIZE      SIZE       SIZE    SIZE       SIZE\n=============== ========== ========== ========== ========== ==========\n",
        );
        table.push_str("Zero Region 1K 1K 0K 0K 1\n");
        for index in 0..14 {
            table.push_str(&format!("Region {index:02} 1M 1M {}K 0K 1\n", index + 1));
        }
        table.push_str("=============== ========== ========== ========== ========== ==========\n");
        let regions = parse_vmmap_summary(&table);
        assert_eq!(regions.top.len(), TOP_REGIONS);
        assert!(
            regions
                .top
                .iter()
                .all(|region| region.name != "Zero Region")
        );
        let dirty: Vec<u64> = regions
            .top
            .iter()
            .map(|region| region.dirty_bytes)
            .collect();
        let mut sorted = dirty.clone();
        sorted.sort_unstable_by(|a, b| b.cmp(a));
        assert_eq!(dirty, sorted);
        assert_eq!(regions.top[0].name, "Region 13");
        assert_eq!(regions.top[0].dirty_bytes, 14 * 1024);
        assert_eq!(regions.top[TOP_REGIONS - 1].name, "Region 02");
    }

    #[test]
    fn a_reading_without_a_region_table_is_empty_but_keeps_the_footprint() {
        let regions = parse_vmmap_summary("Physical footprint: 16M\nNothing here\n");
        assert_eq!(regions.footprint_bytes, Some(16 * 1024 * 1024));
        assert!(regions.top.is_empty());
    }

    #[test]
    fn a_reading_serializes_to_the_report_shape() {
        let json = FootprintRegionsReading::Regions(parse_vmmap_summary(SUMMARY)).to_json();
        assert_eq!(json["footprintBytes"], 4 * 1024 * 1024 * 1024u64);
        assert_eq!(json["top"][0]["name"], "MALLOC_NANO");
        assert_eq!(json["top"][0]["dirtyBytes"], 900 * 1024 * 1024);
        assert_eq!(
            FootprintRegionsReading::Error("no vmmap".to_owned()).to_json(),
            json!({"error": "no vmmap"})
        );
    }
}
