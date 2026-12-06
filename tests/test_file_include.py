"""Selecting a file source's records, and cutting them to their fields."""

import pydantic
import pytest
import re
import yaml
from botwatch import _config
from botwatch.file import _include
from typing import Any

_RECORD = {
    'type': 'assistant',
    'isSidechain': False,
    'turn': 3,
    'cost': 1.5,
    'parent': None,
    'tags': ['a'],
    'message': {'role': 'assistant', 'stop_reason': 'end_turn', 'usage': {}},
}


def _load_rules(text: str) -> tuple[dict[str, re.Pattern[str]], ...]:
    """The include rules of a file source written in YAML."""
    source = _config.FileSourceConfig.model_validate(
        {'type': 'file', 'path': '/log.jsonl', 'include': yaml.safe_load(text)},
    )
    return source.include


@pytest.mark.parametrize(
    ('rules', 'is_included'),
    [
        ('[]', True),
        ('[{type: assistant}]', True),
        ('[{type: assist}]', False),  # matched in full
        ('[{type: assist.*}]', True),
        ('[{isSidechain: false}]', True),
        ('[{isSidechain: true}]', False),
        ("[{isSidechain: 'false'}]", True),
        ('[{turn: 3}]', True),
        ('[{turn: 3.0}]', False),  # the JSON text of 3 is 3
        ('[{cost: 1.5}]', True),
        ('[{parent: null}]', True),
        ('[{message.stop_reason: end_turn}]', True),
        ('[{message.stop_reason: end_turn, type: user}]', False),
        ('[{type: user}, {message.role: assistant}]', True),
        ('[{missing: .*}]', False),
        ('[{message.role.name: .*}]', False),  # through a scalar
        ('[{tags: .*}]', False),  # an array never matches
        ('[{message.usage: .*}]', False),  # nor does an object
        ('[{tags.0: a}]', False),  # paths don't go into arrays
    ],
)
def test_is_included(rules: str, is_included: bool) -> None:
    assert _include.is_included(_RECORD, _load_rules(rules)) == is_included


@pytest.mark.parametrize(
    'rules',
    [
        '[{}]',
        '[{type: [assistant]}]',
        '[{type: {a: 1}}]',
        "[{'message..role': x}]",
        "[{'.role': x}]",
        '[{type: (}]',
        '{type: assistant}',
    ],
)
def test_IncludeRule__rejects_invalid(rules: str) -> None:
    with pytest.raises(pydantic.ValidationError):
        _load_rules(rules)


def test_IncludeRule__writes_a_scalar_pattern_as_text() -> None:
    source = _config.FileSourceConfig(
        type='file',
        path='/log.jsonl',
        include=({'isSidechain': False, 'turn': 3},),  # type: ignore[dict-item]
    )

    assert source.model_dump(mode='json')['include'] == [
        {'isSidechain': 'false', 'turn': '3'},
    ]


@pytest.mark.parametrize(
    ('fields', 'kept'),
    [
        (None, _RECORD),
        ([], {}),
        (['type', 'turn'], {'type': 'assistant', 'turn': 3}),
        (
            ['message.role', 'message.usage'],
            {'message': {'role': 'assistant', 'usage': {}}},
        ),
        (['message', 'message.role'], {'message': _RECORD['message']}),
        (['missing', 'tags.0', 'type.name'], {}),
    ],
)
def test_keep_fields(fields: list[str] | None, kept: dict[str, Any]) -> None:
    assert _include.keep_fields(_RECORD, fields) == kept
