use std::fs;
use std::path::{Path, PathBuf};

const CITED_EXTENSIONS: [&str; 6] = ["fish", "md", "rs", "sh", "toml", "yml"];

fn markdown_files() -> Vec<PathBuf> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut pending = vec![root.join("docs")];
    let mut files: Vec<PathBuf> = fs::read_dir(root)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "md"))
        .collect();
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|ext| ext == "md") {
                files.push(path);
            }
        }
    }
    files
}

fn link_targets(text: &str) -> impl Iterator<Item = &str> {
    text.split("](").skip(1).filter_map(|rest| {
        let target = &rest[..rest.find(')')?];
        let is_local = !target.contains("://") && !target.starts_with(['#', '<']);
        is_local.then(|| target.split('#').next().unwrap_or(target))
    })
}

/// A `file.ext:12` or `#L12` citation, which goes stale the moment the code moves.
fn cites_a_line_number(word: &str) -> bool {
    let starts_with_digit = |tail: &str| tail.starts_with(|c: char| c.is_ascii_digit());
    if word.split("#L").skip(1).any(starts_with_digit) {
        return true;
    }
    word.match_indices(':').any(|(colon, _)| {
        let after_digit = starts_with_digit(&word[colon + 1..]);
        let before = &word[..colon];
        after_digit
            && CITED_EXTENSIONS
                .iter()
                .any(|ext| before.ends_with(&format!(".{ext}")))
    })
}

#[test]
fn every_relative_link_in_the_docs_reaches_a_file() {
    let broken: Vec<String> = markdown_files()
        .iter()
        .flat_map(|file| {
            let text = fs::read_to_string(file).unwrap();
            let dir = file.parent().unwrap().to_path_buf();
            link_targets(&text)
                .filter(|target| !dir.join(target).exists())
                .map(|target| format!("{}: {target}", file.display()))
                .collect::<Vec<_>>()
        })
        .collect();
    assert!(broken.is_empty(), "broken links:\n{}", broken.join("\n"));
}

#[test]
fn the_docs_cite_files_never_line_numbers() {
    let citations: Vec<String> = markdown_files()
        .iter()
        .flat_map(|file| {
            let text = fs::read_to_string(file).unwrap();
            text.split(|c: char| c.is_whitespace() || "`()[],;".contains(c))
                .filter(|word| cites_a_line_number(word))
                .map(|word| format!("{}: {word}", file.display()))
                .collect::<Vec<_>>()
        })
        .collect();
    assert!(
        citations.is_empty(),
        "cite the file alone:\n{}",
        citations.join("\n")
    );
}
