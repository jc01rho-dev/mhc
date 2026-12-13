//! Port of `core/tools/renderers/read.ts`.
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{LazyLock, Mutex};

use maho_tools::definition::ToolResult;
use maho_tools::path_utils::resolve_to_cwd;
use maho_tools::read_classifiers::{CompactReadKind, classify_read};
use maho_tui::components::text::Text;
use serde_json::Value;

use super::{RenderedComponent, ToolRenderContext, ToolRenderResultOptions, ToolRenderers};
use crate::components::keybinding_hints::{key_hint, key_text};
use crate::theme::{Theme, ThemeColor};
use crate::tools::render_utils::{get_text_output, render_tool_path, replace_tabs, str_value};

static COMPACT_RESOURCE_FILE_NAMES: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    HashSet::from([
        "AGENTS.override.md",
        "AGENTS.md",
        "AGENTS.MD",
        "CLAUDE.md",
        "CLAUDE.MD",
    ])
});

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompactKind {
    Docs,
    Resource,
    Skill,
    Memory,
}

#[derive(Clone, Debug)]
pub struct CompactReadClassification {
    pub kind: CompactKind,
    pub label: String,
    pub headline: Option<String>,
}

fn format_read_line_range(args: Option<&Value>, theme: &Theme) -> String {
    let offset = args
        .and_then(|args| args.get("offset"))
        .and_then(Value::as_u64);
    let limit = args
        .and_then(|args| args.get("limit"))
        .and_then(Value::as_u64);
    if offset.is_none() && limit.is_none() {
        return String::new();
    }
    let start_line = offset.unwrap_or(1);
    match limit {
        Some(limit) => theme.fg(
            ThemeColor::Warning,
            &format!(":{start_line}-{}", start_line + limit - 1),
        ),
        None => theme.fg(ThemeColor::Warning, &format!(":{start_line}")),
    }
}

fn read_path(args: Option<&Value>) -> Option<String> {
    let args = args?;
    str_value(args.get("file_path").or_else(|| args.get("path"))).flatten()
}

fn format_read_call(args: Option<&Value>, theme: &Theme, cwd: &str) -> String {
    format!(
        "{} {}{}",
        theme.fg(ThemeColor::ToolTitle, &theme.bold("read")),
        render_tool_path(read_path(args), theme, cwd, None),
        format_read_line_range(args, theme)
    )
}

fn trim_trailing_empty_lines(lines: &mut Vec<String>) {
    while lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
}

fn get_pi_docs_classification(absolute_path: &str) -> Option<CompactReadClassification> {
    let package_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..");
    let relative_path = Path::new(absolute_path).strip_prefix(&package_root).ok()?;
    let label = relative_path.to_string_lossy().replace('\\', "/");
    if label.is_empty()
        || label == ".."
        || label.starts_with("../")
        || Path::new(&label).is_absolute()
    {
        return None;
    }
    if label == "README.md" || label.starts_with("docs/") || label.starts_with("examples/") {
        return Some(CompactReadClassification {
            kind: CompactKind::Docs,
            label,
            headline: None,
        });
    }
    None
}

