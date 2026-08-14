use std::collections::BTreeSet;
use std::env;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use reqwest::{Method, StatusCode};
use secrecy::{ExposeSecret, SecretString};
use serde::Serialize;
use serde::de::DeserializeOwned;
use url::Url;

use repobox_core::provider::{
    Branch, ConnectionUrls, CreateBranchRequest, CreateReconciliationObservation, Database,
    DatabaseProvider, DatabaseRole, ObservedBranch, ObservedBranchListing, ProviderCapabilities,
};
use repobox_core::{ErrorKind, RepoboxError, Result};

use crate::models::{
    BranchResponse, CreateBranchBody, OrganizationResponse, OrganizationsResponse, ProjectResponse,
    ProjectsResponse, RenameBranchBody,
};

const DEFAULT_API_URL: &str = "https://api.xata.tech";
const MAX_RETRIES: usize = 4;
const DEFAULT_READY_TIMEOUT: Duration = Duration::from_mins(15);
const READY_POLL_INTERVAL: Duration = Duration::from_secs(5);
const HEALTHY_STATUS: &str = "STATUS_TYPE_HEALTHY";

#[derive(Clone, Debug)]
pub struct XataCredentials {
    api_key: SecretString,
}

impl XataCredentials {
    pub fn new(api_key: impl Into<String>) -> Self {
        Self {
            api_key: SecretString::from(api_key.into()),
        }
    }

    fn authenticate(&self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        request.bearer_auth(self.api_key.expose_secret())
    }
}

#[derive(Clone, Debug)]
pub struct XataDefaults {
    pub region: String,
    pub instance_type: String,
    pub postgres_version: String,
    pub replicas: u8,
}

impl XataDefaults {
    pub fn new(
        region: impl Into<String>,
        instance_type: impl Into<String>,
        postgres_version: impl Into<String>,
        replicas: u8,
    ) -> Self {
        Self {
            region: region.into(),
            instance_type: instance_type.into(),
            postgres_version: postgres_version.into(),
            replicas,
        }
    }
}

#[derive(Clone)]
pub struct XataClient {
    http: reqwest::Client,
    base_url: Url,
    credentials: XataCredentials,
    defaults: XataDefaults,
}

impl XataClient {
    pub fn new(credentials: XataCredentials, defaults: XataDefaults) -> Result<Self> {
        let base_url =
            env::var("REPOBOX_XATA_API_URL").unwrap_or_else(|_| DEFAULT_API_URL.to_owned());
        Self::with_base_url(credentials, defaults, base_url)
    }

