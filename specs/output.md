# Output Specification

## Purpose

Format extracted codemaps, file trees, and metadata into a compact text format for LLM consumption and a machine-parseable one.

## Output Formats

### Text (Default)

Human and LLM readable. XML-like tags delimit sections; inside them, tokens go to source facts rather than markup. Declarations look like the source they came from, nested by indentation, behind a gutter of line ranges.

### JSON

Machine-parseable, suitable for programmatic access.

## Types

### OutputFormat

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OutputFormat {
    #[default]
    Xml,   // the text format
    Json,
}
```

### OutputOptions

```rust
pub struct OutputOptions {
    pub format: OutputFormat,
    pub include_tree: bool,
    pub include_codemaps: bool,
    pub include_selected_files: bool,
    pub include_summary: bool,
    pub public_only: bool,
    pub budget: Option<usize>,
}
```

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `format` | `OutputFormat` | `Xml` | Output format |
| `include_tree` | `bool` | `true` | Include file tree |
| `include_codemaps` | `bool` | `true` | Include codemaps |
| `include_selected_files` | `bool` | `false` | Include full file contents |
| `include_summary` | `bool` | `true` | Include token summary |
| `public_only` | `bool` | `false` | Only show public items, and say how many were left out. Set it whenever private items were not extracted |
| `budget` | `Option<usize>` | `None` | Reduce detail until the text fits; ignored for JSON |

Presets: `full_context()` (adds selected files), `codemap_only()` (codemaps and summary), `tree_only()`.

## Text Format

### File Tree Section

```
<file_map root="project">
Files with line counts. * = full source included below.

src/
  utils/
    helpers.rs 8
  lib.rs 33
  main.rs 6 *
tests/
  integration.rs 10
Cargo.toml 4 *
</file_map>
```

- `root` is the scan path, left out for the current directory. The root itself has no line
- Each file is followed by its line count, if it is text, and `*` if its source is included
- The `*` legend is only there when files are selected
- Symlinks show as `name -> target`
- Chains of directories that contain only one directory are folded into one line: `src/main/java/`
- Files with a blocklisted extension are counted per directory instead of listed, and so are more than 8 data files (`.json`, `.csv`, `.txt`, `.tif` and the like) with the same extension: `(10 .csv, 1 .lock)`. The same goes for more than 8 files without an extension that have digits in their names, such as hashes: `(39 without extension)`. Selected files are always listed, and so is source code in unsupported languages
- A directory below the depth a budget allows shows as `src/ (18 files)`, links included

### Codemaps Section

```
<codemaps>
Signatures without bodies, after their source line ranges.

## src/utils/helpers.rs
imports: std, std::path
6-8 pub fn read_file(path: &Path) -> io::Result<String>
      // Read a whole file.

## src/lib.rs
imports: std::collections, anyhow
8-12  pub struct Config { pub name: String, pub timeout: Duration, cache: HashMap<String, Output> }
        // Configuration for the processor
        impl Debug, Clone
16-18   pub fn new() -> Self
          // Create a new config with defaults
20-22   fn validate(&self) -> bool
28-33 pub async fn process<T: Display>(config: &Config, data: T) -> Result<Output> where T: Clone + Send
        // Process data according to config

## tests/integration.rs
imports: project {Config}
3-5 pub fn fixture() -> Config
tests: test_new

