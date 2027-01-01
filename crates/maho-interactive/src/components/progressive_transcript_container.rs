//! Port of `components/progressive-transcript-container.ts`.
//!
//! senpi warms the deferred head from `setImmediate` macrotasks. A native renderer has no such
//! scheduler and must not widen the frame it is about to paint, so `render` returns the published
//! tail range and the host drives hydration by calling [`ProgressiveTranscriptContainer::warm_next_chunk`]
//! on its own loop — warming offscreen children into their width caches before publishing the full
//! transcript once.
//!
//! Child lines are not cached across paints. Tool cards, bash output, and other children mutate
//! in place without a new child set and without `invalidate`, so a second paint must call `render`
//! again or those updates never appear.
use std::cell::RefCell;
use std::rc::Rc;

use maho_tui::tui::{Component, Container, RenderedFrame};

pub const DEFAULT_TAIL_BUDGET: usize = 60;
pub const DEFAULT_WARM_CHUNK_SIZE: usize = 100;

const PENDING_FIRST_PAINT: usize = usize::MAX;

pub struct ProgressiveTranscriptOptions {
    pub tail_budget: usize,
    pub warm_chunk_size: usize,
    pub request_render: Rc<dyn Fn()>,
}

pub struct ProgressiveTranscriptContainer {
    children: Container,
    tail_budget: usize,
    warm_chunk_size: usize,
    request_render: Rc<dyn Fn()>,
    published_from: usize,
    warmed_from: usize,
    hydration_halted: bool,
    last_render_width: Option<usize>,
    in_render: bool,
    rearm_on_resize_suppressed: bool,
}

impl ProgressiveTranscriptContainer {
    pub fn new(options: ProgressiveTranscriptOptions) -> Self {
        Self {
            children: Container::new(),
            tail_budget: options.tail_budget,
            warm_chunk_size: options.warm_chunk_size,
            request_render: options.request_render,
            published_from: PENDING_FIRST_PAINT,
            warmed_from: PENDING_FIRST_PAINT,
            hydration_halted: false,
            last_render_width: None,
            in_render: false,
            rearm_on_resize_suppressed: false,
        }
    }

    pub fn children_mut(&mut self) -> &mut Vec<Rc<RefCell<dyn Component>>> {
        &mut self.children.children
    }

    pub fn add_child(&mut self, component: Rc<RefCell<dyn Component>>) {
        self.children.add_child(component);
    }

    pub fn is_fully_hydrated(&self) -> bool {
        (self.published_from == 0 && self.warmed_from == 0) || self.hydration_halted
    }

    pub fn can_warm(&self) -> bool {
        if self.hydration_halted || self.warm_chunk_size == 0 || self.in_render {
            return false;
        }
        !self.is_fully_hydrated()
            && self.warmed_from != PENDING_FIRST_PAINT
            && self.warmed_from > 0
            && self.last_render_width.is_some()
    }

    pub fn rearm(&mut self) {
        self.published_from = PENDING_FIRST_PAINT;
        self.warmed_from = PENDING_FIRST_PAINT;
        self.hydration_halted = false;
    }

    pub fn set_rearm_on_resize_suppressed(&mut self, suppressed: bool) {
        self.rearm_on_resize_suppressed = suppressed;
    }

    /// Immediately expose all deferred children (for example, when the user opens
    /// transcript search or scrolls to the top of the published tail).
    pub fn publish_all(&mut self) -> bool {
        if self.published_from == 0 && self.warmed_from == 0 {
            return false;
        }
        self.published_from = 0;
        self.warmed_from = 0;
        (self.request_render)();
        true
    }

    fn render_range(
        &mut self,
        from: usize,
        to: usize,
        width: usize,
        settled_children: usize,
    ) -> RenderedFrame {
        let mut frame = RenderedFrame::new(Vec::new());
        let mut settled_rows = 0;
        for index in from..to {
            let Some(child) = self.children.children.get(index) else {
                continue;
            };
            let child_frame = child.borrow_mut().render_frame(width);
            frame.append_child(child_frame, child);
            if index < settled_children {
                settled_rows = frame.lines().len();
            }
        }
        frame.publish_settled_rows(0, settled_rows);
        frame
    }

