//! Paths to locations used by Wu.

use anyhow::Context as _;
use std::env;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, OnceLock};

use util::paths::SanitizedPath;
pub use util::paths::home_dir;
use util::rel_path::RelPath;

/// A default editorconfig file name to use when resolving project settings.
pub const EDITORCONFIG_NAME: &str = ".editorconfig";

/// The application name, used to derive platform-specific data, config, cache,
/// and state directory paths.
///
/// Forks should change this to avoid colliding with Zed's user data.
pub const APP_NAME: &str = "Wu Plus";

const XDG_APP_DIRECTORY: &str = "wu-plus";
const LEGACY_XDG_APP_DIRECTORY: &str = "wu plus";

struct XdgPaths {
    config: PathBuf,
    data: PathBuf,
    state: PathBuf,
    cache: PathBuf,
}

impl XdgPaths {
    fn resolve(parents: [PathBuf; 4]) -> Self {
        let directories = parents.map(|parent| {
            let current = parent.join(XDG_APP_DIRECTORY);
            let legacy = parent.join(LEGACY_XDG_APP_DIRECTORY);
            let existing = if current.is_dir() {
                Some(XDG_APP_DIRECTORY)
            } else if legacy.is_dir() {
                Some(LEGACY_XDG_APP_DIRECTORY)
            } else {
                None
            };
            (parent, existing)
        });
        // Keep existing locations readable even if an earlier build already
        // created both directory names. New directories follow the profile in use.
        let default = if directories
            .iter()
            .any(|(_, existing)| *existing == Some(LEGACY_XDG_APP_DIRECTORY))
        {
            LEGACY_XDG_APP_DIRECTORY
        } else {
            XDG_APP_DIRECTORY
        };
        let [config, data, state, cache] =
            directories.map(|(parent, existing)| parent.join(existing.unwrap_or(default)));
        Self {
            config,
            data,
            state,
            cache,
        }
    }
}

fn xdg_paths() -> &'static XdgPaths {
    fn parent(flatpak_variable: &str, default: fn() -> Option<PathBuf>, fallback: &str) -> PathBuf {
        env::var_os(flatpak_variable)
            .map(PathBuf::from)
            .or_else(default)
            .unwrap_or_else(|| home_dir().join(fallback))
    }

    static XDG_PATHS: OnceLock<XdgPaths> = OnceLock::new();
    XDG_PATHS.get_or_init(|| {
        XdgPaths::resolve([
            parent("FLATPAK_XDG_CONFIG_HOME", dirs::config_dir, ".config"),
            parent(
                "FLATPAK_XDG_DATA_HOME",
                dirs::data_local_dir,
                ".local/share",
            ),
            parent("FLATPAK_XDG_STATE_HOME", dirs::state_dir, ".local/state"),
            parent("FLATPAK_XDG_CACHE_HOME", dirs::cache_dir, ".cache"),
        ])
    })
}

/// A custom data directory override, set only by `set_custom_data_dir`.
/// This is used to override the default data directory location.
/// The directory will be created if it doesn't exist when set.
static CUSTOM_DATA_DIR: OnceLock<PathBuf> = OnceLock::new();

/// The resolved data directory, combining custom override or platform defaults.
/// This is set once and cached for subsequent calls.
/// On macOS, this is `~/Library/Application Support/Wu Plus`.
static CURRENT_DATA_DIR: OnceLock<PathBuf> = OnceLock::new();

/// The resolved config directory, combining custom override or platform defaults.
/// This is set once and cached for subsequent calls.
/// On macOS, this is the `config` subdirectory of the data directory.
static CONFIG_DIR: OnceLock<PathBuf> = OnceLock::new();

/// Returns the relative path to the wu_server directory on the ssh host.
pub fn remote_server_dir_relative() -> &'static RelPath {
    static CACHED: LazyLock<&'static RelPath> =
        LazyLock::new(|| RelPath::from_unix_str(".wu_server").unwrap());
    *CACHED
}

// Remove this once 223 goes stable
/// Returns the relative path to the wu_wsl_server directory on the wsl host.
pub fn remote_wsl_server_dir_relative() -> &'static RelPath {
    static CACHED: LazyLock<&'static RelPath> =
        LazyLock::new(|| RelPath::from_unix_str(".wu_wsl_server").unwrap());
    *CACHED
}