pub fn get_compact_read_classification(
    args: Option<&Value>,
    cwd: &str,
) -> Option<CompactReadClassification> {
    let raw_path = read_path(args)?;
    if raw_path.is_empty() {
        return None;
    }
    let absolute_path = resolve_to_cwd(&raw_path, Path::new(cwd));
    let file_name = absolute_path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    if file_name == "SKILL.md" {
        let label = absolute_path
            .parent()
            .and_then(Path::file_name)
            .map(|name| name.to_string_lossy().into_owned())
            .filter(|name| !name.is_empty())
            .unwrap_or(file_name);
        return Some(CompactReadClassification {
            kind: CompactKind::Skill,
            label,
            headline: None,
        });
    }

    // senpi#4405: a file inside a skill directory renders as `<skill>/<path inside the skill>`,
    // with the walk stopping at the temp root itself and the cache keyed by that root.
    if let Some(label) = get_skill_read_path(&absolute_path, Path::new(cwd)) {
        return Some(CompactReadClassification {
            kind: CompactKind::Skill,
            label,
            headline: None,
        });
    }

    if let Some(classification) = classify_read(&absolute_path, Path::new(cwd)) {
        return Some(CompactReadClassification {
            kind: match classification.kind {
                CompactReadKind::Docs => CompactKind::Docs,
                CompactReadKind::Resource => CompactKind::Resource,
                CompactReadKind::Skill => CompactKind::Skill,
                CompactReadKind::Memory => CompactKind::Memory,
            },
            label: classification.label,
            headline: classification.headline,
        });
    }

    if let Some(docs) = get_pi_docs_classification(&absolute_path.to_string_lossy()) {
        return Some(docs);
    }

    if COMPACT_RESOURCE_FILE_NAMES.contains(file_name.as_str()) {
        return Some(CompactReadClassification {
            kind: CompactKind::Resource,
            label: maho_core::paths::format_path_relative_to_cwd_or_absolute(
                &absolute_path.to_string_lossy(),
                cwd,
            ),
            headline: None,
        });
    }

    None
}

/// Transcript projection asks on every frame, so each directory is probed at most once per cwd,
/// temp root and home (senpi#4405). The walk also depends on `SKILL.md` presence, which the
/// upstream cache likewise does not revalidate until its size cap clears it.
type SkillRootKey = (PathBuf, PathBuf, PathBuf, PathBuf);
type SkillRootCache = HashMap<SkillRootKey, Option<PathBuf>>;
static SKILL_ROOT_CACHE: LazyLock<Mutex<SkillRootCache>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
const SKILL_ROOT_CACHE_LIMIT: usize = 2048;

fn is_same_or_inside(parent: &Path, child: &Path) -> bool {
    child.starts_with(parent)
}

fn find_skill_root(absolute_path: &Path, cwd: &Path, temp_root: &Path) -> Option<PathBuf> {
    let home = std::env::home_dir().unwrap_or_default();
    let inside_temp = is_same_or_inside(temp_root, absolute_path);
    let mut visited: Vec<(PathBuf, PathBuf, PathBuf)> = Vec::new();
    let mut skill_root: Option<PathBuf> = None;
    let mut directory = absolute_path.parent().map(Path::to_path_buf);
    while let Some(current) = directory {
        let key = (
            cwd.to_path_buf(),
            temp_root.to_path_buf(),
            home.clone(),
            current.clone(),
        );
        if let Some(cached) = SKILL_ROOT_CACHE
            .lock()
            .expect("skill root cache")
            .get(&key)
            .cloned()
        {
            skill_root = cached;
            break;
        }
        if current.parent().is_none()
            || current == home
            || is_same_or_inside(&current, cwd)
            || (inside_temp && (current == temp_root || !is_same_or_inside(temp_root, &current)))
        {
            break;
        }
        visited.push(key);
        if current.join("SKILL.md").exists() {
            skill_root = Some(current);
            break;
        }
        directory = current.parent().map(Path::to_path_buf);
    }
    {
        let mut cache = SKILL_ROOT_CACHE.lock().expect("skill root cache");
        if cache.len() + visited.len() > SKILL_ROOT_CACHE_LIMIT {
            cache.clear();
        }
        for key in visited {
            cache.insert(key, skill_root.clone());
        }
    }
    skill_root
}

/// Display path for a file that lives inside a skill directory: `<skill>/<path inside the skill>`.
pub fn get_skill_read_path(absolute_path: &Path, cwd: &Path) -> Option<String> {
    skill_read_path_in(absolute_path, cwd, &std::env::temp_dir())
}

fn skill_read_path_in(absolute_path: &Path, cwd: &Path, temp_root: &Path) -> Option<String> {
    let root = find_skill_root(absolute_path, cwd, temp_root)?;
    let skill_name = root.file_name()?.to_string_lossy().into_owned();
    let relative = absolute_path.strip_prefix(&root).ok()?;
    let mut segments = vec![skill_name];
    segments.extend(
        relative
            .components()
            .map(|component| component.as_os_str().to_string_lossy().into_owned()),
    );
    Some(segments.join("/"))
}

