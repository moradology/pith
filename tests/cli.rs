use std::fs;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use tempfile::tempdir;

fn write_file(path: &Path, contents: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

#[test]
fn cli_codemap_respects_pithignore_hidden_and_minified() {
    let dir = tempdir().unwrap();

    write_file(&dir.path().join("a.rs"), "pub fn a() -> i32 { 1 }\n");
    write_file(
        &dir.path().join("ignored.rs"),
        "pub fn ignored() -> i32 { 2 }\n",
    );
    write_file(
        &dir.path().join(".hidden.rs"),
        "pub fn hidden() -> i32 { 3 }\n",
    );
    write_file(
        &dir.path().join("bundle.min.js"),
        "export function minified() { return 1 }\n",
    );

    write_file(&dir.path().join(".pithignore"), "ignored.rs\n");

    let output = Command::new(env!("CARGO_BIN_EXE_pith"))
        .args(["codemap", dir.path().to_str().unwrap(), "--json"])
        .output()
        .unwrap();

    assert!(output.status.success());

    let stdout = String::from_utf8(output.stdout).unwrap();
    let v: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    let codemaps = v.get("codemaps").and_then(|c| c.as_array()).unwrap();

    let paths: Vec<String> = codemaps
        .iter()
        .map(|c| c.get("path").unwrap().as_str().unwrap().to_string())
        .collect();

    assert!(paths.iter().any(|p| p.ends_with("a.rs")));
    assert!(!paths.iter().any(|p| p.ends_with("ignored.rs")));
    assert!(!paths.iter().any(|p| p.ends_with(".hidden.rs")));
    assert!(!paths.iter().any(|p| p.ends_with("bundle.min.js")));
}

#[test]
fn cli_tokens_respects_pithignore_hidden_and_minified() {
    let dir = tempdir().unwrap();

    write_file(&dir.path().join("a.rs"), "pub fn a() {}\n");
    write_file(&dir.path().join("ignored.rs"), "pub fn ignored() {}\n");
    write_file(&dir.path().join(".hidden.rs"), "pub fn hidden() {}\n");
    write_file(
        &dir.path().join("bundle.min.js"),
        "export function x() {}\n",
    );

    write_file(&dir.path().join(".pithignore"), "ignored.rs\n");

    let output = Command::new(env!("CARGO_BIN_EXE_pith"))
        .args([
            "tokens",
            dir.path().to_str().unwrap(),
            "--json",
            "--per-file",
        ])
        .output()
        .unwrap();

    assert!(output.status.success());

    let stdout = String::from_utf8(output.stdout).unwrap();
    let v: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    let files = v.get("files").and_then(|f| f.as_object()).unwrap();

    // Paths are displayed as in every other command: scan path first.
    let paths: Vec<&String> = files.keys().collect();
    assert_eq!(paths, [dir.path().join("a.rs").to_str().unwrap()]);
}

#[test]
fn cli_json_error_output_is_valid_json_even_with_quotes_in_path() {
    let dir = tempdir().unwrap();

    let bad_path = dir.path().join("does-not-exist-\"quoted\"");

    let output = Command::new(env!("CARGO_BIN_EXE_pith"))
        .args(["codemap", bad_path.to_str().unwrap(), "--json"])
        .output()
        .unwrap();

    assert!(!output.status.success());

    let stderr = String::from_utf8(output.stderr).unwrap();
    let _: serde_json::Value = serde_json::from_str(stderr.trim()).unwrap();
}

/// Run pith inside `dir`.
fn pith(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_pith"))
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap()
}

fn text(bytes: &[u8]) -> &str {
    std::str::from_utf8(bytes).unwrap()
}

#[test]
fn cli_paths_are_consistent_across_commands() {
    let dir = tempdir().unwrap();
    write_file(&dir.path().join("proj/src/a.rs"), "pub fn a() {}\n");
    write_file(&dir.path().join("proj/b.md"), "text\n");

    for (root, prefix) in [("proj", "proj/"), ("./proj", "proj/"), ("proj/", "proj/")] {
        let context = pith(dir.path(), &["context", root, "--select", "src/a.rs"]);
        let context = text(&context.stdout);
        assert!(
            context.starts_with("<file_map root=\"proj\">\n"),
            "{context}"
        );
        assert!(context.contains("  a.rs 1 *\n"), "{context}");
        let file = "<file path=\"src/a.rs\" lines=\"1\">\npub fn a() {}\n</file>\n";
        assert!(context.contains(file), "{context}");

        let codemap = pith(dir.path(), &["codemap", root]);
        let codemap = text(&codemap.stdout);
        assert!(
            codemap.starts_with("<codemaps root=\"proj\">\n"),
            "{codemap}"
        );
        assert!(codemap.contains("## src/a.rs\n1 pub fn a()\n"), "{codemap}");

        let tokens = pith(dir.path(), &["tokens", root, "--per-file"]);
        let listed: Vec<&str> = text(&tokens.stdout)
            .lines()
            .filter_map(|l| l.split(": ").next())
            .collect();
        let expected = [format!("{prefix}src/a.rs"), format!("{prefix}b.md")];
        assert_eq!(listed[..2], expected);
    }

    let inside = pith(&dir.path().join("proj"), &["codemap"]);
    assert!(text(&inside.stdout).contains("## src/a.rs\n"));
}

#[test]
fn cli_recognizes_tests_below_the_root_only() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("examples/proj");
    write_file(&root.join("src/a.py"), "def test_a(): pass\n");
    write_file(&root.join("tests/b.py"), "def test_b(): pass\n");

    let expected = "## src/a.py\n1 def test_a()\n\n## tests/b.py\ntests: test_b\n";
    for (from, path) in [(root.as_path(), "."), (dir.path(), "examples/proj")] {
        let codemap = pith(from, &["codemap", path]);
        let codemap = text(&codemap.stdout);
        assert!(codemap.contains(expected), "{codemap}");
    }
    let file = pith(&root, &["codemap", "tests/b.py"]);
    assert!(text(&file.stdout).contains("## tests/b.py\n1 def test_b()\n"));
}

