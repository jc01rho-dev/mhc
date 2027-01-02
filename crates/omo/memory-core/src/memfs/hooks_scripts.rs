//! Git hook scripts installed into memory repositories.

/// Descriptor for a secret scanning pattern used in the pre-commit hook.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookSecretPattern {
    pub class: &'static str,
    pub ere: String,
    pub exclude: Option<String>,
}

/// The value a hook match carries ends where the TypeScript value tail ends (whitespace,
/// quotes, angle brackets, commas, closing delimiters), so what follows a value is scanned as
/// its own match (`token=$FOO,api_key=hunter2` refuses on `api_key`) and is never read as part
/// of the value. A balanced reference that itself holds a closing delimiter (`${X}`, `{{x}}`,
/// `[FILTERED]`) is taken whole, with any literal glued after it, so `${X}hunter2` is still one
/// value. The exclusion is anchored to the match's OWN keyword and separator, allows a closing
/// quote on the key (a quoted JSON or YAML key) and one opening quote on the value, and must
/// consume the whole value; the token list mirrors `REFERENCE_TOKEN` in `sync/redact.ts`. A value
/// opening with a quote or a delimiter is still screened (#11130).
/// `[^]"'<>,})[:space:]]` — the scanner's value-tail char class as an ERE bracket expression.
const VALUE_TAIL_ERE: &str = "[^]\"'<>,})[:space:]]";
const BALANCED_REFERENCE: &str =
    "(\\$\\{[A-Za-z_][A-Za-z0-9_]*\\}|\\{\\{[^}]*\\}\\}|\\[[A-Za-z]+\\])";
const VALUE: &str = "(([^[:space:]\"'<>,})]INTERPOLATED_BALANCED?|INTERPOLATED_BALANCED)VALUE_TAIL{0,255}|[\"']VALUE_TAIL{1,255})";
const REFERENCE_TOKEN: &str = "(process\\.env\\.[A-Za-z_][A-Za-z0-9_]*|os\\.environ(\\.get\\(|\\[)?|env\\.[A-Za-z_][A-Za-z0-9_]*|\\$\\{[A-Za-z_][A-Za-z0-9_]*\\}|\\$[A-Za-z_][A-Za-z0-9_]*|\\{\\{[^}]*\\}\\}|\\[(redacted|filtered)\\]|(redacted|filtered)|(bearer|changeme|placeholder|example|none|null|undefined|true|false))";
const MATCH_START: &str = "^[^A-Za-z0-9_]?";

/// Letters of `word` in either case, each optionally separated by whitespace, as
/// `split_credential_assignment` reads keys.
fn spaced_key(word: &str) -> String {
    word.chars()
        .map(|letter| {
            format!(
                "[{}{}]",
                letter.to_ascii_uppercase(),
                letter.to_ascii_lowercase()
            )
        })
        .collect::<Vec<String>>()
        .join("[[:space:]]*")
}

fn split_key() -> String {
    [
        spaced_key("authorization"),
        format!(
            "{}[[:space:]]*({}[[:space:]]*)?[Dd]",
            spaced_key("passw"),
            spaced_key("or")
        ),
        spaced_key("secret"),
        spaced_key("token"),
        format!(
            "{}[[:space:]]*[-_]?[[:space:]]*{}",
            spaced_key("api"),
            spaced_key("key")
        ),
    ]
    .join("|")
}

#[cfg(test)]
pub(super) fn shell_word(expression: &str) -> String {
    format!("'{}'", expression.replace('\'', "'\\''"))
}

fn value_expr() -> String {
    VALUE
        .replace("INTERPOLATED_BALANCED", BALANCED_REFERENCE)
        .replace("VALUE_TAIL", VALUE_TAIL_ERE)
}

fn quoted_reference_expr() -> String {
    format!("[\"']?{REFERENCE_TOKEN}$")
}

fn credential_assignment_ere() -> String {
    format!(
        "(^|[^A-Za-z0-9_])([Bb][Ee][Aa][Rr][Ee][Rr]|[Tt][Oo][Kk][Ee][Nn]|[Aa][Pp][Ii][-_]?[Kk][Ee][Yy]|[Ss][Ee][Cc][Rr][Ee][Tt]|[Pp][Aa][Ss][Ss][Ww][Oo][Rr][Dd]|[Pp][Aa][Ss][Ss][Ww][Dd]|[Pp][Ww][Dd])[\"']?[[:space:]]*[=:][[:space:]]*{}",
        value_expr()
    )
}

