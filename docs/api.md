# Python API

botwatch's parts work as a library. The [design](design.md) explains how they
fit together; the docstrings have the details.

The command's own machinery isn't part of it: the state file, its buffer and
acknowledgement, and the records the run writes itself, `botwatch.source_failed`,
`botwatch.doorbell_failed` and `botwatch.source_quiet`. A library caller that
wants to report sources that have gone quiet keeps its own record of when each
last yielded an update with events, after any `exclude_events` stage.

## `botwatch`

| Name | What it is |
| --- | --- |
| `Source[StateT, EventT]` | A source: an async generator of `Update`s that yields forever. Its first update is a checkpoint, and its consumer closes it. Resumed after a `yield`, it knows its consumer has handled that update; botwatch's run has saved it by then. |
| `Update[StateT, EventT]` | Zero or more `events`, and the source's full `state` after them. |
| `Event` | The base of every event model: `type`, `id` and `time`. |
| `select(sources, *, quiet_timeout, linger, is_woken=False)` | Waits on a mapping of sources at once, yielding `(key, task)` pairs as [`turbopipes.aselect`](https://github.com/kkroening/turbopipes) does, until `linger` after the first update with events, or `quiet_timeout` if none comes. A caller that `is_woken` already, such as by events it wrote before selecting, departs `linger` after it starts. A source is resumed only once the caller comes back for another update. |
| `exclude_events(source, is_excluded)` | A stage that drops matching events but keeps each update's state. |

## `botwatch.slack`

| Name | What it is |
| --- | --- |
| `SlackClient(token)` | An async Web API client for one token, used as an async context manager. It retries transient failures. |
| `watch(client, conversation, *, state, thread_ts=None, poll_interval=DEFAULT_POLL_INTERVAL, active_poll_interval=DEFAULT_ACTIVE_POLL_INTERVAL, active_window=DEFAULT_ACTIVE_WINDOW, edit_window=DEFAULT_EDIT_WINDOW, doorbell=None, discovery=None)` | A source for a conversation's top level, or with `thread_ts` one thread. It polls every `active_poll_interval` while the conversation has had a message within `active_window`, and every `poll_interval` otherwise; with a `doorbell` that's up, when it rings, and otherwise every `doorbell.poll_interval`. It reports new messages, and edits made within `edit_window` of their posting to messages it has reported. With a `discovery`, a top level also announces replies in the conversation's threads that no source watches. It acknowledges a ring only once it's resumed after yielding the update that answers it. |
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
| `watch(client, repo, pull, *, state, poll_interval=DEFAULT_POLL_INTERVAL)` | A source for one pull request's conversation comments, submitted reviews, pushes, state changes and checks conclusions. |
| `GitHubState` | A GitHub source's state: `after`, by GitHub's clock, the `seen` IDs of the events from then on already reported, the last `head`, and the last `checks`, a `CheckResult`. |
| `CommentPosted`, `ReviewSubmitted` | The `github.comment_posted` and `github.review_submitted` events; a review carries its `ReviewComment`s. |
| `HeadChanged`, `StateChanged`, `ChecksConcluded` | The `github.head_changed` event, with the `before` and `after` SHAs; the `github.state_changed` event, with a `StateName`; and the `github.checks_concluded` event, with a `Conclusion` and the `failed` and `pending` check names. |
| `ExcludeRule` | A rule over the event `type`, a `GitHubEventType`; `user`, a login; and a `text` regex over a comment's or review's body or a new head commit's message. A rule can't name a field that events of its type lack. |
| `GitHubEvent`, `GitHubEventType` | The union of the GitHub events, and their `type` literals. |
| `GitHubError` | Raised for an error response that retrying won't fix. |
| `Repo` | A validated `OWNER/REPO` string. |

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
