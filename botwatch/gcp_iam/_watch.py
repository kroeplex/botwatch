"""The ``gcp_iam`` source: the bindings that appear in and disappear from a
Google Cloud resource's IAM policy."""

import asyncio
import hashlib
import json
import pydantic
from .. import _source
from . import _api
from collections.abc import Iterable
from datetime import datetime
from datetime import timedelta
from typing import Annotated
from typing import ClassVar
from typing import Literal

DEFAULT_POLL_INTERVAL = timedelta(minutes=1)

type Resource = Annotated[
    str,
    pydantic.StringConstraints(
        pattern=(
            r'^(?:projects/(?:[a-z][-a-z0-9.]*[a-z0-9]:)?[a-z][-a-z0-9]{4,28}[a-z0-9]'
            r'|buckets/[a-z0-9][-a-z0-9._]{1,220}[a-z0-9])$'
        ),
    ),
]
"""A resource whose policy a source reads, as ``<collection>/<name>``:
``projects/<project-id>`` or ``buckets/<bucket>``."""

type Member = Annotated[str, pydantic.StringConstraints(pattern=r'^\S+$')]
"""A principal as a policy writes it, such as ``user:alice@example.com``,
``serviceAccount:…`` or ``allUsers``."""

_DIGEST_LENGTH = 16
"""The hex digits of a binding's digest in an event's ``id``."""


class Condition(pydantic.BaseModel):
    """What limits when a binding applies. Its ``expression`` is what it is:
    a retitle alone isn't a change."""

    model_config = pydantic.ConfigDict(extra='forbid', frozen=True)

    title: str

    expression: str
    """A CEL expression, such as ``request.time <
    timestamp('2027-06-01T00:00:00Z')``."""


class Binding(pydantic.BaseModel):
    """One principal's grant of one role, under one condition, if any: one
    of a policy's triples, (role, member, condition expression)."""

    model_config = pydantic.ConfigDict(extra='forbid', frozen=True)

    role: str

    member: str

    condition: Condition | None = None

    @property
    def triple(self) -> tuple[str, str, str | None]:
        """What identifies it: its role, member and condition expression."""
        return (
            self.role,
            self.member,
            self.condition.expression if self.condition is not None else None,
        )

    def compute_digest(self) -> str:
        """The first :data:`_DIGEST_LENGTH` hex digits of the SHA-256 of its
        triple, as the JSON array ``[role, member, expression]``."""
        text = json.dumps(list(self.triple), separators=(',', ':'))
        return hashlib.sha256(text.encode()).hexdigest()[:_DIGEST_LENGTH]


def _get_sort_key(binding: Binding) -> tuple[str, str, bool, str, str]:
    """By role and member, then by condition, unconditional first, and by
    title, so that of two bindings with one triple the first title wins."""
    condition = binding.condition
    return (
        binding.role,
        binding.member,
        condition is not None,
        condition.expression if condition is not None else '',
        condition.title if condition is not None else '',
    )


def select_bindings(
    bindings: Iterable[Binding],
    member: str | None,
) -> tuple[Binding, ...]:
    """``bindings``, or with ``member`` only that principal's, one per
    triple, sorted by role and member."""
    selected: dict[tuple[str, str, str | None], Binding] = {}
    for binding in sorted(bindings, key=_get_sort_key):
        if member is None or binding.member == member:
            selected.setdefault(binding.triple, binding)
    return tuple(selected.values())


class IamState(pydantic.BaseModel):
    """What a ``gcp_iam`` source has last reported or baselined: its
    resource's bindings, or with a member only that principal's, and how many
    of its polls have found a change."""

    model_config = pydantic.ConfigDict(extra='forbid', frozen=True)

    type: Literal['gcp_iam'] = 'gcp_iam'

    bindings: tuple[Binding, ...] = ()
    """One per triple, with its condition's title, sorted by role and
    member."""

    changes: int = pydantic.Field(default=0, ge=0)
    """How many of the source's polls have found a change, which numbers each
    one's events, so that no ``id`` repeats, even for a binding removed and
    granted again."""

    def describe(self) -> str:
        """Where the source is up to, for people."""
        noun = 'binding' if len(self.bindings) == 1 else 'bindings'
        return f'knowing {len(self.bindings)} {noun}'


class _BindingEvent(_source.Event):
    """A binding that appeared in or disappeared from a policy. Its ``id`` is
    ``<added|removed>:<n>:<digest>``, ``n`` numbering the polls that have
    found a change, and its ``time`` is when the poll that found it was
    answered."""

    resource: Resource

    role: str

    member: str

    condition: Condition | None
    """``None`` for an unconditional binding."""

    etag: str
    """The policy's at the poll that found it, for information."""

    VERB: ClassVar[str]
    """How its ``id`` starts: ``added`` or ``removed``."""