fn credential_assignment_exclude() -> String {
    format!(
        "{MATCH_START}[A-Za-z_-]+[\"']?[[:space:]]*[=:][[:space:]]*{}",
        quoted_reference_expr()
    )
}

fn authorization_header_ere() -> String {
    format!(
        "(^|[^A-Za-z0-9_])[Aa][Uu][Tt][Hh][Oo][Rr][Ii][Zz][Aa][Tt][Ii][Oo][Nn][[:space:]]*:[[:space:]]*[Bb][Ee][Aa][Rr][Ee][Rr][[:space:]]+{}",
        value_expr()
    )
}

fn authorization_header_exclude() -> String {
    format!(
        r#"{MATCH_START}authorization[[:space:]]*:[[:space:]]*bearer[[:space:]]+(([]"'<>,}})]|["']?{REFERENCE_TOKEN})$)"#
    )
}

fn split_credential_assignment_ere() -> String {
    format!(
        "({})[[:space:]]*[=:][[:space:]]*{}",
        split_key(),
        value_expr()
    )
}

fn split_credential_assignment_exclude() -> String {
    format!(
        "^[A-Za-z_[:space:]-]+[=:][[:space:]]*({}|[^[:space:]]{{1,5}}$)",
        quoted_reference_expr()
    )
}

/// POSIX-ERE copies of the scanner classes in `sync/redact.ts`, kept in the SAME ORDER (plus the
/// boundary-free split class the hook mirrors last, #11130).
fn build_hook_secret_patterns() -> Vec<HookSecretPattern> {
    vec![
        HookSecretPattern {
            class: "aws_access_key",
            ere: "(^|[^A-Za-z0-9_])AKIA[0-9A-Z]{16}([^A-Za-z0-9_]|$)".to_string(),
            exclude: None,
        },
        HookSecretPattern {
            class: "credential_assignment",
            ere: credential_assignment_ere(),
            exclude: Some(credential_assignment_exclude()),
        },
        HookSecretPattern {
            class: "authorization_header",
            ere: authorization_header_ere(),
            exclude: Some(authorization_header_exclude()),
        },
        HookSecretPattern {
            class: "openai_key",
            ere: "(^|[^A-Za-z0-9_])sk-(proj-)?[-_A-Za-z0-9]+([^A-Za-z0-9_-]|$)".to_string(),
            exclude: None,
        },
        HookSecretPattern {
            class: "vendor_token",
            ere: "(^|[^A-Za-z0-9_])(ghp|github_pat|glpat|xox[baprs])[-_][-_A-Za-z0-9]+([^A-Za-z0-9_-]|$)".to_string(),
            exclude: None,
        },
        HookSecretPattern {
            class: "split_credential_assignment",
            ere: split_credential_assignment_ere(),
            exclude: Some(split_credential_assignment_exclude()),
        },
    ]
}

/// The hook table, in declaration order.
pub fn hook_secret_patterns() -> Vec<HookSecretPattern> {
    build_hook_secret_patterns()
}

#[cfg(test)]
pub(super) fn secret_scan_lines(patterns: &[HookSecretPattern]) -> String {
    let mut lines = Vec::new();
    for pattern in patterns {
        let check = match &pattern.exclude {
            None => format!(
                "      if printf '%s' \"$blob\" | grep -E -q -e {}; then",
                shell_word(&pattern.ere)
            ),
            Some(exclude) => format!(
                "      if printf '%s' \"$blob\" | grep -E -o -e {} | grep -E -v -i -e {} | grep -q .; then",
                shell_word(&pattern.ere),
                shell_word(exclude)
            ),
        };
        lines.push(check);
        lines.push(format!(
            "        printf 'memory pre-commit: %s contains secret-like content ({})\\n' \"$p\"",
            pattern.class
        ));
        lines.push("      fi".to_string());
    }
    lines.join("\n")
}

/// Pre-commit validator script for staged memory markdown.
pub const PRE_COMMIT_HOOK_SCRIPT: &str = r##"#!/bin/sh
# Validate frontmatter in staged memory .md files.
# Installed by omo memory-core. Do not edit by hand - regenerated on startup.

