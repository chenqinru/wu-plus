mod operations;
mod read;

use crate::{Cancellation, PROTOCOL_VERSION, process};
use roxmltree::Document;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use std::{
    ffi::OsString,
    fs::{self, File, TryLockError},
    io,
    path::{Component, Path, PathBuf},
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

#[derive(Debug)]
pub struct RpcError {
    pub kind: &'static str,
    pub message: String,
    pub exit_code: Option<i32>,
}

impl RpcError {
    pub fn new(kind: &'static str, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            exit_code: None,
        }
    }

    pub fn cancelled() -> Self {
        Self::new("cancelled", "The SVN operation was cancelled.")
    }

    pub fn svn(message: String, exit_code: Option<i32>) -> Self {
        let kind = if message.contains("E230001") {
            "certificate"
        } else if ["E170001", "E215004", "E170013: Authentication", "E175013"]
            .iter()
            .any(|code| message.contains(code))
        {
            "authentication"
        } else {
            "svn"
        };
        let message = if message.is_empty() {
            "SVN exited with an error.".to_owned()
        } else {
            message
        };
        Self {
            kind,
            message,
            exit_code,
        }
    }
}

impl From<io::Error> for RpcError {
    fn from(value: io::Error) -> Self {
        Self::new("io", value.to_string())
    }
}

type Result<T> = std::result::Result<T, RpcError>;

fn invalid(message: impl Into<String>) -> RpcError {
    RpcError::new("invalid_params", message)
}

fn decode<T: for<'a> Deserialize<'a>>(value: Value) -> Result<T> {
    serde_json::from_value(value).map_err(|error| invalid(error.to_string()))
}

fn xml(output: &str) -> Result<Document<'_>> {
    Document::parse(output).map_err(|error| RpcError::new("svn_xml", error.to_string()))
}

fn text<'a>(node: roxmltree::Node<'a, '_>, name: &str) -> Option<&'a str> {
    node.children()
        .find(|child| child.has_tag_name(name))
        .and_then(|node| node.text())
}

fn peg(value: impl AsRef<std::ffi::OsStr>) -> OsString {
    let mut target = value.as_ref().to_os_string();
    target.push("@");
    target
}

fn literal_local_target(value: impl AsRef<std::ffi::OsStr>) -> OsString {
    let mut target = value.as_ref().to_os_string();
    // SVN searches for a peg revision before canonicalizing the path. A final
    // slash-delimited component keeps an embedded @ out of that search.
    if cfg!(windows) && target.as_encoded_bytes().contains(&b'@') {
        target.push("/.");
    }
    target
}

