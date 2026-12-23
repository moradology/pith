//! Python codemap extraction using tree-sitter.

use std::collections::HashMap;

use smallvec::SmallVec;
use tree_sitter::{Node, Parser, Tree};

use super::{
    node_text, one_line, one_line_range, remove_private, string_items, syntax_error,
    with_python_parser, Declaration, ExtractOptions, Extraction, Import, Location, Visibility,
};

/// Values, strings and decorator arguments longer than this are shown as `...`.
const MAX_VALUE_CHARS: usize = 80;

/// Extract imports and declarations from Python source code.
pub fn extract(content: &str, options: &ExtractOptions) -> Result<Extraction, String> {
    with_python_parser(|parser| {
        let tree = parse(parser, content).ok_or_else(|| "failed to parse".to_string())?;
        let root = tree.root_node();

        let mut extractor = Extractor {
            content,
            options,
            exported: exported_names(root, content),
            imports: Vec::new(),
        };
        let mut scope = Scope::default();
        extractor.visit_statements(root, &mut scope);
        let hidden = if options.include_private {
            0
        } else {
            remove_private(&mut scope.declarations)
        };

        Ok(Extraction {
            imports: extractor.imports,
            declarations: scope.declarations,
            parse_error: syntax_error(root),
            hidden,
        })
    })?
}

/// Parse `content`, working around valid syntax that the grammar rejects.
fn parse(parser: &mut Parser, content: &str) -> Option<Tree> {
    let tree = parser.parse(content, None)?;
    if tree.root_node().has_error() {
        if let Some(masked) = mask_unsupported(content) {
            return parser.parse(masked, None).or(Some(tree));
        }
    }
    Some(tree)
}

/// Overwrite valid syntax unknown to the grammar with something it accepts:
/// `t"{x}"` with `f"{x}"`, and defaults of type parameters with bounds, as in
/// `class A[T: int, *Ts: -tuple[int]]` for `class A[T = int, *Ts = *tuple[int]]`.
///
/// Byte offsets do not change, so the resulting tree still describes `content`.
fn mask_unsupported(content: &str) -> Option<String> {
    let mut edits: Vec<(usize, &str)> = Vec::new();
    for (quote, _) in content.match_indices(['"', '\'']) {
        let is_word = |b: &u8| b.is_ascii_alphanumeric() || *b == b'_';
        let before = content[..quote].bytes().rev();
        let start = quote - before.take(3).take_while(is_word).count();
        let prefix = content[start..quote].to_ascii_lowercase();
        if matches!(prefix.as_str(), "t" | "rt" | "tr") {
            edits.extend(prefix.find('t').map(|t| (start + t, "f")));
        }
    }

    for keyword in ["class ", "def ", "type "] {
        for (at, _) in content.match_indices(keyword) {
            let rest = &content[at + keyword.len()..];
            let name_end = rest.find(|c: char| !c.is_alphanumeric() && c != '_' && c != ' ');
            let Some(open) = name_end.filter(|&end| rest[end..].starts_with('[')) else {
                continue;
            };
            let mut defaults = Vec::new();
            let mut depth = 0;
            for (i, c) in rest[open..].char_indices() {
                match c {
                    '[' | '(' | '{' => depth += 1,
                    ']' | ')' | '}' => depth -= 1,
                    '=' if depth == 1 => defaults.push(at + keyword.len() + open + i),
                    _ => {}
                }
                if depth == 0 {
                    for &sign in &defaults {
                        edits.push((sign, ":"));
                        let value = content[sign + 1..].trim_start();
                        if value.starts_with('*') {
                            edits.push((content.len() - value.len(), "-"));
                        }
                    }
                    break;
                }
            }
        }
    }

    if edits.is_empty() {
        return None;
    }
    let mut masked = content.to_string();
    for (at, text) in edits {
        masked.replace_range(at..at + text.len(), text);
    }
    Some(masked)
}

/// Declarations of one module or class body.
#[derive(Default)]
struct Scope {
    in_class: bool,
    /// Inside a loop or `match`, where assignments are mostly temporaries.
    skip_assignments: bool,
    declarations: Vec<Declaration>,
    /// Index of each function by signature and each constant by name.
    seen: HashMap<String, usize>,
}

impl Scope {
    /// Add a declaration, merging the repeats that conditional branches and
    /// reassignment produce.
    fn push(&mut self, decl: Declaration) {
        let key = match &decl {
            Declaration::Function { signature, .. } => signature.clone(),
            Declaration::Const { name, .. } => name.clone(),
            _ => {
                self.declarations.push(decl);
                return;
            }
        };
        if let Some(&index) = self.seen.get(&key) {
            merge_constant(&mut self.declarations[index], decl);
            return;
        }
        self.seen.insert(key, self.declarations.len());
        self.declarations.push(decl);
    }

    /// Elide the value of a constant that is modified later, as in `x += 1`.
    fn elide_value(&mut self, constant: &str) {
        let decl = self
            .seen
            .get(constant)
            .and_then(|&index| self.declarations.get_mut(index));
        if let Some(Declaration::Const {
            name, header, ty, ..
        }) = decl
        {
            *header = constant_header(name, ty, Some("..."));
        }
    }
}

/// Fold a later assignment into the first one. If they disagree, neither value
/// is the constant's, so it is elided.
fn merge_constant(first: &mut Declaration, later: Declaration) {
    if let (
        Declaration::Const {
            name, header, ty, ..
        },
        Declaration::Const {
            header: later_header,
            ty: later_ty,
            ..
        },
    ) = (first, later)
    {
        if *header != later_header {
            if ty.is_empty() {
                *ty = later_ty;
            }
            *header = constant_header(name, ty, Some("..."));
        }
    }
}

