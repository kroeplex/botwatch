import pydantic
import pytest
import re
import yaml
from botwatch import _config
from botwatch import file
from botwatch import git
from botwatch import github
from botwatch import slack
from botwatch.pubsub import DEFAULT_MAX_MESSAGE
from botwatch.pubsub import PubSubState
from datetime import datetime
from datetime import timedelta
from datetime import timezone
from pathlib import Path


class Test_Config__load:
    def test__reads_yaml(self, tmp_path: Path) -> None:
        path = tmp_path / 'watch.yaml'
        path.write_text(
            'quiet_timeout: 55m\n'
            'linger: 500ms\n'
            'sources:\n'
            '  - type: slack\n'
            '    conversation: C0123456789\n'
            '  - type: slack\n'
            '    conversation: C0123456789\n'
            "    thread_ts: '1785600000.000200'\n"
            '    poll_interval: 15s\n'
            '    exclude:\n'
            '      - user: U0BOT\n'
            "      - text: '^\\[op 1\\]'\n",
        )

        config = _config.Config.load(path)

        assert config.quiet_timeout == timedelta(minutes=55)
        assert config.linger == timedelta(milliseconds=500)
        assert [source.key for source in config.sources] == [
            'slack:C0123456789',
            'slack:C0123456789/1785600000.000200',
        ]
        assert isinstance(config.sources[1], _config.SlackSourceConfig)
        assert config.sources[1].poll_interval == timedelta(seconds=15)
        assert config.sources[1].exclude == (
            slack.ExcludeRule(user='U0BOT'),
            slack.ExcludeRule(text=re.compile(r'^\[op 1\]')),
        )

    def test__reads_json(self, tmp_path: Path) -> None:
        path = tmp_path / 'watch.json'
        path.write_text('{"sources": [{"type": "slack", "conversation": "C1"}]}')

        config = _config.Config.load(path)

        assert config.quiet_timeout == timedelta(minutes=20)
        assert [source.key for source in config.sources] == ['slack:C1']

    def test__reads_github_sources(self, tmp_path: Path) -> None:
        path = tmp_path / 'watch.yaml'
        path.write_text(
            'sources:\n'
            '  - type: github\n'
            '    repo: octo-org/octo-repo\n'
            '    pull: 26\n'
            '    exclude: [{user: octobot}]\n',
        )

        config = _config.Config.load(path)

        assert [source.key for source in config.sources] == [
            'github:octo-org/octo-repo#26',
        ]
        assert isinstance(config.sources[0], _config.GitHubSourceConfig)
        assert config.sources[0].poll_interval == timedelta(minutes=1)


@pytest.mark.parametrize(
    'document',
    [
        {'sources': [{'type': 'slack', 'conversation': 'C1'}] * 2},
        {'sources': [{'type': 'git', 'conversation': 'C1'}]},
        {'sources': [{'type': 'slack', 'conversation': 'C1', 'thread_ts': '1'}]},
        {'sources': [{'type': 'slack', 'conversation': 'C1', 'channel': 'C2'}]},
        {'linger': 'soon'},
        {'linger': 5},
        {'linger': 'PT5S'},
        {'quiet_timeout': '0s'},
        {'quiet_timeout': '99999999999h'},
        {'sources': [{'type': 'slack', 'conversation': 'general'}]},
        {'sources': [{'type': 'slack', 'conversation': 'C1/2'}]},
        {'sources': [{'type': 'slack', 'conversation': 'C1', 'poll_interval': '0s'}]},
        {'sources': [{'type': 'github', 'repo': 'octo-repo', 'pull': 1}]},
        {'sources': [{'type': 'github', 'repo': 'octo-org/octo-repo', 'pull': 0}]},
        {'sources': [{'type': 'github', 'repo': 'o/r', 'pull': 1, 'thread_ts': '1'}]},
        {'linger': '0.4ms'},
        {'linger': '1.0004s'},
        {'linger': '1w'},
        {'sources': [{'type': 'slack', 'conversation': 'C1', 'quiet_after': '0s'}]},
        {
            'sources': [
                {'type': 'slack', 'conversation': 'C1', 'quiet_after': '3000000d'}
            ]
        },
        {'defaults': {'github': {'quiet_after': '0d'}}},
        {
            'sources': [
                {
                    'type': 'slack',
                    'conversation': 'C1',
                    'thread_ts': '1785600000.000200',
                    'discover_threads': True,
                },
            ],
        },
        {
            'sources': [
                {'type': 'github', 'repo': 'o/r', 'pull': 1, 'discover_threads': True}
            ]
        },
    ],
)
def test_Config__rejects_invalid(document: dict[str, object]) -> None:
    with pytest.raises(pydantic.ValidationError):
        _config.Config.model_validate(document)


