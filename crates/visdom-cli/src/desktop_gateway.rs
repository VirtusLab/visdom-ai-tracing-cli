//! The Claude Desktop app on the AI Gateway.
//!
//! The app reaches a gateway one way only: its third-party inference
//! configuration, which is one for the whole app, read when the app starts,
//! and has no claude.ai sign-in. `visdom` writes that configuration as a file
//! the developer imports in the app, with `visdom gateway-key` as the app's
//! credential helper, so no key is ever in a file. It also reads what the app
//! has applied, to say whether the app is on this gateway. It never writes
//! the app's own files.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use crate::surface::Platform;

/// The file `visdom` generates, in its private state directory.
pub const CONFIG_FILE: &str = "claude-desktop-gateway.json";

/// How long the app keeps a key the helper gave it, in seconds: what the
/// terminal gives Claude Code for its key helper. The helper answers from
/// visdom's key store, so a key replaced elsewhere is picked up within it.
pub const HELPER_TTL_SECS: u64 = 300;

/// The helper's first argument.
const HELPER_COMMAND: &str = "gateway-key";

/// What the app must be set to for this session's gateway and project.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Wanted {
    /// The LLM gateway the agent calls, as the gateway plan has it.
    pub llm_url: String,
    /// The gateway console, which issues the personal key.
    pub console_url: String,
    pub project_id: String,
    pub project_slug: String,
    /// The `visdom` the app runs as its helper: an absolute path.
    pub visdom: PathBuf,
    /// The aliases the key may call, the chosen one first.
    pub models: Vec<String>,
}

/// An address as it is compared and shown: no credentials, no trailing
/// slash, no trailing `/v1` (the app adds the API path itself), the scheme
/// and host in lower case. An address that is not one is only trimmed.
pub fn base_url(address: &str) -> String {
    let trimmed = address.trim();
    let Ok(mut url) = reqwest::Url::parse(trimmed) else {
        return trimmed.trim_end_matches('/').to_string();
    };
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_query(None);
    url.set_fragment(None);
    let mut text = url.to_string();
    loop {
        let before = text.len();
        while text.ends_with('/') {
            text.pop();
        }
        if text.ends_with("/v1") {
            text.truncate(text.len() - "/v1".len());
        }
        if text.len() == before {
            return text;
        }
    }
}

/// The arguments the app gives the helper.
pub fn helper_args(console_url: &str, project_id: &str) -> Vec<String> {
    [
        HELPER_COMMAND,
        "--console",
        console_url,
        "--project",
        project_id,
    ]
    .map(String::from)
    .to_vec()
}

/// The aliases in the gateway's order, the chosen one first when the key may
/// call it.
pub fn models_in_order(chosen: Option<&str>, available: &[String]) -> Vec<String> {
    let first = chosen.filter(|c| available.iter().any(|a| a == c));
    first
        .into_iter()
        .map(String::from)
        .chain(
            available
                .iter()
                .filter(|a| Some(a.as_str()) != first)
                .cloned(),
        )
        .collect()
}

/// The app does not take an empty helper argument, or one with a quote, a
/// percent sign or a control character.
fn helper_argument(what: &str, value: &str) -> Result<(), String> {
    if value.is_empty() {
        return Err(format!(
            "the {what} is empty: Claude Desktop does not take an empty key-helper argument"
        ));
    }
    if value
        .chars()
        .any(|c| c == '"' || c == '%' || c.is_control())
    {
        return Err(format!(
            "the {what} `{}` holds a character Claude Desktop does not take in a key-helper \
             argument (a quote, a percent sign or a control character)",
            value.escape_debug()
        ));
    }
    Ok(())
}

/// The app's gateway configuration for `wanted`, as the documented flat JSON
/// object. It holds no key, no headers (they would describe one session, and
/// this is one for the whole app) and no deployment mode (the developer keeps
/// the choice at the sign-in screen, which is also the way back).
pub fn config_json(wanted: &Wanted, platform: &Platform) -> Result<Value, String> {
    if !wanted.visdom.is_absolute() {
        return Err(format!(
            "the path of visdom is not absolute ({}): Claude Desktop needs the key helper's full \
             path",
            wanted.visdom.display()
        ));
    }
    let helper = wanted.visdom.to_string_lossy().into_owned();
    let args = helper_args(&wanted.console_url, &wanted.project_id);
    helper_argument("AI Gateway console address", &wanted.console_url)?;
    helper_argument("AI Gateway project id", &wanted.project_id)?;
    let mut config = Map::new();
    config.insert("inferenceProvider".into(), json!("gateway"));
    config.insert(
        "inferenceGatewayBaseUrl".into(),
        json!(base_url(&wanted.llm_url)),
    );
    config.insert("inferenceCredentialHelper".into(), json!(helper));
    if *platform == Platform::WindowsX64 {
        config.insert("inferenceCredentialHelperWindows".into(), json!(helper));
    }
    config.insert("inferenceCredentialHelperArgs".into(), json!(args));
    config.insert(
        "inferenceCredentialHelperTtlSec".into(),
        json!(HELPER_TTL_SECS),
    );
    // Without a list the app asks the gateway for its models.
    if !wanted.models.is_empty() {
        config.insert("inferenceModels".into(), json!(wanted.models));
    }
    Ok(Value::Object(config))
}

/// The `visdom` to name as the helper: the one a shell finds on `path` when
/// that is this program (a package manager's link survives an upgrade, the
/// versioned file behind it does not), else the running executable.
pub fn helper_path(exe: &Path, path: Option<&OsStr>) -> PathBuf {
    let same = |found: &Path| match (found.canonicalize(), exe.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    };
    crate::desktop::find_program("visdom", path)
        .filter(|found| found.is_absolute() && same(found))
        .unwrap_or_else(|| exe.to_path_buf())
}

/// Write the configuration to `dir` as [`CONFIG_FILE`], readable by the user
/// only, replacing the one before. Written whole beside the file and moved
/// over it.
pub fn write_config(dir: &Path, config: &Value) -> std::io::Result<PathBuf> {
    use std::io::Write;
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)?;
    let path = dir.join(CONFIG_FILE);
    let tmp = dir.join(format!("{CONFIG_FILE}.{}.tmp", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut text = serde_json::to_string_pretty(config).map_err(std::io::Error::other)?;
    text.push('\n');
    options
        .open(&tmp)
        .and_then(|mut file| file.write_all(text.as_bytes()))
        .and_then(|()| std::fs::rename(&tmp, &path))
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&tmp);
        })?;
    Ok(path)
}

/// Remove the generated file. `Ok(false)`: there was none.
pub fn remove_config(dir: &Path) -> std::io::Result<bool> {
    match std::fs::remove_file(dir.join(CONFIG_FILE)) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// What the developer does in the app with the generated file.
pub fn import_steps(file: &Path) -> String {
    format!(
        "  1. In Claude Desktop: Help → Troubleshooting → Enable Developer Mode\n  \
         2. Developer → Configure Third-Party Inference… → Import configuration… → {}\n  \
         3. Apply Changes, then Relaunch now\n\
         After that the whole app uses the AI Gateway, in every folder: no claude.ai sign-in, \
         and the project pays.",
        file.display()
    )
}

/// How the developer takes the app back to the claude.ai sign-in.
pub fn reset_steps() -> String {
    "  1. In Claude Desktop: Developer → Configure Third-Party Inference… → delete the \
     configuration, Apply Changes, Relaunch now\n  \
     2. On the sign-in screen choose the Anthropic sign-in (claude.ai)\n\
     Sessions and settings in ~/.claude are shared by both and are not touched."
        .to_string()
}

/// Who set the app's configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    /// The organisation (a managed preference, a policy key, `/etc`).
    Managed,
    /// The developer, in the app.
    Local,
}

