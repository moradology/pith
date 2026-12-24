# CLI Specification

## Overview

```
Generate optimized codebase context for LLMs

Usage: pith <COMMAND>

Commands:
  tree         Display file tree with metadata
  codemap      Extract API signatures from source files
  context      Generate full context (tree + codemaps)
  tokens       Count tokens for text files, except lock files and *.min.*
  languages    Show supported languages
  completions  Generate shell completions
  help         Print this message or the help of the given subcommand(s)

Options:
  -h, --help     Print help
  -V, --version  Print version
```

`PATH` is a directory or a single file. In the text of `codemap` and `context`, paths are relative to it, and the first section names it: `pith codemap project` prints `<codemaps root="project">` and `## src/lib.rs`. A single file is shown by its path as given: `pith codemap project/src/lib.rs` prints `## project/src/lib.rs`. In JSON, `pith tokens` and warnings, paths are the scan path plus the path below it, without a leading `./`: `project/src/lib.rs`.

## Commands

### tree

Display file tree with optional metadata.

```
Usage: pith tree [OPTIONS] [PATH]

Arguments:
  [PATH]  Root directory to scan [default: .]

Options:
      --json                   Output as JSON
      --no-metadata            Hide file sizes and line counts
      --include-hidden         Include hidden files and directories (never .git)
      --max-depth <MAX_DEPTH>  Maximum directory depth
  -h, --help                   Print help
```

**Examples:**

```bash
# Basic tree
pith tree ./project

# JSON output
pith tree ./project --json

# Limited depth
pith tree ./project --max-depth 3

# Include hidden files
pith tree ./project --include-hidden
```

**Output (default):**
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

