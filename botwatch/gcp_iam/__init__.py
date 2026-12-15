"""Google Cloud IAM sources: watch the bindings in a project's or a bucket's
IAM policy.

See :func:`watch`.
"""

from .._gcp import MAX_AUTH_FAILURES
from ._api import SCOPE
from ._api import IamClient
from ._api import IamError
from ._watch import DEFAULT_POLL_INTERVAL
from ._watch import Binding
from ._watch import BindingAdded
from ._watch import BindingRemoved
from ._watch import Condition
from ._watch import IamEvent
from ._watch import IamState
from ._watch import Member
from ._watch import Resource
from ._watch import select_bindings
from ._watch import watch

__all__ = [
    'Binding',
    'BindingAdded',
    'BindingRemoved',
    'Condition',
    'DEFAULT_POLL_INTERVAL',
    'IamClient',
    'IamError',
    'IamEvent',
    'IamState',
    'MAX_AUTH_FAILURES',
    'Member',
    'Resource',
    'SCOPE',
    'select_bindings',
    'watch',
]
