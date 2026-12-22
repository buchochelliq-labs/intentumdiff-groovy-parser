//! Groovy parser plugin — full-parse mode.
//!
//! Handles `.groovy` and `.gradle` files.
//! The plugin parses source with Tree-sitter inside Rust/Wasm.

use intentumdiff_plugin_sdk::{
    cst::CstNode,
    hash::structural_hash_with_memo,
    tree::{SemanticNode, SemanticNodeBuilder},
};

wit_bindgen::generate!({
    path: "wit/plugin.wit",
    world: "parser-plugin",
});

use crate::exports::intentdiff::plugin::parser::ExamplePair;
use crate::exports::intentdiff::plugin::parser::Guest;
use crate::exports::intentdiff::plugin::parser::LanguageInfoRecord;
use crate::exports::intentdiff::plugin::parser::ParserMode;

const PLUGIN_METADATA: &str = include_str!("../plugin_metadata.info");

fn language_info_for(ids: Vec<String>) -> Vec<LanguageInfoRecord> {
    let metadata = intentumdiff_plugin_sdk::metadata::parse_plugin_metadata(PLUGIN_METADATA);
    ids.into_iter()
        .map(|language_id| {
            let info = metadata.language_or_default(&language_id);
            LanguageInfoRecord {
                language_id: info.language_id,
                language_name: info.language_name,
                language_short_name: info.language_short_name,
                monaco_language: info.monaco_language,
                default_filename: info.default_filename,
                language_file_extensions: info.language_file_extensions,
                author: metadata.author().to_string(),
                plugin_version: metadata.plugin_version().to_string(),
                last_updated: metadata.last_updated().to_string(),
            }
        })
        .collect()
}
struct GroovyParser;

const TRIVIA: &[&str] = &["comment", "line_comment", "block_comment", "whitespace"];

const SEMANTIC_TYPES: &[&str] = &[
    // Root
    "compilation_unit",
    "script",
    // Type declarations
    "class_declaration",
    "interface_declaration",
    "enum_declaration",
    "annotation_type_declaration",
    "trait_declaration",
    // Members
    "method_declaration",
    "constructor_declaration",
    "field_declaration",
    "enum_constant",
    // Imports / package
    "import_declaration",
    "package_declaration",
    // Closures
    "closure",
    "lambda_expression",
    // Statements
    "variable_declaration",
    "assignment_expression",
    "expression_statement",
    "if_statement",
    "for_statement",
    "enhanced_for_statement",
    "while_statement",
    "do_while_statement",
    "switch_statement",
    "try_statement",
    "catch_clause",
    "finally_clause",
    "return_statement",
    "throw_statement",
    "assert_statement",
    "break_statement",
    "continue_statement",
    // Expressions
    "method_call",
    "method_invocation",
    "object_creation_expression",
    // Operator-bearing expressions: labelled by their operator token, which is kept as an
    // `operator` leaf child (see `node_to_cst`) so `6 + 2` -> `6 - 2` is not style-only.
    "binary_expression",
    "unary_expression",
    "update_expression",
    "range_expression",
    "operator",
    // Literals. tree-sitter-groovy emits the Java-style numeric kinds and bare
    // `true`/`false`; `integer_literal`/`boolean_literal` are kept for older grammars.
    "string_literal",
    "integer_literal",
    "decimal_integer_literal",
    "hex_integer_literal",
    "octal_integer_literal",
    "binary_integer_literal",
    "decimal_floating_point_literal",
    "hex_floating_point_literal",
    "character_literal",
    "boolean_literal",
    "true",
    "false",
    "null_literal",
    "identifier",
    // Declared types, as the Java parser keeps them: without them `name` -> `String name`
    // changes only a hash, and the review reports nothing.
    "type_identifier",
    "integral_type",
    "floating_point_type",
    "boolean_type",
];

/// Expression kinds whose operator is an ANONYMOUS tree-sitter token. The shared SDK
/// converter keeps named children only, so without this the operator vanished from the
/// projection and from every structural hash (issue #4).
const OPERATOR_KINDS: &[&str] = &[
    "binary_expression",
    "unary_expression",
    "update_expression",
    "range_expression",
    "assignment_expression",
];

/// Anonymous tokens inside an operator-bearing expression that are layout, not operators.
const NON_OPERATOR_TOKENS: &[&str] = &["(", ")", "[", "]", "{", "}", ",", ";"];

fn is_operator_token(parent_kind: &str, child: &tree_sitter::Node<'_>, source: &[u8]) -> bool {
    if child.is_named() || !OPERATOR_KINDS.contains(&parent_kind) {
        return false;
    }
    let text = child.utf8_text(source).unwrap_or("");
    !text.trim().is_empty() && !NON_OPERATOR_TOKENS.contains(&text)
}

