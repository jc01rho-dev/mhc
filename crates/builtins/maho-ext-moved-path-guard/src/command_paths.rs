//! The paths a shell command or other free text names (senpi `command-paths.ts`). A `..` stays: where one leads
//! depends on the links before it (senpi#9448). A path the command assembles at run time is not seen.

use std::path::{Component, Path, PathBuf};

const HOME_ANCHORS: [&str; 5] = ["~", "$HOME", "${HOME}", "%USERPROFILE%", "$env:USERPROFILE"];

/// A path a command names. All but an absolute path outside quotes is a `guess`: it may be plain text
/// (senpi#9517).
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct CommandPath {
    pub(crate) path: PathBuf,
    pub(crate) guess: bool,
}

/// Whether `path` is a standard stream of the program that names it. That is no place on disk, and looking it up
/// would ask about a stream of this process (senpi#9556). Only the exact names: any other spelling is checked.
pub(crate) fn is_own_stream(path: &Path) -> bool {
    let Some(name) = path.to_str().and_then(|path| path.strip_prefix("/dev/")) else {
        return false;
    };
    matches!(name, "stdin" | "stdout" | "stderr")
        || name.strip_prefix("fd/").is_some_and(|number| {
            !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
        })
}

/// `path` made absolute from `cwd`, keeping its text.
pub(crate) fn absolute_as_written(cwd: &Path, path: &str) -> PathBuf {
    let written = Path::new(path);
    if written.is_absolute() {
        return written.to_path_buf();
    }
    let mut base = cwd.as_os_str().to_owned();
    let mut rest = path;
    let mut parts = written.components();
    match parts.next() {
        // `\x` names no drive; `cwd` supplies it.
        Some(Component::RootDir) => {
            base = cwd
                .components()
                .take_while(|part| matches!(part, Component::Prefix(_)))
                .collect::<PathBuf>()
                .into_os_string();
            base.push(path);
            return PathBuf::from(base);
        }
        // `C:x` names only the drive.
        Some(Component::Prefix(prefix)) => {
            let drive = prefix.as_os_str();
            rest = path.get(drive.len()..).unwrap_or_default();
            if cwd.components().next() != Some(Component::Prefix(prefix)) {
                base = drive.to_owned();
                base.push(std::path::MAIN_SEPARATOR_STR);
            }
        }
        _ => {}
    }
    if !base.to_string_lossy().ends_with(std::path::MAIN_SEPARATOR) {
        base.push(std::path::MAIN_SEPARATOR_STR);
    }
    base.push(rest);
    PathBuf::from(base)
}

fn with_platform_separators(path: &str) -> String {
    if std::path::MAIN_SEPARATOR == '/' {
        path.replace('\\', "/")
    } else {
        path.replace('/', "\\")
    }
}

fn drive_path(text: &[char]) -> bool {
    matches!(text, [letter, ':', '\\' | '/', ..] if letter.is_ascii_alphabetic())
}

/// Whether `text` starts like a UNC or device path: two backslashes, a server name or `?` or `.`, and a
/// separator. A doubled backslash of a regular expression (`\\s*`) is none of these.
fn unc_start(text: &[char]) -> bool {
    let ['\\', '\\', rest @ ..] = text else {
        return false;
    };
    let name = rest
        .iter()
        .take_while(|letter| letter.is_alphanumeric() || "-._@?".contains(**letter))
        .count();
    name > 0 && matches!(rest.get(name), Some('\\' | '/'))
}

fn anchored_path(word: &str, home: &str, windows: bool) -> Option<PathBuf> {
    if windows && unc_start(&word.chars().collect::<Vec<_>>()) {
        return Some(PathBuf::from(word));
    }
    for anchor in HOME_ANCHORS {
        if word == anchor {
            return Some(PathBuf::from(home));
        }
        if let Some(rest) = word
            .strip_prefix(anchor)
            .and_then(|rest| rest.strip_prefix(['/', '\\']))
        {
            return Some(PathBuf::from(with_platform_separators(&format!(
                "{home}/{rest}"
            ))));
        }
    }
    let start = word.chars().take(3).collect::<Vec<_>>();
    if drive_path(&start) {
        return Some(PathBuf::from(with_platform_separators(word)));
    }
    Path::new(word).is_absolute().then(|| PathBuf::from(word))
}

