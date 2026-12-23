//! Output formatting for pith.
//!
//! Formats file trees, codemaps, and selected files into
//! XML-style or JSON output suitable for LLM consumption.

use std::collections::{BTreeMap, HashSet};
use std::path::{Component, Path, PathBuf};

use rayon::prelude::*;
use serde::Serialize;
use thiserror::Error;

/// Errors that can occur during output formatting.
#[derive(Debug, Error)]
pub enum OutputError {
    #[error("serialization failed: {0}")]
    Serialization(#[from] serde_json::Error),

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
}

use crate::budget;
use crate::codemap::{Codemap, Declaration, Member, Visibility};
use crate::imports::{relative, Project};
use crate::render::{is_secondary_in, render_compact_tree, Detail};
use crate::tokens::{Encoding, TokenCounter};
use crate::tree::{format_number, FileNode, NodeKind};

/// Output format selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OutputFormat {
    /// Compact text in XML-style section tags (default).
    #[default]
    Xml,
    /// JSON for programmatic access.
    Json,
}

/// Options controlling what to include in output.
#[derive(Debug, Clone)]
pub struct OutputOptions {
    /// Output format.
    pub format: OutputFormat,
    /// Include file tree section.
    pub include_tree: bool,
    /// Include codemaps section.
    pub include_codemaps: bool,
    /// Include selected file contents.
    pub include_selected_files: bool,
    /// Include token summary.
    pub include_summary: bool,
    /// Only show public declarations.
    pub public_only: bool,
    /// Reduce detail until the text output fits this many tokens. Selected
    /// files are never cut. Ignored for JSON.
    pub budget: Option<usize>,
}

impl Default for OutputOptions {
    fn default() -> Self {
        Self {
            format: OutputFormat::Xml,
            include_tree: true,
            include_codemaps: true,
            include_selected_files: false,
            include_summary: true,
            public_only: false,
            budget: None,
        }
    }
}

impl OutputOptions {
    /// Create options for full context output.
    pub fn full_context() -> Self {
        Self {
            include_selected_files: true,
            ..Default::default()
        }
    }

    /// Create options for tree-only output.
    pub fn tree_only() -> Self {
        Self {
            include_tree: true,
            include_codemaps: false,
            include_selected_files: false,
            include_summary: false,
            ..Default::default()
        }
    }

    /// Create options for codemap-only output.
    pub fn codemap_only() -> Self {
        Self {
            include_tree: false,
            include_codemaps: true,
            include_selected_files: false,
            include_summary: true,
            ..Default::default()
        }
    }
}

/// A selected file with its content.
#[derive(Debug, Clone)]
pub struct SelectedFile {
    pub path: PathBuf,
    pub content: String,
    pub lines: usize,
    pub tokens: usize,
}

/// Tokens a file contributes to the output: its codemap plus, if selected, its
/// content.
#[derive(Debug, Clone, Default, Serialize)]
pub struct FileTokenInfo {
    pub tokens: usize,
    pub selected: bool,
    pub has_codemap: bool,
}

// ============================================================================
// Main Entry Point
// ============================================================================

/// Format complete output with all requested sections.
pub fn format_output(
    tree: Option<&FileNode>,
    codemaps: &[Codemap],
    selected_files: &[SelectedFile],
    options: &OutputOptions,
    encoding: Encoding,
) -> String {
    let counter = TokenCounter::new(encoding);

    match options.format {
        OutputFormat::Xml => format_output_text(tree, codemaps, selected_files, options, &counter),
        OutputFormat::Json => format_output_json(tree, codemaps, selected_files, options, &counter),
    }
}

// ============================================================================
// Text Formatting
// ============================================================================

/// Join sections whose token counts are known.
///
/// Every piece ends with a newline and starts with neither whitespace nor `/`,
/// where a token always ends (see `split_at_token_boundaries`), so counts of
/// pieces add up to exactly the count of the whole.
#[derive(Clone, Default)]
struct Section {
    text: String,
    tokens: usize,
}

impl Section {
    fn push(&mut self, piece: &str, counter: &TokenCounter) {
        self.text.push_str(piece);
        self.tokens += counter.count(piece);
    }

    fn push_counted(&mut self, piece: &str, tokens: usize) {
        self.text.push_str(piece);
        self.tokens += tokens;
    }
}

