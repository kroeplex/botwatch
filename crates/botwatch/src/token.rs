//! The token a source type's calls carry: a fixed one, such as the environment's, or the
//! one that a command prints, as a config's `tokens` names it, run again once the service
//! refuses the last, and shared by the type's sources. What the command prints to stdout
//! goes into a call's `Authorization` alone: never into an error, a log or an event.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use reqwest::RequestBuilder;
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::Mutex;
use tokio::time::Instant;

use crate::command;
use crate::command::CommandError;
use crate::command::Invocation;
use crate::command::supervisor;
use crate::command::supervisor::Supervisor;
use crate::config::ConfigError;
use crate::http;
use crate::http::Budget;
use crate::http::HttpError;
use crate::http::Response;
use crate::http::Retry;
use crate::registry::Configs;
use crate::service::Needs;
use crate::service::Services;
use crate::settings::InvalidSetting;

/// The config's key that names the commands.
const KEY: &str = "tokens";

/// How long a command may take to print its token before it's stopped, failing the call.
const TIMEOUT: Duration = Duration::from_secs(30);

/// The command that prints a type's token, as a config's `tokens` gives it: a program and
/// its arguments, run without a shell.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TokenCommand(Vec<String>);

impl TokenCommand {
    /// The command `written` gives the type `kind`. A refusal names the key alone, since
    /// what's written there may be a token, pasted by mistake.
    fn read(kind: &str, written: &Value) -> Result<Self, InvalidSetting> {
        let argv: Option<Vec<String>> = Vec::deserialize(written).ok();

        argv.filter(|argv| !argv.is_empty() && argv.iter().all(|argument| !argument.contains('\0')))
            .map(Self)
            .ok_or_else(|| {
                InvalidSetting(format!(
                    "{KEY}.{kind} is the command to run, as a list of strings: its program, \
                     then each argument, such as [gh, auth, token]"
                ))
            })
    }

    /// What an error calls its program: its name, unless that's the whole command, since it
    /// may then be a token, pasted where its command belongs.
    fn program(&self) -> &str {
        match self.0.as_slice() {
            [program, _, ..] => program,
            _ => "the command",
        }
    }
}

/// The commands a config's `tokens` gives, by the type whose token each prints.
pub type TokenCommands = BTreeMap<String, TokenCommand>;

/// The commands that `written`, a config's `tokens`, gives.
pub(crate) fn read_commands(written: &Value) -> Result<TokenCommands, InvalidSetting> {
    let by_type = written.as_object().ok_or_else(|| {
        InvalidSetting(format!(
            "{KEY} maps each service to the command that prints its token, such as \
             `github: [gh, auth, token]`"
        ))
    })?;

    by_type
        .iter()
        .map(|(kind, command)| Ok((kind.clone(), TokenCommand::read(kind, command)?)))
        .collect()
}

/// Checks that every type `commands` names is one of `kinds`, the types whose sources
/// read a token.
pub(crate) fn check_kinds(commands: &TokenCommands, kinds: &[&str]) -> Result<(), InvalidSetting> {
    match commands.keys().find(|kind| !kinds.contains(&kind.as_str())) {
        Some(kind) => Err(InvalidSetting(format!(
            "{KEY}.{kind}: a token command is for one of {}",
            kinds.join(", ")
        ))),
        None => Ok(()),
    }
}

/// The services that `configs`' type needs for its token: the process supervisor, if a
/// command prints it.
pub(crate) fn needs<S>(configs: &Configs<S>) -> Needs {
    configs
        .token_command
        .iter()
        .map(|_command| supervisor::SERVICE)
        .collect()
}

/// Why a command gave no token to use, naming the config's key, and the command's program
/// if it has arguments too, and never what it printed to stdout.
#[derive(Clone, Debug, thiserror::Error)]
pub enum TokenError {
    /// The command ran, and failed or printed no usable token.
    #[error("{key}: {program}: {reason}")]
    Unprinted {
        key: String,
        program: String,
        reason: String,
    },

    /// The command couldn't be run, such as one that isn't installed.
    #[error("{key}: {error}")]
    Unrunnable {
        key: String,
        error: Arc<CommandError>,
    },
}

impl TokenError {
    /// Whether the command ran and gave no token, which it may yet do, so that a source
    /// polls again rather than failing. One that can't be started fails the source, as a
    /// command source's does.
    pub fn is_outage(&self) -> bool {
        matches!(self, Self::Unprinted { .. })
    }
}

