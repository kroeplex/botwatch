//! The spec's pull request: a comment or a review at each step, as GitHub's clock moves on,
//! with one step posting two in the same second, a comment revealed after a newer event, a
//! push, an issue event, and a review started before them all and submitted last.

use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;

use serde_json::Value;
use serde_json::json;

use crate::duration::Span;
use crate::github::fake::HEAD;
use crate::github::fake::PULL;
use crate::github::fake::Pull;
use crate::github::fake::REPO;
use crate::github::fake::at;
use crate::spec::activity;
use crate::spec::activity::POLL;
use crate::spec::activity::STEPS;
use crate::state::StateFile;
use crate::time::Time;

/// The commit pushed partway.
const PUSHED_HEAD: &str = "cccccccccccccccccccccccccccccccccccccccc";

/// How far GitHub's clock moves on at each step, in seconds.
const STEP_SECONDS: u64 = 20;

/// The step that pushes.
const PUSH_STEP: u64 = 8;

/// The pull request's key.
pub fn key() -> String {
    format!("github:{REPO}#{PULL}")
}

/// The source, from `start_after`, if given.
pub fn source(start_after: Option<Time>) -> Value {
    let mut source = json!({
        "type": "github",
        "repo": REPO,
        "pull": PULL,
        "poll_interval": Span(POLL).to_string(),
    });

    if let Some(start_after) = start_after {
        source["start_after"] = json!(start_after);
    }

    source
}

/// The state of a source that has read the pull request as it opened.
pub fn saved_state() -> Value {
    json!({"type": "github", "after": at(0), "head": HEAD})
}

fn lock(pull: &Mutex<Pull>) -> MutexGuard<'_, Pull> {
    pull.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Posts step `number`'s comment or review, and whatever else comes at it, returning the IDs
/// of the events it makes.
fn post_step(pull: &mut Pull, number: u64) -> Vec<String> {
    let second = STEP_SECONDS * number;
    let mut ids = Vec::new();

    if number == 7 {
        let late = pull.comment(second - STEP_SECONDS - 5, "octocat", "Revealed late");
        ids.push(format!("comment-{late}"));
    }

    pull.now = Some(at(second));

    if number % 2 == 1 {
        let comment = pull.comment(second, "octocat", "Could this use the shared client?");
        ids.push(format!("comment-{comment}"));
    } else {
        let review = pull.start_review("reviewer");
        pull.submit(review, second, "APPROVED", "Looks good");
        ids.push(format!("review-{review}"));
    }

    if number == 4 {
        let twin = pull.comment(second, "octocat", "Posted in the same second");
        ids.push(format!("comment-{twin}"));
    }

    if number == PUSH_STEP {
        pull.push(PUSHED_HEAD, Some("octocat"), "Retry the flaky request");
        ids.push(format!("head-1-{PUSHED_HEAD}"));
    }

    if number == 10 {
        let event = pull.act(second, "ready_for_review", "octocat");
        ids.push(format!("event-{event}"));
    }

    ids
}

/// Whether the state file at `path` holds the pull request's head before the push.
fn is_head_saved(path: &Path) -> bool {
    StateFile::load(path).is_ok_and(|state| {
        state
            .sources
            .get(&key())
            .is_some_and(|stored| stored["head"] == HEAD)
    })
}

/// Waits until the state file at `path` holds the pull request's head, since until a state
/// with its head is first saved, a run measures pushes from the head at its start.
async fn wait_for_saved_head(path: &Path) {
    while !is_head_saved(path) {
        tokio::time::sleep(POLL).await;
    }
}

/// Posts a comment or a review every step, as GitHub's clock moves on, and the rest of
/// [`post_step`]'s activity, after starting a review that it submits last, pushing once the
/// state file at `state_path` holds the head it replaces. Returns the IDs of the events it
/// makes.
pub async fn post_over_time(pull: Arc<Mutex<Pull>>, state_path: PathBuf) -> Vec<String> {
    let early = {
        let mut pull = lock(&pull);
        let early = pull.start_review("reviewer");
        pull.add_review_comment(early, "Started before everything else");

        early
    };

    let mut ids = vec![format!("review-{early}")];

    for number in 1..=STEPS {
        activity::step().await;

        if number == PUSH_STEP {
            wait_for_saved_head(&state_path).await;
        }

        ids.extend(post_step(&mut lock(&pull), number));
    }

    lock(&pull).submit(early, STEP_SECONDS * STEPS, "COMMENTED", "Submitted last");

    ids
}
