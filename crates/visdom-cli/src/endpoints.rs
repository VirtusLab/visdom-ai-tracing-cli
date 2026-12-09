//! `visdom endpoints`: where the suite is, for another program to read. The
//! addresses are the ones the other commands use: the environment, then the
//! user config, then what the tracing server publishes.

use serde::Serialize;

use crate::components::bazaar::resolve_bazaar_url;
use crate::config::{self, UserConfig};
use crate::doctor::{first_set, git_toplevel, http_client, Environment};
use crate::suite::{self, SuiteMap};

/// The suite's addresses as far as this machine knows them.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Endpoints {
    /// The tracing server: the one address `visdom` is told.
    pub tracing_url: Option<String>,
    pub control_plane_url: Option<String>,
    /// The AI Gateway console.
    pub ai_gateway_url: Option<String>,
    pub bazaar_mcp_url: Option<String>,
}

impl Endpoints {
    /// The addresses, given the tracing server's (`tracing_url`) and what it
    /// publishes (`suite`).
    pub fn resolve(
        env: &Environment,
        user: &UserConfig,
        tracing_url: Option<String>,
        suite: SuiteMap,
    ) -> Endpoints {
        Endpoints {
            tracing_url,
            control_plane_url: first_set([
                env.control_plane_url.clone(),
                user.control_plane_url.clone(),
                suite.control_plane_url.clone(),
            ]),
            ai_gateway_url: first_set([
                env.gateway_url.clone(),
                user.gateway.url.clone(),
                suite.ai_gateway_url.clone(),
            ]),
            bazaar_mcp_url: resolve_bazaar_url(env.bazaar_url.clone(), user, &Ok(suite))
                .ok()
                .flatten(),
        }
    }

    fn named(&self) -> [(&'static str, &Option<String>); 4] {
        [
            ("tracing", &self.tracing_url),
            ("control-plane", &self.control_plane_url),
            ("ai-gateway", &self.ai_gateway_url),
            ("bazaar-mcp", &self.bazaar_mcp_url),
        ]
    }

    pub fn is_empty(&self) -> bool {
        self.named().iter().all(|(_, url)| url.is_none())
    }

    /// One `name  address` line per known endpoint.
    pub fn render_text(&self) -> String {
        self.named()
            .iter()
            .filter_map(|(name, url)| Some(format!("{name:<13}  {}\n", url.as_deref()?)))
            .collect()
    }

    /// One object with every endpoint; `null` for one that is not known.
    pub fn render_json(&self) -> String {
        format!(
            "{}\n",
            serde_json::to_string(self).expect("strings serialize")
        )
    }
}

/// What `visdom endpoints` found.
pub struct Found {
    pub endpoints: Endpoints,
    /// Why the tracing server could not be asked, when the rest is what it
    /// said last time.
    pub warning: Option<String>,
}

/// The endpoints known in `env`. `Err` when the settings that name them
/// cannot be read: an address from half of them would be the wrong one.
pub fn find(env: &Environment, runtime: &tokio::runtime::Runtime) -> Result<Found, String> {
    let user = config::load_user_config_in(&env.config_root)?;
    let primary = git_toplevel(&env.cwd)
        .as_deref()
        .map(|dir| tracevault_cli::paths::resolve_project_root(dir).root);
    let credential_root = primary.as_deref().unwrap_or(&env.cwd);
    // Only the address: nothing here is sent with the login, so one that is
    // for another server does not stand in the way.
    let tracing_url = tracevault_cli::credentials::resolve_server_url(credential_root);
    // The Control Plane the login was given tells where the rest is; a login
    // given a tracing server asks that.
    let login_control_plane = tracevault_cli::credentials::login_control_plane();
    let suite_url = login_control_plane.clone().or_else(|| tracing_url.clone());
    let (mut suite, warning) = match &suite_url {
        Some(url) => {
            let published = runtime.block_on(suite::fetch_suite_map(&http_client(), url));
            let map = suite::suite_map_or_remembered(
                &published,
                url,
                &suite::suite_cache_path_in(&env.config_root),
            );
            let warning = published
                .err()
                .map(|why| format!("{why}; the rest is what it said last time"));
            (map, warning)
        }
        None => (SuiteMap::default(), None),
    };
    if suite.control_plane_url.is_none() {
        suite.control_plane_url = login_control_plane;
    }
    Ok(Found {
        endpoints: Endpoints::resolve(env, &user, tracing_url, suite),
        warning,
    })
}
