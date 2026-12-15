//! Port of `packages/coding-agent/src/core/tools/windows-nul-redirect.ts` (senpi#3765).

/// A character that ends an unquoted redirect target word (`/[\s;|&)<>]/`).
fn ends_redirect_target(ch: char) -> bool {
    ch.is_whitespace() || matches!(ch, ';' | '|' | '&' | ')' | '<' | '>')
}

/// A character after which `#` starts a comment (`/[\s;&|()]/`).
fn starts_comment_after(ch: char) -> bool {
    ch.is_whitespace() || matches!(ch, ';' | '&' | '|' | '(' | ')')
}

/// Shell syntax the scanner does not track: ANSI-C strings, `[[ ]]` tests, arithmetic (`(( ))`,
/// `$[ ]`), parameter expansions and here-documents. Each can hold a `>` that is no redirect, or
/// quotes the scanner would misread, so a command containing one runs as written.
const UNTRACKED_SYNTAX: [&str; 6] = ["$'", "[[", "((", "$[", "${", "<<"];

/// Rewrites output redirects whose target is the cmd.exe device name `nul` (`>nul`, `2>nul`,
/// `&>nul`, `>>NUL`, `>|nul`) to `/dev/null`. Git Bash creates a literal `nul` file for them, which
/// git cannot index (senpi#3765). Only an unquoted redirect target that is exactly `nul` (any case)
/// changes; quoted text, comments, words such as `nullable` or `nul.txt`, and input redirects stay
/// as written. A command with syntax the scanner does not track (`UNTRACKED_SYNTAX`, or a command
/// substitution inside double quotes) is returned unchanged.
pub fn map_windows_nul_redirects(command: &str) -> String {
    if UNTRACKED_SYNTAX
        .iter()
        .any(|syntax| command.contains(syntax))
    {
        return command.to_owned();
    }
    let chars: Vec<char> = command.chars().collect();
    let mut out = String::with_capacity(command.len());
    let mut quote: Option<char> = None;
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if let Some(open) = quote {
            if open == '"' && (ch == '`' || (ch == '$' && chars.get(i + 1) == Some(&'('))) {
                return command.to_owned();
            }
            out.push(ch);
            if ch == '\\' && open == '"' && i + 1 < chars.len() {
                i += 1;
                out.push(chars[i]);
            } else if ch == open {
                quote = None;
            }
            i += 1;
            continue;
        }
        if ch == '\\' && i + 1 < chars.len() {
            out.push(ch);
            out.push(chars[i + 1]);
            i += 2;
            continue;
        }
        if ch == '\'' || ch == '"' {
            quote = Some(ch);
            out.push(ch);
            i += 1;
            continue;
        }
        if ch == '#' && (i == 0 || starts_comment_after(chars[i - 1])) {
            let end = chars[i..]
                .iter()
                .position(|c| *c == '\n')
                .map_or(chars.len(), |offset| i + offset);
            out.extend(&chars[i..end]);
            i = end;
            continue;
        }
        if ch != '>' {
            out.push(ch);
            i += 1;
            continue;
        }
        let mut j = i + 1;
        if matches!(chars.get(j), Some('>' | '|')) {
            j += 1;
        }
        if chars.get(j) == Some(&'&') {
            out.extend(&chars[i..j]);
            i = j;
            continue;
        }
        let mut k = j;
        while matches!(chars.get(k), Some(' ' | '\t')) {
            k += 1;
        }
        let word: String = chars[k..(k + 3).min(chars.len())].iter().collect();
        let after = chars.get(k + 3);
        if word.eq_ignore_ascii_case("nul") && after.is_none_or(|next| ends_redirect_target(*next))
        {
            out.extend(&chars[i..k]);
            out.push_str("/dev/null");
            i = k + 3;
            continue;
        }
        out.extend(&chars[i..j]);
        i = j;
    }
    out
}

