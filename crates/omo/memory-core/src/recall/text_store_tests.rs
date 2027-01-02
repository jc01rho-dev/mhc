use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use super::{RECALL_TEXT_STORE_NAME, RecallTextStore, SEGMENT_GRACE};
use crate::git::{GitCommitAuthor, GitMemoryRepo, GitSeedFile, InitializeGitRepoOptions};
use crate::locks::{
    AcquireLockOptions, CreateLockRecordOptions, acquire_lock, create_lock_record, release_lock,
};
use crate::recall::NoteText;
use crate::recall::bm25::RecallQueryExpansions;
use crate::recall::bm25_persist::{RecallTermPersistence, with_recall_term_saves_excluded};
use crate::recall::note_load::NoteTexts;
use crate::recall::project_corpus::qualify_project_documents;
use crate::recall::provider::{
    RecallCorpusCache, RecallCorpusCacheOptions, RecallDocument, load_recall_corpus,
};
use crate::recall::select::{RecallCandidate, SelectRecallOptions, select_recall_candidates};
use crate::recall::strategy::RecallStrategy;
use crate::recall::text_segment::{SegmentInput, SegmentWriter};

// The words cover what byte offsets and UTF-16 offsets disagree on: two-, three- and four-byte
// characters, and a letter whose lowercase form has another length.
const FILLER: &str =
    "steady harbour lantern — İstanbul 배포 기록 🚢 東京 plain words follow here\n";
/// Below the size of the seven large notes, so the memory moves to disk.
const MAX_HEAP_UNITS: usize = 16_384;

fn note_content(note: usize) -> String {
    let lead = if note.is_multiple_of(3) {
        "ordinary ascii opening "
    } else {
        "— 도입부 🚢 İ "
    };
    let order = if note.is_multiple_of(2) {
        "deploy window"
    } else {
        "window deploy"
    };
    let topic = if note.is_multiple_of(5) {
        "deploy"
    } else {
        "harbours"
    };
    let rest = FILLER.repeat(if note < 7 { 80 } else { 1 });
    format!(
        "---\ndescription: note {note} about {topic}\n---\n{lead}needle{note} rollback \"blue green\" 데이터베이스를 {order}\n{rest}"
    )
}

fn note_path(note: usize) -> String {
    format!("reference/n{note:02}.md")
}

fn memory(files: Vec<(String, String)>) -> (tempfile::TempDir, GitMemoryRepo) {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = GitMemoryRepo::open(dir.path(), "recall-agent").expect("repo");
    repo.init(Some(InitializeGitRepoOptions {
        seed_files: files
            .into_iter()
            .map(|(relative_path, content)| GitSeedFile {
                relative_path,
                content,
            })
            .collect(),
        ..Default::default()
    }))
    .expect("init");
    (dir, repo)
}

/// 24 notes (7 of them large), one invalid file and two notes of identical content.
fn large_memory() -> (tempfile::TempDir, GitMemoryRepo) {
    let mut files: Vec<(String, String)> = (0..24)
        .map(|note| (note_path(note), note_content(note)))
        .collect();
    files.push((
        "reference/broken.md".to_string(),
        "no frontmatter\n".to_string(),
    ));
    for path in ["reference/twin-a.md", "reference/twin-b.md"] {
        files.push((
            path.to_string(),
            "---\ndescription: twins\n---\nmirrored paragraph twice\n".to_string(),
        ));
    }
    memory(files)
}

fn commit(dir: &Path, repo: &GitMemoryRepo, paths: &[String], content: &str) {
    for path in paths {
        std::fs::write(dir.join(path), content).expect("write note");
    }
    let author = GitCommitAuthor {
        agent_id: "recall-agent".to_string(),
        author_name: "Recall Agent".to_string(),
        author_email: None,
    };
    repo.commit_write(paths, "edit", &author).expect("commit");
}

type Errors = Arc<Mutex<Vec<String>>>;

