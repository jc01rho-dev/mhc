//! Port of senpi packages/ai/src/utils/tool-schema-compat.ts.
//!
//! JS object key order matters for request bytes: `delete` keeps the remaining order
//! (`shift_remove`) and assignment to an existing key keeps its position.

use serde_json::{Map, Value};

pub use crate::types::ToolSchemaFlavor;

const COMBINER_KEYS: [&str; 3] = ["anyOf", "oneOf", "allOf"];
const SCHEMA_MAP_KEYS: [&str; 4] = ["properties", "patternProperties", "$defs", "definitions"];
const SCHEMA_SINGLE_KEYS: [&str; 8] = [
    "items",
    "additionalProperties",
    "contains",
    "propertyNames",
    "if",
    "then",
    "else",
    "not",
];

fn is_scalar_type(value: &Value) -> Option<&str> {
    value
        .as_str()
        .filter(|t| matches!(*t, "string" | "number" | "integer" | "boolean"))
}

fn has_combiner(node: &Map<String, Value>) -> bool {
    COMBINER_KEYS
        .iter()
        .any(|key| node.get(*key).is_some_and(Value::is_array))
}

fn move_type_into_combiner_branches(node: &mut Map<String, Value>) {
    let Some(parent_type) = node.get("type").cloned() else {
        return;
    };
    for combiner in COMBINER_KEYS {
        if let Some(Value::Array(branches)) = node.get_mut(combiner) {
            for branch in branches {
                if let Value::Object(branch) = branch
                    && !branch.contains_key("type")
                {
                    branch.insert("type".into(), parent_type.clone());
                }
            }
        }
    }
    node.shift_remove("type");
}

fn collapse_const_union(node: &mut Map<String, Value>) {
    let Some(Value::Array(branches)) = node.get("anyOf") else {
        return;
    };
    if branches.len() < 2 || node.contains_key("type") {
        return;
    }
    let mut values = Vec::new();
    let mut shared_type: Option<String> = None;
    for branch in branches {
        let Value::Object(branch) = branch else {
            return;
        };
        if !branch.contains_key("const") || branch.len() != 2 {
            return;
        }
        let Some(branch_type) = branch.get("type").and_then(is_scalar_type) else {
            return;
        };
        match &shared_type {
            None => shared_type = Some(branch_type.to_owned()),
            Some(shared) if shared != branch_type => return,
            Some(_) => {}
        }
        values.push(branch["const"].clone());
    }
    let Some(shared_type) = shared_type.filter(|_| !values.is_empty()) else {
        return;
    };
    node.shift_remove("anyOf");
    node.insert("type".into(), Value::String(shared_type));
    node.insert("enum".into(), Value::Array(values));
}

