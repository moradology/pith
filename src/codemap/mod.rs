//! Codemap extraction using tree-sitter.
//!
//! Extracts API signatures (functions, structs, types) from source files
//! without implementation bodies.

mod go;
mod javascript;
mod python;
mod rust;
mod typescript;

use std::cell::RefCell;
use std::path::{Path, PathBuf};

use smallvec::SmallVec;
use tree_sitter::{Node, Parser};

// Thread-local parser caching to avoid re-initialization overhead.
//
// Important: no panics here. Parser initialization can fail (grammar load), and
// per `specs/errors.md` we keep library code panic-free.
thread_local! {
    static RUST_PARSER: RefCell<Option<Parser>> = const { RefCell::new(None) };
    static TS_PARSER: RefCell<Option<Parser>> = const { RefCell::new(None) };
    static TSX_PARSER: RefCell<Option<Parser>> = const { RefCell::new(None) };
    static PYTHON_PARSER: RefCell<Option<Parser>> = const { RefCell::new(None) };
    static GO_PARSER: RefCell<Option<Parser>> = const { RefCell::new(None) };
}

fn init_rust_parser() -> Result<Parser, ()> {
    let mut p = Parser::new();
    p.set_language(&tree_sitter_rust::LANGUAGE.into())
        .map_err(|_| ())?;
    Ok(p)
}

fn init_ts_parser() -> Result<Parser, ()> {
    let mut p = Parser::new();
    p.set_language(&tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into())
        .map_err(|_| ())?;
    Ok(p)
}

fn init_tsx_parser() -> Result<Parser, ()> {
    let mut p = Parser::new();
    p.set_language(&tree_sitter_typescript::LANGUAGE_TSX.into())
        .map_err(|_| ())?;
    Ok(p)
}

fn init_python_parser() -> Result<Parser, ()> {
    let mut p = Parser::new();
    p.set_language(&tree_sitter_python::LANGUAGE.into())
        .map_err(|_| ())?;
    Ok(p)
}

fn init_go_parser() -> Result<Parser, ()> {
    let mut p = Parser::new();
    p.set_language(&tree_sitter_go::LANGUAGE.into())
        .map_err(|_| ())?;
    Ok(p)
}

fn with_cached_parser<F, R>(
    cell: &'static std::thread::LocalKey<RefCell<Option<Parser>>>,
    init: fn() -> Result<Parser, ()>,
    f: F,
) -> Result<R, String>
where
    F: FnOnce(&mut Parser) -> R,
{
    cell.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.is_none() {
            *slot = Some(init().map_err(|()| "failed to initialize parser".to_string())?);
        }

        let parser = slot
            .as_mut()
            .ok_or_else(|| "failed to initialize parser".to_string())?;
        Ok(f(parser))
    })
}

/// Execute a function with a cached Rust parser.
pub(crate) fn with_rust_parser<F, R>(f: F) -> Result<R, String>
where
    F: FnOnce(&mut Parser) -> R,
{
    with_cached_parser(&RUST_PARSER, init_rust_parser, f)
}

/// Execute a function with a cached TypeScript parser.
pub(crate) fn with_ts_parser<F, R>(f: F) -> Result<R, String>
where
    F: FnOnce(&mut Parser) -> R,
{
    with_cached_parser(&TS_PARSER, init_ts_parser, f)
}

/// Execute a function with a cached TSX parser.
pub(crate) fn with_tsx_parser<F, R>(f: F) -> Result<R, String>
where
    F: FnOnce(&mut Parser) -> R,
{
    with_cached_parser(&TSX_PARSER, init_tsx_parser, f)
}

/// Execute a function with a cached Python parser.
pub(crate) fn with_python_parser<F, R>(f: F) -> Result<R, String>
where
    F: FnOnce(&mut Parser) -> R,
{
    with_cached_parser(&PYTHON_PARSER, init_python_parser, f)
}

