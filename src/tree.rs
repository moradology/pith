//! File tree representation and rendering.
//!
//! Provides types for representing directory structures and
//! functions for rendering them with box-drawing characters.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::filter::{detect_language, Language};

/// The type of a filesystem node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NodeKind {
    Directory,
    File {
        extension: Option<String>,
        size: u64,
        /// Line count, `None` for binary or unreadable files.
        lines: Option<usize>,
    },
    /// A symbolic link that was not followed.
    Symlink {
        /// Where it points, as stored in the link. `None` if unreadable.
        target: Option<PathBuf>,
    },
}

impl NodeKind {
    /// Check if this is a directory.
    pub fn is_directory(&self) -> bool {
        matches!(self, NodeKind::Directory)
    }

    /// Check if this is a file.
    pub fn is_file(&self) -> bool {
        matches!(self, NodeKind::File { .. })
    }
}

/// A node in the file tree.
#[derive(Debug, Clone)]
pub struct FileNode {
    /// File or directory name (not full path).
    pub name: String,
    /// Path as displayed: the scan path plus the path below it, without a
    /// leading `./`.
    pub path: PathBuf,
    /// Type of node (file, directory or symlink).
    pub kind: NodeKind,
    /// Child nodes (empty for files). Vec needed for recursive type.
    children: Vec<FileNode>,
}

impl FileNode {
    /// Create a new directory node.
    pub fn directory(name: impl Into<String>, path: impl Into<PathBuf>) -> Self {
        Self {
            name: name.into(),
            path: path.into(),
            kind: NodeKind::Directory,
            children: Vec::new(),
        }
    }

    /// Create a new file node.
    pub fn file(
        name: impl Into<String>,
        path: impl Into<PathBuf>,
        extension: Option<String>,
        size: u64,
        lines: Option<usize>,
    ) -> Self {
        Self {
            name: name.into(),
            path: path.into(),
            kind: NodeKind::File {
                extension,
                size,
                lines,
            },
            children: Vec::new(),
        }
    }

    /// Create a new node for a symbolic link that was not followed.
    pub fn symlink(
        name: impl Into<String>,
        path: impl Into<PathBuf>,
        target: Option<PathBuf>,
    ) -> Self {
        Self {
            name: name.into(),
            path: path.into(),
            kind: NodeKind::Symlink { target },
            children: Vec::new(),
        }
    }

    /// Check if this is a directory.
    pub fn is_directory(&self) -> bool {
        self.kind.is_directory()
    }

    /// Check if this is a file.
    pub fn is_file(&self) -> bool {
        self.kind.is_file()
    }

    /// Add a child node. Only valid for directories.
    pub fn add_child(&mut self, child: FileNode) {
        self.children.push(child);
    }

    /// Get child nodes.
    pub fn children(&self) -> &[FileNode] {
        &self.children
    }

    /// Sort children recursively: directories first, then alphabetically,
    /// ignoring case except to break ties.
    pub fn sort_children(&mut self) {
        self.children
            .sort_by_cached_key(|c| (!c.is_directory(), c.name.to_lowercase(), c.name.clone()));

        for child in &mut self.children {
            child.sort_children();
        }
    }

    /// All files in this tree, in rendering order.
    pub fn files(&self) -> Vec<&FileNode> {
        fn collect<'a>(node: &'a FileNode, files: &mut Vec<&'a FileNode>) {
            if node.is_file() {
                files.push(node);
            }
            for child in &node.children {
                collect(child, files);
            }
        }
        let mut files = Vec::new();
        collect(self, &mut files);
        files
    }

    /// Detected language if this is a file in a supported one.
    pub fn language(&self) -> Option<Language> {
        if self.is_file() {
            detect_language(&self.path)
        } else {
            None
        }
    }

    /// Get file extension if this is a file.
    pub fn extension(&self) -> Option<&str> {
        match &self.kind {
            NodeKind::File { extension, .. } => extension.as_deref(),
            NodeKind::Directory | NodeKind::Symlink { .. } => None,
        }
    }

    /// Get file size if this is a file.
    pub fn size(&self) -> Option<u64> {
        match &self.kind {
            NodeKind::File { size, .. } => Some(*size),
            NodeKind::Directory | NodeKind::Symlink { .. } => None,
        }
    }

    /// Count total files in this tree.
    pub fn file_count(&self) -> usize {
        match &self.kind {
            NodeKind::File { .. } => 1,
            NodeKind::Symlink { .. } => 0,
            NodeKind::Directory => self.children.iter().map(|c| c.file_count()).sum(),
        }
    }

    /// Levels below this node: 0 for a file or an empty directory.
    pub fn depth(&self) -> usize {
        self.children()
            .iter()
            .map(|child| child.depth() + 1)
            .max()
            .unwrap_or(0)
    }

    /// Count total directories in this tree.
    pub fn directory_count(&self) -> usize {
        match &self.kind {
            NodeKind::File { .. } | NodeKind::Symlink { .. } => 0,
            NodeKind::Directory => {
                1 + self
                    .children
                    .iter()
                    .map(|c| c.directory_count())
                    .sum::<usize>()
            }
        }
    }
}

