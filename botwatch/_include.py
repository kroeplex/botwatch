"""Selecting records by their fields, and cutting them down to the fields
kept, for the file, Pub/Sub and command sources."""

import json
import pydantic
import re
from collections.abc import Mapping
from collections.abc import Sequence
from typing import Annotated
from typing import Any


def _check_path(path: str) -> str:
    if not path or any(not key for key in path.split('.')):
        raise ValueError(f'not a field path such as message.role: {path!r}')
    return path


type FieldPath = Annotated[str, pydantic.AfterValidator(_check_path)]
"""Dotted object keys, such as ``message.stop_reason``. A path doesn't go into
arrays, and a key that contains ``.`` can't be addressed."""


def _to_json_text(value: object) -> str:
    """A scalar as the text a pattern or a value is matched as: a string as it
    is, and a number, boolean or null as its JSON text."""
    if isinstance(value, str):
        text = value
    elif value is None or isinstance(value, bool | int | float):
        text = json.dumps(value)
    else:
        raise ValueError(f'not a scalar: {value!r}')
    return text


type Pattern = Annotated[
    re.Pattern[str],
    pydantic.BeforeValidator(
        lambda value: value if isinstance(value, re.Pattern) else _to_json_text(value),
    ),
]
"""A regular expression a value must match in full. One written as a number,
boolean or null is taken as its JSON text, such as ``false``."""


def _check_rule(rule: Mapping[str, re.Pattern[str]]) -> Mapping[str, re.Pattern[str]]:
    if not rule:
        raise ValueError('an include rule needs at least one field')
    return rule


type IncludeRule = Annotated[
    dict[FieldPath, Pattern],
    pydantic.AfterValidator(_check_rule),
]
"""Field paths, each with the pattern its value must match in full. A record
matches when every path exists and matches."""


def look_up(record: Mapping[str, Any], path: str) -> tuple[bool, Any]:
    """Whether ``path`` exists in ``record``, through objects only, and its
    value if so."""
    value: Any = record
    is_found = True
    for key in path.split('.'):
        is_found = is_found and isinstance(value, dict) and key in value
        value = value[key] if is_found else None
    return is_found, value


def _matches_value(value: Any, pattern: re.Pattern[str]) -> bool:
    """Whether a scalar value matches ``pattern`` in full; an object or array
    never does."""
    return not isinstance(value, dict | list) and (
        pattern.fullmatch(_to_json_text(value)) is not None
    )


def matches(record: Mapping[str, Any], rule: Mapping[str, re.Pattern[str]]) -> bool:
    """Whether every path in ``rule`` exists in ``record`` and its value
    matches its pattern."""
    return all(
        is_found and _matches_value(value, pattern)
        for path, pattern in rule.items()
        for is_found, value in [look_up(record, path)]
    )


def is_included(
    record: Mapping[str, Any],
    rules: Sequence[Mapping[str, re.Pattern[str]]],
) -> bool:
    """Whether ``record`` matches any of ``rules``, or there are none."""
    return not rules or any(matches(record, rule) for rule in rules)


def keep_fields(
    record: Mapping[str, Any],
    fields: Sequence[str] | None,
) -> dict[str, Any]:
    """``record`` with just the values at ``fields``, each nested as it was, or
    the whole of it without ``fields``. A path that's missing, or that runs
    through an array or a scalar, is left out."""
    kept: dict[str, Any]
    if fields is None:
        kept = dict(record)
    else:
        kept = {}
        for path in fields:
            is_found, value = look_up(record, path)
            if is_found:
                *parents, last = path.split('.')
                target = kept
                for key in parents:
                    target = target.setdefault(key, {})
                target[last] = value
    return kept