#[test]
fn cli_scans_a_single_file() {
    let dir = tempdir().unwrap();
    write_file(&dir.path().join("proj/src/a.rs"), "pub fn a() {}\n");

    let codemap = pith(dir.path(), &["codemap", "proj/src/a.rs"]);
    let codemap = text(&codemap.stdout);
    assert!(codemap.starts_with("<codemaps>\n"), "{codemap}");
    assert!(
        codemap.contains("## proj/src/a.rs\n1 pub fn a()\n"),
        "{codemap}"
    );
}

#[test]
fn cli_select_works_without_a_supported_language() {
    let dir = tempdir().unwrap();
    write_file(&dir.path().join("Cargo.toml"), "[package]\n");
    write_file(&dir.path().join("Dockerfile"), "FROM scratch\n");

    let output = pith(dir.path(), &["context", ".", "--select", "Dockerfile"]);
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    assert!(text(&output.stdout).contains("Dockerfile 1 *\n"));
    assert!(text(&output.stdout).contains("FROM scratch"));

    for pattern in ["Cargo.toml", "*.toml", "./Cargo.toml"] {
        let output = pith(dir.path(), &["context", "Cargo.toml", "--select", pattern]);
        assert!(output.status.success(), "{pattern}");
        assert!(text(&output.stdout).contains("<file path=\"Cargo.toml\""));
    }

    let output = pith(dir.path(), &["context", "."]);
    assert_eq!(output.status.code(), Some(5));
}

#[test]
fn cli_select_reports_bad_and_unmatched_patterns() {
    let dir = tempdir().unwrap();
    write_file(&dir.path().join("a.rs"), "pub fn a() {}\n");

    let output = pith(dir.path(), &["context", ".", "--select", "src/["]);
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert!(text(&output.stderr).starts_with("error: invalid select pattern 'src/['"));

    let output = pith(dir.path(), &["context", ".", "--json", "--select", "*.py"]);
    assert!(output.status.success());
    let _: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let warning: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(warning["warning"], "--select '*.py' matched no text file");
}

