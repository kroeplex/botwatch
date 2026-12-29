# Many agents at once

Several agents can share a computer, a Slack workspace and a few repositories
without waking each other for nothing or answering twice. This page shows what to
keep separate, how agents on one bot account tell their messages apart, and how to
spot one that's stuck.

## One config and one state file each

Give each agent a directory of its own:

```text
/home/me/agents/
├── helper/
│   ├── watch.yaml     what it watches
│   └── state.yaml     its place
└── reviewer/
    ├── watch.yaml
    └── state.yaml
```

**Never share a state file.** Only one wait can hold it, and a new agent's
[takes over](delivery.md#one-run-at-a-time), so two agents would keep
stopping each other's. They'd lose events too: each would acknowledge what
the other hasn't handled, and each run forgets the position of any source that
isn't in its own config.

Keep the configs separate as well, since each holds rules that suit one agent.

## Agents that post through one bot account

An agent has to skip its own messages, or every reply it sends wakes it again. But
if your agents share a bot account, skipping the account hides every agent's messages
from the others.

Have each agent start its messages with its name, such as `[helper]`, and skip
only its own:

```yaml
defaults:
  slack:
    exclude:
      - {bot_id: B0123BOT, text: '^\[helper\]'}    # my own messages
      - {bot_id: B0123BOT, unless: {text: '^\['}}  # whatever has no such name
```

The second rule is for an account that other tools post through too. It skips every
message that doesn't start with `[`. With both, `helper` hears this much:

| Posted by | Message | `helper` |
| --- | --- | --- |
| the bot account | `[helper] Fixed in #26.` | skips it |
| the bot account | `[reviewer] Can you check #26?` | hears it |
| the bot account | `Nightly report: all green.` | skips it |
| a person | `[helper] was right about #26` | hears it, since the rules name the account |

Rules see the raw text, so a name in bold starts with `*[helper]*`, and the second rule
would hide it from every other agent without a trace. Print a real message with
botwatch before you write a rule for it.

The same rules work under `github`, with the account's login as `user`. There, the
second one also skips the account's pushes, unless the commit message starts with
`[`. Neither can skip a merge, or a review without a word, such as a bare approval,
since those have no text to hold a name. To skip such reviews as well, whichever agent
gave them, add `{user: octo-agent, type: github.review_submitted, text: '^$'}`.

## Stop two agents answering each other forever

![Two timelines of messages between helper and reviewer. When both answer every message, "Done" gets "Thanks", which gets "Any time", which gets "Cheers", and each message wakes the other agent without end. When they answer only requests, helper asks for a check, reviewer replies "Approved", and helper reads it and goes back to waiting.](../images/ping-pong.svg)

A filter alone can't prevent this, because the agents need to hear each other.
What ends it is a rule about when to answer. Put one in every agent's
instructions:

```text
Other agents sign their messages with a name, like [reviewer]. Reply to one only
if it asks you for something. Never reply to an answer, a thank-you or a status
update. If your own message needs no reply, start it with "[helper] fyi:".
```

The `fyi:` mark lets the sender decide, and then a filter does help. This one lets
every agent sleep through such messages:

```yaml
defaults:
  slack:
    exclude:
      - {bot_id: B0123BOT, text: '^\[[^\]]+\] fyi:'}
```

Agents that message each other where no person is reading need a hard stop as well.
Have their sending script refuse to post after a set number of messages an hour, until a
person has looked.

## Give each conversation one owner

Two agents that hear the same question will both answer it. Decide in advance who
has what, such as an agent per repository or per Slack channel.

**In a shared Slack channel,** each agent can
[follow the threads](watch-set.md#let-threads-come-and-go) that are its own. If agents
start the threads they work in, have each leave the others' threads alone, by the mark on
the first message:

```yaml
sources:
  - type: slack
    conversation: C0123456789
    follow_threads:
      exclude:
        - {bot_id: B0123BOT, text: '^\[reviewer\]'}  # reviewer's threads
```

**If people start the threads,** let one agent watch the channel, with
[`discover_threads`](watch-set.md#choose-which-threads-to-join), and hand each thread to
another. It should pass on the event's `since` too. The other agent adds the thread
with that as its `--start-after`, or it misses what was said before it got there. The
first agent goes on hearing of new replies there, so have it note which threads it has
handed over, and ignore those.

This lists the sources that more than one agent watches:

```bash
for config in /home/me/agents/*/watch.yaml; do
  botwatch show --config "$config" --json | jq -r '.sources[].key'
done | sort | uniq -d
```

```text
github:octo-org/octo-repo#26
```

An overlap can be right, such as a shared inbox, or an author and a reviewer on one
pull request. Then say in both agents' instructions who answers what.

## Share Slack's rate limit

Slack counts calls per app, so agents that use one token share [its
limit](sources/slack.md#how-often-it-polls-and-slacks-rate-limit). Eight agents in one
active channel use nearly all of it. botwatch waits when Slack tells it to, and loses
nothing, but your agents hear about things late. To spend less:

- Give each Slack channel one owner. An agent's threads in a channel share its
  calls, but two agents share nothing.
- Raise `poll_interval` and `active_poll_interval` where a minute's wait is fine.
- Set up [a doorbell](sources/slack.md#the-doorbell), with a subscription for each
  agent.

## Watch another agent, or hand it work

Files connect agents on one computer without Slack. One agent can [follow another's
transcript](sources/file.md), or wake to an
[inbox](sources/file.md#make-your-own-inbox) that the others append to. One inbox is
enough for all of them, if each message says who it's `to`:

```console
$ botwatch add --config watch.yaml file /home/me/agents/inbox.jsonl \
    --include to=reviewer --start-after 0
added file:/home/me/agents/inbox.jsonl
```

A message `to` a name that no agent uses reaches nobody, and nothing warns you, so have
the script that sends it check the name.

**Across computers,** give each computer a log that only it writes, number the messages
in it, and copy the logs around with whatever you have, such as a shared git repository.
Watch each copy with a command, because a file source would read a replaced file from the
top again:

```console
$ botwatch add --config watch.yaml command from-laptop \
    --format json --id-field n --include to=reviewer --start-after '[]' \
    --max-output 1048576 -- tail -n 200 /home/me/shared/laptop.jsonl
added command:from-laptop
```

## Is that agent stuck?

An agent that has crashed can't tell you so. `botwatch peek` checks from outside. It
looks once at everything the agent watches, and its exit status says whether
something is waiting that nobody has read. The agent's next run still gets it all.

```bash
#!/usr/bin/env bash
# check-agents.sh DIRECTORY...
for dir in "$@"; do
  files=(--config "$dir/watch.yaml" --state "$dir/state.yaml")
  if [ ! -f "$dir/state.yaml" ]; then
    echo "$dir: no state file. Is the path right? Has it ever run?"
  elif botwatch show "${files[@]}" --json | jq -e .oldest_buffered.replayed >/dev/null; then
    echo "$dir: was given something twice, and hasn't acknowledged it"
  else
    botwatch peek "${files[@]}" --idle 10m >/dev/null
    case $? in
      0) echo "$dir: stopped, with something waiting for it" ;;
      1) echo "$dir: stopped, but nothing is waiting for it" ;;
      3) ;; # waiting, or busy with its last wake
      *) echo "$dir: couldn't check" ;;
    esac
  fi
done
```

```console
$ ./check-agents.sh agents/*/
agents/ghost/: no state file. Is the path right? Has it ever run?
agents/helper/: stopped, with something waiting for it
agents/reviewer/: stopped, but nothing is waiting for it
```

Keep the check for the state file. If there's no file at that path, `peek` says that
nothing is waiting, and a typo would hide a stuck agent for good.
[`peek`](../cli.md#peek-exit-statuses) has all its exit statuses.

- **A wait that's running isn't proof of health.** The agent may be sitting at a
  question meanwhile, if it [starts its next wait before it
  acts](agent-loop.md#claude-code). To catch that, check the agent itself, such as a
  transcript that has stopped growing halfway through a task. Nor does it mean that
  every source can be read. A broken one [wakes the agent
  once](runs.md#when-a-source-breaks), and after that, `peek` still exits 3 during a
  wait. The wait's stderr names it.
- **Report each stuck agent once,** not at every check, and look less often at one
  that has stopped with nothing waiting.
- **Make `--idle` longer than the agent's longest turn.** An agent at work isn't
  running botwatch either, and would look stuck.
- **Every 5 to 10 minutes is often enough.** Each peek reads every source afresh,
  which for a pull request is about seven calls on the agent's own token.
- **Run it as the agent's user.** It needs that agent's tokens. If the config [says how to
  get them](install.md#tokens), it does so itself. Otherwise, load them first. It also runs
  the agent's [command sources](sources/command.md).

## Move a watch set to another agent or computer

The config and the state file hold everything about the watching. They don't hold
unfinished work. An agent that [acknowledges as it
reads](agent-loop.md#claude-code) has events in its conversation that no new run will
print, so have it write down what it's still doing.

1. Stop the old agent. Its wait ends with it, and then `state.yaml.lock` is empty. If it
   isn't, its first line has the process ID of a wait that's still running. Check that it's
   still botwatch before you stop it.
2. Copy both files:

   ```console
   $ cp agents/helper/watch.yaml agents/helper/state.yaml agents/helper-2/
   ```

3. In the new config, change the name in the rule that skips the agent's own
   messages. A Pub/Sub subscription gives each message to one reader, so if both agents
   will run, [give the new one its own](sources/google-cloud.md).
4. Start the new agent on its own copies. Its first `--ack last` acknowledges nothing,
   since the last wait wasn't its own.

Events that the old agent hadn't acknowledged come first, with `"replay": true`. It may
have acted on some of them, so have the new agent check before it acts. Whatever
happened during the move comes next.

**On another computer,** correct the paths in the config, a command's `cwd` included. A
source whose path has changed is a new source, and starts from now. At the same path, a
copied file is read again from the top.