fn starts_with(text: &[char], prefix: &str) -> bool {
    let mut letters = text.iter();
    prefix.chars().all(|letter| letters.next() == Some(&letter))
}

/// The length of the anchor `text` starts with: `/`, a drive, or a home spelling followed by a separator,
/// quote or the end, and on Windows the `\\` of a UNC or device path.
// SAFETY-DIVERGENCE(senpi moved-path-guard/command-paths.ts): a backslash UNC or device path inside a longer
// quoted string is no anchored path; mhc anchors it on Windows, where the inner shell reads it.
fn anchor_length(text: &[char], windows: bool) -> Option<usize> {
    if windows && unc_start(text) {
        return Some(2);
    }
    for anchor in HOME_ANCHORS {
        let length = anchor.chars().count();
        if starts_with(text, anchor)
            && matches!(text.get(length), None | Some('\\' | '/' | '"' | '\''))
        {
            return Some(length);
        }
    }
    if drive_path(text) {
        return Some(3);
    }
    (text.first() == Some(&'/')).then_some(1)
}

/// Where the anchor starts and how long it is, past clustered short flags (`-C/path`) or an `@` reference.
fn anchor_after_flags(text: &[char], windows: bool) -> Option<(usize, usize)> {
    let skips: Vec<usize> = match text.first() {
        Some('-') => {
            let letters = text[1..]
                .iter()
                .take_while(|letter| letter.is_ascii_alphabetic())
                .count();
            (2..=letters + 1).rev().collect()
        }
        Some('@') => vec![1],
        _ => Vec::new(),
    };
    skips
        .into_iter()
        .chain([0])
        .find_map(|skip| anchor_length(&text[skip..], windows).map(|length| (skip, length)))
}

/// The word as the shell takes it, its quotes dropped.
fn unquoted(letters: &[char]) -> String {
    letters
        .iter()
        .filter(|letter| !matches!(letter, '"' | '\''))
        .collect()
}

/// Every anchored path anywhere in the text (inline code, flag values, quote-concatenated words): it starts
/// after a shell or quote boundary and runs to the next shell metacharacter. Quotes inside it are dropped, as
/// the shell drops them.
// SAFETY-DIVERGENCE(senpi moved-path-guard/command-paths.ts): a word runs on past `:` and `]`, which hides the
// path in front of them and the ones after a `:`; mhc also takes the word up to the first of the two.
fn embedded_paths(text: &str, home: &str, windows: bool) -> Vec<PathBuf> {
    let letters = text.chars().collect::<Vec<_>>();
    let mut paths = Vec::new();
    let mut at = 0;
    while at < letters.len() {
        let bounded = at == 0
            || letters[at - 1].is_whitespace()
            || "\"'`=(),;|&<>:[{".contains(letters[at - 1]);
        let Some((skip, length)) = bounded
            .then(|| anchor_after_flags(&letters[at..], windows))
            .flatten()
        else {
            at += 1;
            continue;
        };
        let start = at + skip;
        let mut end = start + length;
        while end < letters.len()
            && !letters[end].is_whitespace()
            && !";|&<>()`,{}".contains(letters[end])
        {
            end += 1;
        }
        paths.extend(anchored_path(
            &unquoted(&letters[start..end]),
            home,
            windows,
        ));
        // Both may belong to a file name, so the whole word above stays a path of its own. The `:` of
        // `\\?\C:` names a drive.
        let device_drive = matches!(
            letters.get(start..start + 4),
            Some(['\\' | '/', '\\' | '/', '?' | '.', '\\' | '/'])
        )
        .then_some(start + 5);
        if let Some(cut) = (start + length..end)
            .find(|&index| matches!(letters[index], ':' | ']') && Some(index) != device_drive)
        {
            end = cut;
            paths.extend(anchored_path(
                &unquoted(&letters[start..end]),
                home,
                windows,
            ));
        }
        at = end;
    }
    paths
}

