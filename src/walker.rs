//! Directory traversal with gitignore support.
//!
//! Uses the `ignore` crate to walk directories while respecting
//! .gitignore, .git/info/exclude, global gitignore, and .pithignore.

use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};

use ignore::WalkBuilder;
use rayon::prelude::*;
use thiserror::Error;

use crate::filter::{is_binary, RejectReason};
use crate::tree::FileNode;

/// Ignore file specific to pith, honoured at any level and before .gitignore.
const PITHIGNORE: &str = ".pithignore";

/// Version control internals, never listed even with hidden files included.
const VCS_DIRS: &[&str] = &[".git", ".hg", ".svn", ".jj"];

/// Count lines without loading the file. `None` if it is binary or unreadable.
fn count_lines(path: &Path) -> Option<usize> {
    let mut file = File::open(path).ok()?;
    let mut buffer = vec![0; 64 * 1024];
    let mut newlines = 0;
    let mut last = b'\n';
    loop {
        let n = match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return None,
        };
        let chunk = &buffer[..n];
        if is_binary(chunk) {
            return None;
        }
        newlines += bytecount::count(chunk, b'\n');
        last = chunk[n - 1];
    }
    Some(newlines + usize::from(last != b'\n'))
}

/// Errors that can occur during directory walking.
#[derive(Debug, Error)]
pub enum WalkError {
    #[error("path not found: {path}")]
    NotFound { path: PathBuf },

    #[error("not a directory: {path}")]
    NotADirectory { path: PathBuf },

    #[error("permission denied: {path}")]
    PermissionDenied { path: PathBuf },

    #[error("IO error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("symlink loop detected: {path}")]
    SymlinkLoop { path: PathBuf },
}

impl WalkError {
    fn from_io(path: &Path, source: std::io::Error) -> Self {
        let path = path.to_path_buf();
        match source.kind() {
            ErrorKind::NotFound | ErrorKind::NotADirectory => WalkError::NotFound { path },
            ErrorKind::PermissionDenied => WalkError::PermissionDenied { path },
            _ => WalkError::Io { path, source },
        }
    }

    /// Convert an error of the `ignore` crate, which nests the I/O error in
    /// layers of context. Bad patterns in ignore files yield `None`.
    fn from_ignore(error: ignore::Error, path: &Path) -> Option<Self> {
        match error {
            ignore::Error::WithPath { path, err } => Self::from_ignore(*err, &strip_dot(&path)),
            ignore::Error::WithDepth { err, .. } | ignore::Error::WithLineNumber { err, .. } => {
                Self::from_ignore(*err, path)
            }
            ignore::Error::Loop { child, .. } => Some(WalkError::SymlinkLoop {
                path: strip_dot(&child),
            }),
            ignore::Error::Io(source) => Some(Self::from_io(path, source)),
            _ => None,
        }
    }

    /// The path that could not be walked.
    pub fn path(&self) -> &Path {
        match self {
            WalkError::NotFound { path }
            | WalkError::NotADirectory { path }
            | WalkError::PermissionDenied { path }
            | WalkError::Io { path, .. }
            | WalkError::SymlinkLoop { path } => path,
        }
    }
}

/// The form in which pith reports a path: as given, minus a leading `./`.
pub(crate) fn strip_dot(path: &Path) -> PathBuf {
    match path.strip_prefix(".") {
        Ok(rest) if !rest.as_os_str().is_empty() => rest.to_path_buf(),
        Ok(_) => PathBuf::from("."),
        Err(_) => path.to_path_buf(),
    }
}

/// Options for directory walking.
#[derive(Debug, Clone)]
pub struct WalkOptions {
    /// Maximum depth to recurse (None = unlimited).
    pub max_depth: Option<usize>,
    /// Follow symbolic links.
    pub follow_symlinks: bool,
    /// Include hidden files and directories.
    pub include_hidden: bool,
    /// Respect .gitignore patterns.
    pub respect_gitignore: bool,
    /// Additional ignore files. Their patterns are relative to the scan root
    /// and yield to every other source, such as .gitignore.
    pub custom_ignores: Vec<PathBuf>,
    /// Count lines when building a tree, which reads every file.
    pub count_lines: bool,
}

impl Default for WalkOptions {
    fn default() -> Self {
        Self {
            max_depth: None,
            follow_symlinks: false,
            include_hidden: false,
            respect_gitignore: true,
            custom_ignores: Vec::new(),
            count_lines: true,
        }
    }
}

