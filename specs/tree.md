# Tree Specification

## Purpose

Represent directory structures with file metadata, and render them with box-drawing characters for `pith tree`. The indented tree in `pith context` is described in [output.md](output.md#file-tree-section).

## Types

### NodeKind

```rust
pub enum NodeKind {
    Directory,
    File {
        extension: Option<String>,
        size: u64,
        lines: Option<usize>,
    },
    Symlink {
        target: Option<PathBuf>,
    },
}
```

| Field | Type | Description |
|-------|------|-------------|
| `extension` | `Option<String>` | Lowercase file extension without dot, e.g., `"rs"`, `"tsx"` |
| `size` | `u64` | File size in bytes |
| `lines` | `Option<usize>` | Line count, `None` for binary or unreadable files, or if not counted |
| `target` | `Option<PathBuf>` | Where the link points, as stored in it; `None` if unreadable |

`Symlink` is a link that was not followed.

### FileNode

```rust
pub struct FileNode {
    pub name: String,
    pub path: PathBuf,
    pub kind: NodeKind,
    children: Vec<FileNode>,
}
```

| Field | Type | Description |
|-------|------|-------------|
| `name` | `String` | File or directory name (not full path) |
| `path` | `PathBuf` | Path as displayed: the scan path plus the path below it, without a leading `./` |
| `kind` | `NodeKind` | Whether this is a file, directory or symlink |
| `children` | `Vec<FileNode>` | Child nodes, empty for files; read with `children()` |

## Functions

### Constructors

```rust
pub fn directory(name: impl Into<String>, path: impl Into<PathBuf>) -> Self
pub fn file(name: impl Into<String>, path: impl Into<PathBuf>, extension: Option<String>, size: u64, lines: Option<usize>) -> Self
pub fn symlink(name: impl Into<String>, path: impl Into<PathBuf>, target: Option<PathBuf>) -> Self
```

They do not touch the filesystem. To read a tree from disk, use `build_tree` or `scan_tree` in [walker.md](walker.md).

### add_child / children / sort_children

```rust
pub fn add_child(&mut self, child: FileNode)
pub fn children(&self) -> &[FileNode]
pub fn sort_children(&mut self)
```

**Preconditions:**
- `add_child`: `self.kind` is `Directory`

**Postconditions:**
- `sort_children` sorts the whole tree recursively

### is_file / is_directory

```rust
pub fn is_file(&self) -> bool
pub fn is_directory(&self) -> bool
```

**Postconditions:**
- Returns `true` if kind matches, `false` otherwise; both are `false` for a symlink

### Queries

| Method | Returns |
|--------|---------|
| `files()` | All files, in rendering order |
| `language()` | Detected language of a file |
| `extension()`, `size()` | Of a file, else `None` |
| `file_count()`, `directory_count()` | Totals; symlinks count as neither |
| `depth()` | Levels below this node |

## Rendering

### render_tree

```rust
pub fn render_tree(root: &FileNode, options: &RenderOptions<'_>) -> String
```

Children are rendered in the order they are stored. Trees from the walker are already sorted; call `sort_children` on one built by hand.

### RenderOptions

```rust
pub struct RenderOptions<'a> {
    pub show_size: bool,
    pub show_lines: bool,
    pub show_language: bool,
    pub selected: HashSet<&'a PathBuf>,
    pub has_codemap: HashSet<&'a PathBuf>,
}
```

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `show_size` | `bool` | `false` | Show file sizes |
| `show_lines` | `bool` | `false` | Show line counts |
| `show_language` | `bool` | `false` | Show detected language |
| `selected` | `HashSet<&PathBuf>` | empty | Paths to mark with `*` |
| `has_codemap` | `HashSet<&PathBuf>` | empty | Paths to mark with `+` |

`RenderOptions::with_metadata()` turns on all three `show_` flags, `minimal()` none. `PithResult::render_options()` fills in the markers; `pith tree` shows none.

### Box-Drawing Characters

| Character | Unicode | Usage |
|-----------|---------|-------|
| `├` | U+251C | Non-last child |
| `└` | U+2514 | Last child |
| `│` | U+2502 | Continuation |
| `─` | U+2500 | Horizontal line |

### Rendering Rules

1. **Directories first**: Directories sort before files and symlinks
2. **Alphabetical**: Within each group, ignoring case except to break ties
3. **Markers**: Append ` *` for selected, ` +` for has-codemap, ` *+` for both
4. **Metadata**: Show in brackets `[language, lines, size]` if enabled, leaving out what is unknown
5. **Symlinks**: Append ` -> target`

### Output Format

**Without metadata:**
```
project/
├── src/
│   ├── utils/
│   │   └── helpers.rs
│   ├── lib.rs
│   └── main.rs
├── tests/
│   └── integration.rs
└── Cargo.toml
```

**With metadata:**
```
project/
├── src/
│   ├── utils/
│   │   └── helpers.rs [rust, 8 lines, 156B]
│   ├── lib.rs [rust, 33 lines, 715B]
│   └── main.rs [rust, 6 lines, 112B]
├── tests/
│   └── integration.rs [rust, 10 lines, 141B]
└── Cargo.toml [4 lines, 62B]
```

### Size Formatting

| Size | Display |
|------|---------|
| < 1024 | `{n}B` |
| < 1024 * 1024 | `{n}KB` (1 decimal) |
| >= 1024 * 1024 | `{n}MB` (1 decimal) |

## Edge Cases

### Empty Directory
```
empty/
```

### Single File at Root
```
main.rs [rust, 6 lines, 112B]
```

### Current Directory as Root
The root line is `./`.

### Symlinks and Binary Files
```
├── bin.rs [rust, 9B]
├── dangling -> nowhere
├── link -> sub
```

### Special Characters in Names
Rendered as-is; invalid UTF-8 is replaced.

## Sorting Algorithm

```rust
self.children
    .sort_by_cached_key(|c| (!c.is_directory(), c.name.to_lowercase(), c.name.clone()));
```

## Examples

### Input
```rust
let mut src = FileNode::directory("src", "project/src");
src.add_child(FileNode::file("main.rs", "project/src/main.rs", Some("rs".into()), 1126, Some(89)));
src.add_child(FileNode::file("lib.rs", "project/src/lib.rs", Some("rs".into()), 2355, Some(245)));

let mut root = FileNode::directory("project", "project");
root.add_child(src);
root.add_child(FileNode::file("Cargo.toml", "project/Cargo.toml", Some("toml".into()), 512, Some(25)));
root.sort_children();

let (lib, main) = (PathBuf::from("project/src/lib.rs"), PathBuf::from("project/src/main.rs"));
let options = RenderOptions {
    selected: [&lib, &main].into(),
    has_codemap: [&lib].into(),
    ..RenderOptions::with_metadata()
};
```

### Output
```
project/
├── src/
│   ├── lib.rs [rust, 245 lines, 2.3KB] *+
│   └── main.rs [rust, 89 lines, 1.1KB] *
└── Cargo.toml [25 lines, 512B]
```
