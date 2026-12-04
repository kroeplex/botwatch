import asyncio
import contextlib
import queue
import threading
from dataclasses import dataclass
from dataclasses import field
from typing import TextIO


@dataclass(frozen=True)
class _Drained:
    """Marks the end of the lines a waiter is waiting on."""

    loop: asyncio.AbstractEventLoop

    future: asyncio.Future[None]


@dataclass(eq=False)
class LineWriter:
    """Writes lines to ``out`` from a thread of its own, flushing each, so that
    a reader that stops draining ``out`` never holds up the event loop.

    Once a write fails, however it fails, the rest are dropped, and
    :meth:`drain` raises what it raised. The thread is a daemon, so a reader
    that never drains holds up only a caller that waits for it. :meth:`close`
    it when done.
    """

    out: TextIO

    error: Exception | None = field(default=None, init=False)
    """What the first failed write raised."""

    _queue: queue.SimpleQueue[str | _Drained | None] = field(
        default_factory=queue.SimpleQueue,
        init=False,
    )

    _thread: threading.Thread | None = field(default=None, init=False)

    def write(self, line: str) -> None:
        """Queues ``line``, which should end in a newline."""
        if self._thread is None:
            self._thread = threading.Thread(
                target=self._run,
                name='botwatch-output',
                daemon=True,
            )
            self._thread.start()
        self._queue.put(line)

    async def drain(self) -> None:
        """Waits until every line queued so far has been written. Raises what
        a failed write raised."""
        if self._thread is not None:
            loop = asyncio.get_running_loop()
            future = loop.create_future()
            self._queue.put(_Drained(loop, future))
            await future
        if self.error is not None:
            raise self.error

    def close(self) -> None:
        """Lets the thread end once it has written the lines queued so far,
        without waiting for it."""
        if self._thread is not None:
            self._queue.put(None)

    def _run(self) -> None:
        is_closed = False
        while not is_closed:
            item = self._queue.get()
            if item is None:
                is_closed = True
            elif isinstance(item, _Drained):
                with contextlib.suppress(RuntimeError):  # its loop has closed
                    item.loop.call_soon_threadsafe(_resolve, item.future)
            elif self.error is None:
                try:
                    self.out.write(item)
                    self.out.flush()
                except Exception as error:  # pylint: disable=broad-exception-caught
                    self.error = error


def _resolve(future: asyncio.Future[None]) -> None:
    if not future.done():
        future.set_result(None)