/// Sets a custom directory for all user data, overriding the default data directory.
/// This function must be called before any other path operations that depend on the data directory.
/// The directory's path will be canonicalized to an absolute path by a blocking FS operation.
/// The directory will be created if it doesn't exist.
///
/// # Arguments
///
/// * `dir` - The path to use as the custom data directory. This will be used as the base
///   directory for all user data, including databases, extensions, and logs.
///
/// # Returns
///
/// A reference to the static `PathBuf` containing the custom data directory path.
///
/// # Errors
///
/// Returns an error if:
/// * Called after the data directory has been initialized (e.g., via `data_dir` or `config_dir`)
/// * The directory's path cannot be canonicalized to an absolute path
/// * The directory cannot be created
pub fn set_custom_data_dir(dir: &str) -> anyhow::Result<&'static PathBuf> {
    if CURRENT_DATA_DIR.get().is_some() || CONFIG_DIR.get().is_some() {
        anyhow::bail!("set_custom_data_dir called after data_dir or config_dir was initialized");
    }
    if let Some(existing) = CUSTOM_DATA_DIR.get() {
        return Ok(existing);
    }
    let path = PathBuf::from(dir);
    std::fs::create_dir_all(&path)
        .with_context(|| format!("failed to create custom data directory {}", path.display()))?;
    let canonicalized = path.canonicalize().with_context(|| {
        format!(
            "failed to canonicalize custom data directory {} to an absolute path",
            path.display()
        )
    })?;
    // On Windows, `canonicalize` produces extended-length paths prefixed
    // with `\\?\`. Strip that prefix so downstream consumers (e.g.
    // Node.js language servers) that receive derived paths as arguments
    // don't choke on the verbatim syntax.
    let sanitized = SanitizedPath::new(&canonicalized).as_path().to_path_buf();
    Ok(CUSTOM_DATA_DIR.get_or_init(|| sanitized))
}

/// Returns the data directory given via `--user-data-dir`, if any.
pub fn custom_data_dir() -> Option<&'static PathBuf> {
    CUSTOM_DATA_DIR.get()
}

/// A stable hash of the `--user-data-dir` override, used to keep the
/// single-instance handshake separate per data directory. `None` when the
/// default data directory is in use. Shared by the app and the CLI so both
/// derive the same instance identity.
pub fn custom_data_dir_instance_hash() -> Option<u64> {
    custom_data_dir().map(|dir| hash_data_dir(dir))
}

/// On macOS the default profile also needs its own identity alongside Wu.
#[cfg(target_os = "macos")]
pub fn macos_data_dir_instance_hash() -> u64 {
    hash_data_dir(data_dir())
}

fn hash_data_dir(dir: &Path) -> u64 {
    // FNV-1a: deterministic across builds, unlike `DefaultHasher`, so an
    // older running instance and a newer launcher agree on the identity.
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in dir.to_string_lossy().bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

/// Returns the path to the configuration directory used by Wu.
pub fn config_dir() -> &'static PathBuf {
    CONFIG_DIR.get_or_init(|| {
        if cfg!(target_os = "macos") || custom_data_dir().is_some() {
            data_dir().join("config")
        } else if cfg!(target_os = "windows") {
            dirs::config_dir()
                .expect("failed to determine RoamingAppData directory")
                .join(APP_NAME)
        } else if cfg!(any(target_os = "linux", target_os = "freebsd")) {
            xdg_paths().config.clone()
        } else {
            home_dir().join(".config").join(XDG_APP_DIRECTORY)
        }
    })
}

/// Returns the path to the data directory used by Wu.
pub fn data_dir() -> &'static PathBuf {
    CURRENT_DATA_DIR.get_or_init(|| {
        if let Some(custom_dir) = CUSTOM_DATA_DIR.get() {
            custom_dir.clone()
        } else if cfg!(target_os = "macos") {
            let support = home_dir().join("Library/Application Support");
            let dir = support.canonicalize().unwrap_or(support).join(APP_NAME);
            dir.canonicalize().unwrap_or(dir)
        } else if cfg!(any(target_os = "linux", target_os = "freebsd")) {
            xdg_paths().data.clone()
        } else if cfg!(target_os = "windows") {
            dirs::data_local_dir()
                .expect("failed to determine LocalAppData directory")
                .join(APP_NAME)
        } else {
            config_dir().clone() // Fallback
        }
    })
}

