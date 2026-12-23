//! Fluent builder API for pith.
//!
//! Provides both function composition and builder-style APIs
//! for extracting codemaps from codebases.

use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use rayon::prelude::*;

use crate::codemap::{extract_codemap, Codemap, ExtractOptions};
use crate::errors::PithError;
use crate::filter::{
    detect_language, is_binary, is_blocklisted_path, should_process, FilterResult, Language,
    RejectReason,
};
use crate::output::{format_output, OutputOptions, SelectedFile};
use crate::select::{Selection, Selector};
use crate::tokens::{count_tokens_with_encoding, Encoding};
use crate::tree::{FileNode, RenderOptions};
use crate::walker::{build_tree_with_options, scan_tree, strip_dot, SkippedFile, WalkOptions};

/// Builder for extracting codemaps from a codebase.
///
/// # Examples
///
/// ```no_run
/// use pith::builder::Pith;
///
/// let result = Pith::new("./project")
///     .languages(&[pith::filter::Language::Rust])
///     .include_docs(true)
///     .build();
/// ```
pub struct Pith {
    root: PathBuf,
    languages: Option<Vec<Language>>,
    include_docs: bool,
    include_private: bool,
    include_tests: bool,
    select: Vec<String>,
    encoding: Encoding,
    walk_options: WalkOptions,
}