@pytest.mark.parametrize(
    'text',
    ['500ms', '1500ms', '5s', '90s', '55m', '1h', '25h', '0s'],
)
def test_format_duration__reads_back_unchanged(text: str) -> None:
    linger = _config.Config.model_validate({'linger': text}).linger

    assert _config.format_duration(linger) == text


@pytest.mark.parametrize(
    ('text', 'written'),
    [('1d', '24h'), ('1.5d', '36h'), ('7d', '168h'), ('24h', '24h')],
)
def test_format_duration__writes_days_in_hours(text: str, written: str) -> None:
    source = _slack('C1', quiet_after=text)

    assert source.quiet_after == timedelta(hours=int(written[:-1]))
    assert _config.format_duration(source.quiet_after) == written
    assert (
        _config.Config(sources=(source,))
        .to_text()
        .endswith(
            f'  quiet_after: {written}\n',
        )
    )


def _slack(conversation: str, **settings: object) -> _config.SlackSourceConfig:
    return _config.SlackSourceConfig.model_validate(
        {'type': 'slack', 'conversation': conversation, **settings},
    )


def test_Config__with_source__appends_a_new_source() -> None:
    config = _config.Config(sources=(_slack('C1'),))

    assert config.with_source(_slack('C2')).sources == (_slack('C1'), _slack('C2'))


def test_Config__with_source__replaces_a_source_in_place() -> None:
    config = _config.Config(sources=(_slack('C1'), _slack('C2')))
    replacement = _slack('C1', poll_interval='5s')

    assert config.with_source(replacement).sources == (replacement, _slack('C2'))


def test_Config__without() -> None:
    config = _config.Config(sources=(_slack('C1'), _slack('C2'), _slack('C3')))

    assert config.without(
        [_config.SourceKey('slack:C1'), _config.SourceKey('slack:C3')],
    ).sources == (_slack('C2'),)


def test_Config__to_text__writes_just_the_settings_given() -> None:
    config = _config.Config(
        linger=timedelta(seconds=2),
        sources=(
            _slack('C1', poll_interval='30s'),  # the default, pinned
            _slack(
                'C1',
                thread_ts='1785600000.000200',
                poll_interval='15s',
                exclude=[{'user': 'U0BOT'}, {'text': '^\\[op 1\\]'}],
            ),
        ),
    )

    assert config.to_text() == (
        'linger: 2s\n'
        'sources:\n'
        '- type: slack\n'
        '  conversation: C1\n'
        '  poll_interval: 30s\n'
        '- type: slack\n'
        '  conversation: C1\n'
        "  thread_ts: '1785600000.000200'\n"
        '  poll_interval: 15s\n'
        '  exclude:\n'
        '  - user: U0BOT\n'
        '  - text: ^\\[op 1\\]\n'
    )


@pytest.mark.parametrize('name', ['watch.yaml', 'watch.json'])
def test_Config__save__reads_back_unchanged(name: str, tmp_path: Path) -> None:
    path = tmp_path / name
    config = _config.Config(
        quiet_timeout=timedelta(minutes=55),
        defaults=_config.Defaults(
            github=_config.GitHubDefaults(
                poll_interval=timedelta(milliseconds=1500),
                exclude=(github.ExcludeRule(text=re.compile('^🤖')),),
            ),
        ),
        sources=(
            _slack(
                'C1',
                thread_ts='1785600000.000200',
                poll_interval='1500ms',
                exclude=[
                    {'bot_id': 'B0BOT', 'text': '(?i)^bot:'},
                    {'text': '^🤖'},
                    {'user': 'a\x85b'},  # NEL, which YAML can misread as a line break
                ],
            ),
        ),
    )

    config.save(path)

    assert _config.Config.load(path) == config
    assert path.read_text().startswith('{' if name.endswith('.json') else 'quiet')


