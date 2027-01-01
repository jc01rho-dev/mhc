pub fn sanitize_binary_output(value: &str) -> String {
    value
        .chars()
        .filter(|character| {
            matches!(character, '\t' | '\n' | '\r')
                || (*character > '\u{1f}' && !('\u{fff9}'..='\u{fffb}').contains(character))
        })
        .collect()
}
pub use maho_core::utils::shell::get_shell_env;
pub use maho_tools::shell::{
    GIT_BASH_PATH_ENV, RUN_COMMAND_FROM_ENV, SHELL_COMMAND_ENV, ShellConfig, ShellKind,
    TrackedDetachedChild, get_shell_config, kill_process_tree, kill_tracked_detached_children,
    list_tracked_detached_children, note_detached_child_exited, prune_tracked_detached_children,
    resolve_shell_kind, shell_config_for_path, track_detached_child_pid,
    untrack_detached_child_pid, windows_taskkill_candidates,
};