impl Origin {
    pub fn name(self) -> &'static str {
        match self {
            Origin::Managed => "managed",
            Origin::Local => "local",
        }
    }
}

/// The organisation's configuration, as far as it was looked for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Managed {
    /// A JSON file that may be there (Linux).
    File(PathBuf),
    /// What the platform's own tool gave, as JSON text (macOS, Windows):
    /// `Ok(None)` when there is none, `Err` when the tool could not say.
    Json(Result<Option<String>, String>),
    None,
}

/// Where the app's configuration may be.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sources {
    pub managed: Managed,
    /// The app's own store of third-party configurations
    /// (`<app data>/Claude-3p/configLibrary`).
    pub config_library: Option<PathBuf>,
}

/// The app's data directory in third-party mode.
const APP_DATA: &str = "Claude-3p";
const LIBRARY: &str = "configLibrary";
const LIBRARY_META: &str = "_meta.json";
const LINUX_MANAGED: &str = "/etc/claude-desktop/managed-settings.json";
const MACOS_DOMAIN: &str = "com.anthropic.claudefordesktop";

/// Names a file to read as the managed configuration instead of the
/// platform's own place (tests; an administrator trying a file out).
pub const MANAGED_ENV: &str = "VISDOM_CLAUDE_DESKTOP_MANAGED";

/// Where to look on this machine. On macOS and Windows the managed
/// configuration is asked of the platform's own tool here.
pub fn sources(platform: &Platform, home: &Path, env: &dyn Fn(&str) -> Option<String>) -> Sources {
    match env(MANAGED_ENV).filter(|file| !file.trim().is_empty()) {
        Some(file) => Sources {
            managed: Managed::File(PathBuf::from(file)),
            // Not asked of the platform's tool: the file stands in for it.
            ..sources_of(&Platform::Other(String::new()), home, env)
        }
        .with_library_of(platform, home, env),
        None => sources_of(platform, home, env),
    }
}

impl Sources {
    fn with_library_of(
        mut self,
        platform: &Platform,
        home: &Path,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Sources {
        self.config_library = library_dir(platform, home, env);
        self
    }
}

/// The app's own store of third-party configurations on `platform`.
fn library_dir(
    platform: &Platform,
    home: &Path,
    env: &dyn Fn(&str) -> Option<String>,
) -> Option<PathBuf> {
    let set = |name: &str| {
        env(name)
            .filter(|v| !v.trim().is_empty())
            .map(PathBuf::from)
    };
    let data = match platform {
        Platform::Linux => set("XDG_CONFIG_HOME").unwrap_or_else(|| home.join(".config")),
        Platform::MacOs => home.join("Library/Application Support"),
        Platform::WindowsX64 => set("APPDATA")?,
        Platform::Other(_) => return None,
    };
    Some(data.join(APP_DATA).join(LIBRARY))
}

fn sources_of(platform: &Platform, home: &Path, env: &dyn Fn(&str) -> Option<String>) -> Sources {
    Sources {
        managed: match platform {
            Platform::Linux => Managed::File(PathBuf::from(LINUX_MANAGED)),
            Platform::MacOs => Managed::Json(macos_managed(env("USER").as_deref())),
            Platform::WindowsX64 => Managed::Json(windows_managed()),
            Platform::Other(_) => Managed::None,
        },
        config_library: library_dir(platform, home, env),
    }
}

/// Several levels of a managed configuration as the one the app sees, as
/// JSON text: a setting has the value of the first level that names it.
/// `None` when no level sets anything. A level that sets other things must
/// not hide the provider another level sets.
fn merged(levels: impl IntoIterator<Item = Map<String, Value>>) -> Option<String> {
    let mut all = Map::new();
    for level in levels {
        for (name, value) in level {
            all.entry(name).or_insert(value);
        }
    }
    (!all.is_empty()).then(|| Value::Object(all).to_string())
}

/// The managed preferences of the app on macOS, converted to JSON by
/// `plutil`: the user's, then the machine's, a setting of the user's level
/// winning.
fn macos_managed(user: Option<&str>) -> Result<Option<String>, String> {
    let root = Path::new("/Library/Managed Preferences");
    let file = format!("{MACOS_DOMAIN}.plist");
    let candidates = user
        .map(|user| root.join(user).join(&file))
        .into_iter()
        .chain([root.join(&file)]);
    let mut levels = Vec::new();
    for plist in candidates {
        if !plist.is_file() {
            continue;
        }
        let output = std::process::Command::new("plutil")
            .args(["-convert", "json", "-o", "-"])
            .arg(&plist)
            .output()
            .map_err(|e| format!("plutil could not be run on {}: {e}", plist.display()))?;
        if !output.status.success() {
            return Err(format!("plutil could not read {}", plist.display()));
        }
        match serde_json::from_slice::<Value>(&output.stdout) {
            Ok(Value::Object(level)) => levels.push(level),
            _ => {
                return Err(format!(
                    "{} is not a dictionary of settings",
                    plist.display()
                ))
            }
        }
    }
    Ok(merged(levels))
}

/// The policy keys of the app on Windows, as a JSON object of their string
/// values: the machine's, then the user's, a value of the machine's winning.
fn windows_managed() -> Result<Option<String>, String> {
    let query = |key: &str| -> Result<String, String> {
        let output = std::process::Command::new("reg")
            .args(["query", key])
            .output()
            .map_err(|e| format!("reg could not be run: {e}"))?;
        if output.status.success() {
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        } else {
            Err(format!("the registry key {key} cannot be read"))
        }
    };
    let mut levels = Vec::new();
    for hive in ["HKLM", "HKCU"] {
        // `reg` fails the same way for a key that is not there and for one
        // that may not be read, and says which only in the system's
        // language. So the parent is listed: a policy key that is not among
        // its subkeys is absent; anything else that fails is "cannot tell".
        // The same holds for the parent itself, which a hive need not have.
        let software = format!(r"{hive}\SOFTWARE");
        if !lists_subkey(&query(&software)?, "Policies", 2) {
            continue;
        }
        let parent = format!(r"{software}\Policies");
        if !has_subkey(&query(&parent)?, "Claude") {
            continue;
        }
        levels.push(registry_values(&query(&format!(r"{parent}\Claude"))?));
    }
    Ok(merged(levels))
}

/// Whether a `reg query` listing of a key names `name` among its subkeys
/// (lines that are a full key path).
fn has_subkey(listing: &str, name: &str) -> bool {
    lists_subkey(listing, name, 3)
}

/// [`has_subkey`] for a key `depth` levels below its hive: the listing's
/// own first line, which names the key that was asked for, is not a subkey.
fn lists_subkey(listing: &str, name: &str, depth: usize) -> bool {
    listing.lines().map(str::trim).any(|line| {
        line.starts_with("HKEY_")
            && line
                .rsplit('\\')
                .next()
                .is_some_and(|last| last.eq_ignore_ascii_case(name))
            && line.matches('\\').count() >= depth
    })
}

/// The values `reg query` lists (`    name    REG_SZ    value`). A value
/// that is itself JSON (a list of arguments) is read as such.
fn registry_values(listing: &str) -> Map<String, Value> {
    let mut values = Map::new();
    for line in listing.lines().filter(|l| l.starts_with("    ")) {
        let mut parts = line.trim().splitn(3, "    ");
        let (Some(name), Some(kind), Some(value)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        if !kind.trim().starts_with("REG_") {
            continue;
        }
        let value = value.trim();
        let parsed = serde_json::from_str::<Value>(value)
            .ok()
            .filter(|v| v.is_array() || v.is_object());
        values.insert(
            name.trim().to_string(),
            parsed.unwrap_or_else(|| json!(value)),
        );
    }
    values
}

/// The configuration the app has applied.
#[derive(Clone, PartialEq, Eq)]
pub enum Applied {
    None,
    /// Something is there and `visdom` cannot read it: why, naming the file.
    Unreadable(String),
    Config {
        origin: Origin,
        json: Value,
    },
}

// A configuration may hold a static key: it is never printed.
impl std::fmt::Debug for Applied {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Applied::None => f.write_str("None"),
            Applied::Unreadable(why) => write!(f, "Unreadable({why:?})"),
            Applied::Config { origin, .. } => write!(f, "Config({origin:?}, ..)"),
        }
    }
}

