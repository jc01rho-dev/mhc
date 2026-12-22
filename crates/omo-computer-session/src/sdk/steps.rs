//! Port of `packages/omo-computer-sdk/src/steps.ts`: the typed steps of a fake v3 call chain and
//! the validation `prepare` runs before the first request.

use omo_computer_core::methods::{Effect as MethodEffect, Exposure, Method};
use serde::{Deserialize, Serialize};

use super::error::SdkError;

/// No params: `{}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EmptyStepParams {}

/// `capture`: one target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaptureStepParams {
    pub target: String,
}

/// `observe`: the target and whether a frame is part of the observation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObserveStepParams {
    pub target: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screenshot: Option<bool>,
}

/// `ax.node`, `ax.children` and `ax.drill`: one element reference.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AxRefStepParams {
    #[serde(rename = "ref")]
    pub reference: String,
}

/// `typeText`: the target and the text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TypeTextStepParams {
    pub target: String,
    pub text: String,
}

/// A pointer button a `click` step names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ClickButton {
    Left,
    Middle,
    Right,
}

/// `click`: a point in the target's latest frame.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClickStepParams {
    pub target: String,
    pub x: f64,
    pub y: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub button: Option<ClickButton>,
}

/// One typed step of a fake v3 call chain.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "method")]
pub enum ComputerStep {
    #[serde(rename = "capabilities")]
    Capabilities { params: EmptyStepParams },
    #[serde(rename = "displays")]
    Displays { params: EmptyStepParams },
    #[serde(rename = "capture")]
    Capture { params: CaptureStepParams },
    #[serde(rename = "observe")]
    Observe { params: ObserveStepParams },
    #[serde(rename = "ax.node")]
    AxNode { params: AxRefStepParams },
    #[serde(rename = "ax.children")]
    AxChildren { params: AxRefStepParams },
    #[serde(rename = "ax.drill")]
    AxDrill { params: AxRefStepParams },
    #[serde(rename = "typeText")]
    TypeText { params: TypeTextStepParams },
    #[serde(rename = "click")]
    Click { params: ClickStepParams },
}

impl ComputerStep {
    /// The wire method name of the step.
    #[must_use]
    pub fn method(&self) -> &'static str {
        match self {
            Self::Capabilities { .. } => "capabilities",
            Self::Displays { .. } => "displays",
            Self::Capture { .. } => "capture",
            Self::Observe { .. } => "observe",
            Self::AxNode { .. } => "ax.node",
            Self::AxChildren { .. } => "ax.children",
            Self::AxDrill { .. } => "ax.drill",
            Self::TypeText { .. } => "typeText",
            Self::Click { .. } => "click",
        }
    }
}

/// The permission tier of a call chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    Read,
    Exec,
}

/// The verdict of the protocol method table over a call chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChainVerdict {
    Tier(Tier),
    Refused {
        reason: &'static str,
        method: Option<&'static str>,
    },
}

/// The permission tier of a call chain: `exec` when any hop is an exec method, else `read`.
/// A chain that names an unknown, host-only or test-only method is refused before any hop runs.
#[must_use]
pub fn classify_call_chain(steps: &[ComputerStep]) -> ChainVerdict {
    if steps.is_empty() {
        return ChainVerdict::Refused {
            reason: "empty_chain",
            method: None,
        };
    }
    let mut tier = Tier::Read;
    for step in steps {
        let Some(method) = Method::from_name(step.method()) else {
            return ChainVerdict::Refused {
                reason: "unknown_method",
                method: Some(step.method()),
            };
        };
        let spec = method.spec();
        match spec.exposure {
            Exposure::TestOnly => {
                return ChainVerdict::Refused {
                    reason: "test_only",
                    method: Some(spec.name),
                };
            }
            Exposure::HostOnly(_) => {
                return ChainVerdict::Refused {
                    reason: "host_only",
                    method: Some(spec.name),
                };
            }
            Exposure::Public => {}
        }
        if spec.effect == MethodEffect::Exec {
            tier = Tier::Exec;
        }
    }
    ChainVerdict::Tier(tier)
}

fn identifier(value: &str) -> bool {
    !value.trim().is_empty()
}

fn valid(step: &ComputerStep) -> bool {
    match step {
        ComputerStep::Capabilities { .. } | ComputerStep::Displays { .. } => true,
        ComputerStep::Capture { params } => identifier(&params.target),
        ComputerStep::Observe { params } => identifier(&params.target),
        ComputerStep::AxNode { params }
        | ComputerStep::AxChildren { params }
        | ComputerStep::AxDrill { params } => identifier(&params.reference),
        ComputerStep::TypeText { params } => identifier(&params.target),
        ComputerStep::Click { params } => {
            identifier(&params.target)
                && params.x.is_finite()
                && params.y.is_finite()
                && params.count.is_none_or(|count| count == 1 || count == 2)
        }
    }
}

/// Validates every step, then classifies the whole chain before the first request. The plan
/// returned is a snapshot: a caller cannot change a validated tail afterwards.
///
/// # Errors
/// `COMPUTER_INVALID_ARGUMENTS` for an invalid step, a refused chain, or an exec step in a
/// read-only session.
pub fn prepare(steps: &[ComputerStep], read_only: bool) -> Result<Vec<ComputerStep>, SdkError> {
    // Snapshot before the first await. A caller must not be able to change a validated tail.
    let plan = steps.to_vec();
    if plan.iter().any(|step| !valid(step)) {
        return Err(SdkError::invalid_arguments("Invalid step"));
    }
    match classify_call_chain(&plan) {
        ChainVerdict::Refused { reason, .. } => Err(SdkError::invalid_arguments(reason)),
        ChainVerdict::Tier(tier) => {
            if read_only && tier == Tier::Exec {
                return Err(SdkError::invalid_arguments("Read-only session"));
            }
            Ok(plan)
        }
    }
}
