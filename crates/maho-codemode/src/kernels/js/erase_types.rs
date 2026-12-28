use tree_sitter::Node;

/// Erasure preserves the line and UTF-16 column of every surviving token, using spaces or ASI guards
/// in place of type syntax. `Unsupported` names a construct the cell cannot safely erase.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TypeErasure {
    Erased(String),
    Unsupported {
        construct: &'static str,
        line: usize,
        column: usize,
    },
    Invalid,
}

/// Source bytes to blank, optionally starting with a guard against automatic semicolon insertion.
struct Blank {
    start: usize,
    end: usize,
    prefix: &'static str,
}

impl Blank {
    fn tokens(node: Node<'_>) -> Self {
        Self::range(node.start_byte(), node.end_byte())
    }
    fn statement(node: Node<'_>) -> Self {
        Self {
            prefix: ";",
            ..Self::tokens(node)
        }
    }
    fn range(start: usize, end: usize) -> Self {
        Self {
            start,
            end,
            prefix: "",
        }
    }
}

/// Which part of a visited node still needs a visit.
enum Visit<'tree> {
    Children,
    Only(Node<'tree>),
    Done,
    Unsupported(&'static str),
}

pub fn erase_typescript(code: &str) -> TypeErasure {
    let mut parser = tree_sitter::Parser::new();
    parser
        .set_language(&tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into())
        .expect("TypeScript grammar");
    let Some(mut tree) = parser.parse(code, None) else {
        return TypeErasure::Invalid;
    };
    // TypeScript allows no line break before the `[` of an array or indexed access type; the grammar does, so
    // `x as T` swallows an array that starts the next statement. Parse again with that statement boundary.
    let mut probe = code.as_bytes().to_vec();
    loop {
        let boundaries = postfix_types_over_a_line_break(code, &probe, tree.root_node());
        if boundaries.is_empty() {
            break;
        }
        for (start, end) in boundaries {
            probe[start..end].fill(b' ');
            probe[start] = b';';
        }
        let Some(reparsed) = parser.parse(&probe, None) else {
            return TypeErasure::Invalid;
        };
        tree = reparsed;
    }
    if tree.root_node().has_error() {
        // The grammar has no rule for `export { type as value }`, which exports a value named `type`.
        let root = tree.root_node();
        let broken_clause = root.named_children(&mut root.walk()).find(|node| {
            node.kind() == "export_statement"
                && node
                    .named_children(&mut node.walk())
                    .any(|child| child.kind() == "export_clause" && child.has_error())
        });
        return broken_clause.map_or(TypeErasure::Invalid, |export| {
            let (line, column) = line_column(code, export.start_byte());
            TypeErasure::Unsupported {
                construct: "value export",
                line,
                column,
            }
        });
    }
    if contains_flow_type(tree.root_node()) {
        return TypeErasure::Invalid;
    }
    let mut blanks = Vec::new();
    let mut stack = vec![tree.root_node()];
    while let Some(node) = stack.pop() {
        match erase_node(code, node, &mut blanks) {
            Visit::Children => {
                let mut cursor = node.walk();
                let children: Vec<_> = node.named_children(&mut cursor).collect();
                stack.extend(children.into_iter().rev());
            }
            Visit::Only(child) => stack.push(child),
            Visit::Done => {}
            Visit::Unsupported(construct) => {
                let (line, column) = line_column(code, node.start_byte());
                return TypeErasure::Unsupported {
                    construct,
                    line,
                    column,
                };
            }
        }
    }
    TypeErasure::Erased(apply_blanks(code, blanks))
}

/// The gaps between a type and a `[` on a later line that the grammar joined to it.
fn postfix_types_over_a_line_break(
    code: &str,
    probe: &[u8],
    root: Node<'_>,
) -> Vec<(usize, usize)> {
    let mut boundaries = Vec::new();
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if matches!(node.kind(), "lookup_type" | "array_type")
            && let Some(base) = node.named_child(0)
            && let Some(bracket) = next_syntax_sibling(base)
            && bracket.kind() == "["
            && probe[base.end_byte()] != b';'
            && code[base.end_byte()..bracket.start_byte()].contains(is_line_terminator)
        {
            boundaries.push((base.end_byte(), bracket.start_byte()));
        }
        stack.extend(node.named_children(&mut node.walk()));
    }
    boundaries
}

// The grammar also accepts Flow. Inspect descendants before a whole annotation or declaration is erased.
fn contains_flow_type(root: Node<'_>) -> bool {
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if matches!(node.kind(), "existential_type" | "flow_maybe_type") {
            return true;
        }
        stack.extend(node.named_children(&mut node.walk()));
    }
    false
}

fn only_type_specifiers(clause: Node<'_>) -> bool {
    let mut found = false;
    for child in clause
        .named_children(&mut clause.walk())
        .filter(|child| !child.is_extra())
    {
        let type_only = match child.kind() {
            "named_imports" => only_type_specifiers(child),
            "import_specifier" | "export_specifier" => child
                .children(&mut child.walk())
                .any(|token| !token.is_named() && token.kind() == "type"),
            _ => false,
        };
        if !type_only {
            return false;
        }
        found = true;
    }
    found
}