fn string_items(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn merge_root_object_union(schema: &Map<String, Value>) -> Option<Map<String, Value>> {
    merge_root_object_combiner(schema, None)
}

fn merge_root_object_combiner(
    schema: &Map<String, Value>,
    combiner: Option<&str>,
) -> Option<Map<String, Value>> {
    let selected = combiner.unwrap_or_else(|| {
        if schema.get("anyOf").is_some_and(Value::is_array) {
            "anyOf"
        } else {
            "oneOf"
        }
    });
    let branches = schema.get(selected)?.as_array()?;
    if branches.is_empty()
        || schema.get("properties").is_some_and(|p| !p.is_object())
        || schema.get("required").is_some_and(|r| !r.is_array())
    {
        return None;
    }
    let mut object_branches = Vec::new();
    for branch in branches {
        let Value::Object(branch) = branch else {
            return None;
        };
        if branch.get("type").is_some_and(|t| t != "object")
            || branch.get("properties").is_some_and(|p| !p.is_object())
            || branch.get("required").is_some_and(|r| !r.is_array())
        {
            return None;
        }
        object_branches.push(branch);
    }
    let mut properties = schema
        .get("properties")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    for branch in &object_branches {
        let Some(Value::Object(branch_properties)) = branch.get("properties") else {
            continue;
        };
        for (name, property_schema) in branch_properties {
            let merged = match properties.get(name) {
                Some(existing) if existing != property_schema => Value::Object(Map::from_iter([(
                    (if selected == "allOf" {
                        "allOf"
                    } else {
                        "anyOf"
                    })
                    .to_owned(),
                    Value::Array(vec![existing.clone(), property_schema.clone()]),
                )])),
                _ => property_schema.clone(),
            };
            properties.insert(name.clone(), merged);
        }
    }
    let branch_required: Vec<Vec<String>> = object_branches
        .iter()
        .map(|b| string_items(b.get("required")))
        .collect();
    let mut required: Vec<String> = Vec::new();
    let mut push_unique = |name: String| {
        if !required.contains(&name) {
            required.push(name);
        }
    };
    string_items(schema.get("required"))
        .into_iter()
        .for_each(&mut push_unique);
    if selected == "allOf" {
        for names in &branch_required {
            names.iter().cloned().for_each(&mut push_unique);
        }
    } else if let Some(first) = branch_required.first() {
        let mut seen = Vec::new();
        for name in first {
            if !seen.contains(name) && branch_required.iter().all(|names| names.contains(name)) {
                seen.push(name.clone());
                push_unique(name.clone());
            }
        }
    }
    let hints: Vec<String> = if selected == "allOf" {
        Vec::new()
    } else {
        object_branches
            .iter()
            .zip(branch_required.iter())
            .enumerate()
            .flat_map(|(index, (branch, names))| {
                let own: Vec<&str> = names
                    .iter()
                    .filter(|name| !required.contains(*name))
                    .map(String::as_str)
                    .collect();
                if own.is_empty() {
                    Vec::new()
                } else {
                    vec![format!(
                        "REQUIRED for {}: {}.",
                        describe_branch(branch, index),
                        own.join(", ")
                    )]
                }
            })
            .collect()
    };
    let merged_description = if hints.is_empty() {
        None
    } else {
        let base = schema
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or_default();
        Some(
            std::iter::once(base)
                .filter(|part| !part.is_empty())
                .chain(hints.iter().map(String::as_str))
                .collect::<Vec<_>>()
                .join(" "),
        )
    };
    let mut result: Map<String, Value> = schema
        .iter()
        .filter(|(k, _)| match combiner {
            Some(key) => k.as_str() != key,
            None => *k != "anyOf" && *k != "oneOf",
        })
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    if let Some(description) = merged_description {
        result.insert("description".into(), Value::String(description));
    }
    result.insert("type".into(), Value::String("object".into()));
    result.insert("properties".into(), Value::Object(properties));
    if !required.is_empty() {
        result.insert(
            "required".into(),
            Value::Array(required.into_iter().map(Value::String).collect()),
        );
    }
    Some(result)
}

fn literal_values(schema: &Value) -> Vec<String> {
    let Some(object) = schema.as_object() else {
        return Vec::new();
    };
    if let Some(value) = object.get("const") {
        return vec![match value {
            Value::String(text) => text.clone(),
            Value::Null => "null".into(),
            Value::Bool(flag) => flag.to_string(),
            Value::Number(number) => number.to_string(),
            _ => "[object Object]".into(),
        }];
    }
    if let Some(Value::Array(values)) = object.get("enum") {
        return values
            .iter()
            .map(|value| match value {
                Value::String(text) => text.clone(),
                _ => value.to_string(),
            })
            .collect();
    }
    let Some(Value::Array(branches)) = object.get("anyOf") else {
        return Vec::new();
    };
    let values: Vec<Vec<String>> = branches.iter().map(literal_values).collect();
    if values.iter().all(|value| value.len() == 1) {
        values.into_iter().flatten().collect()
    } else {
        Vec::new()
    }
}

fn describe_branch(branch: &Map<String, Value>, index: usize) -> String {
    if let Some(Value::Object(properties)) = branch.get("properties") {
        for (name, property) in properties {
            let values = literal_values(property);
            if !values.is_empty() {
                return format!("{name}={}", values.join("|"));
            }
        }
    }
    format!("option {}", index + 1)
}

fn map_children(node: &mut Map<String, Value>, visit: &dyn Fn(Value) -> Value) {
    for key in SCHEMA_SINGLE_KEYS {
        if let Some(child) = node.get_mut(key) {
            *child = visit(child.take());
        }
    }
    for key in SCHEMA_MAP_KEYS {
        if let Some(Value::Object(map)) = node.get_mut(key) {
            for child in map.values_mut() {
                *child = visit(child.take());
            }
        }
    }
}

fn normalize_node(node: Value, is_root: bool) -> Value {
    let mut node = match node {
        Value::Array(items) => {
            return Value::Array(
                items
                    .into_iter()
                    .map(|child| normalize_node(child, false))
                    .collect(),
            );
        }
        Value::Object(node) => node,
        other => return other,
    };
    node.shift_remove("optional");
    if has_combiner(&node) && !is_root {
        move_type_into_combiner_branches(&mut node);
    }
    for combiner in COMBINER_KEYS {
        if let Some(Value::Array(branches)) = node.get_mut(combiner) {
            let taken = std::mem::take(branches);
            *branches = taken
                .into_iter()
                .map(|b| normalize_node(b, false))
                .collect();
        }
    }
    if node.get("anyOf").is_some_and(Value::is_array) {
        collapse_const_union(&mut node);
    }
    map_children(&mut node, &|child| normalize_node(child, false));
    Value::Object(node)
}

fn ensure_root_object_schema(schema: Map<String, Value>) -> Map<String, Value> {
    if let Some(merged) = merge_root_object_union(&schema) {
        return merged;
    }
    if schema.contains_key("type") {
        return schema;
    }
    let mut schema = schema;
    schema.insert("type".into(), Value::String("object".into()));
    schema
}

pub fn normalize_tool_parameters_for_openai_compat(
    schema: &Map<String, Value>,
) -> Map<String, Value> {
    match normalize_node(Value::Object(schema.clone()), true) {
        Value::Object(normalized) => ensure_root_object_schema(normalized),
        _ => unreachable!("an object normalizes to an object"),
    }
}

pub fn normalize_tool_parameters_for_moonshot(schema: &Map<String, Value>) -> Map<String, Value> {
    match strip_moonshot_annotations(Value::Object(normalize_tool_parameters_for_openai_compat(
        schema,
    ))) {
        Value::Object(stripped) => stripped,
        _ => unreachable!("an object strips to an object"),
    }
}

pub fn resolve_root_object_schema(schema: &Map<String, Value>) -> Map<String, Value> {
    merge_root_object_union(schema).unwrap_or_else(|| schema.clone())
}

/// Tool arguments are always a JSON object, so a root branch that cannot be one (`false`,
/// `{ type: "null" }`, a scalar type) never matches a call: it is dropped so the object branches
/// still merge, and a combiner left with no branch is removed. A `true` branch accepts anything,
/// so it becomes the empty object schema.
pub fn normalize_tool_parameters_for_object_root(
    schema: &Map<String, Value>,
) -> Map<String, Value> {
    let mut normalized = schema.clone();
    // A root that admits an object through a type list is that object for a tool call: arguments
    // are always a JSON object, so other listed types never match. Project before any merge,
    // because merge_root_object_combiner only accepts an object or untyped branch. Nested schemas
    // keep their type lists.
    if let Some(Value::Array(types)) = normalized.get("type")
        && types.iter().any(|value| value.as_str() == Some("object"))
    {
        normalized.insert("type".into(), Value::String("object".into()));
    }
    for combiner in COMBINER_KEYS {
        let mut drop_combiner = false;
        if let Some(Value::Array(branches)) = normalized.get_mut(combiner) {
            let kept = root_combiner_branches(std::mem::take(branches));
            drop_combiner = kept.is_empty();
            *branches = kept
                .into_iter()
                .map(|branch| match branch {
                    Value::Object(object) => {
                        Value::Object(normalize_tool_parameters_for_object_root(&object))
                    }
                    other => other,
                })
                .collect();
        }
        if drop_combiner {
            normalized.shift_remove(combiner);
        }
        if let Some(merged) = merge_root_object_combiner(&normalized, Some(combiner)) {
            normalized = merged;
        }
    }
    let mut result = Map::from_iter([("type".into(), Value::String("object".into()))]);
    result.extend(normalized);
    result
}

fn rejects_every_object(branch: &Value) -> bool {
    if branch.as_bool() == Some(false) {
        return true;
    }
    let Some(object) = branch.as_object() else {
        return false;
    };
    match object.get("type") {
        Some(Value::String(kind)) => kind != "object",
        Some(Value::Array(types)) => {
            !types.is_empty() && !types.iter().any(|value| value.as_str() == Some("object"))
        }
        _ => false,
    }
}

fn root_combiner_branches(branches: Vec<Value>) -> Vec<Value> {
    branches
        .into_iter()
        .filter_map(|branch| {
            if branch == Value::Bool(true) {
                Some(Value::Object(Map::new()))
            } else if rejects_every_object(&branch) {
                None
            } else {
                Some(branch)
            }
        })
        .collect()
}

fn strip_moonshot_annotations(node: Value) -> Value {
    let mut node = match node {
        Value::Array(items) => {
            return Value::Array(items.into_iter().map(strip_moonshot_annotations).collect());
        }
        Value::Object(node) => node,
        other => return other,
    };
    for key in [
        "format",
        "examples",
        "readOnly",
        "writeOnly",
        "deprecated",
        "$schema",
        "$id",
    ] {
        node.shift_remove(key);
    }
    for combiner in COMBINER_KEYS {
        if let Some(Value::Array(branches)) = node.get_mut(combiner) {
            let taken = std::mem::take(branches);
            *branches = taken.into_iter().map(strip_moonshot_annotations).collect();
        }
    }
    map_children(&mut node, &strip_moonshot_annotations);
    Value::Object(node)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn obj(value: Value) -> Map<String, Value> {
        value.as_object().cloned().expect("object")
    }

    #[test]
    fn normalizes_nested_combiners_and_const_unions() {
        let schema = obj(json!({
            "type": "object",
            "properties": {
                "mode": {"anyOf": [{"type": "string", "const": "a"}, {"type": "string", "const": "b"}], "optional": true},
                "value": {"type": "string", "anyOf": [{"minLength": 1}, {"type": "number"}]}
            }
        }));
        let normalized = normalize_tool_parameters_for_openai_compat(&schema);
        assert_eq!(
            Value::Object(normalized),
            json!({"type": "object", "properties": {
                "mode": {"type": "string", "enum": ["a", "b"]},
                "value": {"anyOf": [{"minLength": 1, "type": "string"}, {"type": "number"}]}
            }})
        );
        assert_eq!(
            normalize_tool_parameters_for_openai_compat(&obj(json!({"properties": {}}))),
            obj(json!({"properties": {}, "type": "object"}))
        );
    }

    #[test]
    fn merges_root_object_unions() {
        let schema = obj(json!({
            "description": "d",
            "anyOf": [
                {"type": "object", "properties": {"a": {"type": "string"}, "b": {"type": "number"}}, "required": ["a", "b"]},
                {"properties": {"a": {"type": "string"}, "b": {"type": "string"}}, "required": ["a"]}
            ]
        }));
        assert_eq!(
            Value::Object(resolve_root_object_schema(&schema)),
            json!({"description": "d REQUIRED for option 1: b.", "type": "object", "properties": {
                "a": {"type": "string"}, "b": {"anyOf": [{"type": "number"}, {"type": "string"}]}
            }, "required": ["a"]})
        );
        let mixed = obj(json!({"anyOf": [{"type": "string"}, {"type": "object"}]}));
        assert_eq!(resolve_root_object_schema(&mixed), mixed);
        let mut expected = mixed.clone();
        expected.insert("type".into(), Value::String("object".into()));
        assert_eq!(
            normalize_tool_parameters_for_openai_compat(&mixed),
            expected
        );
    }

    #[test]
    fn branch_only_required_fields_survive_as_description_hints() {
        let schema = obj(json!({
            "description": "Run code or control cells.",
            "properties": {"action": {"type": "string"}},
            "anyOf": [
                {"type": "object", "properties": {
                    "action": {"type": "string", "const": "run"},
                    "language": {"type": "string"},
                    "code": {"type": "string"}
                }, "required": ["language", "code"]},
                {"type": "object", "properties": {"action": {"type": "string", "const": "list"}}},
                {"type": "object", "properties": {
                    "action": {"anyOf": [
                        {"type": "string", "const": "peek"},
                        {"type": "string", "const": "stop"}
                    ]},
                    "cell_id": {"type": "string"}
                }, "required": ["action", "cell_id"]}
            ]
        }));
        let normalized = normalize_tool_parameters_for_openai_compat(&schema);
        assert!(normalized.get("required").is_none_or(Value::is_null));
        let description = normalized["description"].as_str().expect("description");
        assert!(description.contains("Run code or control cells."));
        assert!(description.contains("REQUIRED for action=run: language, code."));
        assert!(description.contains("REQUIRED for action=peek|stop: action, cell_id."));
        assert!(!description.contains("action=list"));
    }

    #[test]
    fn bedrock_flattens_intersections_and_preserves_all_required_names() {
        let schema = obj(
            json!({"required":["root"],"properties":{"root":{"type":"string"}},"allOf":[
                {"properties":{"a":{"type":"string"}},"required":["a"]},
                {"anyOf":[{"properties":{"b":{"type":"number"}},"required":["b"]},{"properties":{"b":{"type":"string"}},"required":["b"]}]}
            ]}),
        );
        let normalized = normalize_tool_parameters_for_object_root(&schema);
        assert!(!normalized.contains_key("allOf"));
        assert_eq!(normalized["required"], json!(["root", "a", "b"]));
        assert_eq!(
            normalized["properties"]["b"],
            json!({"anyOf":[{"type":"number"},{"type":"string"}]})
        );
        assert!(schema.contains_key("allOf"));
    }

    #[test]
    fn bedrock_retains_intersection_constraints_on_shared_properties() {
        let schema = obj(json!({"allOf":[
            {"properties":{"value":{"type":"integer","minimum":0}}},
            {"properties":{"value":{"type":"integer","maximum":10}}}
        ]}));
        assert_eq!(
            normalize_tool_parameters_for_object_root(&schema)["properties"]["value"],
            json!({"allOf":[{"type":"integer","minimum":0},{"type":"integer","maximum":10}]})
        );
    }

    #[test]
    fn object_root_prunes_boolean_and_impossible_branches() {
        let open = normalize_tool_parameters_for_object_root(&obj(json!({
            "type": "object",
            "properties": {"code": {"type": "string"}},
            "anyOf": [{"required": ["code"]}, true]
        })));
        assert!(!open.contains_key("anyOf"));
        assert_eq!(open["properties"]["code"]["type"], json!("string"));
        assert!(open.get("required").is_none_or(Value::is_null));

        let closed = normalize_tool_parameters_for_object_root(&obj(json!({
            "type": "object",
            "properties": {"code": {"type": "string"}},
            "anyOf": [{"required": ["code"]}, false]
        })));
        assert!(!closed.contains_key("anyOf"));
        assert_eq!(closed["required"], json!(["code"]));

        for impossible in [
            json!({"type": "string"}),
            json!({"type": "null"}),
            json!({"type": ["array", "number"]}),
        ] {
            let pruned = normalize_tool_parameters_for_object_root(&obj(json!({
                "type": "object",
                "properties": {"code": {"type": "string"}},
                "anyOf": [{"required": ["code"]}, impossible.clone()]
            })));
            assert!(!pruned.contains_key("anyOf"));
            assert_eq!(pruned["required"], json!(["code"]));
            // allOf is an intersection: the impossible branch is dropped too, so the root
            // combiner can still be merged away instead of reaching the wire.
            let intersected = normalize_tool_parameters_for_object_root(&obj(json!({
                "type": "object",
                "properties": {"code": {"type": "string"}},
                "allOf": [{"required": ["code"]}, impossible]
            })));
            assert!(!intersected.contains_key("allOf"));
            assert_eq!(intersected["required"], json!(["code"]));
        }
    }

    #[test]
    fn object_root_projects_object_admitting_type_list_and_keeps_nested_lists() {
        for combiner in ["anyOf", "oneOf", "allOf"] {
            let schema = obj(json!({
                combiner: [{"type": ["object", "null"], "properties": {"path": {"type": "string"}}}]
            }));
            let flattened = normalize_tool_parameters_for_object_root(&schema);
            assert!(!flattened.contains_key(combiner));
            assert_eq!(flattened["type"], json!("object"));
            assert_eq!(flattened["properties"]["path"]["type"], json!("string"));
        }
        let flattened = normalize_tool_parameters_for_object_root(&obj(json!({
            "anyOf": [{
                "type": ["object", "null"],
                "properties": {"options": {"type": ["object", "null"], "properties": {"depth": {"type": "integer"}}}}
            }]
        })));
        assert!(!flattened.contains_key("anyOf"));
        assert_eq!(flattened["type"], json!("object"));
        assert_eq!(
            flattened["properties"]["options"],
            json!({"type": ["object", "null"], "properties": {"depth": {"type": "integer"}}})
        );
    }

    #[test]
    fn object_root_root_level_type_list_projects_to_object() {
        let flattened = normalize_tool_parameters_for_object_root(&obj(json!({
            "type": ["object", "null"],
            "properties": {"path": {"type": "string"}}
        })));
        assert_eq!(flattened["type"], json!("object"));
        assert_eq!(flattened["properties"]["path"]["type"], json!("string"));
    }

    #[test]
    fn object_root_oneof_true_branch_keeps_required_empty() {
        let opened = normalize_tool_parameters_for_object_root(&obj(json!({
            "type": "object",
            "properties": {"code": {"type": "string"}},
            "oneOf": [{"required": ["code"]}, true]
        })));
        assert!(!opened.contains_key("oneOf"));
        assert!(opened.get("required").is_none_or(Value::is_null));
    }

    #[test]
    fn object_root_all_pruned_union_drops_the_combiner_key() {
        let pruned = normalize_tool_parameters_for_object_root(&obj(json!({
            "type": "object",
            "properties": {"code": {"type": "string"}},
            "anyOf": [{"type": "string"}, {"type": "null"}, false]
        })));
        assert!(!pruned.contains_key("anyOf"));
        if let Some(Value::Array(branches)) = pruned.get("anyOf") {
            assert!(!branches.is_empty());
        }
    }

    // Tool arguments are always a JSON object, so a root branch that cannot be one (nullable
    // roots, boolean schemas, scalar types) never matches a call; dropping it lets the object
    // branches merge.
    #[test]
    fn object_root_drops_non_object_branches() {
        for combiner in COMBINER_KEYS {
            let schema = obj(json!({
                combiner: [
                    {"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]},
                    {"type": "null"},
                    true,
                ]
            }));
            let normalized = normalize_tool_parameters_for_object_root(&schema);
            assert!(!normalized.contains_key(combiner), "{combiner}");
            let expected = if combiner == "allOf" {
                json!({"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]})
            } else {
                json!({"type": "object", "properties": {"path": {"type": "string"}},
                    "description": "REQUIRED for option 1: path."})
            };
            assert_eq!(Value::Object(normalized), expected, "{combiner}");
        }
    }

    #[test]
    fn object_root_removes_an_empty_or_all_scalar_union() {
        for branches in [json!([]), json!([{"type": "string"}, {"type": "null"}])] {
            let normalized = normalize_tool_parameters_for_object_root(&obj(json!({
                "properties": {"path": {"type": "string"}},
                "anyOf": branches,
            })));
            assert_eq!(
                Value::Object(normalized),
                json!({"type": "object", "properties": {"path": {"type": "string"}}})
            );
        }
    }

    #[test]
    fn moonshot_strips_annotations() {
        let schema = obj(
            json!({"$schema": "x", "type": "object", "properties": {"u": {"type": "string", "format": "uri", "examples": ["a"], "deprecated": true}}}),
        );
        assert_eq!(
            Value::Object(normalize_tool_parameters_for_moonshot(&schema)),
            json!({"type": "object", "properties": {"u": {"type": "string"}}})
        );
    }
}
