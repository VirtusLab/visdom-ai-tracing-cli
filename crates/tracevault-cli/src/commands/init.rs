use crate::api_client::ApiClient;
use crate::config::{user_config_path_in, TracevaultConfig, UserContext};
use crate::context::Context;
use crate::program::{CLI, ENV, TOP};
use crate::resolution::{git_remote_url, git_repo_name, RegistrationPlan};
use std::fs;
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};

/// Which Claude Code settings file to install hooks into.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum ClaudeSettingsTarget {
    /// .claude/settings.json — typically committed/shared with the team.
    Shared,
    /// .claude/settings.local.json — personal, conventionally git-ignored.
    Local,
}

impl ClaudeSettingsTarget {
    pub fn filename(self) -> &'static str {
        match self {
            ClaudeSettingsTarget::Shared => "settings.json",
            ClaudeSettingsTarget::Local => "settings.local.json",
        }
    }

    pub fn gitignore_entry(self) -> &'static str {
        match self {
            ClaudeSettingsTarget::Shared => ".claude/settings.json",
            ClaudeSettingsTarget::Local => ".claude/settings.local.json",
        }
    }
}

/// Resolve which settings file to use. If the caller passed an explicit
/// choice, honor it. Otherwise prompt interactively when stdin is a TTY,
/// or fall back to Shared for non-interactive callers (CI, scripts, tests).
fn resolve_claude_target(
    explicit: Option<ClaudeSettingsTarget>,
) -> io::Result<ClaudeSettingsTarget> {
    if let Some(target) = explicit {
        return Ok(target);
    }
    if !io::stdin().is_terminal() {
        return Ok(ClaudeSettingsTarget::Shared);
    }

    let stdout = io::stdout();
    let mut stdout = stdout.lock();
    write!(
        stdout,
        "Install Claude Code hooks into [s]hared (.claude/settings.json) or [l]ocal (.claude/settings.local.json)? [s]: "
    )?;
    stdout.flush()?;

    let mut line = String::new();
    io::stdin().lock().read_line(&mut line)?;
    let answer = line.trim().to_lowercase();
    Ok(match answer.as_str() {
        "l" | "local" => ClaudeSettingsTarget::Local,
        _ => ClaudeSettingsTarget::Shared,
    })
}

/// If `dir` is inside a LINKED git worktree (not the primary checkout), return
/// the primary worktree root. Returns `None` for the primary checkout or a
/// non-git directory.
///
/// A linked worktree has `git --git-dir` (e.g. `<primary>/.git/worktrees/<name>`)
/// distinct from `git --git-common-dir` (`<primary>/.git`); in the primary
/// checkout the two are equal. The primary root is the parent of the common dir.
fn linked_worktree_primary(dir: &Path) -> Option<PathBuf> {
    let output = std::process::Command::new("git")
        .args(["rev-parse", "--git-dir", "--git-common-dir"])
        .current_dir(dir)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8(output.stdout).ok()?;
    let mut lines = stdout.lines();
    let git_dir = lines.next()?.trim();
    let git_common_dir = lines.next()?.trim();

    // git may return paths relative to `dir`; join (absolute args replace the
    // base) then canonicalize so the comparison is robust.
    let git_dir = dir.join(git_dir).canonicalize().ok()?;
    let git_common_dir = dir.join(git_common_dir).canonicalize().ok()?;

    if git_dir == git_common_dir {
        None // primary checkout
    } else {
        git_common_dir.parent().map(Path::to_path_buf)
    }
}

/// Validate init flag combinations against the selected agent. `--claude-settings`
/// selects between `.claude/settings.json` and `settings.local.json`, so it only
/// applies to the Claude Code agent — `--agent codex` always writes
/// `.codex/hooks.json`. Returns a human-readable error for an incompatible combo
/// so the CLI rejects it instead of silently ignoring the flag.
pub fn validate_init_flags(
    agent: crate::agent::Agent,
    claude_settings_set: bool,
) -> Result<(), String> {
    if matches!(
        agent,
        crate::agent::Agent::Codex
            | crate::agent::Agent::Gsd
            | crate::agent::Agent::OpenCode
            | crate::agent::Agent::Amp
    ) && claude_settings_set
    {
        return Err("--claude-settings only applies to --agent claude-code".to_string());
    }
    Ok(())
}

/// Set up Visdom in `project_root`. An existing `.visdom/tracing.toml`
/// is kept and only overridden where this run says so: `server_url` and
/// `user_context` (`None` = no flag given) replace the stored values; every
/// other field, and any field not overridden, survives (VIS-1046).
pub async fn init_in_directory(
    project_root: &Path,
    server_url: Option<&str>,
    claude_settings: Option<ClaudeSettingsTarget>,
    no_gitignore: bool,
    user_context: Option<UserContext>,
    agent: crate::agent::Agent,
) -> Result<String, io::Error> {
    // Check for git repository
    if !project_root.join(".git").exists() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "Not a git repository. Run 'git init' first.",
        ));
    }

    // Refuse to initialize from a linked worktree: Visdom's `.visdom/`,
    // git hooks, and Claude settings all belong in the primary checkout (which
    // every worktree shares). Initializing here would create a stray
    // `.visdom/` in this worktree instead. (In a linked worktree `.git` is a
    // file, so the check above passes — this guard is what catches it.)
    if let Some(primary) = linked_worktree_primary(project_root) {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!(
                "Run `{TOP} init` from the primary checkout ({}), not a linked worktree. \
                 cd there and run it again — all worktrees share the primary's .visdom/.",
                primary.display()
            ),
        ));
    }

    // Re-running `init` keeps the existing config (VIS-1046), so one that
    // cannot be parsed stops it here, before anything is written: replacing
    // it with defaults would throw away whatever the user had in it.
    let existing_config = TracevaultConfig::try_load(project_root).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "cannot read the existing .visdom/tracing.toml ({e}). Fix or remove it, \
                 then run `{TOP} init` again."
            ),
        )
    })?;

    // Credentials are resolved before anything is written. Without one the
    // repo is never registered, no `repo_id` is persisted, and the hooks
    // installed below would drop every event silently — so `init` refuses
    // instead of leaving a setup that looks installed but records nothing
    // (VIS-1045). A credential/URL mismatch aborts `init` too: it would
    // otherwise register the repo against whichever instance the env var
    // names while holding another instance's session.
    // `io::Error::other` because this function's error type is `io::Error`.
    let login = crate::credentials::resolve_login_quiet(project_root)
        .map_err(|e| io::Error::other(e.to_string()))?;
    let without_tracing = login.without_tracing().map(str::to_string);
    let (resolved_url, resolved_credential) = (login.server_url, login.credential);
    let effective_url = server_url.map(String::from).or(resolved_url.clone());
    // A login that names no tracing server (an installation without AI
    // Tracing) is not the credential of whatever `--server-url` names: the
    // repository would be registered there with it.
    // With no server named there is no tracing to set up at all: hooks
    // installed here would look installed and record nothing.
    if let Some(login) = without_tracing {
        if let Some(msg) = credential_url_mismatch(None, server_url) {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, msg));
        }
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            crate::credentials::no_tracing_message(&login),
        ));
    }
    if resolved_credential.is_none() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            not_logged_in_message(effective_url.as_deref()),
        ));
    }

    // Migrate a legacy `default_project` NAME to `project_id` (VIS-1256)
    // before anything is written, so an unknown/ambiguous name stops `init`
    // with the config unchanged. The migrated value is persisted by the
    // `config.save` below.
    let mut existing_config = existing_config;
    if let (Some(cfg), Some(url)) = (existing_config.as_mut(), effective_url.as_deref()) {
        if cfg.default_project.is_some() {
            // The credential was resolved for `resolved_url`; the lookup must
            // not hand it to a different `--server-url`.
            match credential_url_mismatch(resolved_url.as_deref(), server_url) {
                Some(msg) => eprintln!(
                    "Warning: not migrating default_project: {msg}. Run `{CLI} sync` \
                     once logged in to that server."
                ),
                None => {
                    let client = ApiClient::with_credential(url, resolved_credential.clone());
                    migrate_config_in_init(cfg, &client).await?;
                }
            }
        }
    }

    // Resolve the hook-file gitignore entry per agent. Claude has a
    // shared/local settings choice; Codex has a single .codex/hooks.json.
    let (claude_target, hook_gitignore_entry): (Option<ClaudeSettingsTarget>, String) = match agent
    {
        crate::agent::Agent::ClaudeCode => {
            let target = resolve_claude_target(claude_settings)?;
            (Some(target), target.gitignore_entry().to_string())
        }
        crate::agent::Agent::Codex => (None, ".codex/hooks.json".to_string()),
        // GSD (pi) itself creates `.gsd/settings.json` in the repo when
        // `install_gsd_extension` shells out to `gsd install <dir> -l` (a
        // project-local package registration, analogous to Claude's
        // `.claude/settings.local.json`) — that's GSD's own local install
        // state, not something the user should commit.
        crate::agent::Agent::Gsd => (None, ".gsd/".to_string()),
        // The OpenCode plugin is installed project-locally as
        // `.opencode/plugins/tracevault.ts` — ignore the whole `.opencode/`
        // directory rather than just the plugin file, in case OpenCode
        // itself later writes other local state there.
        crate::agent::Agent::OpenCode => (None, ".opencode/".to_string()),
        // Only the plugin's own directory: `.amp/` also holds the project's
        // Amp settings, which a team may well commit.
        crate::agent::Agent::Amp => (None, amp_plugin_gitignore_entry(project_root)),
    };

    // Create .visdom/ directory
    let config_dir = TracevaultConfig::config_dir(project_root);
    fs::create_dir_all(&config_dir)?;
    fs::create_dir_all(config_dir.join("sessions"))?;
    fs::create_dir_all(config_dir.join("cache"))?;
    // Self-contained ignore for runtime artifacts, so this `.visdom/` is
    // safe even if the root .gitignore doesn't cover it.
    TracevaultConfig::ensure_gitignore(&config_dir)?;

    // Keep tracevault's files local — update root .gitignore (unless opted out)
    if !no_gitignore {
        update_root_gitignore(project_root, &hook_gitignore_entry)?;
    }

    // Register repo on server if authenticated, server URL known, and git remote available
    let remote_url = git_remote_url(project_root);
    if remote_url.is_none() {
        eprintln!("Warning: no git remote 'origin' configured. Skipping server registration.");
        eprintln!("Run 'git remote add origin <url>' then '{CLI} sync' to register.");
    }

    // Write config: the existing one with this run's flags applied, defaults
    // only for what it lacks (`user_context` on, unless a flag says
    // otherwise). Its `repo_id` stays in the file until registration below
    // binds another one, so a re-run that cannot reach the server keeps it.
    let mut config = existing_config.unwrap_or_default();
    if let Some(url) = server_url {
        config.server_url = Some(url.to_string());
    }
    config.user_context = user_context
        .or(config.user_context)
        .or(Some(UserContext::Toggle(true)));
    config.save(project_root)?;

    // The repo a previous `init` bound: re-running `init` keeps it if its
    // codebase still links it.
    let previous_repo_id = config
        .repo_id
        .as_deref()
        .and_then(|id| id.parse::<uuid::Uuid>().ok());

    // Install the selected agent's hooks.
    match agent {
        crate::agent::Agent::ClaudeCode => {
            // `claude_target` is `Some` for the Claude agent by construction above.
            let target =
                claude_target.expect("claude settings target is resolved for the Claude agent");
            install_claude_hooks(project_root, target)?;
        }
        crate::agent::Agent::Codex => {
            install_codex_hooks(project_root)?;
            println!("{}", codex_hook_trust_notice());
        }
        crate::agent::Agent::Gsd => {
            // GSD (pi) loads extensions from the user-global ~/.gsd/, not from
            // anything in the repo, so even the repo-local `init` path installs
            // there — the repo itself only needs the .visdom/ binding + git
            // hooks set up above, which the extension shells out to `tracevault`
            // to use. `Some(project_root)` makes `install_gsd_extension` run
            // `gsd install -l` from this repo, registering the extension as a
            // project-local install.
            install_gsd_extension(Some(project_root))?;
        }
        crate::agent::Agent::OpenCode => {
            install_opencode_plugin(Some(project_root))?;
        }
        crate::agent::Agent::Amp => {
            let path = install_amp_plugin(Some(project_root))?;
            println!("Installed the Visdom Amp plugin in {}", path.display());
            println!("{}", amp_headless_notice());
        }
    }

    // Install git hooks
    install_git_hook(project_root)?;
    install_post_commit_hook(project_root)?;

    // Detect AI tools in the project
    let detected = crate::hooks::detect_tools(project_root);
    for tool in &detected {
        println!("  Detected: {}", tool.name());
    }

    if let (Some(url), Some(remote)) = (effective_url, remote_url) {
        let client = ApiClient::with_credential(&url, resolved_credential);
        let repo_name = git_repo_name(project_root);
        // Captured before `remote` is moved into the request below, so the
        // codebase-resolve step doesn't need to shell out to git again.
        let origin_url = remote.clone();

        // A remote whose codebase already has a repo record binds to it:
        // registering would upsert by THIS checkout's directory name, i.e. a
        // second record for the same codebase whenever the names differ.
        match crate::resolution::plan_registration(
            &client,
            &origin_url,
            &repo_name,
            previous_repo_id,
        )
        .await
        {
            Ok(RegistrationPlan::Existing(codebase, repo_id)) => {
                println!(
                    "Bound to existing repo {} (id: {repo_id}); not registering another record \
                     for this codebase",
                    codebase
                        .repos
                        .iter()
                        .find(|r| r.id == repo_id)
                        .map_or("", |r| r.name.as_str())
                );
                println!(
                    "{}",
                    crate::resolution::codebase_line(
                        codebase.remote.name.as_deref(),
                        &codebase.remote.normalized_url,
                        &codebase.remote.clone_status
                    )
                );
                persist_repo_binding(project_root, repo_id, Some(&codebase.remote));
            }
            Ok(RegistrationPlan::Ambiguous(codebase)) => {
                eprintln!(
                    "Warning: codebase {} already has {} repo records ({}) and none is named \
                     '{repo_name}'; not registering another. Set `repo_id = \"<id>\"` in \
                     .visdom/tracing.toml to the one this checkout belongs to.",
                    codebase.display_name(),
                    codebase.repos.len(),
                    codebase.repo_list()
                );
            }
            Ok(RegistrationPlan::Register) => {
                register_new_repo(&client, project_root, repo_name, origin_url).await;
            }
            // Without knowing what the server already has, registering could
            // create the duplicate this check exists to prevent.
            Err(e) => {
                eprintln!(
                    "Warning: could not check the server for an existing repo of this remote \
                     ({e}); not registering. Run `{TOP} init` again once the server is \
                     reachable."
                );
            }
        }
    }

    Ok(hook_gitignore_entry)
}

/// `init`'s step of the `default_project` → `project_id` migration
/// (VIS-1256), on the in-memory config the caller then saves. An unknown or
/// ambiguous name is an error (nothing has been written yet); an unreachable
/// server is a warning and leaves the legacy key for a later `init`/`sync`.
async fn migrate_config_in_init(
    config: &mut TracevaultConfig,
    client: &ApiClient,
) -> Result<(), io::Error> {
    use crate::commands::migrate::{migrate_default_project, migration_report, ResolveNameError};
    match migrate_default_project(config, client).await {
        Ok(migration) => {
            if let Some(line) = migration_report(&migration) {
                println!("{line}");
            }
            Ok(())
        }
        Err(ResolveNameError::Unreachable(e)) => {
            eprintln!(
                "Warning: could not migrate default_project (could not list projects: {e}); \
                 it stays unused for capture until `{CLI} sync` succeeds."
            );
            Ok(())
        }
        Err(e @ ResolveNameError::Name(_)) => {
            Err(io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))
        }
    }
}

/// `init --global`'s step of the `default_project` migration (VIS-1256: it
/// runs in `init` in any mode). A global install has no project config of its
/// own, so it migrates the config the hooks would read from the current
/// directory (`resolve_project_root`), if that config still carries a legacy
/// `default_project`. Runs before anything is installed: an unknown or
/// ambiguous name is an error; no login or an unreachable server is a warning
/// (the legacy key stays for a later `sync`).
pub async fn migrate_cwd_config(cwd: &Path) -> Result<(), io::Error> {
    let root = crate::paths::resolve_project_root(cwd).root;
    let Ok(Some(mut config)) = TracevaultConfig::try_load(&root) else {
        return Ok(());
    };
    if config.default_project.is_none() {
        return Ok(());
    }
    let Ok((Some(url), credential @ Some(_))) =
        crate::credentials::resolve_credentials_quiet(&root)
    else {
        eprintln!(
            "Warning: {} has a legacy default_project that needs a login to migrate; run \
             `{CLI} sync` there once logged in.",
            TracevaultConfig::config_path(&root).display()
        );
        return Ok(());
    };
    let client = ApiClient::with_credential(&url, credential);
    migrate_config_in_init(&mut config, &client).await?;
    if config.default_project.is_none() {
        config.save(&root)?;
    }
    Ok(())
}

/// `Some(reason)` when an explicit `--server-url` names a different
/// Visdom instance than the one the credential was resolved for: a
/// lookup there would hand that instance's token or key to another host.
/// `None` when there is no explicit URL, no resolved one, or both agree —
/// and when the key comes from `TRACEVAULT_API_KEY`: like
/// `credentials::resolve_credentials`, a key named on this invocation is a
/// deliberate pairing with the URL named next to it, not a stored login.
fn credential_url_mismatch(resolved: Option<&str>, explicit: Option<&str>) -> Option<String> {
    let env_key = std::env::var("TRACEVAULT_API_KEY")
        .ok()
        .is_some_and(|k| !k.trim().is_empty());
    if env_key {
        return None;
    }
    let explicit = explicit?;
    let Some(resolved) = resolved else {
        // No tracing server resolved, yet there may be a credential: a login
        // to an installation without AI Tracing is for no tracing server.
        return crate::credentials::login_without_tracing().map(|login| {
            format!(
                "you are logged in to {login}, whose installation has no AI Tracing, not to \
                 --server-url {explicit}; log in there first (`{TOP} login --server-url \
                 {explicit}`) or omit --server-url"
            )
        });
    };
    (!crate::credentials::same_server(resolved, explicit)).then(|| {
        format!(
            "the credential in use is for {resolved}, not --server-url {explicit}; log in \
             there first (`{TOP} login --server-url {explicit}`) or omit --server-url"
        )
    })
}

/// What `init --workspace` bound.
#[derive(Debug)]
pub struct WorkspaceInit {
    pub project_id: uuid::Uuid,
    pub project_name: String,
    /// The `.visdom/tracing.toml` written.
    pub config_path: PathBuf,
}

