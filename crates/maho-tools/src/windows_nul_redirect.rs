//! Port of `packages/coding-agent/src/core/tools/windows-nul-redirect.ts` (senpi#3765).

/// A character that ends an unquoted redirect target word (`/[\s;|&)<>]/`).
fn ends_redirect_target(ch: char) -> bool {
    ch.is_whitespace() || matches!(ch, ';' | '|' | '&' | ')' | '<' | '>')
}

/// Whether the word at `i` sits where bash reads a reserved word: at a line start, after a command
/// separator or paren, or after a reserved word that starts a command list (`then case ...`). Only
/// there do `case` and `esac` open or close a case, so `echo case study` stays plain text. `extra`
/// adds reserved words valid only for one caller (`in` before an empty case's `esac`).
fn in_command_position(chars: &[char], i: usize, extra: &[&str]) -> bool {
    let mut end = i;
    while end > 0 && matches!(chars[end - 1], ' ' | '\t') {
        end -= 1;
    }
    if end == 0 || matches!(chars[end - 1], '\n' | ';' | '&' | '|' | '(' | ')') {
        return true;
    }
    let mut start = end;
    while start > 0 && !ends_redirect_target(chars[start - 1]) && chars[start - 1] != '(' {
        start -= 1;
    }
    let word: String = chars[start..end].iter().collect();
    matches!(
        word.as_str(),
        "then" | "do" | "else" | "elif" | "if" | "while" | "until" | "{" | "!" | "time"
    ) || extra.contains(&word.as_str())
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
    // `case … esac` nesting: each entry is the paren_stack length when the `case` began, so an arm
    // `)` is only a terminator at exactly that depth; a `)` closing an inner `$(...)` pops normally.
    let mut case_stacks: Vec<usize> = Vec::new();
    // Whether the most recently consumed `)` closed an expansion (meaningful only right after it).
    let mut last_close_was_expansion = false;
    // Index right after the last backslash-escaped character: a `#` there continues the word.
    let mut escape_end: Option<usize> = None;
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
            escape_end = Some(i);
            continue;
        }
        if ch == '\'' || ch == '"' {
            quote = Some(ch);
            out.push(ch);
            i += 1;
            continue;
        }
        if ch == '#'
            && escape_end != Some(i)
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
        // Track arithmetic contexts before redirect handling. The outermost `$((` / `((` takes one
        // paren_stack entry and sets `arithmetic_depth` to its two open parens.
        if ch == '$'
            && chars.get(i + 1) == Some(&'(')
            && chars.get(i + 2) == Some(&'(')
            && arithmetic_depth == 0
        {
            arithmetic_depth = 2;
            paren_stack.push(true);
            last_close_was_expansion = false;
            out.extend(&chars[i..i + 3]);
            i += 3;
            continue;
        }
        if ch == '(' && chars.get(i + 1) == Some(&'(') && arithmetic_depth == 0 {
            arithmetic_depth = 2;
            paren_stack.push(false);
            last_close_was_expansion = false;
            out.extend(&chars[i..i + 2]);
            i += 2;
            continue;
        }
        if arithmetic_depth > 0 {
            // Inside `$((...))` / `((...))` a `>` compares, it never redirects: nothing here reaches
            // the redirect scan. `arithmetic_depth` counts every open paren, nested `$((` / `((`
            // included, and the context ends when the opening pair's last paren closes.
            if ch == '(' {
                arithmetic_depth += 1;
            } else if ch == ')' {
                arithmetic_depth -= 1;
                if arithmetic_depth == 0 {
                    last_close_was_expansion = paren_stack.pop().unwrap_or(false);
                }
            }
            out.push(ch);
            i += 1;
            continue;
        }
        let word_at_i: String = chars[i..(i + 4).min(chars.len())].iter().collect();
        let at_word_start = i == 0
            || (escape_end != Some(i)
                && (chars[i - 1].is_whitespace()
                    || matches!(chars[i - 1], ';' | '&' | '|' | '(' | ')')));
        // Inside `[[ ... ]]`, `case` and `esac` are operands, never reserved words.
        if word_at_i == "case"
            && bracket_depth == 0
            && at_word_start
            && chars.get(i + 4).is_some_and(|c| c.is_whitespace())
            && in_command_position(&chars, i, &[])
        {
            case_stacks.push(paren_stack.len());
            out.extend(chars[i..i + 4].iter());
            i += 4;
            continue;
        }
        if word_at_i == "esac"
            && bracket_depth == 0
            && at_word_start
            && !case_stacks.is_empty()
            && chars.get(i + 4).is_none_or(|c| ends_redirect_target(*c))
            && in_command_position(&chars, i, &["in"])
        {
            case_stacks.pop();
            out.extend(chars[i..i + 4].iter());
            i += 4;
            continue;
        }
        if ch == '(' {
            // `<(` / `>(` / `$(` reach here; a plain `(` is a subshell.
            let is_expansion = escape_end != Some(i)
                && matches!(chars.get(i.wrapping_sub(1)), Some('$' | '<' | '>'));
            paren_stack.push(is_expansion);
            last_close_was_expansion = false;
            out.push(ch);
            i += 1;
            continue;
        }
        if ch == ')' && case_stacks.last() == Some(&paren_stack.len()) {
            // A `case` arm terminator at the case's own paren depth: it closes no paren_stack entry,
            // so an outer expansion's `)` further out still pops the right entry.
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
            ("echo $((a + 1)) # 2>nul", "echo $((a + 1)) # 2>nul"),
            // A `case` arm `)` pops nothing: an outer `$(` still closes as an expansion.
            (
                "echo $(case $x in a) echo hi ;; esac)#x 2>nul",
                "echo $(case $x in a) echo hi ;; esac)#x 2>/dev/null",
            ),
            (
                "echo $(case $x in a) true ;; esac) # 2>nul",
                "echo $(case $x in a) true ;; esac) # 2>nul",
            ),
            // A `$(...)` inside a case arm closes as an expansion even at case depth.
            (
                "case $x in a) echo $(pwd)#x 2>nul ;; esac",
                "case $x in a) echo $(pwd)#x 2>/dev/null ;; esac",
            ),
            // A nested `$((...))` stays arithmetic until its own `))`; the outer `>` compares.
            (
                "echo $(( $((2)) > nul )) 2>nul",
                "echo $(( $((2)) > nul )) 2>/dev/null",
            ),
            // Nested `((` inside arithmetic still closes as the outer expansion.
            (
                "echo $(( ((1 + 2)) > nul ))#x 2>nul",
                "echo $(( ((1 + 2)) > nul ))#x 2>/dev/null",
            ),
            // `esac` needs a word end, and closes after an arm `)` with no blank.
            (
                "echo $(case $x in a) echo esac_val ;; b) echo hi ;; esac)#x 2>nul",
                "echo $(case $x in a) echo esac_val ;; b) echo hi ;; esac)#x 2>/dev/null",
            ),
            (
                "echo $(case $x in a)esac)#x 2>nul",
                "echo $(case $x in a)esac)#x 2>/dev/null",
            ),
            // `case` outside command position is a plain word.
            (
                "echo $(echo case study)#x 2>nul",
                "echo $(echo case study)#x 2>/dev/null",
            ),
            (
                "echo $([[ $w == case ]] && echo ok)#x 2>nul",
                "echo $([[ $w == case ]] && echo ok)#x 2>/dev/null",
            ),
            (
                "echo $([[ a == b && case == $w ]] && echo ok)#x 2>nul",
                "echo $([[ a == b && case == $w ]] && echo ok)#x 2>/dev/null",
            ),
            (
                "echo $([[ ! case == $w ]] && echo ok)#x 2>nul",
                "echo $([[ ! case == $w ]] && echo ok)#x 2>/dev/null",
            ),
            (
                "echo $(case $x in a) [[ a == b || esac == $w ]] ;; b) echo hi ;; esac)#x 2>nul",
                "echo $(case $x in a) [[ a == b || esac == $w ]] ;; b) echo hi ;; esac)#x 2>/dev/null",
            ),
            (
                "if true; then case $x in a) true ;; esac; fi; echo $(pwd)#x 2>nul",
                "if true; then case $x in a) true ;; esac; fi; echo $(pwd)#x 2>/dev/null",
            ),
            // `>(` is a process substitution; an escaped operator does not start a comment.
            ("tee >(cat)#x 2>nul", "tee >(cat)#x 2>/dev/null"),
            ("echo \\)#x 2>nul", "echo \\)#x 2>/dev/null"),
            ("echo \\;#x 2>nul", "echo \\;#x 2>/dev/null"),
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
            "echo $(( $((2)) > nul ))",
            "echo $(( $((1 + $((2)))) > nul ))",
            "echo $(( ((((1)))) > nul ))",
            "(( $((2)) > nul ))# don't\necho 'x >nul y'",
            "((a > nul)) && echo yes",
            "[[ $a > nul ]] && echo yes",
        ] {
            assert_eq!(map_windows_nul_redirects(command), command, "{command:?}");
        }
    }
}