fn format_output_text(
    tree: Option<&FileNode>,
    codemaps: &[Codemap],
    selected_files: &[SelectedFile],
    options: &OutputOptions,
    counter: &TokenCounter,
) -> String {
    let selected_files = if options.include_selected_files {
        selected_files
    } else {
        &[]
    };
    let selected: HashSet<&PathBuf> = selected_files.iter().map(|f| &f.path).collect();

    let root: PathBuf = tree.map_or_else(PathBuf::new, |tree| {
        // Paths below the current directory do not start with `.`.
        let components = tree.path.components();
        components.filter(|c| *c != Component::CurDir).collect()
    });
    // A file scanned by itself is shown by its full path.
    let label = match tree {
        Some(tree) if tree.is_directory() => root_attribute(&root),
        _ => String::new(),
    };

    let selected_section = selected_section(selected_files, &root, counter);

    let tree = tree.filter(|_| options.include_tree);
    let full_tree = tree.map_or(Section::default(), |tree| {
        tree_section(tree, &label, &selected, None, counter)
    });

    // Without a tree, the codemaps have to name the root.
    let codemap_label = tree.is_none().then_some(label.as_str());

    // The full source of a selected file says more than its codemap.
    let all: Vec<&Codemap> = codemaps
        .iter()
        .filter(|_| options.include_codemaps)
        .collect();
    let project = Project::new(&root, &all);
    let mut codemaps = all;
    codemaps.retain(|c| !selected.contains(&c.path));
    // What a project is made of comes before its tests.
    codemaps.sort_by_key(|c| is_secondary_in(&c.path, &root));

    let blocks = budget::render_full(&codemaps, &project, options.public_only, counter);
    let codemap_part = codemap_section(&codemaps, &blocks, &root, codemap_label, counter);
    let full = assemble(
        [&full_tree, &codemap_part, &selected_section],
        options,
        |budget| budget_note(budget, &blocks, None),
        counter,
    );
    let Some(budget) = options.budget.filter(|budget| full.tokens > *budget) else {
        return full.text;
    };
    // Without a word on the budget it may just fit.
    let unbudgeted = OutputOptions {
        budget: None,
        ..options.clone()
    };
    let sections = [&full_tree, &codemap_part, &selected_section];
    let bare = assemble(sections, &unbudgeted, |_| String::new(), counter);
    if bare.tokens <= budget {
        return bare.text;
    }

    // The tree may take a quarter of the room, and whatever codemaps leave.
    let cut_tree = |limit: usize| match tree {
        Some(tree) if full_tree.tokens > limit => {
            cut_tree_section(tree, &label, &selected, limit, &full_tree, counter)
        }
        _ => (full_tree.clone(), None),
    };
    // Files with nothing to show are listed whatever the budget, and the legend
    // is longest when a file is cut to names.
    let mut frame: Vec<budget::Block> = blocks
        .iter()
        .map(|block| budget::Block {
            detail: block.detail.filter(|_| block.text.is_empty()),
            ..budget::Block::default()
        })
        .collect();
    frame.push(budget::Block {
        detail: Some(Detail::Names),
        ..budget::Block::default()
    });
    let frame = codemap_section(&codemaps, &frame, &root, codemap_label, counter).tokens;
    let levels = budget::Levels::new(&codemaps, &blocks, &project, options.public_only, counter);

    // How long the summary gets depends on what is cut. In a small budget it is
    // worth trying to set less aside for it.
    let reserves: &[usize] = if budget < SMALL_BUDGET {
        &[45, 65, 90, SUMMARY_RESERVE]
    } else {
        &[SUMMARY_RESERVE]
    };
    let mut output = Section::default();
    for reserve in reserves {
        let room = budget.saturating_sub(selected_section.tokens + reserve);
        let limit = room.saturating_sub(cut_tree(room / 4).0.tokens + frame);
        let blocks = levels.fit(limit);
        let codemap_part = codemap_section(&codemaps, &blocks, &root, codemap_label, counter);
        let (tree_part, tree_depth) = cut_tree(room.saturating_sub(codemap_part.tokens));
        output = assemble(
            [&tree_part, &codemap_part, &selected_section],
            options,
            |budget| budget_note(budget, &blocks, tree_depth),
            counter,
        );
        if output.tokens <= budget {
            break;
        }
    }
    output.text
}

/// Put the sections together and add the summary.
fn assemble(
    sections: [&Section; 3],
    options: &OutputOptions,
    note: impl Fn(usize) -> String,
    counter: &TokenCounter,
) -> Section {
    let mut output = Section::default();
    for section in sections {
        output.push_counted(&section.text, section.tokens);
    }
    if options.include_summary {
        let note = options.budget.map(note);
        let summary = summary_section(sections, options.budget, note.as_deref(), counter);
        output.push(&summary, counter);
    }
    output
}

/// Tokens set aside for the summary when fitting a budget.
const SUMMARY_RESERVE: usize = 130;

/// Below this many tokens, the summary takes a noticeable part of the budget.
const SMALL_BUDGET: usize = 2_000;

fn selected_section(files: &[SelectedFile], root: &Path, counter: &TokenCounter) -> Section {
    let mut section = Section::default();
    if files.is_empty() {
        return section;
    }
    let blocks: Vec<(String, usize)> = files
        .par_iter()
        .map(|file| {
            let mut block = format!(
                "<file path=\"{}\" lines=\"{}\">\n",
                relative(&file.path, root).display(),
                file.lines
            );
            block.push_str(&file.content);
            if !file.content.is_empty() && !file.content.ends_with('\n') {
                block.push('\n');
            }
            block.push_str("</file>\n");
            let tokens = counter.count(&block);
            (block, tokens)
        })
        .collect();
    section.push("<selected_files>\n", counter);
    for (block, tokens) in &blocks {
        section.push_counted(block, *tokens);
    }
    section.push("</selected_files>\n\n", counter);
    section
}