    pub fn with_base_url(
        credentials: XataCredentials,
        defaults: XataDefaults,
        base_url: impl AsRef<str>,
    ) -> Result<Self> {
        if credentials.api_key.expose_secret().trim().is_empty() {
            return Err(RepoboxError::new(
                ErrorKind::Authentication,
                "xata_api_key_missing",
                "The Xata API key is empty",
            )
            .with_suggestion("Load XATA_ORG_API_KEY from the preprod tooling secret bundle."));
        }
        let mut base_url = Url::parse(base_url.as_ref()).map_err(|error| {
            RepoboxError::new(
                ErrorKind::Usage,
                "xata_api_url_invalid",
                format!("REPOBOX_XATA_API_URL is not a valid URL: {error}"),
            )
            .with_suggestion("Set REPOBOX_XATA_API_URL to the Xata HTTPS control-plane origin.")
        })?;
        if base_url.cannot_be_a_base()
            || !base_url.username().is_empty()
            || base_url.password().is_some()
        {
            return Err(RepoboxError::new(
                ErrorKind::Usage,
                "xata_api_url_invalid",
                "REPOBOX_XATA_API_URL must be an absolute URL without embedded credentials",
            )
            .with_suggestion("Set REPOBOX_XATA_API_URL to the Xata HTTPS control-plane origin."));
        }
        let loopback = matches!(base_url.host_str(), Some("localhost" | "127.0.0.1" | "::1"));
        if base_url.scheme() != "https" && !loopback {
            return Err(RepoboxError::new(
                ErrorKind::Usage,
                "xata_api_url_insecure",
                "REPOBOX_XATA_API_URL must use HTTPS outside loopback tests",
            )
            .with_suggestion("Use the HTTPS Xata control-plane origin."));
        }
        base_url.set_query(None);
        base_url.set_fragment(None);

        let http = reqwest::Client::builder()
            .user_agent(concat!("repobox/", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|error| {
                RepoboxError::new(ErrorKind::Runtime, "http_client_failed", error.to_string())
            })?;
        Ok(Self {
            http,
            base_url,
            credentials,
            defaults,
        })
    }

    pub async fn wait_ready(
        &self,
        organization: &str,
        project: &str,
        branch: &str,
        timeout: Duration,
    ) -> Result<Branch> {
        self.wait_ready_response(organization, project, branch, timeout)
            .await
            .map(map_branch)
    }

    async fn wait_ready_response(
        &self,
        organization: &str,
        project: &str,
        branch: &str,
        timeout: Duration,
    ) -> Result<BranchResponse> {
        self.wait_ready_response_with_interval(
            organization,
            project,
            branch,
            timeout,
            READY_POLL_INTERVAL,
        )
        .await
    }

    async fn wait_ready_response_with_interval(
        &self,
        organization: &str,
        project: &str,
        branch: &str,
        timeout: Duration,
        poll_interval: Duration,
    ) -> Result<BranchResponse> {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(branch_ready_timeout(branch));
            }
            let response = match tokio::time::timeout(
                remaining,
                self.get_branch_response(organization, project, branch),
            )
            .await
            {
                Err(_) => return Err(branch_ready_timeout(branch)),
                Ok(Ok(response)) => Some(response),
                Ok(Err(error)) if error.kind == ErrorKind::NotFound => None,
                Ok(Err(error)) => return Err(error),
            };
            if let Some(response) = response
                && response
                    .status
                    .as_ref()
                    .is_some_and(|status| status.status_type == HEALTHY_STATUS)
            {
                return Ok(response);
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(branch_ready_timeout(branch));
            }
            tokio::time::sleep(poll_interval.min(deadline - now)).await;
        }
    }

    pub async fn direct_connection_url(
        &self,
        organization: &str,
        project: &str,
        branch: &str,
    ) -> Result<Url> {
        let response = self
            .get_branch_response(organization, project, branch)
            .await?;
        let connection_string = response.connection_string.ok_or_else(|| {
            RepoboxError::new(
                ErrorKind::Runtime,
                "xata_connection_url_missing",
                "Xata branch details omitted the direct connection string",
            )
            .with_suggestion("Wait for the branch to become healthy, then retry.")
        })?;
        parse_direct_connection_url(&connection_string)
    }

    fn endpoint(&self, segments: &[&str]) -> Result<Url> {
        let mut url = self.base_url.clone();
        let mut path = url.path_segments_mut().map_err(|()| {
            RepoboxError::new(
                ErrorKind::Usage,
                "xata_api_url_invalid",
                "REPOBOX_XATA_API_URL cannot be used as a hierarchical API base URL",
            )
        })?;
        path.pop_if_empty();
        for segment in segments {
            path.push(segment);
        }
        drop(path);
        Ok(url)
    }

    async fn request<T, B>(&self, method: Method, url: Url, body: Option<&B>) -> Result<T>
    where
        T: DeserializeOwned,
        B: Serialize + ?Sized,
    {
        let bytes = self.request_bytes(method, url, body).await?;
        serde_json::from_slice(&bytes).map_err(|error| {
            RepoboxError::new(
                ErrorKind::Runtime,
                "xata_response_invalid",
                format!("Xata returned invalid JSON: {error}"),
            )
            .with_suggestion("Retry the request; report a Xata API contract change if it persists.")
            .with_doc_url("https://xata.io/docs/api-reference")
        })
    }

    async fn request_bytes<B>(&self, method: Method, url: Url, body: Option<&B>) -> Result<Vec<u8>>
    where
        B: Serialize + ?Sized,
    {
        self.request_bytes_inner(method, url, body, false)
            .await
            .map(|(bytes, _)| bytes)
    }

    async fn request_bytes_with_observed_at<B>(
        &self,
        method: Method,
        url: Url,
        body: Option<&B>,
    ) -> Result<(Vec<u8>, DateTime<Utc>)>
    where
        B: Serialize + ?Sized,
    {
        self.request_bytes_inner(method, url, body, true)
            .await
            .and_then(|(bytes, observed_at)| {
                observed_at
                    .ok_or_else(|| {
                        branch_listing_unavailable(
                            "Xata response omitted the required HTTP Date header",
                        )
                    })
                    .map(|observed_at| (bytes, observed_at))
            })
    }

    async fn request_bytes_inner<B>(
        &self,
        method: Method,
        url: Url,
        body: Option<&B>,
        require_observed_at: bool,
    ) -> Result<(Vec<u8>, Option<DateTime<Utc>>)>
    where
        B: Serialize + ?Sized,
    {
        let retryable = method == Method::GET;
        for attempt in 0..=MAX_RETRIES {
            let mut request = self.credentials.authenticate(
                self.http
                    .request(method.clone(), url.clone())
                    .header(reqwest::header::ACCEPT, "application/json"),
            );
            if let Some(body) = body {
                request = request.json(body);
            }
            let response = match request.send().await {
                Ok(response) => response,
                Err(error)
                    if retryable
                        && attempt < MAX_RETRIES
                        && (error.is_connect() || error.is_timeout()) =>
                {
                    tokio::time::sleep(backoff(attempt)).await;
                    continue;
                }
                Err(error) => {
                    return Err(RepoboxError::new(
                        ErrorKind::Runtime,
                        "xata_network_error",
                        format!("Xata request failed: {error}"),
                    )
                    .with_suggestion("Check network connectivity and retry the command."));
                }
            };
            let status = response.status();
            let request_id = response
                .headers()
                .get("x-request-id")
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            if retryable
                && attempt < MAX_RETRIES
                && matches!(
                    status,
                    StatusCode::TOO_MANY_REQUESTS
                        | StatusCode::BAD_GATEWAY
                        | StatusCode::SERVICE_UNAVAILABLE
                        | StatusCode::GATEWAY_TIMEOUT
                )
            {
                let delay = response
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| value.parse::<u64>().ok())
                    .map_or_else(|| backoff(attempt), Duration::from_secs)
                    .min(Duration::from_secs(10));
                tokio::time::sleep(delay).await;
                continue;
            }
            if status.is_success() {
                let observed_at = require_observed_at
                    .then(|| validated_observed_at(response.headers()))
                    .transpose()?;
                return response
                    .bytes()
                    .await
                    .map(|bytes| (bytes.to_vec(), observed_at))
                    .map_err(|error| {
                        RepoboxError::new(
                            ErrorKind::Runtime,
                            "xata_response_unavailable",
                            format!("Could not read the Xata response: {error}"),
                        )
                        .with_suggestion("Retry the command.")
                    });
            }
            let response_body = response.text().await.unwrap_or_default();
            return Err(api_error(
                status,
                &response_body,
                request_id,
                self.credentials.api_key.expose_secret(),
            ));
        }
        unreachable!("retry loop returns on the final attempt")
    }

    async fn delete(&self, url: Url) -> Result<()> {
        let response = self
            .credentials
            .authenticate(self.http.delete(url))
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await
            .map_err(|error| {
                RepoboxError::new(
                    ErrorKind::Runtime,
                    "xata_network_error",
                    format!("Xata request failed: {error}"),
                )
                .with_suggestion("Check network connectivity and retry the command.")
            })?;
        let status = response.status();
        if status.is_success() {
            return Ok(());
        }
        let request_id = response
            .headers()
            .get("x-request-id")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let response_body = response.text().await.unwrap_or_default();
        Err(api_error(
            status,
            &response_body,
            request_id,
            self.credentials.api_key.expose_secret(),
        ))
    }

    async fn list_branch_responses(
        &self,
        organization: &str,
        project: &str,
    ) -> Result<Vec<BranchResponse>> {
        let url = self.endpoint(&[
            "organizations",
            organization,
            "projects",
            project,
            "branches",
        ])?;
        let bytes = self
            .request_bytes::<serde_json::Value>(Method::GET, url, None)
            .await?;
        if bytes.iter().all(u8::is_ascii_whitespace) {
            return Err(branch_listing_unavailable(
                "Xata returned an empty branch listing response",
            ));
        }
        let value: serde_json::Value = serde_json::from_slice(&bytes).map_err(|_| {
            branch_listing_unavailable("Xata returned an invalid branch listing response")
        })?;
        let entries = value
            .get("branches")
            .and_then(serde_json::Value::as_array)
            .ok_or_else(|| {
                branch_listing_unavailable(
                    "Xata returned a branch listing whose `branches` field is not an array",
                )
            })?;
        entries
            .iter()
            .cloned()
            .map(|entry| {
                serde_json::from_value(entry).map_err(|_| {
                    branch_listing_unavailable(
                        "Xata returned a malformed element in the branch listing",
                    )
                })
            })
            .collect()
    }

    async fn list_observed_branch_responses(
        &self,
        organization: &str,
        project: &str,
    ) -> Result<(Vec<BranchResponse>, DateTime<Utc>)> {
        let url = self.endpoint(&[
            "organizations",
            organization,
            "projects",
            project,
            "branches",
        ])?;
        let (bytes, observed_at) = self
            .request_bytes_with_observed_at::<serde_json::Value>(Method::GET, url, None)
            .await?;
        let value: serde_json::Value = serde_json::from_slice(&bytes).map_err(|_| {
            branch_listing_unavailable("Xata returned an invalid branch listing response")
        })?;
        let entries = value
            .get("branches")
            .and_then(serde_json::Value::as_array)
            .ok_or_else(|| {
                branch_listing_unavailable(
                    "Xata returned a branch listing whose `branches` field is not an array",
                )
            })?;
        if entries.is_empty() {
            return Err(branch_listing_unavailable(
                "Xata returned an empty branch listing response",
            ));
        }
        let branches = entries
            .iter()
            .cloned()
            .map(|entry| {
                serde_json::from_value(entry).map_err(|_| {
                    branch_listing_unavailable(
                        "Xata returned a malformed element in the branch listing",
                    )
                })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok((branches, observed_at))
    }

    async fn get_observed_branch_response(
        &self,
        organization: &str,
        project: &str,
        branch_id: &str,
    ) -> Result<(BranchResponse, DateTime<Utc>)> {
        let url = self.endpoint(&[
            "organizations",
            organization,
            "projects",
            project,
            "branches",
            branch_id,
        ])?;
        let (bytes, observed_at) = self
            .request_bytes_with_observed_at::<serde_json::Value>(Method::GET, url, None)
            .await?;
        let branch = serde_json::from_slice(&bytes).map_err(|_| {
            branch_listing_unavailable("Xata returned an invalid branch detail response")
        })?;
        Ok((branch, observed_at))
    }

    async fn get_branch_response(
        &self,
        organization: &str,
        project: &str,
        branch: &str,
    ) -> Result<BranchResponse> {
        let url = self.endpoint(&[
            "organizations",
            organization,
            "projects",
            project,
            "branches",
            branch,
        ])?;
        self.request::<_, serde_json::Value>(Method::GET, url, None)
            .await
    }

    fn verify_created_configuration(&self, response: &BranchResponse) -> Result<()> {
        let configuration = response.configuration.as_ref().ok_or_else(|| {
            branch_configuration_mismatch(
                &response.name,
                "the describe response omitted `configuration`",
            )
        })?;
        let expected_major = postgres_major(&self.defaults.postgres_version).ok_or_else(|| {
            RepoboxError::new(
                ErrorKind::Usage,
                "xata_postgres_version_invalid",
                format!(
                    "Configured Xata PostgreSQL version `{}` has no major version",
                    self.defaults.postgres_version
                ),
            )
            .with_suggestion("Use a version such as `18` or `postgres:18.4`.")
        })?;
        let actual_major = postgres_major(&configuration.image).ok_or_else(|| {
            branch_configuration_mismatch(
                &response.name,
                "the describe response carried an unrecognized PostgreSQL image",
            )
        })?;
        if actual_major != expected_major {
            return Err(branch_configuration_mismatch(
                &response.name,
                &format!(
                    "expected PostgreSQL major {expected_major}, got image `{}`",
                    configuration.image
                ),
            ));
        }
        if response.region != self.defaults.region {
            return Err(branch_configuration_mismatch(
                &response.name,
                &format!(
                    "expected region `{}`, got `{}`",
                    self.defaults.region, response.region
                ),
            ));
        }
        if configuration.instance_type != self.defaults.instance_type {
            return Err(branch_configuration_mismatch(
                &response.name,
                &format!(
                    "expected instance type `{}`, got `{}`",
                    self.defaults.instance_type, configuration.instance_type
                ),
            ));
        }
        if configuration.replicas != self.defaults.replicas {
            return Err(branch_configuration_mismatch(
                &response.name,
                &format!(
                    "expected {} replica(s), got {}",
                    self.defaults.replicas, configuration.replicas
                ),
            ));
        }
        Ok(())
    }
}

#[async_trait]
impl DatabaseProvider for XataClient {
    fn name(&self) -> &'static str {
        "xata"
    }

    async fn validate_auth(&self) -> Result<ProviderCapabilities> {
        let url = self.endpoint(&["organizations"])?;
        let _: OrganizationsResponse = self
            .request::<_, serde_json::Value>(Method::GET, url, None)
            .await?;
        Ok(ProviderCapabilities {
            accesses: BTreeSet::new(),
        })
    }

    async fn list_organizations(&self) -> Result<Vec<repobox_core::provider::Organization>> {
        let url = self.endpoint(&["organizations"])?;
        let response: OrganizationsResponse = self
            .request::<_, serde_json::Value>(Method::GET, url, None)
            .await?;
        Ok(response
            .organizations
            .into_iter()
            .map(|OrganizationResponse { name }| repobox_core::provider::Organization { name })
            .collect())
    }

    async fn list_databases(&self, organization: &str) -> Result<Vec<Database>> {
        let url = self.endpoint(&["organizations", organization, "projects"])?;
        let response: ProjectsResponse = self
            .request::<_, serde_json::Value>(Method::GET, url, None)
            .await?;
        Ok(response
            .projects
            .into_iter()
            .map(|ProjectResponse { id, name }| Database {
                id,
                name,
                ready: true,
                region: None,
            })
            .collect())
    }

    async fn list_branches(&self, organization: &str, database: &str) -> Result<Vec<Branch>> {
        Ok(self
            .list_branch_responses(organization, database)
            .await?
            .into_iter()
            .map(map_branch)
            .collect())
    }

    async fn get_branch(&self, organization: &str, database: &str, branch: &str) -> Result<Branch> {
        self.get_branch_response(organization, database, branch)
            .await
            .map(map_branch)
    }

    async fn create_branch(&self, request: &CreateBranchRequest) -> Result<Branch> {
        if request.backup_id.is_some() {
            return Err(RepoboxError::new(
                ErrorKind::Usage,
                "xata_backup_branch_unsupported",
                "Xata branches cannot be created from a PlanetScale backup identifier",
            )
            .with_suggestion("Create the Xata branch from its parent branch instead."));
        }
        // Xata's child-branch endpoint accepts only an inherited parent/name
        // request. Sizing is inherited rather than accepted in this POST, so
        // verify every configured default against the describe response before
        // returning credentials or treating the branch as usable.
        let body = CreateBranchBody {
            name: &request.name,
            mode: "inherit",
            parent_id: &request.parent_branch,
        };
        let url = self.endpoint(&[
            "organizations",
            &request.organization,
            "projects",
            &request.database,
            "branches",
        ])?;
        let created: BranchResponse = self.request(Method::POST, url, Some(&body)).await?;
        verify_created_identity(&created, &request.name)?;
        let ready = self
            .wait_ready_response(
                &request.organization,
                &request.database,
                &created.id,
                DEFAULT_READY_TIMEOUT,
            )
            .await?;
        verify_created_identity(&ready, &request.name)?;
        self.verify_created_configuration(&ready)?;
        Ok(map_branch(ready))
    }

    async fn rename_branch(
        &self,
        organization: &str,
        database: &str,
        branch: &str,
        new_name: &str,
    ) -> Result<Branch> {
        let url = self.endpoint(&[
            "organizations",
            organization,
            "projects",
            database,
            "branches",
            branch,
        ])?;
        let _: BranchResponse = self
            .request(
                Method::PATCH,
                url,
                Some(&RenameBranchBody { name: new_name }),
            )
            .await?;
        self.get_branch(organization, database, branch).await
    }

    async fn delete_branch(&self, organization: &str, database: &str, branch: &str) -> Result<()> {
        let url = self.endpoint(&[
            "organizations",
            organization,
            "projects",
            database,
            "branches",
            branch,
        ])?;
        self.delete(url).await
    }

    async fn list_observed_branches(
        &self,
        organization: &str,
        database: &str,
    ) -> Result<ObservedBranchListing> {
        let (branches, observed_at) = self
            .list_observed_branch_responses(organization, database)
            .await?;
        Ok(ObservedBranchListing {
            branches: branches.into_iter().map(map_branch).collect(),
            observed_at,
        })
    }

    async fn get_observed_branch(
        &self,
        organization: &str,
        database: &str,
        branch_id: &str,
    ) -> Result<ObservedBranch> {
        let (branch, observed_at) = self
            .get_observed_branch_response(organization, database, branch_id)
            .await?;
        Ok(ObservedBranch {
            branch: map_branch(branch),
            observed_at,
        })
    }

    async fn delete_branch_by_id(
        &self,
        organization: &str,
        database: &str,
        branch_id: &str,
    ) -> Result<()> {
        self.delete_branch(organization, database, branch_id).await
    }

    async fn observe_create_reconciliation(
        &self,
        organization: &str,
        database: &str,
        canonical_name: &str,
    ) -> Result<Vec<CreateReconciliationObservation>> {
        let candidates = self
            .list_branch_responses(organization, database)
            .await?
            .into_iter()
            .filter(|branch| branch.name == canonical_name)
            .collect::<Vec<_>>();
        let mut observations = Vec::with_capacity(candidates.len());
        for candidate in candidates {
            // Listing responses are intentionally not trusted for lifecycle
            // identity: re-read each immutable id and require the complete
            // detail response without collapsing same-name ambiguity.
            let detail = self
                .get_branch_response(organization, database, &candidate.id)
                .await?;
            observations.push(reconciliation_observation(detail, canonical_name)?);
        }
        Ok(observations)
    }

    async fn direct_connection_url(
        &self,
        organization: &str,
        database: &str,
        branch: &str,
    ) -> Result<Url> {
        Self::direct_connection_url(self, organization, database, branch).await
    }

    fn connection_urls(&self, role: &DatabaseRole) -> Result<ConnectionUrls> {
        let direct = parse_direct_connection_url(&role.access_host_url)?;
        // Xata's transaction pooler breaks advisory locks and session-scoped
        // set_config. Both trait slots deliberately carry the same direct URL.
        Ok(ConnectionUrls {
            pooled: direct.clone(),
            direct,
        })
    }
}