</codemaps>
```

Per file, in this order:

1. `## path`, relative to the scan root, or as given if `PATH` is a single file.
2. `! message` if the file did not fully parse
3. `imports:` with the sources imported from, each once, followed by the names taken from it if it belongs to the project: `crate::store {Get, Put}`. Paths are not resolved. Relative ones, `crate`, `self`, `super` and `@/` belong to the project, as do those that start with the name of a file or directory in the scan root or, up to the root of the git repository, beside it or its parents, or of a package (a directory with a `Cargo.toml`, `package.json`, `pyproject.toml` or `go.mod`) one level below those. For `@scope/name`, either part may be that name. In Python, modules within a package do not count, as an absolute import cannot start with them: `io/rasterio.py` does not make `rasterio` part of the project. Sources from the project come first and are never cut, the others only after 1,000 bytes. With `--public`, only the sources are listed
4. Re-exports as written: imports starting with `export`, `module.exports` or `pub `, after any attributes, and without `--public` those for other files, such as `pub(crate) use`
5. Declarations. Their lines of more than 1,000 bytes are cut and end in ` ...`
6. In secondary files (see [Fitting a Budget](#fitting-a-budget)), `constants:` with the names of top-level constants that are not private, and `tests:` with those of top-level test functions, instead of a line each. With docs included, documented ones keep their line. Elsewhere, Rust tests are marked: `#[test] fn a()`
7. `private:` with the `name:line` of private items without a line of their own. That is all of them in secondary files, and otherwise only due to a budget
8. `.. 3 private` with the number of declarations left out by `--public`, members included. Rust items that exist only under `cfg(test)` are not counted without `--include-tests`. A list of names ends in `+3 private` instead. Before that, `+2 re-exports` counts the names passed on, if they are not listed

Traits implemented by hand have the line of their `impl`: `impl Debug, Drop:40`. Secondary files come after all others.

A private `mod name;` is not shown, as the file it stands for has a block of its own.

The root is in the `<file_map>` tag. Without a tree, it is in this section's: `<codemaps root="project">`. If any item is shown only by name, the legend adds `` `name:line` stands for an item shown only by name. ``

A file with nothing to show, or with nothing but imports, has no block, nor has, with `--public`, a secondary file that is private throughout, and is visible in the tree. Without a tree, such files are listed at the end:

```
Nothing to show: empty.rs
```

**Selected files have no codemap here**, since their source says more.

### Selected Files Section

```
<selected_files>
<file path="src/main.rs" lines="6">
use project::{process, Config};

fn main() {
    let config = Config::new();
    println!("{}", config.name);
}
</file>
</selected_files>
```

Contents are verbatim, neither escaped nor cut. A newline is added if the file does not end with one.

### Token Summary Section

```
<token_summary>
Total: 388 tokens (file map 60, codemaps 211, selected files 87)
</token_summary>
```

The total is the exact count of the whole output, this section included. Empty sections are left out of the breakdown. With a budget, a second line says what was cut:

```
<token_summary>
Total: 219 tokens (file map 34, codemaps 140)
Cut to fit 230 tokens: 1 file names only; tree cut at depth 1
</token_summary>
```

A file counts under the most detail that shows the same text, so one that lost nothing is not mentioned. The labels are `without imports and docs` (`Bare` below), `private items by name only` (`Shared`), `names only` (`Index`), `shared names only` (`Names`) and `no codemap`. Or the line says that nothing was cut:

```
Budget: 5,000 tokens, nothing cut
```

If the output still does not fit, another line follows:

```
Over budget: selected files and the top of the tree are never cut
```

## Fitting a Budget

If the whole output fits, nothing is cut. If it fits only without the line that says so, that line is left out. Otherwise:

1. **Selected files** are included in full. They and 130 tokens for the summary are taken off the budget first. Below a budget of 2,000 tokens, 45, 65 and 90 are tried before that.
2. **The tree** gets up to a quarter of what is left. If it needs more, it is cut at the greatest depth that fits. The top level is always shown. A cut tree has no license files below the top level.
3. **Codemaps** get the rest, and if they leave room, the tree is cut again with that added.

Codemaps are rendered at one of five levels of detail:

| Detail | Shows |
|--------|-------|
| Full | Everything that was extracted |
| Bare | No imports or docs |
| Shared | Private items only as `name:line` |
| Index | All items as `name:line`, with methods after their type and re-exports at the end: `Store:12 {get:20, put:31}, exports: crate::x {A}`. Private ones follow on a line of their own: `private: helper:40` |
| Names | `name:line` of top-level items that other files can use, with the number of re-exports and private items. Without such items, the re-exports or private items themselves |

All start left out, and are raised step by step while there is room:

| Step | Primary files | Secondary files |
|------|---------------|-----------------|
| 1 | Names | left out |
| 2 | Index | left out |
| 3 | Shared | left out |
| 4 | Shared | Names |
| 5 | Bare | Names |
| 6 | Bare | Index |
| 7 | Full | Shared |
| 8 | Full | Full |

Within a step, files that many others import come first, as do large ones, 200 lines counting as much as one import, and among similar ones those closest to the root. Imports are not resolved: an import counts for the files named like its last part or, in Rust and Python, like a name it takes (`from . import models`), and if there are several, for those closest to the importing file. Entry points such as `lib.rs`, `index.ts` and `__init__.py` get a small head start, as their own package rarely imports them.

A file that does not fit is passed over. If a primary file was passed over, secondary files are not raised in that step. The steps run three times: first no codemap may take more than a quarter of the room, so that one huge file does not crowd out the rest, then that limit is lifted, and at last secondary files may use what no primary file can. Before all that, Names may take up to half of the room, so that a large main file is not missing while others gain detail.

Secondary files are those below a directory named `test`, `tests`, `__tests__`, `spec`, `testdata`, `fixtures`, `example`, `examples`, `bench`, `benches`, `benchmarks`, `scripts` or `vendor`, and those named like `test.*`, `tests.*`, `test_*`, `*_test.*`, `*_tests.*`, `*.test.*`, `*.spec.*` or `conftest.*`. Only the path below the scan root counts, and a single file given as `PATH` is always primary.

Items with a non-public visibility other than `private` and `protected`, such as `pub(crate)`, count as usable by other files. A type is followed by the traits of the project it implements: `Cache:8 impl Evict:60`. A type from another file that gets methods here shows as `impl Name:3 {method:5}`. With `--public`, only public items take part at every level.

## JSON Format

### Full Output Structure

`pith context project --json --include-docs --public --select src/main.rs`, shortened:

```json
{
  "tree": {
    "name": "project",
    "path": "project",
    "kind": "directory",
    "children": [
      {
        "name": "src",
        "path": "project/src",
        "kind": "directory",
        "children": [
          {
            "name": "main.rs",
            "path": "project/src/main.rs",
            "kind": "file",
            "extension": "rs",
            "size": 112,
            "lines": 6,
            "language": "rust",
            "selected": true,
            "has_codemap": true
          }
        ]
      }
    ]
  },
  "codemaps": [
    {
      "path": "project/src/lib.rs",
      "language": "rust",
      "imports": [
        {
          "source": "std::collections",
          "items": ["HashMap"],
          "statement": "use std::collections::HashMap"
        },
        {
          "source": "anyhow",
          "items": ["Result"],
          "statement": "use anyhow::Result"
        }
      ],
      "declarations": [
        {
          "kind": "struct",
          "name": "Config",
          "signature": "pub struct Config",
          "visibility": "pub",
          "location": { "start_line": 8, "end_line": 12 },
          "doc": "Configuration for the processor",
          "fields": [
            { "name": "name", "type": "String", "visibility": "pub" },
            { "name": "timeout", "type": "Duration", "visibility": "pub" }
          ],
          "methods": [
            {
              "kind": "function",
              "name": "new",
              "signature": "pub fn new() -> Self",
              "visibility": "pub",
              "location": { "start_line": 16, "end_line": 18 },
              "is_async": false,
              "doc": "Create a new config with defaults"
            }
          ],
          "implements": ["Debug", "Clone"]
        },
        {
          "kind": "function",
          "name": "process",
          "signature": "pub async fn process<T: Display>(config: &Config, data: T) -> Result<Output> where T: Clone + Send",
          "visibility": "pub",
          "location": { "start_line": 28, "end_line": 33 },
          "is_async": true,
          "doc": "Process data according to config\n\nReturns an error when the config is invalid."
        }
      ],
      "hidden": 1
    }
  ],
  "selected_files": [
    {
      "path": "project/src/main.rs",
      "content": "use project::{process, Config};\n\nfn main() {\n...",
      "lines": 6,
      "tokens": 26
    }
  ],
  "summary": {
    "total_tokens": 1614,
    "tree_tokens": 456,
    "codemap_tokens": 901,
    "selected_tokens": 79,
    "file_breakdown": {
      "project/src/lib.rs": { "tokens": 447, "selected": false, "has_codemap": true },
      "project/src/main.rs": { "tokens": 150, "selected": true, "has_codemap": true },
      "project/src/utils/helpers.rs": { "tokens": 223, "selected": false, "has_codemap": true },
      "project/tests/integration.rs": { "tokens": 143, "selected": false, "has_codemap": true }
    }
  }
}
```

Fields without a value are left out, as are empty lists other than `imports` and `declarations`.

**Tree nodes:**
- `kind` is `directory`, `file` or `symlink`; a symlink has a `target`
- `selected` and `has_codemap` are only present when `true`

**Codemaps:**
- `parse_error` is present if the file did not fully parse
- `hidden` is present if `--public` left declarations out
- Selected files keep their codemap, unlike in text

**Declarations:** `kind`, `name`, `signature`, `visibility` and `location` are always present.

| `kind` | Further fields |
|--------|----------------|
| `function` | `is_async`, `is_test` if it is one |
| `struct` | `fields`, `methods`, `implements` |
| `enum` | `variants`, `methods`, `implements` |
| `trait`, `interface` | `members`, each with `signature` and `doc` |
| `impl`, `class`, `module` | `methods`, holding every nested declaration, not only methods |
| `type_alias` | `target` |
| `const` | `type`, if declared |

`visibility` is `pub`, `private`, `pub(crate)`, `pub(super)`, `pub(in path)` or `protected`.

**Summary:** Token counts are those of the JSON text itself. `file_breakdown` has the tokens a file contributes to it: its codemap plus, if selected, its content. `selected_files[].tokens` counts the file's content alone.

### Codemap-Only JSON

`pith codemap --json` has `codemaps` and `summary`, with `tree_tokens` and `selected_tokens` 0.

### Tree-Only JSON

`pith tree --json` prints the root node itself, without a `tree` key or a summary:

```json
{
  "name": "project",
  "path": "project",
  "kind": "directory",
  "children": [...]
}
```

## Functions

### format_output

```rust
pub fn format_output(
    tree: Option<&FileNode>,
    codemaps: &[Codemap],
    selected_files: &[SelectedFile],
    options: &OutputOptions,
    encoding: Encoding,
) -> String
```

**Preconditions:**
- Paths in codemaps and selected_files are spelled as in the tree

**Postconditions:**
- Returns formatted string in requested format
- Sections omitted if options disable them, or if they are empty

`PithResult::format(&options)` calls it with everything the builder collected.

### format_tree_json

```rust
pub fn format_tree_json(tree: &FileNode) -> String
```

## Rendering Rules

### Visibility Filtering

When `public_only = true`:

- Only show public declarations, at every level
- In text, hidden fields leave a `..` behind: `pub struct Config { pub name: String, .. }`, and other hidden declarations are counted at the end of the file's block
- In JSON, `hidden` on the codemap counts the declarations left out; private fields are left out without a trace

### Line Numbers

- Text: a gutter with `8-12`, or `15` for a single line, aligned per file
- JSON: `{ "start_line": 8, "end_line": 12 }`

Fields, variants, and trait and interface members have none.

### Bodies

Fields and variants follow their declaration as `{ a, b }` if that takes at most 100 bytes, and get a line each otherwise. Trait and interface members always get a line each.

### Doc Comments

When included:
- Text: the first paragraph only, as `//` lines below the item. Fields get a line each if any visible one has a doc. Docs of Rust enum variants are part of the variant: `Running /* It runs. */`
- JSON: the whole text in `"doc"`

### Signatures

Full signatures preserved on one line, see [codemap.md](codemap.md#signature-formatting-rules).

### Implemented Traits

`impl Debug, Clone` below a type lists the traits it implements in the same file, derives included.

## Token Counting for Output

The text is counted in pieces: each file's codemap, each selected file and the parts between them. Every piece ends with a newline and starts with neither whitespace nor `/`, where a token always ends, so their counts add up to that of the whole. JSON is cut after the lines that end a section or a file, for the same reason.

The summary counts itself, so it is rendered repeatedly until its size is stable.

## Formatting Details

### Number Formatting

Used in the token summary:

| Value | Display |
|-------|---------|
| 1234 | 1,234 |
| 1234567 | 1,234,567 |

### Path Display

- In text, relative to the scan root, which the first section names in `root="..."` unless it is the current directory
- In JSON, `pith tree` and `pith tokens`, the scan path plus the path below it
- No leading `./`
- In the tree section, names only

## Examples

### Codemap Only

```
<codemaps>
Signatures without bodies, after their source line ranges.

## project/src/utils/helpers.rs
imports: std, std::path
6-8 pub fn read_file(path: &Path) -> io::Result<String>

</codemaps>

<token_summary>
Total: 74 tokens (codemaps 54)
</token_summary>
```

### Full Context

`pith context project --include-docs --select src/main.rs --select Cargo.toml`:

```
<file_map root="project">
Files with line counts. * = full source included below.

src/
  utils/
    helpers.rs 8
  lib.rs 33
  main.rs 6 *
tests/
  integration.rs 10
Cargo.toml 4 *
</file_map>

<codemaps>
Signatures without bodies, after their source line ranges.

## src/utils/helpers.rs
imports: std, std::path
6-8 pub fn read_file(path: &Path) -> io::Result<String>
      // Read a whole file.

## src/lib.rs
imports: std::collections, anyhow
8-12  pub struct Config { pub name: String, pub timeout: Duration, cache: HashMap<String, Output> }
        // Configuration for the processor
        impl Debug, Clone
16-18   pub fn new() -> Self
          // Create a new config with defaults
20-22   fn validate(&self) -> bool
28-33 pub async fn process<T: Display>(config: &Config, data: T) -> Result<Output> where T: Clone + Send
        // Process data according to config

## tests/integration.rs
imports: project {Config}
3-5 pub fn fixture() -> Config
tests: test_new

</codemaps>

<selected_files>
<file path="src/main.rs" lines="6">
use project::{process, Config};

fn main() {
    let config = Config::new();
    println!("{}", config.name);
}
</file>
<file path="Cargo.toml" lines="4">
[package]
name = "project"
version = "0.1.0"
edition = "2021"
</file>
</selected_files>

<token_summary>
Total: 388 tokens (file map 60, codemaps 211, selected files 87)
</token_summary>
```

## Serde Serialization

For JSON output, use serde with private mirror types:

```rust
#[derive(Serialize)]
struct JsonOutput {
    #[serde(skip_serializing_if = "Option::is_none")]
    tree: Option<JsonTree>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    codemaps: Vec<JsonCodemap>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    selected_files: Vec<JsonSelectedFile>,
    #[serde(skip_serializing_if = "Option::is_none")]
    summary: Option<JsonSummary>,
}
```

Use `serde_json::to_string_pretty` for human-readable JSON.
