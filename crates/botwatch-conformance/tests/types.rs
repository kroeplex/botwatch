//! Strict types: a setting reads only a value of its own type, with no coercion of text to a
//! number or a boolean, or of a whole float to an integer, so a mistyped setting fails the
//! config. An `include` pattern takes any scalar, matched as its JSON text.

use botwatch_conformance::config;
use botwatch_conformance::harness::CONFIG;
use botwatch_conformance::harness::Harness;

/// Asserts that a run of the YAML source in `lines` exits 2, before writing anything, with
/// `shown`, the value it refused, on stderr.
fn assert_refused(harness: &Harness, lines: &[&str], shown: &str) {
    let lines: Vec<String> = lines.iter().map(|line| (*line).to_owned()).collect();
    harness.write(CONFIG, &config::as_yaml(config::AWAKE, &lines));

    let finished = harness.watch(&[]);

    finished.assert_code(2);
    assert_eq!(finished.records(), [], "{lines:?}");
    assert!(
        finished.stderr.contains(shown),
        "{lines:?}: {}",
        finished.stderr
    );
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn config_refuses_a_boolean_written_as_another_type() {
    Harness::test(|harness| {
        let top_level = ["type: slack", "conversation: C0123456789"];

        for (written, shown) in [
            ("discover_threads: yes", r#"string "yes""#),
            ("discover_threads: 'true'", r#"string "true""#),
            ("discover_threads: 1", "integer `1`"),
        ] {
            assert_refused(harness, &[&top_level[..], &[written]].concat(), shown);
        }
    });
}

#[test]
#[ignore = "needs a botwatch binary: BOTWATCH_BIN=PATH cargo test -- --include-ignored"]
fn config_refuses_an_integer_written_as_another_type() {
    Harness::test(|harness| {
        let log = harness.write("log.jsonl", "");
        let path = format!("path: {}", config::quoted(&log));
        let pull = ["type: github", "repo: octo-org/octo-repo"];

        for (lines, shown) in [
            (
                vec!["type: file", &path, "start_after: '26'"],
                r#"string "26""#,
            ),
            (
                vec!["type: file", &path, "max_line: 4096.0"],
                "floating point `4096",
            ),
            ([&pull[..], &["pull: 26.0"]].concat(), "floating point `26"),
        ] {
            assert_refused(harness, &lines, shown);
        }
    });
}
