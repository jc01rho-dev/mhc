use maho_tui::{
    components::{
        scroll_view::{
            Overscroll, ScrollView, ScrollViewFollow, ScrollViewOptions, ScrollViewScrollbar,
        },
        stack::{StackChild, StackEntryOptions, StackOptions},
        v_stack::VStack,
    },
    layout_node::StackBasis,
    tui::Component,
};
use std::{cell::RefCell, rc::Rc};

pub type ScrollbarStyle = Rc<dyn Fn(&str) -> String>;

pub struct ChatViewportOptions {
    pub document: Rc<RefCell<dyn Component>>,
    pub pending_messages: Rc<RefCell<dyn Component>>,
    pub status: Rc<RefCell<dyn Component>>,
    pub hook_status: Option<Rc<RefCell<dyn Component>>>,
    pub editor: Rc<RefCell<dyn Component>>,
    pub footer: Rc<RefCell<dyn Component>>,
    pub widgets_above: Option<Rc<RefCell<dyn Component>>>,
    pub widgets_below: Option<Rc<RefCell<dyn Component>>>,
    pub scrollbar: Option<ScrollViewScrollbar>,
    pub scrollbar_track_style: Option<ScrollbarStyle>,
    pub scrollbar_thumb_style: Option<ScrollbarStyle>,
}

pub struct ChatViewport {
    pub root: Rc<RefCell<VStack>>,
    pub transcript: Rc<RefCell<ScrollView>>,
}

pub fn create_chat_viewport(options: ChatViewportOptions) -> ChatViewport {
    let mut scroll_options = ScrollViewOptions {
        follow: ScrollViewFollow::End,
        primary: true,
        overscroll: Overscroll::Chain,
        scrollbar: options.scrollbar.unwrap_or(ScrollViewScrollbar::Auto),
        ..Default::default()
    };
    if let Some(style) = options.scrollbar_track_style {
        scroll_options.scrollbar_track_style = style;
    }
    if let Some(style) = options.scrollbar_thumb_style {
        scroll_options.scrollbar_thumb_style = style;
    }
    let transcript = ScrollView::new(options.document, scroll_options);
    let mut dock_children = Vec::new();
    for (component, min_size) in [
        Some(options.pending_messages),
        Some(options.status),
        options.hook_status,
        options.widgets_above,
        Some(options.editor),
        options.widgets_below,
        Some(options.footer),
    ]
    .into_iter()
    .zip([0, 0, 0, 0, 3, 0, 0])
    {
        if let Some(component) = component {
            dock_children.push(StackChild::Entry {
                component,
                options: StackEntryOptions {
                    shrink: Some(1),
                    min_size: Some(min_size),
                    ..Default::default()
                },
            });
        }
    }
    let dock = Rc::new(RefCell::new(VStack::new(
        dock_children,
        StackOptions::default(),
    )));
    // A dock taller than the screen (a long ask-user question, senpi#4331) scrolls instead of clipping its rows; it
    // follows its end so the editor stays in view, and a wheel it cannot use chains on to the transcript. No scrollbar:
    // an overlay bar would cover the last column and cut a wide glyph there, and a reserved one would narrow the editor.
    let dock_scroll: Rc<RefCell<dyn Component>> = ScrollView::new(
        dock,
        ScrollViewOptions {
            follow: ScrollViewFollow::End,
            primary: false,
            overscroll: Overscroll::Chain,
            scrollbar: ScrollViewScrollbar::Hidden,
            ..Default::default()
        },
    ) as Rc<RefCell<dyn Component>>;
    let root = Rc::new(RefCell::new(VStack::new(
        vec![
            StackChild::Entry {
                component: transcript.clone(),
                options: StackEntryOptions {
                    basis: Some(StackBasis::Fixed(0)),
                    grow: Some(1),
                    shrink: Some(1),
                    min_size: Some(1),
                    ..Default::default()
                },
            },
            StackChild::Entry {
                component: dock_scroll,
                options: StackEntryOptions {
                    basis: Some(StackBasis::Auto),
                    grow: Some(0),
                    shrink: Some(1),
                    min_size: Some(1),
                    ..Default::default()
                },
            },
        ],
        StackOptions::default(),
    )));
    ChatViewport { root, transcript }
}

