//! Port of senpi `packages/coding-agent/src/modes/interactive/tips/tip-line.ts`.

use std::cell::RefCell;
use std::rc::Rc;

use maho_tui::components::spacer::Spacer;
use maho_tui::components::text::Text;
use maho_tui::tui::Container;

/// Toggles a mounted tip and its leading blank line (senpi `(visible: boolean) => void`).
pub type TipVisibility = Rc<dyn Fn(bool)>;

pub fn append_tip_line(container: &mut Container, tip_line: &str) -> TipVisibility {
    let spacer = Rc::new(RefCell::new(Spacer::new(1)));
    container.add_child(Rc::clone(&spacer) as Rc<RefCell<dyn maho_tui::tui::Component>>);
    let tip = Rc::new(RefCell::new(Text::with_padding(tip_line, 1, 0)));
    container.add_child(Rc::clone(&tip) as Rc<RefCell<dyn maho_tui::tui::Component>>);
    let tip_line = tip_line.to_owned();
    Rc::new(move |visible: bool| {
        spacer.borrow_mut().set_lines(usize::from(visible));
        tip.borrow_mut().set_text(if visible {
            tip_line.clone()
        } else {
            String::new()
        });
    })
}

// The default dock needs a gap, three editor rows and up to two footer rows. Keep the last
// two reply lines editable: a Markdown header needs its next line to become a table (senpi#10036).
const DOCK_ROWS: usize = 1 + 3 + 2;
const REPLY_ROWS: usize = 2;

/// Whether a working tip of `tip_rows` rows fits above the default dock and the last two reply
/// rows in a `terminal_rows`-tall regular-mode pane. Only the optional tip yields that space; the
/// spinner stays embedded in the editor.
pub fn working_tip_fits(tip_rows: usize, terminal_rows: usize) -> bool {
    tip_rows + DOCK_ROWS + REPLY_ROWS <= terminal_rows
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tip_yields_space_when_it_would_take_the_last_reply_rows() {
        assert!(working_tip_fits(3, 11));
        assert!(!working_tip_fits(3, 10));
        assert!(!working_tip_fits(3, 9));
    }
}
