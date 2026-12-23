# Token Counting Specification

## Purpose

Count tokens of text content to manage LLM context budgets. Uses tiktoken-rs, with fallback to a heuristic.

## Types

### Encoding

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Encoding {
    #[default]
    Cl100kBase,  // GPT-4, ChatGPT
    O200kBase,   // GPT-4o
}
```

| Encoding | Model | Name |
|----------|-------|------|
| `Cl100kBase` | GPT-4, GPT-3.5 | `cl100k_base`, or `cl100k` when parsed |
| `O200kBase` | GPT-4o | `o200k_base`, or `o200k` when parsed |

### TokenCounter

```rust
pub struct TokenCounter {
    encoding: Encoding,
}
```

## Functions

### count_tokens

```rust
pub fn count_tokens(text: &str) -> usize
```

**Postconditions:**
- Returns token count using the default encoding (Cl100kBase)

### count_tokens_with_encoding

```rust
pub fn count_tokens_with_encoding(text: &str, encoding: Encoding) -> usize
```

**Postconditions:**
- Returns token count using specified encoding
- Falls back to heuristic if tiktoken unavailable

### TokenCounter Methods

```rust
impl TokenCounter {
    pub fn new(encoding: Encoding) -> Self;
    pub fn count(&self, text: &str) -> usize;
    pub fn count_many<'a>(&self, texts: impl IntoIterator<Item = &'a str>) -> Vec<usize>;
    pub fn token_boundaries(&self, text: &str) -> Option<Vec<usize>>;
    pub fn encoding(&self) -> Encoding;
}
```

`token_boundaries` returns the byte offset at which each token starts, plus the length of the text.

## Implementation

### Primary: tiktoken-rs

Text is tokenized with `encode_ordinary`. Two kinds of cuts keep this fast:

- **Parallel chunks**: Text is split into chunks of about 64KB, only after a newline that is followed by neither whitespace nor `/`. No token spans such a place in either encoding, so the counts add up to exactly that of the whole.
- **Long runs**: tiktoken's time is quadratic in the length of an unbroken run, and it panics on about a million whitespace characters. Runs of only letters, only punctuation or only whitespace are therefore cut every 4096 bytes.

### Fallback: Heuristic

If tiktoken fails to initialize, use a character-based estimate:

```rust
fn fallback_count(text: &str) -> usize {
    // Rough approximation: ~4 bytes per token
    text.len().div_ceil(4)
}
```

### Selection Logic

```rust
pub fn count_tokens_with_encoding(text: &str, encoding: Encoding) -> usize {
    tiktoken_count(text, encoding).unwrap_or_else(|| fallback_count(text))
}
```

## Accuracy

- Exact for the chosen encoding, except in text with an unbroken run of over 4KB, where each cut may add about a token
- Special tokens such as `<|endoftext|>` are counted as ordinary text
- For models with another tokenizer, such as Claude, the count is an estimate
- The heuristic is only for graceful degradation

## Special Cases

### Empty String
```rust
count_tokens("") == 0
```

### Whitespace Only
```rust
count_tokens("   \n\t") == 2
```

### Unicode

```rust
count_tokens("Hello") == 1
count_tokens("Héllo") == 3      // Accented characters
count_tokens("こんにちは") == 1    // A common word is one token
```

### Code Tokens

```rust
count_tokens("fn main() { println!(\"Hello\"); }") == 9
```

### Special Characters

```rust
count_tokens("```rust\nfn main() {}\n```") == 8
```

## Batch Counting

`count_many` counts strings one after another. A `TokenCounter` can be shared between threads, so callers with many strings can use rayon's `par_iter()` instead, as the output and builder modules do.

## Caching

### Tokenizer Initialization

Tokenizers are cached for the life of the process, once per encoding:

```rust
static CL100K: OnceLock<Option<CoreBPE>> = OnceLock::new();

CL100K.get_or_init(|| tiktoken_rs::cl100k_base().ok()).as_ref()
```

`Pith::build` loads the tokenizer on another thread while it scans, as loading takes longer than scanning most projects.

### Per-File Results

Don't cache token counts per file - they're cheap to recompute and caching adds complexity.

## Integration

### With Output

Every section of the text output is counted piece by piece. Pieces end where a token always ends, so the total in `<token_summary>` is exactly the count of the whole output, the summary included. The same holds for `summary.total_tokens` in JSON. See [output.md](output.md#token-counting-for-output).

## CLI Integration

### tokens Subcommand

See [cli.md](cli.md#tokens). `codemap` and `context` take `--encoding` too, for their token summary.

### Example Output

**Default (total):**
```
Total: 310 tokens
```

**Per-file:**
```
project/src/utils/helpers.rs: 48 tokens
project/src/lib.rs: 175 tokens
project/src/main.rs: 26 tokens
project/tests/integration.rs: 38 tokens
project/Cargo.toml: 23 tokens
Total: 310 tokens
```

**JSON:**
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

## Error Handling

Token counting should never fail - always return a value. No `Result` type - always succeeds with best-effort count.

## Performance

One run each of the release binary's `pith tokens` on a Mac, process start included:

| Input | Time |
|-------|------|
| Empty file (loads the tokenizer) | 0.03s |
| 840KB of Rust | 0.04s, 0.15s CPU |

## Examples

### Basic Usage

```rust
let tokens = count_tokens("Hello, world!");
assert_eq!(tokens, 4);
```

### With Encoding

```rust
let tokens = count_tokens_with_encoding(
    "Hello, world!",
    Encoding::O200kBase
);
```

### Reusable Counter

```rust
let counter = TokenCounter::new(Encoding::Cl100kBase);
let count1 = counter.count("First text");
let count2 = counter.count("Second text");
let counts = counter.count_many(["a", "b", "c"]);
```

### Files of a Project

```rust
let counts = Pith::new("./project").count_tokens()?;
for (path, tokens) in &counts.files {
    println!("{}: {tokens}", path.display());
}
println!("{}", counts.total());
```