fn canonicalize(path: impl AsRef<Path>) -> io::Result<PathBuf> {
    let path = dunce::canonicalize(path)?;
    #[cfg(windows)]
    if let Some(share) = path
        .to_str()
        .and_then(|path| path.strip_prefix(r"\\?\UNC\"))
    {
        return Ok(PathBuf::from(format!(r"\\{share}")));
    }
    Ok(path)
}

fn is_working_copy_component(part: &std::ffi::OsStr) -> bool {
    #[cfg(windows)]
    {
        part.to_str().is_some_and(|part| {
            !part.eq_ignore_ascii_case(".svn") && !part.ends_with(['.', ' ']) && !part.contains(':')
        })
    }
    #[cfg(not(windows))]
    {
        part != ".svn"
    }
}

fn revision(value: &str) -> Result<&str> {
    if value == "HEAD" || (!value.is_empty() && value.bytes().all(|b| b.is_ascii_digit())) {
        Ok(value)
    } else {
        Err(invalid("Use a numeric SVN revision or HEAD."))
    }
}

fn url(value: &str) -> Result<&str> {
    let (scheme, address) = value
        .split_once("://")
        .ok_or_else(|| invalid("Enter an absolute SVN URL."))?;
    let authority = address.split('/').next().unwrap_or_default();
    let ssh = scheme.eq_ignore_ascii_case("svn+ssh");
    let valid_scheme = ssh || matches!(scheme, "file" | "svn" | "http" | "https");
    let valid_authority = if ssh {
        ssh_authority(authority)
    } else {
        !authority.contains('@') && (!authority.is_empty() || scheme == "file")
    };
    if !valid_scheme
        || !valid_authority
        || address.is_empty()
        || value.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(invalid(
            "Use a valid SVN URL without embedded credentials. Percent-encode spaces.",
        ));
    }
    Ok(value)
}

fn ssh_authority(authority: &str) -> bool {
    let valid_label = |value: &str| {
        !value.is_empty()
            && !value.starts_with('-')
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
    };
    let valid_port = |port: &str| {
        port.bytes().all(|byte| byte.is_ascii_digit())
            && port.parse::<u16>().is_ok_and(|port| port != 0)
    };
    let host = if let Some((user, host)) = authority.split_once('@') {
        if !valid_label(user) {
            return false;
        }
        host
    } else {
        authority
    };
    // Subversion constructs OpenSSH arguments from authority components. Restrict
    // those components before Subversion decodes the URL.
    if let Some(ipv6) = host.strip_prefix('[') {
        ipv6.split_once(']').is_some_and(|(address, suffix)| {
            address.parse::<std::net::Ipv6Addr>().is_ok()
                && (suffix.is_empty() || suffix.strip_prefix(':').is_some_and(valid_port))
        })
    } else if let Some((name, port)) = host.split_once(':') {
        valid_label(name) && valid_port(port)
    } else {
        valid_label(host)
    }
}

fn repository_target(copy: &WorkingCopy, address: &str) -> Result<OsString> {
    let address = url(address)?;
    let base = copy.repository_url.trim_end_matches('/');
    let suffix = address.strip_prefix(base);
    let inside = suffix.is_some_and(|rest| {
        (rest.is_empty() || rest.starts_with('/'))
            && rest.split('/').all(|segment| {
                let segment = segment
                    .to_ascii_lowercase()
                    .replace("%2e", ".")
                    .replace("%2f", "/");
                segment
                    .split('/')
                    .all(|component| !matches!(component, "." | ".."))
            })
    });
    if base.is_empty() || !inside {
        return Err(invalid("Use a URL in the selected SVN repository."));
    }
    Ok(peg(address))
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Auth {
    username: String,
    #[serde(default, deserialize_with = "deserialize_password")]
    password: Option<Zeroizing<String>>,
    remember: bool,
}

fn deserialize_password<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<Zeroizing<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer).map(|password| password.map(Zeroizing::new))
}

impl Auth {
    fn validate(&self) -> Result<()> {
        if self.username.contains(['\r', '\n', '\0']) {
            return Err(invalid("The SVN username must be on a single line."));
        }
        if self.username.is_empty() && self.password.is_some() {
            return Err(invalid("Enter a username with the password."));
        }
        if let Some(password) = &self.password
            && (password.len() > 4096 || password.contains(['\r', '\n', '\0']))
        {
            return Err(invalid(
                "The SVN password must be a single line of at most 4096 bytes.",
            ));
        }
        Ok(())
    }

    fn password(&self, _realm: Option<&str>) -> Result<Option<Zeroizing<String>>> {
        self.validate()?;
        if let Some(password) = &self.password {
            return Ok(Some(password.clone()));
        }
        #[cfg(target_os = "macos")]
        if !self.username.is_empty()
            && let Some(realm) = _realm
        {
            return match security_framework::passwords::get_generic_password(
                "Wu Plus Subversion",
                &format!("{realm}\n{}", self.username),
            ) {
                Ok(password) => match String::from_utf8(password) {
                    Ok(password) => Ok(Some(Zeroizing::new(password))),
                    Err(error) => {
                        let _password = Zeroizing::new(error.into_bytes());
                        Err(RpcError::new(
                            "keychain",
                            "The saved SVN credential has an invalid encoding.",
                        ))
                    }
                },
                Err(error) if error.code() == -25300 => Ok(None),
                Err(error) => Err(RpcError::new("keychain", error.to_string())),
            };
        }
        Ok(None)
    }