/// Execute a function with a cached Go parser.
pub(crate) fn with_go_parser<F, R>(f: F) -> Result<R, String>
where
    F: FnOnce(&mut Parser) -> R,
{
    with_cached_parser(&GO_PARSER, init_go_parser, f)
}

/// Find a child node by kind.
pub(crate) fn find_child_by_kind<'a>(node: Node<'a>, kind: &str) -> Option<Node<'a>> {
    node.children(&mut node.walk()).find(|c| c.kind() == kind)
}

/// Extract node text from content.
pub(crate) fn node_text(node: Node, content: &str) -> String {
    content[node.byte_range()].to_string()
}

use thiserror::Error;

use crate::filter::Language;

/// Visibility of a declaration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Visibility {
    Public,
    #[default]
    Private,
    /// Rust pub(crate)
    Crate,
    /// Rust pub(super)
    Super,
    /// Rust pub(in path)
    Restricted,
    /// Python _ prefix convention
    Protected,
}

impl std::fmt::Display for Visibility {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Visibility::Public => write!(f, "pub"),
            Visibility::Private => write!(f, "private"),
            Visibility::Crate => write!(f, "pub(crate)"),
            Visibility::Super => write!(f, "pub(super)"),
            Visibility::Restricted => write!(f, "pub(in path)"),
            Visibility::Protected => write!(f, "protected"),
        }
    }
}

/// Source location of a declaration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Location {
    /// 1-indexed start line.
    pub start_line: usize,
    /// 1-indexed end line (inclusive).
    pub end_line: usize,
}

impl Location {
    pub fn new(start_line: usize, end_line: usize) -> Self {
        Self {
            start_line,
            end_line,
        }
    }

    pub fn single_line(line: usize) -> Self {
        Self {
            start_line: line,
            end_line: line,
        }
    }
}

/// A field in a struct or class.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Field {
    pub name: String,
    pub ty: String,
    pub visibility: Visibility,
    /// Conditions under which it exists, e.g. `#[cfg(unix)]` (Rust).
    pub cfg: String,
    pub doc: Option<String>,
}

/// A member of a trait or interface, as a normalized one-line signature.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Member {
    pub signature: String,
    pub doc: Option<String>,
}

impl Member {
    pub fn new(signature: impl Into<String>, doc: Option<String>) -> Self {
        Self {
            signature: signature.into(),
            doc,
        }
    }
}

/// A trait that a type implements.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Implementation {
    /// The trait as written, with ` for &Type` if it is not for the type itself.
    pub name: String,
    /// Where the `impl` starts, or `None` if the trait is derived.
    pub line: Option<usize>,
}

impl std::fmt::Display for Implementation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.line {
            Some(line) => write!(f, "{}:{}", self.name, line),
            None => write!(f, "{}", self.name),
        }
    }
}