/// The contents of every quoted string, and the text with each replaced by a space.
fn split_quoted(text: &str) -> (Vec<&str>, String) {
    let mut quoted = Vec::new();
    let mut bare = String::new();
    let mut rest = text;
    while let Some(open) = rest.find(['"', '\'']) {
        let (before, from) = rest.split_at(open);
        bare.push_str(before);
        let quote = if from.starts_with('"') { '"' } else { '\'' };
        match from[1..].split_once(quote) {
            Some((inside, after)) => {
                quoted.push(inside);
                bare.push(' ');
                rest = after;
            }
            None => {
                bare.push(quote);
                rest = &from[1..];
            }
        }
    }
    bare.push_str(rest);
    (quoted, bare)
}

fn words(segment: &str) -> Vec<String> {
    let (quoted, bare) = split_quoted(segment);
    let bare = bare
        .split(|letter: char| letter.is_whitespace() || "\"'`;|&<>()".contains(letter))
        .filter(|word| !word.is_empty());
    quoted
        .into_iter()
        .chain(bare)
        .flat_map(|word| word.split('='))
        .flat_map(|word| {
            // A relative word in a list (`dir:/mount`, `[dir]`) is taken whole and in its parts.
            let listed = !word.starts_with(['/', '\\']);
            let parts = word
                .split([':', '[', ']'])
                .filter(move |part| listed && *part != word && part.contains(['/', '\\']));
            std::iter::once(word).chain(parts)
        })
        .map(str::to_owned)
        .collect()
}

/// The command split on `;`, `|`, `&` and newlines that sit outside quotes.
fn segments(command: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut quote = None;
    let mut current = String::new();
    for letter in command.chars() {
        match quote {
            Some(open) if letter == open => quote = None,
            Some(_) => {}
            None if matches!(letter, '"' | '\'') => quote = Some(letter),
            None if matches!(letter, ';' | '&' | '|' | '\n') => {
                parts.push(std::mem::take(&mut current));
                continue;
            }
            None => {}
        }
        current.push(letter);
    }
    parts.push(current);
    parts
}

/// The working directory a leading `cd`/`pushd` moves to, from `cwd`.
// SAFETY-DIVERGENCE(senpi moved-path-guard/command-paths.ts): a `cd` with no folder or with an option before
// it is not followed; mhc takes the home for a bare `cd` and skips `-L`, `-P` and `--`.
fn cd_target(segment: &str, cwd: &Path, home: &str, windows: bool) -> Option<PathBuf> {
    let segment = segment.trim();
    let (verb, mut target) = segment
        .split_once(char::is_whitespace)
        .unwrap_or((segment, ""));
    if !["cd", "pushd", "Set-Location", "sl"].contains(&verb) {
        return None;
    }
    loop {
        target = target.trim_start();
        let (first, rest) = target
            .split_once(char::is_whitespace)
            .unwrap_or((target, ""));
        if !["-L", "-P", "--"].contains(&first) {
            break;
        }
        target = rest;
        if first == "--" {
            target = target.trim_start();
            break;
        }
    }
    if target.is_empty() {
        // A bare `pushd` swaps the folder stack, which the text does not show.
        return (verb != "pushd").then(|| PathBuf::from(home));
    }
    let quoted = ['"', '\''].iter().any(|quote| {
        target
            .strip_prefix(*quote)
            .and_then(|rest| rest.strip_suffix(*quote))
            .is_some_and(|inside| !inside.contains(*quote))
    });
    if !quoted && target.contains(char::is_whitespace) {
        return None;
    }
    let target = target.strip_prefix(['"', '\'']).unwrap_or(target);
    let target = target.strip_suffix(['"', '\'']).unwrap_or(target);
    Some(anchored_path(target, home, windows).unwrap_or_else(|| absolute_as_written(cwd, target)))
}