struct Extractor<'a> {
    content: &'a str,
    options: &'a ExtractOptions,
    /// Names listed in the module's `__all__`.
    exported: Vec<String>,
    imports: Vec<Import>,
}

impl Extractor<'_> {
    /// Visit the statements directly under `node`, looking through compound
    /// statements, whose definitions belong to the enclosing scope.
    fn visit_statements(&mut self, node: Node, scope: &mut Scope) {
        // After a syntax error, function bodies can end up at module level.
        let recovered = node.has_error() && matches!(node.kind(), "module" | "ERROR");

        let mut cursor = node.walk();
        let mut children = node.named_children(&mut cursor).peekable();
        while let Some(child) = children.next() {
            match child.kind() {
                "import_statement" | "import_from_statement" | "future_import_statement" => {
                    self.visit_import(child);
                }
                "function_definition" | "class_definition" => {
                    self.visit_definition(child, child, String::new(), scope);
                }
                "decorated_definition" => {
                    if let Some(definition) = child.child_by_field_name("definition") {
                        let decorators = self.decorators(child);
                        self.visit_definition(definition, child, decorators, scope);
                    }
                }
                "type_alias_statement" => self.visit_type_alias(child, scope),
                "expression_statement" => {
                    if scope.skip_assignments || (recovered && child.start_position().column > 0) {
                        continue;
                    }
                    match child.named_child(0) {
                        Some(assignment) if assignment.kind() == "assignment" => {
                            let doc = children.peek().and_then(|next| self.docstring(*next));
                            self.visit_assignment(assignment, doc, scope);
                        }
                        Some(update) if update.kind() == "augmented_assignment" => {
                            if let Some(left) = update.child_by_field_name("left") {
                                scope.elide_value(&self.content[left.byte_range()]);
                            }
                        }
                        _ => {}
                    }
                }
                "if_statement" => {
                    let is_script = is_main_guard(child, self.content);
                    for branch in child.named_children(&mut child.walk()) {
                        let runs_on_import = match branch.kind() {
                            "block" => !is_script,
                            kind => matches!(kind, "elif_clause" | "else_clause"),
                        };
                        if runs_on_import {
                            self.visit_statements(branch, scope);
                        }
                    }
                }
                "for_statement" | "while_statement" | "match_statement" => {
                    let outer = std::mem::replace(&mut scope.skip_assignments, true);
                    self.visit_statements(child, scope);
                    scope.skip_assignments = outer;
                }
                "try_statement"
                | "except_clause"
                | "except_group_clause"
                | "else_clause"
                | "finally_clause"
                | "with_statement"
                | "case_clause"
                | "block"
                | "ERROR" => {
                    self.visit_statements(child, scope);
                }
                _ => {}
            }
        }
    }

    fn visit_import(&mut self, node: Node) {
        let content = self.content;
        let mut cursor = node.walk();
        let names = node.children_by_field_name("name", &mut cursor);

        if node.kind() == "import_statement" {
            // One import per module: `import os, sys`.
            for name in names {
                let module = name.child_by_field_name("name").unwrap_or(name);
                self.push_import(Import {
                    source: one_line(module, content),
                    items: SmallVec::new(),
                    statement: format!("import {}", one_line(name, content)),
                });
            }
        } else {
            let source = match node.child_by_field_name("module_name") {
                Some(module) => one_line(module, content),
                None => "__future__".to_string(),
            };
            let items = names.map(|name| one_line(name, content)).collect();
            self.push_import(Import {
                source,
                items,
                statement: one_line(node, content),
            });
        }
    }

    fn push_import(&mut self, import: Import) {
        if !self.imports.contains(&import) {
            self.imports.push(import);
        }
    }

    /// Add a function or class. `outer` is the node including any decorators.
    fn visit_definition(&mut self, node: Node, outer: Node, decorators: String, scope: &mut Scope) {
        let Some(name) = node.child_by_field_name("name") else {
            return;
        };
        let name = node_text(name, self.content);
        // Subclasses have to implement abstract methods, whatever their name.
        let visibility = if scope.in_class && self.is_abstract(outer) {
            Visibility::Public
        } else {
            self.visibility(&name, scope)
        };
        let is_fixture = decorators.contains("fixture");
        let header = decorators + &self.definition_header(node);
        let location = location(outer);
        let body = node.child_by_field_name("body");
        let doc = body
            .and_then(|body| {
                body.named_children(&mut body.walk())
                    .find(|c| c.kind() != "comment")
            })
            .and_then(|first| self.docstring(first));

        if node.kind() == "function_definition" {
            // Fixtures can have any name.
            let is_test = name.starts_with("test_") && !is_fixture;
            scope.push(Declaration::Function {
                name,
                signature: header,
                visibility,
                location,
                is_async: node.child(0).is_some_and(|c| c.kind() == "async"),
                is_test,
                doc,
            });
            return;
        }

        let mut members = Scope {
            in_class: true,
            ..Scope::default()
        };
        if let Some(body) = body {
            self.visit_statements(body, &mut members);
        }
        scope.push(Declaration::Class {
            name,
            header,
            members: members.declarations,
            visibility,
            location,
            doc,
        });
    }

    /// `type X[T] = ...`
    fn visit_type_alias(&self, node: Node, scope: &mut Scope) {
        let (Some(left), Some(right)) = (
            node.child_by_field_name("left"),
            node.child_by_field_name("right"),
        ) else {
            return;
        };
        let Some(name) = first_identifier(left) else {
            return;
        };
        let name = node_text(name, self.content);
        let visibility = self.visibility(&name, scope);
        scope.push(Declaration::TypeAlias {
            name,
            header: self.render(node, node.end_byte()),
            target: self.render(right, right.end_byte()),
            visibility,
            location: location(node),
            doc: None,
        });
    }

    /// Add every name bound by `a: T = v`, `a = b = v` or `a, b = v, w`.
    fn visit_assignment(&self, node: Node, doc: Option<String>, scope: &mut Scope) {
        let ty = node.child_by_field_name("type");
        let ty_text = ty.map_or_else(String::new, |ty| self.render(ty, ty.end_byte()));

        let mut targets = Vec::new();
        let mut value = Some(node);
        while let Some(assignment) = value.filter(|n| n.kind() == "assignment") {
            targets.extend(assignment.child_by_field_name("left"));
            value = assignment.child_by_field_name("right");
        }

        let mut bindings = Vec::new();
        for target in targets {
            bind_names(target, value, &mut bindings);
        }
        for (target, bound) in bindings {
            let name = node_text(target, self.content);
            let visibility = self.visibility(&name, scope);
            let location = location(node);
            let doc = doc.clone();

            let is_alias = ty_text.rsplit('.').next() == Some("TypeAlias");
            if let (Some(value), true) = (value, is_alias) {
                let target = self.render(value, value.end_byte());
                scope.push(Declaration::TypeAlias {
                    header: constant_header(&name, &ty_text, Some(&target)),
                    name,
                    target,
                    visibility,
                    location,
                    doc,
                });
                continue;
            }

            let shown = value
                .map(|_| bound.map_or_else(|| "...".to_string(), |v| value_text(v, self.content)));
            scope.push(Declaration::Const {
                header: constant_header(&name, &ty_text, shown.as_deref()),
                name,
                ty: ty_text.clone(),
                visibility,
                location,
                doc,
            });
        }
    }

    /// Visibility by naming convention; `__all__` overrides it at module level.
    fn visibility(&self, name: &str, scope: &Scope) -> Visibility {
        let is_dunder = name.len() > 4 && name.starts_with("__") && name.ends_with("__");
        if is_dunder
            || !name.starts_with('_')
            || (!scope.in_class && self.exported.iter().any(|e| e == name))
        {
            Visibility::Public
        } else if name.starts_with("__") && !name.ends_with("__") {
            Visibility::Private
        } else {
            Visibility::Protected
        }
    }

    /// Whether one of the decorators of a definition is `abc.abstractmethod` or
    /// one of its deprecated variants.
    fn is_abstract(&self, node: Node) -> bool {
        let is_abstract = node
            .named_children(&mut node.walk())
            .filter(|child| child.kind() == "decorator")
            .filter_map(|decorator| named_items(decorator).first().copied())
            .any(|expression| {
                let path = &self.content[expression.byte_range()];
                matches!(
                    path.rsplit('.').next(),
                    Some(
                        "abstractmethod"
                            | "abstractproperty"
                            | "abstractclassmethod"
                            | "abstractstaticmethod"
                    )
                )
            });
        is_abstract
    }

    /// `async def f[T](x: T) -> T` or `class A[T](Base, metaclass=M)`.
    fn definition_header(&self, node: Node) -> String {
        let mut end = node.start_byte();
        for field in [
            "name",
            "type_parameters",
            "superclasses",
            "parameters",
            "return_type",
        ] {
            let Some(part) = node.child_by_field_name(field) else {
                continue;
            };
            // An unclosed list has swallowed the code after it.
            let unclosed = part
                .child_count()
                .checked_sub(1)
                .and_then(|last| part.child(last))
                .is_some_and(|last| last.is_missing());
            if unclosed {
                return self.render(node, end) + "(...)";
            }
            end = part.end_byte();
        }
        self.render(node, end)
    }

    /// The decorators of a definition, each followed by a space.
    fn decorators(&self, node: Node) -> String {
        let mut out = String::new();
        for decorator in node.named_children(&mut node.walk()) {
            let expression = named_items(decorator).first().copied();
            let (Some(expression), "decorator") = (expression, decorator.kind()) else {
                continue;
            };
            out.push('@');
            out.push_str(&value_text(expression, self.content));
            out.push(' ');
        }
        out
    }

    /// Source of `node` up to byte `end` on one line, with long parameter
    /// defaults and long or multi-line strings elided.
    fn render(&self, node: Node, end: usize) -> String {
        let mut elided = Vec::new();
        self.find_elided(node, end, &mut elided);

        let mut out = String::new();
        let mut from = node.start_byte();
        for cut in elided {
            let before = one_line_range(node, from, cut.start_byte(), self.content);
            self.join(&mut out, from, &before);
            self.join(&mut out, cut.start_byte(), &value_text(cut, self.content));
            from = cut.end_byte();
        }
        let rest = one_line_range(node, from, end, self.content);
        self.join(&mut out, from, &rest);
        out
    }

    fn find_elided<'t>(&self, node: Node<'t>, end: usize, elided: &mut Vec<Node<'t>>) {
        if node.start_byte() >= end {
            return;
        }
        if matches!(node.kind(), "string" | "concatenated_string") {
            if short_text(node, self.content).is_none() {
                elided.push(node);
            }
            return;
        }
        let default = match node.kind() {
            "default_parameter" | "typed_default_parameter" => node
                .child_by_field_name("value")
                .filter(|value| short_text(*value, self.content).is_none()),
            _ => None,
        };
        for child in node.children(&mut node.walk()) {
            if Some(child) == default {
                elided.push(child);
            } else {
                self.find_elided(child, end, elided);
            }
        }
    }

    /// Append `text`, which starts at or after byte `at`, keeping the source's
    /// space there except inside brackets and before punctuation.
    fn join(&self, out: &mut String, at: usize, text: &str) {
        let (before, after) = self.content.split_at(at);
        let spaced =
            before.ends_with(char::is_whitespace) || after.starts_with(char::is_whitespace);
        if spaced
            && !out.is_empty()
            && !out.ends_with(['(', '[', '{'])
            && !text.is_empty()
            && !text.starts_with([')', ']', '}', ',', ':'])
        {
            out.push(' ');
        }
        out.push_str(text);
    }

    /// The docstring held by a statement that is a plain string literal.
    fn docstring(&self, statement: Node) -> Option<String> {
        if !self.options.include_docs || statement.kind() != "expression_statement" {
            return None;
        }
        let string = statement.named_child(0)?;
        let mut text = String::new();
        match string.kind() {
            "string" => text.push_str(&string_value(string, self.content)?),
            "concatenated_string" => {
                for part in string.named_children(&mut string.walk()) {
                    if part.kind() == "string" {
                        text.push_str(&string_value(part, self.content)?);
                    }
                }
            }
            _ => return None,
        }
        Some(clean_docstring(&text)).filter(|doc| !doc.is_empty())
    }
}

