//! Google Cloud credentials from Application Default Credentials: the key file that
//! `GOOGLE_APPLICATION_CREDENTIALS` names, or else gcloud's well-known file, or else the
//! metadata server's default service account. A service account signs a JWT and exchanges it
//! at its key's `token_uri`; a user's refresh token is exchanged at Google's token endpoint.
//! Its requests go through a transport, the shared HTTP client's single attempts.

use std::fmt;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::signature::RSA_PKCS1_SHA256;
use aws_lc_rs::signature::RsaKeyPair;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use futures::future::BoxFuture;
use reqwest::RequestBuilder;
use reqwest::Url;
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::Mutex;
use tokio::time::Instant;

use crate::gcp::Authorization;
use crate::gcp::Authorizer;
use crate::gcp::CredentialsError;
use crate::http;
use crate::http::HttpError;
use crate::http::Response;
use crate::network::Reach;
use crate::source;
use crate::time::Time;

/// Google's OAuth token endpoint, where a user's refresh token is exchanged, whatever their
/// credentials file says, and the audience of a service account's JWT, wherever it's
/// exchanged, as google-auth has both.
pub const GOOGLE_TOKEN_URI: &str = "https://oauth2.googleapis.com/token";

/// The metadata server's host, unless `GCE_METADATA_HOST` names another.
pub const DEFAULT_METADATA_HOST: &str = "metadata.google.internal";

/// The name of gcloud's well-known credentials file, in its config directory.
const WELL_KNOWN_FILE: &str = "application_default_credentials.json";

/// The grant a service account's signed JWT is exchanged under.
const JWT_BEARER_GRANT: &str = "urn:ietf:params:oauth:grant-type:jwt-bearer";

/// How long a service account's signed JWT is good for.
const ASSERTION_LIFETIME: Duration = Duration::from_secs(3600);

/// How long before its expiry a token is refreshed, as google-auth's threshold has it.
const REFRESH_MARGIN: Duration = Duration::from_secs(225);

/// How long a token request waits for each part of its response.
const READ_TIMEOUT: Duration = Duration::from_secs(30);

/// How long the metadata server has to answer, as google-auth gives it, since on a machine
/// outside Google Cloud there's none to answer.
const METADATA_TIMEOUT: Duration = Duration::from_secs(3);

/// The header the metadata server's requests and answers carry.
const METADATA_FLAVOR: &str = "Metadata-Flavor";

/// A request that got no answer, such as to an unreachable host, and how far it got.
#[derive(Debug, thiserror::Error)]
#[error("{reason}")]
pub struct TransportError {
    pub reason: String,
    pub reach: Reach,
}

/// What a token endpoint, or the metadata server, answered.
#[derive(Clone, Eq, PartialEq)]
pub struct TokenResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

impl fmt::Debug for TokenResponse {
    /// Its status and its body's length, never the body, which carries the token.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TokenResponse")
            .field("status", &self.status)
            .field("body", &format_args!("<{} bytes>", self.body.len()))
            .finish()
    }
}

/// What ADC sends its requests through. It doesn't retry: the clients whose calls need the
/// token do.
pub trait TokenTransport: Send + Sync {
    /// Posts `form`, URL-encoded, to the token endpoint at `url`.
    fn post_form(
        &self,
        url: String,
        form: Vec<(String, String)>,
    ) -> BoxFuture<'_, Result<TokenResponse, TransportError>>;

    /// Gets `url` from the metadata server, sending `Metadata-Flavor: Google`. A response
    /// that doesn't carry the header back isn't the metadata server's, and fails.
    fn fetch_metadata(&self, url: String) -> BoxFuture<'_, Result<TokenResponse, TransportError>>;
}

/// A response's status and body, as ADC reads them.
fn to_token_response(response: Response) -> TokenResponse {
    TokenResponse {
        status: response.status.as_u16(),
        body: response.body.to_vec(),
    }
}

/// One attempt at `request`: its response, whatever its status, or why it got none.
async fn attempt(request: RequestBuilder) -> Result<Response, TransportError> {
    let outcome = http::attempt(request)
        .await
        .map_err(|error| TransportError {
            reason: source::chain(&error),
            reach: error.reach(),
        })?;

    outcome.map_err(|error| TransportError {
        reason: source::chain(&error),
        reach: http::reach_of(&error),
    })
}

