use std::collections::BTreeSet;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::Result;
use crate::stack_errors::StackErrorCode;

#[derive(Clone, Debug, Default, Deserialize, JsonSchema, Serialize)]
pub struct ProviderCapabilities {
    pub accesses: BTreeSet<String>,
}

impl ProviderCapabilities {
    pub fn missing<'a>(&self, required: impl IntoIterator<Item = &'a str>) -> Vec<String> {
        required
            .into_iter()
            .filter(|access| !self.accesses.contains(*access))
            .map(str::to_owned)
            .collect()
    }
}

#[derive(Clone, Debug, Deserialize, JsonSchema, Serialize)]
pub struct Organization {
    pub name: String,
}

#[derive(Clone, Debug, Deserialize, JsonSchema, Serialize)]
pub struct Database {
    pub id: String,
    pub name: String,
    pub ready: bool,
    pub region: Option<String>,
}

#[derive(Clone, Debug, Deserialize, JsonSchema, Serialize)]
pub struct Branch {
    pub id: String,
    pub name: String,
    pub state: String,
    pub ready: bool,
    pub production: bool,
    pub created_at: DateTime<Utc>,
}

/// A branch together with the provider control-plane time that observed it.
///
/// Destructive TTL decisions must never depend on the caller's wall clock. A
/// provider which cannot supply this value deliberately retains the default
/// unsupported implementation below.
#[derive(Clone, Debug)]
pub struct ObservedBranch {
    pub branch: Branch,
    pub observed_at: DateTime<Utc>,
}

/// A complete branch listing and the control-plane time from the exact
/// response that supplied it. This operational type is intentionally absent
/// from the public contract-schema registry.
#[derive(Clone, Debug)]
pub struct ObservedBranchListing {
    pub branches: Vec<Branch>,
    pub observed_at: DateTime<Utc>,
}

/// Complete, non-serialized facts used only to reconcile a durably recorded
/// create intent whose mutation response was lost.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CreateReconciliationObservation {
    pub provider_id: String,
    pub canonical_name: String,
    pub parent_id: String,
    pub region: String,
    pub postgres_image: String,
    pub postgres_version: String,
    pub instance_type: String,
    pub replicas: u8,
}

#[derive(Clone, Debug, Deserialize, JsonSchema, Serialize)]
pub struct Backup {
    pub id: String,
    pub name: String,
    pub state: String,
    pub size_bytes: u64,
    pub created_at: DateTime<Utc>,
    pub completed_at: Option<DateTime<Utc>>,
}

#[derive(Clone, Debug, Deserialize, JsonSchema, Serialize)]
pub struct DatabaseRole {
    pub id: String,
    pub name: String,
    pub username: String,
    pub password: Option<String>,
    pub database_name: String,
    pub access_host_url: String,
}

#[derive(Clone, Debug, Deserialize, JsonSchema, Serialize)]
pub struct ConnectionUrls {
    pub pooled: Url,
    pub direct: Url,
}

#[derive(Clone, Debug)]
pub struct CreateDatabaseRequest {
    pub organization: String,
    pub name: String,
    pub region: Option<String>,
    pub cluster_size: String,
    pub major_version: Option<String>,
}

#[derive(Clone, Debug)]
pub struct CreateBranchRequest {
    pub organization: String,
    pub database: String,
    pub name: String,
    pub parent_branch: String,
    pub backup_id: Option<String>,
    pub cluster_size: Option<String>,
}

#[derive(Clone, Debug)]
pub struct CreateRoleRequest {
    pub organization: String,
    pub database: String,
    pub branch: String,
    pub name: String,
    pub inherited_roles: Vec<String>,
}

#[async_trait]
pub trait DatabaseProvider: Send + Sync {
    fn name(&self) -> &'static str;

    async fn validate_auth(&self) -> Result<ProviderCapabilities>;
    async fn list_organizations(&self) -> Result<Vec<Organization>> {
        Err(provider_operation_unsupported(
            self.name(),
            "list organizations",
        ))
    }
    async fn list_databases(&self, organization: &str) -> Result<Vec<Database>>;
    async fn create_database(&self, _request: &CreateDatabaseRequest) -> Result<Database> {
        Err(provider_operation_unsupported(
            self.name(),
            "create database",
        ))
    }
    async fn delete_database(&self, _organization: &str, _database: &str) -> Result<()> {
        Err(provider_operation_unsupported(
            self.name(),
            "delete database",
        ))
    }
    async fn list_cluster_sizes(&self, _organization: &str) -> Result<Vec<String>> {
        Err(provider_operation_unsupported(
            self.name(),
            "list cluster sizes",
        ))
    }

