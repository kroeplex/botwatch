//! The docs' Markdown, for tests that run what a page shows.

use std::path::Path;

/// The top of the repository.
pub fn root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("the crate is two directories into the workspace")
}

/// The contents of each fenced block of `language` in `markdown`, unindented.
pub fn blocks(markdown: &str, language: &str) -> Vec<String> {
    let mut blocks = Vec::new();
    let mut lines = markdown.lines();

    while let Some(line) = lines.next() {
        if line.trim_start().strip_prefix("```") == Some(language) {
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

/// The `defaults` that `docs/guide/unattended.md` shows, which are to let through only the
/// people it names: `U0456ABC` on Slack and `monalisa` on GitHub.
pub fn trust_defaults() -> serde_json::Value {
    let page = root().join("docs/guide/unattended.md");
    let markdown = std::fs::read_to_string(page).expect("reading a page");
    let shown = blocks(&markdown, "yaml");

    assert_eq!(shown.len(), 1, "the page shows one config");

    let config: serde_json::Value =
        serde_norway::from_str(&shown[0]).expect("parsing the page's config");

    config["defaults"].clone()
}