const PROVIDER_KEY: &str = "inferenceProvider";

/// A JSON object that sets an inference provider.
fn as_config(text: &str) -> Result<Option<Value>, String> {
    let value: Value = serde_json::from_str(text).map_err(|e| format!("it is not JSON ({e})"))?;
    match &value {
        Value::Object(object) if object.contains_key(PROVIDER_KEY) => Ok(Some(value)),
        Value::Object(_) => Ok(None),
        _ => Err("it is not a JSON object".to_string()),
    }
}

/// The keys under which `_meta.json` may name the applied configuration. The
/// layout of the app's store is not documented: anything else is "cannot
/// tell".
const APPLIED_ID_KEYS: [&str; 6] = [
    "appliedId",
    "appliedConfigId",
    "applied",
    "activeId",
    "activeConfigId",
    "active",
];

fn local(library: &Path) -> Applied {
    let entries = match std::fs::read_dir(library) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Applied::None,
        Err(e) => return Applied::Unreadable(format!("{} cannot be read: {e}", library.display())),
    };
    let configs: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|path| {
            path.extension() == Some(OsStr::new("json"))
                && path.file_name() != Some(OsStr::new(LIBRARY_META))
        })
        .collect();
    let meta_path = library.join(LIBRARY_META);
    let meta = match std::fs::read_to_string(&meta_path) {
        Ok(text) => match serde_json::from_str::<Value>(&text) {
            Ok(meta) => Some(meta),
            Err(e) => {
                return Applied::Unreadable(format!(
                    "{} cannot be read: it is not JSON ({e})",
                    meta_path.display()
                ))
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            return Applied::Unreadable(format!("{} cannot be read: {e}", meta_path.display()))
        }
    };
    let named = meta.as_ref().and_then(|meta| {
        APPLIED_ID_KEYS
            .iter()
            .find_map(|key| meta.get(key).and_then(Value::as_str))
            .map(|id| library.join(format!("{id}.json")))
    });
    let file = match (named, meta.is_some(), configs.as_slice()) {
        (Some(file), _, _) => file,
        // Nothing was ever saved there.
        (None, false, []) => return Applied::None,
        // Something is there, and nothing visdom knows says which
        // configuration is applied, or whether one is: a configuration can
        // be saved in the app without being applied.
        (None, _, _) => {
            return Applied::Unreadable(format!(
                "{} does not say, in a way visdom knows, which configuration is applied (if any)",
                meta_path.display()
            ))
        }
    };
    let unreadable =
        |why: String| Applied::Unreadable(format!("{} cannot be read: {why}", file.display()));
    match std::fs::read_to_string(&file) {
        Ok(text) => match as_config(&text) {
            Ok(Some(json)) => Applied::Config {
                origin: Origin::Local,
                json,
            },
            Ok(None) => unreadable(format!("it has no `{PROVIDER_KEY}`")),
            Err(why) => unreadable(why),
        },
        Err(e) => unreadable(e.to_string()),
    }
}

/// What the app has applied: the organisation's configuration when it sets a
/// provider, else the developer's own. A managed configuration that cannot
/// be read may be overriding whatever the developer applied: then nothing is
/// known, whatever the local store says.
pub fn applied(sources: &Sources) -> Applied {
    let managed: Result<Option<Value>, String> = match &sources.managed {
        Managed::None => Ok(None),
        Managed::File(path) => match std::fs::read_to_string(path) {
            Ok(text) => {
                as_config(&text).map_err(|why| format!("{} cannot be read: {why}", path.display()))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("{} cannot be read: {e}", path.display())),
        },
        Managed::Json(Ok(None)) => Ok(None),
        Managed::Json(Ok(Some(text))) => as_config(text)
            .map_err(|why| format!("the managed configuration cannot be read: {why}")),
        Managed::Json(Err(why)) => Err(why.clone()),
    };
    if let Ok(Some(json)) = managed {
        return Applied::Config {
            origin: Origin::Managed,
            json,
        };
    }
    if let Err(why) = managed {
        return Applied::Unreadable(why);
    }
    sources
        .config_library
        .as_deref()
        .map_or(Applied::None, local)
}

/// The helper an applied configuration names, with its arguments, when it is
/// a `visdom` asked for a gateway key: what the app runs for its key, which
/// may be another program file and another project than this session's.
/// Nobody else's helper is ever returned (or run).
pub fn applied_helper(applied: &Applied, platform: &Platform) -> Option<(PathBuf, Vec<String>)> {
    let Applied::Config { json, .. } = applied else {
        return None;
    };
    let helper = effective_helper(json, platform)?;
    let args: Vec<String> = json
        .get("inferenceCredentialHelperArgs")?
        .as_array()?
        .iter()
        .map(|arg| arg.as_str().map(String::from))
        .collect::<Option<_>>()?;
    // Options of `visdom` itself may stand before the command
    // (`visdom --billing project gateway-key …`): it is still this helper.
    (is_visdom(helper) && args.iter().any(|arg| arg == HELPER_COMMAND))
        .then(|| (PathBuf::from(helper), args))
}

/// The applied configuration, measured against what this session wants.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum State {
    /// This gateway, visdom's helper, this project.
    Matches(Origin),
    /// This gateway, visdom's helper, another project (its id).
    OtherProject {
        origin: Origin,
        project_id: String,
    },
    /// This gateway, with a static key or somebody else's helper: whose key
    /// and which project `visdom` cannot know.
    OtherCredential(Origin),
    /// This gateway, with no key and no key helper at all: the app has
    /// nothing to show the gateway.
    NoCredential(Origin),
    /// Another provider or address: what it names.
    OtherEndpoint {
        origin: Origin,
        names: String,
    },
    NotApplied,
    CannotTell(String),
}