fn reconciliation_observation(
    response: BranchResponse,
    canonical_name: &str,
) -> Result<CreateReconciliationObservation> {
    let configuration = response.configuration.ok_or_else(|| {
        branch_listing_unavailable("Xata omitted branch configuration during create reconciliation")
    })?;
    let parent_id = response.parent_id.ok_or_else(|| {
        branch_listing_unavailable("Xata omitted parent identity during create reconciliation")
    })?;
    let postgres_version = postgres_major(&configuration.image)
        .ok_or_else(|| {
            branch_listing_unavailable(
                "Xata returned an unrecognized PostgreSQL image during create reconciliation",
            )
        })?
        .to_owned();
    if response.id.is_empty()
        || response.name != canonical_name
        || parent_id.is_empty()
        || response.region.is_empty()
        || configuration.image.is_empty()
        || configuration.instance_type.is_empty()
    {
        return Err(branch_listing_unavailable(
            "Xata returned incomplete identity facts during create reconciliation",
        ));
    }
    Ok(CreateReconciliationObservation {
        provider_id: response.id,
        canonical_name: response.name,
        parent_id,
        region: response.region,
        postgres_image: configuration.image,
        postgres_version,
        instance_type: configuration.instance_type,
        replicas: configuration.replicas,
    })
}