fn location(node: Node) -> Location {
    Location::new(node.start_position().row + 1, node.end_position().row + 1)
}

fn constant_header(name: &str, ty: &str, value: Option<&str>) -> String {
    let mut header = name.to_string();
    if !ty.is_empty() {
        header.push_str(": ");
        header.push_str(ty);
    }
    if let Some(value) = value {
        header.push_str(" = ");
        header.push_str(value);
    }
    header
}

/// One-line text of an expression, or None if it is too long or spans lines.
fn short_text(node: Node, content: &str) -> Option<String> {
    // Do not normalize huge literals just to measure them.
    if node.end_byte() - node.start_byte() > MAX_VALUE_CHARS * 10 {
        return None;
    }
    let mut text = one_line(node, content);
    // A wrapped one-element tuple needs the trailing comma `one_line` drops.
    if node.kind() == "tuple" && named_items(node).len() == 1 {
        if let Some(open) = text
            .strip_suffix(')')
            .filter(|t| !t.trim_end().ends_with(','))
        {
            text = format!("{open},)");
        }
    }
    (text.chars().count() <= MAX_VALUE_CHARS && !text.contains('\n')).then_some(text)
}

/// An expression on one line, shortened if necessary: `Field(None, ...)`,
/// `Literal[...]`, or just `...`. Lists of strings are kept.
fn value_text(node: Node, content: &str) -> String {
    if let Some(text) = short_text(node, content).or_else(|| string_list(node, content)) {
        return text;
    }
    let head = ["function", "value"]
        .iter()
        .find_map(|field| node.child_by_field_name(field))
        .filter(|head| matches!(head.kind(), "identifier" | "attribute"))
        .and_then(|head| short_text(head, content));
    match (node.kind(), head, node.child_by_field_name("arguments")) {
        ("call", Some(function), Some(arguments)) => {
            function + &short_arguments(arguments, content)
        }
        ("subscript", Some(generic), _) => generic + "[...]",
        _ => "...".to_string(),
    }
}

