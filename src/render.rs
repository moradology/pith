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
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use crate::codemap::{Codemap, Declaration, Field, Visibility};
use crate::filter::{is_blocklisted, Language};
use crate::tree::{FileNode, NodeKind};

/// How much of each codemap to render, from most to least.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub(crate) enum Detail {
    /// Everything that was extracted.
    #[default]
    Full,
    /// No imports or docs.
    Signatures,
    /// Top-level declarations only, without fields, variants or members.
    Outline,
    /// Names of top-level declarations on one line.
    Names,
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

/// A path as shown under the scan root, which is stated once per section.
pub(crate) fn relative<'a>(path: &'a Path, root: &Path) -> &'a Path {
    match path.strip_prefix(root) {
        Ok(relative) if !relative.as_os_str().is_empty() => relative,
        _ => path, // the root is this file
    }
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
    root: &Path,
    public_only: bool,
    detail: Detail,
) -> String {
    let path = relative(&codemap.path, root);
    let secondary = is_secondary_in(&codemap.path, root);
    let mut heading = path.display().to_string();
    // A list of names is known to be incomplete.
    let hidden = if public_only && detail != Detail::Names {
        codemap.private_count()
    } else {
        0
    };
    let declarations: Vec<&Declaration> = codemap
        .declarations
        .iter()
        .filter(|d| !public_only || d.is_public())
        .collect();

    // Re-exports are API, so they are kept wherever signatures are.
    let (exports, imports): (Vec<_>, Vec<_>) = codemap.imports.iter().partition(|i| {
        ["export", "module.exports", "pub "]
            .iter()
            .any(|p| i.statement.starts_with(p))
    });

    let mut output = String::new();
    if let Some(error) = &codemap.parse_error {
        output.push_str(&format!("! {}\n", error));
    }

    if detail == Detail::Names {
        let names = declaration_names(&declarations);
        if !names.is_empty() {
            output.push_str(&names.join(", "));
            output.push('\n');
        }
    } else {
        if detail == Detail::Full && !imports.is_empty() {
            let mut seen = HashSet::new();
            let sources: Vec<&str> = imports
                .iter()
                .map(|i| i.source.as_str())
                .filter(|s| !s.is_empty() && seen.insert(*s))
                .collect();
            if !sources.is_empty() {
                output.push_str(&format!("imports: {}\n", sources.join(", ")));
            }
        }
        for export in exports {
            output.push_str(&shorten(&export.statement));
            output.push('\n');
        }

        // Tests and fixture constants are looked up by name, if at all.
        let (tests, declarations): (Vec<_>, Vec<_>) = declarations
            .into_iter()
            .partition(|d| secondary && is_test_function(d));
        let (constants, declarations): (Vec<_>, Vec<_>) = declarations
            .into_iter()
            .partition(|d| secondary && is_plain_constant(d));
        let nothing = declarations.is_empty() && constants.is_empty() && tests.is_empty();
        if nothing && (hidden == 0 || secondary) {
            // Imports alone tell nothing about what a file offers.
            if !output.lines().any(|line| !line.starts_with("imports: ")) {
                return String::new();
            }
        }

        let rows = |detail| {
            let mut rows = Vec::new();
            for declaration in &declarations {
                let language = codemap.language;
                push_declaration(&mut rows, declaration, language, public_only, detail, 0);
            }
            rows
        };
        let shown = rows(detail);
        // A type without members must not look like one that has none.
        if detail == Detail::Outline && shown != rows(Detail::Signatures) {
            heading.push_str(" (members omitted)");
        }
        write_rows(&mut output, &shown);
        for (label, declarations) in [("constants", constants), ("tests", tests)] {
            if !declarations.is_empty() {
                let names: Vec<&str> = declarations.iter().map(|d| d.name()).collect();
                output.push_str(&shorten(&format!("{}: {}", label, names.join(", "))));
                output.push('\n');
            }
        }
    }

    // Without this, a file of internals would look like it does nothing.
    if hidden > 0 {
        output.push_str(&format!(".. {} private\n", hidden));
    }

    if output.is_empty() {
        return output;
    }
    format!("## {}\n{}\n", heading, output)
}

