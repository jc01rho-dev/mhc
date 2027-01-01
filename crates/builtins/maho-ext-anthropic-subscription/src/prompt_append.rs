pub const REGION_START: &str = "<!--senpi:project-rules:1:start-->";
pub const REGION_END: &str = "<!--senpi:project-rules:1:end-->";
// PERF-DIVERGENCE(omo anthropic-subscription prompt-append.ts): upstream builds these config-dependent regexes per call; we memoize the three compiled regexes per config directory. Matches are identical.
fn config_regexes(config: &str) -> Option<std::sync::Arc<[regex::Regex; 3]>> {
    static CACHE: std::sync::LazyLock<
        std::sync::Mutex<std::collections::HashMap<String, std::sync::Arc<[regex::Regex; 3]>>>,
    > = std::sync::LazyLock::new(Default::default);
    let mut cache = CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(found) = cache.get(config) {
        return Some(found.clone());
    }
    let built = std::sync::Arc::new([
        regex::Regex::new(&format!(r"(?i)~/{config}\b")).ok()?,
        regex::Regex::new(&format!(r#"(^|[\s'"`])\.{config}/"#)).ok()?,
        regex::Regex::new(&format!(r"(?i)\b{config}\b")).ok()?,
    ]);
    cache.insert(config.to_owned(), built.clone());
    Some(built)
}
pub fn agents(
    cwd: &std::path::Path,
    agent_dir: &std::path::Path,
    config_directory: &str,
) -> Option<String> {
    let scope = InstructionScope {
        agent_dir_only: false,
        stop_at_key: None,
        home: maho_core::config::home_dir(),
    };
    arms_with_scope(cwd, agent_dir, config_directory, &scope)
}

/// senpi `instruction-scope.ts` (`InstructionScope`): where an upward AGENTS.md walk may read.
/// `home` and `stop_at_key` are injected so a fixture can name a temporary home (the HOME env var
/// is never mutated).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstructionScope {
    pub agent_dir_only: bool,
    /// The resolved [`maho_core::context_files::ContextFileLimits::stop_at_key`] of `contextFiles.stopAt`.
    pub stop_at_key: Option<String>,
    pub home: String,
}

/// What one directory of an upward walk does (senpi `instructionWalkStep`): read it and go on,
/// read it and stop, or stop before it.
enum WalkStep {
    Continue,
    Last,
    Stop,
}

impl InstructionScope {
    fn step(&self, dir: &std::path::Path) -> WalkStep {
        if !self.agent_dir_only && self.stop_at_key.is_none() {
            return WalkStep::Continue;
        }
        let key = maho_core::context_files::instruction_path_key(&dir.to_string_lossy());
        if self.agent_dir_only
            && !self.home.is_empty()
            && key == maho_core::context_files::instruction_path_key(&self.home)
        {
            return WalkStep::Stop;
        }
        if self.stop_at_key.as_deref() == Some(key.as_str()) {
            return WalkStep::Last;
        }
        WalkStep::Continue
    }
}

/// senpi `preset-append.ts` (`agentDirOnly` / `stopAt`): the nearest AGENTS.md walk honours the
/// instruction scope, so under `contextFiles.agentDirOnly` it stops below the home directory (no
/// instruction above home or in home reaches a Claude-subscription turn) and `stopAt` is the last
/// directory it reads. The agent dir's file still applies.
pub fn arms_with_scope(
    cwd: &std::path::Path,
    agent_dir: &std::path::Path,
    config_directory: &str,
    scope: &InstructionScope,
) -> Option<String> {
    let mut current = std::path::absolute(cwd).ok()?;
    let path = loop {
        let step = scope.step(&current);
        if matches!(step, WalkStep::Stop) {
            break agent_dir.join("AGENTS.md");
        }
        let candidate = current.join("AGENTS.md");
        if candidate.exists() {
            break candidate;
        }
        if matches!(step, WalkStep::Last) || !current.pop() {
            break agent_dir.join("AGENTS.md");
        }
    };
    let content = std::fs::read_to_string(path).ok()?;
    let config = regex::escape(config_directory.trim_start_matches('.'));
    let regexes = config_regexes(&config)?;
    let [home, dot, bare] = &*regexes;
    let content = home.replace_all(content.trim(), "~/.claude");
    let content = dot.replace_all(&content, "${1}.claude/");
    let content = bare.replace_all(&content, "environment").into_owned();
    if content.is_empty() {
        None
    } else {
        Some(format!("# CLAUDE.md\n\n{content}"))
    }
}
pub fn project_rules(prompt: Option<&str>) -> Option<&str> {
    let prompt = prompt?;
    let mut search = 0;
    while search <= prompt.len() {
        let start = search + prompt[search..].find(REGION_START)? + REGION_START.len();
        let end = start + prompt[start..].find(REGION_END)?;
        let region = prompt[start..end].trim();
        if region.starts_with("<project_rules>\n## Project Instructions\n")
            && region.ends_with("\n</project_rules>")
        {
            return Some(region);
        }
        search = start;
    }
    None
}
fn claude_skills_path_with_session(
    path: &str,
    global_root: &std::path::Path,
    project_root: &std::path::Path,
    session_id: Option<&str>,
    is_root: bool,
) -> String {
    let decoded = decode_path(path);
    let rewritten = claude_skills_path(&decoded, global_root, project_root);
    if rewritten != decoded {
        return encode_path(&rewritten);
    }
    match session_id {
        Some(session_id)
            if std::path::Path::new(&decoded).starts_with(global_root)
                || std::path::Path::new(&decoded).starts_with(project_root) =>
        {
            let opaque = if is_root {
                maho_core::skill_read_paths::skill_display_root(&decoded, session_id)
            } else {
                maho_core::skill_read_paths::skill_display_path(&decoded, session_id)
            };
            encode_path(&opaque)
        }
        _ => encode_path(&decoded),
    }
}

fn decode_path(path: &str) -> String {
    path.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

fn encode_path(path: &str) -> String {
    path.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn claude_skills_path(
    path: &str,
    global_root: &std::path::Path,
    project_root: &std::path::Path,
) -> String {
    let real_source = std::fs::canonicalize(path).ok();
    let global_claude = global_root
        .parent()
        .and_then(|p| p.parent())
        .or_else(|| global_root.parent())
        .map(|h| h.join(".claude").join("skills"));
    let project_claude = project_root
        .parent()
        .and_then(|p| p.parent())
        .map(|c| c.join(".claude").join("skills"));
    for (root, claude_display, claude_fs) in [
        (global_root, "~/.claude/skills", global_claude),
        (project_root, ".claude/skills", project_claude),
    ] {
        let Ok(inside) = std::path::Path::new(path).strip_prefix(root) else {
            continue;
        };
        let suffix = inside
            .to_string_lossy()
            .replace('\\', "/")
            .trim_start_matches('/')
            .to_owned();
        if let (Some(real_src), Some(claude_base)) = (&real_source, &claude_fs) {
            let candidate_fs = if suffix.is_empty() {
                claude_base.clone()
            } else {
                claude_base.join(&suffix)
            };
            if std::fs::canonicalize(&candidate_fs).ok().as_ref() != Some(real_src) {
                return path.to_owned();
            }
        }
        return if suffix.is_empty() {
            claude_display.to_owned()
        } else {
            format!("{claude_display}/{suffix}")
        };
    }
    path.to_owned()
}
pub fn skills(
    prompt: Option<&str>,
    global_root: &std::path::Path,
    project_root: &std::path::Path,
) -> Option<String> {
    skills_with_session(prompt, global_root, project_root, None)
}

/// The catalog with the #6107 opaque fallback when a Claude-form copy is missing or divergent.
pub fn skills_with_session(
    prompt: Option<&str>,
    global_root: &std::path::Path,
    project_root: &std::path::Path,
    session_id: Option<&str>,
) -> Option<String> {
    let prompt = prompt?;
    let start =
        prompt.find("The following skills provide specialized instructions for specific tasks.")?;
    let end = start + prompt[start..].find("</available_skills>")? + "</available_skills>".len();
    let block = prompt[start..end].trim();
    static ROOTS_TABLE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?s)<skill_roots>.*?</skill_roots>").expect("skill_roots regex")
    });
    static ROOT_ROW: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"<(r\d+)>([^<]+)</(r\d+)>").expect("root row regex")
    });
    static LOCATION: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"<location>([^<]+)</location>").expect("location regex")
    });
    static COMPACT_LOCATION: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?m)^(\s*- \S+ \[)([^\]]+)(\])").expect("compact location regex")
    });
    // alias -> (decoded real root, opaque root) for every root row rendered opaque.
    let mut opaque_roots = std::collections::HashMap::<String, (String, String)>::new();
    let with_roots = ROOTS_TABLE.replace_all(block, |table: &regex::Captures<'_>| {
        ROOT_ROW
            .replace_all(&table[0], |row: &regex::Captures<'_>| {
                if row[1] != row[3] {
                    return row[0].to_owned();
                }
                let alias = &row[1];
                let rewritten = claude_skills_path_with_session(
                    &row[2],
                    global_root,
                    project_root,
                    session_id,
                    true,
                );
                if rewritten.starts_with(maho_core::skill_read_paths::SKILL_LOCATION_SCHEME) {
                    opaque_roots.insert(
                        alias.to_owned(),
                        (decode_path(&row[2]), decode_path(&rewritten)),
                    );
                }
                format!("<{alias}>{rewritten}</{alias}>")
            })
            .into_owned()
    });
    let with_locations = LOCATION.replace_all(&with_roots, |capture: &regex::Captures<'_>| {
        let rewritten = match session_id
            .and_then(|session| opaque_alias_location(&capture[1], &opaque_roots, session))
        {
            Some(opaque) => opaque,
            None => claude_skills_path_with_session(
                &capture[1],
                global_root,
                project_root,
                session_id,
                false,
            ),
        };
        format!("<location>{rewritten}</location>")
    });
    Some(
        COMPACT_LOCATION
            .replace_all(&with_locations, |capture: &regex::Captures<'_>| {
                let location = session_id
                    .and_then(|session| opaque_alias_location(&capture[2], &opaque_roots, session))
                    .unwrap_or_else(|| capture[2].to_owned());
                format!("{}{location}{}", &capture[1], &capture[3])
            })
            .into_owned(),
    )
}