/// A list, tuple, set or `Literal[...]` of nothing but strings, unless it is long.
fn string_list(node: Node, content: &str) -> Option<String> {
    let mut items = named_items(node);
    let (open, close) = match node.kind() {
        "list" => ("[".to_string(), "]"),
        "set" => ("{".to_string(), "}"),
        "tuple" if items.len() == 1 => ("(".to_string(), ",)"),
        "tuple" => ("(".to_string(), ")"),
        "expression_list" => (String::new(), ""),
        "subscript" => {
            let generic = node.child_by_field_name("value")?;
            items.retain(|item| *item != generic);
            (short_text(generic, content)? + "[", "]")
        }
        _ => return None,
    };
    Some(format!("{open}{}{close}", string_items(&items, content)?))
}

/// Call arguments up to the length limit, the rest as `...`. Lists of strings
/// do not count towards the limit.
fn short_arguments(arguments: Node, content: &str) -> String {
    if let Some(text) = short_text(arguments, content) {
        return text;
    }
    if arguments.kind() != "argument_list" {
        return "(...)".to_string(); // f(x for x in y)
    }
    let mut shown = Vec::new();
    let mut used = 0;
    for argument in named_items(arguments) {
        if let Some(list) = string_list(argument, content) {
            shown.push(list);
            continue;
        }
        let text = short_text(argument, content);
        used += text.as_ref().map_or(0, |t| t.chars().count() + 2);
        match text {
            Some(text) if used <= MAX_VALUE_CHARS => shown.push(text),
            _ => {
                shown.push("...".to_string());
                break;
            }
        }
    }
    format!("({})", shown.join(", "))
}

/// Named children of a node other than comments.
fn named_items(node: Node) -> Vec<Node> {
    node.named_children(&mut node.walk())
        .filter(|c| c.kind() != "comment")
        .collect()
}

/// Pair each name in an assignment target with its value, where that is known.
/// Attributes and subscripts are not declarations.
fn bind_names<'t>(
    target: Node<'t>,
    value: Option<Node<'t>>,
    out: &mut Vec<(Node<'t>, Option<Node<'t>>)>,
) {
    match target.kind() {
        "identifier" => out.push((target, value)),
        "list_splat_pattern" => {
            for item in named_items(target) {
                bind_names(item, None, out);
            }
        }
        "pattern_list" | "tuple_pattern" | "list_pattern" => {
            let targets = named_items(target);
            let values = value
                .filter(|v| matches!(v.kind(), "expression_list" | "tuple" | "list"))
                .map(named_items)
                .filter(|values| {
                    let splat = |n: &Node| n.kind().starts_with("list_splat");
                    values.len() == targets.len() && !targets.iter().chain(values).any(splat)
                });
            for (i, item) in targets.into_iter().enumerate() {
                let value = values.as_ref().and_then(|v| v.get(i).copied());
                bind_names(item, value, out);
            }
        }
        _ => {}
    }
}

fn first_identifier(node: Node) -> Option<Node> {
    if node.kind() == "identifier" {
        return Some(node);
    }
    node.named_children(&mut node.walk())
        .find_map(first_identifier)
}

