//! File filtering using layered blocklist/allowlist/heuristics.
//!
//! Determines which files should be processed for codemap extraction.

use std::path::{Path, PathBuf};
use thiserror::Error;

/// Errors that can occur during file filtering.
#[derive(Debug, Error)]
pub enum FilterError {
    #[error("failed to read file for heuristics: {path}")]
    ReadFailed { path: PathBuf },
}

/// Supported programming languages for codemap extraction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Language {
    Rust,
    TypeScript,
    Tsx,
    JavaScript,
    Jsx,
    Python,
    Go,
}

impl std::fmt::Display for Language {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Language::Rust => write!(f, "rust"),
            Language::TypeScript => write!(f, "typescript"),
            Language::Tsx => write!(f, "tsx"),
            Language::JavaScript => write!(f, "javascript"),
            Language::Jsx => write!(f, "jsx"),
            Language::Python => write!(f, "python"),
            Language::Go => write!(f, "go"),
        }
    }
}

impl std::str::FromStr for Language {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "rust" | "rs" => Ok(Language::Rust),
            "typescript" | "ts" => Ok(Language::TypeScript),
            "tsx" => Ok(Language::Tsx),
            "javascript" | "js" => Ok(Language::JavaScript),
            "jsx" => Ok(Language::Jsx),
            "python" | "py" => Ok(Language::Python),
            "go" => Ok(Language::Go),
            _ => Err(format!("unknown language: {}", s)),
        }
    }
}

impl Language {
    /// Get all supported languages.
    pub fn all() -> &'static [Language] {
        &[
            Language::Rust,
            Language::TypeScript,
            Language::Tsx,
            Language::JavaScript,
            Language::Jsx,
            Language::Python,
            Language::Go,
        ]
    }

    /// Get file extensions for this language.
    pub fn extensions(&self) -> &'static [&'static str] {
        match self {
            Language::Rust => &["rs"],
            Language::TypeScript => &["ts", "mts", "cts"],
            Language::Tsx => &["tsx"],
            Language::JavaScript => &["js", "mjs", "cjs"],
            Language::Jsx => &["jsx"],
            Language::Python => &["py", "pyi"],
            Language::Go => &["go"],
        }
    }

    /// Whether filtering by this language should keep files of `other`.
    ///
    /// TypeScript includes TSX and JavaScript includes JSX; the reverse is not
    /// true, so `Tsx` and `Jsx` are narrower filters.
    pub fn includes(self, other: Language) -> bool {
        self == other
            || matches!(
                (self, other),
                (Language::TypeScript, Language::Tsx) | (Language::JavaScript, Language::Jsx)
            )
    }
}

/// Result of filtering a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FilterResult {
    /// File accepted for processing with detected language.
    Accept(Language),
    /// File rejected with reason.
    Reject(RejectReason),
}

/// Reason why a file was rejected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RejectReason {
    /// Extension is in the blocklist (binary, lock file, etc.)
    BlocklistedExtension,
    /// Extension not in the allowlist of supported languages
    UnknownExtension,
    /// No extension on file
    NoExtension,
    /// File contains binary content (null bytes)
    BinaryContent,
    /// File appears to be minified (mostly very long lines)
    MinifiedContent,
    /// File appears to be generated (marked so in its header comment)
    GeneratedFile,
    /// File is text in an encoding other than UTF-8
    NotUtf8,
    /// File or directory could not be read
    Unreadable,
}

impl std::fmt::Display for RejectReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RejectReason::BlocklistedExtension => write!(f, "blocklisted extension"),
            RejectReason::UnknownExtension => write!(f, "unknown extension"),
            RejectReason::NoExtension => write!(f, "no extension"),
            RejectReason::BinaryContent => write!(f, "binary content"),
            RejectReason::MinifiedContent => write!(f, "minified content"),
            RejectReason::GeneratedFile => write!(f, "generated file"),
            RejectReason::NotUtf8 => write!(f, "not UTF-8"),
            RejectReason::Unreadable => write!(f, "unreadable"),
        }
    }
}