/// One kind for every method. The grammar parses `def greet(name) { ... }` as a
/// `function_definition` whose body is a `closure`, but `String greet(String name) { ... }` as a
/// `method_declaration` whose body is a `block`, and which rule a typed method gets depends on
/// what surrounds it. Typing a `def` method then read as a deleted method plus an inserted
/// one. Both are projected as `method_declaration` with a `block` body.
fn projected_kind<'a>(node: tree_sitter::Node<'a>) -> &'a str {
    match node.kind() {
        "function_definition" => "method_declaration",
        "closure"
            if node.parent().is_some_and(|parent| {
                parent.kind() == "function_definition"
                    && parent.child_by_field_name("body") == Some(node)
            }) =>
        {
            "block"
        }
        kind => kind,
    }
}

/// `def` declares no type. Inside a class the grammar reads it as a `type_identifier`, so
/// `def size = 3` -> `int size = 3` was `Update type_identifier('def') -> integral_type('int')`;
/// at the top level it is an anonymous token and never kept. Dropped everywhere, so a declared
/// type added to a `def` declaration is an added type on every form.
fn is_def_keyword(node: &tree_sitter::Node<'_>, source: &[u8]) -> bool {
    node.kind() == "type_identifier" && node.utf8_text(source) == Ok("def")
}

/// Tree-sitter -> CstNode, identical to the SDK's `ts_convert::node_to_cst` (named
/// children, 0-based rows, UTF-8 byte columns, text on leaves and literal kinds) except
/// that operator tokens of `OPERATOR_KINDS` survive as `operator` leaves in source order.
fn node_to_cst(node: tree_sitter::Node<'_>, source: &[u8]) -> CstNode {
    let kind = node.kind();
    if kind == "formal_parameters" && node.has_error() {
        if let Some(rebuilt) = untyped_formal_parameters(node, source) {
            return rebuilt;
        }
    }
    let children: Vec<CstNode> = (0..node.child_count())
        .filter_map(|i| node.child(i))
        .filter_map(|child| {
            if is_def_keyword(&child, source) {
                None
            } else if child.is_named() {
                Some(node_to_cst(child, source))
            } else if is_operator_token(kind, &child, source) {
                Some(CstNode {
                    node_type: "operator".to_string(),
                    named: false,
                    text: Some(child.utf8_text(source).unwrap_or("").to_string()),
                    start_line: child.start_position().row as u32,
                    start_col: child.start_position().column as u32,
                    end_line: child.end_position().row as u32,
                    end_col: child.end_position().column as u32,
                    children: Vec::new(),
                })
            } else {
                None
            }
        })
        .collect();

    let keep_text =
        children.is_empty() || intentumdiff_plugin_sdk::ts_convert::cst_literal_kind(kind);
    let text = if keep_text {
        Some(
            node.utf8_text(source)
                .unwrap_or("")
                .chars()
                .take(4096)
                .collect(),
        )
    } else {
        None
    };

    CstNode {
        node_type: projected_kind(node).to_string(),
        named: node.is_named(),
        text,
        start_line: node.start_position().row as u32,
        start_col: node.start_position().column as u32,
        end_line: node.end_position().row as u32,
        end_col: node.end_position().column as u32,
        children,
    }
}

/// (row, UTF-8 byte column) of byte `offset` in `source`.
fn position_at(source: &[u8], offset: usize) -> (u32, u32) {
    let before = &source[..offset];
    let row = before.iter().filter(|b| **b == b'\n').count();
    let line_start = before
        .iter()
        .rposition(|b| *b == b'\n')
        .map_or(0, |i| i + 1);
    (row as u32, (offset - line_start) as u32)
}

fn leaf(node_type: &str, source: &[u8], start: usize, end: usize) -> CstNode {
    let (start_line, start_col) = position_at(source, start);
    let (end_line, end_col) = position_at(source, end);
    CstNode {
        node_type: node_type.to_string(),
        named: true,
        text: Some(String::from_utf8_lossy(&source[start..end]).into_owned()),
        start_line,
        start_col,
        end_line,
        end_col,
        children: Vec::new(),
    }
}

