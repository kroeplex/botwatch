"""A bucket's IAM policy changing over time, in tests."""

import asyncio
from . import _fake_iam
from ._fake_iam import BUCKET
from ._fake_iam import MEMBER
from ._fake_iam import OTHER
from botwatch import gcp_iam
from collections.abc import Sequence
from typing import Any

type _Triple = tuple[str, str, str | None]


def _create_role(number: int) -> str:
    return f'roles/custom.role{number}'


_REVOKED = 'roles/custom.revoked'
"""A role held from the start and revoked at the first step, so that a
removal is reported however polls fall."""

_STARTING_ROLES = (_create_role(0), _REVOKED)

_CONDITIONAL = 'roles/custom.conditional'

_UNTIL_JULY = gcp_iam.Condition(
    title='until-july',
    expression="request.time < timestamp('2027-07-01T00:00:00Z')",
)


def create_fake_iam() -> _fake_iam.FakeIam:
    """A fake whose bucket grants its starting roles to :data:`MEMBER` and
    :data:`OTHER`."""
    fake = _fake_iam.FakeIam()
    for role in _STARTING_ROLES:
        for member in [MEMBER, OTHER]:
            fake.grant(BUCKET, role, member)
    return fake


def list_starting_bindings(members: Sequence[str]) -> tuple[gcp_iam.Binding, ...]:
    """The bindings :func:`create_fake_iam` starts with, for ``members``."""
    return tuple(
        gcp_iam.Binding(role=role, member=member)
        for role in _STARTING_ROLES
        for member in members
    )


def list_iam_triples(fake: _fake_iam.FakeIam) -> set[_Triple]:
    """:data:`MEMBER`'s triples in the bucket's policy."""
    return {
        (
            str(binding['role']),
            MEMBER,
            condition['expression'] if isinstance(condition, dict) else None,
        )
        for binding in fake.policies[BUCKET]
        if MEMBER in binding['members']  # type: ignore[operator]
        for condition in [binding.get('condition')]
    }


async def grant_over_time(fake: _fake_iam.FakeIam, count: int) -> None:
    """Grants :data:`MEMBER` a role 20ms apart, each revoked three steps
    later, granting :data:`OTHER` the same each time. Of the roles held from
    the start, one is revoked and the other revoked and granted again, and a
    conditional grant is retitled and then has its expression changed."""
    for number in range(1, count + 1):
        await asyncio.sleep(0.02)
        if number == 1:
            fake.revoke(BUCKET, _REVOKED)
        for member in [MEMBER, OTHER]:
            fake.grant(BUCKET, _create_role(number), member)
        if number > 3:
            fake.revoke(BUCKET, _create_role(number - 3))
        if number in (2, 10):
            change = fake.revoke if number == 2 else fake.grant
            change(BUCKET, _create_role(0))
        if number == 3:
            fake.grant(BUCKET, _CONDITIONAL, condition=_fake_iam.UNTIL_JUNE)
        if number == 6:
            fake.retitle(BUCKET, _CONDITIONAL, 'renamed')
        if number == 9:
            renamed = _fake_iam.UNTIL_JUNE.model_copy(update={'title': 'renamed'})
            fake.revoke(BUCKET, _CONDITIONAL, condition=renamed)
            fake.grant(BUCKET, _CONDITIONAL, condition=_UNTIL_JULY)


def check_iam_events(events: Sequence[dict[str, Any]], final: set[_Triple]) -> None:
    """Checks the events a source watching :data:`MEMBER` on the bucket wrote,
    replays included, while :func:`grant_over_time` ran: each change still in
    place at a poll, once, so that each triple's events alternate between
    added and removed, from the starting roles to ``final``, and only
    :data:`MEMBER`'s, with at least one removal."""
    present = {(role, MEMBER, None) for role in _STARTING_ROLES}
    reported: list[str] = []
    seen: set[str] = set()
    for event in events:
        if event['id'] not in seen:
            seen.add(event['id'])
            condition = event['condition']
            triple = (
                event['role'],
                event['member'],
                condition['expression'] if condition is not None else None,
            )
            is_added = event['type'] == 'gcp_iam.binding_added'
            assert (triple in present) != is_added, event
            present ^= {triple}
            reported.append(event['type'])
    assert present == final
    assert {MEMBER} == {event['member'] for event in events}
    assert {'gcp_iam.binding_added', 'gcp_iam.binding_removed'} == set(reported)
