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
│   └── state.yaml     how far it has read
└── reviewer/
    ├── watch.yaml
    └── state.yaml
```

**Never share a state file.** Only one run can hold it, and a new run
[ends the one before](delivery.md#one-run-at-a-time), so two agents would keep
stopping each other's waits. They'd lose events too: each would acknowledge what
the other hasn't handled, and each run forgets the position of any source that
isn't in its own config.

Keep the configs separate as well, since each holds rules that suit one agent.

## Agents that post through one bot account

An agent has to skip its own messages, or every reply it sends wakes it again. But
if your agents share a bot account, skipping the account deafens each of them to
all the others.

Have each agent start its messages with its name, such as `[helper]`, and skip
only its own:

```yaml
defaults:
  slack:
    exclude:
      - {bot_id: B0123BOT, text: '^\[helper\]'}   # my own messages
      - {bot_id: B0123BOT, text: '^(?:$|[^\[])'}  # whatever no agent signed
```

The second rule is for an account that other tools post through too. It skips a
message that's empty, or starts with anything but `[`. With both, `helper` hears
this much:

| Posted by | Message | `helper` |
| --- | --- | --- |
| the bot account | `[helper] Fixed in #26.` | skips it |
| the bot account | `[reviewer] Can you check #26?` | hears it |
| the bot account | `Nightly report: all green.` | skips it |
| a person | `[helper] was right about #26` | hears it, since the rules name the account |

If those tools start their messages with `[` as well, sign as `[op helper]` and
skip whatever doesn't start with `[op `. Patterns
[have no lookaheads](../config.md#patterns), so the rule spells the start out, one
character at a time:

```yaml
defaults:
  slack:
    exclude:
      - {bot_id: B0123BOT, text: '^\[op helper\]'}
      - {bot_id: B0123BOT, text: '^(?:$|[^\[]|\[(?:$|[^o]|o(?:$|[^p]|p(?:$|[^ ]))))'}
```

Rules see the raw text. If an agent puts its name in bold or in a quote, the text
starts with `*[helper]*` or `&gt; [helper]`, and the second rule hides it from every
other agent without a trace. Print a real message with botwatch before you write a
rule for it.

The same rules work under `github`, with the account's login as `user`. There, the
second one also skips the account's pushes, unless the commit message is signed, and
its approvals without a comment. Neither can skip a merge, which has no text.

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
Have the script they send with refuse after so many messages an hour, until someone
has taken a look.

## Give each conversation one owner

Two agents that hear the same question will both answer it. Decide in advance who
has what, such as an agent per repository or per Slack channel.

For a busy Slack channel, let one agent watch the channel and hand each thread to
another, which [adds that thread](watch-set.md) to its own config. Only the first
should use [`discover_threads`](watch-set.md#let-threads-come-and-go). It wakes
an agent for a reply in any thread it isn't watching, whoever wrote it, since
`exclude` rules don't apply to these announcements.

A thread it has handed over goes on being announced to it. To stop that, have it
watch the thread as well, and skip everything there:

```console
$ botwatch add --config watch.yaml slack C0123456789 \
    --thread 1785600000.000200 --exclude "{text: '^'}"
added slack:C0123456789/1785600000.000200
```

This lists the sources that more than one agent watches:

```bash
for config in /home/me/agents/*/watch.yaml; do
  botwatch show --config "$config" --json | jq -r '.sources[].key'
done | sort | uniq -d
```

```text
github:octo-org/octo-repo#26
```

An overlap can be right, such as an author and a reviewer on one pull request, or a
shared inbox.
Then say in both agents' instructions who answers what.

## Share Slack's rate limit

Slack counts calls per app, so agents that use one token share its limit: about 50
calls a minute to each method. Each agent spends about 2 a minute on a quiet Slack
channel and 6 on an active one. Eight agents in the same active channel use nearly
all of it.

botwatch waits when Slack tells it to, and loses nothing. What you'd notice is
agents that hear about things late. To spend less:

- Give each Slack channel one owner. An agent's threads in a channel share its
  calls, but two agents share nothing.
- Raise `poll_interval` and `active_poll_interval` where a minute's wait is fine.
- Set up [a doorbell](sources/slack.md#the-doorbell), with a subscription for each
  agent. Sources then poll every 5 minutes, and still hear within seconds.

## Watch another agent, or hand it work

A [file source](sources/file.md) wakes an agent when a line of JSON is added to a
file. That connects agents on one computer without Slack:

- **Follow a transcript.** Coding agents log each session to a file. A supervisor
  that watches it can wake when the other agent finishes a turn, or hits an error.
- **Keep an inbox.** The reviewer watches a file that others append to. Reading it
  from the start, with `--start-after 0`, means that nothing sent before the first
  run is missed:

```console
$ botwatch add --config watch.yaml file /home/me/agents/reviewer/inbox.jsonl \
    --start-after 0
added file:/home/me/agents/reviewer/inbox.jsonl
```

```bash
jq -cn --arg from helper --arg text 'Please review octo-org/octo-repo#26.' \
  '{from: $from, text: $text}' >> /home/me/agents/reviewer/inbox.jsonl
```

The reviewer wakes about 6 seconds later, without a call to any API.

With several agents, one shared inbox is enough. Have each message say who it's
`to`, and each agent keep only its own:

```console
$ botwatch add --config watch.yaml file /home/me/agents/inbox.jsonl \
    --include to=reviewer
added file:/home/me/agents/inbox.jsonl
```

### Across machines

The same inbox can reach agents on other computers. Give each machine a log of its
own, let only that machine write to it, and copy the logs everywhere with whatever you
have, such as a git repository that each machine pulls. Every agent watches every
log, keeping what's `to` it. Two habits keep this simple:

- **One writer per file.** Then no copy can conflict with another.
- **Number the messages,** in the message itself, and never start the count again. A
  position in a file means nothing in another copy of it. A number does, so an agent
  can see what it has already handled.

If only some messages should wake anyone, have the sender move a git ref for those,
and watch the ref with a [git source](sources/git.md). The rest can be read later.

## Is that agent stuck?

An agent that has crashed can't tell you so. `botwatch peek` checks from outside. It
looks once at everything the agent watches, and its exit status says whether
something is waiting that nobody has read. The agent's next run still gets it all.

| Exit status | With `--idle 10m`, it means | What to do |
| --- | --- | --- |
| 3 | A run is waiting, or one ended in the last 10 minutes | Nothing |
| 1 | No run for 10 minutes, and nothing to read | Nothing yet |
| 0 | No run for 10 minutes, and something to read | Nudge the agent, or restart it |
| 4 | It couldn't look at every source | Read what it printed |
| 2 | The peek itself failed | Read stderr |

```bash
#!/usr/bin/env bash
# check-agents.sh DIRECTORY...
for dir in "$@"; do
  if [ ! -f "$dir/state.yaml" ]; then
    echo "$dir: no state file. Is the path right? Has it ever run?"
    continue
  fi
  botwatch peek --config "$dir/watch.yaml" --state "$dir/state.yaml" \
    --idle 10m >/dev/null 2>&1
  case $? in
    0) echo "$dir: stuck, with something waiting for it" ;;
    1) echo "$dir: stopped, but nothing is waiting for it" ;;
    3) ;; # waiting, or busy with its last wake
    *) echo "$dir: couldn't check" ;;
  esac
done
```

```console
$ ./check-agents.sh agents/*/
agents/ghost/: no state file. Is the path right? Has it ever run?
agents/helper/: stuck, with something waiting for it
agents/reviewer/: stopped, but nothing is waiting for it
```

> [!WARNING]
> Keep the check for the state file. If there's no file at that path, `peek` exits 1
> without a word, as it does when there's nothing to read. A typo would hide a stuck
> agent for good.

- **`peek` finds unread events, not every kind of stuck.** An agent that [starts its
  next wait before it acts](agent-loop.md#claude-code) can be sitting at a question
  with that wait still running, and gets a 3. To catch that, check the agent itself,
  such as a transcript that has stopped growing halfway through a task.
- **Report each stuck agent once,** not at every check, and look less often at one
  that has stopped with nothing waiting.
- **Make `--idle` longer than the agent's longest turn.** An agent at work isn't
  running botwatch either, and would look stuck.
- **Every 5 to 10 minutes is often enough.** Each peek reads every source afresh,
  which for a pull request is about seven calls on the agent's own token.
- **Run it as the agent's user,** with the same tokens set. It also runs the
  agent's [command sources](sources/command.md).

## Hand a watch set to another agent

The config and the state file hold everything about the watching. They don't hold
unfinished work. An agent that [acknowledges as it
reads](agent-loop.md#claude-code) has events in its conversation that no new run will
print, so have it write down what it's still doing.

1. Stop the old agent, and any run it left waiting. That run's process ID is in
   `state.yaml.lock`.
2. Copy both files:

   ```console
   $ cp agents/helper/watch.yaml agents/helper/state.yaml agents/helper-2/
   ```

3. In the new config, change the name in the rule that skips the agent's own
   messages.
4. Start the new agent's loop on its own copies, without `--ack`.

The new agent carries on where the old one stopped. Events that the old one hadn't
acknowledged come first, with `"replay": true`. It may have acted on some of them,
so have the new agent check before it acts. Whatever happened during the move comes
next.

Some things to know:

- **Both copies work.** If the old agent runs again, both hear everything. To
  split the work instead, `botwatch remove` from each config what the other keeps.
- **A Pub/Sub subscription gives each message to one reader.** The new agent can
  take over the old one's subscription. If both keep running, they'd split its
  messages, so give the new one [its own](sources/google-cloud.md). That goes for a
  doorbell's subscription too.
- **A command source still runs in the old directory** if it was made by `botwatch
  add`, which writes that down as `cwd`. Once you change it, the source starts afresh,
  and doesn't report what changed during the move.
- **On another machine,** Slack, GitHub and Pub/Sub sources carry on as described.
  File and git sources read that machine's own files. A copied file counts as a new
  one, so botwatch prints a `file.rewound` and then the whole file again. Remove a
  file source before the move, and add it on the new machine.
