//! Fitting codemaps into a token budget.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::path::Path;

use rayon::prelude::*;

use crate::codemap::Codemap;
use crate::filter::Language;
use crate::render::{is_secondary_in, relative, render_codemap, Detail};
use crate::tokens::TokenCounter;

/// A rendered codemap.
#[derive(Debug, Clone, Default)]
pub(crate) struct Block {
    pub text: String,
    pub tokens: usize,
    /// The least detail that would render the same text, or `None` when a
    /// codemap that has something to show was left out.
    pub detail: Option<Detail>,
}

/// Detail that (primary, secondary) files are raised to, step by step, while
/// there is room. Code gets its members before tests get their names.
const STEPS: [(Detail, Option<Detail>); 7] = [
    (Detail::Names, None),
    (Detail::Outline, None),
    (Detail::Signatures, None),
    (Detail::Signatures, Some(Detail::Names)),
    (Detail::Signatures, Some(Detail::Outline)),
    (Detail::Full, Some(Detail::Outline)),
    (Detail::Full, Some(Detail::Full)),
];

const DETAILS: [Detail; 4] = [
    Detail::Full,
    Detail::Signatures,
    Detail::Outline,
    Detail::Names,
];

fn render(
    codemap: &Codemap,
    root: &Path,
    public_only: bool,
    detail: Detail,
    counter: &TokenCounter,
) -> Block {
    let text = render_codemap(codemap, root, public_only, detail);
    Block {
        tokens: counter.count(&text),
        text,
        detail: Some(detail),
    }
}

/// Render codemaps in full detail.
pub(crate) fn render_full(
    codemaps: &[&Codemap],
    root: &Path,
    public_only: bool,
    counter: &TokenCounter,
) -> Vec<Block> {
    codemaps
        .par_iter()
        .map(|codemap| render(codemap, root, public_only, Detail::Full, counter))
        .collect()
}

/// Reduce the detail of fully rendered codemaps to fit `limit` tokens.
pub(crate) fn fit(
    codemaps: &[&Codemap],
    full: Vec<Block>,
    root: &Path,
    public_only: bool,
    limit: usize,
    counter: &TokenCounter,
) -> Vec<Block> {
    if full.iter().map(|b| b.tokens).sum::<usize>() <= limit {
        return full;
    }

    // Every rendering of every file, by descending detail.
    let options: Vec<[Block; 4]> = codemaps
        .par_iter()
        .zip(full)
        .map(|(codemap, full)| {
            let mut previous = full.clone();
            DETAILS.map(|detail| {
                if detail == Detail::Full {
                    return full.clone();
                }
                // Without a loss, a file still counts as shown in more detail.
                let block = render(codemap, root, public_only, detail, counter);
                if block.text != previous.text {
                    previous = block;
                }
                previous.clone()
            })
        })
        .collect();

    // Most imported first, as that is what the rest is written against. Among
    // similar ones, shallow files tend to define a project's main interfaces.
    let secondary: Vec<bool> = codemaps
        .iter()
        .map(|c| is_secondary_in(&c.path, root))
        .collect();
    let mut order: Vec<usize> = (0..codemaps.len()).collect();
    let importers = importers(codemaps, root);
    order.sort_by_key(|&i| {
        let importance = (importers[i] + 1).ilog2();
        let depth = codemaps[i].path.components().count();
        (secondary[i], Reverse(importance), depth, i)
    });

    let mut chosen: Vec<Option<Detail>> = vec![None; codemaps.len()];
    let tokens = |i: usize, detail: Option<Detail>| {
        detail.map_or(0, |detail| options[i][detail as usize].tokens)
    };
    let mut used = 0;

    // No file may take more than a quarter, until the end, when the largest may
    // have what is left.
    let rounds = [limit / 4, limit]
        .into_iter()
        .flat_map(|share| STEPS.map(|step| (share, step)));
    for (share, (primary, other)) in rounds {
        let mut refused = false;
        for &i in &order {
            let Some(target) = (if secondary[i] { other } else { Some(primary) }) else {
                continue;
            };
            if chosen[i].is_some_and(|detail| detail <= target) {
                continue;
            }
            // Do not feed tests what the code had no room for.
            if secondary[i] && refused {
                break;
            }
            let cost = tokens(i, Some(target));
            if cost > share {
                continue;
            }
            let next = used - tokens(i, chosen[i]) + cost;
            if next <= limit {
                used = next;
                chosen[i] = Some(target);
            } else {
                refused = true;
            }
        }
    }

    options
        .into_iter()
        .zip(chosen)
        .map(|(options, detail)| match detail {
            Some(detail) => {
                let [full, signatures, outline, names] = options;
                match detail {
                    Detail::Full => full,
                    Detail::Signatures => signatures,
                    Detail::Outline => outline,
                    Detail::Names => names,
                }
            }
            // Nothing is lost by leaving out a file with nothing to show.
            None if options[0].text.is_empty() => Block {
                detail: Some(Detail::Full),
                ..Block::default()
            },
            None => Block::default(),
        })
        .map(|block| {
            // A reduction to nothing is as good as leaving the file out.
            if block.text.is_empty() && block.detail != Some(Detail::Full) {
                Block::default()
            } else {
                block
            }
        })
        .collect()
}