#[cfg(test)]
mod tests {
    //! senpi#4331: in fullscreen a dock taller than the screen (a long ask-user question) must be reachable
    //! with the wheel instead of clipped. senpi's `issue-4331-ask-user-long-question.test.ts` mounts the async
    //! widget in the dock and wheels through every row; this port drives the same layout through
    //! [`TuiAltScreen`] and the `vt100`-backed [`VirtualTerminal`].
    use super::*;
    use crate::components::ask_user_async_widget::{AskUserAsyncWidget, AskUserAsyncWidgetOptions};
    use crate::components::ask_user_question_state::{
        Question, QuestionDraft, QuestionOption, QuestionRequest,
    };
    use crate::components::progressive_transcript_container::{
        ProgressiveTranscriptContainer, ProgressiveTranscriptOptions,
    };
    use crate::theme::{ColorMode, Theme};
    use maho_test_support::vterm::VirtualTerminal;
    use maho_tui::components::text::Text;
    use maho_tui::layout::{LayoutBox, render_layout_frame};
    use maho_tui::terminal::{InputHandler, ResizeHandler, Terminal, TerminalError};
    use maho_tui::tui::{RenderedFrame, ScrollbackReplayHold, TuiBase, publish_stable_rows};
    use maho_tui::tui_alt_screen::TuiAltScreen;

    const COLUMNS: u16 = 28;
    const ROWS: u16 = 8;
    const WHEEL_UP: &str = "\x1b[<64;2;8M";
    const WHEEL_DOWN: &str = "\x1b[<65;2;8M";

    /// The upstream fixture's Latin question, repeated so it is far taller than the screen.
    fn latin() -> String {
        format!(
            "FIRSTWORD {}LASTWORD",
            "which engine should this service standardize on ".repeat(6)
        )
    }

    /// The same for CJK text, whose glyphs are two columns wide.
    fn cjk() -> String {
        format!(
            "첫줄시작 {}마지막줄",
            "이 서비스는 어떤 데이터베이스 엔진을 표준으로 ".repeat(5)
        )
    }

    struct TestTerminal {
        vt: VirtualTerminal,
        scrollback_clears: usize,
    }

    impl TestTerminal {
        fn new(columns: u16, rows: u16) -> Self {
            let mut vt = VirtualTerminal::new(columns, rows);
            vt.start();
            Self {
                vt,
                scrollback_clears: 0,
            }
        }
    }

    impl Terminal for TestTerminal {
        fn start(&mut self, _on_input: InputHandler, _on_resize: ResizeHandler) {}
        fn stop(&mut self) -> Result<(), TerminalError> {
            Ok(())
        }
        fn drain_input(&mut self, _max_ms: u64, _idle_ms: u64) {}
        fn write(&mut self, data: &str) {
            self.scrollback_clears += data.matches("\x1b[3J").count();
            self.vt.write(data);
        }
        fn columns(&self) -> u16 {
            self.vt.columns()
        }
        fn rows(&self) -> u16 {
            self.vt.rows()
        }
        fn kitty_protocol_active(&self) -> bool {
            true
        }
        fn move_by(&mut self, lines: i64) {
            self.vt.move_by(lines as i32);
        }
        fn hide_cursor(&mut self) {
            self.vt.hide_cursor();
        }
        fn show_cursor(&mut self) {
            self.vt.show_cursor();
        }
        fn clear_line(&mut self) {
            self.vt.clear_line();
        }
        fn clear_from_cursor(&mut self) {
            self.vt.clear_from_cursor();
        }
        fn clear_screen(&mut self) {
            self.vt.clear_screen();
        }
        fn set_title(&mut self, title: &str) {
            self.vt.set_title(title);
        }
        fn set_progress(&mut self, _active: bool) {}
    }

    fn request(question: &str) -> QuestionRequest {
        QuestionRequest {
            request_id: "req-4331".into(),
            wait_for_answer: false,
            timeout_ms: 0,
            questions: vec![Question {
                id: "db".into(),
                header: "Database".into(),
                question: question.into(),
                options: vec![
                    QuestionOption {
                        label: "Postgres".into(),
                        description: None,
                    },
                    QuestionOption {
                        label: "SQLite".into(),
                        description: None,
                    },
                ],
                multi_select: false,
            }],
            required: false,
        }
    }

    fn empty() -> Rc<RefCell<dyn Component>> {
        Rc::new(RefCell::new(Text::with_padding("", 0, 0)))
    }

    /// The widget senpi's regression mounts above the editor, in the dock.
    fn widget(question: &str) -> Rc<RefCell<dyn Component>> {
        Rc::new(RefCell::new(AskUserAsyncWidget::new(
            AskUserAsyncWidgetOptions {
                request: request(question),
                draft: QuestionDraft::default(),
                timeout_ms: 0,
                now_ms: 0,
                get_deadline_at_ms: None,
                pending_count: 1,
                theme: Theme::builtin("dark", ColorMode::Truecolor).expect("builtin dark theme"),
                env: std::collections::HashMap::new(),
                on_expire: Box::new(|| {}),
                mouse_capture_active: false,
                on_option_click: None,
                on_own_answer_click: None,
                on_expand_click: None,
                on_next_question: None,
            },
        )))
    }

