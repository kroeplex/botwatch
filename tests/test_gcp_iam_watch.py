# pylint: disable=protected-access

import botwatch
import contextlib
import pytest
from . import _fake_iam
from ._fake_iam import BUCKET
from ._fake_iam import CREATOR
from ._fake_iam import MEMBER
from ._fake_iam import OTHER
from ._fake_iam import PROJECT
from ._fake_iam import UNTIL_JUNE
from ._fake_iam import VIEWER
from ._fake_iam import at
from botwatch import _utils
from botwatch import gcp_iam
from botwatch.gcp_iam import _watch
from collections.abc import AsyncIterator
from collections.abc import Sequence
from datetime import timedelta
from pytest_mock import MockerFixture

_NO_WAIT = timedelta(0)


@pytest.fixture(autouse=True)
def _no_backoff(mocker: MockerFixture) -> None:
    mocker.patch.object(_utils.http, 'INITIAL_BACKOFF', 0.0)


_UNTIL_JULY = gcp_iam.Condition(
    title='until-july',
    expression="request.time < timestamp('2027-07-01T00:00:00Z')",
)


def _binding(
    role: str,
    member: str = MEMBER,
    condition: gcp_iam.Condition | None = None,
) -> gcp_iam.Binding:
    return gcp_iam.Binding(role=role, member=member, condition=condition)


def _describe(events: Sequence[gcp_iam.IamEvent]) -> list[tuple[str, str, str]]:
    """Each event's type, role and member."""
    return [(event.type, event.role, event.member) for event in events]


_OWNER = 'roles/owner'

_ADDED = 'gcp_iam.binding_added'

_REMOVED = 'gcp_iam.binding_removed'


class Test_Binding:
    def test_triple(self) -> None:
        assert _binding(VIEWER, condition=UNTIL_JUNE).triple == (
            VIEWER,
            MEMBER,
            UNTIL_JUNE.expression,
        )
        assert _binding(VIEWER).triple == (VIEWER, MEMBER, None)

    def test_compute_digest__is_of_the_triple(self) -> None:
        retitled = UNTIL_JUNE.model_copy(update={'title': 'renamed'})

        digest = _binding(VIEWER, condition=UNTIL_JUNE).compute_digest()

        assert len(digest) == 16
        assert digest == _binding(VIEWER, condition=retitled).compute_digest()
        assert digest != _binding(VIEWER).compute_digest()
        assert digest != _binding(VIEWER, condition=_UNTIL_JULY).compute_digest()


class Test_select_bindings:
    def test__sorts_by_role_and_member(self) -> None:
        bindings = [_binding(VIEWER, OTHER), _binding(VIEWER), _binding(CREATOR)]

        assert gcp_iam.select_bindings(bindings, None) == (
            _binding(CREATOR),
            _binding(VIEWER),
            _binding(VIEWER, OTHER),
        )

    def test__keeps_only_the_member(self) -> None:
        bindings = [_binding(VIEWER, OTHER), _binding(VIEWER)]

        assert gcp_iam.select_bindings(bindings, MEMBER) == (_binding(VIEWER),)

    def test__keeps_one_binding_per_triple(self) -> None:
        retitled = UNTIL_JUNE.model_copy(update={'title': 'a-first'})
        bindings = [
            _binding(VIEWER, condition=UNTIL_JUNE),
            _binding(VIEWER, condition=retitled),
        ]

        assert gcp_iam.select_bindings(bindings, None) == (
            _binding(VIEWER, condition=retitled),
        )


def test_IamState__describe() -> None:
    assert gcp_iam.IamState().describe() == 'knowing 0 bindings'
    assert (
        gcp_iam.IamState(bindings=(_binding(VIEWER),), changes=3).describe()
        == 'knowing 1 binding'
    )


class Test_apply_poll:
    def test__reports_removals_then_additions(self) -> None:
        state = gcp_iam.IamState(
            bindings=(_binding(CREATOR), _binding(VIEWER)),
            changes=4,
        )
        found = (_binding(CREATOR, OTHER), _binding(VIEWER), _binding(_OWNER))

        update = _watch._apply_poll(
            state,
            found,
            resource=BUCKET,
            etag='BwE=',
            time=at(5),
        )

        assert update is not None
        assert _describe(update.events) == [
            (_REMOVED, CREATOR, MEMBER),
            (_ADDED, CREATOR, OTHER),
            (_ADDED, _OWNER, MEMBER),
        ]
        assert [event.id for event in update.events] == [
            f'removed:5:{_binding(CREATOR).compute_digest()}',
            f'added:5:{_binding(CREATOR, OTHER).compute_digest()}',
            f'added:5:{_binding(_OWNER).compute_digest()}',
        ]
        assert {
            (event.resource, event.etag, event.time) for event in update.events
        } == {
            (BUCKET, 'BwE=', at(5)),
        }
        assert update.state == gcp_iam.IamState(bindings=found, changes=5)

    def test__without_a_change_yields_nothing(self) -> None:
        state = gcp_iam.IamState(bindings=(_binding(VIEWER, condition=UNTIL_JUNE),))
        retitled = UNTIL_JUNE.model_copy(update={'title': 'renamed'})

        update = _watch._apply_poll(
            state,
            (_binding(VIEWER, condition=retitled),),
            resource=BUCKET,
            etag='BwE=',
            time=at(5),
        )

        assert update is None