/// ` root="..."`, or nothing for the current directory.
fn root_attribute(root: &Path) -> String {
    if root.as_os_str().is_empty() {
        String::new()
    } else {
        format!(" root=\"{}\"", root.display())
    }
}

fn tree_section(
    tree: &FileNode,
    root_attribute: &str,
    selected: &HashSet<&PathBuf>,
    depth: Option<usize>,
    counter: &TokenCounter,
) -> Section {
    let mut text = format!("<file_map{}>\n", root_attribute);
    text.push_str(if selected.is_empty() {
        "Files with line counts.\n\n"
    } else {
        "Files with line counts. * = full source included below.\n\n"
    });
    text.push_str(&render_compact_tree(tree, selected, depth));
    text.push_str("</file_map>\n\n");
    let mut section = Section::default();
    section.push(&text, counter);
    section
}

/// The deepest tree within `limit` tokens, and the depth it was cut at, if
/// cutting changed anything. The top level is always shown.
fn cut_tree_section(
    tree: &FileNode,
    root_attribute: &str,
    selected: &HashSet<&PathBuf>,
    limit: usize,
    full: &Section,
    counter: &TokenCounter,
) -> (Section, Option<usize>) {
    let build = |depth| tree_section(tree, root_attribute, selected, Some(depth), counter);
    let (mut fits, mut too_deep) = (1, tree.depth().max(2));
    let mut best = build(fits);
    while too_deep - fits > 1 {
        let middle = usize::midpoint(fits, too_deep);
        let candidate = build(middle);
        if candidate.tokens <= limit {
            fits = middle;
            best = candidate;
        } else {
            too_deep = middle;
        }
    }
    let changed = best.text != full.text;
    (best, changed.then_some(fits))
}

fn codemap_section(
    codemaps: &[&Codemap],
    blocks: &[budget::Block],
    root: &Path,
    root_attribute: Option<&str>,
    counter: &TokenCounter,
) -> Section {
    let mut section = Section::default();
    if codemaps.is_empty() {
        return section;
    }
    let mut opening = format!("<codemaps{}>\n", root_attribute.unwrap_or_default());
    opening.push_str("Signatures without bodies, after their source line ranges.");
    let by_name =
        |b: &budget::Block| b.detail >= Some(Detail::Index) || b.text.contains("\nprivate: ");
    if blocks.iter().any(by_name) {
        opening.push_str(" `name:line` stands for an item shown only by name.");
    }
    opening.push_str("\n\n");
    section.push(&opening, counter);
    for block in blocks {
        section.push_counted(&block.text, block.tokens);
    }
    // With a tree, files with nothing to show are visible there.
    if root_attribute.is_some() {
        let empty: Vec<String> = codemaps
            .iter()
            .zip(blocks)
            .filter(|(_, block)| block.detail.is_some() && block.text.is_empty())
            .map(|(codemap, _)| relative(&codemap.path, root).display().to_string())
            .collect();
        if !empty.is_empty() {
            section.push(
                &format!("Nothing to show: {}\n\n", empty.join(", ")),
                counter,
            );
        }
    }
    section.push("</codemaps>\n\n", counter);
    section
}

/// Say what was left out to fit the budget, so the reader does not mistake a
/// reduced view for the whole.
fn budget_note(budget: usize, blocks: &[budget::Block], tree_depth: Option<usize>) -> String {
    let count = |detail: Option<Detail>| blocks.iter().filter(|b| b.detail == detail).count();
    let mut cuts: Vec<String> = [
        (Some(Detail::Bare), "without imports and docs"),
        (Some(Detail::Shared), "private items by name only"),
        (Some(Detail::Index), "names only"),
        (Some(Detail::Names), "shared names only"),
        (None, "no codemap"),
    ]
    .into_iter()
    .filter(|(detail, _)| count(*detail) > 0)
    .map(|(detail, label)| {
        let files = count(detail);
        let plural = if files == 1 { "" } else { "s" };
        format!("{} file{} {}", format_number(files), plural, label)
    })
    .collect();
    if let Some(depth) = tree_depth {
        cuts.push(format!("tree cut at depth {}", depth));
    }
    if cuts.is_empty() {
        format!("Budget: {} tokens, nothing cut", format_number(budget))
    } else {
        format!(
            "Cut to fit {} tokens: {}",
            format_number(budget),
            cuts.join("; ")
        )
    }
}

