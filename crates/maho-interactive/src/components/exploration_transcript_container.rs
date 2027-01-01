//! Port of `components/exploration-transcript-container.ts`.
//!
//! senpi tests child identity with `instanceof`; Rust components erase their concrete type behind
//! `dyn Component`, so this container keeps the typed handle alongside each child instead.
use std::cell::RefCell;
use std::rc::Rc;

use maho_tui::tui::{Component, RenderedFrame, TuiMouseEvent, TuiMouseEventResult};
use serde_json::Value;

use super::assistant_message::AssistantMessageComponent;
use super::custom_entry::CustomEntryComponent;
use super::exploration_call::{ExplorationCall, exploration_call};
use super::exploration_group::ExplorationGroup;
use super::exploration_rules::project_rules_of_call;
use super::progressive_transcript_container::{
    ProgressiveTranscriptContainer, ProgressiveTranscriptOptions,
};
use super::tool_execution::ToolExecutionComponent;
use crate::theme::Theme;

pub enum TranscriptChild {
    Tool(Rc<RefCell<ToolExecutionComponent>>),
    Assistant(Rc<RefCell<AssistantMessageComponent>>),
    Entry(Rc<RefCell<CustomEntryComponent>>),
    Other(Rc<RefCell<dyn Component>>),
}

impl Clone for TranscriptChild {
    fn clone(&self) -> Self {
        match self {
            Self::Tool(component) => Self::Tool(Rc::clone(component)),
            Self::Assistant(component) => Self::Assistant(Rc::clone(component)),
            Self::Entry(component) => Self::Entry(Rc::clone(component)),
            Self::Other(component) => Self::Other(Rc::clone(component)),
        }
    }
}

impl TranscriptChild {
    fn is_settled(&self) -> bool {
        match self {
            Self::Tool(component) => component.borrow().is_settled(),
            Self::Assistant(component) => !component.borrow().is_streaming(),
            Self::Entry(_) | Self::Other(_) => true,
        }
    }

    fn component(&self) -> Rc<RefCell<dyn Component>> {
        match self {
            Self::Tool(component) => Rc::clone(component) as Rc<RefCell<dyn Component>>,
            Self::Assistant(component) => Rc::clone(component) as Rc<RefCell<dyn Component>>,
            Self::Entry(component) => Rc::clone(component) as Rc<RefCell<dyn Component>>,
            Self::Other(component) => Rc::clone(component),
        }
    }
}

pub type GroupEntry = (
    Rc<RefCell<ToolExecutionComponent>>,
    Rc<RefCell<ExplorationGroup>>,
);

/// Paint-path hydration must not lay out the full warm chunk (100) before the frame returns.
const PAINT_PATH_WARM_CAP: usize = 8;

pub struct ExplorationTranscriptContainer {
    children: Vec<TranscriptChild>,
    display: ProgressiveTranscriptContainer,
    theme: Theme,
    groups: Vec<GroupEntry>,
    projection_ptrs: Vec<usize>,
    assistant_detail: Vec<Option<bool>>,
    entry_snapshot: Vec<Option<Value>>,
    /// Per projected item (display child), the index in `children` where it starts.
    projection_starts: Vec<usize>,
    /// Times `render` walked the exploration projection (fully or from a restart point).
    #[cfg(test)]
    projection_walks: u64,
    /// Children visited across projection walks (an incremental restart visits only the suffix).
    #[cfg(test)]
    projection_visits: u64,
}

fn child_ptr(child: &TranscriptChild) -> usize {
    match child {
        TranscriptChild::Tool(component) => Rc::as_ptr(component) as *const () as usize,
        TranscriptChild::Assistant(component) => Rc::as_ptr(component) as *const () as usize,
        TranscriptChild::Entry(component) => Rc::as_ptr(component) as *const () as usize,
        TranscriptChild::Other(component) => Rc::as_ptr(component) as *const () as usize,
    }
}

impl ExplorationTranscriptContainer {
    pub fn new(options: ProgressiveTranscriptOptions, theme: Theme) -> Self {
        Self {
            children: Vec::new(),
            display: ProgressiveTranscriptContainer::new(options),
            theme,
            groups: Vec::new(),
            projection_ptrs: Vec::new(),
            assistant_detail: Vec::new(),
            entry_snapshot: Vec::new(),
            projection_starts: Vec::new(),
            #[cfg(test)]
            projection_walks: 0,
            #[cfg(test)]
            projection_visits: 0,
        }
    }

