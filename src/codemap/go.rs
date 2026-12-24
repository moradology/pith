//! Go codemap extraction using tree-sitter.

use std::collections::{HashMap, HashSet};

use smallvec::SmallVec;
use tree_sitter::{Node, Parser, Tree};

use super::{
    find_child_by_kind, node_text, one_line, one_line_range, syntax_error, with_go_parser,
    Declaration, ExtractOptions, Extraction, Field, Import, Location, Member, Visibility,
};

/// Longest initializer kept in a const or var header.
const MAX_VALUE_CHARS: usize = 80;

/// Extract imports and declarations from Go source code.
pub fn extract(content: &str, options: &ExtractOptions) -> Result<Extraction, String> {
    with_go_parser(|parser| {
        let tree = parse(parser, content).ok_or_else(|| "failed to parse".to_string())?;

        let mut imports = Vec::new();
        let mut items = Vec::new();

        extract_from_node(tree.root_node(), content, options, &mut imports, &mut items);

        let found = items.len();
        if !options.include_private {
            items.retain(|(_, decl)| decl.is_public());
        }
        let hidden = found - items.len();

        Ok(Extraction {
            imports,
            declarations: attach_methods(items),
            parse_error: syntax_error(tree.root_node()),
            hidden,
        })
    })?
}

/// Parse `content`. The grammar does not know generic aliases (Go 1.24), so the
/// `=` of `type A[T any] = B[T]` is blanked for it.
///
/// Byte offsets do not change, so the resulting tree still describes `content`.
fn parse(parser: &mut Parser, content: &str) -> Option<Tree> {
    let tree = parser.parse(content, None)?;
    let root = tree.root_node();
    if !root.has_error() {
        return Some(tree);
    }

    let mut masked = content.to_string();
    for declaration in root.children(&mut root.walk()) {
        if declaration.kind() != "type_declaration" || !declaration.has_error() {
            continue;
        }
        for spec in declaration.children(&mut declaration.walk()) {
            let sign = find_child_by_kind(spec, "ERROR").map(|e| e.byte_range());
            if let Some(sign) = sign.filter(|s| content.get(s.clone()) == Some("=")) {
                masked.replace_range(sign, " ");
            }
        }
    }
    if masked == content {
        return Some(tree);
    }
    parser.parse(masked, None).or(Some(tree))
}

/// A top-level declaration and, for methods, the name of the receiver's type.
type Item = (Option<String>, Declaration);

fn extract_from_node(
    node: Node,
    content: &str,
    options: &ExtractOptions,
    imports: &mut Vec<Import>,
    items: &mut Vec<Item>,
) {
    let mut found = Vec::new();

    for child in node.children(&mut node.walk()) {
        match child.kind() {
            "import_declaration" => extract_imports(child, content, imports),
            "function_declaration" | "method_declaration" => {
                if let Some(func) = extract_function(child, content, options) {
                    let receiver = child
                        .child_by_field_name("receiver")
                        .and_then(|r| find_child_by_kind(r, "parameter_declaration"))
                        .and_then(|p| p.child_by_field_name("type"))
                        .and_then(|ty| base_type_name(ty, content));
                    found.push((receiver, func));
                }
            }
            "type_declaration" => {
                let specs = child.children(&mut child.walk()).collect::<Vec<_>>();
                let types = specs
                    .into_iter()
                    .filter(|spec| matches!(spec.kind(), "type_spec" | "type_alias"))
                    .filter_map(|spec| extract_type_spec(spec, content, options));
                found.extend(types.map(|decl| (None, decl)));
            }
            "const_declaration" => extract_consts(child, content, options, &mut found),
            "var_declaration" => extract_vars(child, content, options, &mut found),
            // Keep what the parser did recognize around a syntax error.
            "ERROR" => extract_from_node(child, content, options, imports, &mut found),
            _ => {}
        }
        // The blank identifier declares nothing that can be referred to.
        items.extend(found.drain(..).filter(|(_, decl)| decl.name() != "_"));
    }
}

/// Move methods into the struct they belong to when it is among `items`.
///
/// Other methods stay where they are, in source order. That includes exported
/// methods of a struct that was left out for being unexported: a caller can
/// still reach them through a value returned by an exported function.
fn attach_methods(items: Vec<Item>) -> Vec<Declaration> {
    let structs: HashSet<String> = items
        .iter()
        .filter(|(_, decl)| matches!(decl, Declaration::Struct { .. }))
        .map(|(_, decl)| decl.name().to_string())
        .collect();

    let mut declarations = Vec::new();
    let mut attached: HashMap<String, Vec<Declaration>> = HashMap::new();
    for (receiver, decl) in items {
        match receiver {
            Some(name) if structs.contains(&name) => attached.entry(name).or_default().push(decl),
            _ => declarations.push(decl),
        }
    }

    for decl in &mut declarations {
        if let Declaration::Struct { name, methods, .. } = decl {
            *methods = attached.remove(name).unwrap_or_default();
        }
    }
    declarations
}