/// Files that stand for the directory they are in.
const ENTRY_POINTS: [&str; 5] = ["lib", "mod", "index", "__init__", "main"];

/// The name a file is imported by, as far as it can be told from its path.
fn import_name(path: &Path, language: Language) -> Option<String> {
    let stem = path.file_stem()?.to_str()?;
    let name = if language == Language::Go || ENTRY_POINTS.contains(&stem) {
        path.parent()?
            .components()
            .filter_map(|c| c.as_os_str().to_str())
            .rfind(|c| *c != "src")?
    } else {
        stem
    };
    Some(name.replace('-', "_"))
}

/// Estimate how many of the files import each file.
///
/// Import paths are not resolved, only matched by their last part. Where that
/// fits several files, the ones closest to the importing file count.
fn importers(codemaps: &[&Codemap], root: &Path) -> Vec<usize> {
    let paths: Vec<&Path> = codemaps.iter().map(|c| relative(&c.path, root)).collect();
    let mut named: HashMap<String, Vec<usize>> = HashMap::new();
    let mut local: HashSet<String> = HashSet::new();
    for (i, codemap) in codemaps.iter().enumerate() {
        if let Some(name) = import_name(paths[i], codemap.language) {
            named.entry(name.clone()).or_default().push(i);
            local.insert(name);
        }
        let directories = paths[i].parent().into_iter().flat_map(Path::components);
        local.extend(directories.filter_map(|c| Some(c.as_os_str().to_str()?.replace('-', "_"))));
    }

    let mut counts: Vec<usize> = paths
        .iter()
        // The rest of a package rarely imports its entry point.
        .map(|path| {
            let stem = path.file_stem().and_then(|s| s.to_str());
            usize::from(stem.is_some_and(|s| ENTRY_POINTS.contains(&s))) * 3
        })
        .collect();
    for (i, codemap) in codemaps.iter().enumerate() {
        let targets: HashSet<String> = codemap
            .imports
            .iter()
            .filter_map(|import| imported_name(&import.source, codemap.language, &local))
            .collect();
        for target in targets {
            let candidates = named.get(&target).map_or(&[][..], Vec::as_slice);
            let shared = |other: usize| {
                let pairs = paths[i].components().zip(paths[other].components());
                pairs.take_while(|(a, b)| a == b).count()
            };
            let closest = candidates.iter().map(|&other| shared(other)).max();
            for &other in candidates {
                if other != i && Some(shared(other)) == closest {
                    counts[other] += 1;
                }
            }
        }
    }
    counts
}