    pub fn is_fully_hydrated(&self) -> bool {
        self.display.is_fully_hydrated()
    }

    pub fn can_warm(&self) -> bool {
        self.display.can_warm()
    }

    pub fn publish_all(&mut self) -> bool {
        self.display.publish_all()
    }

    pub fn set_rearm_on_resize_suppressed(&mut self, suppressed: bool) {
        self.display.set_rearm_on_resize_suppressed(suppressed);
    }

    pub fn add_child(&mut self, child: TranscriptChild) {
        self.children.push(child);
    }

    /// A plain component child (senpi `addChild` with a non-exploration component).
    pub fn add_component(&mut self, child: Rc<RefCell<dyn Component>>) {
        self.add_child(TranscriptChild::Other(child));
    }

    pub fn children(&self) -> &[TranscriptChild] {
        &self.children
    }

    pub fn children_mut(&mut self) -> &mut Vec<TranscriptChild> {
        &mut self.children
    }

    /// Whether a projected exploration group still draws its spinner (senpi: a pending group
    /// requests frames on its own, without a working row or tool output).
    pub fn has_pending_exploration(&self) -> bool {
        self.groups
            .iter()
            .any(|(_, group)| group.borrow().is_pending())
    }

    /// Feeds the mode clock to the projected groups so their spinner glyph advances.
    pub fn tick_exploration_groups(&mut self, now_ms: f64) {
        for (_, group) in &self.groups {
            group.borrow_mut().set_now_ms(now_ms);
        }
    }

    /// senpi `clear`: drop the projection and its groups, re-arm hydration, then clear the children.
    pub fn clear(&mut self) {
        self.display.children_mut().clear();
        self.display.rearm();
        self.groups.clear();
        self.forget_projection();
        for child in self.children.drain(..) {
            child.component().borrow_mut().dispose();
        }
    }

    /// One bounded hydration step of the progressive display (senpi's `setImmediate` warm chunk).
    ///
    /// The host loop drives hydration with this and it is the only caller: moving the watermark by
    /// the full `warm_chunk_size` (100) would lay out 100 extra rows in one step, so a step
    /// advances at most [`PAINT_PATH_WARM_CAP`] children into their width caches. Returns `true`
    /// when this step published the full transcript.
    pub fn warm_next_chunk_completed(&mut self) -> bool {
        self.display.warm_next_chunk_limited(PAINT_PATH_WARM_CAP)
    }

    fn forget_projection(&mut self) {
        self.projection_ptrs.clear();
        self.assistant_detail.clear();
        self.entry_snapshot.clear();
        self.projection_starts.clear();
    }

    /// Leading children whose identity and projected inputs match what the last projection read.
    fn unchanged_children(&self) -> usize {
        let limit = self.projection_ptrs.len().min(self.children.len());
        for index in 0..limit {
            let child = &self.children[index];
            if child_ptr(child) != self.projection_ptrs[index] {
                return index;
            }
            match child {
                TranscriptChild::Tool(card) => {
                    if card.borrow().exploration_cache.borrow().is_none() {
                        return index;
                    }
                }
                TranscriptChild::Assistant(card) => {
                    let detail = card.borrow().is_exploration_detail();
                    if self.assistant_detail.get(index).copied() != Some(Some(detail)) {
                        return index;
                    }
                }
                TranscriptChild::Entry(card) => {
                    let current = &card.borrow().custom_entry;
                    match self.entry_snapshot.get(index) {
                        Some(Some(cached)) if cached == current => {}
                        _ => return index,
                    }
                }
                TranscriptChild::Other(_) => {}
            }
        }
        limit
    }

    fn remember_projection_from(&mut self, from: usize) {
        self.assistant_detail.truncate(from);
        self.entry_snapshot.truncate(from);
        self.projection_ptrs.truncate(from);
        for child in &self.children[from..] {
            self.assistant_detail.push(match child {
                TranscriptChild::Assistant(card) => Some(card.borrow().is_exploration_detail()),
                _ => None,
            });
            self.entry_snapshot.push(match child {
                TranscriptChild::Entry(card) => Some(card.borrow().custom_entry.clone()),
                _ => None,
            });
            self.projection_ptrs.push(child_ptr(child));
        }
    }

