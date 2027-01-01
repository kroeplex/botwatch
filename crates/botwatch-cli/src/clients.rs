//! The Google Cloud APIs a run or a peek calls: Pub/Sub's, for the Pub/Sub engine that
//! serves Pub/Sub sources and the doorbell, and IAM's, for `gcp_iam` sources, each authorized
//! through Application Default Credentials and calling its API where the test settings say.

use std::sync::Arc;

use botwatch::adc::Adc;
use botwatch::adc::HttpTransport;
use botwatch::adc::Places;
use botwatch::adc::TokenTransport;
use botwatch::gcp::Authorizer;
use botwatch::gcp_iam;
use botwatch::gcp_iam::api::IamApi;
use botwatch::gcp_iam::client::IamClient;
use botwatch::http::Budget;
use botwatch::pubsub;
use botwatch::pubsub::api::PubSubApi;
use botwatch::pubsub::client::PubSubClient;

/// The test setting naming the Pub/Sub REST API's base URL.
const PUBSUB_API_URL: &str = "BOTWATCH_PUBSUB_API_URL";

/// The test setting naming Resource Manager's base URL.
const RESOURCE_MANAGER_API_URL: &str = "BOTWATCH_RESOURCE_MANAGER_API_URL";

/// The test setting naming the Cloud Storage JSON API's base URL.
const STORAGE_API_URL: &str = "BOTWATCH_STORAGE_API_URL";

/// The base URL the test setting `variable` gives an API in place of its own, if it's set
/// and not empty, or else `default`.
fn api_url(variable: &str, default: &str) -> String {
    std::env::var(variable)
        .ok()
        .filter(|url| !url.is_empty())
        .unwrap_or_else(|| default.to_owned())
}

/// Application Default Credentials for `scope`, looked for on first use.
fn credentials(scope: &str, transport: &Arc<dyn TokenTransport>) -> Arc<dyn Authorizer> {
    Arc::new(Adc::new(
        &[scope],
        Places::from_environment(),
        transport.clone(),
    ))
}

/// The Google Cloud APIs, each authorized through Application Default Credentials, which
/// they look for only once a call needs them.
pub struct Apis {
    pub pubsub: Arc<dyn PubSubApi>,
    pub iam: Arc<dyn IamApi>,
}

impl Apis {
    /// The APIs, at their own base URLs, unless the test settings name others, an IAM call
    /// retrying the API failing within `budget`.
    pub fn new(budget: Budget) -> anyhow::Result<Self> {
        let transport: Arc<dyn TokenTransport> = Arc::new(HttpTransport::new()?);

        let pubsub = PubSubClient::new(
            credentials(pubsub::api::SCOPE, &transport),
            &api_url(PUBSUB_API_URL, pubsub::api::DEFAULT_BASE_URL),
        )?;

        let iam = IamClient::new(
            credentials(gcp_iam::api::SCOPE, &transport),
            &api_url(
                RESOURCE_MANAGER_API_URL,
                gcp_iam::api::DEFAULT_RESOURCE_MANAGER_URL,
            ),
            &api_url(STORAGE_API_URL, gcp_iam::api::DEFAULT_STORAGE_URL),
            budget,
        )?;

        Ok(Self {
            pubsub: Arc::new(pubsub),
            iam: Arc::new(iam),
        })
    }
}
