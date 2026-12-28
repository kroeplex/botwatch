//! The README and the user guide: each config they show is one that botwatch accepts, so a
//! reader can copy it, the command line's reference lists the flags botwatch has, and a script
//! shown on two pages is the same on both. Any YAML that isn't a config has to be named here, so
//! that a typo can't hide a config.

use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;

use botwatch_conformance::harness::CONFIG;
use botwatch_conformance::harness::Harness;

/// How a block of some other YAML starts: these are Slack app manifests.
const NOT_CONFIGS: [&str; 2] = ["display_information:", "app_home:"];

/// The top of the repository.
fn root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("the crate is two directories into the workspace")
}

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

/// The contents of each fenced block of `language` in `markdown`, unindented.
fn blocks(markdown: &str, language: &str) -> Vec<String> {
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

/// The whole config that `block` shows, or `None` if it's some other YAML. A list of sources
/// stands for a config of just those.
fn as_config(block: &str) -> Option<String> {
    let first = block
        .lines()
        .find(|line| !line.is_empty() && !line.starts_with('#'))
        .unwrap_or_default();

    if NOT_CONFIGS.iter().any(|key| first.starts_with(key)) {
        None
    } else if first.starts_with("- ") {
        Some(format!("sources:\n{block}"))
    } else {
        Some(block.to_owned())
    }
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn docs_show_configs_that_load() {
    Harness::test(|harness| {
        let mut files = markdown_files(&root().join("docs"));
        files.push(root().join("README.md"));

        let refused: Vec<String> = files
            .iter()
            .flat_map(|file| {
                let markdown = std::fs::read_to_string(file).expect("reading a doc");

                blocks(&markdown, "yaml")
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

/// The long flags that `text` names, such as `--state`, except the two that every program has.
fn flags(text: &str) -> BTreeSet<&str> {
    text.split(|c: char| !(c.is_ascii_lowercase() || c == '-'))
        .filter(|word| word.len() > 2 && word.starts_with("--"))
        .filter(|word| !["--help", "--version"].contains(word))
        .collect()
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn cli_reference_lists_every_flag() {
    Harness::test(|harness| {
        let reference = std::fs::read_to_string(root().join("docs/cli.md")).expect("reading a doc");
        let help: String = ["run", "peek", "add", "remove", "show", "defaults"]
            .iter()
            .map(|command| harness.run(&[command, "--help"]).stdout)
            .collect();
        let tables: Vec<&str> = reference
            .lines()
            .filter(|line| line.starts_with("| `"))
            .collect();
        let tables = tables.join("\n");
        let accepted = flags(&help);
        let documented = flags(&tables);

        assert_eq!(
            documented
                .symmetric_difference(&accepted)
                .collect::<Vec<_>>(),
            Vec::<&&str>::new(),
            "flags in only one of docs/cli.md and --help",
        );
    });
}

#[test]
fn both_pages_show_the_same_wait_script() {
    let script = |page: &str| {
        let markdown =
            std::fs::read_to_string(root().join("docs/guide").join(page)).expect("reading a page");

        blocks(&markdown, "bash")
            .into_iter()
            .find(|block| block.contains("# Usage: ./wait.sh"))
            .expect("the page shows wait.sh")
    };

    assert_eq!(script("tutorial.md"), script("agent-loop.md"));
}