# provenance is the claim receipt the memory tool stamps (#10488); its value is always a quoted JSON string.
# expires is the instant a file stops being projected (#11450); an unreadable value means no expiry, never a rejection.
ALL_KNOWN_KEYS="description read_only limit kind aliases provenance expires"
TAB=$(printf '\t')

fail_scan() {
  printf 'memory pre-commit: %s; refusing commit\n' "$1" >&2
  exit 1
}

fm_value() {
  # $1 = file content, $2 = key. Prints the value of a top-level frontmatter
  # key, or nothing when the key is absent.
  closing=$(printf '%s\n' "$1" | tail -n +2 | grep -n '^---$' | head -1 | cut -d: -f1)
  [ -z "$closing" ] && return 0
  printf '%s\n' "$1" | tail -n +2 | head -n $((closing - 1)) |
    grep "^$2:" | head -1 | cut -d: -f2- | sed 's/^ *//;s/ *$//'
}

check_plain_scalar() {
  # $1 = file, $2 = key, $3 = value. A quoted value is the renderer's own
  # output; a plain value must be one that strict YAML reads back verbatim.
  case "$3" in
    \"*|\'*|"") return 0 ;;
    *": "*|*":"|*" #"*|"#"*|"["*|"]"*|"{"*|"}"*|"&"*|"*"*|"!"*|"|"*|">"*|"%"*|"@"*|"\`"*|","*|"?"*|"-"|"- "*)
      printf "  %s: '%s' is not a safe YAML plain scalar (quote it, or remove ': ' and ' #'): %s\n" "$1" "$2" "$3"
      ;;
  esac
}

check_keys() {
  # $1 = file, $2 = HEAD content, $3 = frontmatter, $4 = key policy
  # ("contract" = memory key allowlist, "skill" = any key). Prints one error
  # line per offending frontmatter key. Runs in a pipeline subshell, so it
  # must never rely on assignments leaking to the caller.
  printf '%s\n' "$3" | while IFS= read -r line; do
    [ -z "$line" ] && continue
    # Indented lines are YAML continuations of the previous key.
    case "$line" in " "*|"$TAB"*) continue ;; esac

    key=$(printf '%s\n' "$line" | cut -d: -f1 | tr -d ' ')
    value=$(printf '%s\n' "$line" | cut -d: -f2- | sed 's/^ *//;s/ *$//')

    if [ "$4" != skill ]; then
      known=false
      for k in $ALL_KNOWN_KEYS; do
        [ "$key" = "$k" ] && known=true && break
      done
      if [ "$known" = false ]; then
        printf "  %s: unknown frontmatter key '%s' (allowed: %s)\n" "$1" "$key" "$ALL_KNOWN_KEYS"
        continue
      fi
    fi

    if [ "$key" != description ] && [ "$key" != aliases ] && [ "$key" != read_only ]; then
      check_plain_scalar "$1" "$key" "$value"
    fi

    if [ "$key" = read_only ]; then
      if [ -n "$2" ]; then
        [ "$value" != "$(fm_value "$2" read_only)" ] &&
          printf "  %s: 'read_only' is a protected field and cannot be changed by the agent\n" "$1"
      else
        printf "  %s: 'read_only' is a protected field and cannot be set by the agent\n" "$1"
      fi
    fi

    # Deviation from letta: a YAML block scalar ('>' or '|', with optional
    # chomping or indent modifiers) is rejected. letta accepted the indicator
    # as the value, which silently stored '>' as the description.
    if [ "$key" = description ]; then
      case "$value" in
        "") printf "  %s: 'description' must not be empty\n" "$1" ;;
        [\>\|]*) printf "  %s: 'description' must be a non-empty single line\n" "$1" ;;
        *) check_plain_scalar "$1" description "$value" ;;
      esac
    fi
  done
}

