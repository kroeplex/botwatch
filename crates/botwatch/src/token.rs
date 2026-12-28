//! The token a source type's calls carry: a fixed one, such as the environment's, or the
//! one that a command prints, as a config's `tokens` names it, run again once the service
//! refuses the last, and shared by the type's sources. What the command prints to stdout
//! goes into a call's `Authorization` alone: never into an error, a log or an event.

use std::collections::BTreeMap;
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

/// Why a command gave no token to use, naming the config's key and the command's program,
/// and never what it printed to stdout.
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
    /// Runs the command.
    async fn run(&self) -> Result<Arc<str>, TokenError> {
        let Invocation { key, argv, .. } = &self.invocation;

        let unprinted = |reason: String| TokenError::Unprinted {
            key: key.clone(),
            program: argv[0].clone(),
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

    /// Fetches the token to call with: the last one printed, unless it's `refused`, the
    /// one the service refused, and otherwise what the command prints now, which can be
    /// the same one again.
    async fn fetch(&self, refused: Option<&Token>) -> Result<Token, TokenError> {
        let mut last = self.last.lock().await;

        let is_shared = |ended: &Ended| match &ended.printed {
            Ok(_) => refused.is_none_or(|refused| refused.printed_at < ended.at),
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
            Some(self.fetch(Some(refused)).await?)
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
        let mut token = self.fetch(None).await?;
        let mut refused_at = None;

        loop {
            let copy = request.try_clone().ok_or(HttpError::Unrepeatable)?;
            let response = http::send_within(copy.bearer_auth(&token.text), retry, budget).await?;

            let next = if is_refused(&response) {
                let refused_at = *refused_at.get_or_insert_with(Instant::now);

                self.replace(&token, refused_at).await?
            } else {
                None
            };

            match next {
                Some(next) => token = next,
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
            Some(TokenCommand(argv)) => Self::Printed(Box::new(Printed {
                invocation: Invocation {
                    key: format!("{KEY}.{kind}"),
                    argv: argv.clone(),
                    cwd: configs.directory.clone(),
                    env: BTreeMap::new(),
                    timeout: TIMEOUT,
                    max_output: command::DEFAULT_MAX_OUTPUT,
                },
                supervisor: Supervisor::among(services, kind)?.clone(),
                retry_after,
                last: Mutex::default(),
            })),
            None => Self::Fixed(fixed.to_owned()),
        };

        Ok(tokens)
    }

    /// Sends `request` with the token, as [`http::send_within`] does. If `is_refused`
    /// says the response refuses a token that a command printed, the command runs again,
    /// and the request is sent with the token it prints then; the response is the refusal
    /// if that's the same token, or is refused too.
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

    use std::path::Path;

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

    /// A token that `script` prints, run by `sh` in `directory`.
    fn printed(directory: &Path, script: &str) -> Printed {
        Printed {
            invocation: Invocation {
                key: "tokens.github".to_owned(),
                argv: ["sh", "-c", script].map(str::to_owned).to_vec(),
                cwd: directory.to_path_buf(),
                env: BTreeMap::new(),
                timeout: TIMEOUT,
                max_output: command::DEFAULT_MAX_OUTPUT,
            },
            supervisor: Supervisor::default(),
            retry_after: RETRY_AFTER,
            last: Mutex::default(),
        }
    }

    /// A server that accepts calls with `token` alone, refusing others with a 401, which
    /// one with `token-1` gets after half a second.
    async fn accepting(token: &str) -> MockServer {
        let server = MockServer::start().await;

        for (carried, status, delay) in [(token, 200, 0), ("token-1", 401, 500)] {
            Mock::given(matchers::bearer_token(carried))
                .respond_with(ResponseTemplate::new(status).set_delay(Duration::from_millis(delay)))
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

    /// The clock is paused, so it moves on to the timeout at once.
    #[tokio::test(start_paused = true)]
    async fn fetch_is_an_outage_for_a_command_still_running_after_30_seconds() {
        let directory = tempfile::tempdir().unwrap();
        let printed = printed(directory.path(), "echo token-1; exec sleep 60");

        let error = printed.fetch(None).await.err().unwrap();

        assert!(error.is_outage());
        assert_eq!(
            error.to_string(),
            "tokens.github: sh: still running after 30s"
        );
    }

    /// While a call waits on its answer, the token it was made with can be replaced for
    /// another call, and the replacement expire in its turn.
    #[tokio::test]
    async fn send_goes_past_a_replacement_that_expired_while_it_waited() {
        let directory = tempfile::tempdir().unwrap();
        let printed = printed(directory.path(), COUNTING);
        let server = accepting("token-3").await;
        let first = printed.fetch(None).await.ok().unwrap();

        let (status, second) = tokio::join!(call(&printed, &server), async {
            tokio::time::sleep(Duration::from_millis(100)).await;

            printed.fetch(Some(&first)).await
        });

        assert_eq!(&*second.ok().unwrap().text, "token-2");
        assert_eq!(status.unwrap(), 200);
    }

    #[tokio::test]
    async fn send_gives_up_on_a_service_that_refuses_a_token_just_printed() {
        let directory = tempfile::tempdir().unwrap();
        let printed = printed(directory.path(), COUNTING);
        let server = accepting("token-of-no-one").await;

        let status = call(&printed, &server).await.unwrap();

        assert_eq!(status, 401);
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
    }
}
