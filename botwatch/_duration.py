"""Durations as a config writes them, such as ``500ms``, ``5s``, ``55m``,
``1h`` or ``3d``."""

import pydantic
import re
from datetime import timedelta
from typing import Annotated

_DURATION_PATTERN = re.compile(r'(\d+(?:\.\d+)?)(ms|s|m|h|d)')

_DURATION_UNITS = {
    'ms': timedelta(milliseconds=1),
    's': timedelta(seconds=1),
    'm': timedelta(minutes=1),
    'h': timedelta(hours=1),
    'd': timedelta(days=1),
}


def _parse_duration(value: object) -> timedelta:
    """Parses text such as ``'500ms'``, ``'5s'``, ``'55m'``, ``'1h'`` or
    ``'3d'``. A timedelta passes through."""
    if isinstance(value, timedelta):
        duration = value
    elif isinstance(value, str) and (match := _DURATION_PATTERN.fullmatch(value)):
        try:
            duration = float(match[1]) * _DURATION_UNITS[match[2]]
        except OverflowError as error:
            raise ValueError(f'duration too long: {value}') from error
    else:
        raise ValueError(f'not a duration such as 5s or 55m: {value!r}')
    if duration % timedelta(milliseconds=1):
        raise ValueError(f'not a whole number of milliseconds: {value}')
    return duration


def format_duration(duration: timedelta) -> str:
    """Writes a duration in the largest unit up to hours that keeps it whole,
    so it reads back unchanged, even by a botwatch that doesn't read days."""
    milliseconds = duration // timedelta(milliseconds=1)
    unit, size = next(
        (unit, size)
        for unit, size in [('h', 3_600_000), ('m', 60_000), ('s', 1000), ('ms', 1)]
        if milliseconds % size == 0
    )
    return f'{milliseconds // size}{unit}' if milliseconds else '0s'


type Duration = Annotated[
    timedelta,
    pydantic.BeforeValidator(_parse_duration),
    pydantic.PlainSerializer(format_duration, when_used='json'),
]
"""A timedelta, written in a config as ``500ms``, ``5s``, ``55m``, ``1h`` or
``3d``."""


MAX_QUIET_AFTER = timedelta(days=36_500)
"""The longest ``quiet_after``, so that adding it to a time can't overflow."""
