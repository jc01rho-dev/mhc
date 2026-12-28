use tree_sitter::Node;

/// The outcome of erasing TypeScript syntax from a cell. `Erased` code has every type-only token replaced by
/// spaces (line breaks kept), so each remaining token sits at its original line and column and diagnostics point
/// at the submitted text. `Unsupported` names a construct that generates runtime code (enum, namespace, parameter
/// property, `import =`, `export =`) and so cannot be erased.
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

/// Source bytes to replace by spaces. A `statement` starts with `;`, so ASI cannot merge the lines around it.
struct Blank {
    start: usize,
    end: usize,
    statement: bool,
}

impl Blank {
    fn tokens(node: Node<'_>) -> Self {
        Self::range(node.start_byte(), node.end_byte())
    }
    fn statement(node: Node<'_>) -> Self {
        Self {
            statement: true,
            ..Self::tokens(node)
        }
    }
    fn range(start: usize, end: usize) -> Self {
        Self {
            start,
            end,
            statement: false,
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
    let Some(tree) = parser.parse(code, None) else {
        return TypeErasure::Invalid;
    };
    if tree.root_node().has_error() {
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
        "import_statement" if token("type").is_some() => {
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
            blanks.push(Blank::range(
                node.start_byte(),
                comma_end(code, node.end_byte()),
            ));
            Visit::Done
        }
        "export_statement" if token("=").is_some() => Visit::Unsupported("export ="),
        "export_statement" if token("type").is_some() || exports_only_types(node, &children) => {
            blanks.push(Blank::statement(node));
            Visit::Done
        }
        "as_expression" | "satisfies_expression" | "non_null_expression" => {
            let Some(expression) = children.first().copied() else {
                return Visit::Children;
            };
            blanks.push(Blank {
                start: expression.end_byte(),
                end: node.end_byte(),
                statement: node.kind() != "non_null_expression"
                    && ends_statement(code, node.end_byte()),
            });
            Visit::Only(expression)
        }
        "type_assertion" => {
            let Some(expression) = children.last().copied() else {
                return Visit::Children;
            };
            blanks.push(Blank::range(node.start_byte(), expression.start_byte()));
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
                blanks.push(Blank::range(
                    node.start_byte(),
                    comma_end(code, node.end_byte()),
                ));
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
                    blanks.push(Blank {
                        statement: child.start_byte() == node.start_byte(),
                        ..Blank::tokens(*child)
                    });
                }
            }
            Visit::Children
        }
        "binary_expression" => {
            blanks.extend(tag_type_arguments(node));
            Visit::Children
        }
        _ => Visit::Children,
    }
}

fn is_modifier(node: Node<'_>) -> bool {
    matches!(node.kind(), "accessibility_modifier" | "override_modifier")
}

fn exports_only_types(node: Node<'_>, children: &[Node<'_>]) -> bool {
    !children.iter().any(|child| child.kind() == "default")
        && node
            .child_by_field_name("declaration")
            .is_some_and(|declaration| {
                matches!(
                    declaration.kind(),
                    "type_alias_declaration" | "interface_declaration" | "ambient_declaration"
                )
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
fn tag_type_arguments(node: Node<'_>) -> Option<Blank> {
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
            return Some(Blank::range(start, end));
        }
        scope = scope
            .parent()
            .filter(|parent| is_binary(*parent, &["|", "&"]))?;
    }
}

/// True when a type that ends at `end` also ends its statement, although the erased text would go on: TypeScript
/// starts a new statement at `(` or `[` on the next line, JavaScript would call or index the expression.
fn ends_statement(code: &str, end: usize) -> bool {
    let rest = &code[end..];
    let next = rest.trim_start();
    next.starts_with(['(', '[']) && rest[..rest.len() - next.len()].contains(is_line_terminator)
}

fn comma_end(code: &str, end: usize) -> usize {
    let next = code[end..].trim_start();
    if next.starts_with(',') {
        code.len() - next.len() + 1
    } else {
        end
    }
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
        let mut fill = if blank.statement { ';' } else { ' ' };
        for character in code[start..blank.end].chars() {
            if is_line_terminator(character) {
                output.push(character);
                continue;
            }
            for _ in 0..character.len_utf16() {
                output.push(fill);
                fill = ' ';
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