fn summary_section(
    sections: [&Section; 3],
    budget: Option<usize>,
    note: Option<&str>,
    counter: &TokenCounter,
) -> String {
    let [tree, codemaps, selected] = sections.map(|s| s.tokens);
    let parts: Vec<String> = [
        ("file map", tree),
        ("codemaps", codemaps),
        ("selected files", selected),
    ]
    .into_iter()
    .filter(|(_, tokens)| *tokens > 0)
    .map(|(name, tokens)| format!("{} {}", name, format_number(tokens)))
    .collect();

    // The summary counts itself, so iterate until its size is stable.
    let body = tree + codemaps + selected;
    let mut own = 0;
    let mut section = String::new();
    for _ in 0..10 {
        let total = body + own;
        section = format!("<token_summary>\nTotal: {} tokens", format_number(total));
        if !parts.is_empty() {
            section.push_str(&format!(" ({})", parts.join(", ")));
        }
        section.push('\n');
        if let Some(note) = note {
            section.push_str(note);
            section.push('\n');
        }
        if budget.is_some_and(|budget| total > budget) {
            section.push_str("Over budget: selected files and the top of the tree are never cut\n");
        }
        section.push_str("</token_summary>\n");
        let next = counter.count(&section);
        if next == own {
            break;
        }
        own = next;
    }
    section
}

fn merge_breakdown<K: Ord>(
    codemap_tokens: Vec<(K, usize)>,
    selected_tokens: Vec<(K, usize)>,
) -> BTreeMap<K, FileTokenInfo> {
    let mut breakdown: BTreeMap<K, FileTokenInfo> = BTreeMap::new();
    for (path, tokens) in codemap_tokens {
        let info = breakdown.entry(path).or_default();
        info.tokens += tokens;
        info.has_codemap = true;
    }
    for (path, tokens) in selected_tokens {
        let info = breakdown.entry(path).or_default();
        info.tokens += tokens;
        info.selected = true;
    }
    breakdown
}

// ============================================================================
// JSON Formatting
// ============================================================================

#[derive(Serialize, Clone)]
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

#[derive(Serialize, Clone)]
struct JsonTree {
    name: String,
    path: String,
    kind: String,
    /// Where a symlink points.
    #[serde(skip_serializing_if = "Option::is_none")]
    target: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    extension: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    lines: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    language: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    selected: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    has_codemap: Option<bool>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    children: Vec<JsonTree>,
}

#[derive(Serialize, Clone)]
struct JsonCodemap {
    path: String,
    language: String,
    imports: Vec<JsonImport>,
    declarations: Vec<JsonDeclaration>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parse_error: Option<String>,
    /// Number of private declarations left out.
    #[serde(skip_serializing_if = "Option::is_none")]
    hidden: Option<usize>,
}

#[derive(Serialize, Clone)]
struct JsonImport {
    source: String,
    items: Vec<String>,
    statement: String,
}

#[derive(Serialize, Clone, Default)]
struct JsonDeclaration {
    kind: String,
    name: String,
    signature: String,
    visibility: String,
    location: JsonLocation,
    #[serde(skip_serializing_if = "Option::is_none")]
    is_async: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    is_test: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    doc: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    fields: Vec<JsonField>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    methods: Vec<JsonDeclaration>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    variants: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    members: Vec<JsonMember>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    implements: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    target: Option<String>,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    ty: Option<String>,
}

#[derive(Serialize, Clone)]
struct JsonField {
    #[serde(skip_serializing_if = "Option::is_none")]
    cfg: Option<String>,
    name: String,
    #[serde(rename = "type")]
    ty: String,
    visibility: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    doc: Option<String>,
}

#[derive(Serialize, Clone)]
struct JsonMember {
    signature: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    doc: Option<String>,
}

#[derive(Serialize, Clone, Default)]
struct JsonLocation {
    start_line: usize,
    end_line: usize,
}

#[derive(Serialize, Clone)]
struct JsonSelectedFile {
    path: String,
    content: String,
    lines: usize,
    tokens: usize,
}

#[derive(Serialize, Clone)]
struct JsonSummary {
    total_tokens: usize,
    tree_tokens: usize,
    codemap_tokens: usize,
    selected_tokens: usize,
    file_breakdown: BTreeMap<String, FileTokenInfo>,
}

fn format_output_json(
    tree: Option<&FileNode>,
    codemaps: &[Codemap],
    selected_files: &[SelectedFile],
    options: &OutputOptions,
    counter: &TokenCounter,
) -> String {
    let selected_set: HashSet<&PathBuf> = selected_files.iter().map(|f| &f.path).collect();
    let codemap_set: HashSet<&PathBuf> = codemaps.iter().map(|c| &c.path).collect();

    let json_tree = if options.include_tree {
        tree.map(|t| file_node_to_json(t, &selected_set, &codemap_set))
    } else {
        None
    };

    let json_codemaps: Vec<JsonCodemap> = if options.include_codemaps {
        codemaps
            .iter()
            .map(|c| codemap_to_json(c, options.public_only))
            .collect()
    } else {
        Vec::new()
    };

    let json_selected: Vec<JsonSelectedFile> = if options.include_selected_files {
        selected_files
            .iter()
            .map(|f| JsonSelectedFile {
                path: f.path.display().to_string(),
                content: f.content.clone(),
                lines: f.lines,
                tokens: f.tokens,
            })
            .collect()
    } else {
        Vec::new()
    };

    let output = JsonOutput {
        tree: json_tree,
        codemaps: json_codemaps,
        selected_files: json_selected,
        summary: None,
    };

    let body = to_pretty_json(&output);
    if options.include_summary {
        return append_json_summary(&output, &body, counter);
    }
    body
}