pub fn state_dir() -> &'static PathBuf {
    static STATE_DIR: OnceLock<PathBuf> = OnceLock::new();
    STATE_DIR.get_or_init(|| {
        if cfg!(target_os = "macos") || custom_data_dir().is_some() {
            return data_dir().join("state");
        }

        if cfg!(any(target_os = "linux", target_os = "freebsd")) {
            return xdg_paths().state.clone();
        } else {
            // Windows
            return dirs::data_local_dir()
                .expect("failed to determine LocalAppData directory")
                .join(APP_NAME);
        }
    })
}

/// Returns the path to the temp directory used by Wu.
pub fn temp_dir() -> &'static PathBuf {
    static TEMP_DIR: OnceLock<PathBuf> = OnceLock::new();
    TEMP_DIR.get_or_init(|| {
        if cfg!(target_os = "macos") || custom_data_dir().is_some() {
            return data_dir().join("cache");
        }

        if cfg!(target_os = "windows") {
            return dirs::cache_dir()
                .expect("failed to determine LocalAppData directory")
                .join(APP_NAME);
        }

        if cfg!(any(target_os = "linux", target_os = "freebsd")) {
            return xdg_paths().cache.clone();
        }

        home_dir().join(".cache").join(XDG_APP_DIRECTORY)
    })
}

/// Returns the path to the logs directory.
pub fn logs_dir() -> &'static PathBuf {
    static LOGS_DIR: OnceLock<PathBuf> = OnceLock::new();
    LOGS_DIR.get_or_init(|| data_dir().join("logs"))
}

/// Returns the path to the Wu server directory on this SSH host.
pub fn remote_server_state_dir() -> &'static PathBuf {
    static REMOTE_SERVER_STATE: OnceLock<PathBuf> = OnceLock::new();
    REMOTE_SERVER_STATE.get_or_init(|| data_dir().join("server_state"))
}

/// Returns the path to the `Wu.log` file.
pub fn log_file() -> &'static PathBuf {
    static LOG_FILE: OnceLock<PathBuf> = OnceLock::new();
    LOG_FILE.get_or_init(|| logs_dir().join(format!("{}.log", APP_NAME)))
}

/// Returns the path to the `Wu.log.old` file.
pub fn old_log_file() -> &'static PathBuf {
    static OLD_LOG_FILE: OnceLock<PathBuf> = OnceLock::new();
    OLD_LOG_FILE.get_or_init(|| logs_dir().join(format!("{}.log.old", APP_NAME)))
}

/// Returns the path to the database directory.
pub fn database_dir() -> &'static PathBuf {
    static DATABASE_DIR: OnceLock<PathBuf> = OnceLock::new();
    DATABASE_DIR.get_or_init(|| data_dir().join("db"))
}

/// Returns the path to the crashes directory, if it exists for the current platform.
pub fn crashes_dir() -> &'static Option<PathBuf> {
    static CRASHES_DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
    CRASHES_DIR.get_or_init(|| {
        cfg!(target_os = "macos").then_some(home_dir().join("Library/Logs/DiagnosticReports"))
    })
}

/// Returns the path to the retired crashes directory, if it exists for the current platform.
pub fn crashes_retired_dir() -> &'static Option<PathBuf> {
    static CRASHES_RETIRED_DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
    CRASHES_RETIRED_DIR.get_or_init(|| crashes_dir().as_ref().map(|dir| dir.join("Retired")))
}

/// Returns the path to the `settings.json` file.
pub fn settings_file() -> &'static PathBuf {
    static SETTINGS_FILE: OnceLock<PathBuf> = OnceLock::new();
    SETTINGS_FILE.get_or_init(|| config_dir().join("settings.json"))
}

/// Returns the path to the global settings file.
pub fn global_settings_file() -> &'static PathBuf {
    static GLOBAL_SETTINGS_FILE: OnceLock<PathBuf> = OnceLock::new();
    GLOBAL_SETTINGS_FILE.get_or_init(|| config_dir().join("global_settings.json"))
}

/// Returns the path to the `settings_backup.json` file.
pub fn settings_backup_file() -> &'static PathBuf {
    static SETTINGS_FILE: OnceLock<PathBuf> = OnceLock::new();
    SETTINGS_FILE.get_or_init(|| config_dir().join("settings_backup.json"))
}

