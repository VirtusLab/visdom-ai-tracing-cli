//! `tracevault agent-policies` — fetch agent-readable Markdown instructions
//! rendered server-side from the active policies for the current repo.

use crate::api_client::ApiClient;
use crate::credentials::resolve_credentials;
use crate::program::CLI;
use crate::resolution::{resolve_repo_by_name, ResolveRepoByNameError};
use std::path::Path;

pub async fn run(project_root: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let (server_url, credential) = resolve_credentials(project_root)?;

    let server_url = server_url.ok_or_else(|| {
        crate::credentials::no_server_message(
            "No server URL configured. Run 'tracevault login' first.",
        )
    })?;
    let credential = credential.ok_or(crate::program::say(
        "Not logged in. Run 'tracevault login' first.",
    ))?;

    let client = ApiClient::with_credential(&server_url, Some(credential));

    let repo = resolve_repo_by_name(&client, project_root)
        .await
        .map_err(|e| match e {
            ResolveRepoByNameError::ListFailed(err) => err,
            ResolveRepoByNameError::NotFound { repo_name } => {
                format!("Repo '{repo_name}' not found on server. Run '{CLI} sync' first.").into()
            }
        })?;

    let resp = client.get_agent_instructions(&repo.id).await?;
    print!("{}", resp.content);
    Ok(())
}
