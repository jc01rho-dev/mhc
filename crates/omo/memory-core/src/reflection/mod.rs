//! Reflection scheduling and exports corresponding to `reflection/index.ts`.

pub mod abandoned;
pub mod assets;
pub mod completion_links;
pub mod completion_protected;
pub mod completion_repair;
pub mod completion_secret_scan;
pub mod completion_shrink;
pub mod completion_validation;
pub mod description_preflight;
pub mod dirty_recovery;
pub mod host_sweep;
pub mod identity_orphan_sweep;
pub mod launcher_host;
pub mod link_removals;
pub mod link_rewrite;
pub mod machine;
pub mod orphan_sweep;
pub mod park;
pub mod park_file;
pub mod quarantine;
pub mod release_without_promotion;
pub mod reservation;
pub mod run_id_high_water;
pub mod run_ledger;
pub mod run_process;
pub mod stale_holder;
pub mod stale_lock_reaper;
pub mod terminal_claim;
pub mod worktree;
pub mod worktree_integration;

pub use abandoned::{AbandonedLauncher, AbandonedReason, AbandonedRecord, write_abandoned};
pub use assets::{
    DREAM_PERSONA_MARKDOWN, REFLECTION_PERSONA_MARKDOWN, ReflectionPersona,
    ReflectionPersonaSection, load_dream_persona, load_reflection_persona, parse_sections,
};
pub use completion_links::{
    LinkRepair, RecognizedLinkRepair, apply_link_repair, recognize_link_repair,
};
pub use completion_protected::find_protected_notes;
pub use completion_repair::{
    DROPPED_TRAILER, DroppedEntry, STABLE_LOG_OUTPUT, commit_count, describe_dropped_entries,
    squash_without_paths,
};
pub use completion_secret_scan::{
    SecretLikeFailure, find_secret_like_failure, find_secret_like_failures,
};
pub use completion_shrink::find_shrunk_notes;
pub use completion_validation::{
    CompletionValidation, CompletionValidationOptions, frontmatter_block,
    list_reflection_changed_paths, paths_outside_target, read_dropped_trailers,
    validate_completion, validate_completion_with_options,
};
pub use description_preflight::{
    DescriptionPreflightWarn, TrimmedDescription, preflight_reflection_descriptions,
};
pub use host_sweep::{
    HOST_SWEEP_LOCK_FILE, HOST_SWEEP_STATE_FILE, HostSweepIdentity, HostSweepOptions,
    HostSweepResult, HostSweepState, HostSweepStep, read_host_sweep_state, sweep_host_identities,
};
pub use identity_orphan_sweep::{
    IdentityOrphanSweepOptions, IdentityOrphanSweepReport, sweep_identity_orphan_worktrees,
};
pub use launcher_host::{
    LauncherHostOwnership, LauncherHostProbe, create_launcher_machine_id_reader,
    current_launcher_machine_id, launcher_host_ownership, launcher_machine_hash,
};
pub use machine::{
    CapturedConversation, CompleteOptions, CompleteTransition, DreamOrigin, EvaluationAction,
    EvaluationResult, JournalSnapshot, MachineState, ReflectionEvent, ReflectionOutcome,
    ReflectionRequest, ReflectionTrigger, ReservationState, ReservedRun, TriggerConfig,
    complete_transition, evaluate_transitions, reserve_transition,
};
pub use orphan_sweep::{
    OrphanKind, REFLECTION_ORPHAN_GRACE_MS, ReflectionLeftovers, ReflectionOrphanReceipt,
    ReflectionOrphanSelection, ReflectionOrphanSweepOptions, RegisteredReflectionWorktree,
    list_reflection_leftovers, select_reflection_orphans, sweep_reflection_orphans,
};
pub use park::{
    REFLECTION_PARK_DETAIL_MAX_CHARS, REFLECTION_PARK_NON_RETRYABLE_STREAK,
    REFLECTION_PARK_PROBE_INTERVAL_MS, REFLECTION_PARK_RETRYABLE_STREAK, ReflectionFailureSignal,
    ReflectionParkFailure, ReflectionParkGate, ReflectionParkState, ReflectionParkStateError,
    apply_reflection_park_failure, clear_reflection_park, empty_reflection_park_state,
    gate_reflection_request, is_automatic_reflection_request, is_reflection_parked,
    mark_reflection_probe, parse_reflection_park_state,
};
pub use park_file::{
    PARK_FILENAME, ReflectionParkFile, ReflectionParkFileError, ReflectionParkTransition,
    is_unreadable_reflection_park_state, read_reflection_park_file,
};
pub use quarantine::{
    QUARANTINE_FILENAME, QuarantineReason, QuarantineRecord, RESERVATION_EVIDENCE_FILENAME,
    write_quarantine,
};
pub use release_without_promotion::{
    ReleaseError, ReleaseWithoutPromotionOptions, ReleaseWithoutPromotionResult,
    release_reservation_without_promotion,
};
pub use reservation::{
    CompletionResult, CompletionWithPark, ReflectionLauncherIdentity, ReflectionReservationStore,
    ReflectionReservationStoreOptions, ReservationDecision, ReservationError, ReservationResult,
};
pub use reservation::{is_reserved_run, move_reservation_file_aside, move_torn_reservation_aside};
pub use run_id_high_water::{
    REFLECTION_RUN_ID_PREFIX, RunIdHighWaterPaths, read_reflection_run_id_mark,
    record_reflection_run_id_mark, reflection_run_number, scan_reflection_run_high_water,
};
pub use run_ledger::{ReservationLedgerError, ReservationRunLedger, parse_reservation_run_ledger};
pub use run_process::{
    RecordedProcessSeams, RecordedProcessVerdict, RecordedStart, classify_recorded_process,
    classify_recorded_process_lenient,
};
pub use stale_holder::{
    LockReadError, ReflectionLockProbe, ReflectionLockVerdict, SystemReflectionLockProbe,
    classify_reflection_lock_holder,
};
pub use stale_lock_reaper::{
    DeadOwnerLockReport, QuarantineStrandedRunOptions, REFLECTION_LAUNCH_WINDOW_MS,
    STRANDED_RUN_GRACE_MS, StaleLockDecision, StaleLockProbe, StaleLockReapAction,
    StaleLockReaperAction, StaleLockReaperOptions, StaleLockReaperReport, StrandedRunAction,
    StrandedRunDecision, StrandedRunReport, TORN_LOCK_MIN_AGE_MS, TombstoneReport,
    decide_stale_reflection_lock, decide_stranded_run, format_stale_lock_fix_lines,
    is_settled_under_dead_launcher, quarantine_stranded_run, reclaim_dead_owner_locks,
    run_stale_lock_reaper, stranded_since,
};
pub use terminal_claim::{
    RunTerminalClaim, RunTerminalClaimKind, RunTerminalPublication, TerminalClaimError,
    claim_run_terminal, read_run_terminal_claim, read_run_terminal_publication,
    run_terminal_claim_matches,
};
pub use worktree::{
    ReflectionCleanupReceipt, ReflectionFinalizeMode, ReflectionFinalizeResult, ReflectionWorktree,
    ReflectionWorktreeIdentity, WorktreeError, create_reflection_worktree,
    discard_reflection_worktree, finalize_reflection_worktree,
    finalize_reflection_worktree_with_warn,
};
pub use worktree_integration::{
    IntegrateValidatedReflectionInput, LegacyAutoRunReceiptProbe, ReflectionIntegrationMode,
    ReflectionIntegrationProbe, ReflectionIntegrationResult, ValidatedReflectionTip,
    cleanup_reflection_worktree, integrate_validated_reflection, probe_legacy_auto_run_receipt,
    probe_reflection_integration,
};

pub mod stale_holder_proof;
