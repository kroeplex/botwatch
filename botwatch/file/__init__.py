"""File sources: watch the records appended to a JSON-lines file.

See :func:`watch`.
"""

from .._include import FieldPath
from .._include import IncludeRule
from .._include import Pattern
from ._watch import DEFAULT_MAX_LINE
from ._watch import DEFAULT_POLL_INTERVAL
from ._watch import FileEvent
from ._watch import FileState
from ._watch import NotRegularFileError
from ._watch import PendingRewind
from ._watch import RecordAppended
from ._watch import RewindReason
from ._watch import Rewound
from ._watch import watch

__all__ = [
    'DEFAULT_MAX_LINE',
    'DEFAULT_POLL_INTERVAL',
    'FieldPath',
    'FileEvent',
    'FileState',
    'IncludeRule',
    'NotRegularFileError',
    'Pattern',
    'PendingRewind',
    'RecordAppended',
    'RewindReason',
    'Rewound',
    'watch',
]
