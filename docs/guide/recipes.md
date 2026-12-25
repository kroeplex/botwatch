# Recipes: CI, deploys, alerts

Copy a command, change the names, and your agent's next run wakes for it. Each
recipe adds a [command source](sources/command.md): botwatch runs a command every
so often, or keeps one running, and reports what's new.

| Tell me when… | Checks with |
| --- | --- |
| **On GitHub** | |
| [CI finishes on a branch](#ci-finishes-on-a-branch) | `gh` |
| [An issue or pull request is opened](#an-issue-or-pull-request-is-opened) | `gh` |
| [A pull request is merged, and nothing before that](#a-pull-request-is-merged-and-nothing-before-that) | `gh` |
| [A release is published](#a-release-is-published) | `gh` |
| [You're given access to a repository](#youre-given-access-to-a-repository) | `gh` |
| **Deploys and websites** | |
| [A deploy changes the version](#a-deploy-changes-the-version) | `curl`, `jq` |
| [A site goes down or comes back](#a-site-goes-down-or-comes-back) | `curl` |
| [A feed has a new post](#a-feed-has-a-new-post) | `curl`, `xmllint` |
| [A certificate is about to expire](#a-certificate-is-about-to-expire) | `openssl` |
| [A Kubernetes rollout finishes or gets stuck](#a-kubernetes-rollout-finishes-or-gets-stuck) | `kubectl` |
| **On a machine** | |
| [A container starts or dies](#a-container-starts-or-dies) | `docker` |
| [A service logs an error](#a-service-logs-an-error) | `journalctl`, or `tail` and `jq` |
| [A nightly job on another machine ends](#a-nightly-job-on-another-machine-ends) | `ssh` |
| [A file arrives or changes](#a-file-arrives-or-changes) | `find`, `jq` |
| [A disk fills up, or a queue backs up](#a-disk-fills-up-or-a-queue-backs-up) | `python3`, `redis-cli` |
| **From other tools** | |
| [A row lands in a database](#a-row-lands-in-a-database) | `psql` |
| [An alert fires](#an-alert-fires) | `curl`, `jq` |
| [It's nine in the morning](#its-nine-in-the-morning) | `date` |

Three things hold for all of them:

- **Try it by hand first.** Run what comes after `--` in your terminal. What it
  prints is what your agent will hear about. A stream prints until you press
  Ctrl-C.
- **The first poll is silent.** It only notes how things stand. A recipe with a
  `--start-after` speaks up at once if the answer is anything else. To see an
  event straight away from another poll, give it `--start-after ''`, or `'[]'` if
  it has `--format json`.
- **It runs as you.** `gh`, `kubectl` and `docker` use the login they have in
  your terminal, and a `GITHUB_TOKEN` in botwatch's environment overrides `gh`'s
  own.

Each event is shown cut down to what the command found, with long ones wrapped.

## On GitHub

To follow one pull request, its reviews and its checks, use the
[GitHub source](sources/github.md) instead.

### CI finishes on a branch

```bash
botwatch add --config watch.yaml command main-ci --format json -- \
    gh run list --repo octo-org/octo-repo --branch main --event push \
    --limit 100 --json databaseId,attempt,workflowName,status,conclusion,url \
    --jq '.[] | select(.status == "completed")
        | {id: "\(.databaseId)/\(.attempt)", conclusion, url,
           workflow: .workflowName}'
```

```json
{"record":{"conclusion":"success","id":"51714088558/1",
  "url":"https://github.com/octo-org/octo-repo/actions/runs/51714088558",
  "workflow":"Tests"}}
```

The attempt is in the `id` so that a re-run counts as new, and `--limit 100`
keeps a slow run on the list until it finishes. `--event push` leaves out scheduled
runs, and those of pull requests from a branch of the same name. To hear only about failures, put
`--include 'conclusion=failure|timed_out'` before the `--`.

### An issue or pull request is opened

```bash
botwatch add --config watch.yaml command new-issues --format json -- \
    gh api 'repos/octo-org/octo-repo/issues?state=all&per_page=30' \
    --jq '.[] | {id: .number, title, user: .user.login, url: .html_url}'
```

```json
{"record":{"id":27,"title":"Checkout times out on slow networks",
  "url":"https://github.com/octo-org/octo-repo/issues/27","user":"octocat"}}
```

GitHub lists pull requests as issues too, newest first. `state=all` matters: in a
list of open ones, closing one pulls an older one in, and it would look new. If more than
30 could be opened while your agent is off, raise `per_page`, up to 100.

### A pull request is merged, and nothing before that

For one your work depends on, whose discussion doesn't concern you:

```bash
botwatch add --config watch.yaml command pr-26-state \
    --poll-interval 10m --start-after OPEN -- \
    gh pr view 26 --repo octo-org/octo-repo --json state --jq .state
```

```json
{"output":"MERGED"}
```

It prints `CLOSED` if the pull request is closed without merging.

### A release is published

```bash
botwatch add --config watch.yaml command new-release --poll-interval 15m -- \
    gh api repos/octo-org/octo-repo/releases/latest --jq .tag_name
```

```json
{"output":"v2.5.0"}
```

`releases/latest` leaves out drafts and prereleases.

### You're given access to a repository

```bash
botwatch add --config watch.yaml command repo-access --start-after false -- \
    gh api repos/octo-org/octo-repo --jq .permissions.push
```

```json
{"output":"true"}
```

GitHub answers 404 until you can see a private repository, so those polls fail,
which doesn't wake your agent. `--start-after false` makes the first `true` news,
even if it's the first answer of any kind. For access to Google Cloud, use the
[`gcp_iam` source](sources/google-cloud.md).

## Deploys and websites

### A deploy changes the version

```bash
botwatch add --config watch.yaml command live-version --poll-interval 30s -- \
    bash -o pipefail -c 'curl -fsS -m 10 https://example.com/version.json |
        jq -r .version'
```

```json
{"output":"2.4.2"}
```

`curl -f` fails on an error page, and `pipefail` passes the failure on. So an
outage in mid-deploy is a failed poll, not a new version.

### A site goes down or comes back

```bash
botwatch add --config watch.yaml command site-health --start-after up -- \
    sh -c 'curl -fs -o /dev/null -m 5 --retry 2 --retry-all-errors \
        https://example.com/health && echo up || echo down'
```

```json
{"output":"down"}
```

It prints a word either way and always exits 0, since here the failure is the
news. The retries keep one dropped request from waking anyone. It can't tell the site's
trouble from your own network's.

### A feed has a new post

```bash
botwatch add --config watch.yaml command blog --poll-interval 15m -- \
    bash -o pipefail -c 'curl -fsSL -m 20 https://example.com/blog/rss.xml |
        xmllint --xpath "concat(//item[1]/title, \" \", //item[1]/link)" -'
```

```json
{"output":"Moving to queues https://example.com/blog/moving-to-queues"}
```

It watches the newest post, so two within 15 minutes are one event. For a page
with no feed, replace `xmllint` with a `grep -o` for the words you care about,
since whole pages change for no reason.

### A certificate is about to expire

```bash
botwatch add --config watch.yaml command certificate \
    --poll-interval 6h --start-after ok -- \
    sh -c 'cert=$(openssl s_client -connect example.com:443 \
        -servername example.com </dev/null 2>/dev/null | openssl x509) || exit
      echo "$cert" | openssl x509 -noout -checkend 1209600 >/dev/null \
        && echo ok || echo expires within 14 days'
```

```json
{"output":"expires within 14 days"}
```

`1209600` is 14 days in seconds. If the server doesn't answer, `|| exit` makes
that a failed poll, rather than a certificate about to expire.

### A Kubernetes rollout finishes or gets stuck

```bash
botwatch add --config watch.yaml command web-rollout --poll-interval 15s -- \
    kubectl get deployment web --namespace shop \
    -o jsonpath='{.status.conditions[?(@.type=="Progressing")].reason} {.spec.template.spec.containers[*].image}'
```

```json
{"output":"ReplicaSetUpdated octo/web:2.4.2"}
{"output":"NewReplicaSetAvailable octo/web:2.4.2"}
```

`NewReplicaSetAvailable` means it finished, and `ProgressDeadlineExceeded` that it
got stuck. Pod counts would wake your agent at every step in between.

## On a machine

### A container starts or dies

```bash
botwatch add --config watch.yaml command containers --mode stream \
    --id-field timeNano --start-after "$(date +%s)000000000" \
    --field Action --field Actor.Attributes -- \
    sh -c 'since="${BOTWATCH_CURSOR%?????????}.${BOTWATCH_CURSOR#??????????}"
      exec docker events --since "$since" ${BOTWATCH_ONCE:+--until 0s} \
        --filter type=container --filter event=start --filter event=die \
        --format "{{json .}}"'
```

```json
{"record":{"Action":"die","Actor":{"Attributes":{"exitCode":"137",
  "image":"octo/web:2.4.2","name":"web"}}}}
{"record":{"Action":"start","Actor":{"Attributes":{
  "image":"octo/web:2.4.2","name":"web"}}}}
```

A stream catches a container that dies and restarts between two polls. Each run
asks Docker for what happened since the last event, a time that Docker wants with
a dot before the nanoseconds. To try it by hand, set `BOTWATCH_CURSOR` to the
value `--start-after` has here.

### A service logs an error

With systemd:

```bash
botwatch add --config watch.yaml command app-errors --mode stream \
    --id-field __CURSOR --field MESSAGE -- \
    sh -c 'if [ -n "$BOTWATCH_CURSOR" ]; then
        set -- --no-tail --after-cursor="$BOTWATCH_CURSOR"
      else set -- -n 1; fi
      [ -n "$BOTWATCH_ONCE" ] || set -- "$@" --follow
      exec journalctl -u app -p err -o json "$@"'
```

```json
{"record":{"MESSAGE":"checkout: cart 5512 timed out"}}
```

The first run reports the newest error already there, which gives the stream its
place. From then on it misses nothing, even between runs.

For a log in a file, on any system, use
[`follow.sh`](sources/command.md#follow-a-stream), which also remembers its place. If
the log is already JSON lines, use a [file source](sources/file.md).

### A nightly job on another machine ends

```bash
botwatch add --config watch.yaml command backup --poll-interval 10m -- \
    ssh -o BatchMode=yes -o ConnectTimeout=10 backup.example.com \
    'tail -n 1 /var/log/backup.log'
```

```json
{"output":"2026-08-01 02:14 finished, 41 GB"}
```

The line has to hold the date. If all it said was `finished`, every night would look the
same, and only the first would be news.

### A file arrives or changes

```bash
botwatch add --config watch.yaml command inbox --format json \
    --poll-interval 10s --delay 10s -- \
    bash -o pipefail -c 'find /home/me/inbox -type f -exec cksum {} + |
        jq -Rc "{id: .}"'
```

```json
{"record":{"id":"1915328460 9 /home/me/inbox/orders 2026.csv"}}
```

The `id` is a checksum, a size and a path, so a file is new whenever its contents
are. The `delay` gives a file that's still being written time to finish. One that takes
longer is reported again when it's done.

### A disk fills up, or a queue backs up

```bash
botwatch add --config watch.yaml command disk \
    --poll-interval 5m --start-after ok -- \
    python3 -c 'import shutil; d = shutil.disk_usage("/")
print("nearly full" if d.free < 0.1 * d.total else "ok")'
```

```json
{"output":"nearly full"}
```

It prints a word, not the number, which would change at every poll. A queue works
the same way:

```bash
botwatch add --config watch.yaml command jobs-queue --start-after ok -- \
    sh -c 'n=$(redis-cli llen jobs) || exit
      [ "$n" -gt 100 ] && echo backed up || echo ok'
```

```json
{"output":"backed up"}
```

## From other tools

### A row lands in a database

```bash
botwatch add --config watch.yaml command failed-orders --format json -- \
    psql -XAt service=shop -c "select json_build_object('id', id, 'total', total)
      from orders where status = 'failed' order by id desc limit 100"
```

```json
{"record":{"id":4021,"total":59.9}}
```

Keep the password out of the config: `service=shop` names an entry in `psql`'s own
[service file](https://www.postgresql.org/docs/current/libpq-pgservice.html). Any
database whose client prints JSON works the same way.

### An alert fires

Alerts often go to a Slack channel already, and a [Slack source](sources/slack.md)
on it is the least work. Otherwise, ask the tool's API what's firing. For
PagerDuty:

```bash
botwatch add --config watch.yaml command incidents --format json -- \
    bash -o pipefail -c 'curl -fsS -g -m 20 \
        -H "Authorization: Token token=$PAGERDUTY_TOKEN" \
        -H "Accept: application/vnd.pagerduty+json;version=2" \
        "https://api.pagerduty.com/incidents?statuses[]=triggered&limit=100" |
      jq -c ".incidents[] | {id, title, urgency, url: .html_url}"'
```

```json
{"record":{"id":"Q1ABCDEF2GHIJK","title":"Checkout error rate above 5%",
  "urgency":"high","url":"https://octo.pagerduty.com/incidents/Q1ABCDEF2GHIJK"}}
```

For Datadog:

```bash
botwatch add --config watch.yaml command monitors --format json -- \
    bash -o pipefail -c 'api=https://api.datadoghq.com/api/v1
      curl -fsS -m 20 -H "Authorization: Bearer $DATADOG_TOKEN" \
        "$api/monitor/search?query=status:alert&per_page=100" |
      jq -c ".monitors[] | {id, name, status}"'
```

```json
{"record":{"id":2699850,"name":"Checkout latency is high","status":"Alert"}}
```

An alert that clears leaves the list silently, and is reported again if it comes
back. The single quotes keep the token itself out of the config: the shell reads
it from botwatch's environment at each poll.

A tool that can only call a webhook needs something listening. Have the listener
append each call to a file as a line of JSON, and watch that with a
[file source](sources/file.md). Google Cloud's alerts can go to Pub/Sub, which has
[a source of its own](sources/google-cloud.md).

### It's nine in the morning

A daily job can share the wait with everything else:

```bash
botwatch add --config watch.yaml command morning --format json -- \
    sh -c '[ "$(date +%H)" -lt 9 ] || date "+{\"id\":\"%F\"}"'
```

```json
{"record":{"id":"2026-08-03"}}
```

From nine on, the command prints the day's date, which is new once a day. If the
computer was off at nine, the agent hears of it when it's back.
