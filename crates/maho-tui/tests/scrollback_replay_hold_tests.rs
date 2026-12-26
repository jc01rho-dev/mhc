//! Port of senpi `packages/tui/test/scrollback-replay-hold.test.ts` (#2836): while a reply
//! streams, content that re-lays out rows above the viewport must not replay the whole
//! scrollback (ESC[3J + full rewrite); held frames repaint only the viewport, and the stale
//! rows are corrected exactly once at the next key press.

use std::cell::RefCell;
use std::rc::Rc;

use maho_tui::components::text::Text;
use maho_tui::tui::{
    Component, Container, RenderedFrame, ScrollbackReplayHold, TuiBase, publish_stable_rows,
};

use crate::common::CountingTerminal;
use crate::regression_3669_tests::{ScrollBuffer, buffer_rows};

/// A streamed table whose column width grows with each row, so every earlier row re-renders wider.
fn growing_table(rows: usize) -> String {
    let mut lines = vec!["| name | value |".to_string()];
    for row in 0..rows {
        lines.push(format!("| r{} | v{} |", "x".repeat(row), row));
    }
    let width = lines
        .iter()
        .map(|line| line.chars().count())
        .max()
        .unwrap_or(0);
    // Upstream pads with '.' (`line.padEnd(width, ".")`): `Text` already pads every row to the
    // terminal width with spaces, so space padding would leave earlier rows unchanged and the
    // frame would never re-lay out rows above the viewport.
    lines
        .iter()
        .map(|line| {
            let mut padded = line.clone();
            while padded.chars().count() < width {
                padded.push('.');
            }
            padded
        })
        .collect::<Vec<_>>()
        .join("\n")
}

struct Fixture {
    base: TuiBase,
    live: Rc<RefCell<Text>>,
}

impl Fixture {
    fn new(mux: bool, terminal: &mut CountingTerminal) -> Self {
        let mut base = TuiBase::new();
        base.set_mux_detector(Box::new(move || mux));
        let chat = Rc::new(RefCell::new(Container::new()));
        for index in 0..6 {
            chat.borrow_mut()
                .add_child(Rc::new(RefCell::new(Text::with_padding(
                    format!("earlier {index}"),
                    0,
                    0,
                ))));
        }
        let live = Rc::new(RefCell::new(Text::with_padding("", 0, 0)));
        chat.borrow_mut().add_child(live.clone());
        base.add_child(chat);
        base.add_child(Rc::new(RefCell::new(Text::with_padding(
            "> editor".to_string(),
            0,
            0,
        ))));
        base.prepare_start();
        base.after_terminal_start(terminal);
        base.do_render(terminal);
        Self { base, live }
    }

    fn stream(&mut self, rows: usize, terminal: &mut CountingTerminal) {
        self.live.borrow_mut().set_text(growing_table(rows));
        self.base.do_render(terminal);
    }
}

#[derive(Clone, Copy)]
enum Publication {
    Valid,
    Missing,
    Discarded,
    Empty,
    Invalid,
}

struct PublishedTranscript {
    settled: Vec<String>,
    streamed: usize,
    publication: Publication,
    prefix: bool,
}

impl PublishedTranscript {
    fn new(publication: Publication) -> Self {
        Self {
            settled: (0..20).map(|index| format!("settled {index}")).collect(),
            streamed: 0,
            publication,
            prefix: false,
        }
    }
}

impl Component for PublishedTranscript {
    fn render(&mut self, _width: usize) -> Vec<String> {
        let mut lines = Vec::new();
        if self.prefix {
            lines.push("component prefix".to_owned());
        }
        lines.extend(self.settled.iter().cloned());
        lines.push(format!("patch: {} lines", self.streamed));
        for line in self.streamed.saturating_sub(8)..self.streamed {
            lines.push(format!("+ line {line}"));
            for part in 0..line % 3 {
                lines.push(format!("  wrap {line}.{part}"));
            }
        }
        lines
    }