/// ADC's requests over the shared HTTP client, one attempt each: the clients whose calls need
/// the token retry.
pub struct HttpTransport {
    http: reqwest::Client,
}

impl HttpTransport {
    pub fn new() -> Result<Self, HttpError> {
        Ok(Self {
            http: http::client(READ_TIMEOUT)?,
        })
    }

    async fn post_form_now(
        &self,
        url: String,
        form: Vec<(String, String)>,
    ) -> Result<TokenResponse, TransportError> {
        let request = self.http.post(url).form(&form);

        attempt(request).await.map(to_token_response)
    }

    async fn fetch_metadata_now(&self, url: String) -> Result<TokenResponse, TransportError> {
        let request = self
            .http
            .get(url)
            .header(METADATA_FLAVOR, "Google")
            .timeout(METADATA_TIMEOUT);

        let response = attempt(request).await?;

        if response.header(METADATA_FLAVOR) == Some("Google") {
            Ok(to_token_response(response))
        } else {
            Err(TransportError {
                reason: "the answer isn't the metadata server's".to_owned(),
                reach: Reach::Reached,
            })
        }
    }
}

impl TokenTransport for HttpTransport {
    fn post_form(
        &self,
        url: String,
        form: Vec<(String, String)>,
    ) -> BoxFuture<'_, Result<TokenResponse, TransportError>> {
        Box::pin(self.post_form_now(url, form))
    }

    fn fetch_metadata(&self, url: String) -> BoxFuture<'_, Result<TokenResponse, TransportError>> {
        Box::pin(self.fetch_metadata_now(url))
    }
}

/// An environment variable's value, if it's set and not empty.
fn variable(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

/// Where Application Default Credentials are looked for, in order.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Places {
    /// The file `GOOGLE_APPLICATION_CREDENTIALS` names: when it's set, the only place looked.
    pub explicit: Option<PathBuf>,

    /// gcloud's well-known file, as `gcloud auth application-default login` writes it.
    pub well_known: Option<PathBuf>,

    /// The metadata server's host, asked when no file is found.
    pub metadata_host: Option<String>,
}

impl Places {
    /// Where the environment says to look: `GOOGLE_APPLICATION_CREDENTIALS`, the well-known
    /// file in `CLOUDSDK_CONFIG` or else `~/.config/gcloud`, and the metadata server at
    /// `GCE_METADATA_HOST` or else its own host.
    pub fn from_environment() -> Self {
        let config_directory = variable("CLOUDSDK_CONFIG")
            .map(PathBuf::from)
            .or_else(|| variable("HOME").map(|home| Path::new(&home).join(".config/gcloud")));

        let metadata_host =
            variable("GCE_METADATA_HOST").unwrap_or_else(|| DEFAULT_METADATA_HOST.to_owned());

        Self {
            explicit: variable("GOOGLE_APPLICATION_CREDENTIALS").map(PathBuf::from),
            well_known: config_directory.map(|directory| directory.join(WELL_KNOWN_FILE)),
            metadata_host: Some(metadata_host),
        }
    }
}

/// A service account key file's fields that ADC reads.
#[derive(Deserialize)]
struct ServiceAccountKey {
    client_email: String,
    private_key: String,

    #[serde(default)]
    private_key_id: Option<String>,

    token_uri: String,

    #[serde(default)]
    quota_project_id: Option<String>,
}

/// A user's credentials file's fields, as `gcloud auth application-default login` writes it.
#[derive(Deserialize)]
struct UserCredentials {
    client_id: String,
    client_secret: String,
    refresh_token: String,

    #[serde(default)]
    quota_project_id: Option<String>,
}

/// A credentials file, by its `type`.
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum CredentialsFile {
    ServiceAccount(ServiceAccountKey),
    AuthorizedUser(UserCredentials),
}

/// A service account, ready to sign its JWTs.
struct ServiceAccount {
    email: String,
    key: RsaKeyPair,
    key_id: Option<String>,
    token_uri: String,
    quota_project: Option<String>,
}

/// Credentials found, which tokens come from.
enum Credentials {
    ServiceAccount(Box<ServiceAccount>),
    User(UserCredentials),

    /// The metadata server's default service account, whose tokens come from `url`.
    Metadata {
        url: String,
    },
}

impl Credentials {
    fn quota_project(&self) -> Option<String> {
        match self {
            Self::ServiceAccount(account) => account.quota_project.clone(),
            Self::User(user) => user.quota_project_id.clone(),
            Self::Metadata { .. } => None,
        }
    }
}

