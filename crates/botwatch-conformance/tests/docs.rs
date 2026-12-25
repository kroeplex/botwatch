//! The README and the user guide: each config they show is one that botwatch accepts, so a
//! reader can copy it.

use std::path::Path;
use std::path::PathBuf;

use botwatch_conformance::harness::CONFIG;
use botwatch_conformance::harness::Harness;

/// The keys that a config's first line can start with. A block that starts with anything else
/// is some other YAML, or a part of a source.
const TOP_LEVEL: [&str; 6] = [
    "quiet_timeout:",
    "linger:",
    "ack:",
    "defaults:",
    "doorbell:",
    "sources:",
];

/// The Markdown files under `directory`, except the design documents in `issues`, whose
/// configs are sketches.
fn markdown_files(directory: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(directory)
        .expect("listing the docs")
        .map(|entry| entry.expect("reading an entry of the docs").path())
        .flat_map(|path| {
            if path.is_dir() && !path.ends_with("issues") {
                markdown_files(&path)
            } else if path.extension().is_some_and(|extension| extension == "md") {
                vec![path]
            } else {
                vec![]
            }
        })
        .collect()
}

/// The contents of each fenced `yaml` block in `markdown`, unindented.
fn yaml_blocks(markdown: &str) -> Vec<String> {
    let mut blocks = Vec::new();
    let mut lines = markdown.lines();

    while let Some(line) = lines.next() {
        if line.trim_start() == "```yaml" {
            let indent = line.len() - line.trim_start().len();

            blocks.push(
                lines
                    .by_ref()
                    .take_while(|line| line.trim_start() != "```")
                    .map(|line| format!("{}\n", line.get(indent..).unwrap_or_default()))
                    .collect(),
            );
        }
    }

    blocks
}

/// The whole config that `block` shows, or `None` if it isn't one. A list of sources stands
/// for a config of just those.
fn as_config(block: &str) -> Option<String> {
    let first = block
        .lines()
        .find(|line| !line.is_empty() && !line.starts_with('#'))
        .unwrap_or_default();

    if TOP_LEVEL.iter().any(|key| first.starts_with(key)) {
        Some(block.to_owned())
    } else if first.starts_with("- type:") {
        Some(format!("sources:\n{block}"))
    } else {
        None
    }
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn docs_show_configs_that_load() {
    Harness::test(|harness| {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(2)
            .expect("the crate is two directories into the workspace");
        let mut files = markdown_files(&root.join("docs"));
        files.push(root.join("README.md"));

        let refused: Vec<String> = files
            .iter()
            .flat_map(|file| {
                let markdown = std::fs::read_to_string(file).expect("reading a doc");

                yaml_blocks(&markdown)
                    .iter()
                    .filter_map(|block| as_config(block))
                    .filter_map(|config| {
                        harness.write(CONFIG, &config);
                        let shown = harness.run(&["show", "--config", CONFIG]);

                        (shown.code != 0)
                            .then(|| format!("{}: {}\n{config}", file.display(), shown.stderr))
                    })
                    .collect::<Vec<_>>()
            })
            .collect();

        assert!(refused.is_empty(), "{}", refused.join("\n"));
    });
}
