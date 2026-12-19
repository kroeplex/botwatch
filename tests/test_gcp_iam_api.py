# pylint: disable=protected-access

import httpx
import logging
import pytest
from . import _fake_iam
from ._fake_iam import BUCKET
from ._fake_iam import MEMBER
from ._fake_iam import PROJECT
from ._fake_iam import UNTIL_JUNE
from ._fake_iam import VIEWER
from ._gcp_helpers import create_get_headers
from botwatch import _gcp
from botwatch import _utils
from botwatch import gcp_iam
from botwatch.gcp_iam import _api
from collections.abc import Mapping
from datetime import datetime
from datetime import timezone
from pytest_mock import MockerFixture


@pytest.fixture(autouse=True)
def _no_backoff(mocker: MockerFixture) -> None:
    mocker.patch.object(_utils.http, 'INITIAL_BACKOFF', 0.0)


async def _fetch(fake: _fake_iam.FakeIam, resource: str) -> _api.Policy:
    async with fake.create_client() as client:
        policy = await client.fetch_policy(resource)
    return policy


@pytest.mark.parametrize('resource', [PROJECT, BUCKET])
async def test_IamClient__fetch_policy(resource: str) -> None:
    fake = _fake_iam.FakeIam(now=_fake_iam.at(7))
    fake.grant(resource, VIEWER, condition=UNTIL_JUNE)

    policy = await _fetch(fake, resource)

    assert policy == _api.Policy(
        etag=fake.etag(resource),
        bindings=(
            _api.PolicyBinding(
                role=VIEWER,
                members=(MEMBER,),
                condition=_api.PolicyCondition(
                    title=UNTIL_JUNE.title,
                    expression=UNTIL_JUNE.expression,
                ),
            ),
        ),
        answered_at=_fake_iam.at(7),
    )


async def test_IamClient__fetch_policy__reads_a_project_through_resource_manager() -> (
    None
):
    fake = _fake_iam.FakeIam()

    await _fetch(fake, PROJECT)

    [request] = fake.requests
    assert request.method == 'POST'
    assert str(request.url) == (
        'https://cloudresourcemanager.googleapis.com/v3/projects/my-project'
        ':getIamPolicy'
    )


async def test_IamClient__fetch_policy__reads_a_bucket_through_cloud_storage() -> None:
    fake = _fake_iam.FakeIam()

    await _fetch(fake, BUCKET)

    [request] = fake.requests
    assert request.method == 'GET'
    assert str(request.url) == (
        'https://storage.googleapis.com/storage/v1/b/my-bucket/iam'
        '?optionsRequestedPolicyVersion=3'
    )


async def test_IamClient__fetch_policy__times_by_the_local_clock_without_a_date() -> (
    None
):
    def handle(_request: httpx.Request) -> httpx.Response:
        return httpx.Response(200, json={'etag': 'BwE=', 'bindings': []})

    before = datetime.now(timezone.utc)
    async with gcp_iam.IamClient(
        _fake_iam.FakeIam().create_client().get_headers,
        transport=httpx.MockTransport(handle),
    ) as client:
        policy = await client.fetch_policy(PROJECT)

    assert before <= policy.answered_at <= datetime.now(timezone.utc)
    assert policy.etag == 'BwE='


async def test_IamClient__fetch_policy__retries_transient_failures(
    caplog: pytest.LogCaptureFixture,
) -> None:
    fake = _fake_iam.FakeIam()
    fake.failures = [408, 429, 500, 503, httpx.ConnectError('refused')]

    with caplog.at_level(logging.WARNING):
        policy = await _fetch(fake, BUCKET)

    assert policy.etag == fake.etag(BUCKET)
    assert len(fake.requests) == 6
    assert caplog.text.count('retrying') == 5


async def test_IamClient__fetch_policy__refreshes_the_credentials_after_a_401(
    caplog: pytest.LogCaptureFixture,
) -> None:
    fake = _fake_iam.FakeIam()
    fake.failures = [401, 502, 401]

    with caplog.at_level(logging.WARNING):
        policy = await _fetch(fake, PROJECT)

    assert policy.etag == fake.etag(PROJECT)
    assert fake.refreshes == 2
    assert caplog.text.count('retrying') == 3


async def test_IamClient__fetch_policy__looks_again_for_missing_credentials() -> None:
    fake = _fake_iam.FakeIam(missing_credentials=gcp_iam.MAX_AUTH_FAILURES - 1)

    policy = await _fetch(fake, PROJECT)

    assert policy.etag == fake.etag(PROJECT)
    assert fake.refreshes == 0


@pytest.mark.parametrize(
    ('failures', 'missing_credentials', 'message', 'status'),
    [
        pytest.param([401] * 3, 0, 'HTTP 401: failed with 401', 401, id='401'),
        pytest.param([401, 401], 1, 'HTTP 401', 401, id='missing_then_401'),
        pytest.param([], 3, 'none found', None, id='missing'),
        pytest.param([403], 0, 'HTTP 403: failed with 403', 403, id='403'),
        pytest.param([400], 0, 'HTTP 400: failed with 400', 400, id='400'),
    ],
)
async def test_IamClient__fetch_policy__raises_lasting_failures(
    failures: list[int],
    missing_credentials: int,
    message: str,
    status: int | None,
) -> None:
    fake = _fake_iam.FakeIam(missing_credentials=missing_credentials)
    fake.failures = list(failures)

    with pytest.raises(gcp_iam.IamError, match=message) as raised:
        await _fetch(fake, PROJECT)

    assert raised.value.status == status
    assert not fake.failures