/// Add the summary to `body`, the serialized `output` without one.
///
/// The document is tokenized once, in pieces cut after the lines that end a
/// section or a file. Those lines end in punctuation and a newline, where both
/// encodings always end a token, so the pieces add up to exactly the total.
fn append_json_summary(output: &JsonOutput, body: &str, counter: &TokenCounter) -> String {
    #[derive(Serialize)]
    struct SummaryOnly<'a> {
        summary: &'a JsonSummary,
    }

    // `{}` when every section is empty; otherwise `{\n ... \n}`.
    let mut document = match body.strip_suffix("\n}") {
        Some(sections) => format!("{},\n", sections),
        None => "{\n".to_string(),
    };

    // Sections are indented by 2 and files by 4. Strings hold no raw newlines,
    // so a line's indentation is always structural.
    let mut pieces: Vec<&str> = Vec::new();
    let mut start = 0;
    let mut position = 0;
    for line in document.split_inclusive('\n') {
        position += line.len();
        let content = line.trim_end_matches(['\n', ',']);
        let ends_file = content == "    }";
        let opens_list = line.starts_with("  \"") && content.ends_with('[');
        let ends_section = content == "  ]" || content == "  }";
        if line == "{\n" || ends_file || opens_list || ends_section {
            pieces.push(&document[start..position]);
            start = position;
        }
    }
    pieces.push(&document[start..]);
    let tokens: Vec<usize> = pieces.par_iter().map(|p| counter.count(p)).collect();
    let body_tokens: usize = tokens.iter().sum();

    // Pieces: `{`, the tree, then per list its opening, its files, its closing.
    let mut tokens = tokens.into_iter().skip(1);
    let mut take = |n: usize| tokens.by_ref().take(n).collect::<Vec<usize>>();
    let tree_tokens = take(usize::from(output.tree.is_some())).iter().sum();
    let mut list = |paths: Vec<String>| -> (usize, Vec<(String, usize)>) {
        if paths.is_empty() {
            return (0, Vec::new()); // left out of the document
        }
        let frame: usize = take(1).iter().sum();
        let files = take(paths.len());
        let total = frame + files.iter().sum::<usize>() + take(1).iter().sum::<usize>();
        (total, paths.into_iter().zip(files).collect())
    };
    let (codemap_tokens, codemap_files) =
        list(output.codemaps.iter().map(|c| c.path.clone()).collect());
    let (selected_tokens, selected_files) = list(
        output
            .selected_files
            .iter()
            .map(|f| f.path.clone())
            .collect(),
    );

    let mut summary = JsonSummary {
        total_tokens: body_tokens,
        tree_tokens,
        codemap_tokens,
        selected_tokens,
        file_breakdown: merge_breakdown(codemap_files, selected_files),
    };

    // The summary counts itself, so iterate until its size is stable.
    let mut suffix = String::new();
    for _ in 0..10 {
        let rendered = to_pretty_json(&SummaryOnly { summary: &summary });
        suffix = rendered
            .strip_prefix("{\n")
            .unwrap_or(&rendered)
            .to_string();
        let total = body_tokens + counter.count(&suffix);
        if total == summary.total_tokens {
            break;
        }
        summary.total_tokens = total;
    }
    document.push_str(&suffix);
    document
}

fn to_pretty_json<T: Serialize>(value: &T) -> String {
    serde_json::to_string_pretty(value)
        .unwrap_or_else(|e| serde_json::json!({ "error": e.to_string() }).to_string())
}

/// Format a file tree alone as JSON.
pub fn format_tree_json(tree: &FileNode) -> String {
    to_pretty_json(&file_node_to_json(tree, &HashSet::new(), &HashSet::new()))
}