_DEFAULTS = _config.Defaults(
    slack=_config.SlackDefaults(
        poll_interval=timedelta(seconds=15),
        active_poll_interval=timedelta(seconds=5),
        edit_window=timedelta(minutes=5),
        exclude=(slack.ExcludeRule(user='U0BOT'),),
    ),
)


def test_Config__resolve__applies_the_defaults() -> None:
    config = _config.Config(defaults=_DEFAULTS, sources=(_slack('C1'),))

    resolved = config.resolve(config.sources[0])

    assert isinstance(resolved, _config.SlackSourceConfig)
    assert resolved.key == 'slack:C1'
    assert resolved.poll_interval == timedelta(seconds=15)
    assert resolved.active_poll_interval == timedelta(seconds=5)
    assert resolved.active_window == slack.DEFAULT_ACTIVE_WINDOW  # no default set
    assert resolved.edit_window == timedelta(minutes=5)
    assert resolved.exclude == (slack.ExcludeRule(user='U0BOT'),)


def test_Config__resolve__keeps_the_sources_own_settings() -> None:
    source = _slack(
        'C1',
        poll_interval='30s',
        active_poll_interval='20s',
        edit_window='0s',
        exclude=[{'text': '^me'}],
    )
    config = _config.Config(defaults=_DEFAULTS, sources=(source,))

    resolved = config.resolve(source)

    assert isinstance(resolved, _config.SlackSourceConfig)
    assert resolved.poll_interval == timedelta(seconds=30)
    assert resolved.active_poll_interval == timedelta(seconds=20)
    assert resolved.edit_window == timedelta(0)
    assert resolved.exclude == (
        slack.ExcludeRule(user='U0BOT'),
        slack.ExcludeRule(text=re.compile('^me')),
    )


def test_Config__resolve__applies_each_type_its_own_defaults() -> None:
    github_defaults = _config.GitHubDefaults(
        poll_interval=timedelta(minutes=5),
        exclude=(github.ExcludeRule(user='octo-bot'),),
    )
    pull_request = _config.GitHubSourceConfig(type='github', repo='o/r', pull=1)
    config = _config.Config(
        defaults=_DEFAULTS.model_copy(update={'github': github_defaults}),
        sources=(_slack('C1'), pull_request),
    )

    resolved_slack = config.resolve(config.sources[0])
    resolved_github = config.resolve(pull_request)

    assert isinstance(resolved_slack, _config.SlackSourceConfig)
    assert isinstance(resolved_github, _config.GitHubSourceConfig)
    assert resolved_slack.exclude == (slack.ExcludeRule(user='U0BOT'),)
    assert resolved_slack.poll_interval == timedelta(seconds=15)
    assert resolved_github.exclude == (github.ExcludeRule(user='octo-bot'),)
    assert resolved_github.poll_interval == timedelta(minutes=5)


def test_Config__resolve__discovers_threads_only_at_a_top_level() -> None:
    thread = _slack('C1', thread_ts='1785600000.000200')
    config = _config.Config(
        defaults=_config.Defaults(slack=_config.SlackDefaults(discover_threads=True)),
        sources=(_slack('C1'), thread, _slack('C2', discover_threads=False)),
    )

    resolved = [config.resolve(source) for source in config.sources]

    assert [
        source.discover_threads
        for source in resolved
        if isinstance(source, _config.SlackSourceConfig)
    ] == [True, False, False]