    fn group_for(
        groups: &mut Vec<GroupEntry>,
        theme: &Theme,
        card: &Rc<RefCell<ToolExecutionComponent>>,
    ) -> Rc<RefCell<ExplorationGroup>> {
        if let Some((_, group)) = groups
            .iter()
            .find(|(existing, _)| Rc::ptr_eq(existing, card))
        {
            return Rc::clone(group);
        }
        let group = Rc::new(RefCell::new(ExplorationGroup::new(theme.clone())));
        groups.push((Rc::clone(card), Rc::clone(&group)));
        group
    }

    /// Leading projected items whose children are all settled. A streaming answer or a running
    /// tool changes with every frame, so the item holding the first of them ends the run.
    fn settled_items(&self) -> usize {
        match self.children.iter().position(|child| !child.is_settled()) {
            Some(live) => self
                .projection_starts
                .partition_point(|&start| start <= live)
                .saturating_sub(1),
            None => self.projection_starts.len(),
        }
    }

    /// Bring the projected display children up to date with `children`.
    fn project(&mut self) {
        let unchanged = self.unchanged_children();
        if unchanged == self.children.len() && unchanged == self.projection_ptrs.len() {
            // Child lines are painted by `display`. Skipping the walk does not skip those renders:
            // tool cards and Other children mutate in place with no container invalidation.
            return;
        }
        // A projected item starts with no group open, so restart at the item holding the child
        // before the first changed one (the changed child may join it) and keep earlier items.
        let item = if unchanged == 0 {
            0
        } else {
            self.projection_starts
                .partition_point(|&start| start < unchanged)
                .saturating_sub(1)
        };
        let from = self.projection_starts.get(item).copied().unwrap_or(0);
        #[cfg(test)]
        {
            self.projection_walks = self.projection_walks.saturating_add(1);
        }
        let mut projected = std::mem::take(self.display.children_mut());
        projected.truncate(item);
        self.projection_starts.truncate(item);
        let mut group: Option<Rc<RefCell<ExplorationGroup>>> = None;
        let mut members: Vec<Rc<RefCell<dyn Component>>> = Vec::new();
        let mut calls: GroupCalls = Vec::new();
        let mut rules: Vec<String> = Vec::new();
        // Member count at the group's last senpi `setMembers`; exploration-detail assistants
        // appended after it are not part of the group's members.
        let mut members_at_set = 0;

        for (index, child) in self.children.iter().enumerate().skip(from) {
            #[cfg(test)]
            {
                self.projection_visits = self.projection_visits.saturating_add(1);
            }
            if let TranscriptChild::Tool(card) = child {
                let call = exploration_call(&card.borrow());
                if let Some(call) = call {
                    if group.is_none() {
                        let existing = Self::group_for(&mut self.groups, &self.theme, card);
                        group = Some(Rc::clone(&existing));
                        projected.push(existing as Rc<RefCell<dyn Component>>);
                        self.projection_starts.push(index);
                    }
                    members.push(child.component());
                    calls.push((Rc::clone(card), call));
                    members_at_set = members.len();
                    continue;
                }
            }
            if group.is_some()
                && let TranscriptChild::Assistant(assistant) = child
                && assistant.borrow().is_exploration_detail()
            {
                members.push(child.component());
                continue;
            }
            if group.is_some()
                && let TranscriptChild::Entry(entry) = child
                && let Some(projected_rules) = project_rules_of_call(&entry.borrow(), &calls)
            {
                members.push(child.component());
                rules.extend(projected_rules);
                members_at_set = members.len();
                continue;
            }
            flush_group(
                &mut group,
                &mut members,
                &mut calls,
                &mut rules,
                members_at_set,
            );
            projected.push(child.component());
            self.projection_starts.push(index);
        }
        flush_group(
            &mut group,
            &mut members,
            &mut calls,
            &mut rules,
            members_at_set,
        );

        // A group that left the projection stops animating: senpi cancels the timers of projected
        // groups the new projection no longer shows.
        self.groups.retain(|(_, group)| {
            let group_ptr = Rc::as_ptr(group) as *const ();
            projected
                .iter()
                .any(|child| Rc::as_ptr(child) as *const () == group_ptr)
        });
        self.remember_projection_from(from);
        *self.display.children_mut() = projected;
    }
}