/// Extensions that are always rejected (binary, lock files, etc.)
const BLOCKLISTED_EXTENSIONS: &[&str] = &[
    // Images
    "png", "jpg", "jpeg", "gif", "webp", "ico", "svg", "bmp", "tiff", // Binary
    "wasm", "so", "dll", "dylib", "exe", "bin", "o", "a", "lib", "pyc", "pyo", // Archives
    "zip", "tar", "gz", "bz2", "xz", "7z", "rar", "tgz", // Documents
    "pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", // Media
    "mp3", "mp4", "wav", "avi", "mov", "mkv", "flac", "ogg", // Fonts
    "ttf", "otf", "woff", "woff2", "eot",  // Lock files
    "lock", // Source maps
    "map",  // Database
    "db", "sqlite", "sqlite3",
];

/// File names that are always rejected.
const BLOCKLISTED_FILENAMES: &[&str] = &[
    "package-lock.json",
    "yarn.lock",
    "pnpm-lock.yaml",
    "Cargo.lock",
    "poetry.lock",
    "Gemfile.lock",
    "composer.lock",
];

/// Openings of a header comment that mark a generated file, in lower case.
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

/// How many lines at the top of a file may hold a generated marker.
const HEADER_LINES: usize = 60;

/// Line length, in characters, that is unusual in hand-written code.
const MAX_LINE_LENGTH: usize = 500;

/// Check if an extension is blocklisted.
pub fn is_blocklisted(extension: &str) -> bool {
    let ext_lower = extension.to_lowercase();
    BLOCKLISTED_EXTENSIONS.contains(&ext_lower.as_str())
}

/// Check if a filename is blocklisted.
pub fn is_blocklisted_filename(filename: &str) -> bool {
    BLOCKLISTED_FILENAMES.contains(&filename)
}

/// Check if a path is blocklisted by its file name or extension.
pub fn is_blocklisted_path(path: &Path) -> bool {
    let name = path.file_name().and_then(|f| f.to_str());
    let extension = path.extension().and_then(|e| e.to_str());
    name.is_some_and(is_blocklisted_filename) || extension.is_some_and(is_blocklisted)
}

/// Detect language from file path based on extension.
pub fn detect_language(path: &Path) -> Option<Language> {
    let ext = path.extension()?.to_str()?.to_lowercase();

    for lang in Language::all() {
        if lang.extensions().contains(&ext.as_str()) {
            return Some(*lang);
        }
    }
    None
}

/// Check if content contains binary data (null bytes).
pub fn is_binary(content: &[u8]) -> bool {
    content.contains(&0)
}

/// Check if content appears to be minified: long lines make up most of it.
///
/// Judges the whole content, so pass all of it. One long string or import in an
/// otherwise ordinary file does not count.
pub fn is_minified(content: &[u8]) -> bool {
    /// A lone long line up to this size may be a string in a small module.
    const LONE_LINE: usize = 4096;

    let (mut total, mut long_chars) = (0, 0);
    let (mut long_lines, mut short_lines) = (0, 0);
    for line in content.split(|&b| b == b'\n') {
        // Characters, not bytes: skip UTF-8 continuation bytes.
        let chars = line.iter().filter(|&&b| b & 0xC0 != 0x80).count();
        total += chars;
        if chars > MAX_LINE_LENGTH {
            long_lines += 1;
            long_chars += chars;
        } else if !line.trim_ascii().is_empty() {
            short_lines += 1;
        }
    }

    // Prose and formatted code are full of spaces; minified code is not.
    let spaces = bytecount::count(content, b' ');
    if spaces * 10 > total {
        return false;
    }

    let mostly_long = long_chars * 4 > total * 3 && total > 120 * (long_lines + short_lines);
    let lone_string = long_lines == 1 && short_lines >= 3 && long_chars < LONE_LINE;
    mostly_long && !lone_string
}