fn format_compact_read_call(
    classification: &CompactReadClassification,
    args: Option<&Value>,
    theme: &Theme,
) -> String {
    let expand_hint = theme.fg(
        ThemeColor::Dim,
        &format!(" ({} to expand)", key_text("app.tools.expand")),
    );
    if classification.kind == CompactKind::Skill {
        return theme.fg(ThemeColor::CustomMessageLabel, "\x1b[1m[skill]\x1b[22m ")
            + &theme.fg(ThemeColor::CustomMessageText, &classification.label)
            + &format_read_line_range(args, theme)
            + &expand_hint;
    }
    if classification.kind == CompactKind::Memory {
        let headline = classification
            .headline
            .clone()
            .unwrap_or_else(|| String::from("Recalled"));
        return theme.fg(ThemeColor::Accent, &format!("\x1b[1m✦ {headline}\x1b[22m"))
            + " "
            + &theme.fg(ThemeColor::CustomMessageText, &classification.label)
            + &format_read_line_range(args, theme)
            + &expand_hint;
    }
    let kind = match classification.kind {
        CompactKind::Docs => "docs",
        CompactKind::Resource => "resource",
        CompactKind::Skill => "skill",
        CompactKind::Memory => "memory",
    };
    theme.fg(ThemeColor::ToolTitle, &theme.bold(&format!("read {kind}")))
        + " "
        + &theme.fg(ThemeColor::Accent, &classification.label)
        + &format_read_line_range(args, theme)
        + &expand_hint
}

fn format_read_result(
    args: Option<&Value>,
    result: &ToolResult,
    options: ToolRenderResultOptions,
    theme: &Theme,
    show_images: bool,
    is_error: bool,
) -> String {
    if !options.expanded && !is_error {
        return String::new();
    }
    let raw_path = read_path(args);
    let output = get_text_output(Some(result), show_images);
    let language = if !is_error {
        raw_path
            .as_deref()
            .and_then(crate::theme::get_language_from_path)
    } else {
        None
    };
    let mut lines = match language {
        Some(language) => {
            crate::theme::highlight_code(theme, &replace_tabs(&output), Some(language))
        }
        None => output.split('\n').map(str::to_owned).collect(),
    };
    trim_trailing_empty_lines(&mut lines);
    let max_lines = if options.expanded { lines.len() } else { 10 };
    let display_lines: Vec<String> = lines.iter().take(max_lines).cloned().collect();
    let remaining = lines.len().saturating_sub(max_lines);
    let mut text = format!(
        "\n{}",
        display_lines
            .iter()
            .map(|line| if language.is_some() {
                replace_tabs(line)
            } else {
                theme.fg(ThemeColor::ToolOutput, &replace_tabs(line))
            })
            .collect::<Vec<_>>()
            .join("\n")
    );
    if remaining > 0 {
        text += &format!(
            "{} {}{}",
            theme.fg(
                ThemeColor::Muted,
                &format!("\n... ({remaining} more lines,")
            ),
            key_hint("app.tools.expand", "to expand", theme),
            theme.fg(ThemeColor::Muted, ")")
        );
    }
    text
}

#[derive(Default)]
pub struct ReadRenderers {
    classifications: HashMap<Option<String>, Option<CompactReadClassification>>,
}

impl ToolRenderers for ReadRenderers {
    fn is_built_in(&self) -> bool {
        true
    }
    fn render_call(
        &mut self,
        theme: &Theme,
        context: &ToolRenderContext<'_>,
    ) -> Option<RenderedComponent> {
        let args = Some(context.args);
        let classification = if context.expanded {
            None
        } else {
            let raw_path = read_path(args);
            match self.classifications.get(&raw_path) {
                Some(cached) => cached.clone(),
                None => {
                    let value = get_compact_read_classification(args, context.cwd);
                    self.classifications.insert(raw_path, value.clone());
                    value
                }
            }
        };
        let text_value = match classification {
            Some(classification) => format_compact_read_call(&classification, args, theme),
            None => format_read_call(args, theme, context.cwd),
        };
        Some(Rc::new(RefCell::new(Text::with_padding(text_value, 0, 0))))
    }