impl State {
    /// Whether the app's model calls go to this gateway, as far as the
    /// configuration says.
    pub fn on_this_gateway(&self) -> bool {
        matches!(
            self,
            State::Matches(_) | State::OtherProject { .. } | State::OtherCredential(_)
        )
    }
}

/// Whether `helper` is a `visdom`, wherever it is installed.
fn is_visdom(helper: &str) -> bool {
    let name = helper.rsplit(['/', '\\']).next().unwrap_or(helper);
    let name = name.to_ascii_lowercase();
    name.strip_suffix(".exe").unwrap_or(&name) == "visdom"
}

pub fn judge(applied: &Applied, wanted: &Wanted, platform: &Platform) -> State {
    judge_for(
        applied,
        &wanted.llm_url,
        &wanted.console_url,
        &wanted.project_id,
        platform,
    )
}

/// The helper the app runs on `platform`: the Windows one there when it is
/// set, else the general one. The other platform's field says nothing, and
/// neither does a field left empty: it does not hide the general helper.
fn effective_helper<'a>(config: &'a Value, platform: &Platform) -> Option<&'a str> {
    let text = |key: &str| {
        config
            .get(key)
            .and_then(Value::as_str)
            .filter(|helper| !helper.trim().is_empty())
    };
    match platform {
        Platform::WindowsX64 => {
            text("inferenceCredentialHelperWindows").or_else(|| text("inferenceCredentialHelper"))
        }
        _ => text("inferenceCredentialHelper"),
    }
}

/// The static gateway key an applied configuration holds, when that is what
/// the app shows the gateway: it names no key helper. For asking the gateway
/// whether it takes the key; never printed or written.
pub fn static_key(applied: &Applied, platform: &Platform) -> Option<String> {
    let Applied::Config { json, .. } = applied else {
        return None;
    };
    if effective_helper(json, platform).is_some() {
        return None;
    }
    json.get("inferenceGatewayApiKey")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|key| !key.is_empty())
        .map(String::from)
}

/// Whether the app is in third-party inference mode, whatever the provider:
/// such an app has no claude.ai sign-in, which `claude --desktop` needs, so
/// it is opened by link.
pub fn third_party(applied: &Applied) -> bool {
    matches!(applied, Applied::Config { .. })
}

/// Whether the applied configuration has every setting of `generated` (what
/// `visdom desktop config` writes) with the same value: the helper's path
/// and the models too, which [`judge`] does not look at.
pub fn has_all_of(applied: &Applied, generated: &Value) -> bool {
    let (Applied::Config { json, .. }, Some(generated)) = (applied, generated.as_object()) else {
        return false;
    };
    generated
        .iter()
        .all(|(key, value)| json.get(key) == Some(value))
}

/// The gateway address an applied configuration names, whatever gateway it
/// is: for saying that the app is on one while the mode is hooks.
pub fn gateway_address(applied: &Applied) -> Option<String> {
    match applied {
        Applied::Config { json, .. }
            if json.get(PROVIDER_KEY).and_then(Value::as_str) == Some("gateway") =>
        {
            json.get("inferenceGatewayBaseUrl")
                .and_then(Value::as_str)
                .map(base_url)
        }
        _ => None,
    }
}

/// [`judge`] against a gateway and project named by their addresses and id.
pub fn judge_for(
    applied: &Applied,
    llm_url: &str,
    console_url: &str,
    project_id: &str,
    platform: &Platform,
) -> State {
    let (origin, config) = match applied {
        Applied::None => return State::NotApplied,
        Applied::Unreadable(why) => return State::CannotTell(why.clone()),
        Applied::Config { origin, json } => (*origin, json),
    };
    let text = |key: &str| config.get(key).and_then(Value::as_str);
    let provider = text(PROVIDER_KEY).unwrap_or_default();
    if provider != "gateway" {
        return State::OtherEndpoint {
            origin,
            names: format!("the provider `{provider}`"),
        };
    }
    let Some(address) = text("inferenceGatewayBaseUrl") else {
        return State::CannotTell("the applied configuration names no gateway address".to_string());
    };
    if base_url(address) != base_url(llm_url) {
        return State::OtherEndpoint {
            origin,
            names: base_url(address),
        };
    }
    let helper = effective_helper(config, platform);
    let static_key = text("inferenceGatewayApiKey").is_some_and(|key| !key.trim().is_empty());
    if helper.is_none() && !static_key {
        return State::NoCredential(origin);
    }
    let by_visdom = helper.is_some_and(is_visdom);
    let args: Option<Vec<&str>> = config
        .get("inferenceCredentialHelperArgs")
        .and_then(Value::as_array)
        .and_then(|args| args.iter().map(Value::as_str).collect());
    // The project is read from the options wherever they stand: the helper
    // takes them in any order, and visdom's own options before the command.
    let args = args.unwrap_or_default();
    // A helper asking for a subscription key is not a project's key: it is
    // told apart by [`helper_bills_subscription`] and never called set up.
    let subscription = helper_option(&args, "--billing") == Some("subscription");
    let named = (by_visdom && !subscription && args.contains(&HELPER_COMMAND))
        .then(|| {
            helper_option(&args, "--console")
                .filter(|console| base_url(console) == base_url(console_url))
                .and(helper_option(&args, "--project"))
        })
        .flatten();
    match named {
        Some(project) if project == project_id => State::Matches(origin),
        Some(project) => State::OtherProject {
            origin,
            project_id: project.to_string(),
        },
        None => State::OtherCredential(origin),
    }
}

/// The value of the option `name` among a helper's arguments, given as
/// `--name value` or `--name=value`, wherever it stands.
fn helper_option<'a, S: AsRef<str>>(args: &'a [S], name: &str) -> Option<&'a str> {
    args.iter().enumerate().find_map(|(i, arg)| {
        let arg = arg.as_ref();
        if arg == name {
            args.get(i + 1).map(AsRef::as_ref)
        } else {
            arg.strip_prefix(name)?.strip_prefix('=')
        }
    })
}

