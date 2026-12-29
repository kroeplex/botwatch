# GitHub pull requests

Point botwatch at a pull request, and your agent wakes when someone reviews it,
comments on it or pushes to it, when its checks fail or pass, and when it's
merged. In between, it sleeps.

One source watches one pull request. For issues, or everything new in a whole
repository, see [what it doesn't cover](#what-it-doesnt-cover).

![The life of a pull request, from top to bottom. A failing check, passing checks, a review, a comment and the merge each print an event that wakes the agent. The agent's own push is excluded, so it sleeps through that. After the merge, it removes the source.](../../images/pull-request.svg)

## Get a token

botwatch reads GitHub with the token in `GITHUB_TOKEN`. If you're signed in to
[`gh`](https://cli.github.com), GitHub's command-line tool, you have one already:

```console
$ export GITHUB_TOKEN=$(gh auth token)
```

For an agent, [keep it out of its environment](../agent-loop.md#set-it-up).

Or let botwatch run that command itself, by naming it in `watch.yaml`. Then the token
never has to be in your environment:

```yaml
tokens:
  github: [gh, auth, token]
```

Unset `GITHUB_TOKEN` and `GH_TOKEN` if you do. While one of them is set, `gh` prints that
instead of the token you signed in with.

That token can do most of what you can. For an agent you leave running, make it
one of its own:

- **A GitHub App's installation token** can be read-only. Give the app read access
  to Contents, Pull requests, Checks and Commit statuses. The token lasts an hour, so
  name [the command that gets you one](../install.md#tokens) in the config, and botwatch
  runs it again when the token expires.
- **A classic personal access token** is simpler. It needs no scope for a public
  repository, and `repo` for a private one, which can write too. GitHub has no
  read-only version of that.

> [!WARNING]
> Don't use a fine-grained personal access token.
> [GitHub's docs](https://docs.github.com/en/authentication/keeping-your-account-and-data-secure/managing-your-personal-access-tokens)
> say it can't call the Checks API, which botwatch does at every poll. When GitHub
> refuses that call, the source fails with `HTTP 403`.

## Watch a pull request

Give `add` the pull request's address, or `octo-org/octo-repo#26`:

```console
$ botwatch add --config watch.yaml github \
    https://github.com/octo-org/octo-repo/pull/26
added github:octo-org/octo-repo#26
```

The next run starts watching from that moment, and doesn't report what's already
there. These are the events it can print, and what an agent might do with each:

| Event | When | Your agent might |
| --- | --- | --- |
| `github.checks_concluded` | The checks on the newest commit fail, or all pass | Read the failed job's log and push a fix, or ask for a review |
| `github.review_submitted` | Someone reviews, or replies on the diff | Fix or answer each of its `comments` |
| `github.comment_posted` | Someone comments on the conversation | Answer |
| `github.head_changed` | Someone pushes, or force-pushes | Pull before it commits again, or review the new commits |
| `github.state_changed` | It's merged, closed or reopened, or switched between draft and ready | Stop watching, once it's merged |

The [events reference](../../events.md#github-events) has every field. Edited and
deleted comments, labels, review requests, resolved threads and merge conflicts
aren't reported.

## When checks are reported

Checks are the CI jobs and commit statuses on the pull request's newest commit.
botwatch reports their result, not each job: `failure` as soon as one fails, or
once all have finished, `success`, or `cancelled` if one was cancelled. An early
failure names what's still running:

```console
$ botwatch --config watch.yaml --state state.yaml \
    | jq '.event | {type, conclusion, failed, pending}'
{
  "type": "github.checks_concluded",
  "conclusion": "failure",
  "failed": [
    "test"
  ],
  "pending": [
    "deploy-preview"
  ]
}
```

You hear again when the result for that commit **changes**, such as when a re-run
turns it green, when a GitHub Actions job is re-run and **fails again**, and when all that
was reported passes but **something else has failed**. Three things catch agents out:

- If `deploy-preview` fails as well, that's still `failure`, so nothing is printed.
  When `pending` isn't empty, look at the rest before pushing a fix.
- If a re-run passes while another check that was reported is still failing, the result is
  still `failure`, so nothing is printed.
- If a check from an app other than GitHub Actions is re-run and fails again, nothing is
  printed, since some apps report the same failure over and over.

An agent that re-runs a check in either of the last two cases should wait for it with
`gh pr checks 26 --watch`, not with botwatch.

No rule can skip the passes. To hear only of failures, [filter with
`jq`](../fewer-wakes.md#filter-what-rules-cant), on `.event.conclusion != "success"`.

A push starts over with the new commit. Go by the result's `head` to tell which
commit it's for, since it can be printed before the push itself.

## Hear only from other people

Your agent's own comments and pushes would wake it too. If it has a GitHub account
of its own, exclude that login, on every pull request at once:

```console
$ botwatch defaults --config watch.yaml github --exclude '{user: octo-agent}'
updated defaults for github
```

Checks have no `user`, so this rule doesn't skip them.

If the agent works as you, that rule would hide your comments and your merge as
well. Have it mark what it writes instead, and exclude the mark:

```yaml
defaults:
  github:
    exclude:
      - {text: '^\[agent\]'}
      - {type: github.head_changed, text: 'Co-Authored-By: Claude'}
```

The first rule skips comments and reviews whose `body` starts with `[agent]`. The second
skips pushes whose newest commit has that line in its message. To
skip all pushes, use `type` alone.

## Hear only from humans

Exclude each bot by its login, and the checks by their type:

```yaml
defaults:
  github:
    exclude:
      - {user: 'dependabot[bot]'}
      - {user: 'codecov[bot]'}
      - {type: github.checks_concluded}
```

The quotes are needed, because of the square brackets. A `user` is matched whole
and isn't a pattern, so no one rule covers every bot. Copy the login from the
`user` of an event the bot caused. Some bots comment under one login and review
under another.

**Only these people** takes one rule, which skips everyone else:

```yaml
defaults:
  github:
    exclude:
      - {unless: [{user: monalisa}, {user: octocat}, {type: github.head_changed}]}
```

It skips other people's merges too, but leaves the checks alone, since they have no
`user`. The last exception keeps everyone's pushes. Without it, you'd miss some of
monalisa's own: a push's `user` is its newest commit's committer, which is `web-flow` for
a commit made on GitHub's site, and missing if GitHub can't match the commit's email.

An exception with a `type` is about that type only, so
`{unless: {type: github.comment_posted, user: monalisa}}` skips the checks and every merge
as well, and everything else but monalisa's comments.

If you're doing this because you don't trust the rest, read [who can write what your
agent reads](../unattended.md#events-are-input-not-instructions) first.

## Watch a pull request your agent just opened

A quick reviewer, or a quick failure, can get in before the first run starts. So
start from when the pull request was created, with its address in `$url`:

```console
$ created=$(gh pr view "$url" --json createdAt --jq .createdAt)
$ botwatch add --config watch.yaml github "$url" --start-after "$created"
added github:octo-org/octo-repo#26
```

For one that's been open a while, pass
[the time the agent has read up to](../watch-set.md#tell-a-new-source-where-to-start).

## When it's merged

The last event that matters is `github.state_changed`, with `state` as `merged`.
botwatch goes on watching until the source is removed, so have the agent do that:

```console
$ botwatch remove --config watch.yaml github:octo-org/octo-repo#26
removed github:octo-org/octo-repo#26
```

A `closed` one can be reopened. Keep watching if you'd want to know.

## What it costs

botwatch polls each pull request once a minute, and asks GitHub only for what has
changed. GitHub doesn't count an answer of "nothing changed" against your hourly rate limit,
so an idle pull request is close to free. botwatch keeps what it last read [next to the state
file](../../cli.md#files), so that starting a new run is too.

What does count is the first time a pull request is read with a new token, as about seven
requests. So if [a command prints the token](../install.md#tokens), have it print the same one
until that nearly expires. If you do reach the limit, botwatch waits it out and then catches up.

## What it doesn't cover

botwatch talks to github.com only, and not to a GitHub Enterprise Server.

For anything on GitHub but a pull request, have a [command source](command.md) ask `gh`
once a minute:

- [An issue or pull request is opened](../recipes.md#an-issue-or-pull-request-is-opened).
  An agent that hears of a new pull request this way can `add` it.
- [CI finishes on a branch](../recipes.md#ci-finishes-on-a-branch), with or without
  a pull request.
