mod common;

use std::fs;
use std::path::Path;

use common::files_with_extension;

const GIT_SPAWN: &str = r#"Command::new("git")"#;
const GIT_CMD_SIGNATURE: &str = "fn git_cmd(";
const RUST_EXTENSION: &str = "rs";

/// `git_cmd` drops `GIT_CONFIG`, so a `git` started any other way could read
/// config git itself never acts on (ADR 0016).
#[test]
fn every_git_perch_starts_goes_through_git_cmd() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut outside = Vec::new();
    let mut inside = 0;
    for file in files_with_extension(&root.join("src"), RUST_EXTENSION) {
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
