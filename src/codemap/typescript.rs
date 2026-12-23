//! TypeScript/TSX codemap extraction using tree-sitter.
//!
//! Also used for JavaScript and JSX, whose syntax the TSX grammar covers.

use std::cell::Cell;
use std::collections::HashSet;

use smallvec::SmallVec;
use tree_sitter::{Node, Parser, Tree};

use super::{
    find_child_by_kind, node_text, one_line, one_line_range, string_items, syntax_error,
    with_ts_parser, with_tsx_parser, Declaration, ExtractOptions, Extraction, Import, Location,
    Member, Visibility,
};
use crate::filter::Language;

/// Longest initializer kept as written; longer ones are elided.
const MAX_INITIALIZER: usize = 80;

/// Longest summary of an exported object literal.
const MAX_EXPORTED_OBJECT: usize = 1000;

/// Most field names listed of an object passed to an elided call.
const MAX_FIELDS: usize = 40;

/// Extract imports and declarations from TypeScript/TSX source code.
pub fn extract(
    content: &str,
    language: Language,
    options: &ExtractOptions,
) -> Result<Extraction, String> {
    extract_file(content, language, options, false)
}

/// Extract from a declaration file (`.d.ts`), which exports everything unless it
/// has an export list or assignment.
pub fn extract_declaration_file(
    content: &str,
    options: &ExtractOptions,
) -> Result<Extraction, String> {
    extract_file(content, Language::TypeScript, options, true)
}

fn extract_file(
    content: &str,
    language: Language,
    options: &ExtractOptions,
    is_declaration_file: bool,
) -> Result<Extraction, String> {
    let extract_fn = |parser: &mut Parser| {
        let tree = parse(parser, content).ok_or_else(|| "failed to parse".to_string())?;
        let root = tree.root_node();

        let mut extractor = Extractor {
            content,
            options,
            exported_names: HashSet::new(),
            wrapped_names: HashSet::new(),
            is_module: false,
            imports: Vec::new(),
            hidden: Cell::new(0),
        };
        extractor.collect_exported_names(root);
        if is_declaration_file {
            extractor.is_module = root.children(&mut root.walk()).any(|statement| {
                statement.kind() == "export_statement"
                    && ["export_clause", "="]
                        .iter()
                        .any(|kind| find_child_by_kind(statement, kind).is_some())
            });
        }

        let mut declarations = Vec::new();
        extractor.visit_scope(root, Scope::File, &mut declarations);

        Ok(Extraction {
            imports: extractor.imports,
            declarations,
            parse_error: declaration_error(root),
            hidden: extractor.hidden.get(),
        })
    };

    match language {
        Language::Tsx => with_tsx_parser(extract_fn)?,
        _ => with_ts_parser(extract_fn)?,
    }
}

fn parse(parser: &mut Parser, content: &str) -> Option<Tree> {
    let tree = parser.parse(content, None)?;
    if declaration_error(tree.root_node()).is_some() {
        if let Some(masked) = mask_unsupported(content) {
            return parser.parse(masked, None).or(Some(tree));
        }
    }
    Some(tree)
}

/// Overwrite valid syntax unknown to the grammar with something it accepts.
///
/// Byte offsets do not change, so the resulting tree still describes `content`,
/// from which all text is taken. That also makes it harmless to overwrite a
/// match inside a string or comment.
fn mask_unsupported(content: &str) -> Option<Vec<u8>> {
    let mut masked = content.as_bytes().to_vec();

    // Import types with type arguments or `[]`, and as a type argument: a name.
    for (at, lead) in content.match_indices("import(") {
        if let Some(arguments) = import_arguments(&content[at + lead.len()..]) {
            masked[at + 1..at + lead.len() + arguments].fill(b'_');
        }
    }

    // `using` and `abstract` as names: another name.
    for (at, rest) in words(content, "using") {
        if !names_follow(rest) {
            masked[at + 2] = b'_';
        }
    }
    for (at, rest) in words(content, "abstract") {
        if rest.trim_start().starts_with(|c| ":?!,;=(<)}".contains(c)) {
            masked[at + 2] = b'_';
        }
    }

    // `global { }` in an ambient module: a bare block, see `visit_statement`.
    for (at, rest) in words(content, "global") {
        let before = content[..at].trim_end_matches([' ', '\t']);
        let starts_statement = before.is_empty() || before.ends_with(['\n', '{', '}', ';', '/']);
        if starts_statement && rest.trim_start().starts_with('{') {
            masked[at..at + "global".len()].fill(b' ');
        }
    }

    // Variance, as in `<in out T>`: part of the parameter's name.
    for variance in ["in", "out"] {
        for (at, rest) in words(content, variance) {
            let before = before_comments(&content[..at]);
            let starts_parameter = before.ends_with(['<', ','])
                || (variance == "out" && (before.ends_with("<in") || before.ends_with(", in")));
            if starts_parameter && names_follow(rest) {
                let spaces = rest.len() - rest.trim_start_matches(' ').len();
                masked[at + variance.len()..][..spaces].fill(b'_');
            }
        }
    }

    // `a?.5:1` is not optional chaining: `a?15:1`.
    for (at, _) in content.match_indices("?.") {
        if content[at + 2..].starts_with(|c: char| c.is_ascii_digit()) {
            masked[at + 1] = b'1';
        }
    }

    // Escapes in template types, and invalid ones in tagged templates: text.
    let mut from = 0;
    while let Some(at) = content[from..].find('\\').map(|i| from + i) {
        let escaped = content[at + 1..].chars().next();
        from = at + 1 + escaped.map_or(0, char::len_utf8);
        if escaped.is_some_and(|c| c.is_ascii_alphanumeric() || "`$\\".contains(c)) {
            masked[at..from].fill(b'_');
        }
    }

    // `export default function ();` in declaration files: a function named by
    // the second half of `default function`, see `Extractor::function`.
    for (at, lead) in content.match_indices("export default function") {
        if content[at + lead.len()..]
            .trim_start()
            .starts_with(['(', '<'])
        {
            masked[at + "export ".len()..at + lead.len()].copy_from_slice(b"function _______");
        }
    }

    (masked != content.as_bytes()).then_some(masked)
}

/// Length of `"path")` or `"path", { with: ... })` at the start of `text`.
fn import_arguments(text: &str) -> Option<usize> {
    let quote = text.chars().next().filter(|c| matches!(c, '"' | '\''))?;
    let path_end = 1 + text[1..].find(quote)? + 1;
    let rest = &text[path_end..];
    if !rest.starts_with([')', ',']) {
        return None;
    }
    let end = path_end + rest.find(')')? + 1;
    (!text[..end].contains('\n')).then_some(end)
}

fn is_identifier_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '$')
}

/// Offsets of `word` in `content` where it stands alone, and the text after it.
fn words<'a>(content: &'a str, word: &'a str) -> impl Iterator<Item = (usize, &'a str)> {
    content.match_indices(word).filter_map(move |(at, _)| {
        let rest = &content[at + word.len()..];
        let is_whole =
            !content[..at].ends_with(is_identifier_char) && !rest.starts_with(is_identifier_char);
        is_whole.then_some((at, rest))
    })
}

/// `text` without the whitespace and block comments at its end.
fn before_comments(text: &str) -> &str {
    let mut text = text.trim_end();
    while let Some(start) = text.strip_suffix("*/").and_then(|t| t.rfind("/*")) {
        text = text[..start].trim_end();
    }
    text
}

/// Whether `text`, which follows a modifier, goes on to name what it modifies.
fn names_follow(text: &str) -> bool {
    let name = text.trim_start_matches(' ');
    let end = name.find(|c| !is_identifier_char(c)).unwrap_or(name.len());
    name.len() < text.len()
        && !matches!(
            &name[..end],
            "" | "as" | "extends" | "in" | "instanceof" | "of" | "satisfies"
        )
}

/// Describe the first syntax error that can affect declarations, if any.
///
/// Errors inside a function body are ignored, unless the body may have
/// swallowed the declarations after it.
fn declaration_error(root: Node) -> Option<String> {
    let mut pending = vec![root];
    while let Some(node) = pending.pop() {
        if node.is_error() || node.is_missing() {
            return syntax_error(node);
        }
        let children: Vec<Node> = node
            .children(&mut node.walk())
            .filter(|child| child.has_error() && !is_harmless_error(node, *child))
            .collect();
        pending.extend(children.into_iter().rev());
    }
    None
}

/// Whether the errors in `child` leave the declarations of the file intact.
fn is_harmless_error(node: Node, child: Node) -> bool {
    // The grammar lacks `export type * from`, but loses nothing of it.
    let is_type_export = child.is_error()
        && node.child_by_field_name("source").is_some()
        && child.child(0).is_some_and(|c| c.kind() == "type");
    let is_function_body =
        child.kind() == "statement_block" && node.child_by_field_name("parameters").is_some();
    is_type_export || (is_function_body && !swallows_declarations(child))
}

/// Whether an erroneous function body is unterminated or contains an `export`.
fn swallows_declarations(body: Node) -> bool {
    let mut pending = vec![body];
    while let Some(node) = pending.pop() {
        if node.kind() == "export" || (node.kind() == "}" && node.is_missing()) {
            return true;
        }
        pending.extend(node.children(&mut node.walk()));
    }
    false
}

/// What encloses a declaration, which decides its visibility without `export`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Scope {
    File,
    /// A namespace, whose members are private unless exported.
    Namespace,
    /// A `declare`d module or namespace, whose members are all visible.
    Ambient,
}

/// Where a declaration sits: its `export`/`declare` wrappers and scope.
#[derive(Clone)]
struct Context<'t> {
    /// Outermost wrapper, which the doc comment precedes.
    anchor: Node<'t>,
    location: Location,
    /// Modifiers written on the wrappers, e.g. `export default `.
    prefix: String,
    scope: Scope,
}

impl Context<'_> {
    fn is_visible(&self) -> bool {
        !self.prefix.is_empty() || self.scope == Scope::Ambient
    }

    /// Visibility of anything but a plain variable.
    fn visibility(&self) -> Visibility {
        if self.is_visible() || self.scope == Scope::File {
            Visibility::Public
        } else {
            Visibility::Private
        }
    }
}

struct Extractor<'a> {
    content: &'a str,
    options: &'a ExtractOptions,
    /// Top-level names exported by a separate statement (`export { a }`).
    exported_names: HashSet<String>,
    /// Top-level names that an exported value wraps (`memo(a)`). They count as
    /// exported if they are functions or classes, not if they are mere options.
    wrapped_names: HashSet<String>,
    /// Whether the file has imports or exports. Otherwise it is a script, whose
    /// declarations are global.
    is_module: bool,
    imports: Vec<Import>,
    /// Private declarations left out so far.
    hidden: Cell<usize>,
}

