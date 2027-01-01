use super::super::{ItemError, crdt, create_item_doc};
use super::update_body_text;
use loro::UpdateOptions;

#[test]
fn edit_bound_keeps_line_updates_through_two_thousand_changes() -> Result<(), ItemError> {
    use super::super::capture_tests::sync;

    let old = (0..999)
        .map(|index| format!("old {index}\n"))
        .collect::<Vec<_>>()
        .concat();
    let new = (0..999)
        .map(|index| format!("new {index}\n"))
        .collect::<Vec<_>>()
        .concat();
    let base = format!("the meeting moved to Monday\n{old}");
    let other = format!("the meeting moved to Thursday\n{old}");
    for (extra_line, within_limit) in [(false, true), (true, false)] {
        let target = format!(
            "the meeting moved to Tuesday\n{new}{}",
            if extra_line { "additional\n" } else { "" }
        );
        let seed = create_item_doc(9)?;
        seed.get_text("body").insert(0, &base).map_err(crdt)?;
        seed.commit();
        let a = seed.fork();
        let b = seed.fork();
        let char_a = seed.fork();
        let char_b = seed.fork();
        for doc in [&a, &char_a] {
            doc.set_peer_id(1).map_err(crdt)?;
        }
        for doc in [&b, &char_b] {
            doc.set_peer_id(2).map_err(crdt)?;
        }

        update_body_text(&a.get_text("body"), &target)?;
        a.commit();
        update_body_text(&b.get_text("body"), &other)?;
        b.commit();
        char_a
            .get_text("body")
            .update(&target, UpdateOptions::default())
            .map_err(crdt)?;
        char_a.commit();
        update_body_text(&char_b.get_text("body"), &other)?;
        char_b.commit();
        sync(&a, &b)?;
        sync(&char_a, &char_b)?;

        let merged = a.get_text("body").to_string();
        let character_merged = char_a.get_text("body").to_string();
        assert_eq!(b.get_text("body").to_string(), merged);
        if within_limit {
            let lines: Vec<_> = merged.lines().collect();
            assert!(lines.contains(&"the meeting moved to Tuesday"));
            assert!(lines.contains(&"the meeting moved to Thursday"));
            assert_ne!(merged, character_merged);
        } else {
            assert_eq!(merged, character_merged);
        }
    }
    Ok(())
}

#[test]
fn line_updates_use_unicode_positions_for_each_hunk() -> Result<(), ItemError> {
    for (before, after) in [
        ("머리🙂\ne\u{301}\n끝🌍\n", "머리🙂\n새로운😺\n끝🌍\n"),
        ("🙂\n한국어\n본문\n끝\n", "🙂\n새😺\n본문\n끝난다🌟\n"),
        ("", "한글😀\n"),
        ("😀\n끝\n", ""),
    ] {
        let doc = create_item_doc(1)?;
        let body = doc.get_text("body");
        if !before.is_empty() {
            body.insert(0, before).map_err(crdt)?;
        }
        doc.commit();
        update_body_text(&body, after)?;
        assert_eq!(body.to_string(), after);
    }
    Ok(())
}

#[test]
fn oversized_rewrite_and_concurrent_title_edit_converge() -> Result<(), ItemError> {
    use super::super::capture_tests::sync;

    let old = (0..1_200)
        .map(|index| format!("old {index}\n"))
        .collect::<Vec<_>>()
        .concat();
    let new = (0..1_200)
        .map(|index| format!("new {index}\n"))
        .collect::<Vec<_>>()
        .concat();
    let base = format!("title\n{old}");
    let rewritten = format!("title\n{new}");
    let edited_title = format!("title edited on B\n{old}");
    let a = create_item_doc(1)?;
    let b = create_item_doc(2)?;
    a.get_text("body").insert(0, &base).map_err(crdt)?;
    a.commit();
    sync(&a, &b)?;

    update_body_text(&a.get_text("body"), &rewritten)?;
    a.commit();
    update_body_text(&b.get_text("body"), &edited_title)?;
    b.commit();
    sync(&a, &b)?;

    let merged = a.get_text("body").to_string();
    assert_eq!(b.get_text("body").to_string(), merged);
    assert!(merged.contains("title edited on B\n"));
    assert_eq!(merged.replace("title edited on B\n", ""), new);
    Ok(())
}

#[test]
fn unterminated_bodies_keep_character_update_behavior() -> Result<(), ItemError> {
    for (before, after) in [
        ("last", "last\n"),
        ("앞🙂\nlast", "앞🙂\nlast!"),
        ("line\n", "line"),
    ] {
        let doc = create_item_doc(1)?;
        let body = doc.get_text("body");
        body.insert(0, before).map_err(crdt)?;
        doc.commit();
        update_body_text(&body, after)?;
        assert_eq!(body.to_string(), after);
    }
    Ok(())
}

#[test]
fn pure_insert_and_delete_use_the_linear_fast_path_within_the_edit_bound() {
    let empty: Vec<&str> = Vec::new();
    let inserted: Vec<String> = (0..1500).map(|index| format!("line {index}\n")).collect();
    let after: Vec<&str> = inserted.iter().map(String::as_str).collect();
    let hunks = super::line_hunks(&empty, &after).expect("pure insert");
    assert_eq!(hunks.len(), 1);
    assert_eq!((hunks[0].from, hunks[0].to), (0, 0));
    assert_eq!(hunks[0].lines.len(), 1500);
    let removed = super::line_hunks(&after, &empty).expect("pure delete");
    assert_eq!(removed.len(), 1);
    assert_eq!((removed[0].from, removed[0].to), (0, 1500));
    assert!(removed[0].lines.is_empty());
    let too_many: Vec<String> = (0..2001).map(|index| format!("line {index}\n")).collect();
    let too_many_refs: Vec<&str> = too_many.iter().map(String::as_str).collect();
    assert!(super::line_hunks(&empty, &too_many_refs).is_none());
    assert!(super::line_hunks(&too_many_refs, &empty).is_none());
}