/// Check if content is marked as generated in its header comment.
///
/// Only the comments before the first line of code count, and the marker has to
/// open a comment line, so code or prose that mentions a marker is not affected.
/// Django migrations are exempt: they are routinely edited.
pub fn is_generated(content: &[u8]) -> bool {
    let mut in_block_comment = false;
    // Whether the previous comment line left a sentence unfinished.
    let mut mid_sentence = false;

    for line in content.split(|&b| b == b'\n').take(HEADER_LINES) {
        let line = String::from_utf8_lossy(line);
        let line = line.trim_start_matches('\u{feff}').trim();
        // Blank lines, shebangs and Rust attributes may precede the header.
        if line.is_empty() || line.starts_with("#!") || line.starts_with("#[") {
            continue;
        }

        let is_comment = ["//", "/*", "#"].iter().any(|open| line.starts_with(open));
        if !in_block_comment && !is_comment {
            return false;
        }
        in_block_comment = (in_block_comment || line.starts_with("/*")) && !line.ends_with("*/");

        let text = line
            .trim_start_matches(['/', '*', '#', '!', '-', '=', ' ', '\t'])
            .to_lowercase();
        let text = ["this file is ", "this file was ", "this code was "]
            .iter()
            .find_map(|opening| text.strip_prefix(opening))
            .unwrap_or(&text);
        if text.starts_with("generated by django") {
            return false;
        }
        let wrapped = mid_sentence && text.starts_with("generated ");
        if !wrapped && GENERATED_MARKERS.iter().any(|m| text.starts_with(m)) {
            return true;
        }
        mid_sentence = text.ends_with(|c: char| c.is_alphanumeric() || c == ',');
    }
    false
}

