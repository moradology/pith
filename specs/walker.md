# Walker Specification

## Purpose

Stream directory contents as an iterator, or build a sorted tree of them, respecting ignore patterns and providing file metadata.

## Types

### WalkEntry

```rust
pub struct WalkEntry {
    pub path: PathBuf,
    pub depth: usize,
    pub is_file: bool,
    pub is_symlink: bool,
    pub size: Option<u64>,
}
```

| Field | Type | Description |
|-------|------|-------------|
| `path` | `PathBuf` | The scan path plus the path below it, without a leading `./` |
| `depth` | `usize` | Depth from root (root = 0) |
| `is_file` | `bool` | Whether this is a regular file |
| `is_symlink` | `bool` | Whether this is a symbolic link that was not followed |
| `size` | `Option<u64>` | File size in bytes, only for files |

An entry that is neither file nor symlink is a directory. Sockets, pipes and devices are not yielded.

### WalkOptions

```rust
pub struct WalkOptions {
    pub max_depth: Option<usize>,
    pub follow_symlinks: bool,
    pub include_hidden: bool,
    pub respect_gitignore: bool,
    pub custom_ignores: Vec<PathBuf>,
    pub count_lines: bool,
}
```

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `max_depth` | `Option<usize>` | `None` | Maximum recursion depth |
| `follow_symlinks` | `bool` | `false` | Follow symbolic links |
| `include_hidden` | `bool` | `false` | Include hidden files/dirs |
| `respect_gitignore` | `bool` | `true` | Respect .gitignore, .git/info/exclude and the global gitignore |
| `custom_ignores` | `Vec<PathBuf>` | `[]` | Additional ignore files |
| `count_lines` | `bool` | `true` | Count lines when building a tree, which reads every file |

### TreeScan and SkippedFile

```rust
pub struct TreeScan {
    pub tree: FileNode,
    pub errors: Vec<WalkError>,
}

pub struct SkippedFile {
    pub path: PathBuf,
    pub reason: RejectReason,
}
```

`errors` are those of entries below the root. `TreeScan::skipped()` returns them as `SkippedFile`s with reason `Unreadable`.

## Functions

### walk

```rust
pub fn walk(root: &Path) -> impl Iterator<Item = Result<WalkEntry, WalkError>>
```

**Preconditions:**
- `root` exists and is a readable directory or file

**Postconditions:**
- Returns streaming iterator over all entries, the root included
- Entries are yielded depth-first
- Respects default ignore patterns

**Errors per item:**
- `WalkError::PermissionDenied` if entry unreadable
- `WalkError::NotFound` if it does not exist
- `WalkError::SymlinkLoop` if following links leads back to a parent
- `WalkError::Io` for other I/O failures

### walk_with_options

```rust
pub fn walk_with_options(
    root: &Path,
    options: &WalkOptions,
) -> impl Iterator<Item = Result<WalkEntry, WalkError>>
```

**Postconditions:**
- Honors all options except `count_lines`, which only applies to trees
- Custom ignore files loaded from `custom_ignores`

### build_tree / build_tree_with_options

```rust
pub fn build_tree(root: &Path) -> Result<FileNode, WalkError>
pub fn build_tree_with_options(root: &Path, options: &WalkOptions) -> Result<FileNode, WalkError>
```

**Postconditions:**
- Returns complete, sorted tree structure
- Entries below the root that cannot be read are left out

**Errors:**
- As `scan_tree`

**Note:** This loads full tree into memory. For large directories, prefer `walk()`.

### scan_tree

```rust
pub fn scan_tree(root: &Path, options: &WalkOptions) -> Result<TreeScan, WalkError>
```

**Postconditions:**
- As `build_tree_with_options`, and reports what could not be read

**Errors:**
- `WalkError::NotFound`, `PermissionDenied` or `Io` if the root cannot be read
- `WalkError::NotADirectory` if it is neither a directory nor a regular file

## Ignore Pattern Handling

### Priority Order (highest to lowest)

1. `.pithignore` in the file's directory or a parent directory
2. `.ignore`, likewise
3. `.gitignore`, likewise
4. `.git/info/exclude`
5. Global gitignore (`~/.config/git/ignore`)
6. `custom_ignores`, whose patterns are relative to the scan root

Within one kind, a file in a deeper directory wins. Ignore files above the scan root apply too.

`.gitignore` files also apply outside a repository. Inside one, they stop at its boundary. When a directory that is not a repository contains repositories, its `.gitignore` applies inside those as well.

### Pattern Syntax

Uses gitignore syntax via the `ignore` crate:

| Pattern | Matches |
|---------|---------|
| `*.log` | All .log files |
| `/build` | build at the ignore file's level only |
| `build/` | Any build/ directory |
| `!important.log` | Negation (include despite previous rules) |
| `**/temp` | temp in any directory |

Invalid patterns are skipped without an error.

### .pithignore

Ignore file specific to pith. Same syntax as .gitignore, in any directory. As it takes precedence, it can re-include what .gitignore excludes.

Example `.pithignore`:
```
# Ignore vendored dependencies
vendor/

# Ignore large generated files
*.generated.ts

# But include this specific one
!important.generated.ts
```

## Traversal Order

### Depth-First
Entries are yielded in depth-first order:

```
project/
├── src/
│   ├── lib.rs
│   └── main.rs
└── tests/
    └── integration.rs
```

Yields for example: `project`, `project/src`, `project/src/lib.rs`, `project/src/main.rs`, `project/tests`, `project/tests/integration.rs`

### No Guaranteed Order Within Directory
Entries within a single directory may be in any order. Trees are sorted once complete, see [tree.md](tree.md#sorting-algorithm).

## Symlink Handling

### Default (follow_symlinks = false)
- Symlinks are reported with `is_symlink` and become `NodeKind::Symlink` in trees
- Target is not followed, so linked source gets no codemap
- Avoids infinite loops

### With follow_symlinks = true
- Symlinks resolved to their target
- Loop detection prevents infinite recursion
- Broken symlinks reported as errors

A symlink given as the root is always followed.

## Hidden Files

### Definition
- Files/directories starting with `.`
- On Windows, files with hidden attribute

### Default (include_hidden = false)
- `.gitignore`, `.github`, etc. are skipped
- `.pithignore` is read but not yielded

### With include_hidden = true
- Hidden files included
- `.git`, `.hg`, `.svn` and `.jj` are still never yielded
- Still respects ignore patterns

## Line Counts

`count_lines` counts newlines, plus one for a last line without one. Files containing a null byte and unreadable files have no line count.

## Error Handling

### Per-Entry Errors
Errors are yielded as `Err(WalkError)` items, not propagated up. This allows partial traversal:

```rust
for entry in walk(path) {
    match entry {
        Ok(e) => process(e),
        Err(e) => eprintln!("warning: {e}"),
    }
}
```

### Fatal Errors
Only the root path being invalid is fatal. The root is checked first: the only item of `walk()` is then an error, and `build_tree()` and `scan_tree()` return it.

## Implementation Notes

### Using the `ignore` Crate

```rust
let mut builder = WalkBuilder::new(root);
builder
    .hidden(!options.include_hidden)
    .git_ignore(options.respect_gitignore)
    .git_global(options.respect_gitignore)
    .git_exclude(options.respect_gitignore)
    .follow_links(options.follow_symlinks)
    .max_depth(options.max_depth)
    .add_custom_ignore_filename(".pithignore")
    .filter_entry(|entry| {
        entry.depth() == 0 || !VCS_DIRS.iter().any(|dir| entry.file_name() == *dir)
    });
```

`require_git` is set only when the root is inside a repository, so that `.gitignore` applies without one. `current_dir(root)` anchors the patterns of the global and custom ignore files.

### Building the Tree

Entries arrive depth-first, so the open directories form a stack. Lines are counted in parallel, without loading whole files.

## Examples

### Basic Walk

```rust
for entry in walk(Path::new("./project")) {
    let entry = entry?;
    if entry.is_file {
        println!("{}", entry.path.display());
    }
}
```

### With Options

```rust
let options = WalkOptions {
    max_depth: Some(3),
    include_hidden: true,
    custom_ignores: vec![PathBuf::from("extra.ignore")],
    ..WalkOptions::default()
};

for entry in walk_with_options(Path::new("./project"), &options) {
    // ...
}
```

### Building Full Tree

```rust
let tree = build_tree(Path::new("./project"))?;
let rendered = render_tree(&tree, &RenderOptions::with_metadata());
println!("{}", rendered);
```

## Edge Cases

### Empty Directory
- `walk()` yields only the root directory entry
- `build_tree()` returns a `FileNode` with empty `children`

### Single File
- If `root` is a file, yield only that file, even if it is hidden or ignored
- `build_tree()` returns a `FileNode` with `kind = File`

### Permission Denied
- Skip the entry, yield error
- Continue with siblings

### Circular Symlinks
- Detected via path tracking
- Yield error, don't follow

### Very Deep Directories
- If `max_depth` set, stop at that level; directories there are listed without contents
