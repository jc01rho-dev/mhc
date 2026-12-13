//! Resume interruption directive: hidden system reminder when a stopped turn resumes.
//!
//! Port of senpi `packages/coding-agent/src/core/stop-resume-directive.ts`.

pub const STOP_RESUME_CUSTOM_TYPE: &str = "session-resumed";

/// What a resume the user may not have seen asks before any cut-off call is repeated (senpi#7689).
pub const RESUME_REPEAT_RULE: &str = "Report what was cut off, then apply this session's own rules before repeating anything: when they do not settle \
it, repeat only calls that read, and ask the user before repeating any call that writes, sends, spends or changes \
anything outside your own working directory.";

pub const STOP_RESUME_DIRECTIVE_TEXT: &str = "<system-reminder>The user stopped the previous turn and has now resumed. Tool calls that the Stop interrupted show \
    an aborted result; they were not re-run and their side effects may be partial. Before repeating an aborted call \
    that writes, sends, spends or changes anything outside your own working directory, check what it already did. Then \
    continue the work.</system-reminder>";

/// The interrupted directive's lead-in, completed by `RESUME_REPEAT_RULE`; one source for the rule (senpi#7689).
const INTERRUPTED_RESUME_LEAD: &str = "<system-reminder>The previous run was interrupted (a restart or a crash) and has now resumed. Interrupted \
    tool calls show an aborted result; they were not re-run and their side effects may be partial. If a message \
    from the user follows, read it first. ";

pub fn interrupted_resume_directive_text() -> String {
    format!("{INTERRUPTED_RESUME_LEAD}{RESUME_REPEAT_RULE}</system-reminder>")
}

/// Why a held run resumes: a user Stop, or an interrupted run reopened (senpi#4204).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ResumeCause {
    #[default]
    Stop,
    Interrupted,
}

impl ResumeCause {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stop => "stop",
            Self::Interrupted => "interrupted",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StopResumeDirective {
    pub custom_type: String,
    pub content: String,
    pub display: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<serde_json::Value>,
}

pub fn stop_resume_directive(cause: ResumeCause) -> StopResumeDirective {
    match cause {
        ResumeCause::Interrupted => StopResumeDirective {
            custom_type: STOP_RESUME_CUSTOM_TYPE.to_owned(),
            content: interrupted_resume_directive_text(),
            display: false,
            details: Some(serde_json::json!({ "resumeCause": cause.as_str() })),
        },
        ResumeCause::Stop => StopResumeDirective {
            custom_type: STOP_RESUME_CUSTOM_TYPE.to_owned(),
            content: STOP_RESUME_DIRECTIVE_TEXT.to_owned(),
            display: false,
            details: None,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directive_properties() {
        let directive = stop_resume_directive(ResumeCause::Stop);
        assert_eq!(directive.custom_type, STOP_RESUME_CUSTOM_TYPE);
        assert!(!directive.display);
        assert_eq!(directive.content, STOP_RESUME_DIRECTIVE_TEXT);
        assert!(directive.details.is_none());
    }

    /// senpi test/suite/regressions/4204-interrupted-resume.test.ts: the interrupted cause marks `details.resumeCause`.
    #[test]
    fn interrupted_directive_marks_its_cause() {
        let directive = stop_resume_directive(ResumeCause::Interrupted);
        assert_eq!(directive.custom_type, STOP_RESUME_CUSTOM_TYPE);
        assert!(!directive.display);
        assert_eq!(
            directive.details,
            Some(serde_json::json!({"resumeCause": "interrupted"}))
        );
    }

    /// senpi test/suite/regressions/4204-interrupted-resume.test.ts (senpi#7689): the interrupted directive carries the
    /// repeat rule, and it is the only cause that does.
    #[test]
    fn interrupted_directive_carries_the_repeat_rule() {
        let interrupted = stop_resume_directive(ResumeCause::Interrupted);
        assert!(interrupted.content.contains(RESUME_REPEAT_RULE));
        let stopped = stop_resume_directive(ResumeCause::Stop);
        assert!(!stopped.content.contains(RESUME_REPEAT_RULE));
    }
}