/// Why a call that carries a token failed.
#[derive(Debug, thiserror::Error)]
pub enum CallError {
    /// There's no token to make it with.
    #[error(transparent)]
    Token(#[from] TokenError),

    /// It couldn't be made.
    #[error(transparent)]
    Http(#[from] HttpError),
}

/// The token in `output`, what a command printed to stdout: all of it but the whitespace
/// around it. Fails, saying what's wrong and not what was printed, unless that's one line
/// of printable ASCII without spaces, as a bearer token is.
fn read_token(output: &str) -> Result<Arc<str>, &'static str> {
    let token = output.trim();

    if token.is_empty() {
        Err("printed no token")
    } else if token.contains(['\n', '\r']) {
        Err("printed more than one line, not just a token")
    } else if !token.chars().all(|character| character.is_ascii_graphic()) {
        Err("printed a space or another character that can't be in a token")
    } else {
        Ok(token.into())
    }
}

/// A token, as one run of its command printed it. It has no `Debug`, so that it can't be
/// logged by accident.
#[derive(Clone)]
struct Token {
    text: Arc<str>,
    printed_at: Instant,
}

/// A run of the command: the token it printed, or why it printed none, and when it ended.
struct Ended {
    printed: Result<Arc<str>, TokenError>,
    at: Instant,
}

/// A token that a command prints, shared by the sources of a type.
pub struct Printed {
    invocation: Invocation,
    supervisor: Supervisor,

    /// How long after the command fails it can run again: calls that need a token sooner
    /// share the failure.
    retry_after: Duration,

    /// The command's last run, behind a lock held while it runs, so that the calls that
    /// need a token meanwhile wait to share it.
    last: Mutex<Option<Ended>>,
}

impl Printed {
    /// The token of the type `kind` that `command` prints, run in `directory` under
    /// `supervisor`, and again no sooner than `retry_after` after it fails.
    fn new(
        kind: &str,
        command: &TokenCommand,
        directory: &Path,
        supervisor: &Supervisor,
        retry_after: Duration,
    ) -> Self {
        Self {
            invocation: Invocation {
                key: format!("{KEY}.{kind}"),
                program: command.program().to_owned(),
                argv: command.0.clone(),
                cwd: directory.to_path_buf(),
                env: BTreeMap::new(),
                timeout: TIMEOUT,
                max_output: command::DEFAULT_MAX_OUTPUT,
            },
            supervisor: supervisor.clone(),
            retry_after,
            last: Mutex::default(),
        }
    }

    /// Runs the command.
    async fn run(&self) -> Result<Arc<str>, TokenError> {
        let Invocation { key, program, .. } = &self.invocation;

        let unprinted = |reason: String| TokenError::Unprinted {
            key: key.clone(),
            program: program.clone(),
            reason,
        };

        let output = command::run_command(&self.invocation, &self.supervisor)
            .await
            .map_err(|error| match error {
                CommandError::Failed(reason) => unprinted(reason),
                error => TokenError::Unrunnable {
                    key: key.clone(),
                    error: Arc::new(error),
                },
            })?;

        read_token(&output).map_err(|reason| unprinted(reason.to_owned()))
    }

    /// Fetches the token to call with, given the one that the service `refused` the call,
    /// if it has, and when it first did: the last one printed, unless that's the refused
    /// one from before then, and otherwise what the command prints now, which can be the
    /// same one again.
    async fn fetch(&self, refused: Option<(&Token, Instant)>) -> Result<Token, TokenError> {
        let mut last = self.last.lock().await;

        let is_shared = |ended: &Ended| match &ended.printed {
            Ok(text) => refused.is_none_or(|(refused, refused_at)| {
                *text != refused.text || ended.at >= refused_at
            }),
            Err(_) => ended.at.elapsed() < self.retry_after,
        };

        let ended = match last.take().filter(is_shared) {
            Some(ended) => ended,
            None => Ended {
                printed: self.run().await,
                at: Instant::now(),
            },
        };

        let token = ended.printed.clone().map(|text| Token {
            text,
            printed_at: ended.at,
        });

        *last = Some(ended);

        token
    }

