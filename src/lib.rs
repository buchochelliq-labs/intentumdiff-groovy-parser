//! Groovy parser plugin — full-parse mode.
//!
//! Handles `.groovy` and `.gradle` files.
//! The plugin parses source with Tree-sitter inside Rust/Wasm. The grammar is
//! dekobon/tree-sitter-groovy, vendored under `patches/`. `project` turns its tree into the names
//! and the shape that the engine knows.

use intentumdiff_plugin_sdk::{
    cst::CstNode, hash::HashOptions, ts_convert::convert_semantic_classed_with,
};
use tree_sitter::Node;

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

/// Comments. They are dropped before any label or hash is made.
const TRIVIA: &[&str] = &["line_comment", "block_comment", "groovydoc_comment"];

/// Expressions that are named after their operator. The grammar has a kind for each family
/// (`elvis_expression`, `spaceship_expression`, ...); the engine knows `binary_expression`, and an
/// `operator` leaf says which one it is. So `a == b` -> `a === b` is one changed operator.
const BINARY_KINDS: &[&str] = &[
    "binary_expression",
    "elvis_expression",
    "identity_expression",
    "instanceof_expression",
    "logical_implication_expression",
    "membership_expression",
    "power_expression",
    "regex_find_expression",
    "regex_match_expression",
    "spaceship_expression",
];

/// `a.b` and its variants. Which one it is stands in an `operator` leaf, left out for the dot.
const MEMBER_KINDS: &[&str] = &[
    "field_access",
    "direct_field_access_expression",
    "method_pointer_expression",
    "method_reference_expression",
    "safe_chain_direct_field_access_expression",
    "safe_chain_dot_expression",
    "safe_direct_field_access_expression",
    "safe_navigation_expression",
    "spread_direct_field_access_expression",
    "spread_dot_expression",
];

const TYPE_KINDS: &[&str] = &[
    "array_type",
    "generic_type",
    "multi_type",
    "qualified_type",
    "type_identifier",
    "varargs_type",
];

const MODIFIERS: &[&str] = &[
    "abstract",
    "default",
    "final",
    "native",
    "non-sealed",
    "private",
    "protected",
    "public",
    "sealed",
    "static",
    "strictfp",
    "synchronized",
    "transient",
    "volatile",
];

/// Layout and separators. Every other unnamed token of an expression is an operator.
const PUNCTUATION: &[&str] = &["(", ")", "[", "]", "{", "}", ",", ";", ".", ":", "->"];

/// Deepest node that keeps its children. What is below is one leaf that holds its tokens, because
/// the host reads 128 levels of JSON and a node takes two of them.
const MAX_NODE_DEPTH: usize = 60;

/// The kind the engine knows for a kind of the grammar.
fn projected_kind(node: Node<'_>, source: &[u8]) -> &'static str {
    let kind = node.kind();
    if BINARY_KINDS.contains(&kind) {
        return "binary_expression";
    }
    if MEMBER_KINDS.contains(&kind) {
        return "field_access";
    }
    match kind {
        "source_file" => "program",
        "command_chain" => "method_invocation",
        "unary_update_expression" => "update_expression",
        "gstring_brace_interpolation" | "gstring_dollar_interpolation" => "string_interpolation",
        "qualified_type" => "type_identifier",
        "type_identifier" => match text_of(node, source) {
            "byte" | "short" | "int" | "long" | "char" => "integral_type",
            "float" | "double" => "floating_point_type",
            "boolean" => "boolean_type",
            "void" => "void_type",
            _ => "type_identifier",
        },
        "number_literal" => number_kind(text_of(node, source)),
        kind => kind,
    }
}

fn number_kind(text: &str) -> &'static str {
    let lower = text.to_ascii_lowercase();
    if lower.starts_with("0x") {
        "hex_integer_literal"
    } else if lower.starts_with("0b") {
        "binary_integer_literal"
    } else if lower.contains(['.', 'e']) || lower.ends_with(['f', 'd']) {
        "decimal_floating_point_literal"
    } else if lower.len() > 1 && lower.starts_with('0') && lower.as_bytes()[1].is_ascii_digit() {
        "octal_integer_literal"
    } else {
        "decimal_integer_literal"
    }
}

