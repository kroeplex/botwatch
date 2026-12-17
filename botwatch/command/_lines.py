"""Splitting what a command prints into lines, as it arrives."""

from dataclasses import dataclass
from dataclasses import field


@dataclass(frozen=True)
class Overlong:
    """A line longer than the longest kept, whose bytes were dropped."""

    length: int
    """Its length in bytes, without its newline."""


type Line = bytes | Overlong
"""A complete line, without its newline, or a mark for one too long to
keep."""


@dataclass(eq=False)
class LineSplitter:
    """Splits data fed to it in pieces into complete lines, keeping a line with
    no newline yet until the rest of it arrives, up to ``max_line`` bytes."""

    max_line: int

    _data: bytearray = field(default_factory=bytearray, init=False)
    """What has arrived of the current line, while it's no longer than
    :attr:`max_line`."""

    _length: int = field(default=0, init=False)
    """How long the current line is so far."""

    def _add(self, data: bytes) -> None:
        self._length += len(data)
        if self._length <= self.max_line:
            self._data += data
        else:
            self._data.clear()

    def _take(self) -> Line:
        """The current line, which has ended, and starts the next."""
        line = (
            bytes(self._data)
            if self._length <= self.max_line
            else Overlong(
                self._length,
            )
        )
        self._data.clear()
        self._length = 0
        return line

    def feed(self, data: bytes) -> list[Line]:
        """The lines that ``data`` completes."""
        lines: list[Line] = []
        start = 0
        while (end := data.find(b'\n', start)) != -1:
            self._add(data[start:end])
            lines.append(self._take())
            start = end + 1
        self._add(data[start:])
        return lines

    def finish(self) -> Line | None:
        """The last line, which has no newline, once nothing more will
        arrive, if anything arrived of it."""
        return self._take() if self._length else None
