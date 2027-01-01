# Troubleshooting

Find your symptom here, or run the [checkup](#a-three-command-checkup), which
finds most problems in a minute or two.

- **Too quiet:** [nothing ever wakes it](#nothing-ever-wakes-it),
  [a Slack thread reply never arrived](#a-reply-in-a-slack-thread-never-arrived),
  [it missed something](#it-missed-something),
  [events come late](#events-come-late)
- **Too noisy:** [it wakes on its own messages](#it-wakes-on-its-own-messages),
  [it wakes with no news](#it-wakes-but-theres-no-news),
  [the same event keeps coming back](#the-same-event-keeps-coming-back),
  [a busy channel wakes it too often](fewer-wakes.md#keep-the-exceptions)
- **It stopped, or exits immediately:** [exit status 2](#exit-status-2),
  [exit status 3](#exit-status-3-from-a-wait),
  [exit status 4](#exit-status-4-from-a-wait),
  [exit status 143](#exit-status-143-and-no-message)
- **It printed an error:** [`botwatch.source_failed`](#botwatchsource_failed),
  [`botwatch.source_down`](#botwatchsource_down),
  [`WARN` lines](#warn-lines-on-stderr),
  [`HTTP 429`](#http-429-ratelimited)
- **Something else:**
  [a command never fires, or always does](#a-command-source-never-fires-or-fires-every-time),
  [the doorbell](#the-doorbell-is-down-or-silent),
  [the laptop slept](unattended.md#laptops-that-sleep),
  [an 0.x config is refused](install.md#coming-from-0x)

## A three-command checkup

Steps 2 and 3 need your agent's tokens. If the config [says how to get
them](install.md#tokens), there's nothing to do. Otherwise, load them into your terminal
first.

**1. Does the config load, and has each source started?**

```console
$ botwatch show --config watch.yaml --state state.yaml
quiet_timeout 55m, linger 5s, ack explicit
  slack:C0123456789             every 30s, 10s while active, edits within 15m  after 2026-08-01 16:02:03 UTC, quiet since 2026-08-01 16:02:03 UTC
  slack:C0PRIVATE01             every 30s, 10s while active, edits within 15m  starts from now on its next run, quiet since 2026-08-01 16:02:03 UTC
  github:octo-org/octo-repo#26  every 1m  after 2026-08-01 16:02:03 UTC, quiet since 2026-08-01 16:02:03 UTC
no events awaiting acknowledgement
```

The end of each source's line says how far it has got. Everything up to its
`after` time has been dealt with. If a run has already been and gone, and a source
still says `starts from now on its next run`, that run couldn't read it.

**2. Can botwatch read every source?**

```console
$ botwatch peek --config watch.yaml --state state.yaml
ERROR source slack:C0PRIVATE01 failed: conversations.history: not_in_channel
{"replay":false,"wake":false,"source":"slack:C0PRIVATE01","event":{"type":"botwatch.source_failed","id":"730495f5070f4940aa88a7e6351560d8","time":"2026-08-01T16:02:06.251Z","error":"conversations.history: not_in_channel"}}
$ echo $?
4
```

`peek` looks once at each source, and changes nothing for the next run. Its exit
status is the answer:

| Status | What it tells you |
| --- | --- |
| 0 | Something is waiting for your agent, and no run is there to deliver it. Look at your loop. `peek` stopped there, so it may not have tried every source. |
| 1 | It read every source, and there's nothing new. You also get this if `--state` names the wrong file. |
| 3 | A run is waiting right now. That doesn't tell you whether it can read every source, so stop it and peek again. |
| 4 | It couldn't read a source. [The error](#botwatchsource_failed) says why. |

**3. Does a new event arrive?** Make a copy of the config with a short timeout,
and run it without `--state`, so that it doesn't disturb your agent:

```console
$ (echo 'quiet_timeout: 2m'; grep -v '^quiet_timeout' watch.yaml) > check.yaml
$ botwatch --config check.yaml
```

While it waits, post a message or comment somewhere it watches. If the event is
printed here but never reaches your agent, the trouble is in
[your loop](agent-loop.md). Take any Pub/Sub source and the `doorbell` out of the
copy first. The source can't run without `--state`, and the doorbell would take some
of your agent's rings.

## Nothing ever wakes it

Check these in order:

1. **Is a run waiting?** `peek` exits 3 if so. If not, your loop has stopped, and
   its last [exit status](#exit-status-2) should say why.
2. **Is it running the config you think?** `botwatch wait` picks up each change by itself.
   A plain run reads its config once, so [start a new
   one](watch-set.md#when-a-change-takes-effect).
3. **Has the source failed?** That's printed as `botwatch.source_failed`, which wakes
   the agent [only the first time](runs.md#when-a-source-breaks), and never in a run
   without `--state`. A Slack bot that isn't in the channel is
   [the usual reason](#botwatchsource_failed).
4. **Is it watching the right thing?** Compare the keys in `show` with
   [the ID in a message's link](../config.md#slack). A file or git ref that
   doesn't exist isn't an error, since it may appear later. In `show`, a mistyped
   path stays `at byte 0`, and a mistyped ref stays `waiting for the ref`.
5. **Are there any sources?** A config without them waits for nothing, silently. `show`
   says `no sources`.
6. **Is it a thread reply?** [Those need their own source.](#a-reply-in-a-slack-thread-never-arrived)
7. **Does a rule drop it?** `show --json` lists each source's `exclude` rules,
   defaults included. [Try them on the past.](fewer-wakes.md#try-a-rule-on-the-past)
8. **Did it happen before the first run?** A new source starts from now. Give it
   a [`start_after`](watch-set.md#tell-a-new-source-where-to-start).

## It wakes on its own messages

Your agent posts where it's watching, and hears itself. Skip its messages in
every Slack source at once:

```console
$ botwatch defaults --config watch.yaml slack --exclude '{bot_id: B0123BOT}'
updated defaults for slack
```

The ID to use is the `bot_id` of the message that woke it. For GitHub, use its login:
`defaults github --exclude '{user: octo-agent}'`. The command replaces any default
`exclude` rules you had, so repeat those with an `--exclude` each.

Two cases need more than that:

- **A reply in a thread it doesn't watch** still wakes it if the channel has
  `discover_threads`, whose reports ignore `exclude`. Have it
  [add the thread](watch-set.md#choose-which-threads-to-join) before it answers there, or
  use [`follow_threads`](watch-set.md#let-threads-come-and-go) instead, which does skip
  its messages.
- **It shares its account,** with [you](sources/slack.md#dont-wake-yourself) or with
  [another agent](many-agents.md#agents-that-post-through-one-bot-account). Then it
  has to mark its messages.

## It wakes, but there's no news

**It printed nothing.** Your agent runs plain `botwatch`, which gives up after its
`quiet_timeout`. Have it run [`botwatch
wait`](agent-loop.md#the-command-that-waits), which doesn't.

**Every line has `"wake":false`.** Look at the `replay`. If that's `true`, it's something
you haven't acknowledged, which comes again at each `quiet_timeout`: [acknowledge
it](delivery.md#acknowledge-what-youve-handled). If every line has both `false`, your agent
runs plain `botwatch`, and a source can't be read, which [the agent already knows
of](runs.md#when-a-source-breaks) and someone has yet to fix. `botwatch wait` doesn't wake
it for that.

**It's news, but not worth a wake.** See
[Keeping wakes few and useful](fewer-wakes.md).

## The same event keeps coming back

Look at the line's `replay` and `id`:

- **`"replay":true`:** it hasn't been acknowledged. Pass the `seq` of the *last*
  line you handled as `--ack` on the next run. An older number clears only what
  came up to it, and doesn't warn you. See
  [why you see an event twice](delivery.md#why-you-see-the-same-event-twice).
- **`"replay":false`, with an `id` you've seen:** the run didn't remember the last
  one. It had no `--state`, or the state file was deleted, and the source has a
  `start_after`, so it starts there every time.
- **A new `id`, but the same text:** someone edited the message. That's a
  [`slack.message_edited`](../events.md#slackmessage_edited).

If stderr says `--ack 5 was never issued, so it acknowledges nothing`, the number
came from another state file, or isn't a `seq`.

If it says `--ack last acknowledges nothing`, it goes on to say why:

- `no wait has had anything to read yet`\
  That's normal for the first wait on a state file.
- `the last wait with something to read was for claude (process 4242), and this one is for …`\
  That's normal after a restart, once. If you see it at every wait, each one has another
  [owner](../cli.md#the-owner), such as a helper that starts it. Name your agent's process
  with `--owner`.
- `no agent was found that this wait is for; …`\
  Your agent runs as a service or straight from a terminal, and botwatch won't guess. Name
  its process with `--owner`: in a shell script, that's `--owner $$`.

## A reply in a Slack thread never arrived

A source on a Slack channel reports its top level only, unless it has
[`follow_threads`](watch-set.md#let-threads-come-and-go), which gets you the replies from
now on. For those you've missed, watch the thread itself, from its first message:

```console
$ botwatch add --config watch.yaml slack C0123456789 \
    --thread 1785600000.000200 --start-after 1785600000.000200
added slack:C0123456789/1785600000.000200
```

Your agent's wait then prints the replies you've missed.

**It has `follow_threads`, and a reply in an old thread was still missed?** A reply starts
following only a thread whose first message is among the channel's newest 200, unless you
have a [doorbell](sources/slack.md#the-doorbell). So an older thread that has been
[dropped](../config.md#follow_threads), for being quiet or to make room, doesn't come
back. Add it as above, which works at any age, and consider a longer `quiet_after`. The
same goes for `discover_threads`.

## Exit status 2

Something is wrong that waiting won't fix, and stderr says what. A loop that
ignores the exit status will start botwatch over and over, so have it stop on 2.

Each message starts with `botwatch:`, and those about the config with
`bad config watch.yaml:`.

- `set SLACK_TOKEN`\
  The variable is unset or empty where botwatch runs. Cron jobs and services
  don't read your shell's profile. Set it there, or name [a command that prints the
  token](install.md#tokens) in the config.
- `tokens.github is the command to run, as a list of strings: …`\
  Write each part of the command on its own, as in `[gh, auth, token]`, with quotes around
  a number. If you put the token itself there, take it out: the config needs the command
  that prints it.
- `tokens.gitlab: a token command is for one of github, slack`\
  Only those two have one.
- ``unknown field `channel`, expected one of `conversation`, …``\
  A key is misspelled, or belongs to another type of source.
- ``invalid type: floating point `1785600000.0002`, expected a string``\
  Quote the `thread_ts` or `start_after`: `'1785600000.000200'`.
- ``invalid type: integer `300`, expected a string``\
  A duration needs a unit: `300s` or `5m`.
- `not a duration such as 5s or 55m: "1h30m"`\
  Use one unit: `90m`.
- `invalid type: string "yes", expected a boolean`\
  Write `true` or `false`.
- `lookarounds aren't supported, …`\
  [Patterns](../config.md#patterns) have no `(?!…)` or `(?<=…)`. For "everything
  except", give the rule an [`unless`](fewer-wakes.md#keep-the-exceptions).
- ``in the `unless` of {"username":"ci-bot","unless":"failed"}: …``\
  An [`unless`](../config.md#unless) takes fields, as the rule does:
  `unless: {text: (?i)fail}`.
- ``in {"username":null,"unless":{…}}: `username` needs a value``\
  Fill it in, or take it out. Left empty beside an `unless`, it would change what the
  rule skips.
- `not a conversation ID such as C0123456789: #general`\
  Use the ID, not the name or a link.
- `not an absolute path: ~/a.jsonl`\
  Write the path out from `/`.
- `did not find expected '-' indicator at line 3 column 4, …`\
  The YAML is indented wrongly there.
- `sources watched twice: slack:C0123456789`\
  Merge the two entries. If they need different rules, use [a config and state file
  for each](many-agents.md).
- `--ack needs --state, …`\
  Pass `--state` on every run.
- `a Pub/Sub source needs --state: …`\
  Likewise.
- `cannot write a state file in /home/me/agent`\
  The directory is missing, or botwatch can't write to it.
- `bad state file state.yaml: …`\
  It's empty, damaged, unreadable, or from a newer botwatch. Restore a copy if you have
  one. Deleting it has [a price](../cli.md#files).
- `state.yaml has changed since this run last read or wrote it: …`\
  Something edited, restored or synced the file during a run. Leave it to
  botwatch.
- `another run still holds state.yaml.lock after 10s`\
  [Two loops](#exit-status-143-and-no-message) are fighting over it, or a run
  is stuck.
- `bad config watch.yaml: no answer from its disk after 5s`\
  Reading the config hangs, as on a network drive that has gone away. Wait again once it's
  back.
- `--owner 4242: no such process`\
  Give the process ID of an agent that's running.
- `cannot write the output: Broken pipe`\
  Whatever read the output left early, as `head -n 1` does. Read all of it.

**To clear a stuck run,** such as one suspended with Ctrl-Z, look in the lock file.
Its first line names the host and process ID that hold it:

```console
$ cat state.yaml.lock
laptop 4242
$ kill -CONT 4242
```

A run that was only suspended then stops by itself, because it's been asked to.
If it's still there, use `kill -9 4242`. Nothing is lost.

## Exit status 3, from a wait

Another wait has the state file. Nothing is lost, and stderr says which of the two it is:

- **`another wait has taken over`:** another agent, or a new session of the same one, has
  started a wait on this state file. If you still need both, give each [its own state
  file](many-agents.md).
- **Your agent is waiting already,** and that wait goes on. If the agent isn't woken when it
  ends, whatever started it has let go of it, as when a command puts it in the background
  with `&`. Start one that takes over, with `--replace`, and let it run as the command
  itself.

If your agent can't have started two, botwatch may have [taken two agents for
one](../cli.md#the-owner). Tell them apart with `--owner`.

## Exit status 4, from a wait

`stopped waiting, as claude (process 4242), which this wait was for, has ended; …`

A wait ends with [the process it's for](../cli.md#the-owner), so that none is left behind
for nobody. If you stopped that agent, nothing is wrong. If your agent is still there, have
it wait again: it may go on in a new process, as after an update.

If each wait ends that way, the message names something else than your agent, such as a
helper that starts each command and then exits. Name the agent with
[`--owner`](../cli.md#the-owner).

## A wait that doesn't move to a new version

`not moving to the new version at /home/me/.local/bin/botwatch, which can't take over: …`

A wait [tries a new version](../cli.md#a-new-version) before it goes on as that one, and this
one failed. The rest of the message says why. If that's your config, fix it, and the wait moves
after its next run. `unexpected argument '--check'` means that the program there is an older
version, from before waits could move. `its version is 2, which this botwatch doesn't read`
means that it's an older one too, and could lose events if it went on from what a newer one has
saved.

The wait goes on with the version it has, so no events are lost meanwhile. To see what the new
one says, run it yourself, with the wait's own config and state file:

```bash
botwatch wait --config watch.yaml --state state.yaml --check
```

If there's no message and the wait still doesn't move:

- **Its run may not have ended yet.** That takes up to one `quiet_timeout`.
- **It may be too old to move.** A wait that was started with 1.0.0-beta.9 or earlier keeps its
  version until it ends.
- **It may have been started by a path** that still leads to the old version.

## Exit status 143, and no message

A plain run took over the state file, or something else ended this one with
`kill`. Nothing is lost. If you started another run, that's how it should be:
leave the newer one waiting. If not, wait again.

If it happens again and again, two loops share one state file. One gets 143, and
the other may get `another run still holds state.yaml.lock after 10s`.
`state.yaml.lock` names the process of the one that's waiting now. Stop one of them, or
give each agent [its own state file](many-agents.md).

## `botwatch.source_failed`

One source can't be watched. That [wakes the agent once](runs.md#when-a-source-breaks).
The rest carry on, and the next run tries it again. Once it's fixed, a source that
worked before picks up where it left off, with whatever happened in between. But if the fix
changes what it watches or runs, such as a command's `argv` or `cwd`, it starts afresh, so
check for yourself what happened meanwhile. To see at once whether a fix worked, [use
`peek`](runs.md#check-a-fix-with-peek). The `error` says why it failed:

- `conversations.history: not_in_channel`\
  Invite the app to the Slack channel.
- `conversations.history: channel_not_found`\
  The ID is wrong, or it's a private channel that the app isn't in.
- `conversations.history: missing_scope`\
  Give the token [the scope for that kind of
  conversation](../config.md#slack).
- `conversations.history: invalid_auth`\
  `SLACK_TOKEN` isn't a valid token. If [a command prints it](install.md#tokens), the
  newest one it has isn't either. `token_expired` and `token_revoked` are likewise.
- `conversations.replies: thread_not_found`\
  The `thread_ts` isn't the `ts` of a thread's first message in that
  conversation.
- `…: HTTP 404: Not Found`\
  There's no such pull request, or `GITHUB_TOKEN` can't see the repository.
  GitHub gives the same answer for both.
- `…: HTTP 401: Bad credentials`\
  `GITHUB_TOKEN` is wrong, expired or revoked. If a command prints the token, it had no
  better one: it printed the same token again, or another that GitHub refused. `gh auth
  token` does that while `GITHUB_TOKEN` or `GH_TOKEN` is set, since it prints that one.
- `tokens.github: cannot start ghh: No such file or directory`\
  The [token command](../config.md#tokens) isn't on botwatch's `PATH`, or is misspelled.
  Try its full path.
- `tokens.github: cannot start the command: No such file or directory`\
  The same, for a command of a single word. botwatch doesn't name it, in case it's the
  token itself. If it is, take it out: the config needs the command that prints it.
- `…: HTTP 403: …`, on a pull request\
  The token lacks a permission, or is a fine-grained one, which can't read checks.
  [Use another kind](sources/github.md#get-a-token).
- `not a regular file: /home/me/logs`\
  The path is a directory. Name one file.
- `…: fatal: not a git repository …`\
  Point `repo` at the top of a working tree, or at its git directory.
- `cannot start gitt: No such file or directory`\
  The program isn't on botwatch's `PATH`, or is misspelled. Try its full path.
- `cannot start git: cannot enter its directory /home/me/fix-login: No such file or directory`\
  The source's [`cwd`](../config.md#command) is gone, such as a git worktree that you've
  deleted. `botwatch add command` saves the directory that you run it in. If the command needs
  nothing from there, make the directory again, and the source keeps its place. Otherwise, add
  the source again from a directory that stays, or with `--cwd`.
- `… does not exist, and no topic is given to create it on`\
  Create the Pub/Sub subscription, or set its [`topic`](../config.md#pubsub).
- `buckets/my-bucket: HTTP 403: …`\
  Your Google account can't read [the IAM policy](../config.md#gcp_iam).

## `botwatch.source_down`

The source can't be read for the moment. botwatch keeps trying, and catches up
once it can, so there's usually nothing to do. If the outage lasts 30 minutes, it's
printed again, with `"wake":true`, and [wakes the agent](runs.md#when-a-source-breaks).
Then look at the service's status page. Nothing reports an outage's end.

If the error is `error sending request for url`, look at your own network first. [While
the computer is offline](runs.md#while-the-computer-is-offline), the 30 minutes don't
count, so the agent isn't woken for that.

For Slack or GitHub, the service is failing, as in `HTTP 503, after 5 retries`, or the
[command that prints its token](../config.md#tokens) is. The error then starts with the
command's place in the config and its name, or `the command` if it's a single word:

- `tokens.github: gh: exit status 1: no oauth token found for github.com`\
  The end is the last line that the command wrote to stderr. Run the command yourself, as
  the same user and in the config's directory.
- `tokens.slack: cat: printed no token`\
  It exited normally, and printed nothing.
- `tokens.slack: cat: printed more than one line, not just a token`\
  Have it print the token alone. A file of `export SLACK_TOKEN=…` lines isn't one.
- `tokens.slack: cat: printed a space or another character that can't be in a token`\
  Likewise. botwatch doesn't show what it printed, in case that's a token after all.
- `tokens.github: gh: still running after 30s`\
  It may be waiting for an answer, such as a password, that nobody is there to give.

For a command source, your own command has failed three times in a row:

- `exit status 3: no such deploy`\
  Fix the command. If its status is the thing you want to know, print it and
  exit 0.
- `still running after 30s`\
  Make it faster, or raise its [`timeout`](../config.md#command).
- `printed more than 65536 bytes`\
  Print less, or raise `max_output`.

## It missed something

- **Could it read the source?** While one fails, the others carry on.
  [`peek`](#a-three-command-checkup) says which. Once
  it's fixed, the next run prints what you missed, unless it never managed to read that
  source before.
- **Was it printed?** If the source's `after` time in `show` is later than the
  event, botwatch has already dealt with it. It was printed, or a rule dropped
  it. [Saved output](fewer-wakes.md#see-what-woke-you) settles which. If it was printed and
  your agent never read it, the agent [acknowledged it too
  soon](delivery.md#acknowledge-what-youve-handled).
- **Does every run have the same `--state`?** Without it, each run starts from
  now, and misses what happened while the agent was working.
- **Was the source new?** It starts from the first run that could read it, or from its
  [`start_after`](watch-set.md#tell-a-new-source-where-to-start). Once it has been read,
  changing that does nothing. To see what came before, use [a scratch
  config](fewer-wakes.md#try-a-rule-on-the-past).
- **Can the source show it at all?** Some things
  [slip past](delivery.md#lost-events-what-can-still-slip-past), such as an edit
  made more than 15 minutes after a Slack message.

## Events come late

botwatch polls, so a message or a comment can take a minute or so to arrive.
[Timing](runs.md#how-soon-you-hear-about-something) says how long for each source,
and `poll_interval` changes it. For Slack, a
[doorbell](sources/slack.md#the-doorbell) cuts it to seconds.

If it's later than that, look for a `delay` on the source, for
[rate limiting](#http-429-ratelimited) on stderr, and at how long your agent
takes. Whatever happens while it works waits for its next run.

## `WARN` lines on stderr

```text
 WARN source{key=slack:C0123456789}: slack.com /api/conversations.history: HTTP 503; retrying in 1.0s
```

This is botwatch's log, and a retry needs nothing from you. Keep it out of what
the agent reads. If you merge it into the output with `2>&1`, `jq` stops with a
`parse error`. Send it to a file instead, with `2>> botwatch.log`.

One kind is worth reading: `skipped a line`, or `skipped the line at byte 0`. Your
file or command printed something that isn't a JSON object, or that has no id.

## `HTTP 429: ratelimited`

```text
 WARN source{key=slack:C0123456789}: slack.com /api/conversations.history: HTTP 429: ratelimited; retrying in 30.0s
```

Slack asked for fewer calls. botwatch waits as long as it's told to, so nothing is
lost, but events come late. Slack counts calls across everything that uses the
same app, so many agents can add up. [Slack's rate
limit](sources/slack.md#how-often-it-polls-and-slacks-rate-limit) says what to try.

## A command source never fires, or fires every time

**Never.** A polled command is reported when its output *changes*, so the first
output is only the starting point. For a streamed command, suspect buffering:
many programs hold back their output when it goes to a pipe. Use `python3 -u`,
`grep --line-buffered` or `jq --unbuffered`.

**Every time.** Something in the output differs on each run, such as a time, or
the order of a list. Run it twice to see:

```console
$ diff <(./check.sh) <(sleep 1; ./check.sh)
2c2
< checked at 16:02:03
---
> checked at 16:02:04
```

Print only the part you care about, and sort it. See
[Any command](sources/command.md).

## The doorbell is down, or silent

**Down:** the output has a `botwatch.doorbell_failed`, with the reason. Slack
sources go back to polling at their usual pace, so nothing is lost. `HTTP 403`
means that a [permission](../config.md#doorbell) is missing, and `credentials:`
that botwatch found no [Google credentials](../cli.md#google-credentials).

**Silent:** Slack messages arrive, but up to five minutes late, and stderr says:

```text
 WARN source{key=slack:C0123456789}: slack:C0123456789: no doorbell announced 1785600126.000400
```

The doorbell is connected, but nobody rang it. Either its publisher has stopped,
or the Slack app isn't in that conversation, or another agent uses the same
subscription and took the ring.