/// A declaration extracted from source code.
///
/// Every non-function variant carries a `header`: the declaration as written in
/// the source, minus its body, on one line (e.g. `pub struct Foo<T: Clone>`,
/// `export class A extends B`, `const MAX: usize = 3`). Output is rendered from
/// it, so language-specific syntax survives without per-language renderers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Declaration {
    /// A function or method declaration (Rust fn, Python def, Go func, JS/TS function).
    Function {
        name: String,
        signature: String,
        visibility: Visibility,
        location: Location,
        is_async: bool,
        /// Whether a test runner calls this function.
        is_test: bool,
        doc: Option<String>,
    },
    /// A struct declaration with fields and optional methods (Rust struct, Go struct).
    Struct {
        name: String,
        header: String,
        fields: Vec<Field>,
        visibility: Visibility,
        location: Location,
        methods: Vec<Declaration>, // Vec needed for recursive type
        /// Implemented traits, as written (Rust).
        implements: Vec<Implementation>,
        doc: Option<String>,
    },
    /// An enum declaration with variants (Rust enum, TS enum).
    Enum {
        name: String,
        header: String,
        /// Variants, each normalized to one line.
        variants: SmallVec<[String; 6]>,
        visibility: Visibility,
        location: Location,
        methods: Vec<Declaration>,
        /// Implemented traits, as written (Rust).
        implements: Vec<Implementation>,
        doc: Option<String>,
    },
    /// A trait declaration with its items (Rust trait).
    Trait {
        name: String,
        header: String,
        members: Vec<Member>,
        visibility: Visibility,
        location: Location,
        doc: Option<String>,
    },
    /// An impl block that cannot be attached to a type declared in the same file.
    Impl {
        /// Name of the implementing type.
        name: String,
        header: String,
        methods: Vec<Declaration>,
        visibility: Visibility,
        location: Location,
    },
    /// A type alias or defined type (Rust type, Go type, TS type).
    TypeAlias {
        name: String,
        header: String,
        target: String,
        visibility: Visibility,
        location: Location,
        doc: Option<String>,
    },
    /// A constant, static, variable or class attribute.
    Const {
        name: String,
        header: String,
        /// Declared type, empty when the source does not state one.
        ty: String,
        visibility: Visibility,
        location: Location,
        doc: Option<String>,
    },
    /// An interface declaration (Go interface, TS interface).
    Interface {
        name: String,
        header: String,
        members: Vec<Member>,
        visibility: Visibility,
        location: Location,
        doc: Option<String>,
    },
    /// A class declaration with members (Python class, JS/TS class).
    Class {
        name: String,
        header: String,
        members: Vec<Declaration>, // Vec needed for recursive type
        visibility: Visibility,
        location: Location,
        doc: Option<String>,
    },
    /// An inline module or namespace (Rust mod, TS namespace).
    Module {
        name: String,
        header: String,
        members: Vec<Declaration>,
        visibility: Visibility,
        location: Location,
        doc: Option<String>,
    },
}

/// Expand to a match returning one field shared by every `Declaration` variant.
macro_rules! common_field {
    ($self:expr, $field:ident) => {
        match $self {
            Declaration::Function { $field, .. }
            | Declaration::Struct { $field, .. }
            | Declaration::Enum { $field, .. }
            | Declaration::Trait { $field, .. }
            | Declaration::Impl { $field, .. }
            | Declaration::TypeAlias { $field, .. }
            | Declaration::Const { $field, .. }
            | Declaration::Interface { $field, .. }
            | Declaration::Class { $field, .. }
            | Declaration::Module { $field, .. } => $field,
        }
    };
}

impl Declaration {
    /// Get the name of this declaration.
    pub fn name(&self) -> &str {
        common_field!(self, name)
    }

    pub(crate) fn set_visibility(&mut self, new: Visibility) {
        *common_field!(self, visibility) = new;
    }

    /// Get the visibility of this declaration.
    pub fn visibility(&self) -> Visibility {
        *common_field!(self, visibility)
    }

    /// Get the location of this declaration.
    pub fn location(&self) -> Location {
        *common_field!(self, location)
    }

    /// The one-line source form of this declaration, without its body.
    pub fn header(&self) -> &str {
        match self {
            Declaration::Function { signature, .. } => signature,
            Declaration::Struct { header, .. }
            | Declaration::Enum { header, .. }
            | Declaration::Trait { header, .. }
            | Declaration::Impl { header, .. }
            | Declaration::TypeAlias { header, .. }
            | Declaration::Const { header, .. }
            | Declaration::Interface { header, .. }
            | Declaration::Class { header, .. }
            | Declaration::Module { header, .. } => header,
        }
    }

    /// Get the doc comment, if one was extracted.
    pub fn doc(&self) -> Option<&str> {
        match self {
            Declaration::Impl { .. } => None,
            Declaration::Function { doc, .. }
            | Declaration::Struct { doc, .. }
            | Declaration::Enum { doc, .. }
            | Declaration::Trait { doc, .. }
            | Declaration::TypeAlias { doc, .. }
            | Declaration::Const { doc, .. }
            | Declaration::Interface { doc, .. }
            | Declaration::Class { doc, .. }
            | Declaration::Module { doc, .. } => doc.as_deref(),
        }
    }