fn extract_imports(node: Node, content: &str, imports: &mut Vec<Import>) {
    for child in node.children(&mut node.walk()) {
        match child.kind() {
            "import_spec_list" => extract_imports(child, content, imports),
            "import_spec" => {
                if let Some(path) = child.child_by_field_name("path") {
                    imports.push(Import {
                        source: node_text(path, content)
                            .trim_matches(['"', '`'])
                            .to_string(),
                        items: SmallVec::new(),
                        statement: one_line(child, content),
                    });
                }
            }
            _ => {}
        }
    }
}

fn extract_function(node: Node, content: &str, options: &ExtractOptions) -> Option<Declaration> {
    let name = node_text(node.child_by_field_name("name")?, content);
    // Functions implemented outside Go have no body.
    let end = node
        .child_by_field_name("body")
        .map_or(node.end_byte(), |body| body.start_byte());

    let signature = source_until(node, end, content);
    let is_test = is_test_signature(&name, &signature);
    Some(Declaration::Function {
        signature,
        visibility: go_visibility(&name),
        name,
        location: location(node),
        is_async: false, // Go doesn't have async keyword
        is_test,
        doc: leading_doc(node, content, options),
    })
}

/// Whether `go test` would run this function: `func TestX(t *testing.T)`.
fn is_test_signature(name: &str, signature: &str) -> bool {
    let is_named_so = ["Test", "Benchmark", "Fuzz"].iter().any(|prefix| {
        name.strip_prefix(prefix)
            .is_some_and(|rest| !rest.starts_with(char::is_lowercase))
    });
    // Neither a receiver, nor further parameters, nor a result.
    let parameter = signature
        .strip_prefix("func ")
        .and_then(|s| s.trim_start().strip_prefix(name)?.strip_prefix('('))
        .and_then(|s| s.trim_end().strip_suffix(')'));
    is_named_so && parameter.is_some_and(|p| p.contains("*testing.") && !p.contains([',', ')']))
}

/// Extract a `type_spec` (`type X Y`) or a `type_alias` (`type X = Y`).
fn extract_type_spec(node: Node, content: &str, options: &ExtractOptions) -> Option<Declaration> {
    let name = node_text(node.child_by_field_name("name")?, content);
    let ty = node.child_by_field_name("type")?;
    let visibility = go_visibility(&name);
    let location = location(node);
    let doc = spec_doc(node, content, options);

    let body = match ty.kind() {
        "struct_type" => find_child_by_kind(ty, "field_declaration_list"),
        "interface_type" => find_child_by_kind(ty, "{"),
        _ => None,
    };
    let end = body.map_or(node.end_byte(), |body| body.start_byte());
    // The `=` of a generic alias may have been masked for the parser.
    let masked_alias = node
        .child_by_field_name("type_parameters")
        .map(|params| params.end_byte())
        .filter(|&end| content[end..ty.start_byte()].trim_start().starts_with('='));
    let header = match masked_alias {
        Some(left_end) => format!(
            "type {} = {}",
            source_until(node, left_end, content),
            source_until(ty, end, content)
        ),
        None => format!("type {}", source_until(node, end, content)),
    };

    Some(match ty.kind() {
        "struct_type" => Declaration::Struct {
            name,
            header,
            fields: body
                .map(|list| extract_fields(list, content, options))
                .unwrap_or_default(),
            visibility,
            location,
            methods: Vec::new(),
            implements: Vec::new(),
            doc,
        },
        "interface_type" => Declaration::Interface {
            name,
            header,
            members: body_items(ty)
                .into_iter()
                .map(|m| Member::new(source(m, content), spec_doc(m, content, options)))
                .collect(),
            visibility,
            location,
            doc,
        },
        _ => Declaration::TypeAlias {
            name,
            header,
            target: source(ty, content),
            visibility,
            location,
            doc,
        },
    })
}

/// Extract struct fields, one per name. An embedded field has an empty name.
fn extract_fields(list: Node, content: &str, options: &ExtractOptions) -> Vec<Field> {
    let mut fields = Vec::new();

    for node in list.children(&mut list.walk()) {
        if node.kind() != "field_declaration" {
            continue;
        }
        let Some(ty) = node.child_by_field_name("type") else {
            continue;
        };
        let doc = spec_doc(node, content, options);

        let names = names(node, content);
        if names.is_empty() {
            fields.push(Field {
                cfg: String::new(),
                name: String::new(),
                ty: field_source(node, content), // includes the `*` of a pointer
                visibility: go_visibility(&base_type_name(ty, content).unwrap_or_default()),
                doc,
            });
            continue;
        }
        for name in names {
            fields.push(Field {
                cfg: String::new(),
                visibility: go_visibility(&name),
                name,
                ty: source(ty, content),
                doc: doc.clone(),
            });
        }
    }

    fields
}