/// `tracevault init --workspace --project <name>` (VIS-1256): bind every
/// session started under `dir` to one project, with no per-session step.
///
/// Meant for an umbrella directory that is not itself a repo (e.g. a folder
/// of checkouts), so it does not require git. It creates `dir/.visdom/`
/// if missing — the stream hook's `resolve_project_root` ancestor walk then
/// finds it from any non-git directory below — resolves `project_name` to its
/// id ONCE against the server, and writes `project_id` + `project_name`. The
/// hook reads that id locally: no network call per event. No `repo_id` is
/// written; an existing config's other keys are kept, and a legacy
/// `default_project` is dropped (the new `project_id` supersedes it).
///
/// Installs no hooks: an umbrella directory is covered by a global install
/// (`tracevault init --global`). Refused inside a git repo below its root:
/// the hook would read the repo root's config, never this one.
pub async fn init_workspace(
    dir: &Path,
    project_name: &str,
    server_url: Option<&str>,
) -> Result<WorkspaceInit, io::Error> {
    let resolved = crate::paths::resolve_project_root(dir);
    if resolved.source == crate::paths::ProjectRootSource::Git {
        let same = match (resolved.root.canonicalize(), dir.canonicalize()) {
            (Ok(a), Ok(b)) => a == b,
            _ => resolved.root == dir,
        };
        if !same {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "{} is inside the git repo {}; sessions here read that repo's \
                     .visdom/tracing.toml, so a workspace binding here would never be used. \
                     Run `{TOP} init --workspace` from the repo root or from a directory \
                     that is not inside a repo.",
                    dir.display(),
                    resolved.root.display()
                ),
            ));
        }
    }

    let existing = TracevaultConfig::try_load(dir).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "cannot read the existing .visdom/tracing.toml ({e}). Fix or remove it, \
                 then run `{TOP} init --workspace` again."
            ),
        )
    })?;

    let (resolved_url, credential) = crate::credentials::resolve_credentials_quiet(dir)
        .map_err(|e| io::Error::other(e.to_string()))?;
    // The credential was resolved for `resolved_url`: never hand it to a
    // different `--server-url`.
    if let Some(msg) = credential_url_mismatch(resolved_url.as_deref(), server_url) {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, msg));
    }
    let url = server_url.map(String::from).or(resolved_url);
    let (Some(url), Some(_)) = (url.as_deref(), credential.as_ref()) else {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "Not logged in. `init --workspace` resolves the project name on the server, \
                 so nothing was written.\nLog in, then run it again:\n\n    \
                 {TOP} login --server-url {}\n    \
                 {TOP} init --workspace --project {project_name}",
                url.as_deref().unwrap_or("<URL>")
            ),
        ));
    };
    let client = ApiClient::with_credential(url, credential);
    let project = crate::commands::migrate::resolve_project_by_name(&client, project_name)
        .await
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;

    let config_dir = TracevaultConfig::config_dir(dir);
    fs::create_dir_all(&config_dir)?;
    TracevaultConfig::ensure_gitignore(&config_dir)?;

    let mut config = existing.unwrap_or_default();
    if let Some(url) = server_url {
        config.server_url = Some(url.to_string());
    }
    config.project_id = Some(project.id.to_string());
    config.project_name = Some(project.name.clone());
    config.default_project = None;
    config.save(dir)?;

    Ok(WorkspaceInit {
        project_id: project.id,
        project_name: project.name,
        config_path: TracevaultConfig::config_path(dir),
    })
}

/// The error `init` fails with when no credential resolves: what went wrong,
/// that nothing was installed, and the exact commands that fix it. `url` is
/// the server URL already known (`--server-url`, `TRACEVAULT_SERVER_URL` or
/// the project config), filled into the `login` command when present.
pub fn not_logged_in_message(url: Option<&str>) -> String {
    let url = url.unwrap_or("<URL>");
    format!(
        "Not logged in. Without a login Visdom cannot register this repo, and its hooks \
         would record nothing, so nothing was installed.\n\
         Log in, then run init again:\n\
         \n    {TOP} login --server-url {url}\n    {TOP} init\n\n\
         (In CI, set {ENV}_API_KEY instead of logging in.)"
    )
}

/// Record the repo this checkout binds — and its codebase, display-only — in
/// an existing `.visdom/tracing.toml`, returning whether it was written.
///
/// Never creates the config: a checkout without one is in workspace mode (a
/// global install binds sessions with `repo switch`), and writing one would
/// silently pin it to bound mode. A failed write never fails the caller.
pub(crate) fn persist_repo_binding(
    project_root: &Path,
    repo_id: uuid::Uuid,
    codebase: Option<&crate::api_client::ResolveRemoteResponse>,
) -> bool {
    let Some(mut cfg) = TracevaultConfig::load(project_root) else {
        return false;
    };
    cfg.repo_id = Some(repo_id.to_string());
    if let Some(remote) = codebase {
        cfg.remote_id = Some(remote.remote_id.to_string());
        cfg.codebase_name = remote.name.clone();
    }
    cfg.save(project_root).is_ok()
}

/// Register a repo for a remote the server has no live repo for, and persist
/// its id (plus the codebase, display-only) to config.toml. Failure is a
/// warning, never a failed `init`.
async fn register_new_repo(
    client: &ApiClient,
    project_root: &Path,
    repo_name: String,
    origin_url: String,
) {
    match client
        .register_repo(crate::api_client::RegisterRepoRequest {
            repo_name,
            github_url: Some(origin_url.clone()),
        })
        .await
    {
        Ok(resp) => {
            println!("Repo registered on server (id: {})", resp.repo_id);
            // Save repo_id to config
            if let Some(mut cfg) = TracevaultConfig::load(project_root) {
                cfg.repo_id = Some(resp.repo_id.to_string());
                // Best-effort: resolve the codebase (deduped by normalized
                // remote URL) and surface it to the user. Must never fail
                // init — `repo_id` above stays authoritative for ingest;
                // `remote_id`/`codebase_name` here are recorded for
                // display only.
                if let Ok(Some(remote)) = client.resolve_remote(&origin_url).await {
                    println!(
                        "{}",
                        crate::resolution::codebase_line(
                            remote.name.as_deref(),
                            &remote.normalized_url,
                            &remote.clone_status
                        )
                    );
                    cfg.remote_id = Some(remote.remote_id.to_string());
                    cfg.codebase_name = remote.name.clone();
                }
                let _ = cfg.save(project_root);
            }
        }
        Err(e) => {
            eprintln!("{}", registration_failure_message(e.as_ref()));
        }
    }
}

/// The warning line for a failed repo registration during `init`. A 403 means
/// the token is valid but not authorized to register this repo — distinct
/// from a network/server fault, so it gets its own actionable wording; a 404
/// means this server build doesn't recognize the registration route at all,
/// which most plausibly means the CLI is newer than the server (a CLI/server
/// version mismatch). Registration failure is non-fatal to `init` either
/// way (a warning, not an aborted init — the repo can be registered later
/// via `tracevault sync`).
///
/// Matches on the exact status-prefix shape `ApiClient::register_repo`
/// produces (`"Server returned {status} ..."`, from its `authed_send_json`
/// call) rather than a bare `.contains("403")`/`.contains("404")` — a
/// response body that happens to contain that digit string (e.g. a proxy
/// error page) must not be misclassified.
fn registration_failure_message(err: &dyn std::error::Error) -> String {
    let msg = err.to_string();
    if msg.starts_with("Server returned 403 ") {
        "Warning: you are not authorized to register this repo.".to_string()
    } else if msg.starts_with("Server returned 404 ") {
        crate::program::say(
            "Warning: could not register repo on server (404) — this endpoint may not exist on \
         this server yet, possibly a CLI/server version mismatch. Run `tracevault sync` again \
         once the server is upgraded.",
        )
        .to_string()
    } else {
        format!("Warning: could not register repo on server: {err}")
    }
}

fn update_root_gitignore(project_root: &Path, settings_entry: &str) -> Result<(), io::Error> {
    let path = project_root.join(".gitignore");
    let existing = if path.exists() {
        fs::read_to_string(&path)?
    } else {
        String::new()
    };

    // Only ignore what `init` actually creates or modifies: the single
    // settings file we wrote hooks into. (`.visdom/` ignores its own contents
    // through the `.gitignore` inside it, leaving the team's `config.toml`
    // there free to be committed.) The other settings file is left untouched,
    // so we don't add it here. An empty `settings_entry` means the agent
    // writes nothing into the repo at all — skip it rather than appending a
    // blank line.
    let needed: Vec<&str> = [settings_entry]
        .iter()
        .copied()
        .filter(|entry| !entry.is_empty() && !existing.lines().any(|line| line.trim() == *entry))
        .collect();

    if needed.is_empty() {
        return Ok(());
    }

    let mut content = existing;
    if !content.is_empty() && !content.ends_with('\n') {
        content.push('\n');
    }
    content.push_str("\n# Visdom tracing — local only, do not commit\n");
    for entry in needed {
        content.push_str(entry);
        content.push('\n');
    }

    fs::write(path, content)
}

/// Marks the block `init` writes into `.git/hooks/pre-push`.
pub const PRE_PUSH_MARKER: &str = "# tracevault:enforce";
const OLD_HOOK_MARKER: &str = "# tracevault:auto-push";

fn install_git_hook(project_root: &Path) -> Result<(), io::Error> {
    let hooks_dir = project_root.join(".git/hooks");
    fs::create_dir_all(&hooks_dir)?;

    let hook_path = hooks_dir.join("pre-push");
    // Capture git's pre-push ref list once, then feed it to `check` explicitly
    // rather than relying on it inheriting stdin from the hook process. `sync`
    // never reads stdin, so today it reaches `check` anyway — this only drops
    // the dependency on that inheritance for hooks installed from here on;
    // already-installed hooks keep working without re-running `tracevault
    // init`.
    let tracevault_block = format!(
        "{marker}\n\
         # Capture git's pre-push ref list once; `check` uses it to determine\n\
         # which files are being pushed.\n\
         {var}=$(cat)\n\
         {cli} sync 2>/dev/null || true\n\
         printf '%s' \"${var}\" | {cli} check || {{ echo \"{TOP}: policy check failed\"; exit 1; }}\n",
        cli = crate::program::name(crate::program::is_visdom()),
        marker = marker_to_install(PRE_PUSH_MARKER),
        var = PREPUSH_VARS[usize::from(crate::program::is_visdom())],
    );

    if hook_path.exists() {
        let existing = fs::read_to_string(&hook_path)?;

        // Already has new-style hook
        if has_marker(&existing, PRE_PUSH_MARKER) {
            return respell_git_hook(&hook_path, &existing, PRE_PUSH_MARKER);
        }

        // Replace old-style hook block if present
        if existing.contains(OLD_HOOK_MARKER) {
            let mut new_content = String::new();
            let mut skip = false;
            for line in existing.lines() {
                if line.contains(OLD_HOOK_MARKER) {
                    skip = true;
                    continue;
                }
                if skip {
                    // Skip old tracevault lines (they start with "tracevault " or are empty continuations)
                    if line.starts_with("tracevault ") {
                        continue;
                    }
                    skip = false;
                }
                new_content.push_str(line);
                new_content.push('\n');
            }
            if !new_content.ends_with('\n') {
                new_content.push('\n');
            }
            new_content.push_str(&tracevault_block);
            fs::write(&hook_path, new_content)?;
        } else {
            // Append to existing hook
            let mut content = existing;
            if !content.ends_with('\n') {
                content.push('\n');
            }
            content.push_str(&tracevault_block);
            fs::write(&hook_path, content)?;
        }
    } else {
        let content = format!("#!/bin/sh\n{tracevault_block}");
        fs::write(&hook_path, content)?;
    }

    // Make executable
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&hook_path)?.permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&hook_path, perms)?;
    }

    Ok(())
}

/// Marks the block `init` writes into `.git/hooks/post-commit`.
pub const POST_COMMIT_MARKER: &str = "# tracevault:post-commit";

/// The subcommands our git hook blocks run.
const GIT_HOOK_SUBCOMMANDS: [&str; 3] = ["sync", "check", "commit-push"];

/// `marker` (one of the marker constants, which are the `tracevault`
/// spellings) as `visdom` writes it: `# visdom:enforce`.
pub fn marker_for_visdom(marker: &str) -> String {
    marker.replacen("tracevault:", "visdom:", 1)
}

/// The marker a fresh install by the running binary writes.
fn marker_to_install(marker: &str) -> String {
    if crate::program::is_visdom() {
        marker_for_visdom(marker)
    } else {
        marker.to_string()
    }
}

/// Whether `content` holds the block `marker` starts, under either spelling
/// of the marker.
pub fn has_marker(content: &str, marker: &str) -> bool {
    content.contains(marker) || content.contains(&marker_for_visdom(marker))
}

/// The shell variable a pre-push block keeps git's ref list in, as each
/// binary names it.
const PREPUSH_VARS: [&str; 2] = ["tracevault_prepush_stdin", "visdom_prepush_stdin"];

/// A line of one of our git hook blocks that runs a command of ours,
/// spelled for `visdom`. `None` for any other line. The blocks hold exactly
/// these: `tracevault <sub> …` (or `visdom trace <sub> …`) at the start of a
/// line, and the pre-push check fed from the captured ref list.
fn git_hook_line_for_visdom(line: &str) -> Option<String> {
    use crate::program::{TRACEVAULT, VISDOM_TRACE};
    let piped = PREPUSH_VARS
        .iter()
        .map(|var| format!("printf '%s' \"${var}\" | "))
        .find(|piped| line.starts_with(piped.as_str()));
    let command = &line[piped.as_ref().map_or(0, String::len)..];
    let rest = [VISDOM_TRACE, TRACEVAULT]
        .iter()
        .find_map(|name| command.strip_prefix(name)?.strip_prefix(' '))?;
    let ours = GIT_HOOK_SUBCOMMANDS.iter().any(|sub| {
        rest.strip_prefix(sub)
            .is_some_and(|after| after.starts_with(' ') || after.trim_end().is_empty())
    });
    let head = if piped.is_some() {
        format!("printf '%s' \"${}\" | ", PREPUSH_VARS[1])
    } else {
        String::new()
    };
    let rest = rest.replace(
        "echo \"tracevault: policy check failed\"",
        "echo \"visdom: policy check failed\"",
    );
    ours.then(|| format!("{head}{VISDOM_TRACE} {rest}"))
}

/// A line that belongs to one of our git hook blocks without running a
/// command of ours — its comments and the capture of git's ref list —
/// spelled for `visdom`. `None` for any other line.
fn git_hook_filler_for_visdom(line: &str) -> Option<String> {
    if line.starts_with('#') {
        return Some(line.to_string());
    }
    let rest = PREPUSH_VARS
        .iter()
        .find_map(|var| line.strip_prefix(var)?.strip_prefix('='))?;
    Some(format!("{}={rest}", PREPUSH_VARS[1]))
}

/// `content` (a git hook) with the block that starts at `marker` (under
/// either spelling) as `visdom` writes it: the `visdom:` marker, and
/// `visdom trace …` for the `tracevault …` commands. The block is the marker
/// line and the lines right after it that are the block's own (see
/// [`git_hook_line_for_visdom`]); it ends at the first line that is not, so
/// whatever the user wrote before or after it — even a line that mentions
/// `tracevault` — is left alone. `None` when the block already is so.
fn git_hook_block_for_visdom(content: &str, marker: &str) -> Option<String> {
    let visdom_marker = marker_for_visdom(marker);
    let mut out = String::with_capacity(content.len() + 32);
    let mut in_block = false;
    for line in content.split_inclusive('\n') {
        let text = line.trim_end();
        if text == marker || text == visdom_marker {
            in_block = true;
            out.push_str(&visdom_marker);
            out.push_str(&line[text.len()..]);
            continue;
        }
        if in_block {
            match git_hook_line_for_visdom(line).or_else(|| git_hook_filler_for_visdom(line)) {
                Some(ours) => {
                    out.push_str(&ours);
                    continue;
                }
                None => in_block = false,
            }
        }
        out.push_str(line);
    }
    (out != content).then_some(out)
}

/// An installed git hook block is left as it is — except that `visdom`
/// makes a block that still calls `tracevault` call `visdom trace`.
fn respell_git_hook(hook_path: &Path, existing: &str, marker: &str) -> Result<(), io::Error> {
    if !crate::program::is_visdom() {
        return Ok(());
    }
    match git_hook_block_for_visdom(existing, marker) {
        Some(content) => fs::write(hook_path, content),
        None => Ok(()),
    }
}

fn install_post_commit_hook(project_root: &Path) -> Result<(), io::Error> {
    let hooks_dir = project_root.join(".git/hooks");
    fs::create_dir_all(&hooks_dir)?;

    let hook_path = hooks_dir.join("post-commit");
    let tracevault_block = format!(
        "{}\n{} commit-push 2>/dev/null &\n",
        marker_to_install(POST_COMMIT_MARKER),
        crate::program::name(crate::program::is_visdom())
    );

    if hook_path.exists() {
        let existing = fs::read_to_string(&hook_path)?;

        if has_marker(&existing, POST_COMMIT_MARKER) {
            return respell_git_hook(&hook_path, &existing, POST_COMMIT_MARKER);
        }

        let mut content = existing;
        if !content.ends_with('\n') {
            content.push('\n');
        }
        content.push_str(&tracevault_block);
        fs::write(&hook_path, content)?;
    } else {
        let content = format!("#!/bin/sh\n{tracevault_block}");
        fs::write(&hook_path, content)?;
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&hook_path)?.permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&hook_path, perms)?;
    }

    Ok(())
}

fn install_claude_hooks(
    project_root: &Path,
    target: ClaudeSettingsTarget,
) -> Result<(), io::Error> {
    let claude_dir = project_root.join(".claude");
    fs::create_dir_all(&claude_dir)?;
    merge_hooks_into_file(&claude_dir.join(target.filename()), &tracevault_hooks())?;
    // An earlier `init` may have put our hooks into the other settings file:
    // `visdom` takes those over too, or they would go on calling `tracevault`.
    if crate::program::is_visdom() {
        for other in [ClaudeSettingsTarget::Shared, ClaudeSettingsTarget::Local] {
            if other.filename() != target.filename() {
                hooks_file_for_visdom(&claude_dir.join(other.filename()))?;
            }
        }
    }
    Ok(())
}

/// Make every hook of ours in the settings file at `path` call `visdom
/// trace …`. Nothing is added: a file without our hooks, or without the
/// file, stays as it is.
fn hooks_file_for_visdom(path: &Path) -> io::Result<()> {
    if !matches!(has_tracevault_hooks(path), Ok(true)) {
        return Ok(());
    }
    update_json_file(path, "its hooks", |root| {
        if let Some(hooks) = root.get_mut("hooks") {
            *hooks = hooks_spelled(hooks, true);
        }
        Ok(())
    })
}

pub fn tracevault_hooks() -> serde_json::Value {
    serde_json::json!({
        "PreToolUse": [{
            "matcher": "Write|Edit|Bash",
            "hooks": [{
                "type": "command",
                "command": "tracevault stream --event pre-tool-use",
                "timeout": 10,
                "statusMessage": "Visdom: streaming pre-tool event"
            }]
        }],
        "PostToolUse": [{
            "matcher": "",
            "hooks": [{
                "type": "command",
                "command": "tracevault stream --event post-tool-use",
                "timeout": 10,
                "statusMessage": "Visdom: streaming post-tool event"
            }]
        }],
        "Notification": [{
            "matcher": "",
            "hooks": [{
                "type": "command",
                "command": "tracevault stream --event notification",
                "timeout": 10,
                "statusMessage": "Visdom: streaming notification"
            }]
        }],
        "Stop": [{
            "matcher": "",
            "hooks": [{
                "type": "command",
                "command": "tracevault stream --event stop",
                "timeout": 10,
                "statusMessage": "Visdom: finalizing session"
            }]
        }],
        // Claude Code writes its `cost-state` line at exit, after `Stop`; this
        // sends it (VIS-1108).
        "SessionEnd": [{
            "matcher": "",
            "hooks": [{
                "type": "command",
                "command": "tracevault stream --event session-end",
                "timeout": 10,
                "statusMessage": "Visdom: sending session cost"
            }]
        }],
        // Every hook above also sends new subagent transcript lines; this one
        // catches a background subagent that finishes after the last `Stop`.
        "SubagentStop": [{
            "matcher": "",
            "hooks": [{
                "type": "command",
                "command": "tracevault stream --event subagent-stop",
                "timeout": 10,
                "statusMessage": "Visdom: streaming subagent transcript"
            }]
        }],
        "SessionStart": [{
            "matcher": "",
            "hooks": [{
                "type": "command",
                "command": "tracevault session-start",
                "timeout": 10,
                "statusMessage": "Visdom: session start"
            }]
        }],
        "UserPromptSubmit": [{
            "matcher": "",
            "hooks": [{
                "type": "command",
                "command": "tracevault user-prompt",
                "timeout": 10,
                "statusMessage": "Visdom: policy reinforcement"
            }]
        }]
    })
}