check_file() {
  # $1 = file, $2 = key policy ("contract" or "skill")
  file="$1"
  policy="${2:-contract}"
  staged=$(git show ":$file" 2>/dev/null) || {
    printf '  %s: staged file could not be read for frontmatter validation\n' "$file"
    return 0
  }

  if [ "$(printf '%s\n' "$staged" | head -1)" != "---" ]; then
    printf '  %s: missing frontmatter (must start with ---)\n' "$file"
    return 0
  fi

  closing_line=$(printf '%s\n' "$staged" | tail -n +2 | grep -n '^---$' | head -1 | cut -d: -f1)
  if [ -z "$closing_line" ]; then
    printf '  %s: frontmatter opened but never closed (missing closing ---)\n' "$file"
    return 0
  fi

  head_content=$(git show "HEAD:$file" 2>/dev/null || true)
  if [ -n "$head_content" ] && [ "$(fm_value "$head_content" read_only)" = "true" ]; then
    printf '  %s: file is read_only and cannot be modified\n' "$file"
    return 0
  fi

  frontmatter=$(printf '%s\n' "$staged" | tail -n +2 | head -n $((closing_line - 1)))
  check_keys "$file" "$head_content" "$frontmatter" "$policy"

  if ! printf '%s\n' "$frontmatter" | grep -q '^description:'; then
    printf "  %s: missing required field 'description'\n" "$file"
  fi

  if [ -n "$head_content" ] && [ -n "$(fm_value "$head_content" read_only)" ] &&
    [ -z "$(fm_value "$staged" read_only)" ]; then
    printf "  %s: 'read_only' is a protected field and cannot be removed by the agent\n" "$file"
  fi
}

check_read_only() {
  if [ "$(fm_value "$(git show "HEAD:$1" 2>/dev/null)" read_only)" = "true" ]; then
    printf '  %s: file is read_only and cannot be modified\n' "$1"
  fi
}

git rev-parse --git-dir >/dev/null 2>&1 || fail_scan "cannot scan staged changes (not in a git repository)"
staged_names=$(git -c core.quotePath=false diff --cached --name-only --diff-filter=ACMR 2>/dev/null) ||
  fail_scan "cannot list staged files"
# Every committed path this commit changes, deletes or retypes; a rename is listed by its old path.
changed_names=$(git -c core.quotePath=false diff --cached --no-renames --name-only --diff-filter=DMT 2>/dev/null) ||
  fail_scan "cannot list changed files"

errors=""
if [ -n "$staged_names$changed_names" ]; then
  errors=$(
    # Skills must always be directories: skills/<name>/SKILL.md.
    printf '%s\n' "$staged_names" |
      grep -E '^(memory/)?skills/[^/]+\.md$' |
      while IFS= read -r skill_file; do
        printf '  %s: invalid skill path (skills must be folders). Use skills/<name>/SKILL.md\n' "$skill_file"
      done

    # Memory content keys are an allowlist under system/, reference/ and people/.
    printf '%s\n' "$staged_names" |
      grep -E '^(memory/)?(system|reference|people)/.*\.md$' |
      while IFS= read -r file; do
        check_file "$file" contract
      done

    # SKILL.md is read by the skill loader as strict YAML: same value rules,
    # description required, any key allowed.
    printf '%s\n' "$staged_names" |
      grep -E '^(memory/)?skills/.+/SKILL\.md$' |
      while IFS= read -r file; do
        check_file "$file" skill
      done

    # A note marked read_only: true stays as it is wherever it lives.
    printf '%s\n' "$changed_names" |
      grep -i '\.md$' | grep -vE '^(memory/)?((system|reference|people)/|skills/.+/SKILL\.md$)' |
      while IFS= read -r file; do
        check_read_only "$file"
      done
  )
fi

if [ -n "$errors" ]; then
  echo "Frontmatter validation failed:"
  printf '%s\n' "$errors"
  exit 1
fi


# Secret-like material backstop for hand commits (regex-only defense in depth;
# the authoritative gates scan with evasion normalisation before this runs).
# Content is read by blob id from the raw diff (renames shown as an add, so a
# moved file is scanned too), so no file name (quoted,
# non-ASCII or carrying shell metacharacters) decides what gets scanned; the
# name is only ever printed, as data, in git's own quoting.
staged_raw=$(git diff --cached --no-renames --diff-filter=AMT --raw --no-abbrev 2>/dev/null) ||
  fail_scan "cannot read staged changes for secret screening"

