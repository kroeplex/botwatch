import pytest
from botwatch import _quiet
from datetime import datetime
from datetime import timedelta
from datetime import timezone

_QUIET_AFTER = timedelta(days=3)

_AT = datetime(2026, 8, 1, 16, tzinfo=timezone.utc)


def _days(count: float) -> datetime:
    return _AT + timedelta(days=count)


@pytest.mark.parametrize(
    ('reported', 'due'),
    [
        (None, _days(3)),
        (_days(3), _days(6)),
        (_days(4.5), _days(7.5)),  # made late, by the next run that woke
        (_days(-1), _days(3)),  # made in an earlier quiet stretch
    ],
    ids=['first', 'after-a-report', 'after-a-late-report', 'after-activity'],
)
def test_Activity__find_due(reported: datetime | None, due: datetime) -> None:
    activity = _quiet.Activity(at=_AT, reported=reported)

    assert activity.find_due(_QUIET_AFTER) == due


@pytest.mark.parametrize(
    ('now', 'due'),
    [
        (_days(2.9), None),
        (_days(3), _days(3)),
        (_days(30), _days(3)),  # a long gap still yields one report
    ],
)
def test_Activity__report(now: datetime, due: datetime | None) -> None:
    report = _quiet.Activity(at=_AT).report(_QUIET_AFTER, now)

    assert report == (
        _quiet.SourceQuiet(
            id='2026-08-04T16:00:00.000Z',
            time=due,
            quiet_since=_AT,
            due=due,
        )
        if due is not None
        else None
    )


def test_Activity__round_trips_through_json() -> None:
    activity = _quiet.Activity(at=_AT, reported=_days(3.5))

    document = activity.model_dump(mode='json')

    assert document == {
        'at': '2026-08-01T16:00:00.000Z',
        'reported': '2026-08-05T04:00:00.000Z',
    }
    assert _quiet.Activity.model_validate(document) == activity
    assert _quiet.Activity(at=_AT).model_dump(mode='json') == {
        'at': '2026-08-01T16:00:00.000Z',
    }


def test_get_now__keeps_what_a_state_file_keeps() -> None:
    now = _quiet.get_now()

    assert now.microsecond % 1000 == 0
    assert now.tzinfo == timezone.utc
