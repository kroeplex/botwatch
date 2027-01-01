# botwatch

**Let your AI agent sleep until something actually happens.**

![Over the same hour, an agent that polls wakes twelve times and finds something once. An agent that waits with botwatch wakes once, within a minute of the message.](docs/images/polling-or-waiting.svg)

Ask a coding agent to wait for a review, a CI run or a reply on Slack, and it has to
keep checking. It wakes every few minutes, reads its whole context again, finds
nothing and goes back to sleep.

botwatch does the waiting instead. It's a small command-line tool for an agent you
already run, such as Claude Code, or one you're building. It watches Slack threads,
pull requests, files, or the output of any command, all at once, and spends no model
tokens while it waits. When something happens, it prints the new events as JSON
lines and exits, and your agent wakes with something to read.

Use it for an agent that sees its pull requests through review and CI to the merge,
one that reads a Slack channel and answers when it's mentioned, one that looks into
alerts, or several that work together.

**[Read the user guide →](https://kroeplex.github.io/botwatch/)** &nbsp;or see [how it
compares](docs/guide/why.md#what-else-you-could-use) with a bot framework, a webhook
server or cron.

## Try it

Install the binary for macOS on Apple silicon, or Linux on x86-64 or ARM64, from
the [latest release](https://github.com/kroeplex/botwatch/releases), as
[Install and upgrade](docs/guide/install.md) shows. Then watch a file, with no
accounts to set up:

```console
$ botwatch add --config watch.yaml file inbox.jsonl
$ botwatch wait --config watch.yaml --state state.yaml
```

It waits for as long as it takes. From another terminal, in the same directory, give it
something to find:

```console
$ echo '{"from": "ci", "text": "the checkout test failed"}' >> inbox.jsonl
```

A few seconds later, botwatch prints the event and exits:

```json
{"seq":1785600200041,"replay":false,"wake":true,"source":"file:/home/me/inbox.jsonl","event":{"type":"file.record_appended","id":"0:0","time":"2026-08-01T16:03:15.041Z","offset":0,"record":{"from":"ci","text":"the checkout test failed"}}}
```

A Slack thread or a pull request works the same way, given a
[Slack](docs/guide/sources/slack.md#get-a-token) or
[GitHub](docs/guide/sources/github.md#get-a-token) token:

```console
$ botwatch add --config watch.yaml slack C0123456789 --thread 1785600000.000200
$ botwatch add --config watch.yaml github octo-org/octo-repo#26
```

To an agent such as Claude Code, that's a background command whose exit is the
wake-up call. [Connect your agent](docs/guide/agent-loop.md) has the instructions to give it.

## What it is, and isn't

- **It only listens.** It can't post, comment or merge. Your agent answers with
  its own tools. It connects only to what you tell it to watch, and sends no
  telemetry.
- **There's nothing to host.** botwatch does the polling, so there's no server,
  public endpoint or message broker: only a config file, a state file and a process
  that exits.
- **One wait covers everything,** and a burst of events is one wake.
- **It never loses an event it has reported.** Each one is saved, and printed again
  until your agent acknowledges it, so one can arrive twice.
- **It isn't** a high-throughput event pipeline, or a hosted service. It works
  only while its machine is awake, and hears of most things within seconds to a
  minute.

## Documentation

The [user guide](https://kroeplex.github.io/botwatch/) is written in Markdown, so
all of it reads here on GitHub too:

| | |
| --- | --- |
| New here | [Why wait instead of poll](docs/guide/why.md) · [Install](docs/guide/install.md) · [Your first wait](docs/guide/first-wait.md) · [Connect your agent](docs/guide/agent-loop.md) · [Tutorial: a Slack and PR helper](docs/guide/tutorial.md) |
| How it works | [Timing](docs/guide/runs.md) · [State, acks and replays](docs/guide/delivery.md) · [Managing the watch set](docs/guide/watch-set.md) |
| What it watches | [Slack](docs/guide/sources/slack.md) · [GitHub pull requests](docs/guide/sources/github.md) · [Files](docs/guide/sources/file.md) · [Git refs](docs/guide/sources/git.md) · [Any command](docs/guide/sources/command.md) · [Google Cloud](docs/guide/sources/google-cloud.md) |
| Using it well | [Recipes](docs/guide/recipes.md) · [Keeping wakes few and useful](docs/guide/fewer-wakes.md) · [Many agents at once](docs/guide/many-agents.md) · [Running unattended](docs/guide/unattended.md) · [Troubleshooting](docs/guide/troubleshooting.md) |
| Reference | [Configuration](docs/config.md) · [Events](docs/events.md) · [Command line](docs/cli.md) |
| Under the hood | [Design](docs/design.md) · [Issues and proposals](docs/issues/README.md) · [Changelog](CHANGELOG.md) |

## Status

botwatch 1.0 is stable: [every 1.x release](docs/guide/install.md#upgrade) keeps your
config, state file and scripts working. The [changelog](CHANGELOG.md) lists what each
release changes. [0.16](https://github.com/kroeplex/botwatch/tree/0.16.0), the last
version in Python, gets no more updates.

botwatch comes from [Kroeplex](https://github.com/kroeplex), whose own agents wait on it
all day.

## License

[Apache License 2.0](LICENSE).
