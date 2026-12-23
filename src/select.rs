//! Matching files against `--select` patterns.

use std::path::Path;

use globset::{GlobBuilder, GlobMatcher};

use crate::errors::PithError;
use crate::tree::FileNode;
use crate::walker::strip_dot;

/// How a file was selected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Selection {
    None,
    /// By a wildcard or by naming a directory above it.
    Pattern,
    /// By its own path.
    Exact,
}

/// Compiled selection patterns.
#[derive(Debug, Default)]
pub(crate) struct Selector {
    patterns: Vec<SelectPattern>,
}

#[derive(Debug)]
struct SelectPattern {
    /// As given by the user.
    raw: String,
    exclude: bool,
    /// The pattern read as a plain file or directory path.
    path: String,
    glob: GlobMatcher,
}

/// The outcome of matching a list of files.
pub(crate) struct Selected {
    /// One entry per file.
    pub files: Vec<Selection>,
    /// Each inclusion pattern with the indices of the files it matched.
    pub matches: Vec<(String, Vec<usize>)>,
}

impl Selector {
    /// Compile patterns; a leading `!` excludes files other patterns match.
    pub fn new(patterns: &[String]) -> Result<Self, PithError> {
        let patterns = patterns
            .iter()
            .map(|raw| SelectPattern::new(raw))
            .collect::<Result<Vec<_>, _>>()?;
        if let Some(first) = patterns.first() {
            if patterns.iter().all(|p| p.exclude) {
                return Err(PithError::InvalidPattern {
                    pattern: first.raw.clone(),
                    message: "nothing to exclude from; add a pattern without `!`".to_string(),
                });
            }
        }
        Ok(Self { patterns })
    }

    /// Match every file, by its path below `root` and by its displayed path.
    pub fn select(&self, root: &Path, files: &[&FileNode]) -> Selected {
        let mut selected = Selected {
            files: vec![Selection::None; files.len()],
            matches: Vec::new(),
        };
        if self.patterns.is_empty() {
            return selected;
        }

        let absolute_root = if self.patterns.iter().any(|p| p.path.starts_with('/')) {
            root.canonicalize().ok()
        } else {
            None
        };
        let shown_root = strip_dot(root);
        let names: Vec<Vec<String>> = files
            .iter()
            .map(|file| {
                let below = file.path.strip_prefix(&shown_root).unwrap_or(&file.path);
                let is_root = below.as_os_str().is_empty();
                let relative = if is_root {
                    file.name.clone()
                } else {
                    below.to_string_lossy().into_owned()
                };
                let mut names = vec![relative, file.path.to_string_lossy().into_owned()];
                if let Some(root) = &absolute_root {
                    let absolute = if is_root {
                        root.clone()
                    } else {
                        root.join(below)
                    };
                    names.push(absolute.to_string_lossy().into_owned());
                }
                names
            })
            .collect();

        for pattern in self.patterns.iter().filter(|p| !p.exclude) {
            let hits = pattern.hits(&names);
            for &(index, how) in &hits {
                if selected.files[index] != Selection::Exact {
                    selected.files[index] = how;
                }
            }
            let indices = hits.into_iter().map(|(index, _)| index).collect();
            selected.matches.push((pattern.raw.clone(), indices));
        }
        for pattern in self.patterns.iter().filter(|p| p.exclude) {
            for (index, _) in pattern.hits(&names) {
                selected.files[index] = Selection::None;
            }
        }
        selected
    }
}

impl SelectPattern {
    fn new(raw: &str) -> Result<Self, PithError> {
        let invalid = |message: String| PithError::InvalidPattern {
            pattern: raw.to_string(),
            message,
        };
        let (exclude, text) = match raw.strip_prefix('!') {
            Some(rest) => (true, rest),
            None => (false, raw),
        };
        if text.is_empty() {
            return Err(invalid("empty pattern".to_string()));
        }

        let path = strip_dot(Path::new(text)).to_string_lossy().into_owned();
        let names_directory = path.len() > 1 && path.ends_with('/');
        let path = path.trim_end_matches('/');
        let glob = if names_directory {
            format!("{path}/**")
        } else {
            path.to_string()
        };
        let glob = GlobBuilder::new(&glob)
            .literal_separator(true)
            .build()
            .map_err(|e| invalid(e.kind().to_string()))?
            .compile_matcher();

        // Resolve symlinks, such as /tmp on macOS, as is done for the root.
        let resolved = if path.starts_with('/') {
            Path::new(path).canonicalize().ok()
        } else {
            None
        };
        Ok(Self {
            raw: raw.to_string(),
            exclude,
            path: resolved.map_or(path.to_string(), |p| p.to_string_lossy().into_owned()),
            glob,
        })
    }