fn cache_waiting(fill_wait_ms: u64) -> (RecallCorpusCache, Errors) {
    let errors: Errors = Arc::default();
    let sink = Arc::clone(&errors);
    let cache = RecallCorpusCache::new(RecallCorpusCacheOptions {
        term_store: Some(Arc::new(|dir, on_error| {
            Ok(RecallTermPersistence::new(dir, on_error))
        })),
        on_term_store_error: Some(Arc::new(move |error: &std::io::Error| {
            sink.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(error.to_string());
        })),
        max_heap_text_units: Some(MAX_HEAP_UNITS),
        text_fill_wait_ms: Some(fill_wait_ms),
        ..Default::default()
    });
    (cache, errors)
}

fn cache() -> RecallCorpusCache {
    cache_waiting(5_000).0
}

fn texts_dir(dir: &Path) -> PathBuf {
    dir.join(".git").join(RECALL_TEXT_STORE_NAME)
}

fn segments(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(texts_dir(dir)) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .map(|entry| entry.expect("entry").path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "seg"))
        .collect();
    paths.sort();
    paths
}

fn all_on_disk(documents: &[RecallDocument]) -> bool {
    documents.iter().all(|document| document.body.is_on_disk())
}

fn any_on_disk(documents: &[RecallDocument]) -> bool {
    documents.iter().any(|document| document.body.is_on_disk())
}

fn set_age(path: &Path, age: Duration) {
    filetime::set_file_mtime(
        path,
        filetime::FileTime::from_system_time(SystemTime::now() - age),
    )
    .expect("set mtime");
}

fn rank_all(documents: &[RecallDocument]) -> Vec<Vec<RecallCandidate>> {
    let queries: [&[&str]; 9] = [
        &["needle3"],
        &["deploy rollback"],
        &["\"blue green\"", "needle11"],
        &["데이터베이스"],
        &["東京 배포"],
        &["İstanbul"],
        &["🚢"],
        &["absent-word"],
        &["\"mirrored paragraph\""],
    ];
    let strategies = [
        None,
        Some(RecallStrategy::Bm25),
        Some(RecallStrategy::Hybrid),
        Some(RecallStrategy::Substring),
    ];
    let mut results = Vec::new();
    for strategy in strategies {
        for words in queries {
            let words: Vec<String> = words.iter().map(|word| (*word).to_string()).collect();
            results.push(select_recall_candidates(
                documents,
                &words,
                &SelectRecallOptions {
                    max_items: 30,
                    surfaced: BTreeSet::from([note_path(9)]),
                    exclude_paths: None,
                    strategy,
                    expansions: Some(RecallQueryExpansions {
                        synonyms: Some(vec!["lantern".to_string()]),
                        note_line: Some("window for the database".to_string()),
                        ..Default::default()
                    }),
                },
            ));
        }
    }
    results
}

#[test]
fn a_large_memory_keeps_no_note_text_in_the_process_and_ranks_like_the_heap() {
    let (dir, repo) = large_memory();
    let in_heap = load_recall_corpus(&repo).expect("heap corpus").documents;
    let mut cache = cache();

    let corpus = cache.load(&repo).expect("load");

    assert_eq!(corpus.documents.len(), 26);
    assert!(all_on_disk(&corpus.documents));
    assert_eq!(corpus.documents, in_heap);
    assert_eq!(rank_all(&corpus.documents), rank_all(&in_heap));
    let qualified = qualify_project_documents("p", &corpus.documents);
    assert!(all_on_disk(&qualified));
    assert_eq!(qualified[3].body.read(), in_heap[3].body.read());
    assert_eq!(segments(dir.path()).len(), 1);
    cache.settled();
}

