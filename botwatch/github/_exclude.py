"""Rules for events a GitHub source should skip."""

import pydantic
import re
from . import _watch
from typing import Self
from typing import assert_never

_WITHOUT_USER: frozenset[_watch.GitHubEventType] = frozenset(
    {'github.checks_concluded'},
)
"""The types of event with no login for a rule's ``user`` to match."""

_WITHOUT_TEXT: frozenset[_watch.GitHubEventType] = frozenset(
    {'github.state_changed', 'github.checks_concluded'},
)
"""The types of event with no text for a rule's ``text`` to match."""


class ExcludeRule(pydantic.BaseModel):
    """Matches an event when every field set here matches it, such as the
    caller's own, recognised by its type and login, or a text prefix."""

    model_config = pydantic.ConfigDict(extra='forbid', frozen=True)

    type: _watch.GitHubEventType | None = None
    """The event's type, such as ``github.head_changed`` for a push. A rule
    can't also name a field that events of this type lack."""

    user: str | None = None
    """The login of whoever posted the comment or review, committed the new
    head, or changed the state, in any case. A checks conclusion has no login,
    so it never matches."""

    text: re.Pattern[str] | None = None
    """A regular expression, searched for anywhere in a comment's or review's
    Markdown body, or a new head commit's message. A review with comments but
    no body, such as a lone reply on the diff, matches when every one of its
    comments does. A state change or checks conclusion has no text, so it never
    matches. Anchor it with ``^``; set flags inline, such as ``(?i)``."""

    @pydantic.model_validator(mode='after')
    def _check_some_field_is_set(self) -> Self:
        pattern = self.text.pattern if self.text is not None else None
        if not any((self.type, self.user, pattern)):
            raise ValueError('an exclude rule needs at least one field')
        return self

    @pydantic.model_validator(mode='after')
    def _check_the_type_has_each_field(self) -> Self:
        if self.user is not None and self.type in _WITHOUT_USER:
            raise ValueError(f'a {self.type} event has no user to match')
        if self.text is not None and self.type in _WITHOUT_TEXT:
            raise ValueError(f'a {self.type} event has no text to match')
        return self

    def _matches_text(self, event: _watch.GitHubEvent) -> bool:
        bodies: list[str]
        match event:
            case _watch.ReviewSubmitted() if not event.body and event.comments:
                bodies = [comment.body for comment in event.comments]
            case _watch.CommentPosted() | _watch.ReviewSubmitted():
                bodies = [event.body]
            case _watch.HeadChanged():
                bodies = [event.message]
            case _watch.StateChanged() | _watch.ChecksConcluded():
                bodies = []
            case _:
                assert_never(event)
        return self.text is None or (
            bool(bodies) and all(self.text.search(body) is not None for body in bodies)
        )

    def _matches_user(self, event: _watch.GitHubEvent) -> bool:
        login = event.user if not isinstance(event, _watch.ChecksConcluded) else None
        return self.user is None or (
            login is not None and login.casefold() == self.user.casefold()
        )

    def matches(self, event: _watch.GitHubEvent) -> bool:
        return (
            (self.type is None or event.type == self.type)
            and self._matches_user(event)
            and self._matches_text(event)
        )