/// Whether this is `if __name__ == "__main__":`.
fn is_main_guard(node: Node, content: &str) -> bool {
    node.child_by_field_name("condition").is_some_and(|c| {
        let text = &content[c.byte_range()];
        c.kind() == "comparison_operator" && text.contains("__name__") && text.contains("__main__")
    })
}

/// Names listed as string literals in top-level `__all__` assignments.
fn exported_names(root: Node, content: &str) -> Vec<String> {
    fn collect(node: Node, content: &str, names: &mut Vec<String>) {
        match node.kind() {
            "string" => names.extend(string_value(node, content)),
            "list" | "tuple" | "expression_list" | "binary_operator" => {
                for child in node.named_children(&mut node.walk()) {
                    collect(child, content, names);
                }
            }
            _ => {}
        }
    }

    let mut names = Vec::new();
    for statement in root.named_children(&mut root.walk()) {
        let Some(assignment) = statement.named_child(0).filter(|n| {
            statement.kind() == "expression_statement"
                && matches!(n.kind(), "assignment" | "augmented_assignment")
        }) else {
            continue;
        };
        let is_all = assignment
            .child_by_field_name("left")
            .is_some_and(|left| &content[left.byte_range()] == "__all__");
        if let (true, Some(right)) = (is_all, assignment.child_by_field_name("right")) {
            collect(right, content, &mut names);
        }
    }
    names
}

/// Contents of a `string` node, or None for f-strings, t-strings and bytes.
fn string_value(node: Node, content: &str) -> Option<String> {
    let mut cursor = node.walk();
    let mut children = node.children(&mut cursor);
    let start = children.find(|c| c.kind() == "string_start")?;
    let end = children.find(|c| c.kind() == "string_end")?;
    let prefix = content[start.byte_range()].to_ascii_lowercase();
    if prefix.contains(['f', 'b', 't']) {
        return None;
    }
    let text = content.get(start.end_byte()..end.start_byte())?;
    if prefix.contains('r') {
        Some(text.to_string())
    } else {
        Some(text.replace("\\\n", ""))
    }
}

