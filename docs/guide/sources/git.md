# Git refs

Your agent wakes when a commit lands on a branch of a repository on this machine,
such as when another agent commits in its worktree, or `main` moves under the
branch it's working on.

## Watch a branch

```console
$ botwatch add --config watch.yaml git . --ref retry-payments
added git:/home/me/src/octo-repo#refs/heads/retry-payments
$ botwatch --config watch.yaml --state state.yaml | jq .event
{
  "type": "git.commit_landed",
  "id": "8dc8292da1fda057b7e1626ef72250a8505b5786",
  "time": "2026-08-01T16:02:57.000Z",
  "sha": "8dc8292da1fda057b7e1626ef72250a8505b5786",
  "subject": "Retry a declined payment once",
  "author": "Mona Lisa",
  "email": "mona@example.com"
}
```

Each commit is an event of its own, oldest first, and the agent reads the rest with
`git show <sha>`. botwatch looks every 5 seconds, and starts from the commit the
branch is at when the first run watches it.

A **ref** is git's name for a pointer to a commit, such as a branch or a tag.
`add` turns a short name into the full one, `refs/heads/retry-payments`. To watch a
branch that doesn't exist yet, give the full name yourself.

## What it's good for

- **Following another agent.** Worktrees share their branches with the main
  checkout, so one path is enough, whichever worktree the commits are made in. A
  reviewing agent can watch `retry-payments` and review each commit as it lands.
- **Knowing when your base moved.** An agent on a long task can watch `main`, and
  rebase as soon as something lands there, while the conflicts are small.

On a branch with a commit every few minutes, add `--delay 10m` to hear about them
in batches.

## Watch a branch on GitHub, or any remote

botwatch never fetches. It sees `origin/main` move only when something runs
`git fetch` in your clone. If nothing does, have botwatch run it, as a
[command source](command.md) beside the git one:

```yaml
sources:
  - type: command
    name: fetch-octo-repo
    argv: [git, -C, /home/me/src/octo-repo, fetch, --quiet, origin]
    env: {GIT_TERMINAL_PROMPT: '0'}
    poll_interval: 1m
  - type: git
    repo: /home/me/src/octo-repo
    ref: refs/remotes/origin/main
```

The fetch prints nothing, so only the commits it brings in wake the agent.
It moves only `origin/main` and its like, and leaves your files and your own
branches alone. `GIT_TERMINAL_PROMPT` makes git fail rather than wait for a
password. After three failures in a row, botwatch prints
[`botwatch.source_down`](../../events.md#botwatchsource_down), so a broken fetch
doesn't look like a quiet branch.

Without a clone, ask the server. This tells the agent that the branch moved and to
which commit, but not what the commits are:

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

## Rebases, force-pushes and resets

A branch usually moves forward. When its history is rewritten, botwatch prints
`git.ref_forced` first, with the commit it was at `before` and the one it's at
`after`. Then come all the commits that weren't in the old history.

![A branch with commits C and D is rebased onto main, which has gained commit E. botwatch prints git.ref_forced, then a git.commit_landed for E, for the new copy of C and for the new copy of D.](../../images/forced-move.svg)

So after a rebase, your agent hears about two kinds of commit: rewritten copies of
ones it knows, with new SHAs, and commits from `main` that the rebase picked up. To
find what really changed, compare the two histories:

```console
$ git range-diff 188716f...37d62df
-:  ------- > 1:  ba35ab0 Rename the cart table
1:  8dc8292 = 2:  96964de Retry a declined payment once
2:  188716f = 3:  37d62df Test the retry
```

`=` marks a commit whose changes are the same as before. Here, there's nothing to
review again.

A reset to an older commit prints `git.ref_forced` alone, since nothing new landed.
If the branch is deleted, botwatch prints nothing, and waits for it to come back.

## Big jumps

Merging a branch brings in every commit on it, and each is an event. If more than
100 land at once, botwatch prints `git.commits_skipped` with how many it left out,
then the newest 100. The agent can list them all with `git log <before>..<after>`,
using the two SHAs in that event.

See the [reference](../../config.md#git) for every setting, and the
[events](../../events.md#git-events) for every field.
