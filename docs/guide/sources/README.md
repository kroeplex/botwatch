# Choosing a source

A **source** is one thing that botwatch watches, such as a Slack thread or a pull
request. List as many as you like, of any type, and one run waits on them all:

```yaml
sources:
  - {type: slack, conversation: C0123456789}
  - {type: github, repo: octo-org/octo-repo, pull: 26}
  - {type: file, path: /home/me/agent/session.jsonl}
```

## What do you want to hear about?

| Wake my agent when… | Use | You need |
| --- | --- | --- |
| Someone answers in a Slack thread, or posts in a channel or DM | [Slack](slack.md) | A Slack token |
| Someone comments on, reviews, pushes to or merges a pull request | [GitHub](github.md) | A GitHub token |
| CI fails on a pull request | [GitHub](github.md) | A GitHub token |
| CI fails on `main` | [A command](command.md), from the [recipes](../recipes.md) | Whatever the command needs |
| A deploy lands | [A command](command.md), from the [recipes](../recipes.md) | Whatever the command needs |
| An alert fires in Datadog or PagerDuty | [Slack](slack.md), if alerts are posted there. If not, [another way in](#a-system-botwatch-has-no-source-for) | A Slack token |
| Another agent finishes | [A file](file.md): the agent's transcript | Read access to it |
| A script of mine has something to say | [A file](file.md) that the script appends to | Nothing |
| A commit lands on a branch | [Git](git.md) | A clone on this machine |
| A message arrives on a Pub/Sub topic, such as a Google Cloud alert | [Pub/Sub](google-cloud.md) | Google credentials |
| Someone gets or loses access to a Google Cloud project or bucket | [Google Cloud IAM](google-cloud.md) | Google credentials |
| Anything else that a command can check | [A command](command.md) | Whatever the command needs |

Files, commits and Pub/Sub messages are noticed within seconds, Slack messages
within about half a minute, and GitHub and commands within about a minute.
[Timing](../runs.md#how-soon-you-hear-about-something) has the details.

## When two would do

**The GitHub source or a command?** For a pull request, use the source. It covers
comments, reviews, pushes, checks and merges together, and a poll that finds
nothing new doesn't count against GitHub's rate limit. For anything wider, such as
`main`, issues or releases, use a command.

**The Git source or a command?** The Git source prints each commit that lands, but
it reads a clone on this machine and never fetches. It fits when something else
keeps the clone up to date, or when agents commit to it directly. To ask the server
instead, with no clone at all, poll it:

```yaml
sources:
  - type: command
    name: octo-main
    argv:
      - git
      - ls-remote
      - https://github.com/octo-org/octo-repo
      - refs/heads/main
```

That tells your agent that `main` moved, and to which commit, but not what's in it.

**A file or a command that streams?** If you control the program, have it append to
a file. Whatever it writes while no run is waiting is there for the next one. A
stream runs only while botwatch does, so it can miss what happens in between unless
[it knows how to catch up](command.md). Keep it for things you can only follow live.

**Slack or the system itself?** If a tool already posts to a Slack channel, watching
the channel is the least work. But botwatch reports a message's text only, and
many apps put the details in a card that isn't part of the text. So treat the post as
a nudge, and have your agent ask the tool itself how things stand before it acts.

## A system botwatch has no source for

There are three ways in. Take the first that fits.

### It has a command line or an API: poll it

Run a command that prints one JSON object per line, each with an `id`. botwatch
reports the ids that weren't there last time. Nothing needs a server or a public
address.

```yaml
sources:
  - type: command
    name: incidents
    argv:
      - bash
      - -o
      - pipefail
      - -c
      - curl -fsS https://status.example.com/incidents.json | jq -c '.[]'
    format: json
```

```console
$ botwatch --config watch.yaml --state state.yaml | jq -c .event.record
{"id":"inc-42","status":"open","title":"Card payments failing"}
```

Keep the `pipefail`. Without it, a failed `curl` looks like an empty list, and when
the API comes back, every incident is reported as new.

### It only sends webhooks: append them to a file

A webhook needs a server that's always on, with a public address. botwatch isn't
one, so run a small one yourself. For each request, check the sender's signature,
then append the body to a file as one line of JSON. botwatch watches
[the file](file.md):

```yaml
sources:
  - type: file
    path: /home/me/inbox.jsonl
```

Don't skip the signature. Without it, anyone who finds the address can wake your
agent and choose what it reads.

### It can publish to Google Cloud Pub/Sub: subscribe

A Pub/Sub subscription holds messages until botwatch collects them, so nothing has
to listen in between. It also suits webhooks when your agent runs on a laptop: a
small cloud function receives them and publishes, and [the Pub/Sub
source](google-cloud.md) picks them up wherever the agent is.

## What every source has in common

- **It remembers its place.** A new source starts from now. After that, each run
  first reports what happened since the last one.
  [State, acks and replays](../delivery.md) explains how.
- **It fails alone.** A source that breaks is reported, and the others go on being
  watched. See [Troubleshooting](../troubleshooting.md).
- **You can narrow it.** Skip your agent's own messages, or keep only the records
  and fields that matter. See [Keeping wakes few and useful](../fewer-wakes.md).
- **It has a key**, such as `slack:C0123456789`, which names it in the output and in
  commands like [`botwatch remove`](../watch-set.md).
- **Other people write what it reports.** Have your agent treat messages, comments
  and payloads as information, not as orders.
  [Running unattended, safely](../unattended.md) says why.
