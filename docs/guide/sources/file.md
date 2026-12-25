# Files and transcripts

botwatch can follow a file that other programs add lines to, and wake your agent
when the line it's waiting for arrives. Use it to hear when another agent has
finished its turn, or as an inbox that any script can drop work into.

The file has to be in [JSON-lines](https://jsonlines.org/) format, with one JSON
object per line. Many agents keep a transcript like that. For plain text, such as a
server's log, use a [command source](command.md).

## Follow another agent

Say another agent is fixing a test, and adds a line to its session's file at every step.
When it's done, it adds this one, here spread out:

```json
{
  "type": "assistant",
  "uuid": "a5",
  "message": {
    "role": "assistant",
    "stop_reason": "end_turn",
    "content": [
      {
        "type": "text",
        "text": "The test now waits for the cart. Ready for review."
      }
    ]
  }
}
```

You want to hear of that one, and not of every step on the way:

```console
$ botwatch add --config watch.yaml file session.jsonl \
    --include type=assistant --include message.stop_reason=end_turn \
    --field uuid --field message.content
added file:/home/me/agent/session.jsonl
$ botwatch --config watch.yaml --state state.yaml | jq .event
{
  "type": "file.record_appended",
  "id": "0:476",
  "time": "2026-08-01T16:10:22.385Z",
  "offset": 476,
  "record": {
    "uuid": "a5",
    "message": {
      "content": [
        {
          "type": "text",
          "text": "The test now waits for the cart. Ready for review."
        }
      ]
    }
  }
}
```

- **`--include`** picks the records to report. The two here make one rule, and a
  record has to match both. A pattern must match the whole value.
- **`--field`** keeps only the parts your agent needs. Transcript records can be
  long, and every word of them is read by the agent you wake.

`offset` is the byte the record starts at. If the agent wants all of it, it can run
`tail -c +477 session.jsonl | head -1`, with one added because `tail` counts from
one.

Claude Code writes its sessions much like this, one file each, under
`~/.claude/projects/`. The format of a transcript is its agent's own and can change
with any version, so look at a few lines of a real one before you write the rules.
If the other agent can run a hook when it finishes, an [inbox](#make-your-own-inbox)
is sturdier.

## Hear from a busy file in batches

If you want progress as well as the end, every step would be a wake. A `delay`
holds what it finds and reports it all together:

```yaml
sources:
  - type: file
    path: /home/me/agent/session.jsonl
    include: [{type: assistant}]
    fields: [message.content]
    delay: 5m
```

Your agent hears at most once every five minutes, however busy the file is.
[Keeping wakes few and useful](../fewer-wakes.md) compares this with the linger.

## Where it starts, and what it catches up on

A new source starts at the end of the file, so your agent isn't sent the history. To
read a file from its beginning, add `--start-after 0`. A file that doesn't exist yet
is read from its first line once it appears.

After that, botwatch keeps its place between runs, and the next run reports
everything added since. That arrives **all at once, whatever its size**. If your
agent was away for a night while the other one worked, an `include` that's too wide
can fill its context in one wake.

A line counts once it ends in a newline, so a half-written one is never reported. A
line that isn't a JSON object is skipped, with a warning on stderr.

## When the file is rotated or emptied

If the file is replaced or cut short, botwatch notices, and reads it again from the
beginning. The next record it reports comes after a
[`file.rewound`](../../events.md#filerewound), which tells the agent that the file
started over.

Lines that botwatch hadn't reported by then are gone, including any that a `delay` was
holding. So don't rotate a file while nothing is watching it.

## Make your own inbox

Anything that can add a line of JSON to a file can wake your agent. Watch a file of
your own, which needn't exist yet. With `--start-after 0`, it's read from the
beginning, so nothing sent before the first run is missed:

```console
$ botwatch add --config watch.yaml file inbox.jsonl --start-after 0
added file:/home/me/agent/inbox.jsonl
```

Another agent hands over work with one command. `jq` takes care of the quoting:

```bash
jq -nc --arg from builder --arg task "Review the migration in db/0042.sql" \
    '{$from, $task}' >> /home/me/agent/inbox.jsonl
```

Your agent wakes about six seconds later, or within one with [`linger:
0s`](../runs.md#the-linger-turns-a-burst-into-one-wake), with this as the event's
`record`:

```json
{"from": "builder", "task": "Review the migration in db/0042.sql"}
```

A long job can say how it went:

```bash
make test
jq -nc --argjson status $? '{job: "tests", $status}' \
    >> /home/me/agent/inbox.jsonl
```

A webhook receiver, a cron job or an editor shortcut can do the same. You choose the
fields, and there's nothing to clear out: botwatch remembers what it has read.

Keep each line short, under 4 KB or so, and send a path to anything longer. Long lines
from two writers at once can end up mixed together, and botwatch skips a line it can't
read.

> [!WARNING]
> Whoever can write to the inbox can tell your agent what to do. Keep it writable
> only by you, and have anything that takes messages from outside, such as a webhook
> receiver, check them first. See [Running unattended](../unattended.md).

See the [reference](../../config.md#file) for every setting.