def test_Config__resolve__applies_quiet_after_to_slack_threads_only() -> None:
    thread = _slack('C1', thread_ts='1785600000.000200')
    pull_request = _config.GitHubSourceConfig(type='github', repo='o/r', pull=1)
    config = _config.Config(
        defaults=_config.Defaults(
            slack=_config.SlackDefaults(quiet_after=timedelta(days=3)),
            github=_config.GitHubDefaults(quiet_after=timedelta(days=7)),
        ),
        sources=(
            _slack('C1', discover_threads=True),
            _slack('C2'),
            thread,
            _slack('C1', thread_ts='1785600000.000300', quiet_after='1h'),
            _slack('C3', quiet_after='2h'),
            pull_request,
        ),
    )

    resolved = [config.resolve(source) for source in config.sources]

    assert [source.quiet_after for source in resolved] == [
        None,
        None,
        timedelta(days=3),
        timedelta(hours=1),
        timedelta(hours=2),  # a top level's own
        timedelta(days=7),
    ]


def test_Config__list_threads() -> None:
    config = _config.Config(
        sources=(
            _slack('C1'),
            _slack('C1', thread_ts='1785600000.000200'),
            _slack('C1', thread_ts='1785600000.000300'),
            _slack('C2', thread_ts='1785600000.000400'),
        ),
    )

    assert config.list_threads('C1') == {'1785600000.000200', '1785600000.000300'}


@pytest.mark.parametrize(
    ('key', 'parsed'),
    [
        ('slack:C1/1785600000.000200', ('C1', '1785600000.000200')),
        ('slack:C1', None),
        ('github:o/r#1', None),
    ],
)
def test_parse_thread_key(key: str, parsed: tuple[str, str] | None) -> None:
    assert _config.parse_thread_key(_config.SourceKey(key)) == parsed


def test_Config__resolve__without_defaults() -> None:
    source = _config.GitHubSourceConfig(type='github', repo='o/r', pull=1)

    assert _config.Config(defaults=_DEFAULTS).resolve(source) == source


@pytest.mark.parametrize(
    ('defaults', 'source'),
    [
        (_config.SlackDefaults, _config.SlackSourceConfig),
        (_config.GitHubDefaults, _config.GitHubSourceConfig),
    ],
)
def test_TypeDefaults__name_only_settings_of_their_sources(
    defaults: type[pydantic.BaseModel],
    source: type[pydantic.BaseModel],
) -> None:
    # resolve() copies each default onto the source's field of the same name.
    assert set(defaults.model_fields) <= set(source.model_fields)


def test_Config__to_text__writes_just_the_defaults_given() -> None:
    config = _config.Config(
        defaults=_config.Defaults(
            github=_config.GitHubDefaults(
                exclude=(github.ExcludeRule(user='octo-bot'),),
            ),
        ),
    )

    assert config.to_text() == (
        'defaults:\n  github:\n    exclude:\n    - user: octo-bot\n'
    )


_DOORBELL = {
    'pubsub': {
        'topic': 'projects/app/topics/slack-doorbells',
        'subscription': 'projects/me/subscriptions/botwatch-me',
    },
}


def test_Config__doorbell__round_trips(tmp_path: Path) -> None:
    config = _config.Config.model_validate({'doorbell': _DOORBELL})
    path = tmp_path / 'watch.yaml'

    config.save(path)

    assert _config.Config.load(path) == config
    assert config.doorbell is not None
    assert config.doorbell.poll_interval == timedelta(minutes=5)


@pytest.mark.parametrize(
    'pubsub',
    [
        {**_DOORBELL['pubsub'], 'topic': 'slack-doorbells'},
        {**_DOORBELL['pubsub'], 'subscription': 'botwatch-me'},
    ],
)
def test_Config__doorbell__needs_full_names(pubsub: dict[str, str]) -> None:
    with pytest.raises(pydantic.ValidationError):
        _config.Config.model_validate({'doorbell': {'pubsub': pubsub}})


@pytest.mark.parametrize(
    ('text', 'ack'),
    [('{}', 'explicit'), ('ack: exit', 'exit'), ('ack: explicit', 'explicit')],
)
def test_Config__ack(text: str, ack: str, tmp_path: Path) -> None:
    path = tmp_path / 'watch.yaml'
    path.write_text(text)

    assert _config.Config.load(path).ack == ack


def test_Config__rejects_an_unknown_ack(tmp_path: Path) -> None:
    path = tmp_path / 'watch.yaml'
    path.write_text('ack: write')

    with pytest.raises(pydantic.ValidationError):
        _config.Config.load(path)