    fn render_frame(&mut self, width: usize) -> RenderedFrame {
        let lines = self.render(width);
        let start = if self.prefix { 1 } else { 0 };
        match self.publication {
            Publication::Valid => publish_stable_rows(lines, &self.settled, start),
            Publication::Missing => RenderedFrame::new(lines),
            Publication::Discarded => {
                drop(publish_stable_rows(lines.clone(), &self.settled, start));
                RenderedFrame::new(lines)
            }
            Publication::Empty => publish_stable_rows(lines, &[], start),
            Publication::Invalid => publish_stable_rows(lines, &["different".to_owned()], 0),
        }
    }
}

struct PublishedFixture {
    base: TuiBase,
    transcript: Rc<RefCell<PublishedTranscript>>,
    editor: Rc<RefCell<Text>>,
}

impl PublishedFixture {
    fn new(publication: Publication, terminal: &mut CountingTerminal) -> Self {
        let mut base = TuiBase::new();
        base.set_mux_detector(Box::new(|| false));
        base.add_child(Rc::new(RefCell::new(Text::with_padding(
            "header".to_owned(),
            0,
            0,
        ))));
        let mut published = PublishedTranscript::new(publication);
        published.prefix = true;
        let transcript = Rc::new(RefCell::new(published));
        let mut nested = Container::new();
        nested.add_child(transcript.clone());
        base.add_child(Rc::new(RefCell::new(nested)));
        let editor = Rc::new(RefCell::new(Text::with_padding(
            "> editor".to_owned(),
            0,
            0,
        )));
        base.add_child(editor.clone());
        base.prepare_start();
        base.after_terminal_start(terminal);
        base.do_render(terminal);
        base.set_scrollback_replay_hold(ScrollbackReplayHold::On);
        Self {
            base,
            transcript,
            editor,
        }
    }

    fn stream(&mut self, lines: usize, terminal: &mut CountingTerminal) {
        self.transcript.borrow_mut().streamed = lines;
        self.base.do_render(terminal);
    }
}

fn viewport_text(terminal: &CountingTerminal) -> String {
    // The ScrollBuffer model (shared with the 3669 tests), not the vt100 double: the unwind
    // after a full replay scrolls rows above the viewport into scrollback, which the
    // zero-scrollback vt100 drops, so the streamed and fresh screens diverge only in the
    // harness, not in the painted stream. Production output is asserted through the model.
    let mut buffer = ScrollBuffer::new(terminal.columns, terminal.rows);
    buffer.write(&terminal.out);
    buffer.viewport().join("\n")
}

#[test]
fn streams_relaying_out_table_without_scrollback_replay() {
    let mut terminal = CountingTerminal::new(60, 12);
    let mut fixture = Fixture::new(false, &mut terminal);
    fixture
        .base
        .set_scrollback_replay_hold(ScrollbackReplayHold::On);
    for rows in 1..=30 {
        fixture.stream(rows, &mut terminal);
    }
    assert_eq!(fixture.base.scrollback_replays(), 0);
    assert!(viewport_text(&terminal).contains("v29"));
}

#[test]
fn corrects_stale_rows_exactly_once_at_next_key_press() {
    let mut terminal = CountingTerminal::new(60, 12);
    let mut fixture = Fixture::new(false, &mut terminal);
    fixture
        .base
        .set_scrollback_replay_hold(ScrollbackReplayHold::On);
    for rows in 1..=30 {
        fixture.stream(rows, &mut terminal);
    }
    fixture
        .base
        .set_scrollback_replay_hold(ScrollbackReplayHold::UntilInput);
    fixture.base.do_render(&mut terminal);
    assert_eq!(
        fixture.base.scrollback_replays(),
        0,
        "no replay at turn end"
    );

    fixture.base.handle_terminal_input("a", false);
    fixture.base.do_render(&mut terminal);
    assert_eq!(
        fixture.base.scrollback_replays(),
        1,
        "one catch-up replay on the key press"
    );

    fixture.base.handle_terminal_input("b", false);
    fixture.base.do_render(&mut terminal);
    assert_eq!(fixture.base.scrollback_replays(), 1, "no second replay");
}

