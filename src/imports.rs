//! How the files of a project refer to each other.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::codemap::{Codemap, Declaration, Import};
use crate::filter::{detect_language, Language};

/// What there is to know about the project as a whole to show one of its files.
#[derive(Debug)]
pub(crate) struct Project<'a> {
    pub root: &'a Path,
    /// Names of its files and directories, as import paths spell them.
    local: HashSet<String>,
    /// Those that an absolute Python import can start with, as they do not lie
    /// within a package.
    top_level: HashSet<String>,
    /// Names of the traits it declares.
    traits: HashSet<String>,
}

impl<'a> Project<'a> {
    pub fn new(root: &'a Path, codemaps: &[&Codemap]) -> Self {
        let mut names = neighbours(root);
        let mut traits = HashSet::new();
        let paths: Vec<&Path> = codemaps.iter().map(|c| relative(&c.path, root)).collect();
        let packages: HashSet<&Path> = paths
            .iter()
            .filter(|path| path.file_stem().is_some_and(|stem| stem == "__init__"))
            .filter_map(|path| path.parent())
            .collect();
        let is_packaged = |path: &Path| {
            path.parent()
                .is_some_and(|parent| packages.contains(parent))
        };
        for (codemap, path) in codemaps.iter().zip(&paths) {
            if let Some(name) = import_name(path, codemap.language) {
                // An entry point has the name of its directory, added below.
                let is_file = path.file_stem().is_some_and(|stem| stem == name.as_str());
                names.push((name, is_file && !is_packaged(path)));
            }
            for directory in path.ancestors().skip(1) {
                names.extend(module_name(directory).map(|name| (name, !is_packaged(directory))));
            }
            collect_traits(&codemap.declarations, &mut traits);
        }
        let top_level = names.iter().filter(|(_, is_top_level)| *is_top_level);
        Self {
            root,
            top_level: top_level.map(|(name, _)| name.clone()).collect(),
            local: names.into_iter().map(|(name, _)| name).collect(),
            traits,
        }
    }

    /// Whether the project declares the trait of an `impl`, given as in
    /// `store::Get<T> for &Type`.
    pub fn declares_trait(&self, implemented: &str) -> bool {
        let path = implemented.split(" for ").next().unwrap_or_default();
        let path = path.split('<').next().unwrap_or_default();
        path.rsplit("::")
            .next()
            .is_some_and(|name| self.traits.contains(name.trim()))
    }

    /// Whether an import path leads to a file of the project.
    pub fn is_local(&self, source: &str, language: Language) -> bool {
        let parts = path_parts(source, language);
        let first = parts[0].replace('-', "_");
        let is_known = |name: &str| self.local.contains(name);
        match first.as_str() {
            "" | "." | ".." | "~" | "@" | "crate" | "self" | "super" => true,
            // `@components/a` can be an alias, `@scope/name` a package of a
            // monorepo, or either comes from elsewhere.
            scoped if scoped.starts_with('@') => {
                let package = parts.get(1).map(|name| name.replace('-', "_"));
                is_known(&scoped[1..]) || package.is_some_and(|name| is_known(&name))
            }
            domain if language == Language::Go && domain.contains('.') => true,
            name if language == Language::Python => self.top_level.contains(name),
            // `import 'path'` is a package in JavaScript.
            name => is_known(name) && (parts.len() > 1 || language == Language::Rust),
        }
    }

    /// Names of the files that an import may refer to, if they are in the
    /// project.
    fn imported_names(&self, import: &Import, language: Language) -> Vec<String> {
        if !self.is_local(&import.source, language) {
            return Vec::new();
        }
        let parts = path_parts(&import.source, language);
        let last = parts.last().copied().unwrap_or_default();
        let last = match language {
            Language::Rust | Language::Python | Language::Go => last,
            // `./a.js` is how TypeScript refers to `a.ts`.
            _ => last.split('.').next().unwrap_or_default(),
        };
        let mut names = vec![last.replace('-', "_")];
        // `from . import a` and `use crate::a` have the file among the names.
        if matches!(language, Language::Rust | Language::Python) {
            let items = import.items.iter();
            names.extend(items.filter_map(|i| Some(i.split_whitespace().next()?.to_string())));
        }
        names.retain(|name| !name.is_empty());
        names
    }
}

fn path_parts(source: &str, language: Language) -> Vec<&str> {
    match language {
        Language::Rust => source.split("::").collect(),
        Language::Python => source.split('.').collect(),
        _ => source.split('/').collect(),
    }
}

/// The name of a file or directory as import paths spell it.
fn module_name(path: &Path) -> Option<String> {
    Some(path.file_stem()?.to_str()?.replace('-', "_"))
}

/// Names of what lies around the scan root, up to the root of its repository, and
/// whether they are outside of any Python package. One package or directory of a
/// project is often scanned by itself.
fn neighbours(root: &Path) -> Vec<(String, bool)> {
    let path = if root.as_os_str().is_empty() {
        Path::new(".")
    } else {
        root
    };
    let Ok(path) = path.canonicalize() else {
        return Vec::new();
    };
    let is_packaged = |path: &Path| {
        path.parent()
            .is_some_and(|parent| parent.join("__init__.py").exists())
    };
    let mut names = Vec::new();
    if path.is_dir() {
        names.extend(module_name(&path).map(|name| (name, !is_packaged(&path))));
    }
    let Some(repository) = path.ancestors().find(|a| a.join(".git").exists()) else {
        return names;
    };
    for directory in path.ancestors().skip(1) {
        if !directory.starts_with(repository) {
            break;
        }
        let is_top_level = !directory.join("__init__.py").exists();
        for entry in entries(directory) {
            let is_directory = entry.is_dir();
            if is_directory || detect_language(&entry).is_some() {
                names.extend(module_name(&entry).map(|name| (name, is_top_level)));
            }
            // Packages next to this one's group, as `packages/db` for `apps/api`.
            if is_directory && !entry.ends_with("node_modules") {
                let packages =
                    entries(&entry).filter(|p| MANIFESTS.iter().any(|m| p.join(m).exists()));
                names.extend(packages.filter_map(|p| Some((module_name(&p)?, true))));
            }
        }
    }
    names
}