/// Remove the common indentation of a docstring, as `inspect.cleandoc` does.
fn clean_docstring(text: &str) -> String {
    let indent_of = |line: &str| line.len() - line.trim_start().len();
    let indent = text
        .lines()
        .skip(1)
        .filter(|line| !line.trim().is_empty())
        .map(indent_of)
        .min()
        .unwrap_or(0);
    let lines: Vec<&str> = text
        .lines()
        .enumerate()
        .map(|(i, line)| match i {
            0 => line.trim(),
            _ => line.get(indent..).unwrap_or("").trim_end(),
        })
        .collect();
    lines.join("\n").trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_function() {
        let code = r#"
def greet(name: str) -> str:
    """Greet someone."""
    return f"Hello, {name}"
"#;
        let opts = ExtractOptions {
            include_docs: true,
            ..Default::default()
        };
        let (_, decls) = extract(code, &opts).unwrap().into_parts();
        assert_eq!(decls.len(), 1);

        match &decls[0] {
            Declaration::Function { name, doc, .. } => {
                assert_eq!(name, "greet");
                assert_eq!(doc.as_deref(), Some("Greet someone."));
            }
            _ => panic!("expected function"),
        }
    }

    #[test]
    fn test_extract_class() {
        let code = r#"
class Handler:
    """Handle requests."""

    def __init__(self, config):
        self.config = config

    async def handle(self, request) -> Response:
        pass
"#;
        let (_, decls) = extract(code, &ExtractOptions::default())
            .unwrap()
            .into_parts();
        assert_eq!(decls.len(), 1);

        match &decls[0] {
            Declaration::Class { name, members, .. } => {
                assert_eq!(name, "Handler");
                // __init__ and handle
                assert_eq!(members.len(), 2);
            }
            _ => panic!("expected class"),
        }
    }

    #[test]
    fn test_extract_import() {
        let code = r"
from typing import List, Optional
import os
from .utils import helper
";
        let (imports, _) = extract(code, &ExtractOptions::default())
            .unwrap()
            .into_parts();
        assert_eq!(imports.len(), 3);
        assert_eq!(imports[0].source, "typing");
        assert_eq!(imports[0].items.len(), 2);
    }

    #[test]
    fn test_private_visibility() {
        let code = r"
def public_func():
    pass

def _protected_func():
    pass

def __private_func():
    pass
";
        let opts = ExtractOptions {
            include_private: true,
            include_tests: true,
            ..Default::default()
        };
        let (_, decls) = extract(code, &opts).unwrap().into_parts();
        assert_eq!(decls.len(), 3);

        assert_eq!(decls[0].visibility(), Visibility::Public);
        assert_eq!(decls[1].visibility(), Visibility::Protected);
        assert_eq!(decls[2].visibility(), Visibility::Private);
    }

    #[test]
    fn test_async_function() {
        let code = r"
async def fetch_data(url: str) -> bytes:
    pass
";
        let (_, decls) = extract(code, &ExtractOptions::default())
            .unwrap()
            .into_parts();

        match &decls[0] {
            Declaration::Function {
                is_async,
                signature,
                ..
            } => {
                assert!(*is_async);
                assert!(signature.contains("async"));
            }
            _ => panic!("expected function"),
        }
    }

    fn extract_with(code: &str, include_private: bool) -> (Vec<Import>, Vec<Declaration>) {
        let opts = ExtractOptions {
            include_docs: true,
            include_private,
            include_tests: include_private,
        };
        extract(code, &opts).unwrap().into_parts()
    }

    fn headers(decls: &[Declaration]) -> Vec<&str> {
        decls.iter().map(Declaration::header).collect()
    }

    fn lines(decl: &Declaration) -> (usize, usize) {
        (decl.location().start_line, decl.location().end_line)
    }

    #[test]
    fn test_class_header_and_members() {
        let code = r#"
class Config(Base, Generic[T],
             metaclass=Meta):
    name: str
    """The name."""
    timeout: int = 30
    _hidden: int = 1
    x.y = 3

    class Inner:
        ordering = ["x"]

    def run(self): ...

class Color(Enum):
    RED = 1; GREEN = 2

class Box[T]: ...
"#;
        let (_, decls) = extract_with(code, false);
        assert_eq!(
            headers(&decls),
            [
                "class Config(Base, Generic[T], metaclass=Meta)",
                "class Color(Enum)",
                "class Box[T]"
            ]
        );
        let members = decls[0].children();
        assert_eq!(
            headers(members),
            [
                "name: str",
                "timeout: int = 30",
                "class Inner",
                "def run(self)"
            ]
        );
        assert_eq!(members[0].doc(), Some("The name."));
        assert_eq!(members[1].doc(), None);
        assert_eq!(lines(&members[2]), (10, 11));
        assert_eq!(headers(members[2].children()), [r#"ordering = ["x"]"#]);
        assert_eq!(headers(decls[1].children()), ["RED = 1", "GREEN = 2"]);

        let (_, all) = extract_with(code, true);
        assert_eq!(all[0].children()[2].header(), "_hidden: int = 1");
        assert_eq!(all[0].children()[2].visibility(), Visibility::Protected);
    }

    #[test]
    fn test_dunder_names_are_public() {
        let code = r"
class Svc:
    def __init__(self, url: str): ...
    def __call__(self): ...
    def _helper(self): ...
    def __mangled(self): ...
";
        let (_, decls) = extract_with(code, false);
        assert_eq!(
            headers(decls[0].children()),
            ["def __init__(self, url: str)", "def __call__(self)"]
        );
        let (_, all) = extract_with(code, true);
        let visibilities: Vec<_> = all[0]
            .children()
            .iter()
            .map(Declaration::visibility)
            .collect();
        assert_eq!(
            visibilities,
            [
                Visibility::Public,
                Visibility::Public,
                Visibility::Protected,
                Visibility::Private
            ]
        );
    }

    #[test]
    fn test_string_lists() {
        let code = r#"
__all__ = [
    "aaaaaaaaaaaaaaaaaaaa",  # comment
    'bbbbbbbbbbbbbbbbbbbb', "cccccccccccccccccccc", "dddddddddddddddddddd",
]
Mode = t.Literal[
    "aaaaaaaaaaaaaaaaaaaa", "bbbbbbbbbbbbbbbbbbbb", "cccccccccccccccccccc", "dddddddddddddddddddd",
]
SET = {"aaaaaaaaaaaaaaaaaaaa", "bbbbbbbbbbbbbbbbbbbb", "cccccccccccccccccccc", "dddddddddddddddddddd"}
KINDS = frozenset(("aaaaaaaaaaaaaaaaaaaa", "bbbbbbbbbbbbbbbbbbbb", "cccccccccccccccccccc", "dddddddddddddddd"))
ONE = ("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",)
BARE = "aaaaaaaaaaaaaaaaaaaa", "bbbbbbbbbbbbbbbbbbbb", "cccccccccccccccccccc", "dddddddddddddddddddd"
MIXED = ["aaaaaaaaaaaaaaaaaaaa", "bbbbbbbbbbbbbbbbbbbb", "cccccccccccccccccccc", "dddddddddddddddddddd", 1]
FORMAT = [f"aaaaaaaaaaaaaaaaaaaa{x}", "bbbbbbbbbbbbbbbbbbbb", "cccccccccccccccccccc", "dddddddddddddddddddd"]
LINES = ["aaaaaaaaaaaaaaaaaaaa", """bbbbbbbbbbbbbbbbbbbb
""", "cccccccccccccccccccc", "dddddddddddddddddddd"]
"#;
        let (_, decls) = extract_with(code, false);
        let abc = r#""aaaaaaaaaaaaaaaaaaaa", "bbbbbbbbbbbbbbbbbbbb", "cccccccccccccccccccc""#;
        assert_eq!(
            headers(&decls),
            [
                format!(
                    r#"__all__ = [{}, "dddddddddddddddddddd"]"#,
                    abc.replace(r#""bbbbbbbbbbbbbbbbbbbb""#, "'bbbbbbbbbbbbbbbbbbbb'")
                ),
                format!(r#"Mode = t.Literal[{abc}, "dddddddddddddddddddd"]"#),
                format!(r#"SET = {{{abc}, "dddddddddddddddddddd"}}"#),
                format!(r#"KINDS = frozenset(({abc}, "dddddddddddddddd"))"#),
                format!(r#"ONE = ("{}",)"#, "a".repeat(89)),
                format!(r#"BARE = {abc}, "dddddddddddddddddddd""#),
                "MIXED = ...".into(),
                "FORMAT = ...".into(),
                "LINES = ...".into(),
            ]
        );

        let list = |count| format!("X = [{}]", vec![r#""abc""#; count].join(", "));
        let header = |count| headers(&extract_with(&list(count), false).1)[0].to_string();
        assert_eq!(header(25), list(25));
        assert_eq!(header(26), "X = ...");
    }

    #[test]
    fn test_enum_members_are_listed() {
        let code = "
class Color(str, Enum):
    RED = 'red'
    GREEN = auto()
    _ignore_ = []
";
        let (_, decls) = extract_with(code, false);
        assert_eq!(
            headers(decls[0].children()),
            ["RED = 'red'", "GREEN = auto()"]
        );
    }

    #[test]
    fn test_module_constants() {
        let code = r#"
MAX: int = 10
VERSION: str
TABLE = {"aaaaaaaaaaaaaaaaaaaa": 1, "bbbbbbbbbbbbbbbbbbbb": 2, "cccccccccccccccccccc": 3, "d": 4}
Mode = Literal["aaaaaaaaaaaaaaaaaaaa", "bbbbbbbbbbbbbbbbbbbb", "cccccccccccccccccccc", "ddddddd"]
app = App("name", description="aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
TEXT = """a
b"""
ONE = (
    "x",
)
SUM = 1 + \
    2
a, b = 1, 2
c, *d = f()
e = g = None
grown = []
grown += [1]
obj.attr = 1
obj["key"] = 2
undeclared += 1
_private = 1
"#;
        let (_, decls) = extract_with(code, false);
        assert_eq!(
            headers(&decls),
            [
                "MAX: int = 10",
                "VERSION: str",
                "TABLE = ...",
                r#"Mode = Literal["aaaaaaaaaaaaaaaaaaaa", "bbbbbbbbbbbbbbbbbbbb", "cccccccccccccccccccc", "ddddddd"]"#,
                r#"app = App("name", ...)"#,
                "TEXT = ...",
                r#"ONE = ("x",)"#,
                "SUM = 1 + 2",
                "a = 1",
                "b = 2",
                "c = ...",
                "d = ...",
                "e = None",
                "g = None",
                "grown = ...",
            ]
        );
        assert_eq!(lines(&decls[5]), (7, 8));
        assert!(matches!(&decls[0], Declaration::Const { ty, .. } if ty == "int"));
    }

    #[test]
    fn test_type_aliases() {
        let code = r#"
type Pair[T] = tuple[T, T]
Num: TypeAlias = "int | str"
Path: typing.TypeAlias = str
"#;
        let (_, decls) = extract_with(code, false);
        assert_eq!(
            headers(&decls),
            [
                "type Pair[T] = tuple[T, T]",
                r#"Num: TypeAlias = "int | str""#,
                "Path: typing.TypeAlias = str"
            ]
        );
        assert!(decls
            .iter()
            .all(|d| matches!(d, Declaration::TypeAlias { .. })));
        assert_eq!(decls[0].name(), "Pair");
    }

    #[test]
    fn test_dunder_all_exports_private_names() {
        let code = r#"
__all__ = ["public", "_a"] + other.__all__
__all__ += ["_b"]
__version__ = "1.0"
def public(): ...
def unlisted(): ...
def _a(): ...
def _b(): ...
def _c(): ...
class K:
    def _a(self): ...
"#;
        let (_, decls) = extract_with(code, false);
        assert_eq!(
            headers(&decls),
            [
                "__all__ = ...",
                r#"__version__ = "1.0""#,
                "def public()",
                "def unlisted()",
                "def _a()",
                "def _b()",
                "class K"
            ]
        );
        assert!(decls[6].children().is_empty());
    }

    #[test]
    fn test_import_forms() {
        let code = r"
from __future__ import annotations
import os, sys
import a.b as c
from typing import (Any,  # one, two
    Dict,
)
from x import(d, e)
from foo import *
from .utils import helper as h
from pkg import \
    thing
try:
    import orjson
except ImportError:
    import json
if TYPE_CHECKING:
    from .models import User
";
        let (imports, _) = extract_with(code, false);
        let statements: Vec<_> = imports.iter().map(|i| i.statement.as_str()).collect();
        assert_eq!(
            statements,
            [
                "from __future__ import annotations",
                "import os",
                "import sys",
                "import a.b as c",
                "from typing import (Any, Dict)",
                "from x import(d, e)",
                "from foo import *",
                "from .utils import helper as h",
                "from pkg import thing",
                "import orjson",
                "import json",
                "from .models import User",
            ]
        );
        assert_eq!(imports[0].source, "__future__");
        assert_eq!(imports[3].source, "a.b");
        assert_eq!(imports[4].items.as_slice(), ["Any", "Dict"]);
        assert_eq!(imports[5].source, "x");
        assert_eq!(imports[7].source, ".utils");
        assert_eq!(imports[7].items.as_slice(), ["helper as h"]);
    }

    #[test]
    fn test_decorators_prefix_header() {
        let code = r#"
@dataclass(frozen=True)
class Point:
    @property
    def x(self) -> int: ...
    @x.setter
    def x(self, v: int) -> None: ...

@app.route("/a/long/path/{with}/{params}", methods=["GET", "POST"],
           response_model=SomeRatherLongName, summary="s")
@login_required
async def public(): ...
"#;
        let (_, decls) = extract_with(code, false);
        assert_eq!(
            headers(&decls),
            [
                "@dataclass(frozen=True) class Point",
                r#"@app.route("/a/long/path/{with}/{params}", methods=["GET", "POST"], ...) @login_required async def public()"#,
            ]
        );
        assert_eq!(
            headers(decls[0].children()),
            [
                "@property def x(self) -> int",
                "@x.setter def x(self, v: int) -> None"
            ]
        );
        assert_eq!(decls[1].name(), "public");
        assert!(matches!(
            decls[1],
            Declaration::Function { is_async: true, .. }
        ));
        assert_eq!(lines(&decls[0]), (2, 7));
        assert_eq!(lines(&decls[1]), (9, 12));
    }

    #[test]
    fn test_conditional_definitions() {
        let code = r#"
if sys.version_info >= (3, 11):
    def compat(a: int): ...
    FAST = True
elif x:
    def compat(a: str): ...
else:
    def compat(a: int): ...
    FAST = False
try:
    class A: ...
except* ImportError:
    class B: ...
finally:
    C = 1
with suppress(E):
    D = 1
class K:
    if True:
        def cond(self): ...
if __name__ == "__main__":
    SCRIPT = 1
"#;
        let (_, decls) = extract_with(code, false);
        assert_eq!(
            headers(&decls),
            [
                "def compat(a: int)",
                "FAST = ...",
                "def compat(a: str)",
                "class A",
                "class B",
                "C = 1",
                "D = 1",
                "class K"
            ]
        );
        assert_eq!(headers(decls[7].children()), ["def cond(self)"]);
    }

    #[test]
    fn test_signature_is_one_line() {
        let code = r#"
def generic[U: int](
    x: U,  # the input, x
    y: Annotated[int, Doc("""
        long
    """)] = 1,
    z: str = Query(None, description="aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
) -> U: ...
"#;
        let (_, decls) = extract_with(code, false);
        assert_eq!(
            headers(&decls),
            ["def generic[U: int](x: U, y: Annotated[int, Doc(...)] = 1, z: str = Query(None, ...)) -> U"]
        );
    }

    #[test]
    fn test_docstring_text() {
        let code = r#"
def raw():
    # comment
    r"""Raw \d."""
def quote():
    """Say 'hi'"""
def joined():
    """a""" 'b'
def indented():
    """Title

        nested
    end
    """
def fstring():
    f"""not {a} doc"""
def bytestring():
    b"no"
"#;
        let (_, decls) = extract_with(code, false);
        let docs: Vec<_> = decls.iter().map(Declaration::doc).collect();
        assert_eq!(
            docs,
            [
                Some(r"Raw \d."),
                Some("Say 'hi'"),
                Some("ab"),
                Some("Title\n\n    nested\nend"),
                None,
                None
            ]
        );
    }

    #[test]
    fn test_syntax_errors_are_reported() {
        let code = r"
class K:
    def m(self):
        x = = 3
def after(c): ...
def broken(a, b:
    x =
def swallowed(): ...
";
        let extraction = extract(code, &ExtractOptions::default()).unwrap();
        assert!(extraction.parse_error.is_some());
        assert_eq!(
            headers(&extraction.declarations),
            ["class K", "def after(c)", "def broken(...)"]
        );
    }

    /// Headers of the public declarations in `code`, which must parse.
    fn public_headers(code: &str) -> Vec<String> {
        let extraction = extract(code, &ExtractOptions::default()).unwrap();
        assert_eq!(extraction.parse_error, None);
        let headers = headers(&extraction.declarations);
        headers.into_iter().map(str::to_string).collect()
    }

    #[test]
    fn test_abstract_methods_are_public() {
        let code = r"
class Base(abc.ABC):
    @abc.abstractmethod
    def _load(self): ...
    @property
    @abstractmethod
    def __size(self): ...
    @cached
    def _helper(self): ...
";
        let extraction = extract(code, &ExtractOptions::default()).unwrap();
        let members = extraction.declarations[0].children();
        let names: Vec<_> = members.iter().map(Declaration::name).collect();
        assert_eq!(names, ["_load", "__size"]);
        assert!(members.iter().all(Declaration::is_public));
        assert_eq!(extraction.hidden, 1);
    }

    #[test]
    fn test_definitions_in_loops_and_match() {
        let code = r"
for name in names:
    temporary = 1
    if name:
        nested = 2
        def handler(x): return x
    class K: pass
while True:
    def loop(): pass
else:
    def done(): pass
match v:
    case 1:
        matched = True
        def one(): pass
LAST = 1
";
        assert_eq!(
            public_headers(code),
            [
                "def handler(x)",
                "class K",
                "def loop()",
                "def done()",
                "def one()",
                "LAST = 1"
            ]
        );
    }

    #[test]
    fn test_template_strings() {
        let code = "a = t\"hi {x}\"\nb = Rt'{y}'\nc = \"don't\"\n";
        assert_eq!(
            public_headers(code),
            ["a = t\"hi {x}\"", "b = Rt'{y}'", "c = \"don't\""]
        );
    }

    #[test]
    fn test_type_parameter_defaults() {
        let code = "
class A[T = int, *Ts = *tuple[int, ...], **P = [int, str]](Base[T]): pass
def f[U: str = str](x: U = 1) -> U: ...
type X[T = int] = list[T]
";
        assert_eq!(
            public_headers(code),
            [
                "class A[T = int, *Ts = *tuple[int, ...], **P = [int, str]](Base[T])",
                "def f[U: str = str](x: U = 1) -> U",
                "type X[T = int] = list[T]",
            ]
        );
    }

    #[test]
    fn test_hidden_counts_private_declarations() {
        let code = r"
_x = 1
_x = 2
def _f():
    def local(): pass
class _Private:
    a = 1
    def method(self): pass
class Public:
    _b = 1
    def __init__(self): self._c = 1
    def _m(self): pass
";
        let mut options = ExtractOptions::default();
        // _x, _f, _Private with its two members, _b and _m.
        assert_eq!(extract(code, &options).unwrap().hidden, 7);
        options.include_private = true;
        assert_eq!(extract(code, &options).unwrap().hidden, 0);
    }

    #[test]
    fn test_no_panic_on_truncated_source() {
        let code = "é = t\"ü {x}\"\nclass É[T = 'ß', *Ts = *ü[é]](B):\n    \
             @é.abstractmethod\n    def _ñ[U: str = é](self): ...\n\
             match é:\n    case ü: type Ü[T = é] = T\n";
        for (end, _) in code.char_indices() {
            extract_with(&code[..end], true);
            extract_with(&code[end..], false);
        }
    }

    #[test]
    fn test_fixtures_are_not_tests() {
        let code = "def test_a(): ...\n@pytest.fixture\ndef test_client(): ...\n";
        let (_, declarations) = extract_with(code, true);
        let is_test = |d: &Declaration| matches!(d, Declaration::Function { is_test: true, .. });
        let tests: Vec<bool> = declarations.iter().map(is_test).collect();
        assert_eq!(tests, [true, false]);
    }
}
