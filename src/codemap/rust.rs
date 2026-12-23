//! Rust codemap extraction using tree-sitter.
//!
//! Extraction runs in three steps: index the types and impls of every inline
//! module, resolve each impl to the type it is for, then build declarations in
//! source order with the resolved methods and traits attached.

use std::collections::{HashMap, HashSet};
use std::ops::Range;

use smallvec::SmallVec;
use tree_sitter::{Node, Parser, Tree};

use super::{
    find_child_by_kind, one_line, one_line_range, remove_private, syntax_error, with_rust_parser,
    Declaration, ExtractOptions, Extraction, Field, Implementation, Import, Location, Member,
    Visibility,
};

/// Longest initializer, in characters, that is shown instead of `...`.
const MAX_VALUE_CHARS: usize = 80;

/// Longest list of macro matchers, in bytes, before the rest is elided.
const MAX_MATCHERS_LEN: usize = 240;

/// Types that the grammar does not accept as the subject of a bound.
const PRIMITIVES: [&str; 17] = [
    "bool", "char", "f32", "f64", "i8", "i16", "i32", "i64", "i128", "isize", "str", "u8", "u16",
    "u32", "u64", "u128", "usize",
];

/// Extract imports and declarations from Rust source code.
pub fn extract(content: &str, options: &ExtractOptions) -> Result<Extraction, String> {
    with_rust_parser(|parser| {
        let tree = parse(parser, content).ok_or_else(|| "failed to parse".to_string())?;
        let root = tree.root_node();

        let mut extractor = Extractor::new(content, options);
        extractor.index(root, 0);
        extractor.resolve_impls();
        let is_shown = options.include_tests || !extractor.is_inner_test_only(root);
        let mut declarations = Vec::new();
        if is_shown {
            declarations = extractor.declarations(root);
        }
        let hidden = if options.include_private {
            0
        } else {
            remove_private(&mut declarations)
        };

        Ok(Extraction {
            imports: if is_shown {
                extractor.imports(root)
            } else {
                Vec::new()
            },
            declarations,
            parse_error: declaration_error(root),
            hidden,
        })
    })?
}

/// Attributes that make a function a test or benchmark, without their path.
const TEST_ATTRIBUTES: [&str; 9] = [
    "test",
    "rstest",
    "test_case",
    "test_matrix",
    "proptest",
    "quickcheck",
    "wasm_bindgen_test",
    "bench",
    "library_benchmark",
];

/// Split at the commas that are not within parentheses.
fn split_arguments(text: &str) -> impl Iterator<Item = &str> {
    let mut depth = 0_usize;
    text.split(move |c| {
        match c {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            _ => {}
        }
        c == ',' && depth == 0
    })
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
/// `&raw` on a variable named `raw`, `unsafe extern "C" {` and `safe fn`,
/// `pub type T;`, negative const arguments, and bounds on `u8` or `()`.
///
/// Byte offsets do not change, so the resulting tree still describes `content`.
fn mask_unsupported(content: &str) -> Option<String> {
    fn next_word(text: &str) -> &str {
        let text = text.trim_start();
        let end = text
            .find(|c: char| !c.is_alphanumeric() && c != '_')
            .unwrap_or(text.len());
        &text[..end]
    }

    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    let mut edits: Vec<(usize, String)> = Vec::new();
    for (at, _) in content.match_indices("&raw") {
        let rest = &content[at + 4..];
        let is_operator =
            rest.starts_with(char::is_whitespace) && matches!(next_word(rest), "const" | "mut");
        if !is_operator && !rest.starts_with(|c: char| c.is_alphanumeric() || c == '_') {
            edits.push((at, "&r_w".to_string()));
        }
    }
    for (at, _) in content.match_indices("safe") {
        let (before, rest) = (&content[..at], &content[at + 4..]);
        let starts_word = |s: &str| !s.ends_with(|c: char| c.is_alphanumeric() || c == '_');
        if !rest.starts_with(char::is_whitespace) {
            continue;
        }
        if let Some(outer) = before.strip_suffix("un").filter(|s| starts_word(s)) {
            let opens_block = rest
                .trim_start()
                .strip_prefix("extern")
                .and_then(|r| r.split_once('{'))
                .is_some_and(|(abi, _)| {
                    let abi = abi.trim();
                    abi.is_empty() || (abi.len() > 1 && abi.starts_with('"') && abi.ends_with('"'))
                });
            if opens_block {
                edits.push((outer.len(), " ".repeat(6)));
            }
        } else if starts_word(before) && matches!(next_word(rest), "fn" | "static") {
            edits.push((at, " ".repeat(4)));
        }
    }
    for (at, _) in content.match_indices("type") {
        let Some(modifier) = pub_before(content, at) else {
            continue;
        };
        // The first of these outside of generics tells aliases from extern types.
        let mut depth = 0usize;
        let end = content[at..].chars().find(|c| {
            match c {
                '<' => depth += 1,
                '>' => depth = depth.saturating_sub(1),
                _ => {}
            }
            depth == 0 && matches!(c, ';' | '=' | ':' | '{')
        });
        if end == Some(';') {
            edits.push((modifier.start, " ".repeat(modifier.len())));
        }
    }
    for (at, _) in content.match_indices('-') {
        // `<-25, 25>` as `<025, 25>`, but `-0x1` would not be a number then.
        let mut digits = content[at + 1..].chars();
        let is_decimal = match digits.next() {
            Some('0') => !digits.next().is_some_and(char::is_alphabetic),
            first => first.is_some_and(|c| c.is_ascii_digit()),
        };
        if is_decimal && content[..at].trim_end().ends_with(['<', ',']) {
            edits.push((at, "0".to_string()));
        }
    }
    for (at, _) in content.match_indices(':') {
        let subject = content[..at].trim_end();
        if let Some(before) = subject.strip_suffix("()") {
            if !before.ends_with(is_word) {
                edits.push((before.len(), "__".to_string()));
            }
            continue;
        }
        let word = subject.len() - subject.trim_end_matches(is_word).len();
        let start = subject.len() - word;
        if PRIMITIVES.contains(&&subject[start..]) {
            edits.push((subject.len() - 1, "_".to_string()));
        }
    }

    if edits.is_empty() {
        return None;
    }
    let mut masked = content.to_string();
    for (at, text) in edits {
        masked.replace_range(at..at + text.len(), &text);
    }
    Some(masked)
}

/// Byte range of the `pub` or `pub(..)` on the same line right before `at`.
fn pub_before(content: &str, at: usize) -> Option<Range<usize>> {
    let before = content.get(..at)?;
    let modifier = before.trim_end_matches([' ', '\t']);
    let keyword = match modifier.strip_suffix(')') {
        Some(scoped) => scoped.rsplit_once('(')?.0.trim_end(),
        None if modifier.len() < before.len() => modifier,
        None => return None,
    };
    let start = keyword.strip_suffix("pub")?.len();
    let starts_word = !content[..start].ends_with(|c: char| c.is_alphanumeric() || c == '_');
    starts_word.then_some(start..modifier.len())
}

/// Describe the first syntax error that can affect declarations, if any.
///
/// Errors inside a function body or macro are ignored, unless it is unterminated
/// and so may have swallowed the items after it.
fn declaration_error(node: Node) -> Option<String> {
    fn missing(node: Node) -> Option<Node> {
        if node.is_missing() || !node.has_error() {
            return Some(node).filter(Node::is_missing);
        }
        node.children(&mut node.walk()).find_map(missing)
    }

    // `struct A where B: C;` is understood, but not part of the grammar.
    let is_unit_where = |error: Node| {
        node.kind() == "struct_item"
            && error.child_count() == 1
            && find_child_by_kind(error, "where_clause").is_some_and(|c| !c.has_error())
    };
    if node.is_error() {
        return syntax_error(node);
    }
    node.children(&mut node.walk()).find_map(|child| {
        if child.is_missing() {
            syntax_error(child)
        } else if !child.has_error() {
            None
        } else if child.kind() == "block" {
            child
                .children(&mut child.walk())
                .find(|c| c.is_missing() && c.kind() == "}")
                .and_then(syntax_error)
        } else if matches!(child.kind(), "macro_definition" | "token_tree") {
            // Separators such as `$` and `~` are errors to the grammar.
            missing(child).and_then(syntax_error)
        } else if child.is_error() && is_unit_where(child) {
            None
        } else {
            declaration_error(child)
        }
    })
}

/// A syntax node with the attributes and doc comments written before it.
struct Item<'t> {
    node: Node<'t>,
    attributes: Vec<Node<'t>>,
    docs: Vec<Node<'t>>,
}

/// The items of a module, impl or trait body, or of a field or variant list.
fn items(list: Node) -> Vec<Item> {
    let mut items = Vec::new();
    let mut attributes = Vec::new();
    let mut docs = Vec::new();
    for child in list.named_children(&mut list.walk()) {
        match child.kind() {
            "attribute_item" => attributes.push(child),
            "line_comment" | "block_comment" => {
                if child.child_by_field_name("outer").is_some() {
                    docs.push(child);
                }
            }
            "inner_attribute_item" => {}
            // Keep what the parser still recognized within broken source.
            "ERROR" => {
                attributes.clear();
                docs.clear();
                items.extend(self::items(child));
            }
            _ => items.push(Item {
                node: child,
                attributes: std::mem::take(&mut attributes),
                docs: std::mem::take(&mut docs),
            }),
        }
    }
    items
}

/// An inline module (or the file itself) as a namespace.
#[derive(Default)]
struct Scope<'a> {
    parent: Option<usize>,
    modules: HashMap<&'a str, usize>,
    /// Indices into `Extractor::types`; several when definitions are cfg-gated.
    types: HashMap<&'a str, Vec<usize>>,
}

/// A struct, enum, union or trait declared in the file.
struct TypeDef<'t> {
    node: Node<'t>,
    cfg: String,
    is_public: bool,
    /// Bounds on its generic parameters, e.g. `T: Clone`.
    bounds: HashSet<String>,
    methods: Vec<Declaration>,
    implements: Vec<Implementation>,
}

