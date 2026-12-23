# pith

![pith](pith.png)

Generate structured codebase context for LLM consumption.

## What is pith?

Pith extracts the essential structure of a codebase into a format optimized for large language models. Rather than dumping raw source files, pith produces **codemaps**: AST-extracted declarations, imports, and signatures that capture what exists in your code without the implementation noise.

The output is designed for a language model to read:

- **Token efficiency**: declarations look like the source they came from, without markup around them. Images and piles of similar data files are counted, not listed
- **Precise pointers**: declarations carry their line ranges, so an agent can open exactly the lines it needs
- **No false impressions**: `..` marks what is private and not shown, `!` marks files that did not fully parse, and anything cut to fit a budget is stated
- **Selective disclosure**: full source only for the files you select, codemaps for everything around them

## Quick Start

```bash
# Generate context for current directory, copy to clipboard
pith context . | pbcopy

# Then paste into Claude, ChatGPT, or your LLM of choice

# Large project? Fit it into a token budget
pith context . --budget 20000 | pbcopy
```

## Supported Languages

| Language   | Extensions              |
|------------|-------------------------|
| Rust       | `.rs`                   |
| TypeScript | `.ts`, `.tsx`, `.mts`, `.cts` |
| JavaScript | `.js`, `.jsx`, `.mjs`, `.cjs` |
| Python     | `.py`, `.pyi`           |
| Go         | `.go`                   |

Extraction uses [tree-sitter](https://tree-sitter.github.io/) for accurate parsing.

## CLI Usage

### Commands

```
pith tree <PATH>       # Display file tree with metadata
pith codemap <PATH>    # Extract API signatures only
pith context <PATH>    # Full context: tree + codemaps + selected files
pith tokens <PATH>     # Count tokens for budget planning
pith languages         # Show supported languages
```

### Key Options

```
--select <PATTERN>     # Include full source for matching files (path or glob, repeatable)
--budget <TOKENS>      # Reduce detail until the output fits
--lang <LANG>          # Filter to specific language(s)
--json                 # Output as JSON (for programmatic use)
--include-docs         # Include doc comments (their first paragraph; all of it with --json)
--include-private      # Include private/internal items
```

`--select` takes text files, including ones without a codemap such as `Cargo.toml`. Hidden and ignored files cannot be selected, and lock files must be named exactly. `*` does not match `/`, `**` does, and a leading `!` excludes.

### Example: Generate context with selected files

```bash
pith context . --select "src/api/*.rs" --select Cargo.toml
```

### Example Output

```
<file_map>
Files with line counts. * = full source included below.

assets/
  (3 .png)
src/
  api/
    routes.rs 3 *
  db/
    queries.rs 22
  lib.rs 5
tests/
  app.rs 2
Cargo.toml 2 *
</file_map>

<codemaps>
Signatures without bodies, after their source line ranges.

## src/db/queries.rs
imports: sqlx, crate::models
6-9   pub struct Queries { pub pool: Pool<Postgres>, .. }
        impl Clone
12-14   pub async fn get_user(&self, id: i64) -> Result<User>
16-21   pub async fn list_posts(&self, limit: i32) -> Result<Vec<Post>>

## src/lib.rs
imports: api
3-5 pub fn create_app() -> Router

</codemaps>

<selected_files>
<file path="src/api/routes.rs" lines="3">
pub fn routes() -> Router {
    Router::new()
}
</file>
<file path="Cargo.toml" lines="2">
[package]
name = "blog"
</file>
</selected_files>

<token_summary>
Total: 279 tokens (file map 68, codemaps 121, selected files 60)
</token_summary>
```

## Understanding the Output

- **`<file_map>`**: The file tree with line counts. `*` marks files whose full source is included.
- **`<codemaps>`**: Per-file API signatures extracted via tree-sitter, behind a gutter of line ranges. Nested items are indented under their parent. `impl` lists implemented traits, and `.. 3 private` says how many private declarations were left out. `--include-private` adds them, along with Rust items under `#[cfg(test)]`, which are not counted. In test files, test functions and constants are listed by name.
- **`<selected_files>`**: Full source of files matching `--select`. Their codemaps are left out of text output, since the source says more.
- **`<token_summary>`**: The exact token count of the whole output (within a token or so per unbroken run of more than 4 KB), and what was cut to fit `--budget`.

Paths are relative to the scanned directory, which the first section names in `root="..."` unless it is the current one.

### How `--budget` cuts

Nothing is cut if everything fits. Otherwise files lose detail in steps: first imports and docs, then members, then line ranges and everything else but names, and finally the whole codemap. Tests, examples, scripts and vendored code go before the code they serve, and files that little else imports go before the modules the rest is built on. No single file crowds out the others. A file whose members were cut is marked `(members omitted)`. A file tree that takes more than its share is cut at a depth.

Selected files and the top level of the tree are never cut, so a very small budget can be exceeded. The summary says so when it happens.

### Skipped files

Generated, minified, binary and unreadable files get no codemap. pith reports source files it skipped on stderr, so stdout stays clean.

## Library Usage

```rust
use pith::{Pith, Language};

let result = Pith::new("./my-project")
    .languages(&[Language::Rust, Language::TypeScript])
    .include_docs(true)
    .build()?;

println!("Files: {}", result.codemaps.len());
println!("Tokens: {}", result.total_tokens());
```

Pith automatically respects `.gitignore` and `.pithignore` (same syntax, any directory, takes precedence).

## Limitations

- **Language coverage**: Currently supports Rust, TypeScript, JavaScript, Python, and Go. No C/C++, Java, Ruby, etc.
- **Partial parsing**: Syntactically invalid code may produce incomplete codemaps.
- **No semantic analysis**: Type resolution is not performed. Import paths are extracted as-is.

This is a young project. API may change between versions.

## Contributing

Issues and pull requests welcome. Please run `./scripts/ci.sh` (fmt + clippy + test) before submitting.

## License

MIT
