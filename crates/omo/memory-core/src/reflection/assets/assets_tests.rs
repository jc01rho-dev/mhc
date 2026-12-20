use pretty_assertions::assert_eq;

use super::{
    DREAM_PERSONA_MARKDOWN, REFLECTION_PERSONA_MARKDOWN, load_dream_persona,
    load_reflection_persona,
};

#[test]
fn given_dream_persona_asset_when_loaded_then_it_equals_verbatim_markdown() {
    let persona = load_dream_persona();
    assert_eq!(persona.markdown, DREAM_PERSONA_MARKDOWN);
    assert!(!persona.sections.is_empty());

    let headings: Vec<&str> = persona
        .sections
        .iter()
        .map(|s| s.heading.as_str())
        .collect();
    assert!(headings.contains(&"Tools and Paths"));
    assert!(headings.contains(&"Phase 1: Investigate"));
    assert!(headings.contains(&"Phase 2: Consolidate"));
    assert!(headings.contains(&"Phase 3: Skill Audit"));
    assert!(headings.contains(&"Phase 4: People"));
    assert!(headings.contains(&"Phase 5: Review"));
    assert!(headings.contains(&"Phase 6: Commit"));
}

#[test]
fn given_reflection_persona_asset_when_loaded_then_it_equals_verbatim_markdown() {
    let persona = load_reflection_persona();
    assert_eq!(persona.markdown, REFLECTION_PERSONA_MARKDOWN);
    assert!(!persona.sections.is_empty());

    let headings: Vec<&str> = persona
        .sections
        .iter()
        .map(|s| s.heading.as_str())
        .collect();
    assert!(headings.contains(&"Tools and Paths"));
    assert!(headings.contains(&"Phase 1: Investigate"));
    assert!(headings.contains(&"Phase 2: Extract"));
    assert!(headings.contains(&"Phase 3: Update"));
    assert!(headings.contains(&"Phase 4: Review"));
    assert!(headings.contains(&"Phase 5: Commit"));
}

/// Agent-ID is the parent's to add when it commits the child's edits (#16172); the child writes
/// Generated-By only.
#[test]
fn given_reflection_persona_asset_when_trailer_keys_are_parsed_then_only_the_child_written_runtime_key_is_present()
{
    let persona = load_reflection_persona();
    let trailer_keys: Vec<&str> = persona
        .markdown
        .split('\n')
        .map(|line| line.split(':').next().unwrap_or_default())
        .filter(|key| *key == "Generated-By" || *key == "Agent-ID")
        .collect();
    assert_eq!(trailer_keys, ["Generated-By"]);
}

/// The personas frame the transcript as data and describe the file-tools-only harness commit
/// protocol (omo #16172): no shell, no git, edits committed by the harness.
#[test]
fn given_both_personas_when_their_tools_sections_are_read_then_no_shell_is_taught() {
    for persona in [load_reflection_persona(), load_dream_persona()] {
        let tools = persona
            .sections
            .iter()
            .find(|section| section.heading == "Tools and Paths")
            .expect("a Tools and Paths section");
        assert!(
            tools.body.contains("no shell"),
            "{}",
            persona.markdown
        );
        assert!(tools.body.contains("read"), "{}", persona.markdown);
        assert!(!tools.body.contains("git add"), "{}", persona.markdown);
        assert!(
            persona.markdown.contains("never work to continue"),
            "{}",
            persona.markdown
        );
    }
}

/// Every `expires` value the reflection persona teaches must be one the compiler reads as an
/// expiry; an example it ignores would leave time-boxed files projected forever.
#[test]
fn given_reflection_persona_expires_examples_when_parsed_then_the_compiler_reads_each_as_an_expiry()
{
    let persona = load_reflection_persona();
    let examples: Vec<&str> = persona
        .markdown
        .split('`')
        .skip(1)
        .step_by(2)
        .filter(|span| span.len() >= 10 && span.as_bytes()[4] == b'-' && span.starts_with("20"))
        .collect();
    assert!(
        !examples.is_empty(),
        "the reflection persona teaches no expires example"
    );
    for example in examples {
        let file = format!("---\ndescription: x\nexpires: {example}\n---\n\nbody\n");
        let parsed = crate::memfs::parse_memory_file(&file).expect("frontmatter");
        assert!(
            crate::memfs::memory_expires_at_ms(&parsed.frontmatter).is_some(),
            "{example}"
        );
    }
}