fn verify_created_identity(response: &BranchResponse, requested_name: &str) -> Result<()> {
    if response.id.is_empty() || response.name != requested_name {
        return Err(RepoboxError::new(
            ErrorKind::Conflict,
            "xata_branch_identity_mismatch",
            "Xata returned a branch identity that does not match the requested logical name",
        )
        .with_suggestion("Do not use or delete the returned branch automatically. Inspect the Xata create response and reconcile it manually."));
    }
    Ok(())
}

fn map_branch(response: BranchResponse) -> Branch {
    let state = response
        .status
        .as_ref()
        .map_or_else(|| "unknown".to_owned(), |status| status.status_type.clone());
    let ready = state == HEALTHY_STATUS;
    Branch {
        id: response.id,
        name: response.name,
        state,
        ready,
        production: false,
        created_at: response.created_at,
    }
}

fn validated_observed_at(headers: &reqwest::header::HeaderMap) -> Result<DateTime<Utc>> {
    let values = headers.get_all(reqwest::header::DATE);
    let mut values = values.iter();
    let value = values.next().ok_or_else(|| {
        branch_listing_unavailable("Xata response omitted the required HTTP Date header")
    })?;
    if values.next().is_some() {
        return Err(branch_listing_unavailable(
            "Xata response included multiple HTTP Date headers",
        ));
    }
    let value = value.to_str().map_err(|_| {
        branch_listing_unavailable("Xata response included a non-UTF-8 HTTP Date header")
    })?;
    DateTime::parse_from_rfc2822(value)
        .map(|value| value.with_timezone(&Utc))
        .map_err(|_| {
            branch_listing_unavailable("Xata response included an invalid HTTP Date header")
        })
}