    async fn list_branches(&self, organization: &str, database: &str) -> Result<Vec<Branch>>;
    async fn get_branch(&self, organization: &str, database: &str, branch: &str) -> Result<Branch>;
    async fn create_branch(&self, request: &CreateBranchRequest) -> Result<Branch>;
    async fn rename_branch(
        &self,
        organization: &str,
        database: &str,
        branch: &str,
        new_name: &str,
    ) -> Result<Branch>;
    async fn delete_branch(&self, organization: &str, database: &str, branch: &str) -> Result<()>;

    /// List branches with a trustworthy provider-observed timestamp.
    async fn list_observed_branches(
        &self,
        _organization: &str,
        _database: &str,
    ) -> Result<ObservedBranchListing> {
        Err(provider_operation_unsupported(
            self.name(),
            "list branches with provider-observed time",
        ))
    }

    /// Re-read one immutable provider branch id with provider-observed time.
    async fn get_observed_branch(
        &self,
        _organization: &str,
        _database: &str,
        _branch_id: &str,
    ) -> Result<ObservedBranch> {
        Err(provider_operation_unsupported(
            self.name(),
            "get a branch with provider-observed time",
        ))
    }

    /// Delete exactly one immutable provider branch id.
    async fn delete_branch_by_id(
        &self,
        _organization: &str,
        _database: &str,
        _branch_id: &str,
    ) -> Result<()> {
        Err(provider_operation_unsupported(
            self.name(),
            "delete a branch by immutable id",
        ))
    }

    /// Observe every exact-name candidate for one unresolved durable create
    /// intent. This is deliberately read-only and unsupported by default.
    async fn observe_create_reconciliation(
        &self,
        _organization: &str,
        _database: &str,
        _canonical_name: &str,
    ) -> Result<Vec<CreateReconciliationObservation>> {
        Err(provider_operation_unsupported(
            self.name(),
            "observe an unresolved branch create",
        ))
    }

    /// Return the provider's branch-scoped direct `PostgreSQL` URL.
    ///
    /// This is deliberately separate from a role URL: safety checks that run
    /// before a runtime credential is materialized need the provider-owned
    /// branch URL, and providers that cannot prove that target must fail
    /// closed.
    async fn direct_connection_url(
        &self,
        _organization: &str,
        _database: &str,
        _branch: &str,
    ) -> Result<Url> {
        Err(provider_operation_unsupported(
            self.name(),
            "get a direct branch connection URL",
        ))
    }

    async fn list_backups(
        &self,
        _organization: &str,
        _database: &str,
        _branch: &str,
    ) -> Result<Vec<Backup>> {
        Err(provider_operation_unsupported(self.name(), "list backups"))
    }
    async fn create_backup(
        &self,
        _organization: &str,
        _database: &str,
        _branch: &str,
        _name: &str,
    ) -> Result<Backup> {
        Err(provider_operation_unsupported(self.name(), "create backup"))
    }

    async fn list_roles(
        &self,
        _organization: &str,
        _database: &str,
        _branch: &str,
    ) -> Result<Vec<DatabaseRole>> {
        Err(provider_operation_unsupported(self.name(), "list roles"))
    }
    async fn create_role(&self, _request: &CreateRoleRequest) -> Result<DatabaseRole> {
        Err(provider_operation_unsupported(self.name(), "create role"))
    }
    async fn delete_role(
        &self,
        _organization: &str,
        _database: &str,
        _branch: &str,
        _role_id: &str,
        _successor: Option<&str>,
    ) -> Result<()> {
        Err(provider_operation_unsupported(self.name(), "delete role"))
    }

    fn connection_urls(&self, role: &DatabaseRole) -> Result<ConnectionUrls> {
        connection_urls(role)
    }
}

fn provider_operation_unsupported(provider: &str, operation: &str) -> crate::RepoboxError {
    StackErrorCode::ProviderOperationUnsupported.error(format!(
        "Database provider `{provider}` does not support `{operation}`"
    ))
}

