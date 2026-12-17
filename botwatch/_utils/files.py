import os
import pydantic
import shutil
import tempfile
from pathlib import Path
from typing import Annotated


def _normalize_path(path: str) -> str:
    """An absolute path, normalized without resolving symlinks."""
    if not os.path.isabs(path):
        raise ValueError(f'not an absolute path: {path}')
    return os.path.normpath(path)


type LocalPath = Annotated[str, pydantic.AfterValidator(_normalize_path)]
"""A local path, absolute and normalized, without resolving symlinks, such as
``/home/me/log.jsonl``."""


def write_atomically(
    path: Path,
    text: str,
) -> None:
    """Writes ``text`` to a temporary file beside ``path``, then renames it over
    ``path``, so a reader sees the old file or the new one, never a torn one.
    Both the file and the rename are synced to disk.

    The temporary file is removed if anything fails, and an existing file's
    permissions carry over. A symlink is written through, to its target.
    """
    path = path.resolve()
    with tempfile.NamedTemporaryFile(
        'w',
        encoding='utf-8',
        dir=path.parent,
        prefix=f'.{path.name}.',
        delete_on_close=False,
    ) as temporary:
        temporary.write(text)
        temporary.flush()
        os.fsync(temporary.fileno())
        if path.exists():
            shutil.copymode(path, temporary.name)
        os.replace(temporary.name, path)
    # The rename lives in the directory, so it lasts a crash only once that's
    # synced too.
    directory = os.open(path.parent, os.O_RDONLY)
    try:
        os.fsync(directory)
    finally:
        os.close(directory)