/// Whether the `visdom` helper the app is configured with asks for a key
/// paid by a Claude subscription. The app cannot use one: a subscription
/// call needs the claude.ai sign-in, which an app on a gateway does not
/// have.
pub fn helper_bills_subscription(applied: &Applied, platform: &Platform) -> bool {
    applied_helper(applied, platform)
        .is_some_and(|(_, args)| helper_option(&args, "--billing") == Some("subscription"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An absolute path of `visdom` on the machine the tests run on: a path
    /// without a drive is not absolute on Windows.
    fn visdom_path() -> PathBuf {
        PathBuf::from(if cfg!(windows) {
            r"C:\tools\visdom.exe"
        } else {
            "/usr/local/bin/visdom"
        })
    }

    fn wanted() -> Wanted {
        Wanted {
            llm_url: "https://llm.example/v1/".into(),
            console_url: "https://console.example".into(),
            project_id: "p-1".into(),
            project_slug: "payments".into(),
            visdom: visdom_path(),
            models: vec!["b".into(), "a".into()],
        }
    }

    fn strings(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    #[test]
    fn the_file_is_the_documented_shape() {
        let config = config_json(&wanted(), &Platform::Linux).unwrap();
        assert_eq!(
            config,
            json!({
                "inferenceProvider": "gateway",
                "inferenceGatewayBaseUrl": "https://llm.example",
                "inferenceCredentialHelper": visdom_path().to_string_lossy(),
                "inferenceCredentialHelperArgs":
                    ["gateway-key", "--console", "https://console.example", "--project", "p-1"],
                "inferenceCredentialHelperTtlSec": 300,
                "inferenceModels": ["b", "a"]
            })
        );
    }

    #[test]
    fn windows_also_names_the_helper_for_windows() {
        let w = wanted();
        let config = config_json(&w, &Platform::WindowsX64).unwrap();
        assert_eq!(
            config["inferenceCredentialHelperWindows"],
            config["inferenceCredentialHelper"]
        );
        let mac = config_json(&wanted(), &Platform::MacOs).unwrap();
        assert!(mac.get("inferenceCredentialHelperWindows").is_none());
    }

    #[test]
    fn no_key_headers_or_deployment_mode() {
        let config = config_json(&wanted(), &Platform::Linux).unwrap();
        for key in [
            "inferenceGatewayApiKey",
            "inferenceCustomHeaders",
            "deploymentMode",
        ] {
            assert!(config.get(key).is_none(), "{key}");
        }
    }

    #[test]
    fn an_argument_the_app_refuses_is_an_error_naming_it() {
        for (bad, shown) in [("a\"b", "a\\\"b"), ("a%b", "a%b"), ("a\nb", "a\\nb")] {
            let w = Wanted {
                project_id: bad.into(),
                ..wanted()
            };
            let e = config_json(&w, &Platform::Linux).unwrap_err();
            assert!(e.contains(shown) && e.contains("project id"), "{e}");
        }
        let empty = Wanted {
            project_id: String::new(),
            ..wanted()
        };
        let e = config_json(&empty, &Platform::Linux).unwrap_err();
        assert!(e.contains("project id is empty"), "{e}");
        let console = Wanted {
            console_url: "https://c.example/%41".into(),
            ..wanted()
        };
        let e = config_json(&console, &Platform::Linux).unwrap_err();
        assert!(e.contains("console address"), "{e}");
        let relative = Wanted {
            visdom: PathBuf::from("visdom"),
            ..wanted()
        };
        let e = config_json(&relative, &Platform::Linux).unwrap_err();
        assert!(e.contains("not absolute"), "{e}");
    }

    #[test]
    fn the_chosen_alias_is_first_and_listed_once() {
        let available = strings(&["a", "b", "c"]);
        assert_eq!(
            models_in_order(Some("b"), &available),
            strings(&["b", "a", "c"])
        );
        assert_eq!(models_in_order(None, &available), available);
        // An alias the key may not call is not offered to the app.
        assert_eq!(models_in_order(Some("x"), &available), available);
    }

    #[test]
    fn without_models_the_list_is_left_out() {
        let w = Wanted {
            models: Vec::new(),
            ..wanted()
        };
        let config = config_json(&w, &Platform::Linux).unwrap();
        assert!(config.get("inferenceModels").is_none());
    }

    #[test]
    fn an_address_is_compared_without_slash_v1_case_or_credentials() {
        for same in [
            "https://llm.example",
            "https://llm.example/",
            "https://llm.example/v1",
            "https://llm.example/v1/",
            "HTTPS://LLM.Example/v1",
            "https://user:secret@llm.example/v1",
            " https://llm.example:443 ",
        ] {
            assert_eq!(base_url(same), "https://llm.example", "{same}");
        }
        assert_eq!(
            base_url("https://h.example/proxy/v1"),
            "https://h.example/proxy"
        );
        assert_eq!(base_url("http://127.0.0.1:8787/"), "http://127.0.0.1:8787");
        assert_eq!(base_url("not an address/"), "not an address");
    }

    #[cfg(unix)]
    #[test]
    fn the_helper_is_the_visdom_on_path_when_that_is_this_program() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let cellar = dir.path().join("cellar");
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&cellar).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        let exe = cellar.join("visdom-1.2.3");
        std::fs::write(&exe, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink(&exe, bin.join("visdom")).unwrap();
        assert_eq!(helper_path(&exe, Some(bin.as_os_str())), bin.join("visdom"));
        // Another visdom on PATH is not this one.
        let other = dir.path().join("other");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("visdom"), "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(other.join("visdom"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        assert_eq!(helper_path(&exe, Some(other.as_os_str())), exe);
        assert_eq!(helper_path(&exe, None), exe);
    }

    #[test]
    fn the_file_is_written_for_the_user_only_and_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let first = write_config(&state, &json!({"a": 1})).unwrap();
        assert_eq!(first, state.join(CONFIG_FILE));
        let second = write_config(&state, &json!({"a": 2})).unwrap();
        assert_eq!(first, second);
        let read: Value = serde_json::from_str(&std::fs::read_to_string(&second).unwrap()).unwrap();
        assert_eq!(read, json!({"a": 2}));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&second).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        assert_eq!(std::fs::read_dir(&state).unwrap().count(), 1);
        assert!(remove_config(&state).unwrap());
        assert!(!remove_config(&state).unwrap());
    }

    #[test]
    fn the_steps_name_the_file_and_the_clicks() {
        let steps = import_steps(Path::new("/state/visdom/claude-desktop-gateway.json"));
        for part in [
            "/state/visdom/claude-desktop-gateway.json",
            "Enable Developer Mode",
            "Configure Third-Party Inference…",
            "Import configuration…",
            "Apply Changes",
            "Relaunch now",
            "the project pays",
        ] {
            assert!(steps.contains(part), "{part}: {steps}");
        }
        assert!(reset_steps().contains("Anthropic sign-in"));
    }

    /// A machine with nothing managed and an app data directory in `dir`.
    fn library_in(dir: &Path) -> (Sources, PathBuf) {
        let library = dir.join("Claude-3p").join("configLibrary");
        std::fs::create_dir_all(&library).unwrap();
        (
            Sources {
                managed: Managed::File(dir.join("etc/managed-settings.json")),
                config_library: Some(library.clone()),
            },
            library,
        )
    }

    fn apply(library: &Path, id: &str, config: &Value) {
        std::fs::write(library.join(format!("{id}.json")), config.to_string()).unwrap();
        std::fs::write(
            library.join("_meta.json"),
            json!({ "appliedId": id }).to_string(),
        )
        .unwrap();
    }

    fn generated() -> Value {
        config_json(&wanted(), &Platform::Linux).unwrap()
    }

    fn with(mut config: Value, key: &str, value: Value) -> Value {
        config[key] = value;
        config
    }

    #[test]
    fn nothing_anywhere_is_not_applied() {
        let dir = tempfile::tempdir().unwrap();
        let (sources, _) = library_in(dir.path());
        assert_eq!(applied(&sources), Applied::None);
        assert_eq!(
            judge(&applied(&sources), &wanted(), &Platform::Linux),
            State::NotApplied
        );
        // Nor is an app that never was in third-party mode.
        let never = Sources {
            managed: Managed::None,
            config_library: Some(dir.path().join("absent")),
        };
        assert_eq!(
            judge(&applied(&never), &wanted(), &Platform::Linux),
            State::NotApplied
        );
    }

    #[test]
    fn the_generated_file_applied_locally_matches() {
        let dir = tempfile::tempdir().unwrap();
        let (sources, library) = library_in(dir.path());
        apply(&library, "abc", &generated());
        assert_eq!(
            judge(&applied(&sources), &wanted(), &Platform::Linux),
            State::Matches(Origin::Local)
        );
    }

    #[test]
    fn a_saved_configuration_nothing_says_is_applied_cannot_be_told() {
        let dir = tempfile::tempdir().unwrap();
        let (sources, library) = library_in(dir.path());
        // Saved in the app, perhaps never applied.
        std::fs::write(library.join("only.json"), generated().to_string()).unwrap();
        assert!(matches!(
            judge(&applied(&sources), &wanted(), &Platform::Linux),
            State::CannotTell(_)
        ));
        // A meta file visdom cannot read the selection from, and no
        // configuration beside it: still not "not configured".
        std::fs::remove_file(library.join("only.json")).unwrap();
        std::fs::write(library.join("_meta.json"), r#"{"entries": []}"#).unwrap();
        assert!(matches!(
            judge(&applied(&sources), &wanted(), &Platform::Linux),
            State::CannotTell(_)
        ));
    }

    #[test]
    fn the_applied_helper_is_returned_only_when_it_is_visdoms() {
        let found = |config: Value| {
            applied_helper(
                &Applied::Config {
                    origin: Origin::Local,
                    json: config,
                },
                &Platform::Linux,
            )
        };
        let (program, args) = found(generated()).unwrap();
        assert_eq!(program, visdom_path());
        assert_eq!(args, helper_args("https://console.example", "p-1"));
        // Options of visdom's own before the command are still its helper.
        let (_, args) = found(with(
            generated(),
            "inferenceCredentialHelperArgs",
            json!(["--billing", "project", "gateway-key", "--project", "p-1"]),
        ))
        .unwrap();
        assert_eq!(args[0], "--billing");
        assert_eq!(
            found(with(
                generated(),
                "inferenceCredentialHelper",
                json!("/opt/corp/get-key")
            )),
            None
        );
        assert_eq!(
            found(with(
                generated(),
                "inferenceCredentialHelperArgs",
                json!(["login"])
            )),
            None
        );
        assert_eq!(found(json!({"inferenceProvider": "gateway"})), None);
        assert_eq!(applied_helper(&Applied::None, &Platform::Linux), None);
    }

    #[test]
    fn a_trailing_slash_v1_or_host_case_still_matches() {
        let dir = tempfile::tempdir().unwrap();
        let (sources, library) = library_in(dir.path());
        let config = with(
            with(
                generated(),
                "inferenceGatewayBaseUrl",
                json!("https://LLM.example/v1/"),
            ),
            "inferenceCredentialHelperArgs",
            json!([
                "gateway-key",
                "--console",
                "https://Console.example/",
                "--project",
                "p-1"
            ]),
        );
        apply(&library, "abc", &config);
        assert_eq!(
            judge(&applied(&sources), &wanted(), &Platform::Linux),
            State::Matches(Origin::Local)
        );
    }

    #[test]
    fn another_project_is_named() {
        let dir = tempfile::tempdir().unwrap();
        let (sources, library) = library_in(dir.path());
        let config = with(
            generated(),
            "inferenceCredentialHelperArgs",
            json!([
                "gateway-key",
                "--console",
                "https://console.example",
                "--project",
                "p-2"
            ]),
        );
        apply(&library, "abc", &config);
        let state = judge(&applied(&sources), &wanted(), &Platform::Linux);
        assert_eq!(
            state,
            State::OtherProject {
                origin: Origin::Local,
                project_id: "p-2".into()
            }
        );
        assert!(state.on_this_gateway());
    }

    #[test]
    fn a_static_key_on_this_gateway_is_another_credential_and_is_never_shown() {
        let dir = tempfile::tempdir().unwrap();
        let (sources, library) = library_in(dir.path());
        let config = json!({
            "inferenceProvider": "gateway",
            "inferenceGatewayBaseUrl": "https://llm.example",
            "inferenceGatewayApiKey": "sk-very-secret"
        });
        apply(&library, "abc", &config);
        let found = applied(&sources);
        let state = judge(&found, &wanted(), &Platform::Linux);
        assert_eq!(state, State::OtherCredential(Origin::Local));
        assert!(!format!("{found:?}{state:?}").contains("sk-very-secret"));
    }

    #[test]
    fn another_helper_or_other_arguments_are_another_credential() {
        let dir = tempfile::tempdir().unwrap();
        let (sources, library) = library_in(dir.path());
        for config in [
            with(
                generated(),
                "inferenceCredentialHelper",
                json!("/opt/corp/get-key"),
            ),
            with(
                generated(),
                "inferenceCredentialHelperArgs",
                json!([
                    "gateway-key",
                    "--console",
                    "https://other.example",
                    "--project",
                    "p-1"
                ]),
            ),
            with(
                generated(),
                "inferenceCredentialHelperArgs",
                json!([
                    "gateway-key",
                    "--console",
                    "https://console.example",
                    "--project",
                    "p-1",
                    "--billing",
                    "subscription"
                ]),
            ),
        ] {
            apply(&library, "abc", &config);
            assert_eq!(
                judge(&applied(&sources), &wanted(), &Platform::Linux),
                State::OtherCredential(Origin::Local)
            );
        }
    }

    #[test]
    fn a_helper_named_visdom_elsewhere_is_still_visdoms() {
        for helper in [
            "/opt/homebrew/bin/visdom",
            r"C:\Program Files\Visdom\VISDOM.EXE",
        ] {
            let found = Applied::Config {
                origin: Origin::Managed,
                json: with(generated(), "inferenceCredentialHelper", json!(helper)),
            };
            assert_eq!(
                judge(&found, &wanted(), &Platform::Linux),
                State::Matches(Origin::Managed),
                "{helper}"
            );
        }
        assert!(!is_visdom("/usr/bin/visdom-wrapper"));
    }

    #[test]
    fn another_address_or_provider_is_another_endpoint() {
        let dir = tempfile::tempdir().unwrap();
        let (sources, library) = library_in(dir.path());
        apply(
            &library,
            "abc",
            &with(
                generated(),
                "inferenceGatewayBaseUrl",
                json!("https://user:pw@elsewhere.example/v1"),
            ),
        );
        let state = judge(&applied(&sources), &wanted(), &Platform::Linux);
        assert_eq!(
            state,
            State::OtherEndpoint {
                origin: Origin::Local,
                names: "https://elsewhere.example".into()
            }
        );
        assert!(!state.on_this_gateway());
        apply(&library, "abc", &json!({"inferenceProvider": "bedrock"}));
        assert_eq!(
            judge(&applied(&sources), &wanted(), &Platform::Linux),
            State::OtherEndpoint {
                origin: Origin::Local,
                names: "the provider `bedrock`".into()
            }
        );
    }

    #[test]
    fn managed_wins_over_local() {
        let dir = tempfile::tempdir().unwrap();
        let (mut sources, library) = library_in(dir.path());
        apply(&library, "abc", &generated());
        let etc = dir.path().join("etc");
        std::fs::create_dir_all(&etc).unwrap();
        std::fs::write(
            etc.join("managed-settings.json"),
            json!({"inferenceProvider": "vertex"}).to_string(),
        )
        .unwrap();
        assert!(matches!(
            judge(&applied(&sources), &wanted(), &Platform::Linux),
            State::OtherEndpoint {
                origin: Origin::Managed,
                ..
            }
        ));
        // A managed file that sets no provider leaves the developer's own.
        std::fs::write(etc.join("managed-settings.json"), "{}").unwrap();
        assert_eq!(
            judge(&applied(&sources), &wanted(), &Platform::Linux),
            State::Matches(Origin::Local)
        );
        // What the platform's tool printed is read the same way.
        sources.managed = Managed::Json(Ok(Some(generated().to_string())));
        assert_eq!(
            judge(&applied(&sources), &wanted(), &Platform::Linux),
            State::Matches(Origin::Managed)
        );
    }

    #[test]
    fn a_managed_configuration_that_cannot_be_read_is_not_none() {
        let dir = tempfile::tempdir().unwrap();
        let (mut sources, library) = library_in(dir.path());
        sources.managed = Managed::Json(Err("plutil could not be run".into()));
        assert_eq!(
            judge(&applied(&sources), &wanted(), &Platform::Linux),
            State::CannotTell("plutil could not be run".into())
        );
        // Also with a local one applied: the organisation's may override it.
        apply(&library, "abc", &generated());
        assert_eq!(
            judge(&applied(&sources), &wanted(), &Platform::Linux),
            State::CannotTell("plutil could not be run".into())
        );
    }

    #[test]
    fn a_store_visdom_does_not_know_cannot_be_told() {
        let dir = tempfile::tempdir().unwrap();
        let (sources, library) = library_in(dir.path());
        // A meta file that names the applied one in a way visdom does not know.
        std::fs::write(library.join("a.json"), generated().to_string()).unwrap();
        std::fs::write(library.join("b.json"), generated().to_string()).unwrap();
        std::fs::write(library.join("_meta.json"), r#"{"current": {"x": 1}}"#).unwrap();
        assert!(matches!(
            judge(&applied(&sources), &wanted(), &Platform::Linux),
            State::CannotTell(_)
        ));
        // Not JSON.
        std::fs::write(library.join("_meta.json"), "\u{1}binary").unwrap();
        assert!(matches!(
            judge(&applied(&sources), &wanted(), &Platform::Linux),
            State::CannotTell(_)
        ));
        // The applied file is nested, encrypted, or otherwise not the flat keys.
        for body in [
            r#"{"config": {"inferenceProvider": "gateway"}}"#,
            r#"{"encrypted": "AAAA"}"#,
            "[1, 2]",
            "not json",
        ] {
            apply(&library, "a", &json!({}));
            std::fs::write(library.join("a.json"), body).unwrap();
            let state = judge(&applied(&sources), &wanted(), &Platform::Linux);
            assert!(matches!(state, State::CannotTell(_)), "{body}: {state:?}");
        }
        // The meta file names a configuration that is not there.
        apply(&library, "gone", &json!({}));
        std::fs::remove_file(library.join("gone.json")).unwrap();
        assert!(matches!(
            judge(&applied(&sources), &wanted(), &Platform::Linux),
            State::CannotTell(_)
        ));
    }

    #[test]
    fn the_helper_that_counts_is_the_platforms() {
        let judged = |config: Value, platform: Platform| {
            judge(
                &Applied::Config {
                    origin: Origin::Managed,
                    json: config,
                },
                &wanted(),
                &platform,
            )
        };
        // On Windows a corporate Windows helper overrides a general visdom.
        let corporate = with(
            generated(),
            "inferenceCredentialHelperWindows",
            json!(r"C:\corp\get-key.exe"),
        );
        assert_eq!(
            judged(corporate.clone(), Platform::WindowsX64),
            State::OtherCredential(Origin::Managed)
        );
        assert_eq!(
            judged(corporate, Platform::MacOs),
            State::Matches(Origin::Managed)
        );
        // Elsewhere the Windows field says nothing.
        let windows_only = with(
            with(
                generated(),
                "inferenceCredentialHelper",
                json!("/opt/corp/get-key"),
            ),
            "inferenceCredentialHelperWindows",
            json!(r"C:\tools\visdom.exe"),
        );
        assert_eq!(
            judged(windows_only.clone(), Platform::MacOs),
            State::OtherCredential(Origin::Managed)
        );
        assert_eq!(
            judged(windows_only, Platform::WindowsX64),
            State::Matches(Origin::Managed)
        );
    }

    /// Left empty, the Windows field is not a helper: the general one is
    /// what the app runs.
    #[test]
    fn an_empty_windows_helper_does_not_hide_the_general_one() {
        let config = with(generated(), "inferenceCredentialHelperWindows", json!(" "));
        let applied = Applied::Config {
            origin: Origin::Local,
            json: with(
                config,
                "inferenceCredentialHelper",
                json!(r"C:\tools\visdom.exe"),
            ),
        };
        assert_eq!(
            judge(&applied, &wanted(), &Platform::WindowsX64),
            State::Matches(Origin::Local)
        );
        assert_eq!(
            applied_helper(&applied, &Platform::WindowsX64).map(|(program, _)| program),
            Some(PathBuf::from(r"C:\tools\visdom.exe"))
        );
    }

    /// A level that sets something else does not hide the provider the
    /// other level sets; where both name a setting, the first level's wins.
    #[test]
    fn managed_levels_are_one_configuration() {
        let level = |value: Value| value.as_object().unwrap().clone();
        assert_eq!(merged([Map::new(), Map::new()]), None);
        let text = merged([
            level(json!({ "disableAutoUpdates": "1", "inferenceGatewayBaseUrl": "https://a" })),
            level(
                json!({ "inferenceProvider": "bedrock", "inferenceGatewayBaseUrl": "https://b" }),
            ),
        ])
        .unwrap();
        let config = as_config(&text).unwrap().expect("a provider is set");
        assert_eq!(config["inferenceProvider"], json!("bedrock"));
        assert_eq!(config["inferenceGatewayBaseUrl"], json!("https://a"));
        assert_eq!(config["disableAutoUpdates"], json!("1"));
    }

    #[test]
    fn a_policy_key_is_absent_only_when_its_parent_does_not_list_it() {
        let listing = "\r\nHKEY_LOCAL_MACHINE\\SOFTWARE\\Policies\\Microsoft\r\n\
                       HKEY_LOCAL_MACHINE\\SOFTWARE\\Policies\\claude\r\n";
        assert!(has_subkey(listing, "Claude"));
        assert!(!has_subkey(
            "\r\nHKEY_LOCAL_MACHINE\\SOFTWARE\\Policies\\Microsoft\r\n",
            "Claude"
        ));
        assert!(!has_subkey("    Claude    REG_SZ    x\r\n", "Claude"));
        // A hive without `Policies` has no policy key: that is not a hive
        // that cannot be read.
        let software = "\r\nHKEY_CURRENT_USER\\SOFTWARE\r\n\r\n\
                        HKEY_CURRENT_USER\\SOFTWARE\\Microsoft\r\n";
        assert!(!lists_subkey(software, "Policies", 2));
        assert!(lists_subkey(
            "HKEY_CURRENT_USER\\SOFTWARE\\Policies\r\n",
            "Policies",
            2
        ));
    }

    #[test]
    fn registry_values_are_read_as_a_configuration() {
        let listing = "\r\nHKEY_LOCAL_MACHINE\\SOFTWARE\\Policies\\Claude\r\n    \
                       inferenceProvider    REG_SZ    gateway\r\n    \
                       inferenceGatewayBaseUrl    REG_SZ    https://llm.example\r\n    \
                       inferenceCredentialHelperArgs    REG_SZ    [\"gateway-key\"]\r\n";
        let values = registry_values(listing);
        assert_eq!(values["inferenceProvider"], json!("gateway"));
        assert_eq!(
            values["inferenceGatewayBaseUrl"],
            json!("https://llm.example")
        );
        assert_eq!(
            values["inferenceCredentialHelperArgs"],
            json!(["gateway-key"])
        );
    }

    #[test]
    fn the_places_looked_in_follow_the_platform_and_the_override() {
        let none = |_: &str| None;
        let home = Path::new("/home/dev");
        let linux = sources(&Platform::Linux, home, &none);
        assert_eq!(
            linux.managed,
            Managed::File("/etc/claude-desktop/managed-settings.json".into())
        );
        assert_eq!(
            linux.config_library,
            Some("/home/dev/.config/Claude-3p/configLibrary".into())
        );
        let xdg = |name: &str| (name == "XDG_CONFIG_HOME").then(|| "/x".to_string());
        assert_eq!(
            sources(&Platform::Linux, home, &xdg).config_library,
            Some("/x/Claude-3p/configLibrary".into())
        );
        let named = |name: &str| (name == MANAGED_ENV).then(|| "/tmp/managed.json".to_string());
        for platform in [Platform::Linux, Platform::MacOs] {
            let found = sources(&platform, home, &named);
            assert_eq!(found.managed, Managed::File("/tmp/managed.json".into()));
            assert!(found.config_library.is_some());
        }
        assert_eq!(
            sources(&Platform::MacOs, home, &named).config_library,
            Some("/home/dev/Library/Application Support/Claude-3p/configLibrary".into())
        );
        let other = sources(&Platform::Other("freebsd".into()), home, &none);
        assert_eq!((other.managed, other.config_library), (Managed::None, None));
    }

    fn applied_local(json: Value) -> Applied {
        Applied::Config {
            origin: Origin::Local,
            json,
        }
    }

    #[test]
    fn this_gateway_with_nothing_to_show_it_is_not_a_credential() {
        let w = wanted();
        for config in [
            json!({"inferenceProvider": "gateway", "inferenceGatewayBaseUrl": "https://llm.example"}),
            json!({"inferenceProvider": "gateway", "inferenceGatewayBaseUrl": "https://llm.example",
                   "inferenceGatewayApiKey": " ", "inferenceCredentialHelper": ""}),
        ] {
            let state = judge(&applied_local(config), &w, &Platform::Linux);
            assert_eq!(state, State::NoCredential(Origin::Local));
            assert!(!state.on_this_gateway());
        }
        // A static key is somebody's credential.
        let with_key = json!({"inferenceProvider": "gateway",
            "inferenceGatewayBaseUrl": "https://llm.example", "inferenceGatewayApiKey": "sk-x"});
        assert_eq!(
            judge(&applied_local(with_key), &w, &Platform::Linux),
            State::OtherCredential(Origin::Local)
        );
    }

    #[test]
    fn only_every_generated_setting_applied_is_the_generated_configuration() {
        let w = wanted();
        let generated = config_json(&w, &Platform::Linux).unwrap();
        assert!(has_all_of(&applied_local(generated.clone()), &generated));
        // What the app adds of its own does not matter.
        let mut more = generated.clone();
        more["deploymentMode"] = json!("3p");
        assert!(has_all_of(&applied_local(more), &generated));
        // A helper at another path is judged a match, and is not the file.
        let mut moved = generated.clone();
        moved["inferenceCredentialHelper"] = json!("/old/place/visdom");
        let moved = applied_local(moved);
        assert_eq!(
            judge(&moved, &w, &Platform::Linux),
            State::Matches(Origin::Local)
        );
        assert!(!has_all_of(&moved, &generated));
        assert!(!has_all_of(&Applied::None, &generated));
    }

    #[test]
    fn any_applied_configuration_is_third_party_mode() {
        assert!(third_party(&applied_local(
            json!({"inferenceProvider": "bedrock"})
        )));
        assert!(!third_party(&Applied::None));
        assert!(!third_party(&Applied::Unreadable("x".into())));
    }

    #[test]
    fn a_static_key_is_the_apps_credential_only_without_a_helper() {
        let key = |config: Value| static_key(&applied_local(config), &Platform::Linux);
        assert_eq!(
            key(json!({"inferenceProvider": "gateway", "inferenceGatewayApiKey": " sk-x "})),
            Some("sk-x".to_string())
        );
        assert_eq!(
            key(
                json!({"inferenceProvider": "gateway", "inferenceGatewayApiKey": "sk-x",
                       "inferenceCredentialHelper": "/opt/other/helper"})
            ),
            None
        );
        assert_eq!(key(json!({"inferenceProvider": "gateway"})), None);
        assert_eq!(static_key(&Applied::None, &Platform::Linux), None);
    }

    #[test]
    fn the_project_is_read_from_the_helpers_options_in_any_order() {
        let w = wanted();
        let judged = |args: Value| {
            judge(
                &applied_local(with(generated(), "inferenceCredentialHelperArgs", args)),
                &w,
                &Platform::Linux,
            )
        };
        let console = "https://console.example";
        assert_eq!(
            judged(json!([
                "--billing",
                "project",
                "gateway-key",
                "--project",
                "p-1",
                "--console",
                console
            ])),
            State::Matches(Origin::Local)
        );
        assert_eq!(
            judged(json!([
                "gateway-key",
                "--project=p-2",
                format!("--console={console}")
            ])),
            State::OtherProject {
                origin: Origin::Local,
                project_id: "p-2".into()
            }
        );
        // Another console, or no project named: not ours to name a project of.
        assert_eq!(
            judged(json!([
                "gateway-key",
                "--console",
                "https://other.example",
                "--project",
                "p-1"
            ])),
            State::OtherCredential(Origin::Local)
        );
        assert_eq!(
            judged(json!(["gateway-key", "--console", console])),
            State::OtherCredential(Origin::Local)
        );
    }

    #[test]
    fn a_helper_asking_for_a_subscription_key_is_told_apart() {
        let asks = |args: Value| {
            helper_bills_subscription(
                &applied_local(with(generated(), "inferenceCredentialHelperArgs", args)),
                &Platform::Linux,
            )
        };
        assert!(asks(json!([
            "gateway-key",
            "--project",
            "p-1",
            "--billing",
            "subscription"
        ])));
        assert!(asks(json!([
            "--billing=subscription",
            "gateway-key",
            "--project",
            "p-1"
        ])));
        assert!(!asks(json!([
            "gateway-key",
            "--project",
            "p-1",
            "--billing",
            "project"
        ])));
        assert!(!asks(json!(["gateway-key", "--project", "p-1"])));
    }
}