type _Source = botwatch.Source[gcp_iam.IamState, gcp_iam.IamEvent]


@contextlib.asynccontextmanager
async def _watching(
    fake: _fake_iam.FakeIam,
    resource: str,
    *,
    state: gcp_iam.IamState | None = None,
    member: str | None = MEMBER,
) -> AsyncIterator[_Source]:
    """A source on ``fake`` that polls without waiting."""
    async with fake.create_client() as client:
        source = gcp_iam.watch(
            client,
            resource,
            state=state,
            member=member,
            poll_interval=_NO_WAIT,
        )
        async with contextlib.aclosing(source):
            yield source


async def _poll_once(
    fake: _fake_iam.FakeIam,
    resource: str,
    state: gcp_iam.IamState,
) -> list[gcp_iam.IamEvent]:
    """The events of one poll from ``state``."""
    async with fake.create_client() as client:
        updates = [
            update
            async for update in gcp_iam.watch(
                client,
                resource,
                state=state,
                member=MEMBER,
                once=True,
            )
        ]
    return [event for update in updates for event in update.events]


_RESOURCES = pytest.mark.parametrize('resource', [PROJECT, BUCKET])


class Test_watch:
    @_RESOURCES
    async def test__starts_from_the_policy_silently(self, resource: str) -> None:
        fake = _fake_iam.FakeIam()
        fake.grant(resource, VIEWER)
        fake.grant(resource, VIEWER, OTHER)

        async with _watching(fake, resource) as source:
            checkpoint = await anext(source)

        assert not checkpoint.events
        assert checkpoint.state == gcp_iam.IamState(bindings=(_binding(VIEWER),))
        assert len(fake.requests) == 1

    @_RESOURCES
    async def test__reports_a_grant_and_its_revocation(self, resource: str) -> None:
        fake = _fake_iam.FakeIam()

        async with _watching(fake, resource) as source:
            await anext(source)
            fake.now = at(10)
            fake.grant(resource, VIEWER, condition=UNTIL_JUNE)
            granted = await anext(source)
            granted_etag = fake.etag(resource)
            fake.now = at(20)
            fake.revoke(resource, VIEWER, condition=UNTIL_JUNE)
            revoked = await anext(source)

        binding = _binding(VIEWER, condition=UNTIL_JUNE)
        assert granted.events == (
            gcp_iam.BindingAdded(
                id=f'added:1:{binding.compute_digest()}',
                time=at(10),
                resource=resource,
                role=VIEWER,
                member=MEMBER,
                condition=UNTIL_JUNE,
                etag=granted_etag,
            ),
        )
        assert granted.state == gcp_iam.IamState(bindings=(binding,), changes=1)
        assert revoked.events == (
            gcp_iam.BindingRemoved(
                id=f'removed:2:{binding.compute_digest()}',
                time=at(20),
                resource=resource,
                role=VIEWER,
                member=MEMBER,
                condition=UNTIL_JUNE,
                etag=fake.etag(resource),
            ),
        )
        assert revoked.state == gcp_iam.IamState(changes=2)

    async def test__reports_from_its_state_what_it_has_not_seen(self) -> None:
        fake = _fake_iam.FakeIam()
        fake.grant(BUCKET, VIEWER)
        fake.grant(BUCKET, CREATOR)

        async with _watching(
            fake,
            BUCKET,
            state=gcp_iam.IamState(bindings=(_binding(CREATOR),)),
        ) as source:
            checkpoint = await anext(source)
            update = await anext(source)

        assert checkpoint.state == gcp_iam.IamState(bindings=(_binding(CREATOR),))
        assert _describe(update.events) == [(_ADDED, VIEWER, MEMBER)]

    async def test__reports_a_changed_condition_as_a_removal_and_an_addition(
        self,
    ) -> None:
        fake = _fake_iam.FakeIam()
        fake.grant(BUCKET, VIEWER, condition=UNTIL_JUNE)
        state = gcp_iam.IamState(bindings=(_binding(VIEWER, condition=UNTIL_JUNE),))
        fake.revoke(BUCKET, VIEWER, condition=UNTIL_JUNE)
        fake.grant(BUCKET, VIEWER, condition=_UNTIL_JULY)

        events = await _poll_once(fake, BUCKET, state)

        assert [(event.type, event.condition) for event in events] == [
            (_REMOVED, UNTIL_JUNE),
            (_ADDED, _UNTIL_JULY),
        ]

    async def test__reports_no_retitle(self) -> None:
        fake = _fake_iam.FakeIam()
        fake.grant(BUCKET, VIEWER, condition=UNTIL_JUNE)
        retitled = UNTIL_JUNE.model_copy(update={'title': 'renamed'})

        async with _watching(fake, BUCKET) as source:
            await anext(source)
            fake.retitle(BUCKET, VIEWER, 'renamed')
            fake.grant(BUCKET, CREATOR)
            update = await anext(source)

        assert _describe(update.events) == [(_ADDED, CREATOR, MEMBER)]
        assert update.state.bindings == (
            _binding(CREATOR),
            _binding(VIEWER, condition=retitled),
        )

    async def test__yields_nothing_for_a_retitle_alone(self) -> None:
        fake = _fake_iam.FakeIam()
        fake.grant(BUCKET, VIEWER, condition=UNTIL_JUNE)
        state = gcp_iam.IamState(bindings=(_binding(VIEWER, condition=UNTIL_JUNE),))
        fake.retitle(BUCKET, VIEWER, 'renamed')

        assert not await _poll_once(fake, BUCKET, state)

    async def test__gives_a_binding_granted_again_a_new_id(self) -> None:
        fake = _fake_iam.FakeIam()

        async with _watching(fake, PROJECT) as source:
            await anext(source)
            ids: list[str] = []
            for change in [fake.grant, fake.revoke, fake.grant]:
                change(PROJECT, VIEWER)
                ids.extend(event.id for event in (await anext(source)).events)

        digest = _binding(VIEWER).compute_digest()
        assert ids == [f'added:1:{digest}', f'removed:2:{digest}', f'added:3:{digest}']

    async def test__reports_only_the_members_bindings(self) -> None:
        fake = _fake_iam.FakeIam()
        state = gcp_iam.IamState()
        fake.grant(BUCKET, VIEWER, OTHER)
        fake.grant(BUCKET, CREATOR, OTHER)

        assert not await _poll_once(fake, BUCKET, state)

        fake.grant(BUCKET, VIEWER)
        events = await _poll_once(fake, BUCKET, state)

        assert _describe(events) == [(_ADDED, VIEWER, MEMBER)]

    async def test__keeps_only_the_members_bindings(self) -> None:
        fake = _fake_iam.FakeIam()

        async with _watching(fake, BUCKET) as source:
            await anext(source)
            fake.grant(BUCKET, VIEWER, OTHER)
            fake.grant(BUCKET, VIEWER)
            update = await anext(source)

        assert update.state.bindings == (_binding(VIEWER),)

    async def test__without_a_member_watches_every_binding(self) -> None:
        fake = _fake_iam.FakeIam()

        async with _watching(fake, PROJECT, member=None) as source:
            await anext(source)
            fake.grant(PROJECT, VIEWER, OTHER)
            fake.grant(PROJECT, VIEWER)
            update = await anext(source)

        assert _describe(update.events) == [
            (_ADDED, VIEWER, MEMBER),
            (_ADDED, VIEWER, OTHER),
        ]

    async def test__yields_nothing_for_a_write_that_changes_no_binding(self) -> None:
        fake = _fake_iam.FakeIam()
        fake.grant(BUCKET, VIEWER)
        state = gcp_iam.IamState(bindings=(_binding(VIEWER),), changes=1)
        fake.write(BUCKET)

        assert not await _poll_once(fake, BUCKET, state)

    async def test__retries_a_server_error(self) -> None:
        fake = _fake_iam.FakeIam()

        async with _watching(fake, BUCKET) as source:
            await anext(source)
            fake.failures = [503]
            fake.grant(BUCKET, VIEWER)
            update = await anext(source)

        assert _describe(update.events) == [(_ADDED, VIEWER, MEMBER)]

    @pytest.mark.parametrize(
        ('resource', 'status'),
        [('projects/no-such-project', 403), ('buckets/no-such-bucket', 404)],
    )
    async def test__fails_its_baseline(self, resource: str, status: int) -> None:
        fake = _fake_iam.FakeIam()

        async with _watching(fake, resource) as source:
            with pytest.raises(gcp_iam.IamError) as raised:
                await anext(source)

        assert raised.value.status == status

    async def test__fails_on_a_denied_poll(self) -> None:
        fake = _fake_iam.FakeIam()

        async with _watching(fake, PROJECT) as source:
            await anext(source)
            fake.failures = [403]
            with pytest.raises(gcp_iam.IamError, match='HTTP 403'):
                await anext(source)

    async def test__fails_without_credentials(self) -> None:
        fake = _fake_iam.FakeIam(missing_credentials=gcp_iam.MAX_AUTH_FAILURES)

        async with _watching(fake, PROJECT) as source:
            with pytest.raises(gcp_iam.IamError, match='none found'):
                await anext(source)

        assert not fake.requests