/// Options for rendering the tree.
#[derive(Debug, Clone, Default)]
pub struct RenderOptions<'a> {
    /// Show file sizes.
    pub show_size: bool,
    /// Show line counts.
    pub show_lines: bool,
    /// Show detected language.
    pub show_language: bool,
    /// Paths that are selected (marked with *).
    pub selected: HashSet<&'a PathBuf>,
    /// Paths that have codemaps (marked with +).
    pub has_codemap: HashSet<&'a PathBuf>,
}

impl RenderOptions<'_> {
    /// Create options with all metadata enabled.
    pub fn with_metadata() -> Self {
        Self {
            show_size: true,
            show_lines: true,
            show_language: true,
            ..Default::default()
        }
    }

    /// Create minimal options (no metadata).
    pub fn minimal() -> Self {
        Self::default()
    }
}

/// Box-drawing characters for tree rendering.
const BRANCH: &str = "├── ";
const LAST_BRANCH: &str = "└── ";
const VERTICAL: &str = "│   ";
const SPACE: &str = "    ";

/// Render a file tree to a string with box-drawing characters.
///
/// # Examples
///
/// ```
/// use pith::tree::{FileNode, NodeKind, RenderOptions, render_tree};
///
/// let mut root = FileNode::directory("project", "project");
/// root.add_child(FileNode::file("main.rs", "project/main.rs", Some("rs".into()), 1024, Some(50)));
/// root.sort_children();
///
/// let output = render_tree(&root, &RenderOptions::minimal());
/// assert!(output.contains("main.rs"));
/// ```
pub fn render_tree(root: &FileNode, options: &RenderOptions<'_>) -> String {
    // Pre-allocate for typical tree size
    let mut output = String::with_capacity(4096);
    render_node(&mut output, root, "", true, true, options);
    output
}

fn render_node(
    output: &mut String,
    node: &FileNode,
    prefix: &str,
    is_last: bool,
    is_root: bool,
    options: &RenderOptions<'_>,
) {
    // Render this node
    let branch = if is_root {
        "" // Root node has no branch
    } else if is_last {
        LAST_BRANCH
    } else {
        BRANCH
    };

    output.push_str(prefix);
    output.push_str(branch);
    output.push_str(&node.name);

    // Add trailing slash for directories
    if node.is_directory() {
        output.push('/');
    }

    if let NodeKind::Symlink {
        target: Some(target),
    } = &node.kind
    {
        output.push_str(&format!(" -> {}", target.display()));
    }

    // Add metadata for files
    if let NodeKind::File { size, lines, .. } = &node.kind {
        let mut metadata = Vec::new();

        if options.show_language {
            if let Some(lang) = node.language() {
                metadata.push(lang.to_string());
            }
        }

        if options.show_lines {
            if let Some(line_count) = lines {
                metadata.push(format!("{} lines", line_count));
            }
        }

        if options.show_size {
            metadata.push(format_size(*size));
        }

        if !metadata.is_empty() {
            output.push_str(" [");
            output.push_str(&metadata.join(", "));
            output.push(']');
        }
    }

    // Add markers
    let is_selected = options.selected.contains(&node.path);
    let has_codemap = options.has_codemap.contains(&node.path);

    if is_selected || has_codemap {
        output.push(' ');
        if is_selected {
            output.push('*');
        }
        if has_codemap {
            output.push('+');
        }
    }

    output.push('\n');

    // Render children
    let child_count = node.children.len();
    for (i, child) in node.children.iter().enumerate() {
        let is_last_child = i == child_count - 1;

        // Build new prefix for children
        let new_prefix = if is_root {
            // Root's children have no prefix before their branch
            String::new()
        } else {
            // Non-root: add continuation (vertical line or space) based on whether this node is last
            let continuation = if is_last { SPACE } else { VERTICAL };
            format!("{}{}", prefix, continuation)
        };

        render_node(output, child, &new_prefix, is_last_child, false, options);
    }
}