fn erase_node<'tree>(code: &str, node: Node<'tree>, blanks: &mut Vec<Blank>) -> Visit<'tree> {
    let mut cursor = node.walk();
    let children: Vec<Node<'tree>> = node.children(&mut cursor).collect();
    let token = |kind: &str| {
        children
            .iter()
            .copied()
            .find(|child| !child.is_named() && child.kind() == kind)
    };
    match node.kind() {
        "ambient_declaration"
        | "type_alias_declaration"
        | "interface_declaration"
        | "function_signature"
        | "method_signature"
        | "abstract_method_signature"
        | "index_signature" => {
            blanks.push(Blank::statement(node));
            Visit::Done
        }
        "type_annotation"
        | "type_predicate_annotation"
        | "asserts_annotation"
        | "type_parameters"
        | "type_arguments"
        | "implements_clause" => {
            blanks.push(Blank::tokens(node));
            Visit::Done
        }
        "enum_declaration" => Visit::Unsupported("enum"),
        "internal_module" | "module" => Visit::Unsupported("namespace"),
        "import_alias" => Visit::Unsupported("import = require()"),
        "import_statement"
            if token("type").is_some()
                || children.iter().any(|child| {
                    child.kind() == "import_clause" && only_type_specifiers(*child)
                }) =>
        {
            blanks.push(Blank::statement(node));
            Visit::Done
        }
        "import_statement"
            if children
                .iter()
                .any(|child| child.kind() == "import_require_clause") =>
        {
            Visit::Unsupported("import = require()")
        }
        "import_specifier" if token("type").is_some() => {
            blanks.push(list_item(node));
            Visit::Done
        }
        "export_statement" if token("=").is_some() => Visit::Unsupported("export ="),
        "export_statement" if token("type").is_some() || exports_only_types(&children) => {
            blanks.push(Blank::statement(node));
            Visit::Done
        }
        "export_statement" => Visit::Unsupported("value export"),
        "as_expression" | "satisfies_expression" | "non_null_expression" => {
            let Some(expression) = children.first().copied() else {
                return Visit::Children;
            };
            let mut blank = Blank::range(expression.end_byte(), node.end_byte());
            if node.kind() != "non_null_expression" && ends_statement(code, node) {
                blank.prefix = ";";
            }
            blanks.push(blank);
            Visit::Only(expression)
        }
        "type_assertion" => {
            let Some(expression) = children.last().copied() else {
                return Visit::Children;
            };
            let mut blank = Blank::range(node.start_byte(), expression.start_byte());
            if code[blank.start..blank.end].contains(is_line_terminator) {
                match assertion_predecessor(node) {
                    // Both take a full Expression. A discarded +0 keeps it on the keyword's line
                    // even in `return<T>`, without moving the operand or adding a closing token.
                    Some("return" | "throw") => blank.prefix = "+0,",
                    // A comma would be outside the yielded AssignmentExpression.
                    Some("yield") => return Visit::Unsupported("multiline assertion after yield"),
                    _ => {}
                }
            }
            blanks.push(blank);
            Visit::Only(expression)
        }
        "required_parameter" | "optional_parameter" => {
            if token("readonly").is_some() || children.iter().any(|child| is_modifier(*child)) {
                return Visit::Unsupported("constructor parameter property");
            }
            if node
                .child_by_field_name("pattern")
                .is_some_and(|pattern| pattern.kind() == "this")
            {
                blanks.push(list_item(node));
                return Visit::Done;
            }
            blanks.extend(token("?").map(Blank::tokens));
            Visit::Children
        }
        "variable_declarator" => {
            blanks.extend(token("!").map(Blank::tokens));
            Visit::Children
        }
        "abstract_class_declaration" => {
            blanks.extend(token("abstract").map(Blank::tokens));
            Visit::Children
        }
        "public_field_definition" if token("declare").is_some() || token("abstract").is_some() => {
            blanks.push(Blank::statement(node));
            Visit::Done
        }
        "public_field_definition" | "method_definition" => {
            for child in &children {
                let marker = !child.is_named() && matches!(child.kind(), "?" | "!" | "readonly");
                if marker || is_modifier(*child) {
                    // `;` in front of a member keeps `private [key]` from joining the field above it.
                    blanks.push(if child.start_byte() == node.start_byte() {
                        Blank::statement(*child)
                    } else {
                        Blank::tokens(*child)
                    });
                }
            }
            Visit::Children
        }
        "binary_expression" => {
            blanks.extend(tag_type_arguments(code, node));
            Visit::Children
        }
        _ => Visit::Children,
    }
}

fn is_modifier(node: Node<'_>) -> bool {
    matches!(node.kind(), "accessibility_modifier" | "override_modifier")
}