    /// The mutable counterpart of [`Self::children`].
    fn children_mut(&mut self) -> Option<&mut Vec<Declaration>> {
        match self {
            Declaration::Struct { methods, .. }
            | Declaration::Enum { methods, .. }
            | Declaration::Impl { methods, .. } => Some(methods),
            Declaration::Class { members, .. } | Declaration::Module { members, .. } => {
                Some(members)
            }
            _ => None,
        }
    }

    /// Declarations nested inside this one (methods, class or module members).
    pub fn children(&self) -> &[Declaration] {
        match self {
            Declaration::Struct { methods, .. }
            | Declaration::Enum { methods, .. }
            | Declaration::Impl { methods, .. } => methods,
            Declaration::Class { members, .. } | Declaration::Module { members, .. } => members,
            _ => &[],
        }
    }

    /// Check if this is public.
    pub fn is_public(&self) -> bool {
        matches!(self.visibility(), Visibility::Public)
    }
}

/// An import statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Import {
    /// Module path (e.g., "std::collections" or "react").
    pub source: String,
    /// Imported items. Empty for wildcard or default imports.
    pub items: SmallVec<[String; 4]>,
    /// The import as written, normalized to one line without a trailing semicolon.
    pub statement: String,
}

/// What a language extractor returns.
#[derive(Debug, Default)]
pub(crate) struct Extraction {
    pub imports: Vec<Import>,
    pub declarations: Vec<Declaration>,
    /// Set when the parser had to skip source it did not understand.
    pub parse_error: Option<String>,
    /// Private declarations, members included, left out of `declarations`.
    pub hidden: usize,
}

#[cfg(test)]
impl Extraction {
    pub(crate) fn into_parts(self) -> (Vec<Import>, Vec<Declaration>) {
        (self.imports, self.declarations)
    }
}

/// Describe the first syntax error in a tree, if any.
pub(crate) fn syntax_error(root: Node) -> Option<String> {
    if !root.has_error() {
        return None;
    }
    let mut node = root;
    // Descend to the first erroneous leaf-most node.
    while !node.is_error() && !node.is_missing() {
        let next = node
            .children(&mut node.walk())
            .find(|c| c.has_error() || c.is_missing());
        match next {
            Some(child) => node = child,
            None => break,
        }
    }
    if node == root && node.is_error() {
        // The whole file failed: point at the first token left outside an item.
        let stray = node.children(&mut node.walk()).find(|c| !c.is_named());
        node = stray.unwrap_or(node);
    }
    Some(format!(
        "syntax not understood near line {}; this codemap may be incomplete",
        node.start_position().row + 1
    ))
}

/// Source text of `node` on one line, without comments.
pub(crate) fn one_line(node: Node, content: &str) -> String {
    one_line_range(node, node.start_byte(), node.end_byte(), content)
}

/// Like [`one_line`], restricted to the byte range `start..end` within `node`.
///
/// Comments are dropped, and each run of whitespace containing a line break or
/// a dropped comment is reduced to a single space, or to nothing next to a
/// bracket. String literals are copied verbatim. Pass the start of a body as
/// `end` to get a declaration header.
pub(crate) fn one_line_range(node: Node, start: usize, end: usize, content: &str) -> String {
    fn visit(node: Node, start: usize, end: usize, out: &mut Vec<(usize, usize)>) {
        if node.end_byte() <= start || node.start_byte() >= end {
            return;
        }
        if node.kind().contains("comment") || node.kind() == "line_continuation" {
            return;
        }
        let verbatim = node.child_count() == 0
            || matches!(
                node.kind(),
                "string"
                    | "string_literal"
                    | "raw_string_literal"
                    | "template_string"
                    | "interpreted_string_literal"
                    | "char_literal"
                    | "regex"
            );
        if verbatim {
            let range = (node.start_byte().max(start), node.end_byte().min(end));
            if range.0 < range.1 {
                out.push(range);
            }
            return;
        }
        for child in node.children(&mut node.walk()) {
            visit(child, start, end, out);
        }
    }

    let mut tokens = Vec::new();
    visit(node, start, end, &mut tokens);

    let mut out = String::new();
    let mut prev_end = None;
    for (from, to) in tokens {
        let text = content[from..to].trim();
        if text.is_empty() {
            continue;
        }
        if let Some(prev_end) = prev_end {
            let gap: &str = &content[prev_end..from];
            let broken = gap.contains('\n') || !gap.trim().is_empty();
            let closes = matches!(text, ")" | "]" | ">");
            if broken && closes && out.ends_with(',') && !out.ends_with("(,") {
                out.pop(); // trailing comma of a wrapped list
            }
            let hugging = closes || out.ends_with(['(', '[', '<']) || matches!(text, "," | ";");
            let glued = gap.is_empty() || (broken && hugging);
            if !glued {
                out.push(' ');
            }
        }
        out.push_str(text);
        prev_end = Some(to);
    }
    out
}