#[test]
fn cli_reports_skipped_files_in_one_line() {
    let dir = tempdir().unwrap();
    write_file(&dir.path().join("a.rs"), "pub fn a() {}\n");
    for i in 0..5 {
        let path = dir.path().join(format!("gen{i}.go"));
        write_file(&path, "// Code generated by x. DO NOT EDIT.\npackage a\n");
    }
    fs::write(dir.path().join("latin.py"), b"# caf\xe9\n").unwrap();

    for command in ["codemap", "context"] {
        let output = pith(dir.path(), &[command]);
        assert!(output.status.success());
        assert_eq!(
            text(&output.stderr),
            "warning: skipped 6 paths: generated file (gen0.go, gen1.go, gen2.go, +2 more); \
             not UTF-8 (latin.py)\n"
        );
    }
}

#[test]
fn cli_tokens_counts_every_text_file() {
    let dir = tempdir().unwrap();
    write_file(&dir.path().join("README.md"), "some words\n");
    write_file(&dir.path().join("Makefile"), "all:\n");
    write_file(&dir.path().join("Cargo.lock"), "locked\n");
    fs::write(dir.path().join("data.dat"), b"\0\x01").unwrap();

    let output = pith(dir.path(), &["tokens", "--per-file"]);
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    let lines: Vec<&str> = text(&output.stdout).lines().collect();
    assert_eq!(lines.len(), 3);
    assert!(lines[0].starts_with("Makefile: "));
    assert!(lines[1].starts_with("README.md: "));

    let output = pith(dir.path(), &["tokens", "Cargo.lock"]);
    assert!(text(&output.stdout).starts_with("Total: "));
    let output = pith(dir.path(), &["tokens", "data.dat"]);
    assert_eq!(output.status.code(), Some(1));
}

#[test]
fn cli_closed_pipe_is_not_an_error() {
    let dir = tempdir().unwrap();
    // More than a pipe buffer holds.
    write_file(&dir.path().join("a.txt"), &"some words\n".repeat(50_000));
    write_file(&dir.path().join("a.rs"), "pub fn a() {}\n");

    for args in [
        &["context", "--select", "a.txt"][..],
        &["context", "--json", "--select", "a.txt"],
        &["completions", "bash"],
    ] {
        let mut child = Command::new(env!("CARGO_BIN_EXE_pith"))
            .current_dir(dir.path())
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        drop(child.stdout.take());
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{args:?}");
        assert_eq!(text(&output.stderr), "", "{args:?}");
    }
}

#[test]
fn cli_exit_codes() {
    let dir = tempdir().unwrap();
    for command in ["tree", "codemap", "context", "tokens"] {
        let output = pith(dir.path(), &[command, "missing"]);
        assert_eq!(output.status.code(), Some(3), "{command}");
        assert_eq!(text(&output.stderr), "error: path not found: missing\n");
    }
}

#[cfg(unix)]
#[test]
fn cli_unreadable_paths() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempdir().unwrap();
    let locked = dir.path().join("locked");
    write_file(&dir.path().join("a.rs"), "pub fn a() {}\n");
    write_file(&dir.path().join("secret.py"), "x = 1\n");
    write_file(&locked.join("b.rs"), "");
    let chmod = |path: &Path, mode| {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    };
    chmod(&dir.path().join("secret.py"), 0o000);
    chmod(&locked, 0o000);
    if locked.read_dir().is_ok() {
        return; // running as root
    }

    let outputs: Vec<Output> = ["tree", "codemap", "context", "tokens"]
        .iter()
        .flat_map(|command| ["locked", "secret.py"].map(|path| pith(dir.path(), &[command, path])))
        .collect();
    let context = pith(dir.path(), &["context"]);
    let tree = pith(dir.path(), &["tree"]);
    chmod(&locked, 0o755);

    for output in outputs {
        assert_eq!(output.status.code(), Some(4));
        assert!(text(&output.stderr).starts_with("error: permission denied: "));
    }
    assert!(context.status.success());
    assert_eq!(
        text(&context.stderr),
        "warning: skipped 2 paths: unreadable (locked, secret.py)\n"
    );
    assert_eq!(
        text(&tree.stderr),
        "warning: skipped 1 path: unreadable (locked)\n"
    );
}