type GroupCalls = Vec<(Rc<RefCell<ToolExecutionComponent>>, ExplorationCall)>;

/// Hand the accumulated members to the open group. senpi calls `setMembers` after every added
/// call or rule; only the last call is observable, so it runs once when the group closes.
fn flush_group(
    group: &mut Option<Rc<RefCell<ExplorationGroup>>>,
    members: &mut Vec<Rc<RefCell<dyn Component>>>,
    calls: &mut GroupCalls,
    rules: &mut Vec<String>,
    members_at_set: usize,
) {
    if let Some(group) = group.take() {
        members.truncate(members_at_set);
        group.borrow_mut().set_members(
            std::mem::take(members),
            std::mem::take(calls),
            std::mem::take(rules),
        );
    }
}

impl Component for ExplorationTranscriptContainer {
    fn render(&mut self, width: usize) -> Vec<String> {
        self.render_frame(width).into_lines()
    }

    fn render_frame(&mut self, width: usize) -> RenderedFrame {
        self.project();
        let settled = self.settled_items();
        self.display.render_settled_frame(width, settled)
    }

    fn handle_mouse(&mut self, event: &TuiMouseEvent) -> Option<TuiMouseEventResult> {
        self.display.handle_mouse(event)
    }

    fn invalidate(&mut self) {
        self.forget_projection();
        self.display.invalidate();
    }

