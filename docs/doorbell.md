# The doorbell contract

A doorbell wakes the botwatch Slack sources watching a conversation as soon as
it changes, so that they poll when it rings rather than waiting for their
safety-net interval. Whoever runs a Slack app publishes the rings: a Pub/Sub
message for each view of a conversation that a new or edited message is in,
saying where it happened, not what. This is the contract for that publisher:
the Pub/Sub message, and which Events API events ring. botwatch itself only
listens; [the doorbell](design.md#the-doorbell) describes how its sources use
a ring, and RFCs [0018](issues/0018.md) and [0019](issues/0019.md) give the
reasoning.

Polling stays the source of truth, so a ring that's lost costs only latency,
and a repeated or stale one a spare poll at most.

[`doorbell-vectors.json`](doorbell-vectors.json) holds
[test vectors](#test-vectors): Events API events, and the rings a publisher
sends for each. botwatch 0.x implements the mapping as
`botwatch.slack.doorbells(event)`, which
[its tests](../tests/test_doorbell_vectors.py) check against every vector.

## The publisher

- **Events.** Subscribe the app to the bot events `message.channels`,
  `message.groups`, `message.im` and `message.mpim`, over the Events API or
  Socket Mode. Work out each event's rings from the event object, an
  `event_callback`'s `event` over either transport, and publish each ring as a
  Pub/Sub message of its own to the topic that callers subscribe to.
- **Over the Events API**, verify Slack's request signature, answer its
  `url_verification` challenge, and answer each event within Slack's 3
  seconds, with a 2xx only once its publishes have succeeded, so that Slack's
  retries cover a failed publish. A ring is idempotent, so a repeat is
  harmless.
- **Membership.** The app has to be a member of every conversation a caller
  watches, since a conversation it isn't in never rings. Callers read Slack
  with tokens of their own, which can belong to another app.
- **Visibility.** Every subscription receives every ring the topic carries,
  and so learns when and where activity happens in every conversation the app
  is in, private ones included. A publisher serving several audiences can give
  each a topic of its own.

## The message

A ring is a Pub/Sub message with these attributes and no data. botwatch reads
only the attributes.

| Attribute | Present | Value |
| --- | --- | --- |
| `botwatch` | Always | `1`, the contract's version |
| `type` | Always | `slack` |
| `conversation` | Always | The conversation's ID, the event's `channel`, such as `C0123456789` |
| `thread_ts` | On a thread's ring | The thread's parent `ts` |
| `ts` | Always | The `ts` of the message that's new, or edited |
| `edited` | On an edit's ring | The edit's own `ts`, its message's `edited.ts` |

A conversation ID is one or more of the letters `A` to `Z` and the digits `0`
to `9`. Each `ts` is ten of the digits `0` to `9`, a dot and six more, as Slack
writes them, such as `1785600002.000000`. botwatch 0.x also accepts a `ts`
written in other Unicode decimal digits, which Slack doesn't send.

botwatch ignores a ring of a `botwatch` version or `type` it doesn't know, or
with a value that isn't in those forms, and ignores attributes it doesn't
know. A botwatch that doesn't know `edited` reads an edit's ring as a ring for
its message, which costs it a spare poll at most.

## Which events ring

An event's **message** is the event itself, or for a `message_changed`, its
`message` object. Its `ts`, its `thread_ts` and the `subtype` that marks a
broadcast reply come from the message; a `message_changed` event's own `ts` is
the change's, and isn't used. The `conversation` is the event's `channel`. A
field whose value is `null` counts as missing.

An event rings only when:
- its `type` is `message`. Other events, such as `app_mention` and
  `reaction_added`, ring nothing;
- it has no `subtype`, or one that adds a message, or it's a
  `message_changed` that's an [edit](#edits). Every subtype adds a message,
  `bot_message`, `thread_broadcast`, `channel_join` and `file_share` among
  them, except `message_changed`, `message_deleted` and `message_replied`,
  which change or annotate an existing message;
- its `channel` is a conversation ID, its message's `ts` is a `ts`, and its
  message's `thread_ts`, if it has one, is a `ts`, in the forms
  [above](#the-message).

A `subtype` that isn't a string is outside Slack's schema, and how it's
handled is undefined.

### Edits

A `message_changed` is an edit when its `message.edited.ts` is a `ts` that
differs from its `previous_message`'s `edited.ts`. A `previous_message`
without an `edited.ts`, one that isn't an object, and a missing one all count
as differing. An edit's rings carry its `message.edited.ts` as `edited`, and
no other ring carries `edited`, even for a message that has an `edited`
object.

So a message's first edit rings, and so does each edit after it. A change that
leaves `edited.ts` as it was, such as an unfurl, rings nothing, and so does a
change to a message that has never been edited, or a `message_changed`
without a `message` object.

### Views

A message rings once for each view of its conversation that it's in:
- **A top-level message** rings the top level, without `thread_ts`. A
  thread's parent, whose `thread_ts` equals its `ts`, is a top-level message.
- **A reply**, whose `thread_ts` differs from its `ts`, rings its thread, with
  `thread_ts`.
- **A reply also sent to the channel**, a reply whose subtype is
  `thread_broadcast`, rings both views: the top level, without `thread_ts`,
  and its thread, with it. A `thread_broadcast` that isn't a reply rings only
  the top level.

An edit rings the views its message is in, as a new message does, so an
edited broadcast reply rings both, each with `edited`. botwatch doesn't depend
on the order in which a message's rings arrive.

## Test vectors

[`doorbell-vectors.json`](doorbell-vectors.json) is a JSON array of objects,
one per case:
- `name`, which names the case;
- `event`, the Events API event object, as an `event_callback`'s `event`
  carries it;
- `rings`, the attributes of each ring to publish for it, top level first, or
  none.

A publisher conforms when, for every vector, it publishes exactly the rings
listed, in any order. Together the vectors cover every rule above.