**Output (JSON):** the root node itself, see [output.md](output.md#tree-only-json).
```json
{
  "name": "project",
  "path": "project",
  "kind": "directory",
  "children": [...]
}
```

### codemap

Extract API signatures from source files.

```
Usage: pith codemap [OPTIONS] [PATH]

Arguments:
  [PATH]  Root directory to scan [default: .]

Options:
      --json                 Output as JSON
      --include-docs         Include doc comments
      --public               Only show the public API, as seen from outside the project
      --include-tests        Include Rust code that only exists in test builds
      --encoding <ENCODING>  Token encoding for token summary [default: cl100k] [possible values: cl100k, o200k]
      --budget <TOKENS>      Reduce detail until the output fits this many tokens, least important files first
      --lang <LANG>          Filter to specific language(s); typescript includes tsx, javascript includes jsx [possible values: rust, typescript, tsx, javascript, jsx, python, go]
  -h, --help                 Print help
```

Private items are shown by default, as the usual reader is about to work on the code. `--include-private`, which older versions needed for that, is still accepted without `--public` but has no effect. It used to add Rust items under `#[cfg(test)]` as well, which now takes `--include-tests`. With `--public`, `--include-tests` only adds public ones.

`--budget` cannot be combined with `--json`. How it cuts is described in [output.md](output.md#fitting-a-budget).

`--lang` takes a comma-separated list and can be repeated. `rs`, `ts`, `js` and `py` are accepted as aliases. `tsx` and `jsx` are narrower filters; there is no way to ask for `.ts` without `.tsx`.

**Examples:**

```bash
# All codemaps
pith codemap ./project

# Rust only
pith codemap ./project --lang rust

# One file or directory, with docs
pith codemap ./project/src/utils --include-docs

# Only what other projects can use
pith codemap ./project --public

# JSON for programmatic use
pith codemap ./project --json
```

**Output (default):**
```
<codemaps root="project">
Signatures without bodies, after their source line ranges.

## src/utils/helpers.rs
imports: std, std::path
6-8 pub fn read_file(path: &Path) -> io::Result<String>

## src/lib.rs
imports: std::collections, anyhow
8-12  pub struct Config { pub name: String, pub timeout: Duration, cache: HashMap<String, Output> }
        impl Debug, Clone
16-18   pub fn new() -> Self
20-22   fn validate(&self) -> bool
28-33 pub async fn process<T: Display>(config: &Config, data: T) -> Result<Output> where T: Clone + Send

## src/main.rs
imports: project {process, Config}
3-6 fn main()

## tests/integration.rs
imports: project {Config}
3-5 pub fn fixture() -> Config
tests: test_new

</codemaps>

<token_summary>
Total: 222 tokens (codemaps 202)
</token_summary>
```

### context

Generate full context including tree, codemaps and the source of selected files.

```
Usage: pith context [OPTIONS] [PATH]

Arguments:
  [PATH]  Root directory to scan [default: .]

Options:
      --json                 Output as JSON
      --include-docs         Include doc comments
      --public               Only show the public API, as seen from outside the project
      --include-tests        Include Rust code that only exists in test builds
      --encoding <ENCODING>  Token encoding for token summary [default: cl100k] [possible values: cl100k, o200k]
      --select <PATTERN>     Include the full content of matching text files. Takes a path or a glob, relative to PATH or as displayed; `*` does not match `/`, `**` does, and a leading `!` excludes. Can be repeated
      --budget <TOKENS>      Reduce detail until the output fits this many tokens, least important files first
      --lang <LANG>          Filter to specific language(s); typescript includes tsx, javascript includes jsx [possible values: rust, typescript, tsx, javascript, jsx, python, go]
  -h, --help                 Print help
```

`--budget` cannot be combined with `--json`. How it cuts is described in [output.md](output.md#fitting-a-budget). `--lang` filters codemaps, not the file tree or `--select`.

**Examples:**

```bash
# Full context
pith context ./project

# With selected files
pith context ./project --select "src/**/*.rs"

# Fit a token budget
pith context ./project --budget 20000

# JSON output
pith context ./project --json
```

**Output** of `pith context project --select "src/utils/*.rs"`:
```
<file_map root="project">
Files with line counts. * = full source included below.

src/
  utils/
    helpers.rs 8 *
  lib.rs 33
  main.rs 6
tests/
  integration.rs 10
Cargo.toml 4
</file_map>

<codemaps>
Signatures without bodies, after their source line ranges.

## src/lib.rs
imports: std::collections, anyhow
8-12  pub struct Config { pub name: String, pub timeout: Duration, cache: HashMap<String, Output> }
        impl Debug, Clone
16-18   pub fn new() -> Self
20-22   fn validate(&self) -> bool
28-33 pub async fn process<T: Display>(config: &Config, data: T) -> Result<Output> where T: Clone + Send

## src/main.rs
imports: project {process, Config}
3-6 fn main()

## tests/integration.rs
imports: project {Config}
3-5 pub fn fixture() -> Config
tests: test_new

</codemaps>

<selected_files>
<file path="src/utils/helpers.rs" lines="8">
use std::fs;
use std::io;
use std::path::Path;

/// Read a whole file.
pub fn read_file(path: &Path) -> io::Result<String> {
    fs::read_to_string(path)
}
</file>
</selected_files>

<token_summary>
Total: 329 tokens (file map 60, codemaps 167, selected files 72)
</token_summary>
```

### tokens

Count tokens of every text file, whatever its language. Binary files, lock files and other blocklisted names are left out silently; `*.min.*`, unreadable and non-UTF-8 files are left out with a warning. A file given as `PATH` is counted whatever its name.

```
Usage: pith tokens [OPTIONS] [PATH]

Arguments:
  [PATH]  Root directory or file to count [default: .]

Options:
      --json                 Output as JSON
      --encoding <ENCODING>  Token encoding [default: cl100k] [possible values: cl100k, o200k]
      --per-file             Show per-file breakdown
  -h, --help                 Print help
```

**Examples:**

```bash
# Total tokens
pith tokens ./project

# Per-file breakdown
pith tokens ./project --per-file

# Different encoding
pith tokens ./project --encoding o200k

# JSON output
pith tokens ./project --json --per-file
```

**Output (default):**
```
Total: 310 tokens
```

**Output (per-file):** in tree order
```
project/src/utils/helpers.rs: 48 tokens
project/src/lib.rs: 175 tokens
project/src/main.rs: 26 tokens
project/tests/integration.rs: 38 tokens
project/Cargo.toml: 23 tokens
Total: 310 tokens
```

**Output (JSON):** `files` only with `--per-file`
```json
{
  "total": 310,
  "encoding": "cl100k_base",
  "files": {
    "project/Cargo.toml": 23,
    "project/src/lib.rs": 175,
    "project/src/main.rs": 26,
    "project/src/utils/helpers.rs": 48,
    "project/tests/integration.rs": 38
  }
}
```

### languages

Show supported languages and their extensions.

```
Usage: pith languages [OPTIONS]

Options:
      --json  Output as JSON
  -h, --help  Print help
```

**Output (default):**
```
Supported languages:
  rust         .rs
  typescript   .ts, .mts, .cts
  tsx          .tsx
  javascript   .js, .mjs, .cjs
  jsx          .jsx
  python       .py, .pyi
  go           .go
```

**Output (JSON):** pretty-printed; condensed here
```json
{
  "languages": [
    { "extensions": [".rs"], "name": "rust" },
    { "extensions": [".ts", ".mts", ".cts"], "name": "typescript" },
    { "extensions": [".tsx"], "name": "tsx" },
    { "extensions": [".js", ".mjs", ".cjs"], "name": "javascript" },
    { "extensions": [".jsx"], "name": "jsx" },
    { "extensions": [".py", ".pyi"], "name": "python" },
    { "extensions": [".go"], "name": "go" }
  ]
}
```

### completions

Generate shell completions, see [Shell Completion](#shell-completion).

## Global Options

| Flag | Description |
|------|-------------|
| `-h, --help` | Print help information (every command) |
| `-V, --version` | Print version information (`pith` itself only) |
| `--json` | Output as JSON (every command except `completions`) |

## Exit Codes

| Code | Meaning |
|------|---------|
| 0 | Success |
| 1 | General error |
| 2 | Invalid arguments, including a bad `--select` pattern |
| 3 | Path not found |
| 4 | Permission denied on the scan path |
| 5 | Nothing to output: no codemap and no selected file |

`tree` and `tokens` succeed on an empty directory. A reader that closes the pipe early, such as `head`, is not an error.

## Piping and Redirection

Primary use case is stdout piping to LLMs:

```bash
# Pipe to LLM CLI
pith context ./project | llm "Analyze this codebase"

# Save to file
pith context ./project > context.txt

# Combine with other tools
pith codemap ./project --json | jq '.codemaps[].path'
```

## Select Patterns

`--select` accepts paths and glob patterns, matched against the path below `PATH`, the path as displayed, and the absolute path:

| Pattern | Matches |
|---------|---------|
| `src/lib.rs` | That file |
| `src` or `src/` | All files below `src/` |
| `*.rs` | All .rs files in root |
| `**/*.rs` | All .rs files recursively |
| `src/**/*.rs` | All .rs files under src/ |
| `src/*.{rs,ts}` | .rs and .ts files in src/ |
| `!**/test_*.rs` | Exclude test files |

- `*` does not match `/`; `**` does.
- A pattern that is the path of an existing file or directory is taken literally, so `app/[slug].ts` works.
- Exclusions apply after all inclusions, whatever their order. Only exclusions is an error.
- Any text file in the file tree can be selected, with or without a supported language. Files that `context` does not list, being hidden or ignored, cannot. Nor can symlinks, shown as `name -> target`; select the target instead.
- Blocklisted names (lock files, images; see [filter.md](filter.md#extension-blocklist)) must be named exactly, not by wildcard or directory.
- Selecting a generated or minified file overrides that heuristic for its source, but it still gets no codemap.
- A pattern that selects nothing is a warning.

## Implementation with clap

```rust
use clap::{Parser, Subcommand, ValueEnum};
use clap_complete::Shell;

#[derive(Parser)]
#[command(name = "pith")]
#[command(about = "Generate optimized codebase context for LLMs")]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Display file tree with metadata
    Tree {
        /// Root directory to scan
        #[arg(default_value = ".")]
        path: PathBuf,

        /// Output as JSON
        #[arg(long)]
        json: bool,

        /// Hide file sizes and line counts
        #[arg(long)]
        no_metadata: bool,

        /// Include hidden files and directories (never .git)
        #[arg(long)]
        include_hidden: bool,

        /// Maximum directory depth
        #[arg(long)]
        max_depth: Option<usize>,
    },

    /// Extract API signatures from source files
    Codemap {
        /// Root directory to scan
        #[arg(default_value = ".")]
        path: PathBuf,

        /// Output as JSON
        #[arg(long)]
        json: bool,

        /// Include doc comments
        #[arg(long)]
        include_docs: bool,

        #[command(flatten)]
        view: ViewArgs,

        /// Token encoding for token summary
        #[arg(long, default_value = "cl100k")]
        encoding: EncodingArg,

        /// Reduce detail until the output fits this many tokens, least important files first
        #[arg(long, value_name = "TOKENS", conflicts_with = "json")]
        budget: Option<usize>,

        /// Filter to specific language(s); typescript includes tsx, javascript includes jsx
        #[arg(long, value_delimiter = ',')]
        lang: Vec<LanguageArg>,
    },

    /// Generate full context (tree + codemaps)
    Context {
        /// Root directory to scan
        #[arg(default_value = ".")]
        path: PathBuf,

        /// Output as JSON
        #[arg(long)]
        json: bool,

        /// Include doc comments
        #[arg(long)]
        include_docs: bool,

        #[command(flatten)]
        view: ViewArgs,

        /// Token encoding for token summary
        #[arg(long, default_value = "cl100k")]
        encoding: EncodingArg,

        /// Include the full content of matching text files. Takes a path or a glob,
        /// relative to PATH or as displayed; `*` does not match `/`, `**` does, and a
        /// leading `!` excludes. Can be repeated
        #[arg(long, value_name = "PATTERN")]
        select: Vec<String>,

        /// Reduce detail until the output fits this many tokens, least important files first
        #[arg(long, value_name = "TOKENS", conflicts_with = "json")]
        budget: Option<usize>,

        /// Filter to specific language(s); typescript includes tsx, javascript includes jsx
        #[arg(long, value_delimiter = ',')]
        lang: Vec<LanguageArg>,
    },

    /// Count tokens for text files, except lock files and *.min.*
    Tokens {
        /// Root directory or file to count
        #[arg(default_value = ".")]
        path: PathBuf,

        /// Output as JSON
        #[arg(long)]
        json: bool,

        /// Token encoding
        #[arg(long, default_value = "cl100k")]
        encoding: EncodingArg,

        /// Show per-file breakdown
        #[arg(long)]
        per_file: bool,
    },

    /// Show supported languages
    Languages {
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },

    /// Generate shell completions
    Completions {
        /// Shell to generate completions for
        #[arg(value_enum)]
        shell: Shell,
    },
}

#[derive(Clone, ValueEnum)]
enum LanguageArg {
    #[value(alias = "rs")]
    Rust,
    #[value(alias = "ts")]
    Typescript,
    Tsx,
    #[value(alias = "js")]
    Javascript,
    Jsx,
    #[value(alias = "py")]
    Python,
    Go,
}

#[derive(Clone, ValueEnum)]
enum EncodingArg {
    Cl100k,
    O200k,
}

/// Which declarations to show.
#[derive(Args)]
struct ViewArgs {
    /// Only show the public API, as seen from outside the project
    #[arg(long)]
    public: bool,

    /// Include Rust code that only exists in test builds
    #[arg(long)]
    include_tests: bool,

    /// Has no effect: private items are shown by default
    #[arg(long, hide = true, conflicts_with = "public")]
    include_private: bool,
}
```

## Error Output

Errors and warnings go to stderr, allowing stdout to be piped:

```bash
pith codemap ./nonexistent 2>/dev/null | llm "..."
```

Error format:
```
error: path not found: ./nonexistent
```

With `--json`, each stderr line is JSON too:
```json
{"error":"path not found: ./nonexistent"}
```

Files missing from the output are summarized in one warning, with up to three paths per reason:
```
warning: skipped 5 paths: binary content (mix/bin.rs); generated file (mix/gen.go); minified content (mix/dist/b.js, mix/dist/c.min.js); not UTF-8 (mix/u16.py)
```

Each `--select` pattern without a match gets its own:
```
warning: --select 'nope' matched no text file
```

Invalid arguments are reported by clap in its own format, also with `--json`.

## Shell Completion

Generate shell completions for bash, elvish, fish, powershell or zsh:

```bash
# Bash
pith completions bash > /etc/bash_completion.d/pith

# Zsh
pith completions zsh > ~/.zfunc/_pith

# Fish
pith completions fish > ~/.config/fish/completions/pith.fish
```

## Examples

### Quick Codebase Overview

```bash
pith tree . --no-metadata
```

### Get API Surface

```bash
pith codemap . --lang rust,typescript --public
```

### Full Context for LLM

```bash
pith context . | pbcopy  # macOS
pith context . | xclip   # Linux
```

### Largest Files

```bash
pith tokens . --per-file | grep -v '^Total: ' | sort -t: -k2 -n -r | head -10
```

### JSON Processing

```bash
# Get all top-level function names
pith codemap . --json | jq -r '.codemaps[].declarations[] | select(.kind == "function") | .name'

# Count declarations per file
pith codemap . --json | jq '.codemaps | map({path: .path, count: (.declarations | length)})'
```
