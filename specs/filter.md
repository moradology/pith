# Filter Specification

## Purpose

Determine which files should be processed for codemap extraction using a layered filtering approach.

## Filtering Layers

```
     ┌─────────────────────────────────────────┐
     │ 1. Blocklist (instant skip)             │
     │    .png .jpg .wasm .so .exe .zip .lock  │
     ├─────────────────────────────────────────┤
     │ 2. Extension allowlist (attempt parse)  │
     │    .rs .ts .tsx .js .jsx .py .go        │
     ├─────────────────────────────────────────┤
     │ 3. Heuristics (before parsing)          │
     │    - Null bytes → binary                │
     │    - Mostly long lines → minified       │
     │    - Marked in header → generated       │
     └─────────────────────────────────────────┘
```

## Types

### FilterResult

```rust
pub enum FilterResult {
    Accept(Language),
    Reject(RejectReason),
}

pub enum RejectReason {
    BlocklistedExtension,
    UnknownExtension,
    NoExtension,
    BinaryContent,
    MinifiedContent,
    GeneratedFile,
    NotUtf8,
    Unreadable,
}
```

`should_process` never returns `NotUtf8` or `Unreadable`; the builder and walker use them to report files they could not load.

### Language

```rust
pub enum Language { Rust, TypeScript, Tsx, JavaScript, Jsx, Python, Go }
```

| Method | Returns |
|--------|---------|
| `Language::all()` | Every language |
| `extensions()` | Its extensions, without dot |
| `includes(other)` | Whether filtering by it keeps `other`: itself, plus Tsx for TypeScript and Jsx for JavaScript |

It parses from its name or from `rs`, `ts`, `js` or `py`.

## Functions

### should_process

```rust
pub fn should_process(path: &Path, content: Option<&[u8]>) -> FilterResult
```

**Preconditions:**
- `path` is a file path
- `content` is the whole file, or None to skip heuristics. A prefix can look minified when the file is not

**Postconditions:**
- Returns `Accept(language)` if file should be processed
- Returns `Reject(reason)` otherwise

### passes_extension_filter

```rust
pub fn passes_extension_filter(path: &Path) -> Option<Language>
```

**Postconditions:**
- Returns the language if `should_process(path, None)` accepts the file

### is_blocklisted / is_blocklisted_filename / is_blocklisted_path

```rust
pub fn is_blocklisted(extension: &str) -> bool
pub fn is_blocklisted_filename(filename: &str) -> bool
pub fn is_blocklisted_path(path: &Path) -> bool
```

**Postconditions:**
- Return `true` if the extension, the file name, or either of them is in the blocklist

### detect_language

```rust
pub fn detect_language(path: &Path) -> Option<Language>
```

**Postconditions:**
- Returns `Some(language)` if extension maps to supported language
- Returns `None` otherwise

### is_binary

```rust
pub fn is_binary(content: &[u8]) -> bool
```

**Postconditions:**
- Returns `true` if content contains null bytes

### is_minified

```rust
pub fn is_minified(content: &[u8]) -> bool
```

**Postconditions:**
- Returns `true` if long lines make up most of the content

### is_generated

```rust
pub fn is_generated(content: &[u8]) -> bool
```

**Postconditions:**
- Returns `true` if the header comment marks the file as generated

## Extension Blocklist

Always rejected:

### Binary Formats
```
.png .jpg .jpeg .gif .webp .ico .svg .bmp .tiff
.wasm .so .dll .dylib .exe .bin .o .a .lib .pyc .pyo
.zip .tar .gz .bz2 .xz .7z .rar .tgz
.pdf .doc .docx .xls .xlsx .ppt .pptx
.mp3 .mp4 .wav .avi .mov .mkv .flac .ogg
.ttf .otf .woff .woff2 .eot
.db .sqlite .sqlite3
```

### Lock Files
```
.lock
package-lock.json
yarn.lock
pnpm-lock.yaml
Cargo.lock
poetry.lock
Gemfile.lock
composer.lock
```

### Other
```
.map
```

Names whose stem ends in `.min` (`bundle.min.js`, `site.min.css`) are rejected as `MinifiedContent`. Type declarations (`.d.ts`) are processed as TypeScript.

The blocklist also applies to `pith tokens`, to wildcards in `--select`, and to the tree of `pith context`, which only counts files with these extensions.

## Extension Allowlist

Extensions that are processed, mapped to languages:

| Extension | Language |
|-----------|----------|
| `.rs` | Rust |
| `.ts`, `.mts`, `.cts` | TypeScript |
| `.tsx` | Tsx |
| `.js`, `.mjs`, `.cjs` | JavaScript |
| `.jsx` | Jsx |
| `.py`, `.pyi` | Python |
| `.go` | Go |