/// Codex CLI hook set, mirroring `tracevault_hooks()` but with Codex commands.
/// What to tell the user after Codex hooks are installed.
///
/// Writing `hooks.json` is only half the setup: Codex >= 0.153 gates hooks
/// behind persisted *hook trust*, and a non-interactive `codex exec` skips
/// untrusted hooks without printing anything — so capture looks installed and
/// silently produces no sessions until trust is granted once. Observed on
/// Codex 0.153.4, where neither `codex doctor` nor `codex features` reports
/// the trust state, which is why the CLI has to say it here.
pub fn codex_hook_trust_notice() -> &'static str {
    "Codex gates hooks behind hook trust: until it is granted, `codex exec` skips them \
     silently and no session is captured. Run `codex` once interactively in a repo and \
     approve the hook-trust prompt; unattended runs (CI) can pass \
     `--dangerously-bypass-hook-trust` instead."
}

/// Capture hooks carry `--agent codex`; the injection hooks (session-start /
/// user-prompt) are agent-agnostic. Matchers are `""` (all tools).
///
/// We intentionally do NOT register a `PreToolUse` hook for Codex. Unlike Claude
/// Code — whose `PreToolUse` is scoped to `Write|Edit|Bash` — the CLI does no
/// Codex-specific pre-tool work, and `PostToolUse` + `Stop` already stream the
/// (incremental, offset-tracked) rollout. A pre-tool hook on every tool call
/// would only double the per-call streaming for no added capture. No
/// `Notification` event either (Codex has none).
pub fn codex_hooks() -> serde_json::Value {
    serde_json::json!({
        "SessionStart": [{
            "matcher": "",
            "hooks": [{ "type": "command", "command": "tracevault session-start", "timeout": 10, "statusMessage": "Visdom: session start" }]
        }],
        "UserPromptSubmit": [{
            "matcher": "",
            "hooks": [{ "type": "command", "command": "tracevault user-prompt", "timeout": 10, "statusMessage": "Visdom: policy reinforcement" }]
        }],
        "PostToolUse": [{
            "matcher": "",
            "hooks": [{ "type": "command", "command": "tracevault stream --event post-tool-use --agent codex", "timeout": 10, "statusMessage": "Visdom: streaming post-tool event" }]
        }],
        "Stop": [{
            "matcher": "",
            "hooks": [{ "type": "command", "command": "tracevault stream --event stop --agent codex", "timeout": 10, "statusMessage": "Visdom: finalizing session" }]
        }]
    })
}

/// Embedded pi/GSD extension source (bundled at build time — see
/// `assets/gsd-extension/{index.ts,package.json,extension-manifest.json}`,
/// the checked-in source this installer writes verbatim).
const GSD_EXT_INDEX_TS: &str = include_str!("../../assets/gsd-extension/index.ts");
const GSD_EXT_PACKAGE_JSON: &str = include_str!("../../assets/gsd-extension/package.json");
const GSD_EXT_MANIFEST_JSON: &str =
    include_str!("../../assets/gsd-extension/extension-manifest.json");

/// Path of the stable directory (under the user's config dir) that holds the
/// Visdom GSD extension source, shared by `install_gsd_extension` so the
/// write and the `gsd install` invocation always agree on where it lives.
fn gsd_extension_source_dir() -> io::Result<PathBuf> {
    let config_dir = dirs::config_dir().or_else(|| dirs::home_dir().map(|h| h.join(".config")));
    let config_dir = config_dir
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no config or home dir"))?;
    let visdom = crate::layout::user_dir_in(&config_dir).join("gsd-extension");
    let earlier = config_dir
        .join(crate::layout::LEGACY_USER_DIR)
        .join("gsd-extension");
    Ok(
        if crate::program::installs_visdom(visdom.join("index.ts").exists()) {
            visdom
        } else {
            earlier
        },
    )
}

/// Where an earlier release kept the GSD extension source, when this install
/// uses the `visdom` directory instead and that one is still there: GSD
/// registers a source by its path, so the earlier registration has to be
/// removed or both would load.
fn earlier_gsd_extension_source_dir(source_dir: &Path) -> Option<PathBuf> {
    let earlier = crate::layout::legacy_sibling(source_dir.parent()?)?.join("gsd-extension");
    earlier.is_dir().then_some(earlier)
}

/// A GSD extension file (`package.json`, `extension-manifest.json`) naming
/// the extension `visdom` when installed into the `visdom` directory.
fn gsd_extension_file(source: &str, source_dir: &Path) -> String {
    let visdom = source_dir
        .parent()
        .and_then(Path::file_name)
        .is_some_and(|name| name == crate::layout::USER_DIR);
    if visdom {
        source
            .replacen("\"id\": \"tracevault\"", "\"id\": \"visdom\"", 1)
            .replacen("\"name\": \"tracevault\"", "\"name\": \"visdom\"", 1)
    } else {
        source.to_string()
    }
}

/// Install the Visdom pi/GSD extension and register it with GSD so it
/// actually loads.
///
/// GSD (pi) only loads an extension that (a) has an `extension-manifest.json`
/// in its directory *and* (b) was registered via `gsd install <dir>` — a
/// hand-written `registry.json` entry is inert (`gsd list` won't show it).
/// So this writes the extension source (`index.ts`, `package.json`,
/// `extension-manifest.json`) to a stable, idempotent source directory
/// (`<config_dir>/tracevault/gsd-extension`), best-effort cleans up any
/// stale/inert registration left behind by an older version of this
/// installer, and then shells out to `gsd install` to register + load it.
///
/// `project_root` selects how `gsd install` is invoked:
/// - `Some(repo)`: project-local install (`gsd install <dir> -l`, run with
///   `repo` as the working directory) — used by `tracevault init`.
/// - `None`: global install (`gsd install <dir>`, applies to all GSD
///   sessions on this machine) — used by `tracevault init --global`.
///
/// If the `gsd` binary can't be found or the install command fails, this
/// does NOT fail `init`: it prints a warning explaining how to finish the
/// registration by hand and returns `Ok(())`. The extension source is still
/// written either way, so the user (or a later retry) has something to
/// register.
pub fn install_gsd_extension(project_root: Option<&Path>) -> io::Result<()> {
    let home =
        dirs::home_dir().ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no home dir"))?;
    let gsd_home = home.join(".gsd");

    let source_dir = gsd_extension_source_dir()?;
    fs::create_dir_all(&source_dir)?;
    write_plugin(&source_dir.join("index.ts"), GSD_EXT_INDEX_TS)?;
    fs::write(
        source_dir.join("package.json"),
        gsd_extension_file(GSD_EXT_PACKAGE_JSON, &source_dir),
    )?;
    fs::write(
        source_dir.join("extension-manifest.json"),
        gsd_extension_file(GSD_EXT_MANIFEST_JSON, &source_dir),
    )?;

    // Best-effort cleanup of the OLD, broken install (hand-written registry
    // entries that GSD never actually loaded). Never blocks the rest of the
    // install — see `cleanup_stale_gsd_registration`.
    if let Err(e) = cleanup_stale_gsd_registration(&gsd_home) {
        eprintln!("Warning: could not clean up the previous GSD extension registration: {e}");
    }

    // Register + load the extension via the `gsd` CLI. `gsd install` is what
    // actually makes GSD load the extension; our own registry.json edits
    // never did.
    let local_flag = project_root.is_some();
    let mut cmd = std::process::Command::new("gsd");
    cmd.arg("install").arg(&source_dir);
    if let Some(root) = project_root {
        cmd.arg("-l");
        cmd.current_dir(root);
    }

    let retry_hint = format!(
        "gsd install {}{}",
        source_dir.display(),
        if local_flag { " -l" } else { "" }
    );

    match cmd.output() {
        Ok(output) if output.status.success() => {
            println!(
                "Visdom: installed and registered the GSD extension ({}).",
                source_dir.display()
            );
            // Only now the registration of the earlier source, in the scope
            // just installed (this repository, or the machine): removed
            // first, a failed install would leave GSD with no capture at
            // all. Best-effort. The earlier source itself stays — other
            // repositories may have it registered, and lose capture if it
            // went.
            if let Some(earlier) = earlier_gsd_extension_source_dir(&source_dir) {
                let mut remove = std::process::Command::new("gsd");
                remove.arg("remove").arg(&earlier);
                if let Some(root) = project_root {
                    remove.arg("-l");
                    remove.current_dir(root);
                }
                let _ = remove.output();
            }
        }
        Ok(output) => {
            eprintln!(
                "Visdom: installed the GSD extension source to {}, but `gsd install` failed:\n{}Ensure `gsd` is on PATH and run: `{retry_hint}` to enable capture.",
                source_dir.display(),
                String::from_utf8_lossy(&output.stderr),
            );
        }
        Err(e) => {
            eprintln!(
                "Visdom: installed the GSD extension source to {}, but could not run `gsd install` ({e}). Ensure `gsd` is on PATH and run: `{retry_hint}` to enable capture.",
                source_dir.display(),
            );
        }
    }

    Ok(())
}

/// Visdom OpenCode plugin source, embedded from the checked-in assets
/// this installer writes verbatim (mirrors the GSD extension embeds above).
const OPENCODE_PLUGIN_INDEX: &str = include_str!("../../assets/opencode-plugin/index.ts");

/// Install the Visdom OpenCode plugin. `project_root = Some(dir)` installs
/// project-local at `<dir>/.opencode/plugins/tracevault.ts`; `None` installs
/// global at `~/.config/opencode/plugins/tracevault.ts` (using the same
/// config-dir resolution as `gsd_extension_source_dir` above). OpenCode
/// auto-loads `*.ts` modules from that directory — no separate "install"
/// command. Returns an error on failure (unresolvable config dir, or a write
/// error) so the caller aborts init loudly, consistent with the Codex/GSD arms
/// — a swallowed failure would make `init` report success while no plugin was
/// written, silently disabling capture.
///
/// A FLAT `.ts` file is used rather than a `tracevault/` package directory: a
/// package subdir (index.ts + package.json) makes OpenCode try to resolve it as
/// an npm package and stalls at startup offline, whereas a flat module loads
/// directly (both confirmed during the capture spike). The plugin only imports
/// the `node:child_process` builtin, so it needs no package manifest.
pub fn install_opencode_plugin(project_root: Option<&Path>) -> io::Result<()> {
    let plugins_dir = match project_root {
        Some(root) => root.join(".opencode").join("plugins"),
        None => {
            let config_dir =
                dirs::config_dir().or_else(|| dirs::home_dir().map(|h| h.join(".config")));
            config_dir
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::NotFound,
                        "could not determine the config directory for the OpenCode plugin install",
                    )
                })?
                .join("opencode")
                .join("plugins")
        }
    };

    write_opencode_plugin_files(&plugins_dir)
}

fn write_opencode_plugin_files(plugins_dir: &Path) -> io::Result<()> {
    fs::create_dir_all(plugins_dir)?;
    let name = plugin_name(plugins_dir.join("visdom.ts").exists());
    write_plugin(
        &plugins_dir.join(format!("{name}.ts")),
        OPENCODE_PLUGIN_INDEX,
    )?;
    if name == "visdom" {
        // OpenCode would load the earlier file as a second plugin.
        match fs::remove_file(plugins_dir.join("tracevault.ts")) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    Ok(())
}

/// The name a plugin is installed under: the directory or file in the
/// agent's plugins directory. `visdom` installs it as `visdom` and removes
/// the `tracevault` one beside it (the agent would load both); `tracevault`
/// installs it as `tracevault` — unless the `visdom` one is already there,
/// which it then keeps up to date instead (see `crate::program`).
fn plugin_name(visdom_one_exists: bool) -> &'static str {
    if crate::program::installs_visdom(visdom_one_exists) {
        "visdom"
    } else {
        crate::program::TRACEVAULT
    }
}

/// The line of a plugin's source that names the command it runs, as the
/// source is written, and what it becomes for `visdom`. Both quote styles
/// the plugins use.
const PLUGIN_CLI_LINES: [(&str, &str); 2] = [
    (
        "const CLI = [\"tracevault\"];",
        "const CLI = [\"visdom\", \"trace\"];",
    ),
    (
        "const CLI = ['tracevault']",
        "const CLI = ['visdom', 'trace']",
    ),
];

/// A plugin's `source` running the command of the binary chosen by `visdom`.
pub fn plugin_source(source: &str, visdom: bool) -> String {
    if !visdom {
        return source.to_string();
    }
    PLUGIN_CLI_LINES
        .iter()
        .fold(source.to_string(), |text, (ours, theirs)| {
            text.replacen(ours, theirs, 1)
        })
        // What the plugin shows of itself: its log prefix and description.
        .replace("[tracevault]", "[visdom]")
        .replace("(tracevault stream", "(visdom trace stream")
}

/// Whether the plugin file at `path` runs `visdom`.
fn plugin_runs_visdom(path: &Path) -> bool {
    fs::read_to_string(path).is_ok_and(|text| {
        PLUGIN_CLI_LINES
            .iter()
            .any(|(_, visdom)| text.contains(visdom))
    })
}

/// Write a plugin's `source` to `path`, running the binary that installs it —
/// and `visdom` still, once the plugin there does (see `crate::program`).
fn write_plugin(path: &Path, source: &str) -> io::Result<()> {
    let visdom = crate::program::installs_visdom(plugin_runs_visdom(path));
    fs::write(path, plugin_source(source, visdom))
}

/// Visdom Amp plugin source, embedded from the checked-in assets and
/// written verbatim by `install_amp_plugin`.
pub const AMP_PLUGIN_INDEX: &str = include_str!("../../assets/amp-plugin/index.ts");

/// Root `.gitignore` entry for the Amp plugin `init` installs in
/// `project_root`: the plugin's own directory, `.amp/plugins/<name>/`.
fn amp_plugin_gitignore_entry(project_root: &Path) -> String {
    let plugins_dir = project_root.join(".amp").join("plugins");
    let name = plugin_name(plugins_dir.join("visdom").join("index.ts").exists());
    format!(".amp/plugins/{name}/")
}

/// Install the Visdom Amp plugin as `tracevault/index.ts` in an Amp
/// plugins directory: `<project_root>/.amp/plugins/` for a repo, or with
/// `None` the user-level one Amp loads for every session,
/// `$XDG_CONFIG_HOME/amp/plugins/` or `~/.config/amp/plugins/`. Amp uses
/// that XDG path on every platform, so this does not use `dirs::config_dir`
/// (which is `~/Library/Application Support` on macOS). Returns the path
/// written. Fails loudly, like the other agents' installers: a swallowed
/// error would report success with no plugin in place.
pub fn install_amp_plugin(project_root: Option<&Path>) -> io::Result<PathBuf> {
    let plugins_dir = match project_root {
        Some(root) => root.join(".amp").join("plugins"),
        None => amp_user_config_dir()
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "could not determine the config directory for the Amp plugin install",
                )
            })?
            .join("plugins"),
    };
    let name = plugin_name(plugins_dir.join("visdom").join("index.ts").exists());
    let plugin_dir = plugins_dir.join(name);
    fs::create_dir_all(&plugin_dir)?;
    let path = plugin_dir.join("index.ts");
    write_plugin(&path, AMP_PLUGIN_INDEX)?;
    if name == "visdom" {
        // Amp would load the earlier directory as a second plugin.
        let earlier = plugins_dir.join(crate::program::TRACEVAULT);
        match fs::remove_file(earlier.join("index.ts")) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        // Only when nothing else is in it.
        let _ = fs::remove_dir(&earlier);
    }
    Ok(path)
}

/// Amp's user config directory: `$XDG_CONFIG_HOME/amp` when that is set to
/// an absolute path (the XDG spec says to ignore a relative one), otherwise
/// `~/.config/amp`.
fn amp_user_config_dir() -> Option<PathBuf> {
    let xdg = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute());
    xdg.or_else(|| dirs::home_dir().map(|h| h.join(".config")))
        .map(|c| c.join("amp"))
}

/// What `init --agent amp` prints after installing the plugin: headless runs
/// need a flag, or Amp may start the turn before the plugin is ready and
/// skip its `agent.start` / `agent.end` hooks; and the injected policies are
/// stored in the thread, where whoever can read the thread sees them.
pub fn amp_headless_notice() -> &'static str {
    "Amp loads the plugin in interactive sessions. For headless runs use \
`amp -x \"<prompt>\" --plugin-ready-timeout 30`, so Amp waits for the plugin before the turn \
starts. A headless run waits forever on an approval dialog (for example a file under a guarded \
path), so allow what it needs up front.\n\
The plugin injects the repo's agent policies into each thread. Amp hides them in its UI but, \
unlike Claude Code, stores them in the thread with your message: whoever opens the thread on \
ampcode.com, or exports it, can read them."
}

/// Best-effort cleanup of the extension registration left behind by an OLDER
/// version of this installer: the `tracevault-tracker` directory (an earlier,
/// incorrect Codex-clone `hooks.json` shim that impersonated this extension
/// under the wrong name) and any registry entries for `tracevault-tracker` or
/// `tracevault` — both are inert now that `gsd install` manages registration.
///
/// If `registry.json` is missing, there's nothing to clean up. If it exists
/// but fails to parse, or its shape is not a valid registry (root not an
/// object, or a non-object `entries` field), it is structurally corrupt: we
/// leave it byte-for-byte untouched (skip cleanup) rather than risk
/// destroying every other extension the user has registered.
pub fn cleanup_stale_gsd_registration(gsd_home: &Path) -> io::Result<()> {
    let ext_root = gsd_home.join("extensions");
    let reg_path = ext_root.join("registry.json");

    // Validate the registry BEFORE mutating anything under ~/.gsd. If it exists
    // but is structurally corrupt (unparseable, or a non-object root/`entries`),
    // leave the extensions directory entirely untouched — not even the stale
    // tracker dir is removed — so a corrupt registry yields zero mutation.
    let reg: Option<serde_json::Value> = if reg_path.exists() {
        let content = fs::read_to_string(&reg_path)?;
        let parsed: serde_json::Value = match serde_json::from_str(&content) {
            Ok(v) => v,
            Err(_) => return Ok(()), // corrupt: touch nothing
        };
        let corrupt = match parsed.as_object() {
            None => true,
            Some(obj) => matches!(obj.get("entries"), Some(v) if !v.is_object()),
        };
        if corrupt {
            return Ok(()); // structurally corrupt: touch nothing
        }
        Some(parsed)
    } else {
        None
    };

    // Registry is valid or absent — now safe to remove the superseded tracker shim.
    let stale = ext_root.join("tracevault-tracker");
    if stale.exists() {
        fs::remove_dir_all(&stale)?;
    }

    // Drop stale registry entries (only when a valid registry exists).
    if let Some(mut reg) = reg {
        if let Some(entries) = reg.get_mut("entries").and_then(|e| e.as_object_mut()) {
            let removed_tracker = entries.remove("tracevault-tracker").is_some();
            let removed_inert = entries.remove("tracevault").is_some();
            if removed_tracker || removed_inert {
                // Atomic write (temp file + rename), pretty-printed.
                let tmp = reg_path.with_extension("json.tmp");
                fs::write(&tmp, serde_json::to_string_pretty(&reg)?)?;
                fs::rename(&tmp, &reg_path)?;
            }
        }
    }
    Ok(())
}

/// Bring the Visdom hooks in `hooks_path` to `ours` via [`merge_hooks`]
/// (foreign hooks and other keys are kept), written through
/// [`update_json_file`]. The one
/// install path for every hook file — per-repo Claude (`settings.json` or
/// `settings.local.json`), global Claude and Codex (`hooks.json`), whose roots
/// are the object `merge_hooks` mutates (`root["hooks"]`). A file that is
/// already current is not rewritten, so its formatting survives a re-run. On a
/// merge error (malformed existing file) it returns before writing, so the
/// target is never clobbered and no temp file is left behind.
fn merge_hooks_into_file(hooks_path: &Path, ours: &serde_json::Value) -> io::Result<()> {
    update_json_file(hooks_path, "its hooks", |root| {
        merge_hooks(root, ours, hooks_path)
    })
}