impl Extractor<'_> {
    // ------------------------------------------------------------------
    // Statements
    // ------------------------------------------------------------------

    fn collect_exported_names(&mut self, root: Node) {
        for statement in root.children(&mut root.walk()) {
            self.is_module |= matches!(statement.kind(), "import_statement" | "export_statement");
            match statement.kind() {
                "export_statement" if statement.child_by_field_name("source").is_none() => {
                    if let Some(clause) = find_child_by_kind(statement, "export_clause") {
                        let names = self.specifier_names(clause);
                        self.exported_names.extend(names);
                    }
                    if let Some(value) = export_value(statement) {
                        self.collect_value_name(value);
                    }
                    if let Some(declaration) = statement.child_by_field_name("declaration") {
                        self.collect_declared_names(declaration);
                    }
                }
                "expression_statement" => {
                    let Some(assignment) = find_child_by_kind(statement, "assignment_expression")
                    else {
                        continue;
                    };
                    let (targets, value) = assignment_parts(assignment);
                    let is_export = self.any_cjs_exports(&targets);
                    self.is_module |= is_export;
                    if let (true, Some(value)) = (is_export, value) {
                        self.collect_value_name(value);
                    }
                }
                _ => {}
            }
        }
    }

    /// Record what `export <declaration>` declares.
    fn collect_declared_names(&mut self, declaration: Node) {
        self.exported_names.extend(self.name_of(declaration));
        let declarators: Vec<Node> = declaration
            .named_children(&mut declaration.walk())
            .filter(|c| c.kind() == "variable_declarator")
            .collect();
        for declarator in declarators {
            if let Some(binding) = declarator.child_by_field_name("name") {
                let mut names = Vec::new();
                self.bound_names(binding, &mut names);
                self.exported_names.extend(names);
            }
            // `export const Button = memo(Plain)`
            let value = declarator.child_by_field_name("value");
            if let Some(value) = value.map(unwrap_expression) {
                if value.kind() == "call_expression" {
                    self.collect_wrapped_names(value);
                }
            }
        }
    }

    /// Record what is passed to a call whose result is exported. Whoever uses
    /// `memo(forwardRef(Button))` needs to know `Button`.
    fn collect_wrapped_names(&mut self, call: Node) {
        let Some(arguments) = call.child_by_field_name("arguments") else {
            return;
        };
        for argument in arguments.named_children(&mut arguments.walk()) {
            let argument = unwrap_expression(argument);
            match argument.kind() {
                "identifier" => {
                    self.wrapped_names.insert(self.text(argument));
                }
                "call_expression" => self.collect_wrapped_names(argument),
                _ => {}
            }
        }
    }

    /// Record the variables an exported value refers to by name.
    fn collect_value_name(&mut self, value: Node) {
        let value = unwrap_expression(value);
        match value.kind() {
            "identifier" => {
                self.exported_names.insert(self.text(value));
            }
            "call_expression" => self.collect_wrapped_names(value),
            // `module.exports = class Server {}`
            "class" | "function_expression" => self.exported_names.extend(self.name_of(value)),
            "object" => {
                for property in value.named_children(&mut value.walk()) {
                    let name = match property.kind() {
                        "shorthand_property_identifier" => Some(property),
                        "pair" => property
                            .child_by_field_name("value")
                            .filter(|v| v.kind() == "identifier"),
                        _ => None,
                    };
                    if let Some(name) = name {
                        self.exported_names.insert(self.text(name));
                    }
                }
            }
            _ => {}
        }
    }

    fn visit_scope(&mut self, node: Node, scope: Scope, out: &mut Vec<Declaration>) {
        for child in node.children(&mut node.walk()) {
            let context = Context {
                anchor: child,
                location: location(child),
                prefix: String::new(),
                scope,
            };
            let before = out.len();
            self.visit_statement(child, &context, out);
            // Variables and assignments see to it themselves. The grammar has
            // `namespace` as an expression.
            let is_namespace = child.kind() == "expression_statement"
                && find_child_by_kind(child, "internal_module").is_some();
            let is_plain = is_namespace
                || !matches!(
                    child.kind(),
                    "export_statement"
                        | "ambient_declaration"
                        | "lexical_declaration"
                        | "variable_declaration"
                        | "expression_statement"
                );
            if scope == Scope::File && self.is_module && is_plain {
                for declaration in &mut out[before..] {
                    let name = declaration.name();
                    if !self.exported_names.contains(name) && !self.wrapped_names.contains(name) {
                        declaration.set_visibility(Visibility::Private);
                    }
                }
            }
        }
        // Where private items are shown, they need no revealing.
        if scope == Scope::File && !self.options.include_private {
            reveal_typeof_operands(out);
        }
        self.retain_requested(out);
    }

    fn visit_statement(&mut self, node: Node, context: &Context, out: &mut Vec<Declaration>) {
        match node.kind() {
            "import_statement" => self.visit_import(node),
            "import_alias" => self.visit_import_alias(node, context, out),
            "export_statement" => self.visit_export(node, context, out),
            "ambient_declaration" => {
                let context = Context {
                    prefix: format!("{}declare ", context.prefix),
                    ..context.clone()
                };
                if let Some(body) = find_child_by_kind(node, "statement_block") {
                    out.push(self.module(node, "global".into(), Some(body), &context));
                    return;
                }
                for child in node.named_children(&mut node.walk()) {
                    self.visit_statement(child, &context, out);
                }
            }
            // `global {}`, whose name `mask_unsupported` blanked.
            "statement_block" if context.scope == Scope::Ambient => {
                let before = self.content[..node.start_byte()].trim_end();
                if before.ends_with("global") {
                    out.push(self.module(node, "global".into(), Some(node), context));
                }
            }
            "function_declaration" | "generator_function_declaration" | "function_signature" => {
                out.extend(self.function(node, context));
            }
            "class_declaration" | "abstract_class_declaration" => {
                if let Some(name) = self.name_of(node) {
                    let header = format!("{}{}", context.prefix, self.header(node));
                    out.push(self.class(node, name, header, context));
                }
            }
            "interface_declaration" => out.extend(self.interface(node, context)),
            "type_alias_declaration" => out.extend(self.type_alias(node, context)),
            "enum_declaration" => out.extend(self.enumeration(node, context)),
            "module" | "internal_module" => {
                if let Some(name) = self.name_of(node) {
                    out.push(self.module(node, name, node.child_by_field_name("body"), context));
                }
            }
            "lexical_declaration" | "variable_declaration" => {
                self.visit_variables(node, context, out);
            }
            "expression_statement" => {
                let Some(expression) = node.named_child(0) else {
                    return;
                };
                match expression.kind() {
                    // `namespace X {}` without a modifier parses as an expression.
                    "internal_module" => self.visit_statement(expression, context, out),
                    "assignment_expression" => self.visit_assignment(expression, context, out),
                    "call_expression" => {
                        if let Some(source) = self.required_module(expression) {
                            self.imports.push(Import {
                                source,
                                items: SmallVec::new(),
                                statement: self.initializer(expression),
                            });
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn visit_import(&mut self, node: Node) {
        let require = find_child_by_kind(node, "import_require_clause");
        let Some(source) = require.unwrap_or(node).child_by_field_name("source") else {
            return;
        };

        let mut items = Vec::new();
        if require.is_some() {
            items.push("default".to_string());
        }
        if let Some(clause) = find_child_by_kind(node, "import_clause") {
            for child in clause.named_children(&mut clause.walk()) {
                match child.kind() {
                    "identifier" => items.push("default".to_string()),
                    "namespace_import" => items.push("*".to_string()),
                    "named_imports" => items.extend(self.specifier_names(child)),
                    _ => {}
                }
            }
        }

        self.imports.push(Import {
            source: self.unquoted(source),
            items: items.into(),
            statement: self.statement_text(node),
        });
    }

    /// `import Name = Some.Namespace`
    fn visit_import_alias(&mut self, node: Node, context: &Context, out: &mut Vec<Declaration>) {
        let target = node.named_children(&mut node.walk()).last();
        let import = Import {
            source: target.map(|t| self.text(t)).unwrap_or_default(),
            items: SmallVec::new(),
            statement: format!("{}{}", context.prefix, self.statement_text(node)),
        };
        self.push_export_list(import, context, out);
    }

    /// Names listed in `{ a, b as c }` of an import or export.
    fn specifier_names(&self, list: Node) -> Vec<String> {
        list.named_children(&mut list.walk())
            .filter_map(|specifier| self.name_of(specifier))
            .collect()
    }

    /// Record a statement that exports things declared elsewhere.
    ///
    /// It is kept with the imports, or as a member of the module containing it.
    fn push_export_list(&mut self, import: Import, context: &Context, out: &mut Vec<Declaration>) {
        if context.scope == Scope::File {
            self.imports.push(import);
        } else {
            out.push(Declaration::Const {
                name: import.items.join(", "),
                header: import.statement,
                ty: String::new(),
                visibility: Visibility::Public,
                location: context.location,
                doc: self.doc(context.anchor),
            });
        }
    }

    fn visit_export(&mut self, node: Node, context: &Context, out: &mut Vec<Declaration>) {
        let has = |kind: &str| find_child_by_kind(node, kind).is_some();
        let lead = if has("default") {
            "export default"
        } else if has("=") {
            "export ="
        } else {
            "export"
        };

        if let Some(declaration) = node.child_by_field_name("declaration") {
            let context = Context {
                prefix: format!("{lead} "),
                ..context.clone()
            };
            self.visit_statement(declaration, &context, out);
            return;
        }

        if let Some(value) = export_value(node) {
            if value.kind() == "identifier" {
                let import = Import {
                    source: String::new(),
                    items: vec![self.text(value)].into(),
                    statement: self.statement_text(node),
                };
                self.push_export_list(import, context, out);
                return;
            }
            let name = self.name_of(value).unwrap_or_else(|| "default".into());
            out.push(if value.kind() == "object" {
                Declaration::Const {
                    name,
                    header: format!("{lead} {}", self.exported_object(value)),
                    ty: String::new(),
                    visibility: Visibility::Public,
                    location: context.location,
                    doc: self.doc(context.anchor),
                }
            } else {
                self.valued(lead, value, name, None, Visibility::Public, context)
            });
            return;
        }

        let clause = find_child_by_kind(node, "export_clause");
        let source = node.child_by_field_name("source");
        let items = match clause {
            Some(clause) => self.specifier_names(clause),
            None if source.is_some() => vec!["*".to_string()],
            None => Vec::new(),
        };
        if clause.is_some() && items.is_empty() && source.is_none() {
            return; // `export {}` only marks the file as a module
        }
        let import = Import {
            source: source.map(|s| self.unquoted(s)).unwrap_or_default(),
            items: items.into(),
            statement: self.statement_text(node),
        };
        self.push_export_list(import, context, out);
    }

    fn visit_variables(&mut self, node: Node, context: &Context, out: &mut Vec<Declaration>) {
        let keyword = node.child(0).map(|k| self.text(k)).unwrap_or_default();
        let declarators: Vec<Node> = node
            .named_children(&mut node.walk())
            .filter(|c| c.kind() == "variable_declarator")
            .collect();

        for (i, declarator) in declarators.iter().enumerate() {
            let Some(binding) = declarator.child_by_field_name("name") else {
                continue;
            };
            let value = declarator.child_by_field_name("value");
            // `const a = 1, b = 2`: each gets its own lines, and the statement's
            // doc comment belongs to the first.
            let own_context = Context {
                anchor: if i == 0 { context.anchor } else { *declarator },
                location: if declarators.len() == 1 {
                    context.location
                } else {
                    location(*declarator)
                },
                ..context.clone()
            };

            if let (false, Some(value)) = (context.is_visible(), value) {
                if let Some(source) = self.required_module(value) {
                    let statement = format!(
                        "{keyword} {} {}",
                        self.render(*declarator, declarator.start_byte(), value.start_byte()),
                        self.initializer(value)
                    );
                    self.imports.push(Import {
                        source,
                        items: self.required_items(binding, value).into(),
                        statement,
                    });
                    continue;
                }
            }

            let mut names = Vec::new();
            self.bound_names(binding, &mut names);
            let is_exported = names.iter().any(|n| self.exported_names.contains(n))
                || value.is_some_and(|v| self.any_cjs_exports(&assignment_parts(v).0));
            // The functions of a script are global, unlike those of a module.
            let is_wrapped = names.iter().any(|n| self.wrapped_names.contains(n));
            let is_global = (!self.is_module || is_wrapped) && value.is_some_and(is_callable);
            let visibility = match context.scope {
                Scope::File if !context.is_visible() && !is_exported && !is_global => {
                    Visibility::Private
                }
                _ => own_context.visibility(),
            };

            let end = value.map_or(declarator.end_byte(), |v| v.start_byte());
            let lead = format!(
                "{}{keyword} {}",
                context.prefix,
                self.render(*declarator, declarator.start_byte(), end)
            );
            let name = names.join(", ");
            let ty = declarator.child_by_field_name("type");
            out.push(match value {
                Some(value) => self.valued(&lead, value, name, ty, visibility, &own_context),
                None => Declaration::Const {
                    name,
                    header: lead,
                    ty: self.annotated_type(ty),
                    visibility,
                    location: own_context.location,
                    doc: self.doc(own_context.anchor),
                },
            });
        }
    }

    /// CommonJS exports, and functions assigned to properties.
    fn visit_assignment(&mut self, node: Node, context: &Context, out: &mut Vec<Declaration>) {
        let (targets, Some(value)) = assignment_parts(node) else {
            return;
        };
        let Some(target) = targets.first() else {
            return;
        };
        let is_export = self.any_cjs_exports(&targets);
        let is_property_callable = target.kind() == "member_expression" && is_callable(value);
        if !is_export && !is_property_callable {
            return;
        }
        // Compilers emit `exports.a = exports.b = void 0` ahead of the real values.
        if self.text(value) == "void 0" {
            return;
        }

        let lead = self.render(node, node.start_byte(), value.start_byte());
        if is_export {
            let source = self.required_module(value);
            let is_list = source.is_some() || matches!(value.kind(), "identifier" | "object");
            if is_list {
                let (statement, items) = match value.kind() {
                    "object" => (self.exported_object(value), self.object_keys(value)),
                    "identifier" => (self.text(value), vec![self.text(value)]),
                    _ => (self.initializer(value), Vec::new()),
                };
                let import = Import {
                    source: source.unwrap_or_default(),
                    items: items.into(),
                    statement: format!("{lead} {statement}"),
                };
                self.push_export_list(import, context, out);
                return;
            }
        }

        let property = target.child_by_field_name("property");
        let name = match property {
            Some(p) if self.is_cjs_exports(*target) && !self.is_module_exports(*target) => {
                self.text(p)
            }
            _ => self
                .name_of(value)
                .filter(|_| is_export)
                .unwrap_or_else(|| one_line(*target, self.content)),
        };
        // `App.displayName = ..` belongs to `App`.
        let owner = name.split('.').next().unwrap_or(&name);
        let visibility = if is_export || !self.is_module || self.exported_names.contains(owner) {
            Visibility::Public
        } else {
            Visibility::Private
        };
        out.push(self.valued(&lead, value, name, None, visibility, context));
    }

    // ------------------------------------------------------------------
    // Declarations
    // ------------------------------------------------------------------

    /// A declaration giving `value` a name; `lead` is everything before the value.
    fn valued(
        &self,
        lead: &str,
        value: Node,
        name: String,
        ty: Option<Node>,
        visibility: Visibility,
        context: &Context,
    ) -> Declaration {
        let header = format!("{lead} {}", self.initializer(value));
        let inner = unwrap_expression(value);
        if inner.kind() == "class" {
            return Declaration::Class {
                name,
                header,
                members: self.class_members(inner),
                visibility,
                location: context.location,
                doc: self.doc(context.anchor),
            };
        }
        if is_function(inner.kind()) {
            return Declaration::Function {
                name,
                signature: header,
                visibility,
                location: context.location,
                is_async: is_async(inner),
                is_test: false,
                doc: self.doc(context.anchor),
            };
        }
        Declaration::Const {
            name,
            header,
            ty: self.annotated_type(ty),
            visibility,
            location: context.location,
            doc: self.doc(context.anchor),
        }
    }

    fn function(&self, node: Node, context: &Context) -> Option<Declaration> {
        if self.implements_overload(node, context.anchor) {
            return None;
        }
        let mut name = self.name_of(node)?;
        let mut header = self.header(node);
        // A nameless default export, which `mask_unsupported` gave a name.
        if self.content[node.start_byte()..].starts_with("default") {
            let start = node.child_by_field_name("name")?.end_byte();
            let end = node
                .child_by_field_name("body")
                .map_or(node.end_byte(), |body| body.start_byte());
            name = "default".into();
            header = format!("default function {}", self.render(node, start, end));
            header = without_semicolon(header);
        }
        Some(Declaration::Function {
            name,
            signature: format!("{}{header}", context.prefix),
            visibility: context.visibility(),
            location: context.location,
            is_async: is_async(node),
            is_test: false,
            doc: self.doc(context.anchor),
        })
    }

    /// Whether `node` is the body of a function whose overloads precede it;
    /// callers only see the overloads.
    fn implements_overload(&self, node: Node, anchor: Node) -> bool {
        if node.child_by_field_name("body").is_none() {
            return false;
        }
        let previous =
            std::iter::successors(anchor.prev_named_sibling(), |n| n.prev_named_sibling())
                .find(|n| !is_trivia(n));
        let Some(mut previous) = previous else {
            return false;
        };
        while let Some(inner) = previous.child_by_field_name("declaration") {
            previous = inner;
        }
        matches!(previous.kind(), "function_signature" | "method_signature")
            && self.name_of(previous) == self.name_of(node)
    }

    fn class(&self, node: Node, name: String, header: String, context: &Context) -> Declaration {
        Declaration::Class {
            name,
            header,
            members: self.class_members(node),
            visibility: context.visibility(),
            location: context.location,
            doc: self.doc(context.anchor),
        }
    }

    fn class_members(&self, class: Node) -> Vec<Declaration> {
        let Some(body) = class.child_by_field_name("body") else {
            return Vec::new();
        };
        let mut members = body
            .named_children(&mut body.walk())
            .filter_map(|member| self.class_member(member))
            .collect();
        self.retain_requested(&mut members);
        members
    }

    fn class_member(&self, node: Node) -> Option<Declaration> {
        let visibility = self.member_visibility(node);
        match node.kind() {
            "method_definition" | "method_signature" | "abstract_method_signature" => {
                if self.implements_overload(node, node) {
                    return None;
                }
                Some(Declaration::Function {
                    name: self.name_of(node)?,
                    signature: self.header(node),
                    visibility,
                    location: location(node),
                    is_async: is_async(node),
                    is_test: false,
                    doc: self.doc(node),
                })
            }
            "public_field_definition" => {
                let mut header = self.header(node);
                if let Some(value) = node.child_by_field_name("value") {
                    let lead = self.render(node, undecorated_start(node), value.start_byte());
                    header = format!("{lead} {}", self.initializer(value));
                }
                Some(Declaration::Const {
                    name: self.name_of(node)?,
                    header,
                    ty: self.annotated_type(node.child_by_field_name("type")),
                    visibility,
                    location: location(node),
                    doc: self.doc(node),
                })
            }
            "index_signature" => {
                let header = self.header(node);
                Some(Declaration::Const {
                    name: header.clone(),
                    header,
                    ty: self.annotated_type(node.child_by_field_name("type")),
                    visibility,
                    location: location(node),
                    doc: self.doc(node),
                })
            }
            _ => None,
        }
    }

    fn member_visibility(&self, node: Node) -> Visibility {
        let is_hash_private = node
            .child_by_field_name("name")
            .is_some_and(|n| n.kind() == "private_property_identifier");
        if is_hash_private {
            return Visibility::Private;
        }
        let modifier = find_child_by_kind(node, "accessibility_modifier").map(|m| self.text(m));
        // Subclasses have to implement abstract members, even protected ones.
        let is_abstract = find_child_by_kind(node, "abstract").is_some();
        match modifier.as_deref() {
            Some("private") => Visibility::Private,
            _ if is_abstract => Visibility::Public,
            Some("protected") => Visibility::Protected,
            _ => Visibility::Public,
        }
    }

    fn interface(&self, node: Node, context: &Context) -> Option<Declaration> {
        let members = node
            .child_by_field_name("body")
            .map(|body| {
                body.named_children(&mut body.walk())
                    .filter(|m| is_type_member(m.kind()))
                    .map(|m| Member::new(self.statement_text(m), self.doc(m)))
                    .collect()
            })
            .unwrap_or_default();
        Some(Declaration::Interface {
            name: self.name_of(node)?,
            header: format!("{}{}", context.prefix, self.header(node)),
            members,
            visibility: context.visibility(),
            location: context.location,
            doc: self.doc(context.anchor),
        })
    }

    fn type_alias(&self, node: Node, context: &Context) -> Option<Declaration> {
        let value = node.child_by_field_name("value")?;
        let target = self.render(value, value.start_byte(), value.end_byte());
        let lead = self.render(node, node.start_byte(), value.start_byte());
        Some(Declaration::TypeAlias {
            name: self.name_of(node)?,
            header: format!("{}{lead} {target}", context.prefix),
            target,
            visibility: context.visibility(),
            location: context.location,
            doc: self.doc(context.anchor),
        })
    }

    fn enumeration(&self, node: Node, context: &Context) -> Option<Declaration> {
        let variants = node
            .child_by_field_name("body")
            .map(|body| {
                body.named_children(&mut body.walk())
                    .filter(|v| v.kind() != "comment")
                    .map(|v| match v.child_by_field_name("value") {
                        Some(value) => format!(
                            "{} {}",
                            self.render(v, v.start_byte(), value.start_byte()),
                            self.initializer(value)
                        ),
                        None => self.text(v),
                    })
                    .collect()
            })
            .unwrap_or_default();
        Some(Declaration::Enum {
            name: self.name_of(node)?,
            header: format!("{}{}", context.prefix, self.header(node)),
            variants,
            visibility: context.visibility(),
            location: context.location,
            methods: Vec::new(),
            implements: Vec::new(),
            doc: self.doc(context.anchor),
        })
    }

    fn module(
        &mut self,
        node: Node,
        name: String,
        body: Option<Node>,
        context: &Context,
    ) -> Declaration {
        let mut members = Vec::new();
        if let Some(body) = body {
            // Without any `export` a namespace can only be useful in a
            // declaration file, where its members are implicitly exported.
            let is_ambient = context.scope == Scope::Ambient
                || context.prefix.contains("declare ")
                || find_child_by_kind(body, "export_statement").is_none();
            let scope = if is_ambient {
                Scope::Ambient
            } else {
                Scope::Namespace
            };
            self.visit_scope(body, scope, &mut members);
        }
        let header = if matches!(node.kind(), "ambient_declaration" | "statement_block") {
            format!("{}{name}", context.prefix)
        } else {
            format!("{}{}", context.prefix, self.header(node))
        };
        Declaration::Module {
            name,
            header,
            members,
            visibility: context.visibility(),
            location: context.location,
            doc: self.doc(context.anchor),
        }
    }

    // ------------------------------------------------------------------
    // CommonJS
    // ------------------------------------------------------------------

    /// The module loaded by `require('x')`, possibly followed by property
    /// accesses and calls as in `require('debug')('app')`.
    fn required_module(&self, value: Node) -> Option<String> {
        let mut node = value;
        loop {
            node = match node.kind() {
                "member_expression" => node.child_by_field_name("object")?,
                "call_expression" => {
                    let function = node.child_by_field_name("function")?;
                    if function.kind() == "identifier" && self.text(function) == "require" {
                        let arguments = node.child_by_field_name("arguments")?;
                        let source = arguments.named_child(0)?;
                        return (source.kind() == "string").then(|| self.unquoted(source));
                    }
                    function
                }
                _ => return None,
            };
        }
    }

    /// What `binding = require(...)` takes from the module.
    fn required_items(&self, binding: Node, value: Node) -> Vec<String> {
        if binding.kind() == "object_pattern" {
            return self.object_keys(binding);
        }
        value
            .child_by_field_name("property")
            .map_or_else(|| vec!["default".to_string()], |p| vec![self.text(p)])
    }

    fn is_module_exports(&self, node: Node) -> bool {
        let field_is = |field: &str, text: &str| {
            node.child_by_field_name(field)
                .is_some_and(|n| self.text(n) == text)
        };
        node.kind() == "member_expression"
            && field_is("object", "module")
            && field_is("property", "exports")
    }

    /// Whether `node` is `exports`, `module.exports` or a direct property of either.
    fn is_cjs_exports(&self, node: Node) -> bool {
        let is_root = |n: Node| {
            self.is_module_exports(n) || (n.kind() == "identifier" && self.text(n) == "exports")
        };
        is_root(node) || node.child_by_field_name("object").is_some_and(is_root)
    }

    fn any_cjs_exports(&self, targets: &[Node]) -> bool {
        targets.iter().any(|t| self.is_cjs_exports(*t))
    }

    /// Property names of an object literal or pattern.
    fn object_keys(&self, object: Node) -> Vec<String> {
        object
            .named_children(&mut object.walk())
            .filter_map(|property| {
                let key = match property.kind() {
                    "pair" | "pair_pattern" => property.child_by_field_name("key")?,
                    "method_definition" => property.child_by_field_name("name")?,
                    "object_assignment_pattern" => property.child_by_field_name("left")?,
                    "comment" => return None,
                    _ => property,
                };
                Some(self.unquoted(key))
            })
            .collect()
    }

    /// An object literal that is a module's export: every property, without bodies.
    fn exported_object(&self, object: Node) -> String {
        let mut out = String::new();
        for property in object.named_children(&mut object.walk()) {
            if property.kind() == "comment" {
                continue;
            }
            out.push_str(if out.is_empty() { "{ " } else { ", " });
            if out.len() > MAX_EXPORTED_OBJECT {
                out.push_str("...");
                break;
            }
            match property.child_by_field_name("value") {
                Some(value) => {
                    let key = self.render(property, property.start_byte(), value.start_byte());
                    out.push_str(&format!("{key} {}", self.initializer(value)));
                }
                None => out.push_str(&self.header(property)),
            }
        }
        out.push_str(if out.is_empty() { "{}" } else { " }" });
        out
    }

    // ------------------------------------------------------------------
    // Source text
    // ------------------------------------------------------------------

    fn text(&self, node: Node) -> String {
        node_text(node, self.content)
    }

    /// Text of a node, without the quotes if it is a string.
    fn unquoted(&self, node: Node) -> String {
        if node.kind() != "string" {
            return self.text(node);
        }
        node.named_children(&mut node.walk())
            .map(|part| self.text(part))
            .collect()
    }

    fn name_of(&self, node: Node) -> Option<String> {
        node.child_by_field_name("name").map(|n| self.unquoted(n))
    }

    /// Names a variable declaration introduces, looking into destructuring.
    fn bound_names(&self, binding: Node, names: &mut Vec<String>) {
        match binding.kind() {
            "identifier" | "shorthand_property_identifier_pattern" => {
                names.push(self.text(binding));
            }
            "pair_pattern" => {
                if let Some(value) = binding.child_by_field_name("value") {
                    self.bound_names(value, names);
                }
            }
            "assignment_pattern" | "object_assignment_pattern" => {
                if let Some(left) = binding.child_by_field_name("left") {
                    self.bound_names(left, names);
                }
            }
            "object_pattern" | "array_pattern" | "rest_pattern" => {
                for child in binding.named_children(&mut binding.walk()) {
                    self.bound_names(child, names);
                }
            }
            _ => {}
        }
    }

    /// The type in a `: T` annotation, or nothing.
    fn annotated_type(&self, annotation: Option<Node>) -> String {
        annotation
            .and_then(|a| {
                a.named_children(&mut a.walk())
                    .find(|c| c.kind() != "comment")
            })
            .map(|ty| self.render(ty, ty.start_byte(), ty.end_byte()))
            .unwrap_or_default()
    }

    /// A declaration up to its body, without decorators.
    fn header(&self, node: Node) -> String {
        let end = node
            .child_by_field_name("body")
            .map_or(node.end_byte(), |body| body.start_byte());
        without_semicolon(self.render(node, undecorated_start(node), end))
    }

    fn statement_text(&self, node: Node) -> String {
        without_semicolon(self.render(node, node.start_byte(), node.end_byte()))
    }

    /// An expression as written if short, otherwise its outline. Functions and
    /// classes always lose their body only.
    fn initializer(&self, value: Node) -> String {
        self.shortened(value, &mut 0)
    }

    /// Like [`Self::initializer`], adding to `kept` the length of the contents
    /// that the outline keeps, which do not count towards the limit.
    fn shortened(&self, value: Node, kept: &mut usize) -> String {
        if is_function(value.kind()) || value.kind() == "class" {
            return self.callable_header(value);
        }
        // Skip rendering what cannot fit even without its whitespace.
        if value.end_byte() - value.start_byte() <= 8 * MAX_INITIALIZER {
            let text = self.render(value, value.start_byte(), value.end_byte());
            if text.len() <= MAX_INITIALIZER {
                if self.contents(value).is_some() {
                    *kept += text.len();
                }
                return text;
            }
        }
        let mut kept_here = 0;
        let outline = self.outline(value, &mut kept_here);
        // `...(...)` says no more than `...`.
        let is_informative =
            !outline.starts_with("...") && outline.len() <= MAX_INITIALIZER + kept_here;
        if is_informative || is_callable(value) {
            *kept += kept_here;
            outline
        } else {
            "...".to_string()
        }
    }

    fn callable_header(&self, node: Node) -> String {
        // Follow curried arrows (`a => b => {}`) to the innermost body.
        let mut body = node.child_by_field_name("body");
        while let Some(inner) = body.filter(|b| b.kind() == "arrow_function") {
            body = inner.child_by_field_name("body");
        }
        let end = body.map_or(node.end_byte(), |b| b.start_byte());
        let mut header = self.render(node, undecorated_start(node), end);
        if node.kind() == "arrow_function" {
            header.push_str(" ...");
        }
        header
    }

    /// Shape of a long expression, e.g. `z.object({ id, name }).strict()`.
    fn outline(&self, node: Node, kept: &mut usize) -> String {
        let field = |name: &str| node.child_by_field_name(name);
        let verbatim =
            |child: Option<Node>| child.map_or(String::new(), |c| one_line(c, self.content));
        let mut part = |child: Option<Node>| {
            child.map_or("...".to_string(), |child| self.shortened(child, kept))
        };

        match node.kind() {
            "call_expression" | "new_expression" => {
                let is_new = node.kind() == "new_expression";
                format!(
                    "{}{}{}{}",
                    if is_new { "new " } else { "" },
                    part(field(if is_new { "constructor" } else { "function" })),
                    verbatim(field("type_arguments")),
                    field("arguments").map_or(String::new(), |a| self.arguments(a, kept))
                )
            }
            "member_expression" => {
                format!("{}.{}", part(field("object")), verbatim(field("property")))
            }
            "parenthesized_expression" => format!("({})", part(node.named_child(0))),
            "await_expression" => format!("await {}", part(node.named_child(0))),
            "as_expression" | "satisfies_expression" => {
                let inner = node.named_child(0);
                let start = inner.map_or(node.start_byte(), |i| i.end_byte());
                let ty = self.render(node, start, node.end_byte());
                format!("{} {ty}", part(inner))
            }
            "object" => "{...}".to_string(),
            "array" => match self.string_array(node) {
                Some(list) => {
                    *kept += list.len();
                    list
                }
                None => "[...]".to_string(),
            },
            _ => "...".to_string(),
        }
    }

    /// Arguments of an elided call: `(...)`, unless one has contents worth
    /// keeping, as in `('users', { id, name }, ...)`.
    fn arguments(&self, node: Node, kept: &mut usize) -> String {
        if node.kind() == "template_string" {
            return "`...`".to_string();
        }
        let arguments = expressions(node);
        if arguments.is_empty() {
            return "()".to_string();
        }
        let found = arguments
            .iter()
            .enumerate()
            .find_map(|(i, argument)| Some((i, self.contents(*argument)?)));
        let Some((index, contents)) = found else {
            return "(...)".to_string();
        };
        let mut shown: Vec<String> = arguments[..index]
            .iter()
            .map(|argument| {
                if is_callable(*argument) {
                    "...".to_string()
                } else {
                    self.initializer(*argument)
                }
            })
            .collect();
        shown.push(contents);
        if shown.len() < arguments.len() {
            shown.push("...".to_string());
        }
        let text = format!("({})", shown.join(", "));
        *kept += text.len();
        text
    }

    /// What an argument of an elided call says about the value: the fields of an
    /// object, the strings of a list, or a nested call with such an argument.
    fn contents(&self, argument: Node) -> Option<String> {
        let argument = unwrap_expression(argument);
        match argument.kind() {
            "object" => self.fields(argument),
            "array" => self.string_array(argument),
            "call_expression" | "new_expression" | "member_expression" => {
                let mut kept = 0;
                let outline = self.outline(argument, &mut kept);
                (kept > 0).then_some(outline)
            }
            _ => None,
        }
    }

    /// Names of the properties of an object literal, as in `{ id, ...base }`,
    /// unless it holds options, which say little without their values.
    fn fields(&self, object: Node) -> Option<String> {
        let properties = expressions(object);
        let fields = properties.iter().filter(|p| !is_option(**p)).count();
        if 2 * fields <= properties.len() {
            return None;
        }
        let mut names: Vec<String> = properties
            .iter()
            .take(MAX_FIELDS)
            .map(|property| self.field(*property))
            .collect();
        if names.len() < properties.len() {
            names.push("...".to_string());
        }
        Some(format!("{{ {} }}", names.join(", ")))
    }

    fn field(&self, property: Node) -> String {
        if property.kind() == "spread_element" {
            let spread = property.named_children(&mut property.walk()).last();
            let spread = spread.map_or(String::new(), |s| self.initializer(s));
            return format!("...{}", spread.trim_start_matches('.'));
        }
        let key = ["key", "name"]
            .iter()
            .find_map(|field| property.child_by_field_name(field))
            .unwrap_or(property);
        let name = self.render(key, key.start_byte(), key.end_byte());
        if name.len() > MAX_INITIALIZER {
            return "[...]".to_string();
        }
        name
    }

    /// An array of nothing but string literals, unless it is long.
    fn string_array(&self, array: Node) -> Option<String> {
        let items = string_items(&expressions(array), self.content)?;
        Some(format!("[{items}]"))
    }

    /// Source text of `start..end` within `node` on one line, with nested
    /// function and class bodies elided and members of object types separated.
    fn render(&self, node: Node, start: usize, end: usize) -> String {
        let mut edits = Vec::new();
        self.collect_edits(node, start, end, &mut edits);

        let ends_in_space = |upto: usize| self.content[..upto].ends_with(char::is_whitespace);
        let starts_with_space =
            |from: usize| self.content[from..].starts_with(|c: char| c.is_whitespace() || c == '/');

        let mut out = String::new();
        let mut from = start;
        let mut push = |text: &str, spaced: bool| {
            let hugs = text.starts_with([')', ']', ',', ';']) || out.ends_with(['(', '[']);
            if spaced && !hugs && !out.is_empty() && !text.is_empty() && !out.ends_with(' ') {
                out.push(' ');
            }
            out.push_str(text);
        };
        for (edit_start, edit_end, replacement) in edits {
            let before = one_line_range(node, from, edit_start, self.content);
            push(&before, from > start && starts_with_space(from));
            push(&replacement, ends_in_space(edit_start));
            from = edit_end;
        }
        let rest = one_line_range(node, from, end, self.content);
        push(&rest, from > start && starts_with_space(from));
        out
    }

    /// Find the parts of `start..end` that must not be copied as written.
    fn collect_edits(
        &self,
        node: Node,
        start: usize,
        end: usize,
        edits: &mut Vec<(usize, usize, String)>,
    ) {
        if node.end_byte() <= start || node.start_byte() >= end {
            return;
        }
        let mut replace = |text: String| edits.push((node.start_byte(), node.end_byte(), text));
        match node.kind() {
            "statement_block" | "class_body" => replace("{...}".into()),
            "object_type" => replace(self.object_type(node)),
            // Spaces around the `${}` of a template type matter.
            "string_fragment" => {
                let text = self.text(node);
                replace(if text.contains('\n') {
                    "...".into()
                } else {
                    text
                });
            }
            "string" | "template_string" | "jsx_text" => {
                // Copied verbatim by `one_line`, so it may span lines.
                if node.start_position().row != node.end_position().row {
                    let quote = if node.kind() == "jsx_text" { "" } else { "`" };
                    replace(format!("{quote}...{quote}"));
                }
            }
            _ => {
                let mut previous: Option<Node> = None;
                for child in node.children(&mut node.walk()) {
                    let dropped = match (child.kind(), previous) {
                        // The comma ending a wrapped `{ a, b, }`.
                        ("}", Some(comma)) if comma.kind() == "," => Some(comma.byte_range()),
                        // The operator leading a wrapped union or intersection.
                        ("|" | "&", None) => Some(child.byte_range()),
                        // The line break inside a wrapped `a\n  .b()`.
                        ("." | "?.", Some(object)) if object.end_byte() < child.start_byte() => {
                            Some(object.end_byte()..child.start_byte())
                        }
                        _ => None,
                    };
                    if let Some(range) = dropped {
                        edits.push((range.start, range.end, String::new()));
                    }
                    if !is_trivia(&child) {
                        previous = Some(child);
                    }
                    self.collect_edits(child, start, end, edits);
                }
            }
        }
    }

    /// `{ a: string; b: number }`. Members may be separated by line breaks alone
    /// in the source, which would be lost on one line.
    fn object_type(&self, node: Node) -> String {
        let mut out = String::new();
        let mut separator = ";";
        for child in node.children(&mut node.walk()) {
            match child.kind() {
                "," => separator = ",",
                ";" => separator = ";",
                kind if is_type_member(kind) => {
                    out.push_str(if out.is_empty() { "{" } else { separator });
                    out.push(' ');
                    out.push_str(&self.render(child, child.start_byte(), child.end_byte()));
                }
                _ => {}
            }
        }
        out.push_str(if out.is_empty() { "{}" } else { " }" });
        out
    }

    // ------------------------------------------------------------------
    // Options
    // ------------------------------------------------------------------

    fn retain_requested(&self, declarations: &mut Vec<Declaration>) {
        if self.options.include_private {
            return;
        }
        declarations.retain(|declaration| {
            if !declaration.is_public() {
                let hidden =
                    self.hidden.get() + super::declaration_count(std::slice::from_ref(declaration));
                self.hidden.set(hidden);
            }
            declaration.is_public()
        });
    }

    fn doc(&self, node: Node) -> Option<String> {
        if !self.options.include_docs {
            return None;
        }
        self.jsdoc(node)
    }

    /// The JSDoc comment directly above `node`, looking past decorators and
    /// other comments.
    fn jsdoc(&self, node: Node) -> Option<String> {
        let mut next = node;
        let mut is_detached = false;
        while let Some(sibling) = next.prev_sibling() {
            is_detached |= next.start_position().row > sibling.end_position().row + 1;
            match sibling.kind() {
                "decorator" => {}
                "comment" => {
                    if trails_previous_item(sibling, node) {
                        return None;
                    }
                    let text = self.text(sibling);
                    let inner = text
                        .strip_prefix("/**")
                        .and_then(|t| t.strip_suffix("*/"))
                        .map(clean_jsdoc);
                    if let Some(inner) = inner {
                        if is_detached && starts_file(sibling) {
                            return None; // describes the file
                        }
                        return Some(inner).filter(|doc| !doc.is_empty());
                    }
                }
                _ => return None,
            }
            next = sibling;
        }
        None
    }
}

/// Text of a JSDoc comment, with a blank line between description and tags.
fn clean_jsdoc(inner: &str) -> String {
    let mut lines: Vec<&str> = inner
        .lines()
        .map(|line| {
            let line = line.trim();
            line.strip_prefix('*').unwrap_or(line).trim()
        })
        .collect();
    if let Some(tag) = lines.iter().position(|line| line.starts_with('@')) {
        if tag > 0 && !lines[tag - 1].is_empty() {
            lines.insert(tag, "");
        }
    }
    lines.join("\n").trim().to_string()
}

/// Whether only imports, directives and other comments precede a comment.
fn starts_file(comment: Node) -> bool {
    comment.parent().is_some_and(|p| p.kind() == "program")
        && std::iter::successors(comment.prev_sibling(), |n| n.prev_sibling()).all(|n| {
            matches!(
                n.kind(),
                "comment" | "import_statement" | "expression_statement" | "hash_bang_line"
            )
        })
}

/// Make file-scope variables visible that a visible declaration refers to with
/// `typeof`: `type Row = z.infer<typeof RowSchema>` says little without them.
fn reveal_typeof_operands(declarations: &mut [Declaration]) {
    fn collect(declaration: &Declaration, names: &mut HashSet<String>) {
        let members = match declaration {
            Declaration::Interface { members, .. } => members.as_slice(),
            _ => &[],
        };
        let signatures = members.iter().map(|m| m.signature.as_str());
        for text in signatures.chain([declaration.header()]) {
            for (_, rest) in words(text, "typeof") {
                let rest = rest.trim_start();
                let end = rest.find(|c| !is_identifier_char(c)).unwrap_or(rest.len());
                names.insert(rest[..end].to_string());
            }
        }
        for child in declaration.children().iter().filter(|c| c.is_public()) {
            collect(child, names);
        }
    }

    let mut names = HashSet::new();
    for declaration in declarations.iter().filter(|d| d.is_public()) {
        collect(declaration, &mut names);
    }
    // What becomes visible can refer to further variables.
    let mut found = !names.is_empty();
    while found {
        found = false;
        for declaration in declarations.iter_mut() {
            if let Declaration::Const {
                name, visibility, ..
            } = declaration
            {
                let is_hidden = *visibility == Visibility::Private;
                if is_hidden && name.split(", ").any(|n| names.contains(n)) {
                    *visibility = Visibility::Public;
                    collect(declaration, &mut names);
                    found = true;
                }
            }
        }
    }
}

/// Whether a comment sits at the end of an earlier item's line.
fn trails_previous_item(comment: Node, node: Node) -> bool {
    comment.end_position().row < node.start_position().row
        && previous_item(comment)
            .is_some_and(|previous| previous.end_position().row == comment.start_position().row)
}

fn is_function(kind: &str) -> bool {
    matches!(
        kind,
        "arrow_function" | "function_expression" | "generator_function"
    )
}

/// Whether an expression is a function or class, possibly wrapped in casts.
fn is_callable(value: Node) -> bool {
    let kind = unwrap_expression(value).kind();
    is_function(kind) || kind == "class"
}

/// Kinds of members of an interface or object type.
fn is_type_member(kind: &str) -> bool {
    matches!(
        kind,
        "property_signature"
            | "method_signature"
            | "index_signature"
            | "call_signature"
            | "construct_signature"
    )
}

fn is_async(node: Node) -> bool {
    find_child_by_kind(node, "async").is_some()
}

fn is_trivia(node: &Node) -> bool {
    matches!(node.kind(), "comment" | "decorator")
}

fn previous_item(node: Node) -> Option<Node> {
    std::iter::successors(node.prev_sibling(), |n| n.prev_sibling()).find(|n| !is_trivia(n))
}

fn next_item(node: Node) -> Option<Node> {
    std::iter::successors(node.next_sibling(), |n| n.next_sibling()).find(|n| !is_trivia(n))
}

/// Elements of an array, properties of an object, or arguments of a call.
fn expressions(list: Node) -> Vec<Node> {
    list.named_children(&mut list.walk())
        .filter(|c| c.kind() != "comment")
        .collect()
}

/// Whether a property is set to a literal or function, as options are, rather
/// than computed, as in the `id: z.string()` of a schema.
fn is_option(property: Node) -> bool {
    if property.kind() == "method_definition" {
        return find_child_by_kind(property, "get").is_none();
    }
    let value = property.child_by_field_name("value").unwrap_or(property);
    let value = unwrap_expression(value);
    is_callable(value)
        || matches!(
            value.kind(),
            "string"
                | "template_string"
                | "regex"
                | "number"
                | "unary_expression"
                | "true"
                | "false"
                | "null"
                | "object"
                | "array"
        )
}

/// Look through parentheses, casts and `!` to the expression itself.
fn unwrap_expression(node: Node) -> Node {
    let mut node = node;
    while matches!(
        node.kind(),
        "parenthesized_expression"
            | "as_expression"
            | "satisfies_expression"
            | "non_null_expression"
    ) {
        match node
            .named_children(&mut node.walk())
            .find(|c| !is_trivia(c))
        {
            Some(inner) => node = inner,
            None => break,
        }
    }
    node
}

/// The expression in `export default x` or `export = x`.
fn export_value(node: Node) -> Option<Node> {
    if let Some(value) = node.child_by_field_name("value") {
        return Some(value);
    }
    let equals = find_child_by_kind(node, "=")?;
    next_item(equals)
}

/// Targets and final value of `a = b = value`.
fn assignment_parts(node: Node) -> (Vec<Node>, Option<Node>) {
    let mut targets = Vec::new();
    let mut value = Some(node);
    while let Some(assignment) = value.filter(|v| v.kind() == "assignment_expression") {
        targets.extend(assignment.child_by_field_name("left"));
        value = assignment.child_by_field_name("right");
    }
    (targets, value)
}

/// Start of a declaration, after its decorators.
fn undecorated(node: Node) -> Node {
    node.children(&mut node.walk())
        .find(|c| !is_trivia(c))
        .unwrap_or(node)
}

fn undecorated_start(node: Node) -> usize {
    undecorated(node).start_byte()
}

fn location(node: Node) -> Location {
    Location::new(
        undecorated(node).start_position().row + 1,
        node.end_position().row + 1,
    )
}

fn without_semicolon(mut text: String) -> String {
    text.truncate(text.trim_end_matches([';', ' ']).len());
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_function() {
        let code = r"
export function greet(name: string): string {
    return `Hello, ${name}`;
}
";
        let (_, decls) = extract(code, Language::TypeScript, &ExtractOptions::default())
            .unwrap()
            .into_parts();
        assert_eq!(decls.len(), 1);
        assert_eq!(decls[0].name(), "greet");
    }

    #[test]
    fn test_extract_interface() {
        let code = r"
 export interface Config {
     name: string;
     timeout: number;
 }
 ";
        let (_, decls) = extract(code, Language::TypeScript, &ExtractOptions::default())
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
                assert_eq!(name, "Config");
                assert_eq!(members.len(), 2);
                assert_eq!(*visibility, Visibility::Public);
            }
            _ => panic!("expected interface"),
        }
    }

    #[test]
    fn test_top_level_interface_included_by_default() {
        let code = r"
  interface Internal {
      x: number;
  }
  ";
        let (_, decls) = extract(code, Language::TypeScript, &ExtractOptions::default())
            .unwrap()
            .into_parts();
        assert_eq!(decls.len(), 1);
        assert_eq!(decls[0].name(), "Internal");
        assert_eq!(decls[0].visibility(), Visibility::Public);
    }

    #[test]
    fn test_top_level_type_alias_included_by_default() {
        let code = r"
  type Internal = { x: number };
  ";
        let (_, decls) = extract(code, Language::TypeScript, &ExtractOptions::default())
            .unwrap()
            .into_parts();
        assert_eq!(decls.len(), 1);
        assert_eq!(decls[0].name(), "Internal");
        assert_eq!(decls[0].visibility(), Visibility::Public);
    }

    #[test]
    fn test_extract_import() {
        let code = r"
import { useState, useEffect } from 'react';
import * as utils from './utils';
";
        let (imports, _) = extract(code, Language::TypeScript, &ExtractOptions::default())
            .unwrap()
            .into_parts();
        assert_eq!(imports.len(), 2);
        assert_eq!(imports[0].source, "react");
        assert_eq!(imports[0].items.len(), 2);
    }

    #[test]
    fn test_extract_class() {
        let code = r"
 export class Handler {
     async handle(req: Request): Promise<Response> {
         return new Response();
     }
 }
 ";
        let (_, decls) = extract(code, Language::TypeScript, &ExtractOptions::default())
            .unwrap()
            .into_parts();
        assert_eq!(decls.len(), 1);

        match &decls[0] {
            Declaration::Class { name, members, .. } => {
                assert_eq!(name, "Handler");
                assert_eq!(members.len(), 1);
            }
            _ => panic!("expected class"),
        }
    }

    #[test]
    fn test_private_class_method_filtered_by_default() {
        let code = r#"
 class C {
     private secret(): string { return "x"; }
     public ok(): string { return "y"; }
 }
 "#;
        let (_, decls) = extract(code, Language::TypeScript, &ExtractOptions::default())
            .unwrap()
            .into_parts();
        assert_eq!(decls.len(), 1);

        match &decls[0] {
            Declaration::Class { members, .. } => {
                assert_eq!(members.len(), 1);
                assert_eq!(members[0].name(), "ok");
            }
            _ => panic!("expected class"),
        }

        let opts = ExtractOptions {
            include_private: true,
            include_tests: true,
            ..Default::default()
        };
        let (_, decls) = extract(code, Language::TypeScript, &opts)
            .unwrap()
            .into_parts();
        match &decls[0] {
            Declaration::Class { members, .. } => {
                assert_eq!(members.len(), 2);
            }
            _ => panic!("expected class"),
        }
    }

    fn run(code: &str, language: Language, include_private: bool) -> Extraction {
        let options = ExtractOptions {
            include_docs: true,
            include_private,
            include_tests: include_private,
        };
        extract(code, language, &options).unwrap()
    }

    fn headers(code: &str) -> Vec<String> {
        let extraction = run(code, Language::TypeScript, true);
        assert_eq!(extraction.parse_error, None);
        extraction
            .declarations
            .iter()
            .map(|d| d.header().to_string())
            .collect()
    }

    fn statements(code: &str) -> Vec<String> {
        let extraction = run(code, Language::TypeScript, true);
        extraction
            .imports
            .iter()
            .map(|i| i.statement.clone())
            .collect()
    }

    fn members(code: &str, include_private: bool) -> Vec<String> {
        run(code, Language::TypeScript, include_private).declarations[0]
            .children()
            .iter()
            .map(|d| d.header().to_string())
            .collect()
    }

    #[test]
    fn test_type_alias_keeps_whole_target() {
        let code = "export type Handler = (req: Request) => Promise<Response>;
type Opt<T = string> = { v: T };
export type U =
  | { ok: true, value: T } // yes
  | { ok: false, error: Error };
type NoSemicolons = {
  a: string
  /* b */ b: { c: 1; }
};";
        assert_eq!(
            headers(code),
            [
                "export type Handler = (req: Request) => Promise<Response>",
                "type Opt<T = string> = { v: T }",
                "export type U = { ok: true, value: T } | { ok: false, error: Error }",
                "type NoSemicolons = { a: string; b: { c: 1 } }",
            ]
        );
        let extraction = run(code, Language::TypeScript, true);
        match &extraction.declarations[1] {
            Declaration::TypeAlias { name, target, .. } => {
                assert_eq!(name, "Opt");
                assert_eq!(target, "{ v: T }");
            }
            other => panic!("expected type alias, got {other:?}"),
        }
    }

    #[test]
    fn test_arrow_bodies_are_elided() {
        let code = "export const add = (a: number, b: number): number => {
  return a + b; // BODY
};
export const fetchOne = async (id: string) => load(id);
export let id = x => x;
export const curry = (s: S) => (n: N) => { s(n) };
export const Card: React.FC<P> = ({ children }) => null;
export const fe = async function* (a: string) { yield a };
export const h = (async (req) => { await req }) as Handler;";
        assert_eq!(
            headers(code),
            [
                "export const add = (a: number, b: number): number => ...",
                "export const fetchOne = async (id: string) => ...",
                "export let id = x => ...",
                "export const curry = (s: S) => (n: N) => ...",
                "export const Card: React.FC<P> = ({ children }) => ...",
                "export const fe = async function* (a: string)",
                "export const h = (async (req) => {...}) as Handler",
            ]
        );
        let declarations = run(code, Language::TypeScript, false).declarations;
        assert_eq!(declarations[0].location(), Location::new(1, 3));
        assert!(declarations
            .iter()
            .all(|d| matches!(d, Declaration::Function { .. })));
        assert!(matches!(
            declarations[1],
            Declaration::Function { is_async: true, .. }
        ));
    }

    #[test]
    fn test_variables() {
        let code = "export const MAX = 10, MIN: number = 1;
export var old;
export const schema = z.object({
  aaaaaaaaaaaaaaaaaaaaaaaaa: z.string(), bbbbbbbbbbbbbbbbbbbbbbbbbbbbbb: z.string(),
}).strict();
export const Button = React.forwardRef<HTMLButtonElement, ButtonProps>(({ className, ...props }, ref) => {
  return render(props, ref);
});
export const table = { aaaaaaaaaaaaaaaaaaaa: 1, bbbbbbbbbbbbbbbbbbbbbbbbbbb: 2, ccccccccccccc: 3, d: 4 };
export const text = `
`;
export const { p, q: [r], ...rest } = z
  .thing() // c
  .other();
export const K = class extends Base { m() {} };";
        assert_eq!(
            headers(code),
            [
                "export const MAX = 10",
                "export const MIN: number = 1",
                "export var old",
                "export const schema = z.object({ aaaaaaaaaaaaaaaaaaaaaaaaa, bbbbbbbbbbbbbbbbbbbbbbbbbbbbbb }).strict()",
                "export const Button = React.forwardRef<HTMLButtonElement, ButtonProps>(...)",
                "export const table = {...}",
                "export const text = `...`",
                "export const { p, q: [r], ...rest } = z.thing().other()",
                "export const K = class extends Base",
            ]
        );
        let declarations = run(code, Language::TypeScript, false).declarations;
        assert_eq!(declarations[7].name(), "p, r, rest");
        assert_eq!(declarations[8].children().len(), 1);
        match &declarations[1] {
            Declaration::Const { name, ty, .. } => {
                assert_eq!(name, "MIN");
                assert_eq!(ty, "number");
            }
            other => panic!("expected const, got {other:?}"),
        }
    }

    #[test]
    fn test_elided_calls_keep_field_names() {
        let code = r#"export const Row = v.pipe(v.object({
  id: v.pipe(v.string(), v.uuid()), // key
  /* c */ "detail-type": v.string(),
  1: v.number(),
  [Key.Name]: v.string(),
  [`a
b`]: v.string(),
  nested: v.object({ inner: v.string() }),
  get parent() { return Row },
  shared,
  ...base.entries,
  ...v.object({ deep: v.string() }).entries,
  ...(isBig ? { loooooooooooooooooooooooooooong: 1 } : { shooooooooooooooooooooooooooooooooort: 1 }),
}), v.check((row) => row.id !== row.shared, 'must differ'));
export const lines = pgTable('lines', {
  id: uuid('id').primaryKey(), workspaceId: uuid('workspace_id').notNull().references(() => w.id),
}, (t) => [index('lines_workspace').on(t.workspaceId)]);
export const Strict = z.object({ aaaaaaaaaaaaaaaaaa: z.string(), bbbbbbbbbbbbbbbbbb: z.string() })
  .extend({ cccccccccccccccc: z.string() }).strict();
export const status = pgEnum('status', ['aaaaaaaaaaaaaaaaaa', 'bbbbbbbbbbbbbbbbbb', 'cccccccccccccccc', 'd'] as const);
export const wide = z.object({ FIELDS });"#;
        let fields: Vec<String> = (1..=41).map(|i| format!("f{i}: z.string()")).collect();
        let shown: Vec<String> = (1..=40).map(|i| format!("f{i}")).collect();
        assert_eq!(
            headers(&code.replace("FIELDS", &fields.join(", "))),
            [
                "export const Row = v.pipe(v.object({ id, \"detail-type\", 1, [Key.Name], [`...`], \
                 nested, parent, shared, ...base.entries, ...v.object({ deep: v.string() }).entries, ...(...) }), ...)",
                "export const lines = pgTable('lines', { id, workspaceId }, ...)",
                "export const Strict = z.object({ aaaaaaaaaaaaaaaaaa: z.string(), bbbbbbbbbbbbbbbbbb: z.string() })\
                 .extend({ cccccccccccccccc }).strict()",
                "export const status = pgEnum('status', ['aaaaaaaaaaaaaaaaaa', 'bbbbbbbbbbbbbbbbbb', \
                 'cccccccccccccccc', 'd'])",
                &format!(
                    "export const wide = z.object({{ {}, ... }})",
                    shown.join(", ")
                ),
            ]
        );
    }

    #[test]
    fn test_elided_calls_hide_options() {
        let code = "export default defineConfig({
  plugins: [react(), tailwind()], server: { port: 3000, proxy: { '/api': 'http://localhost' } }, base,
});
export const search = createTool('search', {
  description: 'a', get size() { return 1 }, async *run() {}, execute: async () => { go() }, input: Input,
});
export const empty = make({}, 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa');";
        assert_eq!(
            headers(code),
            [
                "export default defineConfig(...)",
                "export const search = createTool(...)",
                "export const empty = make(...)",
            ]
        );
    }

    #[test]
    fn test_string_lists_are_kept() {
        let code = "export const STATES = [
  'aaaaaaaaaaaaaaaaaaaaaaaaa', // first
  'bbbbbbbbbbbbbbbbbbbbbbbbb', \"cccccccccccccccccccccccccccccc\",
] as const;
export const SET = new Set<string>(['aaaaaaaaaaaaaaaaaaaaaaaaa', 'bbbbbbbbbbbbbbbbbbbbbbbbb', 'ccccccccccccc']);
export const MIXED = ['aaaaaaaaaaaaaaaaaaaaaaaaa', 'bbbbbbbbbbbbbbbbbbbbbbbbb', 'cccccccccccccccccccccc', d];
export enum Color { Red = 'red', Green = 'green' }";
        assert_eq!(
            headers(code),
            [
                "export const STATES = ['aaaaaaaaaaaaaaaaaaaaaaaaa', 'bbbbbbbbbbbbbbbbbbbbbbbbb', \
                 \"cccccccccccccccccccccccccccccc\"] as const",
                "export const SET = new Set<string>(['aaaaaaaaaaaaaaaaaaaaaaaaa', \
                 'bbbbbbbbbbbbbbbbbbbbbbbbb', 'ccccccccccccc'])",
                "export const MIXED = [...]",
                "export enum Color",
            ]
        );
        match &run(code, Language::TypeScript, false).declarations[3] {
            Declaration::Enum { variants, .. } => {
                assert_eq!(variants.as_slice(), ["Red = 'red'", "Green = 'green'"]);
            }
            other => panic!("expected enum, got {other:?}"),
        }
    }

    #[test]
    fn test_abstract_members_are_public() {
        let code = "export abstract class Base {
  protected abstract area(): number;
  protected abstract readonly unit: string;
  private abstract odd(): void;
  protected helper(): void {}
}";
        assert_eq!(
            members(code, false),
            [
                "protected abstract area(): number",
                "protected abstract readonly unit: string",
            ]
        );
        assert_eq!(run(code, Language::TypeScript, false).hidden, 2);
    }

    #[test]
    fn test_internal_variables_are_private_unless_exported_elsewhere() {
        let code = "const internal = 1;
const listed = 2;
const Main = memo(Inner);
const helper = () => 1;
export { listed as renamed };
export default Main;";
        let names: Vec<_> = run(code, Language::TypeScript, false)
            .declarations
            .iter()
            .map(|d| d.name().to_string())
            .collect();
        assert_eq!(names, ["listed", "Main"]);
        assert_eq!(headers(code).len(), 4);
    }

    #[test]
    fn test_ambient_declarations_and_overloads() {
        let code = "export function parse(input: string): Node;
export declare const version: string;
export declare class Parser { feed(s: string): void; private x; }
declare namespace NS { function f(): void; const c: number }
declare module '*.svg' { const content: string; export default content; }
declare module 'bare';
declare global { interface Window { app: string } }
export function over(a: string): string;
export function over(a: number): number;
export function over(a: any): any { return a }";
        assert_eq!(
            headers(code),
            [
                "export function parse(input: string): Node",
                "export declare const version: string",
                "export declare class Parser",
                "declare namespace NS",
                "declare module '*.svg'",
                "declare module 'bare'",
                "declare global",
                "export function over(a: string): string",
                "export function over(a: number): number",
            ]
        );
        let declarations = run(code, Language::TypeScript, false).declarations;
        let nested = |i: usize| -> Vec<&str> {
            let children: &[Declaration] = declarations[i].children();
            children.iter().map(|d| d.header()).collect()
        };
        assert_eq!(nested(2), ["feed(s: string): void"]);
        assert_eq!(nested(3), ["function f(): void", "const c: number"]);
        assert_eq!(
            nested(4),
            ["const content: string", "export default content"]
        );
        assert_eq!(nested(6), ["interface Window"]);
        assert_eq!(declarations[4].name(), "*.svg");
    }

    #[test]
    fn test_reexports_and_export_lists() {
        let code = "export * from './all';
export * as ns from './ns';
export {
  a,
  b as c,
} from './named';
export type { T } from './types';
export { foo as bar };
export {};
export default foo;";
        let extraction = run(code, Language::TypeScript, false);
        assert_eq!(extraction.declarations.as_slice(), []);
        let imports: Vec<_> = extraction
            .imports
            .iter()
            .map(|i| (i.statement.as_str(), i.source.as_str(), i.items.join(" ")))
            .collect();
        assert_eq!(
            imports,
            [
                ("export * from './all'", "./all", "*".to_string()),
                ("export * as ns from './ns'", "./ns", "*".to_string()),
                (
                    "export { a, b as c } from './named'",
                    "./named",
                    "a b".to_string()
                ),
                (
                    "export type { T } from './types'",
                    "./types",
                    "T".to_string()
                ),
                ("export { foo as bar }", "", "foo".to_string()),
                ("export default foo", "", "foo".to_string()),
            ]
        );
    }

    #[test]
    fn test_default_exports() {
        let cases = [
            (
                "export default function Named(a: A) {}",
                "Named",
                "export default function Named(a: A)",
            ),
            (
                "export default function (a: A): B { return a }",
                "default",
                "export default function (a: A): B",
            ),
            (
                "export default (a: A): B => a;",
                "default",
                "export default (a: A): B => ...",
            ),
            (
                "export default class extends X { m() {} }",
                "default",
                "export default class extends X",
            ),
            (
                "export default defineConfig({ a: 1 });",
                "default",
                "export default defineConfig({ a: 1 })",
            ),
            (
                "export default { name: 'x', async fetch(req) { return req }, on: () => {} };",
                "default",
                "export default { name: 'x', async fetch(req), on: () => ... }",
            ),
            ("export = make();", "default", "export = make()"),
        ];
        for (code, name, header) in cases {
            let declarations = run(code, Language::TypeScript, false).declarations;
            assert_eq!(declarations.len(), 1, "{code}");
            assert_eq!(declarations[0].name(), name);
            assert_eq!(declarations[0].header(), header);
        }
    }

    #[test]
    fn test_commonjs() {
        let code = "const fs = require('fs');
const { join, x: y } = require('path');
var other = require('./other'), debug = require('debug')('app');
require('./side');
exports.a = exports.b = void 0;
const LIMIT = 5, PRIVATE = 6;
module.exports = { LIMIT, run: helper, inline(a) { return a }, ...other };
module.exports.foo = function foo(x) { return x };
exports.bar = async (y) => y;
exports.K = 3;
module.exports = exports = class Server { listen(port) {} };
module.exports = require('./lib');
Foo.prototype.run = function (n) {};
Foo.displayName = 'x';";
        assert_eq!(
            statements(code),
            [
                "const fs = require('fs')",
                "const { join, x: y } = require('path')",
                "var other = require('./other')",
                "var debug = require('debug')('app')",
                "require('./side')",
                "module.exports = { LIMIT, run: helper, inline(a), ...other }",
                "module.exports = require('./lib')",
            ]
        );
        let extraction = run(code, Language::Tsx, false);
        assert_eq!(extraction.imports[1].source, "path");
        assert_eq!(extraction.imports[1].items.to_vec(), ["join", "x"]);
        let declarations: Vec<_> = extraction
            .declarations
            .iter()
            .map(|d| (d.name(), d.header()))
            .collect();
        assert_eq!(
            declarations,
            [
                ("LIMIT", "const LIMIT = 5"),
                ("foo", "module.exports.foo = function foo(x)"),
                ("bar", "exports.bar = async (y) => ..."),
                ("K", "exports.K = 3"),
                ("Server", "module.exports = exports = class Server"),
            ]
        );
        // LIMIT and PRIVATE are one statement; `Foo` is not exported.
        assert_eq!(extraction.hidden, 2);
    }

    #[test]
    fn test_class_members_and_heritage() {
        let code = "@Injectable()
export abstract class Svc<T> extends Base<T> implements IFoo, IBar {
  static count = 0;
  readonly name: string;
  @Input() private secret = 1;
  handler = (e: Event): void => { log(e) };
  #hard = 2;
  constructor(private cfg: Config) { super() }
  #hidden(): void {}
  protected prot() {}
  [Symbol.iterator]() {}
  'quoted-name'(): void {}
  static create<U>(u: U): Svc<U> { return u }
  get size(): number { return 1 }
  set size(v: number) {}
  async *iter(): AsyncIterator<T> {}
  isT(x: unknown): x is T { return true }
  abstract area(): number;
  over(a: string): void;
  over(a: any): void {}
  static { init() }
}";
        assert_eq!(
            headers(code),
            ["export abstract class Svc<T> extends Base<T> implements IFoo, IBar"]
        );
        let public = [
            "static count = 0",
            "readonly name: string",
            "handler = (e: Event): void => ...",
            "constructor(private cfg: Config)",
            "[Symbol.iterator]()",
            "'quoted-name'(): void",
            "static create<U>(u: U): Svc<U>",
            "get size(): number",
            "set size(v: number)",
            "async *iter(): AsyncIterator<T>",
            "isT(x: unknown): x is T",
            "abstract area(): number",
            "over(a: string): void",
        ];
        assert_eq!(members(code, false), public);
        let all = members(code, true);
        assert_eq!(all.len(), public.len() + 4);
        for private in [
            "private secret = 1",
            "#hard = 2",
            "#hidden(): void",
            "protected prot()",
        ] {
            assert!(all.iter().any(|m| m == private), "missing {private}");
        }
        let class = &run(code, Language::TypeScript, false).declarations[0];
        assert_eq!(class.location(), Location::new(2, 22));
        assert!(matches!(class.children()[0], Declaration::Const { .. }));
    }

    #[test]
    fn test_enums_and_namespaces() {
        let code = "export const enum Color { Red = 'r', Green = 1 << 2, 'x-y', }
export namespace Util { export function f(): void {} function g() {} }
namespace A.B { export const x = 1 }";
        assert_eq!(
            headers(code),
            [
                "export const enum Color",
                "export namespace Util",
                "namespace A.B"
            ]
        );
        let declarations = run(code, Language::TypeScript, true).declarations;
        match &declarations[0] {
            Declaration::Enum { variants, .. } => {
                assert_eq!(variants.to_vec(), ["Red = 'r'", "Green = 1 << 2", "'x-y'"]);
            }
            other => panic!("expected enum, got {other:?}"),
        }
        assert_eq!(declarations[1].children().len(), 2);
        assert_eq!(declarations[1].children()[0].name(), "f");
        assert_eq!(declarations[2].name(), "A.B");
    }

    #[test]
    fn test_jsdoc_attaches_to_its_own_declaration() {
        let code = "/** Exported doc. */
export function shown(): void {}
export function bare(): void {}
/**
 * Class doc.
 *
 * - **bold** item
 */
// eslint-disable-next-line
@Dec()
export class C {
  /** Method doc. */
  @Hook()
  m1() {}
  m2() {}
}
const x = 1; /** Trails x. */
interface I {
  /** Id doc. */
  id: string;
  other: string;
}
/** Alias doc. */
export type T = 1;
/**/
export const after = 1;";
        let declarations = run(code, Language::TypeScript, true).declarations;
        let docs: Vec<_> = declarations.iter().map(|d| (d.name(), d.doc())).collect();
        assert_eq!(
            docs,
            [
                ("shown", Some("Exported doc.")),
                ("bare", None),
                ("C", Some("Class doc.\n\n- **bold** item")),
                ("x", None),
                ("I", None),
                ("T", Some("Alias doc.")),
                ("after", None),
            ]
        );
        assert_eq!(declarations[2].children()[0].doc(), Some("Method doc."));
        assert_eq!(declarations[2].children()[1].doc(), None);
        match &declarations[4] {
            Declaration::Interface { members, .. } => {
                assert_eq!(
                    members[0],
                    Member::new("id: string", Some("Id doc.".into()))
                );
                assert_eq!(members[1], Member::new("other: string", None));
            }
            other => panic!("expected interface, got {other:?}"),
        }
    }

    #[test]
    fn test_function_signatures_are_complete() {
        let code = "function identity<T extends object>(x: T): T { return x }
export function isStr(
  x: unknown, // the x
): x is string { return true }
function assertStr(x: unknown): asserts x is string {}
export async function* gen(o: { a: 1 } = {}): AsyncGenerator<number> {}
function cb(f = () => { return 1 }) {}";
        assert_eq!(
            headers(code),
            [
                "function identity<T extends object>(x: T): T",
                "export function isStr(x: unknown): x is string",
                "function assertStr(x: unknown): asserts x is string",
                "export async function* gen(o: { a: 1 } = {}): AsyncGenerator<number>",
                "function cb(f = () => {...})",
            ]
        );
    }

    #[test]
    fn test_interface_heritage_and_members() {
        let code = "interface Repo<T, K extends string = string> extends Base<T>, Other {
  readonly id: K;
  get(id: K, o: {
    a: string
    b: string
  }): Promise<T>;
  [key: string]: unknown;
  (x: number): string;
  new (x: number): Repo<T>;
}";
        assert_eq!(
            headers(code),
            ["interface Repo<T, K extends string = string> extends Base<T>, Other"]
        );
        match &run(code, Language::TypeScript, false).declarations[0] {
            Declaration::Interface { name, members, .. } => {
                assert_eq!(name, "Repo");
                let members: Vec<_> = members.iter().map(|m| m.signature.as_str()).collect();
                assert_eq!(
                    members,
                    [
                        "readonly id: K",
                        "get(id: K, o: { a: string; b: string }): Promise<T>",
                        "[key: string]: unknown",
                        "(x: number): string",
                        "new (x: number): Repo<T>",
                    ]
                );
            }
            other => panic!("expected interface, got {other:?}"),
        }
    }

    #[test]
    fn test_imports_use_syntax_not_text() {
        let code = "import React from 'react';
import Def, * as ns from 'both';
import data from './d.json' with { type: 'json' };
import './side.css';
import fs = require('fs');
import {
  type one, // don't } use
  two as second,
} from './multi';";
        let extraction = run(code, Language::TypeScript, false);
        let imports: Vec<_> = extraction
            .imports
            .iter()
            .map(|i| (i.source.as_str(), i.items.join(" ")))
            .collect();
        assert_eq!(
            imports,
            [
                ("react", "default".to_string()),
                ("both", "default *".to_string()),
                ("./d.json", "default".to_string()),
                ("./side.css", String::new()),
                ("fs", "default".to_string()),
                ("./multi", "one two".to_string()),
            ]
        );
        assert_eq!(
            statements(code).last().map(String::as_str),
            Some("import { type one, two as second } from './multi'")
        );
    }

    #[test]
    fn test_syntax_error_keeps_partial_results() {
        let code = "export function good(): void {}\nexport function broken( {\n  return 1;\n";
        let extraction = run(code, Language::TypeScript, false);
        assert_eq!(extraction.declarations[0].name(), "good");
        assert!(extraction.parse_error.is_some());
    }

    #[test]
    fn test_type_assertions_parse_in_ts() {
        let code = "export const a = <Foo>bar;\nexport const b = 1;";
        assert_eq!(
            headers(code),
            ["export const a = <Foo>bar", "export const b = 1"]
        );
    }
    fn public_headers(code: &str) -> Vec<String> {
        let extraction = run(code, Language::TypeScript, false);
        assert_eq!(extraction.parse_error, None, "{code}");
        let mut out = Vec::new();
        for declaration in &extraction.declarations {
            out.push(declaration.header().to_string());
            let children = declaration.children().iter();
            out.extend(children.map(|c| format!("  {}", c.header())));
            if let Declaration::Interface { members, .. } = declaration {
                out.extend(members.iter().map(|m| format!("  {}", m.signature)));
            }
        }
        out
    }

    #[test]
    fn test_type_reexports() {
        let code = "export type * from './a';\nexport type * as ns from './b';";
        let extraction = run(code, Language::TypeScript, false);
        assert_eq!(extraction.parse_error, None);
        let statements: Vec<_> = extraction.imports.iter().map(|i| &i.statement).collect();
        assert_eq!(
            statements,
            ["export type * from './a'", "export type * as ns from './b'"]
        );
        assert_eq!(extraction.imports[0].items.to_vec(), ["*"]);
    }

    #[test]
    fn test_import_types() {
        let code = r#"export const events: import("./x").Foo[] = [];
export function load(): Promise<import("./x").Result<string, Error>> { return null as any; }
export type Row = { items: import('./x').Item[]; name: string };
export type Both = import("x", { with: { "resolution-mode": "import" } }).A<string> | null;
vi.mock("./c", async (original) => { await original<typeof import("./c")>(); });
export type Mod = typeof import("./c");"#;
        assert_eq!(
            public_headers(code),
            [
                r#"export const events: import("./x").Foo[] = []"#,
                r#"export function load(): Promise<import("./x").Result<string, Error>>"#,
                "export type Row = { items: import('./x').Item[]; name: string }",
                r#"export type Both = import("x", { with: { "resolution-mode": "import" } }).A<string> | null"#,
                r#"export type Mod = typeof import("./c")"#,
            ]
        );
    }

    #[test]
    fn test_contextual_keywords_as_names() {
        let code = "export class IndexBuilder {
  using(using: string): this { return this; }
  on(a: string): this { using x = lock(); return this; }
}
export const pick = ({ using, on }) => using;
export interface Paper { title: string; abstract?: string; }
export type P = { abstract: string };
export abstract class After { abstract abstract(): void }";
        assert_eq!(
            public_headers(code),
            [
                "export class IndexBuilder",
                "  using(using: string): this",
                "  on(a: string): this",
                "export const pick = ({ using, on }) => ...",
                "export interface Paper",
                "  title: string",
                "  abstract?: string",
                "export type P = { abstract: string }",
                "export abstract class After",
                "  abstract abstract(): void",
            ]
        );
    }

    #[test]
    fn test_global_nested_in_ambient_module() {
        let code = "declare module 'buffer' {
  export const k: number;
  /** Globals. */
  global {
    interface Buffer { length: number }
    var Buffer: number;
  }
}
declare global { var top: number }";
        assert_eq!(
            public_headers(code),
            [
                "declare module 'buffer'",
                "  export const k: number",
                "  global",
                "declare global",
                "  var top: number"
            ]
        );
        let extraction = run(code, Language::TypeScript, false);
        let global = &extraction.declarations[0].children()[1];
        assert_eq!(global.name(), "global");
        assert_eq!(global.location(), Location::new(4, 7));
        assert_eq!(global.doc(), Some("Globals."));
        let nested: Vec<_> = global.children().iter().map(|d| d.header()).collect();
        assert_eq!(nested, ["interface Buffer", "var Buffer: number"]);
    }

    #[test]
    fn test_other_syntax_unknown_to_the_grammar() {
        let cases: [(&str, &[&str]); 8] = [
            (
                "export const k = i%2?.45:1;",
                &["export const k = i%2?.45:1"],
            ),
            (
                "export interface C<in T = never, in out U = T, /* c */ out V extends U = U> { x: T }",
                &[
                    "export interface C<in T = never, in out U = T, out V extends U = U>",
                    "  x: T",
                ],
            ),
            (
                "export type O<out extends X> = f<typeof import('a')>;
export { a, out as b };",
                &["export type O<out extends X> = f<typeof import('a')>"],
            ),
            (
                r"export const t = String.raw`Unknown \unknown{y} \xyz`;",
                &[r"export const t = String.raw`Unknown \unknown{y} \xyz`"],
            ),
            (
                r"export type E<T extends string> = `run \`${T}\` now \\`;",
                &[r"export type E<T extends string> = `run \`${T}\` now \\`"],
            ),
            (
                "export type E<T extends string> = `run ${T} now`;",
                &["export type E<T extends string> = `run ${T} now`"],
            ),
            (
                "declare const a: number;\nexport default function (): { a: string };",
                &[
                    "declare const a: number",
                    "export default function (): { a: string }",
                ],
            ),
            (
                "export default function <T>(a: T): T;
export default function (a: string): string;
export default function (a: any) { return a }",
                &[
                    "export default function <T>(a: T): T",
                    "export default function (a: string): string",
                ],
            ),
        ];
        for (code, expected) in cases {
            assert_eq!(public_headers(code), expected);
        }
        let code = "export default function (): string;";
        let declarations = run(code, Language::TypeScript, false).declarations;
        assert_eq!(declarations[0].name(), "default");
    }

    #[test]
    fn test_errors_in_function_bodies() {
        let ignored = [
            "export function f() { let a = ; }\nexport function g() {}",
            "export const f = () => { let a = ; };\nexport class G { m() { let a = ; } }",
        ];
        for code in ignored {
            assert_eq!(public_headers(code).len(), 2 + code.matches("m()").count());
        }
        let reported = [
            "export function f() { if (a) { \nexport function g() {}",
            "function f() { if (a) { \nfunction g() {}",
            "export function f(a: ) {}",
            "declare namespace N { let a = ; }",
        ];
        for code in reported {
            let extraction = run(code, Language::TypeScript, false);
            assert!(extraction.parse_error.is_some(), "{code}");
        }
    }

    #[test]
    fn test_hidden_counts_what_include_private_adds() {
        let code = "const a = 1, b = 2;
const { p, q } = load();
const shown = 3;
export { shown };
function run() { const local = 1; }
export class C {
  private x = 1;
  protected y(): void {}
  #z = 2;
  open = 1;
  over(a: string): void;
  over(a: any): void {}
}
export namespace N { export function f(): void {} class Inner { m() {} private n() {} } }";
        // a, b, `p, q`, run, x, y, #z, and Inner with m and n.
        let extraction = run(code, Language::TypeScript, false);
        assert_eq!(extraction.hidden, 10);
        let all = run(code, Language::TypeScript, true);
        assert_eq!(all.hidden, 0);
        let count = |e: &Extraction| -> usize { super::super::declaration_count(&e.declarations) };
        assert_eq!(count(&all), count(&extraction) + extraction.hidden);
    }

    #[test]
    fn test_variables_in_type_queries_are_visible() {
        let code = "const RowSchema = v.object({ id: v.string() });
const base = 1;
const derived: typeof base = 2;
const { theme, unrelated } = load();
const used = 3;
const table = {};
export type Row = v.InferOutput<typeof RowSchema>;
export interface I { key: keyof typeof derived; }
export class C { m(t: typeof theme.colors): void { let x: typeof used; } private n: typeof used; }
export namespace N { export function f(t: typeof table): void }
export const isNode = typeof used2 === 'x';";
        let extraction = run(code, Language::TypeScript, false);
        let names: Vec<_> = extraction.declarations.iter().map(|d| d.name()).collect();
        assert_eq!(
            names,
            [
                "RowSchema",
                "base",
                "derived",
                "theme, unrelated",
                "table",
                "Row",
                "I",
                "C",
                "N",
                "isNode"
            ]
        );
        assert_eq!(extraction.hidden, 2); // `used` and `C.n`
    }

    #[test]
    fn test_jsdoc_paragraphs() {
        let doc = |code: &str| {
            let declarations = run(code, Language::TypeScript, false).declarations;
            declarations[0].doc().map(str::to_string)
        };
        let code = "/**
 * Summary line,
 * wrapped.
 *
 * Second paragraph.
 * @param x - the x
 * @example
 * f(1)
 *
 */
export function f(x: number): void {}";
        assert_eq!(
            doc(code).as_deref(),
            Some(
                "Summary line,\nwrapped.\n\nSecond paragraph.\n\n@param x - the x\n@example\nf(1)"
            )
        );
        let code = "/** @deprecated Use g. */\nexport function f() {}";
        assert_eq!(doc(code).as_deref(), Some("@deprecated Use g."));
    }

    #[test]
    fn test_file_header_is_not_a_doc() {
        let docs = |code: &str| -> Vec<Option<String>> {
            let declarations = run(code, Language::TypeScript, false).declarations;
            let docs = declarations.iter().map(|d| d.doc().map(str::to_string));
            docs.collect()
        };
        let header = "'use strict';\nimport { x } from 'y';\n\n/**\n * Header.\n */\n\n";
        assert_eq!(docs(&format!("{header}export interface Bar {{}}")), [None]);
        assert_eq!(
            docs(&format!("{header}// note\nexport interface Bar {{}}")),
            [None]
        );
        assert_eq!(
            docs(&format!(
                "{header}/** Bar. */\nexport interface Bar {{}}\n/** Baz. */\n\nexport type Baz = 1;"
            )),
            [Some("Bar.".to_string()), Some("Baz.".to_string())]
        );
        assert_eq!(
            docs("/** Bar. */\nexport interface Bar {}"),
            [Some("Bar.".to_string())]
        );
    }

    #[test]
    fn test_only_exports_of_a_module_are_public() {
        let names = |code: &str| -> Vec<String> {
            let declarations = run(code, Language::TypeScript, false).declarations;
            declarations.iter().map(|d| d.name().to_string()).collect()
        };
        let rest = "function f() {}\nclass C {}\ninterface I {}\ntype T = 1;\nenum E { A }\n\
                    const g = () => 1;\n";
        // A script has no exports: what it declares is global.
        assert_eq!(names(rest), ["f", "C", "I", "T", "E", "g"]);
        assert_eq!(names(&format!("import 'x';\n{rest}")), [""; 0]);
        let listed = format!("{rest}export {{ f, T as U }};\nexport default memo(C);\n");
        assert_eq!(names(&listed), ["f", "C", "T", "default"]);
        assert_eq!(names(&format!("{rest}module.exports = {{ g }};\n")), ["g"]);
    }

    #[test]
    fn test_parts_of_exports_are_public() {
        let public = |code: &str| -> Vec<String> {
            let declarations = run(code, Language::Tsx, false).declarations;
            declarations.iter().map(|d| d.name().to_string()).collect()
        };
        let assigned = "export default function Page() {}\nPage.load = async () => {};\n\
                        export const Menu = () => 1;\nMenu.Item = function () {};\n\
                        function Own() {}\nOwn.x = function () {};\n";
        assert_eq!(public(assigned), ["Page", "Page.load", "Menu", "Menu.Item"]);
        let wrapped = "const options = 1;\nfunction Button() {}\nclass App {}\n\
                       export const A = memo(forwardRef(Button), options);\n\
                       export default connect(state)(App as any);\n";
        assert_eq!(public(wrapped), ["Button", "App", "A", "default"]);
        let namespace = "export const z = 1;\nnamespace Inner { export function f() {} }\n";
        assert_eq!(public(namespace), ["z"]);
    }

    #[test]
    fn test_declaration_files_export_everything() {
        let rest = "interface Inner { b: string }\nexport function f(o: Inner): void;\n";
        let options = ExtractOptions::default();
        let count = |code: &str| {
            let extraction = extract_declaration_file(code, &options).unwrap();
            extraction.declarations.len()
        };
        assert_eq!(count(rest), 2);
        assert_eq!(count(&format!("{rest}export {{}};\n")), 1);
    }
}
