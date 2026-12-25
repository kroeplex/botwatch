# Google Cloud

Two sources wake your agent for what happens in Google Cloud:

- **`pubsub`** reports each message on a Pub/Sub subscription. Monitoring alerts,
  budgets and build results can all be sent there.
- **`gcp_iam`** reports when someone gains or loses access to a project or a
  storage bucket. Use it to hear that the access you asked for has landed.

## Sign in

Both use Google's Application Default Credentials, the sign-in that Google's own
libraries look for. On your own computer, create them once:

```console
$ gcloud auth application-default login
```

This is separate from `gcloud auth login`, which signs in only `gcloud` itself. It
leaves a credential on the computer that can do whatever you can in Google Cloud, so
it's for trying things out. For an agent you leave running, use a service account
that has only the permissions botwatch needs. On a Google Cloud machine, botwatch
uses the attached one, and you have nothing to set up. The reference lists
[where it looks](../../cli.md#google-credentials), and which permissions
[`pubsub`](../../config.md#pubsub) and [`gcp_iam`](../../config.md#gcp_iam) need.

## Wake on a Monitoring alert

Cloud Monitoring publishes an alert to a **topic**. Each agent reads it from a
**subscription** of its own, which gets a copy of everything published to the
topic.

![Cloud Monitoring publishes an alert to the topic "alerts". The topic copies it to two subscriptions, helper-alerts and reviewer-alerts. Each is read by one botwatch, which wakes one agent.](../../images/pubsub.svg)

**1. Create the topic, and a notification channel that publishes to it.** The
second command needs gcloud's `beta` component, and prints the channel's full
name.

```bash
gcloud pubsub topics create alerts --project=my-project

gcloud beta monitoring channels create --project=my-project \
  --display-name="Agents" --type=pubsub \
  --channel-labels=topic=projects/my-project/topics/alerts
```

**2. Let Monitoring publish.** Google creates the account named here along with a
project's first Pub/Sub channel, so do this after step 1. Use your project's
number, from `gcloud projects describe my-project`:

```bash
gcloud pubsub topics add-iam-policy-binding alerts --project=my-project \
  --role=roles/pubsub.publisher \
  --member=serviceAccount:service-123456789012@gcp-sa-monitoring-notification.iam.gserviceaccount.com
```

**3. Add the channel to an alerting policy.** `gcloud monitoring policies list`
shows the policies' names.

```bash
gcloud monitoring policies update projects/my-project/alertPolicies/1234567890 \
  --add-notification-channels=projects/my-project/notificationChannels/9876543210
```

**4. Watch it.** Because `topic` is set, the first run creates the subscription.

```yaml
sources:
  - type: pubsub
    subscription: projects/my-project/subscriptions/helper-alerts
    topic: projects/my-project/topics/alerts
    include:
      - {data.incident.state: open}
    fields:
      - data.incident.policy_name
      - data.incident.summary
      - data.incident.url
```

When an alert fires, the agent wakes to this:

```console
$ botwatch --config watch.yaml --state state.yaml | jq .
{
  "seq": 1785600000000,
  "replay": false,
  "wake": true,
  "source": "pubsub:projects/my-project/subscriptions/helper-alerts",
  "event": {
    "type": "pubsub.message_received",
    "id": "12800010218",
    "time": "2026-08-01T16:00:00.618Z",
    "attributes": {},
    "data": {
      "incident": {
        "policy_name": "Checkout errors",
        "summary": "5xx rate for checkout is above the threshold of 0.05 with a value of 0.081.",
        "url": "https://console.cloud.google.com/monitoring/alerting/incidents/0.opqiw61fsv7p?project=my-project"
      }
    }
  }
}
```

An alert's payload runs to dozens of fields, so `fields` keeps only what the agent
needs to start looking. For most policies, Monitoring sends another message when
the incident closes, with `state` set to `closed`. Drop the `include` rule to wake
for that too. Google documents
[every field](https://docs.cloud.google.com/monitoring/support/notification-options#schema-pubsub).

To test the wait without breaking anything, publish a message yourself:

```bash
gcloud pubsub topics publish alerts --project=my-project \
  --message='{"incident": {"state": "open", "summary": "Only a test"}}'
```

> [!WARNING]
> Reading a message uses it up, and one that no `include` rule matches is gone.
> Two agents on one subscription each get only some of the messages. Give every
> agent its own.

## What else publishes to Pub/Sub

| What | How it gets there | A useful rule |
| --- | --- | --- |
| [Budgets](https://docs.cloud.google.com/billing/docs/how-to/budgets-programmatic-notifications) | Connect a topic to the budget | `{data.alertThresholdExceeded: '.*'}` |
| [Cloud Build](https://docs.cloud.google.com/build/docs/subscribe-build-notifications) | Create a topic called `cloud-builds` | `{attributes.status: 'FAILURE\|INTERNAL_ERROR\|TIMEOUT'}` |
| [Cloud Storage](https://docs.cloud.google.com/storage/docs/pubsub-notifications) | Add a notification to the bucket | `{attributes.eventType: OBJECT_FINALIZE}` |
| [Security Command Center](https://docs.cloud.google.com/security-command-center/docs/how-to-notifications) | Create a notification config | Filter in the config itself |

A budget reports its state several times a day, whether or not anything is wrong.
The rule above keeps only the messages sent once a threshold has been passed,
since only those have the field.

Your own programs can publish too. JSON payloads are the most use, since
`include` and `fields` can look inside them.

## Start from now, or earlier

A new source starts from now. Anything already in the subscription is acknowledged
and dropped, so a backlog doesn't flood the agent's first wake.

To read the backlog as well, say from when:

```console
$ botwatch add --config watch.yaml pubsub \
    projects/my-project/subscriptions/helper-alerts \
    --start-after 2026-08-01T09:00:00Z
added pubsub:projects/my-project/subscriptions/helper-alerts
```

That reaches back only to what the subscription holds, and a subscription holds
nothing from before it was created.

Between runs, the subscription keeps what arrives, for 7 days if botwatch created
it. A message leaves it only once botwatch has saved it to the state file, which is
why a `pubsub` source needs `--state`.

## Hear when access is granted

You've asked for access to a bucket, and someone will approve it at some point
today. Watch the bucket's access policy for your own name:

```console
$ botwatch add --config watch.yaml gcp_iam buckets/my-bucket \
    --member user:alice@example.com --start-after '[]'
added gcp_iam:buckets/my-bucket#user:alice@example.com
```

Within a minute of the grant, the agent wakes to an event like this:

```json
{
  "type": "gcp_iam.binding_added",
  "id": "added:1:73d3763800f7f277",
  "time": "2026-08-01T16:02:26.000Z",
  "resource": "buckets/my-bucket",
  "role": "roles/storage.objectViewer",
  "member": "user:alice@example.com",
  "condition": null,
  "etag": "BwYTuA/5uG4="
}
```

- **`--start-after '[]'` closes a gap.** Without it, the first run takes the
  policy as it finds it, and says nothing about a grant that landed before you
  started watching. With it, the first run reports every role the member already
  has.
- **For a project,** use `projects/my-project`.
- **Without `--member`,** you hear about everyone's access.
- **Losing access** arrives as `gcp_iam.binding_removed`.

### What it can't see

It reads the policy set on that one project or bucket, so it misses access that
comes another way:

- through a group. Watch `--member group:shop-admins@example.com` to hear when the
  group gets a role, though not when someone joins it.
- from the folder or organization above. For a bucket, that includes its project.
- by a time limit running out, since the policy itself stays the same.

You also need permission to read the policy, which someone still waiting for
access often lacks. The source then
[fails](../../events.md#botwatchsource_failed) with `HTTP 403`. In either case,
[watch a command](command.md) that tries the access itself, such as listing the
bucket.
