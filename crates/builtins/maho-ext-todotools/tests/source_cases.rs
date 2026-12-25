use maho_ext_todotools::{
    markdown::*,
    todo_call_resolve::{TodoResolved, resolve_todo_call},
    todo_types::*,
};
use serde_json::{Value, json};
fn rejected(raw: Value) {
    let saved = raw.clone();
    let outcome = resolve_todo_call(&raw, &[]);
    let TodoResolved::Refused { reason, recovery } = outcome else {
        panic!("expected refused for {raw}");
    };
    assert!(!reason.is_empty());
    assert!(!recovery.is_empty());
    for call in &recovery {
        let parsed: Value = serde_json::from_str(call).expect("recovery is JSON");
        assert!(matches!(
            resolve_todo_call(&parsed, &[]),
            TodoResolved::Ran { .. }
        ));
    }
    assert_eq!(raw, saved);
}
#[test]
fn blank_start_task() {
    rejected(json!({"op":"start","task":" \t "}));
}
#[test]
fn blank_start_phase() {
    rejected(json!({"op":"start","phase":" \t "}));
}
#[test]
fn blank_done_task() {
    rejected(json!({"op":"done","task":" \t "}));
}
#[test]
fn blank_done_phase() {
    rejected(json!({"op":"done","phase":" \t "}));
}
#[test]
fn blank_drop_task() {
    rejected(json!({"op":"drop","task":" \t "}));
}
#[test]
fn blank_drop_phase() {
    rejected(json!({"op":"drop","phase":" \t "}));
}
#[test]
fn blank_rm_task() {
    rejected(json!({"op":"rm","task":" \t "}));
}
#[test]
fn blank_rm_phase() {
    rejected(json!({"op":"rm","phase":" \t "}));
}
#[test]
fn incoherent_start_phase() {
    rejected(json!({"op":"start","phase":"Tasks"}));
}
#[test]
fn incoherent_start_list() {
    rejected(json!({"op":"start","list":[{"phase":"A","items":["x"]}]}));
}
#[test]
fn incoherent_drop_items() {
    rejected(json!({"op":"drop","items":["x"]}));
}
#[test]
fn incoherent_rm_list() {
    rejected(json!({"op":"rm","list":[{"phase":"A","items":["x"]}]}));
}
#[test]
fn both_blank_start() {
    rejected(json!({"op":"start","task":"","phase":""}));
}
#[test]
fn both_blank_done() {
    rejected(json!({"op":"done","task":"","phase":""}));
}
#[test]
fn both_blank_drop() {
    rejected(json!({"op":"drop","task":"","phase":""}));
}
#[test]
fn init_task_runs_only_with_no_open_task() {
    let closed = vec![TodoPhase {
        name: "P1".into(),
        tasks: vec![TodoItem {
            content: "Previous".into(),
            status: TodoStatus::Completed,
        }],
    }];
    let TodoResolved::Ran {
        op, phases, notes, ..
    } = resolve_todo_call(&json!({"op":"init","task":"x"}), &closed)
    else {
        panic!("task-only init should run when nothing is open");
    };
    assert_eq!(op, TodoOperation::Init);
    assert_eq!(phases[0].tasks[0].content, "x");
    assert_eq!(phases[0].tasks[0].status, TodoStatus::InProgress);
    assert!(notes.join("\n").contains("READ AS LIST"));
    let open = vec![TodoPhase {
        name: "P1".into(),
        tasks: vec![TodoItem {
            content: "Open".into(),
            status: TodoStatus::Pending,
        }],
    }];
    assert!(matches!(
        resolve_todo_call(&json!({"op":"init","task":"x"}), &open),
        TodoResolved::Refused { .. }
    ));
}
#[test]
fn append_accepts_a_phased_list() {
    let TodoResolved::Ran { op, phases, .. } = resolve_todo_call(
        &json!({"op":"append","list":[{"phase":"A","items":["x"]}]}),
        &[],
    ) else {
        panic!("append should accept a phased list");
    };
    assert_eq!(op, TodoOperation::Append);
    assert_eq!(phases[0].name, "A");
    assert_eq!(phases[0].tasks[0].content, "x");
}
#[test]
fn append_accepts_task_text() {
    let TodoResolved::Ran { phases, .. } =
        resolve_todo_call(&json!({"op":"append","task":"x","items":["y"]}), &[])
    else {
        panic!("append should accept task/items");
    };
    assert_eq!(phases[0].tasks.len(), 1);
    assert_eq!(phases[0].tasks[0].content, "y");
}

#[test]
fn source_two_phase_markdown_roundtrip() {
    let phases = vec![
        TodoPhase {
            name: "Foundation".into(),
            tasks: vec![
                TodoItem {
                    content: "Done work".into(),
                    status: TodoStatus::Completed,
                },
                TodoItem {
                    content: "Active work".into(),
                    status: TodoStatus::InProgress,
                },
                TodoItem {
                    content: "Dropped work".into(),
                    status: TodoStatus::Abandoned,
                },
            ],
        },
        TodoPhase {
            name: "Verification".into(),
            tasks: vec![TodoItem {
                content: "Open work".into(),
                status: TodoStatus::Pending,
            }],
        },
    ];
    let markdown = phases_to_markdown(&phases);
    assert_eq!(
        markdown,
        "# Foundation\n- [x] Done work\n- [/] Active work\n- [-] Dropped work\n\n# Verification\n- [ ] Open work\n"
    );
    let parsed = markdown_to_phases(&markdown);
    assert!(parsed.errors.is_empty());
    assert_eq!(parsed.phases, phases);
}
#[test]
fn source_headerless_active_tasks_normalize() {
    let parsed = markdown_to_phases("- [/] First\n- [/] Second\n");
    assert!(parsed.errors.is_empty());
    assert_eq!(
        parsed.phases,
        vec![TodoPhase {
            name: "Tasks".into(),
            tasks: vec![
                TodoItem {
                    content: "First".into(),
                    status: TodoStatus::InProgress
                },
                TodoItem {
                    content: "Second".into(),
                    status: TodoStatus::Pending
                }
            ]
        }]
    );
}
#[test]
fn source_default_markdown_path() {
    let work = if cfg!(windows) {
        std::path::Path::new("C:\\work")
    } else {
        std::path::Path::new("/work")
    };
    assert_eq!(resolve_todo_markdown_path("", work), work.join("TODO.md"));
}
#[test]
fn source_relative_markdown_path() {
    let work = if cfg!(windows) {
        std::path::Path::new("C:\\work")
    } else {
        std::path::Path::new("/work")
    };
    assert_eq!(
        resolve_todo_markdown_path("notes/plan.md", work),
        work.join("notes/plan.md")
    );
}
#[test]
fn source_quoted_absolute_markdown_path() {
    let work = if cfg!(windows) {
        std::path::Path::new("C:\\work")
    } else {
        std::path::Path::new("/work")
    };
    let abs = if cfg!(windows) {
        "C:\\abs\\plan.md"
    } else {
        "/abs/plan.md"
    };
    assert_eq!(
        resolve_todo_markdown_path(&format!("\"{abs}\""), work),
        std::path::PathBuf::from(abs)
    );
}