@pytest.mark.parametrize(
    ('resource', 'called'),
    [
        (PROJECT, 'http://127.0.0.1:8002/v3/projects/my-project:getIamPolicy'),
        (BUCKET, 'http://127.0.0.1:8003/storage/v1/b/my-bucket/iam'),
    ],
)
async def test_IamClient__fetch_policy__calls_the_base_urls_given(
    resource: str,
    called: str,
) -> None:
    requests: list[httpx.Request] = []

    def handle(request: httpx.Request) -> httpx.Response:
        requests.append(request)
        return httpx.Response(200, json={'etag': 'BwXyz'})

    async with gcp_iam.IamClient(
        create_get_headers(_fake_iam.FakeIam()),
        transport=httpx.MockTransport(handle),
        resource_manager_url='http://127.0.0.1:8002/v3',
        storage_url='http://127.0.0.1:8003/storage/v1/',
    ) as client:
        policy = await client.fetch_policy(resource)

    assert policy.etag == 'BwXyz'
    assert [str(request.url.copy_with(query=None)) for request in requests] == [
        called,
    ]


async def test_IamClient__fetch_policy__raises_a_rejected_refresh_on_the_third() -> (
    None
):
    calls: list[bool] = []

    async def get_headers(*, refresh: bool = False) -> dict[str, str]:
        calls.append(refresh)
        raise _gcp.CredentialsError('credentials: refresh failed')

    async with gcp_iam.IamClient(get_headers) as client:
        with pytest.raises(gcp_iam.IamError, match='refresh failed'):
            await client.fetch_policy(PROJECT)

    assert calls == [False] * gcp_iam.MAX_AUTH_FAILURES


async def test_IamClient__fetch_policy__retries_an_unreachable_refresh(
    caplog: pytest.LogCaptureFixture,
) -> None:
    fake = _fake_iam.FakeIam()
    client = fake.create_client()
    get_fake_headers = client.get_headers
    unreachable = gcp_iam.MAX_AUTH_FAILURES * 2

    async def get_headers(*, refresh: bool = False) -> Mapping[str, str]:
        nonlocal unreachable
        if unreachable:
            unreachable -= 1
            raise _gcp.CredentialsUnreachableError('credentials: unreachable')
        return await get_fake_headers(refresh=refresh)

    client.get_headers = get_headers
    with caplog.at_level(logging.WARNING):
        async with client:
            policy = await client.fetch_policy(PROJECT)

    assert policy.etag == fake.etag(PROJECT)
    assert caplog.text.count('unreachable; retrying') == gcp_iam.MAX_AUTH_FAILURES * 2


@pytest.mark.parametrize(
    ('resource', 'message', 'status'),
    [
        pytest.param(
            'projects/no-such-project',
            'HTTP 403: The caller does not have permission',
            403,
            id='project',
        ),
        pytest.param(
            'buckets/no-such-bucket',
            'HTTP 404: The specified bucket does not exist.',
            404,
            id='bucket',
        ),
    ],
)
async def test_IamClient__fetch_policy__raises_for_a_missing_resource(
    resource: str,
    message: str,
    status: int,
) -> None:
    fake = _fake_iam.FakeIam()

    with pytest.raises(gcp_iam.IamError, match=message) as raised:
        await _fetch(fake, resource)

    assert raised.value.status == status


async def test_IamClient__fetch_policy__raises_on_nonsense() -> None:
    def handle(_request: httpx.Request) -> httpx.Response:
        return httpx.Response(200, json={'bindings': [{'members': ['x']}]})

    async with gcp_iam.IamClient(
        _fake_iam.FakeIam().create_client().get_headers,
        transport=httpx.MockTransport(handle),
    ) as client:
        with pytest.raises(gcp_iam.IamError, match='role'):
            await client.fetch_policy(PROJECT)


async def test_IamClient__fetch_policy__rejects_another_collection() -> None:
    async with _fake_iam.FakeIam().create_client() as client:
        with pytest.raises(ValueError, match='not a project or a bucket'):
            await client.fetch_policy('folders/123')


@pytest.mark.parametrize(
    ('outcome', 'is_transient'),
    [
        (httpx.Response(408), True),
        (httpx.Response(429), True),
        (httpx.Response(500), True),
        (httpx.Response(503), True),
        (httpx.ReadTimeout('slow'), True),
        (httpx.Response(400), False),
        (httpx.Response(401), False),
        (httpx.Response(403), False),
        (httpx.Response(404), False),
    ],
)
def test_is_transient(outcome: _utils.http.Outcome, is_transient: bool) -> None:
    assert _api._is_transient(outcome) == is_transient