    /// Indices of matching files. A pattern that is the path of a file or
    /// directory means just that, so `[slug].ts` can be selected by name.
    fn hits(&self, names: &[Vec<String>]) -> Vec<(usize, Selection)> {
        let by_path = |name: &String| {
            if *name == self.path {
                Some(Selection::Exact)
            } else if self.path == "."
                || name
                    .strip_prefix(&self.path)
                    .is_some_and(|rest| rest.starts_with('/'))
            {
                Some(Selection::Pattern)
            } else {
                None
            }
        };
        let hits: Vec<_> = names
            .iter()
            .enumerate()
            .filter_map(|(i, names)| Some((i, names.iter().find_map(by_path)?)))
            .collect();
        if !hits.is_empty() {
            return hits;
        }
        names
            .iter()
            .enumerate()
            .filter(|(_, names)| names.iter().any(|name| self.glob.is_match(name)))
            .map(|(i, _)| (i, Selection::Pattern))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Select from a fixed tree scanned as `root`, returning paths below it.
    fn select(root: &str, patterns: &[&str]) -> Vec<&'static str> {
        const FILES: &[&str] = &[
            "app/[slug].ts",
            "app/s.ts",
            "src/api/h.rs",
            "src/lib.rs",
            "src/w.ts",
            "Cargo.toml",
            "top.rs",
        ];
        let nodes: Vec<FileNode> = FILES
            .iter()
            .map(|f| FileNode::file(*f, strip_dot(&Path::new(root).join(f)), None, 0, None))
            .collect();
        let patterns: Vec<String> = patterns.iter().map(|p| (*p).to_string()).collect();
        let selected = Selector::new(&patterns)
            .unwrap()
            .select(Path::new(root), &nodes.iter().collect::<Vec<_>>());
        FILES
            .iter()
            .zip(selected.files)
            .filter(|(_, how)| *how != Selection::None)
            .map(|(file, _)| *file)
            .collect()
    }

    #[test]
    fn test_globs_do_not_cross_directories() {
        assert_eq!(select(".", &["*.rs"]), ["top.rs"]);
        assert_eq!(select(".", &["src/*.rs"]), ["src/lib.rs"]);
        assert_eq!(select(".", &["src/*.{rs,ts}"]), ["src/lib.rs", "src/w.ts"]);
        assert_eq!(
            select(".", &["**/*.rs"]),
            ["src/api/h.rs", "src/lib.rs", "top.rs"]
        );
        assert_eq!(select(".", &["**/api/*.rs"]), ["src/api/h.rs"]);
        assert_eq!(select(".", &["**"]).len(), 7);
    }

    #[test]
    fn test_paths_as_printed_and_as_typed() {
        let lib = ["src/lib.rs"];
        for (root, pattern) in [
            (".", "src/lib.rs"),
            (".", "./src/lib.rs"),
            ("./", "src/lib.rs"),
            ("proj", "src/lib.rs"),
            ("proj", "proj/src/lib.rs"),
            ("./proj", "./proj/src/lib.rs"),
            ("proj", "proj/src/l*.rs"),
            ("../proj", "../proj/src/lib.rs"),
            ("/abs/proj", "/abs/proj/src/lib.rs"),
        ] {
            assert_eq!(select(root, &[pattern]), lib, "{root} {pattern}");
        }
    }

    #[test]
    fn test_directories_and_special_names() {
        let src = ["src/api/h.rs", "src/lib.rs", "src/w.ts"];
        assert_eq!(select(".", &["src"]), src);
        assert_eq!(select(".", &["src/"]), src);
        assert_eq!(select(".", &["./src/"]), src);
        assert_eq!(select(".", &["sr"]), [""; 0]);
        assert_eq!(select(".", &["."]).len(), 7);
        assert_eq!(select("proj", &["proj"]).len(), 7);
        assert_eq!(select(".", &["app/[slug].ts"]), ["app/[slug].ts"]);
        assert_eq!(select(".", &["app/[rst].ts"]), ["app/s.ts"]);
    }

    #[test]
    fn test_exclusions() {
        assert_eq!(
            select(".", &["!**/h.rs", "**/*.rs"]),
            ["src/lib.rs", "top.rs"]
        );
        assert_eq!(
            select(".", &["src", "!src/api/"]),
            ["src/lib.rs", "src/w.ts"]
        );
    }

    #[test]
    fn test_invalid_patterns() {
        for pattern in ["src/[", "a{b", "", "!", "!a"] {
            let error = Selector::new(&[pattern.to_string()]).unwrap_err();
            assert!(matches!(error, PithError::InvalidPattern { .. }));
        }
    }
}
