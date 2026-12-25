//! Port of senpi `packages/tui/src/overlay-images.ts`.

use std::collections::BTreeMap;

use crate::terminal_image::{get_kitty_image_metadata, get_kitty_transmission, is_image_line};
use crate::tui::OverlayBounds;
use crate::utils::{extract_ansi_code, visible_width};

struct ImagePlacement {
    start: usize,
    end: usize,
    row: i64,
    width: usize,
    height: usize,
}

fn placement(line: &str, row: i64) -> Option<ImagePlacement> {
    if let Some(kitty) = get_kitty_transmission(line) {
        // Virtual placements are ordinary placeholder cells, clipped by the text compositor.
        if kitty.controls.split(',').any(|control| control == "U=1") {
            return None;
        }
        let metadata = get_kitty_image_metadata(line);
        let field = |key: &str| -> Option<usize> {
            let prefix = format!("{key}=");
            kitty
                .controls
                .split(',')
                .find_map(|control| control.strip_prefix(&prefix))
                .and_then(|value| value.parse::<usize>().ok())
                .filter(|value| *value > 0)
        };
        let width = field("c")
            .or_else(|| metadata.map(|metadata| metadata.columns as usize))
            .unwrap_or(usize::MAX);
        let height = field("r")
            .or_else(|| metadata.map(|metadata| metadata.rows as usize))
            .unwrap_or(1);
        return Some(ImagePlacement {
            start: kitty.start,
            end: kitty.end,
            row,
            width,
            height,
        });
    }

    // iTerm2 reserves blank rows above the OSC, then moves up to the first one to paint.
    let marker = "\x1b]1337;File=";
    let mut search = 0;
    while let Some(relative) = line[search..].find(marker) {
        let osc_index = search + relative;
        let after_marker = &line[osc_index + marker.len()..];
        let Some(colon) = after_marker.find(':') else {
            search = osc_index + marker.len();
            continue;
        };
        let params = &after_marker[..colon];
        let wrapper_start = if line[..osc_index].ends_with("\x1bPtmux;\x1b") {
            osc_index - "\x1bPtmux;\x1b".len()
        } else {
            osc_index
        };
        let (match_start, up) = {
            let before = &line[..wrapper_start];
            let bytes = before.as_bytes();
            let mut digits_start = wrapper_start;
            if bytes.last() == Some(&b'A') {
                let mut cursor = bytes.len().saturating_sub(1);
                while cursor > 0 && bytes[cursor - 1].is_ascii_digit() {
                    cursor -= 1;
                }
                if cursor + 1 < bytes.len()
                    && cursor >= 2
                    && bytes[cursor - 1] == b'['
                    && bytes[cursor - 2] == 0x1b
                {
                    digits_start = cursor - 2;
                }
            }
            if digits_start < wrapper_start {
                let digits = &before[digits_start + 2..wrapper_start - 1];
                let up = digits.parse::<usize>().unwrap_or(0);
                (digits_start, up)
            } else {
                (wrapper_start, 0)
            }
        };
        let command_start = wrapper_start;
        let Some(command) = extract_ansi_code(line, command_start) else {
            search = osc_index + marker.len();
            continue;
        };
        let width = params
            .split(';')
            .find_map(|param| param.strip_prefix("width="))
            .and_then(|value| value.parse::<usize>().ok())
            .filter(|value| *value > 0)
            .unwrap_or(usize::MAX);
        return Some(ImagePlacement {
            start: match_start,
            end: command_start + command.len(),
            row: row.saturating_sub(i64::try_from(up).unwrap_or(i64::MAX)),
            width,
            height: up.saturating_add(1),
        });
    }
    None
}

/// The cell just past `length` cells from `start`. Sizes come from the terminal sequence, and
/// `usize::MAX` stands for senpi's `Infinity`, so the sum saturates instead of overflowing.
fn edge(start: i64, length: usize) -> i64 {
    start.saturating_add(i64::try_from(length).unwrap_or(i64::MAX))
}

/// Resolve images in the layer just painted against all panels above it.
pub fn prepare_overlay_images(
    lines: &mut [String],
    viewport_start: usize,
    panels: &[OverlayBounds],
    layer: usize,
    adjacent: &mut BTreeMap<usize, String>,
) {
    // The base layer starts at the viewport; later layers only introduce images on their own rows.
    let previous = layer.checked_sub(1).and_then(|index| panels.get(index));
    let start = viewport_start as i64 + previous.map_or(0, |panel| panel.row);
    let end = match previous {
        Some(panel) => (start + panel.height as i64).min(lines.len() as i64),
        None => lines.len() as i64,
    };
    let start = start.max(0);
    if start >= end {
        return;
    }
    for (index, slot) in lines
        .iter_mut()
        .enumerate()
        .take(end as usize)
        .skip(start as usize)
    {
        let line = slot.clone();
        if !is_image_line(&line) {
            continue;
        }
        let anchor = index as i64 - viewport_start as i64;
        let Some(image) = placement(&line, anchor) else {
            continue;
        };
        let col = visible_width(&line[..image.start]);
        let mut beside = false;
        let mut covered = false;
        for panel in &panels[layer.min(panels.len())..] {
            if panel.height == 0 || panel.width == 0 {
                continue;
            }
            let panel_bottom = edge(panel.row, panel.height);
            if image.row >= panel_bottom || edge(image.row, image.height) <= panel.row {
                continue;
            }
            let col = col as i64;
            if col < edge(panel.col, panel.width) && edge(col, image.width) > panel.col {
                covered = true;
                break;
            }
            if anchor >= panel.row && anchor < panel_bottom {
                beside = true;
            }
        }
        if !covered && !beside {
            continue;
        }
        let sequence = &line[image.start..image.end];
        *slot = format!("{}{}", &line[..image.start], &line[image.end..]);
        // Paint disjoint anchors after the text so padding cannot erase the image or inherit its cursor motion.
        // Several layers can each leave an image on this row; senpi's `Map.set` keeps only the last one.
        if !covered {
            adjacent
                .entry(index)
                .or_default()
                .push_str(&format!("\x1b[{}G{sequence}", col + 1));
        }
    }
}