    fn remember(&self, realm: Option<&str>) -> Result<()> {
        if self.remember
            && let Some(realm) = realm
            && self.password.is_some()
        {
            self.save(realm)?;
        }
        Ok(())
    }

    #[cfg(target_os = "macos")]
    fn save(&self, realm: &str) -> Result<()> {
        self.validate()?;
        let password = self
            .password
            .as_ref()
            .filter(|password| !password.is_empty())
            .ok_or_else(|| invalid("Enter a password to save to Keychain."))?;
        security_framework::passwords::set_generic_password(
            "Wu Plus Subversion",
            &format!("{realm}\n{}", self.username),
            password.as_bytes(),
        )
        .map_err(|error| RpcError::new("keychain", error.to_string()))
    }

    #[cfg(not(target_os = "macos"))]
    fn save(&self, _realm: &str) -> Result<()> {
        Err(RpcError::new(
            "keychain",
            "Saving SVN credentials to Keychain requires macOS.",
        ))
    }
}

fn command(
    cwd: Option<&Path>,
    args: Vec<OsString>,
    targets: Vec<OsString>,
    auth: &Auth,
    realm: Option<&str>,
    cancellation: &Cancellation,
) -> Result<String> {
    command_with(cwd, args, targets, auth, realm, cancellation, process::run)
}

fn command_with<Output>(
    cwd: Option<&Path>,
    mut args: Vec<OsString>,
    targets: Vec<OsString>,
    auth: &Auth,
    realm: Option<&str>,
    cancellation: &Cancellation,
    run: impl FnOnce(
        Option<&Path>,
        &[OsString],
        Option<&str>,
        Duration,
        &Cancellation,
    ) -> Result<Output>,
) -> Result<Output> {
    args.push("--non-interactive".into());
    let mut password = None;
    if !auth.username.is_empty() || auth.password.is_some() {
        password = auth.password(realm)?;
        args.extend([
            "--username".into(),
            auth.username.as_str().into(),
            "--no-auth-cache".into(),
        ]);
        if password.is_some() {
            args.push("--password-from-stdin".into());
        }
    }
    #[cfg(windows)]
    let (targets, target_file) = {
        let supports_targets = matches!(
            args.first().and_then(|argument| argument.to_str()),
            Some("add" | "delete" | "revert" | "commit" | "lock" | "unlock" | "changelist")
        );
        if supports_targets && !targets.is_empty() {
            let mut file = tempfile::NamedTempFile::new()?;
            process::write_target_list(&targets, file.as_file_mut(), cancellation)?;
            args.extend(["--targets".into(), file.path().as_os_str().into()]);
            (Vec::new(), Some(file))
        } else {
            (targets, None)
        }
    };
    if !targets.is_empty() {
        args.push("--".into());
        args.extend(targets);
    }
    let output = run(
        cwd,
        &args,
        password.as_ref().map(|password| password.as_str()),
        Duration::from_secs(300),
        cancellation,
    );
    #[cfg(windows)]
    drop(target_file);
    output
}

fn flags(args: &[&str]) -> Vec<OsString> {
    args.iter().map(OsString::from).collect()
}

#[derive(Debug, Serialize)]
struct WorkingCopy {
    root: PathBuf,
    url: String,
    repository_url: String,
    uuid: String,
    revision: String,
}