/// Read `path` as JSON (or `{}` if absent), apply `mutate`, and write the
/// result back atomically (sibling temp file + rename), keeping the file's
/// mode, a symlink's target, and — when `mutate` changed nothing — the file
/// untouched. A missing file that `mutate` leaves as `{}` is not created. On a
/// `mutate` error (malformed existing file) it returns before writing, so the
/// target is never clobbered and no temp file is left behind. `what` names
/// what is being updated, for the error when the file keeps changing.
pub(crate) fn update_json_file(
    path: &Path,
    what: &str,
    mut mutate: impl FnMut(&mut serde_json::Value) -> io::Result<()>,
) -> io::Result<()> {
    // Defense-in-depth against path traversal: callers pass a constant filename
    // joined to a home/cwd base (global callers additionally go through
    // `safe_join`), so a `..` component should never appear — reject it outright
    // rather than read/write through it.
    if path
        .components()
        .any(|c| c == std::path::Component::ParentDir)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("refusing to use path with '..': {}", path.display()),
        ));
    }
    // A settings file symlinked to a centrally managed config is updated at its
    // target, so the link survives (renaming over it would replace it with a
    // regular file). A dangling link fails here instead of being overwritten.
    let target = match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => fs::canonicalize(path)?,
        _ => path.to_path_buf(),
    };
    // Another writer (a second `init`, Claude Code saving a permission) may
    // change the file between our read and our rename; publishing then would
    // drop its change. So the file is re-read just before the rename and the
    // merge redone if it moved. This narrows the window, it cannot close it:
    // Claude Code takes no lock we could share.
    for _ in 0..3 {
        let existing = read_existing(&target)?;
        let mut root: serde_json::Value = match &existing {
            Some((_, content)) => serde_json::from_str(content).map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("Failed to parse {}: {e}", path.display()),
                )
            })?,
            None => serde_json::json!({}),
        };

        let before = existing.is_some().then(|| root.to_string());
        mutate(&mut root)?;
        if before.as_deref() == Some(root.to_string().as_str())
            || (existing.is_none() && root == serde_json::json!({}))
        {
            return Ok(());
        }

        let formatted = serde_json::to_string_pretty(&root).map_err(|e| {
            io::Error::other(format!("Failed to serialize {}: {e}", path.display()))
        })?;
        let tmp = unique_temp_sibling(&target);
        let published = write_owner_only(&tmp, formatted.as_bytes())
            .and_then(|()| {
                // Keep the mode the user gave the file (a 0600 settings.local.json
                // may carry credentials in `env`); a new file stays owner-only.
                match &existing {
                    Some((permissions, _)) => fs::set_permissions(&tmp, permissions.clone()),
                    None => Ok(()),
                }
            })
            .and_then(|()| {
                let unchanged = read_existing(&target)?.map(|(_, c)| c)
                    == existing.as_ref().map(|(_, c)| c.clone());
                if unchanged {
                    fs::rename(&tmp, &target).map(|()| true)
                } else {
                    Ok(false)
                }
            });
        match published {
            Ok(true) => return Ok(()),
            Ok(false) => {
                let _ = fs::remove_file(&tmp);
            }
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                return Err(e);
            }
        }
    }
    Err(io::Error::other(format!(
        "{} kept changing while Visdom updated {what}; re-run `{TOP} init`",
        path.display()
    )))
}

/// The permissions and contents of `path`, or `None` when it does not exist.
fn read_existing(path: &Path) -> io::Result<Option<(fs::Permissions, String)>> {
    let permissions = match fs::metadata(path) {
        Ok(meta) => meta.permissions(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    Ok(Some((permissions, fs::read_to_string(path)?)))
}

/// A temp path next to `target` that no other install — in this process or a
/// concurrent one — uses, so two `init`s never write or publish each other's
/// half-written file.
fn unique_temp_sibling(target: &Path) -> PathBuf {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or_default();
    let mut name = target.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{}.{n}.{nanos}.tmp", std::process::id()));
    target.with_file_name(name)
}

/// Create `path` (which must not exist), readable only by its owner on Unix,
/// and write `contents` — so the temp copy of a settings file never exposes
/// it while being written.
fn write_owner_only(path: &Path, contents: &[u8]) -> io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)?.write_all(contents)
}

/// Deep-merge the Codex hook set into `<project_root>/.codex/hooks.json`,
/// creating it if absent (idempotent, never clobbers existing hooks/keys,
/// atomic write). Repo-local counterpart of [`install_global_codex_hooks`].
pub fn install_codex_hooks(project_root: &Path) -> io::Result<()> {
    let codex_dir = project_root.join(".codex");
    fs::create_dir_all(&codex_dir)?;
    merge_hooks_into_file(&codex_dir.join("hooks.json"), &codex_hooks())
}

/// Install Visdom's Codex hooks into `<codex_dir>/hooks.json` and append a
/// workspace-mode instruction block to `<codex_dir>/AGENTS.md` (idempotent,
/// atomic), mirroring the Claude global install's `settings.json` + `CLAUDE.md`.
/// Intended for `tracevault init --global --agent codex`. Codex reads `AGENTS.md`
/// for agent instructions, so the workspace-mode block reaches detached Codex
/// sessions the same way the `CLAUDE.md` block reaches Claude ones.
pub fn install_global_codex_hooks(codex_dir: &Path) -> io::Result<()> {
    fs::create_dir_all(codex_dir)?;
    // Canonicalize the base so safe_join keeps target files directly within it.
    let base = codex_dir.canonicalize()?;
    merge_hooks_into_file(&safe_join(&base, "hooks.json")?, &codex_hooks())?;
    append_workspace_md(&safe_join(&base, "AGENTS.md")?)
}

// Workspace-mode instruction block. Agent-agnostic (it only references
// `tracevault repo …`), so it's shared verbatim between the Claude global
// install's `CLAUDE.md` and the Codex global install's `AGENTS.md`.
const GLOBAL_CLAUDE_MD_MARKER: &str = "<!-- tracevault:workspace-mode -->";

const GLOBAL_CLAUDE_MD_BLOCK: &str = "\
<!-- tracevault:workspace-mode -->
## Visdom (workspace mode)
A session started in a registered repo's checkout is bound to that repo automatically. To work
on a different repo, run `tracevault repo switch <path>` to bind tracing and fetch that repo's
policies; treat its output as binding. Use `--path <path>` on `tracevault repo status` for a
one-off. Repos must already be registered with Visdom. In a directory bound to a project
with `tracevault init --workspace`, sessions are recorded to that project without it, so
`repo switch` there is optional: it only adds the repo and its policies.
";

/// Every earlier text of [`GLOBAL_CLAUDE_MD_BLOCK`] an install may have
/// written, oldest first. Only an exact match is upgraded: the block has no
/// end marker, so anything else after the start marker may be the user's.
const PREVIOUS_GLOBAL_CLAUDE_MD_BLOCKS: &[&str] = &[
    "\
<!-- tracevault:workspace-mode -->
## TraceVault (workspace mode)
You may be running detached from any single repository. Before working on a repo, run
`tracevault repo switch <path>` to bind tracing and fetch that repo's policies; treat its
output as binding. Use `--path <path>` on `tracevault repo status` for a one-off. Repos must
already be registered with TraceVault.
",
    "\
<!-- tracevault:workspace-mode -->
## TraceVault (workspace mode)
A session started in a registered repo's checkout is bound to that repo automatically. To work
on a different repo, run `tracevault repo switch <path>` to bind tracing and fetch that repo's
policies; treat its output as binding. Use `--path <path>` on `tracevault repo status` for a
one-off. Repos must already be registered with TraceVault.
",
    // The text before the product was called Visdom.
    "\
<!-- tracevault:workspace-mode -->
## TraceVault (workspace mode)
A session started in a registered repo's checkout is bound to that repo automatically. To work
on a different repo, run `tracevault repo switch <path>` to bind tracing and fetch that repo's
policies; treat its output as binding. Use `--path <path>` on `tracevault repo status` for a
one-off. Repos must already be registered with TraceVault. In a directory bound to a project
with `tracevault init --workspace`, sessions are recorded to that project without it, so
`repo switch` there is optional: it only adds the repo and its policies.
",
];

/// `content` with an earlier install's block (an exact
/// [`PREVIOUS_GLOBAL_CLAUDE_MD_BLOCKS`] text) replaced by the current
/// [`GLOBAL_CLAUDE_MD_BLOCK`]. A block that matches none of them — the
/// current one, or one the user edited — is left exactly as it is.
/// A workspace-mode block naming the commands of the binary chosen by
/// `visdom` (the blocks are written with `tracevault …`).
fn workspace_block(block: &str, visdom: bool) -> String {
    if visdom {
        block.replace("`tracevault ", "`visdom trace ").replace(
            GLOBAL_CLAUDE_MD_MARKER,
            &marker_for_visdom(GLOBAL_CLAUDE_MD_MARKER),
        )
    } else {
        block.to_string()
    }
}

/// `block` as it may stand in a file that names `visdom`: with the `visdom`
/// marker, or — written by the release that first installed `visdom trace …`
/// commands — still with the `tracevault` one.
fn visdom_workspace_blocks(block: &str) -> [String; 2] {
    [
        workspace_block(block, true),
        block.replace("`tracevault ", "`visdom trace "),
    ]
}

fn replace_managed_block(content: &str) -> String {
    let known = || std::iter::once(&GLOBAL_CLAUDE_MD_BLOCK).chain(PREVIOUS_GLOBAL_CLAUDE_MD_BLOCKS);
    // The block names the binary that installs it — and `visdom` still, once
    // it does (see `crate::program`).
    let visdom = crate::program::installs_visdom(
        known()
            .flat_map(|block| visdom_workspace_blocks(block))
            .any(|block| content.contains(&block)),
    );
    let current = workspace_block(GLOBAL_CLAUDE_MD_BLOCK, visdom);
    if content.contains(&current) {
        return content.to_string();
    }
    known()
        .flat_map(|old| {
            let [marked, unmarked] = visdom_workspace_blocks(old);
            [old.to_string(), marked, unmarked]
        })
        .find(|old| content.contains(old))
        .map_or_else(
            || content.to_string(),
            |old| content.replacen(&old, &current, 1),
        )
}

/// Append the workspace-mode instruction block to `md_path` (creating it if
/// absent), idempotently — guarded by [`GLOBAL_CLAUDE_MD_MARKER`], so a re-run
/// never duplicates it and any existing user content is preserved. A block an
/// earlier version installed is replaced with the current text in place. Shared by
/// the Claude global install (`CLAUDE.md`) and the Codex global install
/// (`AGENTS.md`).
fn append_workspace_md(md_path: &Path) -> io::Result<()> {
    // Defense-in-depth against path traversal (see `merge_hooks_into_file`).
    if md_path
        .components()
        .any(|c| c == std::path::Component::ParentDir)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("refusing to use path with '..': {}", md_path.display()),
        ));
    }
    let existing = if md_path.exists() {
        fs::read_to_string(md_path)?
    } else {
        String::new()
    };
    if has_marker(&existing, GLOBAL_CLAUDE_MD_MARKER) {
        // An earlier install's block: bring it to the current text in place
        // (VIS-1256 changed it), leaving everything around it untouched.
        let replaced = replace_managed_block(&existing);
        if replaced != existing {
            fs::write(md_path, replaced)?;
        }
        return Ok(());
    }
    let mut content = existing;
    if !content.is_empty() && !content.ends_with('\n') {
        content.push('\n');
    }
    if !content.is_empty() {
        content.push('\n');
    }
    content.push_str(&workspace_block(
        GLOBAL_CLAUDE_MD_BLOCK,
        crate::program::is_visdom(),
    ));
    fs::write(md_path, content)
}

/// Join a constant file name to `base` and confirm the result stays directly
/// within `base` — defense-in-depth so a path derived from the environment
/// ($HOME) cannot escape the intended `.claude` directory.
pub(crate) fn safe_join(base: &Path, name: &str) -> io::Result<PathBuf> {
    let joined = base.join(name);
    if joined.parent() != Some(base) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "refusing to access path outside {}: {}",
                base.display(),
                joined.display()
            ),
        ));
    }
    Ok(joined)
}

/// An inner hook belongs to Visdom when its `command` starts with
/// `tracevault ` — every hook command `init` has ever installed does, and a
/// user's own hook running something else never does. This is what lets a
/// re-run replace exactly our entries (old matcher, timeout, status message,
/// a dropped event) and nothing else.
/// The subcommands the hooks `init` installs run (now or in an earlier
/// release).
const HOOK_SUBCOMMANDS: [&str; 3] = ["stream", "session-start", "user-prompt"];

/// One of our hooks: its command is `tracevault …` or `visdom trace …`
/// running a subcommand `init` installs. Any other command — a user's own
/// `visdom trace flush` in a hook, say — is theirs, and is neither removed
/// nor respelled.
fn is_tracevault_hook(hook: &serde_json::Value) -> bool {
    hook_command(hook)
        .and_then(crate::program::subcommand)
        .is_some_and(|rest| {
            HOOK_SUBCOMMANDS.iter().any(|sub| {
                rest.strip_prefix(sub)
                    .is_some_and(|after| after.is_empty() || after.starts_with(' '))
            })
        })
}

fn hook_command(hook: &serde_json::Value) -> Option<&str> {
    hook.get("command").and_then(|c| c.as_str())
}

/// Every hook in a `hooks` object (`{event: [{hooks: [hook…]}…]}`).
fn hooks_in(hooks: &serde_json::Value) -> impl Iterator<Item = &serde_json::Value> {
    hooks
        .as_object()
        .into_iter()
        .flat_map(|events| events.values())
        .filter_map(|groups| groups.as_array())
        .flatten()
        .filter_map(|group| group.get("hooks").and_then(|h| h.as_array()))
        .flatten()
}

/// `ours` (written with `tracevault …` commands) with every command spelled
/// for the binary these hooks should call.
fn hooks_spelled(ours: &serde_json::Value, visdom: bool) -> serde_json::Value {
    let mut ours = ours.clone();
    let groups = ours
        .as_object_mut()
        .into_iter()
        .flat_map(|events| events.values_mut())
        .filter_map(|groups| groups.as_array_mut())
        .flatten();
    for group in groups {
        let hooks = group.get_mut("hooks").and_then(|h| h.as_array_mut());
        for hook in hooks.into_iter().flatten() {
            if !is_tracevault_hook(hook) {
                continue;
            }
            if let Some(command) = hook_command(hook).map(|c| crate::program::spelled(c, visdom)) {
                hook["command"] = command.into();
            }
        }
    }
    ours
}

/// Remove Visdom-owned inner hooks from one event's matcher groups. A
/// group that held only our hooks is dropped; a group shared with foreign
/// hooks keeps them and everything else it had. Groups without any of our
/// hooks are left untouched. Returns the position of the first dropped group,
/// so the current set can go back where the old one was — which keeps a
/// re-run on an up-to-date file a no-op.
fn strip_tracevault_hooks(entries: &mut Vec<serde_json::Value>) -> Option<usize> {
    let mut slot = None;
    let mut kept = Vec::with_capacity(entries.len());
    for mut entry in entries.drain(..) {
        if let Some(inner) = entry.get_mut("hooks").and_then(|h| h.as_array_mut()) {
            let before = inner.len();
            inner.retain(|hook| !is_tracevault_hook(hook));
            if inner.is_empty() && before > 0 {
                slot.get_or_insert(kept.len());
                continue;
            }
        }
        kept.push(entry);
    }
    *entries = kept;
    slot
}

/// Bring `settings["hooks"]` to exactly `ours` for Visdom's entries while
/// keeping every foreign hook: our inner hooks (see [`is_tracevault_hook`])
/// are removed from every event, then the current `ours` entries are put back
/// in their place (appended for an event that had none). Re-running converges
/// to the current hook set, and events we no longer install lose our entries.
/// Top-level keys and foreign hooks are never touched.
///
/// Absent values (no `hooks` key, no entry for a given event) are created
/// fresh — that's fine; a missing file reaches here as `{}`. But if an
/// EXISTING value has an unexpected shape (top-level `settings` isn't an
/// object — `null` included —, an existing `hooks` isn't an object, or one of
/// our events isn't an array), this errors loudly instead of silently
/// discarding it. A foreign event whose value isn't an array is left as it is.
fn merge_hooks(
    settings: &mut serde_json::Value,
    ours: &serde_json::Value,
    path: &Path,
) -> io::Result<()> {
    let settings_obj = settings.as_object_mut().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} is not a JSON object", path.display()),
        )
    })?;

    let hooks_value = settings_obj
        .entry("hooks")
        .or_insert_with(|| serde_json::json!({}));
    if !hooks_value.is_object() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} \"hooks\" key is not a JSON object", path.display()),
        ));
    }

    // The hooks call the binary that installs them — and keep calling
    // `visdom` once any of them does (see `crate::program`).
    let already_visdom = hooks_in(hooks_value)
        .filter(|hook| is_tracevault_hook(hook))
        .filter_map(hook_command)
        .any(crate::program::is_visdom_command);
    let ours = hooks_spelled(ours, crate::program::installs_visdom(already_visdom));
    let hooks_obj = hooks_value.as_object_mut().expect("checked above");
    let empty = serde_json::Map::new();
    let ours_obj = ours.as_object().unwrap_or(&empty);

    // Validate before mutating anything, so an error leaves `settings` as read.
    for event in ours_obj.keys() {
        if hooks_obj.get(event).is_some_and(|v| !v.is_array()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "{} \"hooks\".\"{event}\" is not a JSON array",
                    path.display()
                ),
            ));
        }
    }

    let mut emptied = Vec::new();
    for (event, value) in hooks_obj.iter_mut() {
        let Some(existing) = value.as_array_mut() else {
            continue;
        };
        let had_entries = !existing.is_empty();
        let slot = strip_tracevault_hooks(existing);
        let our_entries = ours_obj.get(event).and_then(|v| v.as_array());
        match our_entries {
            Some(our_entries) => {
                let at = slot.unwrap_or(existing.len());
                existing.splice(at..at, our_entries.iter().cloned());
            }
            None if had_entries && existing.is_empty() => emptied.push(event.clone()),
            None => {}
        }
    }
    // An event that only ever held our (now retired) hooks goes away entirely.
    hooks_obj.retain(|event, _| !emptied.contains(event));

    for (event, our_array) in ours_obj {
        if !hooks_obj.contains_key(event) {
            hooks_obj.insert(event.clone(), our_array.clone());
        }
    }

    Ok(())
}

/// Whether the hook file at `path` (Claude Code settings or Codex `hooks.json`)
/// holds any Visdom hook.
/// A missing file holds none; one that cannot be read or parsed is an error
/// (it may hold some).
pub fn has_tracevault_hooks(path: &Path) -> io::Result<bool> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    let settings: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    Ok(settings
        .get("hooks")
        .is_some_and(|hooks| hooks_in(hooks).any(is_tracevault_hook)))
}

/// Bring the Visdom hooks in the Claude Code settings file at `path` to
/// the current set ([`tracevault_hooks`]), exactly as `init` would. Used by
/// the upgrade step (VIS-1109) on a file that already holds our hooks.
pub(crate) fn refresh_claude_hooks(path: &Path) -> io::Result<()> {
    merge_hooks_into_file(path, &tracevault_hooks())
}

/// Install Visdom's Claude Code hooks into `claude_dir/settings.json`
/// (deep-merged, never clobbering existing hooks/keys) and append a
/// workspace-mode instruction block to `claude_dir/CLAUDE.md` (idempotent,
/// guarded by a marker comment). Intended for `tracevault init --global`,
/// installing once for all Claude Code sessions rather than per-repo.
pub fn install_global_hooks(claude_dir: &Path) -> io::Result<()> {
    fs::create_dir_all(claude_dir)?;

    // Canonicalize the base to defend against path traversal attacks.
    // safe_join will verify that target files stay directly within this base.
    let base = claude_dir.canonicalize()?;

    // --- settings.json: deep-merge hooks (atomic) ---
    merge_hooks_into_file(&safe_join(&base, "settings.json")?, &tracevault_hooks())?;

    // --- CLAUDE.md: append the workspace-mode instruction block, idempotently ---
    append_workspace_md(&safe_join(&base, "CLAUDE.md")?)
}

