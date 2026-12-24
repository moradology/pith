# Pith: Architecture Overview

## Purpose

Pith generates optimized context representations of codebases for LLM consumption. It walks directory trees, extracts API signatures ("codemaps") from source files, and produces structured output suitable for feeding to language models.

## Core Principles

1. **Functional first**: Data pipelines, pure functions
2. **Read only what is needed**: Files without a supported language are read only to count lines, or when selected
3. **Parallel processing**: Use rayon for multi-core extraction and token counting
4. **Token-aware**: Output includes its exact token count and can be fitted to a budget
5. **No false impressions**: Skipped source files, parse errors and budget cuts are stated

## Data Flow

```
Directory Path
      │
      ▼
┌─────────────┐
│   Walker    │  Sorted file tree with line counts
│  (ignore)   │  Respects .gitignore, .pithignore
└─────────────┘
      │
      ▼
┌─────────────┐
│   Select    │  Match files against --select patterns
│  (globset)  │
└─────────────┘
      │
      ▼
┌─────────────┐
│   Filter    │  Blocklist → Allowlist → Heuristics
│             │  Skip binary, minified, generated
└─────────────┘
      │
      ▼
┌─────────────┐
│  Codemap    │  tree-sitter extraction per language
│  Extractor  │  Rust, TypeScript, JavaScript, Python, Go
└─────────────┘
      │
      ▼
┌─────────────┐
│   Output    │  Compact text, fitted to a budget, or JSON
│  Formatter  │  Tree, codemaps, selected files, token counts
└─────────────┘
      │
      ▼
    stdout
```

Skipped files and unmatched patterns go to stderr.

## Module Dependency Graph

| Module | Uses | Role |
|--------|------|------|
| `tokens.rs` | | Token counting |
| `filter.rs` | | Languages, blocklist, heuristics |
| `tree.rs` | filter | `FileNode`, box-drawing tree |
| `walker.rs` | filter, tree | Directory traversal |
| `codemap/` | filter | Extraction: `mod.rs`, `rust.rs`, `typescript.rs`, `javascript.rs`, `python.rs`, `go.rs` |
| `imports.rs` | codemap, filter | How the files of a project refer to each other |
| `render.rs` | codemap, filter, imports, tree | Compact text for one codemap or the tree |
| `budget.rs` | codemap, imports, render, tokens | Choose the detail of each codemap |
| `output.rs` | budget, codemap, imports, render, tokens, tree | Assemble text or JSON |
| `errors.rs` | codemap, filter, output, walker | `PithError`, exit codes |
| `select.rs` | errors, tree, walker | `--select` patterns |
| `builder.rs` | all of the above except budget, imports and render | `Pith` builder |
| `lib.rs` | | Re-exports |
| `bin/pith.rs` | | CLI |

`budget`, `imports`, `render` and `select` are private modules.

## Key Types

### FileNode (tree.rs)
Represents a file, directory or symlink in the tree structure.

### Codemap (codemap/mod.rs)
What a source file declares: imports, declarations with signatures, visibility, line locations.

### Declaration (codemap/mod.rs)
A single extracted item: function, struct, enum, trait, impl, type alias, const, interface, class or module.

### PithResult (builder.rs)
What `Pith::build` returns: tree, codemaps, selected files, skipped files and unmatched patterns, all in tree order.

## Processing Model

### Tree First
- `scan_tree()` walks the directory and builds the full, sorted tree in memory
- `walk()` is the streaming alternative for library users: `impl Iterator<Item = Result<WalkEntry, WalkError>>`

### Parallelism
- Files are read and parsed with rayon's `par_iter()`, each independently
- Results are collected in tree order, so output is deterministic
- Extraction threads reserve 64 MB stacks, for deeply nested source

### Error Handling
- Parse failures are recorded in the codemap, not returned as errors
- Files that cannot be used are reported as skipped
- Propagate with `?`, no catch-all handlers
- Module-specific error types via `thiserror`

## API Styles

### Functions
```rust
let codemaps = extract_from_path("./project", &ExtractOptions::default())?;
let rust = extract_languages("./project", &[Language::Rust], &ExtractOptions::with_docs())?;
let tree = tree_from_path("./project")?;
```

### Builder
```rust
let result = Pith::new("./project")
    .languages(&[Language::Rust, Language::TypeScript])
    .include_docs(true)
    .select(["src/api/*.rs"])
    .build()?;

println!("{}", result.format(&OutputOptions::full_context()));
```

| Method | Default | Description |
|--------|---------|-------------|
| `languages` | all | Languages to extract |
| `include_docs` | `false` | Extract doc comments |
| `include_private` | `true` | Extract private items. For the equivalent of `--public`, set it to `false` and `OutputOptions::public_only` to `true` |
| `include_tests` | `false` | Extract Rust items under `cfg(test)` |
| `select` | none | Files to include in full |
| `encoding` | `Cl100kBase` | Encoding for token counts |
| `include_hidden` | `false` | List hidden files |
| `max_depth` | unlimited | Directory depth |
| `count_lines` | `true` | Count lines of every file |

Finish with `build()`, `extract()` (codemaps only), `tree()` or `count_tokens()`.

`result.total_tokens()` is the total `pith context` prints for the same options.

## Output Modes

| Command | Output |
|---------|--------|
| `pith tree <PATH>` | File tree with metadata |
| `pith codemap <PATH>` | Extracted API signatures |
| `pith context <PATH>` | Full context (tree + codemaps + selected files) |
| `pith tokens <PATH>` | Token counts |
| `pith languages` | Supported languages |
| `pith completions <SHELL>` | Shell completions |

## Token Counting

Uses tiktoken-rs with configurable encoding:
- `cl100k_base` (default): GPT-4, ChatGPT
- `o200k_base`: GPT-4o

Fallback to `len / 4`, rounded up, if tiktoken unavailable.

## Ignore Patterns

Priority order, highest first:
1. `.pithignore` (pith-specific, any directory)
2. `.ignore`
3. `.gitignore`
4. `.git/info/exclude`
5. Global gitignore

All handled by the `ignore` crate.
