//! Rules this library keeps about itself, held by scanning its own source.

use std::fs;
use std::path::{Path, PathBuf};

/// Every `.rs` file under `src/`.
fn library_files() -> Vec<PathBuf> {
    fn walk(directory: &Path, found: &mut Vec<PathBuf>) {
        for entry in fs::read_dir(directory).expect("src is readable") {
            let path = entry.expect("a directory entry").path();
            if path.is_dir() {
                walk(&path, found);
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                found.push(path);
            }
        }
    }
    let mut found = Vec::new();
    walk(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        &mut found,
    );
    found
}

/// The lines of `path` that hold `word` as a whole word in code, not in a comment.
fn lines_with(path: &Path, word: &str) -> Vec<String> {
    let text = fs::read_to_string(path).expect("a source file is UTF-8");
    text.lines()
        .enumerate()
        .filter(|(_, line)| !line.trim_start().starts_with("//"))
        .filter(|(_, line)| {
            line.match_indices(word).any(|(at, _)| {
                let before = line[..at].chars().next_back();
                let after = line[at + word.len()..].chars().next();
                let part_of_a_name = |character: Option<char>| {
                    character.is_some_and(|character| {
                        character.is_alphanumeric() || character == '_' || character == '\''
                    })
                };
                !part_of_a_name(before) && !part_of_a_name(after)
            })
        })
        .map(|(number, line)| format!("{}:{}: {}", path.display(), number + 1, line.trim()))
        .collect()
}

#[test]
fn no_library_file_holds_process_wide_state() {
    let mut found = Vec::new();
    for path in library_files() {
        for word in ["static", "OnceLock", "LazyLock", "thread_local"] {
            found.extend(lines_with(&path, word));
        }
    }
    assert!(
        found.is_empty(),
        "process-wide state in the library:\n{}",
        found.join("\n")
    );
}

#[test]
fn no_library_file_holds_unsafe() {
    let mut found = Vec::new();
    for path in library_files() {
        found.extend(lines_with(&path, "unsafe"));
    }
    assert!(
        found.is_empty(),
        "unsafe in the library:\n{}",
        found.join("\n")
    );
}
