import asyncio
import io
import pytest
import threading
from botwatch import _utils


class _Stalled(io.StringIO):
    """Output whose reader stops draining it until :attr:`drained` is set."""

    def __init__(self) -> None:
        super().__init__()
        self.drained = threading.Event()

    def write(self, text: str) -> int:
        self.drained.wait()
        return super().write(text)


class _Gone(io.StringIO):
    """Output whose reader has gone after its first line."""

    def write(self, text: str) -> int:
        if self.getvalue():
            raise BrokenPipeError('the reader has gone')
        return super().write(text)


class _Broken(io.StringIO):
    """Output that fails in a way no stream should."""

    def write(self, text: str) -> int:
        raise ZeroDivisionError(text)


class Test_LineWriter:
    async def test__writes_lines_in_order(self) -> None:
        out = io.StringIO()
        writer = _utils.lines.LineWriter(out)

        for number in range(100):
            writer.write(f'{number}\n')
        await writer.drain()
        writer.close()

        assert out.getvalue().splitlines() == [str(number) for number in range(100)]

    async def test__never_holds_up_the_event_loop(self) -> None:
        out = _Stalled()
        writer = _utils.lines.LineWriter(out)
        writer.write('first\n')
        draining = asyncio.ensure_future(writer.drain())

        await asyncio.sleep(0.1)  # the loop runs on while the write is stuck
        is_stuck = not draining.done()
        out.drained.set()
        await asyncio.wait_for(draining, 1)
        writer.close()

        assert is_stuck
        assert out.getvalue() == 'first\n'

    async def test__raises_once_a_write_fails(self) -> None:
        out = _Gone()
        writer = _utils.lines.LineWriter(out)

        for line in ['first\n', 'second\n', 'third\n']:
            writer.write(line)
        with pytest.raises(BrokenPipeError):
            await writer.drain()
        writer.close()

        assert out.getvalue() == 'first\n'
        assert isinstance(writer.error, BrokenPipeError)

    async def test__raises_whatever_a_write_raised(self) -> None:
        writer = _utils.lines.LineWriter(_Broken())

        writer.write('first\n')
        with pytest.raises(ZeroDivisionError):
            await asyncio.wait_for(writer.drain(), 1)
        writer.close()

    async def test__drains_at_once_with_nothing_written(self) -> None:
        writer = _utils.lines.LineWriter(io.StringIO())

        await asyncio.wait_for(writer.drain(), 0.1)
        writer.close()
