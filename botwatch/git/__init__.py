"""Git sources: watch the commits that land on a ref of a local repository.

See :func:`watch`.
"""

from ._git import GitError
from ._git import resolve_full_name
from ._watch import DEFAULT_POLL_INTERVAL
from ._watch import MAX_COMMITS
from ._watch import CommitLanded
from ._watch import CommitsSkipped
from ._watch import GitEvent
from ._watch import GitState
from ._watch import Ref
from ._watch import RefForced
from ._watch import Sha
from ._watch import watch

__all__ = [
    'CommitLanded',
    'CommitsSkipped',
    'DEFAULT_POLL_INTERVAL',
    'GitError',
    'GitEvent',
    'GitState',
    'MAX_COMMITS',
    'Ref',
    'RefForced',
    'Sha',
    'resolve_full_name',
    'watch',
]
