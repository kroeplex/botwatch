# Python API

botwatch's parts work as a library. The [design](design.md) explains how they
fit together; the docstrings have the details.

The command's own machinery isn't part of it: the state file, its buffer and
acknowledgement, the lock on the state file, and the records the run writes
itself, `botwatch.source_failed`, `botwatch.source_down`,
`botwatch.doorbell_failed` and `botwatch.source_quiet`, and a peek's records,
with `botwatch.source_unchecked`. A library caller that
wants to report sources that have gone quiet keeps its own record of when each
last yielded an update with events, after any `exclude_events` stage.

## `botwatch`

| Name | What it is |
| --- | --- |
| `Source[StateT, EventT]` | A source: an async generator of `Update`s that yields forever, or created with `once`, makes its opening poll, yields an update if the poll found anything, and returns. Its first update is a checkpoint, and its consumer closes it. Resumed after a `yield`, it knows its consumer has handled that update; botwatch's run has saved it by then. |
| `Update[StateT, EventT]` | Zero or more `events`, and the source's full `state` after them. |
| `Event` | The base of every event model: `type`, `id` and `time`. |
| `select(sources, *, quiet_timeout, linger, is_woken=False)` | Waits on a mapping of sources at once, yielding `(key, task)` pairs as [`turbopipes.aselect`](https://github.com/kkroening/turbopipes) does, until `linger` after the first update with events, or `quiet_timeout` if none comes. A caller that `is_woken` already, such as by events it wrote before selecting, departs `linger` after it starts. A source is resumed only once the caller comes back for another update. |
| `exclude_events(source, is_excluded)` | A stage that drops matching events but keeps each update's state. |

## `botwatch.slack`

| Name | What it is |
| --- | --- |
| `SlackClient(token)` | An async Web API client for one token, used as an async context manager. It retries transient failures. |
| `watch(client, conversation, *, state, thread_ts=None, poll_interval=DEFAULT_POLL_INTERVAL, active_poll_interval=DEFAULT_ACTIVE_POLL_INTERVAL, active_window=DEFAULT_ACTIVE_WINDOW, edit_window=DEFAULT_EDIT_WINDOW, doorbell=None, discovery=None, once=False)` | A source for a conversation's top level, or with `thread_ts` one thread. It polls every `active_poll_interval` while the conversation has had a message within `active_window`, and every `poll_interval` otherwise; with a `doorbell` that's up, when it rings, and otherwise every `doorbell.poll_interval`. It reports new messages, and edits made within `edit_window` of their posting to messages it has reported. With a `discovery`, a top level also announces replies in the conversation's threads that no source watches. It acknowledges a ring only once it's resumed after yielding the update that answers it. |
| `ThreadDiscovery(watched=frozenset(), seeds={})` | What a top level needs to discover threads: the `thread_ts` of the threads that sources of their own watch, and records to start from, such as a removed thread source's `after`, by `thread_ts`. |
| `SlackState` | A Slack source's state: `after`, since the source reports only messages after this `ts`; `reported`, each message it has reported that's still young enough to be edited, by `ts`, with the `edited.ts` it was last read at; and for a top level that discovers threads, `threads`, the newest `ts` in each unwatched thread that the caller has been told about, by `thread_ts`, and `unchecked`, the seeded threads whose check is pending. |
| `MessagePosted`, `MessageEdited` | The `slack.message_posted` and `slack.message_edited` events; an edit carries the message's current text and `edited_ts`. |
| `ThreadActive` | The `slack.thread_active` event: a thread no source watches has a reply, after `since`, up to `latest_reply`, with the thread's first message. |
| `SlackEvent`, `SlackMessageEvent` | The union of the Slack events, and of those about one message, posted or edited. |
| `ExcludeRule` | A rule over `user`, `bot_id`, `username` and a `text` regex, applied to posts and edits alike, a `SlackMessageEvent`, and never to announcements. |
| `SlackError` | Raised when Slack answers `"ok": false`. |
| `doorbells(event)` | The doorbells a publisher sends for an Events API event, as Pub/Sub attribute sets: one for each view of its conversation that a new message lands in, or that an edited message is in. See [RFC 0018](issues/0018.md) and [RFC 0019](issues/0019.md). |
| `parse_doorbell(attributes)`, `Ring` | The ring a doorbell's attributes describe: its view, its message's `ts`, and for an edit, `edited`. |
| `Doorbell` | What `watch` needs of a doorbell, given as its `doorbell`: the rings heard for its view, and for a top level that discovers threads, those for unwatched threads, kept apart (`rung_threads`, `acknowledge_threads`). |
| `SlackTs`, `ConversationId` | Validated string types. |

## `botwatch.github`

| Name | What it is |
| --- | --- |
| `GitHubClient(token)` | An async REST API client for one token, used as an async context manager. It retries transient failures, and asks again conditionally on each response's `ETag`. |
| `watch(client, repo, pull, *, state, poll_interval=DEFAULT_POLL_INTERVAL, once=False)` | A source for one pull request's conversation comments, submitted reviews, pushes, state changes and checks conclusions. |
| `GitHubState` | A GitHub source's state: `after`, by GitHub's clock, the `seen` IDs of the events from then on already reported, the last `head`, and the last `checks`, a `CheckResult`. |
| `CommentPosted`, `ReviewSubmitted` | The `github.comment_posted` and `github.review_submitted` events; a review carries its `ReviewComment`s. |
| `HeadChanged`, `StateChanged`, `ChecksConcluded` | The `github.head_changed` event, with the `before` and `after` SHAs; the `github.state_changed` event, with a `StateName`; and the `github.checks_concluded` event, with a `Conclusion` and the `failed` and `pending` check names. |
| `ExcludeRule` | A rule over the event `type`, a `GitHubEventType`; `user`, a login; and a `text` regex over a comment's or review's body or a new head commit's message. A rule can't name a field that events of its type lack. |
| `GitHubEvent`, `GitHubEventType` | The union of the GitHub events, and their `type` literals. |
| `GitHubError` | Raised for an error response that retrying won't fix. |
| `Repo` | A validated `OWNER/REPO` string. |

## `botwatch.file`

| Name | What it is |
| --- | --- |
| `watch(path, *, state, include=(), fields=None, max_line=DEFAULT_MAX_LINE, poll_interval=DEFAULT_POLL_INTERVAL, delay=timedelta(0), once=False)` | A source for the records appended to a JSON-lines file: each line that's a JSON object and matches any of `include`, or every one without any, cut to `fields`. It needs no client. A file replaced or truncated is read from its beginning, and the rewind is reported just before the next record. With a `delay`, it reports what it finds that long after the first, with whatever it finds meanwhile. |
| `FileState` | A file source's state: `offset`, the file's `device` and `inode`, hashes of its start and of the bytes before `offset`, `rewinds`, `pending_rewind`, a `PendingRewind`, and `held_since`. |
| `RecordAppended`, `Rewound` | The `file.record_appended` event, with `offset` and `record`, and the `file.rewound` event, with a `RewindReason`, `replaced` or `truncated`. |
| `FileEvent` | The union of the file events. |
| `NotRegularFileError` | Raised, failing the source, when its path names something other than a regular file, such as a directory or a FIFO. |
| `IncludeRule`, `FieldPath`, `Pattern` | Validated types: a rule maps dotted field paths to patterns, each a regular expression matched in full, and written as any YAML scalar, a non-string one as its JSON text. |

## `botwatch.git`

| Name | What it is |
| --- | --- |
| `watch(repo, ref, *, state, poll_interval=DEFAULT_POLL_INTERVAL, delay=timedelta(0), once=False)` | A source for the commits that land on `ref`, a full name such as `refs/heads/main`, in the local repository `repo`, oldest first and after their parents, at most `MAX_COMMITS` at a time. It runs git and needs no client. With a `delay`, it reports what it finds that long after the first, from where it last reported to where the ref is then. |
| `GitState` | A git source's state: `cursor`, the commit last reported, `moves`, the forced moves and skips reported, and `held_since`. |
| `CommitLanded`, `RefForced`, `CommitsSkipped` | The `git.commit_landed` event, with `sha`, `subject`, `author` and `email`; the `git.ref_forced` event, with `before` and `after`; and the `git.commits_skipped` event, with `count`, `before` and `after`. |
| `GitEvent` | The union of the git events. |
| `GitError` | Raised when git fails, such as on a path that isn't a repository. |
| `resolve_full_name(repo, name)` | The full name of the ref a short name stands for, as `botwatch add` resolves it. |
| `Ref`, `Sha` | Validated string types. |

## `botwatch.pubsub`

Needs the `gcp` extra, or the `pubsub` extra, which names the same
dependencies, only for Application Default Credentials; the client takes any
`GetHeaders`.

| Name | What it is |
| --- | --- |
| `PubSubClient(get_headers)` | An async Pub/Sub REST client, used as an async context manager. `get_headers(refresh=False)` returns the headers that authorize a call, refreshing them when asked, as the client does after a 401. It doesn't retry, and raises `PubSubError`. |
| `PubSubEngine(client)` | Serves every Pub/Sub source in a run, and a `RingSource`: opens or creates each subscription, pulls on demand, keeps what it pulled leased until it's acknowledged, and tells when a subscription is down. `start(report_down)` it with a callback taking the subscription and why, and `aclose()` it once the sources are closed, which stops a ring source, hands back what's leased and drains acknowledgements. `is_cut_off(subscription)` tells whether closing abandoned a pull request in flight. |
| `RingSource(engine, subscription, *, topic, poll_interval)` | A subscription on `engine` whose messages are Slack doorbells, created on `topic` if it's missing and `topic` is given, pulled continuously, each ringing the sources it names, which poll every `poll_interval` otherwise. `await start(report)` it after the engine and before any source, with a callback taking why it went down. `listen(conversation, thread_ts, *, discovers_threads=False)` gives a source's `slack.Doorbell`. |
| `watch(engine, subscription, *, state, topic=None, include=(), fields=None, max_message=DEFAULT_MAX_MESSAGE, delay=timedelta(0), once=False)` | A source for the messages on a subscription, a full name such as `projects/my-project/subscriptions/alerts`, created on `topic` if it's missing and `topic` is given. It reports each message published since it started whose view, `{"attributes": …, "data": …}`, matches any of `include`, or every one without any, cut to `fields`. It acknowledges a message only once it's resumed after yielding the update that reports it. With a `delay`, it reports what it pulls that long after the first. With `once`, it never creates the subscription, raising `MissingSubscriptionError` for a missing one, raises `DeadLetterPolicyError` for one with a dead-letter policy without pulling it, pulls until a pull has something to report or is empty, acknowledging what it drops, and never acknowledges what it reports, which closing hands back. |
| `PubSubState` | A Pub/Sub source's state: `started`, by Pub/Sub's clock, `held_since`, and `seen`, the message IDs it has reported lately, with when. |
| `MessageReceived` | The `pubsub.message_received` event, with `attributes`, `data`, and an `error` when the payload can't be reported. |
| `PubSubEvent` | The union of the Pub/Sub events. |
| `PubSubError`, `MissingCredentialsError`, `MissingSubscriptionError`, `WrongTopicError`, `DeadLetterPolicyError` | Raised by the client and the source; `PubSubError.status` is the HTTP status of an error response. `MissingSubscriptionError`, `WrongTopicError`, `DeadLetterPolicyError`, HTTP 400, 403 and 404, and a third 401 or `MissingCredentialsError` in a row, fail a source; the rest are tried again. |
| `GetHeaders` | What `PubSubClient` needs to authorize its calls. |

## `botwatch.gcp_iam`

Needs the `gcp` extra only for Application Default Credentials; the client
takes any `botwatch.pubsub.GetHeaders`, for `SCOPE`, `cloud-platform`.

| Name | What it is |
| --- | --- |
| `IamClient(get_headers)` | An async client that reads a resource's IAM policy, used as an async context manager. `fetch_policy(resource)` returns the policy's `etag`, its bindings and when it was answered, by the `Date` header. It retries HTTP 408, 429 and 5xx and transport errors, a refresh's included, without limit, refreshes the credentials after a 401, and raises `IamError`. |
| `watch(client, resource, *, state, member=None, poll_interval=DEFAULT_POLL_INTERVAL, once=False)` | A source for the bindings that appear in or disappear from `resource`'s IAM policy, `projects/<project-id>` or `buckets/<bucket>`, only `member`'s if it's given. Without a state, its first poll is a silent baseline. |
| `IamState` | A `gcp_iam` source's state: `bindings`, the bindings last reported or baselined, and `changes`, the number of polls that have found a change. |
| `BindingAdded`, `BindingRemoved` | The `gcp_iam.binding_added` and `gcp_iam.binding_removed` events, with `resource`, `role`, `member`, `condition` and the policy's `etag`. |
| `IamEvent` | The union of the `gcp_iam` events. |
| `Binding`, `Condition` | A binding as the state and `start_after` hold it, one role for one member, and its condition, `title` and `expression`. |
| `select_bindings(bindings, member)` | `bindings` as a state holds them: sorted, one per triple, only `member`'s if it's given. |
| `IamError` | Raised by the client and the source; `status` is the HTTP status of an error response. HTTP 403, 404 and other error statuses, and a third 401, missing credentials or rejected refresh in a row, fail a source. |
| `Resource`, `Member` | Validated string types. |

## `botwatch.command`

| Name | What it is |
| --- | --- |
| `Supervisor(cwd)` | Owns every command a run's command sources start, each in a process group of its own, running in `cwd` unless its source sets its own directory. `start(report_down)` it before the sources, with a callback taking a source's name and why it went down, and `aclose()` it once they're closed, which refuses new starts, sends every command left SIGTERM, then after `GRACE`, 3s, SIGKILL to what's left of each group, and reaps them. On Linux, each command's parent-death signal is SIGTERM. |
| `CommandSpec(name, argv, *, mode='poll', format='text', id_field='id', include=(), fields=None, cwd=None, env={}, poll_interval=DEFAULT_POLL_INTERVAL, timeout=DEFAULT_TIMEOUT, max_output=DEFAULT_MAX_OUTPUT, max_line=DEFAULT_MAX_LINE, delay=timedelta(0))` | What a source runs, without a shell, with `env` merged over botwatch's environment, and how it reads its output. |
| `CommandSettings` | A command source's settings, as a config holds them, validated against its mode and format, with its `start_state` and its `to_spec()`. |
| `watch(supervisor, spec, *, state, once=False)` | A source for a command's output. In `poll` mode, it runs the command every `poll_interval` to completion, and reports a changed output, or with `format='json'`, each record `include` matches whose id is new since the last poll; without a baseline, its first poll is a silent baseline. In `stream` mode, it starts the command with `BOTWATCH_CURSOR` set to its cursor, reports each record that `include` matches, dropping a first line at the cursor, and starts it again after a backoff whenever it exits. The third failed run in a row goes to the supervisor's `report_down`. A state saved by a command whose digest differs starts afresh, keeping `changes`. With `once`, it polls once, or starts the stream with `BOTWATCH_ONCE=1` and reads until it exits, and a failed run raises `CommandFailedError`. A command that can't be started raises `OSError`. |
| `CommandState` | A command source's state: `command`, the digest of what it runs; a text poll's `output`, a digest; a `json` poll's `ids`; a stream's `cursor`; `changes`, the number of polls that have reported a change; and `held_since`. |
| `OutputChanged`, `RecordPrinted` | The `command.changed` event, with the whole `output`, and the `command.record` event, with `record`. |
| `CommandEvent` | The union of the command events. |
| `compute_output_digest(output)` | The digest a text poll keeps of an output, as `start_after` gives it. |
| `CommandFailedError` | Raised by a one-pass source for a failed run: a poll that exits non-zero, outlasts its timeout or prints too much, or a stream that exits non-zero. |
| `SupervisorClosedError` | Raised for a command started once the supervisor is closing. |
| `Name`, `Argument`, `VariableName`, `Id`, `Text` | Validated string types. |

## Example

```python
import asyncio
import botwatch
import contextlib
import os
from botwatch import slack
from datetime import timedelta


async def main(token: str) -> None:
    async with slack.SlackClient(token) as client:
        sources = {
            'top': slack.watch(client, 'C0123456789', state=None),
            'thread': slack.watch(
                client,
                'C0123456789',
                state=None,
                thread_ts='1785600000.000200',
            ),
        }
        updates = botwatch.select(
            sources,
            quiet_timeout=timedelta(minutes=55),
            linger=timedelta(seconds=5),
        )
        async with contextlib.aclosing(updates):
            async for key, task in updates:
                update = await task  # raises what the source raised
                for event in update.events:
                    print(key, event.text)


asyncio.run(main(os.environ['SLACK_TOKEN']))
```
