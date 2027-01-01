# Issues

The in-repo issue tracker: one Markdown file per issue, numbered `NNNN.md`.
Conventions and how to write a good issue: **[the shared issue tracker guide](https://github.com/kroeplex/dev-docs/blob/main/docs/issue-tracking.md)**.

## Index

| # | Title | Kind | Status |
|---|---|---|---|
| [0034](0034.md) | Have a running wait move to a new version by itself | RFC | Resolved |
| [0033](0033.md) | Keep GitHub's ETags across runs | RFC | Resolved |
| [0032](0032.md) | Wait until there's something to read, with `botwatch wait` | Enhancement | Resolved |
| [0031](0031.md) | Follow a Slack channel's threads | Enhancement | Resolved |
| [0030](0030.md) | Fetch tokens with a command | Enhancement | Resolved |
| [0029](0029.md) | Let an exclude rule say "unless" | Enhancement | Resolved |
| [0028](0028.md) | End the wait when a source fails | Enhancement | Resolved |
| [0027](0027.md) | Wait with one command, so callers needn't wrap runs in a loop of their own | RFC | Resolved |
| [0026](0026.md) | Rewrite botwatch in Rust | RFC | Resolved |
| [0025](0025.md) | Watch a command's output as a source | RFC | Resolved |
| [0024](0024.md) | Watch a Google Cloud resource's IAM policy as a source | Enhancement | Resolved |
| [0023](0023.md) | Peek at what a run would report, without consuming it | Enhancement | Resolved |
| [0022](0022.md) | Watch a Pub/Sub subscription as a source, and make the doorbell one | RFC | Resolved |
| [0021](0021.md) | Watch a JSON-lines file and a git ref as sources | RFC | Resolved |
| [0020](0020.md) | Announce activity in a conversation's unwatched threads | RFC | Resolved |
| [0019](0019.md) | Report edits to recently reported Slack messages | RFC | Resolved |
| [0018](0018.md) | Wake a Slack source as soon as its conversation changes, through a doorbell | RFC | Resolved |
| [0017](0017.md) | Acknowledge delivery, and keep printed events until it is acknowledged | RFC | Resolved |
| [0016](0016.md) | Report sources that have gone quiet, so the caller can retire them | Enhancement | Resolved |
| [0015](0015.md) | Watch many sources in one blocking run, each carrying its own state | Enhancement | Resolved |
| [0013](0013.md) | Resync the vendored boilerplate before this repo is published | Bug | In progress |
| [0012](0012.md) | Add the Pub/Sub driver, making `botwatch` push-capable | Enhancement | Superseded by 0015 |
| [0011](0011.md) | Add the GitHub driver for pull requests, reviews, and check runs | Enhancement | Superseded by 0015 |
| [0010](0010.md) | Add the git driver, watching refs in local and remote repositories | Enhancement | Superseded by 0015 |
| [0009](0009.md) | Add the Slack driver, one botwatch channel per conversation | Enhancement | Superseded by 0015 |
| [0008](0008.md) | Specify `prune` and bound retired-channel growth | Enhancement | Superseded by 0015 |
| [0007](0007.md) | Add `botwatch inspect` for reading a state file's health out of band | Enhancement | Superseded by 0015 |
| [0006](0006.md) | Wait on every channel at once: the select, the two clocks, and the departure guards | Enhancement | Superseded by 0015 |
| [0005](0005.md) | Define the channel driver contract and ship a conformance kit every driver must pass | Enhancement | Superseded by 0015 |
| [0004](0004.md) | Emit events as JSONL with a stable envelope, and report channel failures on the same stream | Enhancement | Superseded by 0015 |
| [0003](0003.md) | Persist run state atomically, with a channel lifecycle that survives reconfiguration | Enhancement | Superseded by 0015 |
| [0002](0002.md) | Load the config and enforce the channel key contract | Enhancement | Superseded by 0015 |
| [0001](0001.md) | botwatch: a one-shot `select` over many event sources | RFC | Superseded by 0015 |
