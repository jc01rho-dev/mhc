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
    // Depth of `$(` / `<(` expansions and plain subshells still open. A `)` that closes one is part of
    // a word, so a `#` right after it is not a comment; only an operator `)` at depth zero can start one.
    let mut paren_depth: usize = 0;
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
                || (chars[i - 1] == ')' && paren_depth == 0))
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
            out.extend(&chars[i..i + 2]);
            i += 2;
            continue;
        }
        if ch == '(' {
            paren_depth += 1;
            out.push(ch);
            i += 1;
            continue;
        }
        if ch == ')' && paren_depth > 0 {
            paren_depth -= 1;
            out.push(ch);
            i += 1;
            continue;
        }
        if ch == '[' && chars.get(i + 1) == Some(&'[') {
            bracket_depth += 1;
            out.extend(&chars[i..i + 2]);
            i += 2;
            continue;
        }
        if arithmetic_depth > 0 {
            if ch == '(' {
                arithmetic_depth += 1;
            } else if ch == ')' {
                arithmetic_depth -= 1;
                if chars.get(i + 1) == Some(&')') && arithmetic_depth > 0 {
                    arithmetic_depth -= 1;
                    out.extend(&chars[i..i + 2]);
                    i += 2;
                    continue;
                }
            }
            out.push(ch);
            i += 1;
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
            ("(true)#x 2>nul", "(true)#x 2>/dev/null"),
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