/// tree-sitter-groovy 0.1.2 cannot parse untyped parameters, idiomatic Groovy: `(a, b)` comes
/// out as ONE `formal_parameter` (type `a`, an ERROR, name `b`) and `(name)` as a bare ERROR,
/// so the first parameter vanished and renames were misreported (core playground sweep).
/// Rebuild the list from its source: split at top-level commas, and per parameter take the last
/// word before any `=` default as the name and the words before it (minus modifiers and
/// annotations) as the type. None when the text is not a plain parenthesised list.
fn untyped_formal_parameters(node: tree_sitter::Node<'_>, source: &[u8]) -> Option<CstNode> {
    let (start, end) = (node.start_byte(), node.end_byte());
    let text = std::str::from_utf8(&source[start..end]).ok()?;
    if !(text.starts_with('(') && text.ends_with(')')) {
        return None;
    }
    // Top-level segments of the inside, as byte ranges into `source`.
    // `<`/`>` nest only in a declaration's type (`Map<K, V>`); in a default value they are
    // comparisons (`b = x < 1`) and must not hide the next comma.
    let mut segments = Vec::new();
    let (mut depth, mut quote, mut seg_start, mut in_default) = (0i32, None::<char>, 1usize, false);
    let mut default_generics = 0i32;
    let bytes = text.as_bytes();
    for (i, ch) in text.char_indices().skip(1) {
        if i == text.len() - 1 {
            segments.push((start + seg_start, start + i));
            break;
        }
        let prev = bytes[i - 1];
        let next = bytes.get(i + 1).copied().unwrap_or(b' ');
        match (quote, ch) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => quote = Some(ch),
            (None, '(' | '[' | '{') => depth += 1,
            (None, ')' | ']' | '}') => depth -= 1,
            (None, '<') if !in_default => depth += 1,
            (None, '>') if !in_default => depth -= 1,
            // In a default value `<` opens type arguments only when it hugs a type name and
            // starts one (`HashMap<String, V>`, `ArrayList<>`); `x < 1` stays a comparison.
            (None, '<')
                if prev.is_ascii_alphanumeric()
                    && (next.is_ascii_uppercase() || matches!(next, b'?' | b'>'))
                    && closes_type_arguments(&bytes[i + 1..]) =>
            {
                depth += 1;
                default_generics += 1;
            }
            (None, '>') if default_generics > 0 => {
                depth -= 1;
                default_generics -= 1;
            }
            (None, '=')
                if depth == 0 && next != b'=' && !matches!(prev, b'=' | b'!' | b'<' | b'>') =>
            {
                in_default = true
            }
            (None, ',') if depth == 0 => {
                segments.push((start + seg_start, start + i));
                seg_start = i + 1;
                in_default = false;
                default_generics = 0;
            }
            _ => {}
        }
    }
    let mut parameters = Vec::new();
    for (seg_start, seg_end) in segments {
        let segment = std::str::from_utf8(&source[seg_start..seg_end]).ok()?;
        let declaration = segment.split('=').next().unwrap_or("");
        // Words with their byte offsets inside the segment.
        let mut words = Vec::new();
        let mut word_start = None;
        for (i, ch) in declaration.char_indices().chain([(declaration.len(), ' ')]) {
            match (word_start, ch.is_whitespace()) {
                (None, false) => word_start = Some(i),
                (Some(w), true) => {
                    words.push((w, i));
                    word_start = None;
                }
                _ => {}
            }
        }
        let words: Vec<(usize, usize)> = words
            .into_iter()
            .filter(|(a, b)| {
                let w = &declaration[*a..*b];
                !w.starts_with('@') && w != "final"
            })
            .collect();
        let Some(&(name_start, name_end)) = words.last() else {
            if segment.trim().is_empty() {
                continue;
            }
            return None;
        };
        let name = declaration[name_start..name_end].trim_start_matches("...");
        if name.is_empty()
            || !name
                .chars()
                .all(|c| c.is_alphanumeric() || c == '_' || c == '$')
        {
            return None;
        }
        let name_start = name_end - name.len();
        let mut children = Vec::new();
        if let (Some(&(type_start, _)), true) = (words.first(), words.len() > 1) {
            let type_end = words[words.len() - 2].1;
            children.push(leaf(
                "type_identifier",
                source,
                seg_start + type_start,
                seg_start + type_end,
            ));
        }
        children.push(leaf(
            "identifier",
            source,
            seg_start + name_start,
            seg_start + name_end,
        ));
        let first = words.first().map_or(name_start, |w| w.0);
        // A default value keeps the grammar's own expression nodes, so changing it still
        // changes the parameter (`b = 1` -> `b = 2`).
        let mut parameter_end = seg_start + name_end;
        if let Some(eq) = segment.find('=') {
            let (lo, hi) = (seg_start + eq + 1, seg_end);
            let before = children.len();
            nodes_within(node, lo, hi, source, &mut children);
            if children.len() == before && !segment[eq + 1..].trim().is_empty() {
                let trimmed = segment[eq + 1..].trim();
                let offset = eq + 1 + segment[eq + 1..].find(trimmed).unwrap_or(0);
                children.push(leaf(
                    "expression",
                    source,
                    seg_start + offset,
                    seg_start + offset + trimmed.len(),
                ));
            }
            parameter_end = seg_start + segment.trim_end().len();
        }
        let mut parameter = leaf("formal_parameter", source, seg_start + first, parameter_end);
        parameter.text = None;
        parameter.children = children;
        parameters.push(parameter);
    }
    let mut list = leaf("formal_parameters", source, start, end);
    list.text = None;
    list.children = parameters;
    Some(list)
}

/// Whether the text after a `<` closes as type arguments: a matching `>` reached through only
/// names, `,`, `.`, `?`, `[]`, spaces and nested `<...>`. `x<MAX, int c = 2` meets `=` first, so it
/// is a comparison.
fn closes_type_arguments(rest: &[u8]) -> bool {
    let mut depth = 1;
    for &b in rest {
        match b {
            b'<' => depth += 1,
            b'>' => {
                depth -= 1;
                if depth == 0 {
                    return true;
                }
            }
            b'_' | b',' | b'.' | b'?' | b'[' | b']' | b' ' | b'\t' => {}
            b if b.is_ascii_alphanumeric() => {}
            _ => return false,
        }
    }
    false
}

