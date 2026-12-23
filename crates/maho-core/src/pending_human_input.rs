use std::sync::Mutex;

type Listener = Box<dyn FnOnce(bool) + Send>;

/// Human input reported while its sender can still cancel it (an RPC preflight a draining host may
/// abandon, senpi#8514). Settles once: kept (`true`) when accepted or ended on its own, withdrawn
/// (`false`) when cancelled before acceptance.
#[derive(Default)]
pub struct HumanInputOutcome {
    state: Mutex<(Option<bool>, Vec<Listener>)>,
}

impl HumanInputOutcome {
    pub fn on_settled(&self, listener: impl FnOnce(bool) + Send + 'static) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match state.0 {
            Some(kept) => {
                drop(state);
                listener(kept);
            }
            None => state.1.push(Box::new(listener)),
        }
    }

    pub fn settle(&self, kept: bool) {
        let listeners = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.0.is_some() {
                return;
            }
            state.0 = Some(kept);
            std::mem::take(&mut state.1)
        };
        for listener in listeners {
            listener(kept);
        }
    }
}