/// Names of what a file declares, each once.
fn declaration_names(declarations: &[&Declaration]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut names: Vec<String> = declarations
        .iter()
        .filter(|d| match d {
            Declaration::Impl { .. } => false,
            // Modules have files, and so headers, of their own.
            Declaration::Module { .. } => !d.children().is_empty(),
            _ => true,
        })
        .filter(|d| seen.insert(d.name()))
        .map(|d| d.name().to_string())
        .collect();

    // Methods for a type from elsewhere are not a declaration of that type, and
    // traits implemented for one only matter if there is nothing else.
    let has_names = !names.is_empty();
    names.extend(
        declarations
            .iter()
            .filter(|d| matches!(d, Declaration::Impl { .. }))
            .filter(|d| !has_names || !d.header().contains(" for "))
            .filter(|d| seen.insert(d.name()))
            .map(|d| format!("impl {}", d.name())),
    );
    names
}

/// Whether this is a value, rather than a function assigned to a name.
fn is_plain_constant(declaration: &Declaration) -> bool {
    matches!(declaration, Declaration::Const { doc: None, header, .. } if !header.contains("=>"))
}

/// Whether this is a test that takes no more explaining than its name.
fn is_test_function(declaration: &Declaration) -> bool {
    matches!(declaration, Declaration::Function { doc: None, name, .. }
        if name.starts_with("test_") || name.starts_with("Test"))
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
    public_only: bool,
    detail: Detail,
    depth: usize,
) {
    let indent = "  ".repeat(depth);
    let inner = "  ".repeat(depth + 1);
    let location = declaration.location();
    let mut text = format!("{}{}", indent, declaration.header());

    let mut nested: Vec<Row> = Vec::new();
    if detail < Detail::Outline {
        let docs = detail == Detail::Full;
        if docs {
            push_doc(&mut nested, declaration.doc(), &inner);
        }
        match declaration {
            Declaration::Struct {
                fields, implements, ..
            } => {
                push_implements(&mut nested, implements, &inner);
                push_fields(
                    &mut text,
                    &mut nested,
                    fields,
                    language,
                    public_only,
                    docs,
                    &inner,
                );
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

    // Modules only group declarations, so an outline still looks inside them.
    if detail < Detail::Outline || matches!(declaration, Declaration::Module { .. }) {
        for child in declaration.children() {
            if !public_only || child.is_public() {
                push_declaration(rows, child, language, public_only, detail, depth + 1);
            }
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

fn push_implements(rows: &mut Vec<Row>, implements: &[String], indent: &str) {
    if !implements.is_empty() {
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
    public_only: bool,
    docs: bool,
    indent: &str,
) {
    let visible: Vec<&Field> = fields
        .iter()
        .filter(|f| !public_only || f.visibility == Visibility::Public)
        .collect();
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
        Visibility::Private | Visibility::Protected => "",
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

    fn codemap(code: &str) -> Codemap {
        extract_codemap(
            Path::new("src/a.rs"),
            code,
            Language::Rust,
            &ExtractOptions::default(),
        )
    }

    #[test]
    fn test_empty_codemap_renders_nothing() {
        assert_eq!(
            render_codemap(&codemap(""), Path::new(""), true, Detail::Full),
            ""
        );
    }

    #[test]
    fn test_gutter_is_aligned() {
        let code = "pub fn a() {}\npub fn b() {\n    a();\n}\n";
        let text = render_codemap(&codemap(code), Path::new(""), true, Detail::Full);
        let rows: Vec<&str> = text.lines().skip(1).collect();
        assert!(rows[0].starts_with("1   pub fn a"), "{text}");
        assert!(rows[1].starts_with("2-4 pub fn b"), "{text}");
    }

    #[test]
    fn test_docs_show_their_first_paragraph() {
        let options = ExtractOptions {
            include_docs: true,
            include_private: false,
        };
        let code = "/// Does a.\n/// Quickly.\n///\n/// # Examples\n/// a();\npub fn a() {}\n";
        let map = extract_codemap(Path::new("a.rs"), code, Language::Rust, &options);
        let text = render_codemap(&map, Path::new(""), true, Detail::Full);
        assert!(text.contains("// Does a.\n"), "{text}");
        assert!(text.contains("// Quickly.\n"), "{text}");
        assert!(!text.contains("Examples"), "{text}");
    }

    #[test]
    fn test_hidden_fields_are_acknowledged() {
        let map = codemap("pub struct P {\n    pub x: u8,\n    y: u8,\n}\n");
        let text = render_codemap(&map, Path::new(""), true, Detail::Full);
        assert!(text.contains("{ pub x: u8, .. }"), "{text}");
        let text = render_codemap(&map, Path::new(""), false, Detail::Full);
        assert!(text.contains("{ pub x: u8, y: u8 }"), "{text}");
    }

    #[test]
    fn test_less_detail_is_never_longer() {
        let map = codemap("use std::fmt;\npub struct P { pub x: u8 }\npub enum E { A, B }\n");
        let lengths: Vec<usize> = [
            Detail::Full,
            Detail::Signatures,
            Detail::Outline,
            Detail::Names,
        ]
        .into_iter()
        .map(|d| render_codemap(&map, Path::new(""), true, d).len())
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
        let code = "pub fn test_a() {}\npub fn helper() {}\npub fn test_b() {}\n";
        let mut map = codemap(code);
        let text = render_codemap(&map, Path::new(""), true, Detail::Full);
        assert!(!text.contains("tests:"), "{text}");
        map.path = PathBuf::from("p/tests/a.rs");
        let text = render_codemap(&map, Path::new("p"), true, Detail::Full);
        assert_eq!(
            text,
            "## tests/a.rs\n2 pub fn helper()\ntests: test_a, test_b\n\n"
        );
    }

    #[test]
    fn test_private_declarations_leave_a_trace() {
        let mut map = codemap("use a::b;\n");
        assert_eq!(render_codemap(&map, Path::new(""), true, Detail::Full), "");
        map.hidden = 3;
        let text = render_codemap(&map, Path::new(""), true, Detail::Full);
        assert_eq!(text, "## src/a.rs\nimports: a\n.. 3 private\n\n");
        map.path = PathBuf::from("tests/a.rs");
        assert_eq!(render_codemap(&map, Path::new(""), true, Detail::Full), "");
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
    fn test_outline_says_that_members_are_missing() {
        let map = codemap("pub trait T { fn a(&self); }\n");
        let text = render_codemap(&map, Path::new(""), true, Detail::Outline);
        assert_eq!(text, "## src/a.rs (members omitted)\n1 pub trait T\n\n");
        let map = codemap("pub fn a() {}\n");
        let text = render_codemap(&map, Path::new(""), true, Detail::Outline);
        assert_eq!(text, "## src/a.rs\n1 pub fn a()\n\n");
    }

    #[test]
    fn test_names_tell_impls_from_declarations() {
        let code = "pub struct A;\nimpl A { pub fn new() {} }\nimpl B { pub fn b() {} }\n\
                    pub trait T {}\nimpl T for Arc<A> {}\nimpl T for f32 {}\n";
        let text = render_codemap(&codemap(code), Path::new(""), true, Detail::Names);
        assert_eq!(text, "## src/a.rs\nA, T, impl B\n\n");
    }

    #[test]
    fn test_constants_of_tests_are_listed_by_name() {
        let mut map = codemap("pub const A: u8 = 1;\npub const B: u8 = 2;\n");
        map.path = PathBuf::from("tests/a.rs");
        let text = render_codemap(&map, Path::new(""), true, Detail::Full);
        assert_eq!(text, "## tests/a.rs\nconstants: A, B\n\n");
        // A file asked for by its path is shown in full.
        let text = render_codemap(&map, Path::new("tests/a.rs"), true, Detail::Full);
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
}
