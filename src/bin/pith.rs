//! Pith CLI - Generate optimized codebase context for LLMs.

use std::collections::BTreeMap;
use std::io::{self, ErrorKind, Write};
use std::path::PathBuf;

use clap::{Args, CommandFactory, Parser, Subcommand, ValueEnum};
use clap_complete::{generate, Shell};
use pith::errors::{exit_code, PithError};
use pith::filter::Language;
use pith::output::{format_tree_json, OutputFormat, OutputOptions};
use pith::tokens::Encoding;
use pith::tree::{render_tree, RenderOptions};
use pith::walker::{scan_tree, WalkOptions};
use pith::{Pith, PithResult, SkippedFile};
use serde::Serialize;

#[derive(Parser)]
#[command(name = "pith")]
#[command(about = "Generate optimized codebase context for LLMs")]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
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

impl From<EncodingArg> for Encoding {
    fn from(arg: EncodingArg) -> Self {
        match arg {
            EncodingArg::Cl100k => Encoding::Cl100kBase,
            EncodingArg::O200k => Encoding::O200kBase,
        }
    }
}

impl From<LanguageArg> for Language {
    fn from(arg: LanguageArg) -> Self {
        match arg {
            LanguageArg::Rust => Language::Rust,
            LanguageArg::Typescript => Language::TypeScript,
            LanguageArg::Tsx => Language::Tsx,
            LanguageArg::Javascript => Language::JavaScript,
            LanguageArg::Jsx => Language::Jsx,
            LanguageArg::Python => Language::Python,
            LanguageArg::Go => Language::Go,
        }
    }
}

fn main() {
    let cli = Cli::parse();
    let json = json_flag(&cli.command);

    if let Err(e) = run(cli.command).and_then(|output| write_stdout(&output)) {
        report(json, "error", &e.to_string());
        std::process::exit(exit_code(&e));
    }
}

/// Run a command and return what to print on stdout.
fn run(command: Commands) -> Result<String, PithError> {
    match command {
        Commands::Tree {
            path,
            json,
            no_metadata,
            include_hidden,
            max_depth,
        } => run_tree(path, json, no_metadata, include_hidden, max_depth),
        Commands::Codemap {
            path,
            json,
            include_docs,
            view,
            encoding,
            budget,
            lang,
        } => {
            let result = Pith::new(&path)
                .languages(&languages(lang))
                .include_docs(include_docs)
                .include_private(!view.public)
                .include_tests(view.include_tests)
                .encoding(encoding.into())
                .count_lines(false)
                .build()?;
            let options = OutputOptions {
                public_only: view.public,
                budget,
                ..OutputOptions::codemap_only()
            };
            render(path, &result, options, json)
        }
        Commands::Context {
            path,
            json,
            include_docs,
            view,
            encoding,
            select,
            budget,
            lang,
        } => {
            let result = Pith::new(&path)
                .languages(&languages(lang))
                .include_docs(include_docs)
                .include_private(!view.public)
                .include_tests(view.include_tests)
                .select(select)
                .encoding(encoding.into())
                .build()?;
            let options = OutputOptions {
                public_only: view.public,
                budget,
                ..OutputOptions::full_context()
            };
            render(path, &result, options, json)
        }
        Commands::Tokens {
            path,
            json,
            encoding,
            per_file,
        } => run_tokens(path, json, encoding.into(), per_file),
        Commands::Languages { json } => run_languages(json),
        Commands::Completions { shell } => {
            let mut script = Vec::new();
            generate(shell, &mut Cli::command(), "pith", &mut script);
            Ok(String::from_utf8_lossy(&script).into_owned())
        }
    }
}

/// Print to stdout. A reader that stops early, such as `head`, is not an error.
fn write_stdout(output: &str) -> Result<(), PithError> {
    let mut stdout = io::stdout().lock();
    match stdout
        .write_all(output.as_bytes())
        .and_then(|()| stdout.flush())
    {
        Err(e) if e.kind() != ErrorKind::BrokenPipe => Err(e.into()),
        _ => Ok(()),
    }
}

/// Print a one-line message to stderr, as JSON if the output is JSON.
fn report(json: bool, level: &str, message: &str) {
    let line = if json {
        serde_json::json!({ level: message }).to_string()
    } else {
        format!("{level}: {message}")
    };
    // Nothing useful can be done if stderr is closed.
    writeln!(io::stderr(), "{line}").ok();
}