#[test]
fn cli_budget_limits_output() {
    let dir = tempdir().unwrap();
    let code: String = (0..300)
        .map(|i| format!("pub fn function_{i}(argument: u32) -> u32 {{ argument }}\n"))
        .collect();
    write_file(&dir.path().join("src/lib.rs"), &code);
    write_file(&dir.path().join("tests/a.rs"), &code);

    let output = pith(dir.path(), &["context", ".", "--budget", "2000"]);
    assert!(output.status.success());
    let context = text(&output.stdout);
    assert!(pith::count_tokens(context) <= 2000);
    assert!(context.contains("Cut to fit 2,000 tokens"), "{context}");
    assert!(context.contains("function_299"), "names survive");

    let output = pith(dir.path(), &["context", ".", "--budget", "9", "--json"]);
    assert_eq!(output.status.code(), Some(2));
}

#[test]
fn cli_counts_private_declarations() {
    let dir = tempdir().unwrap();
    let code = "use std::fs;\nfn a() {}\nstruct B;\nimpl B { pub fn c() {} }\n";
    write_file(&dir.path().join("proj/src/a.rs"), code);

    let codemap = pith(dir.path(), &["codemap", "proj", "--public"]);
    let codemap = text(&codemap.stdout);
    assert!(
        codemap.contains("## src/a.rs\nimports: std\n.. 3 private\n"),
        "{codemap}"
    );

    let json = pith(dir.path(), &["codemap", "proj", "--json", "--public"]);
    let json: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(json["codemaps"][0]["hidden"], 3);

    let all = pith(dir.path(), &["codemap", "proj"]);
    assert!(!text(&all.stdout).contains(" private\n"));
}

#[test]
fn cli_views() {
    let dir = tempdir().unwrap();
    let code =
        "pub fn a() {}\npub(crate) fn b() {}\nfn c() {}\n#[cfg(test)]\nmod tests { fn d() {} }\n";
    write_file(&dir.path().join("a.rs"), code);
    let codemap = |flags: &[&str]| {
        let output = pith(dir.path(), &[&["codemap", "."], flags].concat());
        assert!(output.status.success(), "{flags:?}");
        text(&output.stdout).to_string()
    };

    let default = codemap(&[]);
    assert!(default.contains("2 pub(crate) fn b()\n3 fn c()\n"));
    assert!(!default.contains("mod tests"), "{default}");
    assert_eq!(codemap(&["--include-private"]), default);
    assert!(codemap(&["--include-tests"]).contains("fn d()"));
    let public = codemap(&["--public"]);
    assert!(public.contains("1 pub fn a()\n.. 2 private\n"), "{public}");

    let both = ["codemap", ".", "--public", "--include-private"];
    assert_eq!(pith(dir.path(), &both).status.code(), Some(2));
}

#[test]
fn cli_codemap_budget() {
    let dir = tempdir().unwrap();
    let code = (0..200)
        .map(|i| format!("pub fn f{i}() {{}}\n"))
        .collect::<Vec<_>>()
        .concat();
    write_file(&dir.path().join("a.rs"), &code);
    for i in 0..30 {
        write_file(&dir.path().join(format!("empty{i}.rs")), "\n");
    }
    for budget in [600, 1200, 1400] {
        let output = pith(
            dir.path(),
            &["codemap", ".", "--budget", &budget.to_string()],
        );
        let output = text(&output.stdout).to_string();
        assert!(pith::count_tokens(&output) <= budget, "{output}");
        assert!(output.contains("Cut to fit"), "{output}");
        assert!(output.contains("Nothing to show: empty0.rs"), "{output}");
    }
}

#[test]
fn cli_selected_files_still_count_as_the_project() {
    let dir = tempdir().unwrap();
    write_file(
        &dir.path().join("main.py"),
        "from store import Get\ndef run(): ...\n",
    );
    write_file(&dir.path().join("store.py"), "class Get: ...\n");
    let output = pith(dir.path(), &["context", ".", "--select", "store.py"]);
    assert!(text(&output.stdout).contains("imports: store {Get}"));
}