/// Returns the path to the `keymap.json` file.
pub fn keymap_file() -> &'static PathBuf {
    static KEYMAP_FILE: OnceLock<PathBuf> = OnceLock::new();
    KEYMAP_FILE.get_or_init(|| config_dir().join("keymap.json"))
}

/// Returns the path to the `keymap_backup.json` file.
pub fn keymap_backup_file() -> &'static PathBuf {
    static KEYMAP_FILE: OnceLock<PathBuf> = OnceLock::new();
    KEYMAP_FILE.get_or_init(|| config_dir().join("keymap_backup.json"))
}

/// Returns the path to the `tasks.json` file.
pub fn tasks_file() -> &'static PathBuf {
    static TASKS_FILE: OnceLock<PathBuf> = OnceLock::new();
    TASKS_FILE.get_or_init(|| config_dir().join("tasks.json"))
}

/// Returns the path to the `debug.json` file.
pub fn debug_scenarios_file() -> &'static PathBuf {
    static DEBUG_SCENARIOS_FILE: OnceLock<PathBuf> = OnceLock::new();
    DEBUG_SCENARIOS_FILE.get_or_init(|| config_dir().join("debug.json"))
}

/// Returns the path to the user-global `AGENTS.md` file.
///
/// This file holds personal agent instructions that apply to every project the
/// user opens, and is loaded into the native Wu agent's system prompt.
pub fn agents_file() -> &'static PathBuf {
    static AGENTS_FILE: OnceLock<PathBuf> = OnceLock::new();
    AGENTS_FILE.get_or_init(|| config_dir().join("AGENTS.md"))
}

/// User-facing display form of the user-global `AGENTS.md` file path —
/// i.e. what a human should see in messages and prompts, with the
/// platform's native path separator and home/config directory shorthand.
///
/// Windows doesn't recognize `~` as the home directory, so the env-var
/// form (`%APPDATA%`) is used there instead. Note that this is the
/// *typical* location: a user with `XDG_CONFIG_HOME` set or running in a
/// Flatpak sandbox would see a different `agents_file()` at runtime than
/// this displays. The display string trades that precision for
/// readability in announcement copy.
#[cfg(target_os = "windows")]
pub const GLOBAL_AGENTS_FILE_DISPLAY: &str =
    const_format::concatcp!("%APPDATA%\\", APP_NAME, "\\AGENTS.md");
#[cfg(target_os = "macos")]
pub const GLOBAL_AGENTS_FILE_DISPLAY: &str = const_format::concatcp!(
    "~/Library/Application Support/",
    APP_NAME,
    "/config/AGENTS.md"
);
#[cfg(not(any(target_os = "windows", target_os = "macos")))]
pub const GLOBAL_AGENTS_FILE_DISPLAY: &str =
    const_format::concatcp!("~/.config/", XDG_APP_DIRECTORY, "/AGENTS.md");

/// Returns the path to the extensions directory.
///
/// This is where installed extensions are stored.
pub fn extensions_dir() -> &'static PathBuf {
    static EXTENSIONS_DIR: OnceLock<PathBuf> = OnceLock::new();
    EXTENSIONS_DIR.get_or_init(|| data_dir().join("extensions"))
}

/// Returns the path to the extensions directory.
///
/// This is where installed extensions are stored on a remote.
pub fn remote_extensions_dir() -> &'static PathBuf {
    static EXTENSIONS_DIR: OnceLock<PathBuf> = OnceLock::new();
    EXTENSIONS_DIR.get_or_init(|| data_dir().join("remote_extensions"))
}

/// Returns the path to the extensions directory.
///
/// This is where installed extensions are stored on a remote.
pub fn remote_extensions_uploads_dir() -> &'static PathBuf {
    static UPLOAD_DIR: OnceLock<PathBuf> = OnceLock::new();
    UPLOAD_DIR.get_or_init(|| remote_extensions_dir().join("uploads"))
}

/// Returns the path to the themes directory.
///
/// This is where themes that are not provided by extensions are stored.
pub fn themes_dir() -> &'static PathBuf {
    static THEMES_DIR: OnceLock<PathBuf> = OnceLock::new();
    THEMES_DIR.get_or_init(|| config_dir().join("themes"))
}

/// Returns the path to the snippets directory.
pub fn snippets_dir() -> &'static PathBuf {
    static SNIPPETS_DIR: OnceLock<PathBuf> = OnceLock::new();
    SNIPPETS_DIR.get_or_init(|| config_dir().join("snippets"))
}