/// An access token, and when it expires, if it says.
struct Token {
    access_token: String,
    expires_at: Option<Instant>,
}

impl Token {
    /// Whether it's good for a while yet.
    fn is_fresh(&self, now: Instant) -> bool {
        self.expires_at
            .is_none_or(|expires_at| now + REFRESH_MARGIN < expires_at)
    }
}

/// A PEM private key's DER bytes and whether they're PKCS #1 rather than PKCS #8.
fn decode_pem(pem: &str) -> Option<(Vec<u8>, bool)> {
    let is_pkcs1 = pem.contains("-----BEGIN RSA PRIVATE KEY-----");

    let body: String = pem
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with("-----"))
        .collect();

    STANDARD.decode(body).ok().map(|der| (der, is_pkcs1))
}

/// The RSA key pair a service account key file's PEM `private_key` holds.
fn parse_key(path: &Path, pem: &str) -> Result<RsaKeyPair, CredentialsError> {
    let missing =
        |reason: String| CredentialsError::Missing(format!("{}: {reason}", path.display()));

    let (der, is_pkcs1) =
        decode_pem(pem).ok_or_else(|| missing("its private_key isn't PEM".to_owned()))?;

    let parsed = if is_pkcs1 {
        RsaKeyPair::from_der(&der)
    } else {
        RsaKeyPair::from_pkcs8(&der)
    };

    parsed.map_err(|error| missing(format!("its private_key isn't an RSA key: {error}")))
}

/// The credentials in the file at `path`. Any failure to read them is a missing one, as
/// google-auth has it, so the next call looks again.
fn read_file(path: &Path) -> Result<Credentials, CredentialsError> {
    let missing =
        |reason: String| CredentialsError::Missing(format!("{}: {reason}", path.display()));

    let text = std::fs::read_to_string(path).map_err(|error| missing(error.to_string()))?;
    let file: CredentialsFile = serde_json::from_str(&text).map_err(|error| {
        missing(format!(
            "not a service account key or user credentials: {error}"
        ))
    })?;

    let credentials = match file {
        CredentialsFile::ServiceAccount(key) => {
            Credentials::ServiceAccount(Box::new(ServiceAccount {
                key: parse_key(path, &key.private_key)?,
                email: key.client_email,
                key_id: key.private_key_id,
                token_uri: key.token_uri,
                quota_project: key.quota_project_id,
            }))
        }
        CredentialsFile::AuthorizedUser(user) => Credentials::User(user),
    };

    Ok(credentials)
}

/// The metadata server's URL for a default service account token for `scopes`, or why `host`
/// can't make one.
fn metadata_url(host: &str, scopes: &[String]) -> Result<String, CredentialsError> {
    let url = Url::parse_with_params(
        &format!("http://{host}/computeMetadata/v1/instance/service-accounts/default/token"),
        [("scopes", scopes.join(","))],
    )
    .map_err(|error| CredentialsError::Missing(format!("metadata server {host}: {error}")))?;

    Ok(url.into())
}

/// `value` as compact JSON in unpadded base64url, as a JWT's parts are.
fn encode_part(value: &Value) -> String {
    URL_SAFE_NO_PAD.encode(value.to_string())
}

/// The JWT a service account signs for `scopes`, to exchange at its token endpoint, issued
/// at `now`, in seconds since the epoch.
fn assertion(
    account: &ServiceAccount,
    scopes: &[String],
    now: i64,
) -> Result<String, CredentialsError> {
    let mut header = serde_json::json!({"alg": "RS256", "typ": "JWT"});

    if let (Some(key_id), Value::Object(fields)) = (&account.key_id, &mut header) {
        fields.insert("kid".to_owned(), Value::String(key_id.clone()));
    }

    let lifetime = ASSERTION_LIFETIME.as_secs().cast_signed();

    let claims = serde_json::json!({
        "iss": account.email,
        "scope": scopes.join(" "),
        "aud": GOOGLE_TOKEN_URI,
        "iat": now,
        "exp": now + lifetime,
    });

    let signed = format!("{}.{}", encode_part(&header), encode_part(&claims));
    let mut signature = vec![0; account.key.public_modulus_len()];

    account
        .key
        .sign(
            &RSA_PKCS1_SHA256,
            &SystemRandom::new(),
            signed.as_bytes(),
            &mut signature,
        )
        .map_err(|_| CredentialsError::Rejected("cannot sign a JWT with the key".to_owned()))?;

    Ok(format!("{signed}.{}", URL_SAFE_NO_PAD.encode(signature)))
}

