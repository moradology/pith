# Error Handling Specification

## Principles

1. **No panics in library code** - All fallible operations return `Result`
2. **Propagate with `?`** - No try-catch patterns, no `.unwrap()` except in tests
3. **Module-specific errors** - Each module defines its own error type
4. **Graceful degradation** - Parse failures and unreadable files are reported alongside the result, not as errors
5. **User-friendly messages** - Errors should be actionable

## Error Types

### Top-Level

```rust
#[derive(Debug, thiserror::Error)]
pub enum PithError {
    #[error("path not found: {0}")]
    PathNotFound(PathBuf),

    #[error("permission denied: {0}")]
    PermissionDenied(PathBuf),

    #[error("no supported files found in {0}")]
    NoFilesFound(PathBuf),

    #[error("invalid select pattern '{pattern}': {message}")]
    InvalidPattern { pattern: String, message: String },

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("walk error: {0}")]
    Walk(#[source] WalkError),

    #[error("filter error: {0}")]
    Filter(#[from] FilterError),

    #[error("codemap error: {0}")]
    Codemap(#[from] CodemapError),

    #[error("output error: {0}")]
    Output(#[from] OutputError),
}
```

Converting from `WalkError` turns `NotFound` into `PathNotFound` and `PermissionDenied` into `PermissionDenied`; the rest become `Walk`.

### Walker Module

```rust
#[derive(Debug, thiserror::Error)]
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
```

`WalkError::path()` returns the path of any of them.

### Filter, Codemap and Output Modules

`FilterError`, `CodemapError` and `OutputError` are part of the public API, but nothing returns them at present. Filtering returns a `RejectReason`, extraction sets `parse_error`, and formatting returns a `String`.

```rust
#[derive(Debug, thiserror::Error)]
pub enum FilterError {
    #[error("failed to read file for heuristics: {path}")]
    ReadFailed { path: PathBuf },
}

#[derive(Debug, thiserror::Error)]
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

#[derive(Debug, thiserror::Error)]
pub enum OutputError {
    #[error("serialization failed: {0}")]
    Serialization(#[from] serde_json::Error),

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
}
```

## Error Recovery Strategy

### Fatal Errors

These abort the operation:

| Error | Action |
|-------|--------|
| Root path not found, unreadable, or neither file nor directory | Return error immediately |
| Invalid `--select` pattern | Return error before scanning |
| No codemap and no selected file | CLI only: `NoFilesFound` |
| `count_tokens` on a single file that is not UTF-8 text | Return error |

### Recoverable Errors

These continue processing:

| Error | Action |
|-------|--------|
| Entry below the root unreadable, symlink loop | Leave it out, report as skipped |
| Source file binary, minified, generated, not UTF-8 or unreadable | List it in the tree, report as skipped |
| Parse error in file | Include file with `parse_error` set |
| Parser initialization failure | Same, with no declarations |
| `--select` pattern without a match | Report the pattern |

Library users find these in `PithResult::{skipped, unmatched_selects}`, `TokenCounts::skipped`, `TreeScan::errors` and `Codemap::parse_error`. The library never prints.

### Example: Walk with Recovery

```rust
// The iterator yields results, the caller decides how to handle errors.
// If the root is unreadable, the only item is an error.
let entries: Vec<WalkEntry> = walk(path)
    .filter_map(|r| match r {
        Ok(e) => Some(e),
        Err(e) => {
            eprintln!("warning: {e}");
            None
        }
    })
    .collect();
```

### Example: Codemap with Parse Error

```rust
let codemap = extract_codemap(path, content, language, &options);
if let Some(error) = &codemap.parse_error {
    eprintln!("warning: {}: {error}", path.display());
}
// codemap.declarations holds what could be extracted.
```

## Error Display

### Human-Readable (Default)

On stderr:

```
error: path not found: ./nonexistent
```
```
warning: skipped 2 paths: generated file (gen/a.py, gen/b.ts)
```
```
warning: --select 'nope' matched no text file
```

The skipped files are summarized in one line, grouped by reason, with up to three paths each and `+n more`.

Parse errors are part of the output, at the top of the file's codemap, where a model reads them:

```
## broken.rs
! syntax not understood near line 2; this codemap may be incomplete
1 pub fn ok()
2 pub fn broken(
3 pub struct After { pub x: u8 }
```

### JSON Format

When `--json` is specified, stderr has one JSON object per line:

```json
{"warning":"skipped 2 paths: generated file (gen/a.py, gen/b.ts)"}
```
```json
{"error":"path not found: ./nonexistent"}
```

Parse errors are in the `parse_error` field of the codemap. Other warnings do not appear on stdout.

## CLI Error Handling

```rust
fn main() {
    let cli = Cli::parse();
    let json = json_flag(&cli.command);

    if let Err(e) = run(cli.command).and_then(|output| write_stdout(&output)) {
        report(json, "error", &e.to_string());
        std::process::exit(exit_code(&e));
    }
}

pub fn exit_code(error: &PithError) -> i32 {
    match error {
        PithError::PathNotFound(_) => 3,
        PithError::PermissionDenied(_) => 4,
        PithError::NoFilesFound(_) => 5,
        PithError::InvalidPattern { .. } => 2, // as clap for invalid arguments
        _ => 1,
    }
}
```

Stdout is written only once the command has succeeded. A closed pipe is not an error.

## Context and Cause Chains

Use `#[source]` for error chains, and include the cause in the message, since the CLI prints only the top-level one:

```rust
#[error("IO error at {path}: {source}")]
Io {
    path: PathBuf,
    #[source]
    source: std::io::Error,
},
```

## Warnings vs Errors

### Use Errors For:
- Conditions that prevent the requested operation
- Invalid input
- Required resources not available

### Use Warnings For:
- Skipped files (permission, filter)
- Select patterns without a match

### Stderr vs Return Value

- **stderr**: Warnings and errors
- **Return value (exit code)**: Final success/failure status; warnings do not change it

## Testing Errors

```rust
#[test]
fn test_walk_nonexistent_path() {
    let first = walk(Path::new("/nonexistent")).next().unwrap();
    assert!(matches!(first, Err(WalkError::NotFound { .. })));
}

#[test]
fn test_codemap_parse_error_recovery() {
    let content = "pub fn ok() {}\npub fn broken( { }";  // Invalid Rust
    let codemap = extract_codemap(
        Path::new("test.rs"),
        content,
        Language::Rust,
        &ExtractOptions::default(),
    );

    assert!(codemap.parse_error.is_some());
    assert_eq!(codemap.declarations[0].name(), "ok");
}
```

## Error Messages

### Good:
```
error: path not found: ./src/missing.rs
error: permission denied: ./private
error: invalid select pattern 'a[': unclosed character class; missing ']'
```

### Bad:
```
error: Error(Kind(NotFound))
error: failed
error: something went wrong
```

### Guidelines:
1. Include the path when relevant
2. Include line numbers for parse errors
3. Suggest remediation when possible
4. Be specific about what failed
5. Start in lower case, without a final period

## Summary

| Module | Failure | Recovery |
|--------|---------|----------|
| walker | `WalkError` | Fatal for the root, else skip and continue |
| filter | `RejectReason` | Skip and report |
| select | `PithError::InvalidPattern` | Fatal |
| codemap | `parse_error` | Partial codemap |
| output | N/A | Always succeeds |
| tokens | N/A | Always succeeds with fallback |