fn text_of<'a>(node: Node<'_>, source: &'a [u8]) -> &'a str {
    node.utf8_text(source).unwrap_or("")
}

/// The tokens under `node`, comments and layout left out. Not recursive: it is what is used where
/// a tree is too deep to walk.
fn tokens(node: Node<'_>, source: &[u8]) -> Vec<String> {
    let mut found = Vec::new();
    let mut cursor = node.walk();
    loop {
        let here = cursor.node();
        // A string is one token: the spaces in it are part of its value.
        let whole = here.child_count() == 0 || here.kind() == "string_literal";
        if !TRIVIA.contains(&here.kind()) {
            if whole {
                let text = text_of(here, source).trim();
                if !text.is_empty() {
                    found.push(text.to_string());
                }
            } else if cursor.goto_first_child() {
                continue;
            }
        }
        loop {
            if cursor.goto_next_sibling() {
                break;
            }
            if !cursor.goto_parent() {
                return found;
            }
        }
    }
}

fn is_name(byte: Option<&u8>) -> bool {
    byte.is_some_and(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'$') || !b.is_ascii())
}

/// The tokens of `node` written as one line, with a space only between two words or after a comma.
fn compact(node: Node<'_>, source: &[u8]) -> String {
    let mut out = String::new();
    for token in tokens(node, source) {
        let two_words = is_name(out.as_bytes().last()) && is_name(token.as_bytes().first());
        // `a - -b` is not `a--b`.
        let two_signs = ['+', '-']
            .iter()
            .any(|s| out.ends_with(*s) && token.starts_with(*s));
        if two_words || two_signs || out.ends_with([',', '?']) {
            out.push(' ');
        }
        out.push_str(&token);
    }
    out
}

/// The tokens of `node`, each apart from the next. For a node that is cut: this is then all that is
/// known of it, and `a + ++b` is not `a++ + b`.
fn apart(node: Node<'_>, source: &[u8]) -> String {
    tokens(node, source).join(" ")
}

/// A node over the span `from..to`.
fn over(kind: &str, text: Option<String>, from: Node<'_>, to: Node<'_>) -> CstNode {
    CstNode {
        node_type: kind.to_string(),
        named: true,
        text,
        start_line: from.start_position().row as u32,
        start_col: from.start_position().column as u32,
        end_line: to.end_position().row as u32,
        end_col: to.end_position().column as u32,
        children: Vec::new(),
    }
}

fn leaf(kind: &str, text: impl Into<String>, node: Node<'_>) -> CstNode {
    over(kind, Some(text.into()), node, node)
}

fn field_text(node: Node<'_>, field: &str, source: &[u8]) -> Option<String> {
    Some(compact(node.child_by_field_name(field)?, source))
}

/// What the node is called. `None` for a node that has no name of its own.
fn name_of(node: Node<'_>, source: &[u8]) -> Option<String> {
    let kind = node.kind();
    if BINARY_KINDS.contains(&kind)
        || matches!(
            kind,
            "unary_expression"
                | "update_expression"
                | "unary_update_expression"
                | "range_expression"
        )
    {
        return operator(node).map(|op| text_of(op, source).to_string());
    }
    if TYPE_KINDS.contains(&kind) {
        return Some(compact(node, source));
    }
    if MEMBER_KINDS.contains(&kind) {
        return member_name(node).map(|name| compact(name, source));
    }
    match kind {
        // `true` is an unnamed token inside its literal.
        "boolean_literal" | "null_literal" => Some(text_of(node, source).to_string()),
        "string_literal" => Some(string_text(node, source)),
        "gstring_brace_interpolation" => Some(compact(node, source)),
        "command_chain" => callee_name(node.child_by_field_name("receiver")?, source),
        "method_invocation" => callee_name(node.child_by_field_name("function")?, source),
        "assignment_expression" => field_text(node, "left", source),
        "object_creation_expression" | "cast_expression" | "parenthesized_type_cast" => {
            field_text(node, "type", source)
        }
        "map_entry" | "named_argument" => field_text(node, "key", source),
        "labeled_statement" => field_text(node, "label", source),
        "for_in_statement" => field_text(node, "variable", source),
        "field_declaration" | "local_variable_declaration" => field_text(node, "name", source)
            .or_else(|| {
                let first = children(node)
                    .into_iter()
                    .find(|c| c.kind() == "variable_declarator")?;
                field_text(first, "name", source)
            }),
        _ => field_text(node, "name", source),
    }
}

