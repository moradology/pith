//! Token counting for LLM context budget management.
//!
//! Uses tiktoken-rs for accurate OpenAI-compatible token counts,
//! with a fallback heuristic when tiktoken is unavailable.

use std::sync::OnceLock;

use rayon::prelude::*;
use tiktoken_rs::CoreBPE;

/// Token encoding to use for counting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Encoding {
    /// cl100k_base: GPT-4, GPT-3.5-turbo, ChatGPT
    #[default]
    Cl100kBase,
    /// o200k_base: GPT-4o
    O200kBase,
}

impl std::fmt::Display for Encoding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Encoding::Cl100kBase => write!(f, "cl100k_base"),
            Encoding::O200kBase => write!(f, "o200k_base"),
        }
    }
}

impl std::str::FromStr for Encoding {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "cl100k" | "cl100k_base" => Ok(Encoding::Cl100kBase),
            "o200k" | "o200k_base" => Ok(Encoding::O200kBase),
            _ => Err(format!("unknown encoding: {}", s)),
        }
    }
}

// Cached tokenizers - initialized once per encoding
static CL100K: OnceLock<Option<CoreBPE>> = OnceLock::new();
static O200K: OnceLock<Option<CoreBPE>> = OnceLock::new();

fn get_tokenizer(encoding: Encoding) -> Option<&'static CoreBPE> {
    match encoding {
        Encoding::Cl100kBase => CL100K
            .get_or_init(|| tiktoken_rs::cl100k_base().ok())
            .as_ref(),
        Encoding::O200kBase => O200K
            .get_or_init(|| tiktoken_rs::o200k_base().ok())
            .as_ref(),
    }
}

/// Count tokens using tiktoken.
fn tiktoken_count(text: &str, encoding: Encoding) -> Option<usize> {
    let bpe = get_tokenizer(encoding)?;
    let count = |chunk: &&str| -> usize {
        split_long_runs(chunk)
            .into_iter()
            .map(|part| bpe.encode_ordinary(part).len())
            .sum()
    };
    let chunks = split_at_token_boundaries(text);
    Some(match chunks.as_slice() {
        [chunk] => count(chunk),
        chunks => chunks.par_iter().map(count).sum(),
    })
}

/// Longest unbroken run handed to the tokenizer, in bytes.
///
/// Its time is quadratic in the length of a run, and it panics on about a
/// million whitespace characters.
const MAX_RUN_BYTES: usize = 4096;

/// Cut runs of only letters, only punctuation or only whitespace that exceed
/// `MAX_RUN_BYTES`. A cut may cost a token; text without such runs is unchanged.
fn split_long_runs(text: &str) -> Vec<&str> {
    #[derive(Clone, Copy, PartialEq)]
    enum Run {
        Space,
        Word,
        Symbol,
        /// Digits, which tokenizers already split into short groups.
        Broken,
    }

    if text.len() <= MAX_RUN_BYTES {
        return vec![text];
    }

    let mut parts = Vec::new();
    let mut start = 0;
    let (mut run, mut run_start) = (Run::Broken, 0);
    for (at, c) in text.char_indices() {
        let next = if c.is_whitespace() {
            Run::Space
        } else if c.is_alphabetic() {
            Run::Word
        } else if c.is_numeric() {
            Run::Broken
        } else if c.is_ascii() || run != Run::Word {
            Run::Symbol
        } else {
            Run::Word // combining marks do not end a word
        };
        if next != run || next == Run::Broken {
            (run, run_start) = (next, at);
        } else if at - run_start >= MAX_RUN_BYTES {
            parts.push(&text[start..at]);
            (start, run_start) = (at, at);
        }
    }
    parts.push(&text[start..]);
    parts
}

/// Target chunk size when tokenizing large texts in parallel.
const CHUNK_BYTES: usize = 64 * 1024;

/// Split text into chunks whose token counts add up to exactly that of the whole.
///
/// Both encodings first cut text into pieces with a regex, and no piece spans a
/// newline followed by a character that is neither whitespace nor `/` (o200k
/// lets punctuation absorb `[\r\n/]*`), so those are the only places we split.
fn split_at_token_boundaries(text: &str) -> Vec<&str> {
    let mut chunks = Vec::with_capacity(text.len() / CHUNK_BYTES + 1);
    let mut start = 0;
    for (newline, _) in text.match_indices('\n') {
        let at = newline + 1;
        if at - start >= CHUNK_BYTES
            && text[at..]
                .chars()
                .next()
                .is_some_and(|c| !c.is_whitespace() && c != '/')
        {
            chunks.push(&text[start..at]);
            start = at;
        }
    }
    chunks.push(&text[start..]);
    chunks
}

/// Fallback heuristic: ~4 characters per token.
fn fallback_count(text: &str) -> usize {
    // Rough approximation based on average English text
    // Code tends to have ~3.5 chars/token, prose ~4.2
    // Using 4 as middle ground
    text.len().div_ceil(4)
}

/// Count tokens in text using the default encoding (cl100k_base).
///
/// This function never fails - it falls back to a heuristic if
/// tiktoken is unavailable.
///
/// # Examples
///
/// ```
/// use pith::tokens::count_tokens;
///
/// let count = count_tokens("Hello, world!");
/// assert!(count > 0);
/// ```
pub fn count_tokens(text: &str) -> usize {
    count_tokens_with_encoding(text, Encoding::default())
}

/// Count tokens in text using the specified encoding.
///
/// Falls back to a character-based heuristic (~4 chars/token)
/// if tiktoken is unavailable.
///
/// # Examples
///
/// ```
/// use pith::tokens::{count_tokens_with_encoding, Encoding};
///
/// let count = count_tokens_with_encoding("Hello, world!", Encoding::O200kBase);
/// assert!(count > 0);
/// ```
pub fn count_tokens_with_encoding(text: &str, encoding: Encoding) -> usize {
    tiktoken_count(text, encoding).unwrap_or_else(|| fallback_count(text))
}

