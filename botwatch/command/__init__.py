"""Command sources: watch a command's output, polled or streamed.

See :func:`watch`.
"""

from ._settings import CommandSettings
from ._spec import DEFAULT_ID_FIELD
from ._spec import DEFAULT_MAX_LINE
from ._spec import DEFAULT_MAX_OUTPUT
from ._spec import DEFAULT_POLL_INTERVAL
from ._spec import DEFAULT_TIMEOUT
from ._spec import Argument
from ._spec import CommandFailedError
from ._spec import CommandSpec
from ._spec import Id
from ._spec import Name
from ._spec import Text
from ._spec import VariableName
from ._state import CommandEvent
from ._state import CommandState
from ._state import Format
from ._state import Mode
from ._state import OutputChanged
from ._state import RecordPrinted
from ._state import compute_output_digest
from ._supervisor import GRACE
from ._supervisor import ReportDown
from ._supervisor import Supervisor
from ._supervisor import SupervisorClosedError
from ._watch import watch

__all__ = [
    'Argument',
    'CommandEvent',
    'CommandFailedError',
    'CommandSettings',
    'CommandSpec',
    'CommandState',
    'DEFAULT_ID_FIELD',
    'DEFAULT_MAX_LINE',
    'DEFAULT_MAX_OUTPUT',
    'DEFAULT_POLL_INTERVAL',
    'DEFAULT_TIMEOUT',
    'Format',
    'GRACE',
    'Id',
    'Mode',
    'Name',
    'OutputChanged',
    'RecordPrinted',
    'ReportDown',
    'Supervisor',
    'SupervisorClosedError',
    'Text',
    'VariableName',
    'compute_output_digest',
    'watch',
]
