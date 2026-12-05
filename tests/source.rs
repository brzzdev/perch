use std::fs;
use std::path::{Path, PathBuf};

const GIT_SPAWN: &str = r#"Command::new("git")"#;
const GIT_CMD_SIGNATURE: &str = "fn git_cmd(";

fn rust_files(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                files.push(path);
            }
        }
    }
    files
}

/// `git_cmd` drops `GIT_CONFIG`, so a `git` started any other way could read
/// config git itself never acts on (ADR 0016).
#[test]
fn every_git_perch_starts_goes_through_git_cmd() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut outside = Vec::new();
    let mut inside = 0;
    for file in rust_files(&root.join("src")) {
        let text = fs::read_to_string(&file).unwrap();
        let mut previous = "";
        for (index, line) in text.lines().enumerate() {
            let above = previous;
            previous = line;
            if !line.contains(GIT_SPAWN) {
                continue;
            }
            if above.contains(GIT_CMD_SIGNATURE) {
                inside += 1;
                continue;
            }
            let relative = file.strip_prefix(root).unwrap().display();
            outside.push(format!("{relative}:{}", index + 1));
        }
    }

    assert_eq!(outside, Vec::<String>::new(), "start these through git_cmd");
    assert_eq!(inside, 1, "git_cmd should start git itself");
}