/// Reusable token counter with cached tokenizer.
///
/// Use this when counting tokens for many strings to avoid
/// repeated tokenizer lookups.
///
/// # Examples
///
/// ```
/// use pith::tokens::{TokenCounter, Encoding};
///
/// let counter = TokenCounter::new(Encoding::Cl100kBase);
/// let count1 = counter.count("First text");
/// let count2 = counter.count("Second text");
/// ```
pub struct TokenCounter {
    encoding: Encoding,
}

impl TokenCounter {
    /// Create a new token counter with the specified encoding.
    pub fn new(encoding: Encoding) -> Self {
        Self { encoding }
    }

    /// Count tokens in the given text.
    pub fn count(&self, text: &str) -> usize {
        count_tokens_with_encoding(text, self.encoding)
    }

    /// Return token boundary offsets for `text`.
    ///
    /// The returned vector contains the start offset (in bytes) for each token,
    /// plus a final entry equal to `text.len()`.
    ///
    /// Returns `None` if the tokenizer is unavailable or the boundaries can't be
    /// reconstructed.
    pub fn token_boundaries(&self, text: &str) -> Option<Vec<usize>> {
        let bpe = get_tokenizer(self.encoding)?;

        let tokens: Vec<_> = split_long_runs(text)
            .into_iter()
            .flat_map(|part| bpe.encode_ordinary(part))
            .collect();
        let mut boundaries = Vec::with_capacity(tokens.len() + 1);
        boundaries.push(0);

        let mut offset = 0usize;
        for token_bytes in bpe._decode_native_and_split(tokens) {
            offset += token_bytes.len();
            boundaries.push(offset);
        }

        if offset != text.len() {
            return None;
        }

        Some(boundaries)
    }

    /// Count tokens for multiple texts.
    pub fn count_many<'a>(&self, texts: impl IntoIterator<Item = &'a str>) -> Vec<usize> {
        texts.into_iter().map(|t| self.count(t)).collect()
    }

    /// Get the encoding this counter uses.
    pub fn encoding(&self) -> Encoding {
        self.encoding
    }
}

impl Default for TokenCounter {
    fn default() -> Self {
        Self::new(Encoding::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_empty_string() {
        assert_eq!(count_tokens(""), 0);
    }

    #[test]
    fn test_simple_text() {
        let count = count_tokens("Hello, world!");
        // Should be a small number of tokens
        assert!(count > 0 && count < 10);
    }

    #[test]
    fn test_code() {
        let code = r#"
fn main() {
    println!("Hello, world!");
}
"#;
        let count = count_tokens(code);
        assert!(count > 0);
    }

    #[test]
    fn test_fallback_approximation() {
        // Test the fallback directly
        assert_eq!(fallback_count(""), 0);
        assert_eq!(fallback_count("a"), 1);
        assert_eq!(fallback_count("abcd"), 1);
        assert_eq!(fallback_count("abcde"), 2);
        assert_eq!(fallback_count("abcdefgh"), 2);
    }

    #[test]
    fn test_encoding_from_str() {
        assert_eq!("cl100k".parse::<Encoding>().unwrap(), Encoding::Cl100kBase);
        assert_eq!(
            "cl100k_base".parse::<Encoding>().unwrap(),
            Encoding::Cl100kBase
        );
        assert_eq!("o200k".parse::<Encoding>().unwrap(), Encoding::O200kBase);
        assert!("invalid".parse::<Encoding>().is_err());
    }

    #[test]
    fn test_token_counter() {
        let counter = TokenCounter::new(Encoding::Cl100kBase);
        let count = counter.count("Test text");
        assert!(count > 0);
    }

    #[test]
    fn test_count_many() {
        let counter = TokenCounter::default();
        let counts = counter.count_many(["one", "two", "three"]);
        assert_eq!(counts.len(), 3);
        assert!(counts.iter().all(|&c| c > 0));
    }

    #[test]
    fn test_long_runs_are_bounded() {
        let letters = "ACGT".repeat(5_000);
        let marks = "\u{e01}\u{e31}".repeat(5_000);
        for text in [
            &" \n".repeat(10_000),
            &letters,
            &"=-".repeat(10_000),
            &marks,
        ] {
            let parts = split_long_runs(text);
            assert_eq!(&parts.concat(), text);
            assert!(parts.iter().all(|p| p.len() <= MAX_RUN_BYTES + 4));
            assert!(count_tokens(text) > 0);
        }
        let boundaries = TokenCounter::default().token_boundaries(&letters).unwrap();
        assert_eq!(boundaries.last(), Some(&letters.len()));
    }

    #[test]
    fn test_ordinary_text_is_not_cut() {
        let base64 = "QUJD+ab1/".repeat(2_000);
        let prose = "words and 12345 more, ".repeat(2_000);
        for text in [base64, prose] {
            assert_eq!(split_long_runs(&text), [text.as_str()]);
        }
    }

    #[test]
    fn test_parallel_count_is_exact() {
        let line = "}\n/path // x\n\tfoo(\"é\") ;\n\n\n#tag 1234567\r\n  end,\n日本語\n";
        let text = line.repeat(12_000);
        assert!(split_at_token_boundaries(&text).len() > 4);
        for encoding in [Encoding::Cl100kBase, Encoding::O200kBase] {
            let whole = get_tokenizer(encoding)
                .unwrap()
                .encode_ordinary(&text)
                .len();
            assert_eq!(count_tokens_with_encoding(&text, encoding), whole);
        }
    }
}