impl Pith {
    /// Create a new builder for the given root path.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            languages: None,
            include_docs: false,
            include_private: true,
            include_tests: false,
            select: Vec::new(),
            encoding: Encoding::default(),
            walk_options: WalkOptions::default(),
        }
    }

    /// Filter to specific languages only.
    ///
    /// TypeScript includes TSX and JavaScript includes JSX. An empty list
    /// means no filter.
    pub fn languages(mut self, langs: &[Language]) -> Self {
        self.languages = Some(langs.to_vec()).filter(|l| !l.is_empty());
        self
    }

    /// Include doc comments in extraction.
    pub fn include_docs(mut self, include: bool) -> Self {
        self.include_docs = include;
        self
    }

    /// Include private items (default: true, capture all).
    pub fn include_private(mut self, include: bool) -> Self {
        self.include_private = include;
        self
    }

    /// Include what only exists in test builds, as Rust `#[cfg(test)]` modules
    /// (default: false). Test files are always included.
    pub fn include_tests(mut self, include: bool) -> Self {
        self.include_tests = include;
        self
    }

    /// Include the full content of files matching any of these patterns.
    ///
    /// A pattern is a glob or the path of a file or directory, relative to the
    /// root or as displayed in the output. `*` does not match `/`; `**` and
    /// `{a,b}` are supported, and a leading `!` excludes. Any text file can be
    /// selected, except that lock files and the like have to be named exactly.
    pub fn select<S: Into<String>>(mut self, patterns: impl IntoIterator<Item = S>) -> Self {
        self.select = patterns.into_iter().map(Into::into).collect();
        self
    }

    /// Encoding used to count tokens.
    pub fn encoding(mut self, encoding: Encoding) -> Self {
        self.encoding = encoding;
        self
    }

    /// Include hidden files.
    pub fn include_hidden(mut self, include: bool) -> Self {
        self.walk_options.include_hidden = include;
        self
    }

    /// Set maximum directory depth.
    pub fn max_depth(mut self, depth: usize) -> Self {
        self.walk_options.max_depth = Some(depth);
        self
    }

    /// Count the lines of every file in the tree (default: true).
    ///
    /// Turn this off to avoid reading files that are not extracted.
    pub fn count_lines(mut self, count: bool) -> Self {
        self.walk_options.count_lines = count;
        self
    }

    /// Build and return extraction results.
    pub fn build(self) -> Result<PithResult, PithError> {
        let selector = Selector::new(&self.select)?;
        // Loading the tokenizer takes longer than scanning most projects.
        let encoding = self.encoding;
        rayon::spawn(move || {
            count_tokens_with_encoding("", encoding);
        });
        let scan = scan_tree(&self.root, &self.walk_options)?;
        let mut skipped = scan.skipped();
        let tree = scan.tree;

        // Files are loaded in parallel but kept in tree order.
        let files = tree.files();
        let selected = selector.select(&self.root, &files);
        let loaded: Vec<LoadedFile> = with_deep_stacks(|| {
            files
                .par_iter()
                .zip(&selected.files)
                .map(|(file, selection)| self.load_file(&file.path, *selection))
                .collect()
        });

        let unmatched_selects = selected
            .matches
            .into_iter()
            .filter(|(_, indices)| indices.iter().all(|&i| loaded[i].selected.is_none()))
            .map(|(pattern, _)| pattern)
            .collect();

        let mut codemaps = Vec::new();
        let mut selected_files = Vec::new();
        for (file, loaded) in files.into_iter().zip(loaded) {
            codemaps.extend(loaded.codemap);
            selected_files.extend(loaded.selected);
            skipped.extend(loaded.rejected.map(|reason| SkippedFile {
                path: file.path.clone(),
                reason,
            }));
        }

        Ok(PithResult {
            tree,
            codemaps,
            selected_files,
            skipped,
            unmatched_selects,
            public_only: !self.include_private,
            encoding: self.encoding,
        })
    }

    /// Extract codemaps only (no tree).
    pub fn extract(self) -> Result<Vec<Codemap>, PithError> {
        self.count_lines(false).build().map(|r| r.codemaps)
    }

    /// Build tree only (no codemaps).
    pub fn tree(self) -> Result<FileNode, PithError> {
        Ok(build_tree_with_options(&self.root, &self.walk_options)?)
    }

    /// Count the tokens of every text file, whatever its language.
    ///
    /// Lock files, binary files and files named `*.min.*` are left out, unless
    /// the root is such a file.
    pub fn count_tokens(self) -> Result<TokenCounts, PithError> {
        let options = WalkOptions {
            count_lines: false,
            ..self.walk_options
        };
        let scan = scan_tree(&self.root, &options)?;
        let skipped = scan.skipped();
        let tree = scan.tree;
        let count = |path: &Path| {
            read_text(path).map(|text| count_tokens_with_encoding(&text, self.encoding))
        };

        if tree.is_file() {
            let tokens = count(&tree.path).map_err(|reason| {
                let message = format!("cannot count tokens of {}: {reason}", tree.path.display());
                io::Error::new(io::ErrorKind::InvalidData, message)
            })?;
            return Ok(TokenCounts {
                files: vec![(tree.path, tokens)],
                skipped: Vec::new(),
            });
        }

        let counted: Vec<(PathBuf, Result<usize, RejectReason>)> = tree
            .files()
            .into_par_iter()
            .filter(|file| !is_blocklisted_path(&file.path))
            .map(|file| {
                let tokens = match should_process(&file.path, None) {
                    FilterResult::Reject(RejectReason::MinifiedContent) => {
                        Err(RejectReason::MinifiedContent)
                    }
                    _ => count(&file.path),
                };
                (file.path.clone(), tokens)
            })
            .collect();

        let mut counts = TokenCounts {
            files: Vec::new(),
            skipped,
        };
        for (path, tokens) in counted {
            match tokens {
                Ok(tokens) => counts.files.push((path, tokens)),
                Err(RejectReason::BinaryContent) => {}
                Err(reason) => counts.skipped.push(SkippedFile { path, reason }),
            }
        }
        Ok(counts)
    }

    /// Read a file and extract what the options ask for.
    fn load_file(&self, path: &Path, selection: Selection) -> LoadedFile {
        let mut loaded = LoadedFile::default();
        let language = detect_language(path).filter(|language| match &self.languages {
            Some(wanted) => wanted.iter().any(|w| w.includes(*language)),
            None => true,
        });
        let is_selected = match selection {
            Selection::None => false,
            Selection::Pattern => !is_blocklisted_path(path),
            Selection::Exact => true,
        };
        if language.is_none() && !is_selected {
            return loaded;
        }

        let text = match read_text(path) {
            Ok(text) => text,
            Err(reason) => {
                // A wildcard may well match images and the like.
                let expected = reason == RejectReason::BinaryContent
                    && language.is_none()
                    && selection != Selection::Exact;
                loaded.rejected = Some(reason).filter(|_| !expected);
                return loaded;
            }
        };

        if let Some(language) = language {
            match should_process(path, Some(text.as_bytes())) {
                FilterResult::Accept(_) => {
                    let options = ExtractOptions {
                        include_docs: self.include_docs,
                        include_private: self.include_private,
                        include_tests: self.include_tests,
                    };
                    loaded.codemap = Some(extract_codemap(path, &text, language, &options));
                }
                // An explicit selection overrides the heuristics.
                FilterResult::Reject(_) if is_selected => {}
                FilterResult::Reject(reason) => loaded.rejected = Some(reason),
            }
        }
        if is_selected {
            loaded.selected = Some(SelectedFile {
                path: path.to_path_buf(),
                lines: text.lines().count(),
                tokens: count_tokens_with_encoding(&text, self.encoding),
                content: text,
            });
        }
        loaded
    }
}

