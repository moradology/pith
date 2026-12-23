#![warn(clippy::pedantic)]
// Allowed pedantic lints (too noisy or not applicable)
#![allow(clippy::module_name_repetitions)]
#![allow(clippy::must_use_candidate)]
#![allow(clippy::return_self_not_must_use)] // Builder pattern doesn't need this
#![allow(clippy::cast_precision_loss)] // Acceptable for file size display
#![allow(clippy::too_many_lines)] // Some functions are naturally long
#![allow(clippy::struct_excessive_bools)] // Config structs need bool flags
#![allow(clippy::missing_errors_doc)] // Will add incrementally
#![allow(clippy::missing_panics_doc)] // Will add incrementally
#![allow(clippy::doc_markdown)] // Too many false positives
#![allow(clippy::similar_names)] // Variable naming is fine
#![allow(clippy::match_same_arms)] // Intentional for clarity
#![allow(clippy::needless_pass_by_value)] // Sometimes clearer API
#![allow(clippy::uninlined_format_args)] // Style preference
#![allow(clippy::redundant_closure_for_method_calls)] // Sometimes clearer
#![allow(clippy::format_push_string)] // Acceptable in output formatting
#![allow(clippy::single_match_else)] // Match is sometimes clearer
#![allow(clippy::unnecessary_wraps)] // Some wraps are for API consistency

//! Pith - Generate optimized codebase context for LLMs.
//!
//! Pith walks directory trees, extracts API signatures ("codemaps") from source files,
//! and produces structured output suitable for feeding to language models.
//!
//! # Quick Start
//!
//! ```no_run
//! use pith::{Language, Pith};
//!
//! # fn main() -> Result<(), pith::PithError> {
//! let result = Pith::new("./my-project")
//!     .languages(&[Language::Rust, Language::TypeScript])
//!     .include_docs(true)
//!     .build()?;
//!
//! println!("Files: {}", result.codemaps.len());
//! println!("Tokens: {}", result.total_tokens());
//! # Ok(())
//! # }
//! ```
//!
//! # Modules
//!
//! - [`tokens`] - Token counting for LLM context budgets
//! - [`filter`] - File filtering with blocklist/allowlist/heuristics
//! - [`tree`] - File tree representation and rendering
//! - [`walker`] - Directory traversal with gitignore support
//! - [`codemap`] - Tree-sitter based code extraction
//! - [`builder`] - Fluent API for extraction
//!
//! # Supported Languages
//!
//! - Rust (`.rs`)
//! - TypeScript (`.ts`, `.tsx`)
//! - JavaScript (`.js`, `.jsx`, `.mjs`, `.cjs`)
//! - Python (`.py`, `.pyi`)
//! - Go (`.go`)

mod budget;
pub mod builder;
pub mod codemap;
pub mod errors;
pub mod filter;
mod imports;
pub mod output;
mod render;
mod select;
pub mod tokens;
pub mod tree;
pub mod walker;

// Re-export key types at crate root for convenience
pub use builder::{Pith, PithResult, TokenCounts};
pub use codemap::{Codemap, CodemapError, Declaration, Location, Visibility};
pub use errors::PithError;
pub use filter::{FilterError, Language};
pub use output::OutputError;
pub use tokens::{count_tokens, Encoding, TokenCounter};
pub use tree::{FileNode, NodeKind, RenderOptions};
pub use walker::{SkippedFile, WalkError};