secret_failed=""
if [ -n "$staged_raw" ]; then
  secret_failed=$(
    printf '%s\n' "$staged_raw" |
    while IFS= read -r line; do
      meta=${line%%"$TAB"*}
      p=${line#*"$TAB"}
      set -- $meta
      [ "$2" = "160000" ] && continue
      blob=$(git cat-file blob "$4" 2>/dev/null) || {
        printf 'memory pre-commit: %s could not be read for secret screening\n' "$p"
        continue
      }
      if printf '%s' "$blob" | grep -E -q -e '(^|[^A-Za-z0-9_])AKIA[0-9A-Z]{16}([^A-Za-z0-9_]|$)'; then
        printf 'memory pre-commit: %s contains secret-like content (aws_access_key)\n' "$p"
      fi
      if printf '%s' "$blob" | grep -E -o -e '(^|[^A-Za-z0-9_])([Bb][Ee][Aa][Rr][Ee][Rr]|[Tt][Oo][Kk][Ee][Nn]|[Aa][Pp][Ii][-_]?[Kk][Ee][Yy]|[Ss][Ee][Cc][Rr][Ee][Tt]|[Pp][Aa][Ss][Ss][Ww][Oo][Rr][Dd]|[Pp][Aa][Ss][Ss][Ww][Dd]|[Pp][Ww][Dd])["'\'']?[[:space:]]*[=:][[:space:]]*(([^[:space:]"'\''<>,})](\$\{[A-Za-z_][A-Za-z0-9_]*\}|\{\{[^}]*\}\}|\[[A-Za-z]+\])?|(\$\{[A-Za-z_][A-Za-z0-9_]*\}|\{\{[^}]*\}\}|\[[A-Za-z]+\]))[^]"'\''<>,})[:space:]]{0,255}|["'\''][^]"'\''<>,})[:space:]]{1,255})' | grep -E -v -i -e '^[^A-Za-z0-9_]?[A-Za-z_-]+["'\'']?[[:space:]]*[=:][[:space:]]*["'\'']?(process\.env\.[A-Za-z_][A-Za-z0-9_]*|os\.environ(\.get\(|\[)?|env\.[A-Za-z_][A-Za-z0-9_]*|\$\{[A-Za-z_][A-Za-z0-9_]*\}|\$[A-Za-z_][A-Za-z0-9_]*|\{\{[^}]*\}\}|\[(redacted|filtered)\]|(redacted|filtered)|(bearer|changeme|placeholder|example|none|null|undefined|true|false))$' | grep -q .; then
        printf 'memory pre-commit: %s contains secret-like content (credential_assignment)\n' "$p"
      fi
      if printf '%s' "$blob" | grep -E -o -e '(^|[^A-Za-z0-9_])[Aa][Uu][Tt][Hh][Oo][Rr][Ii][Zz][Aa][Tt][Ii][Oo][Nn][[:space:]]*:[[:space:]]*[Bb][Ee][Aa][Rr][Ee][Rr][[:space:]]+(([^[:space:]"'\''<>,})](\$\{[A-Za-z_][A-Za-z0-9_]*\}|\{\{[^}]*\}\}|\[[A-Za-z]+\])?|(\$\{[A-Za-z_][A-Za-z0-9_]*\}|\{\{[^}]*\}\}|\[[A-Za-z]+\]))[^]"'\''<>,})[:space:]]{0,255}|["'\''][^]"'\''<>,})[:space:]]{1,255})' | grep -E -v -i -e '^[^A-Za-z0-9_]?authorization[[:space:]]*:[[:space:]]*bearer[[:space:]]+(([]"'\''<>,})]|["'\'']?(process\.env\.[A-Za-z_][A-Za-z0-9_]*|os\.environ(\.get\(|\[)?|env\.[A-Za-z_][A-Za-z0-9_]*|\$\{[A-Za-z_][A-Za-z0-9_]*\}|\$[A-Za-z_][A-Za-z0-9_]*|\{\{[^}]*\}\}|\[(redacted|filtered)\]|(redacted|filtered)|(bearer|changeme|placeholder|example|none|null|undefined|true|false)))$)' | grep -q .; then
        printf 'memory pre-commit: %s contains secret-like content (authorization_header)\n' "$p"
      fi
      if printf '%s' "$blob" | grep -E -q -e '(^|[^A-Za-z0-9_])sk-(proj-)?[-_A-Za-z0-9]+([^A-Za-z0-9_-]|$)'; then
        printf 'memory pre-commit: %s contains secret-like content (openai_key)\n' "$p"
      fi
      if printf '%s' "$blob" | grep -E -q -e '(^|[^A-Za-z0-9_])(ghp|github_pat|glpat|xox[baprs])[-_][-_A-Za-z0-9]+([^A-Za-z0-9_-]|$)'; then
        printf 'memory pre-commit: %s contains secret-like content (vendor_token)\n' "$p"
      fi
      if printf '%s' "$blob" | grep -E -o -e '([Aa][[:space:]]*[Uu][[:space:]]*[Tt][[:space:]]*[Hh][[:space:]]*[Oo][[:space:]]*[Rr][[:space:]]*[Ii][[:space:]]*[Zz][[:space:]]*[Aa][[:space:]]*[Tt][[:space:]]*[Ii][[:space:]]*[Oo][[:space:]]*[Nn]|[Pp][[:space:]]*[Aa][[:space:]]*[Ss][[:space:]]*[Ss][[:space:]]*[Ww][[:space:]]*([Oo][[:space:]]*[Rr][[:space:]]*)?[Dd]|[Ss][[:space:]]*[Ee][[:space:]]*[Cc][[:space:]]*[Rr][[:space:]]*[Ee][[:space:]]*[Tt]|[Tt][[:space:]]*[Oo][[:space:]]*[Kk][[:space:]]*[Ee][[:space:]]*[Nn]|[Aa][[:space:]]*[Pp][[:space:]]*[Ii][[:space:]]*[-_]?[[:space:]]*[Kk][[:space:]]*[Ee][[:space:]]*[Yy])[[:space:]]*[=:][[:space:]]*(([^[:space:]"'\''<>,})](\$\{[A-Za-z_][A-Za-z0-9_]*\}|\{\{[^}]*\}\}|\[[A-Za-z]+\])?|(\$\{[A-Za-z_][A-Za-z0-9_]*\}|\{\{[^}]*\}\}|\[[A-Za-z]+\]))[^]"'\''<>,})[:space:]]{0,255}|["'\''][^]"'\''<>,})[:space:]]{1,255})' | grep -E -v -i -e '^[A-Za-z_[:space:]-]+[=:][[:space:]]*(["'\'']?(process\.env\.[A-Za-z_][A-Za-z0-9_]*|os\.environ(\.get\(|\[)?|env\.[A-Za-z_][A-Za-z0-9_]*|\$\{[A-Za-z_][A-Za-z0-9_]*\}|\$[A-Za-z_][A-Za-z0-9_]*|\{\{[^}]*\}\}|\[(redacted|filtered)\]|(redacted|filtered)|(bearer|changeme|placeholder|example|none|null|undefined|true|false))$|[^[:space:]]{1,5}$)' | grep -q .; then
        printf 'memory pre-commit: %s contains secret-like content (split_credential_assignment)\n' "$p"
      fi
    done
  )
