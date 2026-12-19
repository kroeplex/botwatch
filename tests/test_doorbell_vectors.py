"""The doorbell contract's test vectors, ``docs/doorbell-vectors.json``, checked
against ``slack.doorbells``, so that the contract and the code agree."""

import pydantic
import pytest
from botwatch import slack
from pathlib import Path
from typing import TypedDict

_VECTORS_PATH = Path(__file__).parent.parent / 'docs' / 'doorbell-vectors.json'


class _Vector(TypedDict):
    """An Events API event, and the rings a publisher sends for it."""

    name: str

    event: dict[str, object]

    rings: list[dict[str, str]]
    """Each ring's Pub/Sub attributes, top level first."""


def _load_vectors() -> list[object]:
    vectors = pydantic.TypeAdapter(list[_Vector]).validate_json(
        _VECTORS_PATH.read_bytes(),
    )
    return [pytest.param(vector, id=vector['name']) for vector in vectors]


_VECTORS = _load_vectors()


@pytest.mark.parametrize('vector', _VECTORS)
def test_doorbells__rings_as_the_vectors_say(vector: _Vector) -> None:
    assert slack.doorbells(vector['event']) == vector['rings']


@pytest.mark.parametrize('vector', _VECTORS)
def test_parse_doorbell__reads_the_vectors_rings(vector: _Vector) -> None:
    assert [slack.parse_doorbell(ring) for ring in vector['rings']] == [
        slack.Ring(
            conversation=ring['conversation'],
            thread_ts=ring.get('thread_ts'),
            ts=ring['ts'],
            edited=ring.get('edited'),
        )
        for ring in vector['rings']
    ]