#[test]
fn twin_notes_of_one_blob_both_match_a_stored_search() {
    let (_dir, repo) = large_memory();
    let corpus = cache().load(&repo).expect("load");

    let found = select_recall_candidates(
        &corpus.documents,
        &["\"mirrored paragraph\"".to_string()],
        &SelectRecallOptions {
            max_items: 5,
            surfaced: BTreeSet::new(),
            exclude_paths: None,
            strategy: Some(RecallStrategy::Substring),
            expansions: None,
        },
    );

    let paths: Vec<&str> = found.iter().map(|found| found.path.as_str()).collect();
    assert_eq!(paths, ["reference/twin-a.md", "reference/twin-b.md"]);
}

#[test]
fn stored_bodies_compare_by_their_text_not_by_their_blob() {
    let body = FILLER.repeat(300);
    let (_dir, repo) = memory(
        ["one", "two"]
            .into_iter()
            .map(|name| {
                (
                    format!("reference/{name}.md"),
                    format!("---\ndescription: {name}\n---\n{body}"),
                )
            })
            .collect(),
    );

    let documents = cache().load(&repo).expect("load").documents.clone();

    assert!(all_on_disk(&documents));
    assert_ne!(documents[0].description, documents[1].description);
    assert_eq!(documents[0].body, documents[1].body);
    assert_eq!(documents[0].body, NoteText::from(body.as_str()));
}

#[test]
fn a_small_memory_of_many_notes_stays_in_the_heap_and_writes_nothing() {
    let (dir, repo) = memory(
        (0..300)
            .map(|note| {
                (
                    format!("reference/m{note}.md"),
                    format!("---\ndescription: m{note}\n---\nshort\n"),
                )
            })
            .collect(),
    );

    let corpus = cache().load(&repo).expect("load");

    assert_eq!(corpus.documents.len(), 300);
    assert!(!any_on_disk(&corpus.documents));
    assert!(!texts_dir(dir.path()).exists());
}

#[test]
fn a_segment_another_cache_wrote_is_read_and_not_rewritten() {
    let (dir, repo) = large_memory();
    cache().load(&repo).expect("first load");
    let written = segments(dir.path());

    let corpus = cache().load(&repo).expect("second load");

    assert!(all_on_disk(&corpus.documents));
    assert_eq!(written.len(), 1);
    assert_eq!(segments(dir.path()), written);
}

#[test]
fn a_memory_that_passes_the_limit_in_one_batch_waits_for_the_writing_session() {
    let (dir, repo) = large_memory();
    std::fs::create_dir_all(texts_dir(dir.path())).expect("texts dir");
    let lock = texts_dir(dir.path()).join("write.lock");
    let holder =
        create_lock_record("test-holder", CreateLockRecordOptions::default()).expect("record");
    acquire_lock(&lock, &holder, &AcquireLockOptions::new()).expect("hold");
    let (mut cache, _) = cache_waiting(500);
    let started = Instant::now();

    let corpus = cache.load(&repo).expect("load");

    // The lock deadline is kept in whole milliseconds, so the bound leaves room for truncation.
    assert!(started.elapsed() >= Duration::from_millis(450));
    assert_eq!(corpus.documents.len(), 26);
    assert!(!any_on_disk(&corpus.documents));

    release_lock(&lock, &holder).expect("release");
    commit(
        dir.path(),
        &repo,
        &[note_path(20)],
        "---\ndescription: changed\n---\nchanged body\n",
    );
    let later = cache.load(&repo).expect("later load");
    assert!(all_on_disk(&later.documents));
}