/// Determine if a file should be processed for codemap extraction.
///
/// Uses a layered filtering approach:
/// 1. Extension blocklist (instant skip)
/// 2. Extension allowlist (supported languages)
/// 3. Content heuristics (binary, minified, generated)
///
/// # Arguments
///
/// * `path` - File path to check
/// * `content` - Optional file content for heuristics. Pass all of it: a prefix
///   can look minified when the file is not. Pass `None` to skip the checks.
///
/// # Examples
///
/// ```
/// use std::path::Path;
/// use pith::filter::{should_process, FilterResult, Language};
///
/// // Check by extension only
/// let result = should_process(Path::new("src/main.rs"), None);
/// assert!(matches!(result, FilterResult::Accept(Language::Rust)));
///
/// // Check with content heuristics
/// let content = b"fn main() {}";
/// let result = should_process(Path::new("src/main.rs"), Some(content));
/// assert!(matches!(result, FilterResult::Accept(Language::Rust)));
/// ```
pub fn should_process(path: &Path, content: Option<&[u8]>) -> FilterResult {
    // Layer 1: Blocklist
    if is_blocklisted_path(path) {
        return FilterResult::Reject(RejectReason::BlocklistedExtension);
    }
    if path.extension().is_none() {
        return FilterResult::Reject(RejectReason::NoExtension);
    }

    // Check for minified JS/CSS by filename pattern
    if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
        if stem.to_lowercase().ends_with(".min") {
            return FilterResult::Reject(RejectReason::MinifiedContent);
        }
    }

    // Layer 2: Allowlist (language detection)
    let Some(language) = detect_language(path) else {
        return FilterResult::Reject(RejectReason::UnknownExtension);
    };

    // Layer 3: Content heuristics (if content provided)
    if let Some(content) = content {
        if is_binary(content) {
            return FilterResult::Reject(RejectReason::BinaryContent);
        }

        // Only JavaScript and TypeScript are minified in practice; long lines in
        // other languages are data or prose in hand-written files.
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

/// Check if a path passes basic extension filtering (no content check).
///
/// Useful for quick filtering before reading file content.
pub fn passes_extension_filter(path: &Path) -> Option<Language> {
    match should_process(path, None) {
        FilterResult::Accept(lang) => Some(lang),
        FilterResult::Reject(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rust_file() {
        let result = should_process(Path::new("src/main.rs"), None);
        assert_eq!(result, FilterResult::Accept(Language::Rust));
    }

    #[test]
    fn test_typescript_file() {
        let result = should_process(Path::new("src/index.ts"), None);
        assert_eq!(result, FilterResult::Accept(Language::TypeScript));
    }

    #[test]
    fn test_tsx_file() {
        let result = should_process(Path::new("components/App.tsx"), None);
        assert_eq!(result, FilterResult::Accept(Language::Tsx));
    }

    #[test]
    fn test_javascript_file() {
        let result = should_process(Path::new("lib/utils.js"), None);
        assert_eq!(result, FilterResult::Accept(Language::JavaScript));

        let result = should_process(Path::new("lib/utils.mjs"), None);
        assert_eq!(result, FilterResult::Accept(Language::JavaScript));
    }

    #[test]
    fn test_python_file() {
        let result = should_process(Path::new("script.py"), None);
        assert_eq!(result, FilterResult::Accept(Language::Python));

        let result = should_process(Path::new("types.pyi"), None);
        assert_eq!(result, FilterResult::Accept(Language::Python));
    }

    #[test]
    fn test_go_file() {
        let result = should_process(Path::new("main.go"), None);
        assert_eq!(result, FilterResult::Accept(Language::Go));
    }

    #[test]
    fn test_blocklisted_extension() {
        let result = should_process(Path::new("image.png"), None);
        assert_eq!(
            result,
            FilterResult::Reject(RejectReason::BlocklistedExtension)
        );

        let result = should_process(Path::new("archive.zip"), None);
        assert_eq!(
            result,
            FilterResult::Reject(RejectReason::BlocklistedExtension)
        );
    }

    #[test]
    fn test_blocklisted_filename() {
        let result = should_process(Path::new("package-lock.json"), None);
        assert_eq!(
            result,
            FilterResult::Reject(RejectReason::BlocklistedExtension)
        );

        let result = should_process(Path::new("Cargo.lock"), None);
        assert_eq!(
            result,
            FilterResult::Reject(RejectReason::BlocklistedExtension)
        );
    }

    #[test]
    fn test_unknown_extension() {
        let result = should_process(Path::new("README.md"), None);
        assert_eq!(result, FilterResult::Reject(RejectReason::UnknownExtension));

        let result = should_process(Path::new("config.yaml"), None);
        assert_eq!(result, FilterResult::Reject(RejectReason::UnknownExtension));
    }

    #[test]
    fn test_no_extension() {
        let result = should_process(Path::new("Makefile"), None);
        assert_eq!(result, FilterResult::Reject(RejectReason::NoExtension));
    }

    #[test]
    fn test_minified_filename() {
        let result = should_process(Path::new("bundle.min.js"), None);
        assert_eq!(result, FilterResult::Reject(RejectReason::MinifiedContent));
    }

    #[test]
    fn test_binary_content() {
        let content = b"fn main() {\x00}";
        let result = should_process(Path::new("test.rs"), Some(content));
        assert_eq!(result, FilterResult::Reject(RejectReason::BinaryContent));
    }

    #[test]
    fn test_minified_content() {
        // Create a line longer than MAX_LINE_LENGTH
        let long_line = "x".repeat(MAX_LINE_LENGTH + 100);
        let content = format!("var x = {{\n{}\n}}", long_line);
        let result = should_process(Path::new("bundle.js"), Some(content.as_bytes()));
        assert_eq!(result, FilterResult::Reject(RejectReason::MinifiedContent));
    }

    #[test]
    fn test_long_line_in_handwritten_file_is_not_minified() {
        let prose = "word ".repeat(200);
        let py = format!("def f():\n    \"\"\"{prose}\"\"\"\n");
        assert_eq!(
            should_process(Path::new("a.py"), Some(py.as_bytes())),
            FilterResult::Accept(Language::Python)
        );

        let ts = format!(
            "import x from 'x';\n\nexport const PROMPT = `{prose}`;\nexport function f() {{\n  return x;\n}}\n"
        );
        assert_eq!(
            should_process(Path::new("a.ts"), Some(ts.as_bytes())),
            FilterResult::Accept(Language::TypeScript)
        );

        // 300 two-byte characters are not 600 characters.
        let cyrillic = format!("// {}\nf()\n", "\u{436}".repeat(300));
        assert!(!is_minified(cyrillic.as_bytes()));
    }

    #[test]
    fn test_bundles_are_minified() {
        let line = "function a(b){return b+1}".repeat(40);
        assert!(is_minified(line.as_bytes()));
        assert!(is_minified(
            format!("/*\n * License\n * text\n */\n{line}\n{line}\n").as_bytes()
        ));
    }

    #[test]
    fn test_wrapped_sentence_is_not_a_generated_marker() {
        let wrapped = "/**\n * Collects the tracing information\n * generated by V8.\n */\n";
        assert!(!is_generated(wrapped.as_bytes()));
        assert!(is_generated(b"// Header.\n// Generated by tool\n"));
    }

    #[test]
    fn test_long_prose_like_lines_are_not_minified() {
        let export = format!("export {{ {} }};\n", "someName, ".repeat(100));
        assert!(!is_minified(export.as_bytes()));
        let packed = "function a(b){return b+1};".repeat(100);
        assert!(is_minified(packed.as_bytes()));
    }

    #[test]
    fn test_generated_marker_must_open_a_header_comment() {
        for generated in [
            "// Code generated by protoc-gen-go. DO NOT EDIT.\n\npackage a\n",
            "// Copyright\n//go:build x\n\n// Code generated by x; DO NOT EDIT.\npackage a\n",
            "/**\n * @generated SignedSource<<abc>>\n */\n",
            "/* eslint-disable */\n// @generated by protobuf-ts 2.9\n",
            "// This file is @generated by prost-build.\n",
            "#![allow(warnings)]\n/* automatically generated by rust-bindgen */\n",
            "# -*- coding: utf-8 -*-\n# Generated by the protocol buffer compiler.  DO NOT EDIT!\n",
            "// THIS FILE IS GENERATED BY x\n",
            "/* Auto-generated */\n",
        ] {
            assert!(is_generated(generated.as_bytes()), "{generated}");
        }
        for by_hand in [
            "// Strips files that carry the @generated tag before linting.\nexport function f() {}\n",
            "package a\n\nconst header = \"// Code generated by emit; DO NOT EDIT.\"\n",
            "package a\n\n// Generated by hand.\nfunc f() {}\n",
            "# Generated by Django 4.2.7 on 2024-01-01 00:00\nclass Migration: pass\n",
            "",
        ] {
            assert!(!is_generated(by_hand.as_bytes()), "{by_hand}");
        }
    }

    #[test]
    fn test_language_includes() {
        assert!(Language::TypeScript.includes(Language::Tsx));
        assert!(Language::JavaScript.includes(Language::Jsx));
        assert!(Language::Go.includes(Language::Go));
        assert!(!Language::Tsx.includes(Language::TypeScript));
        assert!(!Language::TypeScript.includes(Language::JavaScript));
    }

    #[test]
    fn test_generated_content() {
        let content = b"// Code generated by protoc. DO NOT EDIT.\npackage main";
        let result = should_process(Path::new("proto.go"), Some(content));
        assert_eq!(result, FilterResult::Reject(RejectReason::GeneratedFile));
    }

    #[test]
    fn test_valid_content() {
        let content = b"fn main() {\n    println!(\"Hello\");\n}";
        let result = should_process(Path::new("main.rs"), Some(content));
        assert_eq!(result, FilterResult::Accept(Language::Rust));
    }

    #[test]
    fn test_language_extensions() {
        assert_eq!(Language::Rust.extensions(), &["rs"]);
        assert_eq!(Language::TypeScript.extensions(), &["ts", "mts", "cts"]);
        assert_eq!(Language::JavaScript.extensions(), &["js", "mjs", "cjs"]);
        assert_eq!(Language::Python.extensions(), &["py", "pyi"]);
    }

    #[test]
    fn test_language_from_str() {
        assert_eq!("rust".parse::<Language>().unwrap(), Language::Rust);
        assert_eq!("rs".parse::<Language>().unwrap(), Language::Rust);
        assert_eq!(
            "typescript".parse::<Language>().unwrap(),
            Language::TypeScript
        );
        assert_eq!("ts".parse::<Language>().unwrap(), Language::TypeScript);
        assert!("invalid".parse::<Language>().is_err());
    }

    #[test]
    fn test_passes_extension_filter() {
        assert_eq!(
            passes_extension_filter(Path::new("main.rs")),
            Some(Language::Rust)
        );
        assert_eq!(passes_extension_filter(Path::new("image.png")), None);
    }
}