fn extract_vars(node: Node, content: &str, options: &ExtractOptions, items: &mut Vec<Item>) {
    for spec in node.children(&mut node.walk()) {
        match spec.kind() {
            "var_spec_list" => extract_vars(spec, content, options, items),
            "var_spec" => {
                let init = Initializer::of(spec);
                extract_value_spec("var", spec, &init, 0, content, options, items);
            }
            _ => {}
        }
    }
}

fn extract_consts(node: Node, content: &str, options: &ExtractOptions, items: &mut Vec<Item>) {
    let specs: Vec<_> = node
        .children(&mut node.walk())
        .filter(|c| c.kind() == "const_spec")
        .collect();

    // A spec without a value repeats the type and value of the one before it.
    let mut init = Initializer::default();
    for (iota, spec) in specs.into_iter().enumerate() {
        if spec.child_by_field_name("value").is_some() {
            init = Initializer::of(spec);
        }
        extract_value_spec("const", spec, &init, iota, content, options, items);
    }
}

/// The type and values given to the names of a const or var spec.
#[derive(Default)]
struct Initializer<'a> {
    ty: Option<Node<'a>>,
    values: Vec<Node<'a>>,
}

impl<'a> Initializer<'a> {
    fn of(spec: Node<'a>) -> Self {
        let values = spec.child_by_field_name("value").map(|list| {
            list.named_children(&mut list.walk())
                .filter(|v| v.kind() != "comment")
                .collect()
        });
        Self {
            ty: spec.child_by_field_name("type"),
            values: values.unwrap_or_default(),
        }
    }
}

/// Extract a const or var spec, one declaration per name.
fn extract_value_spec(
    keyword: &str,
    spec: Node,
    init: &Initializer,
    iota: usize,
    content: &str,
    options: &ExtractOptions,
    items: &mut Vec<Item>,
) {
    let names = names(spec, content);
    let ty = init.ty.map(|ty| source(ty, content)).unwrap_or_default();
    let doc = spec_doc(spec, content, options);

    for (i, name) in names.iter().enumerate() {
        let mut header = format!("{keyword} {name}");
        let value = if init.values.len() == names.len() {
            init.values.get(i)
        } else {
            // One call initializes all names. For A alone, `var A, B = f()`
            // amounts to `var A, _ = f()`.
            if !init.values.is_empty() {
                let mut list = vec!["_"; names.len()];
                list[i] = name;
                header = format!("{keyword} {}", list.join(", "));
            }
            init.values.first()
        };
        if !ty.is_empty() {
            header.push(' ');
            header.push_str(&ty);
        }
        if let Some(value) = value {
            header.push_str(" = ");
            header.push_str(&short_value(*value, iota, content));
        }

        items.push((
            None,
            Declaration::Const {
                name: name.clone(),
                header,
                ty: ty.clone(),
                visibility: go_visibility(name),
                location: location(spec),
                doc: doc.clone(),
            },
        ));
    }
}

/// An initializer on one line, with long parts elided as `...`.
///
/// `iota` counts specs within a group, which a header of its own does not show,
/// so it is replaced by its value except where that is zero.
fn short_value(node: Node, iota: usize, content: &str) -> String {
    let render = |elide: bool| {
        let replacements = replacements(node, node.end_byte(), content, |n| match n.kind() {
            "iota" if iota > 0 => Some(iota.to_string()),
            "literal_value" | "block" if elide => Some("{...}".to_string()),
            _ => None,
        });
        // Bail out early on huge expressions, such as generated string tables.
        let replaced: usize = replacements.iter().map(|(n, _)| n.byte_range().len()).sum();
        if node.byte_range().len().saturating_sub(replaced) > 8 * MAX_VALUE_CHARS {
            return None;
        }
        let text = splice(node, node.end_byte(), &replacements, content);
        (text.chars().count() <= MAX_VALUE_CHARS && !text.contains('\n')).then_some(text)
    };

    let single_line = node.start_position().row == node.end_position().row;
    let full = if single_line { render(false) } else { None };
    full.or_else(|| render(true))
        .unwrap_or_else(|| "...".to_string())
}

/// The names declared by a field, const or var spec.
fn names(node: Node, content: &str) -> Vec<String> {
    node.children_by_field_name("name", &mut node.walk())
        .filter(|n| n.is_named()) // the grammar also tags the commas
        .map(|n| node_text(n, content))
        .collect()
}

/// The type name behind pointers, parentheses, packages and type arguments.
fn base_type_name(ty: Node, content: &str) -> Option<String> {
    let inner = match ty.kind() {
        "type_identifier" => return Some(node_text(ty, content)),
        "qualified_type" => ty.child_by_field_name("name"),
        "generic_type" => ty.child_by_field_name("type"),
        "pointer_type" | "parenthesized_type" => ty
            .named_children(&mut ty.walk())
            .find(|c| c.kind() != "comment"),
        _ => None,
    };
    base_type_name(inner?, content)
}