/// A token endpoint's answer, success or error, reduced to the fields ADC reads.
#[derive(Default, Deserialize)]
struct Granted {
    #[serde(default)]
    access_token: Option<String>,

    #[serde(default)]
    expires_in: Option<f64>,

    #[serde(default)]
    error: Option<String>,

    #[serde(default)]
    error_description: Option<String>,
}

/// Why an endpoint refused a token, from its answer.
fn describe_refusal(granted: &Granted) -> String {
    match (&granted.error, &granted.error_description) {
        (Some(error), Some(description)) => format!("{error}: {description}"),
        (Some(error), None) => error.clone(),
        (None, Some(description)) => description.clone(),
        (None, None) => "no access token".to_owned(),
    }
}

/// The token in `response`, from `url`, received at `now`.
fn read_token(
    url: &str,
    response: &TokenResponse,
    now: Instant,
) -> Result<Token, CredentialsError> {
    let granted: Granted = serde_json::from_slice(&response.body).unwrap_or_default();
    let is_success = (200..300).contains(&response.status);

    match granted.access_token.clone() {
        Some(access_token) if is_success => Ok(Token {
            access_token,
            expires_at: granted
                .expires_in
                .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
                .map(|seconds| now + Duration::from_secs_f64(seconds)),
        }),
        _ => Err(CredentialsError::Rejected(format!(
            "{url}: HTTP {}: {}",
            response.status,
            describe_refusal(&granted)
        ))),
    }
}

/// Credentials found, and the token they last gave.
struct Found {
    credentials: Credentials,
    token: Option<Token>,
}

/// Application Default Credentials for `scopes`, found on first use, and looked for again
/// after a call that found none. Each call's authorization is the token they last gave,
/// refreshed once it's near its expiry.
pub struct Adc {
    scopes: Vec<String>,
    places: Places,
    transport: Arc<dyn TokenTransport>,
    found: Mutex<Option<Found>>,
}

impl Adc {
    /// Credentials for `scopes`, looked for in `places`, whose requests go through
    /// `transport`.
    pub fn new(scopes: &[&str], places: Places, transport: Arc<dyn TokenTransport>) -> Self {
        Self {
            scopes: scopes.iter().map(|scope| (*scope).to_owned()).collect(),
            places,
            transport,
            found: Mutex::new(None),
        }
    }

    /// Sends one token request, returning its answer.
    async fn request(&self, credentials: &Credentials) -> Result<Token, CredentialsError> {
        let unreachable = |error: TransportError| CredentialsError::Unreachable {
            reason: error.reason,
            reach: error.reach,
        };

        let (url, response) = match credentials {
            Credentials::ServiceAccount(account) => {
                let now = Time::now().millis() / 1000;

                let form = vec![
                    ("grant_type".to_owned(), JWT_BEARER_GRANT.to_owned()),
                    (
                        "assertion".to_owned(),
                        assertion(account, &self.scopes, now)?,
                    ),
                ];

                let url = account.token_uri.clone();
                let response = self.transport.post_form(url.clone(), form).await;

                (url, response.map_err(unreachable)?)
            }
            Credentials::User(user) => {
                let form = vec![
                    ("grant_type".to_owned(), "refresh_token".to_owned()),
                    ("client_id".to_owned(), user.client_id.clone()),
                    ("client_secret".to_owned(), user.client_secret.clone()),
                    ("refresh_token".to_owned(), user.refresh_token.clone()),
                ];

                let url = GOOGLE_TOKEN_URI.to_owned();
                let response = self.transport.post_form(url.clone(), form).await;

                (url, response.map_err(unreachable)?)
            }
            Credentials::Metadata { url } => {
                let response = self.transport.fetch_metadata(url.clone()).await;

                (url.clone(), response.map_err(unreachable)?)
            }
        };

        read_token(&url, &response, Instant::now())
    }

