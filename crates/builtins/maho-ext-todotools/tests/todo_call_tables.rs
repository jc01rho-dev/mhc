//! senpi's todo call resolver tables, near-match table and init serializer shapes, ported as a
//! regression suite over `resolve_todo_call`, `match_task`, `match_phase` and `similarity`.
use maho_ext_todotools::{
    todo_call_resolve::{TodoResolved, resolve_todo_call},
    todo_near_match::{MatchOptions, PhaseMatch, TaskMatch, match_phase, match_task, similarity},
    todo_types::{TodoItem, TodoOperation, TodoPhase, TodoStatus},
};
use serde_json::{Value, json};
use std::collections::HashSet;

const PENDING: TodoStatus = TodoStatus::Pending;
const IN_PROGRESS: TodoStatus = TodoStatus::InProgress;
const COMPLETED: TodoStatus = TodoStatus::Completed;
const ABANDONED: TodoStatus = TodoStatus::Abandoned;

fn ph(name: &str, tasks: &[(&str, TodoStatus)]) -> TodoPhase {
    TodoPhase {
        name: name.into(),
        tasks: tasks
            .iter()
            .map(|(content, status)| TodoItem {
                content: (*content).into(),
                status: *status,
            })
            .collect(),
    }
}

fn open_list() -> Vec<TodoPhase> {
    vec![
        ph(
            "P1",
            &[("Deploy API", IN_PROGRESS), ("Write docs", PENDING)],
        ),
        ph("P2", &[("Ship release", PENDING)]),
    ]
}
fn mixed_list() -> Vec<TodoPhase> {
    vec![
        ph(
            "P1",
            &[("Deploy API", COMPLETED), ("Write docs", IN_PROGRESS)],
        ),
        ph("P2", &[("Ship release", PENDING)]),
    ]
}
fn closed_list() -> Vec<TodoPhase> {
    vec![
        ph(
            "P1",
            &[("Deploy API", COMPLETED), ("Write docs", ABANDONED)],
        ),
        ph("P2", &[("Ship release", COMPLETED)]),
    ]
}
fn near_list() -> Vec<TodoPhase> {
    vec![
        ph(
            "P1",
            &[("Ship config migration to service 24", IN_PROGRESS)],
        ),
        ph("P2", &[("Write release notes", PENDING)]),
    ]
}
fn closed_near_list() -> Vec<TodoPhase> {
    vec![
        ph("P1", &[("Ship config migration to service 24", COMPLETED)]),
        ph("P2", &[("Write release notes", PENDING)]),
    ]
}
fn negation_list() -> Vec<TodoPhase> {
    vec![
        ph("P1", &[("Do not deploy API to production", IN_PROGRESS)]),
        ph("P2", &[("Write release notes", PENDING)]),
    ]
}
fn ambiguous_near_list() -> Vec<TodoPhase> {
    vec![
        ph("P1", &[("Prepare release notes for build 7", IN_PROGRESS)]),
        ph("P2", &[("Prepare release notes for build 8", PENDING)]),
    ]
}
fn empty_list() -> Vec<TodoPhase> {
    vec![]
}