    /// Fetches the token to go on with in place of `refused`, for a call that the service
    /// first refused at `refused_at`, or `None` if the command has no better one.
    async fn replace(
        &self,
        refused: &Token,
        refused_at: Instant,
    ) -> Result<Option<Token>, TokenError> {
        // A token printed since the first refusal is as new as they come. An older one,
        // which another source's call had fetched, may have expired in its turn.
        let next = if refused.printed_at >= refused_at {
            None
        } else {
            Some(self.fetch(Some((refused, refused_at))).await?)
        };

        Ok(next.filter(|next| next.text != refused.text))
    }

    /// As [`Tokens::send`] says.
    async fn send(
        &self,
        request: RequestBuilder,
        retry: &impl Retry,
        budget: Budget,
        is_refused: fn(&Response) -> bool,
    ) -> Result<Response, CallError> {
        let authorize = |token: &Token| {
            request
                .try_clone()
                .map(|copy| copy.bearer_auth(&token.text))
                .ok_or(HttpError::Unrepeatable)
        };

        let mut token = self.fetch(None).await?;
        let mut refused_at = None;

        loop {
            let response =
                http::send_without_flaky_retries(authorize(&token)?, retry, budget).await?;

            let next = if is_refused(&response) {
                let refused_at = *refused_at.get_or_insert_with(Instant::now);

                self.replace(&token, refused_at).await?
            } else {
                None
            };

            match next {
                Some(next) => token = next,

                // The command has nothing better, so this may be one of the service's brief
                // refusals of a token that's good.
                None if retry.is_flaky(&response) => {
                    break Ok(http::send_within(authorize(&token)?, retry, budget).await?);
                }
                None => break Ok(response),
            }
        }
    }
}

/// The token that a type's calls carry.
pub enum Tokens {
    /// This one throughout.
    Fixed(String),

    /// The one a command prints.
    Printed(Box<Printed>),
}

impl Tokens {
    /// The token of the type `kind`: the one its command prints, if `configs` have one,
    /// run in their directory under the run's process supervisor, among `services`, and
    /// otherwise `fixed`. The command runs again no sooner than `retry_after` after it
    /// fails.
    pub(crate) fn of<S>(
        kind: &str,
        fixed: &str,
        configs: &Configs<S>,
        retry_after: Duration,
        services: &Services,
    ) -> Result<Self, ConfigError> {
        let tokens = match &configs.token_command {
            Some(command) => Self::Printed(Box::new(Printed::new(
                kind,
                command,
                &configs.directory,
                Supervisor::among(services, kind)?,
                retry_after,
            ))),
            None => Self::Fixed(fixed.to_owned()),
        };

        Ok(tokens)
    }