fi
if [ -n "$secret_failed" ]; then
  printf '%s\n' "$secret_failed"
  exit 1
fi

exit 0
"##;

/// Post-commit mirror push script to an optional user-owned remote.
pub const POST_COMMIT_HOOK_SCRIPT: &str = r#"#!/bin/sh
# Push memory commits to the configured memory-repository mirror.
# Installed by omo memory-core. Do not edit by hand - regenerated on startup.
url=$(git config --local --get omo.memoryRepository.url 2>/dev/null)
[ -z "$url" ] && exit 0

branch=$(git symbolic-ref --quiet --short HEAD 2>/dev/null) || exit 0
[ -z "$branch" ] && exit 0
[ "$branch" != "main" ] && exit 0

log="$(git rev-parse --git-dir)/memory-repository-push.log"

push_to_mirror() {
  {
    printf '\n--- %s %s on %s ---\n' "$(date '+%Y-%m-%dT%H:%M:%S')" "$(git rev-parse --short HEAD)" "$branch"
    git push --quiet "$url" "$branch:$branch" 2>&1
    echo "exit=$?"
  } >> "$log" 2>&1
}

if [ "$OMO_MEMORY_PUSH_SYNC" = "1" ]; then
  push_to_mirror
  exit 0
fi

push_to_mirror &
exit 0
"#;