/// A network URL (`https://host/a/b`) names no local path, but its `//authority/path` tail reads as one
/// (senpi#3404). A scheme of two or more letters keeps a drive out; `file:` URLs and an empty authority
/// (`unix:///run/x.sock`) name local paths.
fn starts_network_url(text: &[char]) -> bool {
    if !text.first().is_some_and(char::is_ascii_alphabetic) {
        return false;
    }
    let scheme = text
        .iter()
        .take_while(|letter| letter.is_ascii_alphanumeric() || "+.-".contains(**letter))
        .count();
    let file = text[..scheme]
        .iter()
        .collect::<String>()
        .eq_ignore_ascii_case("file");
    scheme >= 2
        && !file
        && starts_with(&text[scheme..], "://")
        && text.get(scheme + 3) != Some(&'/')
}

/// The command with every network URL token blanked. A quoted URL runs to a quote of either kind, an unquoted
/// one to whitespace or a shell metacharacter; either ends at a comma that starts a local path and at a
/// substitution, whose operand the shell reads even inside double quotes.
// SAFETY-DIVERGENCE(senpi moved-path-guard/command-paths.ts): a quoted URL runs to the quote that closes the
// whole string, blanking the code and paths after a URL in nested quotes; mhc stops at the first quote.
fn without_network_urls(command: &str, windows: bool) -> String {
    let letters = command.chars().collect::<Vec<_>>();
    let mut out = String::new();
    let mut quote = None;
    let mut at = 0;
    while at < letters.len() {
        let letter = letters[at];
        let in_scheme =
            at > 0 && (letters[at - 1].is_ascii_alphanumeric() || "+.-".contains(letters[at - 1]));
        if !in_scheme && starts_network_url(&letters[at..]) {
            let mut end = at;
            while end < letters.len() {
                let next = letters[end];
                let substitution = next == '$' && matches!(letters.get(end + 1), Some('(' | '{'));
                let closed =
                    matches!(next, '"' | '\'') || (quote.is_none() && ";|&<>()`}".contains(next));
                let local = next == ',' && anchor_length(&letters[end + 1..], windows).is_some();
                if next.is_whitespace() || next == '`' || substitution || closed || local {
                    break;
                }
                end += 1;
            }
            out.extend(std::iter::repeat_n(' ', end - at));
            at = end;
            continue;
        }
        match quote {
            Some(open) if letter == open => quote = None,
            None if matches!(letter, '"' | '\'') => quote = Some(letter),
            _ => {}
        }
        out.push(letter);
        at += 1;
    }
    out
}

fn note(paths: &mut Vec<CommandPath>, path: PathBuf, guess: bool) {
    match paths.iter_mut().find(|known| known.path == path) {
        // A path a `cd` moves to is certain.
        Some(known) => known.guess &= guess,
        None => paths.push(CommandPath { path, guess }),
    }
}

/// Every anchored path embedded anywhere in the text, whole quoted strings that are paths, and relative words
/// that contain a separator, below the directory the latest `cd` in the same text moved to, else `cwd`.
pub(crate) fn command_paths(
    command: &str,
    cwd: &Path,
    home: &Path,
    windows: bool,
) -> Vec<CommandPath> {
    let home = home.to_string_lossy();
    let text = without_network_urls(command, windows);
    let mut paths = Vec::new();
    for path in embedded_paths(&text, &home, windows) {
        note(&mut paths, path, true);
    }
    for path in embedded_paths(&split_quoted(&text).1, &home, windows) {
        if let Some(known) = paths.iter_mut().find(|known| known.path == path) {
            known.guess = false;
        }
    }
    let mut current = cwd.to_path_buf();
    // Not every Windows shell goes home on a bare `cd` (cmd prints the folder), so there the folder before it
    // stays in question too.
    let mut stayed = None;
    for segment in segments(&text) {
        if let Some(moved) = cd_target(&segment, &current, &home, windows) {
            let bare = !segment.trim().contains(char::is_whitespace);
            stayed = (windows && bare).then(|| current.clone());
            current = moved.clone();
            note(&mut paths, moved, false);
            continue;
        }
        for word in words(&segment) {
            if let Some(path) = anchored_path(&word, &home, windows) {
                note(&mut paths, path, true);
            } else if word.contains(['/', '\\']) || word.starts_with('.') {
                for folder in std::iter::once(&current).chain(&stayed) {
                    note(&mut paths, absolute_as_written(folder, &word), true);
                }
            }
        }
    }
    paths
}