/// Format file size for display.
fn format_size(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = KB * 1024;

    if bytes < KB {
        format!("{}B", bytes)
    } else if bytes < MB {
        format!("{:.1}KB", bytes as f64 / KB as f64)
    } else {
        format!("{:.1}MB", bytes as f64 / MB as f64)
    }
}

/// Format number with thousands separators.
pub fn format_number(n: usize) -> String {
    if n == 0 {
        return "0".to_string();
    }

    // Build digits in reverse, then reverse once at the end
    let mut result = String::with_capacity(16);
    let mut n = n;
    let mut digits = 0;

    while n > 0 {
        if digits > 0 && digits % 3 == 0 {
            result.push(',');
        }
        let digit = u8::try_from(n % 10).unwrap_or(0);
        result.push((b'0' + digit) as char);
        n /= 10;
        digits += 1;
    }

    // Single reversal instead of double
    result.chars().rev().collect()
}

/// Detect language from a path (convenience wrapper).
pub fn detect_language_from_path(path: &Path) -> Option<Language> {
    detect_language(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_directory_node() {
        let node = FileNode::directory("src", "project/src");
        assert!(node.is_directory());
        assert!(!node.is_file());
        assert_eq!(node.name, "src");
    }

    #[test]
    fn test_file_node() {
        let node = FileNode::file(
            "main.rs",
            "project/main.rs",
            Some("rs".into()),
            1024,
            Some(50),
        );
        assert!(node.is_file());
        assert!(!node.is_directory());
        assert_eq!(node.extension(), Some("rs"));
        assert_eq!(node.size(), Some(1024));
    }

    #[test]
    fn test_add_child() {
        let mut dir = FileNode::directory("src", "src");
        dir.add_child(FileNode::file(
            "lib.rs",
            "src/lib.rs",
            Some("rs".into()),
            512,
            Some(25),
        ));
        assert_eq!(dir.children.len(), 1);
    }

    #[test]
    fn test_sort_children() {
        let mut dir = FileNode::directory("src", "src");
        dir.add_child(FileNode::file(
            "z.rs",
            "src/z.rs",
            Some("rs".into()),
            100,
            Some(5),
        ));
        dir.add_child(FileNode::directory("utils", "src/utils"));
        dir.add_child(FileNode::file(
            "a.rs",
            "src/a.rs",
            Some("rs".into()),
            100,
            Some(5),
        ));

        dir.sort_children();

        // Directory should come first
        assert!(dir.children[0].is_directory());
        assert_eq!(dir.children[0].name, "utils");
        // Then files alphabetically
        assert_eq!(dir.children[1].name, "a.rs");
        assert_eq!(dir.children[2].name, "z.rs");
    }

    #[test]
    fn test_sort_is_deterministic_for_names_differing_in_case() {
        let file = |name: &str| FileNode::file(name, name, None, 0, None);
        for names in [["B.md", "b.md", "a.md"], ["b.md", "a.md", "B.md"]] {
            let mut dir = FileNode::directory("d", "d");
            for name in names {
                dir.add_child(file(name));
            }
            dir.sort_children();
            let sorted: Vec<&str> = dir.files().iter().map(|f| f.name.as_str()).collect();
            assert_eq!(sorted, ["a.md", "B.md", "b.md"]);
        }
    }

    #[test]
    fn test_render_symlinks_and_language_of_every_extension() {
        let mut root = FileNode::directory("p", "p");
        root.add_child(FileNode::symlink("a.rs", "p/a.rs", Some("src/a.rs".into())));
        root.add_child(FileNode::symlink("b", "p/b", None));
        for name in ["c.mjs", "d.pyi", "e.toml"] {
            let path = format!("p/{name}");
            root.add_child(FileNode::file(name, path, None, 1, Some(1)));
        }
        root.sort_children();

        assert_eq!(
            render_tree(&root, &RenderOptions::with_metadata()),
            "p/\n\
             ├── a.rs -> src/a.rs\n\
             ├── b\n\
             ├── c.mjs [javascript, 1 lines, 1B]\n\
             ├── d.pyi [python, 1 lines, 1B]\n\
             └── e.toml [1 lines, 1B]\n"
        );
        assert_eq!((root.file_count(), root.directory_count()), (3, 1));
    }

    #[test]
    fn test_file_count() {
        let mut root = FileNode::directory("root", "root");
        root.add_child(FileNode::file(
            "a.rs",
            "root/a.rs",
            Some("rs".into()),
            100,
            Some(5),
        ));

        let mut sub = FileNode::directory("sub", "root/sub");
        sub.add_child(FileNode::file(
            "b.rs",
            "root/sub/b.rs",
            Some("rs".into()),
            100,
            Some(5),
        ));
        sub.add_child(FileNode::file(
            "c.rs",
            "root/sub/c.rs",
            Some("rs".into()),
            100,
            Some(5),
        ));
        root.add_child(sub);

        assert_eq!(root.file_count(), 3);
    }

    #[test]
    fn test_render_simple() {
        let mut root = FileNode::directory("project", "project");
        root.add_child(FileNode::file(
            "main.rs",
            "project/main.rs",
            Some("rs".into()),
            1024,
            Some(50),
        ));
        root.sort_children();

        let output = render_tree(&root, &RenderOptions::minimal());
        assert!(output.contains("project/"));
        assert!(output.contains("main.rs"));
    }

    #[test]
    fn test_render_with_metadata() {
        let mut root = FileNode::directory("project", "project");
        root.add_child(FileNode::file(
            "main.rs",
            "project/main.rs",
            Some("rs".into()),
            2048,
            Some(100),
        ));
        root.sort_children();

        let options = RenderOptions {
            show_size: true,
            show_language: false,
            show_lines: false,
            ..Default::default()
        };

        let output = render_tree(&root, &options);
        assert!(output.contains("2.0KB"));
    }

    #[test]
    fn test_render_with_markers() {
        let mut root = FileNode::directory("project", "project");
        root.add_child(FileNode::file(
            "main.rs",
            "project/main.rs",
            Some("rs".into()),
            1024,
            Some(50),
        ));
        root.sort_children();

        let main_path = PathBuf::from("project/main.rs");
        let options = RenderOptions {
            selected: [&main_path].into_iter().collect(),
            has_codemap: [&main_path].into_iter().collect(),
            ..Default::default()
        };

        let output = render_tree(&root, &options);
        assert!(output.contains("*+"));
    }

    #[test]
    fn test_format_size() {
        assert_eq!(format_size(0), "0B");
        assert_eq!(format_size(512), "512B");
        assert_eq!(format_size(1024), "1.0KB");
        assert_eq!(format_size(1536), "1.5KB");
        assert_eq!(format_size(1024 * 1024), "1.0MB");
    }

    #[test]
    fn test_format_number() {
        assert_eq!(format_number(0), "0");
        assert_eq!(format_number(999), "999");
        assert_eq!(format_number(1000), "1,000");
        assert_eq!(format_number(1_234_567), "1,234,567");
    }

    #[test]
    fn test_render_nested() {
        let mut root = FileNode::directory("project", "project");

        let mut src = FileNode::directory("src", "project/src");
        src.add_child(FileNode::file(
            "main.rs",
            "project/src/main.rs",
            Some("rs".into()),
            100,
            Some(5),
        ));
        src.add_child(FileNode::file(
            "lib.rs",
            "project/src/lib.rs",
            Some("rs".into()),
            200,
            Some(10),
        ));

        root.add_child(src);
        root.add_child(FileNode::file(
            "Cargo.toml",
            "project/Cargo.toml",
            Some("toml".into()),
            50,
            Some(3),
        ));
        root.sort_children();

        let output = render_tree(&root, &RenderOptions::minimal());

        // Verify structure
        assert!(output.contains("project/"));
        assert!(output.contains("src/"));
        assert!(output.contains("main.rs"));
        assert!(output.contains("lib.rs"));
        assert!(output.contains("Cargo.toml"));

        // Verify box drawing characters
        assert!(output.contains("├──") || output.contains("└──"));
    }
}
