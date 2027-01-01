# Your first wait

In about ten minutes, you'll see botwatch wait, make something happen, and watch
it wake up. Then you'll see how it keeps events from getting lost. You need
[botwatch installed](install.md) and two terminals, but no accounts or access
tokens.

botwatch is made to be run by an AI agent. Here you play the agent in the first
terminal, and the outside world in the second.

## Say what to watch

In the first terminal, start from an empty directory:

```console
$ mkdir first-wait && cd first-wait
$ echo 'quiet_timeout: 1m' > watch.yaml
$ botwatch add --config watch.yaml file inbox.jsonl
added file:/home/me/first-wait/inbox.jsonl
```

`watch.yaml` is the config. `botwatch add` put a **source** in it, which is one
thing to watch: here, a file called `inbox.jsonl`. The file doesn't exist yet,
and it doesn't have to.

`quiet_timeout` is how long to wait before giving up when nothing happens. The
default is 20 minutes. One minute is short enough for you
to sit through, and you will.

## Wait

```console
$ botwatch --config watch.yaml --state state.yaml
```

Nothing is printed, and the prompt doesn't come back. That's what waiting looks
like. This is a **run**: one execution of `botwatch`, from here until it exits.
`--state` names a file where botwatch remembers how far it has read, which
it creates for you.

If the minute runs out while you're reading this, the prompt comes back. Run the
same command again. You won't miss anything.

## Make something happen

In the second terminal, go to the same directory and append a line to the file:

```console
$ cd first-wait
$ echo '{"from": "sam", "text": "lunch?"}' >> inbox.jsonl
```

Within a second or so, the first terminal prints one long line of JSON. Spread
out, it says:

```json
{
  "seq": 1785600200041,
  "replay": false,
  "wake": true,
  "source": "file:/home/me/first-wait/inbox.jsonl",
  "event": {
    "type": "file.record_appended",
    "id": "0:0",
    "time": "2026-08-01T16:03:44.512Z",
    "offset": 0,
    "record": {
      "from": "sam",
      "text": "lunch?"
    }
  }
}
```

Then it seems to hang for five seconds before the prompt returns.

![Two terminals over time. In the first, botwatch waits. You append a line in the second, and botwatch prints the event, collects for five more seconds, then exits and gives you the prompt back.](../images/first-wait.svg)

That pause is deliberate. One event is often followed by more, so botwatch
collects for a moment before it exits, and a burst wakes your agent only once.
[Timing](runs.md) covers how to change it.

If you see a warning that it `skipped the line` instead, check the quotes. Each
line of the file has to be a JSON object.

## Read what it printed

Every line of output has the same shape. Three parts matter to begin with:

- **`event`** is what happened. Its `type` says a line was appended to a file,
  `record` is the line you wrote, and `time` is in UTC.
- **`source`** is where it happened. One config can watch many things, and this
  tells them apart.
- **`seq`** is the record's number. Yours will be different. You'll need it in a
  minute.

## Run it again

Suppose your agent crashed before it did anything about lunch. Run the same
command again:

```console
$ botwatch --config watch.yaml --state state.yaml
{"seq":1785600200041,"replay":true,"wake":true,"source":"file:/home/me/first-wait/inbox.jsonl","event":{"type":"file.record_appended","id":"0:0","time":"2026-08-01T16:03:44.512Z","offset":0,"record":{"from":"sam","text":"lunch?"}}}
```

You get the same event, with the same `seq`, straight away. It's marked
`"replay":true`, because botwatch has printed it before.

botwatch can't tell whether an agent acted on an event, or
crashed, or lost its memory of it. So it keeps repeating the event until it's
told. It won't nag, though: a replay cuts the wait short only once. After that
it's still printed, but the run goes on waiting for something new.

## Say you've handled it

To **acknowledge** an event, pass its `seq` to the next run as `--ack`. Use the
number from your own output:

```console
$ botwatch --config watch.yaml --state state.yaml --ack 1785600200041
```

This time there's no replay. If you still see the event, check the number.

Now leave it alone. After a minute the prompt comes back, with nothing printed.
That isn't an error: it's a quiet run, and it means nothing happened. An agent uses
`botwatch wait` instead, which goes on until something does.

## Miss nothing in between

An agent spends time working, and nothing is waiting while it does. Try that:
with the prompt back in the first terminal, append another line in the second.

```console
$ echo '{"from": "sam", "text": "never mind, found a sandwich"}' >> inbox.jsonl
```

Then run botwatch again in the first:

```console
$ botwatch --config watch.yaml --state state.yaml --ack 1785600200041
{"seq":1785600200042,"replay":false,"wake":true,"source":"file:/home/me/first-wait/inbox.jsonl","event":{"type":"file.record_appended","id":"0:34","time":"2026-08-01T16:08:10.207Z","offset":34,"record":{"from":"sam","text":"never mind, found a sandwich"}}}
```

It's there at once. `state.yaml` holds botwatch's place in the file, so it reads
on from where it stopped. The next run would take `--ack 1785600200042`, and so
on: wait, read, act, acknowledge, wait again.

## Watch something real

One run watches everything in the config, so add to the one you have. For a pull
request, set `GITHUB_TOKEN` and pass its URL. If you use GitHub's `gh` command,
you can borrow its token:

```console
$ export GITHUB_TOKEN="$(gh auth token)"
$ botwatch add --config watch.yaml github \
    https://github.com/octo-org/octo-repo/pull/26
added github:octo-org/octo-repo#26
```

For a Slack thread, set `SLACK_TOKEN`. [The Slack page](sources/slack.md) shows
how to create one, and where to find these two IDs:

```console
$ botwatch add --config watch.yaml slack C0123456789 --thread 1785600000.000200
added slack:C0123456789/1785600000.000200
```

This time, wait for as long as it takes, as an agent would:

```console
$ botwatch wait --config watch.yaml --state state.yaml --ack 1785600200042
```

It does one run after another, and exits once there's something to read. botwatch looks at
these sources less often than at a file, so an event can take a minute to show up.

## Next: connect your agent

So far, you've been the agent. [Connect your agent](agent-loop.md) puts Claude
Code, a script or your own program in that seat.