fn file_node_to_json(
    node: &FileNode,
    selected: &HashSet<&PathBuf>,
    has_codemap: &HashSet<&PathBuf>,
) -> JsonTree {
    let kind = match &node.kind {
        NodeKind::Directory => "directory",
        NodeKind::File { .. } => "file",
        NodeKind::Symlink { .. } => "symlink",
    };
    let lines = match &node.kind {
        NodeKind::File { lines, .. } => *lines,
        _ => None,
    };
    let target = match &node.kind {
        NodeKind::Symlink { target } => target.as_ref().map(|t| t.display().to_string()),
        _ => None,
    };

    let is_selected = selected.contains(&node.path);
    let has_map = has_codemap.contains(&node.path);

    JsonTree {
        name: node.name.clone(),
        path: node.path.display().to_string(),
        kind: kind.to_string(),
        target,
        extension: node.extension().map(str::to_string),
        size: node.size(),
        lines,
        language: node.language().map(|l| l.to_string()),
        selected: if is_selected { Some(true) } else { None },
        has_codemap: if has_map { Some(true) } else { None },
        children: node
            .children()
            .iter()
            .map(|c| file_node_to_json(c, selected, has_codemap))
            .collect(),
    }
}

fn codemap_to_json(codemap: &Codemap, public_only: bool) -> JsonCodemap {
    let imports: Vec<JsonImport> = codemap
        .imports
        .iter()
        .map(|i| JsonImport {
            source: i.source.clone(),
            items: i.items.to_vec(),
            statement: i.statement.clone(),
        })
        .collect();

    let declarations: Vec<JsonDeclaration> = codemap
        .declarations
        .iter()
        .filter(|d| !public_only || d.is_public())
        .map(|d| declaration_to_json(d, public_only))
        .collect();

    JsonCodemap {
        path: codemap.path.display().to_string(),
        language: codemap.language.to_string(),
        imports,
        declarations,
        parse_error: codemap.parse_error.clone(),
        hidden: Some(codemap.private_count()).filter(|&hidden| public_only && hidden > 0),
    }
}

fn declaration_to_json(decl: &Declaration, public_only: bool) -> JsonDeclaration {
    let location = decl.location();
    let children: Vec<JsonDeclaration> = decl
        .children()
        .iter()
        .filter(|c| !public_only || c.is_public())
        .map(|c| declaration_to_json(c, public_only))
        .collect();

    let mut json = JsonDeclaration {
        name: decl.name().to_string(),
        signature: decl.header().to_string(),
        visibility: decl.visibility().to_string(),
        location: JsonLocation {
            start_line: location.start_line,
            end_line: location.end_line,
        },
        doc: decl.doc().map(str::to_string),
        methods: children,
        ..JsonDeclaration::default()
    };

    let kind = match decl {
        Declaration::Function {
            is_async, is_test, ..
        } => {
            json.is_async = Some(*is_async);
            json.is_test = Some(*is_test).filter(|is_test| *is_test);
            "function"
        }
        Declaration::Struct {
            fields, implements, ..
        } => {
            json.fields = fields
                .iter()
                .filter(|f| !public_only || f.visibility == Visibility::Public)
                .map(|f| JsonField {
                    cfg: Some(f.cfg.clone()).filter(|cfg| !cfg.is_empty()),
                    name: f.name.clone(),
                    ty: f.ty.clone(),
                    visibility: f.visibility.to_string(),
                    doc: f.doc.clone(),
                })
                .collect();
            json.implements = implements.iter().map(|i| i.name.clone()).collect();
            "struct"
        }
        Declaration::Enum {
            variants,
            implements,
            ..
        } => {
            json.variants = variants.to_vec();
            json.implements = implements.iter().map(|i| i.name.clone()).collect();
            "enum"
        }
        Declaration::Trait { members, .. } => {
            json.members = members.iter().map(member_to_json).collect();
            "trait"
        }
        Declaration::Interface { members, .. } => {
            json.members = members.iter().map(member_to_json).collect();
            "interface"
        }
        Declaration::TypeAlias { target, .. } => {
            json.target = Some(target.clone());
            "type_alias"
        }
        Declaration::Const { ty, .. } => {
            json.ty = Some(ty.clone()).filter(|t| !t.is_empty());
            "const"
        }
        Declaration::Impl { .. } => "impl",
        Declaration::Class { .. } => "class",
        Declaration::Module { .. } => "module",
    };
    json.kind = kind.to_string();
    json
}