    fn viewport_with(question: &str) -> ChatViewport {
        create_chat_viewport(ChatViewportOptions {
            document: Rc::new(RefCell::new(Text::with_padding("transcript line", 0, 0))),
            pending_messages: empty(),
            status: empty(),
            hook_status: None,
            editor: empty(),
            footer: empty(),
            widgets_above: Some(widget(question)),
            widgets_below: None,
            scrollbar: None,
            scrollbar_track_style: None,
            scrollbar_thumb_style: None,
        })
    }

    fn collect_scroll_views(boxed: &LayoutBox, out: &mut Vec<Rc<RefCell<ScrollView>>>) {
        if let Some(view) = &boxed.scroll_view {
            out.push(Rc::clone(view));
        }
        for child in &boxed.children {
            collect_scroll_views(child, out);
        }
    }

    fn step(tui: &mut TuiAltScreen, terminal: &mut TestTerminal, input: &str) -> Vec<String> {
        tui.handle_mouse_input(input, 0, terminal);
        if tui.base.take_due_render(u64::MAX) {
            tui.do_render(terminal);
        }
        terminal.vt.viewport()
    }

    /// Every row the wheel can bring into the fullscreen dock, top to bottom.
    fn fullscreen_reachable_lines(question: &str) -> Vec<String> {
        let viewport = viewport_with(question);
        let root = Rc::clone(&viewport.root) as Rc<RefCell<dyn Component>>;
        let mut tui = TuiAltScreen::new();
        tui.set_layout_root(Some(root));
        let mut terminal = TestTerminal::new(COLUMNS, ROWS);
        tui.base.prepare_start();
        tui.before_terminal_start(&mut terminal, false, false);
        tui.do_render(&mut terminal);
        let mut screen = terminal.vt.viewport();
        for _ in 0..100 {
            let next = step(&mut tui, &mut terminal, WHEEL_UP);
            if next == screen {
                break;
            }
            screen = next;
        }
        let mut lines = screen.clone();
        for _ in 0..100 {
            let next = step(&mut tui, &mut terminal, WHEEL_DOWN);
            if next == screen {
                break;
            }
            screen = next;
            lines.push(screen.last().cloned().unwrap_or_default());
        }
        lines
    }

    fn expect_whole_question(lines: &[String], question: &str) {
        let squeeze = |text: &str| {
            text.chars()
                .filter(|character| !character.is_whitespace())
                .collect::<String>()
        };
        let reachable = squeeze(&lines.join(""));
        assert!(
            reachable.contains(&squeeze(question)),
            "the wheel never reached the whole question: {lines:#?}"
        );
        assert!(
            lines.len() > ROWS as usize,
            "only {} rows were reachable, so nothing scrolled: {lines:#?}",
            lines.len()
        );
        for line in lines {
            assert!(
                !line.trim_end().ends_with('…'),
                "a reachable row was truncated: {line:?}"
            );
        }
    }

    struct PublishedTranscript {
        settled: Vec<String>,
        streamed: usize,
    }

    impl Component for PublishedTranscript {
        fn render(&mut self, width: usize) -> Vec<String> {
            self.render_frame(width).into_lines()
        }

        fn render_frame(&mut self, _width: usize) -> RenderedFrame {
            let mut lines = self.settled.clone();
            lines.push(format!("patch: {} lines", self.streamed));
            for line in self.streamed.saturating_sub(8)..self.streamed {
                lines.push(format!("+ line {line}"));
                for part in 0..line % 3 {
                    lines.push(format!("  wrap {line}.{part}"));
                }
            }
            publish_stable_rows(lines, &self.settled, 0)
        }
    }

