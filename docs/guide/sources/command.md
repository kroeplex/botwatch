# Any command

If a command can check it, botwatch can wait for it: a deploy's version, a CI
run, a queue, a log, a permission you've asked for. botwatch runs the command, and
wakes your agent when it prints something new.

The [recipes](../recipes.md) have commands ready to copy. This page is for
writing your own.

![Three rows. In a text poll, the output is 2.4.1 twice and then 2.4.2, which is reported as changed. In a json poll, the ids are 1 and 2 until 3 appears, which is reported as new, and nothing is reported when 1 leaves. In a stream, one command keeps running and each record it prints is an event.](../../images/command-modes.svg)

| Your agent wants to hear | Watch it as |
| --- | --- |
| that an answer has changed | a poll of the whole output, the default |
| about each new item in a list | a poll with `--format json` |
| each line, as something prints it | a stream, with `--mode stream` |

The examples below need only botwatch and [`jq`](https://jqlang.org/). They poll
every two seconds so that you don't have to wait. The default is a minute.

## Hear when the output changes

Here a file stands in for a deploy's status, and changes after five seconds:

```console
$ echo 'deploying 2.4.1' > status.txt
$ botwatch add --config watch.yaml command deploy-status \
    --poll-interval 2s -- cat status.txt
added command:deploy-status
$ (sleep 5; echo 'healthy 2.4.1' > status.txt) &
$ botwatch --config watch.yaml --state state.yaml | jq .event
{
  "type": "command.changed",
  "id": "changed:1",
  "time": "2026-08-01T16:02:42.621Z",
  "output": "healthy 2.4.1"
}
```

Everything after `--` is the command. The event carries its whole output, so your
agent sees the new answer without running anything itself.

## Hear about new items in a list

With `--format json`, the command prints one JSON object per line, each with an
`id`. botwatch reports the records whose ids weren't in the last poll:

```console
$ echo '{"id": 1, "state": "done"}' > jobs.jsonl
$ botwatch add --config jobs.yaml command jobs --format json \
    --poll-interval 2s -- cat jobs.jsonl
added command:jobs
$ (sleep 5; echo '{"id": 2, "state": "failed"}' >> jobs.jsonl) &
$ botwatch --config jobs.yaml --state jobs-state.yaml | jq .event
{
  "type": "command.record",
  "id": "1:2",
  "time": "2026-08-01T16:02:52.798Z",
  "record": {
    "id": 2,
    "state": "failed"
  }
}
```

- Most APIs return one long array. `jq -c '.[]'` prints it a line at a time, as
  does `gh`'s own `--jq '.[]'`.
- If the id has another name, say which: `--id-field number`.
- A record that changes but keeps its id isn't reported. To hear about each new
  state, put the state in the id: `jq -c '.id = "\(.id) \(.state)"'`.
- A record that leaves the list is silent. If it comes back, it's new again.

`--include state=failed` reports only the records that match, and `--field` trims
what your agent has to read. See [`include`](../../config.md#include).

## Follow a stream

Polling misses what comes and goes between two polls. For a log or a feed of
events, let the command keep running and print a JSON line for each record.

A run ends every time your agent wakes, and the command ends with it. So that
nothing is lost in between, botwatch remembers the last record's id and hands it
to the next start as `BOTWATCH_CURSOR`. This script uses line numbers as ids:

```bash
#!/bin/sh
# Prints each line of a file as JSON, with its line number as the id.
seen=${BOTWATCH_CURSOR:-0}                   # the last line botwatch has had
if [ -n "$BOTWATCH_ONCE" ]; then follow=; else follow=-f; fi

tail -n "+$((seen + 1))" $follow "$1" |
  jq -Rc --unbuffered --argjson seen "$seen" \
    '{id: ($seen + input_line_number), line: .}'
```

Save it as `follow.sh`, and wait for an error:

```console
$ printf 'INFO started\nINFO ready\n' > app.log
$ botwatch add --config log.yaml command app-log --mode stream \
    --include 'line=.*ERROR.*' -- sh follow.sh app.log
added command:app-log
$ (sleep 5; echo 'ERROR checkout timed out' >> app.log) &
$ botwatch --config log.yaml --state log-state.yaml | jq .
{
  "seq": 1785600156616,
  "replay": false,
  "wake": true,
  "source": "command:app-log",
  "event": {
    "type": "command.record",
    "id": "3",
    "time": "2026-08-01T16:02:41.651Z",
    "record": {
      "id": 3,
      "line": "ERROR checkout timed out"
    }
  }
}
```

Now add a line while nothing is watching. The next run starts the script with
`BOTWATCH_CURSOR=3`, and it picks up at line 4:

```console
$ echo 'ERROR payment refused' >> app.log
$ botwatch --config log.yaml --state log-state.yaml --ack 1785600156616 |
    jq -c .event.record
{"id":4,"line":"ERROR payment refused"}
```

- **`BOTWATCH_ONCE`** is set when [`botwatch peek`](../../cli.md#peek) takes a quick
  look. It asks the command to print what's there and exit, rather than follow.
- **Before the first record** there's no cursor, so this script starts at the
  top of the file. To skip what's already there, give it a first cursor when you
  add it: `--start-after "$(wc -l < app.log)"`.
- **A command that only knows "from now on"** misses what happens between runs. If
  it can start from an id or a time, use the cursor for that.
- **If it exits**, botwatch starts it again, after a second at first and up to a
  minute if it keeps happening.

## Write a good check

### Print only what should wake your agent

Any difference in the output is news, so leave out whatever changes by itself:
times, ages, counters, and the order of things.

| Instead of | Print |
| --- | --- |
| `kubectl get pods`, with its ages | the one field you care about, with `-o jsonpath=…` |
| `gh run list`, with its elapsed times | the fields you choose, with `--json` and `--jq` |
| a number that wobbles, such as free space | a word for each side of a threshold: `ok` or `low` |
| a list in no fixed order | the same list through `sort` |

### Say what your agent already knows

The first poll is silent: it notes how things stand, and later polls are compared
with that. `--start-after` gives it something to compare with instead.

- `--start-after ok` reports the first poll if it says anything but `ok`.
- `--start-after ''` reports the first output, whatever it is.
- `--start-after '[]'` reports every record already in a json list.

### Let a failure fail

A poll counts only if the command exits with 0. That protects you: when the
network drops, the check fails, and nothing has "changed". Two habits undo it:

- **A pipe hides a failure.** In `curl … | jq …`, only `jq`'s exit status counts,
  and `jq` is happy with no input. Use `bash -o pipefail -c '…'`, and `curl -f` so
  that an error page is a failure too.
- **Some commands exit with 1 to say "no".** `grep` does, and `test`. Turn the
  answer into a word: `sh -c 'test -e done.txt && echo done || echo waiting'`.

### Keep it quick and harmless

A command runs as each run starts, and then a minute after it last finished.
That's up to 1,400 times a day, so it must only read. Set `--poll-interval` to
suit what you're asking, and mind its rate limits. A poll is stopped after 30
seconds, or whatever `--timeout` says.

### Mind the quotes

There's no shell between botwatch and your command, so `|`, `>`, `$HOME`, `~` and
`*` mean nothing by themselves. For those, run a shell: `sh -c '…'`, in single
quotes so that your own shell leaves it alone. If the quoting gets hard to read,
put it in a script. To see what was saved:

```console
$ botwatch add --config watch.yaml command backup -- \
    sh -c 'test -e done.txt && echo done || echo waiting'
added command:backup
$ botwatch show --config watch.yaml --json | jq -c '.sources[-1].config.argv'
["sh","-c","test -e done.txt && echo done || echo waiting"]
```

Never paste text from elsewhere, such as a branch name, into the `sh -c` string,
where it could run as code. Pass it after the string, as `"$1"`:

```bash
botwatch add --config watch.yaml command branch-head -- \
    bash -o pipefail -c 'git ls-remote origin "refs/heads/$1" | cut -f 1' \
    bash "$branch"
```

### Know where it runs

`add` remembers the directory you're in, and the command runs there. In a config
you write by hand, it's the config's own directory unless you set `cwd`.

The environment is that of each `botwatch` run, not of your terminal when you
added it. If a check works by hand but not under cron or systemd, look at `PATH`
first. `--env NAME=VALUE` adds a variable, but it's saved in the config in plain
text, so leave tokens in the environment.

## When a check fails

One failed poll only leaves a line on stderr. After three in a row, the run
prints a record with the reason:

```json
{
  "wake": false,
  "source": "command:deploy-status",
  "event": {
    "type": "botwatch.source_down",
    "error": "exit status 1: cat: status.txt: No such file or directory"
  }
}
```

That doesn't end the wait, since many failures pass, and botwatch keeps trying. If the
command still fails after half an hour, such as for a login that has expired, the run
prints the record again with `"wake": true`, which [wakes your
agent](../runs.md#when-a-source-breaks). Once the command works again, its output is
compared with the last good one, so a change in the meantime is still news. A command
that can't be started at all, such as a misspelled one, prints
`botwatch.source_failed`, which wakes your agent at once. It isn't tried again until the
next run.

Whoever can edit the config can run any program as you, so [guard it like a
script](../unattended.md#guard-the-config-like-a-script).

Every setting is in the [reference](../../config.md#command).