def test_Config__reads_file_and_git_sources(tmp_path: Path) -> None:
    path = tmp_path / 'watch.yaml'
    path.write_text(
        'sources:\n'
        '  - type: file\n'
        '    path: /home/me/./logs/../session.jsonl\n'
        '    include: [{type: assistant, isSidechain: false}]\n'
        '    fields: [uuid]\n'
        '    delay: 60s\n'
        '  - type: git\n'
        '    repo: /home/me/repo/\n'
        '    ref: refs/heads/main\n',
    )

    config = _config.Config.load(path)

    file_source, git_source = config.sources
    assert isinstance(file_source, _config.FileSourceConfig)
    assert isinstance(git_source, _config.GitSourceConfig)
    assert file_source.key == 'file:/home/me/session.jsonl'
    assert [
        {path: pattern.pattern for path, pattern in rule.items()}
        for rule in file_source.include
    ] == [{'type': 'assistant', 'isSidechain': 'false'}]
    assert file_source.fields == ('uuid',)
    assert file_source.delay == timedelta(seconds=60)
    assert (file_source.max_line, file_source.poll_interval) == (
        file.DEFAULT_MAX_LINE,
        timedelta(seconds=1),
    )
    assert git_source.key == 'git:/home/me/repo#refs/heads/main'
    assert (git_source.poll_interval, git_source.delay) == (
        timedelta(seconds=5),
        timedelta(0),
    )


@pytest.mark.parametrize(
    'source',
    [
        {'type': 'file', 'path': 'relative.jsonl'},
        {'type': 'file', 'path': '/log.jsonl', 'max_line': 0},
        {'type': 'file', 'path': '/log.jsonl', 'delay': '-1s'},
        {'type': 'file', 'path': '/log.jsonl', 'exclude': []},
        {'type': 'file', 'path': '/log.jsonl', 'start_after': -1},
        {'type': 'git', 'repo': 'repo', 'ref': 'refs/heads/main'},
        {'type': 'git', 'repo': '/repo', 'ref': 'main'},
        {'type': 'git', 'repo': '/repo', 'ref': 'HEAD'},
        {'type': 'git', 'repo': '/repo', 'ref': 'refs/heads/a..b'},
        {'type': 'git', 'repo': '/repo', 'ref': 'refs/heads/a^'},
        {
            'type': 'git',
            'repo': '/repo',
            'ref': 'refs/heads/main',
            'start_after': 'abc',
        },
        {'type': 'git', 'repo': '/repo', 'ref': 'refs/heads/main', 'include': []},
    ],
)
def test_Config__rejects_an_invalid_local_source(source: dict[str, object]) -> None:
    with pytest.raises(pydantic.ValidationError):
        _config.Config.model_validate({'sources': [source]})


@pytest.mark.parametrize('kind', ['file', 'git'])
def test_Config__rejects_rules_in_a_local_types_defaults(kind: str) -> None:
    settings: list[dict[str, object]] = [
        {'exclude': []},
        {'include': []},
        {'fields': []},
    ]
    for setting in settings:
        with pytest.raises(pydantic.ValidationError):
            _config.Config.model_validate({'defaults': {kind: setting}})


def test_Config__resolve__applies_local_defaults_without_exclude_rules() -> None:
    file_source = _config.FileSourceConfig(type='file', path='/log.jsonl')
    git_source = _config.GitSourceConfig(
        type='git',
        repo='/repo',
        ref='refs/heads/main',
        delay=timedelta(0),
    )
    config = _config.Config(
        defaults=_config.Defaults(
            file=_config.LocalDefaults(
                poll_interval=timedelta(seconds=2),
                delay=timedelta(seconds=30),
                quiet_after=timedelta(days=1),
            ),
            git=_config.LocalDefaults(delay=timedelta(seconds=10)),
        ),
        sources=(file_source, git_source),
    )

    resolved_file = config.resolve(file_source)
    resolved_git = config.resolve(git_source)

    assert isinstance(resolved_file, _config.FileSourceConfig)
    assert (
        resolved_file.poll_interval,
        resolved_file.delay,
        resolved_file.quiet_after,
    ) == (timedelta(seconds=2), timedelta(seconds=30), timedelta(days=1))
    assert not hasattr(resolved_file, 'exclude')
    # A source's own setting wins, even one equal to the built-in default.
    assert isinstance(resolved_git, _config.GitSourceConfig)
    assert resolved_git.delay == timedelta(0)
    assert resolved_git.poll_interval == git.DEFAULT_POLL_INTERVAL