/// The members of a `struct_type` or `interface_type`.
fn body_items(ty: Node) -> Vec<Node> {
    let list = find_child_by_kind(ty, "field_declaration_list").unwrap_or(ty);
    list.children(&mut list.walk())
        .filter(|c| matches!(c.kind(), "field_declaration" | "method_elem" | "type_elem"))
        .collect()
}

/// A struct field as written, without its tag.
fn field_source(field: Node, content: &str) -> String {
    let end = field
        .child_by_field_name("tag")
        .map_or(field.end_byte(), |tag| tag.start_byte());
    source_until(field, end, content)
}

/// Source text of `node` on one line.
fn source(node: Node, content: &str) -> String {
    source_until(node, node.end_byte(), content)
}

/// Source text of `node` up to byte `end`, on one line.
///
/// Unlike plain [`one_line_range`], this separates the members of anonymous
/// struct and interface types with `;`, which Go infers from line breaks.
fn source_until(node: Node, end: usize, content: &str) -> String {
    let replacements = replacements(node, end, content, |_| None);
    splice(node, end, &replacements, content)
}

/// Collect the outermost nodes before `end` whose text is to be replaced: those
/// `replace` returns a text for, and struct and interface types.
fn replacements<'a>(
    node: Node<'a>,
    end: usize,
    content: &str,
    replace: impl Fn(Node) -> Option<String>,
) -> Vec<(Node<'a>, String)> {
    let mut found = Vec::new();
    // Not recursive: long chains of operators nest arbitrarily deep.
    let mut stack = vec![node];
    while let Some(node) = stack.pop() {
        if node.start_byte() >= end {
            continue;
        }
        if node.end_byte() <= end {
            if let Some(text) = replace(node) {
                found.push((node, text));
                continue;
            }
            if let "struct_type" | "interface_type" = node.kind() {
                let keyword = node.kind().trim_end_matches("_type");
                let members: Vec<_> = body_items(node)
                    .into_iter()
                    .map(|m| field_source(m, content))
                    .collect();
                let text = if members.is_empty() {
                    format!("{keyword}{{}}")
                } else {
                    format!("{keyword}{{ {} }}", members.join("; "))
                };
                found.push((node, text));
                continue;
            }
        }
        let first = stack.len();
        stack.extend(node.children(&mut node.walk()));
        stack[first..].reverse();
    }
    found
}

/// Source text of `node` up to `end` on one line, with `replacements` applied.
fn splice(node: Node, end: usize, replacements: &[(Node, String)], content: &str) -> String {
    let mut out = String::new();
    let mut push = |text: &str, spaced: bool| {
        let hugging = out.is_empty() || out.ends_with(['(', '[']) || text.starts_with([')', ']']);
        if spaced && !hugging && !text.is_empty() {
            out.push(' ');
        }
        out.push_str(text);
    };

    let mut pos = node.start_byte();
    let mut spaced = false;
    for (replaced, text) in replacements {
        let between = &content[pos..replaced.start_byte()];
        let before = one_line_range(node, pos, replaced.start_byte(), content);
        push(&before, spaced || between.starts_with(char::is_whitespace));
        push(text, between.ends_with(char::is_whitespace));
        pos = replaced.end_byte();
        spaced = false;
    }
    let rest = one_line_range(node, pos, end, content);
    push(&rest, content[pos..end].starts_with(char::is_whitespace));
    out
}

/// Doc of a field, interface member, or type, const or var spec: the comment
/// above it, or else the one after it on the same line.
fn spec_doc(node: Node, content: &str, options: &ExtractOptions) -> Option<String> {
    if !options.include_docs {
        return None;
    }

    // The comments of an ungrouped spec are next to the declaration around it.
    let node = match node.parent() {
        Some(parent)
            if matches!(
                parent.kind(),
                "type_declaration" | "const_declaration" | "var_declaration"
            ) && find_child_by_kind(parent, "(").is_none() =>
        {
            parent
        }
        _ => node,
    };

    leading_doc(node, content, options).or_else(|| {
        let comment = node.next_named_sibling().filter(|next| {
            next.kind() == "comment" && next.start_position().row == node.end_position().row
        })?;
        comment_text(&[comment], content)
    })
}

/// The comment block directly above `node`, without a blank line in between.
fn leading_doc(node: Node, content: &str, options: &ExtractOptions) -> Option<String> {
    if !options.include_docs {
        return None;
    }

    let mut comments = Vec::new();
    let mut below = node;
    while let Some(prev) = below.prev_named_sibling() {
        let adjacent = prev.end_position().row + 1 == below.start_position().row;
        // A comment after code belongs to that code.
        let line_start = content[..prev.start_byte()]
            .rfind('\n')
            .map_or(0, |i| i + 1);
        let own_line = content[line_start..prev.start_byte()].trim().is_empty();
        if prev.kind() != "comment" || !adjacent || !own_line {
            break;
        }
        comments.push(prev);
        below = prev;
    }
    comments.reverse();
    comment_text(&comments, content)
}

