//! Compact text rendering of codemaps and file trees for language models.
//!
//! The layout spends tokens on source facts rather than markup: declarations
//! look like the source they came from, nested by indentation, behind a gutter
//! of line ranges that lets the reader open exactly the lines it needs.
//!
//! ```text
//! ## src/tokens.rs
//! imports: std::sync, rayon::prelude, tiktoken_rs
//! 11-17   pub enum Encoding { Cl100kBase, O200kBase }
//! 117-119 pub struct TokenCounter { .. }
//! 123-125   pub fn new(encoding: Encoding) -> Self
//! ```

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::codemap::{Codemap, Declaration, Field, Implementation, Import, Visibility};
use crate::filter::{is_blocklisted, Language};
use crate::imports::{relative, Project};
use crate::tree::{FileNode, NodeKind};

/// How much of a codemap to render, from most to least.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Detail {
    /// Everything that was extracted.
    Full,
    /// No imports or docs.
    Bare,
    /// Private items only by name.
    Shared,
    /// Every declaration, methods included, only by name.
    Index,
    /// Names of top-level declarations that other files can use.
    Names,
}

/// Which declarations to show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum View {
    All,
    /// What other files of the project can use.
    Shared,
    /// What other projects can use.
    Public,
}

impl View {
    fn shows(self, visibility: Visibility) -> bool {
        match self {
            View::All => true,
            View::Shared => !matches!(visibility, Visibility::Private | Visibility::Protected),
            View::Public => visibility == Visibility::Public,
        }
    }
}

/// Longest line of code to print. Its line range leads to the rest.
const MAX_TEXT: usize = 1000;

/// Longest `{ .. }` body kept on the line of its declaration.
const INLINE_BODY: usize = 100;

/// More data files than this with the same kind of name in one directory are shown
/// as a count.
const MAX_SIMILAR_FILES: usize = 8;

/// Extensions of files that hold data rather than code or prose.
const DATA_EXTENSIONS: [&str; 34] = [
    "arrow", "avro", "bin", "csv", "dat", "data", "err", "feather", "geojson", "geotiff", "grib",
    "h5", "hdf5", "jsonl", "json", "log", "ndjson", "nc", "npy", "npz", "out", "parquet", "pickle",
    "pkl", "snap", "stderr", "stdout", "svg", "tif", "tiff", "tsv", "txt", "vrt", "xml",
];

/// One output line: a source line range (or nothing) and its text.
#[derive(PartialEq)]
struct Row {
    lines: String,
    text: String,
}

/// Whether a file is a test, example or the like within the scanned root. Where
/// the root itself lies says nothing, and a file scanned by itself is wanted.
pub(crate) fn is_secondary_in(path: &Path, root: &Path) -> bool {
    path.strip_prefix(root).is_ok_and(is_secondary)
}