/// Write the user-level `config.toml` (under `config_root`) carrying the
/// user-context setting. An EXISTING user config is preserved (this mirrors the
/// "don't clobber" contract of the global-hooks install): `requested` overrides
/// the user_context when a flag was given; otherwise an existing value is kept,
/// and only a first-time setup (no existing config) defaults to enabled.
/// When the resulting layer is enabled, the referenced context file is seeded
/// (empty) if absent — a custom `--user-context <path>` seeds THAT file, a
/// disabled layer seeds nothing. Returns the active context file path (the file
/// the hook will read), or `None` when the layer is disabled. Used by `init --global`.
pub fn write_global_user_config_in(
    config_root: &Path,
    requested: Option<UserContext>,
) -> io::Result<Option<PathBuf>> {
    fs::create_dir_all(config_root)?;
    // Preserve an existing (valid) user config; malformed/missing → start fresh.
    let mut config = crate::config::try_load_user_config_in(config_root)
        .ok()
        .flatten()
        .unwrap_or_default();
    // Requested flag wins; else keep an existing value; else first-run default = enabled.
    let user_context = requested
        .or_else(|| config.user_context.clone())
        .unwrap_or(UserContext::Toggle(true));
    let active = user_context
        .resolve()
        .map(|_| user_context.path_in(config_root));
    config.user_context = Some(user_context);
    fs::write(user_config_path_in(config_root), config.to_toml())?;
    if let Some(ref ctx_path) = active {
        if !ctx_path.exists() {
            Context::default().save_to(ctx_path)?;
        }
    }
    Ok(active)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::thread;

    /// Installing the hooks is not enough on Codex >= 0.153: they are gated
    /// behind persisted hook trust, and `codex exec` skips untrusted hooks
    /// silently. The notice must say how to grant that trust interactively and
    /// name the flag that unblocks unattended runs — otherwise a user (or a CI
    /// image) reads "Installed" and gets no capture at all.
    #[test]
    fn codex_hook_trust_notice_explains_how_to_grant_trust() {
        let notice = codex_hook_trust_notice();
        assert!(
            notice.contains("hook trust"),
            "notice must name what is missing: {notice}"
        );
        assert!(
            notice.contains("codex") && notice.contains("approve"),
            "notice must tell the user to run codex and approve the prompt: {notice}"
        );
        assert!(
            notice.contains("--dangerously-bypass-hook-trust"),
            "notice must name the flag for unattended/CI runs: {notice}"
        );
        assert!(
            notice.contains("silently"),
            "notice must say the failure is silent, which is why it needs saying: {notice}"
        );
    }

    /// Spawn a one-shot raw-HTTP server that returns `response` to the first
    /// request it accepts (mirrors `commands::repo`'s test module).
    fn spawn_once(response: String) -> String {
        let response: &'static str = Box::leak(response.into_boxed_str());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        thread::spawn(move || {
            if let Ok((stream, _)) = listener.accept() {
                let mut reader = BufReader::new(stream);
                let mut request_line = String::new();
                let _ = reader.read_line(&mut request_line);
                let mut stream = reader.into_inner();
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
        });
        format!("http://{addr}")
    }

    /// Format a raw HTTP/1.1 response with the given `status` line and a
    /// correct `Content-Length` for `body`.
    fn http_response(status: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            status,
            body.len(),
            body
        )
    }

    fn add_origin_remote(dir: &Path, url: &str) {
        let ok = std::process::Command::new("git")
            .args(["-C", &dir.to_string_lossy(), "remote", "add", "origin", url])
            .status()
            .expect("git remote add failed")
            .success();
        assert!(ok, "git remote add must succeed");
    }

    #[test]
    fn linked_worktree_primary_detects_linked_and_primary() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let wt = tmp.path().join("linked-wt");
        std::fs::create_dir_all(&repo).unwrap();
        crate::test_helpers::init_git_repo(&repo);
        crate::test_helpers::add_worktree(&repo, &wt);

        // Primary checkout → None.
        assert!(
            linked_worktree_primary(&repo).is_none(),
            "primary checkout must not be flagged as a linked worktree"
        );
        // Linked worktree → Some(primary root).
        let primary = linked_worktree_primary(&wt).expect("linked worktree must be detected");
        assert_eq!(
            primary.canonicalize().unwrap(),
            repo.canonicalize().unwrap(),
            "must resolve to the primary repo root"
        );
    }

    #[test]
    fn linked_worktree_primary_none_for_non_git() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(
            linked_worktree_primary(tmp.path()).is_none(),
            "a non-git directory is not a linked worktree"
        );
    }

    /// The inner `hooks[0].command` of a hook-event entry, if present.
    fn entry_command(entry: &serde_json::Value) -> Option<&str> {
        entry.get("hooks")?.get(0)?.get("command")?.as_str()
    }

    #[test]
    fn merge_hooks_into_empty_settings_adds_all_our_events() {
        let mut settings = serde_json::json!({});
        let ours = tracevault_hooks();
        merge_hooks(&mut settings, &ours, Path::new("settings.json")).unwrap();

        let hooks = settings.get("hooks").unwrap();
        for event in [
            "PreToolUse",
            "PostToolUse",
            "Notification",
            "Stop",
            "SessionEnd",
            "SubagentStop",
            "SessionStart",
            "UserPromptSubmit",
        ] {
            assert!(hooks.get(event).is_some(), "missing event {event}");
        }
    }

    #[test]
    fn merge_hooks_preserves_unrelated_user_hook_and_keys() {
        let mut settings = serde_json::json!({
            "model": "opus",
            "hooks": {
                "PreToolUse": [{
                    "matcher": "",
                    "hooks": [{ "type": "command", "command": "my-own-hook" }]
                }]
            }
        });
        let ours = tracevault_hooks();
        merge_hooks(&mut settings, &ours, Path::new("settings.json")).unwrap();

        // Other top-level keys preserved.
        assert_eq!(settings.get("model").unwrap(), "opus");

        let pre_tool_use = settings["hooks"]["PreToolUse"].as_array().unwrap();
        // Both the user's own hook and ours are present.
        assert_eq!(pre_tool_use.len(), 2);
        let commands: Vec<&str> = pre_tool_use
            .iter()
            .map(|e| entry_command(e).unwrap())
            .collect();
        assert!(commands.contains(&"my-own-hook"));
        assert!(commands.contains(&"tracevault stream --event pre-tool-use"));

        // Other events were added fresh.
        assert!(settings["hooks"]["SessionStart"].is_array());
    }

    #[test]
    fn merge_hooks_is_idempotent() {
        let mut settings = serde_json::json!({});
        let ours = tracevault_hooks();
        merge_hooks(&mut settings, &ours, Path::new("settings.json")).unwrap();
        merge_hooks(&mut settings, &ours, Path::new("settings.json")).unwrap();

        for event in [
            "PreToolUse",
            "PostToolUse",
            "Notification",
            "Stop",
            "SessionEnd",
            "SubagentStop",
            "SessionStart",
            "UserPromptSubmit",
        ] {
            let arr = settings["hooks"][event].as_array().unwrap();
            assert_eq!(arr.len(), 1, "event {event} should not be duplicated");
        }
    }

    #[test]
    fn merge_hooks_keeps_foreign_hook_sharing_a_group_with_ours() {
        // Our command sits at hooks[1] of a group the user owns: the group,
        // its matcher and the user's hook must survive unchanged, and our
        // command must end up exactly once — in its own current group.
        let mut settings = serde_json::json!({
            "hooks": {
                "PreToolUse": [{
                    "matcher": "Write|Edit|Bash",
                    "hooks": [
                        { "type": "command", "command": "other", "timeout": 3 },
                        { "type": "command", "command": "tracevault stream --event pre-tool-use" }
                    ]
                }]
            }
        });
        merge_hooks(
            &mut settings,
            &tracevault_hooks(),
            Path::new("settings.json"),
        )
        .unwrap();

        let pre_tool_use = settings["hooks"]["PreToolUse"].as_array().unwrap();
        assert_eq!(
            pre_tool_use[0],
            serde_json::json!({
                "matcher": "Write|Edit|Bash",
                "hooks": [{ "type": "command", "command": "other", "timeout": 3 }]
            })
        );
        assert_eq!(
            &pre_tool_use[1..],
            tracevault_hooks()["PreToolUse"].as_array().unwrap()
        );
    }

    /// A hook set as an older `init` wrote it: narrower PreToolUse matcher,
    /// timeout 5, no status messages and no SessionStart/UserPromptSubmit.
    fn stale_tracevault_hooks() -> serde_json::Value {
        let entry = |matcher: &str, event: &str| {
            serde_json::json!([{
                "matcher": matcher,
                "hooks": [{ "type": "command", "command": format!("tracevault stream --event {event}"), "timeout": 5 }]
            }])
        };
        serde_json::json!({
            "PreToolUse": entry("Write|Edit", "pre-tool-use"),
            "PostToolUse": entry("", "post-tool-use"),
            "Notification": entry("", "notification"),
            "Stop": entry("", "stop"),
        })
    }

    #[test]
    fn merge_hooks_upgrades_stale_tracevault_entries() {
        let mut settings = serde_json::json!({ "hooks": stale_tracevault_hooks() });
        merge_hooks(
            &mut settings,
            &tracevault_hooks(),
            Path::new("settings.json"),
        )
        .unwrap();
        assert_eq!(settings["hooks"], tracevault_hooks());
    }

    #[test]
    fn merge_hooks_removes_our_entries_from_events_we_no_longer_install() {
        // An older Codex install with a PreToolUse hook we have since dropped,
        // next to a foreign event and a foreign non-array value we don't own.
        let mut settings = serde_json::json!({
            "hooks": {
                "PreToolUse": [{ "matcher": "", "hooks": [{ "type": "command", "command": "tracevault stream --event pre-tool-use --agent codex" }] }],
                "SubagentStop": [{ "matcher": "", "hooks": [{ "type": "command", "command": "notify-me" }] }],
                "Custom": "left alone"
            }
        });
        merge_hooks(&mut settings, &codex_hooks(), Path::new("hooks.json")).unwrap();

        let hooks = settings["hooks"].as_object().unwrap();
        assert!(!hooks.contains_key("PreToolUse"), "retired event must go");
        assert_eq!(hooks["SubagentStop"][0]["hooks"][0]["command"], "notify-me");
        assert_eq!(hooks["Custom"], "left alone");
        for (event, entries) in codex_hooks().as_object().unwrap() {
            assert_eq!(&hooks[event], entries, "{event}");
        }
    }

    #[test]
    fn merge_hooks_rerun_keeps_our_entry_in_place() {
        // Ours first, a user hook added after it: a re-run must not move ours
        // behind the user's (that would rewrite an up-to-date file).
        let mut settings = serde_json::json!({ "hooks": tracevault_hooks() });
        settings["hooks"]["Stop"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({ "matcher": "", "hooks": [{ "type": "command", "command": "say done" }] }));
        let before = settings.clone();
        merge_hooks(
            &mut settings,
            &tracevault_hooks(),
            Path::new("settings.json"),
        )
        .unwrap();
        assert_eq!(settings.to_string(), before.to_string());
    }

    #[test]
    fn merge_hooks_does_not_claim_commands_merely_mentioning_tracevault() {
        let foreign = serde_json::json!({
            "matcher": "",
            "hooks": [
                { "type": "command", "command": "tracevault-wrapper stream" },
                { "type": "command", "command": "echo tracevault stream" },
                { "type": "command", "command": " tracevault check" }
            ]
        });
        let mut settings = serde_json::json!({ "hooks": { "Stop": [foreign.clone()] } });
        merge_hooks(
            &mut settings,
            &tracevault_hooks(),
            Path::new("settings.json"),
        )
        .unwrap();
        assert_eq!(settings["hooks"]["Stop"][0], foreign);
        assert_eq!(settings["hooks"]["Stop"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn merge_hooks_errors_on_non_object_top_level() {
        let mut settings = serde_json::json!([1, 2, 3]);
        let ours = tracevault_hooks();
        let err = merge_hooks(&mut settings, &ours, Path::new("settings.json")).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("settings.json"));
    }

    #[test]
    fn merge_hooks_errors_on_non_object_top_level_number() {
        let mut settings = serde_json::json!(42);
        let ours = tracevault_hooks();
        let err = merge_hooks(&mut settings, &ours, Path::new("settings.json")).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn merge_hooks_errors_on_non_object_hooks() {
        let mut settings = serde_json::json!({ "hooks": "not-an-object" });
        let ours = tracevault_hooks();
        let err = merge_hooks(&mut settings, &ours, Path::new("settings.json")).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("hooks"));
    }

    #[test]
    fn merge_hooks_errors_on_non_array_event_value() {
        let mut settings = serde_json::json!({
            "hooks": {
                "PreToolUse": "not-an-array"
            }
        });
        let ours = tracevault_hooks();
        let err = merge_hooks(&mut settings, &ours, Path::new("settings.json")).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("PreToolUse"));
    }

    #[test]
    fn install_global_hooks_writes_settings_and_claude_md() {
        let tmp = tempfile::tempdir().unwrap();
        let claude_dir = tmp.path().join(".claude");

        install_global_hooks(&claude_dir).unwrap();

        let settings_content = fs::read_to_string(claude_dir.join("settings.json")).unwrap();
        let settings: serde_json::Value = serde_json::from_str(&settings_content).unwrap();
        for event in ["SessionStart", "UserPromptSubmit", "PreToolUse"] {
            assert!(settings["hooks"].get(event).is_some(), "missing {event}");
        }

        let claude_md = fs::read_to_string(claude_dir.join("CLAUDE.md")).unwrap();
        assert!(claude_md.contains(GLOBAL_CLAUDE_MD_MARKER));
    }

    #[test]
    fn install_global_hooks_is_idempotent() {
        let tmp = tempfile::tempdir().unwrap();
        let claude_dir = tmp.path().join(".claude");

        install_global_hooks(&claude_dir).unwrap();
        install_global_hooks(&claude_dir).unwrap();

        let settings_content = fs::read_to_string(claude_dir.join("settings.json")).unwrap();
        let settings: serde_json::Value = serde_json::from_str(&settings_content).unwrap();
        for event in [
            "PreToolUse",
            "PostToolUse",
            "Notification",
            "Stop",
            "SessionEnd",
            "SubagentStop",
            "SessionStart",
            "UserPromptSubmit",
        ] {
            let arr = settings["hooks"][event].as_array().unwrap();
            assert_eq!(arr.len(), 1, "event {event} should not be duplicated");
        }

        let claude_md = fs::read_to_string(claude_dir.join("CLAUDE.md")).unwrap();
        let marker_count = claude_md.matches(GLOBAL_CLAUDE_MD_MARKER).count();
        assert_eq!(
            marker_count, 1,
            "CLAUDE.md marker should appear exactly once"
        );
    }

    #[test]
    fn install_global_hooks_preserves_existing_claude_md_content() {
        let tmp = tempfile::tempdir().unwrap();
        let claude_dir = tmp.path().join(".claude");
        fs::create_dir_all(&claude_dir).unwrap();
        fs::write(
            claude_dir.join("CLAUDE.md"),
            "# My existing notes\nSome content.\n",
        )
        .unwrap();

        install_global_hooks(&claude_dir).unwrap();

        let claude_md = fs::read_to_string(claude_dir.join("CLAUDE.md")).unwrap();
        assert!(claude_md.contains("# My existing notes"));
        assert!(claude_md.contains(GLOBAL_CLAUDE_MD_MARKER));
    }

    #[test]
    fn install_global_hooks_settings_write_is_atomic_no_tmp_leftover() {
        let tmp = tempfile::tempdir().unwrap();
        let claude_dir = tmp.path().join(".claude");

        install_global_hooks(&claude_dir).unwrap();

        let settings_content = fs::read_to_string(claude_dir.join("settings.json")).unwrap();
        let settings: serde_json::Value = serde_json::from_str(&settings_content).unwrap();
        assert!(settings["hooks"].get("SessionStart").is_some());

        let leftover = fs::read_dir(&claude_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .any(|e| e.file_name().to_string_lossy().ends_with(".tmp"));
        assert!(
            !leftover,
            "no settings.json.tmp should remain after install"
        );
    }

    #[test]
    fn install_global_hooks_errors_on_non_object_settings_and_does_not_overwrite() {
        let tmp = tempfile::tempdir().unwrap();
        let claude_dir = tmp.path().join(".claude");
        fs::create_dir_all(&claude_dir).unwrap();
        let settings_path = claude_dir.join("settings.json");
        let original = "[1, 2, 3]";
        fs::write(&settings_path, original).unwrap();

        let err = install_global_hooks(&claude_dir).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        // The original (malformed-for-our-purposes but validly-JSON) file
        // must be untouched, and no stray tmp file left behind.
        let after = fs::read_to_string(&settings_path).unwrap();
        assert_eq!(after, original);
        let leftover = fs::read_dir(&claude_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .any(|e| e.file_name().to_string_lossy().ends_with(".tmp"));
        assert!(!leftover, "no tmp file should be left behind on error");
    }

    #[test]
    fn install_global_hooks_errors_on_non_object_hooks_key_and_does_not_overwrite() {
        let tmp = tempfile::tempdir().unwrap();
        let claude_dir = tmp.path().join(".claude");
        fs::create_dir_all(&claude_dir).unwrap();
        let settings_path = claude_dir.join("settings.json");
        let original = r#"{"hooks": "oops"}"#;
        fs::write(&settings_path, original).unwrap();

        let err = install_global_hooks(&claude_dir).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        let after = fs::read_to_string(&settings_path).unwrap();
        assert_eq!(after, original);
    }

    #[test]
    fn install_global_hooks_errors_on_non_array_event_and_does_not_overwrite() {
        let tmp = tempfile::tempdir().unwrap();
        let claude_dir = tmp.path().join(".claude");
        fs::create_dir_all(&claude_dir).unwrap();
        let settings_path = claude_dir.join("settings.json");
        let original = r#"{"hooks": {"PreToolUse": "oops"}}"#;
        fs::write(&settings_path, original).unwrap();

        let err = install_global_hooks(&claude_dir).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        let after = fs::read_to_string(&settings_path).unwrap();
        assert_eq!(after, original);
    }

    #[test]
    fn safe_join_allows_direct_child_file() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let result = safe_join(base, "settings.json").unwrap();
        assert_eq!(result.parent(), Some(base));
        assert_eq!(result.file_name().unwrap(), "settings.json");
    }

    #[test]
    fn safe_join_rejects_path_traversal() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let result = safe_join(base, "../evil");
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(err.to_string().contains("refusing to access path outside"));
    }

    #[test]
    fn safe_join_rejects_absolute_path() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        let result = safe_join(base, "/etc/passwd");
        // An absolute path joined to a base will replace the base,
        // so parent will not equal base.
        assert!(result.is_err());
    }

    #[test]
    fn write_global_user_config_enables_and_creates_context() {
        let root = tempfile::tempdir().unwrap();
        let active = write_global_user_config_in(root.path(), None).unwrap();
        let cfg = crate::config::try_load_user_config_in(root.path())
            .unwrap()
            .unwrap();
        // Validate against the INJECTED root (resolve_in), not tv_config_root():
        // a first-run default enables at the `context.json` under `root`.
        assert_eq!(
            cfg.user_context.unwrap().resolve_in(root.path()),
            Some(crate::config::default_user_context_path_in(root.path()))
        );
        let ctx = crate::config::default_user_context_path_in(root.path());
        assert_eq!(active, Some(ctx.clone()));
        assert!(ctx.exists());
    }

    #[test]
    fn write_global_user_config_can_disable() {
        let root = tempfile::tempdir().unwrap();
        let active = write_global_user_config_in(
            root.path(),
            Some(crate::config::UserContext::Toggle(false)),
        )
        .unwrap();
        let cfg = crate::config::try_load_user_config_in(root.path())
            .unwrap()
            .unwrap();
        assert!(matches!(
            cfg.user_context,
            Some(crate::config::UserContext::Toggle(false))
        ));
        assert_eq!(active, None, "disabled → no active context path");
        // A disabled layer must NOT seed a context file.
        assert!(
            !crate::config::default_user_context_path_in(root.path()).exists(),
            "disabled user context must not create a context.json"
        );
    }

    #[test]
    fn write_global_user_config_custom_path_seeds_that_file_only() {
        let root = tempfile::tempdir().unwrap();
        let custom = root.path().join("custom-ctx.json");
        let active = write_global_user_config_in(
            root.path(),
            Some(crate::config::UserContext::Path(
                custom.to_string_lossy().into_owned(),
            )),
        )
        .unwrap();
        assert_eq!(active, Some(custom.clone()));
        assert!(custom.exists(), "the configured custom path must be seeded");
        assert!(
            !crate::config::default_user_context_path_in(root.path()).exists(),
            "the default context.json must NOT be created when a custom path is configured"
        );
    }

    #[test]
    fn write_global_user_config_preserves_existing_on_rerun_without_flags() {
        let root = tempfile::tempdir().unwrap();
        let custom = root.path().join("custom-ctx.json");
        // First run pins a custom path.
        write_global_user_config_in(
            root.path(),
            Some(crate::config::UserContext::Path(
                custom.to_string_lossy().into_owned(),
            )),
        )
        .unwrap();
        // Re-run with NO flags must NOT reset it back to the default.
        let active = write_global_user_config_in(root.path(), None).unwrap();
        assert_eq!(
            active,
            Some(custom.clone()),
            "re-run without flags must preserve the custom path"
        );
        let cfg = crate::config::try_load_user_config_in(root.path())
            .unwrap()
            .unwrap();
        assert_eq!(cfg.user_context.unwrap().path_in(root.path()), custom);
    }

    #[test]
    fn install_global_codex_hooks_writes_and_is_idempotent() {
        let tmp = tempfile::tempdir().unwrap();
        let codex_dir = tmp.path().join(".codex");

        install_global_codex_hooks(&codex_dir).unwrap();
        install_global_codex_hooks(&codex_dir).unwrap();

        let v: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(codex_dir.join("hooks.json")).unwrap())
                .unwrap();
        for event in ["SessionStart", "UserPromptSubmit", "PostToolUse", "Stop"] {
            let arr = v["hooks"][event].as_array().unwrap();
            assert_eq!(arr.len(), 1, "event {event} must not be duplicated");
        }
        assert!(v["hooks"].get("PreToolUse").is_none());
        // AGENTS.md carries the workspace-mode block exactly once across re-runs.
        let agents_md = fs::read_to_string(codex_dir.join("AGENTS.md")).unwrap();
        assert_eq!(
            agents_md.matches(GLOBAL_CLAUDE_MD_MARKER).count(),
            1,
            "AGENTS.md workspace-mode block must appear exactly once"
        );
        // No stray temp file left behind.
        let leftover = fs::read_dir(&codex_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .any(|e| e.file_name().to_string_lossy().ends_with(".tmp"));
        assert!(!leftover);
    }

    /// The detector written for Claude settings reads Codex's hooks.json too
    /// (same `hooks.<event>[].hooks[].command` shape), which `visdom` relies on.
    #[test]
    fn has_tracevault_hooks_reads_codex_hooks_json() {
        let tmp = tempfile::tempdir().unwrap();
        let codex_dir = tmp.path().join(".codex");
        install_global_codex_hooks(&codex_dir).unwrap();
        assert!(has_tracevault_hooks(&codex_dir.join("hooks.json")).unwrap());

        let foreign = tmp.path().join("foreign.json");
        fs::write(
            &foreign,
            r#"{"hooks":{"Stop":[{"matcher":"","hooks":[{"type":"command","command":"other-tool stop"}]}]}}"#,
        )
        .unwrap();
        assert!(!has_tracevault_hooks(&foreign).unwrap());
    }

    #[test]
    fn codex_hooks_has_expected_events_and_commands() {
        let h = codex_hooks();
        for event in ["SessionStart", "UserPromptSubmit", "PostToolUse", "Stop"] {
            assert!(h.get(event).is_some(), "missing codex event {event}");
        }
        // No PreToolUse (intentionally dropped — PostToolUse + Stop capture the
        // rollout; a pre-tool hook would only double per-call streaming) and no
        // Notification event (Codex has none).
        assert!(h.get("PreToolUse").is_none());
        assert!(h.get("Notification").is_none());
        // Capture commands carry --agent codex; injection hooks do not need it.
        let cmd = |e: &str| h[e][0]["hooks"][0]["command"].as_str().unwrap().to_string();
        assert_eq!(
            cmd("PostToolUse"),
            "tracevault stream --event post-tool-use --agent codex"
        );
        assert_eq!(cmd("Stop"), "tracevault stream --event stop --agent codex");
        assert_eq!(cmd("SessionStart"), "tracevault session-start");
        assert_eq!(cmd("UserPromptSubmit"), "tracevault user-prompt");
        // Matchers are "" (all tools) — Codex edits arrive via the transcript.
        assert_eq!(h["PostToolUse"][0]["matcher"].as_str().unwrap(), "");
    }

    #[test]
    fn install_codex_hooks_writes_hooks_json_and_is_idempotent() {
        let tmp = tempfile::tempdir().unwrap();
        install_codex_hooks(tmp.path()).unwrap();
        install_codex_hooks(tmp.path()).unwrap();

        let content = fs::read_to_string(tmp.path().join(".codex").join("hooks.json")).unwrap();
        let v: serde_json::Value = serde_json::from_str(&content).unwrap();
        for event in ["SessionStart", "UserPromptSubmit", "PostToolUse", "Stop"] {
            let arr = v["hooks"][event].as_array().unwrap();
            assert_eq!(
                arr.len(),
                1,
                "event {event} must not be duplicated on re-run"
            );
        }
        assert!(v["hooks"].get("PreToolUse").is_none());
    }

    #[test]
    fn install_codex_hooks_preserves_existing_user_hook() {
        let tmp = tempfile::tempdir().unwrap();
        let codex_dir = tmp.path().join(".codex");
        fs::create_dir_all(&codex_dir).unwrap();
        // Seed a user hook under an event we install (PostToolUse) plus one under
        // an event we DON'T (PreToolUse) — both must survive the merge.
        fs::write(
            codex_dir.join("hooks.json"),
            r#"{"hooks":{"PostToolUse":[{"matcher":"","hooks":[{"type":"command","command":"my-own"}]}],"PreToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"user-pretool"}]}]}}"#,
        )
        .unwrap();

        install_codex_hooks(tmp.path()).unwrap();

        let v: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(codex_dir.join("hooks.json")).unwrap())
                .unwrap();
        // Our PostToolUse command is merged in alongside the user's own.
        let post_cmds: Vec<&str> = v["hooks"]["PostToolUse"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["hooks"][0]["command"].as_str().unwrap())
            .collect();
        assert!(
            post_cmds.contains(&"my-own"),
            "user PostToolUse hook preserved"
        );
        assert!(post_cmds.contains(&"tracevault stream --event post-tool-use --agent codex"));
        // The user's PreToolUse hook is left untouched (we install no PreToolUse).
        let pre_cmds: Vec<&str> = v["hooks"]["PreToolUse"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["hooks"][0]["command"].as_str().unwrap())
            .collect();
        assert_eq!(pre_cmds, vec!["user-pretool"], "unmanaged event untouched");
    }

    /// A settings file a user might really have: other keys, foreign hooks in
    /// their own groups and in a group shared with ours, keys in non-sorted
    /// order, and a stale Visdom install.
    const FOREIGN_SETTINGS: &str = r#"{
  "permissions": { "allow": ["Bash(ls)"] },
  "hooks": {
    "PreToolUse": [
      { "matcher": "Bash", "hooks": [ { "type": "command", "command": "./guard.sh", "timeout": 7 } ] },
      { "matcher": "Write|Edit", "hooks": [
        { "type": "command", "command": "tracevault stream --event pre-tool-use", "timeout": 5 },
        { "type": "command", "command": "prettier --check", "statusMessage": "fmt" }
      ] }
    ],
    "Stop": [ { "matcher": "", "hooks": [ { "type": "command", "command": "tracevault stream --event stop", "timeout": 5 } ] } ],
    "SubagentStop": [ { "hooks": [ { "command": "notify", "type": "command" } ], "matcher": "" } ]
  },
  "model": "opus"
}"#;

    /// Serialised forms of the foreign entries in [`FOREIGN_SETTINGS`], as
    /// they must appear after an install: unchanged values, unchanged key
    /// order; the shared group just loses our hook.
    fn expected_foreign_entries() -> Vec<String> {
        [
            r#"{"matcher":"Bash","hooks":[{"type":"command","command":"./guard.sh","timeout":7}]}"#,
            r#"{"matcher":"Write|Edit","hooks":[{"type":"command","command":"prettier --check","statusMessage":"fmt"}]}"#,
            r#"{"hooks":[{"command":"notify","type":"command"}],"matcher":""}"#,
        ]
        .map(String::from)
        .to_vec()
    }

    fn holds_tracevault_hook(entry: &serde_json::Value) -> bool {
        entry["hooks"]
            .as_array()
            .unwrap()
            .iter()
            .any(is_tracevault_hook)
    }

    fn assert_installed_over_foreign(path: &Path, ours: &serde_json::Value) {
        let v: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(
            v.as_object().unwrap().keys().collect::<Vec<_>>(),
            ["permissions", "hooks", "model"],
            "top-level keys kept, in their order"
        );
        assert_eq!(
            v["permissions"],
            serde_json::json!({ "allow": ["Bash(ls)"] })
        );
        let hooks = v["hooks"].as_object().unwrap();
        let foreign: Vec<String> = hooks
            .values()
            .flat_map(|entries| entries.as_array().unwrap())
            .filter(|e| !holds_tracevault_hook(e))
            .map(|e| e.to_string())
            .collect();
        assert_eq!(foreign, expected_foreign_entries());
        let ours = ours.as_object().unwrap();
        for (event, entries) in hooks {
            let mine: Vec<&serde_json::Value> = entries
                .as_array()
                .unwrap()
                .iter()
                .filter(|e| holds_tracevault_hook(e))
                .collect();
            let want: Vec<&serde_json::Value> = ours
                .get(event)
                .map(|o| o.as_array().unwrap().iter().collect())
                .unwrap_or_default();
            assert_eq!(mine, want, "Visdom entries under {event}");
        }
        for event in ours.keys() {
            assert!(hooks.contains_key(event), "missing {event}");
        }
    }

    #[test]
    fn install_claude_hooks_keeps_foreign_hooks_in_both_settings_files() {
        for target in [ClaudeSettingsTarget::Shared, ClaudeSettingsTarget::Local] {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join(".claude").join(target.filename());
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, FOREIGN_SETTINGS).unwrap();

            install_claude_hooks(tmp.path(), target).unwrap();
            assert_installed_over_foreign(&path, &tracevault_hooks());

            // A second run finds the file current and leaves its bytes alone.
            let after_first = fs::read(&path).unwrap();
            install_claude_hooks(tmp.path(), target).unwrap();
            assert_eq!(fs::read(&path).unwrap(), after_first, "{target:?}");
        }
    }

    #[test]
    fn install_global_hooks_keeps_foreign_hooks_and_upgrades_ours() {
        let tmp = tempfile::tempdir().unwrap();
        let claude_dir = tmp.path().join(".claude");
        fs::create_dir_all(&claude_dir).unwrap();
        fs::write(claude_dir.join("settings.json"), FOREIGN_SETTINGS).unwrap();

        install_global_hooks(&claude_dir).unwrap();
        assert_installed_over_foreign(&claude_dir.join("settings.json"), &tracevault_hooks());
    }

    #[test]
    fn install_codex_hooks_keeps_foreign_hooks_and_upgrades_ours() {
        for global in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let codex_dir = tmp.path().join(".codex");
            fs::create_dir_all(&codex_dir).unwrap();
            fs::write(codex_dir.join("hooks.json"), FOREIGN_SETTINGS).unwrap();

            if global {
                install_global_codex_hooks(&codex_dir).unwrap();
            } else {
                install_codex_hooks(tmp.path()).unwrap();
            }
            assert_installed_over_foreign(&codex_dir.join("hooks.json"), &codex_hooks());
        }
    }

    #[test]
    fn up_to_date_hook_file_is_not_rewritten() {
        // Hand-formatted (4-space indent) but already current: no reformatting.
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(".claude/settings.json");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut body = Vec::new();
        let fmt = serde_json::ser::PrettyFormatter::with_indent(b"    ");
        let mut ser = serde_json::Serializer::with_formatter(&mut body, fmt);
        serde::Serialize::serialize(
            &serde_json::json!({ "hooks": tracevault_hooks() }),
            &mut ser,
        )
        .unwrap();
        fs::write(&path, &body).unwrap();

        install_claude_hooks(tmp.path(), ClaudeSettingsTarget::Shared).unwrap();
        assert_eq!(fs::read(&path).unwrap(), body);
    }

    #[test]
    fn install_claude_hooks_refuses_malformed_settings_without_clobbering() {
        for (target, body) in [
            (ClaudeSettingsTarget::Shared, "{ not json"),
            (ClaudeSettingsTarget::Local, "[1, 2]"),
            (ClaudeSettingsTarget::Shared, "null"),
            (ClaudeSettingsTarget::Shared, r#"{"hooks": []}"#),
            (ClaudeSettingsTarget::Local, r#"{"hooks": {"Stop": {}}}"#),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join(".claude").join(target.filename());
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, body).unwrap();

            let err = install_claude_hooks(tmp.path(), target).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{body}");
            assert_eq!(
                fs::read_to_string(&path).unwrap(),
                body,
                "file must be untouched"
            );
            assert_eq!(
                fs::read_dir(path.parent().unwrap()).unwrap().count(),
                1,
                "no temp file left behind"
            );
        }
    }

    #[test]
    fn concurrent_installs_never_publish_a_partial_file() {
        // Two writers flip the file between two hook sets, so every call
        // rewrites it, while a reader keeps parsing it: the file must always
        // be there and complete, and no temp file may remain. A writer that
        // keeps losing the race gives up with the "kept changing" error
        // rather than publishing a stale snapshot.
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("settings.json");
        fs::write(&path, FOREIGN_SETTINGS).unwrap();
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reader = {
            let (path, done) = (path.clone(), done.clone());
            std::thread::spawn(move || {
                while !done.load(std::sync::atomic::Ordering::Relaxed) {
                    let body = fs::read_to_string(&path).unwrap();
                    serde_json::from_str::<serde_json::Value>(&body).unwrap();
                }
            })
        };
        let writers: Vec<_> = [tracevault_hooks(), codex_hooks()]
            .into_iter()
            .map(|ours| {
                let path = path.clone();
                std::thread::spawn(move || {
                    for _ in 0..200 {
                        if let Err(e) = merge_hooks_into_file(&path, &ours) {
                            assert!(e.to_string().contains("kept changing"), "{e}");
                        }
                    }
                })
            })
            .collect();
        for writer in writers {
            writer.join().unwrap();
        }
        done.store(true, std::sync::atomic::Ordering::Relaxed);
        reader.join().unwrap();
        let v: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(v["model"], "opus");
        assert_eq!(
            fs::read_dir(tmp.path()).unwrap().count(),
            1,
            "no temp file left"
        );
    }

    #[cfg(unix)]
    #[test]
    fn install_claude_hooks_keeps_file_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(".claude/settings.local.json");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, FOREIGN_SETTINGS).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();

        install_claude_hooks(tmp.path(), ClaudeSettingsTarget::Local).unwrap();

        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert_installed_over_foreign(&path, &tracevault_hooks());
    }

    #[cfg(unix)]
    #[test]
    fn install_claude_hooks_updates_symlinked_settings_at_its_target() {
        let tmp = tempfile::tempdir().unwrap();
        let central = tmp.path().join("central/claude-settings.json");
        fs::create_dir_all(central.parent().unwrap()).unwrap();
        fs::write(&central, FOREIGN_SETTINGS).unwrap();
        let link = tmp.path().join("repo/.claude/settings.json");
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&central, &link).unwrap();

        install_claude_hooks(&tmp.path().join("repo"), ClaudeSettingsTarget::Shared).unwrap();

        assert!(fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_installed_over_foreign(&central, &tracevault_hooks());
    }

    #[cfg(unix)]
    #[test]
    fn install_claude_hooks_refuses_dangling_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let link = tmp.path().join(".claude/settings.json");
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(tmp.path().join("gone.json"), &link).unwrap();

        assert!(install_claude_hooks(tmp.path(), ClaudeSettingsTarget::Shared).is_err());
        assert!(fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(!tmp.path().join("gone.json").exists());
    }

    #[test]
    fn validate_init_flags_rejects_claude_settings_with_codex() {
        assert!(validate_init_flags(crate::agent::Agent::Codex, true).is_err());
    }

    #[test]
    fn validate_init_flags_allows_codex_without_claude_settings() {
        assert!(validate_init_flags(crate::agent::Agent::Codex, false).is_ok());
    }

    #[test]
    fn validate_init_flags_allows_claude_with_claude_settings() {
        assert!(validate_init_flags(crate::agent::Agent::ClaudeCode, true).is_ok());
    }

    #[test]
    fn merge_hooks_into_file_rejects_parent_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let bad = tmp.path().join("..").join("hooks.json");
        let err = merge_hooks_into_file(&bad, &codex_hooks()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn append_workspace_md_rejects_parent_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let bad = tmp.path().join("..").join("AGENTS.md");
        let err = append_workspace_md(&bad).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }

    #[tokio::test]
    async fn init_in_directory_codex_installs_codex_hooks_and_gitignores() {
        // No login of the machine's, or of a test running beside this one.
        let _env_lock = crate::test_helpers::lock_env_mutation().await;
        let config_home = tempfile::tempdir().unwrap();
        let mut _guard = crate::test_helpers::EnvVarGuard::new();
        _guard.set("XDG_CONFIG_HOME", config_home.path());
        _guard.remove("TRACEVAULT_API_KEY");
        _guard.remove("TRACEVAULT_SERVER_URL");
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        crate::test_helpers::init_git_repo(root);
        // `init` refuses to run without a credential; a per-repo one keeps
        // this test independent of the process env and the user's login.
        fs::create_dir_all(root.join(".visdom")).unwrap();
        fs::write(
            root.join(".visdom/tracing.toml"),
            "api_key = \"tvk_test\"\n",
        )
        .unwrap();

        let entry = init_in_directory(
            root,
            None,
            None,
            false,
            Some(crate::config::UserContext::Toggle(false)),
            crate::agent::Agent::Codex,
        )
        .await
        .unwrap();

        // Codex hooks file written; Claude settings NOT created.
        assert!(root.join(".codex").join("hooks.json").exists());
        assert!(!root.join(".claude").join("settings.json").exists());
        assert_eq!(entry, ".codex/hooks.json");

        // .gitignore covers the codex hooks file.
        let gi = fs::read_to_string(root.join(".gitignore")).unwrap();
        assert!(gi.contains(".codex/hooks.json"));
        assert!(root.join(".visdom/.gitignore").exists());
    }

    /// A successful `POST /api/v1/repos` during `init` must persist the
    /// returned `repo_id` into `.visdom/tracing.toml` — this is the
    /// "everything worked" happy path of the registration step at the end of
    /// `init_in_directory`, previously untested.
    ///
    /// `XDG_CONFIG_HOME` is redirected so this doesn't read/write the
    /// developer's real `~/.config/visdom/credentials.json`;
    /// `TRACEVAULT_API_KEY` is pinned directly since `resolve_credentials`
    /// checks it before the credentials file. `_env_lock` serializes this
    /// against other tests in the crate that mutate the same env vars
    /// (see `test_helpers::lock_env_mutation`).
    #[tokio::test]
    async fn init_in_directory_registers_repo_and_persists_repo_id() {
        let _env_lock = crate::test_helpers::lock_env_mutation().await;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        crate::test_helpers::init_git_repo(root);
        add_origin_remote(root, "git@github.com:org/repo.git");

        let repo_id = "11111111-1111-4111-8111-111111111111";
        let body = format!(r#"{{"repo_id":"{repo_id}"}}"#);
        // The remote is unknown (domain 404), so init registers; the resolve
        // after registering may fail, it is display-only.
        let (base, _rx) = crate::test_helpers::spawn_seq(vec![
            http_response("404 Not Found", NO_REMOTE),
            http_response("200 OK", &body),
        ]);

        let mut _guard = crate::test_helpers::EnvVarGuard::new();
        _guard.set("XDG_CONFIG_HOME", tmp.path());
        _guard.set("TRACEVAULT_API_KEY", "tok");
        _guard.remove("TRACEVAULT_SERVER_URL");

        init_in_directory(
            root,
            Some(&base),
            None,
            true,
            Some(crate::config::UserContext::Toggle(false)),
            crate::agent::Agent::Codex,
        )
        .await
        .unwrap();

        let cfg = crate::config::TracevaultConfig::load(root).expect("config.toml written by init");
        assert_eq!(
            cfg.repo_id,
            Some(repo_id.to_string()),
            "successful registration must persist repo_id to config.toml"
        );
    }

    /// A 403 on `POST /api/v1/repos` must be a non-fatal warning (`init`
    /// still succeeds and installs hooks) and must NOT persist a `repo_id` —
    /// there's nothing valid to persist. The exact wording of the warning is
    /// covered by `registration_failure_message_flags_403_as_not_authorized`
    /// below.
    #[tokio::test]
    async fn init_in_directory_registration_403_does_not_persist_repo_id() {
        let _env_lock = crate::test_helpers::lock_env_mutation().await;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        crate::test_helpers::init_git_repo(root);
        add_origin_remote(root, "git@github.com:org/repo.git");

        let (base, _rx) = crate::test_helpers::spawn_seq(vec![
            http_response("404 Not Found", NO_REMOTE),
            http_response("403 Forbidden", ""),
        ]);

        let mut _guard = crate::test_helpers::EnvVarGuard::new();
        _guard.set("XDG_CONFIG_HOME", tmp.path());
        _guard.set("TRACEVAULT_API_KEY", "tok");
        _guard.remove("TRACEVAULT_SERVER_URL");

        let entry = init_in_directory(
            root,
            Some(&base),
            None,
            true,
            Some(crate::config::UserContext::Toggle(false)),
            crate::agent::Agent::Codex,
        )
        .await
        .expect("a registration failure (403) must not abort init itself");
        assert_eq!(entry, ".codex/hooks.json");

        let cfg = crate::config::TracevaultConfig::load(root).expect("config.toml written by init");
        assert!(
            cfg.repo_id.is_none(),
            "a 403 registration failure must not persist a repo_id"
        );
    }

    /// The actual error shape `ApiClient::register_repo` produces for a 403
    /// response (via the same mock-server harness) must be recognized by
    /// `registration_failure_message` as a not-authorized case, not a
    /// generic server fault.
    #[tokio::test]
    async fn registration_failure_message_flags_403_as_not_authorized() {
        let base = spawn_once(http_response("403 Forbidden", ""));
        let client = ApiClient::new(&base, Some("tok"));
        let err = client
            .register_repo(crate::api_client::RegisterRepoRequest {
                repo_name: "repo".into(),
                github_url: Some("git@github.com:org/repo.git".into()),
            })
            .await
            .unwrap_err();
        let msg = registration_failure_message(err.as_ref());
        assert!(
            msg.contains("not authorized"),
            "403 registration failure must surface a not-authorized message; got: {msg}"
        );
    }

    /// A non-403 registration failure (e.g. a 500) keeps the generic
    /// "could not register" wording, distinguishing it from the 403 case.
    #[tokio::test]
    async fn registration_failure_message_generic_for_non_403() {
        let base = spawn_once(http_response("500 Internal Server Error", ""));
        let client = ApiClient::new(&base, Some("tok"));
        let err = client
            .register_repo(crate::api_client::RegisterRepoRequest {
                repo_name: "repo".into(),
                github_url: Some("git@github.com:org/repo.git".into()),
            })
            .await
            .unwrap_err();
        let msg = registration_failure_message(err.as_ref());
        assert!(
            msg.contains("could not register repo on server"),
            "got: {msg}"
        );
        assert!(!msg.contains("not authorized"), "got: {msg}");
    }

    /// A 500 whose BODY happens to contain the digits "403" (e.g. a proxy
    /// error page quoting an unrelated status) must not be misclassified as
    /// a 403-not-authorized failure — the match must key on the actual
    /// status prefix, not a bare substring search over the whole message.
    #[tokio::test]
    async fn registration_failure_message_does_not_misclassify_403_in_body() {
        let base = spawn_once(http_response(
            "500 Internal Server Error",
            "upstream error 403 from proxy",
        ));
        let client = ApiClient::new(&base, Some("tok"));
        let err = client
            .register_repo(crate::api_client::RegisterRepoRequest {
                repo_name: "repo".into(),
                github_url: Some("git@github.com:org/repo.git".into()),
            })
            .await
            .unwrap_err();
        let msg = registration_failure_message(err.as_ref());
        assert!(
            !msg.contains("not authorized"),
            "a 403 substring in the body must not trigger the not-authorized message; got: {msg}"
        );
        assert!(
            msg.contains("could not register repo on server"),
            "got: {msg}"
        );
    }

    /// A 404 (the registration route doesn't exist on this server) surfaces a
    /// CLI/server version-mismatch hint rather than the generic wording, so
    /// the user has an actionable next step instead of an opaque status code.
    #[tokio::test]
    async fn registration_failure_message_flags_404_as_version_mismatch() {
        let base = spawn_once(http_response("404 Not Found", ""));
        let client = ApiClient::new(&base, Some("tok"));
        let err = client
            .register_repo(crate::api_client::RegisterRepoRequest {
                repo_name: "repo".into(),
                github_url: Some("git@github.com:org/repo.git".into()),
            })
            .await
            .unwrap_err();
        let msg = registration_failure_message(err.as_ref());
        assert!(
            msg.to_lowercase().contains("version mismatch"),
            "a 404 registration failure should hint at a version mismatch; got: {msg}"
        );
    }

    // ── VIS-1018: init never registers a second repo for a known remote ───────

    /// The server's domain-404 body for an untracked remote.
    const NO_REMOTE: &str = r#"{"error":"No remote for that URL"}"#;
    const REMOTE_ID: &str = "2280a1c9-0000-4000-8000-000000000003";
    const CANONICAL: &str = "44000761-0000-4000-8000-000000000001";
    const STRAY: &str = "7995d35d-0000-4000-8000-000000000002";

    fn resolve_remote_ok() -> String {
        http_response(
            "200 OK",
            &format!(
                r#"{{"remote_id":"{REMOTE_ID}","name":"tracing","normalized_url":"github.com/org/repo","clone_status":"ready"}}"#
            ),
        )
    }

    fn remote_detail(repos: &[(&str, &str)]) -> String {
        let repos: Vec<String> = repos
            .iter()
            .map(|(id, name)| format!(r#"{{"id":"{id}","name":"{name}"}}"#))
            .collect();
        http_response(
            "200 OK",
            &format!(
                r#"{{"name":"tracing","normalized_url":"github.com/org/repo","clone_status":"ready","repos":[{}]}}"#,
                repos.join(",")
            ),
        )
    }

    /// Run `init` against `responses` and return the persisted repo_id and
    /// every request the server saw.
    async fn init_against(root: &Path, responses: Vec<String>) -> (Option<String>, Vec<String>) {
        let (base, rx) = crate::test_helpers::spawn_seq(responses);
        let mut _guard = crate::test_helpers::EnvVarGuard::new();
        _guard.set("XDG_CONFIG_HOME", root);
        _guard.set("TRACEVAULT_API_KEY", "tok");
        _guard.remove("TRACEVAULT_SERVER_URL");

        init_in_directory(
            root,
            Some(&base),
            None,
            true,
            Some(crate::config::UserContext::Toggle(false)),
            crate::agent::Agent::Codex,
        )
        .await
        .expect("init succeeds");

        let cfg = crate::config::TracevaultConfig::load(root).expect("config.toml written by init");
        (cfg.repo_id, rx.try_iter().collect())
    }

    fn registered(requests: &[String]) -> bool {
        requests.iter().any(|r| r.starts_with("POST /api/v1/repos"))
    }

    /// The prod incident: the checkout's directory is not named like the
    /// remote's existing repo. init binds that repo, and registers nothing.
    #[tokio::test]
    async fn init_binds_the_existing_repo_of_a_known_remote() {
        let _env_lock = crate::test_helpers::lock_env_mutation().await;
        let tmp = tempfile::tempdir().unwrap();
        crate::test_helpers::init_git_repo(tmp.path());
        add_origin_remote(tmp.path(), "git@github.com:org/repo.git");

        let (repo_id, requests) = init_against(
            tmp.path(),
            vec![
                resolve_remote_ok(),
                remote_detail(&[(CANONICAL, "tracevault")]),
            ],
        )
        .await;

        assert_eq!(repo_id.as_deref(), Some(CANONICAL));
        assert!(!registered(&requests), "requests: {requests:?}");
    }

    /// Several records and one is named like this checkout: that one — the
    /// record registering would have upserted anyway.
    #[tokio::test]
    async fn init_binds_the_record_named_like_the_checkout() {
        let _env_lock = crate::test_helpers::lock_env_mutation().await;
        let tmp = tempfile::tempdir().unwrap();
        crate::test_helpers::init_git_repo(tmp.path());
        add_origin_remote(tmp.path(), "git@github.com:org/repo.git");
        let dir_name = crate::resolution::git_repo_name(tmp.path());

        let (repo_id, requests) = init_against(
            tmp.path(),
            vec![
                resolve_remote_ok(),
                remote_detail(&[(CANONICAL, "tracevault"), (STRAY, &dir_name)]),
            ],
        )
        .await;

        assert_eq!(repo_id.as_deref(), Some(STRAY));
        assert!(!registered(&requests));
    }

    /// Re-running init keeps the repo the previous config.toml bound.
    #[tokio::test]
    async fn init_rerun_keeps_the_previously_bound_repo() {
        let _env_lock = crate::test_helpers::lock_env_mutation().await;
        let tmp = tempfile::tempdir().unwrap();
        crate::test_helpers::init_git_repo(tmp.path());
        add_origin_remote(tmp.path(), "git@github.com:org/repo.git");
        fs::create_dir_all(tmp.path().join(".visdom")).unwrap();
        fs::write(
            tmp.path().join(".visdom/tracing.toml"),
            format!("repo_id = \"{STRAY}\"\n"),
        )
        .unwrap();

        let (repo_id, requests) = init_against(
            tmp.path(),
            vec![
                resolve_remote_ok(),
                remote_detail(&[(CANONICAL, "tracevault"), (STRAY, "tracing-old")]),
            ],
        )
        .await;

        assert_eq!(repo_id.as_deref(), Some(STRAY));
        assert!(!registered(&requests));
    }

    /// Recording the binding keeps the rest of the config, including a
    /// hand-written `api_key` the struct never serializes (VIS-1046).
    #[tokio::test]
    async fn init_binding_keeps_the_rest_of_the_config() {
        let _env_lock = crate::test_helpers::lock_env_mutation().await;
        let tmp = tempfile::tempdir().unwrap();
        crate::test_helpers::init_git_repo(tmp.path());
        add_origin_remote(tmp.path(), "git@github.com:org/repo.git");
        fs::create_dir_all(tmp.path().join(".visdom")).unwrap();
        fs::write(
            tmp.path().join(".visdom/tracing.toml"),
            "api_key = \"tvk_kept\"\ndefault_project = \"payments\"\nuser_context = false\n",
        )
        .unwrap();

        let (repo_id, requests) = init_against(
            tmp.path(),
            vec![
                // The legacy `default_project` is migrated first (VIS-1256).
                http_response(
                    "200 OK",
                    &format!(r#"[{{"id":"{PROJECT}","name":"payments"}}]"#),
                ),
                resolve_remote_ok(),
                remote_detail(&[(CANONICAL, "tracevault")]),
            ],
        )
        .await;

        assert_eq!(repo_id.as_deref(), Some(CANONICAL));
        assert!(
            requests[0].starts_with("GET /api/v1/projects"),
            "{requests:?}"
        );
        let cfg = crate::config::TracevaultConfig::load(tmp.path()).unwrap();
        assert_eq!(cfg.api_key.as_deref(), Some("tvk_kept"));
        assert_eq!(cfg.default_project, None);
        assert_eq!(cfg.project_id.as_deref(), Some(PROJECT));
        assert_eq!(cfg.project_name.as_deref(), Some("payments"));
    }

    const PROJECT: &str = "00000000-0000-4000-8000-0000000000aa";

    /// An unknown `default_project` stops `init` before anything is written,
    /// naming the value (VIS-1256).
    #[tokio::test]
    async fn init_unknown_default_project_errors_and_writes_nothing() {
        let _env_lock = crate::test_helpers::lock_env_mutation().await;
        let tmp = tempfile::tempdir().unwrap();
        crate::test_helpers::init_git_repo(tmp.path());
        fs::create_dir_all(tmp.path().join(".visdom")).unwrap();
        let content = "default_project = \"typo\"\n";
        fs::write(tmp.path().join(".visdom/tracing.toml"), content).unwrap();
        let (base, _rx) = crate::test_helpers::spawn_seq(vec![http_response(
            "200 OK",
            &format!(r#"[{{"id":"{PROJECT}","name":"payments"}}]"#),
        )]);
        let mut _guard = crate::test_helpers::EnvVarGuard::new();
        _guard.set("XDG_CONFIG_HOME", tmp.path());
        _guard.set("TRACEVAULT_API_KEY", "tok");
        _guard.remove("TRACEVAULT_SERVER_URL");

        let err = init_in_directory(
            tmp.path(),
            Some(&base),
            None,
            true,
            None,
            crate::agent::Agent::Codex,
        )
        .await
        .unwrap_err();

        assert!(err.to_string().contains("'typo'"), "{err}");
        assert_eq!(
            fs::read_to_string(tmp.path().join(".visdom/tracing.toml")).unwrap(),
            content
        );
        assert!(!tmp.path().join(".codex/hooks.json").exists());
    }

    /// `init --workspace --project <name>` in a non-git directory creates
    /// `.visdom/`, resolves the name once, and writes `project_id` +
    /// `project_name` with no `repo_id` (VIS-1256).
    #[tokio::test]
    async fn init_workspace_binds_a_non_git_dir_to_a_project() {
        let _env_lock = crate::test_helpers::lock_env_mutation().await;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("umbrella");
        fs::create_dir_all(&dir).unwrap();
        let (base, rx) = crate::test_helpers::spawn_seq(vec![http_response(
            "200 OK",
            &format!(r#"[{{"id":"{PROJECT}","name":"visdom"}}]"#),
        )]);
        let mut _guard = crate::test_helpers::EnvVarGuard::new();
        _guard.set("XDG_CONFIG_HOME", tmp.path());
        _guard.set("TRACEVAULT_API_KEY", "tok");
        _guard.remove("TRACEVAULT_SERVER_URL");

        let bound = init_workspace(&dir, "visdom", Some(&base)).await.unwrap();

        assert_eq!(bound.project_id.to_string(), PROJECT);
        assert_eq!(bound.project_name, "visdom");
        let cfg = crate::config::TracevaultConfig::load(&dir).unwrap();
        assert_eq!(cfg.project_id.as_deref(), Some(PROJECT));
        assert_eq!(cfg.project_name.as_deref(), Some("visdom"));
        assert_eq!(cfg.repo_id, None);
        assert_eq!(cfg.server_url.as_deref(), Some(base.as_str()));
        assert!(dir.join(".visdom/.gitignore").exists());
        let requests: Vec<String> = rx.try_iter().collect();
        assert_eq!(requests.len(), 1, "{requests:?}");
        // A sub-directory resolves to this config, as the stream hook does.
        let sub = dir.join("notes");
        fs::create_dir_all(&sub).unwrap();
        assert_eq!(
            crate::paths::resolve_project_root(&sub)
                .root
                .canonicalize()
                .unwrap(),
            dir.canonicalize().unwrap()
        );
    }

    /// Re-binding an existing workspace config replaces the project, drops a
    /// legacy `default_project`, and keeps unrelated keys.
    #[tokio::test]
    async fn init_workspace_rebinds_and_keeps_other_keys() {
        let _env_lock = crate::test_helpers::lock_env_mutation().await;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        fs::create_dir_all(dir.join(".visdom")).unwrap();
        fs::write(
            dir.join(".visdom/tracing.toml"),
            "default_project = \"old\"\nproject_id = \"00000000-0000-4000-8000-000000000001\"\nuser_context = false\n",
        )
        .unwrap();
        let (base, _rx) = crate::test_helpers::spawn_seq(vec![http_response(
            "200 OK",
            &format!(r#"[{{"id":"{PROJECT}","name":"visdom"}}]"#),
        )]);
        let mut _guard = crate::test_helpers::EnvVarGuard::new();
        _guard.set("XDG_CONFIG_HOME", dir);
        _guard.set("TRACEVAULT_API_KEY", "tok");
        _guard.remove("TRACEVAULT_SERVER_URL");

        init_workspace(dir, "visdom", Some(&base)).await.unwrap();

        let cfg = crate::config::TracevaultConfig::load(dir).unwrap();
        assert_eq!(cfg.project_id.as_deref(), Some(PROJECT));
        assert_eq!(cfg.default_project, None);
        assert!(matches!(
            cfg.user_context,
            Some(crate::config::UserContext::Toggle(false))
        ));
    }

    /// An older install's workspace-mode block is replaced in place with the
    /// current text; content before and after it is kept, and a re-run is a
    /// no-op.
    #[test]
    fn append_workspace_md_upgrades_an_older_block_in_place() {
        let tmp = tempfile::tempdir().unwrap();
        let md = tmp.path().join("CLAUDE.md");
        for old in PREVIOUS_GLOBAL_CLAUDE_MD_BLOCKS {
            // User text right after the block, with no blank line between.
            fs::write(
                &md,
                format!("# Mine\nkeep me\n\n{old}## After\nalso keep\n"),
            )
            .unwrap();

            append_workspace_md(&md).unwrap();
            let got = fs::read_to_string(&md).unwrap();
            assert_eq!(
                got,
                format!("# Mine\nkeep me\n\n{GLOBAL_CLAUDE_MD_BLOCK}## After\nalso keep\n")
            );
            append_workspace_md(&md).unwrap();
            assert_eq!(fs::read_to_string(&md).unwrap(), got);
        }

        // A block the user edited is never touched.
        let edited = "x\n\n<!-- tracevault:workspace-mode -->\n## T\nmy own words\n";
        fs::write(&md, edited).unwrap();
        append_workspace_md(&md).unwrap();
        assert_eq!(fs::read_to_string(&md).unwrap(), edited);
    }

    /// `--server-url` naming another instance than the credential's never
    /// gets that credential: `init --workspace` refuses before any request.
    #[tokio::test]
    async fn init_workspace_refuses_a_server_url_the_credential_is_not_for() {
        let _env_lock = crate::test_helpers::lock_env_mutation().await;
        let tmp = tempfile::tempdir().unwrap();
        let (base, rx) = crate::test_helpers::spawn_seq(vec![http_response("200 OK", "[]")]);
        fs::create_dir_all(tmp.path().join(".visdom")).unwrap();
        fs::write(
            tmp.path().join(".visdom/tracing.toml"),
            "server_url = \"http://other.example.invalid\"\napi_key = \"tvk_x\"\n",
        )
        .unwrap();
        let mut _guard = crate::test_helpers::EnvVarGuard::new();
        _guard.set("XDG_CONFIG_HOME", tmp.path());
        _guard.remove("TRACEVAULT_API_KEY");
        _guard.remove("TRACEVAULT_SERVER_URL");

        let err = init_workspace(tmp.path(), "visdom", Some(&base))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not --server-url"), "{err}");
        assert_eq!(rx.try_iter().count(), 0, "no request may be sent");
    }

    #[tokio::test]
    async fn credential_url_mismatch_only_for_a_different_explicit_server() {
        let _env_lock = crate::test_helpers::lock_env_mutation().await;
        let mut _guard = crate::test_helpers::EnvVarGuard::new();
        _guard.remove("TRACEVAULT_API_KEY");
        assert!(credential_url_mismatch(Some("https://a/"), Some("https://a")).is_none());
        assert!(credential_url_mismatch(None, Some("https://b")).is_none());
        assert!(credential_url_mismatch(Some("https://a"), None).is_none());
        assert!(credential_url_mismatch(Some("https://a"), Some("https://b")).is_some());
        // An explicitly supplied key is paired with the explicit URL.
        _guard.set("TRACEVAULT_API_KEY", "tvk_for_b");
        assert!(credential_url_mismatch(Some("https://a"), Some("https://b")).is_none());
    }

    /// A login without a tracing server resolves no URL, and is still a
    /// credential that must not go to whatever `--server-url` names.
    #[tokio::test]
    async fn a_login_without_tracing_is_not_handed_to_an_explicit_server() {
        let _env_lock = crate::test_helpers::lock_env_mutation().await;
        let dir = tempfile::tempdir().unwrap();
        let mut guard = crate::test_helpers::EnvVarGuard::new();
        guard.set("XDG_CONFIG_HOME", dir.path());
        guard.remove("TRACEVAULT_API_KEY");
        guard.remove("TRACEVAULT_SERVER_URL");
        let creds_dir = dir.path().join("visdom");
        fs::create_dir_all(&creds_dir).unwrap();
        fs::write(
            creds_dir.join("credentials.json"),
            r#"{"control_plane_url":"https://cp.example.com","email":"","auth":{"issuer":"i","client_id":"c","refresh_token":"rt","access_token":"at","access_expires_at":9999999999}}"#,
        )
        .unwrap();
        let msg = credential_url_mismatch(None, Some("https://unrelated.example.com"))
            .expect("the login's token must not go to another server");
        assert!(msg.contains("https://cp.example.com"), "{msg}");
        assert!(credential_url_mismatch(None, None).is_none());
    }

    /// The ordinary `init` registers the repository at `--server-url`: a
    /// login without a tracing server is refused before anything is asked of
    /// that server or written here.
    #[tokio::test]
    async fn init_does_not_take_a_login_without_tracing_to_an_explicit_server() {
        let _env_lock = crate::test_helpers::lock_env_mutation().await;
        let tmp = tempfile::tempdir().unwrap();
        crate::test_helpers::init_git_repo(tmp.path());
        let (base, rx) = crate::test_helpers::spawn_seq(vec![http_response("200 OK", "[]")]);
        let mut guard = crate::test_helpers::EnvVarGuard::new();
        guard.set("XDG_CONFIG_HOME", tmp.path());
        guard.remove("TRACEVAULT_API_KEY");
        guard.remove("TRACEVAULT_SERVER_URL");
        let creds_dir = tmp.path().join("visdom");
        fs::create_dir_all(&creds_dir).unwrap();
        fs::write(
            creds_dir.join("credentials.json"),
            r#"{"control_plane_url":"https://cp.example.com","email":"","auth":{"issuer":"i","client_id":"c","refresh_token":"rt","access_token":"at","access_expires_at":9999999999}}"#,
        )
        .unwrap();

        let err = init_in_directory(
            tmp.path(),
            Some(&base),
            None,
            true,
            None,
            crate::agent::Agent::Codex,
        )
        .await
        .unwrap_err();

        assert!(err.to_string().contains("no AI Tracing"), "{err}");
        assert!(rx.try_recv().is_err(), "the server was asked something");
        assert!(!tmp.path().join(".codex/hooks.json").exists());

        // With no server named there is still no tracing to set up: nothing
        // is written that would look installed and record nothing.
        let err = init_in_directory(
            tmp.path(),
            None,
            None,
            true,
            None,
            crate::agent::Agent::Codex,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("no AI Tracing"), "{err}");
        assert!(!tmp.path().join(".codex/hooks.json").exists());
        assert!(!tmp.path().join(".visdom").exists());
    }

    /// `init --global` migrates the current directory's legacy
    /// `default_project` (VIS-1256: `init` in any mode).
    #[tokio::test]
    async fn migrate_cwd_config_migrates_the_dirs_config() {
        let _env_lock = crate::test_helpers::lock_env_mutation().await;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("umbrella");
        fs::create_dir_all(dir.join(".visdom")).unwrap();
        let (base, _rx) = crate::test_helpers::spawn_seq(vec![http_response(
            "200 OK",
            &format!(r#"[{{"id":"{PROJECT}","name":"visdom"}}]"#),
        )]);
        fs::write(
            dir.join(".visdom/tracing.toml"),
            format!("server_url = \"{base}\"\napi_key = \"tvk_x\"\ndefault_project = \"visdom\"\n"),
        )
        .unwrap();
        let mut _guard = crate::test_helpers::EnvVarGuard::new();
        _guard.set("XDG_CONFIG_HOME", tmp.path());
        _guard.remove("TRACEVAULT_API_KEY");
        _guard.remove("TRACEVAULT_SERVER_URL");

        migrate_cwd_config(&dir).await.unwrap();

        let cfg = crate::config::TracevaultConfig::load(&dir).unwrap();
        assert_eq!(cfg.project_id.as_deref(), Some(PROJECT));
        assert_eq!(cfg.default_project, None);
    }

    /// Unknown and ambiguous names fail with nothing written.
    #[tokio::test]
    async fn init_workspace_unknown_or_ambiguous_name_writes_nothing() {
        let _env_lock = crate::test_helpers::lock_env_mutation().await;
        for name in ["nope", "dup"] {
            let tmp = tempfile::tempdir().unwrap();
            let (base, _rx) = crate::test_helpers::spawn_seq(vec![http_response(
                "200 OK",
                r#"[{"id":"00000000-0000-4000-8000-000000000001","name":"dup"},{"id":"00000000-0000-4000-8000-000000000002","name":"dup"}]"#,
            )]);
            let mut _guard = crate::test_helpers::EnvVarGuard::new();
            _guard.set("XDG_CONFIG_HOME", tmp.path());
            _guard.set("TRACEVAULT_API_KEY", "tok");
            _guard.remove("TRACEVAULT_SERVER_URL");

            let err = init_workspace(tmp.path(), name, Some(&base))
                .await
                .unwrap_err();
            assert!(err.to_string().contains(&format!("'{name}'")), "{err}");
            assert!(!tmp.path().join(".visdom").exists(), "{name}");
        }
    }

    /// Inside a git repo, only its root may be bound: the hook reads the
    /// repo root's config, so a binding in a sub-directory would be dead.
    #[tokio::test]
    async fn init_workspace_refuses_a_git_subdirectory() {
        let _env_lock = crate::test_helpers::lock_env_mutation().await;
        let tmp = tempfile::tempdir().unwrap();
        crate::test_helpers::init_git_repo(tmp.path());
        let sub = tmp.path().join("pkg");
        fs::create_dir_all(&sub).unwrap();
        let mut _guard = crate::test_helpers::EnvVarGuard::new();
        _guard.set("XDG_CONFIG_HOME", tmp.path());
        _guard.set("TRACEVAULT_API_KEY", "tok");
        _guard.remove("TRACEVAULT_SERVER_URL");

        let err = init_workspace(&sub, "visdom", Some("http://127.0.0.1:9"))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("inside the git repo"), "{err}");
        assert!(!sub.join(".visdom").exists());
    }

    /// A re-run that cannot reach the server keeps the bound `repo_id`: it is
    /// never dropped, not even until registration would re-add it.
    #[tokio::test]
    async fn init_rerun_keeps_repo_id_when_the_server_check_fails() {
        let _env_lock = crate::test_helpers::lock_env_mutation().await;
        let tmp = tempfile::tempdir().unwrap();
        crate::test_helpers::init_git_repo(tmp.path());
        add_origin_remote(tmp.path(), "git@github.com:org/repo.git");
        fs::create_dir_all(tmp.path().join(".visdom")).unwrap();
        fs::write(
            tmp.path().join(".visdom/tracing.toml"),
            format!("repo_id = \"{STRAY}\"\n"),
        )
        .unwrap();

        let (repo_id, requests) = init_against(
            tmp.path(),
            vec![http_response("500 Internal Server Error", "{}")],
        )
        .await;

        assert_eq!(repo_id.as_deref(), Some(STRAY));
        assert!(!registered(&requests));
    }

    /// Several records, nothing says which: no guess, no new record.
    #[tokio::test]
    async fn init_registers_nothing_when_the_codebase_is_ambiguous() {
        let _env_lock = crate::test_helpers::lock_env_mutation().await;
        let tmp = tempfile::tempdir().unwrap();
        crate::test_helpers::init_git_repo(tmp.path());
        add_origin_remote(tmp.path(), "git@github.com:org/repo.git");

        let (repo_id, requests) = init_against(
            tmp.path(),
            vec![
                resolve_remote_ok(),
                remote_detail(&[(CANONICAL, "tracevault"), (STRAY, "tracing-old")]),
            ],
        )
        .await;

        assert_eq!(repo_id, None);
        assert!(!registered(&requests));
    }

    /// A known codebase with no live repo (e.g. its last one was tombstoned)
    /// still registers.
    #[tokio::test]
    async fn init_registers_for_a_codebase_without_live_repos() {
        let _env_lock = crate::test_helpers::lock_env_mutation().await;
        let tmp = tempfile::tempdir().unwrap();
        crate::test_helpers::init_git_repo(tmp.path());
        add_origin_remote(tmp.path(), "git@github.com:org/repo.git");

        let (repo_id, requests) = init_against(
            tmp.path(),
            vec![
                resolve_remote_ok(),
                remote_detail(&[]),
                http_response("201 Created", &format!(r#"{{"repo_id":"{CANONICAL}"}}"#)),
            ],
        )
        .await;

        assert_eq!(repo_id.as_deref(), Some(CANONICAL));
        assert!(registered(&requests));
    }

    /// If the server cannot say what it has, init does not register blind.
    #[tokio::test]
    async fn init_does_not_register_when_the_remote_check_fails() {
        let _env_lock = crate::test_helpers::lock_env_mutation().await;
        let tmp = tempfile::tempdir().unwrap();
        crate::test_helpers::init_git_repo(tmp.path());
        add_origin_remote(tmp.path(), "git@github.com:org/repo.git");

        let (repo_id, requests) = init_against(
            tmp.path(),
            vec![http_response("500 Internal Server Error", "{}")],
        )
        .await;

        assert_eq!(repo_id, None);
        assert!(!registered(&requests));
    }

    /// Every command of ours in a settings value.
    fn our_commands(settings: &serde_json::Value) -> Vec<String> {
        hooks_in(&settings["hooks"])
            .filter(|hook| is_tracevault_hook(hook))
            .filter_map(hook_command)
            .map(String::from)
            .collect()
    }

    #[test]
    fn hooks_are_spelled_for_the_binary_that_installs_them() {
        let visdom = hooks_spelled(&tracevault_hooks(), true);
        let commands: Vec<_> = hooks_in(&visdom).filter_map(hook_command).collect();
        assert!(!commands.is_empty());
        assert!(
            commands.iter().all(|c| c.starts_with("visdom trace ")),
            "{commands:?}"
        );
        assert!(commands.contains(&"visdom trace stream --event stop"));
        assert_eq!(
            hooks_spelled(&tracevault_hooks(), false),
            tracevault_hooks()
        );
    }

    /// This test process is the `tracevault` binary's library: hooks that
    /// already call `visdom` must stay that way through a merge (an automatic
    /// refresh started by a `tracevault` hook, a `tracevault init` re-run),
    /// and a user's own hook is still nobody's business.
    #[test]
    fn merge_hooks_keeps_hooks_that_already_call_visdom() {
        let mut settings = serde_json::json!({"hooks": {
            "Stop": [{"matcher": "", "hooks": [
                {"type": "command", "command": "visdom trace stream --event stop"},
                {"type": "command", "command": "my-own-hook"}]}],
        }});
        merge_hooks(
            &mut settings,
            &tracevault_hooks(),
            Path::new("settings.json"),
        )
        .unwrap();

        let commands = our_commands(&settings);
        assert!(commands.len() > 1, "{commands:?}");
        assert!(
            commands.iter().all(|c| c.starts_with("visdom trace ")),
            "{commands:?}"
        );
        let all: Vec<_> = hooks_in(&settings["hooks"])
            .filter_map(hook_command)
            .collect();
        assert!(all.contains(&"my-own-hook"), "{all:?}");
        // And it is stable.
        let once = settings.clone();
        merge_hooks(
            &mut settings,
            &tracevault_hooks(),
            Path::new("settings.json"),
        )
        .unwrap();
        assert_eq!(settings, once);
    }

    #[test]
    fn a_git_hook_block_is_respelled_for_visdom_and_the_rest_left_alone() {
        let hook = "#!/bin/sh\ntracevault check # the user's own line\n\n\
                    # tracevault:enforce\n\
                    tracevault_prepush_stdin=$(cat)\n\
                    tracevault sync 2>/dev/null || true\n\
                    printf '%s' \"$tracevault_prepush_stdin\" | tracevault check || { echo \"tracevault: policy check failed\"; exit 1; }\n\
                    \ntracevault sync # also the user's\n";
        let respelled = git_hook_block_for_visdom(hook, PRE_PUSH_MARKER).unwrap();
        assert_eq!(
            respelled,
            "#!/bin/sh\ntracevault check # the user's own line\n\n\
             # visdom:enforce\n\
             visdom_prepush_stdin=$(cat)\n\
             visdom trace sync 2>/dev/null || true\n\
             printf '%s' \"$visdom_prepush_stdin\" | visdom trace check || { echo \"visdom: policy check failed\"; exit 1; }\n\
             \ntracevault sync # also the user's\n"
        );
        // Nothing left to change.
        assert_eq!(git_hook_block_for_visdom(&respelled, PRE_PUSH_MARKER), None);
        assert_eq!(
            git_hook_block_for_visdom(
                "#!/bin/sh\n# tracevault:post-commit\ntracevault commit-push 2>/dev/null &\n",
                POST_COMMIT_MARKER
            )
            .as_deref(),
            Some("#!/bin/sh\n# visdom:post-commit\nvisdom trace commit-push 2>/dev/null &\n")
        );
    }

    #[test]
    fn every_plugin_can_be_written_to_run_visdom() {
        for source in [AMP_PLUGIN_INDEX, OPENCODE_PLUGIN_INDEX, GSD_EXT_INDEX_TS] {
            assert_eq!(plugin_source(source, false), source);
            let visdom = plugin_source(source, true);
            assert_ne!(visdom, source);
            assert!(
                PLUGIN_CLI_LINES
                    .iter()
                    .any(|(_, line)| visdom.contains(line)),
                "the plugin has no CLI line to rewrite"
            );
            // The command is named in that one line only.
            assert!(
                !visdom.contains("spawn(\"tracevault\"") && !visdom.contains("spawn('tracevault'")
            );
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.ts");
        fs::write(&path, plugin_source(AMP_PLUGIN_INDEX, true)).unwrap();
        // Written again by the `tracevault` library, it still runs `visdom`.
        write_plugin(&path, AMP_PLUGIN_INDEX).unwrap();
        assert!(plugin_runs_visdom(&path));
    }

    #[test]
    fn the_workspace_block_keeps_naming_visdom_once_it_does() {
        let visdom_block = workspace_block(GLOBAL_CLAUDE_MD_BLOCK, true);
        assert!(visdom_block.contains("`visdom trace repo switch <path>`"));
        assert!(!visdom_block.contains("`tracevault "));
        let content = format!("# Mine\n\n{visdom_block}\nmore\n");
        assert_eq!(replace_managed_block(&content), content);
        // An earlier text of the block that names `visdom` is brought up to
        // date without going back to `tracevault`.
        let old = workspace_block(PREVIOUS_GLOBAL_CLAUDE_MD_BLOCKS[0], true);
        assert_eq!(
            replace_managed_block(&format!("# Mine\n\n{old}")),
            format!("# Mine\n\n{visdom_block}")
        );
    }

    #[test]
    fn a_users_own_tracing_command_in_a_hook_is_not_ours() {
        let own = |command: &str| serde_json::json!({"type": "command", "command": command});
        assert!(is_tracevault_hook(&own("visdom trace stream --event stop")));
        assert!(is_tracevault_hook(&own("tracevault session-start")));
        assert!(!is_tracevault_hook(&own("visdom trace flush")));
        assert!(!is_tracevault_hook(&own("tracevault streamer")));
        assert!(!is_tracevault_hook(&own("visdom doctor")));

        let mut settings = serde_json::json!({"hooks": {
            "PreCompact": [{"matcher": "", "hooks": [own("visdom trace flush")]}],
            "Stop": [{"matcher": "", "hooks": [own("tracevault flush"), own("tracevault stream --event stop")]}],
        }});
        merge_hooks(
            &mut settings,
            &tracevault_hooks(),
            Path::new("settings.json"),
        )
        .unwrap();

        let all: Vec<_> = hooks_in(&settings["hooks"])
            .filter_map(hook_command)
            .collect();
        assert!(all.contains(&"visdom trace flush"), "{all:?}");
        assert!(all.contains(&"tracevault flush"), "{all:?}");
        // Their `visdom trace flush` does not make ours call `visdom`.
        assert!(all.contains(&"tracevault stream --event stop"), "{all:?}");
        // And respelling for `visdom` leaves their commands as they wrote them.
        let respelled = hooks_spelled(&settings["hooks"], true);
        let all: Vec<_> = hooks_in(&respelled).filter_map(hook_command).collect();
        assert!(all.contains(&"tracevault flush"), "{all:?}");
        assert!(all.contains(&"visdom trace stream --event stop"), "{all:?}");
    }

    #[test]
    fn a_users_line_right_after_a_git_hook_block_is_left_alone() {
        let hook = "#!/bin/sh\n# tracevault:post-commit\ntracevault commit-push 2>/dev/null &\n\
                    custom-tracevault check\ntracevault check-something\ntracevault sync\n";
        assert_eq!(
            git_hook_block_for_visdom(hook, POST_COMMIT_MARKER).as_deref(),
            Some(
                "#!/bin/sh\n# visdom:post-commit\nvisdom trace commit-push 2>/dev/null &\n\
                 custom-tracevault check\ntracevault check-something\ntracevault sync\n"
            )
        );
    }

    #[test]
    fn the_gsd_extension_is_named_after_the_directory_it_is_installed_in() {
        let visdom = Path::new("/cfg/visdom/gsd-extension");
        let earlier = Path::new("/cfg/tracevault/gsd-extension");
        assert!(gsd_extension_file(GSD_EXT_MANIFEST_JSON, visdom).contains("\"id\": \"visdom\""));
        assert!(gsd_extension_file(GSD_EXT_PACKAGE_JSON, visdom).contains("\"name\": \"visdom\""));
        assert_eq!(
            gsd_extension_file(GSD_EXT_MANIFEST_JSON, earlier),
            GSD_EXT_MANIFEST_JSON
        );
        assert_eq!(
            gsd_extension_file(GSD_EXT_PACKAGE_JSON, earlier),
            GSD_EXT_PACKAGE_JSON
        );
    }

    #[test]
    fn markers_are_recognised_under_either_spelling() {
        assert_eq!(marker_for_visdom(PRE_PUSH_MARKER), "# visdom:enforce");
        assert!(has_marker(
            "#!/bin/sh\n# visdom:post-commit\n",
            POST_COMMIT_MARKER
        ));
        assert!(has_marker(
            "#!/bin/sh\n# tracevault:post-commit\n",
            POST_COMMIT_MARKER
        ));
        assert!(!has_marker(
            "#!/bin/sh\n# visdom:enforce\n",
            POST_COMMIT_MARKER
        ));
        // The block before the product was called Visdom is brought up to
        // date, keeping the binary it names.
        let old = PREVIOUS_GLOBAL_CLAUDE_MD_BLOCKS.last().unwrap();
        assert!(old.contains("## TraceVault (workspace mode)"));
        assert_eq!(replace_managed_block(old), GLOBAL_CLAUDE_MD_BLOCK);
        let old_visdom = old.replace("`tracevault ", "`visdom trace ");
        let now = replace_managed_block(&old_visdom);
        assert!(
            now.starts_with("<!-- visdom:workspace-mode -->\n## Visdom (workspace mode)"),
            "{now}"
        );
        assert!(!now.contains("tracevault"), "{now}");
    }
}