/// Text of a comment group without comment markers and directives.
fn comment_text(comments: &[Node], content: &str) -> Option<String> {
    let mut lines = Vec::new();
    for comment in comments {
        let text = node_text(*comment, content);
        if let Some(line) = text.strip_prefix("//") {
            if !is_directive(line) {
                let line = line.strip_prefix(' ').unwrap_or(line);
                lines.push(line.trim_end().to_string());
            }
        } else {
            let text = text.strip_prefix("/*").unwrap_or(&text);
            let text = text.strip_suffix("*/").unwrap_or(text).trim();
            lines.extend(text.lines().map(|l| l.trim_end().to_string()));
        }
    }

    let doc = lines.join("\n");
    let doc = doc.trim_matches('\n');
    (!doc.is_empty()).then(|| doc.to_string())
}

/// Whether a `//` comment is an instruction to a tool, like `//go:noinline`.
/// Those have no space after the slashes.
fn is_directive(text: &str) -> bool {
    let tool_prefix = |prefix: &str| {
        !prefix.is_empty()
            && prefix
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    };
    text == "nolint"
        || ["line ", "extern ", "export ", "nolint "]
            .iter()
            .any(|p| text.starts_with(p))
        || text.split_once(':').is_some_and(|(prefix, rest)| {
            tool_prefix(prefix) && rest.starts_with(|c: char| c.is_ascii_alphanumeric())
        })
}

fn location(node: Node) -> Location {
    Location::new(node.start_position().row + 1, node.end_position().row + 1)
}