## Heuristics

### Binary Detection

Check for null bytes (0x00):

```rust
pub fn is_binary(content: &[u8]) -> bool {
    content.contains(&0)
}
```

**Rationale:** Text files should not contain null bytes. This catches accidentally included binary files.

### Minified Detection

Applies to JavaScript and TypeScript only. A line is long above 500 characters. Content is minified if all of these hold:

- More than 75% of its characters are in long lines
- Its average non-blank line is longer than 120 characters
- At most a tenth of it is spaces

Except when a single long line under 4096 characters stands beside at least 3 other lines.

**Rationale:** Minified files are long lines throughout. One long string in a hand-written file does not count, nor does a long but normally spaced export list, and in other languages long lines are data or prose.

### Generated File Detection

Check the first 60 lines, up to the first line of code, for a comment line that opens with a marker:

```rust
const GENERATED_MARKERS: &[&str] = &[
    "@generated",
    "auto-generated",
    "autogenerated",
    "automatically generated",
    "code generated by",
    "code generated from",
    "do not edit",
    "generated by",
    "generated from",
];
```

- Case is ignored, and so is a leading `This file is`, `This file was` or `This code was`
- Blank lines, shebangs and lines starting with `#[` may precede the header
- Code or prose that merely mentions a marker does not count, nor does `generated by` or `generated from` at the start of a line that continues a sentence
- Django migrations (`Generated by Django`) are exempt, since they are routinely edited

**Rationale:** Generated files (protobuf outputs, codegen) don't need codemaps.

## Full Algorithm

```rust
pub fn should_process(path: &Path, content: Option<&[u8]>) -> FilterResult {
    // Layer 1: Blocklist
    if is_blocklisted_path(path) {
        return FilterResult::Reject(RejectReason::BlocklistedExtension);
    }
    if path.extension().is_none() {
        return FilterResult::Reject(RejectReason::NoExtension);
    }
    if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
        if stem.to_lowercase().ends_with(".min") {
            return FilterResult::Reject(RejectReason::MinifiedContent);
        }
    }

    // Layer 2: Allowlist
    let Some(language) = detect_language(path) else {
        return FilterResult::Reject(RejectReason::UnknownExtension);
    };

    // Layer 3: Heuristics (if content provided)
    if let Some(content) = content {
        if is_binary(content) {
            return FilterResult::Reject(RejectReason::BinaryContent);
        }
        let minifiable = matches!(
            language,
            Language::JavaScript | Language::Jsx | Language::TypeScript | Language::Tsx
        );
        if minifiable && is_minified(content) {
            return FilterResult::Reject(RejectReason::MinifiedContent);
        }
        if is_generated(content) {
            return FilterResult::Reject(RejectReason::GeneratedFile);
        }
    }

    FilterResult::Accept(language)
}
```

## Edge Cases

### No Extension
Files without extensions are rejected with `NoExtension`.

### Multiple Extensions
Only the last extension matters: `file.test.ts` → `.ts` → TypeScript. The exception is `.min`.

### Case Sensitivity
Extensions are compared case-insensitively: `.RS` = `.rs`. Blocklisted file names are case-sensitive.

### Empty Files
Empty files pass heuristics (no binary content, no long lines, no markers).

### Encodings
A UTF-8 BOM is ignored. Files in any other encoding, including UTF-16, are skipped with reason `NotUtf8`; they are not decoded.

### Very Large Files
The builder probes the first 64KB for null bytes, so large binaries are not loaded. The heuristics see the whole file.

## Integration with Builder

`Pith::build` applies the filter to every file in a wanted language and collects rejections in `PithResult::skipped`:

- Files without a supported language are not reported, as nothing was expected of them
- Selecting a file includes its source despite `MinifiedContent` or `GeneratedFile`, without a codemap and without reporting it
- Binary, non-UTF-8 and unreadable files cannot be selected

## Examples

### Accepted Files
```
src/main.rs          → Accept(Rust)
lib/utils.ts         → Accept(TypeScript)
components/App.tsx   → Accept(Tsx)
scripts/build.py     → Accept(Python)
cmd/server.go        → Accept(Go)
```

### Rejected Files
```
assets/logo.png      → Reject(BlocklistedExtension)
dist/bundle.min.js   → Reject(MinifiedContent)       // by name
vendor/lib.js        → Reject(MinifiedContent)       // mostly long lines
generated/proto.go   → Reject(GeneratedFile)         // opens with "// Code generated by"
README.md            → Reject(UnknownExtension)
Makefile             → Reject(NoExtension)
```
