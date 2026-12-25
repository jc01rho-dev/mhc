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
