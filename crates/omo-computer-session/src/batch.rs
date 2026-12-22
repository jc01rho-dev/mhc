//! Batch semantics: the steps run in order and the batch halts at the first failure or at the
//! first step whose `ActionReport.effect` did not hold (`partial`, `suspected_noop`, `refused`);
//! every later step is reported with the provider's verbatim skip text and sends nothing;
//! exactly one final frame is appended whether the batch halted or not. A step is one of the
//! single calls the session has, so a batch can do nothing a single call cannot.

use omo_computer_core::backend::{CaptureOptions, FrameBytes, Refusal, Target};
use omo_computer_core::params::{ClickParams, TypeTextParams};
use omo_computer_core::report::Effect;
use omo_computer_core::results::ExecReply;

use crate::sdk::CellStop;
use crate::{Refused, Session, NOT_OPEN};

#[derive(Debug, Clone, PartialEq)]
pub enum BatchStep {
    Click(Box<ClickParams>),
    TypeText(TypeTextParams),
}

#[derive(Debug, Clone, PartialEq)]
pub enum StepOutcome {
    Done(Box<ExecReply>),
    Failed(Refused),
    /// Not run: the provider's skip text, verbatim.
    Skipped {
        text: String,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct BatchOutcome {
    pub steps: Vec<StepOutcome>,
    /// The first step whose `ActionReport.effect` did not hold; later steps sent nothing.
    pub stop: Option<CellStop>,
    /// The one appended frame of the whole batch.
    pub final_frame: Result<FrameBytes, Refusal>,
}

/// `unverifiable` is what every send reports until read-backs exist, so it does not stop a cell.
const NOT_HELD: [Effect; 3] = [Effect::Partial, Effect::SuspectedNoop, Effect::Refused];

/// The effect of a reply when it did not hold; `None` for a null reply or a held effect.
pub(crate) fn stops_cell(reply: &ExecReply) -> Option<Effect> {
    let effect = reply.0.as_ref()?.effect();
    NOT_HELD.contains(&effect).then_some(effect)
}

/// The cell stop a reply at `index` (0-based) reports, when its effect did not hold.
pub(crate) fn stop_at(index: usize, reply: &ExecReply) -> Option<CellStop> {
    stops_cell(reply).map(|effect| CellStop {
        step: index + 1,
        effect,
    })
}

pub(crate) fn run_steps(
    steps: Vec<BatchStep>,
    skip_text: &str,
    mut execute: impl FnMut(BatchStep) -> Result<ExecReply, Refused>,
) -> (Vec<StepOutcome>, Option<CellStop>) {
    let mut outcomes = Vec::with_capacity(steps.len());
    let mut halted = false;
    let mut stop: Option<CellStop> = None;
    for (index, step) in steps.into_iter().enumerate() {
        if halted {
            outcomes.push(StepOutcome::Skipped {
                text: skip_text.to_owned(),
            });
            continue;
        }
        outcomes.push(match execute(step) {
            Ok(reply) => {
                if let Some(cell_stop) = stop_at(index, &reply) {
                    stop = Some(cell_stop);
                    halted = true;
                }
                StepOutcome::Done(Box::new(reply))
            }
            Err(refused) => {
                halted = true;
                StepOutcome::Failed(refused)
            }
        });
    }
    (outcomes, stop)
}

/// Runs `steps` in order, halting at the first failure or at the first step whose effect did
/// not hold.
pub fn run(session: &mut Session, steps: Vec<BatchStep>, skip_text: &str) -> BatchOutcome {
    let (steps, stop) = run_steps(steps, skip_text, |step| match step {
        BatchStep::Click(params) => session.click(*params),
        BatchStep::TypeText(params) => session.type_text(params),
    });
    BatchOutcome {
        steps,
        stop,
        final_frame: session.final_frame(),
    }
}

impl Session {
    /// The batch's final frame: one capture of the desktop, the pointer drawn.
    fn final_frame(&mut self) -> Result<FrameBytes, Refusal> {
        self.opened.as_ref().ok_or(NOT_OPEN)?;
        let options = CaptureOptions {
            cursor: true,
            crosshair: None,
            region: None,
        };
        self.backend.capture(&Target::Desktop, &options)
    }
}