impl WalkOptions {
    /// Create options that include hidden files.
    pub fn with_hidden() -> Self {
        Self {
            include_hidden: true,
            ..Default::default()
        }
    }

    /// Set maximum depth.
    pub fn max_depth(mut self, depth: usize) -> Self {
        self.max_depth = Some(depth);
        self
    }
}

/// Entry from directory walk.
#[derive(Debug, Clone)]
pub struct WalkEntry {
    /// Path to the entry: the scan path plus the path below it, without a
    /// leading `./`.
    pub path: PathBuf,
    /// Depth from root (root = 0).
    pub depth: usize,
    /// Whether this is a regular file.
    pub is_file: bool,
    /// Whether this is a symbolic link that was not followed.
    pub is_symlink: bool,
    /// File size in bytes (only for files).
    pub size: Option<u64>,
}

/// Walk a directory tree, yielding entries.
///
/// Respects .gitignore and .pithignore patterns automatically.
///
/// # Examples
///
/// ```no_run
/// use pith::walker::walk;
/// use std::path::Path;
///
/// for entry in walk(Path::new(".")).flatten() {
///     println!("{}", entry.path.display());
/// }
/// ```
pub fn walk(root: &Path) -> impl Iterator<Item = Result<WalkEntry, WalkError>> {
    walk_with_options(root, &WalkOptions::default())
}

/// Walk a directory tree with custom options.
///
/// If the root itself cannot be read, the only item is an error.
pub fn walk_with_options(
    root: &Path,
    options: &WalkOptions,
) -> impl Iterator<Item = Result<WalkEntry, WalkError>> {
    let (error, walker) = match check_root(root) {
        Ok(_) => (None, Some(build_walker(root, options))),
        Err(e) => (Some(Err(e)), None),
    };
    let root = root.to_path_buf();

    error
        .into_iter()
        .chain(walker.into_iter().flatten().filter_map(move |result| {
            let entry = match result {
                Ok(entry) => entry,
                Err(e) => return WalkError::from_ignore(e, &root).map(Err),
            };
            // The root is followed even if it is a symlink.
            let file_type = if entry.depth() == 0 {
                entry.path().metadata().ok().map(|m| m.file_type())
            } else {
                entry.file_type()
            };
            let is_file = file_type.is_some_and(|ft| ft.is_file());
            let is_symlink = file_type.is_some_and(|ft| ft.is_symlink());
            let is_dir = file_type.is_some_and(|ft| ft.is_dir());
            if !is_file && !is_symlink && !is_dir {
                return None; // sockets, pipes and devices
            }

            Some(Ok(WalkEntry {
                path: strip_dot(entry.path()),
                depth: entry.depth(),
                is_file,
                is_symlink,
                size: if is_file {
                    entry.path().metadata().ok().map(|m| m.len())
                } else {
                    None
                },
            }))
        }))
}

/// Fail early if the scan root is missing or unreadable.
fn check_root(root: &Path) -> Result<fs::Metadata, WalkError> {
    let to_error = |e| WalkError::from_io(root, e);
    let metadata = root.metadata().map_err(to_error)?;
    if metadata.is_dir() {
        root.read_dir().map_err(to_error)?;
    } else if metadata.is_file() {
        File::open(root).map_err(to_error)?;
    } else {
        return Err(WalkError::NotADirectory {
            path: root.to_path_buf(),
        });
    }
    Ok(metadata)
}

fn build_walker(root: &Path, options: &WalkOptions) -> ignore::Walk {
    let mut builder = WalkBuilder::new(root);
    builder
        .hidden(!options.include_hidden)
        .git_ignore(options.respect_gitignore)
        .git_global(options.respect_gitignore)
        .git_exclude(options.respect_gitignore)
        .follow_links(options.follow_symlinks)
        .max_depth(options.max_depth)
        .add_custom_ignore_filename(PITHIGNORE)
        .filter_entry(|entry| {
            entry.depth() == 0 || !VCS_DIRS.iter().any(|dir| entry.file_name() == *dir)
        });

    if let Ok(absolute) = root.canonicalize() {
        // Without a repository, .gitignore files still apply. Inside one, keep
        // requiring it, so that they stop at its boundary.
        let in_repository = absolute
            .ancestors()
            .any(|dir| dir.join(".git").exists() || dir.join(".jj").exists());
        builder.require_git(in_repository);
    }
    // Anchors the patterns of the global and custom ignore files.
    builder.current_dir(root);
    for ignore_file in &options.custom_ignores {
        builder.add_ignore(ignore_file);
    }

    builder.build()
}