fn info(path: &Path, cancellation: &Cancellation) -> Result<WorkingCopy> {
    let output = command(
        None,
        flags(&["info", "--xml", "--depth", "empty"]),
        vec![peg(path)],
        &Auth::default(),
        None,
        cancellation,
    )?;
    let document = xml(&output)?;
    let entry = document
        .descendants()
        .find(|node| node.has_tag_name("entry"))
        .ok_or_else(|| invalid("SVN did not report a working copy."))?;
    let root = entry
        .descendants()
        .find(|node| node.has_tag_name("wcroot-abspath"))
        .and_then(|node| node.text())
        .ok_or_else(|| invalid("The target is outside a working copy."))?;
    let repository = entry
        .children()
        .find(|node| node.has_tag_name("repository"))
        .ok_or_else(|| invalid("The working copy has no repository information."))?;
    let address = text(entry, "url").unwrap_or_default();
    let repository_url = text(repository, "root").unwrap_or_default();
    for address in [address, repository_url] {
        if address
            .split_once("://")
            .is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("svn+ssh"))
        {
            url(address)?;
        }
    }
    Ok(WorkingCopy {
        root: canonicalize(root)?,
        url: address.to_owned(),
        repository_url: repository_url.to_owned(),
        uuid: text(repository, "uuid").unwrap_or_default().to_owned(),
        revision: entry.attribute("revision").unwrap_or_default().to_owned(),
    })
}

fn root_info(root: &Path, cancellation: &Cancellation) -> Result<WorkingCopy> {
    if !root.is_absolute() {
        return Err(invalid("An absolute SVN working copy root is required."));
    }
    let actual = canonicalize(root)?;
    let copy = info(&actual, cancellation)?;
    if copy.root != actual {
        return Err(invalid("Select a working copy root."));
    }
    Ok(copy)
}

fn ensure_expected_url(copy: &WorkingCopy, expected: Option<&str>) -> Result<()> {
    if expected.is_some_and(|expected| expected != copy.url) {
        return Err(invalid(
            "The SVN working copy URL changed. Refresh before retrying.",
        ));
    }
    Ok(())
}

fn file_target(root: &Path, path: &str) -> Result<PathBuf> {
    if path == "." {
        return Ok(root.to_path_buf());
    }
    let relative = Path::new(path);
    if relative.as_os_str().is_empty()
        || relative
            .components()
            .any(|component| !matches!(component, Component::Normal(part) if is_working_copy_component(part)))
    {
        return Err(invalid(
            "The selected path is outside the working copy or points into SVN metadata.",
        ));
    }
    let target = root.join(relative);
    // SVN can operate on a symlink itself. Only resolve ancestors of the final component.
    for parent in target.parent().into_iter().flat_map(Path::ancestors) {
        if parent == root {
            break;
        }
        match fs::symlink_metadata(parent) {
            Ok(metadata) if metadata.is_symlink() || parent.join(".svn").is_dir() => {
                return Err(invalid(
                    "The selected path crosses into a different working copy or a symlink.",
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    if target.join(".svn").is_dir()
        && !fs::symlink_metadata(&target).is_ok_and(|metadata| metadata.is_symlink())
    {
        return Err(invalid("Select the nested working copy separately."));
    }
    Ok(target)
}

#[cfg(unix)]
fn open_write_lock(name: &str) -> io::Result<File> {
    use rustix::fs::{Mode, OFlags, open};

    let directory_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    // A runtime directory can appear at login while a provider already holds
    // a lock. The account home stays the same across sessions and profiles.
    let home = account_home()?
        .or_else(dirs::home_dir)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "No user home for SVN locks."))?;
    let home = File::from(open(canonicalize(home)?, directory_flags, Mode::empty())?);
    open_private_write_lock(&home, name)
}

#[cfg(unix)]
fn account_home() -> io::Result<Option<PathBuf>> {
    use std::{
        ffi::{CStr, OsStr},
        mem::MaybeUninit,
        os::unix::ffi::OsStrExt as _,
        ptr,
    };

    let uid = rustix::process::geteuid().as_raw();
    let mut profile = MaybeUninit::uninit();
    let mut buffer = vec![0; 4096];
    loop {
        let mut result = ptr::null_mut();
        // A successful lookup fills profile and points its strings into buffer.
        let status = unsafe {
            libc::getpwuid_r(
                uid,
                profile.as_mut_ptr(),
                buffer.as_mut_ptr(),
                buffer.len(),
                &mut result,
            )
        };
        if status == libc::ERANGE && buffer.len() < 1024 * 1024 {
            buffer.resize(buffer.len() * 2, 0);
            continue;
        }
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status));
        }
        if result.is_null() {
            return Ok(None);
        }
        let path = unsafe { (*result).pw_dir };
        if path.is_null() {
            return Ok(None);
        }
        let path = unsafe { CStr::from_ptr(path) };
        let path = Path::new(OsStr::from_bytes(path.to_bytes()));
        return Ok(path.is_absolute().then(|| path.to_path_buf()));
    }
}