/// Run on threads whose stacks fit the recursion over deeply nested source,
/// such as a constant that is the sum of thousands of terms.
fn with_deep_stacks<R: Send>(run: impl FnOnce() -> R + Send) -> R {
    // Reserved, not committed, until used.
    const STACK_BYTES: usize = 64 * 1024 * 1024;

    match rayon::ThreadPoolBuilder::new()
        .stack_size(STACK_BYTES)
        .build()
    {
        Ok(pool) => pool.install(run),
        Err(_) => run(),
    }
}

#[derive(Default)]
struct LoadedFile {
    codemap: Option<Codemap>,
    selected: Option<SelectedFile>,
    /// Why the file is missing from the result although it was asked for.
    rejected: Option<RejectReason>,
}

/// Read a whole file as UTF-8 text.
fn read_text(path: &Path) -> Result<String, RejectReason> {
    /// Enough to recognise binary files without loading all of them.
    const PROBE_BYTES: u64 = 64 * 1024;

    let read = |bytes: &mut Vec<u8>| -> io::Result<bool> {
        let mut file = File::open(path)?;
        file.by_ref().take(PROBE_BYTES).read_to_end(bytes)?;
        if is_binary(bytes) {
            return Ok(false);
        }
        file.read_to_end(bytes)?;
        Ok(!is_binary(bytes))
    };

    let mut bytes = Vec::new();
    match read(&mut bytes) {
        Err(_) => Err(RejectReason::Unreadable),
        // UTF-16 text contains null bytes too, but starts with a byte order mark.
        Ok(false) if bytes.starts_with(&[0xFF, 0xFE]) || bytes.starts_with(&[0xFE, 0xFF]) => {
            Err(RejectReason::NotUtf8)
        }
        Ok(false) => Err(RejectReason::BinaryContent),
        Ok(true) => String::from_utf8(bytes).map_err(|_| RejectReason::NotUtf8),
    }
}

/// Tokens per file, in tree order.
#[derive(Debug, Clone)]
pub struct TokenCounts {
    /// Path as displayed in the tree, and token count.
    pub files: Vec<(PathBuf, usize)>,
    /// Files that could not be counted. Binary and lock files are not listed.
    pub skipped: Vec<SkippedFile>,
}

impl TokenCounts {
    /// Sum over all files.
    pub fn total(&self) -> usize {
        self.files.iter().map(|(_, tokens)| tokens).sum()
    }
}

/// Result of a pith extraction. All lists are in tree order.
#[derive(Debug)]
pub struct PithResult {
    /// File tree of the codebase.
    pub tree: FileNode,
    /// Extracted codemaps.
    pub codemaps: Vec<Codemap>,
    /// Files matching the [`Pith::select`] patterns, with their content.
    pub selected_files: Vec<SelectedFile>,
    /// Source or selected files that had to be left out.
    pub skipped: Vec<SkippedFile>,
    /// Patterns given to [`Pith::select`] that selected no file.
    pub unmatched_selects: Vec<String>,
    public_only: bool,
    encoding: Encoding,
}