/// Returns the path to the contexts directory.
///
/// This is where the prompts for use with the Assistant are stored.
pub fn prompts_dir() -> &'static PathBuf {
    static PROMPTS_DIR: OnceLock<PathBuf> = OnceLock::new();
    PROMPTS_DIR.get_or_init(|| {
        if cfg!(target_os = "macos") {
            config_dir().join("prompts")
        } else {
            data_dir().join("prompts")
        }
    })
}

/// Returns the path to the prompt templates directory.
///
/// This is where the prompt templates for core features can be overridden with templates.
///
/// # Arguments
///
/// * `dev_mode` - If true, assumes the current working directory is the Zed repository.
pub fn prompt_overrides_dir(repo_path: Option<&Path>) -> PathBuf {
    if let Some(path) = repo_path {
        let dev_path = path.join("assets").join("prompts");
        if dev_path.exists() {
            return dev_path;
        }
    }

    static PROMPT_TEMPLATES_DIR: OnceLock<PathBuf> = OnceLock::new();
    PROMPT_TEMPLATES_DIR
        .get_or_init(|| {
            if cfg!(target_os = "macos") {
                config_dir().join("prompt_overrides")
            } else {
                data_dir().join("prompt_overrides")
            }
        })
        .clone()
}

/// Returns the path to the semantic search's embeddings directory.
///
/// This is where the embeddings used to power semantic search are stored.
pub fn embeddings_dir() -> &'static PathBuf {
    static EMBEDDINGS_DIR: OnceLock<PathBuf> = OnceLock::new();
    EMBEDDINGS_DIR.get_or_init(|| {
        if cfg!(target_os = "macos") {
            config_dir().join("embeddings")
        } else {
            data_dir().join("embeddings")
        }
    })
}

/// Returns the path to the languages directory.
///
/// This is where language servers are downloaded to for languages built-in to Wu.
pub fn languages_dir() -> &'static PathBuf {
    static LANGUAGES_DIR: OnceLock<PathBuf> = OnceLock::new();
    LANGUAGES_DIR.get_or_init(|| data_dir().join("languages"))
}

/// Returns the path to the debug adapters directory
///
/// This is where debug adapters are downloaded to for DAPs that are built-in to Wu.
pub fn debug_adapters_dir() -> &'static PathBuf {
    static DEBUG_ADAPTERS_DIR: OnceLock<PathBuf> = OnceLock::new();
    DEBUG_ADAPTERS_DIR.get_or_init(|| data_dir().join("debug_adapters"))
}

/// Returns the path to the external agents directory
///
/// This is where agent servers are downloaded to
pub fn external_agents_dir() -> &'static PathBuf {
    static EXTERNAL_AGENTS_DIR: OnceLock<PathBuf> = OnceLock::new();
    EXTERNAL_AGENTS_DIR.get_or_init(|| data_dir().join("external_agents"))
}

/// Returns the path to the Copilot directory.
pub fn copilot_dir() -> &'static PathBuf {
    static COPILOT_DIR: OnceLock<PathBuf> = OnceLock::new();
    COPILOT_DIR.get_or_init(|| data_dir().join("copilot"))
}

/// Returns the path to the default Prettier directory.
pub fn default_prettier_dir() -> &'static PathBuf {
    static DEFAULT_PRETTIER_DIR: OnceLock<PathBuf> = OnceLock::new();
    DEFAULT_PRETTIER_DIR.get_or_init(|| data_dir().join("prettier"))
}

/// Returns the path to the remote server binaries directory.
pub fn remote_servers_dir() -> &'static PathBuf {
    static REMOTE_SERVERS_DIR: OnceLock<PathBuf> = OnceLock::new();
    REMOTE_SERVERS_DIR.get_or_init(|| data_dir().join("remote_servers"))
}

/// Returns the relative path to a `.wu` folder within a project.
pub fn local_settings_folder_name() -> &'static str {
    ".wu"
}

/// Returns the relative path to a `.zed` folder within a project, used as a
/// fallback when there is no `.wu` folder.
pub fn legacy_local_settings_folder_name() -> &'static str {
    ".zed"
}

/// Returns the relative path to a `.vscode` folder within a project.
pub fn local_vscode_folder_name() -> &'static str {
    ".vscode"
}