fn member_to_json(member: &Member) -> JsonMember {
    JsonMember {
        signature: member.signature.clone(),
        doc: member.doc.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_output_options_default() {
        let opts = OutputOptions::default();
        assert_eq!(opts.format, OutputFormat::Xml);
        assert!(opts.include_tree);
        assert!(opts.include_codemaps);
        assert!(!opts.include_selected_files);
        assert!(opts.include_summary);
        assert!(!opts.public_only);
    }

    #[test]
    fn test_empty_output_text() {
        let opts = OutputOptions {
            include_tree: false,
            include_codemaps: false,
            include_selected_files: false,
            include_summary: false,
            ..Default::default()
        };
        let output = format_output(None, &[], &[], &opts, Encoding::default());
        assert!(output.is_empty());
    }

    #[test]
    fn test_text_summary_total_matches_exact_output_tokens() {
        use crate::codemap::{Codemap, Declaration, Location, Visibility};
        use crate::filter::Language;
        use crate::tokens::count_tokens_with_encoding;

        let tree = FileNode::directory("project", "project");

        let codemap = Codemap {
            path: PathBuf::from("project/a.rs"),
            language: Language::Rust,
            imports: smallvec::smallvec![],
            declarations: smallvec::smallvec![Declaration::Function {
                name: "a".into(),
                signature: "pub fn a()".into(),
                visibility: Visibility::Public,
                location: Location::single_line(1),
                is_async: false,
                is_test: false,
                doc: None,
            }],
            parse_error: None,
            hidden: 0,
        };

        let opts = OutputOptions {
            format: OutputFormat::Xml,
            include_tree: true,
            include_codemaps: true,
            include_selected_files: false,
            include_summary: true,
            ..OutputOptions::default()
        };

        let out = format_output(Some(&tree), &[codemap], &[], &opts, Encoding::Cl100kBase);
        let actual = count_tokens_with_encoding(&out, Encoding::Cl100kBase);

        // Parse the reported total out of the output.
        let line = out
            .lines()
            .find(|l| l.starts_with("Total: "))
            .expect("missing Total line");
        let reported: usize = line
            .trim_start_matches("Total: ")
            .split(' ')
            .next()
            .expect("missing number")
            .replace(',', "")
            .parse()
            .expect("invalid total number");

        assert_eq!(reported, actual);
    }

    #[test]
    fn test_json_output_empty() {
        let opts = OutputOptions {
            format: OutputFormat::Json,
            include_tree: false,
            include_codemaps: false,
            include_selected_files: false,
            include_summary: false,
            ..Default::default()
        };
        let output = format_output(None, &[], &[], &opts, Encoding::default());
        assert!(output.contains('{'));
        assert!(output.contains('}'));
    }

    #[test]
    fn test_json_summary_total_matches_exact_output_tokens() {
        use crate::codemap::{Codemap, Declaration, Location, Visibility};
        use crate::filter::Language;
        use crate::tokens::count_tokens_with_encoding;

        let tree = FileNode::directory("project", "project");

        let codemap = Codemap {
            path: PathBuf::from("project/a.rs"),
            language: Language::Rust,
            imports: smallvec::smallvec![],
            declarations: smallvec::smallvec![Declaration::Function {
                name: "a".into(),
                signature: "pub fn a()".into(),
                visibility: Visibility::Public,
                location: Location::single_line(1),
                is_async: false,
                is_test: false,
                doc: None,
            }],
            parse_error: None,
            hidden: 0,
        };

        let opts = OutputOptions {
            format: OutputFormat::Json,
            include_tree: true,
            include_codemaps: true,
            include_selected_files: false,
            include_summary: true,
            ..OutputOptions::default()
        };

        let out = format_output(Some(&tree), &[codemap], &[], &opts, Encoding::Cl100kBase);
        let actual = count_tokens_with_encoding(&out, Encoding::Cl100kBase);

        let v: serde_json::Value = serde_json::from_str(&out).expect("invalid json output");
        let reported = v
            .get("summary")
            .and_then(|s| s.get("total_tokens"))
            .and_then(|t| t.as_u64())
            .expect("missing total_tokens");

        assert_eq!(reported, actual as u64);
    }

    #[test]
    fn test_selected_files_are_counted_exactly() {
        let path = PathBuf::from("a.rs");
        let codemap = Codemap::empty(path.clone(), crate::filter::Language::Rust);
        // Contents that end or begin in ways that could merge with their frame.
        let selected: Vec<SelectedFile> = ["\n\n  x\n\n\n", "/a/\n/", "", "x.\n  "]
            .iter()
            .enumerate()
            .map(|(i, content)| SelectedFile {
                path: PathBuf::from(if i == 0 {
                    "a.rs".into()
                } else {
                    format!("{i}.md")
                }),
                content: (*content).to_string(),
                lines: content.lines().count(),
                tokens: 0,
            })
            .collect();

        for encoding in [Encoding::Cl100kBase, Encoding::O200kBase] {
            let counter = TokenCounter::new(encoding);
            let options = OutputOptions::full_context();
            let codemaps = [codemap.clone()];
            let out = format_output(None, &codemaps, &selected, &options, encoding);
            let total = format!("Total: {} tokens (", format_number(counter.count(&out)));
            assert!(out.contains(&total), "{total}{out}");
            // Its full source makes a selected file's codemap redundant.
            assert!(!out.contains("<codemaps>"), "{out}");
        }
    }

    #[test]
    fn test_budget_is_respected_and_explained() {
        let codemaps: Vec<Codemap> = ["src/a.rs", "tests/b.rs"]
            .iter()
            .map(|path| {
                let code = (0..60)
                    .map(|i| format!("pub struct Type{i} {{ pub field: u{i} }}\n"))
                    .collect::<Vec<_>>()
                    .concat();
                crate::codemap::extract_codemap(
                    std::path::Path::new(path),
                    &code,
                    crate::filter::Language::Rust,
                    &crate::codemap::ExtractOptions::default(),
                )
            })
            .collect();
        let tree = FileNode::directory("p", ".");
        let counter = TokenCounter::default();
        let run = |budget| {
            let options = OutputOptions {
                budget,
                ..OutputOptions::full_context()
            };
            format_output(Some(&tree), &codemaps, &[], &options, Encoding::default())
        };
        let full = counter.count(&run(None));
        // The note itself takes some tokens.
        for budget in [200, 500, 1_000, full - 1, full + 20] {
            let out = run(Some(budget));
            assert!(counter.count(&out) <= budget, "{budget}: {out}");
            assert_eq!(budget < full, out.contains("Cut to fit"), "{budget}: {out}");
        }
        assert!(run(Some(full + 200)).contains("nothing cut"));
        assert!(run(Some(10)).contains("Over budget"));
    }

    #[test]
    fn test_json_section_and_file_counts_add_up() {
        let mut tree = FileNode::directory("p", "p");
        for name in ["a.rs", "b.rs"] {
            tree.add_child(FileNode::file(name, name, Some("rs".into()), 1, Some(1)));
        }
        let codemaps: Vec<Codemap> = ["a.rs", "b.rs"]
            .iter()
            .map(|path| {
                crate::codemap::extract_codemap(
                    std::path::Path::new(path),
                    "use a::{b, c};\npub struct S { pub x: u8 }\npub fn f() {}\n",
                    crate::filter::Language::Rust,
                    &crate::codemap::ExtractOptions::default(),
                )
            })
            .collect();
        let selected = [SelectedFile {
            path: "b.rs".into(),
            content: "  ],\n    },\n  \"x\": [\n".into(),
            lines: 3,
            tokens: 9,
        }];
        let options = OutputOptions {
            format: OutputFormat::Json,
            ..OutputOptions::full_context()
        };
        for (tree, selected) in [
            (Some(&tree), &selected[..]),
            (None, &selected[..]),
            (Some(&tree), &[]),
        ] {
            let out = format_output(tree, &codemaps, selected, &options, Encoding::default());
            let v: serde_json::Value = serde_json::from_str(&out).unwrap();
            let summary = &v["summary"];
            let number = |v: &serde_json::Value| usize::try_from(v.as_u64().unwrap()).unwrap();
            assert_eq!(
                number(&summary["total_tokens"]),
                TokenCounter::default().count(&out)
            );
            assert_eq!(number(&summary["tree_tokens"]) > 0, tree.is_some());
            assert_eq!(
                number(&summary["selected_tokens"]) > 0,
                !selected.is_empty()
            );
            // Codemaps of equal size, apart from the trailing comma and path.
            let files = &summary["file_breakdown"];
            assert!(number(&files["a.rs"]["tokens"]) > 100, "{out}");
            assert!(
                number(&files["a.rs"]["tokens"]) < number(&summary["codemap_tokens"]),
                "{out}"
            );
        }
    }

    #[test]
    fn test_json_counts_nothing_for_empty_sections() {
        let options = OutputOptions {
            format: OutputFormat::Json,
            ..OutputOptions::full_context()
        };
        let out = format_output(None, &[], &[], &options, Encoding::default());
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["summary"]["codemap_tokens"], 0);
        assert_eq!(v["summary"]["selected_tokens"], 0);
    }

    #[test]
    fn test_tree_json_symlinks_and_languages() {
        let mut tree = FileNode::directory("p", "p");
        tree.add_child(FileNode::symlink("l", "p/l", Some("m.mjs".into())));
        tree.add_child(FileNode::file(
            "m.mjs",
            "p/m.mjs",
            Some("mjs".into()),
            1,
            Some(1),
        ));
        let v: serde_json::Value = serde_json::from_str(&format_tree_json(&tree)).unwrap();
        assert_eq!(v["children"][0]["kind"], "symlink");
        assert_eq!(v["children"][0]["target"], "m.mjs");
        assert_eq!(v["children"][1]["language"], "javascript");
    }

    #[test]
    fn test_what_just_fits_is_not_cut() {
        let code = "pub fn first(a: &str) -> usize {}\npub fn second(b: &str) -> usize {}\n";
        let options = crate::codemap::ExtractOptions::default();
        let map = crate::codemap::extract_codemap(
            Path::new("a.rs"),
            code,
            crate::Language::Rust,
            &options,
        );
        let run = |budget| {
            let options = OutputOptions {
                budget,
                ..OutputOptions::codemap_only()
            };
            format_output(
                None,
                std::slice::from_ref(&map),
                &[],
                &options,
                Encoding::default(),
            )
        };
        let full = run(None);
        let counter = TokenCounter::default();
        assert_eq!(run(Some(counter.count(&full))), full);
        // A little less costs detail, not the whole file.
        let less = run(Some(counter.count(&full) - 1));
        assert!(
            less.contains("first:1") || less.contains("no codemap"),
            "{less}"
        );
    }
}