impl PithResult {
    /// Get paths that have codemaps.
    pub fn codemap_paths(&self) -> impl Iterator<Item = &Path> {
        self.codemaps.iter().map(|c| c.path.as_path())
    }

    /// Get codemap for a specific path.
    pub fn codemap_for(&self, path: &Path) -> Option<&Codemap> {
        let path = strip_dot(path);
        self.codemaps.iter().find(|c| c.path == path)
    }

    /// Build render options with codemap markers.
    pub fn render_options(&self) -> RenderOptions<'_> {
        RenderOptions {
            has_codemap: self.codemaps.iter().map(|c| &c.path).collect(),
            selected: self.selected_files.iter().map(|f| &f.path).collect(),
            ..Default::default()
        }
    }

    /// Render the sections chosen in `options`.
    pub fn format(&self, options: &OutputOptions) -> String {
        format_output(
            Some(&self.tree),
            &self.codemaps,
            &self.selected_files,
            options,
            self.encoding,
        )
    }

    /// Tokens in the full text output: tree, codemaps, selected files and
    /// summary, as printed by `pith context`.
    ///
    /// Renders and tokenizes the output on every call.
    pub fn total_tokens(&self) -> usize {
        let options = OutputOptions {
            public_only: self.public_only,
            ..OutputOptions::full_context()
        };
        count_tokens_with_encoding(&self.format(&options), self.encoding)
    }
}

// ============================================================================
// Functional API
// ============================================================================

/// Extract codemaps from a path using functional composition.
///
/// # Examples
///
/// ```no_run
/// use pith::builder::extract_from_path;
/// use pith::codemap::ExtractOptions;
///
/// let codemaps = extract_from_path("./project", &ExtractOptions::default()).unwrap();
/// for codemap in codemaps {
///     println!("{}: {} declarations", codemap.path.display(), codemap.declarations.len());
/// }
/// ```
pub fn extract_from_path(
    root: impl AsRef<Path>,
    options: &ExtractOptions,
) -> Result<Vec<Codemap>, PithError> {
    extract_languages(root, &[], options)
}

/// Extract codemaps for specific languages, or for all if none are given.
pub fn extract_languages(
    root: impl AsRef<Path>,
    languages: &[Language],
    options: &ExtractOptions,
) -> Result<Vec<Codemap>, PithError> {
    Pith::new(root.as_ref())
        .languages(languages)
        .include_docs(options.include_docs)
        .include_private(options.include_private)
        .include_tests(options.include_tests)
        .extract()
}