/// The last part of an import path, unless it leads out of the project.
fn imported_name(source: &str, language: Language, local: &HashSet<String>) -> Option<String> {
    let parts: Vec<&str> = match language {
        Language::Rust => source.split("::").collect(),
        Language::Python => source.split('.').collect(),
        _ => source.split('/').collect(),
    };
    let first = parts.first()?.replace('-', "_");
    let is_local = matches!(
        first.as_str(),
        "" | "." | ".." | "~" | "crate" | "self" | "super"
    ) || first.starts_with('@')
        || (language == Language::Go && first.contains('.'))
        // `import 'path'` is a package in JavaScript.
        || (local.contains(&first)
            && (parts.len() > 1 || matches!(language, Language::Rust | Language::Python)));
    let last = match language {
        Language::Rust | Language::Python | Language::Go => parts.last()?,
        // `./a.js` is how TypeScript refers to `a.ts`.
        _ => parts.last()?.split('.').next()?,
    };
    (is_local && !last.is_empty()).then(|| last.replace('-', "_"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codemap::{extract_codemap, ExtractOptions};
    use crate::filter::Language;

    fn codemaps() -> Vec<Codemap> {
        ["src/lib.rs", "src/deep/inner.rs", "tests/a.rs"]
            .iter()
            .map(|path| {
                let code = (0..20)
                    .map(|i| format!("use a::b{i};\npub struct S{i} {{ pub field: u{i} }}\n"))
                    .collect::<Vec<_>>()
                    .concat();
                extract_codemap(
                    Path::new(path),
                    &code,
                    Language::Rust,
                    &ExtractOptions::default(),
                )
            })
            .collect()
    }

    #[test]
    fn test_every_budget_is_respected() {
        let codemaps = codemaps();
        let refs: Vec<&Codemap> = codemaps.iter().collect();
        let counter = TokenCounter::default();
        let rendered = render_full(&refs, Path::new(""), true, &counter);
        let full: usize = rendered.iter().map(|b| b.tokens).sum();
        for limit in (0..=full).step_by(37) {
            let blocks = fit(
                &refs,
                rendered.clone(),
                Path::new(""),
                true,
                limit,
                &counter,
            );
            let used: usize = blocks.iter().map(|b| b.tokens).sum();
            assert!(used <= limit, "{used} > {limit}");
            // Tests never keep more detail than the main code.
            let rank = |b: &Block| b.detail.map_or(9, |d| d as usize);
            assert!(rank(&blocks[2]) >= rank(&blocks[0]), "at {limit}");
        }
    }

    #[test]
    fn test_one_large_file_does_not_starve_the_rest() {
        let mut codemaps = codemaps();
        let code = (0..2_000)
            .map(|i| format!("pub fn generated_binding_{i}() {{}}\n"))
            .collect::<Vec<_>>()
            .concat();
        codemaps.push(extract_codemap(
            Path::new("big.rs"),
            &code,
            Language::Rust,
            &ExtractOptions::default(),
        ));
        let refs: Vec<&Codemap> = codemaps.iter().collect();
        let (root, counter) = (Path::new(""), TokenCounter::default());
        let full = render_full(&refs, root, true, &counter);
        let blocks = fit(&refs, full, root, true, 9_000, &counter);
        assert_eq!(blocks[0].detail, Some(Detail::Full));
        assert_eq!(blocks[3].detail, None);
    }

    #[test]
    fn test_importers_are_counted() {
        let files = [
            ("core/src/domain.ts", ""),
            ("app/domain.ts", ""),
            (
                "app/a.ts",
                "import { x } from './domain.js';\nimport 'path';\n",
            ),
            ("core/src/b.ts", "import { x } from './domain';\n"),
            (
                "core/src/c.ts",
                "import { x } from '@org/core';\nimport './domain';\n",
            ),
            ("core/src/index.ts", ""),
            ("app/path.ts", ""),
        ];
        let codemaps: Vec<Codemap> = files
            .iter()
            .map(|(path, code)| {
                let options = ExtractOptions::default();
                extract_codemap(Path::new(path), code, Language::TypeScript, &options)
            })
            .collect();
        let refs: Vec<&Codemap> = codemaps.iter().collect();
        let counts = importers(&refs, Path::new(""));
        assert_eq!(counts, [2, 1, 0, 0, 0, 4, 0]);
    }
}