#[test]
fn still_replays_immediately_when_idle() {
    let mut terminal = CountingTerminal::new(60, 12);
    let mut fixture = Fixture::new(false, &mut terminal);
    for rows in 1..=30 {
        fixture.stream(rows, &mut terminal);
    }
    assert!(fixture.base.scrollback_replays() > 0);
}

#[test]
fn leaves_multiplexer_path_unchanged() {
    for hold in [false, true] {
        let mut terminal = CountingTerminal::new(60, 12);
        let mut fixture = Fixture::new(true, &mut terminal);
        if hold {
            fixture
                .base
                .set_scrollback_replay_hold(ScrollbackReplayHold::On);
        }
        for rows in 1..=30 {
            fixture.stream(rows, &mut terminal);
        }
        assert_eq!(fixture.base.scrollback_replays(), 0);
    }
}

#[test]
fn does_not_catch_up_on_terminal_reports() {
    let mut terminal = CountingTerminal::new(60, 12);
    let mut fixture = Fixture::new(false, &mut terminal);
    fixture
        .base
        .set_scrollback_replay_hold(ScrollbackReplayHold::On);
    for rows in 1..=30 {
        fixture.stream(rows, &mut terminal);
    }
    fixture
        .base
        .set_scrollback_replay_hold(ScrollbackReplayHold::UntilInput);
    for report in [
        "\x1b[<65;10;5M",
        "\x1b[?997;1n",
        "\x1b[6;20;10t",
        "\x1b]11;rgb:0000/0000/0000\x07",
        "\x1b[12;40R",
    ] {
        fixture.base.handle_terminal_input(report, false);
        fixture.base.do_render(&mut terminal);
    }
    assert_eq!(fixture.base.scrollback_replays(), 0);
}

#[test]
fn releases_hold_after_turn_so_later_updates_replay_again() {
    let mut terminal = CountingTerminal::new(60, 12);
    let mut fixture = Fixture::new(false, &mut terminal);
    fixture
        .base
        .set_scrollback_replay_hold(ScrollbackReplayHold::On);
    for rows in 1..=20 {
        fixture.stream(rows, &mut terminal);
    }
    fixture
        .base
        .set_scrollback_replay_hold(ScrollbackReplayHold::UntilInput);
    fixture.stream(21, &mut terminal);
    assert_eq!(
        fixture.base.scrollback_replays(),
        0,
        "still held before any key"
    );

    fixture.base.handle_terminal_input("a", false);
    fixture.base.do_render(&mut terminal);
    assert_eq!(
        fixture.base.scrollback_replays(),
        1,
        "the key catches up once"
    );
    for rows in 22..=30 {
        fixture.stream(rows, &mut terminal);
    }
    assert!(
        fixture.base.scrollback_replays() > 1,
        "released: idle updates replay again"
    );
}

#[test]
fn keeps_hold_across_reset_for_stop_handover() {
    let mut terminal = CountingTerminal::new(60, 12);
    let mut fixture = Fixture::new(false, &mut terminal);
    fixture
        .base
        .set_scrollback_replay_hold(ScrollbackReplayHold::On);
    for rows in 1..=15 {
        fixture.stream(rows, &mut terminal);
    }
    fixture.base.reset_for_stop();
    fixture.base.prepare_start();
    fixture.base.after_terminal_start(&mut terminal);
    fixture.base.reset_forced_render_state();
    fixture.base.do_render(&mut terminal);
    let clears = fixture.base.scrollback_replays();
    for rows in 16..=30 {
        fixture.stream(rows, &mut terminal);
    }
    assert_eq!(fixture.base.scrollback_replays(), clears);
}