    fn visible_bounds(&mut self, total: usize) -> (usize, usize) {
        if self.published_from == 0 || total == 0 {
            self.published_from = 0;
            self.warmed_from = 0;
            return (0, total);
        }
        let first_visible = total.saturating_sub(self.tail_budget);
        if first_visible == 0 {
            self.published_from = 0;
            self.warmed_from = 0;
            return (0, total);
        }
        if self.published_from == PENDING_FIRST_PAINT {
            self.published_from = first_visible;
            self.warmed_from = first_visible;
        } else {
            self.published_from = self.published_from.min(first_visible);
            self.warmed_from = self.warmed_from.min(self.published_from);
        }
        (self.published_from, total)
    }

    /// Render with the leading `settled_children` published as settled rows (senpi
    /// `publishStableRows` over the leading children that report a render revision).
    pub fn render_settled_frame(&mut self, width: usize, settled_children: usize) -> RenderedFrame {
        self.in_render = true;
        let frame = self.render_visible_frame(width, settled_children);
        self.in_render = false;
        frame
    }

    fn render_visible_frame(&mut self, width: usize, settled_children: usize) -> RenderedFrame {
        let total = self.children.children.len();
        let width_changed = self.last_render_width.is_some_and(|prev| prev != width);
        if width_changed && !self.rearm_on_resize_suppressed && total > self.tail_budget {
            // PERF-DIVERGENCE(senpi progressive-transcript-container.ts): upstream only hydrates
            // progressively on initial load/clear, so resizing a settled transcript synchronously
            // re-wraps every offscreen child in one frame. Re-arming on width change lays out only
            // the visible tail on the resize frame and warms offscreen children at the new width
            // in bounded chunks before publishing the full transcript once.
            self.rearm();
        }
        self.last_render_width = Some(width);
        let (from, to) = self.visible_bounds(total);
        // Full range keeps `Container::render_frame` (panic containment and the render-error log).
        // Every paint calls child `render_frame`: in-place tool, bash, and animation updates have no
        // container invalidation, so a line cache keyed on the child set would be stale.
        if from == 0 && to == total {
            let mut frame = self.children.render_frame(width);
            frame.publish_settled_rows(0, self.children.rendered_rows_before(settled_children));
            frame
        } else {
            self.render_range(from, to, width, settled_children)
        }
    }
}

impl Component for ProgressiveTranscriptContainer {
    fn render(&mut self, width: usize) -> Vec<String> {
        self.render_frame(width).into_lines()
    }

    fn render_frame(&mut self, width: usize) -> RenderedFrame {
        self.render_settled_frame(width, 0)
    }

    fn invalidate(&mut self) {
        self.children.invalidate();
    }

    fn dispose(&mut self) {
        self.hydration_halted = true;
        self.children.dispose();
    }
}

impl ProgressiveTranscriptContainer {
    /// One bounded hydration step. Warms the next deferred chunk into each child's own width
    /// cache while keeping `published_from` fixed until `warmed_from` reaches `0`.
    pub fn warm_next_chunk(&mut self) {
        let _ = self.warm_next_chunk_limited(self.warm_chunk_size);
    }