/// The outermost named, error-free nodes under `node` lying wholly inside `lo..hi`.
fn nodes_within(
    node: tree_sitter::Node<'_>,
    lo: usize,
    hi: usize,
    source: &[u8],
    out: &mut Vec<CstNode>,
) {
    for child in (0..node.named_child_count()).filter_map(|i| node.named_child(i)) {
        if child.end_byte() <= lo || child.start_byte() >= hi {
            continue;
        }
        if child.start_byte() >= lo
            && child.end_byte() <= hi
            && !child.is_error()
            && !child.has_error()
        {
            out.push(node_to_cst(child, source));
        } else {
            nodes_within(child, lo, hi, source, out);
        }
    }
}

/// The operator text of an operator-bearing expression (its first `operator` leaf).
fn operator_label(node: &CstNode) -> Option<String> {
    if !OPERATOR_KINDS.contains(&node.node_type.as_str()) {
        return None;
    }
    node.children
        .iter()
        .find(|c| c.node_type == "operator")
        .map(|c| c.text_or_empty().to_string())
}

fn is_semantic(node_type: &str) -> bool {
    SEMANTIC_TYPES.contains(&node_type)
}

fn label_for(node: &CstNode) -> String {
    if node.is_leaf() {
        return node.text_or_empty().to_string();
    }
    // Literal containers label with their captured source text (SDK-shared, issue #47).
    if let Some(label) = intentumdiff_plugin_sdk::ts_convert::literal_label(node) {
        return label;
    }
    if node.node_type != "assignment_expression" {
        if let Some(op) = operator_label(node) {
            return op;
        }
    }
    match node.node_type.as_str() {
        "class_declaration"
        | "interface_declaration"
        | "enum_declaration"
        | "annotation_type_declaration"
        | "trait_declaration" => {
            for child in &node.children {
                if child.node_type == "identifier" || child.node_type == "type_identifier" {
                    return child.text_or_empty().to_string();
                }
            }
        }
        "method_declaration" | "constructor_declaration" => {
            for child in &node.children {
                if child.node_type == "identifier" || child.node_type == "method_name" {
                    return child.text_or_empty().to_string();
                }
            }
        }
        "field_declaration" | "variable_declaration" | "local_variable_declaration" => {
            for child in &node.children {
                if child.node_type == "variable_declarator" {
                    for gc in &child.children {
                        if gc.node_type == "identifier" {
                            return gc.text_or_empty().to_string();
                        }
                    }
                }
                if child.node_type == "identifier" {
                    return child.text_or_empty().to_string();
                }
            }
        }
        "method_call" | "method_invocation" => {
            for child in &node.children {
                if child.node_type == "identifier" || child.node_type == "method_name" {
                    return child.text_or_empty().to_string();
                }
            }
        }
        _ => {}
    }
    for child in &node.children {
        if child.node_type == "identifier" {
            return child.text_or_empty().to_string();
        }
    }
    node.node_type.clone()
}

fn is_class_like(node_type: &str) -> bool {
    matches!(
        node_type,
        "class_declaration"
            | "interface_declaration"
            | "enum_declaration"
            | "annotation_type_declaration"
            | "trait_declaration"
    )
}

fn is_method_like(node_type: &str) -> bool {
    matches!(node_type, "method_declaration" | "constructor_declaration")
}

fn convert(
    node: &CstNode,
    id_prefix: &str,
    parent_class: Option<&str>,
    memo: &mut std::collections::HashMap<usize, String>,
) -> Option<SemanticNode> {
    convert_semantic_classed(
        node,
        id_prefix,
        parent_class,
        memo,
        &|t| TRIVIA.contains(&t),
        &is_semantic,
        &is_class_like,
        &is_method_like,
        &label_for,
    )
}

use intentumdiff_plugin_sdk::ts_convert::convert_semantic_classed;

/// Deepest tree-sitter tree the recursive CST conversion will walk. Some inputs nest one
/// level per character or line (`[[[[`, `((((`), and a few thousand levels overflow the
/// stack, which in the Wasm sandbox is a trap rather than an error. Real files nest far less.
const MAX_TREE_DEPTH: usize = 256;

/// Deepest JSON nesting the host reads back from a plugin (serde_json's default recursion
/// limit). A deeper tree is reported as an error envelope instead of output the host rejects.
const MAX_OUTPUT_JSON_DEPTH: usize = 128;

fn error_envelope(message: &str) -> String {
    serde_json::json!({ "error": message }).to_string()
}

/// Depth of the tree-sitter tree, measured without recursion.
fn tree_depth(root: tree_sitter::Node<'_>) -> usize {
    let mut cursor = root.walk();
    let (mut depth, mut max) = (1usize, 1usize);
    loop {
        if cursor.goto_first_child() {
            depth += 1;
            max = max.max(depth);
            continue;
        }
        loop {
            if cursor.goto_next_sibling() {
                break;
            }
            if !cursor.goto_parent() {
                return max;
            }
            depth -= 1;
        }
    }
}