#[test]
fn counts_legacy_alt_bracket_keys_as_keys() {
    for key in ["\x1b]", "\x1bP", "\x1b_"] {
        let mut terminal = CountingTerminal::new(60, 12);
        let mut fixture = Fixture::new(false, &mut terminal);
        fixture
            .base
            .set_scrollback_replay_hold(ScrollbackReplayHold::On);
        for rows in 1..=30 {
            fixture.stream(rows, &mut terminal);
        }
        fixture
            .base
            .set_scrollback_replay_hold(ScrollbackReplayHold::UntilInput);
        fixture.base.handle_terminal_input(key, false);
        fixture.base.do_render(&mut terminal);
        assert_eq!(fixture.base.scrollback_replays(), 1, "catch-up on {key:?}");
    }
}

#[test]
fn live_rows_do_not_replay_on_keys_until_hold_is_released() {
    let mut terminal = CountingTerminal::new(60, 12);
    let mut fixture = PublishedFixture::new(Publication::Valid, &mut terminal);
    for lines in 1..=30 {
        fixture
            .editor
            .borrow_mut()
            .set_text(format!("> typed {lines}"));
        fixture.stream(lines, &mut terminal);
        if lines % 3 == 0 {
            fixture.base.handle_terminal_input("x", false);
            fixture.base.do_render(&mut terminal);
        }
    }
    assert_eq!(fixture.base.scrollback_replays(), 0);
    assert!(
        !buffer_rows(&terminal)
            .iter()
            .any(|row| row == "patch: 30 lines")
    );

    fixture
        .base
        .set_scrollback_replay_hold(ScrollbackReplayHold::UntilInput);
    fixture.base.handle_terminal_input("a", false);
    fixture.base.do_render(&mut terminal);
    assert_eq!(fixture.base.scrollback_replays(), 1);
    // Windows suppresses ESC[3J by design, so the scrollback keeps the earlier copy there.
    #[cfg(not(windows))]
    {
        let rows = buffer_rows(&terminal);
        assert_eq!(
            rows.iter().filter(|row| *row == "patch: 30 lines").count(),
            1
        );
        assert_eq!(
            rows.iter()
                .filter(|row| row.starts_with("settled "))
                .count(),
            20
        );
    }
    fixture.base.handle_terminal_input("b", false);
    fixture.base.do_render(&mut terminal);
    assert_eq!(fixture.base.scrollback_replays(), 1);
}

#[test]
fn settled_change_stays_stale_after_a_later_live_change() {
    let mut terminal = CountingTerminal::new(60, 12);
    let mut fixture = PublishedFixture::new(Publication::Valid, &mut terminal);
    for lines in 1..=25 {
        fixture.stream(lines, &mut terminal);
    }
    // Like Ctrl+O expanding a finished card above the viewport: a settled row gains a line.
    fixture
        .transcript
        .borrow_mut()
        .settled
        .insert(3, "settled 2 detail".to_owned());
    fixture.base.do_render(&mut terminal);
    fixture.stream(26, &mut terminal);
    assert_eq!(fixture.base.scrollback_replays(), 0);

    fixture.base.handle_terminal_input("x", false);
    fixture.base.do_render(&mut terminal);
    assert_eq!(fixture.base.scrollback_replays(), 1);
    assert!(
        buffer_rows(&terminal)
            .iter()
            .any(|row| row == "settled 2 detail")
    );
}

#[test]
fn expanding_settled_rows_replays_on_the_next_key() {
    let mut terminal = CountingTerminal::new(60, 12);
    let mut fixture = PublishedFixture::new(Publication::Valid, &mut terminal);
    for lines in 1..=20 {
        fixture.stream(lines, &mut terminal);
    }
    fixture
        .transcript
        .borrow_mut()
        .settled
        .insert(3, "settled 2 detail".to_owned());
    fixture.base.do_render(&mut terminal);
    assert_eq!(fixture.base.scrollback_replays(), 0);

    fixture.base.handle_terminal_input("x", false);
    fixture.base.do_render(&mut terminal);
    assert_eq!(fixture.base.scrollback_replays(), 1);
    assert!(
        buffer_rows(&terminal)
            .iter()
            .any(|row| row == "settled 2 detail")
    );
}