/// Render one file's codemap, ending in a blank line.
///
/// Returns an empty string when there is nothing to say about the file; it is
/// still listed in the tree.
pub(crate) fn render_codemap(
    codemap: &Codemap,
    project: &Project,
    public_only: bool,
    detail: Detail,
) -> String {
    let path = relative(&codemap.path, project.root);
    let secondary = is_secondary_in(&codemap.path, project.root);
    // What tests, examples and scripts keep to themselves concerns nobody else.
    let view = if public_only {
        View::Public
    } else if detail >= Detail::Shared || secondary {
        View::Shared
    } else {
        View::All
    };

    // Tests and fixture constants are looked up by name, if at all.
    let docs = detail == Detail::Full;
    let (tests, all): (Vec<_>, Vec<_>) = codemap
        .declarations
        .iter()
        .filter(|d| !public_only || d.is_public())
        .filter(|d| !is_module_file(d))
        .partition(|d| secondary && is_test_function(d) && !(docs && d.doc().is_some()));
    let declarations: Vec<&Declaration> = all
        .iter()
        .copied()
        .filter(|d| view.shows(d.visibility()) || (secondary && is_test_function(d)))
        .collect();

    // What a view leaves out must not go unnoticed.
    let hidden = if public_only {
        codemap.private_count()
    } else {
        0
    };

    let mut output = String::new();
    if let Some(error) = &codemap.parse_error {
        output.push_str(&format!("! {}\n", error));
    }

    // Re-exports are API, so they are kept wherever signatures are.
    let (exports, imports): (Vec<_>, Vec<_>) = codemap
        .imports
        .iter()
        .partition(|i| is_export(&i.statement, public_only));

    let shared = declarations.clone();
    let (constants, declarations): (Vec<_>, Vec<_>) = declarations
        .into_iter()
        .partition(|d| secondary && is_plain_constant(d));

    if detail >= Detail::Index {
        let all_names = detail == Detail::Index;
        let mut names = names(&shared, all_names, project);
        if !exports.is_empty() && (all_names || names.is_empty()) {
            let exports = import_list(&exports, |_| true).join(", ");
            names.push(format!("exports: {}", exports));
        } else if !exports.is_empty() {
            let count = exports.iter().map(|e| e.items.len().max(1)).sum::<usize>();
            names.push(format!("+{} re-exports", count));
        }
        let private = if public_only {
            Vec::new()
        } else {
            private_names(&all, View::Shared, project)
        };
        if !all_names && !names.is_empty() {
            let hidden = hidden + private.len();
            names.extend((hidden > 0).then(|| format!("+{} private", hidden)));
        }
        if !names.is_empty() {
            output.push_str(&format!("{}\n", names.join(", ")));
        }
        // Those of a program or script may be all there is.
        if !private.is_empty() && (all_names || names.is_empty()) {
            output.push_str(&format!("private: {}\n", private.join(", ")));
        }
    } else {
        // Imports alone tell nothing about what a file offers.
        let nothing = all.is_empty() && tests.is_empty() && exports.is_empty();
        if nothing && output.is_empty() && (hidden == 0 || secondary) {
            return String::new();
        }
        if detail == Detail::Full {
            // Names from the project tell who uses what. Those from elsewhere, or
            // for readers from elsewhere, do not.
            let (own, foreign): (Vec<&Import>, Vec<&Import>) = imports
                .iter()
                .partition(|i| !public_only && project.is_local(&i.source, codemap.language));
            // Only what comes from elsewhere may be cut, as an incomplete list of
            // users is worse than none.
            let mut imports = import_list(&own, |_| true);
            let foreign = import_list(&foreign, |_| false).join(", ");
            imports.extend((!foreign.is_empty()).then(|| shorten(&foreign).into_owned()));
            if !imports.is_empty() {
                output.push_str(&format!("imports: {}\n", imports.join(", ")));
            }
        }
        for export in exports {
            output.push_str(&shorten(&export.statement));
            output.push('\n');
        }

        let mut rows = Vec::new();
        for declaration in &declarations {
            push_declaration(&mut rows, declaration, codemap.language, view, detail, 0);
        }
        write_rows(&mut output, &rows);
        if !constants.is_empty() {
            let names: Vec<&str> = constants.iter().map(|d| d.name()).collect();
            let constants = format!("constants: {}", names.join(", "));
            output.push_str(&format!("{}\n", shorten(&constants)));
        }
        if !public_only {
            // Documented tests have a line of their own.
            let others = all.iter().filter(|d| !(secondary && is_test_function(d)));
            let others: Vec<&Declaration> = others.copied().collect();
            let names = private_names(&others, view, project);
            if !names.is_empty() {
                output.push_str(&format!("private: {}\n", names.join(", ")));
            }
        }
    }
    if !tests.is_empty() {
        let names: Vec<&str> = tests.iter().map(|d| d.name()).collect();
        let tests = format!("tests: {}", names.join(", "));
        output.push_str(&format!("{}\n", shorten(&tests)));
    }

    // Without this, a file of internals would look like it does nothing.
    if hidden > 0 && detail < Detail::Index {
        output.push_str(&format!(".. {} private\n", hidden));
    }

    if output.is_empty() {
        return output;
    }
    format!("## {}\n{}\n", path.display(), output)
}

/// Whether an import statement passes on what it imports: to anyone, or at least
/// to other files.
fn is_export(statement: &str, public_only: bool) -> bool {
    let statement = without_attributes(statement);
    let to_all = ["export", "module.exports", "pub "];
    to_all.iter().any(|p| statement.starts_with(p))
        || (!public_only && statement.starts_with("pub(") && !statement.starts_with("pub(self)"))
}

/// Skip leading Rust attributes such as `#[cfg(..)]`.
fn without_attributes(mut text: &str) -> &str {
    while text.starts_with("#[") {
        let mut depth = 0_usize;
        let end = text.find(|c| {
            match c {
                '[' => depth += 1,
                ']' => depth -= 1,
                _ => {}
            }
            c == ']' && depth == 0
        });
        let Some(end) = end else {
            break;
        };
        text = text[end + 1..].trim_start();
    }
    text
}

/// Sources of imports, each once, with the names taken from those that
/// `with_names` picks.
fn import_list(imports: &[&Import], with_names: impl Fn(&str) -> bool) -> Vec<String> {
    let mut sources: Vec<(&str, Vec<&str>)> = Vec::new();
    let mut index: HashMap<&str, usize> = HashMap::new();
    for import in imports.iter().filter(|i| !i.source.is_empty()) {
        let at = *index.entry(&import.source).or_insert_with(|| {
            sources.push((&import.source, Vec::new()));
            sources.len() - 1
        });
        if with_names(&import.source) {
            for item in &import.items {
                if item != "self" && !sources[at].1.contains(&item.as_str()) {
                    sources[at].1.push(item);
                }
            }
        }
    }
    // Names exported without a source.
    let own = imports.iter().filter(|i| i.source.is_empty());
    let own = own.flat_map(|i| i.items.iter().map(String::from));
    sources
        .into_iter()
        .map(|(source, items)| match items.as_slice() {
            [] => source.to_string(),
            items => format!("{} {{{}}}", source, items.join(", ")),
        })
        .chain(own)
        .collect()
}