/// The source of a string, with the code in its `${...}` written on one line.
fn string_text(node: Node<'_>, source: &[u8]) -> String {
    let mut out = String::new();
    let mut at = node.start_byte();
    for part in children(node) {
        if part.kind() == "gstring_brace_interpolation" {
            out.push_str(&String::from_utf8_lossy(&source[at..part.start_byte()]));
            out.push_str(&compact(part, source));
            at = part.end_byte();
        }
    }
    out.push_str(&String::from_utf8_lossy(&source[at..node.end_byte()]));
    out
}

fn callee_name(callee: Node<'_>, source: &[u8]) -> Option<String> {
    match callee.kind() {
        "identifier" => Some(text_of(callee, source).to_string()),
        kind if MEMBER_KINDS.contains(&kind) => {
            member_name(callee).map(|name| compact(name, source))
        }
        _ => None,
    }
}

fn member_name(node: Node<'_>) -> Option<Node<'_>> {
    ["property", "field", "method", "name"]
        .iter()
        .find_map(|field| node.child_by_field_name(field))
}

fn children(node: Node<'_>) -> Vec<Node<'_>> {
    let mut cursor = node.walk();
    node.children(&mut cursor)
        .filter(|child| !TRIVIA.contains(&child.kind()))
        .collect()
}

fn operator(node: Node<'_>) -> Option<Node<'_>> {
    children(node)
        .into_iter()
        .find(|c| !c.is_named() && !PUNCTUATION.contains(&c.kind()))
}

fn has_operators(kind: &str) -> bool {
    BINARY_KINDS.contains(&kind)
        || MEMBER_KINDS.contains(&kind)
        || matches!(
            kind,
            "assignment_expression"
                | "range_expression"
                | "unary_expression"
                | "unary_update_expression"
                | "update_expression"
        )
}

/// Whether `node` stands where a statement does. The grammar puts `println a` there directly, but
/// `println(a)` in an `expression_statement`.
fn is_statement(node: Node<'_>) -> bool {
    let Some(parent) = node.parent() else {
        return false;
    };
    match parent.kind() {
        "source_file" | "block" | "closure" | "labeled_statement" => true,
        "switch_case" => parent.child_by_field_name("value") != Some(node),
        "switch_default" => true,
        "if_statement" | "while_statement" | "do_while_statement" => {
            parent.child_by_field_name("condition") != Some(node)
        }
        "for_statement" | "for_in_statement" | "switch_arrow_case" => {
            parent.child_by_field_name("body") == Some(node)
        }
        _ => false,
    }
}

/// Tree-sitter to [`CstNode`], in the shape and with the names that the engine knows. The `text` of
/// every node is its label. An inner node is hashed by its label and its children.
fn project(node: Node<'_>, source: &[u8], depth: usize) -> CstNode {
    if node.kind() == "command_chain" && is_statement(node) {
        let mut statement = leaf("expression_statement", "expression_statement", node);
        statement.children = vec![project_node(node, source, depth + 1)];
        return statement;
    }
    project_node(node, source, depth)
}

fn project_node(node: Node<'_>, source: &[u8], depth: usize) -> CstNode {
    let kind = node.kind();
    let projected = projected_kind(node, source);
    if depth >= MAX_NODE_DEPTH && node.child_count() > 0 {
        return leaf(projected, apart(node, source), node);
    }
    match kind {
        // Paths are one name. An import also says what it takes from the path, and as what.
        "import_declaration" | "package_declaration" => {
            let mut out = leaf(projected, "", node);
            out.children = children(node)
                .into_iter()
                .filter(|c| c.kind() == "annotation")
                .map(|c| project(c, source, depth + 1))
                .collect();
            let mut text = String::new();
            for part in children(node) {
                if matches!(part.kind(), "annotation" | "import" | "package" | ";") {
                    continue;
                }
                let part = compact(part, source);
                if is_name(text.as_bytes().last()) && is_name(part.as_bytes().first()) {
                    text.push(' ');
                }
                text.push_str(&part);
            }
            out.text = Some(text);
            return out;
        }
        "qualified_name" => return leaf("identifier", compact(node, source), node),
        // The grammar's token for the name in `"$name"` starts at the `$`.
        "gstring_dollar_interpolation" => {
            let text = text_of(node, source);
            let mut out = leaf(projected, text, node);
            let mut name = leaf("identifier", text.trim_start_matches('$'), node);
            name.start_col += 1;
            out.children = vec![name];
            return out;
        }
        "dimensions" | "qualified_type" | "quoted_identifier" | "wildcard" => {
            return leaf(projected, compact(node, source), node)
        }
        _ => {}
    }

    let mut out = leaf(projected, "", node);
    let mut callee = None;
    match kind {
        "command_chain" => callee = node.child_by_field_name("receiver"),
        "method_invocation" => callee = node.child_by_field_name("function"),
        _ => {}
    }
    let declares = kind.ends_with("_declaration")
        || matches!(
            kind,
            "formal_parameter"
                | "catch_formal_parameter"
                | "closure_parameter"
                | "for_in_statement"
                | "resource"
        );
    // `name = value` of a declaration with one variable, which the grammar gives no node.
    let name = (kind == "local_variable_declaration")
        .then(|| node.child_by_field_name("name"))
        .flatten();
    let mut modifiers: Option<(Node<'_>, Node<'_>, String)> = None;
    let mut arguments: Vec<(Node<'_>, CstNode)> = Vec::new();
    for child in children(node) {
        let is_modifier = declares && !child.is_named() && MODIFIERS.contains(&child.kind());
        if is_modifier {
            modifiers = Some(match modifiers.take() {
                None => (child, child, child.kind().to_string()),
                Some((from, _, text)) => (from, child, format!("{text} {}", child.kind())),
            });
            continue;
        }
        if let Some((from, to, text)) = modifiers.take() {
            out.children.push(over("modifiers", Some(text), from, to));
        }
        if !child.is_named() {
            // `default -> a` does not go on to the next case, `default: a` does.
            let is_arrow = kind == "switch_default" && child.kind() == "->";
            if is_arrow || has_operators(kind) && !PUNCTUATION.contains(&child.kind()) {
                out.children
                    .push(leaf("operator", text_of(child, source), child));
            }
        } else if child.kind() == "string_fragment" {
            // The label of the string holds it.
        } else if callee == Some(child) && MEMBER_KINDS.contains(&child.kind()) {
            // `a.b(c)`: the parts of `a.b` belong to the call, as in the Java grammar.
            let member = project(child, source, depth);
            out.children.extend(member.children);
        } else if kind == "command_chain" && callee != Some(child) {
            arguments.push((child, project(child, source, depth + 2)));
        } else if name == Some(child) {
            let last = node.child_by_field_name("value").unwrap_or(child);
            let mut declarator = over("variable_declarator", None, child, last);
            declarator.text = Some(compact(child, source));
            declarator.children = vec![project(child, source, depth + 2)];
            if last != child {
                declarator.children.push(project(last, source, depth + 2));
            }
            out.children.push(declarator);
        } else if name.is_some() && node.child_by_field_name("value") == Some(child) {
            // Already in the declarator.
        } else {
            out.children.push(project(child, source, depth + 1));
        }
    }
    // `println a, b` is the call `println(a, b)`.
    if let (Some((from, _)), Some((to, _))) = (arguments.first(), arguments.last()) {
        let mut list = over(
            "argument_list",
            Some("argument_list".to_string()),
            *from,
            *to,
        );
        list.children = arguments
            .into_iter()
            .map(|(_, argument)| argument)
            .collect();
        out.children.push(list);
    }
    out.text = Some(match name_of(node, source) {
        Some(name) => name,
        None if node.child_count() == 0 => text_of(node, source).to_string(),
        None => projected.to_string(),
    });
    out
}

fn label_for(node: &CstNode) -> String {
    node.text_or_empty().to_string()
}

fn is_class_like(node_type: &str) -> bool {
    matches!(
        node_type,
        "class_declaration"
            | "interface_declaration"
            | "enum_declaration"
            | "annotation_type_declaration"
            | "record_declaration"
            | "trait_declaration"
    )
}

fn is_method_like(node_type: &str) -> bool {
    matches!(node_type, "method_declaration" | "constructor_declaration")
}

fn error_envelope(message: &str) -> String {
    serde_json::json!({ "error": message }).to_string()
}

/// Put an `ERROR` leaf in `out` for every place that the grammar could not read and that has none.
/// The engine never calls a file equivalent that has one, and reviews what is outside of them. A
/// projection that leaves one out would make the review claim that it has seen all of the file.
fn mark_errors(root: Node<'_>, out: &mut CstNode) {
    if !root.has_error() {
        return;
    }
    let place = |n: &CstNode| (n.start_line, n.start_col, n.end_line, n.end_col);
    let marked: std::collections::HashSet<_> = out
        .walk()
        .filter(|n| n.node_type == "ERROR")
        .map(place)
        .collect();
    let mut cursor = root.walk();
    loop {
        let node = cursor.node();
        // A missing token without a name is in no node: the node around it is what is known.
        let hides_an_error = || {
            let mut below = node.walk();
            node.has_error()
                && !node
                    .children(&mut below)
                    .any(|child| child.has_error() || child.is_missing())
        };
        if (node != root && (node.is_error() || node.is_missing())) || hides_an_error() {
            let error = leaf("ERROR", "ERROR", node);
            if !marked.contains(&place(&error)) {
                out.children.push(error);
            }
        }
        if node.has_error() && cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return;
            }
        }
    }
}

/// `source` with the block comments that stand between two tokens of one line written as spaces, or
/// `None` when it has none. To Groovy they are spaces, but the grammar does not see that
/// `agent /* here */ any` is a command. No position changes.
fn without_inline_comments(root: Node<'_>, source: &str) -> Option<String> {
    let mut out = source.as_bytes().to_vec();
    let mut changed = false;
    let mut cursor = root.walk();
    loop {
        let node = cursor.node();
        if node.kind() == "block_comment"
            && node.start_position().row == node.end_position().row
            && !matches!(out.get(node.end_byte()), None | Some(b'\n' | b'\r'))
        {
            out[node.byte_range()].fill(b' ');
            changed = true;
        }
        if cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return changed.then(|| String::from_utf8(out).ok()).flatten();
            }
        }
    }
}