#[test]
fn missing_discarded_empty_and_invalid_publications_do_not_leak_between_instances() {
    let mut first_terminal = CountingTerminal::new(60, 12);
    let mut first = PublishedFixture::new(Publication::Valid, &mut first_terminal);
    for lines in 1..=30 {
        first.stream(lines, &mut first_terminal);
    }

    for publication in [
        Publication::Missing,
        Publication::Discarded,
        Publication::Empty,
        Publication::Invalid,
    ] {
        let mut terminal = CountingTerminal::new(60, 12);
        let mut fixture = PublishedFixture::new(publication, &mut terminal);
        for lines in 1..=30 {
            fixture.stream(lines, &mut terminal);
        }
        fixture.base.handle_terminal_input("x", false);
        fixture.base.do_render(&mut terminal);
        assert_eq!(fixture.base.scrollback_replays(), 1);
        fixture.base.begin_stop(&mut terminal);
        fixture.base.reset_for_stop();
    }

    first.base.handle_terminal_input("x", false);
    first.base.do_render(&mut first_terminal);
    assert_eq!(first.base.scrollback_replays(), 0);
}

#[test]
fn publication_from_an_earlier_frame_is_not_reused() {
    let mut terminal = CountingTerminal::new(60, 12);
    let mut fixture = PublishedFixture::new(Publication::Valid, &mut terminal);
    for lines in 1..=30 {
        fixture.stream(lines, &mut terminal);
    }
    fixture.transcript.borrow_mut().publication = Publication::Missing;
    fixture.stream(31, &mut terminal);
    fixture.base.handle_terminal_input("x", false);
    fixture.base.do_render(&mut terminal);
    assert_eq!(fixture.base.scrollback_replays(), 1);
}

#[test]
fn another_components_publication_cannot_classify_unpublished_rows_as_live() {
    let mut terminal = CountingTerminal::new(60, 12);
    let mut base = TuiBase::new();
    base.set_mux_detector(Box::new(|| false));
    base.add_child(Rc::new(RefCell::new(PublishedTranscript::new(
        Publication::Valid,
    ))));
    let unpublished = Rc::new(RefCell::new(PublishedTranscript::new(Publication::Missing)));
    base.add_child(unpublished.clone());
    base.add_child(Rc::new(RefCell::new(Text::with_padding(
        "> editor".to_owned(),
        0,
        0,
    ))));
    base.prepare_start();
    base.after_terminal_start(&mut terminal);
    base.do_render(&mut terminal);
    base.set_scrollback_replay_hold(ScrollbackReplayHold::On);
    for lines in 1..=30 {
        unpublished.borrow_mut().streamed = lines;
        base.do_render(&mut terminal);
    }
    base.handle_terminal_input("x", false);
    base.do_render(&mut terminal);
    assert_eq!(base.scrollback_replays(), 1);
}

#[test]
fn explicit_catch_up_replays_live_rows_once_without_releasing_hold() {
    let mut terminal = CountingTerminal::new(60, 12);
    let mut fixture = PublishedFixture::new(Publication::Valid, &mut terminal);
    for lines in 1..=30 {
        fixture.stream(lines, &mut terminal);
    }
    fixture.base.catch_up_scrollback();
    fixture.base.do_render(&mut terminal);
    fixture.base.catch_up_scrollback();
    fixture.base.do_render(&mut terminal);
    assert_eq!(fixture.base.scrollback_replays(), 1);
    fixture.stream(31, &mut terminal);
    fixture.base.handle_terminal_input("x", false);
    fixture.base.do_render(&mut terminal);
    assert_eq!(fixture.base.scrollback_replays(), 1);
}

