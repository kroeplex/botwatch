# Command line

```console
$ botwatch [run] --config CONFIG [--state STATE] [--ack SEQ]
$ botwatch wait --config CONFIG --state STATE [--ack SEQ|last] \
    [--owner PID] [--replace] [--heartbeat DURATION [--heartbeat-by DURATION]]
$ botwatch peek --config CONFIG --state STATE \
    [--idle DURATION] [--timeout DURATION]
$ botwatch add --config CONFIG TYPE TARGET [OPTION]... [-- COMMAND [ARG]...]
$ botwatch defaults --config CONFIG TYPE [--reset] [OPTION]...
$ botwatch remove --config CONFIG KEY...
$ botwatch show --config CONFIG [--state STATE] [--json]
```

| Command | What it does |
| --- | --- |
| [`run`](#run) | Waits for events and prints them. The default, so `botwatch --config CONFIG` runs. |
| [`wait`](#wait) | Runs again and again, until there's something to read. |
| [`peek`](#peek) | Prints what a run would report, without consuming it. |
| [`add`](#add) | Watches a source, or changes the settings of one. |
| [`defaults`](#defaults) | Changes the settings that every source of a type falls back on. |
| [`remove`](#remove) | Stops watching sources. |
| [`show`](#show) | Checks the config, and lists the sources and where each is up to. |

`botwatch --version` prints the version. `-h` prints help, for botwatch or for
one command.

## Exit statuses

For every command but [`wait`](#wait-exit-statuses) and [`peek`](#peek-exit-statuses),
which have their own:

| Status | Meaning |
| --- | --- |
| 0 | It worked. For `run`, that includes a run in which nothing happened. |
| 2 | An error, with the reason on stderr: a bad command line, config or state file, a missing token, a file that can't be written, or stdout closed by its reader. For `run`, also a [state file](#files) that something else changed or holds locked. |
| 130 | `run` was stopped by SIGINT. |
| 143 | `run` was stopped by SIGTERM, such as by a newer run or wait on the same state file. |

Any other status means that botwatch crashed. It never leaves a file half
written.

## run

```console
$ botwatch [run] --config CONFIG [--state STATE] [--ack SEQ]
```

Writes the events you haven't acknowledged, then waits. When something happens,
it collects for a further [`linger`](config.md#top-level), and exits. If nothing
does, it exits after [`quiet_timeout`](config.md#top-level). A source that breaks
[ends the wait too](events.md#what-wakes-the-agent), when that's news. See
[Events and output](events.md) for what it writes.

| Option | Meaning |
| --- | --- |
| `--config CONFIG` | The [config](config.md): what to watch. Required. |
| `--state STATE` | The [state file](#files), which remembers where each source got to and which events aren't acknowledged. Created if it's missing. |
| `--ack SEQ` | Acknowledges every record up to and including this `seq`, so they aren't written again. Give the last one you handled. Needs `--state`. |

**Without `--state`,** every run starts each source afresh, from its
[`start_after`](config.md#start_after) or from now, so anything that happens
between runs is missed. No source's failure ends the wait, since a run can't tell
whether it's news. A [`pubsub`](config.md#pubsub) source refuses to run without it.

**A wrong `SEQ` never fails a run.** `0` acknowledges nothing, and an old `SEQ` has no
further effect. One that was never issued acknowledges nothing, with a warning.
With [`ack: exit`](config.md#top-level), you don't need it.

**With `--state`, a killed run loses nothing.** Each event is saved before it's
printed, and the next run prints it again.

**One run per state file.** Starting a run on a state file that another run or a
[wait](#wait) is using stops the older one, which exits 143 without a message. If it
hasn't stopped after 10 seconds, the new run exits 2.

**If stdout is closed,** the run exits 2 and acknowledges nothing. A reader that's
only slow doesn't hold up the watching.

## wait

```console
$ botwatch wait --config CONFIG --state STATE [--ack SEQ|last] \
    [--owner PID] [--replace] [--heartbeat DURATION [--heartbeat-by DURATION]]
```

Runs botwatch again and again, as [`run`](#run) does, until there's something for you to
read. Then it exits, having written what those runs would have. An agent can start it,
sleep until it exits, and never be woken for a quiet run.

| Option | Meaning |
| --- | --- |
| `--config CONFIG` | The [config](config.md): what to watch. Required. |
| `--state STATE` | The [state file](#files). Required. |
| `--ack SEQ` | Acknowledges every record up to and including this `seq`, as for a run. |
| `--ack last` | Acknowledges everything that the [same owner's](#the-owner) last wait wrote. |
| `--owner PID` | Says [whom the wait is for](#the-owner), if botwatch can't tell. |
| `--replace` | Takes over from another wait even if it has the same owner. |
| `--heartbeat DURATION` | Ends the wait after this long with nothing to read, such as `55m`. It then exits 124. |
| `--heartbeat-by DURATION` | Leaves the heartbeat out if it can't come before this long has passed, such as `1h`, since the computer slept. |
| `--check` | Doesn't wait. [Checks](#a-new-version) that a wait with the other options could start, and prints the version if so. |

**What ends it.** The first run that writes something for you to read. That's any record but
a failure with both `wake` and `replay` false, which is [no
news](events.md#what-wakes-the-agent). If nothing it writes has `wake` set, the run lasts
until its [`quiet_timeout`](config.md#top-level), and then the wait ends. That's so for a
replay that has woken you before, and for a `slack.threads_dropped`. Without a heartbeat,
nothing else ends it, so a wait can last for weeks.

**A heartbeat** wakes an agent that has nothing to read, mostly to [keep its prompt cache
warm](guide/fewer-wakes.md#keep-the-prompt-cache-warm). Both options count from the start of the
wait and go by the clock, so the time that a computer sleeps counts too. If it sleeps past
`--heartbeat`, the heartbeat comes within a second or two of waking. If it sleeps past
`--heartbeat-by`, none comes, and the wait goes on as if you had asked for none. If there's
something to read just as the heartbeat is due, the wait exits 0 instead.

**A source that stays broken is mentioned once.** When it's no news that a source is
broken, each run would say so again. A wait writes the first such record for each source
and type, and leaves out the rest.

**`quiet_timeout`** is how often a wait starts another run. That's when it tries failed
sources again, and [gets each token afresh](config.md#tokens). It goes by the clock, so
a computer that slept past it starts another run within a second or two of waking. Set
minutes, and longer than your slowest source takes to answer. Each run reads every source
afresh, which costs API calls, and one that ends before a source has answered never hears
from it.

**A change to the config takes effect within seconds.** The wait looks at the file every
second. Once two looks in a row have found the same change, it ends the run and starts the
next with the new config, unless the run has events, which it finishes first. If changes keep
coming, two count at once, and then one every 30 seconds.

**A change that takes a source away** counts only once that source has been gone from the
file for 30 seconds, since the next run forgets where it had got to. So a source that's
removed and soon added again keeps its place, and so does one that's missing while the file
is being written. The same goes for a Slack source that no longer has `follow_threads` or
`discover_threads`, and the threads it found. Whatever else has changed in the file counts
along with it.

**If the config is missing or can't be read,** or isn't one that a run would accept, and stays
so for 5 seconds, the wait exits 2.

### A new version

A wait moves to a new version by itself. After each run, it looks up its program again, by the
name or path that you started it by. If another file is there now, as after an upgrade, the
wait carries on as that one: the same process, with the same owner and what's left until the
heartbeat. So it takes up to one `quiet_timeout`, and wakes nobody.

**It tries the new version first,** on its own config and state file, with `--check`. If
that fails, or takes longer than 10 seconds, the wait carries on as it was, says why on stderr,
and tries again after each run. So a config that the new version refuses costs you nothing until
you've fixed it. And if you change the config to one that only the new version reads, the
wait moves rather than exit 2.

**Going back to an earlier version** works the same way. What the later one added to the state
file is ignored, so all you lose is what that was for. If you could miss events that way, the
earlier one refuses the file instead. It also refuses a setting in the config that it doesn't
know. The betas of 1.0 are stricter, and refuse anything new in the state file.

**To stay on one version,** start the wait by a path that no other version gets, such as
`~/botwatch-1.0.0/botwatch`. To move along, use a plain `botwatch`, or a link that you point at
the version to use.

**`--check`** is for you too, before you change versions by hand. It exits 0 if a wait with the
same options could start, and 2 with the reason if not: the config, a token that isn't set, or a
state file that can't be read. It changes nothing, runs no command, and calls no service, so
it can't tell whether a token works. A wait that's running isn't disturbed.

### The owner

The owner is the agent's process, which the wait's exit is meant to wake. botwatch finds
it by going up from its own parent, past shells, and past programs that only run another,
such as `env`, `make`, `sudo` or `timeout`. The first process that's neither is the owner,
such as `claude`, or your own program.

If that's something that runs people's shells or services, such as a terminal, `tmux`,
`sshd`, `cron`, `launchd` or `systemd`, no agent was found, and the wait has no owner.
`BOTWATCH_LOG=info` has a wait say whom it's for.

The owner decides three things:

| | The same owner | Another, or none |
| --- | --- | --- |
| **Another wait has the state file** | The new one exits 3, and the other goes on | The new one takes over, and the other exits 3 |
| **`--ack last`** | Acknowledges what the last wait wrote | Acknowledges nothing, and says so on stderr |
| **The owner ends** | The wait ends too, and exits 4 | |

**Give `--owner`** where that finds the wrong process, or none:

- In a script that loops around `botwatch wait`, give `--owner $$`, the script itself.
- In a program of your own that can be started by a service, give its process ID.
- If each wait is started by a helper that isn't a shell, such as `npx` or a Python
  script, give the agent's. In a command that the agent's own shell runs, `--owner $PPID`
  is whatever started that shell.
- In a terminal that botwatch doesn't know, such as one built into an editor. It's taken for
  an agent, so everything you start there has the same owner.

A wait that runs in a container or a sandbox can't see an agent outside it, and has no
owner. Acknowledge with a `seq` there. A process ID can be used again, so botwatch also
keeps when the process started.

### Wait exit statuses

| Status | Meaning |
| --- | --- |
| 0 | There's something to read. |
| 2 | An error, with the reason on stderr, as for a run. |
| 3 | Another wait has this state file: one with the same owner already did, or a newer one took over. |
| 4 | The wait's [owner](#the-owner) has ended. If that wasn't your agent, give `--owner`. One that has ended before the wait starts, or just as it [moves to a new version](#a-new-version), gives 2 instead. |
| 124 | It's the [heartbeat](#wait) that you asked for, and there's nothing to read, unless a source is down or still broken. |
| 130 | It was stopped by SIGINT. |
| 143 | It was stopped by SIGTERM, such as by a [run](#run) on the same state file. |

**Read what a wait wrote, whatever its exit status,** before you give `--ack last` again. One
that didn't exit 0 may have written something too. As a rule, `last` doesn't acknowledge that,
and the next wait writes it again. But a wait that's killed just as it ends can have got far
enough for `last` to go by it.

## peek

```console
$ botwatch peek --config CONFIG --state STATE \
    [--idle DURATION] [--timeout DURATION]
```

Looks once at every source and prints what a run would report, changing nothing
for the next run. A supervisor can use it to tell whether an agent that has
stopped running botwatch has something waiting. Run it as the agent's user, on the
agent's machine, with the agent's [environment](#environment).

| Option | Meaning |
| --- | --- |
| `--config CONFIG` | The agent's config. Required. |
| `--state STATE` | The agent's state file. Read, never saved. Required. Check the path: one that doesn't exist isn't an error, and looks like an agent with nothing waiting. |
| `--idle DURATION` | Exit 3 without looking if the state file was saved less than this long ago. A run saves it as it goes and as it ends, so a recent save means the agent is probably still busy with its last output. |
| `--timeout DURATION` | How long to look. `10s` by default. |

```console
$ botwatch peek --config watch.yaml --state state.yaml --idle 5m
{"replay":false,"wake":true,"source":"slack:C0123456789/1785600000.000200","event":{"type":"slack.message_posted","id":"1785600126.000400","time":"2026-08-01T16:02:06.000Z","conversation":"C0123456789","ts":"1785600126.000400","thread_ts":"1785600000.000200","user":"U0456ABC","bot_id":null,"username":null,"subtype":null,"text":"Hold off.","also_has":[]}}
$ echo $?
0
```

It stops at the first thing that would wake the agent: an unacknowledged event, or
else the first source with something new. A source it couldn't look at is reported
as [`botwatch.source_failed`](events.md#botwatchsource_failed),
[`botwatch.source_down`](events.md#botwatchsource_down) or
[`botwatch.source_unchecked`](events.md#botwatchsource_unchecked).

### Peek exit statuses

| Status | Meaning |
| --- | --- |
| 0 | Something would wake the agent. |
| 1 | It looked at every source, and nothing would. |
| 2 | An error, or another peek is using the state file. |
| 3 | The agent is busy: a run or a wait is using the state file, saved it within `--idle`, or started during the peek. |
| 4 | It found nothing, but couldn't look at every source. |
| 130 | It was stopped by SIGINT. SIGTERM gives 3, as it's how a run ends a peek. |

### What a peek touches

- **The agent's runs.** A peek never disturbs a run or a wait. One that starts during a
  peek ends it at once.
- **The state file.** Never saved, so every source stays where it was. Only
  [`STATE.github.json`](#files) is.
- **Pub/Sub.** Messages it pulls are handed back for the next run. Those that a
  run would drop, such as one that no `include` rule matches, are acknowledged.
- **Commands.** It runs each source's command once, as a run would, with
  `BOTWATCH_ONCE=1` set for a stream, and the commands that print
  [the tokens](config.md#tokens) its sources need.
- **Rate limits.** It uses the agent's tokens. A peek costs one call for each
  Slack conversation, one more for each watched or followed thread whose first
  message is older than the conversation's newest 200, and about 8 for each pull request. Only
  those for what has changed since the last run or peek count against GitHub's limit. With [a new
  token](config.md#tokens) each time, 7 of the 8 do.

It ignores any `delay`, writes no quiet reports, and doesn't use the
[doorbell](config.md#doorbell), so it can't see what only a doorbell shows, such
as an edit to an old message.

## add

```console
$ botwatch add --config CONFIG TYPE TARGET [OPTION]... [-- COMMAND [ARG]...]
```

Adds a source to the config, creating the file if needed, and prints `added`,
`updated` or `unchanged`, and the source's [key](config.md#top-level). The next
run starts watching it, and so does a [wait](#wait) that's under way. A run that's under
way doesn't.

If the source is already there, the options you give replace those settings, and
the rest stay as they are. A list, such as `--exclude`, is replaced whole. To
clear a setting, [remove](#remove) the source and add it again. Neither moves the
source's place in the state file, as long as no run starts between the two. A
[wait](#wait) that's under way starts one 30 seconds after the first, so do both in one go,
as `botwatch remove … && botwatch add …`.

Commands that change the config don't keep its comments. See
[When a command rewrites the file](config.md#when-a-command-rewrites-the-file).

### Shared options

| Option | For | Sets |
| --- | --- | --- |
| `--start-after POSITION` | every type | [`start_after`](config.md#start_after) |
| `--quiet-after DURATION` | every type | [`quiet_after`](config.md#quiet_after) |
| `--poll-interval DURATION` | all but `pubsub` and command streams | [`poll_interval`](config.md#poll_interval) |
| `--delay DURATION` | `file`, `git`, `pubsub`, `command` | [`delay`](config.md#delay) |
| `--include FIELD=PATTERN` | `file`, `pubsub`, command streams and json polls | [`include`](config.md#include) |
| `--field PATH` | the same | [`fields`](config.md#fields) |
| `--exclude RULE` | `slack`, `github` | [`exclude`](config.md#exclude) |

- **`--start-after`** should be the last thing you've *read* there. The time of
  your own last reply can be later than a message you haven't seen.
- **`--include`** can be repeated, and makes a single rule: every `FIELD` has to
  match. For more than one rule, or one with an [`unless`](config.md#unless), edit the
  config.
- **`--field`** can be repeated, once for each field to keep.
- **`--exclude`** can be repeated, once for each rule. A rule is a YAML mapping,
  such as `'{bot_id: B0123BOT}'` or
  `'{username: ci-bot, unless: {text: (?i)fail}}'`.

### add slack

```console
$ botwatch add --config watch.yaml slack C0123456789 --follow-threads
added slack:C0123456789
$ botwatch add --config watch.yaml slack C0123456789 --thread 1785600000.000200
added slack:C0123456789/1785600000.000200
```

`TARGET` is the conversation's ID, not a link. [Finding the
IDs](config.md#slack) says how to read it from one. The options set the keys of a
[`slack`](config.md#slack) source.

| Option | Sets |
| --- | --- |
| `--thread TS` | `thread_ts`, to watch one thread |
| `--follow-threads`, `--no-follow-threads` | [`follow_threads`](config.md#follow_threads), or takes it out |
| `--discover-threads`, `--no-discover-threads` | `discover_threads` |
| `--active-poll-interval DURATION` | `active_poll_interval` |
| `--active-window DURATION` | `active_window` |
| `--edit-window DURATION` | `edit_window` |

**`--follow-threads`** has the source follow threads with the defaults. If it does so already,
its settings for that stay. To change those, such as `quiet_after` or `limit`, edit the
config.

A source can't both follow threads and discover them. To move from one to the other, give two
options, such as `--follow-threads --no-discover-threads`. If [`defaults`](config.md#defaults)
turns discovery on, `--follow-threads` is enough by itself. After `--no-follow-threads`, the
source discovers threads again, unless you give `--no-discover-threads` too.

### add github

```console
$ botwatch add --config watch.yaml github octo-org/octo-repo#26 \
    --exclude '{user: octo-bot}'
added github:octo-org/octo-repo#26
```

`TARGET` is the pull request, as `octo-org/octo-repo#26` or its URL. It takes only
the [shared options](#shared-options). See [`github`](config.md#github).

### add file

```console
$ botwatch add --config watch.yaml file /home/me/agent/session.jsonl \
    --include type=assistant --include stop_reason=end_turn \
    --field uuid --field text --delay 60s
added file:/home/me/agent/session.jsonl
```

`TARGET` is the file's path. A relative one is made absolute, and the file needn't
exist yet. The options set the keys of a [`file`](config.md#file) source.

| Option | Sets |
| --- | --- |
| `--max-line BYTES` | `max_line` |

### add git

```console
$ botwatch add --config watch.yaml git src --ref main
added git:/home/me/src#refs/heads/main
```

`TARGET` is the repository's path. A relative one is made absolute. See
[`git`](config.md#git).

| Option | Sets |
| --- | --- |
| `--ref REF` | `ref`. Required, even to change a source that's already there. |

A short name, such as `main`, is looked up in the repository. For a ref that
doesn't exist yet, give the full name, such as `refs/heads/release`.

### add pubsub

```console
$ botwatch add --config watch.yaml pubsub projects/my-project/subscriptions/my-agent-alerts \
    --topic projects/my-project/topics/monitoring-alerts \
    --include data.incident.state=open
added pubsub:projects/my-project/subscriptions/my-agent-alerts
```

`TARGET` is the subscription's full name. The options set the keys of a
[`pubsub`](config.md#pubsub) source.

| Option | Sets |
| --- | --- |
| `--topic TOPIC` | `topic` |
| `--max-message BYTES` | `max_message` |

### add gcp_iam

```console
$ botwatch add --config watch.yaml gcp_iam buckets/my-bucket \
    --member user:alice@example.com --start-after '[]'
added gcp_iam:buckets/my-bucket#user:alice@example.com
```

`TARGET` is `projects/PROJECT_ID` or `buckets/BUCKET`. See
[`gcp_iam`](config.md#gcp_iam).

| Option | Sets |
| --- | --- |
| `--member PRINCIPAL` | `member` |

`--start-after` takes a YAML list of bindings, such as
`'[{role: roles/viewer, member: "user:alice@example.com", condition: null}]'`.

### add command

```console
$ botwatch add --config watch.yaml command deploy-status --poll-interval 5m -- \
    cat /home/me/deploy/status.txt
added command:deploy-status
$ botwatch add --config watch.yaml command ci-runs --format json --id-field databaseId \
    --include conclusion=failure -- \
    gh run list --json databaseId,conclusion --jq '.[]'
added command:ci-runs
```

`TARGET` is a name of your choice. The command goes last, after `--`, and is
required for a new source. The options set the keys of a
[`command`](config.md#command) source.

| Option | Sets |
| --- | --- |
| `-- COMMAND [ARG]...` | `argv`, and `cwd` too: see below |
| `--cwd DIR` | `cwd`. A relative path is made absolute. |
| `--mode poll\|stream` | `mode` |
| `--format text\|json` | `format` |
| `--id-field PATH` | `id_field` |
| `--env NAME=VALUE` | `env`. Repeat it for each variable. Together they replace the whole set. |
| `--timeout DURATION` | `timeout` |
| `--max-output BYTES` | `max_output` |
| `--max-line BYTES` | `max_line` |

Whenever you give a command, it's set to run in `--cwd`, or else in the directory
you're in now.

For a json poll, `--start-after` takes a JSON list of ids, such as `'["7301"]'` or
`'[]'`.

## defaults

```console
$ botwatch defaults --config watch.yaml slack \
    --exclude '{bot_id: B0123BOT}' --quiet-after 3d
updated defaults for slack
```

Changes the config's [`defaults`](config.md#defaults) for one type, creating the
file if needed, and prints `updated` or `unchanged`. The options you give replace
those defaults, and the rest stay as they are.

| Option | For |
| --- | --- |
| `--reset` | every type. Clears the type's defaults first, so on its own it removes them all. |
| `--quiet-after DURATION` | every type |
| `--poll-interval DURATION` | all but `pubsub` |
| `--delay DURATION` | `file`, `git`, `pubsub`, `command` |
| `--exclude RULE` | `slack`, `github` |
| `--discover-threads`, `--no-discover-threads` | `slack` |
| `--active-poll-interval DURATION` | `slack` |
| `--active-window DURATION` | `slack` |
| `--edit-window DURATION` | `slack` |
| `--max-message BYTES` | `pubsub` |
| `--timeout DURATION` | `command` |

## remove

```console
$ botwatch remove --config watch.yaml slack:C0123456789/1785600000.000200
removed slack:C0123456789/1785600000.000200
```

Removes the sources with these [keys](config.md#top-level) from the config. A key
that isn't there is noted on stderr, and the command still exits 0.

The next run forgets where the source had got to. A [wait](#wait) that's under way goes on
watching it for 30 seconds, and then starts that run. Events it has already reported
are still written until you acknowledge them.

After you remove a thread, a source on the same conversation with
[`discover_threads`](config.md#slack) reports any reply that comes after the last
one you were shown. A source with [`follow_threads`](config.md#follow_threads) goes on
watching the thread instead, until it's quiet.

## show

```console
$ botwatch show --config CONFIG [--state STATE] [--json]
```

Checks that the config loads, and lists its sources with the settings they run
with, [defaults](config.md#defaults) included. It contacts nothing, and doesn't run
the commands that print [tokens](config.md#tokens), so it can't tell whether a token
works.

| Option | Meaning |
| --- | --- |
| `--config CONFIG` | The config to check. Required. |
| `--state STATE` | Also show where each source is up to, and what's waiting to be acknowledged. |
| `--json` | Print one JSON object instead of the table. |

```console
$ botwatch show --config watch.yaml --state state.yaml
quiet_timeout 20m, linger 5s, ack explicit
defaults for slack: {"exclude": [{"bot_id": "B0123BOT"}], "quiet_after": "72h"}
  slack:C0123456789                    every 30s, 10s while active, edits within 15m, discovers threads  after 2026-08-01 16:02:03 UTC, 1 thread recorded, quiet since 2026-08-01 16:02:13 UTC
  slack:C0123456789/1785600000.000200  every 30s, 10s while active, edits within 15m, reported quiet after 72h  after 2026-08-01 16:00:00 UTC, quiet since 2026-08-01 16:02:01 UTC
1 event awaiting acknowledgement, the oldest seq 1785600121040: slack.message_posted from slack:C0123456789 at 2026-08-01 16:02:03 UTC
In state.yaml but no longer configured, dropped on the next run:
  github:octo-org/octo-repo#26
```

A thread that a source [follows](config.md#follow_threads) isn't in the config. With
`--state`, it's listed below that source, marked `followed`. It runs with that source's
settings:

```console
$ botwatch show --config watch.yaml --state state.yaml
quiet_timeout 20m, linger 5s, ack explicit
  slack:C0123456789                    every 30s, 10s while active, edits within 15m, follows threads  after 2026-08-01 16:02:03 UTC, quiet since 2026-08-01 16:02:13 UTC
  slack:C0123456789/1785600000.000200  followed  after 2026-08-01 16:02:01 UTC
no events awaiting acknowledgement
```

After the settings comes where the source is up to:

| Source | Such as |
| --- | --- |
| `slack`, `github` | `after 2026-08-01 16:02:03 UTC` |
| `file` | `at byte 1834` |
| `git` | `at ffd9a2786993` |
| `pubsub` | `from 2026-08-01 16:00:00 UTC, 3 seen lately` |
| `gcp_iam` | `knowing 2 bindings` |
| `command`, text poll | `knowing its output 87695fdac817, 1 change` |
| `command`, json poll | `knowing 3 ids` |
| `command`, stream | `after o-2` |
| any source that no run has saved | `starts from now on its next run`, or from its `start_after` |

### JSON output

`show --json` prints an object with these fields:

| Field | Meaning |
| --- | --- |
| `quiet_timeout`, `linger`, `ack` | The top-level settings. |
| `tokens` | The command that prints the token for `slack` and for `github`, or `null`. |
| `defaults` | Every type's defaults. One that isn't set is `null`, or `[]` for `exclude`. |
| `doorbell` | The doorbell's settings, or `null`. |
| `sources` | One object per source, below. |
| `followed` | One object per [followed thread](config.md#follow_threads), with its `key`, the key of the source that follows it (`followed_by`) and its `state`. Empty without `--state`. |
| `unconfigured_state` | The keys of sources that are in the state file but neither in the config nor followed. |
| `buffered` | How many events are waiting to be acknowledged: [the tray](guide/delivery.md). |
| `oldest_buffered` | The oldest of them, with its `seq`, `source` and `event`, and `replayed` once it has had its one [wake as a replay](events.md#what-wakes-the-agent). `null` if there are none. |

Each source has:

| Field | Meaning |
| --- | --- |
| `key` | Its key. |
| `config` | Its settings as it runs, so `exclude` starts with the type's default rules. Don't repeat those in `add --exclude`. A rule has only the fields it sets. |
| `state` | What the state file holds for it, or `null`. Its fields differ by type, and [the design](design.md) describes them. |
| `active` | When it last had events (`at`), and when it was last reported quiet (`reported`, left out until it is). `null` until a run has saved it. |

## Files

| File | What it is |
| --- | --- |
| `CONFIG` | [What to watch](config.md). Only `add`, `defaults` and `remove` write it. |
| `STATE` | Where each source got to, which are broken, the events not yet acknowledged, and what the last wait wrote for whom, in YAML. Only a run or a wait writes it. |
| `STATE.lock` | Marks the state file as in use, and by which process. Leave it there: it's meant to stay when nothing is running, and it's empty then. |
| `STATE.github.json` | What the GitHub sources last read, so that the next run asks GitHub only for what has changed. It holds text from pull requests, so only you can read it. You can delete it at any time: the next run then reads each pull request in full. |
| `STATE.0x` | A copy of a state file from botwatch 0.x, kept when a 1.0 run converts it. |

- **Give each agent its own state file.** Two runs can't share one, nor can two waits.
- **Don't edit it.** A run that finds its state file changed exits 2, and so does a wait.
- **It holds message text,** for the events you haven't acknowledged, so keep it
  as private as what you watch.
- **If you delete it,** what your agent hadn't acknowledged is gone, and every source
  starts again: from now, or from its [`start_after`](config.md#start_after), which
  brings back old events as if they were new. One that's empty or cut short is an error,
  since botwatch never leaves it like that.

Edits to the config are safe to make at the same time: `add`, `defaults` and
`remove` wait for each other. The design describes how a run
[saves](design.md#the-run), [locks](design.md#the-lock) and
[converts](design.md#migrating-from-0x) its state file.

## Environment

| Variable | Meaning |
| --- | --- |
| `SLACK_TOKEN` | The token that [`slack`](config.md#slack) sources read with. Required if there are any, unless [a command](config.md#tokens) prints it. |
| `GITHUB_TOKEN` | The token that [`github`](config.md#github) sources read with. Required if there are any, unless [a command](config.md#tokens) prints it. |
| `BOTWATCH_LOG` | How much to log on stderr: `error`, `warn` (the default), `info`, `debug` or `trace`. |

`run`, `wait` and `peek` need the tokens, and an empty one counts as unset. The other
commands don't. If the config names a command for a token, the variable is ignored.

A stream's command also gets `BOTWATCH_CURSOR`, and `BOTWATCH_ONCE` in a peek. See
[`command`](config.md#command).

### Google credentials

[`pubsub`](config.md#pubsub) and [`gcp_iam`](config.md#gcp_iam) sources and the
[doorbell](config.md#doorbell) use Google's Application Default Credentials. The
quickest way to get them is `gcloud auth application-default login`. botwatch
takes the first of these that it finds:

1. The file that `GOOGLE_APPLICATION_CREDENTIALS` names. If this is set, it looks
   nowhere else.
2. gcloud's `application_default_credentials.json`, in `CLOUDSDK_CONFIG` or
   `~/.config/gcloud`.
3. The metadata server, on Google Cloud. `GCE_METADATA_HOST` overrides its
   address.

A credentials file must have the type `authorized_user`, as gcloud writes, or
`service_account`. Others, such as `external_account`, aren't supported.

botwatch asks for the `pubsub` scope for Pub/Sub, and `cloud-platform` for
`gcp_iam`. Your permissions still limit what it can read.

## Test settings

These point botwatch at stand-ins for the APIs it calls, for testing.

> [!WARNING]
> botwatch sends your tokens and credentials wherever these point.

| Variable | Replaces |
| --- | --- |
| `BOTWATCH_SLACK_API_URL` | `https://slack.com/api/` |
| `BOTWATCH_GITHUB_API_URL` | `https://api.github.com/` |
| `BOTWATCH_PUBSUB_API_URL` | `https://pubsub.googleapis.com/v1/`, for `pubsub` sources and the doorbell |
| `BOTWATCH_RESOURCE_MANAGER_API_URL` | `https://cloudresourcemanager.googleapis.com/v3/`, for `gcp_iam` sources on projects |
| `BOTWATCH_STORAGE_API_URL` | `https://storage.googleapis.com/storage/v1/`, for `gcp_iam` sources on buckets |
| `BOTWATCH_RETRY_BACKOFF` | `1s`, the wait before the first retry of a Slack, GitHub or Google Cloud IAM call when the API is failing. Each later wait doubles, and the call gives up after the fifth retry. |

A URL can end with a slash or not. `run`, `wait` and `peek` read these, and an empty one
counts as unset.

**Stand-in Google credentials.** Point `GOOGLE_APPLICATION_CREDENTIALS` at a
service account key file with any RSA key and your own `token_uri`. botwatch signs
a request with the key, and gets its token there. A user's credentials file won't
do, since its token always comes from Google.