/// Most items of a list of strings that are kept.
const MAX_STRING_ITEMS: usize = 25;

/// Longest list of strings kept.
const MAX_STRING_LIST: usize = 1000;

/// The items of a list on one line if they are all string literals, as lists of
/// allowed values and exported names are, unless there are too many.
pub(crate) fn string_items(items: &[Node], content: &str) -> Option<String> {
    let is_plain = |item: &Node| {
        item.kind() == "string"
            && item.start_position().row == item.end_position().row
            && find_child_by_kind(*item, "interpolation").is_none()
    };
    if items.is_empty() || items.len() > MAX_STRING_ITEMS || !items.iter().all(is_plain) {
        return None;
    }
    let texts: Vec<&str> = items.iter().map(|i| &content[i.byte_range()]).collect();
    Some(texts.join(", ")).filter(|text| text.len() <= MAX_STRING_LIST)
}

/// Extracted codemap from a source file.
#[derive(Debug, Clone)]
pub struct Codemap {
    /// Path to the source file.
    pub path: PathBuf,
    /// Detected language.
    pub language: Language,
    /// Import statements.
    pub imports: SmallVec<[Import; 8]>,
    /// Extracted declarations.
    pub declarations: SmallVec<[Declaration; 16]>,
    /// Parse error if extraction failed.
    pub parse_error: Option<String>,
    /// Number of private declarations left out because they were not asked for.
    pub hidden: usize,
}

impl Codemap {
    /// Create an empty codemap for a file.
    pub fn empty(path: PathBuf, language: Language) -> Self {
        Self {
            path,
            language,
            imports: SmallVec::new(),
            declarations: SmallVec::new(),
            parse_error: None,
            hidden: 0,
        }
    }

    /// Create a codemap with a parse error.
    pub fn with_error(path: PathBuf, language: Language, error: String) -> Self {
        Self {
            path,
            language,
            imports: SmallVec::new(),
            declarations: SmallVec::new(),
            parse_error: Some(error),
            hidden: 0,
        }
    }

    /// Filter to only public declarations.
    pub fn public_only(&self) -> impl Iterator<Item = &Declaration> {
        self.declarations.iter().filter(|d| d.is_public())
    }

    /// Count total declarations including nested.
    pub fn declaration_count(&self) -> usize {
        declaration_count(&self.declarations)
    }

    /// Number of private declarations that a public view leaves out, whether
    /// they were extracted or not.
    pub(crate) fn private_count(&self) -> usize {
        fn count(declarations: &[Declaration]) -> usize {
            declarations
                .iter()
                .map(|d| {
                    if d.is_public() {
                        count(d.children())
                    } else {
                        1 + declaration_count(d.children())
                    }
                })
                .sum()
        }
        self.hidden + count(&self.declarations)
    }
}

/// Number of declarations, nested ones included.
fn declaration_count(declarations: &[Declaration]) -> usize {
    declarations
        .iter()
        .map(|d| 1 + declaration_count(d.children()))
        .sum()
}