/// Another session can find a segment damaged between the read of the missing blobs and the assembly.
#[test]
fn a_note_the_store_lost_after_the_missing_blobs_were_read_comes_from_git() {
    let (_dir, repo) = large_memory();
    let entries: Vec<_> = repo
        .ls_tree_blobs(None)
        .expect("tree")
        .into_iter()
        .filter(|entry| entry.path.starts_with("reference/"))
        .collect();
    let texts = NoteTexts::open(&repo, Arc::new(|_| {}), MAX_HEAP_UNITS, 0).expect("store");
    let loaded = texts
        .assemble(&repo, &entries, &Default::default(), &Default::default())
        .expect("every note is still in git");
    assert_eq!(loaded.len(), entries.len());
    let (_, document) = &loaded[&note_path(3)];
    let document = document.as_ref().expect("a valid note");
    assert!(document.body.read().contains("needle3 rollback"));

    let mut gone = entries[0].clone();
    gone.oid = "0".repeat(40);
    assert!(
        texts
            .assemble(&repo, &[gone], &Default::default(), &Default::default())
            .is_err(),
        "a blob git does not have stays an error"
    );
}

#[test]
fn a_segment_removed_truncated_or_overwritten_under_a_corpus_answers_from_git() {
    let damages: [fn(&Path); 3] = [
        |path| std::fs::remove_file(path).expect("remove"),
        |path| {
            std::fs::OpenOptions::new()
                .write(true)
                .open(path)
                .and_then(|file| file.set_len(9_000))
                .expect("truncate");
        },
        |path| std::fs::write(path, vec![0u8; 100_000]).expect("overwrite"),
    ];
    for damage in damages {
        let (dir, repo) = large_memory();
        let in_heap = load_recall_corpus(&repo).expect("heap corpus").documents;
        let expected = rank_all(&in_heap);
        let (mut cache, errors) = cache_waiting(5_000);
        let corpus = cache.load(&repo).expect("load");
        damage(&segments(dir.path())[0]);

        for (document, heap) in corpus.documents.iter().zip(&in_heap) {
            assert_eq!(document.body.read(), heap.body.read(), "{}", document.path);
        }
        assert_eq!(rank_all(&corpus.documents), expected);
        assert!(!errors.lock().expect("errors").is_empty());

        let reloaded = cache.load(&repo).expect("reload");
        assert!(all_on_disk(&reloaded.documents));
        assert_eq!(rank_all(&reloaded.documents), expected);
    }
}

#[test]
fn a_normalized_text_altered_at_the_same_length_is_noticed() {
    let (dir, repo) = large_memory();
    let expected = rank_all(&load_recall_corpus(&repo).expect("heap corpus").documents);
    let (mut cache, errors) = cache_waiting(5_000);
    cache.load(&repo).expect("load");
    // The first chunk starts with the normalized texts; the index stays valid.
    let path = segments(dir.path())[0].clone();
    let mut bytes = std::fs::read(&path).expect("segment");
    bytes[200..3_200].fill(b' ');
    std::fs::write(&path, bytes).expect("alter");

    let corpus = cache.load(&repo).expect("same corpus");

    assert_eq!(rank_all(&corpus.documents), expected);
    assert!(!errors.lock().expect("errors").is_empty());
    let reloaded = cache.load(&repo).expect("reload");
    assert!(all_on_disk(&reloaded.documents));
    assert_eq!(rank_all(&reloaded.documents), expected);
}

const NOTE: &str = "2222";

fn live() -> HashSet<String> {
    HashSet::from([NOTE.to_string()])
}

/// A store over an empty repository directory.
fn empty_store() -> (tempfile::TempDir, RecallTextStore) {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir(dir.path().join(".git")).expect("git dir");
    let store = open_store(dir.path());
    (dir, store)
}

fn open_store(dir: &Path) -> RecallTextStore {
    RecallTextStore::open(dir, Arc::new(|_: &std::io::Error| {})).expect("store")
}

fn write_note(store: &mut RecallTextStore) {
    let wrote = store
        .write(&live(), 0, |_, sink| {
            sink.add(SegmentInput::new(NOTE.to_string(), Some(("d", "body"))))
        })
        .expect("write");
    assert!(wrote);
}