/// Build a complete file tree from a directory.
///
/// This loads the entire tree into memory. For large directories,
/// prefer using `walk()` with streaming processing. Entries below the root
/// that cannot be read are left out; use [`scan_tree`] to learn about them.
///
/// # Examples
///
/// ```no_run
/// use pith::walker::build_tree;
/// use std::path::Path;
///
/// let tree = build_tree(Path::new("./project")).unwrap();
/// println!("Files: {}", tree.file_count());
/// ```
pub fn build_tree(root: &Path) -> Result<FileNode, WalkError> {
    build_tree_with_options(root, &WalkOptions::default())
}

/// Build a complete file tree with custom options.
pub fn build_tree_with_options(root: &Path, options: &WalkOptions) -> Result<FileNode, WalkError> {
    scan_tree(root, options).map(|scan| scan.tree)
}

/// A file tree, and what is missing from it.
#[derive(Debug)]
pub struct TreeScan {
    /// The sorted tree.
    pub tree: FileNode,
    /// Errors for entries below the root, such as unreadable directories.
    pub errors: Vec<WalkError>,
}

impl TreeScan {
    /// The errors as skipped paths.
    pub fn skipped(&self) -> Vec<SkippedFile> {
        self.errors
            .iter()
            .map(|e| SkippedFile {
                path: e.path().to_path_buf(),
                reason: RejectReason::Unreadable,
            })
            .collect()
    }
}

/// A file or directory left out of a result, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedFile {
    /// Path as displayed in the tree.
    pub path: PathBuf,
    /// Reason it was left out.
    pub reason: RejectReason,
}

/// Build a complete file tree and report entries that could not be read.
pub fn scan_tree(root: &Path, options: &WalkOptions) -> Result<TreeScan, WalkError> {
    let is_file = check_root(root)?.is_file();

    let mut entries = Vec::new();
    let mut errors = Vec::new();
    for result in walk_with_options(root, options) {
        match result {
            // A root directory is created below; a root file is the only entry.
            Ok(entry) if entry.depth > 0 || is_file => entries.push(entry),
            Ok(_) => {}
            Err(e) => errors.push(e),
        }
    }
    let nodes: Vec<(usize, FileNode)> = entries
        .into_par_iter()
        .map(|entry| (entry.depth, entry_node(entry, options.count_lines)))
        .collect();

    // Entries arrive in depth-first order, so the open directories form a stack.
    let mut open = if is_file {
        Vec::new()
    } else {
        let path = strip_dot(root);
        vec![FileNode::directory(node_name(&path), path)]
    };
    for (depth, node) in nodes {
        close_directories(&mut open, depth);
        open.push(node);
    }
    close_directories(&mut open, 1);

    let mut tree = open.pop().ok_or_else(|| WalkError::NotFound {
        path: root.to_path_buf(),
    })?;
    tree.sort_children();
    Ok(TreeScan { tree, errors })
}

/// Move nodes beyond the first `depth` into their parents.
fn close_directories(open: &mut Vec<FileNode>, depth: usize) {
    while open.len() > depth.max(1) {
        if let Some(node) = open.pop() {
            if let Some(parent) = open.last_mut() {
                parent.add_child(node);
            }
        }
    }
}

fn node_name(path: &Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}

