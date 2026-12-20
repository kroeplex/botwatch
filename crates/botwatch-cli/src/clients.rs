//! The Google Cloud clients a run or a peek needs: the Pub/Sub engine, for Pub/Sub sources
//! and the doorbell, and the IAM client, for `gcp_iam` sources, each authorized through
//! Application Default Credentials and calling its API where the test settings say.

use std::sync::Arc;

use botwatch::adc::Adc;
use botwatch::adc::HttpTransport;
use botwatch::adc::Places;
use botwatch::adc::TokenTransport;
use botwatch::config::Config;
use botwatch::config::SourceConfig;
use botwatch::gcp::Authorizer;
use botwatch::gcp_iam;
use botwatch::gcp_iam::api::IamApi;
use botwatch::gcp_iam::client::IamClient;
use botwatch::pubsub;
use botwatch::pubsub::client::PubSubClient;
use botwatch::pubsub::engine::Engine;
use botwatch::pubsub::engine::Outages;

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

/// The clients a run or a peek needs, each only if a source does.
#[derive(Default)]
pub struct Clients {
    /// The Pub/Sub engine, for Pub/Sub sources and the doorbell.
    pub engine: Option<Engine>,

    /// What the engine reports going down.
    pub outages: Option<Outages>,

    /// The IAM client, for `gcp_iam` sources.
    pub iam: Option<Arc<dyn IamApi>>,
}

impl Clients {
    /// The clients `config`'s sources need, with the Pub/Sub engine for the doorbell too
    /// when `has_ring`.
    pub fn of(config: &Config, has_ring: bool) -> anyhow::Result<Self> {
        let has_type = |kind: &str| config.sources().iter().any(|source| source.kind() == kind);
        let needs_engine = has_type(pubsub::TYPE) || has_ring;
        let needs_iam = has_type(gcp_iam::TYPE);

        let transport: Option<Arc<dyn TokenTransport>> = if needs_engine || needs_iam {
            Some(Arc::new(HttpTransport::new()?))
        } else {
            None
        };

        let mut clients = Self::default();

        if let (true, Some(transport)) = (needs_engine, &transport) {
            let client = PubSubClient::new(
                credentials(pubsub::api::SCOPE, transport),
                &api_url(PUBSUB_API_URL, pubsub::api::DEFAULT_BASE_URL),
            )?;

            let (engine, outages) = Engine::new(Arc::new(client));
            clients.engine = Some(engine);
            clients.outages = Some(outages);
        }

        if let (true, Some(transport)) = (needs_iam, &transport) {
            let client = IamClient::new(
                credentials(gcp_iam::api::SCOPE, transport),
                &api_url(
                    RESOURCE_MANAGER_API_URL,
                    gcp_iam::api::DEFAULT_RESOURCE_MANAGER_URL,
                ),
                &api_url(STORAGE_API_URL, gcp_iam::api::DEFAULT_STORAGE_URL),
            )?;

            clients.iam = Some(Arc::new(client));
        }

        Ok(clients)
    }
}

/// Whether `config` has a Pub/Sub source, which consumes what it reports.
pub fn has_pubsub(config: &Config) -> bool {
    config
        .sources()
        .iter()
        .any(|source| matches!(source, SourceConfig::Pubsub(_)))
}