/// Remove private declarations, and return how many there were with members.
fn remove_private(declarations: &mut Vec<Declaration>) -> usize {
    let mut removed = 0;
    declarations.retain_mut(|declaration| {
        if !declaration.is_public() {
            removed += 1 + declaration_count(declaration.children());
            return false;
        }
        removed += declaration.children_mut().map_or(0, remove_private);
        true
    });
    removed
}

/// Options for codemap extraction.
#[derive(Debug, Clone, Default)]
pub struct ExtractOptions {
    /// Include doc comments.
    pub include_docs: bool,
    /// Include private items.
    pub include_private: bool,
    /// Include what only exists in test builds (Rust `#[cfg(test)]`).
    pub include_tests: bool,
}

impl ExtractOptions {
    pub fn with_docs() -> Self {
        Self {
            include_docs: true,
            include_private: true,
            include_tests: false,
        }
    }

    pub fn public_only() -> Self {
        Self {
            include_docs: false,
            include_private: false,
            include_tests: false,
        }
    }
}

/// Errors during codemap extraction.
#[derive(Debug, Error)]
pub enum CodemapError {
    #[error("failed to initialize {language} parser")]
    ParserInit { language: Language },

    #[error("parse error in {path}: {message}")]
    Parse { path: PathBuf, message: String },

    #[error("unsupported language for file: {path}")]
    UnsupportedLanguage { path: PathBuf },

    #[error("failed to read file: {path}")]
    ReadFailed {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// Whether this is a `.d.ts`, `.d.mts` or `.d.cts` file.
fn is_declaration_file(path: &Path) -> bool {
    let stem = path.file_stem().map(Path::new);
    stem.and_then(Path::extension).is_some_and(|e| e == "d")
}

/// Extract a codemap from a source file.
///
/// # Arguments
///
/// * `path` - Path to the source file
/// * `content` - File content as string
/// * `language` - Programming language of the file
/// * `options` - Extraction options
///
/// # Returns
///
/// A `Codemap` with extracted declarations. If parsing fails,
/// the codemap will have `parse_error` set but may still contain
/// partial results.
pub fn extract_codemap(
    path: &Path,
    content: &str,
    language: Language,
    options: &ExtractOptions,
) -> Codemap {
    let mut codemap = Codemap::empty(path.to_path_buf(), language);

    let result = match language {
        Language::Rust => rust::extract(content, options),
        Language::TypeScript if is_declaration_file(path) => {
            typescript::extract_declaration_file(content, options)
        }
        Language::TypeScript | Language::Tsx => typescript::extract(content, language, options),
        Language::JavaScript | Language::Jsx => javascript::extract(content, language, options),
        Language::Python => python::extract(content, options),
        Language::Go => go::extract(content, options),
    };

    match result {
        Ok(extraction) => {
            codemap.imports = extraction.imports.into();
            codemap.declarations = extraction.declarations.into();
            codemap.parse_error = extraction.parse_error;
            codemap.hidden = extraction.hidden;
        }
        Err(e) => {
            codemap.parse_error = Some(e);
        }
    }

    codemap
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_empty_codemap() {
        let codemap = Codemap::empty(PathBuf::from("test.rs"), Language::Rust);
        assert!(codemap.imports.is_empty());
        assert!(codemap.declarations.is_empty());
        assert!(codemap.parse_error.is_none());
    }

    #[test]
    fn test_codemap_with_error() {
        let codemap = Codemap::with_error(
            PathBuf::from("test.rs"),
            Language::Rust,
            "parse error".into(),
        );
        assert!(codemap.parse_error.is_some());
    }

    #[test]
    fn test_declaration_name() {
        let func = Declaration::Function {
            name: "test".into(),
            signature: "fn test()".into(),
            visibility: Visibility::Public,
            location: Location::single_line(1),
            is_async: false,
            is_test: false,
            doc: None,
        };
        assert_eq!(func.name(), "test");
    }

    #[test]
    fn test_visibility_display() {
        assert_eq!(Visibility::Public.to_string(), "pub");
        assert_eq!(Visibility::Private.to_string(), "private");
        assert_eq!(Visibility::Crate.to_string(), "pub(crate)");
    }
}