/// Names of what a file declares, with the line it starts on. With `members`,
/// the names of methods follow those of their types, and nothing is left out.
fn names(declarations: &[&Declaration], members: bool, project: &Project) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut names: Vec<String> = declarations
        .iter()
        .filter(|d| !matches!(d, Declaration::Impl { .. }))
        .filter(|d| members || seen.insert(d.name()))
        .map(|d| numbered(d, members, project))
        .collect();

    // Methods for a type from elsewhere are what this file has to offer, but
    // traits implemented for one only matter if there is nothing else.
    let has_names = !names.is_empty();
    names.extend(
        declarations
            .iter()
            .filter(|d| matches!(d, Declaration::Impl { .. }))
            .filter(|d| members || !has_names || !d.header().contains(" for "))
            .map(|d| numbered(d, true, project)),
    );
    names
}

/// Names of what a view leaves out, methods of types that it shows included.
fn private_names(declarations: &[&Declaration], view: View, project: &Project) -> Vec<String> {
    let mut names = Vec::new();
    for declaration in declarations {
        if view.shows(declaration.visibility()) {
            let children: Vec<&Declaration> = declaration.children().iter().collect();
            names.extend(private_names(&children, view, project));
        } else if !is_module_file(declaration) {
            names.push(numbered(declaration, true, project));
        }
    }
    names
}

/// `name:line`, the traits of the project it implements and, with `members`,
/// the names of what is inside.
fn numbered(declaration: &Declaration, members: bool, project: &Project) -> String {
    let line = declaration.location().start_line;
    let children = declaration.children();
    let mut text = match declaration {
        // Without methods, its trait is all there is to say.
        Declaration::Impl { header, .. } if children.is_empty() => {
            return format!("{}:{}", shorten(header), line);
        }
        Declaration::Impl { name, .. } => format!("impl {}:{}", name, line),
        _ => format!("{}:{}", declaration.name(), line),
    };
    if let Declaration::Struct { implements, .. } | Declaration::Enum { implements, .. } =
        declaration
    {
        let local = implements
            .iter()
            .filter(|i| project.declares_trait(&i.name));
        let local: Vec<String> = local.map(ToString::to_string).collect();
        if !local.is_empty() {
            text.push_str(&format!(" impl {}", local.join(" + ")));
        }
    }
    if !members {
        return text;
    }
    let inner: Vec<String> = match declaration {
        Declaration::Trait { members, .. } | Declaration::Interface { members, .. } => members
            .iter()
            .filter_map(|m| member_name(&m.signature))
            .map(String::from)
            .collect(),
        _ => children
            .iter()
            .map(|d| numbered(d, true, project))
            .collect(),
    };
    if !inner.is_empty() {
        text.push_str(&format!(" {{{}}}", inner.join(", ")));
    }
    text
}

/// The name in the signature of a trait or interface member, if it has one.
fn member_name(signature: &str) -> Option<&str> {
    let signature = without_attributes(signature);
    let signature = signature.strip_prefix("readonly ").unwrap_or(signature);
    // `"content-type": string`
    if let Some(quote) = signature.chars().next().filter(|c| matches!(c, '"' | '\'')) {
        let end = signature[1..].find(quote)?;
        return Some(&signature[..end + 2]);
    }
    let end = signature.find(['(', '<', ':', '=', ';', '?', '{', '[']);
    let start = &signature[..end.unwrap_or(signature.len())];
    // The constraint `int | ~string` is no member.
    if start.contains(['|', '~']) {
        return None;
    }
    let name = start.split_whitespace().last()?;
    name.starts_with(|c: char| c.is_alphabetic() || matches!(c, '_' | '$' | '#' | '*'))
        .then_some(name)
}

/// Whether this only says that a module exists, whose file has an entry of its
/// own.
fn is_module_file(declaration: &Declaration) -> bool {
    matches!(declaration, Declaration::Module { .. })
        && declaration.children().is_empty()
        && !declaration.is_public()
}

/// Whether this is a value, rather than a function assigned to a name.
fn is_plain_constant(declaration: &Declaration) -> bool {
    matches!(declaration, Declaration::Const { doc: None, header, .. } if !header.contains("=>"))
}

fn is_test_function(declaration: &Declaration) -> bool {
    matches!(declaration, Declaration::Function { is_test: true, .. })
}

/// Tests, examples, scripts and the like: useful, but the first thing to cut.
///
/// Expects a path relative to the scan root, whose own location says nothing.
fn is_secondary(path: &Path) -> bool {
    const DIRECTORIES: [&str; 13] = [
        "test",
        "tests",
        "__tests__",
        "spec",
        "testdata",
        "fixtures",
        "example",
        "examples",
        "bench",
        "benches",
        "benchmarks",
        "scripts",
        "vendor",
    ];
    let in_directory = path.parent().is_some_and(|parent| {
        parent
            .components()
            .filter_map(|c| c.as_os_str().to_str())
            .any(|c| DIRECTORIES.contains(&c))
    });
    // `a.test.ts` and `a_test.go` alike: look at the words around the stem.
    let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
    let stem = name.split('.').next().unwrap_or("");
    in_directory
        || matches!(stem, "test" | "tests" | "conftest")
        || stem.starts_with("test_")
        || stem.ends_with("_test")
        || stem.ends_with("_tests")
        || name.split('.').skip(1).any(|w| w == "test" || w == "spec")
}

/// Cut text that no reader wants on one line, such as a huge union type.
fn shorten(text: &str) -> Cow<'_, str> {
    if text.len() <= MAX_TEXT {
        return Cow::Borrowed(text);
    }
    let mut end = MAX_TEXT;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    Cow::Owned(format!("{} ...", text[..end].trim_end()))
}