    /// Looks for credentials in the files, and then on the metadata server, which counts as
    /// found only once it has answered with a token.
    async fn find(&self) -> Result<Found, CredentialsError> {
        let file = self.places.explicit.as_ref().or(self
            .places
            .well_known
            .as_ref()
            .filter(|path| path.exists()));

        let found = match (file, &self.places.metadata_host) {
            (Some(path), _) => Found {
                credentials: read_file(path)?,
                token: None,
            },
            (None, Some(host)) => {
                let credentials = Credentials::Metadata {
                    url: metadata_url(host, &self.scopes)?,
                };

                let token = self.request(&credentials).await.map_err(|error| {
                    CredentialsError::Missing(format!(
                        "none found, and the metadata server gave none: {error}"
                    ))
                })?;

                Found {
                    credentials,
                    token: Some(token),
                }
            }
            (None, None) => {
                return Err(CredentialsError::Missing(
                    "none found: set GOOGLE_APPLICATION_CREDENTIALS, or run gcloud auth \
                     application-default login"
                        .to_owned(),
                ));
            }
        };

        Ok(found)
    }

    /// The authorization from `found`, whose token is fetched first if it has none, it's
    /// near its expiry, or `refresh` asks.
    async fn authorize_from(
        &self,
        found: &mut Found,
        refresh: bool,
    ) -> Result<Authorization, CredentialsError> {
        let is_fresh = found
            .token
            .as_ref()
            .is_some_and(|token| token.is_fresh(Instant::now()));

        if refresh || !is_fresh {
            found.token = Some(self.request(&found.credentials).await?);
        }

        let token = found.token.as_ref().map(|token| token.access_token.clone());

        Ok(Authorization {
            token: token.unwrap_or_default(),
            quota_project: found.credentials.quota_project(),
        })
    }

    /// The authorization for the next call, finding the credentials first if none are found
    /// yet, and fetching a token as needed, or at once when asked to `refresh`.
    async fn authorize_now(&self, refresh: bool) -> Result<Authorization, CredentialsError> {
        let mut found = self.found.lock().await;

        let (mut current, is_new) = match found.take() {
            Some(current) => (current, false),
            None => (self.find().await?, true),
        };

        let authorization = self.authorize_from(&mut current, refresh && !is_new).await;
        *found = Some(current);

        authorization
    }
}

impl Authorizer for Adc {
    fn authorize(&self, refresh: bool) -> BoxFuture<'_, Result<Authorization, CredentialsError>> {
        Box::pin(self.authorize_now(refresh))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::Mutex as StdMutex;

    use std::sync::LazyLock;

    use aws_lc_rs::encoding::AsDer;
    use aws_lc_rs::encoding::Pkcs8V1Der;
    use aws_lc_rs::rsa::KeySize;
    use aws_lc_rs::signature::KeyPair;
    use aws_lc_rs::signature::RSA_PKCS1_2048_8192_SHA256;
    use aws_lc_rs::signature::UnparsedPublicKey;
    use tempfile::TempDir;

    /// A private key made for this test process, as PEM, so that the repository holds none.
    static KEY: LazyLock<String> = LazyLock::new(|| {
        let key = RsaKeyPair::generate(KeySize::Rsa2048).expect("generating an RSA key");
        let der: Pkcs8V1Der<'static> = key.as_der().expect("encoding an RSA key as PKCS #8");
        let encoded = STANDARD.encode(der.as_ref());

        let lines: Vec<&str> = encoded
            .as_bytes()
            .chunks(64)
            .map(|line| std::str::from_utf8(line).unwrap_or_default())
            .collect();

        format!(
            "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
            lines.join("\n")
        )
    });

    const PUBSUB: &str = "https://www.googleapis.com/auth/pubsub";

    const TOKEN_URI: &str = "http://127.0.0.1:8080/token";

    /// A request a fake transport was sent.
    #[derive(Clone, Debug, PartialEq)]
    enum Sent {
        Form {
            url: String,
            form: Vec<(String, String)>,
        },
        Metadata {
            url: String,
        },
    }

    impl Sent {
        fn field(&self, name: &str) -> Option<String> {
            match self {
                Self::Form { form, .. } => form
                    .iter()
                    .find(|(field, _value)| field == name)
                    .map(|(_field, value)| value.clone()),
                Self::Metadata { .. } => None,
            }
        }
    }

    /// A request that couldn't connect, for `reason`.
    fn unconnected(reason: &str) -> TransportError {
        TransportError {
            reason: reason.to_owned(),
            reach: Reach::Unconnected,
        }
    }