/// Nesting depth of serialised JSON (strings skipped).
fn json_depth(text: &str) -> usize {
    let (mut depth, mut max, mut in_string, mut escaped) = (0usize, 0usize, false, false);
    for byte in text.bytes() {
        if in_string {
            match byte {
                _ if escaped => escaped = false,
                b'\\' => escaped = true,
                b'"' => in_string = false,
                _ => {}
            }
        } else {
            match byte {
                b'"' => in_string = true,
                b'[' | b'{' => {
                    depth += 1;
                    max = max.max(depth);
                }
                b']' | b'}' => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
    }
    max
}

fn bounded_output(json: String) -> String {
    let depth = json_depth(&json);
    if depth > MAX_OUTPUT_JSON_DEPTH {
        return error_envelope(&format!(
            "Groovy semantic tree nests {depth} JSON levels deep (limit {MAX_OUTPUT_JSON_DEPTH})"
        ));
    }
    json
}

fn parse_source(source: &str) -> Result<CstNode, String> {
    let mut parser = tree_sitter::Parser::new();
    let lang = tree_sitter_groovy::LANGUAGE.into();
    parser
        .set_language(&lang)
        .map_err(|_| "Failed to load groovy grammar".to_string())?;
    let tree = parser
        .parse(source, None)
        .ok_or_else(|| "Parse failed".to_string())?;
    let depth = tree_depth(tree.root_node());
    if depth > MAX_TREE_DEPTH {
        return Err(format!(
            "Groovy syntax tree nests {depth} levels deep (limit {MAX_TREE_DEPTH})"
        ));
    }
    Ok(node_to_cst(tree.root_node(), source.as_bytes()))
}

/// The tree for empty or whitespace-only input: the grammar's root with no children. The
/// SDK conformance suite requires a real tree here, not an error envelope.
fn empty_root(root: &CstNode) -> SemanticNode {
    SemanticNodeBuilder::new(
        "0",
        &root.node_type,
        &root.node_type,
        root.start_line,
        root.start_col,
        root.end_line,
        root.end_col,
        "",
    )
    .build()
}

fn process_impl(source: &str) -> String {
    let root: CstNode = match parse_source(source) {
        Ok(n) => n,
        Err(e) => return error_envelope(&e),
    };
    let mut memo: std::collections::HashMap<usize, String> = std::collections::HashMap::new();
    let sem = match convert(&root, "0", None, &mut memo) {
        Some(n) => n,
        None if source.trim().is_empty() => empty_root(&root),
        None => return r#"{"error":"Empty semantic tree"}"#.to_string(),
    };
    match serde_json::to_string(&sem) {
        Ok(s) => bounded_output(s),
        Err(e) => format!(r#"{{"error":"Serialisation error: {}"}}"#, e),
    }
}

impl Guest for GroovyParser {
    fn get_parser_mode() -> ParserMode {
        ParserMode::FullParse
    }
    fn grammar_id() -> String {
        "groovy".to_string()
    }
    fn detect_language(filename: String, _content: String) -> String {
        let lower = filename.to_lowercase();
        if lower.ends_with(".groovy") || lower.ends_with(".gradle") {
            return "groovy".to_string();
        }
        String::new()
    }
    fn preprocess_source(source: String) -> String {
        source
    }
    fn example(_language: String) -> ExamplePair {
        ExamplePair {
            old: "def greet(name) {\n    println \"Hello, $name\"\n}\n\ndef add(a, b) {\n    return a + b\n}\n".to_string(),
            new: "def greet(String name) {\n    println \"Hello, ${name}!\"\n}\n\nint add(int x, int y) {\n    return x + y\n}\n\nint multiply(int x, int y) {\n    return x * y\n}\n".to_string(),
        }
    }
    fn process(input: String, _language: String, _filename: String) -> String {
        process_impl(&input)
    }
    fn trivia_node_types() -> Vec<String> {
        TRIVIA.iter().map(|s| s.to_string()).collect()
    }
    fn language_ids() -> Vec<String> {
        vec!["groovy".to_string()]
    }
    fn language_info() -> Vec<LanguageInfoRecord> {
        language_info_for(Self::language_ids())
    }
    fn priority() -> i32 {
        0
    }
}

export!(GroovyParser);

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn compliance_process(source: &str) -> String {
        GroovyParser::process(source.to_string(), "groovy".to_string(), String::new())
    }

    fn compliance_detect(filename: &str, content: &str) -> String {
        GroovyParser::detect_language(filename.to_string(), content.to_string())
    }

    intentumdiff_plugin_sdk::plugin_compliance_tests! {
        process: compliance_process,
        detect_fn: compliance_detect,
        detect_cases: [
            ("code.groovy", "", "groovy"),
            ("notes.unrecognised-extension", "", ""),
        ],
        grammar_id: "groovy",
        language_ids: ["groovy"],
        samples: [
            &GroovyParser::example("groovy".to_string()).old,
            &GroovyParser::example("groovy".to_string()).new,
        ],
        exported_grammar_id: GroovyParser::grammar_id,
        exported_language_ids: GroovyParser::language_ids,
    }
    use crate::exports::intentdiff::plugin::parser::Guest;
    use intentumdiff_plugin_sdk::testing as t;

    #[test]
    fn grammar_id_nonempty() {
        assert!(!GroovyParser::grammar_id().is_empty());
    }

    #[test]
    fn language_ids_contain_grammar_id() {
        let gid = GroovyParser::grammar_id();
        let ids = GroovyParser::language_ids();
        assert!(
            ids.contains(&gid),
            "language_ids {:?} must contain {:?}",
            ids,
            gid
        );
    }

    #[test]
    fn detect_language_known_ext() {
        let r = GroovyParser::detect_language("test.groovy".to_string(), "".to_string());
        assert_eq!(r.as_str(), "groovy");
    }

    #[test]
    fn detect_language_unknown_ext() {
        let r =
            GroovyParser::detect_language("test.xyz_notareal_ext_9z8y".to_string(), "".to_string());
        assert_eq!(r.as_str(), "");
    }

    #[test]
    fn parser_mode_is_full_parse() {
        assert!(matches!(
            GroovyParser::get_parser_mode(),
            ParserMode::FullParse
        ));
    }

    #[test]
    fn process_impl_accepts_raw_example_source() {
        let example = GroovyParser::example(GroovyParser::grammar_id());
        let out = process_impl(&example.old);
        t::assert_valid_json(&out, "process(raw example)");
        assert!(!out.contains("\"error\""), "{out}");
    }
    #[test]
    fn process_impl_empty_returns_valid_json() {
        let out = process_impl("");
        t::assert_valid_json(&out, "process(empty)");
    }

    #[test]
    fn process_impl_whitespace_returns_valid_json() {
        let out = process_impl("   \n  ");
        t::assert_valid_json(&out, "process(whitespace)");
    }

    // --- Issue #4: numeric return values and arithmetic arguments -----------------------

    fn tree(src: &str) -> serde_json::Value {
        let out = process_impl(src);
        t::assert_valid_json(&out, "process");
        serde_json::from_str(&out).unwrap()
    }

    /// All (node_type, label, [start_line, start_col, end_line, end_col]) in pre-order.
    fn facts(v: &serde_json::Value, acc: &mut Vec<(String, String, [u64; 4])>) {
        let p = &v["position"];
        acc.push((
            v["node_type"].as_str().unwrap().to_string(),
            v["label"].as_str().unwrap().to_string(),
            [
                p["start_line"].as_u64().unwrap(),
                p["start_col"].as_u64().unwrap(),
                p["end_line"].as_u64().unwrap(),
                p["end_col"].as_u64().unwrap(),
            ],
        ));
        for c in v["children"].as_array().unwrap() {
            facts(c, acc);
        }
    }

    fn all_facts(src: &str) -> Vec<(String, String, [u64; 4])> {
        let mut acc = Vec::new();
        facts(&tree(src), &mut acc);
        acc
    }

    fn has(f: &[(String, String, [u64; 4])], ty: &str, label: &str, span: [u64; 4]) -> bool {
        f.iter()
            .any(|(t, l, s)| t == ty && l == label && *s == span)
    }

    fn parameters(f: &[(String, String, [u64; 4])]) -> Vec<(String, [u64; 4])> {
        f.iter()
            .filter(|(t, _, _)| t == "formal_parameter")
            .map(|(_, l, s)| (l.clone(), *s))
            .collect()
    }

    /// tree-sitter-groovy reads `(a, b)` as one parameter typed `a` and `(name)` as an ERROR;
    /// every untyped parameter must come out as its own `formal_parameter`.
    // --- `def` and typed declarations project alike ------------------------------------

    fn shape(src: &str) -> Vec<(String, String)> {
        all_facts(src).into_iter().map(|(t, l, _)| (t, l)).collect()
    }

    fn without_types(shape: Vec<(String, String)>) -> Vec<(String, String)> {
        shape
            .into_iter()
            .filter(|(t, _)| !matches!(t.as_str(), "type_identifier" | "integral_type"))
            .collect()
    }

    #[test]
    fn def_and_typed_methods_are_the_same_kind() {
        let untyped = shape("def greet(name) {\n    return name\n}\n");
        let typed = shape("String greet(String name) {\n    return name\n}\n");
        assert!(
            untyped.contains(&("method_declaration".into(), "greet".into())),
            "{untyped:?}"
        );
        assert!(
            !untyped
                .iter()
                .any(|(t, _)| t == "function_definition" || t == "closure"),
            "{untyped:?}"
        );
        // The same tree once the declared types are set aside.
        assert_eq!(without_types(typed), untyped);
    }

    #[test]
    fn a_closure_inside_a_def_method_stays_a_closure() {
        let f = shape("def run() {\n    [1, 2].each { x -> println x }\n}\n");
        assert!(f.iter().any(|(t, _)| t == "closure"), "{f:?}");
        assert!(f.iter().any(|(t, _)| t == "block"), "{f:?}");
    }

    #[test]
    fn def_is_not_a_declared_type() {
        let untyped = shape("class A {\n    def size = 3\n    def go() { return size }\n}\n");
        let typed = shape("class A {\n    int size = 3\n    int go() { return size }\n}\n");
        assert!(!untyped.iter().any(|(_, l)| l == "def"), "{untyped:?}");
        assert_eq!(without_types(typed), untyped);
    }

    #[test]
    fn local_declarations_are_labelled_by_their_name() {
        let f = shape("def run() {\n    def count = 1\n    int n = 2\n}\n");
        assert!(
            f.contains(&("local_variable_declaration".into(), "count".into())),
            "{f:?}"
        );
        assert!(
            f.contains(&("local_variable_declaration".into(), "n".into())),
            "{f:?}"
        );
    }

    #[test]
    fn untyped_parameters_are_each_a_formal_parameter() {
        let f = all_facts("def add(a, b) {\n    return a + b\n}\n");
        assert_eq!(
            parameters(&f),
            vec![
                ("a".to_string(), [0, 8, 0, 9]),
                ("b".to_string(), [0, 11, 0, 12])
            ],
            "{f:?}"
        );
        assert!(has(&f, "identifier", "a", [0, 8, 0, 9]), "{f:?}");
        assert!(!f.iter().any(|(t, _, _)| t == "ERROR"), "{f:?}");

        let f = all_facts("def greet(name) {\n    println name\n}\n");
        assert_eq!(
            parameters(&f),
            vec![("name".to_string(), [0, 10, 0, 14])],
            "{f:?}"
        );
    }

    /// Playground sweep: `greet(name)` -> `greet(String name)` was reported as nothing.
    #[test]
    fn declared_types_are_kept() {
        let f =
            all_facts("def greet(String name) {\n}\nint add(int a, double b, boolean c) {\n}\n");
        assert!(
            has(&f, "type_identifier", "String", [0, 10, 0, 16]),
            "{f:?}"
        );
        for (ty, label) in [
            ("integral_type", "int"),
            ("floating_point_type", "double"),
            ("boolean_type", "boolean"),
        ] {
            assert!(
                f.iter().any(|(t, l, _)| t == ty && l == label),
                "{ty}: {f:?}"
            );
        }
        let untyped = all_facts("def greet(name) {\n}\n");
        assert!(
            !untyped.iter().any(|(t, _, _)| t == "type_identifier"),
            "{untyped:?}"
        );
    }

    #[test]
    fn mixed_typed_and_untyped_parameters_are_all_kept() {
        let f = all_facts("def f(String s, n, Map<String, Integer> m = [:]) {\n}\n");
        let names: Vec<String> = parameters(&f).into_iter().map(|(l, _)| l).collect();
        assert_eq!(names, vec!["s", "n", "m"], "{f:?}");
        // The parameter spans cover their declared types and defaults.
        assert!(has(&f, "formal_parameter", "s", [0, 6, 0, 14]), "{f:?}");
        assert!(has(&f, "formal_parameter", "m", [0, 19, 0, 47]), "{f:?}");
    }

    #[test]
    fn fully_typed_parameters_are_unchanged() {
        let f = all_facts("def add(int a, int b) {\n    return a + b\n}\n");
        assert_eq!(
            parameters(&f)
                .into_iter()
                .map(|(l, _)| l)
                .collect::<Vec<_>>(),
            vec!["a", "b"],
            "{f:?}"
        );
        assert!(
            has(&f, "formal_parameter", "a", [0, 8, 0, 13]),
            "grammar's own typed nodes: {f:?}"
        );
    }

    /// Codex review on #7: a comparison in a default value must not swallow the next parameter.
    #[test]
    fn comparison_in_a_default_keeps_later_parameters() {
        let f = all_facts("def f(a, int b = x < 1, int c = 2) {}\n");
        let names: Vec<String> = parameters(&f).into_iter().map(|(l, _)| l).collect();
        assert_eq!(names, vec!["a", "b", "c"], "{f:?}");
    }

    /// Codex review on #8: type arguments inside a default value still nest.
    #[test]
    fn generic_type_arguments_in_a_default_keep_their_comma() {
        let f = all_facts("def f(a, b = new HashMap<String, Integer>(), c = x < y) {}\n");
        let names: Vec<String> = parameters(&f).into_iter().map(|(l, _)| l).collect();
        assert_eq!(names, vec!["a", "b", "c"], "{f:?}");
        // Codex review on #9: a comparison with an uppercase name is not type arguments.
        let f = all_facts("def f(a, int b = x<MAX, int c = 2) {}\n");
        let names: Vec<String> = parameters(&f).into_iter().map(|(l, _)| l).collect();
        assert_eq!(names, vec!["a", "b", "c"], "{f:?}");
    }

    /// Codex review on #7: the rebuilt parameter keeps its default, so a changed default
    /// changes the tree.
    #[test]
    fn rebuilt_parameters_keep_their_default_values() {
        let one = tree("def f(a, b = 1) {}\n");
        let two = tree("def f(a, b = 2) {}\n");
        assert_ne!(one, two);
        let f = all_facts("def f(a, b = 1) {}\n");
        assert!(f.iter().any(|(_, l, s)| l == "1" && s[1] == 13), "{f:?}");
    }

    const LITERAL_OLD: &str = "def answer() { return 1 }\nprintln answer()\n";
    const LITERAL_NEW: &str = "def answer() { return 2 }\nprintln answer()\n";
    const OPERATOR_OLD: &str = "println(6 + 2)\n";
    const OPERATOR_NEW: &str = "println(6 - 2)\n";

    #[test]
    fn return_value_literal_survives_projection() {
        let old = all_facts(LITERAL_OLD);
        let new = all_facts(LITERAL_NEW);
        assert!(
            has(&old, "decimal_integer_literal", "1", [0, 22, 0, 23]),
            "{old:?}"
        );
        assert!(
            has(&new, "decimal_integer_literal", "2", [0, 22, 0, 23]),
            "{new:?}"
        );
        assert_ne!(old, new);
        assert_ne!(
            tree(LITERAL_OLD)["structural_hash"],
            tree(LITERAL_NEW)["structural_hash"]
        );
    }

    #[test]
    fn arithmetic_operator_survives_projection() {
        let old = all_facts(OPERATOR_OLD);
        let new = all_facts(OPERATOR_NEW);
        assert!(
            has(&old, "binary_expression", "+", [0, 8, 0, 13]),
            "{old:?}"
        );
        assert!(has(&old, "operator", "+", [0, 10, 0, 11]), "{old:?}");
        assert!(
            has(&new, "binary_expression", "-", [0, 8, 0, 13]),
            "{new:?}"
        );
        assert!(has(&new, "operator", "-", [0, 10, 0, 11]), "{new:?}");
        for (src, f) in [(OPERATOR_OLD, &old), (OPERATOR_NEW, &new)] {
            assert!(
                has(f, "decimal_integer_literal", "6", [0, 8, 0, 9]),
                "{src}: {f:?}"
            );
            assert!(
                has(f, "decimal_integer_literal", "2", [0, 12, 0, 13]),
                "{src}: {f:?}"
            );
        }
        assert_ne!(
            tree(OPERATOR_OLD)["structural_hash"],
            tree(OPERATOR_NEW)["structural_hash"]
        );
    }

    #[test]
    fn operator_spacing_is_insignificant() {
        // Layout around the operator changes positions, never labels or hashes.
        let spaced = tree("println(6 + 2)\n");
        let tight = tree("println(6+2)\n");
        assert_eq!(spaced["structural_hash"], tight["structural_hash"]);
        let labels = |src: &str| {
            all_facts(src)
                .into_iter()
                .map(|(t, l, _)| (t, l))
                .collect::<Vec<_>>()
        };
        assert_eq!(labels("println(6 + 2)\n"), labels("println(6+2)\n"));
    }

    #[test]
    fn operator_and_literal_projection_is_deterministic() {
        for src in [LITERAL_OLD, OPERATOR_OLD, "x = -a++ + (1..<3).size()\n"] {
            assert_eq!(process_impl(src), process_impl(src));
        }
    }

    #[test]
    fn unary_and_update_operators_are_kept() {
        let f = all_facts("x = -a\ny++\n");
        assert!(
            f.iter()
                .any(|(t, l, _)| t == "unary_expression" && l == "-"),
            "{f:?}"
        );
        assert!(
            f.iter()
                .any(|(t, l, _)| t == "update_expression" && l == "++"),
            "{f:?}"
        );
        assert_ne!(
            tree("x = -a\n")["structural_hash"],
            tree("x = +a\n")["structural_hash"]
        );
    }

    #[test]
    fn operator_token_columns_are_utf8_bytes() {
        // "é" is two UTF-8 bytes, so the `+` sits at byte column 13, not char column 12.
        let f = all_facts("println(\"é\" + 1)\n");
        assert!(has(&f, "operator", "+", [0, 13, 0, 14]), "{f:?}");
    }
}

#[cfg(test)]
mod depth_limit_tests {
    use super::*;

    fn error_of(out: &str) -> Option<String> {
        let v: serde_json::Value = serde_json::from_str(out).expect("valid JSON");
        v.get("error").and_then(|e| e.as_str()).map(str::to_string)
    }

    #[test]
    fn deeply_nested_input_is_an_error_not_a_stack_overflow() {
        for input in [
            "[".repeat(5_000),
            "(".repeat(5_000),
            "{".repeat(5_000),
            "- ".repeat(5_000),
            "x\n".repeat(5_000),
        ] {
            let out = process_impl(&input);
            serde_json::from_str::<serde_json::Value>(&out).expect("valid JSON");
        }
        for (open, close) in [("[", "]"), ("(", ")"), ("{", "}")] {
            let balanced = format!("{}{}", open.repeat(5_000), close.repeat(5_000));
            let out = process_impl(&balanced);
            assert!(
                json_depth(&out) <= MAX_OUTPUT_JSON_DEPTH,
                "{open}: depth {}",
                json_depth(&out)
            );
            if let Some(message) = error_of(&out) {
                assert!(!message.is_empty());
            }
        }
    }

    #[test]
    fn output_the_host_cannot_read_is_an_error_envelope() {
        let input = format!("{}{}", "[{".repeat(128), "}]".repeat(128));
        let out = process_impl(&input);
        assert!(
            json_depth(&out) <= MAX_OUTPUT_JSON_DEPTH,
            "depth {}",
            json_depth(&out)
        );
    }

    #[test]
    fn json_depth_skips_strings() {
        assert_eq!(json_depth(r#"{"a":["[[[{"]}"#), 2);
        assert_eq!(json_depth(r#"{"a":"\"[["}"#), 1);
    }
}