def test_Config__reads_pubsub_sources(tmp_path: Path) -> None:
    path = tmp_path / 'watch.yaml'
    path.write_text(
        'sources:\n'
        '  - type: pubsub\n'
        '    subscription: projects/me/subscriptions/alerts\n'
        '    topic: projects/app/topics/alerts\n'
        '    include: [{attributes.type: alert, data.severity: 3}]\n'
        '    fields: [data.summary]\n'
        '    start_after: 2026-08-01T16:00:00Z\n'
        '  - type: pubsub\n'
        '    subscription: projects/me/subscriptions/other\n',
    )

    config = _config.Config.load(path)

    first, second = config.sources
    assert isinstance(first, _config.PubSubSourceConfig)
    assert isinstance(second, _config.PubSubSourceConfig)
    assert first.key == 'pubsub:projects/me/subscriptions/alerts'
    assert [
        {path: pattern.pattern for path, pattern in rule.items()}
        for rule in first.include
    ] == [{'attributes.type': 'alert', 'data.severity': '3'}]
    assert first.start_state == PubSubState(
        started=datetime(2026, 8, 1, 16, tzinfo=timezone.utc),
    )
    assert (second.topic, second.max_message, second.delay, second.start_state) == (
        None,
        DEFAULT_MAX_MESSAGE,
        timedelta(0),
        None,
    )
    assert _config.Config.load(path) == _config.Config.model_validate(
        yaml.safe_load(config.to_text()),
    )


@pytest.mark.parametrize(
    'source',
    [
        {'type': 'pubsub', 'subscription': 'alerts'},
        {'type': 'pubsub', 'subscription': 'projects/me/topics/alerts'},
        {
            'type': 'pubsub',
            'subscription': 'projects/me/subscriptions/alerts',
            'topic': 'alerts',
        },
        {
            'type': 'pubsub',
            'subscription': 'projects/me/subscriptions/alerts',
            'max_message': 0,
        },
        {
            'type': 'pubsub',
            'subscription': 'projects/me/subscriptions/alerts',
            'poll_interval': '5s',
        },
        {
            'type': 'pubsub',
            'subscription': 'projects/me/subscriptions/alerts',
            'start_after': 1785600000,
        },
    ],
)
def test_Config__rejects_an_invalid_pubsub_source(source: dict[str, object]) -> None:
    with pytest.raises(pydantic.ValidationError):
        _config.Config.model_validate({'sources': [source]})


def test_Config__rejects_a_doorbell_sharing_a_sources_subscription() -> None:
    subscription = 'projects/me/subscriptions/shared'

    with pytest.raises(pydantic.ValidationError, match='subscription of its own'):
        _config.Config.model_validate(
            {
                'doorbell': {
                    'pubsub': {
                        'topic': 'projects/app/topics/slack-doorbells',
                        'subscription': subscription,
                    },
                },
                'sources': [{'type': 'pubsub', 'subscription': subscription}],
            },
        )


def test_Config__resolve__applies_pubsub_defaults() -> None:
    source = _config.PubSubSourceConfig(
        type='pubsub',
        subscription='projects/me/subscriptions/alerts',
        max_message=10,
    )
    config = _config.Config(
        defaults=_config.Defaults(
            pubsub=_config.PubSubDefaults(
                delay=timedelta(seconds=30),
                max_message=20,
                quiet_after=timedelta(days=1),
            ),
        ),
        sources=(source,),
    )

    resolved = config.resolve(source)

    assert isinstance(resolved, _config.PubSubSourceConfig)
    assert (resolved.delay, resolved.max_message, resolved.quiet_after) == (
        timedelta(seconds=30),
        10,
        timedelta(days=1),
    )