pub fn connection_urls(role: &DatabaseRole) -> Result<ConnectionUrls> {
    let password = role.password.as_deref().ok_or_else(|| {
        crate::RepoboxError::new(
            crate::ErrorKind::Runtime,
            "planetscale_role_password_missing",
            "PlanetScale did not return the one-time password for a newly created role",
        )
    })?;
    let mut direct = Url::parse("postgresql://localhost").expect("static PostgreSQL URL is valid");
    direct.set_host(Some(&role.access_host_url)).map_err(|_| {
        crate::RepoboxError::new(
            crate::ErrorKind::Runtime,
            "invalid_connection_host",
            "PlanetScale returned an invalid Postgres hostname",
        )
    })?;
    direct.set_username(&role.username).map_err(|()| {
        crate::RepoboxError::new(
            crate::ErrorKind::Runtime,
            "invalid_connection_username",
            "PlanetScale returned a username that cannot be encoded in a Postgres URL",
        )
    })?;
    direct.set_password(Some(password)).map_err(|()| {
        crate::RepoboxError::new(
            crate::ErrorKind::Runtime,
            "invalid_connection_password",
            "PlanetScale returned a password that cannot be encoded in a Postgres URL",
        )
    })?;
    direct.set_path(&format!("/{}", role.database_name));
    direct.set_port(Some(5432)).map_err(|()| {
        crate::RepoboxError::new(
            crate::ErrorKind::Runtime,
            "invalid_connection_url",
            "PlanetScale returned a URL whose port cannot be changed",
        )
    })?;
    set_tls_query(&mut direct);

    let mut pooled = direct.clone();
    pooled.set_port(Some(6432)).map_err(|()| {
        crate::RepoboxError::new(
            crate::ErrorKind::Runtime,
            "invalid_connection_url",
            "PlanetScale returned a URL whose port cannot be changed",
        )
    })?;
    Ok(ConnectionUrls { pooled, direct })
}

