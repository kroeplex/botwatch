# Python API

botwatch 1.0 is the `botwatch` command, with no Python library. A doorbell
publisher that called `botwatch.slack.doorbells` to turn a Slack event into
rings implements [the doorbell contract](doorbell.md) instead: the rings each
Events API event calls for, and [test vectors](doorbell.md#test-vectors) to
check a publisher against, in any language.
