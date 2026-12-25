# botwatch

**Let your AI agent sleep until something actually happens.**

![Over the same hour, an agent that polls wakes twelve times and finds something once. An agent that waits with botwatch wakes once, within a minute of the message.](images/polling-or-waiting.svg)

botwatch is a small command-line tool that does the waiting for an agent you already
run, such as Claude Code. It watches Slack threads, pull requests, files, or the
output of any command, all at once, and blocks. When something happens, it prints the
new events as JSON lines and exits, and your agent wakes with something to read:

```console
$ botwatch --config watch.yaml --state state.yaml \
    | jq -r .event.text
can you take another look?
```

Your agent takes another look, answers in the thread with its own Slack tools, and
runs the same command again. botwatch itself only listens: it can't post, comment
or merge.

There's no server to host. It's a config file, a state file, and a process that
exits. It runs on macOS and Linux, works while that machine is on, and sends no
telemetry. [Install it](guide/install.md) as a single binary.

## What you can build with it

- **An agent that sees its pull requests through.** It opens one, then wakes for
  the review comment, the failed check and the merge. That's a [Claude Code session
  that waits](guide/agent-loop.md#claude-code).
- **An agent that lives in a Slack channel.** It answers when it's mentioned,
  follows every thread it joins, and sleeps in between. [The
  tutorial](guide/tutorial.md) builds one.
- **An agent on call.** [An alert](guide/recipes.md#an-alert-fires) or [a red
  build](guide/recipes.md#ci-finishes-on-a-branch) wakes it, and it has looked into the
  cause before anyone asks.
- **Agents that work together.** Each watches the threads it shares with the
  others, and one can keep an eye on the rest. [Many agents at
  once](guide/many-agents.md) says how.

## Start here

<div class="cards">

- **[Why wait instead of poll](guide/why.md)**
  What polling costs an agent, and whether botwatch suits yours.
- **[Your first wait](guide/first-wait.md)**
  See it catch something, in ten minutes and with no accounts.
- **[Connect your agent](guide/agent-loop.md)**
  Claude Code, a shell script, or a harness of your own.
- **[Tutorial: a Slack and PR helper](guide/tutorial.md)**
  Build an agent that answers in Slack and follows pull requests for people.

</div>

## What it can watch

<div class="cards">

- **[Slack](guide/sources/slack.md)**
  Messages, replies and edits, in channels, threads and DMs.
- **[GitHub pull requests](guide/sources/github.md)**
  Comments, reviews, pushes, checks and merges.
- **[Files and transcripts](guide/sources/file.md)**
  Another agent's transcript, or an inbox anything can write to.
- **[Git refs](guide/sources/git.md)**
  Commits landing on a branch of a local repository.
- **[Any command](guide/sources/command.md)**
  CI on a branch, a deploy, a log: whatever a command can check or follow.
- **[Google Cloud](guide/sources/google-cloud.md)**
  Alerts and other Pub/Sub messages, and access being granted.

</div>

## Already using it?

- **Look something up:** [configuration](config.md), [events](events.md), the
  [command line](cli.md).
- **Get more out of it:** [recipes](guide/recipes.md),
  [fewer, better wakes](guide/fewer-wakes.md),
  [many agents at once](guide/many-agents.md).
- **Fix something:** [troubleshooting](guide/troubleshooting.md).

This guide describes version 1.0, a rewrite first released as a beta in December
2026. The [changelog](https://github.com/kroeplex/botwatch/blob/v1/CHANGELOG.md) has
each release since. botwatch is open source under the [Apache License
2.0](https://github.com/kroeplex/botwatch/blob/HEAD/LICENSE), and comes from
[Kroeplex](https://github.com/kroeplex), whose own agents wait on it all day.