/// Files that a package has at its top.
const MANIFESTS: [&str; 4] = ["Cargo.toml", "package.json", "pyproject.toml", "go.mod"];

/// What a directory contains, except for hidden entries.
fn entries(directory: &Path) -> impl Iterator<Item = PathBuf> {
    let entries = directory.read_dir().into_iter().flatten().flatten();
    entries
        .filter(|entry| !entry.file_name().to_string_lossy().starts_with('.'))
        .map(|entry| entry.path())
}

fn collect_traits(declarations: &[Declaration], traits: &mut HashSet<String>) {
    for declaration in declarations {
        if let Declaration::Trait { name, .. } = declaration {
            traits.insert(name.clone());
        }
        collect_traits(declaration.children(), traits);
    }
}

/// A path as shown under the scan root, which is stated once per section.
pub(crate) fn relative<'a>(path: &'a Path, root: &Path) -> &'a Path {
    match path.strip_prefix(root) {
        Ok(relative) if !relative.as_os_str().is_empty() => relative,
        _ => path, // the root is this file
    }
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
pub(crate) fn importers(codemaps: &[&Codemap], project: &Project) -> Vec<usize> {
    let paths: Vec<&Path> = codemaps
        .iter()
        .map(|c| relative(&c.path, project.root))
        .collect();
    let mut named: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, codemap) in codemaps.iter().enumerate() {
        if let Some(name) = import_name(paths[i], codemap.language) {
            named.entry(name).or_default().push(i);
        }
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
            .flat_map(|import| project.imported_names(import, codemap.language))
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codemap::{extract_codemap, ExtractOptions};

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
        let counts = importers(&refs, &Project::new(Path::new(""), &refs));
        assert_eq!(counts, [2, 1, 0, 0, 0, 4, 0]);
    }

    #[test]
    fn test_scoped_packages_are_only_local_if_known() {
        let map = |path: &str| {
            let options = ExtractOptions::default();
            extract_codemap(Path::new(path), "", Language::TypeScript, &options)
        };
        let maps = [map("packages/ui/src/index.ts"), map("src/components/a.ts")];
        let refs: Vec<&Codemap> = maps.iter().collect();
        let project = Project::new(Path::new("no/such/root"), &refs);
        for (source, expected) in [
            ("./a", true),
            ("@/lib/a", true),
            ("@acme/ui", true),
            ("@components/a", true),
            ("@mui/material", false),
            ("react", false),
        ] {
            assert_eq!(
                project.is_local(source, Language::TypeScript),
                expected,
                "{source}"
            );
        }
    }

    #[test]
    fn test_neighbours_within_a_repository_are_local() {
        let dir = tempfile::tempdir().unwrap();
        for path in [
            ".git",
            "crates/my-core/src",
            "crates/app/src",
            "packages/db",
        ] {
            std::fs::create_dir_all(dir.path().join(path)).unwrap();
        }
        std::fs::write(dir.path().join("packages/db/package.json"), "{}").unwrap();
        let root = dir.path().join("crates/app");
        let project = Project::new(&root, &[]);
        assert!(project.is_local("my_core::store", Language::Rust));
        assert!(project.is_local("app::run", Language::Rust));
        assert!(project.is_local("@acme/db", Language::TypeScript));
        assert!(!project.is_local("serde::de", Language::Rust));
    }

    fn python(path: &str, code: &str) -> Codemap {
        let options = ExtractOptions::default();
        extract_codemap(Path::new(path), code, Language::Python, &options)
    }

    #[test]
    fn test_python_packages_hide_their_modules() {
        let paths = [
            "app/__init__.py",
            "app/io/__init__.py",
            "app/io/rasterio.py",
            "tool.py",
        ];
        let maps: Vec<Codemap> = paths.iter().map(|path| python(path, "")).collect();
        let refs: Vec<&Codemap> = maps.iter().collect();
        let project = Project::new(Path::new("no/such/root"), &refs);
        for (source, expected) in [
            ("app.io", true),
            ("tool", true),
            (".", true),
            ("..models", true),
            ("rasterio.crs", false),
            ("io", false),
        ] {
            assert_eq!(
                project.is_local(source, Language::Python),
                expected,
                "{source}"
            );
        }
    }

    #[test]
    fn test_modules_among_the_names_count_as_imported() {
        let files = [
            ("models.py", ""),
            ("a.py", "from . import models\n"),
            ("b.py", "from . import models as m\n"),
        ];
        let maps: Vec<Codemap> = files
            .iter()
            .map(|(path, code)| python(path, code))
            .collect();
        let refs: Vec<&Codemap> = maps.iter().collect();
        let project = Project::new(Path::new("no/such/root"), &refs);
        assert_eq!(importers(&refs, &project), [2, 0, 0]);
    }
}