fn set_tls_query(url: &mut Url) {
    let existing: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(key, _)| key != "sslmode" && key != "sslrootcert")
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    url.query_pairs_mut()
        .clear()
        .extend_pairs(existing)
        .append_pair("sslmode", "verify-full")
        .append_pair("sslrootcert", "system");
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};

    use super::*;

    fn block_on_ready<F: Future>(future: F) -> F::Output {
        let mut context = Context::from_waker(Waker::noop());
        let mut future = pin!(future);
        match future.as_mut().poll(&mut context) {
            Poll::Ready(output) => output,
            Poll::Pending => panic!("provider default unexpectedly performed asynchronous work"),
        }
    }

    struct BranchOnlyProvider;

    #[async_trait]
    impl DatabaseProvider for BranchOnlyProvider {
        fn name(&self) -> &'static str {
            "branch-only"
        }

        async fn validate_auth(&self) -> Result<ProviderCapabilities> {
            Ok(ProviderCapabilities::default())
        }

        async fn list_databases(&self, _organization: &str) -> Result<Vec<Database>> {
            Ok(Vec::new())
        }

        async fn list_branches(&self, _organization: &str, _database: &str) -> Result<Vec<Branch>> {
            Ok(Vec::new())
        }

        async fn get_branch(
            &self,
            _organization: &str,
            _database: &str,
            _branch: &str,
        ) -> Result<Branch> {
            unreachable!("not exercised by provider default tests")
        }

        async fn create_branch(&self, _request: &CreateBranchRequest) -> Result<Branch> {
            unreachable!("not exercised by provider default tests")
        }

        async fn rename_branch(
            &self,
            _organization: &str,
            _database: &str,
            _branch: &str,
            _new_name: &str,
        ) -> Result<Branch> {
            unreachable!("not exercised by provider default tests")
        }

        async fn delete_branch(
            &self,
            _organization: &str,
            _database: &str,
            _branch: &str,
        ) -> Result<()> {
            Ok(())
        }
    }

    fn assert_unsupported<T>(result: Result<T>) {
        let error = result.err().expect("operation must be unsupported");
        assert_eq!(error.kind, crate::ErrorKind::Usage);
        assert_eq!(error.code, "provider_operation_unsupported");
        assert_eq!(error.exit_code(), 2);
        assert!(
            error
                .suggestion
                .as_deref()
                .is_some_and(|value| !value.is_empty())
        );
    }

    #[test]
    fn branch_only_provider_gets_stable_unsupported_defaults() {
        let provider = BranchOnlyProvider;
        let database_request = CreateDatabaseRequest {
            organization: "org".to_owned(),
            name: "db".to_owned(),
            region: None,
            cluster_size: "small".to_owned(),
            major_version: None,
        };
        let role_request = CreateRoleRequest {
            organization: "org".to_owned(),
            database: "db".to_owned(),
            branch: "branch".to_owned(),
            name: "role".to_owned(),
            inherited_roles: Vec::new(),
        };

        assert_unsupported(block_on_ready(provider.list_organizations()));
        assert_unsupported(block_on_ready(provider.create_database(&database_request)));
        assert_unsupported(block_on_ready(provider.delete_database("org", "db")));
        assert_unsupported(block_on_ready(provider.list_cluster_sizes("org")));
        assert_unsupported(block_on_ready(provider.list_backups("org", "db", "branch")));
        assert_unsupported(block_on_ready(
            provider.create_backup("org", "db", "branch", "backup"),
        ));
        assert_unsupported(block_on_ready(provider.list_roles("org", "db", "branch")));
        assert_unsupported(block_on_ready(provider.create_role(&role_request)));
        assert_unsupported(block_on_ready(
            provider.delete_role("org", "db", "branch", "role", None),
        ));
    }

    #[test]
    fn direct_connection_url_default_is_unsupported() {
        let provider = BranchOnlyProvider;
        assert_unsupported(block_on_ready(
            provider.direct_connection_url("org", "db", "branch"),
        ));
    }

    #[test]
    fn observed_branch_methods_default_to_unsupported() {
        let provider = BranchOnlyProvider;
        assert_unsupported(block_on_ready(
            provider.list_observed_branches("org", "database"),
        ));
        assert_unsupported(block_on_ready(provider.get_observed_branch(
            "org",
            "database",
            "branch-id",
        )));
        assert_unsupported(block_on_ready(provider.delete_branch_by_id(
            "org",
            "database",
            "branch-id",
        )));
    }

    #[test]
    fn create_reconciliation_observation_is_additive_default_unsupported() {
        let provider = BranchOnlyProvider;
        assert_unsupported(block_on_ready(provider.observe_create_reconciliation(
            "org",
            "database",
            "rbx-feature",
        )));
    }

    #[test]
    fn branch_creation_timestamp_remains_required() {
        let missing = serde_json::json!({
            "id": "branch-1",
            "name": "feature",
            "state": "ready",
            "ready": true,
            "production": false
        });
        assert!(serde_json::from_value::<Branch>(missing).is_err());

        let timestamp = "2026-08-12T00:00:00Z";
        let branch: Branch = serde_json::from_value(serde_json::json!({
            "id": "branch-1",
            "name": "feature",
            "state": "ready",
            "ready": true,
            "production": false,
            "created_at": timestamp
        }))
        .unwrap();
        assert_eq!(branch.created_at.to_rfc3339(), "2026-08-12T00:00:00+00:00");
        let encoded = serde_json::to_value(branch).unwrap();
        assert_eq!(encoded["created_at"], timestamp);
    }

    #[test]
    fn builds_direct_and_pooled_urls_from_planetscale_hostname() {
        let mut role = DatabaseRole {
            id: "role-1".to_owned(),
            name: "app".to_owned(),
            username: "app.branch".to_owned(),
            password: Some("p@ss:/word".to_owned()),
            database_name: "app db".to_owned(),
            access_host_url: "example.horizon.psdb.cloud".to_owned(),
        };
        let urls = connection_urls(&role).unwrap();
        assert_eq!(urls.direct.scheme(), "postgresql");
        assert_eq!(urls.direct.host_str(), Some("example.horizon.psdb.cloud"));
        assert_eq!(urls.direct.port(), Some(5432));
        assert_eq!(urls.pooled.port(), Some(6432));
        assert_eq!(urls.direct.username(), "app.branch");
        assert_eq!(urls.direct.password(), Some("p%40ss%3A%2Fword"));
        assert_eq!(urls.direct.path(), "/app%20db");
        assert!(urls.direct.query().unwrap().contains("sslmode=verify-full"));
        assert!(urls.direct.query().unwrap().contains("sslrootcert=system"));
        role.password = None;
        assert_eq!(
            connection_urls(&role).unwrap_err().code,
            "planetscale_role_password_missing"
        );
    }
}
