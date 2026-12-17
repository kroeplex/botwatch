"""The process supervisor: one per run, owning every command its command
sources start, each in a process group of its own, until it has stopped them
all. See the command source in ``docs/design.md``."""

import asyncio
import contextlib
import ctypes
import os
import signal
import sys
from . import _lines
from collections.abc import Callable
from collections.abc import Mapping
from collections.abc import Sequence
from dataclasses import dataclass
from dataclasses import field
from datetime import timedelta

GRACE = timedelta(seconds=3)
"""How long a command has to exit after SIGTERM, before SIGKILL, and how long
its stderr may stay open after it exits."""

_MAX_ERROR_LINE = 64 << 10
"""The longest line of stderr forwarded, in bytes."""

_READ_SIZE = 1 << 16
"""The most read from a pipe at a time, in bytes."""

_STREAM_LIMIT = 1 << 16
"""The buffer limit of a command's stdout and stderr readers, in bytes, as
:func:`asyncio.create_subprocess_exec` has it."""

_PR_SET_PDEATHSIG = 1
"""Linux's ``prctl`` option that sets the signal a process gets when the
thread that started it ends."""

type ReportDown = Callable[[str, str], None]
"""Reports that a command source, by name, has gone down, and why."""


class SupervisorClosedError(Exception):
    """A command was to start after the supervisor began closing."""


def _create_preexec() -> Callable[[], None] | None:
    """On Linux, what a started process runs before its command: it sets its
    parent-death signal to SIGTERM, and if botwatch has already gone, stops at
    once. The signal is tied to the thread that started the process, the
    event loop's, which lasts as long as the run."""
    preexec: Callable[[], None] | None = None
    if sys.platform == 'linux':
        prctl = ctypes.CDLL(None, use_errno=True).prctl
        parent = os.getpid()

        def set_parent_death_signal() -> None:
            prctl(_PR_SET_PDEATHSIG, signal.SIGTERM)
            if os.getppid() != parent:
                os.kill(os.getpid(), signal.SIGTERM)

        preexec = set_parent_death_signal
    return preexec


# pylint reads `asyncio.subprocess` as the standard library's `subprocess`.
class _Protocol(  # pylint: disable=too-few-public-methods
    asyncio.subprocess.SubprocessStreamProtocol,  # pylint: disable=no-member
):
    """Reads a command's pipes, as :func:`asyncio.create_subprocess_exec`
    does, and notes when it exits: :meth:`asyncio.subprocess.Process.wait`
    returns only once its pipes have closed too, which something it started
    outside its process group may put off indefinitely."""

    def __init__(self, loop: asyncio.AbstractEventLoop) -> None:
        super().__init__(limit=_STREAM_LIMIT, loop=loop)
        self.exited = asyncio.Event()

    def process_exited(self) -> None:
        super().process_exited()
        self.exited.set()


@dataclass(eq=False)
class Running:
    """A command the supervisor started, with its stderr forwarded to
    botwatch's, each line prefixed with :attr:`label`."""

    transport: asyncio.SubprocessTransport

    protocol: _Protocol

    label: str
    """Its source's key, such as ``command:app-log``."""

    last_error: str | None = None
    """The last line it printed to stderr that wasn't blank."""

    forwarding: asyncio.Task[None] | None = None
    """Forwards its stderr, until that closes."""

    async def wait(self) -> int:
        """Waits for it to exit, and returns its exit status, negative for a
        signal's number, whether or not its pipes have closed."""
        await self.protocol.exited.wait()
        status = self.transport.get_returncode()
        assert status is not None
        return status

    @property
    def pid(self) -> int:
        return self.transport.get_pid()

    @property
    def returncode(self) -> int | None:
        """Its exit status once it has exited, negative for a signal's
        number."""
        return self.transport.get_returncode()

    @property
    def stdout(self) -> asyncio.StreamReader:
        stdout = self.protocol.stdout
        assert stdout is not None
        return stdout

    def _forward(self, line: _lines.Line) -> None:
        text = (
            line.decode('utf-8', 'replace').rstrip('\r')
            if isinstance(line, bytes)
            else f'(a line of {line.length} bytes, too long to forward)'
        )
        print(f'{self.label}: {text}', file=sys.stderr, flush=True)
        if text.strip():
            self.last_error = text

    async def forward_errors(self) -> None:
        """Forwards each line of its stderr, until that closes."""
        stderr = self.protocol.stderr
        assert stderr is not None
        splitter = _lines.LineSplitter(max_line=_MAX_ERROR_LINE)
        while data := await stderr.read(_READ_SIZE):
            for line in splitter.feed(data):
                self._forward(line)
        last = splitter.finish()
        if last is not None:
            self._forward(last)


def _signal(running: Running, signal_number: int) -> None:
    """Sends ``signal_number`` to the command's process group, which outlives
    the command itself while anything it started is still in it."""
    with contextlib.suppress(ProcessLookupError, PermissionError):
        os.killpg(running.pid, signal_number)


