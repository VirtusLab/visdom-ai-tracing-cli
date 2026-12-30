//! `visdom endpoints`: where the suite is, for another program to read. The
//! addresses are the ones the other commands use: the environment, then the
//! user config, then what the tracing server publishes.

use std::path::Path;

use serde::Serialize;

use crate::components::bazaar::{is_http_base_url, resolve_bazaar_url};
use crate::config::{self, UserConfig};
use crate::doctor::{first_set, git_toplevel, http_client, Environment, ORCHESTRATOR_URL_ENV};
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
    /// Visdom Orchestrator, where remote sessions run.
    pub orchestrator_url: Option<String>,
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
            // One set here that is not an address is left out: the commands
            // that use the Orchestrator refuse it.
            orchestrator_url: match configured_orchestrator(env.orchestrator_url.clone(), user) {
                Some((url, _)) => Some(url).filter(|url| is_http_base_url(url)),
                None => suite.orchestrator_url.clone(),
            }
            .map(|url| url.trim_end_matches('/').to_string()),
            bazaar_mcp_url: resolve_bazaar_url(env.bazaar_url.clone(), user, &Ok(suite))
                .ok()
                .flatten(),
        }
    }

    fn named(&self) -> [(&'static str, &Option<String>); 5] {
        [
            ("tracing", &self.tracing_url),
            ("control-plane", &self.control_plane_url),
            ("ai-gateway", &self.ai_gateway_url),
            ("bazaar-mcp", &self.bazaar_mcp_url),
            ("orchestrator", &self.orchestrator_url),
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
    /// The bare reason the suite could not be asked, without the note that
    /// the rest is remembered.
    pub unreachable: Option<String>,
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
    let (mut suite, unreachable) = match &suite_url {
        Some(url) => ask_suite(env, runtime, url),
        None => (SuiteMap::default(), None),
    };
    if suite.control_plane_url.is_none() {
        suite.control_plane_url = login_control_plane;
    }
    Ok(Found {
        endpoints: Endpoints::resolve(env, &user, tracing_url, suite),
        warning: unreachable
            .as_ref()
            .map(|why| format!("{why}; the rest is what it said last time")),
        unreachable,
    })
}

/// What the suite at `url` publishes, else what it said last time, and why it
/// could not be asked.
fn ask_suite(
    env: &Environment,
    runtime: &tokio::runtime::Runtime,
    url: &str,
) -> (SuiteMap, Option<String>) {
    let published = runtime.block_on(suite::fetch_suite_map(&http_client(), url));
    let map = suite::suite_map_or_remembered(
        &published,
        url,
        &suite::suite_cache_path_in(&env.config_root),
    );
    (map, published.err())
}

/// Where an Orchestrator address set on this machine was set.
enum Source {
    Environment,
    UserConfig,
}

impl Source {
    /// How an error names it.
    fn describe(&self, user_config_path: &Path) -> String {
        match self {
            Source::Environment => ORCHESTRATOR_URL_ENV.to_string(),
            Source::UserConfig => format!("`orchestrator_url` in {}", user_config_path.display()),
        }
    }
}

/// The Orchestrator address set on this machine, trimmed, and where: the
/// environment, then the user config. A blank value is not set. Both
/// [`Endpoints::resolve`] and [`resolve_orchestrator_url`] ask this first.
fn configured_orchestrator(
    env_value: Option<String>,
    user: &UserConfig,
) -> Option<(String, Source)> {
    [
        (env_value, Source::Environment),
        (user.orchestrator_url.clone(), Source::UserConfig),
    ]
    .into_iter()
    .find_map(|(value, source)| {
        value
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .map(|v| (v, source))
    })
}

/// What asking the suite gave for the Orchestrator.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Published {
    /// The address it publishes, or published last time it could be asked.
    pub url: Option<String>,
    /// Why it could not be asked this time.
    pub unreachable: Option<String>,
}

/// Visdom Orchestrator's address, for the commands that talk to it, in the
/// order `visdom endpoints` uses. `Err` says what to set when nobody names it.
///
/// When nothing on this machine names it, the suite is asked at
/// `suite_url()`: the address of the login the caller has read, once, for
/// its token. Reading the credentials again here could find another login,
/// made meanwhile in another terminal, and pair its installation's
/// Orchestrator with the first one's token. `suite_url` is called only then.
pub fn orchestrator_url_for(
    env: &Environment,
    runtime: &tokio::runtime::Runtime,
    suite_url: impl FnOnce() -> Result<String, String>,
) -> Result<String, String> {
    let user = config::load_user_config_in(&env.config_root)?;
    resolve_orchestrator_url(
        env.orchestrator_url.clone(),
        &user,
        &config::user_config_path_in(&env.config_root),
        || {
            let (suite, unreachable) = ask_suite(env, runtime, &suite_url()?);
            Ok(Published {
                url: suite.orchestrator_url,
                unreachable,
            })
        },
    )
}

/// [`orchestrator_url`] given the variable, the user config (read from
/// `user_config_path`) and, asked only when neither names it, the suite.
/// The address has no trailing slash, so that paths are appended to it.
pub fn resolve_orchestrator_url(
    env_value: Option<String>,
    user: &UserConfig,
    user_config_path: &Path,
    published: impl FnOnce() -> Result<Published, String>,
) -> Result<String, String> {
    let url = match configured_orchestrator(env_value, user) {
        Some((url, source)) => {
            if !is_http_base_url(&url) {
                return Err(format!(
                    "{} is `{url}`, which is not an http(s) address of the Orchestrator \
                     (one without a query or a fragment)",
                    source.describe(user_config_path)
                ));
            }
            url
        }
        None => {
            let published = published()?;
            published.url.ok_or_else(|| {
                let set = format!(
                    "set {ORCHESTRATOR_URL_ENV}, or `orchestrator_url` in {}",
                    user_config_path.display()
                );
                match published.unreachable {
                    Some(why) => format!(
                        "could not reach the suite to find the Visdom Orchestrator: {why}; {set}"
                    ),
                    None => format!(
                        "the Visdom Orchestrator's address is not known: the suite does not \
                         publish it; {set}"
                    ),
                }
            })?
        }
    };
    Ok(url.trim_end_matches('/').to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    const CONFIG: &str = "/home/dev/.config/visdom/config.toml";

    fn user(orchestrator_url: Option<&str>) -> UserConfig {
        UserConfig {
            orchestrator_url: orchestrator_url.map(str::to_string),
            ..Default::default()
        }
    }

    fn not_asked() -> Result<Published, String> {
        panic!("the suite is asked only when nothing here names the Orchestrator")
    }

    fn published(url: &str) -> impl FnOnce() -> Result<Published, String> + '_ {
        move || {
            Ok(Published {
                url: Some(url.to_string()),
                unreachable: None,
            })
        }
    }

    fn env_in(config_root: &Path, orchestrator_url: Option<&str>) -> Environment {
        Environment {
            cwd: config_root.to_path_buf(),
            home: config_root.to_path_buf(),
            config_root: config_root.to_path_buf(),
            codex_home: config_root.join(".codex"),
            agent: None,
            bazaar_url: None,
            mode: None,
            gateway_url: None,
            control_plane_url: None,
            orchestrator_url: orchestrator_url.map(str::to_string),
            gateway_project: None,
            gateway_model: None,
            gateway_billing: None,
            surface: None,
        }
    }

    #[test]
    fn the_suite_asked_is_the_one_the_login_read_once_is_for() {
        let server = crate::test_http::MockServer::start(&[(
            "GET /api/v1/auth/public-config",
            200,
            r#"{"orchestrator_url":"https://orch.example.com/"}"#,
        )]);
        let root = tempfile::tempdir().unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let url = orchestrator_url_for(&env_in(root.path(), None), &runtime, || {
            Ok(server.url.clone())
        });
        assert_eq!(url, Ok("https://orch.example.com".to_string()));
        assert_eq!(server.routes(), ["GET /api/v1/auth/public-config"]);
    }

    #[test]
    fn a_login_that_cannot_be_had_is_the_error_when_the_suite_must_be_asked() {
        let root = tempfile::tempdir().unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let err = orchestrator_url_for(&env_in(root.path(), None), &runtime, || {
            Err("not logged in".to_string())
        });
        assert_eq!(err, Err("not logged in".to_string()));
        // An address set here needs no login to be found.
        let env = env_in(root.path(), Some("https://orch.env.example.com"));
        let url = orchestrator_url_for(&env, &runtime, || -> Result<String, String> {
            panic!("the login is not read for an address set here")
        });
        assert_eq!(url, Ok("https://orch.env.example.com".to_string()));
    }

    const UNREACHABLE: &str = "https://cp.example.com could not be asked for it: HTTP 503";

    #[test]
    fn the_environment_wins_over_the_config_and_the_suite() {
        assert_eq!(
            resolve_orchestrator_url(
                Some("https://orch.env.example.com/".to_string()),
                &user(Some("https://orch.user.example.com")),
                Path::new(CONFIG),
                not_asked,
            ),
            Ok("https://orch.env.example.com".to_string())
        );
    }

    #[test]
    fn the_user_config_wins_over_the_suite() {
        assert_eq!(
            resolve_orchestrator_url(
                Some("  ".to_string()),
                &user(Some("https://orch.user.example.com/")),
                Path::new(CONFIG),
                not_asked,
            ),
            Ok("https://orch.user.example.com".to_string())
        );
    }

    #[test]
    fn the_suite_is_asked_last() {
        assert_eq!(
            resolve_orchestrator_url(
                None,
                &user(None),
                Path::new(CONFIG),
                published("https://orch.example.com"),
            ),
            Ok("https://orch.example.com".to_string())
        );
    }

    #[test]
    fn an_unknown_address_says_what_to_set() {
        let err = resolve_orchestrator_url(None, &user(None), Path::new(CONFIG), || {
            Ok(Published::default())
        })
        .unwrap_err();
        assert!(err.contains("Orchestrator"), "{err}");
        assert!(err.contains("VISDOM_ORCHESTRATOR_URL"), "{err}");
        assert!(err.contains("orchestrator_url"), "{err}");
        assert!(err.contains(CONFIG), "{err}");
    }

    #[test]
    fn a_suite_that_cannot_be_reached_is_not_said_to_withhold_the_address() {
        let err = resolve_orchestrator_url(None, &user(None), Path::new(CONFIG), || {
            Ok(Published {
                url: None,
                unreachable: Some(UNREACHABLE.to_string()),
            })
        })
        .unwrap_err();
        assert!(err.contains("could not reach the suite"), "{err}");
        assert!(err.contains(UNREACHABLE), "{err}");
        assert!(!err.contains("does not publish"), "{err}");
        assert!(err.contains("VISDOM_ORCHESTRATOR_URL"), "{err}");
        assert!(err.contains(CONFIG), "{err}");
    }

    #[test]
    fn an_address_remembered_from_an_unreachable_suite_is_used() {
        assert_eq!(
            resolve_orchestrator_url(None, &user(None), Path::new(CONFIG), || {
                Ok(Published {
                    url: Some("https://orch.example.com/".to_string()),
                    unreachable: Some(UNREACHABLE.to_string()),
                })
            }),
            Ok("https://orch.example.com".to_string())
        );
    }

    #[test]
    fn a_suite_that_cannot_be_read_gives_its_reason() {
        let err = resolve_orchestrator_url(None, &user(None), Path::new(CONFIG), || {
            Err("cannot parse config.toml".to_string())
        })
        .unwrap_err();
        assert!(err.contains("cannot parse config.toml"), "{err}");
    }

    #[test]
    fn what_is_not_an_http_address_is_refused_naming_where_it_was_set() {
        let err = resolve_orchestrator_url(
            Some("orch.example.com".to_string()),
            &user(None),
            Path::new(CONFIG),
            not_asked,
        )
        .unwrap_err();
        assert!(err.contains("VISDOM_ORCHESTRATOR_URL"), "{err}");
        assert!(err.contains("orch.example.com"), "{err}");

        let err = resolve_orchestrator_url(
            None,
            &user(Some("ftp://orch.example.com")),
            Path::new(CONFIG),
            not_asked,
        )
        .unwrap_err();
        assert!(err.contains(CONFIG), "{err}");
        assert!(err.contains("ftp://orch.example.com"), "{err}");
    }

    #[test]
    fn an_address_paths_cannot_be_appended_to_is_refused() {
        for url in [
            "https://orch.example.com?tenant=abc",
            "https://orch.example.com/?next=/",
            "https://orch.example.com/#top",
        ] {
            let err = resolve_orchestrator_url(
                Some(url.to_string()),
                &user(None),
                Path::new(CONFIG),
                not_asked,
            )
            .unwrap_err();
            assert!(err.contains(url), "{err}");
            assert!(err.contains("query"), "{err}");
        }
    }
}
