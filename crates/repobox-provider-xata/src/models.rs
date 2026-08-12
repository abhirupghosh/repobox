use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize)]
pub(crate) struct OrganizationsResponse {
    pub organizations: Vec<OrganizationResponse>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct OrganizationResponse {
    pub name: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ProjectsResponse {
    pub projects: Vec<ProjectResponse>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ProjectResponse {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct BranchResponse {
    pub id: String,
    pub name: String,
    pub created_at: DateTime<Utc>,
    #[allow(dead_code)] // Pinned wire field; core Branch has no parent-id slot.
    #[serde(default, rename = "parentID")]
    pub parent_id: Option<String>,
    pub region: String,
    #[serde(default)]
    pub status: Option<BranchStatus>,
    #[serde(default)]
    pub configuration: Option<BranchConfiguration>,
    #[serde(default)]
    pub connection_string: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct BranchStatus {
    pub status_type: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct BranchConfiguration {
    pub image: String,
    #[allow(dead_code)] // Pinned for later explicit branch resizing.
    pub instance_type: String,
    #[allow(dead_code)] // Child branches currently inherit with zero replicas.
    pub replicas: u8,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CreateBranchBody<'a> {
    pub name: &'a str,
    pub mode: &'static str,
    #[serde(rename = "parentID")]
    pub parent_id: &'a str,
}

#[derive(Debug, Serialize)]
pub(crate) struct RenameBranchBody<'a> {
    pub name: &'a str,
}
