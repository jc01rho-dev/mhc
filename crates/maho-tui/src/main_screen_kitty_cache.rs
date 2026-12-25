//! Port of senpi `packages/tui/src/main-screen-kitty-cache.ts` (senpi#9404).
//!
//! Keeps track of Kitty images already uploaded to the terminal so a main-screen scrollback
//! replay can delete only their placements (`a=d,d=i`) and re-place them with `a=p,q=1`
//! instead of retransmitting the whole payload. A terminal that lost the upload answers ENOENT;
//! the next replay then retransmits it once.

use std::collections::{HashMap, HashSet};

use crate::terminal_image::{
    delete_kitty_image, delete_kitty_image_placement, get_capabilities, get_kitty_image_placement,
    is_image_line,
};

fn is_virtual_placement(sequence: &str) -> bool {
    let mut index = 0;
    while let Some(found) = sequence[index..].find("U=1") {
        let start = index + found;
        let before_ok = start == 0 || sequence.as_bytes()[start - 1] == b',';
        let after = start + 3;
        let after_ok = after == sequence.len() || sequence.as_bytes()[after] == b',';
        if before_ok && after_ok {
            return true;
        }
        index = start + 1;
    }
    false
}

fn with_error_reporting(placement_line: &str) -> String {
    placement_line.replacen("\x1b_Ga=p,q=2,", "\x1b_Ga=p,q=1,", 1)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MainScreenKittyReplayPlan {
    pub deletion_sequence: String,
    pub lines: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KittyErrorConsumeResult {
    pub consumed: bool,
    pub needs_recovery: bool,
}

#[derive(Debug, Default)]
pub struct MainScreenKittyCache {
    uploaded: HashMap<u32, u64>,
    placed_for_replay: HashMap<u32, u64>,
    recovered_generations: HashMap<u32, u64>,
}

/// Parse senpi's `KITTY_ERROR_RESPONSE_PATTERN`:
/// `^\x1b_Gi=(\d+)(?:,[^;]*)?;(?!OK\x1b\\)[^\x1b]+\x1b\\$`.
fn kitty_error_image_id(data: &str) -> Option<u32> {
    let rest = data.strip_prefix("\x1b_Gi=")?;
    let digits_end = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits_end == 0 {
        return None;
    }
    let image_id: u32 = rest[..digits_end].parse().ok()?;
    let after_digits = &rest[digits_end..];
    let payload = if let Some(controls) = after_digits.strip_prefix(',') {
        let (_, payload) = controls.split_once(';')?;
        payload
    } else {
        after_digits.strip_prefix(';')?
    };
    let payload = payload.strip_suffix("\x1b\\")?;
    if payload.is_empty() || payload.contains('\x1b') || payload == "OK" {
        return None;
    }
    Some(image_id)
}

impl MainScreenKittyCache {
    pub fn note_lines(&mut self, lines: &[String]) {
        for line in lines {
            if !is_image_line(line) {
                continue;
            }
            let Some(placement) = get_kitty_image_placement(line) else {
                continue;
            };
            if is_virtual_placement(&placement.sequence) {
                continue;
            }
            self.uploaded
                .insert(placement.image_id, placement.transmission_generation);
        }
    }

    pub fn forget_ids(&mut self, ids: impl IntoIterator<Item = u32>) {
        for id in ids {
            self.uploaded.remove(&id);
            self.placed_for_replay.remove(&id);
        }
    }

    pub fn clear(&mut self) {
        self.uploaded.clear();
        self.placed_for_replay.clear();
        self.recovered_generations.clear();
    }

    pub fn consume_error_response(&mut self, data: &str) -> KittyErrorConsumeResult {
        let Some(image_id) = kitty_error_image_id(data) else {
            return KittyErrorConsumeResult {
                consumed: false,
                needs_recovery: false,
            };
        };
        let Some(placed_generation) = self.placed_for_replay.remove(&image_id) else {
            return KittyErrorConsumeResult {
                consumed: false,
                needs_recovery: false,
            };
        };
        self.uploaded.remove(&image_id);
        if self.recovered_generations.get(&image_id) == Some(&placed_generation) {
            return KittyErrorConsumeResult {
                consumed: true,
                needs_recovery: false,
            };
        }
        self.recovered_generations
            .insert(image_id, placed_generation);
        KittyErrorConsumeResult {
            consumed: true,
            needs_recovery: true,
        }
    }

    pub fn prepare_scrollback_replay(
        &mut self,
        new_lines: &[String],
        previous_ids: &HashSet<u32>,
        allow_placement_reuse: bool,
    ) -> MainScreenKittyReplayPlan {
        self.placed_for_replay.clear();
        let mut next_placements_by_line: HashMap<usize, (u32, u64, String)> = HashMap::new();
        let mut retained_generations: HashMap<u32, u64> = HashMap::new();

        for (row, line) in new_lines.iter().enumerate() {
            if line.is_empty() || !is_image_line(line) {
                continue;
            }
            let Some(placement) = get_kitty_image_placement(line) else {
                continue;
            };
            if is_virtual_placement(&placement.sequence) {
                continue;
            }
            retained_generations.insert(placement.image_id, placement.transmission_generation);
            next_placements_by_line.insert(
                row,
                (
                    placement.image_id,
                    placement.transmission_generation,
                    placement.replacement_line,
                ),
            );
        }

        let mut deletion_sequence = String::new();
        for id in previous_ids {
            let next_gen = retained_generations.get(id);
            if allow_placement_reuse && next_gen.is_some() && self.uploaded.get(id) == next_gen {
                deletion_sequence.push_str(&delete_kitty_image_placement(*id));
            } else {
                deletion_sequence.push_str(&delete_kitty_image(*id));
                self.uploaded.remove(id);
            }
        }

        let lines = new_lines
            .iter()
            .enumerate()
            .map(|(row, line)| {
                let Some((image_id, generation, replacement_line)) =
                    next_placements_by_line.get(&row)
                else {
                    return line.clone();
                };
                if allow_placement_reuse && self.uploaded.get(image_id) == Some(generation) {
                    self.placed_for_replay.insert(*image_id, *generation);
                    with_error_reporting(replacement_line)
                } else {
                    self.uploaded.insert(*image_id, *generation);
                    line.clone()
                }
            })
            .collect();

        MainScreenKittyReplayPlan {
            deletion_sequence,
            lines,
        }
    }

    /// Default reuse gate: tmux passthrough can silently reattach, leaving holes.
    pub fn allow_placement_reuse() -> bool {
        !get_capabilities().tmux_passthrough
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal_capabilities::ImageProtocol;
    use crate::terminal_image::{
        KittyEncodeOptions, KittyImageMetadata, TerminalCapabilities, encode_kitty,
        register_kitty_image_metadata, with_capabilities,
    };

    fn placement_line(image_id: u32, generation_payload: &str) -> String {
        register_kitty_image_metadata(KittyImageMetadata {
            image_id,
            columns: 2,
            rows: 1,
            width_px: 10,
            height_px: 10,
        });
        format!("\x1b_Ga=T,f=100,i={image_id};{generation_payload}\x1b\\")
    }

    #[test]
    fn parses_only_kitty_error_replies() {
        assert_eq!(
            kitty_error_image_id("\x1b_Gi=501;ENOENT: nope\x1b\\"),
            Some(501)
        );
        assert_eq!(
            kitty_error_image_id("\x1b_Gi=501,q=2;ENOENT\x1b\\"),
            Some(501)
        );
        assert_eq!(kitty_error_image_id("\x1b_Gi=501;OK\x1b\\"), None);
        assert_eq!(kitty_error_image_id("\x1b_Gi=abc;ENOENT\x1b\\"), None);
        assert_eq!(kitty_error_image_id("plain"), None);
    }

    /// The checked `sequence` is the command `get_kitty_image_placement` rebuilds from the image's
    /// controls, so it carries no payload and opens with `a=p,q=2,`; `encode_kitty` writes `U=1`
    /// ahead of the image id that every placement has.
    #[test]
    fn a_virtual_placement_is_neither_recorded_nor_replaced() {
        with_capabilities(
            TerminalCapabilities {
                images: Some(ImageProtocol::Kitty),
                ..Default::default()
            },
            || {
                let image = |image_id: u32, virtual_placement: bool| {
                    register_kitty_image_metadata(KittyImageMetadata {
                        image_id,
                        columns: 2,
                        rows: 1,
                        width_px: 10,
                        height_px: 10,
                    });
                    encode_kitty(
                        "AAAA",
                        &KittyEncodeOptions {
                            columns: Some(2),
                            rows: Some(1),
                            image_id: Some(image_id),
                            move_cursor: true,
                            virtual_placement,
                        },
                    )
                };
                let frame = [image(511, true), image(512, false)];
                let sequence = |line: &str| {
                    get_kitty_image_placement(line)
                        .expect("registered image")
                        .sequence
                };
                assert_eq!(sequence(&frame[0]), "\x1b_Ga=p,q=2,U=1,c=2,r=1,i=511\x1b\\");
                assert!(is_virtual_placement(&sequence(&frame[0])));
                assert!(!is_virtual_placement(&sequence(&frame[1])));

                let mut cache = MainScreenKittyCache::default();
                cache.note_lines(&frame);
                assert!(!cache.uploaded.contains_key(&511));
                assert!(cache.uploaded.contains_key(&512));
                let plan = cache.prepare_scrollback_replay(
                    &frame,
                    &[511, 512].into_iter().collect(),
                    true,
                );
                assert_eq!(plan.lines[0], frame[0]);
                assert!(plan.lines[1].contains("\x1b_Ga=p,q=1,"));
            },
        );
    }

    #[test]
    fn reuses_uploaded_placements_and_recovers_once_per_generation() {
        with_capabilities(
            TerminalCapabilities {
                images: Some(ImageProtocol::Kitty),
                ..Default::default()
            },
            || {
                let mut cache = MainScreenKittyCache::default();
                let first = placement_line(501, "payload");
                let sibling = placement_line(502, "payload");
                cache.note_lines(&[first.clone(), sibling.clone()]);
                let previous: HashSet<u32> = [501, 502].into_iter().collect();

                let plan = cache.prepare_scrollback_replay(
                    &[first.clone(), sibling.clone()],
                    &previous,
                    true,
                );
                assert!(
                    plan.deletion_sequence
                        .contains("\x1b_Ga=d,d=i,i=501,q=2\x1b\\")
                );
                assert!(!plan.deletion_sequence.contains("d=I"));
                assert!(plan.lines[0].contains("\x1b_Ga=p,q=1,"));

                let first_error = cache.consume_error_response("\x1b_Gi=501;ENOENT\x1b\\");
                assert_eq!(
                    first_error,
                    KittyErrorConsumeResult {
                        consumed: true,
                        needs_recovery: true
                    }
                );
                let recovery = cache.prepare_scrollback_replay(
                    &[first.clone(), sibling.clone()],
                    &previous,
                    true,
                );
                assert!(
                    recovery
                        .deletion_sequence
                        .contains("\x1b_Ga=d,d=I,i=501,q=2\x1b\\")
                );
                assert!(recovery.lines[0].contains("\x1b_Ga=T,"));
                assert!(recovery.lines[1].contains("\x1b_Ga=p,q=1,"));

                // A repeat ENOENT for the same generation is consumed but must not loop.
                let repeat =
                    cache.prepare_scrollback_replay(&[first], &[501].into_iter().collect(), true);
                assert!(repeat.lines[0].contains("\x1b_Ga=p,q=1,"));
                let repeat_error = cache.consume_error_response("\x1b_Gi=501;ENOENT\x1b\\");
                assert_eq!(
                    repeat_error,
                    KittyErrorConsumeResult {
                        consumed: true,
                        needs_recovery: false
                    }
                );
            },
        );
    }
}