    type Answer = Box<dyn Fn(&Sent) -> Result<TokenResponse, TransportError> + Send + Sync>;

    /// A transport that records what it's sent, and answers as told.
    struct Fake {
        sent: StdMutex<Vec<Sent>>,
        answer: Answer,
    }

    impl Fake {
        fn new(answer: Answer) -> Arc<Self> {
            Arc::new(Self {
                sent: StdMutex::new(Vec::new()),
                answer,
            })
        }

        fn granting(token: &str) -> Arc<Self> {
            let body = serde_json::json!({"access_token": token, "expires_in": 3600});

            Self::new(Box::new(move |_sent| {
                Ok(TokenResponse {
                    status: 200,
                    body: body.to_string().into_bytes(),
                })
            }))
        }

        fn sent(&self) -> Vec<Sent> {
            self.sent.lock().unwrap().clone()
        }

        fn answer(&self, sent: Sent) -> Result<TokenResponse, TransportError> {
            let answer = (self.answer)(&sent);
            self.sent.lock().unwrap().push(sent);

            answer
        }
    }

    impl TokenTransport for Fake {
        fn post_form(
            &self,
            url: String,
            form: Vec<(String, String)>,
        ) -> BoxFuture<'_, Result<TokenResponse, TransportError>> {
            Box::pin(async move { self.answer(Sent::Form { url, form }) })
        }