/// Summarize the files missing from the output in one line.
fn report_skipped(json: bool, skipped: &[SkippedFile]) {
    const SHOWN: usize = 3;

    if skipped.is_empty() {
        return;
    }
    let mut by_reason: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for file in skipped {
        by_reason
            .entry(file.reason.to_string())
            .or_default()
            .push(file.path.display().to_string());
    }
    let reasons: Vec<String> = by_reason
        .into_iter()
        .map(|(reason, paths)| {
            let mut list = paths[..paths.len().min(SHOWN)].join(", ");
            if paths.len() > SHOWN {
                list.push_str(&format!(", +{} more", paths.len() - SHOWN));
            }
            format!("{reason} ({list})")
        })
        .collect();
    let plural = if skipped.len() == 1 { "" } else { "s" };
    let message = format!(
        "skipped {} path{plural}: {}",
        skipped.len(),
        reasons.join("; ")
    );
    report(json, "warning", &message);
}

fn to_json<T: Serialize>(value: &T) -> Result<String, PithError> {
    let mut json = serde_json::to_string_pretty(value).map_err(io::Error::from)?;
    json.push('\n');
    Ok(json)
}

fn languages(args: Vec<LanguageArg>) -> Vec<Language> {
    args.into_iter().map(Language::from).collect()
}

fn json_flag(cmd: &Commands) -> bool {
    match cmd {
        Commands::Tree { json, .. }
        | Commands::Codemap { json, .. }
        | Commands::Context { json, .. }
        | Commands::Tokens { json, .. }
        | Commands::Languages { json } => *json,
        Commands::Completions { .. } => false,
    }
}

// --- Codemap and context commands ---

fn render(
    path: PathBuf,
    result: &PithResult,
    options: OutputOptions,
    json: bool,
) -> Result<String, PithError> {
    report_skipped(json, &result.skipped);
    for pattern in &result.unmatched_selects {
        let message = format!("--select '{pattern}' matched no text file");
        report(json, "warning", &message);
    }
    if result.codemaps.is_empty() && result.selected_files.is_empty() {
        return Err(PithError::NoFilesFound(path));
    }

    let format = if json {
        OutputFormat::Json
    } else {
        OutputFormat::Xml
    };
    Ok(result.format(&OutputOptions { format, ..options }))
}

// --- Languages command ---

#[derive(Serialize)]
struct LanguageInfo {
    name: String,
    extensions: Vec<String>,
}

fn run_languages(json: bool) -> Result<String, PithError> {
    let languages: Vec<LanguageInfo> = Language::all()
        .iter()
        .map(|lang| LanguageInfo {
            name: lang.to_string(),
            extensions: lang
                .extensions()
                .iter()
                .map(|e| format!(".{}", e))
                .collect(),
        })
        .collect();

    if json {
        return to_json(&serde_json::json!({ "languages": languages }));
    }

    let mut output = String::from("Supported languages:\n");
    for lang in &languages {
        output.push_str(&format!(
            "  {:12} {}\n",
            lang.name,
            lang.extensions.join(", ")
        ));
    }
    Ok(output)
}

// --- Tokens command ---

fn run_tokens(
    path: PathBuf,
    json: bool,
    encoding: Encoding,
    per_file: bool,
) -> Result<String, PithError> {
    let counts = Pith::new(&path).encoding(encoding).count_tokens()?;
    report_skipped(json, &counts.skipped);
    if counts.files.is_empty() {
        let message = format!("no text files found in {}", path.display());
        report(json, "warning", &message);
    }

    let total = counts.total();
    let files = counts
        .files
        .into_iter()
        .map(|(path, tokens)| (path.display().to_string(), tokens));

    if json {
        #[derive(Serialize)]
        struct Output {
            total: usize,
            encoding: String,
            #[serde(skip_serializing_if = "Option::is_none")]
            files: Option<BTreeMap<String, usize>>,
        }

        return to_json(&Output {
            total,
            encoding: encoding.to_string(),
            files: per_file.then(|| files.collect()),
        });
    }

    let mut output = String::new();
    if per_file {
        for (file, tokens) in files {
            output.push_str(&format!("{file}: {tokens} tokens\n"));
        }
    }
    output.push_str(&format!("Total: {total} tokens\n"));
    Ok(output)
}

// --- Tree command ---

fn run_tree(
    path: PathBuf,
    json: bool,
    no_metadata: bool,
    include_hidden: bool,
    max_depth: Option<usize>,
) -> Result<String, PithError> {
    let options = WalkOptions {
        max_depth,
        include_hidden,
        count_lines: !no_metadata,
        ..WalkOptions::default()
    };
    let scan = scan_tree(&path, &options)?;
    report_skipped(json, &scan.skipped());

    if json {
        return Ok(format_tree_json(&scan.tree) + "\n");
    }
    let options = if no_metadata {
        RenderOptions::minimal()
    } else {
        RenderOptions::with_metadata()
    };
    Ok(render_tree(&scan.tree, &options))
}