/// The text a shell runs for `command`, shared by every path that hands a model command to a shell
/// (the bash tool, the terminal tools' spawn; senpi 8b1f6709a9 `commandForShell`). On a Windows machine
/// a POSIX shell (Git Bash) gets `nul` redirects mapped to `/dev/null` (senpi#3765); cmd.exe and
/// PowerShell keep `nul`, their own null device, and every other machine runs the command as written.
/// `target_is_windows` is the platform of the machine the shell runs on, and the shell kind is resolved
/// only for a command that may need the mapping.
pub fn command_for_shell(
    command: &str,
    target_is_windows: bool,
    shell_kind: impl FnOnce() -> Option<crate::shell::ShellKind>,
) -> String {
    let names_nul = command
        .as_bytes()
        .windows(3)
        .any(|word| word.eq_ignore_ascii_case(b"nul"));
    if !names_nul || !target_is_windows {
        return command.to_owned();
    }
    match shell_kind() {
        Some(crate::shell::ShellKind::Bash | crate::shell::ShellKind::Sh) => {
            map_windows_nul_redirects(command)
        }
        _ => command.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::{command_for_shell, map_windows_nul_redirects};
    use crate::shell::ShellKind;

    #[test]
    fn redirects_to_nul_reach_dev_null() {
        for (command, expected) in [
            ("cmd 2>nul", "cmd 2>/dev/null"),
            ("cmd >nul 2>&1", "cmd >/dev/null 2>&1"),
            ("cmd > NUL", "cmd > /dev/null"),
            ("cmd &>nul", "cmd &>/dev/null"),
            ("cmd >>nul; next", "cmd >>/dev/null; next"),
            ("cmd >|nul", "cmd >|/dev/null"),
            ("cmd 2>&1 >nul|tee x", "cmd 2>&1 >/dev/null|tee x"),
            ("echo $(pwd) 2>nul", "echo $(pwd) 2>/dev/null"),
            (
                "echo hi;# note\ncmd 2>nul",
                "echo hi;# note\ncmd 2>/dev/null",
            ),
            (
                "echo kept 2>nul; ls missing-path >NUL 2>&1; echo tail >>nul",
                "echo kept 2>/dev/null; ls missing-path >/dev/null 2>&1; echo tail >>/dev/null",
            ),
        ] {
            assert_eq!(map_windows_nul_redirects(command), expected, "{command:?}");
        }
    }

    #[test]
    fn everything_else_stays_as_written() {
        for command in [
            "echo '2>nul'",
            "echo \"a >nul b\"",
            "cmd >nullable",
            "cmd >nul.txt",
            "cmd <nul",
            "cmd 2>&1",
            "echo nul",
            "cmd # 2>nul",
            "cat <<EOF\n2>nul\nEOF",
            "echo $'foo\\' >nul '",
            "echo $'a\\'b' 'literal >nul x'",
            "echo \"$(echo \"a\" && echo \"b >nul c\")\"",
            "echo \"`echo \"b >nul c\"`\"",
            "echo hi;# >nul",
            "echo hi&# >nul",
            "echo hi|# >nul",
            "(# >nul\n)",
            "echo hi;# don't\necho 'keep >nul x'",
            "(true)# don't\necho 'x >nul y'",
            "case $x in a)# don't\necho 'x >nul y'",
            "echo $[ 1 > nul ]",
            "[[ \"$x\" > nul ]]",
            "(( a > nul ))",
            "(( a >> nul ))",
            "echo ${x:-foo>nul bar}",
            // A command holding untracked syntax runs as written even where a redirect follows it.
            "[[ $line =~ ^(#.*) ]] && echo ok 2>nul",
            "echo $(( $(echo 16)#ff )) 2>nul",
            "echo ${x:-a;#b} 2>nul",
        ] {
            assert_eq!(map_windows_nul_redirects(command), command, "{command:?}");
        }
    }

    /// senpi 8b1f6709a9: only a POSIX shell on a Windows machine gets the mapping.
    #[test]
    fn command_for_shell_maps_only_for_a_posix_shell_on_windows() {
        for (target_is_windows, kind, expected) in [
            (true, Some(ShellKind::Bash), "cmd 2>/dev/null"),
            (true, Some(ShellKind::Sh), "cmd 2>/dev/null"),
            (true, Some(ShellKind::Cmd), "cmd 2>nul"),
            (true, Some(ShellKind::Powershell), "cmd 2>nul"),
            (true, None, "cmd 2>nul"),
            (false, Some(ShellKind::Bash), "cmd 2>nul"),
        ] {
            assert_eq!(
                command_for_shell("cmd 2>nul", target_is_windows, || kind),
                expected,
                "windows={target_is_windows} kind={kind:?}"
            );
        }
    }

    #[test]
    fn command_for_shell_resolves_the_shell_only_for_a_command_naming_nul() {
        let mut resolved = 0;
        let command = command_for_shell("echo hi", true, || {
            resolved += 1;
            Some(ShellKind::Bash)
        });
        assert_eq!((command.as_str(), resolved), ("echo hi", 0));
        let command = command_for_shell("echo hi >NUL", true, || {
            resolved += 1;
            Some(ShellKind::Bash)
        });
        assert_eq!((command.as_str(), resolved), ("echo hi >/dev/null", 1));
    }
}
