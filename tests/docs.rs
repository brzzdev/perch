use std::fs;
use std::path::{Path, PathBuf};

const CITED_EXTENSIONS: [&str; 7] = ["bash", "fish", "md", "rs", "sh", "toml", "yml"];
const MARKDOWN_EXTENSION: &str = "md";

fn repo_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn is_markdown(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext == MARKDOWN_EXTENSION)
}

fn markdown_files() -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = fs::read_dir(repo_root())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| is_markdown(path))
        .collect();
    let mut pending = vec![repo_root().join("docs")];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else if is_markdown(&path) {
                files.push(path);
            }
        }
    }
    files
}

/// Every `offence` found in the repo's Markdown, each prefixed with its file.
fn offences(find: impl Fn(&Path, &str) -> Vec<String>) -> Vec<String> {
    let mut found = Vec::new();
    for file in markdown_files() {
        let text = fs::read_to_string(&file).unwrap();
        for offence in find(&file, &text) {
            found.push(format!("{}: {offence}", file.display()));
        }
    }
    found
}

/// The destination of each inline link and reference definition, title and fragment dropped.
fn link_destinations(text: &str) -> Vec<&str> {
    let inline = text
        .split("](")
        .skip(1)
        .filter_map(|rest| rest.find(')').map(|end| &rest[..end]));
    let references = text
        .lines()
        .filter_map(|line| line.trim_start().strip_prefix('[')?.split_once("]: "))
        .map(|(_, rest)| rest);
    inline
        .chain(references)
        .map(|raw| {
            let raw = raw.trim();
            let destination = match raw.strip_prefix('<') {
                Some(bracketed) => bracketed.split('>').next().unwrap_or(bracketed),
                None => raw.split_whitespace().next().unwrap_or(raw),
            };
            destination
                .split_once('#')
                .map_or(destination, |(path, _)| path)
        })
        .collect()
}

/// A `file.ext:12` or `#L12` citation.
fn cites_a_line_number(word: &str) -> bool {
    let starts_with_digit = |tail: &str| tail.starts_with(|c: char| c.is_ascii_digit());
    if word.split("#L").skip(1).any(starts_with_digit) {
        return true;
    }
    word.match_indices(':').any(|(colon, _)| {
        starts_with_digit(&word[colon + 1..])
            && word[..colon]
                .rsplit_once('.')
                .is_some_and(|(_, ext)| CITED_EXTENSIONS.contains(&ext))
    })
}

#[test]
fn every_relative_link_in_the_docs_reaches_a_file() {
    let broken = offences(|file, text| {
        let dir = file.parent().unwrap();
        link_destinations(text)
            .into_iter()
            .filter(|destination| !destination.is_empty() && !destination.contains(':'))
            .filter(|destination| {
                let target = match destination.strip_prefix('/') {
                    Some(from_root) => repo_root().join(from_root),
                    None => dir.join(destination),
                };
                !target.exists()
            })
            .map(str::to_string)
            .collect()
    });
    assert!(broken.is_empty(), "broken links:\n{}", broken.join("\n"));
}

#[test]
fn the_docs_cite_files_never_line_numbers() {
    let citations = offences(|_, text| {
        text.split(|c: char| c.is_whitespace() || "`()[],;".contains(c))
            .filter(|word| cites_a_line_number(word))
            .map(str::to_string)
            .collect()
    });
    assert!(
        citations.is_empty(),
        "cite the file alone:\n{}",
        citations.join("\n")
    );
}