/// Alters the note's text in its only segment and lets the store find that out.
fn damage_the_note(dir: &Path, store: &RecallTextStore) {
    let path = segments(dir)[0].clone();
    let mut bytes = std::fs::read(&path).expect("segment");
    bytes[8] = b'x';
    std::fs::write(&path, bytes).expect("alter");
    let (segment, entry) = store.find(NOTE).expect("note");
    assert!(segment.input(&entry).is_err());
}

#[test]
fn a_refused_file_is_forgotten_when_the_store_removes_it() {
    let (dir, mut store) = empty_store();
    write_note(&mut store);
    damage_the_note(dir.path(), &store);

    store
        .write(&live(), 0, |_, _| Ok(()))
        .expect("sweeping write");

    assert!(segments(dir.path()).is_empty());
    assert!(store.rejected.is_empty());
    write_note(&mut store);
    assert!(store.find(NOTE).is_some());
}

#[test]
fn a_refused_file_is_forgotten_when_another_process_removes_it() {
    let (dir, mut store) = empty_store();
    write_note(&mut store);
    damage_the_note(dir.path(), &store);
    store.refresh();
    assert_eq!(store.rejected.len(), 1);

    std::fs::remove_file(&segments(dir.path())[0]).expect("remove");
    store.refresh();

    assert!(store.rejected.is_empty());
}

#[test]
fn a_note_two_files_hold_is_read_from_the_newer_one() {
    let (dir, mut store) = empty_store();
    write_note(&mut store);
    let both = HashSet::from([NOTE.to_string(), "3333".to_string()]);
    let wrote = store
        .write(&both, 0, |_, sink| {
            for oid in &both {
                sink.add(SegmentInput::new(oid.clone(), Some(("d", "body"))))?;
            }
            Ok(())
        })
        .expect("second write");
    assert!(wrote);
    // The file that sorts first by name is made the older one.
    let written = segments(dir.path());
    assert_eq!(written.len(), 2);
    set_age(&written[0], Duration::from_secs(2 * 60 * 60));
    let mut reader = open_store(dir.path());
    reader.refresh();

    let (segment, _) = reader.find(NOTE).expect("note");

    let newer = std::fs::metadata(&written[1])
        .and_then(|metadata| metadata.modified())
        .expect("mtime");
    assert_eq!(segment.modified(), Some(newer));
}

#[test]
fn a_reload_moves_its_notes_to_the_newer_file_that_holds_them() {
    let (dir, repo) = large_memory();
    let (mut cache, errors) = cache_waiting(5_000);
    cache.load(&repo).expect("load");
    let older = segments(dir.path())[0].clone();
    let newer = texts_dir(dir.path()).join("newer.seg");
    std::fs::copy(&older, &newer).expect("copy");
    let written = std::fs::metadata(&older)
        .and_then(|metadata| metadata.modified())
        .expect("mtime");
    filetime::set_file_mtime(
        &newer,
        filetime::FileTime::from_system_time(written + Duration::from_secs(60)),
    )
    .expect("set mtime");
    commit(
        dir.path(),
        &repo,
        &[note_path(20)],
        "---\ndescription: changed\n---\nchanged body\n",
    );
    let corpus = cache.load(&repo).expect("next revision");

    std::fs::remove_file(&older).expect("remove");
    for document in &corpus.documents {
        assert!(!document.body.read().is_empty(), "{}", document.path);
    }

    assert_eq!(*errors.lock().expect("errors"), Vec::<String>::new());
}

#[test]
fn a_damaged_text_left_to_carry_over_does_not_discard_the_new_notes() {
    let (dir, repo) = large_memory();
    let (mut cache, errors) = cache_waiting(5_000);
    cache.load(&repo).expect("load");
    // A small note stays live while the large ones are rewritten, which leaves the file sparse.
    let path = segments(dir.path())[0].clone();
    let mut bytes = std::fs::read(&path).expect("segment");
    let at = bytes
        .windows(8)
        .position(|window| window == b"needle10")
        .expect("normalized text");
    bytes[at] = b'x';
    std::fs::write(&path, bytes).expect("alter");
    let large: Vec<String> = (0..7).map(note_path).collect();
    commit(
        dir.path(),
        &repo,
        &large,
        &format!("---\ndescription: rewritten\n---\n{}", FILLER.repeat(80)),
    );

    let corpus = cache.load(&repo).expect("next revision");

    for document in &corpus.documents {
        if large.contains(&document.path) {
            assert!(document.body.is_on_disk(), "{}", document.path);
        }
    }
    assert!(!errors.lock().expect("errors").is_empty());
}