fn write_rows(output: &mut String, rows: &[Row]) {
    let width = rows.iter().map(|r| r.lines.len()).max().unwrap_or(0);
    for row in rows {
        output.push_str(&format!("{:<width$} {}\n", row.lines, shorten(&row.text)));
    }
}

fn push_declaration(
    rows: &mut Vec<Row>,
    declaration: &Declaration,
    language: Language,
    view: View,
    detail: Detail,
    depth: usize,
) {
    let indent = "  ".repeat(depth);
    let inner = "  ".repeat(depth + 1);
    let location = declaration.location();
    // Rust has its tests next to the code, which their names need not tell.
    let mark = if language == Language::Rust && is_test_function(declaration) {
        "#[test] "
    } else {
        ""
    };
    let mut text = format!("{}{}{}", indent, mark, declaration.header());

    let mut nested: Vec<Row> = Vec::new();
    let docs = detail == Detail::Full;
    if docs {
        push_doc(&mut nested, declaration.doc(), &inner);
    }
    match declaration {
        Declaration::Struct {
            fields, implements, ..
        } => {
            push_implements(&mut nested, implements, &inner);
            push_fields(&mut text, &mut nested, fields, language, view, docs, &inner);
        }
        Declaration::Enum {
            variants,
            implements,
            ..
        } => {
            push_implements(&mut nested, implements, &inner);
            push_body(&mut text, &mut nested, variants, &inner);
        }
        Declaration::Trait { members, .. } | Declaration::Interface { members, .. } => {
            for member in members {
                nested.push(unnumbered(&inner, &member.signature));
                if docs {
                    push_doc(&mut nested, member.doc.as_deref(), &format!("{}  ", inner));
                }
            }
        }
        _ => {}
    }

    rows.push(Row {
        lines: if location.start_line == location.end_line {
            location.start_line.to_string()
        } else {
            format!("{}-{}", location.start_line, location.end_line)
        },
        text,
    });
    rows.append(&mut nested);

    for child in declaration.children() {
        if view.shows(child.visibility()) && !is_module_file(child) {
            push_declaration(rows, child, language, view, detail, depth + 1);
        }
    }
}

fn unnumbered(indent: &str, text: &str) -> Row {
    Row {
        lines: String::new(),
        text: format!("{}{}", indent, text),
    }
}

/// Add the first paragraph of a doc comment. It says what the item is for; the
/// rest is mostly examples, which the reader can open by line number.
fn push_doc(rows: &mut Vec<Row>, doc: Option<&str>, indent: &str) {
    let lines = doc.into_iter().flat_map(str::lines).map(str::trim);
    for line in lines
        .skip_while(|line| line.is_empty())
        .take_while(|line| !line.is_empty())
    {
        rows.push(unnumbered(indent, &format!("// {}", line)));
    }
}

fn push_implements(rows: &mut Vec<Row>, implements: &[Implementation], indent: &str) {
    if !implements.is_empty() {
        let implements: Vec<String> = implements.iter().map(ToString::to_string).collect();
        rows.push(unnumbered(
            indent,
            &format!("impl {}", implements.join(", ")),
        ));
    }
}

fn push_fields(
    text: &mut String,
    rows: &mut Vec<Row>,
    fields: &[Field],
    language: Language,
    view: View,
    docs: bool,
    indent: &str,
) {
    let visible: Vec<&Field> = fields.iter().filter(|f| view.shows(f.visibility)).collect();
    let mut items: Vec<String> = visible.iter().map(|f| format_field(f, language)).collect();
    if visible.len() < fields.len() {
        // Tell the reader the type has fields it is not being shown.
        items.push("..".to_string());
    }

    if docs && visible.iter().any(|f| f.doc.is_some()) {
        for (i, item) in items.iter().enumerate() {
            rows.push(unnumbered(indent, item));
            let doc = visible.get(i).and_then(|f| f.doc.as_deref());
            push_doc(rows, doc, &format!("{}  ", indent));
        }
    } else {
        push_body(text, rows, &items, indent);
    }
}

/// Append `{ a, b }` to the declaration, or one row per item when it is long.
fn push_body(text: &mut String, rows: &mut Vec<Row>, items: &[String], indent: &str) {
    if items.is_empty() {
        return;
    }
    let inline = items.join(", ");
    if inline.len() <= INLINE_BODY {
        text.push_str(&format!(" {{ {} }}", inline));
    } else {
        rows.extend(items.iter().map(|item| unnumbered(indent, item)));
    }
}

/// `pub name: Type`, or just the type for an embedded field with no name.
fn format_field(field: &Field, language: Language) -> String {
    if language == Language::Go {
        // Capitalization is what makes a Go name public.
        return format!("{} {}", field.name, field.ty).trim().to_string();
    }
    let vis = match field.visibility {
        Visibility::Public => "pub ",
        Visibility::Crate => "pub(crate) ",
        Visibility::Super => "pub(super) ",
        Visibility::Restricted => "pub(in ..) ",
        Visibility::Private | Visibility::Protected => "",
    };
    let cfg = &field.cfg;
    let vis = if cfg.is_empty() {
        vis.to_string()
    } else {
        format!("{} {}", cfg, vis)
    };
    match (field.name.is_empty(), field.ty.is_empty()) {
        (true, _) => format!("{}{}", vis, field.ty),
        (false, true) => format!("{}{}", vis, field.name),
        (false, false) => format!("{}{}: {}", vis, field.name, field.ty),
    }
}