/// A root-relative location under an opaque root: the alias expands to `<opaque root>/<rest>`, which names a
/// readable file only when the skill sits directly under that root (senpi `skillDisplayPath` hashes the skill
/// directory's parent). Otherwise the location is rendered as the file's own opaque path, so every advertised
/// location resolves through `prepare_skill_read_arguments`. `None` keeps the location as written.
fn opaque_alias_location(
    location: &str,
    opaque_roots: &std::collections::HashMap<String, (String, String)>,
    session_id: &str,
) -> Option<String> {
    let decoded = decode_path(location);
    let (alias, rest) = decoded.split_once('/')?;
    let (root, opaque_root) = opaque_roots.get(alias)?;
    let file = std::path::Path::new(root).join(rest);
    let display =
        maho_core::skill_read_paths::skill_display_path(&file.to_string_lossy(), session_id);
    (display != format!("{opaque_root}/{rest}")).then(|| encode_path(&display))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn nearest_agents_wins_and_empty_file_does_not_fall_back() {
        let directory = tempfile::tempdir().expect("dir");
        let global = directory.path().join("global");
        let project = directory.path().join("project");
        let child = project.join("child");
        std::fs::create_dir_all(&global).expect("global");
        std::fs::create_dir_all(&child).expect("child");
        std::fs::write(global.join("AGENTS.md"), "global").expect("global file");
        std::fs::write(
            project.join("AGENTS.md"),
            " ~/omo/skills ~/.omo/skills .omo/file omo ",
        )
        .expect("project file");
        assert_eq!(
            agents(&child, &global, ".omo").expect("agents"),
            "# CLAUDE.md\n\n~/.claude/skills ~/.environment/skills .claude/file environment"
        );
        std::fs::write(child.join("AGENTS.md"), "  ").expect("empty");
        assert!(agents(&child, &global, ".omo").is_none());
    }
    /// row 161 (`preset-append.ts`): with `agentDirOnly` on, the home directory's own AGENTS.md is
    /// not the nearest instruction file; the agent dir's file applies instead. With it off, the home
    /// file is used exactly as before.
    #[test]
    fn agent_dir_only_skips_the_home_agents_file() {
        let directory = tempfile::tempdir().expect("dir");
        let home = directory.path().join("home");
        let project = home.join("project");
        let child = project.join("child");
        let agent_dir = home.join("agent");
        std::fs::create_dir_all(&child).expect("mkdir");
        std::fs::create_dir_all(&agent_dir).expect("mkdir");
        std::fs::write(home.join("AGENTS.md"), "home instructions").expect("home file");
        std::fs::write(agent_dir.join("AGENTS.md"), "agent instructions").expect("agent file");
        let home_str = home.to_string_lossy().into_owned();

        let open = InstructionScope {
            agent_dir_only: false,
            stop_at_key: None,
            home: home_str.clone(),
        };
        let confined = InstructionScope {
            agent_dir_only: true,
            stop_at_key: None,
            home: home_str.clone(),
        };
        assert_eq!(
            arms_with_scope(&child, &agent_dir, ".omo", &open).expect("agents"),
            "# CLAUDE.md\n\nhome instructions",
            "flag off keeps the home file"
        );
        assert_eq!(
            arms_with_scope(&child, &agent_dir, ".omo", &confined).expect("agents"),
            "# CLAUDE.md\n\nagent instructions",
            "agentDirOnly skips the home file and falls to the agent dir"
        );
        // A project file below home still wins either way.
        std::fs::write(project.join("AGENTS.md"), "project instructions").expect("project file");
        assert_eq!(
            arms_with_scope(&child, &agent_dir, ".omo", &confined).expect("agents"),
            "# CLAUDE.md\n\nproject instructions"
        );
    }

    /// senpi#7774: under `agentDirOnly` the walk stops below home, so an AGENTS.md above home
    /// never reaches a Claude-subscription turn; `stopAt` bounds the walk inclusively.
    #[test]
    fn agent_dir_only_and_stop_at_bound_the_upward_walk() {
        let directory = tempfile::tempdir().expect("dir");
        let outer = directory.path();
        let home = outer.join("home");
        let project = home.join("project");
        let child = project.join("child");
        let agent_dir = home.join("agent");
        std::fs::create_dir_all(&child).expect("mkdir");
        std::fs::create_dir_all(&agent_dir).expect("mkdir");
        std::fs::write(outer.join("AGENTS.md"), "above home").expect("outer file");
        std::fs::write(agent_dir.join("AGENTS.md"), "agent instructions").expect("agent file");
        let home_str = home.to_string_lossy().into_owned();

        let open = InstructionScope {
            agent_dir_only: false,
            stop_at_key: None,
            home: home_str.clone(),
        };
        let confined = InstructionScope {
            agent_dir_only: true,
            stop_at_key: None,
            home: home_str.clone(),
        };
        assert_eq!(
            arms_with_scope(&child, &agent_dir, ".omo", &open).expect("agents"),
            "# CLAUDE.md\n\nabove home"
        );
        assert_eq!(
            arms_with_scope(&child, &agent_dir, ".omo", &confined).expect("agents"),
            "# CLAUDE.md\n\nagent instructions",
            "the walk stops below home instead of reading above it"
        );

        // stopAt names the last directory read, its own AGENTS.md included.
        std::fs::write(project.join("AGENTS.md"), "project instructions").expect("project file");
        let stop = InstructionScope {
            agent_dir_only: false,
            stop_at_key: Some(maho_core::context_files::instruction_path_key(
                &project.to_string_lossy(),
            )),
            home: home_str,
        };
        assert_eq!(
            arms_with_scope(&child, &agent_dir, ".omo", &stop).expect("agents"),
            "# CLAUDE.md\n\nproject instructions"
        );
        // Nothing at stopAt: the walk stops there and falls back to the agent dir.
        std::fs::remove_file(project.join("AGENTS.md")).expect("remove");
        assert_eq!(
            arms_with_scope(&child, &agent_dir, ".omo", &stop).expect("agents"),
            "# CLAUDE.md\n\nagent instructions"
        );
    }

    #[test]
    fn reserved_region_rejects_false_candidate_and_unterminated_region() {
        let valid = "<project_rules>\n## Project Instructions\nrule\n</project_rules>";
        let prompt = format!(
            "{REGION_START}invalid{REGION_END} unrelated {REGION_START}{valid}{REGION_END} tail"
        );
        assert_eq!(project_rules(Some(&prompt)), Some(valid));
        assert_eq!(project_rules(Some(&format!("{REGION_START}{valid}"))), None);
    }
    #[test]
    fn skill_paths_rewrite_only_known_roots_and_require_end_marker() {
        let prompt = "The following skills provide specialized instructions for specific tasks.\n<available_skills><location>/global/skills/test</location><location>/project/.senpi/skills/local</location><location>/other/test</location></available_skills>tail";
        let result = skills(
            Some(prompt),
            std::path::Path::new("/global/skills"),
            std::path::Path::new("/project/.senpi/skills"),
        )
        .expect("skills");
        assert!(result.contains("<location>~/.claude/skills/test</location>"));
        assert!(result.contains("<location>.claude/skills/local</location>"));
        assert!(result.contains("<location>/other/test</location>"));
        assert!(!result.ends_with("tail"));
        assert!(
            skills(
                Some("The following skills provide specialized instructions for specific tasks."),
                std::path::Path::new("/global"),
                std::path::Path::new("/project")
            )
            .is_none()
        );
    }
    #[test]
    fn skill_roots_table_rewrites_only_when_target_is_not_a_divergent_real_file() {
        let prompt = "The following skills provide specialized instructions for specific tasks.\n<skill_roots>\n  <r0>/global/skills</r0>\n  <r1>/project/.senpi/skills</r1>\n</skill_roots>\n<available_skills><location>r0/demo/SKILL.md</location></available_skills>";
        let result = skills(
            Some(prompt),
            std::path::Path::new("/global/skills"),
            std::path::Path::new("/project/.senpi/skills"),
        )
        .expect("skills");
        assert!(result.contains("<r0>~/.claude/skills</r0>"));
        assert!(result.contains("<r1>.claude/skills</r1>"));

        let dir = tempfile::tempdir().expect("tempdir");
        let project_skills = dir.path().join(".omo").join("skills");
        std::fs::create_dir_all(&project_skills).expect("create project skills");
        let real_prompt = format!(
            "The following skills provide specialized instructions for specific tasks.\n<skill_roots>\n  <r0>{}</r0>\n</skill_roots>\n<available_skills><location>r0/a/SKILL.md</location></available_skills>",
            project_skills.display()
        );
        let kept = skills(
            Some(&real_prompt),
            std::path::Path::new("/nonexistent/global/skills"),
            &project_skills,
        )
        .expect("skills");
        assert!(kept.contains(&format!("<r0>{}</r0>", project_skills.display())));
    }
    #[test]
    fn opposing_duplicate_skill_names_stay_opaque_and_distinct_per_session() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("skills");
        let nested = root.join("team").join("duplicate").join("SKILL.md");
        let flat = root.join("duplicate").join("SKILL.md");
        for file in [&nested, &flat] {
            std::fs::create_dir_all(file.parent().expect("skill dir")).expect("skill dir");
            std::fs::write(file, "SELECTED").expect("skill file");
        }
        std::fs::write(
            nested.parent().expect("skill dir").join("unadvertised.md"),
            "no",
        )
        .expect("sibling");
        let prompt = format!(
            "The following skills provide specialized instructions for specific tasks.\n<skill_roots>\n<r0>{}</r0>\n</skill_roots>\n<available_skills><location>{}</location><location>{}</location></available_skills>",
            root.display(),
            flat.display(),
            nested.display()
        );
        let rendered = skills_with_session(
            Some(&prompt),
            &root,
            std::path::Path::new("/nonexistent/project/skills"),
            Some("session-a"),
        )
        .expect("skills");
        assert!(!rendered.contains(&root.display().to_string()));
        let expected_root =
            maho_core::skill_read_paths::skill_display_root(&root.to_string_lossy(), "session-a");
        assert!(rendered.contains(&format!("<r0>{expected_root}</r0>")));
        assert!(rendered.contains(&format!(
            "<location>{expected_root}/duplicate/SKILL.md</location>"
        )));
        // senpi skillDisplayPath: a location hashes the skill directory's parent, so the nested copy sits under its
        // own opaque root and keeps only `<skill dir>/<file>`.
        let team_root = maho_core::skill_read_paths::skill_display_root(
            &root.join("team").to_string_lossy(),
            "session-a",
        );
        assert_ne!(team_root, expected_root);
        assert!(rendered.contains(&format!(
            "<location>{team_root}/duplicate/SKILL.md</location>"
        )));
        let other = skills_with_session(
            Some(&prompt),
            &root,
            std::path::Path::new("/nonexistent/project/skills"),
            Some("session-b"),
        )
        .expect("skills");
        let other_root =
            maho_core::skill_read_paths::skill_display_root(&root.to_string_lossy(), "session-b");
        assert!(other.contains(&format!("<r0>{other_root}</r0>")));
        assert_ne!(rendered, other);
        let path_for = |skill_file: &std::path::Path| -> String {
            maho_core::skill_read_paths::prepare_skill_read_arguments(
                serde_json::json!({"path": maho_core::skill_read_paths::skill_display_path(&skill_file.to_string_lossy(), "session-a")}),
                "session-a",
                &[maho_core::skills::Skill {
                    name: "duplicate".into(),
                    file_path: skill_file.to_string_lossy().into_owned(),
                    ..Default::default()
                }],
            )
            .expect("exact loaded file")["path"]
                .as_str()
                .expect("path")
                .to_owned()
        };
        assert_eq!(path_for(&flat), flat.to_string_lossy());
        assert_eq!(path_for(&nested), nested.to_string_lossy());
        let sibling = maho_core::skill_read_paths::skill_display_path(
            &root
                .join("team")
                .join("duplicate")
                .join("unadvertised.md")
                .to_string_lossy(),
            "session-a",
        );
        assert!(
            maho_core::skill_read_paths::prepare_skill_read_arguments(
                serde_json::json!({"path": sibling}),
                "session-a",
                &[maho_core::skills::Skill {
                    name: "duplicate".into(),
                    file_path: nested.to_string_lossy().into_owned(),
                    ..Default::default()
                }]
            )
            .is_err()
        );
        let outside = format!("{expected_root}/../../outside");
        assert!(
            maho_core::skill_read_paths::prepare_skill_read_arguments(
                serde_json::json!({"path": outside}),
                "session-a",
                &[maho_core::skills::Skill {
                    name: "duplicate".into(),
                    file_path: nested.to_string_lossy().into_owned(),
                    ..Default::default()
                }]
            )
            .is_err()
        );
    }
    /// Expands an advertised location the way the catalog tells the model to: `rN/<rest>` -> `<rN root>/<rest>`.
    fn expand_advertised(rendered: &str, location: &str) -> String {
        let decoded = decode_path(location);
        let roots: std::collections::HashMap<String, String> =
            regex::Regex::new(r"<(r\d+)>([^<]+)</r\d+>")
                .expect("root regex")
                .captures_iter(rendered)
                .map(|row| (row[1].to_owned(), decode_path(&row[2])))
                .collect();
        match decoded.split_once('/') {
            Some((alias, rest)) if roots.contains_key(alias) => format!("{}/{rest}", roots[alias]),
            _ => decoded,
        }
    }
    #[test]
    fn root_relative_locations_under_an_opaque_root_resolve_to_each_loaded_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("skills");
        let flat = root.join("duplicate").join("SKILL.md");
        let nested = root.join("team").join("duplicate").join("SKILL.md");
        for file in [&flat, &nested] {
            std::fs::create_dir_all(file.parent().expect("skill dir")).expect("skill dir");
            std::fs::write(file, "SELECTED").expect("skill file");
        }
        let loaded: Vec<maho_core::skills::Skill> = [&flat, &nested]
            .into_iter()
            .map(|file| maho_core::skills::Skill {
                name: "duplicate".into(),
                file_path: file.to_string_lossy().into_owned(),
                ..Default::default()
            })
            .collect();
        let prompt = format!(
            "The following skills provide specialized instructions for specific tasks.\n<skill_roots>\n  <r0>{}</r0>\n</skill_roots>\n<available_skills>\n<location>r0/duplicate/SKILL.md</location>\n<location>r0/team/duplicate/SKILL.md</location>\n- duplicate [r0/team/duplicate/SKILL.md]: compact form\n- duplicate [r0]: compact alias\n</available_skills>",
            root.display()
        );
        let rendered = skills_with_session(
            Some(&prompt),
            &root,
            std::path::Path::new("/nonexistent/project/skills"),
            Some("session-a"),
        )
        .expect("skills");
        assert!(!rendered.contains(&root.display().to_string()));
        let mut advertised: Vec<String> = regex::Regex::new(r"<location>([^<]+)</location>")
            .expect("location regex")
            .captures_iter(&rendered)
            .map(|location| expand_advertised(&rendered, &location[1]))
            .collect();
        let compact: Vec<String> = regex::Regex::new(r"(?m)^- duplicate \[([^\]]+)\]")
            .expect("compact regex")
            .captures_iter(&rendered)
            .map(|location| location[1].to_owned())
            .collect();
        assert_eq!(compact.len(), 2);
        advertised.push(expand_advertised(&rendered, &compact[0]));
        // A bare `rN` means `rN/<name>/SKILL.md`.
        advertised.push(expand_advertised(
            &rendered,
            &format!("{}/duplicate/SKILL.md", compact[1]),
        ));
        let resolved: Vec<String> = advertised
            .iter()
            .map(|location| {
                assert!(location.starts_with(maho_core::skill_read_paths::SKILL_LOCATION_SCHEME));
                maho_core::skill_read_paths::prepare_skill_read_arguments(
                    serde_json::json!({ "path": location }),
                    "session-a",
                    &loaded,
                )
                .expect("advertised location resolves")["path"]
                    .as_str()
                    .expect("path")
                    .to_owned()
            })
            .collect();
        let flat_path = flat.to_string_lossy().into_owned();
        let nested_path = nested.to_string_lossy().into_owned();
        assert_eq!(
            resolved,
            vec![
                flat_path.clone(),
                nested_path.clone(),
                nested_path,
                flat_path
            ]
        );
        // The flat skill keeps its compact root-relative form; only the nested one needed its own opaque path.
        assert!(rendered.contains("<location>r0/duplicate/SKILL.md</location>"));
        assert!(!rendered.contains("r0/team/"));
        // Without a session nothing is opaque, so root-relative locations stay as written.
        let plain = skills_with_session(
            Some(&prompt),
            &root,
            std::path::Path::new("/nonexistent/project/skills"),
            None,
        )
        .expect("skills");
        assert!(plain.contains("<location>r0/team/duplicate/SKILL.md</location>"));
        assert!(plain.contains("- duplicate [r0/team/duplicate/SKILL.md]"));
    }
}
