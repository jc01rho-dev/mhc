//! Port of `packages/coding-agent/src/core/tools/windows-nul-redirect.ts` (senpi#3765).

/// A character that ends an unquoted redirect target word (`/[\s;|&)<>]/`).
fn ends_redirect_target(ch: char) -> bool {
    ch.is_whitespace() || matches!(ch, ';' | '|' | '&' | ')' | '<' | '>')
}

/// Rewrites output redirects whose target is the cmd.exe device name `nul` (`>nul`, `2>nul`,
/// `&>nul`, `>>NUL`, `>|nul`) to `/dev/null`. Git Bash runs the bash tool on Windows, and it creates
/// a literal `nul` file for them, which git cannot index (senpi#3765). Only an unquoted redirect
/// target that is exactly `nul` (any case) changes; quoted text, comments, words such as `nullable`
/// or `nul.txt`, and input redirects stay as written. Commands with here-documents or legacy
/// arithmetic expansion are returned unchanged.
pub fn map_windows_nul_redirects(command: &str) -> String {
    if command.contains("<<") || command.contains("$[") {
        return command.to_owned();
    }
    let chars: Vec<char> = command.chars().collect();
    let mut out = String::with_capacity(command.len());
    let mut quote: Option<char> = None;
    // Arithmetic contexts (`$((a > nul))`, `((a > nul))`, `[[ a > nul ]]`) compare with `>`, they do not
    // redirect: track nesting depth so those `>` are left alone.
    let mut arithmetic_depth: usize = 0;
    let mut bracket_depth: usize = 0;
    // Open parens still unclosed, innermost last. Each entry records whether it started an expansion
    // (`$(` or `<(`) whose closing `)` stays part of the word, so a `#` right after it is no comment;
    // a plain subshell's closing `)` ends a command, so a `#` right after it starts a comment.
    let mut paren_stack: Vec<bool> = Vec::new();
    // Depth of `case … esac` constructs: their arm-terminating `)` closes no paren_stack entry.
    let mut case_depth: usize = 0;
    // Whether the most recently consumed `)` closed an expansion (meaningful only right after it).
    let mut last_close_was_expansion = false;
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if let Some(open) = quote {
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
            i += 1;
            out.push(chars[i]);
            i += 1;
            continue;
        }
        if ch == '\'' || ch == '"' {
            quote = Some(ch);
            out.push(ch);
            i += 1;
            continue;
        }
        if ch == '#'
            && (i == 0
                || chars[i - 1].is_whitespace()
                || matches!(chars[i - 1], ';' | '&' | '|' | '(')
                || (chars[i - 1] == ')' && !last_close_was_expansion))
        {
            let end = chars[i..]
                .iter()
                .position(|c| *c == '\n')
                .map_or(chars.len(), |offset| i + offset);
            out.extend(&chars[i..end]);
            i = end;
            continue;
        }
        // Track arithmetic contexts before redirect handling.
        if (ch == '$' && chars.get(i + 1) == Some(&'(') && chars.get(i + 2) == Some(&'('))
            || (ch == '(' && chars.get(i + 1) == Some(&'('))
        {
            arithmetic_depth += 1;
            // Register the arithmetic paren so its closing `)`s pop the right entry: the second
            // `)` of `$((x))#c` is an expansion close, not a plain subshell close.
            paren_stack.push(ch == '$');
            last_close_was_expansion = false;
            out.extend(&chars[i..i + 2]);
            i += 2;
            continue;
        }
        if arithmetic_depth > 0 && ch == ')' && chars.get(i + 1) == Some(&')') {
            // The two closing parens of `$((x))` (or the final pair of a nested arithmetic) leave
            // the arithmetic context in one step: the first may close an inner paren, the second
            // leaves arithmetic. The redirect scan must never see either.
            arithmetic_depth = arithmetic_depth.saturating_sub(2);
            let inner = paren_stack.pop().unwrap_or(false);
            let outer = paren_stack.pop().unwrap_or(false);
            // The inner entry is the expansion marker for `$((x))`; the outer entry is the
            // accounting marker for a nested pair. Keep the expansion bit when either carries it.
            last_close_was_expansion = inner || outer;
            out.extend(&chars[i..i + 2]);
            i += 2;
            continue;
        }
        if arithmetic_depth > 0 && ch == '(' {
            arithmetic_depth += 1;
            paren_stack.push(false);
            last_close_was_expansion = false;
            out.push(ch);
            i += 1;
            continue;
        }
        if arithmetic_depth > 0 && ch == ')' {
            arithmetic_depth -= 1;
            if arithmetic_depth == 0 {
                // The outermost arithmetic close: record whether it was an expansion close.
                if let Some(entry) = paren_stack.pop() {
                    last_close_was_expansion = entry;
                }
            }
            out.push(ch);
            i += 1;
            continue;
        }
        let word_at_i: String = chars[i..(i + 4).min(chars.len())].iter().collect();
        if word_at_i == "case" && chars.get(i + 4).is_some_and(|c| c.is_whitespace()) {
            case_depth += 1;
            out.extend(chars[i..i + 4].iter());
            i += 4;
            continue;
        }
        if word_at_i == "esac" && case_depth > 0 {
            case_depth -= 1;
            out.extend(chars[i..i + 4].iter());
            i += 4;
            continue;
        }
        if ch == '(' {
            // `<(` / `$(` reach here; a plain `(` is a subshell.
            let is_expansion = matches!(chars.get(i.wrapping_sub(1)), Some('$' | '<'));
            paren_stack.push(is_expansion);
            last_close_was_expansion = false;
            out.push(ch);
            i += 1;
            continue;
        }
        if ch == ')' && case_depth > 0 {
            // A `case` arm terminator: it closes no paren_stack entry, so an outer expansion's
            // `)` further out still pops the right entry.
            last_close_was_expansion = false;
            out.push(ch);
            i += 1;
            continue;
        }
        if ch == ')'
            && let Some(is_expansion) = paren_stack.pop()
        {
            last_close_was_expansion = is_expansion;
            out.push(ch);
            i += 1;
            continue;
        }
        last_close_was_expansion = false;
        if ch == '[' && chars.get(i + 1) == Some(&'[') {
            bracket_depth += 1;
            out.extend(&chars[i..i + 2]);
            i += 2;
            continue;
        }
        if bracket_depth > 0 {
            if ch == '[' && chars.get(i + 1) == Some(&'[') {
                bracket_depth += 1;
                out.extend(&chars[i..i + 2]);
                i += 2;
                continue;
            }
            if ch == ']' && chars.get(i + 1) == Some(&']') {
                bracket_depth -= 1;
                out.extend(&chars[i..i + 2]);
                i += 2;
                continue;
            }
            out.push(ch);
            i += 1;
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

#[cfg(test)]
mod tests {
    use super::map_windows_nul_redirects;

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
            (
                "echo kept 2>nul; ls missing-path >NUL 2>&1; echo tail >>nul",
                "echo kept 2>/dev/null; ls missing-path >/dev/null 2>&1; echo tail >>/dev/null",
            ),
            // A `)` closing `$(`/`<(`/subshell is part of the word, so `#` after it is no comment.
            ("echo $(pwd)#x 2>nul", "echo $(pwd)#x 2>/dev/null"),
            ("diff <(cat a)#x 2>nul", "diff <(cat a)#x 2>/dev/null"),
            ("echo <(true)#x 2>nul", "echo <(true)#x 2>/dev/null"),
            // The closing `)` of `$((...))` is an expansion close too: `#` after it is no comment.
            ("echo $((a + 1))#x 2>nul", "echo $((a + 1))#x 2>/dev/null"),
            ("echo $((a + 1)) # 2>nul", "echo $((a + 1)) # 2>/dev/null"),
            // A `case` arm `)` pops nothing: an outer `$(` still closes as an expansion.
            (
                "echo $(case $x in a) echo hi ;; esac)#x 2>nul",
                "echo $(case $x in a) echo hi ;; esac)#x 2>/dev/null",
            ),
            (
                "echo $(case $x in a) true ;; esac) # 2>nul",
                "echo $(case $x in a) true ;; esac) # 2>/dev/null",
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
            "(true)# don't\necho 'x >nul y'",
            "(true)#x 2>nul",
            "case $x in a)# don't\necho 'x >nul y'",
            // The operator `)` of a case arm still starts a comment at depth zero.
            "case $x in a) # 2>nul\nesac",
            "echo $[ 1 > nul ]",
            "cat <<EOF\n2>nul\nEOF",
            // Arithmetic and conditional contexts compare with `>`, they do not redirect.
            "echo $((a > nul))",
            "((a > nul)) && echo yes",
            "[[ $a > nul ]] && echo yes",
        ] {
            assert_eq!(map_windows_nul_redirects(command), command, "{command:?}");
        }
    }
}