/// Render the file tree as an indented list: `name lines`, `*` when the file's
/// full source is included. Files that are not worth a line each (images,
/// large sets of similar data files) are summarized as counts.
///
/// Directories more than `max_depth` levels down are listed with their number
/// of files instead of their contents.
pub(crate) fn render_compact_tree(
    root: &FileNode,
    selected: &HashSet<&PathBuf>,
    max_depth: Option<usize>,
) -> String {
    let mut output = String::new();
    if root.is_directory() {
        write_directory(&mut output, root, selected, max_depth, 0);
    } else {
        write_file(&mut output, root, selected, 0);
    }
    output
}

fn write_directory(
    output: &mut String,
    directory: &FileNode,
    selected: &HashSet<&PathBuf>,
    max_depth: Option<usize>,
    depth: usize,
) {
    let indent = "  ".repeat(depth);

    // Count files per extension to find the ones to summarize.
    let mut similar: BTreeMap<&str, usize> = BTreeMap::new();
    for node in directory.children() {
        if let Some(extension) = summarizable(node, selected) {
            *similar.entry(extension).or_default() += 1;
        }
    }
    similar.retain(|extension, count| is_blocklisted(extension) || *count > MAX_SIMILAR_FILES);

    for node in directory.children() {
        if node.is_directory() {
            // Fold chains of single-child directories into one line.
            let mut name = node.name.clone();
            let mut node = node;
            while let [only] = node.children() {
                if !only.is_directory() {
                    break;
                }
                name = format!("{}/{}", name, only.name);
                node = only;
            }
            if max_depth.is_some_and(|max| depth + 1 >= max) {
                let entries = entry_count(node);
                let plural = if entries == 1 { "" } else { "s" };
                output.push_str(&format!(
                    "{}{}/ ({} file{})\n",
                    indent, name, entries, plural
                ));
            } else {
                output.push_str(&format!("{}{}/\n", indent, name));
                write_directory(output, node, selected, max_depth, depth + 1);
            }
        } else if max_depth.is_some() && depth > 0 && is_license(&node.name) {
            // Packages tend to have a copy each, which a short tree has no room for.
        } else if !summarizable(node, selected).is_some_and(|e| similar.contains_key(e)) {
            write_file(output, node, selected, depth);
        }
    }

    if !similar.is_empty() {
        let counts: Vec<String> = similar
            .iter()
            .map(|(extension, count)| match *extension {
                "" => format!("{} without extension", count),
                extension => format!("{} .{}", count, extension),
            })
            .collect();
        output.push_str(&format!("{}({})\n", indent, counts.join(", ")));
    }
}

fn is_license(name: &str) -> bool {
    ["LICENSE", "LICENCE", "NOTICE", "COPYING"]
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

/// Files and links anywhere below a directory.
fn entry_count(node: &FileNode) -> usize {
    if node.is_directory() {
        node.children().iter().map(entry_count).sum()
    } else {
        1
    }
}

/// The extension under which a file may be summarized: it is data or binary,
/// and its content is not included. For anything else, such as source code in a
/// language without codemaps, the tree is the only place it is named.
///
/// Files without one count as data if they are named like hashes or numbered
/// samples, unlike a `Makefile` or a script.
fn summarizable<'a>(node: &'a FileNode, selected: &HashSet<&PathBuf>) -> Option<&'a str> {
    match &node.kind {
        NodeKind::File { extension, .. }
            if !selected.contains(&node.path)
                && extension.as_ref().is_none_or(|e| e.contains('_'))
                && node.name.contains(|c: char| c.is_ascii_digit()) =>
        {
            Some("")
        }
        NodeKind::File {
            extension: Some(extension),
            ..
        } if !selected.contains(&node.path)
            && (is_blocklisted(extension) || DATA_EXTENSIONS.contains(&extension.as_str())) =>
        {
            Some(extension)
        }
        _ => None,
    }
}