fn entry_node(entry: WalkEntry, with_lines: bool) -> FileNode {
    let name = node_name(&entry.path);
    if entry.is_symlink {
        let target = fs::read_link(&entry.path).ok();
        return FileNode::symlink(name, entry.path, target);
    }
    if !entry.is_file {
        return FileNode::directory(name, entry.path);
    }

    let extension = entry
        .path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_lowercase());
    let lines = if with_lines {
        count_lines(&entry.path)
    } else {
        None
    };
    FileNode::file(name, entry.path, extension, entry.size.unwrap_or(0), lines)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    fn create_test_dir() -> TempDir {
        let dir = TempDir::new().unwrap();

        // Create structure
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(dir.path().join("src/main.rs"), "fn main() {}").unwrap();
        fs::write(dir.path().join("src/lib.rs"), "pub fn hello() {}").unwrap();
        fs::write(dir.path().join("Cargo.toml"), "[package]").unwrap();

        dir
    }

    #[test]
    fn test_walk_basic() {
        let dir = create_test_dir();

        let entries: Vec<_> = walk(dir.path()).filter_map(|r| r.ok()).collect();

        // Should have root, src dir, and 3 files
        assert!(entries.len() >= 4);

        // Check we got the expected files
        let paths: Vec<_> = entries.iter().map(|e| e.path.clone()).collect();
        assert!(paths.iter().any(|p| p.ends_with("main.rs")));
        assert!(paths.iter().any(|p| p.ends_with("lib.rs")));
        assert!(paths.iter().any(|p| p.ends_with("Cargo.toml")));
    }

    #[test]
    fn test_walk_nonexistent() {
        let result: Vec<_> = walk(Path::new("/nonexistent/path")).collect();
        assert_eq!(result.len(), 1);
        assert!(matches!(result[0], Err(WalkError::NotFound { .. })));
    }

    #[test]
    fn test_walk_respects_gitignore() {
        let dir = TempDir::new().unwrap();

        // Initialize git repo (ignore crate needs this to respect .gitignore)
        fs::create_dir(dir.path().join(".git")).unwrap();

        // Create files
        fs::write(dir.path().join("visible.rs"), "// visible").unwrap();
        fs::write(dir.path().join("hidden.log"), "// hidden").unwrap();
        fs::write(dir.path().join(".gitignore"), "*.log").unwrap();

        let entries: Vec<_> = walk(dir.path()).filter_map(|r| r.ok()).collect();
        let paths: Vec<_> = entries.iter().map(|e| &e.path).collect();

        assert!(paths.iter().any(|p| p.ends_with("visible.rs")));
        assert!(!paths.iter().any(|p| p.ends_with("hidden.log")));
    }

    #[test]
    fn test_walk_respects_pithignore() {
        let dir = TempDir::new().unwrap();

        // Create files
        fs::write(dir.path().join("keep.rs"), "// keep").unwrap();
        fs::write(dir.path().join("skip.rs"), "// skip").unwrap();
        fs::write(dir.path().join(".pithignore"), "skip.rs").unwrap();

        let entries: Vec<_> = walk(dir.path()).filter_map(|r| r.ok()).collect();
        let paths: Vec<_> = entries.iter().map(|e| &e.path).collect();

        assert!(paths.iter().any(|p| p.ends_with("keep.rs")));
        assert!(!paths.iter().any(|p| p.ends_with("skip.rs")));
    }

    #[test]
    fn test_walk_hidden_files() {
        let dir = TempDir::new().unwrap();

        fs::write(dir.path().join("visible.rs"), "// visible").unwrap();
        fs::write(dir.path().join(".hidden.rs"), "// hidden").unwrap();

        // Default: exclude hidden
        let entries: Vec<_> = walk(dir.path()).filter_map(|r| r.ok()).collect();
        let paths: Vec<_> = entries.iter().map(|e| &e.path).collect();
        assert!(!paths.iter().any(|p| p.ends_with(".hidden.rs")));

        // With hidden
        let entries: Vec<_> = walk_with_options(dir.path(), &WalkOptions::with_hidden())
            .filter_map(|r| r.ok())
            .collect();
        let paths: Vec<_> = entries.iter().map(|e| &e.path).collect();
        assert!(paths.iter().any(|p| p.ends_with(".hidden.rs")));
    }

    #[test]
    fn test_build_tree() {
        let dir = create_test_dir();

        let tree = build_tree(dir.path()).unwrap();

        assert!(tree.is_directory());
        assert_eq!(tree.file_count(), 3);
        assert!(tree.directory_count() >= 2); // root + src
    }

    #[test]
    fn test_build_tree_sorted() {
        let dir = TempDir::new().unwrap();

        // Create in non-alphabetical order
        fs::write(dir.path().join("z.rs"), "").unwrap();
        fs::create_dir(dir.path().join("a_dir")).unwrap();
        fs::write(dir.path().join("a.rs"), "").unwrap();

        let tree = build_tree(dir.path()).unwrap();

        // Directory should come first
        assert!(tree.children()[0].is_directory());
        assert_eq!(tree.children()[0].name, "a_dir");
        // Then files alphabetically
        assert_eq!(tree.children()[1].name, "a.rs");
        assert_eq!(tree.children()[2].name, "z.rs");
    }

    #[test]
    fn test_walk_max_depth() {
        let dir = TempDir::new().unwrap();

        fs::create_dir_all(dir.path().join("a/b/c")).unwrap();
        fs::write(dir.path().join("a/b/c/deep.rs"), "").unwrap();
        fs::write(dir.path().join("a/shallow.rs"), "").unwrap();

        let options = WalkOptions::default().max_depth(2);
        let entries: Vec<_> = walk_with_options(dir.path(), &options)
            .filter_map(|r| r.ok())
            .collect();

        let paths: Vec<_> = entries.iter().map(|e| &e.path).collect();
        assert!(paths.iter().any(|p| p.ends_with("shallow.rs")));
        assert!(!paths.iter().any(|p| p.ends_with("deep.rs")));
    }

    /// Paths of all entries below `root`, relative to it, sorted.
    fn listing(root: &Path, options: &WalkOptions) -> Vec<String> {
        let shown_root = strip_dot(root);
        let mut paths: Vec<String> = walk_with_options(root, options)
            .map(|r| r.unwrap())
            .filter(|e| e.depth > 0)
            .map(|e| {
                let relative = e.path.strip_prefix(&shown_root).unwrap();
                relative.to_string_lossy().into_owned()
            })
            .collect();
        paths.sort();
        paths
    }

    fn write(root: &Path, path: &str, content: &str) {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    #[test]
    fn test_strip_dot() {
        for (given, shown) in [
            (".", "."),
            ("./", "."),
            ("./a/b", "a/b"),
            ("./../a", "../a"),
            ("..", ".."),
            ("a", "a"),
            (".a", ".a"),
            ("/a/./b", "/a/./b"),
        ] {
            assert_eq!(strip_dot(Path::new(given)), Path::new(shown), "{given}");
        }
    }

    #[test]
    fn test_gitignore_applies_without_a_repository() {
        let dir = TempDir::new().unwrap();
        write(dir.path(), ".gitignore", "node_modules/\nsecret.py\n");
        write(dir.path(), "node_modules/x/index.js", "");
        write(dir.path(), "secret.py", "");
        write(dir.path(), "a.py", "");

        assert_eq!(listing(dir.path(), &WalkOptions::default()), ["a.py"]);
    }

    #[test]
    fn test_gitignore_stops_at_the_repository_boundary() {
        let dir = TempDir::new().unwrap();
        write(dir.path(), ".gitignore", "*\n");
        write(dir.path(), "project/.git/HEAD", "");
        write(dir.path(), "project/a.py", "");

        let project = dir.path().join("project");
        assert_eq!(listing(&project, &WalkOptions::default()), ["a.py"]);
    }

    #[test]
    fn test_pithignore_is_anchored_to_its_directory() {
        // The root is a path while the process runs elsewhere.
        let dir = TempDir::new().unwrap();
        write(dir.path(), ".pithignore", "/build\n/pkg/a.py\n");
        write(dir.path(), "build/b.rs", "");
        write(dir.path(), "tools/build/tb.rs", "");
        write(dir.path(), "pkg/.pithignore", "gen/\n");
        write(dir.path(), "pkg/gen/g.py", "");
        write(dir.path(), "pkg/a.py", "");
        write(dir.path(), "pkg/b.py", "");
        write(dir.path(), "gen/kept.py", "");

        assert_eq!(
            listing(dir.path(), &WalkOptions::default()),
            [
                "gen",
                "gen/kept.py",
                "pkg",
                "pkg/b.py",
                "tools",
                "tools/build",
                "tools/build/tb.rs"
            ]
        );
        let pkg = dir.path().join("pkg");
        assert_eq!(listing(&pkg, &WalkOptions::default()), ["b.py"]);
    }

    #[test]
    fn test_pithignore_overrides_gitignore() {
        let dir = TempDir::new().unwrap();
        write(dir.path(), ".git/HEAD", "");
        write(dir.path(), ".gitignore", "*.gen.rs\n");
        write(dir.path(), ".pithignore", "!keep.gen.rs\n");
        write(dir.path(), "keep.gen.rs", "");
        write(dir.path(), "drop.gen.rs", "");

        assert_eq!(
            listing(dir.path(), &WalkOptions::default()),
            ["keep.gen.rs"]
        );
    }

    #[test]
    fn test_custom_ignores_are_relative_to_the_root() {
        let dir = TempDir::new().unwrap();
        write(dir.path(), "rules", "/a.rs\n");
        write(dir.path(), "project/a.rs", "");
        write(dir.path(), "project/sub/a.rs", "");

        let options = WalkOptions {
            custom_ignores: vec![dir.path().join("rules")],
            ..WalkOptions::default()
        };
        assert_eq!(
            listing(&dir.path().join("project"), &options),
            ["sub", "sub/a.rs"]
        );
    }

    #[test]
    fn test_hidden_files_never_include_vcs_internals() {
        let dir = TempDir::new().unwrap();
        write(dir.path(), ".git/HEAD", "");
        write(dir.path(), "vendored/.git", "gitdir: elsewhere");
        write(dir.path(), ".github/ci.yml", "");

        assert_eq!(
            listing(dir.path(), &WalkOptions::with_hidden()),
            [".github", ".github/ci.yml", "vendored"]
        );
    }

    #[test]
    fn test_build_tree_line_counts() {
        let dir = TempDir::new().unwrap();
        for (name, content, lines) in [
            ("a", "", Some(0)),
            ("b", "x", Some(1)),
            ("c", "x\n", Some(1)),
            ("d", "x\r\n\ny", Some(3)),
            ("e", "x\0\n", None),
        ] {
            write(dir.path(), name, content);
            assert_eq!(count_lines(&dir.path().join(name)), lines, "{name}");
        }
    }

    #[test]
    fn test_build_tree_nesting() {
        let dir = TempDir::new().unwrap();
        for path in ["a/b/c/1.rs", "a/b/2.rs", "a/3.rs", "d/e/4.rs", "5.rs"] {
            write(dir.path(), path, "");
        }
        let tree = build_tree(dir.path()).unwrap();
        let files: Vec<_> = tree
            .files()
            .iter()
            .map(|f| f.path.strip_prefix(dir.path()).unwrap().to_path_buf())
            .collect();
        assert_eq!(
            files,
            ["a/b/c/1.rs", "a/b/2.rs", "a/3.rs", "d/e/4.rs", "5.rs"].map(PathBuf::from)
        );
        assert_eq!(tree.children().len(), 3);

        let file = build_tree(&dir.path().join("5.rs")).unwrap();
        assert!(file.is_file());
    }

    #[cfg(unix)]
    #[test]
    fn test_symlinks_are_not_directories() {
        use crate::tree::NodeKind;
        use std::os::unix::fs::symlink;

        let dir = TempDir::new().unwrap();
        write(dir.path(), "src/m.rs", "");
        symlink("src/m.rs", dir.path().join("link.rs")).unwrap();
        symlink("src", dir.path().join("linkdir")).unwrap();
        symlink("nowhere", dir.path().join("broken.rs")).unwrap();

        let tree = build_tree(dir.path()).unwrap();
        let links: Vec<_> = tree
            .children()
            .iter()
            .filter_map(|c| match &c.kind {
                NodeKind::Symlink { target } => Some((c.name.as_str(), target.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(
            links,
            [
                ("broken.rs", Some("nowhere".into())),
                ("link.rs", Some("src/m.rs".into())),
                ("linkdir", Some("src".into()))
            ]
        );

        // A symlink given as the root is followed.
        let linked = build_tree(&dir.path().join("linkdir")).unwrap();
        assert_eq!(linked.file_count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn test_unreadable_entries_are_reported() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new().unwrap();
        write(dir.path(), "locked/a.rs", "");
        write(dir.path(), "b.rs", "");
        let locked = dir.path().join("locked");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        if locked.read_dir().is_ok() {
            return; // running as root
        }

        let scan = scan_tree(dir.path(), &WalkOptions::default());
        let root = scan_tree(&locked, &WalkOptions::default());
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();

        let scan = scan.unwrap();
        assert_eq!(scan.tree.file_count(), 1);
        assert!(
            matches!(&scan.errors[..], [WalkError::PermissionDenied { path }] if *path == locked)
        );
        assert!(matches!(root, Err(WalkError::PermissionDenied { .. })));
    }
}