    /// Sends `request` with the token, as [`http::send_within`] does. If `is_refused`
    /// says the response refuses a token that a command printed, the command runs again at
    /// once, and the request is sent with the token it prints then. If that's the same
    /// token, or is refused too, the request is retried as `retry` has it, and the response
    /// is the refusal if that lasts.
    pub(crate) async fn send(
        &self,
        request: RequestBuilder,
        retry: &impl Retry,
        budget: Budget,
        is_refused: fn(&Response) -> bool,
    ) -> Result<Response, CallError> {
        match self {
            Self::Fixed(token) => {
                Ok(http::send_within(request.bearer_auth(token), retry, budget).await?)
            }
            Self::Printed(printed) => printed.send(request, retry, budget, is_refused).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::fs::Permissions;
    use std::os::unix::fs::PermissionsExt;

    use reqwest::StatusCode;
    use wiremock::Mock;
    use wiremock::MockServer;
    use wiremock::ResponseTemplate;
    use wiremock::matchers;

    /// How long after a failure the tests' commands can run again.
    const RETRY_AFTER: Duration = Duration::from_secs(60);

    /// A command that prints `token-1`, then `token-2`, and so on, a run each.
    const COUNTING: &str = "echo run >> runs; echo token-$(($(wc -l < runs)))";

    /// The default rules, which don't retry a 401.
    struct Rules;

    impl Retry for Rules {}

    /// The token that `command` prints, run in `directory`.
    fn printed_by(directory: &Path, command: &[&str]) -> Printed {
        let command = TokenCommand(command.iter().map(|part| (*part).to_owned()).collect());

        Printed::new(
            "github",
            &command,
            directory,
            &Supervisor::default(),
            RETRY_AFTER,
        )
    }

    /// The token that `script` prints, run by `sh` in `directory`.
    fn printed(directory: &Path, script: &str) -> Printed {
        printed_by(directory, &["sh", "-c", script])
    }

    /// A server that accepts calls with `token` alone, refusing others with a 401, which
    /// one with `token-1` gets after `wait`.
    async fn accepting(token: &str, wait: Duration) -> MockServer {
        let server = MockServer::start().await;

        for (carried, status, delay) in [(token, 200, Duration::ZERO), ("token-1", 401, wait)] {
            Mock::given(matchers::bearer_token(carried))
                .respond_with(ResponseTemplate::new(status).set_delay(delay))
                .with_priority(1)
                .mount(&server)
                .await;
        }

        Mock::given(matchers::any())
            .respond_with(ResponseTemplate::new(401))
            .with_priority(2)
            .mount(&server)
            .await;

        server
    }

    /// The status `server` answers a call made with a token of `printed`.
    async fn call(printed: &Printed, server: &MockServer) -> Result<u16, CallError> {
        let request = reqwest::Client::new().get(server.uri());

        printed
            .send(request, &Rules, Budget::default(), |response| {
                response.status == StatusCode::UNAUTHORIZED
            })
            .await
            .map(|response| response.status.as_u16())
    }

    #[test]
    fn read_token_takes_what_surrounds_a_token_off() {
        assert_eq!(
            read_token("\r\n ghp_16C7e42F~a+b/c.d-e= \t\n")
                .ok()
                .as_deref(),
            Some("ghp_16C7e42F~a+b/c.d-e=")
        );
    }

    /// The clock is paused, so it moves on to the timeout at once. A program that's the
    /// whole command goes unnamed.
    #[tokio::test(start_paused = true)]
    async fn fetch_is_an_outage_for_a_command_still_running_after_30_seconds() {
        let directory = tempfile::tempdir().unwrap();
        let program = directory.path().join("ghp_16C7e42F");
        let script = "echo token-1; exec sleep 60";

        std::fs::write(&program, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&program, Permissions::from_mode(0o755)).unwrap();

        for (command, name) in [
            (["sh", "-c", script].as_slice(), "sh"),
            (&[program.to_str().unwrap()], "the command"),
        ] {
            let printed = printed_by(directory.path(), command);
            let error = printed.fetch(None).await.err().unwrap();

            assert!(error.is_outage());
            assert_eq!(
                error.to_string(),
                format!("tokens.github: {name}: still running after 30s")
            );
        }
    }

    /// While a call waits on its answer, the token it was made with can be replaced for
    /// another call, and the replacement expire in its turn.
    #[tokio::test]
    async fn send_goes_past_a_replacement_that_expired_while_it_waited() {
        let directory = tempfile::tempdir().unwrap();
        let printed = printed(directory.path(), COUNTING);
        let slow = accepting("token-3", Duration::from_millis(500)).await;
        let prompt = accepting("token-2", Duration::ZERO).await;

        let (status, other) = tokio::join!(call(&printed, &slow), async {
            tokio::time::sleep(Duration::from_millis(100)).await;

            call(&printed, &prompt).await
        });

        assert_eq!(other.unwrap(), 200);
        assert_eq!(status.unwrap(), 200);
    }

    /// While a call waits on its answer, the command can print the same token again for
    /// another call, which gives up, and only then have a new one, as with a file that's
    /// renewed late.
    #[tokio::test]
    async fn send_asks_for_a_token_printed_since_its_own_refusal() {
        let directory = tempfile::tempdir().unwrap();
        let token = directory.path().join("token");
        let printed = printed(directory.path(), "cat token");
        let slow = accepting("token-2", Duration::from_millis(500)).await;
        let prompt = accepting("token-2", Duration::ZERO).await;

        std::fs::write(&token, "token-1").unwrap();

        let (status, other) = tokio::join!(call(&printed, &slow), async {
            tokio::time::sleep(Duration::from_millis(100)).await;

            let other = call(&printed, &prompt).await;
            std::fs::write(&token, "token-2").unwrap();

            other
        });

        assert_eq!(other.unwrap(), 401);
        assert_eq!(status.unwrap(), 200);
    }

    #[tokio::test]
    async fn send_gives_up_on_a_service_that_refuses_a_token_just_printed() {
        let directory = tempfile::tempdir().unwrap();
        let printed = printed(directory.path(), COUNTING);
        let server = accepting("token-of-no-one", Duration::ZERO).await;

        let status = call(&printed, &server).await.unwrap();

        assert_eq!(status, 401);
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
    }
}