// Windows resizes preserve the scrollback by repainting the viewport (senpi#9402), so the
// resize-replay path this test covers is the non-Windows one.
#[cfg(not(windows))]
#[test]
fn resize_replays_stale_rows_then_keeps_new_live_changes_held() {
    let mut terminal = CountingTerminal::new(60, 12);
    let mut fixture = PublishedFixture::new(Publication::Valid, &mut terminal);
    for lines in 1..=30 {
        fixture.stream(lines, &mut terminal);
    }
    terminal.columns = 61;
    fixture.base.do_render(&mut terminal);
    assert_eq!(fixture.base.scrollback_replays(), 1);
    fixture.stream(31, &mut terminal);
    fixture.base.handle_terminal_input("x", false);
    fixture.base.do_render(&mut terminal);
    assert_eq!(fixture.base.scrollback_replays(), 1);
    fixture
        .base
        .set_scrollback_replay_hold(ScrollbackReplayHold::UntilInput);
    fixture.base.handle_terminal_input("a", false);
    fixture.base.do_render(&mut terminal);
    assert_eq!(fixture.base.scrollback_replays(), 2);
}

#[cfg(not(windows))]
#[test]
fn resize_with_a_pending_catch_up_replays_only_once() {
    let mut terminal = CountingTerminal::new(60, 12);
    let mut fixture = PublishedFixture::new(Publication::Valid, &mut terminal);
    for lines in 1..=30 {
        fixture.stream(lines, &mut terminal);
    }
    fixture
        .base
        .set_scrollback_replay_hold(ScrollbackReplayHold::UntilInput);
    fixture.base.handle_terminal_input("a", false);
    terminal.columns = 61;
    fixture.base.do_render(&mut terminal);
    fixture.base.handle_terminal_input("b", false);
    fixture.base.do_render(&mut terminal);
    assert_eq!(fixture.base.scrollback_replays(), 1);
}

#[test]
fn stopping_and_restarting_discards_stale_frame_metadata() {
    let mut terminal = CountingTerminal::new(60, 12);
    let mut fixture = PublishedFixture::new(Publication::Valid, &mut terminal);
    for lines in 1..=30 {
        fixture.stream(lines, &mut terminal);
    }
    fixture.base.begin_stop(&mut terminal);
    fixture.base.reset_for_stop();
    fixture.transcript.borrow_mut().publication = Publication::Missing;
    fixture.base.prepare_start();
    fixture.base.after_terminal_start(&mut terminal);
    fixture.base.do_render(&mut terminal);
    fixture.base.handle_terminal_input("x", false);
    fixture.base.do_render(&mut terminal);
    assert_eq!(fixture.base.scrollback_replays(), 0);

    fixture.stream(31, &mut terminal);
    fixture.base.handle_terminal_input("y", false);
    fixture.base.do_render(&mut terminal);
    assert_eq!(fixture.base.scrollback_replays(), 1);
}

/// Non-hold grow/shrink, upstream's observable: growing replays the scrollback
/// (`ESC[3J`) once rows move above the viewport, so the earlier rows are gone from
/// scrollback; shrinking then clears the stale tail differentially. The final screen
/// is the last content rows plus blanks -- not a fresh render, which never scrolled.
/// (tui.ts @6bb1d579da: replay dispatch `lineCountDelta !== 0`, shrink tail-clear in
/// the differential path; no upstream test asserts fresh-render equality here.)
#[test]
fn non_hold_grow_then_shrink_matches_upstream_screen() {
    let mut terminal = CountingTerminal::new(60, 12);
    let mut fixture = Fixture::new(false, &mut terminal);
    for rows in 1..=30 {
        fixture.stream(rows, &mut terminal);
    }
    for rows in (1..30).rev() {
        fixture.stream(rows, &mut terminal);
    }
    let streamed = viewport_text(&terminal);
    let expected = "| name | value |\n| r | v0 |......\n> editor\n\n\n\n\n\n\n\n\n";
    assert_eq!(
        streamed, expected,
        "grow replays (earlier rows cleared), shrink clears the tail differentially"
    );
    assert!(
        fixture.base.scrollback_replays() > 0,
        "grow replayed the scrollback at least once"
    );
}
