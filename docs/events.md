# Events and output

What a run writes to stdout: one JSON object per line, each a **record** that
carries one **event**. Here's one, spread out:

```json
{
  "seq": 1785600121040,
  "replay": false,
  "wake": true,
  "source": "slack:C0123456789",
  "event": {
    "type": "slack.message_posted",
    "id": "1785600123.000100",
    "time": "2026-08-01T16:02:03.000Z",
    "conversation": "C0123456789",
    "ts": "1785600123.000100",
    "thread_ts": null,
    "user": "U0456ABC",
    "bot_id": null,
    "username": null,
    "subtype": null,
    "text": "The checkout test is flaky again. Can someone take a look at #62?",
    "also_has": []
  }
}
```

| Source | Events |
| --- | --- |
| [Slack](#slack-events) | [`slack.message_posted`](#slackmessage_posted), [`slack.message_edited`](#slackmessage_edited), [`slack.thread_active`](#slackthread_active), [`slack.threads_dropped`](#slackthreads_dropped) |
| [GitHub](#github-events) | [`github.comment_posted`](#githubcomment_posted), [`github.review_submitted`](#githubreview_submitted), [`github.head_changed`](#githubhead_changed), [`github.state_changed`](#githubstate_changed), [`github.checks_concluded`](#githubchecks_concluded) |
| [File](#file-events) | [`file.record_appended`](#filerecord_appended), [`file.rewound`](#filerewound) |
| [Git](#git-events) | [`git.commit_landed`](#gitcommit_landed), [`git.ref_forced`](#gitref_forced), [`git.commits_skipped`](#gitcommits_skipped) |
| [Pub/Sub](#pubsub-events) | [`pubsub.message_received`](#pubsubmessage_received) |
| [Google Cloud IAM](#google-cloud-iam-events) | [`gcp_iam.binding_added`](#gcp_iambinding_added), [`gcp_iam.binding_removed`](#gcp_iambinding_removed) |
| [Command](#command-events) | [`command.changed`](#commandchanged), [`command.record`](#commandrecord) |
| [botwatch itself](#botwatch-events) | [`botwatch.source_failed`](#botwatchsource_failed), [`botwatch.source_down`](#botwatchsource_down), [`botwatch.doorbell_failed`](#botwatchdoorbell_failed), [`botwatch.source_quiet`](#botwatchsource_quiet), [`botwatch.source_unchecked`](#botwatchsource_unchecked) |

## The record

| Field | Type | Meaning |
| --- | --- | --- |
| `seq` | integer | The record's number. It only goes up, and can't be reset. Pass the last one you handled to the next run's [`--ack`](cli.md#run). |
| `replay` | boolean | Whether an earlier run wrote this event already, and it hasn't been acknowledged. A replay keeps its `seq` and its event's `id`. A [broken source](#what-wakes-the-agent) is the exception: each run looks at it afresh, so what it reports has a `seq` and an `id` of its own. |
| `wake` | boolean | Whether this record can end the wait. See [What wakes the agent](#what-wakes-the-agent). |
| `source` | string | The [key](config.md#top-level) of the source it came from, or `botwatch:doorbell`. |
| `event` | object | What happened. |

Every event has these fields, and then those of its type:

| Field | Type | Meaning |
| --- | --- | --- |
| `type` | string | What kind of event it is. |
| `id` | string | Unique within its source, and the same every time it's written. |
| `time` | string | When it happened, in UTC, to the millisecond. |

Any 1.x release can add a type of event, a field to a record or an event, or a value to a field
that has a fixed set of them, such as `conclusion`. Have your code expect that, and ignore the
types and fields that it doesn't know.

A [`peek`](cli.md#peek) writes the same records, but only a replay has a `seq`.

Diagnostics go to stderr. Stdout carries nothing but records. Parse them as JSON:
the order of an event's fields differs between sources.

### Order

Replayed events come first, in their original order. New events follow as they're
found, with failures among them, repeated ones too. Quiet reports come last.

### What wakes the agent

| Record | `wake` | Written again until acknowledged |
| --- | --- | --- |
| A new event, but for the two below | `true` | yes |
| A replay, until a run that wrote it as a replay has ended normally | `true` | yes |
| A replay after that | `false` | yes |
| [`slack.threads_dropped`](#slackthreads_dropped), [`botwatch.source_quiet`](#botwatchsource_quiet) | `false` | yes |
| A source's failure that's news: [`botwatch.source_failed`](#botwatchsource_failed), [`botwatch.source_down`](#botwatchsource_down) | `true` | yes, while the source is broken, as a new record |
| A source's failure that isn't | `false` | only if it says again what you haven't acknowledged |
| [`botwatch.doorbell_failed`](#botwatchdoorbell_failed) | `false` | no |

So an event you don't acknowledge wakes the agent once more, and then comes along
with whatever wakes it next.

[`botwatch wait`](cli.md#wait) ends with the first run that writes anything but a
`botwatch.source_failed`, `botwatch.source_down` or `botwatch.doorbell_failed` with both `wake`
and `replay` false. So it also ends for a `slack.threads_dropped`, or a replay that no longer
wakes, but only after the run's `quiet_timeout`.

A source's failure wakes the agent when it's news:

- **`botwatch.source_failed`** is news if the source worked before, or if the agent has
  only been told that it's down. A source you've just added counts as working.
- **`botwatch.source_down`** is news once the outage has lasted 30 minutes. The first
  record of it has `"wake":false`. The next time the source can't be read after those 30
  minutes, it's written again, with `"wake":true`. The time starts with the first read
  that fails, adds up across runs, and leaves out any that the computer spent asleep or
  [offline](guide/runs.md#while-the-computer-is-offline). While the computer looks
  offline, only an outage that may have another cause is news, after 12 hours awake.
- **Outages come together.** When one wakes the agent, the run also writes each other
  outage that would be news within 5 minutes, with `"wake":true`.
- **After that, it isn't news** until the source has worked again. Runs go on
  reporting it, with `"wake":false`.
- **If you didn't acknowledge the record** that woke the agent, and the source is
  still broken, the next run to find it so wakes the agent once more, with
  `"replay":true`. Later runs report it with `"replay":true` too, but without waking the
  agent, until you acknowledge one of those records.
- **A source that keeps breaking** wakes the agent at most once an hour. If it breaks
  sooner than that, the run writes the failure when the hour is up, even if you've fixed
  the source by then, since only the next run tries it again. If the run ends first, it
  writes the failure as it ends, with `"wake":false`.

So the two marks together say where you stand with a broken source:

| `replay` | `wake` | What the record says |
| --- | --- | --- |
| `false` | `true` | It has broken |
| `true` | `true` | It's still broken, and you didn't acknowledge that |
| `true` | `false` | The same, without waking the agent for it again |
| `false` | `false` | It's still broken, and you know. Or it's an outage that may pass |

All of this needs a state file. Without `--state`, no failure wakes the agent.

### Duplicates

If you must act on an event only once, remember the pairs of `source` and `id`
you've handled. An unacknowledged event is written again with the same `id`, unless
it's of a broken source.

Some ids count from when the state file first held the source: those of `file` and
`gcp_iam` events, of a command's polls, and of `git.ref_forced`,
`git.commits_skipped`, `github.head_changed` and `github.checks_concluded`. Remove the source and add it again, delete the state file,
or run without `--state`, and those ids can repeat.

## Slack events

From a [`slack`](config.md#slack) source. The examples from here on show only the
`event` object, spread over several lines.

Deleted messages and reactions aren't reported.

### slack.message_posted

Someone posted a message, or a reply in a thread that's watched or
[followed](config.md#follow_threads). A reply's `source` is the thread's own key.

```json
{
  "type": "slack.message_posted",
  "id": "1785600123.000100",
  "time": "2026-08-01T16:02:03.000Z",
  "conversation": "C0123456789",
  "ts": "1785600123.000100",
  "thread_ts": null,
  "user": "U0456ABC",
  "bot_id": null,
  "username": null,
  "subtype": null,
  "text": "The checkout test is flaky again. Can someone take a look at #62?",
  "also_has": []
}
```

| Field | Type | Meaning |
| --- | --- | --- |
| `id` | string | The same as `ts`. |
| `conversation` | string | The conversation's ID. |
| `ts` | string | The message's `ts`, Slack's name for it within the conversation. |
| `thread_ts` | string or null | The `ts` of its thread's first message, if it's in a thread. |
| `user` | string or null | The author's user ID. |
| `bot_id` | string or null | The ID of the app that posted it. |
| `username` | string or null | The display name the app posted under, if it set one. |
| `subtype` | string or null | Slack's [message subtype](https://docs.slack.dev/reference/events/message/), such as `thread_broadcast`. `null` for an ordinary message. |
| `text` | string | The raw text. `&`, `<` and `>` arrive as `&amp;`, `&lt;` and `&gt;`, and a mention as `<@U0456ABC>`. |
| `also_has` | array of strings | What the message has that `text` may not show, each kind once: `file`, `attachment` for a card or a message shared from elsewhere, or the type of a [layout block](https://docs.slack.dev/reference/block-kit/blocks/), such as `table` or `section`. [Some things aren't named](#what-also_has-leaves-out). To see any of it, read the message by its `ts`. |

#### What `also_has` leaves out

- **Links' previews, dividers and deleted files.**
- **`context` blocks,** which hold small print, such as the name of the app that sent the
  message. They're named if `text` is empty.
- **`rich_text` blocks,** which are what people type, so `text` says the same. One is named if
  `text` is empty and it isn't. An app writes its `text` itself, and can make it shorter than its
  `rich_text`. Nothing tells you so.

### slack.message_edited

Someone edited a message that this source had already read, within
[`edit_window`](config.md#slack) of its posting. Edits found together arrive as
one event, with the latest text. An edit to a thread's first message comes from
the conversation's source, never the thread's.

```json
{
  "type": "slack.message_edited",
  "id": "1785600123.000100@1785600125.000000",
  "time": "2026-08-01T16:02:05.000Z",
  "conversation": "C0123456789",
  "ts": "1785600123.000100",
  "thread_ts": null,
  "user": "U0456ABC",
  "bot_id": null,
  "username": null,
  "subtype": null,
  "text": "The checkout test is flaky again. Can someone take a look at #26?",
  "also_has": [],
  "edited_ts": "1785600125.000000"
}
```

It has the fields of [`slack.message_posted`](#slackmessage_posted), and:

| Field | Type | Meaning |
| --- | --- | --- |
| `id` | string | `<ts>@<edited_ts>`, so each edit is an event of its own. |
| `time` | string | When it was edited. |
| `text` | string | The text after the edit. |
| `edited_ts` | string | The edit's own `ts`. |

### slack.thread_active

Someone replied in a thread that no source watches. Only from a source with
[`discover_threads`](config.md#slack).

```json
{
  "type": "slack.thread_active",
  "id": "1785600000.000200/1785600126.000400",
  "time": "2026-08-01T16:02:06.000Z",
  "conversation": "C0123456789",
  "thread_ts": "1785600000.000200",
  "since": "1785600000.000200",
  "latest_reply": "1785600126.000400",
  "user": "U0789DEF",
  "bot_id": null,
  "username": null,
  "text": "Release 2.4.1 goes out at 3pm. Shout if anything should hold it.",
  "also_has": ["file"]
}
```

| Field | Type | Meaning |
| --- | --- | --- |
| `id` | string | `<thread_ts>/<latest_reply>`. |
| `time` | string | When the latest reply was posted. |
| `conversation` | string | The conversation's ID. |
| `thread_ts` | string | The `ts` of the thread's first message. |
| `since` | string | Every reply after this `ts` is one you haven't been told about. To read them, watch the thread with this as its [`start_after`](config.md#start_after). |
| `latest_reply` | string | The newest reply's `ts`. |
| `user`, `bot_id`, `username`, `text`, `also_has` | as in [`slack.message_posted`](#slackmessage_posted) | From the thread's **first** message, not the reply. To see what's in `also_has`, read the message at `thread_ts`. |

A thread can be announced more than once in a run. Use the earliest `since`.

[`exclude`](config.md#exclude) rules don't apply, so your agent's own reply in a
thread it doesn't watch is announced too.

### slack.threads_dropped

More old threads were followed than [`follow_threads.limit`](config.md#follow_threads)
allows, so the quietest had to make room. botwatch no longer watches them. One that's dropped
for going quiet, or because it was deleted, isn't reported.

```json
{
  "type": "slack.threads_dropped",
  "id": "1785600000.000200/1785600126.000400",
  "time": "2026-08-01T16:02:07.000Z",
  "conversation": "C0123456789",
  "limit": 10,
  "threads": [
    {
      "thread_ts": "1785600000.000200",
      "since": "1785600126.000400"
    }
  ]
}
```

| Field | Type | Meaning |
| --- | --- | --- |
| `id` | string | `<thread_ts>/<since>` of the first of `threads`. |
| `time` | string | When they were dropped. |
| `conversation` | string | The conversation's ID. |
| `limit` | integer | The limit they were over. |
| `threads` | list | The threads dropped together, the one that was quiet for longest first. |

Each entry in `threads`:

| Field | Type | Meaning |
| --- | --- | --- |
| `thread_ts` | string | The `ts` of the thread's first message. |
| `since` | string | The newest message read there. To go on watching the thread, add it to the config with this as its [`start_after`](config.md#start_after). |

[`exclude`](config.md#exclude) rules don't apply. Nothing in it was written by anyone in the
conversation.

## GitHub events

From a [`github`](config.md#github) source. All of them have:

| Field | Type | Meaning |
| --- | --- | --- |
| `repo` | string | `OWNER/NAME`. |
| `pull` | integer | The pull request's number. |
| `url` | string | Where to see it on github.com. |

A `user` is a login, or `null` when the account has been deleted. Edits to
comments and reviews aren't reported.

### github.comment_posted

Someone commented on the pull request's conversation.

```json
{
  "id": "comment-1001",
  "time": "2026-08-01T16:02:06.000Z",
  "repo": "octo-org/octo-repo",
  "pull": 26,
  "type": "github.comment_posted",
  "user": "monalisa",
  "body": "Could this wait for the cart to load, rather than sleep for 2 seconds?",
  "url": "https://github.com/octo-org/octo-repo/pull/26#issuecomment-1001"
}
```

| Field | Type | Meaning |
| --- | --- | --- |
| `id` | string | `comment-<the comment's ID>`. |
| `user` | string or null | Who wrote it. |
| `body` | string | The comment, in Markdown. |

### github.review_submitted

Someone submitted a review. A single comment or reply on the diff is a review
too, with one entry in `comments` and an empty `body`.

```json
{
  "id": "review-2001",
  "time": "2026-08-01T16:02:07.000Z",
  "repo": "octo-org/octo-repo",
  "pull": 26,
  "type": "github.review_submitted",
  "user": "hubot",
  "state": "CHANGES_REQUESTED",
  "body": "One thing before this goes in.",
  "url": "https://github.com/octo-org/octo-repo/pull/26#pullrequestreview-2001",
  "comments": [
    {
      "id": 3001,
      "path": "tests/checkout_test.py",
      "line": 42,
      "in_reply_to": null,
      "body": "This still sleeps, so it will still be flaky on a slow runner.",
      "url": "https://github.com/octo-org/octo-repo/pull/26#discussion_r3001"
    }
  ]
}
```

| Field | Type | Meaning |
| --- | --- | --- |
| `id` | string | `review-<the review's ID>`. |
| `user` | string or null | Who reviewed. |
| `state` | string | `APPROVED`, `CHANGES_REQUESTED`, `COMMENTED`, or `DISMISSED` if it was dismissed before it was reported. |
| `body` | string | The review's own text, in Markdown. Empty if it has none. |
| `comments` | list | Its comments on the diff, oldest first. |

Each entry in `comments`:

| Field | Type | Meaning |
| --- | --- | --- |
| `id` | integer | The comment's ID, to reply to it. |
| `path` | string | The file it's on. |
| `line` | integer or null | The line it's on. `null` once the diff has moved on. |
| `in_reply_to` | integer or null | The ID of the comment it replies to. |
| `body` | string | The comment, in Markdown. |
| `url` | string | The comment on github.com. |

### github.head_changed

The pull request's head moved to another commit, by a push or a force-push. One
event covers however many commits came with it.

```json
{
  "id": "head-1-0c5f89180a81a58dbe46549a1a5376a08bd44a17",
  "time": "2026-08-01T16:02:08.000Z",
  "repo": "octo-org/octo-repo",
  "pull": 26,
  "type": "github.head_changed",
  "user": "octocat",
  "before": "1ef4eee51d2ee101d4f80be3eb7a0010f19929c9",
  "after": "0c5f89180a81a58dbe46549a1a5376a08bd44a17",
  "message": "Wait for the cart to load before checking out",
  "url": "https://github.com/octo-org/octo-repo/compare/1ef4eee51d2ee101d4f80be3eb7a0010f19929c9...0c5f89180a81a58dbe46549a1a5376a08bd44a17"
}
```

| Field | Type | Meaning |
| --- | --- | --- |
| `id` | string | `head-<n>-<after>`, where `n` counts the pushes this source has seen. |
| `time` | string | When botwatch saw it. |
| `user` | string or null | The committer of the new head commit, as the commit itself claims. That's usually whoever pushed, but it's no proof. `web-flow` for a commit made on github.com. `null` if GitHub can't match it to an account. |
| `before`, `after` | string | The head's SHA before and after. |
| `message` | string | The new head commit's message. |
| `url` | string | The changes between the two. |

### github.state_changed

The pull request was merged, closed or reopened, or switched between draft and
ready for review.

```json
{
  "id": "event-4001",
  "time": "2026-08-01T16:02:10.000Z",
  "repo": "octo-org/octo-repo",
  "pull": 26,
  "type": "github.state_changed",
  "user": "monalisa",
  "state": "merged",
  "url": "https://github.com/octo-org/octo-repo/pull/26"
}
```

| Field | Type | Meaning |
| --- | --- | --- |
| `id` | string | `event-<GitHub's ID for the change>`. |
| `user` | string or null | Who did it. |
| `state` | string | `merged`, `closed`, `reopened`, `ready_for_review` or `converted_to_draft`. A merge arrives as `merged` alone, without a `closed`. |

### github.checks_concluded

The checks and commit statuses on the pull request's head reached a result.
`failure` is reported as soon as one fails, and any other result once all have
finished. The same commit gets another event if:

- a re-run changes the result;
- a GitHub Actions job that was reported is re-run, and fails or is cancelled again; or
- none of the failures already reported is left, but another check has failed.

Another check that fails beside those isn't reported. Nor is a check from another app that
fails again, since some apps report the same failure over and over.

```json
{
  "id": "checks-1-0c5f89180a81a58dbe46549a1a5376a08bd44a17-failure",
  "time": "2026-08-01T16:02:09.000Z",
  "repo": "octo-org/octo-repo",
  "pull": 26,
  "type": "github.checks_concluded",
  "head": "0c5f89180a81a58dbe46549a1a5376a08bd44a17",
  "conclusion": "failure",
  "failed": [
    "test"
  ],
  "pending": [
    "deploy/preview"
  ],
  "url": "https://github.com/octo-org/octo-repo/pull/26/checks"
}
```

| Field | Type | Meaning |
| --- | --- | --- |
| `id` | string | `checks-<n>-<head>-<conclusion>`, where `n` counts the results this source has reported. |
| `head` | string | The SHA of the commit the checks ran on. |
| `conclusion` | string | `success`, `failure`, or `cancelled` if a check was cancelled and none failed. |
| `failed` | list of strings | The names of the checks that failed or were cancelled. |
| `pending` | list of strings | The names of the checks still running when a failure was reported. |

It has no `user`. When one poll finds both a push and its result, this event can
come before the [`github.head_changed`](#githubhead_changed). Match `head` to
`after`, rather than relying on the order.

## File events

From a [`file`](config.md#file) source.

### file.record_appended

A JSON object was appended to the file.

```json
{
  "type": "file.record_appended",
  "id": "0:54",
  "time": "2026-08-01T16:02:06.539Z",
  "offset": 54,
  "record": {
    "type": "assistant",
    "uuid": "5f0c9a1e",
    "text": "The test now waits for the cart. Ready for review.",
    "stop_reason": "end_turn"
  }
}
```

| Field | Type | Meaning |
| --- | --- | --- |
| `id` | string | `<n>:<offset>`, where `n` counts the times the file has started over. See [Duplicates](#duplicates). |
| `time` | string | When botwatch read it. |
| `offset` | integer | The byte its line starts at. |
| `record` | object | The object, cut down to [`fields`](config.md#fields). |

### file.rewound

The file was truncated or replaced, and is being read again from its beginning.
It comes with the next record reported, just before it.

```json
{
  "type": "file.rewound",
  "id": "rewound:1",
  "time": "2026-08-01T16:02:08.557Z",
  "reason": "truncated"
}
```

| Field | Type | Meaning |
| --- | --- | --- |
| `id` | string | `rewound:<n>`, where `n` counts the times the file has started over. |
| `time` | string | When botwatch noticed. |
| `reason` | string | `truncated`, or `replaced` when another file has taken its place. |

Records that a [`delay`](config.md#delay) was holding when the file started over
are lost.

## Git events

From a [`git`](config.md#git) source.

### git.commit_landed

A commit landed on the ref. Each new commit is an event of its own.

```json
{
  "type": "git.commit_landed",
  "id": "71be4fc7e3d9ab94f57206dc2a91692afb665d44",
  "time": "2026-08-01T16:02:06.000Z",
  "sha": "71be4fc7e3d9ab94f57206dc2a91692afb665d44",
  "subject": "Wait for the cart to load before checking out",
  "author": "Mona Lisa",
  "email": "mona@example.com"
}
```

| Field | Type | Meaning |
| --- | --- | --- |
| `id` | string | The same as `sha`. |
| `time` | string | The commit's committer date, which can be long before it landed. |
| `sha` | string | The full SHA. |
| `subject` | string | The first line of its message. |
| `author`, `email` | string | The author's name and email address. |

### git.ref_forced

The ref moved to a commit that doesn't descend from the last one, as after a
rebase or a reset. Its new commits follow.

```json
{
  "type": "git.ref_forced",
  "id": "ref_forced:1",
  "time": "2026-08-01T16:02:08.904Z",
  "before": "71be4fc7e3d9ab94f57206dc2a91692afb665d44",
  "after": "1920d68021e41bd17c039694a2e65d7ecba9fad3"
}
```

| Field | Type | Meaning |
| --- | --- | --- |
| `id` | string | `ref_forced:<n>`, where `n` counts the forced moves and skips so far. |
| `time` | string | When botwatch noticed. |
| `before`, `after` | string | The ref's commit before and after. |

### git.commits_skipped

More than 100 commits landed at once. This says how many are left out, and the
newest 100 follow.

```json
{
  "type": "git.commits_skipped",
  "id": "commits_skipped:1",
  "time": "2026-08-01T16:02:28.913Z",
  "count": 5,
  "before": "cd2f5ceb94a7032a39a53bd6fca5f9afdef8711e",
  "after": "ffd9a27869935895f7cec731565c6de0d35970d5"
}
```

| Field | Type | Meaning |
| --- | --- | --- |
| `id` | string | `commits_skipped:<n>`, where `n` counts the forced moves and skips so far. |
| `time` | string | When botwatch noticed. |
| `count` | integer | How many commits aren't reported. |
| `before`, `after` | string | The ref's commit before and after. |

## Pub/Sub events

From a [`pubsub`](config.md#pubsub) source.

### pubsub.message_received

A message arrived on the subscription.

```json
{
  "type": "pubsub.message_received",
  "id": "12800010008",
  "time": "2026-08-01T16:02:25.989Z",
  "attributes": {
    "severity": "high"
  },
  "data": {
    "incident": {
      "state": "open",
      "summary": "Checkout errors above 5%",
      "url": "https://example.com/incidents/42"
    }
  }
}
```

| Field | Type | Meaning |
| --- | --- | --- |
| `id` | string | Pub/Sub's message ID. |
| `time` | string | When it was published. |
| `attributes` | object | The message's attributes, each a string. |
| `data` | any | The payload, decoded if it's JSON, or else as a string. `null` if there's an `error`, or if `fields` leaves it out. |
| `error` | string | Why the payload couldn't be read. Left out otherwise. |

`attributes` and `data` are cut down to [`fields`](config.md#fields).

A payload that's too large, isn't UTF-8, or is JSON that botwatch can't hold
arrives like this, whatever `include` says:

```json
{
  "type": "pubsub.message_received",
  "id": "12800010015",
  "time": "2026-08-01T16:02:25.999Z",
  "attributes": {},
  "data": null,
  "error": "300 bytes, more than 200"
}
```

Pub/Sub can deliver a message twice. botwatch drops a repeat that comes within 10
minutes. After that it's reported again, with the same `id`.

## Google Cloud IAM events

From a [`gcp_iam`](config.md#gcp_iam) source. A binding gives one principal one
role, sometimes on a condition.

A binding whose condition's expression changes is reported as removed and then
added. A new title for the condition isn't reported, and neither is a time limit
running out, since the policy itself doesn't change.

### gcp_iam.binding_added

A binding appeared in the resource's policy.

```json
{
  "type": "gcp_iam.binding_added",
  "id": "added:1:ecc59387a2aeb749",
  "time": "2026-08-01T16:02:26.000Z",
  "resource": "buckets/my-bucket",
  "role": "roles/storage.objectViewer",
  "member": "user:alice@example.com",
  "condition": {
    "title": "Until September",
    "expression": "request.time < timestamp(\"2026-09-01T00:00:00Z\")"
  },
  "etag": "BwZcybM4Jfk="
}
```

| Field | Type | Meaning |
| --- | --- | --- |
| `id` | string | `added:<n>:<digest>`, where `n` counts the polls that found a change. A binding removed and added again gets a new one. |
| `time` | string | When the poll that found it was answered. |
| `resource` | string | The project or bucket, as in the config. |
| `role` | string | The role. |
| `member` | string | The principal. |
| `condition` | object or null | The condition's `title` and `expression`. |
| `etag` | string | The policy's version at the time. |

### gcp_iam.binding_removed

A binding disappeared from the resource's policy.

```json
{
  "type": "gcp_iam.binding_removed",
  "id": "removed:2:ecc59387a2aeb749",
  "time": "2026-08-01T16:02:30.000Z",
  "resource": "buckets/my-bucket",
  "role": "roles/storage.objectViewer",
  "member": "user:alice@example.com",
  "condition": {
    "title": "Until September",
    "expression": "request.time < timestamp(\"2026-09-01T00:00:00Z\")"
  },
  "etag": "BwYfIyX4qc0="
}
```

It has the fields of [`gcp_iam.binding_added`](#gcp_iambinding_added), and its
`id` is `removed:<n>:<digest>`.

## Command events

From a [`command`](config.md#command) source.

### command.changed

The command printed something other than it did last time. Only from a text poll.

```json
{
  "type": "command.changed",
  "id": "changed:1",
  "time": "2026-08-01T16:02:06.834Z",
  "output": "2.4.1 healthy"
}
```

| Field | Type | Meaning |
| --- | --- | --- |
| `id` | string | `changed:<n>`, where `n` counts the changes. |
| `time` | string | When the command finished. |
| `output` | string | Everything it printed to stdout, without the newlines at the end. |

### command.record

The command printed a new record. Only from a json poll or a stream.

```json
{
  "type": "command.record",
  "id": "1:7302",
  "time": "2026-08-01T16:02:06.843Z",
  "record": {
    "id": 7302,
    "workflow": "nightly",
    "conclusion": "failure"
  }
}
```

| Field | Type | Meaning |
| --- | --- | --- |
| `id` | string | From a poll, `<n>:<the record's id>`, where `n` counts the polls that reported something, so a record that goes away and comes back is a new event. From a stream, the record's own id. |
| `time` | string | When the poll's command finished, or when the stream's record was read. |
| `record` | object | The record, cut down to [`fields`](config.md#fields). |

## botwatch events

These are about the watching itself. A source's failure ends the wait [when it's
news](#what-wakes-the-agent). The others never do.

### botwatch.source_failed

A source can't be watched, and won't be for the rest of this run. The next run
tries it again. The other sources carry on.

```json
{
  "type": "botwatch.source_failed",
  "id": "136dedb3d9db4224b66e1c2ac005a42b",
  "time": "2026-08-01T16:02:06.265Z",
  "error": "conversations.history: not_in_channel"
}
```

| Field | Type | Meaning |
| --- | --- | --- |
| `id` | string | Random. |
| `error` | string | Why, such as a pull request that doesn't exist, a permission denied, or a command that can't be started. |

If every source has failed, and none of it is news, the run still lasts its
`quiet_timeout`, so a loop around botwatch doesn't spin.

### botwatch.source_down

A source can't be read for now, and botwatch keeps trying. A run reports an outage as
it finds it, and again once it has lasted 30 minutes, when it [wakes the
agent](#what-wakes-the-agent). Nothing says when it ends, except the source's events
arriving again. Nothing is missed: the source carries on from where it was.

```json
{
  "type": "botwatch.source_down",
  "id": "49d6e8676408430cb6b9cdc1db6618bd",
  "time": "2026-08-01T16:02:11.363Z",
  "error": "calling conversations.history: HTTP 503, after 5 retries"
}
```

| Field | Type | Meaning |
| --- | --- | --- |
| `id` | string | Random. |
| `error` | string | What went wrong. |

| Source | Reported when |
| --- | --- |
| Slack, GitHub, Google Cloud IAM | The API keeps failing through five retries, over about 30 seconds, or [the command that prints the token](config.md#tokens) fails. Rate limiting isn't an outage: it's waited out. |
| Pub/Sub | The subscription can't be opened for 10 seconds, or pulls fail for 30. |
| Command | It fails three times in a row. |

Slack sources on one conversation share calls, so their outage is reported once,
under one of them. A [followed thread](config.md#follow_threads) never has a failure of
its own: an outage is reported as its conversation's, even if the conversation's own
messages still arrive, and anything else only on stderr.

### botwatch.doorbell_failed

The [doorbell](config.md#doorbell) is down. Slack sources go back to polling at
their own pace, so messages arrive later. [Replies in old
threads](config.md#slack) aren't noticed meanwhile. Its record's `source` is
`botwatch:doorbell`.

```json
{
  "type": "botwatch.doorbell_failed",
  "id": "5ed0c734805f45a29c07f67ccd4647b7",
  "time": "2026-08-01T16:02:44.942Z",
  "error": "projects/my-project/subscriptions/botwatch-me: not open within 10s: GET projects/my-project/subscriptions/botwatch-me: HTTP 503: Service Unavailable"
}
```

| Field | Type | Meaning |
| --- | --- | --- |
| `id` | string | Random. |
| `error` | string | What went wrong. |

### botwatch.source_quiet

A source has had no events for its [`quiet_after`](config.md#quiet_after). It's
written only at the end of a run that something else woke, and is repeated until
you acknowledge it. A [followed thread](config.md#follow_threads) is dropped once it's
quiet, without a record, and until then its events count as its conversation's.

```json
{
  "type": "botwatch.source_quiet",
  "id": "2026-08-01T16:00:03.000Z",
  "time": "2026-08-01T16:00:03.000Z",
  "quiet_since": "2026-07-29T16:00:03.000Z",
  "due": "2026-08-01T16:00:03.000Z"
}
```

| Field | Type | Meaning |
| --- | --- | --- |
| `id`, `time` | string | The same as `due`. |
| `quiet_since` | string | When the source last had events, or when a run first watched it if it has had none. |
| `due` | string | When it had been quiet for long enough to report. |

### botwatch.source_unchecked

A [`peek`](cli.md#peek) couldn't look at a source, or couldn't finish. Only `peek`
writes it, and without a `seq`.

```json
{
  "type": "botwatch.source_unchecked",
  "id": "4518cbf492a84cfe8a7252b8a061d43a",
  "time": "2026-08-01T16:02:32.934Z",
  "reason": "missing_subscription"
}
```

| Field | Type | Meaning |
| --- | --- | --- |
| `id` | string | Random. |
| `reason` | string | One of those below. |

| `reason` | Why |
| --- | --- |
| `timeout` | It hadn't finished by `--timeout`: its API is down, say, or a command stream ignored `BOTWATCH_ONCE`. |
| `missing_subscription` | Its Pub/Sub subscription doesn't exist, and a peek never creates one. |
| `dead_letter_policy` | Its Pub/Sub subscription has a dead-letter policy. Handing a message back would count as a failed delivery, so a peek doesn't pull it. |
| `cut_off` | A Pub/Sub pull was still under way at the timeout, which is rare. Its messages come back after the subscription's acknowledgement deadline. |