fn after_done_a() -> Vec<TodoPhase> {
    vec![
        ph(
            "P1",
            &[("Deploy API", COMPLETED), ("Write docs", IN_PROGRESS)],
        ),
        ph("P2", &[("Ship release", PENDING)]),
    ]
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Expect {
    Ran,
    Refused,
}

struct Row {
    name: &'static str,
    list: Vec<TodoPhase>,
    args: Value,
    expect: Expect,
    op: Option<TodoOperation>,
    guessed: bool,
    inferred: bool,
    named: Vec<&'static str>,
    carried: Vec<&'static str>,
    explicit_init: bool,
    explicit_start: bool,
    note_includes: Option<&'static str>,
    phases: Option<Vec<TodoPhase>>,
    reason_includes: Option<&'static str>,
}

fn ran(name: &'static str, list: Vec<TodoPhase>, args: Value, op: TodoOperation) -> Row {
    Row {
        name,
        list,
        args,
        expect: Expect::Ran,
        op: Some(op),
        guessed: false,
        inferred: false,
        named: vec![],
        carried: vec![],
        explicit_init: false,
        explicit_start: false,
        note_includes: None,
        phases: None,
        reason_includes: None,
    }
}

fn refused(
    name: &'static str,
    list: Vec<TodoPhase>,
    args: Value,
    reason_includes: &'static str,
) -> Row {
    Row {
        name,
        list,
        args,
        expect: Expect::Refused,
        op: None,
        guessed: false,
        inferred: false,
        named: vec![],
        carried: vec![],
        explicit_init: false,
        explicit_start: false,
        note_includes: None,
        phases: None,
        reason_includes: Some(reason_includes),
    }
}

fn is_terminal(status: TodoStatus) -> bool {
    matches!(status, COMPLETED | ABANDONED)
}

fn status_map(phases: &[TodoPhase]) -> Vec<(String, TodoStatus)> {
    let mut map: Vec<(String, TodoStatus)> = Vec::new();
    for phase in phases {
        for task in &phase.tasks {
            if let Some(index) = map.iter().position(|(content, _)| content == &task.content) {
                map[index].1 = task.status;
            } else {
                map.push((task.content.clone(), task.status));
            }
        }
    }
    map
}

fn status_of(map: &[(String, TodoStatus)], content: &str) -> Option<TodoStatus> {
    map.iter()
        .find(|(key, _)| key == content)
        .map(|(_, status)| *status)
}

fn check_row(row: &Row) {
    let before = row.list.clone();
    let before_status = status_map(&before);
    match resolve_todo_call(&row.args, &before) {
        TodoResolved::Refused { reason, recovery } => {
            assert_eq!(row.expect, Expect::Refused, "{}: expected ran", row.name);
            if let Some(expected) = row.reason_includes {
                assert!(reason.contains(expected), "{}: {reason}", row.name);
            }
            assert!(!recovery.is_empty(), "{}: recovery non-empty", row.name);
            for call in &recovery {
                let parsed: Value = serde_json::from_str(call)
                    .unwrap_or_else(|e| panic!("{}: {call}: {e}", row.name));
                assert!(
                    matches!(
                        resolve_todo_call(&parsed, &before),
                        TodoResolved::Ran { .. }
                    ),
                    "{}: recovery {call}",
                    row.name
                );
            }
        }
        TodoResolved::Ran {
            op, phases, notes, ..
        } => {
            assert_eq!(row.expect, Expect::Ran, "{}: expected refused", row.name);
            if let Some(expected) = row.op {
                assert_eq!(op, expected, "{}", row.name);
            }
            if let Some(expected) = &row.phases {
                assert_eq!(&phases, expected, "{}", row.name);
            }
            assert_eq!(
                !notes.is_empty(),
                row.guessed,
                "{}: note presence matches guess",
                row.name
            );
            if let Some(expected) = row.note_includes {
                assert!(
                    notes.join("\n").contains(expected),
                    "{}: {notes:?}",
                    row.name
                );
            }
            let after_status = status_map(&phases);
            let named: HashSet<&str> = row.named.iter().copied().collect();
            if row.inferred && !row.explicit_init {
                for (content, status) in &after_status {
                    let Some(previous) = status_of(&before_status, content) else {
                        assert!(
                            named.contains(content.as_str()),
                            "{}: added task {content} is named",
                            row.name
                        );
                        continue;
                    };
                    if is_terminal(previous) != is_terminal(*status) {
                        assert!(
                            named.contains(content.as_str()),
                            "{}: terminal change of {content} is named",
                            row.name
                        );
                    }
                }
            }
            if (row.guessed || row.inferred) && !row.explicit_init {
                let carried: HashSet<&str> = row.carried.iter().copied().collect();
                for (content, _) in &before_status {
                    if status_of(&after_status, content).is_some() {
                        continue;
                    }
                    assert!(
                        op == TodoOperation::Rm && carried.contains(content.as_str()),
                        "{}: removed {content} unnamed",
                        row.name
                    );
                }
            }
            if row.named.len() > 1 && op != TodoOperation::View {
                for content in &row.named {
                    if status_of(&before_status, content).is_some() {
                        assert!(
                            status_of(&after_status, content).is_some(),
                            "{}: multi-target {content} kept",
                            row.name
                        );
                    }
                }
            }
            let in_progress = phases
                .iter()
                .flat_map(|phase| &phase.tasks)
                .filter(|task| task.status == IN_PROGRESS)
                .count();
            assert!(in_progress <= 1, "{}: at most one in progress", row.name);
            if !row.explicit_start && !row.explicit_init {
                for phase in &phases {
                    for task in &phase.tasks {
                        if status_of(&before_status, &task.content) == Some(COMPLETED) {
                            assert_eq!(
                                task.status, COMPLETED,
                                "{}: completed {} not reopened",
                                row.name, task.content
                            );
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn resolver_table_view_inferred_op_and_decoding() {
    let leaked_value = format!(
        "list</arg_key><arg_value>{}",
        serde_json::to_string(&json!([{"phase": "P1", "items": ["Plan"]}])).unwrap()
    );
    let rows = vec![
        Row {
            guessed: true,
            inferred: true,
            named: vec![],
            phases: Some(open_list()),
            note_includes: Some("OP OMITTED: READ AS view"),
            ..ran(
                "empty call views the list with an inferred-op note",
                open_list(),
                json!({}),
                TodoOperation::View,
            )
        },
        Row {
            phases: Some(open_list()),
            ..ran(
                "explicit view ignores extras without a note",
                open_list(),
                json!({"op": "view", "task": "Deploy API"}),
                TodoOperation::View,
            )
        },
        Row {
            guessed: true,
            inferred: true,
            named: vec!["Write docs"],
            note_includes: Some("IGNORED STRAY"),
            phases: Some(vec![
                ph(
                    "P1",
                    &[("Deploy API", PENDING), ("Write docs", IN_PROGRESS)],
                ),
                ph("P2", &[("Ship release", PENDING)]),
            ]),
            ..ran(
                "exact task wins over extra phase, list and items",
                open_list(),
                json!({
                    "op": "start",
                    "task": "Write docs",
                    "phase": "P1",
                    "list": [{"phase": "P1", "items": ["Deploy API"]}],
                    "items": ["Deploy API"],
                }),
                TodoOperation::Start,
            )
        },
        Row {
            guessed: true,
            inferred: true,
            named: vec!["Follow up", "Other"],
            note_includes: Some("\"list\" READ AS PHASES FOR append"),
            phases: Some(vec![
                ph(
                    "P1",
                    &[
                        ("Deploy API", IN_PROGRESS),
                        ("Write docs", PENDING),
                        ("Follow up", PENDING),
                    ],
                ),
                ph("P2", &[("Ship release", PENDING)]),
                ph("New Phase", &[("Other", PENDING)]),
            ]),
            ..ran(
                "append accepts a phased list",
                open_list(),
                json!({
                    "op": "append",
                    "list": [
                        {"phase": "P1", "items": ["Follow up"]},
                        {"phase": "New Phase", "items": ["Other"]},
                    ],
                }),
                TodoOperation::Append,
            )
        },
        Row {
            guessed: true,
            inferred: true,
            named: vec!["Follow up"],
            note_includes: Some("OP OMITTED: READ AS append"),
            phases: Some(vec![
                ph(
                    "P1",
                    &[
                        ("Deploy API", IN_PROGRESS),
                        ("Write docs", PENDING),
                        ("Follow up", PENDING),
                    ],
                ),
                ph("P2", &[("Ship release", PENDING)]),
            ]),
            ..ran(
                "op-less new text appends to the current phase",
                open_list(),
                json!({"items": ["Follow up"]}),
                TodoOperation::Append,
            )
        },
        refused(
            "op-less existing text is refused because start, done and drop differ",
            open_list(),
            json!({"items": ["Deploy API"]}),
            "start, done and drop differ",
        ),
        Row {
            guessed: true,
            inferred: true,
            named: vec!["Plan", "Build"],
            note_includes: Some("OP OMITTED: READ AS init"),
            phases: Some(vec![ph(
                "Tasks",
                &[("Plan", IN_PROGRESS), ("Build", PENDING)],
            )]),
            ..ran(
                "op-less texts on an empty list initialize the list",
                empty_list(),
                json!({"items": ["Plan", "Build"]}),
                TodoOperation::Init,
            )
        },
        Row {
            guessed: true,
            inferred: true,
            named: vec!["Follow up"],
            phases: Some(vec![
                ph(
                    "P1",
                    &[("Deploy API", IN_PROGRESS), ("Write docs", PENDING)],
                ),
                ph("P2", &[("Ship release", PENDING), ("Follow up", PENDING)]),
            ]),
            ..ran(
                "op-less texts with a phase append to that phase",
                open_list(),
                json!({"items": ["Follow up"], "phase": "P2"}),
                TodoOperation::Append,
            )
        },
        Row {
            guessed: true,
            inferred: true,
            explicit_init: true,
            named: vec!["Plan"],
            phases: Some(vec![ph("P1", &[("Plan", IN_PROGRESS)])]),
            ..ran(
                "op-less list initializes the list",
                empty_list(),
                json!({"list": [{"phase": "P1", "items": ["Plan"]}]}),
                TodoOperation::Init,
            )
        },
        refused(
            "op-less phase alone is refused",
            open_list(),
            json!({"phase": "P1"}),
            "Missing \"op\"",
        ),
        Row {
            guessed: true,
            inferred: true,
            explicit_init: true,
            named: vec!["Plan"],
            note_includes: Some("\"init\" READ AS ITEMS ALIAS"),
            phases: Some(vec![ph("Tasks", &[("Plan", IN_PROGRESS)])]),
            ..ran(
                "init alias without op initializes",
                empty_list(),
                json!({"init": ["Plan"]}),
                TodoOperation::Init,
            )
        },
        Row {
            guessed: true,
            inferred: true,
            explicit_init: true,
            named: vec!["Plan"],
            note_includes: Some("DECODED LEAKED CALL MARKUP"),
            phases: Some(vec![ph("P1", &[("Plan", IN_PROGRESS)])]),
            ..ran(
                "leaked call markup in a value decodes to the list",
                empty_list(),
                json!({"init": leaked_value}),
                TodoOperation::Init,
            )
        },
        Row {
            guessed: true,
            inferred: true,
            explicit_init: true,
            named: vec!["Plan", "Build"],
            note_includes: Some("MERGED DUPLICATE PHASE \"P1\""),
            phases: Some(vec![ph("P1", &[("Plan", IN_PROGRESS), ("Build", PENDING)])]),
            ..ran(
                "duplicate init phases merge with a note",
                empty_list(),
                json!({
                    "op": "init",
                    "list": [
                        {"phase": "P1", "items": ["Plan"]},
                        {"phase": "P1", "items": ["Build"]},
                    ],
                }),
                TodoOperation::Init,
            )
        },
        refused(
            "unknown op is refused naming op",
            open_list(),
            json!({"op": "Study the plan"}),
            "Invalid \"op\"",
        ),
        refused(
            "punctuated destructive op without a target stays refused",
            open_list(),
            json!({"op": "drop!"}),
            "Invalid \"op\"",
        ),
        Row {
            guessed: true,
            inferred: true,
            named: vec!["Deploy API"],
            note_includes: Some("DECODED \"op\" \"done.\" AS done"),
            phases: Some(after_done_a()),
            ..ran(
                "punctuated done with a target runs with a decode note",
                open_list(),
                json!({"op": "done.", "task": "Deploy API"}),
                TodoOperation::Done,
            )
        },
        Row {
            guessed: true,
            inferred: true,
            named: vec![],
            phases: Some(open_list()),
            ..ran(
                "a caller-sent corrections key is ignored",
                open_list(),
                json!({"__todoPreparedCorrections": ["injected"]}),
                TodoOperation::View,
            )
        },
    ];
    for row in &rows {
        check_row(row);
    }
    let TodoResolved::Ran { notes, .. } = resolve_todo_call(
        &json!({"__todoPreparedCorrections": ["injected"]}),
        &open_list(),
    ) else {
        panic!("expected ran");
    };
    assert!(!notes.join("\n").contains("injected"));
}

#[test]
fn resolver_table_init_and_append() {
    let leaked_key = "init</arg_value><arg_key>list";
    let rows = vec![
        Row {
            guessed: true,
            inferred: true,
            named: vec!["Follow up"],
            note_includes: Some("\"task\" READ AS ITEMS"),
            phases: Some(vec![
                ph(
                    "P1",
                    &[
                        ("Deploy API", IN_PROGRESS),
                        ("Write docs", PENDING),
                        ("Follow up", PENDING),
                    ],
                ),
                ph("P2", &[("Ship release", PENDING)]),
            ]),
            ..ran(
                "append accepts task instead of items without a phase",
                open_list(),
                json!({"op": "append", "task": "Follow up"}),
                TodoOperation::Append,
            )
        },
        Row {
            named: vec!["Follow up"],
            phases: Some(vec![
                ph(
                    "P1",
                    &[
                        ("Deploy API", IN_PROGRESS),
                        ("Write docs", PENDING),
                        ("Follow up", PENDING),
                    ],
                ),
                ph("P2", &[("Ship release", PENDING)]),
            ]),
            ..ran(
                "append skips items that already exist and adds the new ones",
                open_list(),
                json!({"op": "append", "phase": "P1", "items": ["Write docs", "Follow up"]}),
                TodoOperation::Append,
            )
        },
        Row {
            named: vec!["Deploy API", "Write docs"],
            phases: Some(open_list()),
            ..ran(
                "append of only existing items is a successful no-op",
                open_list(),
                json!({"op": "append", "phase": "P1", "items": ["Deploy API", "Write docs"]}),
                TodoOperation::Append,
            )
        },
        refused(
            "append without items is refused",
            open_list(),
            json!({"op": "append", "task": "", "phase": "P2"}),
            "append needs at least one task",
        ),
        Row {
            guessed: true,
            inferred: true,
            named: vec!["Follow up"],
            note_includes: Some("\"append\" READ AS ITEMS ALIAS"),
            phases: Some(vec![
                ph(
                    "P1",
                    &[
                        ("Deploy API", IN_PROGRESS),
                        ("Write docs", PENDING),
                        ("Follow up", PENDING),
                    ],
                ),
                ph("P2", &[("Ship release", PENDING)]),
            ]),
            ..ran(
                "append alias folds into items",
                open_list(),
                json!({"op": "append", "phase": "P1", "append": ["Follow up"]}),
                TodoOperation::Append,
            )
        },
        Row {
            guessed: true,
            inferred: true,
            explicit_init: true,
            named: vec!["Plan"],
            note_includes: Some("DECODED JSON \"list\" STRING"),
            phases: Some(vec![ph("P1", &[("Plan", IN_PROGRESS)])]),
            ..ran(
                "JSON-encoded list string decodes",
                empty_list(),
                json!({
                    "op": "init",
                    "list": serde_json::to_string(&json!([{"phase": "P1", "items": ["Plan"]}])).unwrap(),
                }),
                TodoOperation::Init,
            )
        },
        Row {
            guessed: true,
            inferred: true,
            explicit_init: true,
            named: vec!["Plan"],
            note_includes: Some("DECODED JSON \"op\" INTO ARGUMENTS"),
            phases: Some(vec![ph("P1", &[("Plan", IN_PROGRESS)])]),
            ..ran(
                "JSON-encoded op object decodes into fields",
                empty_list(),
                json!({
                    "op": serde_json::to_string(&json!({
                        "op": "init",
                        "list": [{"phase": "P1", "items": ["Plan"]}],
                    })).unwrap(),
                }),
                TodoOperation::Init,
            )
        },
        Row {
            guessed: true,
            inferred: true,
            explicit_init: true,
            named: vec!["Plan"],
            note_includes: Some("DECODED LEAKED CALL MARKUP"),
            phases: Some(vec![ph("P1", &[("Plan", IN_PROGRESS)])]),
            ..ran(
                "leaked call markup in a key decodes to the list field",
                empty_list(),
                json!({
                    "op": "init",
                    leaked_key: serde_json::to_string(&json!([{"phase": "P1", "items": ["Plan"]}])).unwrap(),
                }),
                TodoOperation::Init,
            )
        },
        Row {
            guessed: true,
            inferred: true,
            explicit_init: true,
            named: vec!["Plan", "Build"],
            note_includes: Some("OBJECT ENTRIES AS TASK TEXT"),
            phases: Some(vec![ph("P1", &[("Plan", IN_PROGRESS), ("Build", PENDING)])]),
            ..ran(
                "object entries carrying a task string decode",
                empty_list(),
                json!({
                    "op": "init",
                    "list": [{"phase": "P1", "items": [{"content": "Plan"}, "Build"]}],
                }),
                TodoOperation::Init,
            )
        },
        Row {
            guessed: true,
            inferred: true,
            explicit_init: true,
            named: vec!["Plan"],
            note_includes: Some("WITHOUT phase: \"Tasks\""),
            phases: Some(vec![ph("Tasks", &[("Plan", IN_PROGRESS)])]),
            ..ran(
                "list entry without phase gets a default name with a note",
                empty_list(),
                json!({"op": "init", "list": [{"items": ["Plan"]}]}),
                TodoOperation::Init,
            )
        },
        Row {
            guessed: true,
            inferred: true,
            explicit_init: true,
            named: vec!["Plan"],
            note_includes: Some("KEPT FIRST DUPLICATE TASK \"Plan\""),
            phases: Some(vec![ph("P1", &[("Plan", IN_PROGRESS)])]),
            ..ran(
                "duplicate init tasks keep the first with a note",
                empty_list(),
                json!({"op": "init", "list": [{"phase": "P1", "items": ["Plan", "Plan"]}]}),
                TodoOperation::Init,
            )
        },
        Row {
            guessed: true,
            inferred: true,
            explicit_init: true,
            named: vec!["Plan"],
            note_includes: Some("DECODED WRAPPED \"list\" ARRAY"),
            phases: Some(vec![ph("P1", &[("Plan", IN_PROGRESS)])]),
            ..ran(
                "wrapped list array decodes",
                empty_list(),
                json!({"op": "init", "list": [[{"phase": "P1", "items": ["Plan"]}]]}),
                TodoOperation::Init,
            )
        },
        Row {
            guessed: true,
            inferred: true,
            explicit_init: true,
            named: vec!["Plan", "Build"],
            note_includes: Some("WITHOUT phase: \"Tasks\""),
            phases: Some(vec![ph(
                "Tasks",
                &[("Plan", IN_PROGRESS), ("Build", PENDING)],
            )]),
            ..ran(
                "a list of bare task strings initializes under a default phase",
                empty_list(),
                json!({"op": "init", "list": ["Plan", "Build"]}),
                TodoOperation::Init,
            )
        },
        refused(
            "a list whose phases are all empty is refused instead of clearing",
            open_list(),
            json!({"op": "init", "list": [{"phase": "Empty", "items": []}]}),
            "\"list\" has no tasks",
        ),
        refused(
            "an unparseable JSON list string is refused naming list",
            open_list(),
            json!({"op": "init", "list": "not json {"}),
            "\"list\"",
        ),
        refused(
            "an empty wrapper list is refused instead of clearing",
            open_list(),
            json!({"op": "init", "list": [[]]}),
            "wrapper holds an empty list",
        ),
        refused(
            "mixed task strings and nested phases are refused",
            empty_list(),
            json!({
                "op": "init",
                "list": [{"phase": "P1", "items": ["Plan", {"phase": "Nested", "items": ["X"]}]}],
            }),
            "mixes task texts with nested phase entries",
        ),
    ];
    for row in &rows {
        check_row(row);
    }
}

#[test]
fn resolver_table_done_and_drop() {
    let after_bare_drop = vec![
        ph(
            "P1",
            &[("Deploy API", ABANDONED), ("Write docs", IN_PROGRESS)],
        ),
        ph("P2", &[("Ship release", PENDING)]),
    ];
    let after_near_done = vec![
        ph("P1", &[("Ship config migration to service 24", COMPLETED)]),
        ph("P2", &[("Write release notes", IN_PROGRESS)]),
    ];
    let rows = vec![
        Row {
            inferred: true,
            named: vec!["Deploy API"],
            phases: Some(after_done_a()),
            ..ran(
                "bare done completes the in-progress task without a note",
                open_list(),
                json!({"op": "done"}),
                TodoOperation::Done,
            )
        },
        Row {
            inferred: true,
            named: vec!["Deploy API"],
            phases: Some(after_done_a()),
            ..ran(
                "blank padded done is bare done",
                open_list(),
                json!({"op": "done", "task": "", "phase": ""}),
                TodoOperation::Done,
            )
        },
        Row {
            inferred: true,
            named: vec!["Deploy API"],
            phases: Some(after_done_a()),
            ..ran(
                "blank task on done is absent",
                open_list(),
                json!({"op": "done", "task": " "}),
                TodoOperation::Done,
            )
        },
        refused(
            "bare done with no open task is refused",
            closed_list(),
            json!({"op": "done"}),
            "No open task for done",
        ),
        Row {
            inferred: true,
            named: vec!["Write docs"],
            phases: Some(vec![
                ph(
                    "P1",
                    &[("Deploy API", COMPLETED), ("Write docs", ABANDONED)],
                ),
                ph("P2", &[("Ship release", IN_PROGRESS)]),
            ]),
            ..ran(
                "bare drop abandons the first pending task when nothing is in progress",
                vec![
                    ph("P1", &[("Deploy API", COMPLETED), ("Write docs", PENDING)]),
                    ph("P2", &[("Ship release", PENDING)]),
                ],
                json!({"op": "drop"}),
                TodoOperation::Drop,
            )
        },
        Row {
            inferred: true,
            named: vec!["Deploy API"],
            phases: Some(after_bare_drop),
            ..ran(
                "bare drop on an in-progress list abandons the current task",
                open_list(),
                json!({"op": "drop"}),
                TodoOperation::Drop,
            )
        },
        Row {
            named: vec!["Deploy API"],
            phases: Some(after_done_a()),
            ..ran(
                "done accepts a task array",
                open_list(),
                json!({"op": "done", "task": ["Deploy API"]}),
                TodoOperation::Done,
            )
        },
        Row {
            guessed: true,
            inferred: true,
            named: vec!["Ship release"],
            note_includes: Some("\"items\" READ AS TASKS"),
            phases: Some(vec![
                ph(
                    "P1",
                    &[("Deploy API", IN_PROGRESS), ("Write docs", PENDING)],
                ),
                ph("P2", &[("Ship release", ABANDONED)]),
            ]),
            ..ran(
                "drop names tasks through items",
                open_list(),
                json!({"op": "drop", "items": ["Ship release"]}),
                TodoOperation::Drop,
            )
        },
        Row {
            guessed: true,
            inferred: true,
            named: vec!["Deploy API"],
            phases: Some(after_done_a()),
            ..ran(
                "done names tasks through a phased list",
                open_list(),
                json!({"op": "done", "list": [{"phase": "P1", "items": ["Deploy API"]}]}),
                TodoOperation::Done,
            )
        },
        Row {
            phases: Some(vec![
                ph(
                    "P1",
                    &[("Deploy API", COMPLETED), ("Write docs", COMPLETED)],
                ),
                ph("P2", &[("Ship release", IN_PROGRESS)]),
            ]),
            ..ran(
                "done by phase covers the phase",
                open_list(),
                json!({"op": "done", "phase": "P1"}),
                TodoOperation::Done,
            )
        },
        Row {
            guessed: true,
            inferred: true,
            named: vec!["Deploy API"],
            phases: Some(after_done_a()),
            ..ran(
                "done with task and phase ignores the phase with a note",
                open_list(),
                json!({"op": "done", "task": "Deploy API", "phase": "P1"}),
                TodoOperation::Done,
            )
        },
        Row {
            guessed: true,
            inferred: true,
            named: vec!["Deploy API", "Write docs"],
            phases: Some(vec![
                ph(
                    "P1",
                    &[("Deploy API", COMPLETED), ("Write docs", COMPLETED)],
                ),
                ph("P2", &[("Ship release", IN_PROGRESS)]),
            ]),
            ..ran(
                "done with several named tasks applies to all of them",
                open_list(),
                json!({"op": "done", "items": ["Deploy API", "Write docs"]}),
                TodoOperation::Done,
            )
        },
        refused(
            "done with one missing task applies to none of them",
            open_list(),
            json!({"op": "done", "items": ["Deploy API", "Missing"]}),
            "Task \"Missing\" not found",
        ),
        Row {
            guessed: true,
            inferred: true,
            named: vec!["Ship config migration to service 24"],
            note_includes: Some(
                "**MATCHED \"Ship config migration to service 24\" (NEAR). COPY EXACT TEXT.**",
            ),
            phases: Some(after_near_done),
            ..ran(
                "done near-matches one strongly similar task",
                near_list(),
                json!({"op": "done", "task": "Ship config migration to service 25"}),
                TodoOperation::Done,
            )
        },
        refused(
            "done refuses a negated sibling and suggests it",
            negation_list(),
            json!({"op": "done", "task": "Deploy API to production"}),
            "Did you mean \"Do not deploy API to production\"?",
        ),
        refused(
            "done refuses two equally similar tasks",
            ambiguous_near_list(),
            json!({"op": "done", "task": "Prepare release notes for build 9"}),
            "close to several tasks",
        ),
        refused(
            "task id text keeps the id guidance",
            open_list(),
            json!({"op": "done", "task": "task-12"}),
            "Tasks are referenced by content, not by IDs",
        ),
        refused(
            "missing task on an empty list keeps the empty-list hint",
            empty_list(),
            json!({"op": "done", "task": "Missing"}),
            "todo list is empty",
        ),
    ];
    for row in &rows {
        check_row(row);
    }
}

#[test]
fn resolver_table_start_and_rm() {
    let rows = vec![
        Row {
            guessed: true,
            inferred: true,
            named: vec!["Ship release"],
            carried: vec!["Ship release"],
            phases: Some(vec![
                ph(
                    "P1",
                    &[("Deploy API", IN_PROGRESS), ("Write docs", PENDING)],
                ),
                ph("P2", &[]),
            ]),
            ..ran(
                "rm names tasks through items",
                open_list(),
                json!({"op": "rm", "items": ["Ship release"]}),
                TodoOperation::Rm,
            )
        },
        refused(
            "start with more than one task is refused",
            open_list(),
            json!({"op": "start", "items": ["Deploy API", "Write docs"]}),
            "start takes exactly one task",
        ),
        Row {
            guessed: true,
            inferred: true,
            named: vec!["Write docs"],
            explicit_start: true,
            note_includes: Some("IGNORED STRAY phase ON start"),
            phases: Some(vec![
                ph(
                    "P1",
                    &[("Deploy API", PENDING), ("Write docs", IN_PROGRESS)],
                ),
                ph("P2", &[("Ship release", PENDING)]),
            ]),
            ..ran(
                "start with a redundant phase starts the task with a note",
                open_list(),
                json!({"op": "start", "task": "Write docs", "phase": "P1"}),
                TodoOperation::Start,
            )
        },
        refused(
            "start without a task is refused",
            open_list(),
            json!({"op": "start", "phase": "P1"}),
            "start takes one task",
        ),
        refused(
            "start near never reopens a completed task",
            closed_near_list(),
            json!({"op": "start", "task": "Ship config migration to service 25"}),
            "Did you mean \"Ship config migration to service 24\"?",
        ),
        Row {
            named: vec!["Deploy API"],
            explicit_start: true,
            phases: Some(vec![
                ph(
                    "P1",
                    &[("Deploy API", IN_PROGRESS), ("Write docs", PENDING)],
                ),
                ph("P2", &[("Ship release", PENDING)]),
            ]),
            ..ran(
                "explicit start of a completed task keeps today's reopen",
                mixed_list(),
                json!({"op": "start", "task": "Deploy API"}),
                TodoOperation::Start,
            )
        },
        refused(
            "rm never near-matches and suggests the exact text",
            near_list(),
            json!({"op": "rm", "task": "Ship config migration to service 25"}),
            "Did you mean \"Ship config migration to service 24\"?",
        ),
        Row {
            phases: Some(vec![ph("P1", &[]), ph("P2", &[])]),
            ..ran(
                "rm with blank padded targets clears every task",
                open_list(),
                json!({"op": "rm", "task": "", "phase": "", "list": [], "items": []}),
                TodoOperation::Rm,
            )
        },
        refused(
            "rm never near-matches a phase and suggests the exact name",
            open_list(),
            json!({"op": "rm", "phase": "P"}),
            "Phase \"P\" not found.",
        ),
        refused(
            "rm with only a blank task is refused instead of clearing",
            open_list(),
            json!({"op": "rm", "task": ""}),
            "rm got a blank \"task\" and no other target",
        ),
        refused(
            "rm with only a blank phase is refused instead of clearing",
            open_list(),
            json!({"op": "rm", "phase": " "}),
            "rm got a blank \"phase\" and no other target",
        ),
    ];
    for row in &rows {
        check_row(row);
    }
}

#[test]
fn init_serializer_shapes() {
    let list = json!([
        {"phase": "Setup", "items": ["Plan"]},
        {"phase": "Build", "items": ["Ship"]},
    ]);
    let rows = vec![
        Row {
            guessed: true,
            inferred: true,
            explicit_init: true,
            named: vec!["Plan", "Ship"],
            note_includes: Some("IGNORED STRAY task, phase"),
            phases: Some(vec![
                ph("Setup", &[("Plan", IN_PROGRESS)]),
                ph("Build", &[("Ship", PENDING)]),
            ]),
            ..ran(
                "non-empty list wins over stray task, phase and empty items (#8631)",
                empty_list(),
                json!({"op": "init", "list": list, "task": "Plan", "phase": "Setup", "items": []}),
                TodoOperation::Init,
            )
        },
        Row {
            guessed: true,
            inferred: true,
            explicit_init: true,
            named: vec!["Plan", "Ship"],
            note_includes: Some("IGNORED STRAY task, phase, items"),
            phases: Some(vec![
                ph("Setup", &[("Plan", IN_PROGRESS)]),
                ph("Build", &[("Ship", PENDING)]),
            ]),
            ..ran(
                "non-empty list wins over the retry variant with items (#8631)",
                open_list(),
                json!({"op": "init", "list": list, "task": "Plan", "phase": "Setup", "items": ["Plan"]}),
                TodoOperation::Init,
            )
        },
        Row {
            guessed: true,
            inferred: true,
            explicit_init: true,
            named: vec!["Plan", "Ship"],
            note_includes: Some("IGNORED STRAY task"),
            phases: Some(vec![ph(
                "Setup",
                &[("Plan", IN_PROGRESS), ("Ship", PENDING)],
            )]),
            ..ran(
                "flat init keeps phase and drops a stray task (#8631)",
                empty_list(),
                json!({"op": "init", "items": ["Plan", "Ship"], "task": "Plan", "phase": "Setup"}),
                TodoOperation::Init,
            )
        },
        Row {
            guessed: true,
            inferred: true,
            explicit_init: true,
            named: vec!["Plan"],
            note_includes: Some("IGNORED EMPTY \"list\" PAD"),
            phases: Some(vec![ph("Tasks", &[("Plan", IN_PROGRESS)])]),
            ..ran(
                "flat init drops an empty list pad and runs from items (#8631)",
                open_list(),
                json!({"op": "init", "list": [], "items": ["Plan"]}),
                TodoOperation::Init,
            )
        },
        Row {
            explicit_init: true,
            phases: Some(vec![]),
            ..ran(
                "explicit init list=[] with no tasks keeps clear semantics",
                open_list(),
                json!({"op": "init", "list": []}),
                TodoOperation::Init,
            )
        },
        refused(
            "padded task-only init on an open list is refused and never clears",
            open_list(),
            json!({"op": "init", "task": "New task", "phase": "Setup", "list": [], "items": []}),
            "\"init\" with only \"task\" needs a list with no open task",
        ),
        Row {
            guessed: true,
            inferred: true,
            explicit_init: true,
            named: vec!["New task"],
            note_includes: Some("IGNORED EMPTY \"list\" PAD"),
            phases: Some(vec![ph("Setup", &[("New task", IN_PROGRESS)])]),
            ..ran(
                "task-only init runs when nothing is open",
                closed_list(),
                json!({"op": "init", "task": "New task", "phase": "Setup", "list": [], "items": []}),
                TodoOperation::Init,
            )
        },
        Row {
            guessed: true,
            inferred: true,
            explicit_init: true,
            named: vec!["Real task"],
            note_includes: Some("IGNORED STRAY task"),
            phases: Some(vec![ph("Tasks", &[("Real task", IN_PROGRESS)])]),
            ..ran(
                "a taskless list does not beat non-empty items (#8631 review)",
                open_list(),
                json!({
                    "op": "init",
                    "list": [{"phase": "Setup", "items": []}],
                    "items": ["Real task"],
                    "task": "Real task",
                }),
                TodoOperation::Init,
            )
        },
        refused(
            "a taskless list alone is refused",
            open_list(),
            json!({"op": "init", "list": [{"phase": "Setup", "items": []}]}),
            "\"list\" has no tasks",
        ),
        Row {
            guessed: true,
            inferred: true,
            explicit_init: true,
            named: vec!["Plan"],
            note_includes: Some("DROPPED 1 EMPTY \"list\" PHASE"),
            phases: Some(vec![ph("Setup", &[("Plan", IN_PROGRESS)])]),
            ..ran(
                "an empty phase entry is dropped while the rest of the list applies",
                empty_list(),
                json!({
                    "op": "init",
                    "list": [
                        {"phase": "Empty", "items": []},
                        {"phase": "Setup", "items": ["Plan"]},
                    ],
                }),
                TodoOperation::Init,
            )
        },
        Row {
            explicit_init: true,
            named: vec!["Plan"],
            phases: Some(vec![ph("Setup", &[("Plan", IN_PROGRESS)])]),
            ..ran(
                "a canonical init list carries no note",
                empty_list(),
                json!({"op": "init", "list": [{"phase": "Setup", "items": ["Plan"]}]}),
                TodoOperation::Init,
            )
        },
        Row {
            explicit_init: true,
            named: vec!["Plan"],
            phases: Some(vec![ph("Tasks", &[("Plan", IN_PROGRESS)])]),
            ..ran(
                "a canonical flat init carries no note",
                empty_list(),
                json!({"op": "init", "items": ["Plan"]}),
                TodoOperation::Init,
            )
        },
    ];
    for row in &rows {
        check_row(row);
    }
}

#[test]
fn issue_9354_expected_call_shapes() {
    let ran = |args: Value, list: &[TodoPhase]| match resolve_todo_call(&args, list) {
        TodoResolved::Ran {
            op, phases, notes, ..
        } => (op, phases, notes),
        TodoResolved::Refused { reason, .. } => {
            panic!("expected ran, got refused: {reason}")
        }
    };
    let refused = |args: Value, list: &[TodoPhase]| match resolve_todo_call(&args, list) {
        TodoResolved::Refused { reason, recovery } => {
            assert!(!reason.contains('\n'), "{reason}");
            assert!(reason.contains("Run: "), "{reason}");
            let first: Value = serde_json::from_str(&recovery[0]).unwrap();
            assert!(matches!(
                resolve_todo_call(&first, list),
                TodoResolved::Ran { .. }
            ));
            reason
        }
        TodoResolved::Ran { .. } => panic!("expected refused"),
    };
    let open = open_list();

    let (op, phases, _) = ran(json!({}), &open);
    assert_eq!(op, TodoOperation::View);
    assert_eq!(phases, open);

    let (_, done, _) = ran(json!({"op": "done"}), &open);
    assert_eq!(status_of(&status_map(&done), "Deploy API"), Some(COMPLETED));
    assert_eq!(
        status_of(&status_map(&done), "Write docs"),
        Some(IN_PROGRESS)
    );
    let (_, dropped, _) = ran(json!({"op": "drop"}), &open);
    assert_eq!(
        status_of(&status_map(&dropped), "Deploy API"),
        Some(ABANDONED)
    );
    assert_eq!(
        status_of(&status_map(&dropped), "Write docs"),
        Some(IN_PROGRESS)
    );
    let closed = vec![
        ph("P1", &[("Deploy API", COMPLETED)]),
        ph("P2", &[("Ship release", ABANDONED)]),
    ];
    assert!(refused(json!({"op": "done"}), &closed).contains("No open task for done"));
    assert!(refused(json!({"op": "drop"}), &closed).contains("No open task for drop"));

    let (_, done_arr, _) = ran(json!({"op": "done", "task": ["Deploy API"]}), &open);
    assert_eq!(
        status_of(&status_map(&done_arr), "Deploy API"),
        Some(COMPLETED)
    );
    let (_, dropped_items, _) = ran(json!({"op": "drop", "items": ["Ship release"]}), &open);
    assert_eq!(
        status_of(&status_map(&dropped_items), "Ship release"),
        Some(ABANDONED)
    );
    let (_, removed_list, _) = ran(
        json!({"op": "rm", "list": [{"phase": "P2", "items": ["Ship release"]}]}),
        &open,
    );
    assert_eq!(status_of(&status_map(&removed_list), "Ship release"), None);

    let (_, won, _) = ran(
        json!({
            "op": "done",
            "task": "Deploy API",
            "phase": "P2",
            "list": [{"phase": "P2", "items": ["Ship release"]}],
            "items": ["Ship release"],
        }),
        &open,
    );
    assert_eq!(status_of(&status_map(&won), "Deploy API"), Some(COMPLETED));
    assert_eq!(status_of(&status_map(&won), "Ship release"), Some(PENDING));

    assert!(
        refused(
            json!({"op": "start", "items": ["Deploy API", "Write docs"]}),
            &open
        )
        .contains("exactly one task")
    );

    let (_, appended_task, _) = ran(json!({"op": "append", "task": "Follow up"}), &open);
    assert_eq!(
        status_of(&status_map(&appended_task), "Follow up"),
        Some(PENDING)
    );

    let (_, appended_phases, _) = ran(
        json!({
            "op": "append",
            "list": [
                {"phase": "P1", "items": ["Follow up"]},
                {"phase": "P3", "items": ["Later"]},
            ],
        }),
        &open,
    );
    assert_eq!(
        appended_phases
            .iter()
            .map(|phase| phase.name.as_str())
            .collect::<Vec<_>>(),
        ["P1", "P2", "P3"]
    );
    assert_eq!(
        status_of(&status_map(&appended_phases), "Follow up"),
        Some(PENDING)
    );
    assert_eq!(
        status_of(&status_map(&appended_phases), "Later"),
        Some(PENDING)
    );

    let (_, partial, _) = ran(
        json!({"op": "append", "phase": "P1", "items": ["Write docs", "Follow up"]}),
        &open,
    );
    assert_eq!(
        partial[0]
            .tasks
            .iter()
            .map(|task| task.content.as_str())
            .collect::<Vec<_>>(),
        ["Deploy API", "Write docs", "Follow up"]
    );
    let (_, noop, noop_notes) = ran(
        json!({"op": "append", "phase": "P1", "items": ["Deploy API", "Write docs"]}),
        &open,
    );
    assert_eq!(noop, open);
    assert!(noop_notes.is_empty());

    let (_, init_list, init_notes) = ran(
        json!({
            "op": "init",
            "list": [{"phase": "Setup", "items": ["Plan"]}],
            "task": "Plan",
            "phase": "Setup",
            "items": ["Plan"],
        }),
        &empty_list(),
    );
    assert_eq!(init_list, vec![ph("Setup", &[("Plan", IN_PROGRESS)])]);
    assert!(init_notes.join("\n").contains("IGNORED STRAY"));

    let closed_one = vec![ph("P1", &[("Deploy API", COMPLETED)])];
    let (_, task_init, _) = ran(
        json!({"op": "init", "task": "New task", "phase": "Setup"}),
        &closed_one,
    );
    assert_eq!(task_init, vec![ph("Setup", &[("New task", IN_PROGRESS)])]);
    assert!(
        refused(
            json!({"op": "init", "task": "New task", "phase": "Setup"}),
            &open
        )
        .contains("\"task\"")
    );

    let (op, no_op_append, _) = ran(json!({"items": ["Follow up"]}), &open);
    assert_eq!(op, TodoOperation::Append);
    assert_eq!(
        no_op_append[0]
            .tasks
            .iter()
            .map(|task| task.content.as_str())
            .collect::<Vec<_>>(),
        ["Deploy API", "Write docs", "Follow up"]
    );
    let reason = refused(json!({"items": ["Deploy API"]}), &open);
    assert!(reason.contains("start, done and drop differ"));

    let (_, json_op, _) = ran(
        json!({"op": serde_json::to_string(&json!({"op": "init", "items": ["Plan"]})).unwrap()}),
        &open,
    );
    assert_eq!(json_op[0].tasks[0].content, "Plan");
    let (_, json_list, _) = ran(
        json!({"op": "init", "list": serde_json::to_string(&json!([{"phase": "P1", "items": ["Plan"]}])).unwrap()}),
        &empty_list(),
    );
    assert_eq!(json_list[0].name, "P1");
    let (_, leaked, _) = ran(
        json!({"init": "list</arg_key><arg_value>[{\"phase\":\"P1\",\"items\":[\"Plan\"]}]"}),
        &empty_list(),
    );
    assert_eq!(leaked[0].name, "P1");
    let (_, object_entry, _) = ran(
        json!({"op": "init", "list": [{"phase": "P1", "items": [{"content": "Plan"}]}]}),
        &empty_list(),
    );
    assert_eq!(
        status_of(&status_map(&object_entry), "Plan"),
        Some(IN_PROGRESS)
    );
    let (_, missing_phase, _) = ran(
        json!({"op": "init", "list": [{"items": ["Plan"]}]}),
        &empty_list(),
    );
    assert_eq!(missing_phase[0].name, "Tasks");

    let (_, replaced, _) = ran(json!({"op": "init", "items": ["Plan"]}), &open);
    assert_eq!(replaced, vec![ph("Tasks", &[("Plan", IN_PROGRESS)])]);
    let (_, cleared, _) = ran(json!({"op": "rm"}), &open);
    assert!(cleared.iter().all(|phase| phase.tasks.is_empty()));
    let (_, phased, _) = ran(json!({"op": "done", "phase": "P1"}), &open);
    assert_eq!(
        status_of(&status_map(&phased), "Deploy API"),
        Some(COMPLETED)
    );
    assert_eq!(
        status_of(&status_map(&phased), "Write docs"),
        Some(COMPLETED)
    );

    let (_, _, append_notes) = ran(json!({"op": "append", "items": ["Follow up"]}), &open);
    assert!(append_notes.is_empty());
    let (_, _, done_notes) = ran(json!({"op": "done", "task": "Deploy API"}), &open);
    assert!(done_notes.is_empty());
    let (_, _, near_notes) = ran(json!({"op": "done", "task": " deploy api "}), &open);
    assert!(near_notes.join("\n").contains("(NEAR)"));
    let (_, _, view_notes) = ran(json!({}), &open);
    assert!(view_notes.join("\n").contains("OP OMITTED"));

    let multi_reason = refused(
        json!({"op": "done", "items": ["Deploy API", "Missing"]}),
        &open,
    );
    assert!(multi_reason.contains("Task \"Missing\" not found"));
    assert!(multi_reason.contains("{\"op\":\"done\""));
}

fn list_of(entries: &[(&str, TodoStatus)]) -> Vec<TodoPhase> {
    vec![ph("P1", entries)]
}

#[test]
fn near_match_labelled_table() {
    let accepts: &[(&str, &str)] = &[
        (
            "Ship config migration to service 24",
            "Ship config migration to service 25",
        ),
        (
            "Prepare release notes for build 7",
            "Prepare release notes for bild 7",
        ),
        (
            "Update the deploy guide for the new flag",
            "Update the deploy guide for the new flags",
        ),
        (
            "Write tests for the queue handoff",
            "Write tests for the queue handler",
        ),
        (
            "Ship config migration to service 24",
            " ship  config migration to service 24 ",
        ),
    ];
    for &(task, query) in accepts {
        let phases = list_of(&[
            (task, IN_PROGRESS),
            ("Unrelated chores for tomorrow", PENDING),
        ]);
        let found = match_task(
            &phases,
            query,
            MatchOptions {
                near: true,
                near_open_only: false,
            },
        );
        assert_eq!(
            found,
            TaskMatch::Near {
                content: (*task).into()
            }
        );
        assert!(
            similarity(task, query) >= 0.9,
            "{task} vs {query}: {}",
            similarity(task, query)
        );
        let TodoResolved::Ran { notes, .. } =
            resolve_todo_call(&json!({"op": "done", "task": query}), &phases)
        else {
            panic!("expected ran for {query}");
        };
        assert!(notes.contains(&format!(
            "**MATCHED {} (NEAR). COPY EXACT TEXT.**",
            serde_json::to_string(task).unwrap()
        )));
    }
    let rejects: &[(&str, &str, f64)] = &[
        (
            "Do not deploy API to production",
            "Deploy API to production",
            0.868,
        ),
        (
            "Synthesize non-overlapping findings and current status",
            "Synthesize findings and current status",
            0.822,
        ),
        (
            "Rehearse release bump and changelog fix",
            "Carry out review per checklist steps",
            0.164,
        ),
        (
            "Keep the draft open while resolving conflicts",
            "Push the conflict resolution and verify both orderings",
            0.454,
        ),
        (
            "Deliver status report via webhook",
            "Deliver status report",
            0.769,
        ),
    ];
    for &(task, query, expected) in rejects {
        let phases = list_of(&[
            (task, IN_PROGRESS),
            ("Unrelated chores for tomorrow", PENDING),
        ]);
        let value = similarity(task, query);
        assert!(
            (value - expected).abs() < 0.005,
            "{task} vs {query}: {value} vs {expected}"
        );
        let found = match_task(
            &phases,
            query,
            MatchOptions {
                near: true,
                near_open_only: false,
            },
        );
        assert!(
            matches!(found, TaskMatch::Missing { .. }),
            "{task} vs {query}"
        );
        let outcome = resolve_todo_call(&json!({"op": "done", "task": query}), &phases);
        assert!(matches!(outcome, TodoResolved::Refused { .. }));
    }
}

#[test]
fn near_match_ambiguity_margin_and_tags() {
    let phases = list_of(&[
        ("Prepare release notes for build 7", IN_PROGRESS),
        ("Prepare release notes for build 8", PENDING),
    ]);
    let found = match_task(
        &phases,
        "Prepare release notes for build 9",
        MatchOptions {
            near: true,
            near_open_only: false,
        },
    );
    assert_eq!(
        found,
        TaskMatch::AmbiguousNear {
            candidates: vec![
                "Prepare release notes for build 7".into(),
                "Prepare release notes for build 8".into(),
            ],
        }
    );
    assert!(matches!(
        resolve_todo_call(
            &json!({"op": "done", "task": "Prepare release notes for build 9"}),
            &phases
        ),
        TodoResolved::Refused { .. }
    ));

    let phases = list_of(&[
        ("Ship config migration to service 2", IN_PROGRESS),
        ("Ship config migration to service 24", PENDING),
    ]);
    assert!(
        similarity(
            "Ship config migration to service 2",
            "Ship config migration to service 2!"
        ) >= 0.9
    );
    assert!(
        similarity(
            "Ship config migration to service 24",
            "Ship config migration to service 2!"
        ) >= 0.9
    );
    assert_eq!(
        match_task(
            &phases,
            "Ship config migration to service 2!",
            MatchOptions {
                near: true,
                near_open_only: false
            },
        ),
        TaskMatch::AmbiguousNear {
            candidates: vec![
                "Ship config migration to service 2".into(),
                "Ship config migration to service 24".into(),
            ],
        }
    );

    let tagged = vec![ph("P1", &[("\u{001b}[31mDeploy API\u{001b}[0m", PENDING)])];
    assert_eq!(
        match_task(
            &tagged,
            "Deploy API",
            MatchOptions {
                near: true,
                near_open_only: false
            }
        ),
        TaskMatch::Exact {
            content: "\u{001b}[31mDeploy API\u{001b}[0m".into(),
        }
    );
}

#[test]
fn near_match_reads_copied_display_tags() {
    let phases = list_of(&[("Deploy API", IN_PROGRESS), ("Deploy APIs", PENDING)]);
    for query in [
        "- [ ] Deploy API (in progress)",
        "Deploy API (dropped)",
        "[✓] Deploy API",
        "- [X] Deploy API",
        "Deploy API [in_progress] (P1)",
        "DEPLOY   api",
    ] {
        assert_eq!(
            match_task(
                &phases,
                query,
                MatchOptions {
                    near: true,
                    near_open_only: false
                }
            ),
            TaskMatch::Near {
                content: "Deploy API".into()
            },
            "{query}"
        );
        let TodoResolved::Ran { notes, .. } =
            resolve_todo_call(&json!({"op": "done", "task": query}), &phases)
        else {
            panic!("expected ran for {query}");
        };
        assert!(
            notes
                .iter()
                .any(|note| note == "**MATCHED \"Deploy API\" (NEAR). COPY EXACT TEXT.**"),
            "{query}: {notes:?}"
        );
        let TodoResolved::Refused { reason, recovery } =
            resolve_todo_call(&json!({"op": "rm", "task": query}), &phases)
        else {
            panic!("expected refused for {query}");
        };
        assert!(!reason.is_empty());
        assert_eq!(
            recovery[0].as_str(),
            "{\"op\":\"rm\",\"task\":\"Deploy API\"}"
        );
    }
}

#[test]
fn near_match_can_stay_away_from_completed_tasks() {
    let phases = list_of(&[
        ("Ship config migration to service 24", COMPLETED),
        ("Write release notes", PENDING),
    ]);
    let found = match_task(
        &phases,
        "Ship config migration to service 25",
        MatchOptions {
            near: true,
            near_open_only: true,
        },
    );
    assert_eq!(
        found,
        TaskMatch::Missing {
            suggestion: Some("Ship config migration to service 24".into()),
        }
    );
    assert_eq!(
        match_task(
            &phases,
            "Ship config migration to service 25",
            MatchOptions {
                near: true,
                near_open_only: false
            },
        ),
        TaskMatch::Near {
            content: "Ship config migration to service 24".into(),
        }
    );
}

#[test]
fn near_match_phases_and_rm_never_near_matches() {
    let phases = vec![
        ph("Foundation", &[]),
        ph("Verification", &[("Run checks", PENDING)]),
    ];
    assert_eq!(
        match_phase(
            &phases,
            "Verificatio",
            MatchOptions {
                near: true,
                near_open_only: false
            }
        ),
        PhaseMatch::Near {
            name: "Verification".into()
        }
    );
    assert_eq!(
        match_phase(
            &phases,
            "Verificaton",
            MatchOptions {
                near: true,
                near_open_only: false
            }
        ),
        PhaseMatch::Missing {
            suggestion: Some("Verification".into()),
        }
    );

    let phases = vec![
        ph("Foundation", &[("Lay groundwork", COMPLETED)]),
        ph("Verification", &[("Run checks", IN_PROGRESS)]),
    ];
    assert_eq!(
        match_phase(
            &phases,
            "Verificatio",
            MatchOptions {
                near: false,
                near_open_only: false
            }
        ),
        PhaseMatch::Missing {
            suggestion: Some("Verification".into()),
        }
    );
    let TodoResolved::Refused { reason, recovery } =
        resolve_todo_call(&json!({"op": "rm", "phase": "Verificatio"}), &phases)
    else {
        panic!("expected refused");
    };
    assert!(
        reason.contains("Phase \"Verificatio\" not found. Did you mean \"Verification\"?"),
        "{reason}"
    );
    assert_eq!(
        recovery[0].as_str(),
        "{\"op\":\"rm\",\"phase\":\"Verification\"}"
    );

    let phases = list_of(&[
        ("Ship config migration to service 24", IN_PROGRESS),
        ("Write release notes", PENDING),
    ]);
    let TodoResolved::Refused { reason, recovery } = resolve_todo_call(
        &json!({"op": "rm", "task": "Ship config migration to service 25"}),
        &phases,
    ) else {
        panic!("expected refused");
    };
    assert!(
        reason.contains(
            "Task \"Ship config migration to service 25\" not found. Did you mean \"Ship config migration to service 24\"?"
        ),
        "{reason}"
    );
    assert_eq!(
        recovery[0].as_str(),
        "{\"op\":\"rm\",\"task\":\"Ship config migration to service 24\"}"
    );
}

/// The rows below differ from senpi on purpose (TODO-UNREADABLE-TARGET in docs/divergences.md): each of these calls
/// removed the list, closed the current task or dropped tasks without a word.
#[test]
fn an_unreadable_or_missing_target_never_falls_back_to_the_whole_list_or_the_current_task() {
    for args in [
        json!({"op": "rm", "task": 1}),
        json!({"op": "rm", "task": {"id": 1}}),
        json!({"op": "rm", "task": 1, "phase": "P1"}),
        json!({"op": "rm", "task": [""]}),
        json!({"op": "rm", "items": 3}),
        json!({"op": "rm", "list": "not json"}),
        json!({"op": "rm", "list": [{"phase": "P2", "items": []}]}),
        json!({"op": "rm", "init": ["Deploy API"], "append": ["Write docs"]}),
        json!({"op": "done", "task": 2}),
        json!({"op": "drop", "task": {"id": 2}}),
        json!({"op": "done", "list": "not json"}),
        json!({"op": "start", "task": true}),
        json!({"op": "rm!", "list": []}),
        json!({"op": "drop!", "list": [], "task": "", "phase": "", "items": []}),
        json!({"op": "done!", "list": [{"phase": "P1", "items": []}]}),
        json!({"list": [{"phase": "P1", "items": []}], "items": ["Follow up"]}),
        json!({"list": [], "items": ["Deploy API"]}),
        json!({"op": "init", "items": ["A"], "init": [{"phase": "P1", "items": ["B"]}]}),
        json!({
            "op": "append",
            "list": [{"phase": "P1", "items": ["A"]}],
            "items": [{"phase": "P2", "items": ["B"]}],
        }),
    ] {
        let TodoResolved::Refused { reason, recovery } = resolve_todo_call(&args, &open_list())
        else {
            panic!("{args} must be refused");
        };
        assert!(!reason.is_empty() && !recovery.is_empty(), "{args}");
    }
    assert!(matches!(
        resolve_todo_call(&json!({"op": "rm", "task": 1}), &open_list()),
        TodoResolved::Refused { reason, .. } if reason.contains("must hold task text")
    ));
}

#[test]
fn a_target_field_without_a_task_is_refused_before_any_fallback() {
    let view = r#"{"op":"view"}"#.to_owned();
    let rm_all = r#"{"op":"rm"}"#.to_owned();
    for args in [
        json!({"op": "rm", "items": [{"phase": "P2", "items": []}]}),
        json!({"op": "rm", "items": {"phase": "P2"}}),
        json!({"op": "rm", "append": [{"phase": "P2", "items": []}]}),
        json!({"op": "rm", "append": [{"phase": "P2"}]}),
        json!({"op": "rm", "init": {"phase": "P2", "items": [""]}}),
        json!({"op": "rm", "phase": "P1", "items": [{"phase": "P2", "items": []}]}),
        json!({"op": "rm", "items": [""]}),
        json!({"op": "rm", "items": ""}),
        json!({"op": "rm", "items": {"content": ""}}),
        json!({"op": "rm", "list": ""}),
        json!({"op": "rm", "init": [""]}),
        json!({"op": "rm", "append": ""}),
        json!({"op": "rm", "task": {"content": ""}}),
        json!({"op": "rm", "task": [{"content": ""}]}),
    ] {
        let TodoResolved::Refused { recovery, .. } = resolve_todo_call(&args, &open_list()) else {
            panic!("{args} must be refused");
        };
        assert_eq!(recovery, vec![view.clone(), rm_all.clone()], "{args}");
    }
    for args in [
        json!({"op": "done", "list": [{"phase": "P2", "items": []}]}),
        json!({"op": "done", "items": [{"phase": "P2", "items": []}]}),
        json!({"op": "done", "append": [{"phase": "P2"}]}),
        json!({"op": "done", "phase": "P1", "items": [{"phase": "P2", "items": []}]}),
        json!({"op": "drop", "items": [{"phase": "P2"}]}),
        json!({"op": "drop", "init": {"phase": "P2"}}),
        json!({"op": "init", "list": [], "items": [{"phase": "P2", "items": []}]}),
        json!({"op": "init", "list": [], "init": [{"phase": "P2"}]}),
        json!({"op": "init", "list": [], "append": [{"phase": "P2"}]}),
    ] {
        let TodoResolved::Refused { recovery, .. } = resolve_todo_call(&args, &open_list()) else {
            panic!("{args} must be refused");
        };
        assert_eq!(recovery, vec![view.clone()], "{args}");
    }
}

#[test]
fn padding_and_named_targets_still_run_beside_unfilled_fields() {
    for args in [
        json!({"op": "rm", "items": [], "init": []}),
        json!({"op": "rm", "task": "", "phase": "", "items": [""], "list": ""}),
    ] {
        let TodoResolved::Ran { phases, .. } = resolve_todo_call(&args, &open_list()) else {
            panic!("{args} clears the list");
        };
        assert!(phases.iter().all(|phase| phase.tasks.is_empty()), "{args}");
    }
    let TodoResolved::Ran { phases, .. } = resolve_todo_call(
        &json!({"op": "rm", "items": ["Ship release"], "list": [{"phase": "P2", "items": []}]}),
        &open_list(),
    ) else {
        panic!("the named task is removed");
    };
    assert_eq!(phases, vec![open_list().remove(0), ph("P2", &[])]);
}

#[test]
fn an_empty_list_beside_an_omitted_op_is_padding() {
    for args in [
        json!({"list": []}),
        json!({"list": [], "items": [], "task": "", "phase": ""}),
    ] {
        let TodoResolved::Ran { op, phases, .. } = resolve_todo_call(&args, &open_list()) else {
            panic!("{args} views the list");
        };
        assert_eq!((op, phases), (TodoOperation::View, open_list()), "{args}");
    }
    let TodoResolved::Ran { op, phases, .. } = resolve_todo_call(
        &json!({"list": [], "items": ["Follow up"], "phase": "P2"}),
        &open_list(),
    ) else {
        panic!("new items are appended");
    };
    assert_eq!(op, TodoOperation::Append);
    assert_eq!(
        phases[1],
        ph("P2", &[("Ship release", PENDING), ("Follow up", PENDING)])
    );
    assert_eq!(phases[0], open_list()[0]);
}

#[test]
fn a_near_match_needs_its_margin_over_every_other_task() {
    let phases = list_of(&[
        ("Deploy service 24", IN_PROGRESS),
        ("Deploy service 35", PENDING),
    ]);
    let query = "Deploy service 25";
    assert!(similarity("Deploy service 24", query) >= 0.9);
    let runner_up = similarity("Deploy service 35", query);
    assert!((0.7..0.9).contains(&runner_up), "{runner_up}");
    assert_eq!(
        match_task(
            &phases,
            query,
            MatchOptions {
                near: true,
                near_open_only: false
            }
        ),
        TaskMatch::AmbiguousNear {
            candidates: vec!["Deploy service 24".into(), "Deploy service 35".into()],
        }
    );
}

#[test]
fn json_text_in_items_is_noted_and_default_names_avoid_promoted_phases() {
    let TodoResolved::Ran { notes, phases, .. } = resolve_todo_call(
        &json!({"op": "append", "items": "[\"Follow up\"]"}),
        &open_list(),
    ) else {
        panic!("a JSON array of tasks is read");
    };
    assert_eq!(phases[0].tasks[2].content, "Follow up");
    assert!(
        notes.contains(&"**DECODED JSON \"items\" STRING AS AN ARRAY.**".to_owned()),
        "{notes:?}"
    );

    let TodoResolved::Ran { phases, .. } = resolve_todo_call(
        &json!({"op": "init", "list": [
            {"items": ["A"]},
            {"phase": "Outer", "items": [{"phase": "Tasks", "items": ["B"]}]},
        ]}),
        &empty_list(),
    ) else {
        panic!("nested phases are promoted");
    };
    assert_eq!(
        phases,
        vec![
            ph("Tasks 2", &[("A", IN_PROGRESS)]),
            ph("Tasks", &[("B", PENDING)]),
        ]
    );
}
