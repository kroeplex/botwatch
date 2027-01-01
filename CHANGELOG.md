# Changelog

<!--
  Do NOT hand-write `### Changes` - the release tooling generates it from merged
  PR titles. Other subsections like `### Deployment notes` are hand-written. Anything
  written under `## [Unreleased]` will be included in the next release.
  See https://github.com/kroeplex/dev-docs/blob/main/docs/changelog-convention.md
-->

## [Unreleased]

## <span id="1-0-0" /> [1.0.0](https://github.com/kroeplex/botwatch/compare/0.16.0...1.0.0) - 2027-01-01

### Changes

* Reserve RFC 0026 - Rewrite botwatch in Rust
* Propose rewriting botwatch in Rust (RFC 0026) ([#69](https://github.com/kroeplex/botwatch/pull/69))
* Let a black-box test point botwatch at fake APIs ([#70](https://github.com/kroeplex/botwatch/pull/70))
* Make the run spec's checks hold on a loaded machine ([#83](https://github.com/kroeplex/botwatch/pull/83))
* Point newcomers to the 1.0 beta and its user guide ([#104](https://github.com/kroeplex/botwatch/pull/104))
* Run CI and release jobs again when GitHub had no runner for them ([#130](https://github.com/kroeplex/botwatch/pull/130))
* Replace the Python version with botwatch 1.0, a single binary written in Rust ([#137](https://github.com/kroeplex/botwatch/pull/137))

### What's new

#### One binary, and a wait that looks after itself

botwatch is now written in Rust and [installs as a single file](docs/guide/install.md), with
no Python. [`botwatch wait`](docs/cli.md#wait) takes the place of the loop that each agent
needed around 0.x. It goes on until there's something to read, keeps to one wait per agent,
and picks up changes to the config, and new versions, by itself.

Coming from 0.x, you may also want to [follow a Slack channel's
threads](docs/config.md#follow_threads) with one source, and to read the [user
guide](https://kroeplex.github.io/botwatch/). The notes of each prerelease, below, have the rest.

#### Upgrades that don't break your setup

Until 2.0, each release keeps reading your config and state file, and keeps its commands, exit
statuses and events. If one gives you trouble, you can go back to the one before, almost always
with the same state file. [What that covers](docs/guide/install.md#upgrade).

### Deployment notes

#### Coming from 0.x

[Move your setup to 1.0](docs/guide/install.md#coming-from-0x): the state file is converted by
itself, but the config may need [a few edits](#1-0-0-beta-1). Where those rewrite a pattern that
says "doesn't start with", use [`unless`](#1-0-0-beta-5) instead. Three more things differ:

- **An empty state file is an error.** Have your script leave it to botwatch to [create
  the file](#1-0-0-rc-1).
- **A source that breaks can wake your agent,** with a [`botwatch.source_failed`
  record](#1-0-0-beta-5). 0.x waited for the run to end.
- **A second file appears beside the state file** if you watch pull requests:
  [`state.yaml.github.json`](#1-0-0-beta-7). It holds text from them, so keep it out of version
  control.

There's no Python package any more, so a `pip install` of this repository fails. To stay on 0.x,
pin the tag `0.16.0`. A program that imported `botwatch.slack.doorbells` can follow [the doorbell
contract](docs/doorbell.md) instead.

#### If you follow the `v1` branch

Development is on `main` now, and `v1` gets no more commits.

## <span id="1-0-0-rc-1" /> [1.0.0-rc.1](https://github.com/kroeplex/botwatch/compare/1.0.0-beta.10...1.0.0-rc.1) - 2026-12-31

### Changes

* Install 1.0.0-beta.10 in the guide ([#133](https://github.com/kroeplex/botwatch/pull/133))
* Report a held record and an outage as soon as they're due ([#135](https://github.com/kroeplex/botwatch/pull/135))
* Refuse a state file that's empty or cut short, instead of losing events ([#134](https://github.com/kroeplex/botwatch/pull/134))
* Go back to an earlier version without editing the state file ([#136](https://github.com/kroeplex/botwatch/pull/136))

### What's new

#### Going back to an earlier version

You can [go back](docs/cli.md#a-new-version) to this version from a later 1.x without editing
the state file. It ignores what the later one added, and a wait that follows `botwatch` on your
`PATH` goes back by itself. If going back could lose events, it refuses the file and says so.

### Deployment notes

#### Don't create or empty the state file yourself

A state file that's empty or cut short is now an error, `bad state file`. An empty one used to
count as new, and a shortened one could load with a source's place missing or wrong, so events
were lost without a word. A missing file is still a fresh start. So change a script that:

- **creates the file before the first run,** as `touch state.yaml` or `mktemp` does. Remove that
  step: botwatch creates it.
- **empties the file to start over.** Have it delete the file instead.

A file from 0.x that has been cut short can still look whole. If you're coming from 0.x with a
copy of the state file, check that it's complete before the first run.

## <span id="1-0-0-beta-10" /> [1.0.0-beta.10](https://github.com/kroeplex/botwatch/compare/1.0.0-beta.9...1.0.0-beta.10) - 2026-12-31

### Changes

* Install 1.0.0-beta.9 in the guide ([#131](https://github.com/kroeplex/botwatch/pull/131))
* Have a running wait move to a new version by itself ([#132](https://github.com/kroeplex/botwatch/pull/132))

### What's new

#### Waits that move to a new version by themselves

A `botwatch wait` can last for days, and until now it ran the version that it was started with
until something woke the agent. Now it [moves to a new version by
itself](docs/cli.md#a-new-version) within one `quiet_timeout` of an upgrade, without waking
the agent. It tries the new version on its own config and state file first, and stays on the
old one if that fails.

`botwatch wait --check` is that trial, and you can run it too: it says whether a wait could
start, without starting one.

### Deployment notes

#### Upgrade each wait by hand once more

Waits that are running as you install this version don't know how to move yet. They change over
as they end, or as you stop them and have their agents start others. From then on, it's by
itself.

If you'd rather decide when an agent changes versions, such as one whose script you've tested with
a certain version, start its waits by a path that has the version in it.

## <span id="1-0-0-beta-9" /> [1.0.0-beta.9](https://github.com/kroeplex/botwatch/compare/1.0.0-beta.8...1.0.0-beta.9) - 2026-12-30

### Changes

* Install 1.0.0-beta.8 in the guide ([#124](https://github.com/kroeplex/botwatch/pull/124))
* doc[rfc]: Have a running wait move to a new version by itself ([#125](https://github.com/kroeplex/botwatch/pull/125))
* Suggest one source for all of an agent's posts when Slack limits it ([#127](https://github.com/kroeplex/botwatch/pull/127))
* Say when a Slack message has more than its text ([#126](https://github.com/kroeplex/botwatch/pull/126))
* Keep an agent's prompt cache warm with a heartbeat that comes in time on a laptop ([#128](https://github.com/kroeplex/botwatch/pull/128))
* Follow a Slack channel's threads with `botwatch add --follow-threads` ([#129](https://github.com/kroeplex/botwatch/pull/129))

### What's new

#### Heartbeats that come in time on a laptop

If your agent wakes now and then to keep its prompt cache warm, use the new
`botwatch wait --heartbeat 55m --heartbeat-by 1h` in place of `timeout 55m botwatch wait`.
`timeout` stands still while a computer sleeps, so its heartbeat could come after the cache had
expired. The new one goes by the clock, and is left out if it would be too late. It exits 124
too. [Keep the prompt cache warm](docs/guide/fewer-wakes.md#keep-the-prompt-cache-warm) has
more.

#### Follow a channel's threads with one command

`botwatch add … slack C0123456789 --follow-threads` has a channel's source [follow its
threads](docs/guide/watch-set.md#let-threads-come-and-go), and `--no-follow-threads` stops it.
Before, that took an edit to the config. So an agent that manages its own watch set can now
replace a source for each thread with one for the channel.

If more than ten of those threads are older than the channel's newest 200 messages, first give
the channel a higher [`limit`](docs/config.md#follow_threads) in the config, such as
`follow_threads: {limit: 30}`. `--follow-threads` then keeps it.

#### Know when a Slack message has more than its text

botwatch passes on only a message's text, so an agent could answer without knowing that there
was a screenshot or a table. Slack events now have `also_has`, which names what else the
message has, such as `["file"]` or `["table"]`. It's empty for most messages.

If your agent answers people on Slack, add to its instructions what to do when `also_has`
isn't empty: read the message itself, by `conversation` and `ts`, or say that it can't see the
rest. [The guide to Slack](docs/guide/sources/slack.md) has more.

## <span id="1-0-0-beta-8" /> [1.0.0-beta.8](https://github.com/kroeplex/botwatch/compare/1.0.0-beta.7...1.0.0-beta.8) - 2026-12-29

### Changes

* Install 1.0.0-beta.7 in the guide ([#120](https://github.com/kroeplex/botwatch/pull/120))
* Hear replies to your own posts, and nothing else in the channel ([#121](https://github.com/kroeplex/botwatch/pull/121))
* Report re-run checks truthfully: every new failure, and no early success ([#122](https://github.com/kroeplex/botwatch/pull/122))
* Report a reply posted as a Slack source first starts ([#123](https://github.com/kroeplex/botwatch/pull/123))

### What's new

#### Hear replies to your own posts, and nothing else in the channel

A Slack `exclude` rule can now tell a channel from its threads, with `top_level`. So an
agent that posts updates in a shared channel can hear the answers to them without the
channel's other traffic. One source does it, in place of one for each post. [Hear replies to
your own posts](docs/guide/watch-set.md#hear-replies-to-your-own-posts) shows how.

#### Hear when a re-run fails again

If you re-run a GitHub Actions job and it fails or is cancelled again, `github.checks_concluded`
now says so. It also says so if everything it had reported now passes, but something else has
failed. Before, only a different result was reported, so an agent could wait for good. If a
check from another app fails again, that still isn't reported.

#### No false success while a job is re-run

For about ten seconds after you re-run a failed job, GitHub lists none of its workflow's jobs.
If the pull request had other checks and they had passed, a poll at that moment reported
`success`, though the job had yet to run. Now it's reported once the job has passed.

### Deployment notes

#### Replacing a source for each post

This is optional. If your agent adds a thread source after each of its posts, set up the source
above, then take those threads out with `botwatch remove`, and the step out of the agent's
instructions. The threads carry on from where they were, apart from any that have been quiet
for longer than its `quiet_after`, a week by default.

Of the threads whose first message has left the channel's newest 200, it follows only ten at
once. If you have more of those, raise [`limit`](docs/config.md#follow_threads) first. And without a
doorbell, keep the source of a post that has no answer yet, if one may still come late: the
first reply to a post that old isn't heard.

#### Agents that wait for a re-run themselves

The guide used to have agents wait for every re-run with `gh pr checks --watch`. Now an agent
needs that only if another check is still failing, or if the check it re-runs isn't a GitHub
Actions job. If your agent's instructions have it, you can replace it with the
[new wording](docs/guide/agent-loop.md#claude-code).

Let any re-run that's under way finish first. If it fails again, this version can't tell that
from the failure before the upgrade, and doesn't report it.

#### Going back to an earlier version

Stop the wait first, then undo what earlier versions refuse, with exit status 2:

- **`top_level` in the config.** Take it out.
- **`failed` in the state file.** It's under the `checks` of a pull request whose checks have
  failed. Delete it and everything under it. That loses no events.

## <span id="1-0-0-beta-7" /> [1.0.0-beta.7](https://github.com/kroeplex/botwatch/compare/1.0.0-beta.6...1.0.0-beta.7) - 2026-12-29

### Changes

* Install 1.0.0-beta.6 in the guide ([#116](https://github.com/kroeplex/botwatch/pull/116))
* doc[rfc]: Keep GitHub's ETags across runs ([#117](https://github.com/kroeplex/botwatch/pull/117))
* Start runs without spending GitHub's rate limit ([#118](https://github.com/kroeplex/botwatch/pull/118))
* Leave the lock file empty when a wait is told to stop ([#119](https://github.com/kroeplex/botwatch/pull/119))

### What's new

#### Start runs without spending GitHub's rate limit

Each run used to read every pull request it watches in full once, as about seven requests
that count against your hourly limit. Now a run or a peek asks only for what has changed since the
last one, and GitHub doesn't count the rest. That matters most with many agents on one login,
or with runs that are short. There's nothing to set up. [What it
costs](docs/guide/sources/github.md#what-it-costs) has the details.

### Deployment notes

#### A new file beside the state file

botwatch now writes `state.yaml.github.json` next to a `state.yaml` that has GitHub sources. It
holds text from the pull requests, so keep it out of version control. It can be deleted at
any time, and needn't be copied when you move an agent.

#### Reuse GitHub tokens that a command prints

If your [token command](docs/config.md#tokens) makes a new token each time it runs, have it print
the same one until that nearly expires. GitHub counts each pull request in full once for every new
token, so otherwise runs cost as much as before.

## <span id="1-0-0-beta-6" /> [1.0.0-beta.6](https://github.com/kroeplex/botwatch/compare/1.0.0-beta.5...1.0.0-beta.6) - 2026-12-29

### Changes

* Follow a Slack channel's threads without adding each one ([#113](https://github.com/kroeplex/botwatch/pull/113))
* Wait until there's something to read, with one command ([#115](https://github.com/kroeplex/botwatch/pull/115))

### What's new

#### Wait with one command

`botwatch wait` runs botwatch again and again until there's something for your agent to
read, and only then exits. So a quiet night no longer wakes the agent, and you don't need a
script around botwatch for that. It also:

- **leaves a wait alone if the agent already has one.** A second one exits at once with
  status 3. If another session starts one, that takes over.
- **notices a changed config,** so a thread that the agent adds is watched within seconds. A
  source that you remove is let go of after half a minute.
- **remembers what it printed.** With `--ack last`, the agent acknowledges that without
  keeping track of a number. A new session is shown again what the old one may not have read.
- **ends with its agent,** so a crashed session leaves nothing waiting.

[Connect your agent](docs/guide/agent-loop.md) has new, shorter instructions to give your
agent, and [the reference](docs/cli.md#wait) has the options and exit statuses.

#### Follow a Slack channel's threads

With `follow_threads` on a Slack channel, your agent hears the replies in its threads
without adding each one. botwatch starts watching a thread when someone replies in it, and
stops when it's gone quiet. Use it wherever your agent added every thread it was told of.
[Let threads come and go](docs/guide/watch-set.md#let-threads-come-and-go) shows how to set
it up, and when to have the agent choose its threads instead.

### Deployment notes

#### Move from `wait.sh`, or a loop of your own

This is optional: a loop around `botwatch` goes on working. To move, first have the config
[say how to get the tokens](docs/guide/install.md#tokens), if your script loaded them. Then:

- **In a Claude Code session,** replace the instructions in `CLAUDE.local.md` with [the
  guide's](docs/guide/agent-loop.md#claude-code), and in the permissions, `./wait.sh *` with
  the new command.
- **In a script that loops,** put `botwatch wait … --ack "$ack" --owner $$` in place of
  `./wait.sh "$ack"`, as [the guide's `loop.sh`](docs/guide/agent-loop.md#a-shell-script-around-any-agent)
  does. Without `--owner`, botwatch can't tell whose wait it is.
- **If your script filters events or sends a heartbeat,** see how to do that [around
  `botwatch wait`](docs/guide/fewer-wakes.md#filter-what-rules-cant).

An agent moves over with its next wait. That stops a `wait.sh` that's still running, which
exits 143, so tell the agent beforehand. There are two new statuses. With 3, another wait is
running and none should be started. With 4, the process that the wait was for has ended, and
an agent that's still there should wait again. Unlike `wait.sh`, a wait doesn't wake the agent
for a `botwatch.doorbell_failed`: Slack is polled meanwhile, and stderr has the reason.

If a script generates your config, have it write another file and [rename
it](docs/guide/watch-set.md#when-a-change-takes-effect). A config that stays half written for
5 seconds can end a wait with status 2.

#### Moving from `discover_threads` to `follow_threads`

Nothing changes unless you ask for it. If your agent answers each `slack.thread_active` by
adding the thread, botwatch can now do that:

1. Have your agent deal with every `slack.thread_active` that it's been told of, as it does
   now, and acknowledge them. botwatch follows a thread from its next reply on, so it never
   prints the replies that such an event stood for.
2. In the config, replace `discover_threads: true` with `follow_threads: {}` on the channel's
   source. The two can't be used together. If `discover_threads` is under `defaults`, it can
   stay there for your other channels.
3. In your agent's instructions, take out what to do about `slack.thread_active`, and about
   `botwatch.source_quiet` for a thread. Take out adding a thread before replying in it, too,
   if you exclude the agent's own messages. Add what to do about
   [`slack.threads_dropped`](docs/guide/watch-set.md#let-threads-come-and-go).
4. Threads already in the config stay there, with their own settings. To have botwatch look
   after those too, remove them with `botwatch remove`. It then follows them from where they
   were, apart from any that have been quiet for a week. But of the threads older than the
   channel's newest 200 messages, it follows only ten at once. If you have more of those, raise
   [`limit`](docs/config.md#follow_threads) first, or leave them in the config.

#### Going back to an earlier 1.0 beta

Stop the wait first. Earlier versions have no `botwatch wait`, so go back to your old script
too. Then undo what they refuse, with exit status 2:

- **`waited` in the state file.** It's there once a wait has had something to read. Delete it
  and everything under it. That loses no events.
- **`follow_threads` in the config.** Take it out. The threads that botwatch followed are then
  no longer watched, but events you haven't acknowledged are kept.

The notes for [1.0.0-beta.5](#1-0-0-beta-5) say what else to undo before going back beyond it.

## <span id="1-0-0-beta-5" /> [1.0.0-beta.5](https://github.com/kroeplex/botwatch/compare/1.0.0-beta.4...1.0.0-beta.5) - 2026-12-28

### Changes

* Reserve RFC 0027 - Wait with one command, so callers needn't wrap runs in a loop of their own
* Reserve Enhancement 0028 - End the wait when a source fails
* Reserve Enhancement 0029 - Let an exclude rule say "unless"
* Stop a test failing now and then on a slow machine ([#108](https://github.com/kroeplex/botwatch/pull/108))
* Add an illustrated user guide, and publish the docs as a website ([#103](https://github.com/kroeplex/botwatch/pull/103))
* Propose an "unless" in exclude rules (0029) ([#107](https://github.com/kroeplex/botwatch/pull/107))
* Tell people who upgrade what's new, not just what to change ([#109](https://github.com/kroeplex/botwatch/pull/109))
* Propose ending the wait when a source fails (0028) ([#106](https://github.com/kroeplex/botwatch/pull/106))
* Fetch tokens with a command, so a run outlasts one that expires ([#112](https://github.com/kroeplex/botwatch/pull/112))
* Let exclude and include rules say "unless" ([#111](https://github.com/kroeplex/botwatch/pull/111))
* RFC 0027: Wait with one command, so callers needn't wrap runs in a loop of their own ([#105](https://github.com/kroeplex/botwatch/pull/105))
* Don't rerun a failing command without a pause ([#114](https://github.com/kroeplex/botwatch/pull/114))
* End the wait when a source breaks ([#110](https://github.com/kroeplex/botwatch/pull/110))

### What's new

#### Hear at once when a source breaks

When something botwatch watches stops working, such as a Slack channel the bot was
removed from, your agent is now woken to hear of it. Before, that could take hours, and
until then it looked like a quiet day. An outage wakes the agent only once it has lasted
half an hour, not counting the time your computer was asleep or offline, and a source that
stays broken doesn't end one run after another. While the computer is offline, a source
that can't connect doesn't wake it at all, and other outages do only after 12 hours. If
your agent misses the news, later runs repeat it until it acknowledges it.
[When a source breaks](docs/guide/runs.md#when-a-source-breaks) has the details, and says
how to check a fix.

#### A user guide

The docs now have a [guide](docs/README.md): a [tutorial](docs/guide/tutorial.md), a page
for each kind of source, and advice on [keeping wakes few](docs/guide/fewer-wakes.md),
[running unattended](docs/guide/unattended.md) and
[running many agents](docs/guide/many-agents.md). If you wrote your own loop around
botwatch, compare it with [the
guide's](docs/guide/agent-loop.md#a-shell-script-around-any-agent): when the agent fails,
it gets the same events again.

#### "Unless" in rules

An `exclude` or `include` rule can now make exceptions: skip the CI bot unless a build
failed, skip everyone unless they mention your agent, or report every record but the
heartbeats. Use an `unless` when what you want is easier to describe than what you don't.
The guide shows [when it helps](docs/guide/fewer-wakes.md#keep-the-exceptions), how it
keeps [several agents on one account](docs/guide/many-agents.md#agents-that-post-through-one-bot-account)
apart, and how to [hear only from people you
trust](docs/guide/unattended.md#events-are-input-not-instructions).

#### Tokens from a command

The config's new `tokens` setting names a command that prints your Slack or GitHub token,
such as `gh auth token`. Use it if a token expires while botwatch is waiting, as a GitHub
App's does after an hour: botwatch runs the command again and carries on. It also keeps the
token out of the environment of whatever starts botwatch. [The
guide](docs/guide/install.md#tokens) shows how.

### Deployment notes

#### A source's failure can end a run

With `--state`, a `botwatch.source_failed` or `botwatch.source_down` record can now have
`"wake":true`, and end the run after its `linger`. If a source is broken when you
upgrade, the first run says so and ends early. These records can also have
`"replay":true` now: the source is still broken, and you haven't acknowledged the record
that said so. Unlike an event's replay, each has a new `seq` and `id`.

A loop that looks for these records itself goes on working. It can now leave out those
with neither `"wake":true` nor `"replay":true`, as [the guide's
`wait.sh`](docs/guide/agent-loop.md#write-the-wait) now does, and a short `quiet_timeout`
is no longer needed to hear of a failure in time. If you use that script, copy it again,
and update the instructions you gave your agent from [the
guide's](docs/guide/agent-loop.md#claude-code). Without `--state`, nothing changes.

#### More outages are reported

- A `gcp_iam` source now prints `botwatch.source_down` when Google's API keeps failing.
  Before, it only logged that. Like any outage, it wakes the agent after half an hour.
- A command in `stream` mode has to stay up for 5 minutes, rather than one, for a later
  exit not to count as a failure. If yours fails within a few minutes each time, and
  prints nothing meanwhile, you now hear of it.

#### Going back to an earlier 1.0 beta

From a source's first failed read until it works again, and for up to an hour after it
last woke the agent, the state file has a `failures` field, which earlier versions refuse
with exit status 2. To go back, fix or remove the broken sources first, and do a run once
the hour is over. Or stop the runs, and delete `failures` and everything under it from the
state file. That loses no events.

If you use the guide's new `wait.sh`, also set `news='.'` in it until you upgrade again. In
the guide's Python loop, set `news = records`. Earlier versions mark every failure with
`"wake":false` and `"replay":false`, which both would keep from your agent.

Earlier versions also refuse a config that has `tokens` or an `unless`, so take those out
first.

#### Replace patterns that spell out "doesn't start with"

This is optional: such a pattern goes on working. But an `unless` says the same, and can be
read. A rule that skips what no agent signed, written as

```yaml
exclude:
  - bot_id: B0123BOT
    text: '^(?:$|[^\[]|\[(?:$|[^o]|o(?:$|[^p]|p(?:$|[^ ]))))'
```

becomes

```yaml
exclude:
  - {bot_id: B0123BOT, unless: {text: '^\[op '}}
```

On GitHub, the two differ for reviews. The pattern looks at a review's body alone, or if it
has none, needs every comment on the diff to match. The `unless` keeps the review if its body
or any one comment matches. It also keeps one with no body and no comments, such as a bare
approval, which the pattern skips. To go on skipping those, add
`{user: octo-agent, type: github.review_submitted, text: '^$'}`, with your account's login.

#### Rename a record's field called `unless`

In an `include` rule, for a file, a Pub/Sub subscription or a command, `unless` now holds the
rule's exceptions, so a rule can't match a record's own top-level field of that name. One
that tries, such as `{unless: failed}`, fails the config. Rename the field where the records
are written, or in a command's output, or filter on it in the script that reads botwatch's
output. A longer path, such as `unless.reason`, works as before.

#### Don't repeat a key in `--exclude`

`botwatch add` and `botwatch defaults` now refuse an `--exclude` rule that has the same key
twice, as a config file does. Before, the last one counted, and the rest were dropped. To give
a rule several exceptions, use one `unless` with a list.

## <span id="1-0-0-beta-4" /> [1.0.0-beta.4](https://github.com/kroeplex/botwatch/compare/1.0.0-beta.3...1.0.0-beta.4) - 2026-12-20

### Changes

* Run the workflows on Node 24 actions, without deprecation warnings ([#100](https://github.com/kroeplex/botwatch/pull/100))
* Keep every source polling while a state save is in flight, flushing the drive once per save ([#101](https://github.com/kroeplex/botwatch/pull/101))
* Catch broken Pub/Sub redelivery dedup and Slack thread edit re-reads in tests ([#102](https://github.com/kroeplex/botwatch/pull/102))

## <span id="1-0-0-beta-3" /> [1.0.0-beta.3](https://github.com/kroeplex/botwatch/compare/1.0.0-beta.2...1.0.0-beta.3) - 2026-12-20

### Changes

* Publish botwatch binaries for macOS and Linux with each release ([#99](https://github.com/kroeplex/botwatch/pull/99))

## <span id="1-0-0-beta-2" /> [1.0.0-beta.2](https://github.com/kroeplex/botwatch/compare/1.0.0-beta.1...1.0.0-beta.2) - 2026-12-20

### Changes

* Install the 1.0 betas from source with cargo (RFC 0026) ([#97](https://github.com/kroeplex/botwatch/pull/97))
* Keep the doorbell up through a pull the OS times out, as after the machine sleeps ([#98](https://github.com/kroeplex/botwatch/pull/98))

## <span id="1-0-0-beta-1" /> [1.0.0-beta.1](https://github.com/kroeplex/botwatch/compare/0.16.0...1.0.0-beta.1) - 2026-12-20

### Changes

* Reserve RFC 0026 - Rewrite botwatch in Rust
* Start the Rust workspace for botwatch 1.0
* Propose rewriting botwatch in Rust (RFC 0026) ([#69](https://github.com/kroeplex/botwatch/pull/69))
* Merge main into v1
* Let a black-box test point botwatch at fake APIs ([#70](https://github.com/kroeplex/botwatch/pull/70))
* Merge main into v1
* Hold botwatch to its contract with a black-box conformance suite ([#71](https://github.com/kroeplex/botwatch/pull/71))
* Publish the doorbell contract, with test vectors for publishers ([#73](https://github.com/kroeplex/botwatch/pull/73))
* Run botwatch from a Rust core, for the file source and command polls ([#72](https://github.com/kroeplex/botwatch/pull/72))
* Extend the conformance suite to git sources, command streams, defaults and the lock's wait ([#74](https://github.com/kroeplex/botwatch/pull/74))
* Give the replay test's second run time to read its new record ([#76](https://github.com/kroeplex/botwatch/pull/76))
* Add a retrying HTTP client for the network sources ([#75](https://github.com/kroeplex/botwatch/pull/75))
* Run git sources on the Rust core ([#77](https://github.com/kroeplex/botwatch/pull/77))
* Extend the conformance suite to the GitHub and Slack sources, against fake APIs ([#78](https://github.com/kroeplex/botwatch/pull/78))
* Wait for a timed-out command's group to be gone, not a fixed second ([#81](https://github.com/kroeplex/botwatch/pull/81))
* Make the run spec's checks hold on a loaded machine ([#83](https://github.com/kroeplex/botwatch/pull/83))
* Merge main into v1
* Run GitHub sources on the Rust core ([#79](https://github.com/kroeplex/botwatch/pull/79))
* Run Slack sources on the Rust core ([#80](https://github.com/kroeplex/botwatch/pull/80))
* Extend the conformance suite to Pub/Sub, gcp_iam and the doorbell, against fake Google APIs ([#84](https://github.com/kroeplex/botwatch/pull/84))
* Run the Google Cloud sources on the Rust core: Pub/Sub, the doorbell and gcp_iam ([#82](https://github.com/kroeplex/botwatch/pull/82))
* Read each source's config through its registered type ([#85](https://github.com/kroeplex/botwatch/pull/85))
* Leave the latest branch alone when cutting a prerelease ([#86](https://github.com/kroeplex/botwatch/pull/86))
* Free botwatch 1.0 from 0.x's quirks (RFC 0026) ([#87](https://github.com/kroeplex/botwatch/pull/87))
* Remove the Python implementation from v1, leaving the Rust binary ([#88](https://github.com/kroeplex/botwatch/pull/88))
* Drop 0.x's quirks from botwatch 1.0, migrating a 0.x state file on its first run ([#89](https://github.com/kroeplex/botwatch/pull/89))
* Send a command SIGTERM when botwatch is killed, on Linux, as 0.x did ([#90](https://github.com/kroeplex/botwatch/pull/90))
* Report Slack and GitHub outages as source_down once their retries run out ([#91](https://github.com/kroeplex/botwatch/pull/91))
* Describe the Rust implementation in the design document ([#92](https://github.com/kroeplex/botwatch/pull/92))
* Give a run's commands SIGTERM and a grace before SIGKILL ([#93](https://github.com/kroeplex/botwatch/pull/93))
* Hold botwatch 1.0 to its design spec with property tests ([#94](https://github.com/kroeplex/botwatch/pull/94))
* Wait for the stand-in command to trap SIGTERM before dropping its poll ([#96](https://github.com/kroeplex/botwatch/pull/96))
* Hand back Pub/Sub messages a closing run already holds ([#95](https://github.com/kroeplex/botwatch/pull/95))

### Deployment notes

A 0.x config isn't migrated: botwatch 1.0 refuses one that needs any of the
edits below, naming what it refused. The state file is migrated on its own.

#### Move a ring source to the `doorbell` key

A `pubsub` entry in `sources` is always a Pub/Sub source, so one with `rings`
or `safety_net` fails. Replace it with the top-level `doorbell` key:

```yaml
# 0.x
sources:
  - type: pubsub
    subscription: projects/my-project/subscriptions/botwatch-me
    topic: projects/app-project/topics/slack-doorbells
    rings: slack
    safety_net: 5m

# 1.0
doorbell:
  poll_interval: 5m
  pubsub:
    subscription: projects/my-project/subscriptions/botwatch-me
    topic: projects/app-project/topics/slack-doorbells
```

`pubsub.topic` is required: for a ring source without one, name the topic its
subscription is attached to.

#### Write the scalars only YAML 1.1 types as YAML 1.2 reads them

A config is YAML 1.2, so these plain scalars are now strings:
- `yes`, `no`, `on` and `off`, such as `Yes` or `OFF`: write `true` or `false`
  where a boolean is meant.
- `1_000`, `0777` and `1:30`: write `1000`, `0o777` and `90` where a number is
  meant.

In an include pattern, the plain forms now match their own text, so
`{answer: no}` matches `"no"`, not `false`. A command's `start_after` id
written `1e3` is now a float, which fails: quote it, `'1e3'`.

#### Rewrite patterns in the `regex` crate's syntax

Exclude and include patterns use the
[`regex` crate's syntax](https://docs.rs/regex/latest/regex/#syntax). A
lookaround, `(?=…)`, `(?!…)`, `(?<=…)` or `(?<!…)`, or a backreference, such as
`\1`, fails the config. An exclude rule that skips text not starting with a
prefix, such as `^(?!\[op\])`, becomes a nested alternation over the prefix's
characters: at each one, the text ends, or has another character there, or has
that one and goes on, as in
`^(?:$|[^\[]|\[(?:$|[^o]|o(?:$|[^p]|p(?:$|[^\]]))))`.

Python's `re` read some patterns differently:
- `\Z` is `\z`.
- `$` matches only at the end of the text, not before a final newline.
- `\<` and `\>` are word boundaries: write `<` and `>` for the characters.
- In a class, escape `[`, and `&&`, `--` and `~~`, which are set operations.

#### Write each setting as its own type

A setting reads only a value of its own type. Write `discover_threads` as
`true` or `false`, not `yes`, `off`, `0`, `1` or `"true"`, and `pull` and any
other integer as a plain integer, not `"26"` or `26.0`.

#### Let the first run migrate the state file

A run on a state file 0.x wrote migrates it: it keeps the 0.x file beside it,
as `state.yaml.0x`, with the state file's mode, and saves it in 1.0's form,
with every stored state and the buffer. 0.x can't read the 1.0 file, so to go
back to 0.x, restore `state.yaml.0x` as `state.yaml`.

#### Read `doorbell` from `show --json`

`show --json` no longer prints `ring`. Read `doorbell`, which gives the doorbell
as it runs, with its built-in `poll_interval`.

## <span id="0-16-0" /> [0.16.0](https://github.com/kroeplex/botwatch/compare/0.15.0...0.16.0) - 2026-12-17

### Changes

* Reserve RFC 0025 - Watch a command's output as a source
* Propose watching a command's output as a source (RFC 0025) ([#66](https://github.com/kroeplex/botwatch/pull/66))
* Make the run spec's crash cases hold on a slow machine ([#67](https://github.com/kroeplex/botwatch/pull/67))
* Watch a command's output as a source ([#68](https://github.com/kroeplex/botwatch/pull/68))

### Upgrade notes

- **A `command` source** runs a command of your own, every `poll_interval`,
  reporting when its output changes, as `command.changed`, or each new
  record of a `json` poll, as `command.record`; or as one long-running
  process printing JSON records, resumed from a cursor through
  `BOTWATCH_CURSOR` ([0025](docs/issues/0025.md)). Readers that validate
  event types against a closed set need the two new ones. A command runs as
  the caller, with botwatch's environment, so a config others can write is
  now code execution as the caller.
- **`botwatch.source_down`** is also written for a command source whose
  third run in a row has failed.
- **Downgrading.** An older botwatch rejects a config with a `command` source
  or default, and a state file holding a `command` state or event. To
  downgrade, remove those sources and defaults, run once so their states are
  dropped, and acknowledge their buffered events, first.

## <span id="0-15-0" /> [0.15.0](https://github.com/kroeplex/botwatch/compare/0.14.0...0.15.0) - 2026-12-15

### Changes

* Reserve Enhancement 0024 - Watch a Google Cloud resource's IAM policy as a source
* Propose a gcp_iam source: wake on IAM grants and revocations ([#64](https://github.com/kroeplex/botwatch/pull/64))
* Watch a Google Cloud resource's IAM policy as a source ([#65](https://github.com/kroeplex/botwatch/pull/65))

### Upgrade notes

- **A `gcp_iam` source** watches a Google Cloud project's or bucket's IAM
  policy, and reports each binding that appears or disappears, optionally for
  one principal, as `gcp_iam.binding_added` and `gcp_iam.binding_removed`
  ([0024](docs/issues/0024.md)). Readers that validate event types against a
  closed set need the two new ones. It needs
  `resourcemanager.projects.getIamPolicy` or `storage.buckets.getIamPolicy`.
- **A `gcp` extra**, `botwatch[gcp]`, holds the Google Cloud dependencies, for
  Pub/Sub and `gcp_iam` sources and the doorbell. The `pubsub` extra names the
  same ones, so existing installs keep working.
- **Downgrading.** An older botwatch rejects a config with a `gcp_iam` source
  or default, and a state file holding a `gcp_iam` state or event. To
  downgrade, remove those sources and defaults, run once so their states are
  dropped, and acknowledge their buffered events, first.

## <span id="0-14-0" /> [0.14.0](https://github.com/kroeplex/botwatch/compare/0.13.0...0.14.0) - 2026-12-11

### Changes

* Reserve Enhancement 0023 - Peek at what a run would report, without consuming it
* Propose botwatch peek: what a run would report, without consuming it ([#62](https://github.com/kroeplex/botwatch/pull/62))
* Peek at what a run would report, without consuming it ([#63](https://github.com/kroeplex/botwatch/pull/63))

### Upgrade notes

- **`botwatch peek`**, a new command, prints what a run would report without
  consuming it, so a supervisor can tell whether a caller that has stopped
  has something waiting for it ([0023](docs/issues/0023.md)). It exits 0 for
  a record that would wake the caller, 1 for nothing, 4 for an incomplete
  look, 3 for a live or recent run, and 2 for an error. Its records carry a
  `seq` only on a replay, and a source it couldn't fully look at is printed
  as `botwatch.source_unchecked`, with a `reason`.
- **The lock's sidecar** is read from its first line only, where its holder
  writes its host and PID. A peek holding the lock adds a second line,
  `peek`, so anything else that reads the sidecar should read just its first
  line. Upgrade the callers' botwatch before peeking them: an older run can't
  read a peek's sidecar, so it waits for the peek to end instead of
  signalling it, and usually gives up after its 10s, exiting 2.

## <span id="0-13-0" /> [0.13.0](https://github.com/kroeplex/botwatch/compare/0.12.0...0.13.0) - 2026-12-06

### Changes

* Run the Slack doorbell on the shared Pub/Sub engine, as a ring source ([#61](https://github.com/kroeplex/botwatch/pull/61))

### Upgrade notes

The doorbell now runs on the shared Pub/Sub engine as a ring source
([RFC 0022](docs/issues/0022.md)). Existing configs keep working, with these
differences:
- **Lasting errors** (400, 403, 404, a wrong topic, or a third 401 or missing
  credentials in a row) keep the doorbell down for the rest of the run
  instead of retrying, and Slack sources poll at their own pace meanwhile.
  For example, an IAM grant that's still propagating costs the first run its
  doorbell.
- **On close**, unanswered rings are handed back, so the next run hears them
  at once.
- **`doorbell_failed`'s `error`** text reads differently.

Also:
- **A new form.** A `pubsub` entry in `sources` with `rings: slack` is a ring
  source, the doorbell, taking only `subscription`, `topic`, `rings` and
  `safety_net`. A config has at most one, and it can't share a subscription
  with a Pub/Sub source.
- **The `doorbell` key** is shorthand for one ring source. A doorbell that
  goes down is still reported as `botwatch.doorbell_failed` under
  `botwatch:doorbell`, and needs no `--state`.
- **`botwatch show --json`** gains `ring`, the doorbell from either form, or
  `null`.
- **`botwatch add`, `defaults` and `remove`** validate the edited config
  before saving it, and exit 2 on one that wouldn't load, such as a Pub/Sub
  source on the doorbell's subscription.

## <span id="0-12-0" /> [0.12.0](https://github.com/kroeplex/botwatch/compare/0.11.0...0.12.0) - 2026-12-06

### Changes

* Reserve RFC 0022 - Watch a Pub/Sub subscription as a source, and make the doorbell one
* RFC 0022: Watch a Pub/Sub subscription as a source, and make the doorbell one ([#59](https://github.com/kroeplex/botwatch/pull/59))
* Watch a Pub/Sub subscription as a source ([#60](https://github.com/kroeplex/botwatch/pull/60))

### Upgrade notes

botwatch can now watch a Pub/Sub subscription ([RFC 0022](docs/issues/0022.md)):
- **A new source type.** `pubsub` reports each message on a subscription as
  `pubsub.message_received`, with its `attributes` and its payload as `data`,
  filtered by `include` rules and cut to `fields` like a file's records, and
  takes `topic`, `max_message`, `delay`, `start_after` and `quiet_after`.
  `botwatch add pubsub` adds one, and `defaults.pubsub` takes `delay`,
  `max_message` and `quiet_after`. It needs the `pubsub` extra and
  Application Default Credentials, and `--state`: a run without it exits 2.
  It acknowledges each message in Pub/Sub once it has saved it.
- **New event types.** A run may write `pubsub.message_received`, and
  `botwatch.source_down` when a source's subscription goes down, which never
  wakes the caller and is never buffered. A reader that validates records
  strictly needs to accept them.
- **A lock on the state file.** A run with `--state` now holds an `flock` on
  a sidecar beside it, `<state>.lock`, which botwatch never removes. The
  newest run still wins: a run that finds the lock held sends SIGTERM to the
  run holding it, which exits 143, and waits up to 10s for it, exiting 2 if
  the lock isn't freed. A wrapper that treated 143 as unexpected should
  expect it from a run another replaced. The state file's directory needs to
  be writable for the sidecar, as it already was for saving.
- **The state file** may hold a Pub/Sub source's state, which `botwatch show`
  describes, and prints in its `--json` output. A tool that reads the state
  file needs to accept it.
- **Downgrading.** An older botwatch rejects a config with a `pubsub` source
  or default, and a state file holding a Pub/Sub state or event. To
  downgrade, remove those sources and defaults, run once so their states are
  dropped, and acknowledge their buffered events, first. An older botwatch
  ignores the lock sidecar, which can be deleted once no newer run uses the
  state file.

## <span id="0-11-0" /> [0.11.0](https://github.com/kroeplex/botwatch/compare/0.10.1...0.11.0) - 2026-12-06

### Changes

* Reserve RFC 0021 - Watch a JSON-lines file and a git ref as sources
* RFC 0021: Watch a JSON-lines file and a git ref as sources ([#57](https://github.com/kroeplex/botwatch/pull/57))
* Watch a JSON-lines file and a git ref as sources ([#58](https://github.com/kroeplex/botwatch/pull/58))

### Upgrade notes

botwatch can now watch two local things ([RFC 0021](docs/issues/0021.md)):
- **New source types.** `file` reports the records appended to a JSON-lines
  file, filtered by `include` rules over their fields and cut to `fields`,
  with `max_line`. `git` reports each commit that lands on a ref of a local
  repository, by its full name, such as `refs/heads/main`. Both take `delay`,
  which holds what a source finds and reports it that long after the first,
  so a busy source wakes the caller at most once per `delay`, and
  `quiet_after`. Neither needs a token. `botwatch add file` and `botwatch add
  git` add them, `--delay` sets the delay on `add` and `defaults`, and
  `defaults.file` and `defaults.git` take `poll_interval`, `delay` and
  `quiet_after`.
- **New event types.** A run may write `file.record_appended`, `file.rewound`,
  `git.commit_landed`, `git.ref_forced` and `git.commits_skipped`. A reader
  that validates records strictly needs to accept them, though they only
  come from sources of the new types.
- **The state file** may hold the two new types' states, which `botwatch
  show` describes, and prints in its `--json` output. A tool that reads the
  state file needs to accept them.
- **Downgrading.** An older botwatch rejects a config with a `file` or `git`
  source or default, and a state file holding either's state or event. To
  downgrade, remove those sources and defaults, run once so their states are
  dropped, and acknowledge their buffered events, first.

## <span id="0-10-1" /> [0.10.1](https://github.com/kroeplex/botwatch/compare/0.10.0...0.10.1) - 2026-12-05

### Changes

* Keep doorbell rings for 3 days, so no run listening for a while loses a reply ([#56](https://github.com/kroeplex/botwatch/pull/56))

### Upgrade notes

A doorbell's subscription now keeps rings for 3 days, up from 10 minutes, and
expires after 4 days without use, up from 1. A reply in a thread found only
through its ring is then no longer lost while no run is listening, such as
overnight with the caller's machine asleep. botwatch applies these settings
only when it creates a subscription, so update an existing one once:

```bash
gcloud pubsub subscriptions update SUBSCRIPTION --project PROJECT \
  --message-retention-duration 3d --expiration-period 4d
```

Pub/Sub charges for keeping unacknowledged messages past 24 hours. Doorbells
carry only attributes, so that cost is small.

## <span id="0-10-0" /> [0.10.0](https://github.com/kroeplex/botwatch/compare/0.9.0...0.10.0) - 2026-12-04

### Changes

* Propose reporting sources that have gone quiet, so the caller can retire them ([#28](https://github.com/kroeplex/botwatch/pull/28))
* Report a quiet source again after every further quiet_after ([#53](https://github.com/kroeplex/botwatch/pull/53))
* Time a quiet source's next report from when the last one was made ([#54](https://github.com/kroeplex/botwatch/pull/54))
* Report sources that have gone quiet, so the caller can retire them ([#55](https://github.com/kroeplex/botwatch/pull/55))

### Upgrade notes

botwatch can now report sources that have gone quiet, so the caller can prune
its watch set ([RFC 0016](docs/issues/0016.md)):
- **A new event type.** A run may write `botwatch.source_quiet`, carrying
  `quiet_since`, when the source last had events, or when a run first saw it,
  if it has had none since, and `due`, when the report fell due, which is also
  its `id` and `time`. It's printed with `wake: false`, new or replayed, and
  only in a run that has written a record with `wake: true`; it's buffered and
  acknowledged like any event, and a buffered one never starts the linger. A reader that validates records strictly needs
  to accept it. botwatch never removes a source itself.
- **`quiet_after`**, a duration, on a source and in each type's `defaults`,
  where Slack's applies to thread sources only, and `--quiet-after` on `add`
  and `defaults`. It's unset by default, which never reports a source. A
  source is first reported `quiet_after` after its last events, after its
  `exclude` rules, and again `quiet_after` after each report while it stays
  quiet.
- **Days.** Durations accept a `d` unit, such as `3d`. Configs are still
  written in hours, so a whole-day duration rewritten by a command reads `72h`.
- **The state file** gains `active`: for each source, when it was last active
  and when it was last reported quiet. A state file without it loads, and
  every source's quiet time starts with that run. `botwatch show` prints each
  source's quiet time and last report, and `active` in its `--json` output. A
  tool that reads the state file needs to accept the new key.
- **Downgrading.** An older botwatch rejects a state file with `active`, or
  with a `botwatch.source_quiet` in its buffer. To downgrade, delete `active`
  from it, and acknowledge or delete any buffered quiet reports, first.

## <span id="0-9-0" /> [0.9.0](https://github.com/kroeplex/botwatch/compare/0.8.0...0.9.0) - 2026-12-04

### Changes

* RFC 0017: Acknowledge delivery, and keep printed events until it is acknowledged ([#38](https://github.com/kroeplex/botwatch/pull/38))
* Keep printed events until the caller acknowledges them ([#52](https://github.com/kroeplex/botwatch/pull/52))

### Upgrade notes

botwatch now keeps every event it prints in the state file until the caller
acknowledges it, and prints it again, first, on every run until then
([RFC 0017](docs/issues/0017.md)):
- **A caller must now pass `--ack` or set `ack: exit`.** By default (`ack:
  explicit`), only `botwatch run --ack SEQ` acknowledges output: pass the
  `seq` of the last record the caller handled to its next run. A caller that
  does neither gets each event replayed on every later run: the first replay
  wakes it, and later ones only ride along with new events. To keep the old
  behaviour, where a run that ends normally counts its output as delivered,
  set `ack: exit` in the config. `--ack` needs `--state`.
- **New output fields.** Every record gains `seq`, an integer to acknowledge,
  `replay`, whether it repeats an unacknowledged event, and `wake`, whether it
  can end the wait. A reader that ignores unknown JSON fields needs no change;
  one that validates records strictly does. A run whose buffer holds a replay
  that still wakes the caller departs `linger` after it starts.
- **The state file** is saved after every update rather than once at the end,
  and gains `buffer`, `next_seq` and `generation`. A run refuses, exiting 2,
  to save over a state file another run has saved since it read it, so only
  one run may use a state file at a time. A tool that reads the state file
  needs to accept the new keys. A state file from an older botwatch loads as
  before. `botwatch show` reports `ack`, and how many events await
  acknowledgement, with the oldest, as `buffered` and `oldest_buffered` in
  its `--json` output.
- **Downgrading.** An older botwatch rejects the new state file. To downgrade,
  delete `buffer`, `next_seq` and `generation` from it first, losing the
  unacknowledged events.
- **Signals and stdout.** SIGTERM, like SIGINT, now closes the run's sources
  before it exits, with status 143 (130 for SIGINT). A reader that stops
  reading stdout no longer stalls the sources, and one that has gone ends the
  run with status 2, acknowledging nothing.
- **Doorbells.** A ring is acknowledged in Pub/Sub only once the update that
  accounts for it is saved, so a thread announced from a ring off the shared
  page survives a crash.
- **The library.** `botwatch.select` takes `is_woken`, to start the linger at
  once. A `Source` resumed after a `yield` can count on its consumer having
  handled that update, and `slack.watch` acknowledges a ring only then.

## <span id="0-8-0" /> [0.8.0](https://github.com/kroeplex/botwatch/compare/0.7.0...0.8.0) - 2026-12-04

### Changes

* Reserve RFC 0020 - Announce activity in a conversation's unwatched threads
* RFC 0020: Announce activity in a conversation's unwatched threads ([#50](https://github.com/kroeplex/botwatch/pull/50))
* Announce activity in a conversation's unwatched threads ([#51](https://github.com/kroeplex/botwatch/pull/51))

### Upgrade notes

A Slack top-level source can now announce a reply in any of its
conversation's threads that no source watches:
- **A new event type.** A run may write `slack.thread_active`, carrying
  `conversation`, `thread_ts`, `since`, `latest_reply` and the thread's first
  message's `user`, `bot_id`, `username` and `text`, with an `id` of
  `<thread_ts>/<latest_reply>`, so a reader that validates records strictly
  needs to accept it. Only a source with `discover_threads` writes it, and
  `exclude` rules never apply to it. Pass its `since` as a new thread
  source's `start_after`.
- **`discover_threads`**, on a top-level Slack source and in Slack's
  `defaults`, where it applies to top-level sources only, and
  `--discover-threads` (or `--no-discover-threads`) on `add` and
  `defaults`. It's off by default, and invalid on a thread source. `botwatch show` prints a
  discovering source as `…, discovers threads`, with its count of recorded
  threads, and its `--json` output carries the setting.
- **The state file.** A discovering source's state gains `threads`, a record
  per thread, and `unchecked`, the seeded threads still to check, each left
  out while empty. A state file without them loads as before. An older
  botwatch rejects a state file with either, so to downgrade afterwards,
  delete `threads` and `unchecked` from the state file first.
- **Doorbells.** The publisher's contract is unchanged. A new reply's ring
  for a thread with no source of its own now goes to its conversation's
  top-level source when that discovers threads, rather than being
  acknowledged at once.
- **Costs.** On the shared page, discovery costs no call. A thread that has
  scrolled out of the page is discovered only through its rings, at one
  `conversations.replies` call per burst, plus retries while the Web API
  trails it, and one call, once, for each thread source removed. A ring in an
  unwatched thread on the page prompts a top-level poll at the active pace,
  so a conversation busy only in its unwatched threads costs
  `conversations.history` calls as an active one does. Each announcement
  ends a run after `linger`, and a caller that adds a source for it starts
  another.
- **The library.** `slack.watch` takes `discovery`, a
  `slack.ThreadDiscovery`, and yields `slack.ThreadActive` too;
  `slack.SlackEvent` is the union. `slack.ExcludeRule.matches` takes a
  `slack.SlackMessageEvent`, a post or an edit, so a caller narrows a
  `slack.SlackEvent` first. A custom `slack.Doorbell` adds
  `rung_threads(*, heard_before=None)` and `acknowledge_threads(rings)`, and
  `PubSubDoorbell.listen` takes `discovers_threads`.

## <span id="0-7-0" /> [0.7.0](https://github.com/kroeplex/botwatch/compare/0.6.0...0.7.0) - 2026-12-04

### Changes

* Reserve RFC 0019 - Let a Slack message settle before it's reported, and report its edits
* RFC 0019: Report edits to recently reported Slack messages ([#48](https://github.com/kroeplex/botwatch/pull/48))
* Report edits to recently reported Slack messages ([#49](https://github.com/kroeplex/botwatch/pull/49))

### Upgrade notes

A Slack source now reports an edit to a message it has reported, made within
`edit_window` (15m by default) of the message's posting:
- **A new event type.** A run may write `slack.message_edited`, carrying the
  edited message's fields plus `edited_ts`, with an `id` of
  `<ts>@<edited_ts>`, so a reader that validates records strictly needs to
  accept it. `exclude` rules apply to edits as to posts.
- **`edit_window`**, on a Slack source and in its `defaults`, and
  `--edit-window` on `add` and `defaults`. `edit_window: 0s` reports no edits
  and keeps the old behaviour. `botwatch show` prints a source with it as
  `…, edits within 15m`, and its `--json` output carries the setting.
- **Edit rings.** Once a doorbell's publisher upgrades to this release's
  `slack.doorbells`, it also rings for edits, with an `edited` attribute, and
  an edit arrives within seconds. Until then, the top level notices edits on
  its regular polls, and a thread on its safety net. The contract version
  stays `1`, so publishers and callers can upgrade in either order.
- **More `conversations.replies` calls.** A thread source with a reply it
  reported within `edit_window` reads its replies once per `poll_interval`,
  or per `doorbell.poll_interval` while the doorbell is up, even when the
  shared history shows nothing new: about 30 calls per reported reply over
  the default window without a doorbell, and 2 or 3 with one. A watch set
  near Slack's rate limit should shorten `edit_window`, or add a doorbell.
- **The library.** `slack.watch` yields `slack.MessageEdited` too;
  `slack.SlackEvent` is the union. A custom `slack.Doorbell` renames `settle`
  to `acknowledge(after, reported, *, heard_before=None)` and adds
  `rung_edits(after, reported, *, heard_before=None)`.
- **The state file.** A Slack source's state gains `reported`, the messages
  it's still watching for edits, left out while empty. A state file without
  it loads as before. An older botwatch rejects a state file with it, so to
  downgrade afterwards, remove `reported` from the state file first, unless
  the last run came more than a minute after every reported message's
  `edit_window` had lapsed.

## <span id="0-6-0" /> [0.6.0](https://github.com/kroeplex/botwatch/compare/0.5.2...0.6.0) - 2026-12-03

### Changes

* Reserve RFC 0018 - Wake a Slack source as soon as its conversation changes, through a doorbell
* RFC 0018: Wake a Slack source as soon as its conversation changes, through a doorbell ([#46](https://github.com/kroeplex/botwatch/pull/46))
* Wake a Slack source as soon as its conversation changes, through a doorbell ([#47](https://github.com/kroeplex/botwatch/pull/47))

### Upgrade notes

Nothing changes without a `doorbell` in the config. With one:
- **The extra.** botwatch needs its `pubsub` extra, `botwatch[pubsub]`, and
  Application Default Credentials. Without the extra, a run exits 2.
- **A new event type.** A run may write `botwatch.doorbell_failed`, under the
  source key `botwatch:doorbell`, so a reader that validates records strictly
  needs to accept it.
- **`show --json`** now carries a `doorbell` key, `null` without one.

## <span id="0-5-2" /> [0.5.2](https://github.com/kroeplex/botwatch/compare/0.5.1...0.5.2) - 2026-12-03

### Changes

* Track turbopipes' latest release rather than a pinned tag ([#45](https://github.com/kroeplex/botwatch/pull/45))

## <span id="0-5-1" /> [0.5.1](https://github.com/kroeplex/botwatch/compare/0.5.0...0.5.1) - 2026-12-03

### Changes

* Drop preemptive upper bounds from the dependencies ([#44](https://github.com/kroeplex/botwatch/pull/44))

## <span id="0-5-0" /> [0.5.0](https://github.com/kroeplex/botwatch/compare/0.4.0...0.5.0) - 2026-12-03

### Changes

* Make scripts/ci fail when a step fails ([#42](https://github.com/kroeplex/botwatch/pull/42))
* Let a GitHub exclude rule match the event type ([#43](https://github.com/kroeplex/botwatch/pull/43))

## <span id="0-4-0" /> [0.4.0](https://github.com/kroeplex/botwatch/compare/0.3.3...0.4.0) - 2026-12-03

### Changes

* Poll a Slack conversation faster while it's active ([#41](https://github.com/kroeplex/botwatch/pull/41))

### Upgrade notes

A Slack source now polls every `active_poll_interval` (10s by default) for
`active_window` (10m) after any message in its conversation, and every
`poll_interval` otherwise. A conversation in use therefore costs about three
times as many `conversations.history` calls while it stays active. A watch set
already near Slack's rate limit should raise `poll_interval` or shorten
`active_window`. `active_window: 0s` keeps the old pace.

`botwatch show` prints such a source as `every 30s, 10s while active`, and its
`--json` output carries the new settings.

## <span id="0-3-3" /> [0.3.3](https://github.com/kroeplex/botwatch/compare/0.3.2...0.3.3) - 2026-12-03

### Changes

* Retry a GitHub 401 a few times before failing the source ([#40](https://github.com/kroeplex/botwatch/pull/40))

## <span id="0-3-2" /> [0.3.2](https://github.com/kroeplex/botwatch/compare/0.3.1...0.3.2) - 2026-12-02

### Changes

* Reserve RFC 0017 - Acknowledge delivery, and keep printed events until it is acknowledged
* Read a new pull request's head instead of failing the source ([#39](https://github.com/kroeplex/botwatch/pull/39))

## <span id="0-3-1" /> [0.3.1](https://github.com/kroeplex/botwatch/compare/0.3.0...0.3.1) - 2026-11-23

### Changes

* Report checks that concluded since a new source's start position ([#37](https://github.com/kroeplex/botwatch/pull/37))

## <span id="0-3-0" /> [0.3.0](https://github.com/kroeplex/botwatch/compare/0.2.1...0.3.0) - 2026-11-23

### Changes

* Wake when a watched pull request's checks conclude ([#36](https://github.com/kroeplex/botwatch/pull/36))

### Upgrade notes

A GitHub source now also reads its head commit's checks and commit statuses. A
fine-grained token or GitHub App needs read access to checks and commit
statuses as well as pull requests, or the source fails on every run.

## <span id="0-2-1" /> [0.2.1](https://github.com/kroeplex/botwatch/compare/0.2.0...0.2.1) - 2026-11-23

### Changes

* Print the installed version with `botwatch --version` ([#35](https://github.com/kroeplex/botwatch/pull/35))

## <span id="0-2-0" /> [0.2.0](https://github.com/kroeplex/botwatch/compare/0.1.0...0.2.0) - 2026-11-23

### Changes

* Keep pyproject's quoting when a release sets the version ([#33](https://github.com/kroeplex/botwatch/pull/33))
* Wake on pushes and state changes to a watched pull request ([#34](https://github.com/kroeplex/botwatch/pull/34))

## <span id="0-1-0" /> [0.1.0](https://github.com/kroeplex/botwatch/releases/tag/0.1.0) - 2026-11-23

The first release of botwatch: one command an AI agent runs instead of
polling. It waits on every source at once, exits when something happens, and
prints the new events as JSON lines, so the agent idles for free and wakes only
when there's something to read.

- **Sources:** Slack conversations and threads, and GitHub pull requests'
  comments and reviews.
- **Memory between runs:** a state file, written atomically, with which a run
  that ends early, or crashes, may repeat events but never skips one.
- **A watch set the agent manages itself:** `botwatch add`, `remove`,
  `defaults` and `show`, so it never has to edit the YAML.

See the [README](README.md) to get started.

### Changes

* Scaffold the repo: Kroeplex boilerplate and the issue tracker ([#1](https://github.com/kroeplex/botwatch/pull/1))
* Add the botwatch design RFC ([#2](https://github.com/kroeplex/botwatch/pull/2))
* Decompose the design RFC into eleven per-component implementation issues ([#3](https://github.com/kroeplex/botwatch/pull/3))
* Track the boilerplate resync this repo needs before it is published ([#4](https://github.com/kroeplex/botwatch/pull/4))
* Stand up the Python project: package, tooling, and CI ([#5](https://github.com/kroeplex/botwatch/pull/5))
* Replace the design RFC with a short proposal built on sources ([#15](https://github.com/kroeplex/botwatch/pull/15))
* Watch a Slack conversation or thread as an async generator ([#16](https://github.com/kroeplex/botwatch/pull/16))
* Select over many sources at once, departing on a quiet timeout and a linger ([#17](https://github.com/kroeplex/botwatch/pull/17))
* Add the botwatch command: config in, JSON lines out ([#18](https://github.com/kroeplex/botwatch/pull/18))
* Keep each source's place between runs in an optional state file ([#19](https://github.com/kroeplex/botwatch/pull/19))
* Skip messages that match caller-configured exclude rules ([#20](https://github.com/kroeplex/botwatch/pull/20))
* Resync the vendored boilerplate ahead of publishing ([#21](https://github.com/kroeplex/botwatch/pull/21))
* Depend on turbopipes 0.4.0 by its tag ([#24](https://github.com/kroeplex/botwatch/pull/24))
* Write the README and the design, CLI and API docs ([#23](https://github.com/kroeplex/botwatch/pull/23))
* Add scripts for cutting releases ([#25](https://github.com/kroeplex/botwatch/pull/25))
* Reserve Enhancement 0016 - Retire sources that have gone quiet, with a heads-up one run ahead
* Share one history call among a conversation's sources, so idle threads cost nothing ([#26](https://github.com/kroeplex/botwatch/pull/26))
* Add commands to edit and inspect the watch set ([#27](https://github.com/kroeplex/botwatch/pull/27))
* Watch GitHub pull requests' comments and reviews ([#29](https://github.com/kroeplex/botwatch/pull/29))
* License botwatch under Apache-2.0 ([#22](https://github.com/kroeplex/botwatch/pull/22))
* Keep the agents' git identity out of the repository ([#30](https://github.com/kroeplex/botwatch/pull/30))
* Set defaults for every source of a type ([#31](https://github.com/kroeplex/botwatch/pull/31))
* Let a new source start after a position the caller names ([#32](https://github.com/kroeplex/botwatch/pull/32))