/// Picks the `.wu` config file over its `.zed` counterpart. The `.zed` file is
/// only used when it exists and the `.wu` one does not.
pub fn resolve_local_config_path<P: AsRef<RelPath>>(
    path: P,
    legacy_path: P,
    exists: impl Fn(&RelPath) -> bool,
) -> P {
    if !exists(path.as_ref()) && exists(legacy_path.as_ref()) {
        legacy_path
    } else {
        path
    }
}

/// Returns the relative path to a `settings.json` file within a project.
pub fn local_settings_file_relative_path() -> &'static RelPath {
    static CACHED: LazyLock<&'static RelPath> =
        LazyLock::new(|| RelPath::from_unix_str(".wu/settings.json").unwrap());
    *CACHED
}

/// Returns the relative path to a `.zed/settings.json` file within a project, used as a
/// fallback when there is no `.wu/settings.json`.
pub fn legacy_local_settings_file_relative_path() -> &'static RelPath {
    static CACHED: LazyLock<&'static RelPath> =
        LazyLock::new(|| RelPath::from_unix_str(".zed/settings.json").unwrap());
    *CACHED
}

/// Returns the relative path to a `tasks.json` file within a project.
pub fn local_tasks_file_relative_path() -> &'static RelPath {
    static CACHED: LazyLock<&'static RelPath> =
        LazyLock::new(|| RelPath::from_unix_str(".wu/tasks.json").unwrap());
    *CACHED
}

/// Returns the relative path to a `.zed/tasks.json` file within a project, used as a
/// fallback when there is no `.wu/tasks.json`.
pub fn legacy_local_tasks_file_relative_path() -> &'static RelPath {
    static CACHED: LazyLock<&'static RelPath> =
        LazyLock::new(|| RelPath::from_unix_str(".zed/tasks.json").unwrap());
    *CACHED
}

/// Returns the relative path to a `.vscode/tasks.json` file within a project.
pub fn local_vscode_tasks_file_relative_path() -> &'static RelPath {
    static CACHED: LazyLock<&'static RelPath> =
        LazyLock::new(|| RelPath::from_unix_str(".vscode/tasks.json").unwrap());
    *CACHED
}

pub fn debug_task_file_name() -> &'static str {
    "debug.json"
}

pub fn task_file_name() -> &'static str {
    "tasks.json"
}

/// Returns the relative path to a `debug.json` file within a project.
/// .wu/debug.json
pub fn local_debug_file_relative_path() -> &'static RelPath {
    static CACHED: LazyLock<&'static RelPath> =
        LazyLock::new(|| RelPath::from_unix_str(".wu/debug.json").unwrap());
    *CACHED
}

/// Returns the relative path to a `.zed/debug.json` file within a project, used as a
/// fallback when there is no `.wu/debug.json`.
pub fn legacy_local_debug_file_relative_path() -> &'static RelPath {
    static CACHED: LazyLock<&'static RelPath> =
        LazyLock::new(|| RelPath::from_unix_str(".zed/debug.json").unwrap());
    *CACHED
}

/// Returns the relative path to a `.vscode/launch.json` file within a project.
pub fn local_vscode_launch_file_relative_path() -> &'static RelPath {
    static CACHED: LazyLock<&'static RelPath> =
        LazyLock::new(|| RelPath::from_unix_str(".vscode/launch.json").unwrap());
    *CACHED
}

pub fn user_ssh_config_file() -> PathBuf {
    home_dir().join(".ssh/config")
}

pub fn global_ssh_config_file() -> Option<&'static Path> {
    if cfg!(windows) {
        None
    } else {
        Some(Path::new("/etc/ssh/ssh_config"))
    }
}

/// Returns candidate paths for the vscode user settings file
pub fn vscode_settings_file_paths() -> Vec<PathBuf> {
    let mut paths = vscode_user_data_paths();
    for path in paths.iter_mut() {
        path.push("User/settings.json");
    }
    paths
}

/// Returns candidate paths for the cursor user settings file
pub fn cursor_settings_file_paths() -> Vec<PathBuf> {
    let mut paths = cursor_user_data_paths();
    for path in paths.iter_mut() {
        path.push("User/settings.json");
    }
    paths
}