#[cfg(unix)]
fn open_private_write_lock(parent: &File, name: &str) -> io::Result<File> {
    use rustix::{
        fs::{Mode, OFlags, mkdirat, openat},
        io::Errno,
        process::geteuid,
    };
    use std::os::unix::fs::MetadataExt as _;

    let user = geteuid().as_raw();
    let metadata = parent.metadata()?;
    if metadata.uid() != user || metadata.mode() & 0o002 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "The directory for SVN locks must be owned by the current user and cannot be world-writable.",
        ));
    }
    let directory = ".wu-plus-subversion-locks";
    match mkdirat(parent, directory, Mode::from_raw_mode(0o700)) {
        Ok(()) | Err(Errno::EXIST) => {}
        Err(error) => return Err(error.into()),
    }
    let directory_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let locks = File::from(openat(parent, directory, directory_flags, Mode::empty())?);
    let metadata = locks.metadata()?;
    if metadata.uid() != user || metadata.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "The SVN lock directory must be private to the current user.",
        ));
    }
    let file = File::from(openat(
        &locks,
        name,
        OFlags::WRONLY | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::from_raw_mode(0o600),
    )?);
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.uid() != user
        || metadata.mode() & 0o077 != 0
        || metadata.nlink() != 1
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "SVN locks must be private regular files.",
        ));
    }
    Ok(file)
}

#[cfg(windows)]
fn open_write_lock(name: &str) -> io::Result<File> {
    use std::{
        fs::OpenOptions,
        os::windows::fs::{MetadataExt as _, OpenOptionsExt as _},
    };
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
    };

    let data = dirs::data_local_dir().ok_or_else(|| {
        io::Error::new(io::ErrorKind::NotFound, "No local user data for SVN locks.")
    })?;
    let directory = data.join("Wu Plus Subversion Locks");
    match fs::create_dir(&directory) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let metadata = fs::symlink_metadata(&directory)?;
    if !metadata.is_dir() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "The SVN lock directory cannot be a reparse point.",
        ));
    }
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(directory.join(name))?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "SVN locks must be regular files.",
        ));
    }
    Ok(file)
}

fn write_lock(root: &Path, cancellation: &Cancellation) -> Result<File> {
    let normalized = canonicalize(root)?;
    #[cfg(unix)]
    let hash = {
        use std::os::unix::ffi::OsStrExt as _;
        Sha256::digest(normalized.as_os_str().as_bytes())
    };
    #[cfg(windows)]
    let hash = {
        use std::os::windows::ffi::OsStrExt as _;
        let mut hash = Sha256::new();
        for unit in normalized.as_os_str().encode_wide() {
            hash.update(unit.to_le_bytes());
        }
        hash.finalize()
    };
    let file = open_write_lock(&format!("{hash:x}.lock"))?;
    let deadline = Instant::now() + Duration::from_millis(150);
    loop {
        cancellation.check()?;
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(TryLockError::WouldBlock) => {
                return Err(RpcError::new(
                    "busy",
                    "Another SVN operation is running for this working copy.",
                ));
            }
            Err(TryLockError::Error(error)) => return Err(error.into()),
        }
    }
}

