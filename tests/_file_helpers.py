"""Writing JSON-lines files, and watching them, in tests."""

import asyncio
import botwatch
import json
import os
from botwatch import _config
from botwatch import file
from collections.abc import Sequence
from datetime import timedelta
from pathlib import Path
from typing import Any

POLL = timedelta(seconds=0.01)


def append(path: Path, *records: Any) -> list[int]:
    """Appends each of ``records`` as a JSON line, or a ``str`` as it is,
    returning the offset each starts at."""
    offsets: list[int] = []
    with path.open('ab') as out:
        for record in records:
            offsets.append(out.tell())
            line = record if isinstance(record, str) else json.dumps(record) + '\n'
            out.write(line.encode())
    return offsets


def replace(path: Path, *records: Any) -> None:
    """Replaces the file at ``path`` with another holding ``records``, as a
    rotation does."""
    replacement = path.with_name(f'{path.name}.new')
    append(replacement, *records)
    os.replace(replacement, path)


def watch(
    path: Path,
    state: file.FileState | None,
    **settings: Any,
) -> botwatch.Source[file.FileState, file.FileEvent]:
    return file.watch(str(path), state=state, **{'poll_interval': POLL, **settings})


def create_include(*rules: dict[str, Any]) -> tuple[file.IncludeRule, ...]:
    """Include rules, as a config writes them."""
    return _config.FileSourceConfig.model_validate(
        {'type': 'file', 'path': '/log.jsonl', 'include': rules},
    ).include


def summarize(events: Sequence[file.FileEvent]) -> list[str]:
    """Each event's ``id``, with a rewind's reason."""
    return [
        f'{event.id} {event.reason}' if isinstance(event, file.Rewound) else event.id
        for event in events
    ]


def list_records(events: Sequence[file.FileEvent]) -> list[dict[str, Any]]:
    return [event.record for event in events if isinstance(event, file.RecordAppended)]


async def wait_for_nothing(
    source: botwatch.Source[file.FileState, file.FileEvent],
    seconds: float = 0.1,
) -> asyncio.Future[Any]:
    """Pulls ``source`` for ``seconds``, failing if it yields, and returns the
    pull, still waiting."""
    pulling = asyncio.ensure_future(anext(source))
    await asyncio.sleep(seconds)
    assert not pulling.done(), pulling.result()
    return pulling