fn vscode_user_data_paths() -> Vec<PathBuf> {
    // https://github.com/microsoft/vscode/blob/23e7148cdb6d8a27f0109ff77e5b1e019f8da051/src/vs/platform/environment/node/userDataPath.ts#L45
    const VSCODE_PRODUCT_NAMES: &[&str] = &[
        "Code",
        "Code - Insiders",
        "Code - OSS",
        "VSCodium",
        "VSCodium - Insiders",
        "Code Dev",
        "Code - OSS Dev",
        "code-oss-dev",
    ];
    let mut paths = Vec::new();
    if let Ok(portable_path) = env::var("VSCODE_PORTABLE") {
        paths.push(Path::new(&portable_path).join("user-data"));
    }
    if let Ok(vscode_appdata) = env::var("VSCODE_APPDATA") {
        for product_name in VSCODE_PRODUCT_NAMES {
            paths.push(Path::new(&vscode_appdata).join(product_name));
        }
    }
    for product_name in VSCODE_PRODUCT_NAMES {
        add_vscode_user_data_paths(&mut paths, product_name);
    }
    paths
}

fn cursor_user_data_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    add_vscode_user_data_paths(&mut paths, "Cursor");
    paths
}

fn add_vscode_user_data_paths(paths: &mut Vec<PathBuf>, product_name: &str) {
    if cfg!(target_os = "macos") {
        paths.push(
            home_dir()
                .join("Library/Application Support")
                .join(product_name),
        );
    } else if cfg!(target_os = "windows") {
        if let Some(data_local_dir) = dirs::data_local_dir() {
            paths.push(data_local_dir.join(product_name));
        }
        if let Some(data_dir) = dirs::data_dir() {
            paths.push(data_dir.join(product_name));
        }
    } else {
        paths.push(
            dirs::config_dir()
                .unwrap_or(home_dir().join(".config"))
                .join(product_name),
        );
    }
}

#[cfg(any(test, feature = "test-support"))]
pub fn global_gitignore_path() -> Option<PathBuf> {
    Some(home_dir().join(".config").join("git").join("ignore"))
}

#[cfg(not(any(test, feature = "test-support")))]
pub fn global_gitignore_path() -> Option<PathBuf> {
    static GLOBAL_GITIGNORE_PATH: OnceLock<Option<PathBuf>> = OnceLock::new();
    GLOBAL_GITIGNORE_PATH
        .get_or_init(::ignore::gitignore::gitconfig_excludes_path)
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_default_keeps_the_wu_plus_profile_layout() {
        assert_eq!(custom_data_dir(), None);
        let profile = data_dir();
        assert_eq!(profile.file_name(), Some(APP_NAME.as_ref()));
        assert_eq!(config_dir(), &profile.join("config"));
        assert_eq!(state_dir(), &profile.join("state"));
        assert_eq!(temp_dir(), &profile.join("cache"));
        assert_eq!(logs_dir(), &profile.join("logs"));
        assert_ne!(
            macos_data_dir_instance_hash(),
            hash_data_dir(&profile.with_file_name("Wu"))
        );
    }

    #[test]
    fn new_xdg_profile_uses_the_same_name_for_all_directories() -> anyhow::Result<()> {
        let temporary = tempfile::tempdir()?;
        let parents = ["config", "data", "state", "cache"].map(|name| temporary.path().join(name));
        let paths = XdgPaths::resolve(parents.clone());
        assert_eq!(
            [paths.config, paths.data, paths.state, paths.cache],
            parents.map(|parent| parent.join(XDG_APP_DIRECTORY))
        );
        Ok(())
    }

    #[test]
    fn existing_xdg_profile_keeps_its_data_and_supplies_defaults_for_new_directories()
    -> anyhow::Result<()> {
        let temporary = tempfile::tempdir()?;
        let [config, data, state, cache] =
            ["config", "data", "state", "cache"].map(|name| temporary.path().join(name));
        let legacy_config = config.join(LEGACY_XDG_APP_DIRECTORY);
        std::fs::create_dir_all(&legacy_config)?;
        let existing_data = data.join(XDG_APP_DIRECTORY);
        std::fs::create_dir_all(&existing_data)?;

        let paths = XdgPaths::resolve([config, data, state.clone(), cache.clone()]);
        assert_eq!(paths.config, legacy_config);
        assert_eq!(paths.data, existing_data);
        assert_eq!(paths.state, state.join(LEGACY_XDG_APP_DIRECTORY));
        assert_eq!(paths.cache, cache.join(LEGACY_XDG_APP_DIRECTORY));
        Ok(())
    }
}