#[derive(Deserialize)]
struct SaveCredentials {
    root: PathBuf,
    expected_url: String,
    auth: Auth,
    #[serde(default)]
    checkout: bool,
}

fn save_credentials(params: SaveCredentials, cancellation: &Cancellation) -> Result<Value> {
    let copy = root_info(&params.root, cancellation)?;
    ensure_expected_url(&copy, Some(&params.expected_url))?;
    cancellation.check()?;
    params.auth.save(&copy.repository_url)?;
    if params.checkout && copy.url != copy.repository_url {
        params.auth.save(&copy.url)?;
    }
    Ok(json!({}))
}

pub fn handle(method: &str, params: Value, cancellation: &Cancellation) -> Result<Value> {
    cancellation.check()?;
    match method {
        "initialize" => {
            let version = process::version(cancellation)?;
            Ok(json!({"protocol_version": PROTOCOL_VERSION, "svn_version": version}))
        }
        "discover" => read::discover(decode(params)?, cancellation),
        "status" => read::status(decode(params)?, cancellation),
        "read" => read::run(decode(params)?, cancellation),
        "write" => operations::run(decode(params)?, cancellation),
        "save_credentials" => save_credentials(decode(params)?, cancellation),
        _ => Err(RpcError::new("method_not_found", "Unknown SVN method.")),
    }
}

/// Run SVN's own interactive certificate prompt in the host's terminal.
#[allow(
    clippy::disallowed_methods,
    reason = "The interactive provider command must inherit the terminal and wait for SVN."
)]
pub fn verify_certificate(address: &str) -> Result<i32> {
    let address = url(address)?;
    if !address.starts_with("https://") {
        return Err(invalid(
            "Certificate verification requires an HTTPS SVN URL.",
        ));
    }
    let mut args = flags(&["info", "--force-interactive", "--"]);
    args.push(peg(address));
    let status = process::command(&args)?.status()?;
    Ok(status.code().unwrap_or(1))
}

/// Let Subversion present conflict-specific choices on the integrated terminal.
#[allow(
    clippy::disallowed_methods,
    reason = "The interactive provider command must inherit the terminal and wait for SVN."
)]
pub fn resolve_interactively(root: &Path, path: &str) -> Result<i32> {
    let cancellation = Cancellation::default();
    let copy = root_info(root, &cancellation)?;
    let _lock = write_lock(&copy.root, &cancellation)?;
    let target = file_target(&copy.root, path)?;
    let mut args = flags(&["resolve", "--depth", "empty", "--force-interactive", "--"]);
    args.push(peg(target));
    let status = process::command(&args)?.current_dir(&copy.root).status()?;
    Ok(status.code().unwrap_or(1))
}

#[cfg(test)]
mod tests {
    use super::url;

    #[test]
    fn svn_ssh_url_keeps_user_port_and_ipv6_support() {
        for address in [
            "svn+ssh://svn.example.test/path",
            "svn+ssh://svn-user@svn.example.test:2222/path",
            "svn+ssh://svn_user@[2001:db8::1]:2222/path",
            "SVN+SSH://svn_user@svn.example.test/path",
        ] {
            assert!(url(address).is_ok());
        }
    }

    #[cfg(unix)]
    #[test]
    fn group_writable_home_keeps_lock_files_private() {
        use super::open_private_write_lock;
        use std::{
            fs::{self, File, TryLockError},
            os::unix::fs::PermissionsExt as _,
        };

        let home = tempfile::tempdir().unwrap();
        fs::set_permissions(home.path(), fs::Permissions::from_mode(0o770)).unwrap();
        let parent = File::open(home.path()).unwrap();
        let lock = open_private_write_lock(&parent, "working-copy.lock").unwrap();
        lock.try_lock().unwrap();
        let another_lock = open_private_write_lock(&parent, "working-copy.lock").unwrap();
        assert!(matches!(
            another_lock.try_lock(),
            Err(TryLockError::WouldBlock)
        ));
        assert_eq!(lock.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    }
}