#[test]
fn a_write_that_gave_up_on_the_lock_sees_what_was_published_meanwhile() {
    let (dir, mut store) = empty_store();
    let texts = texts_dir(dir.path());
    std::fs::create_dir_all(&texts).expect("texts dir");
    store.refresh();
    let lock = texts.join("write.lock");
    let holder =
        create_lock_record("test-holder", CreateLockRecordOptions::default()).expect("record");
    acquire_lock(&lock, &holder, &AcquireLockOptions::new()).expect("hold");
    // The holder's file, which the waiting store has not listed yet.
    let mut writer = SegmentWriter::create(&texts, &store.fingerprint).expect("writer");
    writer
        .add(SegmentInput::new(NOTE.to_string(), Some(("d", "body"))))
        .expect("note");
    writer.finish().expect("finish");

    let wrote = store.write(&live(), 0, |_, _| Ok(())).expect("write");

    assert!(!wrote);
    assert!(store.find(NOTE).is_some());
    release_lock(&lock, &holder).expect("release");
}

#[test]
fn a_file_that_could_not_be_opened_for_a_moment_is_kept_and_used_again() {
    let (dir, repo) = large_memory();
    let mut cache = cache();
    let corpus = cache.load(&repo).expect("load");
    let written = segments(dir.path());
    let away = texts_dir(dir.path()).join("away");
    std::fs::rename(&written[0], &away).expect("move away");
    assert!(corpus.documents[0].body.read().contains("needle0"));
    std::fs::rename(&away, &written[0]).expect("move back");

    let reloaded = cache.load(&repo).expect("reload");

    assert_eq!(segments(dir.path()), written);
    assert!(all_on_disk(&reloaded.documents));
    assert!(reloaded.documents[0].body.read().contains("needle0"));
}

#[test]
fn an_entry_that_cannot_be_read_is_reported_and_the_notes_still_load() {
    let (dir, repo) = large_memory();
    std::fs::create_dir_all(texts_dir(dir.path()).join("unreadable.seg")).expect("directory");
    let (mut cache, errors) = cache_waiting(5_000);

    let corpus = cache.load(&repo).expect("load");

    assert_eq!(corpus.documents.len(), 26);
    assert!(all_on_disk(&corpus.documents));
    assert!(!errors.lock().expect("errors").is_empty());
}

#[test]
fn files_of_another_store_version_are_removed_only_after_a_week() {
    let (dir, repo) = large_memory();
    let texts = texts_dir(dir.path());
    std::fs::create_dir_all(&texts).expect("texts dir");
    for name in ["old.seg", "recent.seg"] {
        std::fs::write(
            texts.join(name),
            "another version of this store, longer than a header and a footer",
        )
        .expect("foreign segment");
    }
    set_age(
        &texts.join("old.seg"),
        Duration::from_secs(8 * 24 * 60 * 60),
    );

    cache().load(&repo).expect("load");

    assert!(texts.join("recent.seg").exists());
    assert!(!texts.join("old.seg").exists());
}