        fn fetch_metadata(
            &self,
            url: String,
        ) -> BoxFuture<'_, Result<TokenResponse, TransportError>> {
            Box::pin(async move { self.answer(Sent::Metadata { url }) })
        }
    }

    fn write_service_account(directory: &TempDir) -> PathBuf {
        let path = directory.path().join("service-account.json");

        let key = serde_json::json!({
            "type": "service_account",
            "project_id": "my-project",
            "private_key_id": "0f1e2d3c4b5a",
            "private_key": KEY.as_str(),
            "client_email": "botwatch@my-project.iam.gserviceaccount.com",
            "client_id": "104857600000000000001",
            "token_uri": TOKEN_URI,
        });

        std::fs::write(&path, key.to_string()).unwrap();

        path
    }

    fn write_user(directory: &TempDir) -> PathBuf {
        let path = directory.path().join(WELL_KNOWN_FILE);

        let user = serde_json::json!({
            "type": "authorized_user",
            "client_id": "764086051850-6qr4p6gpi6hn506pt8ejuq83di341hur.apps.googleusercontent.com",
            "client_secret": "d-FL95Q19q7MQmFpd7hHD0Ty",
            "refresh_token": "1//0gTeStReFrEsHtOkEn",
            "quota_project_id": "my-project",
        });

        std::fs::write(&path, user.to_string()).unwrap();

        path
    }

    fn adc(places: Places, transport: Arc<Fake>) -> Adc {
        Adc::new(&[PUBSUB], places, transport)
    }

    fn decode(part: &str) -> Value {
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(part).unwrap()).unwrap()
    }

    #[tokio::test]
    async fn authorize_exchanges_a_service_accounts_jwt_at_its_token_uri() {
        let directory = tempfile::tempdir().unwrap();
        let transport = Fake::granting("ya29.granted");
        let places = Places {
            explicit: Some(write_service_account(&directory)),
            ..Places::default()
        };

        let authorization = adc(places, transport.clone())
            .authorize(false)
            .await
            .unwrap();

        let [sent] = transport.sent().try_into().unwrap();
        let Sent::Form { url, .. } = &sent else {
            panic!("not a form: {sent:?}");
        };
        let assertion = sent.field("assertion").unwrap();
        let parts: Vec<&str> = assertion.split('.').collect();
        let claims = decode(parts[1]);
        let key = RsaKeyPair::from_pkcs8(&decode_pem(&KEY).unwrap().0).unwrap();
        let verified =
            UnparsedPublicKey::new(&RSA_PKCS1_2048_8192_SHA256, key.public_key().as_ref()).verify(
                format!("{}.{}", parts[0], parts[1]).as_bytes(),
                &URL_SAFE_NO_PAD.decode(parts[2]).unwrap(),
            );
        assert_eq!(authorization.token, "ya29.granted");
        assert_eq!(url, TOKEN_URI);
        assert_eq!(sent.field("grant_type").unwrap(), JWT_BEARER_GRANT);
        assert_eq!(decode(parts[0])["kid"], "0f1e2d3c4b5a");
        assert_eq!(claims["iss"], "botwatch@my-project.iam.gserviceaccount.com");
        assert_eq!(claims["aud"], GOOGLE_TOKEN_URI);
        assert_eq!(claims["scope"], PUBSUB);
        assert!(verified.is_ok());
    }

    #[tokio::test]
    async fn authorize_keeps_a_token_until_asked_to_refresh() {
        let directory = tempfile::tempdir().unwrap();
        let transport = Fake::granting("ya29.granted");
        let credentials = adc(
            Places {
                explicit: Some(write_service_account(&directory)),
                ..Places::default()
            },
            transport.clone(),
        );

        credentials.authorize(false).await.unwrap();
        credentials.authorize(false).await.unwrap();
        let after_one = transport.sent().len();
        credentials.authorize(true).await.unwrap();

        assert_eq!(after_one, 1);
        assert_eq!(transport.sent().len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn authorize_refreshes_a_token_near_its_expiry() {
        let directory = tempfile::tempdir().unwrap();
        let transport = Fake::granting("ya29.granted");
        let credentials = adc(
            Places {
                explicit: Some(write_service_account(&directory)),
                ..Places::default()
            },
            transport.clone(),
        );

        credentials.authorize(false).await.unwrap();
        tokio::time::advance(Duration::from_secs(3600) - REFRESH_MARGIN).await;
        credentials.authorize(false).await.unwrap();

        assert_eq!(transport.sent().len(), 2);
    }

    #[tokio::test]
    async fn authorize_refreshes_a_users_token_at_googles_endpoint() {
        let directory = tempfile::tempdir().unwrap();
        let transport = Fake::granting("ya29.user");
        let places = Places {
            well_known: Some(write_user(&directory)),
            metadata_host: Some(DEFAULT_METADATA_HOST.to_owned()),
            ..Places::default()
        };

        let authorization = adc(places, transport.clone())
            .authorize(false)
            .await
            .unwrap();

        let [sent] = transport.sent().try_into().unwrap();
        let expected = Authorization {
            token: "ya29.user".to_owned(),
            quota_project: Some("my-project".to_owned()),
        };
        assert_eq!(authorization, expected);
        assert!(matches!(&sent, Sent::Form { url, .. } if url == GOOGLE_TOKEN_URI));
        assert_eq!(sent.field("grant_type").unwrap(), "refresh_token");
        assert_eq!(
            sent.field("refresh_token").unwrap(),
            "1//0gTeStReFrEsHtOkEn"
        );
        assert_eq!(sent.field("scope"), None);
    }

    #[tokio::test]
    async fn authorize_asks_the_metadata_server_without_a_file() {
        let directory = tempfile::tempdir().unwrap();
        let transport = Fake::granting("ya29.metadata");
        let places = Places {
            well_known: Some(directory.path().join(WELL_KNOWN_FILE)),
            metadata_host: Some("127.0.0.1:8081".to_owned()),
            ..Places::default()
        };

        let authorization = adc(places, transport.clone())
            .authorize(true)
            .await
            .unwrap();

        let expected = Sent::Metadata {
            url: "http://127.0.0.1:8081/computeMetadata/v1/instance/service-accounts/default/token?scopes=https%3A%2F%2Fwww.googleapis.com%2Fauth%2Fpubsub".to_owned(),
        };
        assert_eq!(authorization.token, "ya29.metadata");
        assert_eq!(transport.sent(), [expected]);
    }

    #[tokio::test]
    async fn authorize_looks_again_for_missing_credentials() {
        let directory = tempfile::tempdir().unwrap();
        let transport = Fake::new(Box::new(|sent| match sent {
            Sent::Metadata { .. } => Err(unconnected("no such host")),
            Sent::Form { .. } => Ok(TokenResponse {
                status: 200,
                body: br#"{"access_token": "ya29.user", "expires_in": 3600}"#.to_vec(),
            }),
        }));
        let credentials = adc(
            Places {
                well_known: Some(directory.path().join(WELL_KNOWN_FILE)),
                metadata_host: Some(DEFAULT_METADATA_HOST.to_owned()),
                ..Places::default()
            },
            transport,
        );

        let missing = credentials.authorize(false).await;
        write_user(&directory);
        let found = credentials.authorize(false).await;

        assert!(matches!(missing, Err(CredentialsError::Missing(_))));
        assert_eq!(found.unwrap().token, "ya29.user");
    }

    #[tokio::test]
    async fn authorize_takes_a_bad_or_absent_explicit_file_as_missing() {
        let directory = tempfile::tempdir().unwrap();
        let junk = directory.path().join("junk.json");
        std::fs::write(&junk, r#"{"type": "external_account"}"#).unwrap();
        let places = |explicit: PathBuf| Places {
            explicit: Some(explicit),
            well_known: Some(write_user(&directory)),
            metadata_host: Some(DEFAULT_METADATA_HOST.to_owned()),
        };

        let absent = adc(
            places(directory.path().join("absent.json")),
            Fake::granting("ya29.user"),
        )
        .authorize(false)
        .await;
        let bad = adc(places(junk), Fake::granting("ya29.user"))
            .authorize(false)
            .await;

        assert!(matches!(absent, Err(CredentialsError::Missing(_))));
        assert!(matches!(bad, Err(CredentialsError::Missing(_))));
    }

    #[tokio::test]
    async fn authorize_tells_a_rejected_refresh_from_an_unreachable_one() {
        let directory = tempfile::tempdir().unwrap();
        let places = Places {
            explicit: Some(write_service_account(&directory)),
            ..Places::default()
        };
        let rejecting = Fake::new(Box::new(|_sent| {
            Ok(TokenResponse {
                status: 400,
                body:
                    br#"{"error": "invalid_grant", "error_description": "Invalid JWT Signature."}"#
                        .to_vec(),
            })
        }));
        let unreachable = Fake::new(Box::new(|_sent| Err(unconnected("connection refused"))));

        let rejected = adc(places.clone(), rejecting).authorize(false).await;
        let unanswered = adc(places, unreachable).authorize(false).await;

        let expected = CredentialsError::Rejected(format!(
            "{TOKEN_URI}: HTTP 400: invalid_grant: Invalid JWT Signature."
        ));
        assert_eq!(rejected, Err(expected));
        assert!(matches!(
            unanswered,
            Err(CredentialsError::Unreachable {
                reach: Reach::Unconnected,
                ..
            })
        ));
    }

    #[tokio::test]
    async fn http_transport_exchanges_a_jwt_at_the_key_files_token_uri() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/token"))
            .and(wiremock::matchers::header(
                "content-type",
                "application/x-www-form-urlencoded",
            ))
            .and(wiremock::matchers::body_string_contains(
                "grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Ajwt-bearer&assertion=",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_string(r#"{"access_token": "ya29.granted", "expires_in": 3600}"#),
            )
            .expect(1)
            .mount(&server)
            .await;
        let directory = tempfile::tempdir().unwrap();
        let path = write_service_account(&directory);
        let key = std::fs::read_to_string(&path)
            .unwrap()
            .replace(TOKEN_URI, &format!("{}/token", server.uri()));
        std::fs::write(&path, key).unwrap();
        let places = Places {
            explicit: Some(path),
            ..Places::default()
        };

        let credentials = Adc::new(&[PUBSUB], places, Arc::new(HttpTransport::new().unwrap()));
        let authorization = credentials.authorize(false).await.unwrap();

        assert_eq!(authorization.token, "ya29.granted");
    }

    #[tokio::test(start_paused = true)]
    async fn http_transport_tells_a_network_that_drops_every_packet_from_a_slow_answer() {
        let (_server, url) = http::testing::silent_server().await;
        let transport = HttpTransport::new().unwrap();

        let error = transport.post_form(url, Vec::new()).await.unwrap_err();

        assert_eq!(error.reach, Reach::Unconnected);
    }

    #[tokio::test]
    async fn http_transport_takes_only_the_metadata_servers_answer() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::header("metadata-flavor", "Google"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_string("{}"))
            .mount(&server)
            .await;
        let transport = HttpTransport::new().unwrap();

        let impostor = transport
            .fetch_metadata(format!("{}/token", server.uri()))
            .await;

        assert!(impostor.is_err());
    }

    #[test]
    fn debug_shows_a_token_responses_length_and_never_its_body() {
        let response = TokenResponse {
            status: 200,
            body: br#"{"access_token": "ya29.granted"}"#.to_vec(),
        };

        let shown = format!("{response:?}");

        assert_eq!(shown, "TokenResponse { status: 200, body: <32 bytes> }");
    }
}
