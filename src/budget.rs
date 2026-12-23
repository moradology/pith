//! Fitting codemaps into a token budget.

use std::cmp::Reverse;

use rayon::prelude::*;

use crate::codemap::Codemap;
use crate::imports::{importers, Project};
use crate::render::{is_secondary_in, render_codemap, Detail};
use crate::tokens::TokenCounter;

/// A rendered codemap.
#[derive(Debug, Clone, Default)]
pub(crate) struct Block {
    pub text: String,
    pub tokens: usize,
    /// The most detail that would render the same text, or `None` when a
    /// codemap that has something to show was left out.
    pub detail: Option<Detail>,
}

/// Detail that (primary, secondary) files are raised to, step by step, while
/// there is room. Code gets its members before tests get their names.
const STEPS: [(Detail, Option<Detail>); 8] = [
    (Detail::Names, None),
    (Detail::Index, None),
    (Detail::Shared, None),
    (Detail::Shared, Some(Detail::Names)),
    (Detail::Bare, Some(Detail::Names)),
    (Detail::Bare, Some(Detail::Index)),
    (Detail::Full, Some(Detail::Shared)),
    (Detail::Full, Some(Detail::Full)),
];

const DETAILS: [Detail; 5] = [
    Detail::Full,
    Detail::Bare,
    Detail::Shared,
    Detail::Index,
    Detail::Names,
];

/// Lines that count as much as being imported once.
const LINES_PER_IMPORTER: usize = 200;

fn render(
    codemap: &Codemap,
    project: &Project,
    public_only: bool,
    detail: Detail,
    counter: &TokenCounter,
) -> Block {
    let text = render_codemap(codemap, project, public_only, detail);
    Block {
        tokens: counter.count(&text),
        text,
        detail: Some(detail),
    }
}

/// Render codemaps in full detail.
pub(crate) fn render_full(
    codemaps: &[&Codemap],
    project: &Project,
    public_only: bool,
    counter: &TokenCounter,
) -> Vec<Block> {
    codemaps
        .par_iter()
        .map(|codemap| render(codemap, project, public_only, Detail::Full, counter))
        .collect()
}

/// Every codemap at every level of detail, to choose from.
pub(crate) struct Levels {
    /// By descending detail.
    options: Vec<[Block; 5]>,
    secondary: Vec<bool>,
    /// The most important files first.
    order: Vec<usize>,
}

impl Levels {
    pub fn new(
        codemaps: &[&Codemap],
        full: &[Block],
        project: &Project,
        public_only: bool,
        counter: &TokenCounter,
    ) -> Self {
        let options: Vec<[Block; 5]> = codemaps
            .par_iter()
            .zip(full)
            .map(|(codemap, full)| {
                let mut previous = full.clone();
                DETAILS.map(|detail| {
                    if detail == Detail::Full {
                        return full.clone();
                    }
                    // Without a loss, a file still counts as shown in more detail.
                    let block = render(codemap, project, public_only, detail, counter);
                    if block.text != previous.text {
                        previous = block;
                    }
                    previous.clone()
                })
            })
            .collect();

        // Most imported first, as that is what the rest is written against, and
        // large files, as that is where much of the work is done. Among similar
        // ones, shallow files tend to define a project's main interfaces.
        let secondary: Vec<bool> = codemaps
            .iter()
            .map(|c| is_secondary_in(&c.path, project.root))
            .collect();
        let mut order: Vec<usize> = (0..codemaps.len()).collect();
        let importers = importers(codemaps, project);
        order.sort_by_key(|&i| {
            let last = codemaps[i].declarations.last();
            let size = last.map_or(0, |d| d.location().end_line) / LINES_PER_IMPORTER;
            let importance = (importers[i] + size + 1).ilog2();
            let depth = codemaps[i].path.components().count();
            (secondary[i], Reverse(importance), depth, i)
        });

        Self {
            options,
            secondary,
            order,
        }
    }

    /// Reduce detail to fit `limit` tokens.
    pub fn fit(&self, limit: usize) -> Vec<Block> {
        let Self {
            options,
            secondary,
            order,
        } = self;
        if options.iter().map(|o| o[0].tokens).sum::<usize>() <= limit {
            return options.iter().map(|o| o[0].clone()).collect();
        }

        let mut chosen: Vec<Option<Detail>> = vec![None; options.len()];
        let tokens = |i: usize, detail: Option<Detail>| {
            detail.map_or(0, |detail| options[i][detail as usize].tokens)
        };
        let mut used = 0;

        // No file may take more than a quarter, until the end, when the largest may
        // have what is left. Mere names may take half before others get more.
        let names = [(limit / 4, false, STEPS[0]), (limit / 2, false, STEPS[0])];
        let rounds = [(limit / 4, false), (limit, false), (limit, true)]
            .into_iter()
            .flat_map(|(share, last)| STEPS.map(|step| (share, last, step)));
        let rounds = names.into_iter().chain(rounds);
        for (share, last, (primary, other)) in rounds {
            let mut refused = false;
            for &i in order {
                let Some(target) = (if secondary[i] { other } else { Some(primary) }) else {
                    continue;
                };
                if chosen[i].is_some_and(|detail| detail <= target) {
                    continue;
                }
                // Do not feed tests what the code had no room for, unless it is certain
                // that the code cannot use it.
                if secondary[i] && refused && !last {
                    break;
                }
                let cost = tokens(i, Some(target));
                if cost > share {
                    refused = true;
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
            .iter()
            .zip(chosen)
            .map(|(options, detail)| match detail {
                Some(detail) => options[detail as usize].clone(),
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
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::codemap::{extract_codemap, ExtractOptions};
    use crate::filter::Language;

    fn fit(
        codemaps: &[&Codemap],
        full: Vec<Block>,
        project: &Project,
        public_only: bool,
        limit: usize,
        counter: &TokenCounter,
    ) -> Vec<Block> {
        Levels::new(codemaps, &full, project, public_only, counter).fit(limit)
    }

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
        let project = Project::new(Path::new(""), &refs);
        let rendered = render_full(&refs, &project, true, &counter);
        let full: usize = rendered.iter().map(|b| b.tokens).sum();
        for limit in (0..=full).step_by(37) {
            let blocks = fit(&refs, rendered.clone(), &project, true, limit, &counter);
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
        let project = Project::new(Path::new(""), &refs);
        let counter = TokenCounter::default();
        let full = render_full(&refs, &project, true, &counter);
        let blocks = fit(&refs, full, &project, true, 9_000, &counter);
        assert_eq!(blocks[0].detail, Some(Detail::Full));
        assert_eq!(blocks[3].detail, None);
    }

    #[test]
    fn test_tests_wait_for_large_files() {
        let options = ExtractOptions::default();
        let map = |path: &str, functions: usize| {
            let code = (0..functions)
                .map(|i| format!("pub fn operation_number_{i}(input: &str) -> usize {{}}\n"))
                .collect::<Vec<_>>()
                .concat();
            extract_codemap(Path::new(path), &code, Language::Rust, &options)
        };
        let mut codemaps = vec![map("src/lib.rs", 120)];
        codemaps.extend((0..8).map(|i| map(&format!("tests/t{i}.rs"), 12)));
        let refs: Vec<&Codemap> = codemaps.iter().collect();
        let project = Project::new(Path::new(""), &refs);
        let counter = TokenCounter::default();
        let full = render_full(&refs, &project, false, &counter);
        for limit in [1_500, 2_000, 3_000, 4_000] {
            let blocks = fit(&refs, full.clone(), &project, false, limit, &counter);
            assert!(blocks[0].detail.is_some(), "at {limit}");
        }
    }
}