struct Extractor<'a, 't> {
    content: &'a str,
    options: &'a ExtractOptions,
    /// Scope 0 is the file.
    scopes: Vec<Scope<'a>>,
    types: Vec<TypeDef<'t>>,
    impls: Vec<(usize, Item<'t>)>,
    /// `Declaration::Impl`s to emit, by id of their `impl_item` node.
    separate_impls: HashMap<usize, Declaration>,
    /// Indices into `types`, by id of the declaring node.
    type_ids: HashMap<usize, usize>,
    /// Ids of private `mod_item` nodes whose contents are made public by a
    /// `pub use` next to them.
    reexported: HashSet<usize>,
}

impl<'a, 't> Extractor<'a, 't> {
    fn new(content: &'a str, options: &'a ExtractOptions) -> Self {
        Self {
            content,
            options,
            scopes: vec![Scope::default()],
            types: Vec::new(),
            impls: Vec::new(),
            separate_impls: HashMap::new(),
            type_ids: HashMap::new(),
            reexported: HashSet::new(),
        }
    }

    // ------------------------------------------------------------------------
    // Source text
    // ------------------------------------------------------------------------

    fn raw(&self, node: Node) -> &'a str {
        self.content.get(node.byte_range()).unwrap_or_default()
    }

    fn name(&self, node: Node) -> Option<&'a str> {
        node.child_by_field_name("name").map(|n| self.raw(n))
    }

    /// One-line source of `node`, without comments and attributes.
    fn text(&self, node: Node) -> String {
        self.text_range(node, node.start_byte(), node.end_byte())
    }

    fn text_range(&self, node: Node, start: usize, end: usize) -> String {
        fn attributes(node: Node, start: usize, end: usize, out: &mut Vec<(usize, usize)>) {
            if node.end_byte() <= start || node.start_byte() >= end {
                return;
            }
            if node.kind() == "attribute_item" {
                out.push((node.start_byte(), node.end_byte()));
                return;
            }
            for child in node.named_children(&mut node.walk()) {
                attributes(child, start, end, out);
            }
        }

        let mut skipped = Vec::new();
        attributes(node, start, end, &mut skipped);
        skipped.push((end, end));

        let mut out = String::new();
        let mut from = start;
        for (skip_start, skip_end) in skipped {
            let part = one_line_range(node, from, skip_start, self.content);
            if !out.is_empty()
                && !part.is_empty()
                && !out.ends_with(['(', '[', '<'])
                && !part.starts_with([')', ']', '>', ','])
            {
                out.push(' ');
            }
            out.push_str(&part);
            from = skip_end;
        }
        out
    }

    /// The declaration up to byte `end`, prefixed with its `#[cfg]`s.
    fn header(&self, item: &Item, end: usize) -> String {
        let node = item.node;
        let mut header = String::new();
        let mut start = node.start_byte();
        // `safe` and `unsafe` may have been masked for the parser.
        let keyword = node
            .children(&mut node.walk())
            .find(|c| matches!(c.kind(), "fn" | "static" | "extern_modifier"));
        if let Some(keyword) = keyword {
            let before = self.content.get(..keyword.start_byte()).unwrap_or_default();
            let masked = match (keyword.kind(), before.split_whitespace().next_back()) {
                ("extern_modifier", Some("unsafe")) => Some("unsafe "),
                ("fn" | "static", Some("safe")) => Some("safe "),
                _ => None,
            };
            if let Some(masked) = masked {
                header = self.text_range(node, start, keyword.start_byte());
                if !header.is_empty() {
                    header.push(' ');
                }
                header.push_str(masked);
                start = keyword.start_byte();
            }
        }
        if let Some(modifier) = self.masked_pub(node) {
            header = format!("{modifier} ");
        }
        header.push_str(&self.text_range(node, start, end));
        let header = trim_where(&header);

        match self.cfg(item) {
            cfg if cfg.is_empty() => header.to_string(),
            cfg => format!("{cfg} {header}"),
        }
    }

    /// The `pub` of an extern type, which was masked for the parser.
    fn masked_pub(&self, node: Node) -> Option<&'a str> {
        if node.kind() != "associated_type" {
            return None;
        }
        pub_before(self.content, node.start_byte()).map(|modifier| &self.content[modifier])
    }

    /// Header of an item without a body or initializer to leave out.
    fn full_header(&self, item: &Item) -> String {
        let end = match last_child(item.node) {
            Some(last) if last.kind() == ";" => last.start_byte(),
            _ => item.node.end_byte(),
        };
        self.header(item, end)
    }

    /// Header up to the body, or the whole item if it has none.
    fn header_before_body(&self, item: &Item) -> String {
        match item.node.child_by_field_name("body") {
            Some(body) => self.header(item, body.start_byte()),
            None => self.full_header(item),
        }
    }

    /// Header of a const, static or enum variant, with a short initializer.
    fn header_with_value(&self, item: &Item) -> String {
        match item.node.child_by_field_name("value") {
            Some(value) => format!(
                "{} {}",
                self.header(item, value.start_byte()),
                self.initializer(value)
            ),
            None => self.full_header(item),
        }
    }

    fn initializer(&self, value: Node) -> String {
        // Do not normalize large tables only to throw the result away.
        if value.byte_range().len() > 10 * MAX_VALUE_CHARS {
            return "...".to_string();
        }
        let text = self.text(value);
        if text.contains('\n') || text.chars().count() > MAX_VALUE_CHARS {
            "...".to_string()
        } else {
            text
        }
    }

    // ------------------------------------------------------------------------
    // Attributes, docs and visibility
    // ------------------------------------------------------------------------

    /// Attributes named `name`, as `attribute` nodes.
    fn attributes<'i>(
        &'i self,
        item: &'i Item<'t>,
        name: &'i str,
    ) -> impl Iterator<Item = Node<'t>> + 'i {
        item.attributes
            .iter()
            .filter_map(|a| find_child_by_kind(*a, "attribute"))
            .filter(move |a| a.named_child(0).is_some_and(|n| self.raw(n) == name))
    }

    fn cfg(&self, item: &Item) -> String {
        self.attributes(item, "cfg")
            .map(|a| format!("#[{}]", one_line(a, self.content)))
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Whether the item only exists in test builds.
    fn is_test_only(&self, item: &Item) -> bool {
        let mut attributes = self.attributes(item, "cfg");
        let body = item.node.child_by_field_name("body");
        attributes.any(|a| self.requires_test(a))
            || (item.node.kind() == "mod_item" && body.is_some_and(|b| self.is_inner_test_only(b)))
    }

    /// Whether a file or module starts with `#![cfg(test)]`.
    fn is_inner_test_only(&self, body: Node) -> bool {
        body.named_children(&mut body.walk())
            .filter(|child| child.kind() == "inner_attribute_item")
            .filter_map(|child| find_child_by_kind(child, "attribute"))
            .filter(|a| a.named_child(0).is_some_and(|path| self.raw(path) == "cfg"))
            .any(|a| self.requires_test(a))
    }

    /// Whether a `cfg` attribute can only hold in test builds.
    fn requires_test(&self, cfg: Node) -> bool {
        fn requires_test(tokens: Node, content: &str) -> bool {
            let children: Vec<_> = tokens.named_children(&mut tokens.walk()).collect();
            children.iter().enumerate().any(|(i, child)| {
                let is = |name| content.get(child.byte_range()) == Some(name);
                match children.get(i + 1) {
                    Some(args) if args.kind() == "token_tree" => {
                        is("all") && requires_test(*args, content)
                    }
                    _ => is("test"),
                }
            })
        }
        cfg.child_by_field_name("arguments")
            .is_some_and(|args| requires_test(args, self.content))
    }

    /// Whether a function is marked as a test, as by `#[test]`, `#[tokio::test]`
    /// or `#[cfg_attr(not(miri), test)]`.
    fn is_test(&self, item: &Item) -> bool {
        let marks_test = |attribute: &str| {
            let path = attribute.split('(').next().unwrap_or_default();
            let name = path.rsplit("::").next().unwrap_or_default().trim();
            TEST_ATTRIBUTES.contains(&name.trim_start_matches("r#"))
        };
        item.attributes
            .iter()
            .filter_map(|a| find_child_by_kind(*a, "attribute"))
            .any(|attribute| {
                let text = self.raw(attribute);
                let conditional = text
                    .strip_prefix("cfg_attr")
                    .and_then(|rest| rest.trim().strip_prefix('(')?.strip_suffix(')'));
                match conditional {
                    // The first argument is the condition.
                    Some(arguments) => split_arguments(arguments).skip(1).any(marks_test),
                    None => marks_test(text),
                }
            })
    }

    fn derives(&self, item: &Item) -> Vec<String> {
        let mut derives = Vec::new();
        for args in self
            .attributes(item, "derive")
            .filter_map(|a| a.child_by_field_name("arguments"))
        {
            let mut path = String::new();
            for token in args.children(&mut args.walk()) {
                match token.kind() {
                    "(" | "line_comment" | "block_comment" => {}
                    "," | ")" => derives.push(std::mem::take(&mut path)),
                    _ => path.push_str(self.raw(token)),
                }
            }
        }
        derives.retain(|d| !d.is_empty());
        derives
    }

    fn doc(&self, item: &Item) -> Option<String> {
        self.doc_text(&item.docs)
    }

    fn doc_text(&self, comments: &[Node]) -> Option<String> {
        if !self.options.include_docs {
            return None;
        }
        let lines: Vec<&str> = comments
            .iter()
            .filter_map(|c| c.child_by_field_name("doc").map(|doc| (c, self.raw(doc))))
            .flat_map(|(comment, text)| {
                // Block comments usually have a gutter of asterisks.
                let has_gutter = comment.kind() == "block_comment"
                    && text.lines().skip(1).all(|l| {
                        let l = l.trim_start();
                        l.is_empty() || l.starts_with('*')
                    });
                text.lines().map(move |line| {
                    let line = if has_gutter {
                        let line = line.trim_start();
                        line.strip_prefix('*').unwrap_or(line)
                    } else {
                        line
                    };
                    line.strip_prefix(' ').unwrap_or(line).trim_end()
                })
            })
            .collect();
        let doc = lines.join("\n");
        let doc = doc.trim_matches('\n');
        (!doc.is_empty()).then(|| doc.to_string())
    }

    // ------------------------------------------------------------------------
    // Resolving impls
    // ------------------------------------------------------------------------

    /// Record the types, inline modules and impls below `list`.
    fn index(&mut self, list: Node<'t>, scope: usize) {
        let items = items(list);
        let reexports: HashSet<String> = items
            .iter()
            .filter(|item| item.node.kind() == "use_declaration")
            .filter(|item| visibility(item.node) == Visibility::Public)
            .flat_map(|item| self.use_imports(item))
            .flat_map(Self::use_heads)
            .collect();

        for item in items {
            match item.node.kind() {
                "struct_item" | "enum_item" | "union_item" | "trait_item" => {
                    let Some(name) = self.name(item.node) else {
                        continue;
                    };
                    let id = self.types.len();
                    self.types.push(TypeDef {
                        node: item.node,
                        cfg: self.cfg(&item),
                        is_public: visibility(item.node) == Visibility::Public,
                        bounds: self.bounds(item.node),
                        methods: Vec::new(),
                        implements: self
                            .derives(&item)
                            .into_iter()
                            .map(|name| Implementation { name, line: None })
                            .collect(),
                    });
                    self.type_ids.insert(item.node.id(), id);
                    self.scopes[scope].types.entry(name).or_default().push(id);
                }
                "mod_item" => {
                    let (Some(name), Some(body)) =
                        (self.name(item.node), item.node.child_by_field_name("body"))
                    else {
                        continue;
                    };
                    let id = self.scopes.len();
                    self.scopes.push(Scope {
                        // Test code must not add to the types it exercises.
                        parent: Some(scope).filter(|_| !self.is_test_only(&item)),
                        ..Scope::default()
                    });
                    self.scopes[scope].modules.insert(name, id);
                    if reexports.contains(name) {
                        self.reexported.insert(item.node.id());
                    }
                    self.index(body, id);
                }
                "impl_item" => self.impls.push((scope, item)),
                _ => {}
            }
        }
    }

    /// The first path segment of everything that `import` brings in.
    fn use_heads(import: Import) -> Vec<String> {
        let paths = if import.items.is_empty() {
            vec![import.source]
        } else {
            let join = |item| format!("{}::{item}", import.source);
            import.items.iter().map(join).collect()
        };
        paths
            .iter()
            .filter_map(|path| path.trim_start_matches("self::").split("::").next())
            .map(str::to_string)
            .collect()
    }

    /// Bounds on generic parameters, inline or in a where clause.
    fn bounds(&self, node: Node) -> HashSet<String> {
        let inline = node.child_by_field_name("type_parameters");
        let predicates = find_child_by_kind(node, "where_clause");
        [(inline, "name"), (predicates, "left")]
            .into_iter()
            .filter_map(|(list, subject)| Some((list?, subject)))
            .flat_map(|(list, subject)| {
                list.named_children(&mut list.walk())
                    .filter_map(|p| {
                        let subject = p.child_by_field_name(subject)?;
                        let bounds = p.child_by_field_name("bounds")?;
                        Some(format!("{}{}", self.text(subject), self.text(bounds)))
                    })
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    /// Definitions that `path` refers to when written in `scope`.
    fn resolve(&self, path: Node, scope: usize) -> &[usize] {
        fn segments<'a>(node: Node, content: &'a str, out: &mut Vec<&'a str>) -> Option<()> {
            match node.kind() {
                "scoped_type_identifier" | "scoped_identifier" => {
                    segments(node.child_by_field_name("path")?, content, out)?;
                    segments(node.child_by_field_name("name")?, content, out)
                }
                "type_identifier" | "identifier" | "crate" | "self" | "super" => {
                    out.push(content.get(node.byte_range())?);
                    Some(())
                }
                _ => None,
            }
        }

        let mut names = Vec::new();
        if segments(path, self.content, &mut names).is_none() {
            return &[];
        }
        let Some((name, modules)) = names.split_last() else {
            return &[];
        };
        let descend = |from: usize, modules: &[&str]| {
            modules
                .iter()
                .try_fold(from, |scope, module| match *module {
                    "self" => Some(scope),
                    "super" => self.scopes[scope].parent,
                    module => self.scopes[scope].modules.get(module).copied(),
                })
        };
        let lookup = |scope: usize| self.scopes[scope].types.get(name).map(Vec::as_slice);

        let found = match modules {
            // Names from an enclosing scope are normally imported with `super::*`.
            [] => std::iter::successors(Some(scope), |s| self.scopes[*s].parent).find_map(lookup),
            // The module path of this file is unknown, so it may be any prefix.
            ["crate", modules @ ..] => (0..=modules.len())
                .filter_map(|skip| descend(0, &modules[skip..]))
                .find_map(lookup),
            _ => descend(scope, modules).and_then(lookup),
        };
        found.unwrap_or_default()
    }

    /// Attach impls to the types they are for, or keep them as separate ones.
    fn resolve_impls(&mut self) {
        for (scope, item) in std::mem::take(&mut self.impls) {
            let Some(target) = item.node.child_by_field_name("type") else {
                continue;
            };
            let target = ImplTarget::new(target);
            let types = match target.path {
                // `impl<T> Tr for T` is not about a type that is named `T`.
                Some(path) if !self.generic_names(item.node).contains(self.raw(path)) => {
                    self.resolve(path, scope).to_vec()
                }
                _ => Vec::new(),
            };
            let trait_node = item.node.child_by_field_name("trait");
            let trait_path = trait_node.and_then(|t| ImplTarget::new(t).path);
            let traits = trait_path.map_or(&[][..], |path| self.resolve(path, scope));

            // An impl is as visible as both its type and its trait.
            let is_hidden =
                |ids: &[usize]| !ids.is_empty() && ids.iter().all(|id| !self.types[*id].is_public);
            let is_public = !is_hidden(&types) && !is_hidden(traits) && !self.is_test_only(&item);
            if self.is_excluded(&item) {
                continue;
            }

            let attachable = !types.is_empty()
                && types
                    .iter()
                    .all(|id| self.types[*id].node.kind() != "trait_item");
            if let Some(trait_node) = trait_node {
                if attachable {
                    if is_public || self.options.include_private {
                        self.attach_trait(&item, trait_node, &target, &types);
                    }
                } else {
                    self.add_separate_impl(&item, &target, Vec::new(), is_public);
                }
                continue;
            }

            let Some(body) = item.node.child_by_field_name("body") else {
                continue;
            };
            let methods = self.declarations(body);
            if methods.is_empty() {
                continue;
            }
            // Keep an impl whose header says more than the type's own separate.
            let bounds = self.bounds(item.node);
            let owner = self
                .matching_definition(&item, &types)
                .filter(|_| attachable && self.has_generic_args(item.node, target.node))
                .filter(|id| bounds.is_subset(&self.types[*id].bounds));
            match owner {
                Some(id) => self.types[id].methods.extend(methods),
                None => {
                    let is_public = is_public && methods.iter().any(Declaration::is_public);
                    self.add_separate_impl(&item, &target, methods, is_public);
                }
            }
        }
    }

    fn attach_trait(
        &mut self,
        item: &Item,
        trait_node: Node,
        target: &ImplTarget,
        types: &[usize],
    ) {
        let negation = find_child_by_kind(item.node, "!").map_or("", |_| "!");
        let mut name = format!("{negation}{}", self.text(trait_node));
        // Traits of `&Type` or `Type<u8>` do not hold for the type in general.
        if target.is_indirect || !self.has_generic_args(item.node, target.node) {
            name.push_str(&format!(" for {}", self.text(target.node)));
        }
        let cfg = self.cfg(item);
        let same_cfg = |id: &&usize| self.types[**id].cfg == cfg;
        let matching: Vec<usize> = types.iter().filter(same_cfg).copied().collect();
        let owners = if matching.is_empty() {
            if !cfg.is_empty() {
                name = format!("{cfg} {name}");
            }
            types.to_vec()
        } else {
            matching
        };
        for id in owners {
            let implements = &mut self.types[id].implements;
            if !implements.iter().any(|i| i.name == name) {
                implements.push(Implementation {
                    name: name.clone(),
                    line: Some(location(item.node).start_line),
                });
            }
        }
    }

    fn add_separate_impl(
        &mut self,
        item: &Item,
        target: &ImplTarget,
        methods: Vec<Declaration>,
        is_public: bool,
    ) {
        let named = target.path.unwrap_or(target.node);
        let name = named.child_by_field_name("name").unwrap_or(named);
        let declaration = Declaration::Impl {
            name: self.text(name),
            header: self.header_before_body(item),
            methods,
            visibility: if is_public {
                Visibility::Public
            } else {
                Visibility::Private
            },
            location: location(item.node),
        };
        self.separate_impls.insert(item.node.id(), declaration);
    }

    /// The definition an inherent impl belongs to, if that is clear from cfgs.
    fn matching_definition(&self, item: &Item, types: &[usize]) -> Option<usize> {
        let cfg = self.cfg(item);
        match types {
            [only] if cfg.is_empty() => Some(*only),
            _ => types.iter().copied().find(|id| self.types[*id].cfg == cfg),
        }
    }

    fn generic_names(&self, node: Node) -> HashSet<&'a str> {
        node.child_by_field_name("type_parameters")
            .map(|params| {
                params
                    .named_children(&mut params.walk())
                    .filter_map(|p| self.name(p))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Whether an impl for `target` covers all uses of the type: its arguments
    /// are the impl's own parameters, not concrete types.
    fn has_generic_args(&self, impl_node: Node, target: Node) -> bool {
        let Some(args) = target.child_by_field_name("type_arguments") else {
            return true;
        };
        let mut unused = self.generic_names(impl_node);
        let is_generic = args
            .named_children(&mut args.walk())
            .filter(|arg| !arg.kind().contains("comment"))
            .all(|arg| self.raw(arg) == "'_" || unused.remove(self.raw(arg)));
        is_generic
    }

    // ------------------------------------------------------------------------
    // Building declarations
    // ------------------------------------------------------------------------

    /// Whether the item is test code, which is not part of the public API.
    fn is_excluded(&self, item: &Item) -> bool {
        !self.options.include_tests && self.is_test_only(item)
    }

    /// Declarations in a module, extern block or impl body, in source order,
    /// private ones included.
    fn declarations(&self, list: Node<'t>) -> Vec<Declaration> {
        items(list)
            .iter()
            .filter(|item| !self.is_excluded(item))
            .filter_map(|item| self.declaration(item))
            .collect()
    }

    fn declaration(&self, item: &Item<'t>) -> Option<Declaration> {
        let node = item.node;
        match node.kind() {
            "function_item" | "function_signature_item" => self.function(item),
            "struct_item" | "union_item" => self.structure(item),
            "enum_item" => self.enumeration(item),
            "trait_item" => self.trait_declaration(item),
            "impl_item" => self.separate_impls.get(&node.id()).cloned(),
            "type_item" | "associated_type" => self.type_alias(item),
            "const_item" | "static_item" => self.constant(item),
            "mod_item" => self.module(item),
            "foreign_mod_item" => self.extern_block(item),
            "macro_definition" => self.macro_rules(item),
            "use_declaration" => self.reexport(item),
            _ => None,
        }
    }

    fn function(&self, item: &Item) -> Option<Declaration> {
        let is_async = find_child_by_kind(item.node, "function_modifiers")
            .is_some_and(|modifiers| find_child_by_kind(modifiers, "async").is_some());
        Some(Declaration::Function {
            name: self.name(item.node)?.to_string(),
            signature: self.header_before_body(item),
            visibility: visibility(item.node),
            location: location(item.node),
            is_async,
            is_test: self.is_test(item),
            doc: self.doc(item),
        })
    }

    fn structure(&self, item: &Item) -> Option<Declaration> {
        let node = item.node;
        let mut header = self.header_before_body(item);
        let mut fields = Vec::new();
        if let Some(body) = node.child_by_field_name("body") {
            if body.kind() == "ordered_field_declaration_list" {
                // Tuple fields are part of the header, before any where clause.
                header.push_str(&self.tuple_fields(body));
                if let Some(clause) = find_child_by_kind(node, "where_clause") {
                    header.push(' ');
                    header.push_str(&self.text(clause));
                    header.truncate(trim_where(&header).len());
                }
            } else {
                fields = items(body)
                    .iter()
                    .filter(|f| !self.is_excluded(f))
                    .filter_map(|f| self.field(f))
                    .collect();
            }
        }
        let (methods, implements) = self.attached(node);
        Some(Declaration::Struct {
            name: self.name(node)?.to_string(),
            header,
            fields,
            visibility: visibility(node),
            location: location(node),
            methods,
            implements,
            doc: self.doc(item),
        })
    }

    /// Methods and traits attached to the type declared by `node`.
    fn attached(&self, node: Node) -> (Vec<Declaration>, Vec<Implementation>) {
        self.type_ids
            .get(&node.id())
            .map(|id| &self.types[*id])
            .map(|t| (t.methods.clone(), t.implements.clone()))
            .unwrap_or_default()
    }

    fn field(&self, item: &Item) -> Option<Field> {
        Some(Field {
            name: self.name(item.node)?.to_string(),
            ty: self.text(item.node.child_by_field_name("type")?),
            visibility: visibility(item.node),
            cfg: self.cfg(item),
            doc: self.doc(item),
        })
    }

    /// `(pub A, B)` for the fields of a tuple struct or variant.
    fn tuple_fields(&self, body: Node) -> String {
        let mut fields = Vec::new();
        let mut modifier = String::new();
        let mut attributes = Vec::new();
        for child in body.named_children(&mut body.walk()) {
            match child.kind() {
                "attribute_item" => attributes.push(child),
                "line_comment" | "block_comment" => {}
                "visibility_modifier" => modifier = format!("{} ", self.text(child)),
                _ => {
                    let field = std::mem::take(&mut modifier) + &self.text(child);
                    let item = Item {
                        node: child,
                        attributes: std::mem::take(&mut attributes),
                        docs: Vec::new(),
                    };
                    if !self.is_excluded(&item) {
                        let cfg = self.cfg(&item);
                        fields.push(format!("{cfg} {field}").trim_start().to_string());
                    }
                }
            }
        }
        format!("({})", fields.join(", "))
    }

    fn enumeration(&self, item: &Item) -> Option<Declaration> {
        let node = item.node;
        let variants: SmallVec<[String; 6]> = node
            .child_by_field_name("body")
            .map(|body| {
                items(body)
                    .iter()
                    .filter(|variant| !self.is_excluded(variant))
                    .map(|variant| self.variant(variant))
                    .collect()
            })
            .unwrap_or_default();
        let (methods, implements) = self.attached(node);
        Some(Declaration::Enum {
            name: self.name(node)?.to_string(),
            header: self.header_before_body(item),
            variants,
            visibility: visibility(node),
            location: location(node),
            methods,
            implements,
            doc: self.doc(item),
        })
    }

    fn variant(&self, item: &Item) -> String {
        let node = item.node;
        let mut variant = match node.child_by_field_name("body") {
            None => self.header_with_value(item),
            Some(body) => {
                let mut variant = self.header(item, body.start_byte());
                if body.kind() == "ordered_field_declaration_list" {
                    variant.push_str(&self.tuple_fields(body));
                } else {
                    let fields: Vec<String> = items(body)
                        .iter()
                        .filter(|f| !self.is_excluded(f))
                        .filter_map(|f| self.field(f))
                        .map(|f| {
                            format!("{} {}: {}", f.cfg, f.name, f.ty)
                                .trim_start()
                                .to_string()
                        })
                        .collect();
                    variant.push_str(&match fields.join(", ") {
                        fields if fields.is_empty() => " {}".to_string(),
                        fields => format!(" {{ {fields} }}"),
                    });
                }
                if let Some(value) = node.child_by_field_name("value") {
                    variant.push_str(&format!(" = {}", self.initializer(value)));
                }
                variant
            }
        };
        // Variants share one line, so the first paragraph of their docs is
        // inlined as a comment.
        if let Some(doc) = self.doc(item) {
            let lines = doc.lines().take_while(|line| !line.trim().is_empty());
            let doc = lines.flat_map(str::split_whitespace);
            let doc = doc.collect::<Vec<_>>().join(" ");
            variant.push_str(&format!(" /* {doc} */"));
        }
        variant
    }

    fn trait_declaration(&self, item: &Item) -> Option<Declaration> {
        let node = item.node;
        let members = node
            .child_by_field_name("body")
            .map(|body| {
                items(body)
                    .iter()
                    .filter(|member| !self.is_excluded(member))
                    .filter_map(|member| self.trait_member(member))
                    .collect()
            })
            .unwrap_or_default();
        Some(Declaration::Trait {
            name: self.name(node)?.to_string(),
            header: self.header_before_body(item),
            members,
            visibility: visibility(node),
            location: location(node),
            doc: self.doc(item),
        })
    }

    fn trait_member(&self, item: &Item) -> Option<Member> {
        let signature = match item.node.kind() {
            // Tell provided methods from required ones.
            "function_item" => format!("{} {{ ... }}", self.header_before_body(item)),
            "function_signature_item" | "associated_type" | "type_item" => self.full_header(item),
            "const_item" => self.header_with_value(item),
            _ => return None,
        };
        Some(Member::new(signature, self.doc(item)))
    }

    fn type_alias(&self, item: &Item) -> Option<Declaration> {
        let target = item.node.child_by_field_name("type");
        Some(Declaration::TypeAlias {
            name: self.name(item.node)?.to_string(),
            header: self.full_header(item),
            target: target.map(|t| self.text(t)).unwrap_or_default(),
            visibility: match self.masked_pub(item.node) {
                None => visibility(item.node),
                Some("pub") => Visibility::Public,
                Some("pub(self)") => Visibility::Private,
                Some("pub(crate)" | "pub(in crate)") => Visibility::Crate,
                Some("pub(super)") => Visibility::Super,
                Some(_) => Visibility::Restricted,
            },
            location: location(item.node),
            doc: self.doc(item),
        })
    }

    fn constant(&self, item: &Item) -> Option<Declaration> {
        let ty = item.node.child_by_field_name("type");
        Some(Declaration::Const {
            name: self.name(item.node)?.to_string(),
            header: self.header_with_value(item),
            ty: ty.map(|t| self.text(t)).unwrap_or_default(),
            visibility: visibility(item.node),
            location: location(item.node),
            doc: self.doc(item),
        })
    }

    fn module(&self, item: &Item<'t>) -> Option<Declaration> {
        let body = item.node.child_by_field_name("body");
        let mut docs = item.docs.clone();
        if let Some(body) = body {
            docs.extend(
                body.named_children(&mut body.walk())
                    .filter(|c| c.child_by_field_name("inner").is_some()),
            );
        }
        Some(Declaration::Module {
            name: self.name(item.node)?.to_string(),
            header: self.header_before_body(item),
            members: body.map(|b| self.declarations(b)).unwrap_or_default(),
            visibility: if self.reexported.contains(&item.node.id()) {
                Visibility::Public
            } else {
                visibility(item.node)
            },
            location: location(item.node),
            doc: self.doc_text(&docs),
        })
    }

    /// An `extern "C" { .. }` block, as a module that is public if a member is.
    fn extern_block(&self, item: &Item<'t>) -> Option<Declaration> {
        let members = self.declarations(item.node.child_by_field_name("body")?);
        let header = self.header_before_body(item);
        Some(Declaration::Module {
            name: header.clone(),
            header,
            visibility: if members.iter().any(Declaration::is_public) {
                Visibility::Public
            } else {
                Visibility::Private
            },
            members,
            location: location(item.node),
            doc: self.doc(item),
        })
    }

    /// A `macro_rules!` definition, with its matchers as the signature.
    fn macro_rules(&self, item: &Item) -> Option<Declaration> {
        let node = item.node;
        let name = self.name(node)?.to_string();
        let mut matchers = String::new();
        for rule in node.named_children(&mut node.walk()) {
            let Some(left) = rule.child_by_field_name("left") else {
                continue;
            };
            if !matchers.is_empty() {
                matchers.push_str("; ");
            }
            if matchers.len() > MAX_MATCHERS_LEN {
                matchers.push_str("...");
                break;
            }
            // The parser has no nodes for some separators, so use the raw text.
            let words: Vec<_> = self.raw(left).split_whitespace().collect();
            let matcher = words.join(" ");
            let is_shown = matcher.len() <= MAX_VALUE_CHARS
                && !matcher.contains("//")
                && !matcher.contains("/*");
            matchers.push_str(if is_shown { &matcher } else { "..." });
            matchers.push_str(" => ...");
        }
        let cfg = self.cfg(item);
        let separator = if cfg.is_empty() { "" } else { " " };
        Some(Declaration::Function {
            signature: format!("{cfg}{separator}macro_rules! {name} {{ {matchers} }}"),
            name,
            visibility: if self.attributes(item, "macro_export").next().is_some() {
                Visibility::Public
            } else {
                Visibility::Private
            },
            location: location(node),
            is_async: false,
            is_test: false,
            doc: self.doc(item),
        })
    }

    /// A `pub use` in an inline module, where it is often the only content.
    /// Uses at file level are imports.
    fn reexport(&self, item: &Item) -> Option<Declaration> {
        let visibility = visibility(item.node);
        let is_top_level = item.node.parent().is_some_and(|p| p.parent().is_none());
        if is_top_level || find_child_by_kind(item.node, "visibility_modifier").is_none() {
            return None;
        }
        let import = self.use_imports(item).into_iter().next()?;
        Some(Declaration::TypeAlias {
            name: if import.items.is_empty() {
                import.source.clone()
            } else {
                import.items.join(", ")
            },
            header: import.statement,
            target: import.source,
            visibility,
            location: location(item.node),
            doc: self.doc(item),
        })
    }

    // ------------------------------------------------------------------------
    // Imports
    // ------------------------------------------------------------------------

    fn imports(&self, root: Node<'t>) -> Vec<Import> {
        items(root)
            .iter()
            .filter(|item| !self.is_excluded(item))
            .flat_map(|item| match item.node.kind() {
                "use_declaration" => self.use_imports(item),
                "extern_crate_declaration" => self.extern_crate(item).into_iter().collect(),
                _ => Vec::new(),
            })
            .collect()
    }

    fn extern_crate(&self, item: &Item) -> Option<Import> {
        Some(Import {
            source: self.name(item.node)?.to_string(),
            items: SmallVec::new(),
            statement: self.full_header(item),
        })
    }

    /// Imports of a `use` declaration: one, or several for `use {a::b, c}`.
    fn use_imports(&self, item: &Item) -> Vec<Import> {
        let Some(argument) = item.node.child_by_field_name("argument") else {
            return Vec::new();
        };
        let keyword = self.header(item, argument.start_byte());
        let clauses = match argument.kind() {
            "use_list" => use_clauses(argument),
            _ => vec![argument],
        };
        clauses
            .into_iter()
            .map(|clause| {
                let (source, items) = self.use_parts(clause);
                Import {
                    source,
                    items: items.into(),
                    statement: format!("{keyword} {}", self.use_text(clause)),
                }
            })
            .collect()
    }

    /// Module path and imported items of a top-level use clause.
    fn use_parts(&self, clause: Node) -> (String, Vec<String>) {
        let path = clause.child_by_field_name("path");
        let path_text = path.map(|p| self.text(p)).unwrap_or_default();
        match clause.kind() {
            "scoped_use_list" => {
                let items = clause
                    .child_by_field_name("list")
                    .into_iter()
                    .flat_map(use_clauses)
                    .flat_map(|c| self.use_leaves(c))
                    .collect();
                (path_text, items)
            }
            "use_wildcard" => {
                let path = clause.named_child(0).map(|p| self.text(p));
                (path.unwrap_or_default(), vec!["*".to_string()])
            }
            "scoped_identifier" if path.is_some() => {
                let name = self.name(clause).unwrap_or_default();
                (path_text, vec![name.to_string()])
            }
            "use_as_clause" => match path.filter(|p| p.kind() == "scoped_identifier") {
                Some(path) if path.child_by_field_name("path").is_some() => {
                    let (source, mut items) = self.use_parts(path);
                    let alias = clause.child_by_field_name("alias");
                    if let (Some(item), Some(alias)) = (items.first_mut(), alias) {
                        item.push_str(&format!(" as {}", self.raw(alias)));
                    }
                    (source, items)
                }
                _ => (path_text, Vec::new()),
            },
            _ => (self.text(clause), Vec::new()),
        }
    }

    /// Paths imported by a nested clause, relative to the enclosing list.
    fn use_leaves(&self, clause: Node) -> Vec<String> {
        let list = match clause.kind() {
            "use_list" => Some(clause),
            "scoped_use_list" => clause.child_by_field_name("list"),
            _ => None,
        };
        let Some(list) = list else {
            return vec![self.text(clause)];
        };
        let prefix = clause.child_by_field_name("path").map(|p| self.text(p));
        use_clauses(list)
            .into_iter()
            .flat_map(|c| self.use_leaves(c))
            .map(|leaf| match (&prefix, leaf.strip_prefix("self")) {
                (None, _) => leaf,
                // `io::{self}` and `io::{self as alias}` import `io` itself.
                (Some(prefix), Some(rest)) if rest.is_empty() || rest.starts_with(' ') => {
                    format!("{prefix}{rest}")
                }
                (Some(prefix), _) => format!("{prefix}::{leaf}"),
            })
            .collect()
    }

    /// A use clause on one line, as rustfmt would write it.
    fn use_text(&self, clause: Node) -> String {
        match clause.kind() {
            "use_list" => {
                let clauses: Vec<String> = use_clauses(clause)
                    .into_iter()
                    .map(|c| self.use_text(c))
                    .collect();
                format!("{{{}}}", clauses.join(", "))
            }
            "scoped_use_list" => {
                let path = clause.child_by_field_name("path");
                let list = clause.child_by_field_name("list");
                format!(
                    "{}::{}",
                    path.map(|p| self.text(p)).unwrap_or_default(),
                    list.map(|l| self.use_text(l)).unwrap_or_default()
                )
            }
            _ => self.text(clause),
        }
    }
}

/// The self type (or trait) of an impl, reduced to the path that names it.
struct ImplTarget<'t> {
    node: Node<'t>,
    /// None for types without a name of their own, such as tuples.
    path: Option<Node<'t>>,
    /// Whether the impl is for a reference, pointer or trait object.
    is_indirect: bool,
}

impl<'t> ImplTarget<'t> {
    fn new(node: Node<'t>) -> Self {
        let mut path = Some(node);
        let mut is_indirect = false;
        while let Some(current) = path {
            path = match current.kind() {
                "type_identifier" | "scoped_type_identifier" => break,
                "generic_type" => current.child_by_field_name("type"),
                "reference_type" | "pointer_type" => {
                    is_indirect = true;
                    current.child_by_field_name("type")
                }
                "dynamic_type" => {
                    is_indirect = true;
                    current.child_by_field_name("trait")
                }
                _ => None,
            };
        }
        Self {
            node,
            path,
            is_indirect,
        }
    }
}

fn use_clauses(list: Node) -> Vec<Node> {
    list.named_children(&mut list.walk())
        .filter(|c| !c.is_extra())
        .collect()
}

/// Drop what is left of a where clause: a wrapped one ends in a comma, and an
/// empty one is just the keyword.
fn trim_where(header: &str) -> &str {
    let header = header.trim_end_matches([',', ' ']);
    header.strip_suffix(" where").unwrap_or(header)
}

fn last_child(node: Node) -> Option<Node> {
    node.child(node.child_count().checked_sub(1)?)
}

fn location(node: Node) -> Location {
    Location::new(node.start_position().row + 1, node.end_position().row + 1)
}

fn visibility(node: Node) -> Visibility {
    let Some(modifier) = find_child_by_kind(node, "visibility_modifier") else {
        return Visibility::Private;
    };
    match modifier.named_child(0).map(|scope| scope.kind()) {
        None => Visibility::Public,
        Some("self") => Visibility::Private,
        Some("crate") => Visibility::Crate,
        Some("super") => Visibility::Super,
        Some(_) => Visibility::Restricted,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_function() {
        let code = r#"
pub fn hello(name: &str) -> String {
    format!("Hello, {}", name)
}
"#;
        let (_, decls) = extract(code, &ExtractOptions::default())
            .unwrap()
            .into_parts();
        assert_eq!(decls.len(), 1);

        match &decls[0] {
            Declaration::Function {
                name, visibility, ..
            } => {
                assert_eq!(name, "hello");
                assert_eq!(*visibility, Visibility::Public);
            }
            _ => panic!("expected function"),
        }
    }

    #[test]
    fn test_extract_struct() {
        let code = r"
pub struct Config {
    pub name: String,
    timeout: u64,
}
";
        let (_, decls) = extract(code, &ExtractOptions::default())
            .unwrap()
            .into_parts();
        assert_eq!(decls.len(), 1);

        match &decls[0] {
            Declaration::Struct {
                name,
                fields,
                visibility,
                ..
            } => {
                assert_eq!(name, "Config");
                assert_eq!(*visibility, Visibility::Public);
                assert_eq!(fields.len(), 2);
            }
            _ => panic!("expected struct"),
        }
    }

    #[test]
    fn test_extract_enum() {
        let code = r"
pub enum Status {
    Running,
    Stopped,
    Error(String),
}
";
        let (_, decls) = extract(code, &ExtractOptions::default())
            .unwrap()
            .into_parts();
        assert_eq!(decls.len(), 1);

        match &decls[0] {
            Declaration::Enum { name, variants, .. } => {
                assert_eq!(name, "Status");
                assert_eq!(variants.len(), 3);
            }
            _ => panic!("expected enum"),
        }
    }

    #[test]
    fn test_extract_use() {
        let code = r"
 use std::collections::HashMap;
 use std::io::{Read, Write};
 use crate::foo::{bar, baz};
 use foo::bar as baz;
 use foo::{self, qux};
 ";
        let (imports, _) = extract(code, &ExtractOptions::default())
            .unwrap()
            .into_parts();

        assert!(imports.iter().any(|i| {
            i.source == "std::collections" && i.items.iter().any(|it| it == "HashMap")
        }));
        assert!(imports.iter().any(|i| {
            i.source == "std::io"
                && i.items.iter().any(|it| it == "Read")
                && i.items.iter().any(|it| it == "Write")
        }));
        assert!(imports.iter().any(|i| {
            i.source == "crate::foo"
                && i.items.iter().any(|it| it == "bar")
                && i.items.iter().any(|it| it == "baz")
        }));
        assert!(imports
            .iter()
            .any(|i| { i.source == "foo" && i.items.iter().any(|it| it == "bar as baz") }));
        assert!(imports.iter().any(|i| {
            i.source == "foo"
                && i.items.iter().any(|it| it == "self")
                && i.items.iter().any(|it| it == "qux")
        }));
    }

    #[test]
    fn test_private_filtering() {
        let code = r"
 pub fn public_fn() {}
 fn private_fn() {}
 
 pub trait PublicTrait {
     fn a(&self);
 }
 trait PrivateTrait {
     fn b(&self);
 }
 ";
        // With include_private = false (default)
        let (_, decls) = extract(code, &ExtractOptions::default())
            .unwrap()
            .into_parts();
        assert_eq!(decls.len(), 2);
        assert!(decls.iter().any(|d| d.name() == "public_fn"));
        assert!(decls.iter().any(|d| d.name() == "PublicTrait"));
        assert!(!decls.iter().any(|d| d.name() == "PrivateTrait"));

        // With include_private = true
        let opts = ExtractOptions {
            include_private: true,
            include_tests: true,
            ..Default::default()
        };
        let (_, decls) = extract(code, &opts).unwrap().into_parts();
        assert_eq!(decls.len(), 4);
        assert!(decls.iter().any(|d| d.name() == "private_fn"));
        assert!(decls.iter().any(|d| d.name() == "PrivateTrait"));
    }

    #[test]
    fn test_async_function() {
        let code = r"
pub async fn fetch_data() -> Result<(), Error> {}
";
        let (_, decls) = extract(code, &ExtractOptions::default())
            .unwrap()
            .into_parts();

        match &decls[0] {
            Declaration::Function { is_async, .. } => {
                assert!(*is_async);
            }
            _ => panic!("expected function"),
        }
    }

    fn extract_with(code: &str, include_docs: bool, include_private: bool) -> Extraction {
        let options = ExtractOptions {
            include_docs,
            include_private,
            include_tests: include_private,
        };
        extract(code, &options).unwrap()
    }

    fn public(code: &str) -> Vec<Declaration> {
        extract_with(code, false, false).declarations
    }

    fn all(code: &str) -> Vec<Declaration> {
        extract_with(code, false, true).declarations
    }

    fn headers(decls: &[Declaration]) -> Vec<&str> {
        decls.iter().map(Declaration::header).collect()
    }

    fn implements(decl: &Declaration) -> Vec<&str> {
        match decl {
            Declaration::Struct { implements, .. } | Declaration::Enum { implements, .. } => {
                implements.iter().map(|i| i.name.as_str()).collect()
            }
            _ => panic!("expected struct or enum"),
        }
    }

    fn members(decl: &Declaration) -> Vec<&str> {
        match decl {
            Declaration::Trait { members, .. } => {
                members.iter().map(|m| m.signature.as_str()).collect()
            }
            _ => panic!("expected trait"),
        }
    }

    fn variants(decl: &Declaration) -> Vec<&str> {
        match decl {
            Declaration::Enum { variants, .. } => variants.iter().map(String::as_str).collect(),
            _ => panic!("expected enum"),
        }
    }

    #[test]
    fn test_generic_impls_attach_to_their_type() {
        let decls = public(
            "impl<T> W<T> { pub fn early(&self) {} }
             pub struct W<T: Copy> { pub t: T }
             impl<U: Copy> W<U> { pub fn late(&self) {} }
             impl<T: Copy> W<T> { pub fn same_bounds(&self) {} }
             pub struct L<'a>(&'a str);
             impl<'a> L<'a> { pub fn named(&self) {} }
             impl L<'_> { pub fn anonymous(&self) {} }",
        );
        assert_eq!(
            headers(&decls),
            [
                "pub struct W<T: Copy>",
                "impl<U: Copy> W<U>",
                "pub struct L<'a>(&'a str)"
            ]
        );
        assert_eq!(
            headers(decls[0].children()),
            ["pub fn early(&self)", "pub fn same_bounds(&self)"]
        );
        assert_eq!(decls[0].children()[0].location().start_line, 1);
        assert_eq!(
            headers(decls[2].children()),
            ["pub fn named(&self)", "pub fn anonymous(&self)"]
        );
    }

    #[test]
    fn test_impls_with_extra_information_stay_separate() {
        let decls = public(
            "pub struct W<T>(T);
             impl<T> W<T> where T: Ord, { pub fn max(&self) {} }
             impl W<u8> { pub fn byte(&self) {} }
             #[cfg(feature = \"x\")]
             impl<T> W<T> { pub fn gated(&self) {} }",
        );
        assert_eq!(
            headers(&decls),
            [
                "pub struct W<T>(T)",
                "impl<T> W<T> where T: Ord",
                "impl W<u8>",
                "#[cfg(feature = \"x\")] impl<T> W<T>",
            ]
        );
        assert_eq!(decls[1].name(), "W");
        assert_eq!(headers(decls[1].children()), ["pub fn max(&self)"]);
    }

    #[test]
    fn test_enum_and_scoped_impls_attach() {
        let decls = public(
            "pub enum Shape { Circle(f64) }
             impl Shape { pub const N: usize = 1; const P: u8 = 2; pub fn area(&self) {} }
             impl self::Shape { pub fn a(&self) {} }
             impl crate::some::module::Shape { pub fn b(&self) {} }
             impl other::Shape { pub fn c(&self) {} }",
        );
        assert_eq!(headers(&decls), ["pub enum Shape", "impl other::Shape"]);
        assert_eq!(
            headers(decls[0].children()),
            [
                "pub const N: usize = 1",
                "pub fn area(&self)",
                "pub fn a(&self)",
                "pub fn b(&self)"
            ]
        );
    }

    #[test]
    fn test_impls_without_a_visible_type() {
        let code = "impl Remote { pub fn new() -> Self { todo!() } fn hidden(&self) {} }
             struct Hidden;
             impl Hidden { pub fn new() -> Self { Hidden } }
             impl Default for Hidden { fn default() -> Self { Hidden } }
             impl Drop for &Hidden { fn drop(&mut self) {} }
             pub(crate) struct Semi;
             impl Semi { pub fn new() -> Self { Semi } }";
        let decls = public(code);
        assert_eq!(headers(&decls), ["impl Remote"]);
        assert_eq!(headers(decls[0].children()), ["pub fn new() -> Self"]);

        let decls = all(code);
        assert_eq!(
            headers(&decls),
            ["impl Remote", "struct Hidden", "pub(crate) struct Semi"]
        );
        assert_eq!(headers(decls[1].children()), ["pub fn new() -> Self"]);
        assert_eq!(implements(&decls[1]), ["Default", "Drop for &Hidden"]);
    }

    #[test]
    fn test_trait_impls() {
        let decls = public(
            "#[derive(Debug, serde::Serialize)]
             pub struct A<T>(T);
             impl<T> fmt::Display for A<T> { fn fmt(&self) {} }
             impl<T> From<T> for A<T> { fn from(t: T) -> Self { A(t) } }
             impl From<u8> for A<u8> { fn from(t: u8) -> Self { A(t) } }
             impl<'a, T> IntoIterator for &'a A<T> { type Item = u8; }
             unsafe impl<T> Send for A<T> {}
             impl<T> !Sync for A<T> {}
             #[cfg(feature = \"std\")]
             impl<T> std::error::Error for A<T> {}
             trait Private {}
             impl<T> Private for A<T> {}
             impl Private for str {}
             pub struct T;
             impl Ext for str { fn shout(&self) {} }
             impl<T: Iterator> Ext for T { fn shout(&self) {} }",
        );
        assert_eq!(
            headers(&decls),
            [
                "pub struct A<T>(T)",
                "pub struct T",
                "impl Ext for str",
                "impl<T: Iterator> Ext for T"
            ]
        );
        assert_eq!(
            implements(&decls[0]),
            [
                "Debug",
                "serde::Serialize",
                "fmt::Display",
                "From<T>",
                "From<u8> for A<u8>",
                "IntoIterator for &'a A<T>",
                "Send",
                "!Sync",
                "#[cfg(feature = \"std\")] std::error::Error",
            ]
        );
        assert!(decls.iter().all(|d| d.children().is_empty()));
    }

    #[test]
    fn test_field_and_const_types() {
        let decls = public(
            "pub struct Buf<const N: usize, T> {
                 pub d: [T; N],
                 pub t: (u8, u16),
                 pub f: fn(u8) -> u8,
                 pub p: std::path::PathBuf,
                 pub ptr: *const u8,
                 pub m: HashMap<
                     String, // key
                     Vec<u8>,
                 >,
             }
             pub const NAMES: &[&str] = &[];
             pub static DUR: std::time::Duration = std::time::Duration::ZERO;",
        );
        let Declaration::Struct { fields, .. } = &decls[0] else {
            panic!("expected struct");
        };
        let types: Vec<_> = fields.iter().map(|f| f.ty.as_str()).collect();
        assert_eq!(
            types,
            [
                "[T; N]",
                "(u8, u16)",
                "fn(u8) -> u8",
                "std::path::PathBuf",
                "*const u8",
                "HashMap<String, Vec<u8>>"
            ]
        );
        assert!(matches!(&decls[1], Declaration::Const { ty, .. } if ty == "&[&str]"));
        assert!(matches!(&decls[2], Declaration::Const { ty, .. } if ty == "std::time::Duration"));
    }

    #[test]
    fn test_type_headers() {
        let code = "pub struct Pt(pub f64, #[serde(skip)] f64);
             pub struct Tw<T>(pub T) where T: Copy;
             pub struct Buf<const N: usize, T: Copy = u8> where T: Default, { pub t: T }
             pub(crate) struct CrateS;
             pub union U { pub a: u8 }
             pub enum Res<T, E> { Ok(T), Err(E) }
             pub static mut COUNTER: u32 = 0;
             pub trait Repo<K: Ord>: Send + Sync where K: Clone {}
             pub unsafe trait Raw {}
             pub type It = Box<dyn Iterator<Item = u8>>;
             pub type Cb<T = u8> = fn(T) -> T;";
        let decls = all(code);
        assert_eq!(
            headers(&decls),
            [
                "pub struct Pt(pub f64, f64)",
                "pub struct Tw<T>(pub T) where T: Copy",
                "pub struct Buf<const N: usize, T: Copy = u8> where T: Default",
                "pub(crate) struct CrateS",
                "pub union U",
                "pub enum Res<T, E>",
                "pub static mut COUNTER: u32 = 0",
                "pub trait Repo<K: Ord>: Send + Sync where K: Clone",
                "pub unsafe trait Raw",
                "pub type It = Box<dyn Iterator<Item = u8>>",
                "pub type Cb<T = u8> = fn(T) -> T",
            ]
        );
        assert_eq!(decls[5].name(), "Res");
        assert!(matches!(&decls[9],
            Declaration::TypeAlias { target, .. } if target == "Box<dyn Iterator<Item = u8>>"));
        assert!(matches!(&decls[10],
            Declaration::TypeAlias { target, .. } if target == "fn(T) -> T"));
    }

    #[test]
    fn test_long_and_multiline_initializers_are_elided() {
        let long = "x".repeat(100);
        let code = format!("pub const A: &str = \"{long}\";\npub const B: &str = \"a\nb\";");
        assert_eq!(
            headers(&public(&code)),
            ["pub const A: &str = ...", "pub const B: &str = ..."]
        );
    }

    #[test]
    fn test_trait_items() {
        let decls = public(
            "pub trait Repo {
                 type Item: Clone;
                 const ID: u32;
                 const N: u8 = 1;
                 #[must_use]
                 fn get(&self) -> Option<Self::Item>;
                 fn all(&self) -> Vec<Self::Item> { vec![] }
                 fn multi(
                     &self,
                     a: u8, // note
                 ) -> u8;
             }",
        );
        assert_eq!(
            members(&decls[0]),
            [
                "type Item: Clone",
                "const ID: u32",
                "const N: u8 = 1",
                "fn get(&self) -> Option<Self::Item>",
                "fn all(&self) -> Vec<Self::Item> { ... }",
                "fn multi(&self, a: u8) -> u8",
            ]
        );
    }

    #[test]
    fn test_enum_variants_are_one_line() {
        let code = "pub enum Cmd {
                 /// Start it
                 /// now
                 #[clap(long)]
                 Start {
                     /// the port
                     #[arg(long)]
                     port: u16,
                     name: String,
                 },
                 #[cfg(unix)]
                 Stop = 3,
                 Tup(#[from] std::io::Error),
                 Empty {},
             }";
        assert_eq!(
            variants(&public(code)[0]),
            [
                "Start { port: u16, name: String }",
                "#[cfg(unix)] Stop = 3",
                "Tup(std::io::Error)",
                "Empty {}"
            ]
        );
        let documented = extract_with(code, true, false).declarations;
        assert_eq!(
            variants(&documented[0])[0],
            "Start { port: u16, name: String } /* Start it now */"
        );
    }

    #[test]
    fn test_function_signature_text() {
        let decls = public(
            "pub const fn konst<const N: usize>() -> usize { N }
             pub fn cmt(a: u8, /* the a */ b: u8, // line comment
                 c: u8) {}
             pub fn wrapped(
                 padded: &[f32],
                 #[allow(unused)] b: u8,
             ) -> Result<u8>
             where
                 A: B,
             {}
             pub unsafe extern \"C\" fn ffi() {}",
        );
        assert_eq!(
            headers(&decls),
            [
                "pub const fn konst<const N: usize>() -> usize",
                "pub fn cmt(a: u8, b: u8, c: u8)",
                "pub fn wrapped(padded: &[f32], b: u8) -> Result<u8> where A: B",
                "pub unsafe extern \"C\" fn ffi()",
            ]
        );
    }

    #[test]
    fn test_restricted_visibility_is_not_public() {
        let code = "pub(super) fn sup() {}
             pub(self) fn slf() {}
             pub(in crate::x) fn inn() {}
             pub ( crate ) fn cr() {}
             pub struct P { pub(super) a: u8, pub(crate) b: u8, pub c: u8 }
             impl P { pub(super) fn m(&self) {} }";
        let decls = public(code);
        assert_eq!(headers(&decls), ["pub struct P"]);
        assert!(decls[0].children().is_empty());
        let Declaration::Struct { fields, .. } = &decls[0] else {
            panic!("expected struct");
        };
        assert_eq!(
            fields.iter().map(|f| f.visibility).collect::<Vec<_>>(),
            [Visibility::Super, Visibility::Crate, Visibility::Public]
        );

        let decls = all(code);
        let visibilities: Vec<_> = decls.iter().map(Declaration::visibility).collect();

        assert_eq!(
            visibilities,
            [
                Visibility::Super,
                Visibility::Private,
                Visibility::Restricted,
                Visibility::Crate,
                Visibility::Public
            ]
        );
        assert_eq!(decls.len(), 5);
        assert_eq!(decls[0].header(), "pub(super) fn sup()");
        assert_eq!(decls[3].visibility(), Visibility::Crate);
    }

    #[test]
    fn test_inline_modules() {
        let code = "pub mod outer {
                 pub struct Dup;
                 pub use super::x::{Y, Z};
                 use std::fmt;
                 pub mod inner { pub fn deep() {} impl super::Dup { pub fn from_inner() {} } }
                 fn private() {}
             }
             pub struct Dup;
             impl Dup { pub fn outside() {} }
             impl outer::Dup { pub fn by_path() {} }
             pub mod file;
             mod hidden { pub fn h() {} }
             mod imp { use super::*; impl Dup { pub fn by_glob() {} } pub struct Shown; }
             pub use self::imp::Shown;
             #[cfg(all(test, unix))]
             pub mod tests { use super::*; impl Clone for Dup {} }";
        let decls = public(code);
        assert_eq!(
            headers(&decls),
            ["pub mod outer", "pub struct Dup", "pub mod file", "mod imp"]
        );
        let outer = decls[0].children();
        assert_eq!(
            headers(outer),
            [
                "pub struct Dup",
                "pub use super::x::{Y, Z}",
                "pub mod inner"
            ]
        );
        assert_eq!(
            headers(outer[0].children()),
            ["pub fn from_inner()", "pub fn by_path()"]
        );
        assert_eq!(headers(outer[2].children()), ["pub fn deep()"]);
        assert_eq!(
            headers(decls[1].children()),
            ["pub fn outside()", "pub fn by_glob()"]
        );
        assert_eq!(headers(decls[3].children()), ["pub struct Shown"]);

        // Test modules appear on request, without affecting what they test.
        let decls = all(code);
        assert_eq!(decls.len(), 6);
        assert!(implements(&decls[1]).is_empty());
        assert_eq!(headers(decls[5].children()), ["impl Clone for Dup"]);
    }

    #[test]
    fn test_extern_blocks_and_macros() {
        let decls = public(
            "extern \"C\" { pub fn c_func(x: i32) -> i32; pub static ERRNO: i32; fn private(); }
             extern \"C\" { fn all_private(); }
             #[macro_export]
             macro_rules! mymac { ($x:expr) => { $x }; ($($y:ident),*) => {}; }
             macro_rules! local { () => {} }",
        );
        assert_eq!(
            headers(&decls),
            [
                "extern \"C\"",
                "macro_rules! mymac { ($x:expr) => ...; ($($y:ident),*) => ... }"
            ]
        );
        assert_eq!(
            headers(decls[0].children()),
            ["pub fn c_func(x: i32) -> i32", "pub static ERRNO: i32"]
        );
    }

    #[test]
    fn test_cfg_is_shown_and_separates_duplicates() {
        let decls = public(
            "#[cfg(unix)] pub struct Os { pub fd: i32 }
             #[cfg(unix)] impl Os { pub fn unix_only(&self) {} }
             #[cfg(windows)] pub struct Os { pub handle: usize }
             #[cfg(windows)] impl Os { pub fn windows_only(&self) {} }
             impl Os { pub fn both(&self) {} }
             #[cfg(test)] pub fn test_helper() {}
             #[cfg(any(test, feature = \"util\"))] pub fn helper() {}",
        );
        assert_eq!(
            headers(&decls),
            [
                "#[cfg(unix)] pub struct Os",
                "#[cfg(windows)] pub struct Os",
                "impl Os",
                "#[cfg(any(test, feature = \"util\"))] pub fn helper()",
            ]
        );
        assert_eq!(headers(decls[0].children()), ["pub fn unix_only(&self)"]);
        assert_eq!(headers(decls[1].children()), ["pub fn windows_only(&self)"]);
        assert_eq!(headers(decls[2].children()), ["pub fn both(&self)"]);
    }

    #[test]
    fn test_docs() {
        let code = "//! file docs
             /// doc one
             ///     code
             #[inline]
             // not a doc
             pub fn a() {}
             //// four slashes
             pub fn b() {}
             /** block
              * docs
              */
             #[derive(Debug)]
             pub struct S {
                 /// field docs
                 #[serde(default)]
                 pub f: u8, // trailing
                 pub g: u8,
             }
             impl S { /// method docs
                 pub fn m(&self) {} }
             pub trait T { /// member docs
                 fn t(&self); }
             /// const docs
             pub const C: u8 = 1;
             /// alias docs
             pub type A = u8;
             /// mod docs
             pub mod m {
                 //! inner docs
             }";
        let decls = extract_with(code, true, false).declarations;
        let docs: Vec<_> = decls.iter().map(Declaration::doc).collect();
        assert_eq!(
            docs,
            [
                Some("doc one\n    code"),
                None,
                Some("block\ndocs"),
                None,
                Some("const docs"),
                Some("alias docs"),
                Some("mod docs\ninner docs"),
            ]
        );
        assert_eq!(decls[2].children()[0].doc(), Some("method docs"));
        let Declaration::Struct { fields, .. } = &decls[2] else {
            panic!("expected struct");
        };
        assert_eq!(fields[0].doc.as_deref(), Some("field docs"));
        assert_eq!(fields[1].doc, None);
        let Declaration::Trait { members, .. } = &decls[3] else {
            panic!("expected trait");
        };
        assert_eq!(members[0].doc.as_deref(), Some("member docs"));

        assert!(public(code).iter().all(|d| d.doc().is_none()));
    }

    #[test]
    fn test_use_declarations() {
        let code = "use std::{collections::{HashMap, HashSet}, io::{self, Read}, fmt};
             pub(crate) use crate::inner::Thing;
             use std::{
                 // comment, with comma
                 sync::Arc,
                 rc::Rc, // trailing
             };
             use {x::y, z};
             pub use foo::*;
             use ::root::x;
             use foo as bar;
             #[cfg(test)] use testing::T;
             extern crate alloc;";
        let imports: Vec<_> = extract_with(code, false, false)
            .imports
            .into_iter()
            .map(|i| (i.statement, i.source, i.items.join(" ")))
            .collect();
        let expected = [
            (
                "use std::{collections::{HashMap, HashSet}, io::{self, Read}, fmt}",
                "std",
                "collections::HashMap collections::HashSet io io::Read fmt",
            ),
            (
                "pub(crate) use crate::inner::Thing",
                "crate::inner",
                "Thing",
            ),
            ("use std::{sync::Arc, rc::Rc}", "std", "sync::Arc rc::Rc"),
            ("use x::y", "x", "y"),
            ("use z", "z", ""),
            ("pub use foo::*", "foo", "*"),
            ("use ::root::x", "::root", "x"),
            ("use foo as bar", "foo", ""),
            ("extern crate alloc", "alloc", ""),
        ]
        .map(|(a, b, c)| (a.to_string(), b.to_string(), c.to_string()));
        assert_eq!(imports, expected);
    }

    #[test]
    fn test_syntax_errors_are_reported() {
        let error = |code: &str| extract_with(code, false, false).parse_error;
        let line = |code: &str, line: usize| {
            error(code).is_some_and(|e| e.contains(&format!("near line {line};")))
        };
        assert!(line("pub fn good() {}\npub fn broken( {\n", 2));
        assert!(line("<<<<<<< HEAD\npub fn a() {}\n>>>>>>> x\n", 1));
        assert!(line("fn a() {}\nfn b() { if x {\npub fn c() {}\n", 2));
        // Declarations are unaffected by errors within a body.
        assert_eq!(error("pub fn a() { let x = @@; }\npub fn b() {}"), None);
    }

    #[test]
    fn test_valid_syntax_unknown_to_the_grammar() {
        let extraction = extract_with(
            "pub fn a(raw: u8) { f(&raw); &raw const x; }
             unsafe extern \"C\" { pub safe fn s(x: i32); pub unsafe fn u(); }
             pub type F = unsafe extern \"C\" fn(u8);",
            false,
            false,
        );
        assert_eq!(extraction.parse_error, None);
        let decls = extraction.declarations;
        assert_eq!(
            headers(&decls),
            [
                "pub fn a(raw: u8)",
                "unsafe extern \"C\"",
                "pub type F = unsafe extern \"C\" fn(u8)"
            ]
        );
        assert_eq!(
            headers(decls[1].children()),
            ["pub safe fn s(x: i32)", "pub unsafe fn u()"]
        );
    }

    #[test]
    fn test_no_panic_on_truncated_source() {
        let code = "#[cfg(é)] /// ü\npub struct É<'a, T>(pub &'a T) where T: X;\n\
             impl<T> É<'_, T> { pub fn ñ(&self) { &raw } }\n\
             unsafe extern \"C\" { pub safe fn ß(); pub(crate) type Ü<T = é>; }\n\
             pub type N = R<-1, é> where (): ü, u8: É;\n\
             pub use a::{self, b::{c as d, *}};\n\
             #[macro_export] macro_rules! m { ($x:tt) => {}; }";
        for (end, _) in code.char_indices() {
            extract_with(&code[..end], true, true);
            extract_with(&code[end..], true, true);
        }
    }

    #[test]
    fn test_extern_types() {
        let code = "#[wasm_bindgen]
             extern \"C\" {
                 pub type Overflow;
                 pub(crate) type Internal<T = Vec<u8>>;
                 type Private;
                 pub fn go(this: &Overflow) -> bool;
             }";
        let extraction = extract_with(code, false, false);
        assert_eq!(extraction.parse_error, None);
        assert_eq!(extraction.hidden, 2);
        let types = extraction.declarations[0].children();
        assert_eq!(
            headers(types),
            ["pub type Overflow", "pub fn go(this: &Overflow) -> bool"]
        );
        assert_eq!(types[0].location(), Location::single_line(3));

        let decls = all(code);
        let types = decls[0].children();
        assert_eq!(types[1].header(), "pub(crate) type Internal<T = Vec<u8>>");
        assert_eq!(types[1].visibility(), Visibility::Crate);
        assert_eq!(types[2].header(), "type Private");
    }

    #[test]
    fn test_bounds_and_arguments_unknown_to_the_grammar() {
        let extraction = extract_with(
            "pub type Hours = Ri8<-25, 25>;
             pub struct Unit where u8: Send;
             pub struct Div<P>(P) where (): Rem<P>, str: Send;",
            false,
            false,
        );
        assert_eq!(extraction.parse_error, None);
        assert_eq!(
            headers(&extraction.declarations),
            [
                "pub type Hours = Ri8<-25, 25>",
                "pub struct Unit where u8: Send",
                "pub struct Div<P>(P) where (): Rem<P>, str: Send",
            ]
        );
    }

    #[test]
    fn test_macro_errors_matter_only_if_unterminated() {
        let error = |code| extract_with(code, false, false).parse_error;
        assert_eq!(
            error("macro_rules! m { [$] => { 2 }; [~] => { 3 }; }"),
            None
        );
        assert_eq!(error("with_dollar!($); pub fn f() {}"), None);
        assert!(error("macro_rules! m { (x) => { 1 };\npub fn f() {}").is_some());
        assert!(error("m! { (x) ( }\npub fn f() {}").is_some());
    }

    #[test]
    fn test_broken_struct_is_reported() {
        for code in ["pub struct A ~;", "pub struct A where B: ~;"] {
            assert!(extract_with(code, false, false).parse_error.is_some());
        }
    }

    #[test]
    fn test_empty_where_clause() {
        let decls = public(
            "pub fn a() where {}
             pub struct B(u8) where;
             pub struct C<T> where T: D, {}",
        );
        assert_eq!(
            headers(&decls),
            [
                "pub fn a()",
                "pub struct B(u8)",
                "pub struct C<T> where T: D"
            ]
        );
    }

    #[test]
    fn test_variant_docs_keep_the_first_paragraph() {
        let code = "pub enum E {
             /// First
             /// paragraph.
             ///
             /// Second.
             A,
             B,
         }";
        let decls = extract_with(code, true, false).declarations;
        assert_eq!(variants(&decls[0]), ["A /* First paragraph. */", "B"]);
    }

    #[test]
    fn test_hidden_counts_private_declarations() {
        let code = "pub struct Open { secret: u8 }
             impl Open {
                 pub fn get(&self) { fn local() {} }
                 fn set(&mut self) {}
             }
             impl Closed for Open {}
             struct Private;
             impl Private { pub fn method(&self) {} }
             trait Closed {}
             impl Closed for Vec<u8> {}
             mod inner { pub(crate) const X: u8 = 1; }
             pub mod outer { fn f() {} }
             #[cfg(test)] fn helper() {}
             #[cfg(test)] mod tests { fn case() {} }";
        let extraction = extract_with(code, false, false);
        // set, Private and method, Closed and its impl, inner and X, and f.
        assert_eq!(extraction.hidden, 8);
        // A private trait stays out of the implemented ones.
        assert!(implements(&extraction.declarations[0]).is_empty());
        assert_eq!(extract_with(code, false, true).hidden, 0);
    }

    #[test]
    fn test_only_code_is_left_out() {
        let code = "pub struct S { #[cfg(test)] pub probe: u8, pub a: u8 }
             pub struct T(#[cfg(test)] pub u8, pub u16);
             pub enum E { A, #[cfg(test)] B, C { #[cfg(test)] x: u8, y: u8 } }
             mod inner { #![cfg(test)] pub fn f() {} }";
        let options = |include_tests| ExtractOptions {
            include_docs: false,
            include_private: true,
            include_tests,
        };
        let without = extract(code, &options(false)).unwrap().declarations;
        assert_eq!(
            headers(&without),
            ["pub struct S", "pub struct T(pub u16)", "pub enum E"]
        );
        let Declaration::Struct { fields, .. } = &without[0] else {
            panic!("expected struct");
        };
        assert_eq!(fields.len(), 1);
        let Declaration::Enum { variants, .. } = &without[2] else {
            panic!("expected enum");
        };
        assert_eq!(variants.to_vec(), ["A", "C { y: u8 }"]);
        assert_eq!(extract(code, &options(true)).unwrap().declarations.len(), 4);

        let file = "#![cfg(test)]\nuse a::b;\npub fn f() {}";
        let extraction = extract(file, &options(false)).unwrap();
        assert!(extraction.declarations.is_empty() && extraction.imports.is_empty());
        assert_eq!(extract(file, &options(true)).unwrap().declarations.len(), 1);
    }

    #[test]
    fn test_test_attributes() {
        for (attribute, expected) in [
            ("test", true),
            ("tokio::test(flavor = \"multi_thread\")", true),
            ("test_case(1, 2; \"name\")", true),
            ("cfg_attr(not(miri), test)", true),
            (
                "cfg_attr(all(unix, feature = \"a\"), ignore, tokio::test)",
                true,
            ),
            ("cfg_attr(test, inline)", false),
            ("inline", false),
        ] {
            let decls = all(&format!("#[{attribute}]\nfn f() {{}}"));
            let is_test = matches!(decls[0], Declaration::Function { is_test: true, .. });
            assert_eq!(is_test, expected, "{attribute}");
        }
    }

    #[test]
    fn test_impls_have_a_line() {
        let decls = all("#[derive(Debug)]\nstruct S;\n\nimpl Drop for S { fn drop(&mut self) {} }");
        let Declaration::Struct { implements, .. } = &decls[0] else {
            panic!("expected struct");
        };
        let shown: Vec<String> = implements.iter().map(ToString::to_string).collect();
        assert_eq!(shown, ["Debug", "Drop:4"]);
    }

    #[test]
    fn test_fields_keep_their_cfg() {
        let decls = all("struct S { #[cfg(unix)] a: u8 }\nstruct T(#[cfg(unix)] pub u8);");
        let Declaration::Struct { fields, .. } = &decls[0] else {
            panic!("expected struct");
        };
        assert_eq!(fields[0].cfg, "#[cfg(unix)]");
        assert_eq!(decls[1].header(), "struct T(#[cfg(unix)] pub u8)");
    }
}