fn parse_direct_connection_url(connection_string: &str) -> Result<Url> {
    let direct = Url::parse(connection_string).map_err(|_| {
        RepoboxError::new(
            ErrorKind::Runtime,
            "xata_connection_url_invalid",
            "Xata returned an invalid direct PostgreSQL connection string",
        )
        .with_suggestion("Refresh the Xata branch details and retry.")
    })?;
    let host = direct.host_str().unwrap_or_default().to_ascii_lowercase();
    if !matches!(direct.scheme(), "postgres" | "postgresql")
        || direct.host_str().is_none()
        || direct.port().is_some_and(|port| port != 5432)
        || host.contains("pooler")
        || host.contains("pooled")
    {
        return Err(RepoboxError::new(
            ErrorKind::Runtime,
            "xata_pooler_url_refused",
            "Xata returned a pooled or non-PostgreSQL connection URL",
        )
        .with_suggestion("Use the branch primary/direct connection string on port 5432."));
    }
    Ok(direct)
}

fn postgres_major(version: &str) -> Option<&str> {
    version
        .strip_prefix("postgres:")
        .unwrap_or(version)
        .split('.')
        .next()
        .filter(|major| {
            !major.is_empty() && major.chars().all(|character| character.is_ascii_digit())
        })
}

fn backoff(attempt: usize) -> Duration {
    Duration::from_secs(1_u64 << attempt.min(4))
}

fn branch_listing_unavailable(message: &str) -> RepoboxError {
    RepoboxError::new(
        ErrorKind::Runtime,
        "xata_branch_listing_unavailable",
        message,
    )
    .with_suggestion("Treat provider state as unknown and retry; never prune from this response.")
    .with_doc_url("https://xata.io/docs/api-reference/branches")
}

fn branch_configuration_mismatch(branch: &str, detail: &str) -> RepoboxError {
    RepoboxError::new(
        ErrorKind::Conflict,
        "xata_branch_configuration_mismatch",
        format!("Xata branch `{branch}` configuration mismatch: {detail}"),
    )
    .with_suggestion(
        "Delete the mismatched sandbox branch and verify the configured Xata defaults.",
    )
}

fn branch_ready_timeout(branch: &str) -> RepoboxError {
    RepoboxError::new(
        ErrorKind::Runtime,
        "xata_branch_ready_timeout",
        format!("Xata branch `{branch}` did not become healthy before the deadline"),
    )
    .with_suggestion("Inspect the branch in Xata, then retry or delete the incomplete branch.")
}