    fn dispose(&mut self) {
        self.groups.clear();
        self.display.dispose();
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    use maho_tui::tui::Component;

    use super::{ExplorationTranscriptContainer, PAINT_PATH_WARM_CAP, TranscriptChild};
    use crate::components::progressive_transcript_container::ProgressiveTranscriptOptions;
    use crate::theme::{ColorMode, Theme};

    struct Probe {
        hits: Rc<Cell<usize>>,
        text: Rc<Cell<&'static str>>,
    }

    impl Component for Probe {
        fn render(&mut self, _width: usize) -> Vec<String> {
            self.hits.set(self.hits.get().saturating_add(1));
            vec![self.text.get().to_owned()]
        }

        fn invalidate(&mut self) {}
    }

    fn theme() -> Theme {
        Theme::builtin("dark", ColorMode::Color256).expect("builtin theme")
    }

    fn container() -> ExplorationTranscriptContainer {
        ExplorationTranscriptContainer::new(
            ProgressiveTranscriptOptions {
                tail_budget: 60,
                warm_chunk_size: 100,
                request_render: Rc::new(|| {}),
            },
            theme(),
        )
    }

    /// R3: an unchanged child set must not regroup. In-place text still paints, because tool cards
    /// and Other children mutate without `chat.invalidate`.
    #[test]
    fn second_render_skips_regrouping_and_shows_in_place_text() {
        let hits = Rc::new(Cell::new(0usize));
        let text = Rc::new(Cell::new("before"));
        let mut transcript = container();
        for _ in 0..40 {
            transcript.add_child(TranscriptChild::Other(Rc::new(RefCell::new(Probe {
                hits: Rc::clone(&hits),
                text: Rc::clone(&text),
            }))));
        }
        let first = transcript.render(48);
        assert_eq!(
            transcript.projection_walks, 1,
            "the first paint builds the projection"
        );
        assert_eq!(transcript.groups.len(), 0);
        assert!(first.iter().all(|line| line == "before"));
        text.set("after");
        let second = transcript.render(48);
        assert_eq!(
            second,
            vec!["after".to_owned(); 40],
            "in-place text must reach the second paint"
        );
        assert_eq!(
            transcript.projection_walks, 1,
            "second paint regrouped; group_for ran again"
        );
        assert_eq!(
            transcript.groups.len(),
            0,
            "groups changed without a child-set change"
        );
        assert!(hits.get() > 40, "second paint did not render the children");
    }

    /// R3: one host warm step must not lay out the full warm chunk (100) at once. On a8ac6196 that
    /// call renders 100 children.
    #[test]
    fn unchanged_paint_does_not_warm_the_full_chunk() {
        let hits = Rc::new(Cell::new(0usize));
        let text = Rc::new(Cell::new("row"));
        let mut transcript = container();
        for _ in 0..200 {
            transcript.add_child(TranscriptChild::Other(Rc::new(RefCell::new(Probe {
                hits: Rc::clone(&hits),
                text: Rc::clone(&text),
            }))));
        }
        let first = transcript.render(48);
        let after_paint = hits.get();
        assert_eq!(after_paint, 60, "the first paint is the tail only");
        let walks = transcript.projection_walks;
        transcript.warm_next_chunk_completed();
        let warmed = hits.get().saturating_sub(after_paint);
        assert!(
            warmed <= PAINT_PATH_WARM_CAP,
            "paint-path warm laid out {warmed} children, cap is {PAINT_PATH_WARM_CAP}"
        );
        assert_eq!(transcript.projection_walks, walks, "warm must not regroup");
        let second = transcript.render(48);
        assert_eq!(
            second.len(),
            first.len(),
            "intermediate warm ticks must keep the published tail stable to avoid scrollback replay storms"
        );
        while !transcript.is_fully_hydrated() {
            transcript.warm_next_chunk_completed();
        }
        let settled = transcript.render(48);
        assert_eq!(settled.len(), 200, "full transcript publishes once warmed");
        assert!(
            settled.ends_with(first.as_slice()),
            "warming must extend the previous tail"
        );
    }

    fn read_tool_card(
        theme: &Theme,
        id: &str,
        path: &str,
    ) -> Rc<RefCell<crate::components::tool_execution::ToolExecutionComponent>> {
        use crate::components::tool_execution::{
            ToolExecutionComponent, ToolExecutionOptions, ToolExecutionPresentation,
        };
        use crate::components::tool_execution_types::ToolExecutionResult;
        use maho_tools::definition::ToolContent;
        let card = Rc::new(RefCell::new(ToolExecutionComponent::new(
            "read",
            id,
            serde_json::json!({ "file_path": path }),
            ToolExecutionOptions {
                show_images: Some(false),
                image_width_cells: None,
            },
            None,
            "/tmp/project",
            ToolExecutionPresentation::Classic,
            None,
            theme.clone(),
        )));
        card.borrow_mut().update_result(
            ToolExecutionResult {
                content: vec![ToolContent::text("body\n")],
                details: None,
                is_error: false,
            },
            false,
        );
        card.borrow_mut().stop_animation();
        card
    }

    fn probe(text: &'static str) -> TranscriptChild {
        TranscriptChild::Other(Rc::new(RefCell::new(Probe {
            hits: Rc::new(Cell::new(0)),
            text: Rc::new(Cell::new(text)),
        })))
    }

    fn pending_read_tool_card(
        theme: &Theme,
        id: &str,
        path: &str,
    ) -> Rc<RefCell<crate::components::tool_execution::ToolExecutionComponent>> {
        use crate::components::tool_execution::{
            ToolExecutionComponent, ToolExecutionOptions, ToolExecutionPresentation,
        };
        Rc::new(RefCell::new(ToolExecutionComponent::new(
            "read",
            id,
            serde_json::json!({ "file_path": path }),
            ToolExecutionOptions {
                show_images: Some(false),
                image_width_cells: None,
            },
            None,
            "/tmp/project",
            ToolExecutionPresentation::Classic,
            None,
            theme.clone(),
        )))
    }

    #[test]
    fn the_mode_clock_moves_the_projected_groups_spinner() {
        use crate::tool_progress::tool_spinner_glyph;
        use maho_tui::utils::strip_terminal_sequences;
        let mut transcript = container();
        let theme = theme();
        transcript.add_child(TranscriptChild::Tool(pending_read_tool_card(
            &theme,
            "pending-1",
            "a.rs",
        )));
        let frame = |transcript: &mut ExplorationTranscriptContainer| {
            transcript
                .render(48)
                .into_iter()
                .map(|line| strip_terminal_sequences(&line))
                .collect::<Vec<_>>()
                .join("\n")
        };
        let first = frame(&mut transcript);
        assert!(
            first.contains(tool_spinner_glyph(0)),
            "the pending group draws its first frame: {first:?}"
        );
        transcript.tick_exploration_groups(80.0);
        let second = frame(&mut transcript);
        assert!(
            second.contains(tool_spinner_glyph(1)),
            "the mode clock advances the spinner: {second:?}"
        );
        assert_ne!(first, second);
    }

    #[test]
    fn a_pending_group_that_leaves_the_projection_stops_animating() {
        let mut transcript = container();
        let theme = theme();
        let pending = pending_read_tool_card(&theme, "pending-1", "a.rs");
        transcript.add_child(TranscriptChild::Tool(Rc::clone(&pending)));
        transcript.add_child(probe("after"));
        let _ = transcript.render(48);
        assert_eq!(transcript.groups.len(), 1);
        assert!(
            transcript.has_pending_exploration(),
            "a projected pending group animates"
        );
        transcript.children_mut().remove(0);
        let _ = transcript.render(48);
        assert!(
            transcript.groups.is_empty(),
            "the group whose card left the transcript left the projection"
        );
        assert!(
            !transcript.has_pending_exploration(),
            "a group out of the projection stops animating"
        );
    }

    #[test]
    fn disposing_the_transcript_stops_its_pending_groups() {
        let mut transcript = container();
        let theme = theme();
        transcript.add_child(TranscriptChild::Tool(pending_read_tool_card(
            &theme,
            "pending-1",
            "a.rs",
        )));
        let _ = transcript.render(48);
        assert!(transcript.has_pending_exploration());
        transcript.dispose();
        assert!(transcript.groups.is_empty());
        assert!(
            !transcript.has_pending_exploration(),
            "a disposed transcript keeps no pending group animating"
        );
    }

    #[test]
    fn status_tick_on_the_last_card_rewalks_only_the_last_item() {
        let mut transcript = container();
        let theme = theme();
        for _ in 0..40 {
            transcript.add_child(probe("row"));
        }
        let card = read_tool_card(&theme, "call-1", "a.rs");
        transcript.add_child(TranscriptChild::Tool(Rc::clone(&card)));
        let first = transcript.render(48);
        let visits_before = transcript.projection_visits;
        assert_eq!(visits_before, 41);
        card.borrow_mut().invalidate();
        let second = transcript.render(48);
        assert_eq!(transcript.projection_visits - visits_before, 2);
        assert_eq!(transcript.projection_walks, 2);
        assert_eq!(transcript.groups.len(), 1);
        assert_eq!(second, first);
        transcript.invalidate();
        assert_eq!(second, transcript.render(48));
    }

    #[test]
    fn changed_card_inside_a_group_restarts_at_the_group_start() {
        let mut transcript = container();
        let theme = theme();
        for _ in 0..3 {
            transcript.add_child(probe("prefix"));
        }
        let card_a = read_tool_card(&theme, "call-a", "a.rs");
        let card_b = read_tool_card(&theme, "call-b", "b.rs");
        transcript.add_child(TranscriptChild::Tool(Rc::clone(&card_a)));
        transcript.add_child(TranscriptChild::Tool(Rc::clone(&card_b)));
        transcript.add_child(probe("tail"));
        let _ = transcript.render(48);
        let visits_before = transcript.projection_visits;
        card_b.borrow_mut().invalidate();
        let updated = transcript.render(48);
        assert_eq!(transcript.projection_visits - visits_before, 3);
        assert_eq!(transcript.groups.len(), 1);
        transcript.invalidate();
        assert_eq!(updated, transcript.render(48));
    }

    #[test]
    fn removing_and_inserting_children_matches_a_fresh_projection() {
        let mut transcript = container();
        let theme = theme();
        transcript.add_child(TranscriptChild::Tool(read_tool_card(&theme, "c1", "a.rs")));
        transcript.add_child(TranscriptChild::Tool(read_tool_card(&theme, "c2", "b.rs")));
        transcript.add_child(probe("mid"));
        transcript.add_child(TranscriptChild::Tool(read_tool_card(&theme, "c3", "c.rs")));
        let _ = transcript.render(48);
        transcript.children_mut().remove(1);
        let after_remove = transcript.render(48);
        transcript.invalidate();
        assert_eq!(after_remove, transcript.render(48));
        transcript.children_mut().insert(
            1,
            TranscriptChild::Tool(read_tool_card(&theme, "c4", "d.rs")),
        );
        let after_insert = transcript.render(48);
        transcript.invalidate();
        assert_eq!(after_insert, transcript.render(48));
    }
}