/// Go visibility is determined by capitalization of the first letter.
fn go_visibility(name: &str) -> Visibility {
    if name.chars().next().is_some_and(|c| c.is_uppercase()) {
        Visibility::Public
    } else {
        Visibility::Private
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_function() {
        let code = r"
package main

// Process handles the input.
func Process(input string) (string, error) {
    return input, nil
}
";
        let opts = ExtractOptions {
            include_docs: true,
            ..Default::default()
        };
        let (_, decls) = extract(code, &opts).unwrap().into_parts();
        assert_eq!(decls.len(), 1);

        match &decls[0] {
            Declaration::Function {
                name,
                visibility,
                doc,
                ..
            } => {
                assert_eq!(name, "Process");
                assert_eq!(*visibility, Visibility::Public);
                assert!(doc.is_some());
            }
            _ => panic!("expected function"),
        }
    }

    #[test]
    fn test_extract_struct() {
        let code = r"
package main

type Config struct {
    Name    string
    Timeout int
}
";
        let (_, decls) = extract(code, &ExtractOptions::default())
            .unwrap()
            .into_parts();
        assert_eq!(decls.len(), 1);

        match &decls[0] {
            Declaration::Struct { name, fields, .. } => {
                assert_eq!(name, "Config");
                assert_eq!(fields.len(), 2);
            }
            _ => panic!("expected struct"),
        }
    }

    #[test]
    fn test_extract_interface() {
        let code = r"
package main

type Handler interface {
    Handle(req Request) Response
    Name() string
}
";
        let (_, decls) = extract(code, &ExtractOptions::default())
            .unwrap()
            .into_parts();
        assert_eq!(decls.len(), 1);

        match &decls[0] {
            Declaration::Interface {
                name,
                members,
                visibility,
                ..
            } => {
                assert_eq!(name, "Handler");
                assert_eq!(members.len(), 2);
                assert_eq!(*visibility, Visibility::Public);
            }
            _ => panic!("expected interface"),
        }
    }

    #[test]
    fn test_extract_import() {
        let code = r#"
package main

import (
    "fmt"
    "net/http"
)
"#;
        let (imports, _) = extract(code, &ExtractOptions::default())
            .unwrap()
            .into_parts();
        assert_eq!(imports.len(), 2);
        assert_eq!(imports[0].source, "fmt");
        assert_eq!(imports[1].source, "net/http");
    }

    #[test]
    fn test_go_visibility() {
        let code = r"
package main

func PublicFunc() {}
func privateFunc() {}
";
        let opts = ExtractOptions {
            include_private: true,
            include_tests: true,
            ..Default::default()
        };
        let (_, decls) = extract(code, &opts).unwrap().into_parts();
        assert_eq!(decls.len(), 2);

        assert_eq!(decls[0].visibility(), Visibility::Public);
        assert_eq!(decls[1].visibility(), Visibility::Private);
    }

    #[test]
    fn test_extract_method() {
        let code = r"
package main

func (h *Handler) Handle(req Request) Response {
    return Response{}
}
";
        let (_, decls) = extract(code, &ExtractOptions::default())
            .unwrap()
            .into_parts();
        assert_eq!(decls.len(), 1);

        match &decls[0] {
            Declaration::Function {
                name, signature, ..
            } => {
                assert_eq!(name, "Handle");
                assert!(signature.contains("*Handler"));
            }
            _ => panic!("expected function"),
        }
    }

    fn declarations(code: &str, include_private: bool) -> Vec<Declaration> {
        let options = ExtractOptions {
            include_docs: true,
            include_private,
            include_tests: include_private,
        };
        extract(code, &options).unwrap().declarations
    }

    fn headers(code: &str, include_private: bool) -> Vec<String> {
        declarations(code, include_private)
            .iter()
            .map(|d| d.header().to_string())
            .collect()
    }

    /// Fields as `(name, type, visibility)`.
    fn fields(decl: &Declaration) -> Vec<(&str, &str, Visibility)> {
        match decl {
            Declaration::Struct { fields, .. } => fields
                .iter()
                .map(|f| (f.name.as_str(), f.ty.as_str(), f.visibility))
                .collect(),
            other => panic!("expected struct, got {other:?}"),
        }
    }

    fn members(decl: &Declaration) -> Vec<&str> {
        match decl {
            Declaration::Interface { members, .. } => {
                members.iter().map(|m| m.signature.as_str()).collect()
            }
            other => panic!("expected interface, got {other:?}"),
        }
    }

    #[test]
    fn signatures_are_complete() {
        let code = r"
package a
func None() {}
func Single() error { return nil }
func Pair() (int, error) { return 0, nil }
func Named() (n int, err error) { return }
func Chan() <-chan int { return nil }
func Fn() func(int) (string, error) { return nil }
func Asm(a, b int) int
func Map[T, U any](xs []T, f func(T) U) []U { return nil }
func (l Level) String() string { return `` }
func Wrapped(
	ctx context.Context, // the context
	opts struct {
		A int `json:`
		B string
	},
	args ...string,
) (
	int,
	error,
) {
	return 0, nil
}
";
        assert_eq!(
            headers(code, false),
            [
                "func None()",
                "func Single() error",
                "func Pair() (int, error)",
                "func Named() (n int, err error)",
                "func Chan() <-chan int",
                "func Fn() func(int) (string, error)",
                "func Asm(a, b int) int",
                "func Map[T, U any](xs []T, f func(T) U) []U",
                "func (l Level) String() string",
                "func Wrapped(ctx context.Context, opts struct{ A int; B string }, args ...string) (int, error)",
            ]
        );
    }

    #[test]
    fn methods_belong_to_their_struct() {
        let code = r"
package a
func (l *List[T]) Push(v T) {}
type List[T any] struct{ head *T }
func (l List[_]) len() int { return 0 }
func (o *Other) Do() {}
type hidden struct{}
func (h *hidden) Close() {}
";
        let decls = declarations(code, true);
        let names: Vec<_> = decls.iter().map(Declaration::header).collect();
        assert_eq!(
            names,
            [
                "type List[T any] struct",
                "func (o *Other) Do()",
                "type hidden struct"
            ]
        );
        let methods: Vec<_> = decls[0].children().iter().map(|m| m.header()).collect();
        assert_eq!(
            methods,
            ["func (l *List[T]) Push(v T)", "func (l List[_]) len() int"]
        );
        assert_eq!(decls[0].children()[0].location(), Location::single_line(3));

        // Exported methods survive when their unexported struct is left out.
        assert_eq!(
            headers(code, false),
            [
                "type List[T any] struct",
                "func (o *Other) Do()",
                "func (h *hidden) Close()"
            ]
        );
    }

    #[test]
    fn struct_fields_are_complete() {
        use Visibility::{Private, Public};

        let code = r#"
package a
type S struct {
	http.Handler
	*Base `json:"base"`
	Gen[int]
	base
	X, y int
	Opts struct {
		A int `json:"a"`
		B string
	}
	Cb func(a int) (int, error)
}
"#;
        assert_eq!(
            fields(&declarations(code, true)[0]),
            [
                ("", "http.Handler", Public),
                ("", "*Base", Public),
                ("", "Gen[int]", Public),
                ("", "base", Private),
                ("X", "int", Public),
                ("y", "int", Private),
                ("Opts", "struct{ A int; B string }", Public),
                ("Cb", "func(a int) (int, error)", Public),
            ]
        );
    }

    #[test]
    fn interface_members_are_complete() {
        let code = r"
package a
type Reader[T any] interface {
	io.Reader // embedded
	// Read reads.
	Read(
		v T,
	) (n int, err error)
}
type Number interface { ~int | ~float64 }
";
        let decls = declarations(code, false);
        assert_eq!(decls[0].header(), "type Reader[T any] interface");
        assert_eq!(
            members(&decls[0]),
            ["io.Reader", "Read(v T) (n int, err error)"]
        );
        assert_eq!(members(&decls[1]), ["~int | ~float64"]);

        let Declaration::Interface { members, .. } = &decls[0] else {
            panic!("expected interface");
        };
        let docs: Vec<_> = members.iter().map(|m| m.doc.as_deref()).collect();
        assert_eq!(docs, [Some("embedded"), Some("Read reads.")]);
    }

    #[test]
    fn aliases_differ_from_defined_types() {
        let code = r"
package a
type Color int
type Fn[T any] func(T) error
type Any interface{}
type (
	Alias  = map[string]int
	Result = struct{ Ok bool }
	// Needs a newer grammar: parsed as a type_spec with an error in it.
	Generic[T any] = []T
)
";
        let decls = declarations(code, false);
        let headers: Vec<_> = decls.iter().map(Declaration::header).collect();
        assert_eq!(
            headers,
            [
                "type Color int",
                "type Fn[T any] func(T) error",
                "type Any interface",
                "type Alias = map[string]int",
                "type Result = struct",
                "type Generic[T any] = []T",
            ]
        );
        assert_eq!(fields(&decls[4]).len(), 1);
        match &decls[1] {
            Declaration::TypeAlias { target, .. } => assert_eq!(target, "func(T) error"),
            other => panic!("expected type, got {other:?}"),
        }
    }

    #[test]
    fn every_var_is_listed() {
        let code = r#"
package a
var (
	ErrA = errors.New("a")
	ErrB, ErrC error
	handlers map[string]func(int) error
)
var Default *http.Client = nil
var a, B = 1, 2
var C, D = f()
var _ I = (*T)(nil)
"#;
        assert_eq!(
            headers(code, false),
            [
                "var ErrA = errors.New(\"a\")",
                "var ErrB error",
                "var ErrC error",
                "var Default *http.Client = nil",
                "var B = 2",
                "var C, _ = f()",
                "var _, D = f()",
            ]
        );
        let all = headers(code, true);
        assert!(all.contains(&"var handlers map[string]func(int) error".to_string()));
        assert!(!all.iter().any(|h| h.starts_with("var _ ")));
    }

    #[test]
    fn long_initializers_are_elided() {
        let code = format!(
            r#"
package a
var Names = []string{{
	"a",
}}
var Client = &http.Client{{
	Timeout: 1,
}}
var Table = []struct {{
	A int
	B string
}}{{
	{{1, "x"}},
}}
var Once = sync.OnceValue(func() int {{
	return 1
}})
var Re = regexp.MustCompile(
	"^a+$",
)
var Short = []int{{1, 2}}
var Usage = `a
b`
const Long = "{}"
var Sum = {}
"#,
            "x".repeat(100),
            vec!["1"; 50_000].join(" + ")
        );
        assert_eq!(
            headers(&code, false),
            [
                "var Names = []string{...}",
                "var Client = &http.Client{...}",
                "var Table = []struct{ A int; B string }{...}",
                "var Once = sync.OnceValue(func() int {...})",
                "var Re = regexp.MustCompile(\"^a+$\")",
                "var Short = []int{1, 2}",
                "var Usage = ...",
                "const Long = ...",
                "var Sum = ...",
            ]
        );
    }

    #[test]
    fn const_groups_repeat_type_and_value() {
        let code = r#"
package a
const (
	Red Color = iota
	Green
	hidden
	Blue
	Name = "x"
)
const (
	_  = iota
	KB = 1 << (10 * iota)
	// MB is next.
	MB
)
const A, B = 1, "b"
const Timeout time.Duration = 5
"#;
        let decls = declarations(code, false);
        let headers: Vec<_> = decls.iter().map(Declaration::header).collect();
        assert_eq!(
            headers,
            [
                "const Red Color = iota",
                "const Green Color = 1",
                "const Blue Color = 3",
                "const Name = \"x\"",
                "const KB = 1 << (10 * 1)",
                "const MB = 1 << (10 * 2)",
                "const A = 1",
                "const B = \"b\"",
                "const Timeout time.Duration = 5",
            ]
        );
        match &decls[2] {
            Declaration::Const { ty, location, .. } => {
                assert_eq!(ty, "Color");
                assert_eq!(*location, Location::single_line(7));
            }
            other => panic!("expected const, got {other:?}"),
        }
    }

    #[test]
    fn docs_follow_go_conventions() {
        let code = r"
package a

// Server serves.
//
//	s := Server{}
type Server struct { // opening
	X int // the x
	// Y above.
	Y int
	Z int
}

// detached

func NoDoc() {}

var V = 1 // trailing
func AfterTrailing() {}

// Real doc.
//
//go:noinline
func Directive() {}

//go:generate stringer
//nolint
func OnlyDirectives() {}

/*
Blk does.
*/
func Blk() {}

// About the group.
type (
	A struct{ X int } // trailing A
	B struct{ Y int }
	// C above.
	C int
)

// ErrX happens.
var ErrX = f()
";
        let decls = declarations(code, false);
        let docs: Vec<_> = decls.iter().map(|d| (d.name(), d.doc())).collect();
        assert_eq!(
            docs,
            [
                ("Server", Some("Server serves.\n\n\ts := Server{}")),
                ("NoDoc", None),
                ("V", Some("trailing")),
                ("AfterTrailing", None),
                ("Directive", Some("Real doc.")),
                ("OnlyDirectives", None),
                ("Blk", Some("Blk does.")),
                ("A", Some("trailing A")),
                ("B", None),
                ("C", Some("C above.")),
                ("ErrX", Some("ErrX happens.")),
            ]
        );
        let Declaration::Struct { fields, .. } = &decls[0] else {
            panic!("expected struct");
        };
        let docs: Vec<_> = fields.iter().map(|f| f.doc.as_deref()).collect();
        assert_eq!(docs, [Some("the x"), Some("Y above."), None]);

        let undocumented = extract(code, &ExtractOptions::default()).unwrap();
        assert!(undocumented.declarations.iter().all(|d| d.doc().is_none()));
    }

    #[test]
    fn directives_have_no_space() {
        for text in ["go:embed x", "line a.go:1", "export F", "nolint:all"] {
            assert!(is_directive(text), "{text}");
        }
        for text in [" go:embed x", "TODO: x", "see: x", "http://x", "lines"] {
            assert!(!is_directive(text), "{text}");
        }
    }

    #[test]
    fn imports_keep_their_name() {
        let code = r#"
package a
import "fmt"
import (
	m "math" // maths
	_ "net/http/pprof"
	. "strings"
	raw `raw/path`
)
"#;
        let imports = extract(code, &ExtractOptions::default()).unwrap().imports;
        let imports: Vec<_> = imports
            .iter()
            .map(|i| (i.source.as_str(), i.statement.as_str()))
            .collect();
        assert_eq!(
            imports,
            [
                ("fmt", "\"fmt\""),
                ("math", "m \"math\""),
                ("net/http/pprof", "_ \"net/http/pprof\""),
                ("strings", ". \"strings\""),
                ("raw/path", "raw `raw/path`"),
            ]
        );
    }

    #[test]
    fn syntax_errors_are_reported_and_survived() {
        let code = r"
package a
func Good() {}
<<<<<<< HEAD
func Ours() {}
=======
func Theirs() {}
>>>>>>> branch
type T struct{ X int }
";
        let extraction = extract(code, &ExtractOptions::default()).unwrap();
        assert!(extraction.parse_error.is_some());
        let names: Vec<_> = extraction.declarations.iter().map(|d| d.name()).collect();
        assert_eq!(names, ["Good", "Ours", "Theirs", "T"]);

        let unclosed = "package a\nfunc Good() {}\nfunc Broken(a int {\ntype T struct { X int }\n";
        let extraction = extract(unclosed, &ExtractOptions::default()).unwrap();
        assert!(extraction.parse_error.is_some());
        assert_eq!(extraction.declarations[0].name(), "Good");
    }

    #[test]
    fn test_generic_type_aliases() {
        let code = r"
package a

type Set[T comparable] = map[T]struct{}

type (
	Pair[K comparable, V any] = struct {
		Key K
	}
	Defined[T any] []T
)
";
        let extraction = extract(code, &ExtractOptions::default()).unwrap();
        assert_eq!(extraction.parse_error, None);
        let headers: Vec<_> = extraction.declarations.iter().map(|d| d.header()).collect();
        assert_eq!(
            headers,
            [
                "type Set[T comparable] = map[T]struct{}",
                "type Pair[K comparable, V any] = struct",
                "type Defined[T any] []T",
            ]
        );

        let broken = extract(
            "package a\n\ntype A[T any] = = B\n",
            &ExtractOptions::default(),
        );
        assert!(broken.unwrap().parse_error.is_some());
    }

    #[test]
    fn test_hidden_counts_unexported_declarations() {
        let code = r"
package a

type Open struct{ secret int }

func (o Open) Get() int { return o.secret }
func (o Open) set() {}

type closed struct{}

func (c closed) Name() string { return local() }

func local() string { type inner struct{}; return x }

const x, _, Y = 1, 2, 3
";
        let mut options = ExtractOptions::default();
        // set, closed, local and x; `_` is never shown and Name always is.
        assert_eq!(extract(code, &options).unwrap().hidden, 4);
        options.include_private = true;
        assert_eq!(extract(code, &options).unwrap().hidden, 0);
    }

    #[test]
    fn test_only_what_go_test_runs_is_a_test() {
        let code = "package p\nfunc TestA(t *testing.T) {}\nfunc Test(t *testing.T) {}\n\
                    func BenchmarkB(b *testing.B) {}\nfunc Testing(t *testing.T) {}\n\
                    func TestDB(t *testing.T, name string) *sql.DB { return nil }\n\
                    func TestC(t *testing.T) int { return 1 }\n\
                    func (s *Suite) TestD(t *testing.T) {}\n";
        let tests: Vec<String> = declarations(code, true)
            .iter()
            .filter(|d| matches!(d, Declaration::Function { is_test: true, .. }))
            .map(|d| d.name().to_string())
            .collect();
        assert_eq!(tests, ["TestA", "Test", "BenchmarkB"]);
    }
}