fn api_error(
    status: StatusCode,
    body: &str,
    request_id: Option<String>,
    credential: &str,
) -> RepoboxError {
    let (kind, code, suggestion) = match status {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => (
            ErrorKind::Authentication,
            "xata_authentication_required",
            "Set a valid organization-scoped Xata API key with branch access.",
        ),
        StatusCode::NOT_FOUND => (
            ErrorKind::NotFound,
            "xata_resource_not_found",
            "Refresh Xata provider state and verify the organization, project, and branch IDs.",
        ),
        StatusCode::CONFLICT => (
            ErrorKind::Conflict,
            "xata_conflict",
            "Inspect the existing Xata branch and choose a unique branch name.",
        ),
        _ => (
            ErrorKind::Runtime,
            "xata_api_error",
            "Retry the command; inspect the Xata control plane if the error persists.",
        ),
    };
    let message = serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|value| value.get("message")?.as_str().map(str::to_owned))
        .unwrap_or_else(|| format!("Xata returned HTTP {status}"))
        .replace(credential, "[REDACTED]");
    let mut error = RepoboxError::new(kind, code, message)
        .with_suggestion(suggestion)
        .with_doc_url("https://xata.io/docs/api-reference");
    if let Some(request_id) = request_id {
        error = error.with_request_id(request_id);
    }
    error
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use repobox_core::provider::DatabaseProvider;
    use wiremock::matchers::{body_json, header, method, path};
    use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

    use super::*;

    fn credentials() -> XataCredentials {
        XataCredentials::new("xata-test-api-key")
    }

    fn defaults() -> XataDefaults {
        XataDefaults::new("us-west-2", "xata.small", "18", 1)
    }

    fn branch_summary() -> serde_json::Value {
        serde_json::json!({
            "id": "br_123",
            "name": "rbx-example",
            "createdAt": "2026-08-10T12:00:00Z",
            "parentID": "br_parent",
            "region": "us-west-2"
        })
    }

    fn branch_detail(status_type: &str) -> serde_json::Value {
        serde_json::json!({
            "id": "br_123",
            "name": "rbx-example",
            "createdAt": "2026-08-10T12:00:00Z",
            "parentID": "br_parent",
            "region": "us-west-2",
            "status": {"statusType": status_type},
            "configuration": {
                "image": "postgres:18.4",
                "instanceType": "xata.small",
                "replicas": 1
            },
            "connectionString": "postgresql://xata:[REDACTED]@rw.example.xata.tech:5432/xata"
        })
    }

    fn role_with_url(url: &str) -> DatabaseRole {
        DatabaseRole {
            id: "br_123".to_owned(),
            name: "xata".to_owned(),
            username: "xata".to_owned(),
            password: None,
            database_name: "xata".to_owned(),
            access_host_url: url.to_owned(),
        }
    }

    struct TransientThenSuccess {
        calls: Arc<AtomicUsize>,
    }

    impl Respond for TransientThenSuccess {
        fn respond(&self, _request: &Request) -> ResponseTemplate {
            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                ResponseTemplate::new(503).insert_header("retry-after", "0")
            } else {
                ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "organizations": []
                }))
            }
        }
    }

    struct NotFoundThenHealthy {
        calls: Arc<AtomicUsize>,
    }

    impl Respond for NotFoundThenHealthy {
        fn respond(&self, _request: &Request) -> ResponseTemplate {
            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                ResponseTemplate::new(404)
            } else {
                ResponseTemplate::new(200).set_body_json(branch_detail(HEALTHY_STATUS))
            }
        }
    }

    #[tokio::test]
    async fn validate_auth_uses_bearer_api_key() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/organizations"))
            .and(header("authorization", "Bearer xata-test-api-key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "organizations": []
            })))
            .mount(&server)
            .await;
        let client = XataClient::with_base_url(credentials(), defaults(), server.uri()).unwrap();
        client.validate_auth().await.unwrap();
    }

    #[tokio::test]
    async fn listing_happy_path_uses_live_wrapper_shape() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/organizations/acme/projects/prj_123/branches"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "branches": [branch_summary()]
            })))
            .mount(&server)
            .await;
        let client = XataClient::with_base_url(credentials(), defaults(), server.uri()).unwrap();
        let branches = client.list_branches("acme", "prj_123").await.unwrap();
        assert_eq!(branches.len(), 1);
        assert_eq!(branches[0].name, "rbx-example");
        assert_eq!(branches[0].state, "unknown");
        assert!(!branches[0].ready);
    }

    #[tokio::test]
    async fn observed_branch_time_requires_same_response_date() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/organizations/acme/projects/prj_123/branches"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("date", "Fri, 14 Aug 2026 05:00:00 GMT")
                    .set_body_json(serde_json::json!({"branches": [branch_summary()]})),
            )
            .mount(&server)
            .await;
        let client = XataClient::with_base_url(credentials(), defaults(), server.uri()).unwrap();
        let listing = client
            .list_observed_branches("acme", "prj_123")
            .await
            .unwrap();
        assert_eq!(listing.branches.len(), 1);
        assert_eq!(
            listing.observed_at,
            DateTime::parse_from_rfc2822("Fri, 14 Aug 2026 05:00:00 GMT")
                .unwrap()
                .with_timezone(&Utc)
        );

        let invalid_server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("date", "not-an-http-date")
                    .set_body_json(serde_json::json!({"branches": [branch_summary()]})),
            )
            .mount(&invalid_server)
            .await;
        let invalid = XataClient::with_base_url(credentials(), defaults(), invalid_server.uri())
            .unwrap()
            .list_observed_branches("acme", "prj_123")
            .await
            .unwrap_err();
        assert_eq!(invalid.code, "xata_branch_listing_unavailable");
    }

    #[tokio::test]
    async fn create_reconciliation_observation_preserves_parent_and_full_config() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/organizations/acme/projects/prj_123/branches"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "branches": [branch_summary()]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/organizations/acme/projects/prj_123/branches/br_123"))
            .respond_with(ResponseTemplate::new(200).set_body_json(branch_detail(HEALTHY_STATUS)))
            .mount(&server)
            .await;
        let client = XataClient::with_base_url(credentials(), defaults(), server.uri()).unwrap();
        let observed = client
            .observe_create_reconciliation("acme", "prj_123", "rbx-example")
            .await
            .unwrap();
        assert_eq!(
            observed,
            [CreateReconciliationObservation {
                provider_id: "br_123".to_owned(),
                canonical_name: "rbx-example".to_owned(),
                parent_id: "br_parent".to_owned(),
                region: "us-west-2".to_owned(),
                postgres_image: "postgres:18.4".to_owned(),
                postgres_version: "18".to_owned(),
                instance_type: "xata.small".to_owned(),
                replicas: 1,
            }]
        );
    }

    #[tokio::test]
    async fn empty_listing_body_is_unknown_not_empty() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/organizations/acme/projects/prj_123/branches"))
            .respond_with(ResponseTemplate::new(200).set_body_string("  \n"))
            .mount(&server)
            .await;
        let client = XataClient::with_base_url(credentials(), defaults(), server.uri()).unwrap();
        let error = client.list_branches("acme", "prj_123").await.unwrap_err();
        assert_eq!(error.code, "xata_branch_listing_unavailable");
    }

    #[tokio::test]
    async fn non_array_listing_is_unknown_not_empty() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/organizations/acme/projects/prj_123/branches"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "branches": {"id": "br_123"}
            })))
            .mount(&server)
            .await;
        let client = XataClient::with_base_url(credentials(), defaults(), server.uri()).unwrap();
        let error = client.list_branches("acme", "prj_123").await.unwrap_err();
        assert_eq!(error.code, "xata_branch_listing_unavailable");
    }

    #[tokio::test]
    async fn malformed_listing_element_is_unknown_not_silently_skipped() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/organizations/acme/projects/prj_123/branches"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "branches": [{"name": "missing-id"}]
            })))
            .mount(&server)
            .await;
        let client = XataClient::with_base_url(credentials(), defaults(), server.uri()).unwrap();
        let error = client.list_branches("acme", "prj_123").await.unwrap_err();
        assert_eq!(error.code, "xata_branch_listing_unavailable");
    }

    #[tokio::test]
    async fn duplicate_name_conflict_has_stable_classification() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/organizations/acme/projects/prj_123/branches"))
            .respond_with(ResponseTemplate::new(409).set_body_json(serde_json::json!({
                "message": "branch already exists"
            })))
            .expect(1)
            .mount(&server)
            .await;
        let client = XataClient::with_base_url(credentials(), defaults(), server.uri()).unwrap();
        let error = client
            .create_branch(&CreateBranchRequest {
                organization: "acme".to_owned(),
                database: "prj_123".to_owned(),
                name: "rbx-example".to_owned(),
                parent_branch: "br_parent".to_owned(),
                backup_id: None,
                cluster_size: None,
            })
            .await
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Conflict);
        assert_eq!(error.code, "xata_conflict");
    }

    #[tokio::test]
    async fn forbidden_and_not_found_have_stable_classification() {
        for (status, kind, code) in [
            (
                StatusCode::FORBIDDEN,
                ErrorKind::Authentication,
                "xata_authentication_required",
            ),
            (
                StatusCode::NOT_FOUND,
                ErrorKind::NotFound,
                "xata_resource_not_found",
            ),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/organizations/acme/projects/prj_123/branches/br_123"))
                .respond_with(ResponseTemplate::new(status.as_u16()))
                .mount(&server)
                .await;
            let client =
                XataClient::with_base_url(credentials(), defaults(), server.uri()).unwrap();
            let error = client
                .get_branch("acme", "prj_123", "br_123")
                .await
                .unwrap_err();
            assert_eq!(error.kind, kind);
            assert_eq!(error.code, code);
        }
    }

    #[tokio::test]
    async fn create_from_parent_waits_until_ready_and_verifies_configuration() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/organizations/acme/projects/prj_123/branches"))
            .and(body_json(serde_json::json!({
                "name": "rbx-example",
                "mode": "inherit",
                "parentID": "br_parent"
            })))
            .respond_with(ResponseTemplate::new(201).set_body_json(branch_summary()))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/organizations/acme/projects/prj_123/branches/br_123"))
            .respond_with(ResponseTemplate::new(200).set_body_json(branch_detail(HEALTHY_STATUS)))
            .mount(&server)
            .await;
        let client = XataClient::with_base_url(credentials(), defaults(), server.uri()).unwrap();
        let branch = client
            .create_branch(&CreateBranchRequest {
                organization: "acme".to_owned(),
                database: "prj_123".to_owned(),
                name: "rbx-example".to_owned(),
                parent_branch: "br_parent".to_owned(),
                backup_id: None,
                cluster_size: None,
            })
            .await
            .unwrap();
        assert!(branch.ready);
        assert_eq!(branch.state, HEALTHY_STATUS);
    }

    #[tokio::test]
    async fn create_refuses_returned_branch_with_a_different_name() {
        let server = MockServer::start().await;
        let mut wrong = branch_summary();
        wrong["id"] = serde_json::json!("br_preprod");
        wrong["name"] = serde_json::json!("preprod");
        Mock::given(method("POST"))
            .and(path("/organizations/acme/projects/prj_123/branches"))
            .respond_with(ResponseTemplate::new(201).set_body_json(wrong))
            .expect(1)
            .mount(&server)
            .await;
        let client = XataClient::with_base_url(credentials(), defaults(), server.uri()).unwrap();

        let error = client
            .create_branch(&CreateBranchRequest {
                organization: "acme".to_owned(),
                database: "prj_123".to_owned(),
                name: "rbx-example".to_owned(),
                parent_branch: "br_parent".to_owned(),
                backup_id: None,
                cluster_size: None,
            })
            .await
            .unwrap_err();

        assert_eq!(error.code, "xata_branch_identity_mismatch");
        assert!(error.suggestion.is_some());
    }

    #[test]
    fn created_branch_rejects_mismatched_instance_type() {
        let mut detail = branch_detail(HEALTHY_STATUS);
        detail["configuration"]["instanceType"] = serde_json::json!("xata.medium");
        let response: BranchResponse = serde_json::from_value(detail).unwrap();
        let client =
            XataClient::with_base_url(credentials(), defaults(), "https://api.example.test")
                .unwrap();

        let error = client.verify_created_configuration(&response).unwrap_err();
        assert_eq!(error.code, "xata_branch_configuration_mismatch");
        assert!(
            error
                .message
                .contains("expected instance type `xata.small`")
        );
    }

    #[test]
    fn created_branch_rejects_mismatched_replica_count() {
        let mut detail = branch_detail(HEALTHY_STATUS);
        detail["configuration"]["replicas"] = serde_json::json!(2);
        let response: BranchResponse = serde_json::from_value(detail).unwrap();
        let client =
            XataClient::with_base_url(credentials(), defaults(), "https://api.example.test")
                .unwrap();

        let error = client.verify_created_configuration(&response).unwrap_err();
        assert_eq!(error.code, "xata_branch_configuration_mismatch");
        assert!(error.message.contains("expected 1 replica(s), got 2"));
    }

    #[tokio::test]
    async fn direct_connection_url_comes_from_describe_and_refuses_pooler() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/organizations/acme/projects/prj_123/branches/br_123"))
            .respond_with(ResponseTemplate::new(200).set_body_json(branch_detail(HEALTHY_STATUS)))
            .mount(&server)
            .await;
        let client = XataClient::with_base_url(credentials(), defaults(), server.uri()).unwrap();
        let url = client
            .direct_connection_url("acme", "prj_123", "br_123")
            .await
            .unwrap();
        assert_eq!(url.port(), Some(5432));
        assert!(!url.host_str().unwrap().contains("pool"));
    }

    #[tokio::test]
    async fn database_provider_direct_connection_url_delegates() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/organizations/acme/projects/prj_123/branches/br_123"))
            .respond_with(ResponseTemplate::new(200).set_body_json(branch_detail(HEALTHY_STATUS)))
            .mount(&server)
            .await;
        let client = XataClient::with_base_url(credentials(), defaults(), server.uri()).unwrap();
        let url = DatabaseProvider::direct_connection_url(&client, "acme", "prj_123", "br_123")
            .await
            .unwrap();
        assert_eq!(url.port(), Some(5432));
    }

    #[tokio::test]
    async fn wait_ready_tolerates_eventual_not_found_within_deadline() {
        let server = MockServer::start().await;
        let calls = Arc::new(AtomicUsize::new(0));
        Mock::given(method("GET"))
            .and(path("/organizations/acme/projects/prj_123/branches/br_123"))
            .respond_with(NotFoundThenHealthy {
                calls: Arc::clone(&calls),
            })
            .mount(&server)
            .await;
        let client = XataClient::with_base_url(credentials(), defaults(), server.uri()).unwrap();
        let branch = client
            .wait_ready_response_with_interval(
                "acme",
                "prj_123",
                "br_123",
                Duration::from_secs(1),
                Duration::from_millis(10),
            )
            .await
            .map(map_branch)
            .unwrap();
        assert!(branch.ready);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn wait_ready_bounds_an_in_flight_describe_by_the_deadline() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/organizations/acme/projects/prj_123/branches/br_123"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_millis(250))
                    .set_body_json(branch_detail(HEALTHY_STATUS)),
            )
            .mount(&server)
            .await;
        let client = XataClient::with_base_url(credentials(), defaults(), server.uri()).unwrap();
        let started = Instant::now();
        let error = client
            .wait_ready("acme", "prj_123", "br_123", Duration::from_millis(25))
            .await
            .unwrap_err();
        assert_eq!(error.code, "xata_branch_ready_timeout");
        assert!(started.elapsed() < Duration::from_millis(200));
    }

    #[tokio::test]
    async fn delete_uses_encoded_identifiers_and_does_not_retry() {
        let server = MockServer::start().await;
        Mock::given(method("DELETE"))
            .and(path(
                "/organizations/acme%2Fteam/projects/prj%2F123/branches/br%2F123",
            ))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let client = XataClient::with_base_url(credentials(), defaults(), server.uri()).unwrap();
        client
            .delete_branch("acme/team", "prj/123", "br/123")
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn get_retries_transient_control_plane_failure() {
        let server = MockServer::start().await;
        let calls = Arc::new(AtomicUsize::new(0));
        Mock::given(method("GET"))
            .and(path("/organizations"))
            .respond_with(TransientThenSuccess {
                calls: Arc::clone(&calls),
            })
            .mount(&server)
            .await;
        let client = XataClient::with_base_url(credentials(), defaults(), server.uri()).unwrap();
        client.validate_auth().await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn post_is_never_retried_on_transient_failure() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/organizations/acme/projects/prj_123/branches"))
            .respond_with(ResponseTemplate::new(503))
            .expect(1)
            .mount(&server)
            .await;
        let client = XataClient::with_base_url(credentials(), defaults(), server.uri()).unwrap();
        let error = client
            .create_branch(&CreateBranchRequest {
                organization: "acme".to_owned(),
                database: "prj_123".to_owned(),
                name: "rbx-example".to_owned(),
                parent_branch: "br_parent".to_owned(),
                backup_id: None,
                cluster_size: None,
            })
            .await
            .unwrap_err();
        assert_eq!(error.code, "xata_api_error");
    }

    #[test]
    fn connection_urls_use_direct_connection_for_both_slots() {
        let client =
            XataClient::with_base_url(credentials(), defaults(), "https://api.xata.tech").unwrap();
        let urls = client
            .connection_urls(&role_with_url(
                "postgresql://xata:secret@rw.example.xata.tech:5432/xata",
            ))
            .unwrap();
        assert_eq!(urls.direct, urls.pooled);
        assert_eq!(urls.direct.port(), Some(5432));
    }

    #[test]
    fn connection_urls_refuse_pooler_endpoint() {
        let client =
            XataClient::with_base_url(credentials(), defaults(), "https://api.xata.tech").unwrap();
        for url in [
            "postgresql://xata:secret@pooler.example.xata.tech:5432/xata",
            "postgresql://xata:secret@rw.example.xata.tech:6432/xata",
            "postgresql://xata:secret@rw.example.xata.tech:15432/xata",
        ] {
            let error = client.connection_urls(&role_with_url(url)).unwrap_err();
            assert_eq!(error.code, "xata_pooler_url_refused");
        }
    }

    #[test]
    fn credentials_and_api_base_must_not_downgrade_transport_security() {
        let missing = XataClient::with_base_url(
            XataCredentials::new(""),
            defaults(),
            "https://api.xata.tech",
        )
        .err()
        .unwrap();
        assert_eq!(missing.code, "xata_api_key_missing");

        let insecure =
            XataClient::with_base_url(credentials(), defaults(), "http://api.xata.example")
                .err()
                .unwrap();
        assert_eq!(insecure.code, "xata_api_url_insecure");
    }

    #[tokio::test]
    async fn api_errors_redact_the_credential() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/organizations"))
            .respond_with(ResponseTemplate::new(401).set_body_json(serde_json::json!({
                "message": "rejected xata-test-api-key"
            })))
            .mount(&server)
            .await;
        let client = XataClient::with_base_url(credentials(), defaults(), server.uri()).unwrap();
        let error = client.validate_auth().await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::Authentication);
        assert!(!error.message.contains("xata-test-api-key"));
        assert!(error.message.contains("[REDACTED]"));
        assert!(!format!("{:?}", credentials()).contains("xata-test-api-key"));
    }
}