fn write_file(output: &mut String, node: &FileNode, selected: &HashSet<&PathBuf>, depth: usize) {
    output.push_str(&"  ".repeat(depth));
    output.push_str(&node.name);
    if let NodeKind::File {
        lines: Some(lines), ..
    } = &node.kind
    {
        output.push_str(&format!(" {}", lines));
    }
    if let NodeKind::Symlink {
        target: Some(target),
    } = &node.kind
    {
        output.push_str(&format!(" -> {}", target.display()));
    }
    if selected.contains(&node.path) {
        output.push_str(" *");
    }
    output.push('\n');
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codemap::{extract_codemap, ExtractOptions};
    use crate::filter::Language;

    fn render(codemap: &Codemap, root: &str, public_only: bool, detail: Detail) -> String {
        let project = Project::new(Path::new(root), &[codemap]);
        render_codemap(codemap, &project, public_only, detail)
    }

    fn codemap(code: &str) -> Codemap {
        extract_codemap(
            Path::new("src/a.rs"),
            code,
            Language::Rust,
            &ExtractOptions::default(),
        )
    }

    fn private_codemap(code: &str) -> Codemap {
        let options = ExtractOptions {
            include_private: true,
            ..ExtractOptions::default()
        };
        extract_codemap(Path::new("src/a.rs"), code, Language::Rust, &options)
    }

    #[test]
    fn test_empty_codemap_renders_nothing() {
        assert_eq!(render(&codemap(""), "", true, Detail::Full), "");
    }

    #[test]
    fn test_gutter_is_aligned() {
        let code = "pub fn a() {}\npub fn b() {\n    a();\n}\n";
        let text = render(&codemap(code), "", true, Detail::Full);
        let rows: Vec<&str> = text.lines().skip(1).collect();
        assert!(rows[0].starts_with("1   pub fn a"), "{text}");
        assert!(rows[1].starts_with("2-4 pub fn b"), "{text}");
    }

    #[test]
    fn test_docs_show_their_first_paragraph() {
        let options = ExtractOptions {
            include_docs: true,
            include_private: false,
            include_tests: false,
        };
        let code = "/// Does a.\n/// Quickly.\n///\n/// # Examples\n/// a();\npub fn a() {}\n";
        let map = extract_codemap(Path::new("a.rs"), code, Language::Rust, &options);
        let text = render(&map, "", true, Detail::Full);
        assert!(text.contains("// Does a.\n"), "{text}");
        assert!(text.contains("// Quickly.\n"), "{text}");
        assert!(!text.contains("Examples"), "{text}");
    }

    #[test]
    fn test_hidden_fields_are_acknowledged() {
        let map = codemap("pub struct P {\n    pub x: u8,\n    y: u8,\n}\n");
        let text = render(&map, "", true, Detail::Full);
        assert!(text.contains("{ pub x: u8, .. }"), "{text}");
        let text = render(&map, "", false, Detail::Full);
        assert!(text.contains("{ pub x: u8, y: u8 }"), "{text}");
    }

    #[test]
    fn test_less_detail_is_never_longer() {
        let map = codemap("use std::fmt;\npub struct P { pub x: u8 }\npub enum E { A, B }\n");
        let lengths: Vec<usize> = [Detail::Full, Detail::Shared, Detail::Index, Detail::Names]
            .into_iter()
            .map(|d| render(&map, "", true, d).len())
            .collect();
        assert!(lengths.windows(2).all(|w| w[0] >= w[1]), "{lengths:?}");
    }

    #[test]
    fn test_compact_tree() {
        let file = |path: &str, lines| {
            let path = PathBuf::from(path);
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            let extension = path.extension().map(|e| e.to_string_lossy().into_owned());
            FileNode::file(name, path, extension, 1, lines)
        };
        let mut inner = FileNode::directory("b", PathBuf::from("r/a/b"));
        inner.add_child(file("r/a/b/x.rs", Some(12)));
        inner.add_child(file("r/a/b/logo.png", None));
        let mut outer = FileNode::directory("a", PathBuf::from("r/a"));
        outer.add_child(inner);
        let mut root = FileNode::directory("r", PathBuf::from("r"));
        root.add_child(outer);
        root.add_child(file("r/README.md", Some(3)));

        let readme = PathBuf::from("r/README.md");
        let selected = HashSet::from([&readme]);
        assert_eq!(
            render_compact_tree(&root, &selected, None),
            "a/b/\n  x.rs 12\n  (1 .png)\nREADME.md 3 *\n"
        );
        assert_eq!(
            render_compact_tree(&root, &selected, Some(1)),
            "a/b/ (2 files)\nREADME.md 3 *\n"
        );
    }

    #[test]
    fn test_secondary_files() {
        for path in [
            "tests/a.rs",
            "pkg/x_test.go",
            "a/test_b.py",
            "ui/App.test.tsx",
            "app/tests.py",
            "src/http/tests.rs",
            "scripts/release.py",
        ] {
            assert!(is_secondary(Path::new(path)), "{path}");
        }
        for path in ["src/testing.rs", "src/latest.py", "contest/a.go"] {
            assert!(!is_secondary(Path::new(path)), "{path}");
        }
    }

    #[test]
    fn test_test_functions_are_listed_by_name() {
        let code = "#[test]\nfn test_a() {}\npub fn test_engine() -> Engine {}\n\
                    #[tokio::test]\nasync fn b() {}\n";
        let mut map = private_codemap(code);
        map.path = PathBuf::from("p/tests/a.rs");
        let text = render(&map, "p", false, Detail::Full);
        assert_eq!(
            text,
            "## tests/a.rs\n3 pub fn test_engine() -> Engine\ntests: test_a, b\n\n"
        );
    }

    #[test]
    fn test_private_declarations_leave_a_trace() {
        let mut map = codemap("use a::b::{self};\n");
        assert_eq!(render(&map, "", true, Detail::Full), "");
        map.hidden = 3;
        let text = render(&map, "", true, Detail::Full);
        assert_eq!(text, "## src/a.rs\nimports: a::b\n.. 3 private\n\n");
        map.path = PathBuf::from("tests/a.rs");
        assert_eq!(render(&map, "", true, Detail::Full), "");
    }

    #[test]
    fn test_long_text_is_cut() {
        let text = "é".repeat(MAX_TEXT);
        assert!(shorten(&text).len() <= MAX_TEXT + 4);
        assert!(shorten(&text).ends_with(" ..."));
        assert_eq!(shorten("short"), "short");
    }

    #[test]
    fn test_only_data_is_summarized() {
        let mut root = FileNode::directory("r", "r");
        for i in 0..9 {
            for extension in ["java", "json"] {
                let name = format!("f{i}.{extension}");
                let path = format!("r/{name}");
                root.add_child(FileNode::file(name, path, Some(extension.into()), 1, None));
            }
        }
        let tree = render_compact_tree(&root, &HashSet::new(), None);
        assert!(tree.contains("f8.java\n"), "{tree}");
        assert!(tree.ends_with("(9 .json)\n"), "{tree}");
    }

    #[test]
    fn test_index_names_everything_with_its_line() {
        let code = "pub struct A;\nimpl A {\n  pub fn new() {}\n  fn go() {}\n}\n\
                    fn helper() {}\nmod other;\n";
        let map = private_codemap(code);
        let index = render(&map, "", false, Detail::Index);
        assert_eq!(
            index,
            "## src/a.rs\nA:1 {new:3, go:4}\nprivate: go:4, helper:6\n\n"
        );
        let shared = render(&map, "", false, Detail::Shared);
        assert!(shared.ends_with("private: go:4, helper:6\n\n"), "{shared}");
        let full = render(&map, "", false, Detail::Full);
        assert!(
            full.contains("fn helper()") && !full.contains("mod other"),
            "{full}"
        );
    }

    #[test]
    fn test_names_tell_impls_from_declarations() {
        let code = "pub struct A;\nimpl A { pub fn new() {} }\nimpl B { pub fn b() {} }\n\
                    pub trait T {}\nimpl T for Arc<A> {}\nimpl T for f32 {}\n";
        let text = render(&codemap(code), "", true, Detail::Names);
        assert_eq!(text, "## src/a.rs\nA:1, T:4, impl B:3 {b:3}\n\n");
    }

    #[test]
    fn test_constants_of_tests_are_listed_by_name() {
        let mut map = codemap("pub const A: u8 = 1;\npub const B: u8 = 2;\n");
        map.path = PathBuf::from("tests/a.rs");
        let text = render(&map, "", true, Detail::Full);
        assert_eq!(text, "## tests/a.rs\nconstants: A, B\n\n");
        // A file asked for by its path is shown in full.
        let text = render(&map, "tests/a.rs", true, Detail::Full);
        assert!(text.starts_with("## tests/a.rs\n1 pub const A"), "{text}");
    }

    #[test]
    fn test_hashes_are_summarized_but_not_scripts() {
        let mut root = FileNode::directory("r", "r");
        for i in 0..9 {
            for name in [
                format!("09e2{i}"),
                format!("run-{}", ["a"; 9][..=i].concat()),
            ] {
                let path = format!("r/{name}");
                root.add_child(FileNode::file(name, path, None, 1, None));
            }
        }
        let tree = render_compact_tree(&root, &HashSet::new(), None);
        assert!(tree.contains("run-aaa\n"), "{tree}");
        assert!(tree.ends_with("(9 without extension)\n"), "{tree}");
    }

    #[test]
    fn test_internals_are_shown_by_default_and_reduced_first() {
        let code = "pub fn a() {}\npub(crate) fn b() {}\npub(super) fn c() {}\nfn d() {}\n";
        let map = private_codemap(code);
        let full = render(&map, "", false, Detail::Full);
        assert!(full.contains("4 fn d()") && !full.contains(".."), "{full}");
        let shared = render(&map, "", false, Detail::Shared);
        assert!(
            shared.contains("3 pub(super) fn c()\nprivate: d:4\n"),
            "{shared}"
        );
        let public = render(&map, "", true, Detail::Full);
        assert_eq!(public, "## src/a.rs\n1 pub fn a()\n.. 3 private\n\n");
        // Without anything shared, the private items stand for the file.
        let script = render(&private_codemap("fn main() {}\n"), "", false, Detail::Names);
        assert_eq!(script, "## src/a.rs\nprivate: main:1\n\n");
    }

    #[test]
    fn test_names_taken_from_the_project_are_shown() {
        let map =
            private_codemap("use std::fmt::Debug;\nuse crate::store::{Get, Put};\nfn a() {}\n");
        let text = render(&map, "", false, Detail::Full);
        assert!(
            text.contains("imports: crate::store {Get, Put}, std::fmt\n"),
            "{text}"
        );
    }

    #[test]
    fn test_copies_of_the_license_leave_a_cut_tree() {
        let mut root = FileNode::directory("r", "r");
        let mut package = FileNode::directory("p", "r/p");
        package.add_child(FileNode::file(
            "LICENSE-MIT",
            "r/p/LICENSE-MIT",
            None,
            1,
            None,
        ));
        package.add_child(FileNode::file(
            "a.rs",
            "r/p/a.rs",
            Some("rs".into()),
            1,
            None,
        ));
        root.add_child(package);
        root.add_child(FileNode::file("LICENSE", "r/LICENSE", None, 1, None));
        let none = HashSet::new();
        assert!(render_compact_tree(&root, &none, None).contains("LICENSE-MIT"));
        let cut = render_compact_tree(&root, &none, Some(5));
        assert!(cut.contains("a.rs") && cut.contains("LICENSE\n"), "{cut}");
        assert!(!cut.contains("LICENSE-MIT"), "{cut}");
    }

    #[test]
    fn test_index_leaves_nothing_out() {
        let code = "pub use crate::x::{Alpha, Beta};\n\
                    #[cfg(unix)] struct A;\n#[cfg(windows)] struct A;\n\
                    pub trait Store { type Key: Eq; fn load(&self); #[cfg(x)] fn put(&self) {} }\n\
                    impl Store for A {}\nimpl Store for Vec<u8> {}\n";
        let index = render(&private_codemap(code), "", false, Detail::Index);
        assert_eq!(
            index,
            "## src/a.rs\nStore:4 {Key, load, put}, impl Store for Vec<u8>:6, \
             exports: crate::x {Alpha, Beta}\nprivate: A:2 impl Store:5, A:3 impl Store:5\n\n"
        );
    }

    #[test]
    fn test_private_impls_are_named() {
        let code = "pub fn api() {}\nstruct Slot<T>(T);\nimpl Slot<u8> { pub fn special() {} }\n\
                    impl From<Slot<u8>> for String {}\n";
        let shared = render(&private_codemap(code), "", false, Detail::Shared);
        for item in [
            "Slot:2",
            "impl Slot:3 {special:3}",
            "impl From<Slot<u8>> for String",
        ] {
            assert!(shared.contains(item), "{item} in {shared}");
        }
    }

    #[test]
    fn test_names_count_what_is_private() {
        let code = "pub fn a() {}\nfn b() {}\nstruct C;\nimpl C { fn d() {} }\n";
        let names = render(&private_codemap(code), "", false, Detail::Names);
        assert_eq!(names, "## src/a.rs\na:1, +2 private\n\n");
        let code = "pub(crate) mod x;\nmod y;\nfn main() {}\n";
        let names = render(&private_codemap(code), "", false, Detail::Names);
        assert_eq!(names, "## src/a.rs\nprivate: main:3\n\n");
    }

    #[test]
    fn test_documented_tests_keep_their_line() {
        let code = "/// Why.\n#[test]\nfn a() {}\n#[test]\nfn b() {}\n";
        let options = ExtractOptions {
            include_docs: true,
            include_private: true,
            include_tests: false,
        };
        let map = extract_codemap(Path::new("tests/a.rs"), code, Language::Rust, &options);
        let full = render(&map, "", false, Detail::Full);
        assert_eq!(
            full,
            "## tests/a.rs\n3 #[test] fn a()\n    // Why.\ntests: b\n\n"
        );
        let index = render(&map, "", false, Detail::Index);
        assert_eq!(index, "## tests/a.rs\ntests: a, b\n\n");
    }

    #[test]
    fn test_member_names() {
        for (signature, name) in [
            ("fn get<K>(&self, k: K) -> V", Some("get")),
            ("#[cfg(x)] async fn run(&self) { ... }", Some("run")),
            ("const MAX: usize = 3", Some("MAX")),
            ("readonly id?: string", Some("id")),
            ("Read(p []byte) (int, error)", Some("Read")),
            ("io.Reader", Some("io.Reader")),
            ("[key: string]: T", None),
            ("\"content-type\": string", Some("\"content-type\"")),
            ("int | ~string", None),
            ("#[cfg(any(a, b = \"[x]\"))] fn f()", Some("f")),
            ("(a: number): void", None),
        ] {
            assert_eq!(member_name(signature), name, "{signature}");
        }
    }

    #[test]
    fn test_reexports_behind_attributes_and_for_the_crate() {
        let code = "#[cfg(feature = \"x\")]\npub use a::Foo;\npub(crate) use b::Bar;\n\
                    use c::Baz;\npub fn f() {}\n";
        let map = private_codemap(code);
        let full = render(&map, "", false, Detail::Full);
        assert_eq!(
            full,
            "## src/a.rs\nimports: c\n#[cfg(feature = \"x\")] pub use a::Foo\n\
             pub(crate) use b::Bar\n5 pub fn f()\n\n"
        );
        let public = render(&map, "", true, Detail::Full);
        assert!(
            public.contains("pub use a::Foo") && !public.contains("pub(crate)"),
            "{public}"
        );
        let names = render(&map, "", false, Detail::Names);
        assert_eq!(names, "## src/a.rs\nf:5, +2 re-exports\n\n");
    }

    #[test]
    fn test_names_from_the_project_are_never_cut() {
        let own: Vec<String> = (0..200).map(|i| format!("Name{i}")).collect();
        let foreign: Vec<String> = (0..200).map(|i| format!("use other{i}::X;\n")).collect();
        let code = format!(
            "{}use crate::a::{{{}}};\nfn f() {{}}\n",
            foreign.concat(),
            own.join(", ")
        );
        let text = render(&private_codemap(&code), "", false, Detail::Full);
        assert!(text.contains("imports: crate::a {Name0, "), "{text}");
        assert!(
            text.contains("Name199}, other0") && text.contains(" ..."),
            "{text}"
        );
    }
}