    fn render_result(
        &mut self,
        result: &ToolResult,
        options: ToolRenderResultOptions,
        theme: &Theme,
        context: &ToolRenderContext<'_>,
    ) -> Option<RenderedComponent> {
        let text = format_read_result(
            Some(context.args),
            result,
            options,
            theme,
            context.show_images,
            context.is_error,
        );
        Some(Rc::new(RefCell::new(Text::with_padding(text, 0, 0))))
    }
}

/// senpi#4405: the skill-root walk must not adopt a SKILL.md that sits at or above the temp
/// root, must not reuse a root found under an earlier temp root, and labels a file inside a
/// genuine skill (`<skill>/<path inside the skill>`, kind Skill) before other classifiers.
#[cfg(test)]
mod skill_root_tests {
    use super::*;

    fn temp_tree(skill_at: &str) -> (tempfile::TempDir, PathBuf, PathBuf) {
        let stray_root = tempfile::tempdir().expect("stray root");
        let temp_root = stray_root.path().join("job-tmp");
        let work = temp_root.join("work");
        std::fs::create_dir_all(&work).expect("work dir");
        let skill_dir = if skill_at == "temp-root" {
            &temp_root
        } else {
            stray_root.path()
        };
        std::fs::write(skill_dir.join("SKILL.md"), "# stray\n").expect("stray SKILL.md");
        let file = work.join("sample.ts");
        std::fs::write(&file, "export const answer = 42;\n").expect("sample file");
        (stray_root, temp_root, file)
    }

    #[test]
    fn a_stray_skill_above_the_temp_root_is_not_adopted() {
        let (_stray_root, temp_root, file) = temp_tree("above");
        assert_eq!(
            find_skill_root(&file, Path::new("/workspace"), &temp_root),
            None
        );
    }

    #[test]
    fn a_skill_directly_in_the_temp_root_is_not_adopted() {
        let (_stray_root, temp_root, file) = temp_tree("temp-root");
        assert_eq!(
            find_skill_root(&file, Path::new("/workspace"), &temp_root),
            None
        );
    }

    #[test]
    fn a_root_found_under_an_earlier_temp_root_is_not_reused() {
        let (stray_root, temp_root, file) = temp_tree("above");
        // Under the real temp dir the walk stops at the job-tmp root's parent chain via the home
        // and cwd guards only; the genuine ancestor skill above the (unstubbed) temp root is the
        // stray root itself, found while temp_root is not yet the temp root.
        let found = find_skill_root(&file, Path::new("/workspace"), Path::new("/nonexistent"));
        assert_eq!(found, Some(stray_root.path().to_path_buf()));
        assert_eq!(
            find_skill_root(&file, Path::new("/workspace"), &temp_root),
            None
        );
    }

    #[test]
    fn a_genuine_skill_under_the_temp_root_still_labels_the_file() {
        let stray_root = tempfile::tempdir().expect("root");
        let temp_root = stray_root.path().join("job-tmp");
        let skill = temp_root.join("genuine-skill");
        std::fs::create_dir_all(&skill).expect("skill dir");
        std::fs::write(skill.join("SKILL.md"), "# genuine\n").expect("SKILL.md");
        let file = skill.join("sample.ts");
        std::fs::write(&file, "export const answer = 42;\n").expect("sample file");
        let root = find_skill_root(&file, Path::new("/workspace"), &temp_root)
            .expect("genuine skill root");
        assert_eq!(root, skill);
        assert_eq!(
            skill_read_path_in(&file, Path::new("/workspace"), &temp_root).as_deref(),
            Some("genuine-skill/sample.ts")
        );
    }
}