/// Build a file tree from a path.
pub fn tree_from_path(root: impl AsRef<Path>) -> Result<FileNode, PithError> {
    Pith::new(root.as_ref()).tree()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    fn create_test_project() -> TempDir {
        let dir = TempDir::new().unwrap();

        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(
            dir.path().join("src/main.rs"),
            r#"
pub fn main() {
    println!("Hello");
}
"#,
        )
        .unwrap();

        fs::write(
            dir.path().join("src/lib.rs"),
            r"
pub struct Config {
    pub name: String,
}

pub fn process(config: &Config) -> String {
    config.name.clone()
}
",
        )
        .unwrap();

        dir
    }

    #[test]
    fn test_pith_builder() {
        let dir = create_test_project();

        let result = Pith::new(dir.path())
            .languages(&[Language::Rust])
            .build()
            .unwrap();

        assert!(result.tree.is_directory());
        assert!(!result.codemaps.is_empty());
    }

    #[test]
    fn test_extract_only() {
        let dir = create_test_project();

        let codemaps = Pith::new(dir.path()).extract().unwrap();

        assert!(!codemaps.is_empty());
    }

    #[test]
    fn test_tree_only() {
        let dir = create_test_project();

        let tree = Pith::new(dir.path()).tree().unwrap();

        assert!(tree.is_directory());
        assert!(tree.file_count() >= 2);
    }

    #[test]
    fn test_tree_include_hidden() {
        let dir = TempDir::new().unwrap();

        fs::write(dir.path().join("visible.rs"), "fn visible() {}\n").unwrap();
        fs::write(dir.path().join(".hidden.rs"), "fn hidden() {}\n").unwrap();

        let tree = Pith::new(dir.path()).tree().unwrap();
        let rendered =
            crate::tree::render_tree(&tree, &crate::tree::RenderOptions::with_metadata());
        assert!(rendered.contains("visible.rs"));
        assert!(!rendered.contains(".hidden.rs"));

        let tree = Pith::new(dir.path()).include_hidden(true).tree().unwrap();
        let rendered =
            crate::tree::render_tree(&tree, &crate::tree::RenderOptions::with_metadata());
        assert!(rendered.contains(".hidden.rs"));
    }

    #[test]
    fn test_tree_max_depth() {
        let dir = TempDir::new().unwrap();

        fs::create_dir_all(dir.path().join("a/b/c")).unwrap();
        fs::write(dir.path().join("a/b/c/deep.rs"), "").unwrap();
        fs::write(dir.path().join("a/shallow.rs"), "").unwrap();

        // Depth semantics come from `ignore::WalkBuilder`: root is depth 0.
        // So `max_depth=2` includes files one directory below root.
        let tree = Pith::new(dir.path()).max_depth(2).tree().unwrap();
        let rendered =
            crate::tree::render_tree(&tree, &crate::tree::RenderOptions::with_metadata());

        assert!(rendered.contains("a/"));
        assert!(rendered.contains("shallow.rs"));
        assert!(!rendered.contains("deep.rs"));
    }

    #[test]
    fn test_functional_api() {
        let dir = create_test_project();

        let codemaps = extract_from_path(dir.path(), &ExtractOptions::default()).unwrap();
        assert!(!codemaps.is_empty());

        let tree = tree_from_path(dir.path()).unwrap();
        assert!(tree.is_directory());
    }

    #[test]
    fn test_language_filter() {
        let dir = TempDir::new().unwrap();

        fs::write(dir.path().join("main.rs"), "fn main() {}").unwrap();
        fs::write(dir.path().join("index.ts"), "export function foo() {}").unwrap();

        let rust_only =
            extract_languages(dir.path(), &[Language::Rust], &ExtractOptions::default()).unwrap();

        assert_eq!(rust_only.len(), 1);
        assert!(rust_only[0].path.ends_with("main.rs"));
    }

    fn write(dir: &TempDir, path: &str, content: impl AsRef<[u8]>) {
        let path = dir.path().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    fn relative<'a>(dir: &TempDir, paths: impl Iterator<Item = &'a Path>) -> Vec<&'a str> {
        paths
            .map(|p| p.strip_prefix(dir.path()).unwrap().to_str().unwrap())
            .collect()
    }

    #[test]
    fn test_multibyte_character_across_any_read_boundary() {
        let dir = TempDir::new().unwrap();
        for boundary in [1024, 64 * 1024] {
            let name = format!("at{boundary}.rs");
            let padding = "x".repeat(boundary - 4);
            write(
                &dir,
                &name,
                format!("// {padding}\u{e9}\npub fn f() {{}}\n"),
            );
        }

        assert_eq!(Pith::new(dir.path()).extract().unwrap().len(), 2);
        let counts = Pith::new(dir.path()).count_tokens().unwrap();
        assert_eq!(counts.files.len(), 2);
        assert!(counts.skipped.is_empty());
    }

    #[test]
    fn test_codemaps_follow_tree_order() {
        let dir = TempDir::new().unwrap();
        for name in ["z.py", "B.py", "a.py", "sub/b.py", "Alpha/z.py"] {
            write(&dir, name, "def f(): pass\n");
        }
        let result = Pith::new(dir.path()).select(["**"]).build().unwrap();
        let expected = ["Alpha/z.py", "sub/b.py", "a.py", "B.py", "z.py"];
        assert_eq!(relative(&dir, result.codemap_paths()), expected);
        let selected = result.selected_files.iter().map(|f| f.path.as_path());
        assert_eq!(relative(&dir, selected), expected);
    }

    #[test]
    fn test_select_overrides_heuristics_but_not_binary() {
        let dir = TempDir::new().unwrap();
        write(
            &dir,
            "gen.go",
            "// Code generated by x. DO NOT EDIT.\npackage a\n",
        );
        write(&dir, "lib.min.js", "function a(){}");
        write(&dir, "Cargo.toml", "[package]\n");
        write(&dir, "Dockerfile", "FROM scratch\n");
        write(&dir, "Cargo.lock", "x\n");
        write(&dir, "blob.dat", b"\0\x01");
        let build = |patterns: &[&str]| {
            let result = Pith::new(dir.path())
                .select(patterns.iter().copied())
                .build()
                .unwrap();
            assert!(result.codemaps.is_empty());
            result
        };

        let result = build(&["**"]);
        assert_eq!(
            relative(&dir, result.selected_files.iter().map(|f| f.path.as_path())),
            ["Cargo.toml", "Dockerfile", "gen.go", "lib.min.js"]
        );
        assert!(result.skipped.is_empty());

        // Naming a blocklisted file selects it; a binary file is reported.
        let result = build(&["Cargo.lock", "blob.dat", "*.rs"]);
        assert_eq!(result.selected_files.len(), 1);
        assert_eq!(result.unmatched_selects, ["blob.dat", "*.rs"]);
        let reasons: Vec<_> = result
            .skipped
            .iter()
            .map(|s| (s.path.file_name().unwrap().to_str().unwrap(), &s.reason))
            .collect();
        assert_eq!(
            reasons,
            [
                ("blob.dat", &RejectReason::BinaryContent),
                ("gen.go", &RejectReason::GeneratedFile),
                ("lib.min.js", &RejectReason::MinifiedContent),
            ]
        );
    }

    #[test]
    fn test_text_that_is_not_utf8_is_reported() {
        let dir = TempDir::new().unwrap();
        write(&dir, "latin.py", b"# caf\xe9\n");
        write(&dir, "utf16.ts", b"\xff\xfea\0\n\0");
        write(&dir, "video.ts", b"G\0\0");

        let skipped = Pith::new(dir.path()).build().unwrap().skipped;
        let reasons: Vec<_> = skipped.iter().map(|s| &s.reason).collect();
        assert_eq!(
            reasons,
            [
                &RejectReason::NotUtf8,
                &RejectReason::NotUtf8,
                &RejectReason::BinaryContent
            ]
        );
    }

    #[test]
    fn test_typescript_filter_includes_tsx() {
        let dir = TempDir::new().unwrap();
        for name in ["a.ts", "b.tsx", "c.js", "d.jsx"] {
            write(&dir, name, "export function f() {}\n");
        }
        let names = |language| {
            let options = ExtractOptions::default();
            let codemaps = extract_languages(dir.path(), &[language], &options).unwrap();
            codemaps
                .iter()
                .map(|c| c.path.file_name().unwrap().to_str().unwrap().to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(names(Language::TypeScript), ["a.ts", "b.tsx"]);
        assert_eq!(names(Language::JavaScript), ["c.js", "d.jsx"]);
        assert_eq!(names(Language::Tsx), ["b.tsx"]);
    }

    #[test]
    fn test_total_tokens_matches_the_reported_total() {
        let dir = create_test_project();
        for include_private in [false, true] {
            let result = Pith::new(dir.path())
                .include_private(include_private)
                .select(["src/main.rs"])
                .build()
                .unwrap();
            let output = result.format(&OutputOptions {
                public_only: !include_private,
                ..OutputOptions::full_context()
            });
            let total = crate::tree::format_number(result.total_tokens());
            assert!(output.contains(&format!("Total: {total} tokens")));
        }
    }

    #[test]
    fn test_root_errors_are_specific() {
        let missing = Pith::new("/nonexistent/path").build();
        assert!(matches!(missing, Err(PithError::PathNotFound(_))));
        let missing = Pith::new("/nonexistent/path").tree();
        assert!(matches!(missing, Err(PithError::PathNotFound(_))));
    }
}