fn exports_only_types(children: &[Node<'_>]) -> bool {
    children.iter().any(|child| match child.kind() {
        "export_clause" => only_type_specifiers(*child),
        "type_alias_declaration"
        | "interface_declaration"
        | "ambient_declaration"
        | "function_signature" => true,
        _ => false,
    })
}

fn is_binary(node: Node<'_>, operators: &[&str]) -> bool {
    node.kind() == "binary_expression"
        && node
            .child_by_field_name("operator")
            .is_some_and(|operator| operators.contains(&operator.kind()))
}

/// The type arguments of a tagged template. The grammar reads ``tag<A | B>`x` `` as comparisons, while TypeScript
/// always reads it as a tag with type arguments; a cell that is valid JavaScript never gets here.
fn tag_type_arguments(code: &str, node: Node<'_>) -> Option<Blank> {
    if !is_binary(node, &[">"]) || node.child_by_field_name("right")?.kind() != "template_string" {
        return None;
    }
    let end = node.child_by_field_name("operator")?.end_byte();
    let mut scope = node;
    loop {
        let mut left = scope.child_by_field_name("left")?;
        while is_binary(left, &["|", "&"]) {
            left = left.child_by_field_name("left")?;
        }
        if is_binary(left, &["<"]) {
            let start = left.child_by_field_name("operator")?.start_byte();
            // Parse in a type position: `n < 1 + 2 > ` followed by a template is still a comparison.
            const PREFIX: &str = "type T = Tag";
            let probe = format!("{PREFIX}{}", &code[start..end]);
            let mut parser = tree_sitter::Parser::new();
            parser
                .set_language(&tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into())
                .expect("TypeScript grammar");
            let tree = parser.parse(&probe, None)?;
            let root = tree.root_node();
            let args = root.named_descendant_for_byte_range(PREFIX.len(), probe.len())?;
            return (!root.has_error()
                && args.kind() == "type_arguments"
                && args.byte_range() == (PREFIX.len()..probe.len())
                && !contains_flow_type(args))
            .then(|| Blank::range(start, end));
        }
        scope = scope
            .parent()
            .filter(|parent| is_binary(*parent, &["|", "&"]))?;
    }
}

// An assertion can start a larger expression, e.g. `throw <T>\n x + y`.
fn assertion_predecessor(mut node: Node<'_>) -> Option<&'static str> {
    loop {
        let parent = node.parent()?;
        if parent.kind() != "type_assertion"
            && let Some(previous) = std::iter::successors(node.prev_sibling(), |s| s.prev_sibling())
                .find(|s| !s.is_extra())
        {
            return Some(previous.kind());
        }
        node = parent;
    }
}

fn next_syntax_sibling(node: Node<'_>) -> Option<Node<'_>> {
    std::iter::successors(node.next_sibling(), |s| s.next_sibling()).find(|s| !s.is_extra())
}

// Find the next token even when the grammar attaches a call to the assertion. Include line
// terminators inside intervening comments when deciding whether TypeScript starts a new statement.
fn ends_statement(code: &str, node: Node<'_>) -> bool {
    std::iter::successors(Some(node), |n| n.parent())
        .find_map(next_syntax_sibling)
        .is_some_and(|next| {
            // A `;` that is not in the source is the boundary `erase_typescript` parsed with.
            if next.kind() == ";" {
                return code.as_bytes().get(next.start_byte()) != Some(&b';')
                    && next.start_byte() == node.end_byte()
                    && !next.byte_range().is_empty();
            }
            code[next.byte_range()].starts_with(['(', '['])
                && code[node.end_byte()..next.start_byte()].contains(is_line_terminator)
        })
}

fn list_item(node: Node<'_>) -> Blank {
    let end = next_syntax_sibling(node)
        .filter(|next| next.kind() == ",")
        .map_or(node.end_byte(), |comma| comma.end_byte());
    Blank::range(node.start_byte(), end)
}

fn is_line_terminator(character: char) -> bool {
    matches!(character, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}

/// Replaces every range with spaces, one per UTF-16 unit so columns stay put, and keeps its line breaks.
fn apply_blanks(code: &str, mut blanks: Vec<Blank>) -> String {
    blanks.sort_by_key(|blank| blank.start);
    let mut output = String::with_capacity(code.len());
    let mut position = 0;
    for blank in blanks {
        if blank.end <= position {
            continue;
        }
        let start = blank.start.max(position);
        output.push_str(&code[position..start]);
        let mut prefix = blank.prefix.chars();
        for character in code[start..blank.end].chars() {
            if is_line_terminator(character) {
                output.push(character);
                continue;
            }
            for _ in 0..character.len_utf16() {
                output.push(prefix.next().unwrap_or(' '));
            }
        }
        position = blank.end;
    }
    output.push_str(&code[position..]);
    output
}

fn line_column(code: &str, offset: usize) -> (usize, usize) {
    let lines = crate::tool::js_cell_parse_message::split_js_lines(&code[..offset]);
    let column = lines.last().map_or(0, |line| line.encode_utf16().count());
    (lines.len(), column + 1)
}