class BindingAdded(_BindingEvent):
    """A binding appeared: a role was granted to a member, under a condition
    if any."""

    type: Literal['gcp_iam.binding_added'] = 'gcp_iam.binding_added'

    VERB = 'added'


class BindingRemoved(_BindingEvent):
    """A binding disappeared: a grant was removed from the policy, or had its
    condition's expression changed. A condition that lapses leaves the policy
    as it was, so it isn't one."""

    type: Literal['gcp_iam.binding_removed'] = 'gcp_iam.binding_removed'

    VERB = 'removed'


type IamEvent = BindingAdded | BindingRemoved


def _create_event(
    kind: type[BindingAdded] | type[BindingRemoved],
    binding: Binding,
    *,
    number: int,
    resource: str,
    etag: str,
    time: datetime,
) -> IamEvent:
    """The event of ``kind`` for ``binding``, found by the ``number``\\ th
    poll to find a change."""
    return kind(
        id=f'{kind.VERB}:{number}:{binding.compute_digest()}',
        time=time,
        resource=resource,
        role=binding.role,
        member=binding.member,
        condition=binding.condition,
        etag=etag,
    )


def _list_bindings(policy: _api.Policy, member: str | None) -> tuple[Binding, ...]:
    """The policy's triples, or with ``member`` only that principal's."""
    return select_bindings(
        (
            Binding(
                role=binding.role,
                member=each_member,
                condition=(
                    Condition(
                        title=binding.condition.title,
                        expression=binding.condition.expression,
                    )
                    if binding.condition is not None
                    else None
                ),
            )
            for binding in policy.bindings
            for each_member in binding.members
        ),
        member,
    )


def _apply_poll(
    state: IamState,
    bindings: tuple[Binding, ...],
    *,
    resource: str,
    etag: str,
    time: datetime,
) -> _source.Update[IamState, IamEvent] | None:
    """The update a poll that found ``bindings`` makes from ``state``: each
    triple gone, then each one new, each sorted by role and member, and the
    new bindings, with the change counted; or ``None`` when no triple
    changed."""
    number = state.changes + 1
    before = {binding.triple for binding in state.bindings}
    after = {binding.triple for binding in bindings}
    events: list[IamEvent] = [
        *(
            _create_event(
                BindingRemoved,
                binding,
                number=number,
                resource=resource,
                etag=etag,
                time=time,
            )
            for binding in state.bindings
            if binding.triple not in after
        ),
        *(
            _create_event(
                BindingAdded,
                binding,
                number=number,
                resource=resource,
                etag=etag,
                time=time,
            )
            for binding in bindings
            if binding.triple not in before
        ),
    ]
    return (
        _source.Update(
            events=tuple(events),
            state=IamState(bindings=bindings, changes=number),
        )
        if events
        else None
    )


async def watch(
    client: _api.IamClient,
    resource: str,
    *,
    state: IamState | None,
    member: str | None = None,
    poll_interval: timedelta = DEFAULT_POLL_INTERVAL,
    once: bool = False,
) -> _source.Source[IamState, IamEvent]:
    """Watches the IAM policy of ``resource``, ``projects/<project-id>`` or
    ``buckets/<bucket>``, forever, or with ``once``, for one poll, reporting
    each binding that appears or disappears, or with ``member`` only that
    principal's.

    Starts from ``state``, or when it's ``None`` from the policy as its first
    poll finds it, reporting nothing. It first yields that state as a
    checkpoint, then polls every ``poll_interval``, once at once from a
    ``state``, and yields an update for each poll that finds a triple gone or
    new. Each poll is one getIamPolicy call.

    Raises :class:`IamError` for a call that fails in a way retrying won't
    fix, such as a permission denied or a missing bucket.
    """
    if state is None:
        policy = await client.fetch_policy(resource)
        current = IamState(bindings=_list_bindings(policy, member))
    else:
        current = state
    yield _source.Update(events=(), state=current)

    wait = poll_interval if state is None else timedelta(0)
    is_polling = state is not None or not once
    while is_polling:
        await asyncio.sleep(wait.total_seconds())
        policy = await client.fetch_policy(resource)
        update = _apply_poll(
            current,
            _list_bindings(policy, member),
            resource=resource,
            etag=policy.etag,
            time=policy.answered_at,
        )
        if update is not None:
            yield update
            current = update.state
        wait = poll_interval
        is_polling = not once
