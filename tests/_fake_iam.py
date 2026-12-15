"""In-memory IAM policies of Google Cloud projects and buckets, served through
:class:`httpx.MockTransport` as Resource Manager v3 and the Cloud Storage JSON
API serve them."""

import base64
import email.utils
import httpx
import json
from ._gcp_helpers import create_get_headers
from botwatch import gcp_iam
from dataclasses import dataclass
from dataclasses import field
from datetime import datetime
from datetime import timedelta
from datetime import timezone

PROJECT = 'projects/my-project'

BUCKET = 'buckets/my-bucket'

MEMBER = 'user:alice@example.com'

OTHER = 'user:bob@example.com'

VIEWER = 'roles/storage.objectViewer'

CREATOR = 'roles/storage.objectCreator'

UNTIL_JUNE = gcp_iam.Condition(
    title='until-june',
    expression="request.time < timestamp('2027-06-01T00:00:00Z')",
)

_PROJECT_PREFIX = 'https://cloudresourcemanager.googleapis.com/v3/projects/'

_BUCKET_PREFIX = 'https://storage.googleapis.com/storage/v1/b/'


def at(second: int) -> datetime:
    """A time a few seconds into the policies' life."""
    return datetime(2026, 8, 1, 16, 0, tzinfo=timezone.utc) + timedelta(
        seconds=second,
    )


def _to_json(condition: gcp_iam.Condition | None) -> dict[str, str] | None:
    """A condition as the API writes it, with a description botwatch
    ignores."""
    return (
        {**condition.model_dump(), 'description': 'ignored'}
        if condition is not None
        else None
    )


@dataclass
class FakeIam:
    """The policy of each resource, by name, as the API's bindings, and its
    ``etag``, which changes on every write. A project or bucket with no policy
    doesn't exist: Resource Manager answers 403 for such a project, and Cloud
    Storage 404 for such a bucket."""

    policies: dict[str, list[dict[str, object]]] = field(
        default_factory=lambda: {PROJECT: [], BUCKET: []},
    )

    writes: dict[str, int] = field(default_factory=dict)
    """How many times each policy has been written, which its ``etag``
    encodes."""

    now: datetime = field(default_factory=lambda: at(0))
    """The API's clock, as the ``Date`` header gives it."""

    requests: list[httpx.Request] = field(default_factory=list)

    failures: list[int | httpx.TransportError] = field(default_factory=list)
    """Statuses, or network errors, to answer the next requests with, in turn,
    before serving any policy."""

    missing_credentials: int = 0
    """How many of the next calls find no credentials."""

    refreshes: int = 0
    """How many calls asked for the credentials refreshed."""

    def etag(self, resource: str) -> str:
        return base64.b64encode(
            f'policy-{self.writes.get(resource, 0)}'.encode(),
        ).decode()

    def write(self, resource: str) -> None:
        """Writes the policy unchanged, as a change to another principal's
        binding, or an audit config, would look to a source not watching it."""
        self.writes[resource] = self.writes.get(resource, 0) + 1

    def _find(
        self,
        resource: str,
        role: str,
        condition: gcp_iam.Condition | None,
    ) -> dict[str, object] | None:
        return next(
            (
                binding
                for binding in self.policies[resource]
                if binding['role'] == role
                and binding.get('condition') == _to_json(condition)
            ),
            None,
        )

    def grant(
        self,
        resource: str,
        role: str,
        member: str = MEMBER,
        condition: gcp_iam.Condition | None = None,
    ) -> None:
        binding = self._find(resource, role, condition)
        if binding is None:
            binding = {
                'role': role,
                'members': [],
                **({'condition': _to_json(condition)} if condition is not None else {}),
            }
            self.policies[resource].append(binding)
        members = binding['members']
        assert isinstance(members, list)
        members.append(member)
        self.write(resource)

    def revoke(
        self,
        resource: str,
        role: str,
        member: str = MEMBER,
        condition: gcp_iam.Condition | None = None,
    ) -> None:
        binding = self._find(resource, role, condition)
        assert binding is not None
        members = binding['members']
        assert isinstance(members, list)
        members.remove(member)
        if not members:
            self.policies[resource].remove(binding)
        self.write(resource)

    def retitle(self, resource: str, role: str, title: str) -> None:
        """Gives the role's conditional binding a new title."""
        [binding] = [
            binding
            for binding in self.policies[resource]
            if binding['role'] == role and 'condition' in binding
        ]
        condition = binding['condition']
        assert isinstance(condition, dict)
        condition['title'] = title
        self.write(resource)

    def _find_resource(self, request: httpx.Request) -> str:
        url = str(request.url.copy_with(query=None))
        if request.method == 'POST' and url.startswith(_PROJECT_PREFIX):
            assert url.endswith(':getIamPolicy')
            assert json.loads(request.content) == {
                'options': {'requestedPolicyVersion': 3},
            }
            resource = 'projects/' + url.removeprefix(_PROJECT_PREFIX).removesuffix(
                ':getIamPolicy',
            )
        else:
            assert request.method == 'GET' and url.startswith(_BUCKET_PREFIX)
            assert url.endswith('/iam')
            assert request.url.params['optionsRequestedPolicyVersion'] == '3'
            resource = 'buckets/' + url.removeprefix(_BUCKET_PREFIX).removesuffix(
                '/iam',
            )
        return resource

    def _serve(self, request: httpx.Request) -> httpx.Response:
        resource = self._find_resource(request)
        if resource in self.policies:
            response = httpx.Response(
                200,
                json={
                    'version': 3,
                    'etag': self.etag(resource),
                    'bindings': self.policies[resource],
                    'auditConfigs': [{'service': 'allServices'}],
                },
            )
        elif resource.startswith('projects/'):
            response = httpx.Response(
                403,
                json={
                    'error': {
                        'code': 403,
                        'message': 'The caller does not have' ' permission',
                    }
                },
            )
        else:
            response = httpx.Response(
                404,
                json={
                    'error': {
                        'code': 404,
                        'message': 'The specified bucket does' ' not exist.',
                    }
                },
            )
        return response

    def _handle(self, request: httpx.Request) -> httpx.Response:
        self.requests.append(request)
        assert request.headers['Authorization'] == 'Bearer ya29.test'
        failure = self.failures.pop(0) if self.failures else None
        if isinstance(failure, httpx.TransportError):
            raise failure
        response = (
            httpx.Response(
                failure,
                json={'error': {'code': failure, 'message': f'failed with {failure}'}},
            )
            if failure is not None
            else self._serve(request)
        )
        response.headers['Date'] = email.utils.format_datetime(self.now, usegmt=True)
        return response

    def create_client(self) -> gcp_iam.IamClient:
        return gcp_iam.IamClient(
            create_get_headers(self),
            transport=httpx.MockTransport(self._handle),
        )
