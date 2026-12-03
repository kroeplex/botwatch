# pylint: disable=protected-access

import pydantic
import pytest
import re
import typing
from . import _fake_github
from botwatch import github
from botwatch.github import _exclude


def _review(body: str, comments: list[str]) -> github.ReviewSubmitted:
    return github.ReviewSubmitted(
        id='review-1',
        time=_fake_github.at(1),
        repo=_fake_github.REPO,
        pull=_fake_github.PULL,
        user='Octo-Bot',
        state='COMMENTED',
        body=body,
        url='https://github.com/',
        comments=tuple(
            github.ReviewComment(
                id=number,
                path='README.md',
                line=1,
                in_reply_to=None,
                body=comment,
                url='https://github.com/',
            )
            for number, comment in enumerate(comments)
        ),
    )


@pytest.mark.parametrize(
    ('rule', 'review', 'matches'),
    [
        (github.ExcludeRule(user='octo-bot'), _review('', []), True),
        (github.ExcludeRule(user='octocat'), _review('', []), False),
        (github.ExcludeRule(text=re.compile('^🤖')), _review('🤖 done', []), True),
        (
            github.ExcludeRule(text=re.compile('^🤖')),
            _review('', ['🤖 a', '🤖 b']),
            True,
        ),
        (github.ExcludeRule(text=re.compile('^🤖')), _review('', ['🤖 a', 'b']), False),
        (github.ExcludeRule(text=re.compile('^🤖')), _review('', []), False),
    ],
)
def test_ExcludeRule__matches(
    rule: github.ExcludeRule,
    review: github.ReviewSubmitted,
    matches: bool,
) -> None:
    assert rule.matches(review) is matches


_PUSH = github.HeadChanged(
    id='head-a-b',
    time=_fake_github.at(1),
    repo=_fake_github.REPO,
    pull=_fake_github.PULL,
    user='Octo-Bot',
    before='a',
    after='b',
    message='[bot] Fix it',
    url='https://github.com/',
)


@pytest.mark.parametrize(
    ('rule', 'matches'),
    [
        (github.ExcludeRule(user='octo-bot'), True),
        (github.ExcludeRule(text=re.compile(r'^\[bot\]')), True),
        (github.ExcludeRule(user='octo-bot', text=re.compile('^human')), False),
        (github.ExcludeRule(type='github.head_changed'), True),
        (github.ExcludeRule(type='github.comment_posted'), False),
        (github.ExcludeRule(type='github.head_changed', user='octo-bot'), True),
        (github.ExcludeRule(type='github.head_changed', user='octocat'), False),
    ],
)
def test_ExcludeRule__matches_a_push_by_type_committer_and_message(
    rule: github.ExcludeRule,
    matches: bool,
) -> None:
    assert rule.matches(_PUSH) is matches


def test_ExcludeRule__matches_a_checks_conclusion_by_type_alone() -> None:
    concluded = github.ChecksConcluded(
        id='checks-1-a',
        time=_fake_github.at(1),
        repo=_fake_github.REPO,
        pull=_fake_github.PULL,
        head='a',
        conclusion='success',
        failed=(),
        pending=(),
        url='https://github.com/',
    )

    assert github.ExcludeRule(type='github.checks_concluded').matches(concluded)
    assert not github.ExcludeRule(user='octo-bot').matches(concluded)
    assert not github.ExcludeRule(text=re.compile('.*')).matches(concluded)


@pytest.mark.parametrize(
    'rule',
    [
        pytest.param({'type': 'github.push'}, id='unknown-type'),
        pytest.param(
            {'type': 'github.checks_concluded', 'user': 'octo-bot'},
            id='checks-with-user',
        ),
        pytest.param(
            {'type': 'github.checks_concluded', 'text': '^🤖'},
            id='checks-with-text',
        ),
        pytest.param(
            {'type': 'github.state_changed', 'text': '^🤖'},
            id='state-with-text',
        ),
    ],
)
def test_ExcludeRule__rejects_a_rule_that_cannot_match(rule: dict[str, str]) -> None:
    with pytest.raises(pydantic.ValidationError):
        github.ExcludeRule.model_validate(rule)


_EVENT_MODELS = typing.get_args(github.GitHubEvent.__value__)


def _types_without(*fields: str) -> set[str]:
    """The types of event whose model has none of ``fields``."""
    return {
        model.model_fields['type'].default
        for model in _EVENT_MODELS
        if not any(field in model.model_fields for field in fields)
    }


def test_ExcludeRule__knows_which_types_lack_each_field() -> None:
    assert _exclude._WITHOUT_USER == _types_without('user')
    assert _exclude._WITHOUT_TEXT == _types_without('body', 'message')


def test_GitHubEventType__names_each_event_type() -> None:
    event_types = pydantic.TypeAdapter(github.GitHubEventType).json_schema()['enum']

    assert set(event_types) == {
        model.model_fields['type'].default for model in _EVENT_MODELS
    }