async def _wait_for_errors(running: Running, timeout: float) -> None:
    """Waits up to ``timeout`` seconds for the command's stderr to close, once
    it has exited, then stops forwarding it: something it started outside its
    process group may hold it open."""
    forwarding = running.forwarding
    if forwarding is not None:
        _done, pending = await asyncio.wait({forwarding}, timeout=timeout)
        for task in pending:
            task.cancel()
        await asyncio.gather(forwarding, return_exceptions=True)


async def _settle(runnings: Sequence[Running]) -> None:
    """Gives every command, already sent SIGTERM, up to :data:`GRACE` to
    exit, sends what's left of each process group SIGKILL, reaps them, and
    waits for their stderr to close until the same :data:`GRACE` is up."""
    loop = asyncio.get_running_loop()
    deadline = loop.time() + GRACE.total_seconds()
    exiting = {asyncio.ensure_future(running.wait()) for running in runnings}
    if exiting:
        _done, pending = await asyncio.wait(exiting, timeout=GRACE.total_seconds())
        for task in pending:
            task.cancel()
        await asyncio.gather(*pending, return_exceptions=True)
    for running in runnings:
        _signal(running, signal.SIGKILL)
    await asyncio.gather(*(running.wait() for running in runnings))
    remaining = max(0.0, deadline - loop.time())
    await asyncio.gather(
        *(_wait_for_errors(running, remaining) for running in runnings),
    )
    for running in runnings:
        running.transport.close()


@dataclass(eq=False)
class Supervisor:
    """Owns every command a run's sources start. :meth:`start` it before the
    sources start, and :meth:`aclose` it once they're closed, which stops and
    reaps whatever they left running."""

    cwd: str
    """Where a command runs unless its source sets its own directory: the
    config file's."""

    report_down: ReportDown = field(default=lambda _name, _error: None)

    _running: set[Running] = field(default_factory=set, init=False)
    """The commands started and not yet reaped."""

    _is_closing: bool = field(default=False, init=False)

    _preexec: Callable[[], None] | None = field(
        default_factory=_create_preexec,
        init=False,
    )

    def start(self, report_down: ReportDown) -> None:
        self.report_down = report_down

    async def spawn(
        self,
        argv: Sequence[str],
        *,
        label: str,
        cwd: str | None,
        env: Mapping[str, str],
    ) -> Running:
        """Starts ``argv`` in a process group of its own, in ``cwd``, or else
        :attr:`cwd`, with ``env`` as its whole environment, stdin from
        ``/dev/null``, and its stdout on a pipe. Raises :class:`OSError` for
        one that can't be started, such as a missing ``argv[0]``, and
        :class:`SupervisorClosedError` once closing has begun."""
        if self._is_closing:
            raise SupervisorClosedError(f'{label}: the run is ending')
        loop = asyncio.get_running_loop()
        protocol = _Protocol(loop)
        transport, _protocol = await loop.subprocess_exec(
            lambda: protocol,
            *argv,
            stdin=asyncio.subprocess.DEVNULL,
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.PIPE,
            cwd=cwd if cwd is not None else self.cwd,
            env=env,
            process_group=0,
            preexec_fn=self._preexec,
        )
        running = Running(transport, protocol, label)
        running.forwarding = asyncio.create_task(running.forward_errors())
        self._running.add(running)
        return running

    async def finish(self, running: Running) -> int:
        """Waits for a command to exit, sends whatever it left in its process
        group SIGKILL, waits for its stderr to close, up to :data:`GRACE`
        after, and returns its exit status, negative for a signal's
        number."""
        status = await running.wait()
        _signal(running, signal.SIGKILL)
        await _wait_for_errors(running, GRACE.total_seconds())
        running.transport.close()
        self._running.discard(running)
        return status

    async def stop(self, running: Running) -> None:
        """Sends a command's process group SIGTERM, and after
        :data:`GRACE`, SIGKILL to what's left of it, and reaps it."""
        _signal(running, signal.SIGTERM)
        await _settle([running])
        self._running.discard(running)

    def release(self, running: Running) -> None:
        """Lets go of a command whose source has stopped reading it, without
        waiting: one still running is sent SIGTERM, and :meth:`aclose` reaps
        it."""
        if running in self._running and running.returncode is None:
            _signal(running, signal.SIGTERM)

    async def aclose(self) -> None:
        """Refuses new starts, sends every command's process group SIGTERM at
        once, and after :data:`GRACE`, SIGKILL to what's left of each, and
        reaps them. Cancelled meanwhile, it sends SIGKILL at once."""
        self._is_closing = True
        runnings = list(self._running)
        for running in runnings:
            _signal(running, signal.SIGTERM)
        try:
            await _settle(runnings)
        except asyncio.CancelledError:
            for running in runnings:
                _signal(running, signal.SIGKILL)
                running.transport.close()
            raise
        self._running.clear()