fn parse_source(source: &str) -> Result<CstNode, String> {
    let mut parser = tree_sitter::Parser::new();
    parser
        .set_language(&dekobon_tree_sitter_groovy::LANGUAGE.into())
        .map_err(|_| "Failed to load groovy grammar".to_string())?;
    let mut tree = parser
        .parse(source, None)
        .ok_or_else(|| "Parse failed".to_string())?;
    let blanked = without_inline_comments(tree.root_node(), source);
    let source = blanked.as_deref().unwrap_or(source);
    if blanked.is_some() {
        tree = parser
            .parse(source, None)
            .ok_or_else(|| "Parse failed".to_string())?;
    }
    let root = tree.root_node();
    let mut out = project(root, source.as_bytes(), 0);
    mark_errors(root, &mut out);
    Ok(out)
}

fn process_impl(source: &str) -> String {
    let root = match parse_source(source) {
        Ok(root) => root,
        Err(error) => return error_envelope(&error),
    };
    let mut memo = std::collections::HashMap::new();
    let tree = convert_semantic_classed_with(
        &root,
        "0",
        None,
        &mut memo,
        &|_| false,
        &|_| true,
        &is_class_like,
        &is_method_like,
        &label_for,
        &HashOptions::IDENTITY,
    );
    let json = tree.as_ref().map(serde_json::to_string);
    // An instance reads one or two files and is then dropped by the host. Freeing the trees piece by
    // piece before that costs fuel and gives nothing back.
    std::mem::forget((root, memo, tree));
    match json {
        Some(Ok(json)) => json,
        Some(Err(error)) => error_envelope(&format!("Serialisation error: {error}")),
        None => error_envelope("Empty semantic tree"),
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

    fn labels(src: &str) -> Vec<(String, String)> {
        shape(src)
    }

    fn differ(old: &str, new: &str) {
        assert_ne!(labels(old), labels(new), "{old} and {new} read the same");
    }

    /// Found with generated edits: a literal whose only child is an unnamed token was labelled
    /// `boolean_literal`, so `true` -> `false` in an `if` was called equivalent.
    #[test]
    fn a_word_or_operator_that_changes_is_in_a_label() {
        for (old, new) in [
            ("if (a) { return true }", "if (a) { return false }"),
            ("a instanceof B", "a !instanceof B"),
            ("a in b", "a !in b"),
            ("a?.b", "a.b"),
            ("a*.b", "a.b"),
            ("a.@b", "a.b"),
            ("a.&b", "a.b"),
            ("a ?: b", "a && b"),
            ("a == b", "a === b"),
            ("a =~ b", "a ==~ b"),
            ("a..b", "a..<b"),
            ("a <=> b", "a <= b"),
            ("x += 1", "x -= 1"),
            ("++x", "--x"),
            ("static int x = 1", "final int x = 1"),
            ("class A { private int x }", "class A { public int x }"),
            ("import a.b", "import static a.b"),
            ("import a.b", "import a.b.*"),
            ("import a.b", "import a.b as c"),
            ("List<? extends A> x = b", "List<? super A> x = b"),
            ("int[] x = b", "int[][] x = b"),
            ("f 1, 2", "f 2, 1"),
            ("x = /a b/", "x = /a  b/"),
            ("x = \"${a} b\"", "x = \"${a}  b\""),
        ] {
            differ(old, new);
        }
    }

    /// Text of a script that Groovy reads the same, so the review must stay empty.
    #[test]
    fn layout_and_comments_change_no_label() {
        for (old, new) in [
            ("f(a, b)", "f(a,\n    b)"),
            ("x = \"${f(a, b)}\"", "x = \"${f( a,\n   b )}\""),
            (
                "Map<String,Integer> m = [:]",
                "Map< String, /* k */ Integer > m = [:]",
            ),
            ("def f() { a }", "def f() {\n    // note\n    a /* b */\n}"),
            ("println a, b", "println  a,\n  b"),
            // The grammar alone reads these as two statements.
            ("agent any", "agent /* note */ any"),
            ("a.b 'x', c: 1", "a.b /* é */ 'x', /* d */ c: 1"),
        ] {
            assert_eq!(labels(old), labels(new), "{old} and {new}");
            assert_eq!(tree(old)["structural_hash"], tree(new)["structural_hash"]);
        }
    }

    /// `println a` and `println(a)` are the same call, also as a statement.
    #[test]
    fn a_command_is_a_call() {
        assert_eq!(labels("println a, 1\n"), labels("println(a, 1)\n"));
        assert_eq!(labels("if (x) println a\n"), labels("if (x) println(a)\n"));
        assert_eq!(
            labels("def y = foo.bar 1\n"),
            labels("def y = foo.bar(1)\n")
        );
    }

    #[test]
    fn a_name_in_a_string_is_the_name_without_its_dollar() {
        let f = all_facts("x = \"a $name\"\n");
        assert!(has(&f, "identifier", "name", [0, 8, 0, 12]), "{f:?}");
    }

    /// Code of the kinds that the previous grammar could not read: 83 of 100 real files had some.
    #[test]
    fn common_groovy_is_read() {
        for source in [
            "class A extends B<C> {\n    private final List rows = []\n}\n",
            "task run(type: Exec) {\n    commandLine 'a', 'b'\n}\n",
            "dependencies {\n    implementation \"a:b:$v\"\n    api(project(':x')) { transitive = false }\n}\n",
            "def \"adds two numbers\"() {\n    expect:\n    a + b == c\n\n    where:\n    a | b || c\n    1 | 2 || 3\n}\n",
            "pipeline {\n    agent any\n    stages {\n        stage('Build') { steps { sh 'make' } }\n    }\n}\n",
            "trait T<X> {\n    abstract void write(X x)\n}\n",
            "def (a, b) = [1, 2]\n",
            "x = y?.z ?: w*.v\n",
            "try { a() } catch (IOException | Error e) { throw e }\n",
        ] {
            let out = process_impl(source);
            assert!(!out.contains("\"error\""), "{source}\n{out}");
        }
    }

    /// What is too deep is one label. It must not run two operators together.
    #[test]
    fn a_cut_tree_keeps_its_operators_apart() {
        let nested = |inner: &str| format!("x = {}{inner}{}\n", "[".repeat(70), "]".repeat(70));
        differ(&nested("a + ++b"), &nested("a++ + b"));
        differ("x = new int[1][]\n", "x = new int[1][][]\n");
    }

    #[test]
    fn a_word_or_arrow_without_a_node_is_kept() {
        differ("for (final a in b) {}\n", "for (a in b) {}\n");
        differ(
            "switch (a) { default -> b() }\n",
            "switch (a) { default: b() }\n",
        );
    }

    /// The engine reviews what is outside of the `ERROR` nodes, and never calls such a file equivalent.
    #[test]
    fn what_cannot_be_read_is_an_error_node_beside_the_rest() {
        fn collect(n: &serde_json::Value, out: &mut Vec<(String, String)>) {
            let text = |key: &str| n[key].as_str().unwrap_or_default().to_string();
            out.push((text("node_type"), text("label")));
            for child in n["children"].as_array().into_iter().flatten() {
                collect(child, out);
            }
        }
        let nodes = |src: &str| {
            let value: serde_json::Value = serde_json::from_str(&process_impl(src)).unwrap();
            assert!(value.get("error").is_none(), "{value}");
            let mut out = Vec::new();
            collect(&value, &mut out);
            out
        };
        let errors = |src: &str| nodes(src).iter().filter(|n| n.0 == "ERROR").count();
        let source = "def first(int a) {\n    return a\n}\nclass Box extends Base {\n    def middle(int a) { return a > 0 ? a + 1 : \"x ${a.b}\" }\n}\ndef last() {\n    [1].collect { it * 2 }\n}\n";
        assert_eq!(errors(source), 0);

        let broken = nodes(&source.replace("a + 1", "a + ) 1"));
        assert!(broken.iter().any(|n| n.0 == "ERROR"), "{broken:?}");
        for name in ["first", "last"] {
            assert!(broken.iter().any(|n| n.1 == name), "{name}: {broken:?}");
        }

        // Wherever the grammar fails, also in a part that the tree does not keep as it is.
        for (at, _) in source.char_indices() {
            for text in [
                source[..at].to_string(),
                format!("{} ) {}", &source[..at], &source[at..]),
                format!("{} = {}", &source[..at], &source[at..]),
            ] {
                let mut parser = tree_sitter::Parser::new();
                parser
                    .set_language(&dekobon_tree_sitter_groovy::LANGUAGE.into())
                    .unwrap();
                if parser.parse(&text, None).unwrap().root_node().has_error() {
                    assert!(errors(&text) > 0, "{text}");
                }
            }
        }
    }

    #[test]
    fn a_tree_that_is_too_deep_keeps_its_tokens() {
        let nested = |inner: &str| format!("x = {}{inner}{}\n", "[".repeat(300), "]".repeat(300));
        differ(&nested("a"), &nested("b"));
        assert_eq!(labels(&nested("a")), labels(&nested(" /* c */ a ")));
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

    /// Deepest JSON nesting the host reads back from a plugin (serde_json's default recursion
    /// limit).
    const MAX_OUTPUT_JSON_DEPTH: usize = 128;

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