#[test]
fn a_mostly_dead_segment_hands_its_live_notes_on_and_goes_after_the_grace_period() {
    let (dir, repo) = large_memory();
    let mut cache = cache();
    cache.load(&repo).expect("load");
    let first = segments(dir.path())[0].clone();
    let large: Vec<String> = (0..7).map(note_path).collect();
    let rewrite = |round: usize| {
        let body = FILLER.repeat(80);
        commit(
            dir.path(),
            &repo,
            &large,
            &format!("---\ndescription: round {round}\n---\n{body}"),
        );
    };

    rewrite(1);
    cache.load(&repo).expect("second revision");
    let kept = segments(dir.path());
    assert!(kept.contains(&first));
    for path in &kept {
        let extra = if *path == first { 120 } else { 60 };
        set_age(path, SEGMENT_GRACE + Duration::from_secs(extra));
    }
    rewrite(2);
    let corpus = cache.load(&repo).expect("third revision");

    assert!(!segments(dir.path()).contains(&first));
    assert_eq!(
        rank_all(&corpus.documents),
        rank_all(&load_recall_corpus(&repo).expect("heap corpus").documents)
    );
}

#[test]
fn a_covered_segment_past_its_grace_goes_on_a_load_with_nothing_to_write() {
    let (dir, repo) = large_memory();
    let mut reader = cache();
    reader.load(&repo).expect("load");
    let first = segments(dir.path())[0].clone();
    let large: Vec<String> = (0..7).map(note_path).collect();
    let rewrite = |round: usize| {
        let body = FILLER.repeat(80);
        commit(
            dir.path(),
            &repo,
            &large,
            &format!("---\ndescription: round {round}\n---\n{body}"),
        );
    };
    rewrite(1);
    reader.load(&repo).expect("second revision");
    cache().load(&repo).expect("another session");
    let within_grace = segments(dir.path());
    assert_eq!(within_grace.len(), 2);
    for path in &within_grace {
        let extra = if *path == first { 120 } else { 60 };
        set_age(path, SEGMENT_GRACE + Duration::from_secs(extra));
    }

    let corpus = cache().load(&repo).expect("load removes the covered file");

    let expected = rank_all(&load_recall_corpus(&repo).expect("heap corpus").documents);
    let remaining: Vec<PathBuf> = within_grace
        .iter()
        .filter(|path| **path != first)
        .cloned()
        .collect();
    assert_eq!(segments(dir.path()), remaining);
    assert_eq!(rank_all(&corpus.documents), expected);
    assert_eq!(
        rank_all(&reader.load(&repo).expect("reader").documents),
        expected
    );
}

#[test]
fn a_load_with_nothing_to_write_removes_nothing_while_another_session_holds_the_lock() {
    let (dir, repo) = large_memory();
    let mut reader = cache();
    reader.load(&repo).expect("load");
    let first = segments(dir.path())[0].clone();
    let large: Vec<String> = (0..7).map(note_path).collect();
    let body = FILLER.repeat(80);
    commit(
        dir.path(),
        &repo,
        &large,
        &format!("---\ndescription: round 1\n---\n{body}"),
    );
    reader.load(&repo).expect("second revision");
    for path in &segments(dir.path()) {
        let extra = if *path == first { 120 } else { 60 };
        set_age(path, SEGMENT_GRACE + Duration::from_secs(extra));
    }
    let kept = segments(dir.path());
    let lock = texts_dir(dir.path()).join("write.lock");
    let holder =
        create_lock_record("test-holder", CreateLockRecordOptions::default()).expect("record");
    acquire_lock(&lock, &holder, &AcquireLockOptions::new()).expect("hold");

    let corpus = cache().load(&repo).expect("load");
    let held = segments(dir.path());
    release_lock(&lock, &holder).expect("release");

    assert_eq!(held, kept);
    assert!(all_on_disk(&corpus.documents));
}

#[test]
fn a_repository_a_restore_is_replacing_gets_no_text_file() {
    let (dir, repo) = large_memory();

    with_recall_term_saves_excluded(dir.path(), || {
        let corpus = cache().load(&repo).expect("load");
        assert_eq!(corpus.documents.len(), 26);
    });

    assert!(segments(dir.path()).is_empty());
}