    fn published_transcript_fixture(
        tail_budget: usize,
        max_size: Option<usize>,
    ) -> (TuiBase, TestTerminal, Rc<RefCell<PublishedTranscript>>) {
        let source = Rc::new(RefCell::new(PublishedTranscript {
            settled: (0..20).map(|index| format!("settled {index}")).collect(),
            streamed: 20,
        }));
        let mut document = ProgressiveTranscriptContainer::new(ProgressiveTranscriptOptions {
            tail_budget,
            warm_chunk_size: 100,
            request_render: Rc::new(|| {}),
        });
        document.add_child(Rc::new(RefCell::new(Text::with_padding("history", 0, 0))));
        document.add_child(source.clone());
        let document: Rc<RefCell<dyn Component>> = Rc::new(RefCell::new(document));
        let scroll: Rc<RefCell<dyn Component>> = ScrollView::new(
            document,
            ScrollViewOptions {
                scrollbar: ScrollViewScrollbar::Always,
                ..Default::default()
            },
        );
        let root = VStack::new(
            vec![
                StackChild::Component(empty()),
                StackChild::Entry {
                    component: scroll,
                    options: StackEntryOptions {
                        max_size,
                        ..Default::default()
                    },
                },
                StackChild::Component(empty()),
            ],
            StackOptions {
                gap: 1,
                ..Default::default()
            },
        );
        let mut terminal = TestTerminal::new(COLUMNS, ROWS);
        let mut base = TuiBase::new();
        base.set_mux_detector(Box::new(|| false));
        base.add_child(Rc::new(RefCell::new(root)));
        base.prepare_start();
        base.after_terminal_start(&mut terminal);
        base.do_render(&mut terminal);
        base.set_scrollback_replay_hold(ScrollbackReplayHold::On);
        (base, terminal, source)
    }

    #[test]
    fn published_streaming_tail_survives_progressive_scroll_and_stack_without_replay() {
        for tail_budget in [1, 60] {
            let (mut base, mut terminal, source) = published_transcript_fixture(tail_budget, None);
            for streamed in 21..=23 {
                source.borrow_mut().streamed = streamed;
                base.do_render(&mut terminal);
            }
            base.handle_terminal_input("x", false);
            base.do_render(&mut terminal);
            assert_eq!(terminal.scrollback_clears, 0, "tail budget {tail_budget}");
            base.set_scrollback_replay_hold(ScrollbackReplayHold::UntilInput);
            base.handle_terminal_input("x", false);
            base.do_render(&mut terminal);
            assert_eq!(terminal.scrollback_clears, 1, "catch-up at turn end");
        }
    }

    #[test]
    fn published_settled_change_survives_progressive_scroll_and_stack_and_replays() {
        for tail_budget in [1, 60] {
            let (mut base, mut terminal, source) = published_transcript_fixture(tail_budget, None);
            // Like Ctrl+O expanding a finished card above the viewport: a settled row gains a line.
            source
                .borrow_mut()
                .settled
                .insert(3, "settled 2 detail".to_owned());
            base.do_render(&mut terminal);
            assert_eq!(terminal.scrollback_clears, 0, "held before input");
            base.handle_terminal_input("x", false);
            base.do_render(&mut terminal);
            assert_eq!(terminal.scrollback_clears, 1, "tail budget {tail_budget}");
        }
    }

    #[test]
    fn truncated_published_frame_falls_back_to_replaying_on_input() {
        for tail_budget in [1, 60] {
            let (mut base, mut terminal, source) =
                published_transcript_fixture(tail_budget, Some(30));
            source.borrow_mut().streamed = 21;
            base.do_render(&mut terminal);
            assert_eq!(terminal.scrollback_clears, 0, "held before input");
            base.handle_terminal_input("x", false);
            base.do_render(&mut terminal);
            assert_eq!(terminal.scrollback_clears, 1, "tail budget {tail_budget}");
        }
    }

    #[test]
    fn dock_sits_in_a_hidden_follow_end_scroll_view_below_the_primary_transcript() {
        let viewport = viewport_with(&latin());
        let root = Rc::clone(&viewport.root) as Rc<RefCell<dyn Component>>;
        let frame = render_layout_frame(&root, COLUMNS as usize, ROWS as usize);
        let mut views = Vec::new();
        collect_scroll_views(&frame.root, &mut views);
        assert_eq!(views.len(), 2, "the transcript and the dock each scroll");
        assert_eq!(
            frame.primary_scroll_view.as_ref().map(Rc::as_ptr),
            Some(Rc::as_ptr(&viewport.transcript)),
            "the transcript stays the primary view so page keys scroll it, not the dock"
        );
        let dock = views
            .iter()
            .find(|view| !Rc::ptr_eq(view, &viewport.transcript))
            .expect("the dock scroll view")
            .borrow();
        assert!(!dock.primary());
        assert!(dock.follows_end(), "the editor stays in view");
        assert_eq!(dock.overscroll(), Overscroll::Chain);
        assert_eq!(dock.scrollbar(), ScrollViewScrollbar::Hidden);
    }

    #[test]
    fn wheel_reaches_the_whole_latin_question_in_fullscreen() {
        let question = latin();
        expect_whole_question(&fullscreen_reachable_lines(&question), &question);
    }

    #[test]
    fn wheel_reaches_the_whole_cjk_question_in_fullscreen() {
        let question = cjk();
        expect_whole_question(&fullscreen_reachable_lines(&question), &question);
    }
}