    /// Advance hydration by at most `limit` children. `render` sets `in_render`, so a warm that
    /// re-enters the paint call does not widen the frame it is already painting. Returns `true`
    /// when hydration just completed.
    pub(crate) fn warm_next_chunk_limited(&mut self, limit: usize) -> bool {
        if self.in_render
            || self.hydration_halted
            || limit == 0
            || self.warm_chunk_size == 0
            || self.warmed_from == 0
            || self.warmed_from == PENDING_FIRST_PAINT
        {
            return false;
        }
        let Some(width) = self.last_render_width else {
            return false;
        };
        let total = self.children.children.len();
        let chunk_end = self.warmed_from.min(total);
        let step = self.warm_chunk_size.min(limit);
        let chunk_start = chunk_end.saturating_sub(step);
        // PERF-DIVERGENCE(senpi progressive-transcript-container.ts): upstream lowers the exposed
        // watermark on every warm tick, which prepends rows above the viewport and triggers
        // O(N^2) scrollback replays in regular mode and redundant full-document clones in
        // fullscreen mode. Warming children into their width caches while keeping `published_from`
        // fixed until `warmed_from == 0` publishes the full transcript once.
        for index in chunk_start..chunk_end {
            if let Some(child) = self.children.children.get(index) {
                let _ = child.borrow_mut().render(width);
            }
        }
        self.warmed_from = chunk_start;
        if chunk_start == 0 {
            self.published_from = 0;
            (self.request_render)();
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    use maho_tui::tui::Component;

    use super::{ProgressiveTranscriptContainer, ProgressiveTranscriptOptions};

    struct LiveProbe {
        text: Rc<Cell<&'static str>>,
    }

    impl Component for LiveProbe {
        fn render(&mut self, _width: usize) -> Vec<String> {
            vec![self.text.get().to_owned()]
        }

        fn invalidate(&mut self) {}
    }

    fn container(tail_budget: usize, warm_chunk_size: usize) -> ProgressiveTranscriptContainer {
        ProgressiveTranscriptContainer::new(ProgressiveTranscriptOptions {
            tail_budget,
            warm_chunk_size,
            request_render: Rc::new(|| {}),
        })
    }

    /// Tool cards and Other children (bash output, animations) change text without a new child
    /// set and without `invalidate`. A second paint must show that text.
    #[test]
    fn second_render_shows_in_place_child_text_change() {
        let text = Rc::new(Cell::new("before"));
        let mut transcript = container(60, 100);
        transcript.add_child(Rc::new(RefCell::new(LiveProbe {
            text: Rc::clone(&text),
        })));
        assert_eq!(transcript.render(48), vec!["before".to_owned()]);
        text.set("after");
        assert_eq!(transcript.render(48), vec!["after".to_owned()]);
    }

    struct WidthCachedRow {
        id: usize,
        cached_width: Option<usize>,
        cached_lines: Vec<String>,
        layout_calls: Rc<Cell<usize>>,
    }

    impl WidthCachedRow {
        fn new(id: usize, layout_calls: Rc<Cell<usize>>) -> Self {
            Self {
                id,
                cached_width: None,
                cached_lines: Vec::new(),
                layout_calls,
            }
        }
    }

    impl Component for WidthCachedRow {
        fn render(&mut self, width: usize) -> Vec<String> {
            if self.cached_width == Some(width) {
                return self.cached_lines.clone();
            }
            self.layout_calls.set(self.layout_calls.get() + 1);
            let lines = vec![format!("turn-{:04}-w{width}", self.id)];
            self.cached_width = Some(width);
            self.cached_lines = lines.clone();
            lines
        }

        fn invalidate(&mut self) {
            self.cached_width = None;
            self.cached_lines.clear();
        }
    }

    #[test]
    fn warming_keeps_published_tail_until_complete_then_publishes_full_transcript() {
        let render_requests = Rc::new(Cell::new(0usize));
        let requests_cb = Rc::clone(&render_requests);
        let mut transcript = ProgressiveTranscriptContainer::new(ProgressiveTranscriptOptions {
            tail_budget: 10,
            warm_chunk_size: 100,
            request_render: Rc::new(move || requests_cb.set(requests_cb.get() + 1)),
        });
        let layout_calls = Rc::new(Cell::new(0usize));
        for id in 0..34 {
            transcript.add_child(Rc::new(RefCell::new(WidthCachedRow::new(
                id,
                Rc::clone(&layout_calls),
            ))));
        }

        let first = transcript.render(80);
        assert_eq!(first.len(), 10);
        assert_eq!(first[0], "turn-0024-w80");
        assert_eq!(layout_calls.get(), 10);
        assert!(!transcript.is_fully_hydrated());

        // First two warm ticks warm 8 children each into their caches without widening `render`.
        assert!(!transcript.warm_next_chunk_limited(8));
        assert_eq!(layout_calls.get(), 18);
        assert_eq!(render_requests.get(), 0);
        assert_eq!(transcript.render(80), first);

        assert!(!transcript.warm_next_chunk_limited(8));
        assert_eq!(layout_calls.get(), 26);
        assert_eq!(render_requests.get(), 0);
        assert_eq!(transcript.render(80), first);

        // Final warm tick completes hydration and fires a single render request.
        assert!(transcript.warm_next_chunk_limited(8));
        assert_eq!(layout_calls.get(), 34);
        assert_eq!(render_requests.get(), 1);
        assert!(transcript.is_fully_hydrated());

        let settled = transcript.render(80);
        assert_eq!(settled.len(), 34);
        assert_eq!(settled[0], "turn-0000-w80");
        assert_eq!(settled[33], "turn-0033-w80");
        // Final publish reused all warmed caches.
        assert_eq!(layout_calls.get(), 34);
    }

    #[test]
    fn appending_children_during_hydration_renders_new_tail_without_widening_head() {
        let mut transcript = container(10, 100);
        let layout_calls = Rc::new(Cell::new(0usize));
        for id in 0..30 {
            transcript.add_child(Rc::new(RefCell::new(WidthCachedRow::new(
                id,
                Rc::clone(&layout_calls),
            ))));
        }

        let first = transcript.render(80);
        assert_eq!(first.len(), 10);
        assert_eq!(first[0], "turn-0020-w80");

        assert!(!transcript.warm_next_chunk_limited(8));
        // Simulate user message + streaming assistant message appended while hydrating.
        transcript.add_child(Rc::new(RefCell::new(WidthCachedRow::new(
            30,
            Rc::clone(&layout_calls),
        ))));
        transcript.add_child(Rc::new(RefCell::new(WidthCachedRow::new(
            31,
            Rc::clone(&layout_calls),
        ))));

        let during = transcript.render(80);
        assert_eq!(during.len(), 12);
        assert_eq!(during[0], "turn-0020-w80");
        assert_eq!(during[11], "turn-0031-w80");

        while !transcript.is_fully_hydrated() {
            transcript.warm_next_chunk_limited(8);
        }
        let settled = transcript.render(80);
        assert_eq!(settled.len(), 32);
        assert_eq!(settled[0], "turn-0000-w80");
        assert_eq!(settled[31], "turn-0031-w80");
    }

    #[test]
    fn resize_rearms_and_cancels_stale_warming() {
        let mut transcript = container(10, 100);
        let layout_calls = Rc::new(Cell::new(0usize));
        for id in 0..40 {
            transcript.add_child(Rc::new(RefCell::new(WidthCachedRow::new(
                id,
                Rc::clone(&layout_calls),
            ))));
        }

        let _ = transcript.render(120);
        while !transcript.is_fully_hydrated() {
            transcript.warm_next_chunk_limited(8);
        }
        assert_eq!(transcript.render(120).len(), 40);
        let before_resize = layout_calls.get();

        // First resize lays out only the tail (10 children) instead of all 40.
        let resized_100 = transcript.render(100);
        assert_eq!(resized_100.len(), 10);
        assert_eq!(resized_100[0], "turn-0030-w100");
        assert_eq!(layout_calls.get() - before_resize, 10);
        assert!(!transcript.is_fully_hydrated());

        // Partial warm at width 100, then another quick resize to 90 cancels width-100 warming.
        transcript.warm_next_chunk_limited(8);
        let before_second_resize = layout_calls.get();
        let resized_90 = transcript.render(90);
        assert_eq!(resized_90.len(), 10);
        assert_eq!(resized_90[0], "turn-0030-w90");
        assert_eq!(layout_calls.get() - before_second_resize, 10);

        while !transcript.is_fully_hydrated() {
            transcript.warm_next_chunk_limited(8);
        }
        let settled = transcript.render(90);
        assert_eq!(settled.len(), 40);
        assert_eq!(settled[0], "turn-0000-w90");
        assert_eq!(settled[39], "turn-0039-w90");
    }

    #[test]
    fn resize_does_not_rearm_when_suppressed() {
        let mut transcript = container(10, 100);
        let layout_calls = Rc::new(Cell::new(0usize));
        for id in 0..40 {
            transcript.add_child(Rc::new(RefCell::new(WidthCachedRow::new(
                id,
                Rc::clone(&layout_calls),
            ))));
        }

        let _ = transcript.render(120);
        while !transcript.is_fully_hydrated() {
            transcript.warm_next_chunk_limited(8);
        }
        assert_eq!(transcript.render(120).len(), 40);

        transcript.set_rearm_on_resize_suppressed(true);
        let resized = transcript.render(100);
        assert_eq!(resized.len(), 40);
        assert!(transcript.is_fully_hydrated());
    }

    #[test]
    fn publish_all_immediately_exposes_deferred_history() {
        let mut transcript = container(10, 100);
        let layout_calls = Rc::new(Cell::new(0usize));
        for id in 0..40 {
            transcript.add_child(Rc::new(RefCell::new(WidthCachedRow::new(
                id,
                Rc::clone(&layout_calls),
            ))));
        }

        assert_eq!(transcript.render(80).len(), 10);
        assert!(!transcript.is_fully_hydrated());
        assert!(transcript.can_warm());
        assert!(transcript.publish_all());
        assert!(transcript.is_fully_hydrated());
        assert!(!transcript.can_warm());
        assert_eq!(transcript.render(80).len(), 40);
    }

    #[test]
    fn regular_mode_suppressed_resize_renders_full_transcript_across_quick_resizes_and_return() {
        let mut transcript = container(10, 100);
        let layout_calls = Rc::new(Cell::new(0usize));
        for id in 0..40 {
            transcript.add_child(Rc::new(RefCell::new(WidthCachedRow::new(
                id,
                Rc::clone(&layout_calls),
            ))));
        }

        let _ = transcript.render(120);
        while transcript.can_warm() {
            let _ = transcript.warm_next_chunk_limited(8);
        }
        assert!(transcript.is_fully_hydrated());
        assert!(!transcript.can_warm());

        // Regular mode keeps base resize behavior: no deferred warming and every width change
        // (including returning to the initial width after intermediate sizes) renders the full
        // transcript immediately.
        transcript.set_rearm_on_resize_suppressed(true);
        for width in [100usize, 140, 90, 160, 120] {
            let lines = transcript.render(width);
            assert_eq!(lines.len(), 40);
            assert_eq!(lines[0], format!("turn-0000-w{width}"));
            assert_eq!(lines[39], format!("turn-0039-w{width}"));
            assert!(transcript.is_fully_hydrated());
            assert!(!transcript.can_warm());
        }
    }

    #[test]
    fn resize_during_hydration_preserves_every_child_once_in_order() {
        for suppressed in [false, true] {
            let mut transcript = container(10, 100);
            let layout_calls = Rc::new(Cell::new(0usize));
            for id in 0..50 {
                transcript.add_child(Rc::new(RefCell::new(WidthCachedRow::new(
                    id,
                    Rc::clone(&layout_calls),
                ))));
            }
            transcript.set_rearm_on_resize_suppressed(suppressed);

            let first = transcript.render(120);
            assert_eq!(first.len(), 10);
            assert!(transcript.can_warm());
            assert!(!transcript.warm_next_chunk_limited(8));

            // Resize while hydration is still in progress.
            let resized = transcript.render(100);
            assert_eq!(resized.len(), 10);
            assert_eq!(resized[0], "turn-0040-w100");
            assert_eq!(resized[9], "turn-0049-w100");

            while transcript.can_warm() {
                let _ = transcript.warm_next_chunk_limited(8);
            }
            assert!(transcript.is_fully_hydrated());
            let settled = transcript.render(100);
            let expected: Vec<String> = (0..50).map(|id| format!("turn-{id:04}-w100")).collect();
            assert_eq!(settled, expected);
        }
    }

    #[test]
    fn can_warm_is_false_when_no_progress_possible() {
        let mut zero_chunk = container(10, 0);
        let layout_calls = Rc::new(Cell::new(0usize));
        for id in 0..30 {
            zero_chunk.add_child(Rc::new(RefCell::new(WidthCachedRow::new(
                id,
                Rc::clone(&layout_calls),
            ))));
        }
        let _ = zero_chunk.render(80);
        assert!(!zero_chunk.can_warm());

        let mut halted = container(10, 100);
        for id in 0..30 {
            halted.add_child(Rc::new(RefCell::new(WidthCachedRow::new(
                id,
                Rc::clone(&layout_calls),
            ))));
        }
        let _ = halted.render(80);
        assert!(halted.can_warm());
        halted.dispose();
        assert!(!halted.can_warm());
    }
}
