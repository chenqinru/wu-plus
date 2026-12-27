use crate::svn::RpcError;
use std::{
    collections::HashSet,
    ffi::OsString,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

#[derive(Clone, Default)]
pub struct Cancellation(Arc<AtomicBool>);

impl Cancellation {
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    pub fn check(&self) -> Result<(), RpcError> {
        if self.0.load(Ordering::Relaxed) {
            return Err(RpcError::cancelled());
        }
        Ok(())
    }
}

struct Client {
    path: PathBuf,
    version: String,
    #[cfg(windows)]
    utf8: bool,
}

static CLIENT: OnceLock<Client> = OnceLock::new();

fn executable_candidates(path: &std::ffi::OsStr) -> impl Iterator<Item = PathBuf> + '_ {
    let name = if cfg!(windows) { "svn.exe" } else { "svn" };
    let from_path = std::env::split_paths(path)
        .filter(|path| path.is_absolute())
        .map(move |path| path.join(name));
    #[cfg(windows)]
    let from_path = bundled_client().into_iter().chain(from_path);
    from_path.chain(system_svn_paths())
}

#[cfg(windows)]
fn bundled_client() -> Option<PathBuf> {
    let executable = std::env::current_exe().ok()?;
    Some(executable.parent()?.join("subversion").join("svn.exe"))
}

fn client(cancellation: &Cancellation) -> Result<&'static Client, RpcError> {
    if let Some(client) = CLIENT.get() {
        return Ok(client);
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    let selection = select_client(executable_candidates(&path), cancellation)?;
    Ok(CLIENT.get_or_init(|| selection))
}

fn select_client(
    candidates: impl IntoIterator<Item = PathBuf>,
    cancellation: &Cancellation,
) -> Result<Client, RpcError> {
    let mut visited = HashSet::new();
    let mut rejected = Vec::new();
    let arguments = ["--version".into(), "--quiet".into()];
    #[cfg(windows)]
    let bundled = bundled_client();
    for path in candidates {
        cancellation.check()?;
        if !visited.insert(path.clone()) || !is_svn_executable(&path) {
            continue;
        }
        let mut client = Client {
            #[cfg(windows)]
            utf8: bundled.as_ref() == Some(&path) && windows::supports_utf8_manifest(),
            path,
            version: String::new(),
        };
        let result = run_client(
            &client,
            None,
            &arguments,
            None,
            Duration::from_secs(5),
            cancellation,
            ExitPolicy::Success,
        );
        match result {
            Ok(output) => {
                let version = output.trim();
                let mut fields = version.split('.');
                let major = fields.next().and_then(|field| field.parse::<u32>().ok());
                let minor = fields.next().and_then(|field| field.parse::<u32>().ok());
                if matches!(major.zip(minor), Some(version) if version >= (1, 14)) {
                    client.version = version.to_owned();
                    return Ok(client);
                }
                rejected.push(format!("{} ({version})", client.path.display()));
            }
            Err(error) if error.kind == "cancelled" => return Err(error),
            Err(error) => rejected.push(format!("{} ({})", client.path.display(), error.message)),
        }
    }
    if rejected.is_empty() {
        return Err(RpcError::new(
            "svn_unavailable",
            "Install Subversion 1.14 or newer.",
        ));
    }
    Err(RpcError::new(
        "svn_version",
        format!(
            "Subversion requires SVN 1.14 or newer. Checked {}.",
            rejected.join("; ")
        ),
    ))
}

pub fn version(cancellation: &Cancellation) -> Result<&'static str, RpcError> {
    Ok(&client(cancellation)?.version)
}

#[cfg(target_os = "macos")]
fn system_svn_paths() -> impl Iterator<Item = PathBuf> {
    ["/opt/homebrew/bin/svn", "/usr/local/bin/svn"]
        .into_iter()
        .map(PathBuf::from)
}

#[cfg(all(unix, not(target_os = "macos")))]
fn system_svn_paths() -> impl Iterator<Item = PathBuf> {
    ["/usr/bin/svn", "/usr/local/bin/svn"]
        .into_iter()
        .map(PathBuf::from)
}

#[cfg(windows)]
fn system_svn_paths() -> impl Iterator<Item = PathBuf> {
    ["ProgramW6432", "ProgramFiles", "ProgramFiles(x86)"]
        .into_iter()
        .filter_map(std::env::var_os)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .flat_map(|directory| {
            ["SlikSvn", "TortoiseSVN", "Subversion"]
                .map(|install| directory.join(install).join("bin").join("svn.exe"))
        })
}

#[cfg(unix)]
fn is_svn_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    // On macOS this executable is an Xcode stub, even when the tools are installed.
    (!cfg!(target_os = "macos") || path != Path::new("/usr/bin/svn"))
        && path
            .metadata()
            .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

#[cfg(windows)]
fn is_svn_executable(path: &Path) -> bool {
    path.is_file()
}

const OUTPUT_LIMIT: usize = 32 * 1024 * 1024;

pub(crate) fn command(args: &[OsString]) -> Result<Command, RpcError> {
    client(&Cancellation::default())?.command(args)
}

impl Client {
    fn command(&self, args: &[OsString]) -> Result<Command, RpcError> {
        #[cfg(windows)]
        if !self.utf8 {
            windows::validate_arguments(args)?;
        }
        let mut command = Command::new(&self.path);
        command.args(args).env_remove("LANGUAGE");
        #[cfg(unix)]
        command
            .env_remove("LC_ALL")
            .env("LANG", "C")
            .env("LC_MESSAGES", "C")
            .env("LC_CTYPE", svn_ctype());
        #[cfg(windows)]
        command.env("LC_ALL", "C.UTF-8");
        Ok(command)
    }
}

#[cfg(unix)]
fn svn_ctype() -> &'static str {
    static CTYPE: OnceLock<String> = OnceLock::new();
    CTYPE.get_or_init(|| {
        let inherited = ["LC_ALL", "LC_CTYPE", "LANG"]
            .into_iter()
            .filter_map(|variable| std::env::var(variable).ok())
            .filter(|locale| has_utf8_charmap(locale))
            .collect::<Vec<_>>();
        let locale = ["/usr/bin/locale", "/bin/locale"]
            .into_iter()
            .find(|program| Path::new(program).is_file());
        select_ctype(locale, &inherited)
    })
}

#[cfg(unix)]
fn has_utf8_charmap(locale: &str) -> bool {
    let locale = locale.split_once('@').map_or(locale, |(locale, _)| locale);
    let encoding = locale
        .rsplit_once('.')
        .map_or(locale, |(_, encoding)| encoding);
    encoding.eq_ignore_ascii_case("UTF-8") || encoding.eq_ignore_ascii_case("UTF8")
}

#[cfg(unix)]
#[allow(
    clippy::disallowed_methods,
    reason = "Probe the host's locale once on the provider worker, including when the provider itself links musl"
)]
fn select_ctype(program: Option<&str>, inherited: &[String]) -> String {
    const UTF8_FALLBACK: &str = "C.UTF-8";
    let Some(program) = program else {
        return inherited
            .first()
            .map(String::as_str)
            .unwrap_or(UTF8_FALLBACK)
            .to_owned();
    };
    let host_locale = |ctype: &str| {
        let mut command = Command::new(program);
        command
            .env_remove("LC_ALL")
            .env_remove("LANGUAGE")
            .env("LANG", "C")
            .env("LC_MESSAGES", "C")
            .env("LC_CTYPE", ctype);
        command
    };
    for candidate in
        inherited
            .iter()
            .map(String::as_str)
            .chain([UTF8_FALLBACK, "UTF-8", "en_US.UTF-8"])
    {
        if host_locale(candidate)
            .arg("charmap")
            .output()
            .is_ok_and(|output| {
                output.status.success()
                    && std::str::from_utf8(&output.stdout)
                        .is_ok_and(|output| has_utf8_charmap(output.trim()))
            })
        {
            return candidate.to_owned();
        }
    }
    // A host may have a single language-specific locale without an alias for any
    // of the usual UTF-8 names. `locale -a` reports the names accepted by that host.
    host_locale("C")
        .arg("-a")
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .and_then(|locales| {
            locales
                .lines()
                .find(|locale| has_utf8_charmap(locale))
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "C".to_owned())
}

#[cfg(windows)]
pub(crate) fn write_target_list(
    targets: &[OsString],
    writer: &mut impl Write,
    cancellation: &Cancellation,
) -> Result<(), RpcError> {
    let client = client(cancellation)?;
    for target in targets {
        let target = target.to_str().ok_or_else(binary_output)?;
        if target.contains(['\r', '\n', '\0']) {
            return Err(RpcError::new("invalid_params", "Invalid SVN target path."));
        }
        if client.utf8 {
            writer.write_all(target.as_bytes())?;
        } else {
            writer.write_all(&windows::encode_argument(target.as_ref())?)?;
        }
        writer.write_all(b"\n")?;
    }
    Ok(())
}

fn drain(
    mut reader: impl Read,
    limit_reached: &AtomicBool,
    limit: Option<usize>,
) -> std::io::Result<Vec<u8>> {
    let mut buffer = [0; 8192];
    let mut output = Vec::new();
    loop {
        let count = reader.read(&mut buffer)?;
        if count == 0 {
            return Ok(output);
        }
        if limit.is_some_and(|limit| count > limit - output.len()) {
            limit_reached.store(true, Ordering::Relaxed);
            return Ok(output);
        }
        output.extend_from_slice(&buffer[..count]);
    }
}

#[derive(Clone, Copy)]
enum ExitPolicy {
    Success,
    AllowMissingInfoTargets,
}

impl ExitPolicy {
    fn accepts_failure(self, status: ExitStatus, stderr: &str) -> bool {
        matches!(self, Self::AllowMissingInfoTargets)
            && status.code() == Some(1)
            && stderr.lines().filter(|line| line.starts_with("svn: E")).eq([
                "svn: E200009: Could not display info for all targets because some targets don't exist",
            ])
    }
}

pub(crate) fn info_allowing_missing_targets(
    root: &Path,
    targets: &[OsString],
    cancellation: &Cancellation,
) -> Result<String, RpcError> {
    let args = [
        "info",
        "--xml",
        "--depth",
        "empty",
        "--non-interactive",
        "--",
    ]
    .into_iter()
    .map(OsString::from)
    .chain(targets.iter().cloned())
    .collect::<Vec<_>>();
    cancellation.check()?;
    run_client(
        client(cancellation)?,
        Some(root),
        &args,
        None,
        Duration::from_secs(300),
        cancellation,
        ExitPolicy::AllowMissingInfoTargets,
    )
}

pub fn run(
    cwd: Option<&Path>,
    args: &[OsString],
    password: Option<&str>,
    timeout: Duration,
    cancellation: &Cancellation,
) -> Result<String, RpcError> {
    cancellation.check()?;
    run_client(
        client(cancellation)?,
        cwd,
        args,
        password,
        timeout,
        cancellation,
        ExitPolicy::Success,
    )
}

#[allow(
    clippy::disallowed_methods,
    reason = "The provider runs SVN on its worker threads and manages standard-library process groups and pipes"
)]
fn run_client(
    client: &Client,
    cwd: Option<&Path>,
    args: &[OsString],
    password: Option<&str>,
    timeout: Duration,
    cancellation: &Cancellation,
    exit_policy: ExitPolicy,
) -> Result<String, RpcError> {
    let stdout = run_client_bytes(
        client,
        cwd,
        args,
        password,
        timeout,
        cancellation,
        exit_policy,
        Some(OUTPUT_LIMIT),
    )?;
    match String::from_utf8(stdout) {
        Ok(output) => Ok(output),
        #[cfg(windows)]
        Err(error)
            if !client.utf8
                && !args.iter().any(|arg| arg == "--xml")
                && !args.first().is_some_and(|command| command == "cat") =>
        {
            windows::decode_output(error.as_bytes()).ok_or_else(binary_output)
        }
        Err(_) => Err(binary_output()),
    }
}

pub fn run_bytes(
    cwd: Option<&Path>,
    args: &[OsString],
    password: Option<&str>,
    timeout: Duration,
    cancellation: &Cancellation,
) -> Result<Vec<u8>, RpcError> {
    cancellation.check()?;
    run_client_bytes(
        client(cancellation)?,
        cwd,
        args,
        password,
        timeout,
        cancellation,
        ExitPolicy::Success,
        None,
    )
}

#[allow(
    clippy::disallowed_methods,
    reason = "The provider manages SVN process groups and pipes on its worker threads"
)]
fn run_client_bytes(
    client: &Client,
    cwd: Option<&Path>,
    args: &[OsString],
    password: Option<&str>,
    timeout: Duration,
    cancellation: &Cancellation,
    exit_policy: ExitPolicy,
    stdout_limit: Option<usize>,
) -> Result<Vec<u8>, RpcError> {
    cancellation.check()?;
    let mut command = client.command(args)?;
    command
        .stdin(if password.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    #[cfg(unix)]
    let mut child = {
        use std::os::unix::process::CommandExt as _;
        command.process_group(0).spawn()?
    };
    #[cfg(windows)]
    let (mut child, job) = windows::spawn(command)?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| RpcError::new("io", "Missing SVN output pipe."))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| RpcError::new("io", "Missing SVN error pipe."))?;
    let limit_reached = Arc::new(AtomicBool::new(false));
    let stdout = thread::spawn({
        let limit_reached = limit_reached.clone();
        move || drain(stdout, &limit_reached, stdout_limit)
    });
    let stderr = thread::spawn({
        let limit_reached = limit_reached.clone();
        move || drain(stderr, &limit_reached, Some(OUTPUT_LIMIT))
    });

    let result = (|| {
        if let Some(password) = password {
            let mut stdin = child
                .stdin
                .take()
                .ok_or_else(|| RpcError::new("io", "Missing SVN input pipe."))?;
            // SVN reads password input up to APR's native line ending.
            let newline: &[u8] = if cfg!(windows) { b"\r\n" } else { b"\n" };
            if let Err(error) = stdin
                .write_all(password.as_bytes())
                .and_then(|()| stdin.write_all(newline))
                && error.kind() != std::io::ErrorKind::BrokenPipe
            {
                return Err(error.into());
            }
        }
        let start = Instant::now();
        let mut poll_interval = Duration::from_millis(1);
        loop {
            if limit_reached.load(Ordering::Relaxed) {
                break Err(output_limit());
            }
            if stdout.is_finished()
                && stderr.is_finished()
                && let Some(status) = child.try_wait()?
            {
                break Ok(status);
            }
            cancellation.check()?;
            if start.elapsed() >= timeout {
                break Err(RpcError::new("timeout", "The SVN operation timed out."));
            }
            thread::sleep(poll_interval);
            poll_interval = (poll_interval * 2).min(Duration::from_millis(25));
        }
    })();
    #[cfg(windows)]
    drop(job);
    if let Err(error) = result {
        #[cfg(unix)]
        if unsafe { libc::killpg(child.id() as libc::pid_t, libc::SIGKILL) } != 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::ESRCH) {
                eprintln!("Unable to stop SVN process group: {error}");
            }
        }
        stop_and_reap(&mut child);
        return Err(error);
    }
    let status = result?;
    let stdout = stdout
        .join()
        .map_err(|_| RpcError::new("io", "Unable to read SVN output."))??;
    let stderr = stderr
        .join()
        .map_err(|_| RpcError::new("io", "Unable to read SVN errors."))??;
    if limit_reached.load(Ordering::Relaxed) {
        return Err(output_limit());
    }
    if !status.success() {
        let message = diagnostic_text(&stderr);
        if !exit_policy.accepts_failure(status, &message) {
            let message = match password {
                Some(secret) if !secret.is_empty() => message.replace(secret, "[redacted]"),
                _ => message.trim().to_owned(),
            };
            return Err(RpcError::svn(message, status.code()));
        }
    }
    Ok(stdout)
}

fn output_limit() -> RpcError {
    RpcError::new(
        "output_limit",
        "SVN returned too much output. Narrow the file or revision scope.",
    )
}

fn binary_output() -> RpcError {
    RpcError::new(
        "binary",
        "This output is binary or uses an unsupported text encoding.",
    )
}

fn diagnostic_text(output: &[u8]) -> String {
    #[cfg(windows)]
    if std::str::from_utf8(output).is_err()
        && let Some(text) = windows::decode_output(output)
    {
        return text;
    }
    String::from_utf8_lossy(output).into_owned()
}

fn stop_and_reap(child: &mut Child) {
    if let Err(error) = child.kill() {
        eprintln!("Unable to stop SVN process: {error}");
    }
    if let Err(error) = child.wait() {
        eprintln!("Unable to reap SVN process: {error}");
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt as _, sync::Mutex};

    // On Linux a concurrent fork can retain a writable script descriptor
    // until exec, which makes launching that fixture fail with ETXTBSY.
    static CHILD_PROCESS_TESTS: Mutex<()> = Mutex::new(());

    fn executable(path: &Path, script: &str) {
        fs::write(path, script).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[test]
    fn selects_the_first_compatible_subversion_client() {
        let _guard = CHILD_PROCESS_TESTS.lock().expect("process test lock");
        let directory = tempfile::tempdir().unwrap();
        let paths = ["broken", "old", "compatible"].map(|name| directory.path().join(name));
        for (path, script) in paths.iter().zip([
            "#!/bin/sh\nexit 1\n",
            "#!/bin/sh\necho 1.9.7\n",
            "#!/bin/sh\necho 1.14.5\n",
        ]) {
            executable(path, script);
        }
        let selected = select_client(paths.clone(), &Cancellation::default()).unwrap();
        assert_eq!(selected.path, paths[2]);
        let error = select_client(paths[..2].iter().cloned(), &Cancellation::default())
            .err()
            .expect("all clients were rejected");
        assert_eq!(error.kind, "svn_version");
        assert!(error.message.contains("1.9.7"));
    }

    #[test]
    fn uses_utf8_locales_supported_by_the_host() {
        let _guard = CHILD_PROCESS_TESTS.lock().expect("process test lock");
        let directory = tempfile::tempdir().unwrap();
        let locale = directory.path().join("locale");
        executable(
            &locale,
            r#"#!/bin/sh
case "$1:$LC_CTYPE" in
    charmap:zh_CN.UTF-8) printf 'UTF-8\n';;
    -a:C) printf 'C\nPOSIX\ntr_TR.utf8\n';;
    *) printf 'ANSI_X3.4-1968\n';;
esac
"#,
        );
        let locale = locale.to_str();
        assert_eq!(select_ctype(locale, &["zh_CN.UTF-8".into()]), "zh_CN.UTF-8");
        assert_eq!(select_ctype(locale, &[]), "tr_TR.utf8");
    }

    #[test]
    fn terminates_commands_when_either_stream_exceeds_the_limit() {
        let _guard = CHILD_PROCESS_TESTS.lock().expect("process test lock");
        let directory = tempfile::tempdir().unwrap();
        let client = Client {
            path: directory.path().join("svn"),
            version: "1.14.5".into(),
        };
        executable(
            &client.path,
            r#"#!/bin/sh
if [ "$1" = "stderr" ]; then
    dd if=/dev/zero bs=1048576 count=33 >&2
else
    dd if=/dev/zero bs=1048576 count=33
fi
sleep 30
"#,
        );
        for stream in ["stdout", "stderr"] {
            let error = run_client(
                &client,
                None,
                &[stream.into()],
                None,
                Duration::from_secs(10),
                &Cancellation::default(),
                ExitPolicy::Success,
            )
            .expect_err("limit exceeded");
            assert_eq!(error.kind, "output_limit");
        }
    }

    #[test]
    fn accepts_partial_info_xml_when_a_target_disappears() {
        let _guard = CHILD_PROCESS_TESTS.lock().expect("process test lock");
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        run_test_svn("svnadmin", root, &["create".into(), "repo".into()]);
        let repo_url = format!("file://{}/repo", root.display());
        run_test_svn(
            "svn",
            root,
            &["checkout".into(), repo_url.into(), "working".into()],
        );
        let working = root.join("working");
        fs::create_dir(working.join("directory")).unwrap();
        run_test_svn("svn", &working, &["add".into(), "directory".into()]);
        run_test_svn(
            "svn",
            &working,
            &["commit".into(), "-m".into(), "test".into()],
        );
        run_test_svn("svn", &working, &["delete".into(), "directory".into()]);

        let output = info_allowing_missing_targets(
            &working,
            &["directory@".into(), "removed@".into()],
            &Cancellation::default(),
        )
        .unwrap();
        let document = roxmltree::Document::parse(&output).unwrap();
        let entry = document.root_element().first_element_child().unwrap();
        assert_eq!(entry.attribute("path"), Some("directory"));
        assert_eq!(entry.attribute("kind"), Some("dir"));
        assert!(entry.next_sibling_element().is_none());
    }

    #[allow(
        clippy::disallowed_methods,
        reason = "The test creates a local SVN fixture"
    )]
    fn run_test_svn(executable: &str, root: &Path, args: &[OsString]) {
        let output = Command::new(executable)
            .args(args)
            .current_dir(root)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[cfg(windows)]
mod windows {
    use super::{Child, Command, OsString, RpcError, stop_and_reap};
    use std::{
        ffi::OsStr,
        io,
        os::windows::{
            ffi::OsStrExt as _,
            io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle},
            process::CommandExt as _,
        },
        ptr,
    };
    use windows_sys::Win32::{
        Globalization::{
            CP_ACP, CP_UTF8, GetACP, MB_ERR_INVALID_CHARS, MultiByteToWideChar,
            WC_NO_BEST_FIT_CHARS, WideCharToMultiByte,
        },
        System::{
            JobObjects::{
                AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
                SetInformationJobObject,
            },
            SystemInformation::OSVERSIONINFOW,
            Threading::CREATE_NO_WINDOW,
        },
    };

    pub(super) fn supports_utf8_manifest() -> bool {
        use windows_sys::Wdk::System::SystemServices::RtlGetVersion;

        let mut version = OSVERSIONINFOW {
            dwOSVersionInfoSize: size_of::<OSVERSIONINFOW>() as u32,
            ..Default::default()
        };
        let status = unsafe { RtlGetVersion(&mut version) };
        status == 0 && (version.dwMajorVersion, version.dwBuildNumber) >= (10, 18362)
    }

    pub(super) fn validate_arguments(args: &[OsString]) -> Result<(), RpcError> {
        for argument in args
            .iter()
            .filter(|argument| !argument.as_encoded_bytes().is_ascii())
        {
            encode_argument(argument)?;
        }
        Ok(())
    }

    pub(super) fn encode_argument(argument: &OsStr) -> Result<Vec<u8>, RpcError> {
        if argument.as_encoded_bytes().is_ascii() {
            return Ok(argument.as_encoded_bytes().to_vec());
        }
        let code_page = unsafe { GetACP() };
        let wide = argument.encode_wide().collect::<Vec<_>>();
        let mut encoded = vec![0; wide.len() * 4];
        let mut replaced = 0;
        let (flags, replaced_ptr) = if matches!(code_page, CP_UTF8 | 54936) {
            (0, ptr::null_mut())
        } else {
            (WC_NO_BEST_FIT_CHARS, &mut replaced as *mut _)
        };
        let written = unsafe {
            WideCharToMultiByte(
                code_page,
                flags,
                wide.as_ptr(),
                wide.len() as i32,
                encoded.as_mut_ptr(),
                encoded.len() as i32,
                ptr::null(),
                replaced_ptr,
            )
        };
        if written == 0 || replaced != 0 {
            return Err(RpcError::new(
                "svn_encoding",
                "This SVN client cannot represent the path or argument with the Windows system code page. Use the Subversion client bundled with Wu Plus.",
            ));
        }
        encoded.truncate(written as usize);
        Ok(encoded)
    }

    #[allow(
        clippy::disallowed_methods,
        reason = "Windows Job Object assignment needs the standard-library child process handle"
    )]
    pub(super) fn spawn(mut command: Command) -> io::Result<(Child, OwnedHandle)> {
        let handle = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        let job = unsafe { OwnedHandle::from_raw_handle(handle) };
        let mut information = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        information.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let configured = unsafe {
            SetInformationJobObject(
                job.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                ptr::from_ref(&information).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if configured == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut child = command.creation_flags(CREATE_NO_WINDOW).spawn()?;
        // As with the IDE's process wrapper, assign immediately while SVN is starting up.
        if unsafe { AssignProcessToJobObject(job.as_raw_handle(), child.as_raw_handle()) } == 0 {
            let error = io::Error::last_os_error();
            if !child.try_wait().is_ok_and(|status| status.is_some()) {
                stop_and_reap(&mut child);
                return Err(error);
            }
        }
        Ok((child, job))
    }

    pub(super) fn decode_output(output: &[u8]) -> Option<String> {
        let length = i32::try_from(output.len()).ok()?;
        let size = unsafe {
            MultiByteToWideChar(
                CP_ACP,
                MB_ERR_INVALID_CHARS,
                output.as_ptr(),
                length,
                ptr::null_mut(),
                0,
            )
        };
        if size <= 0 {
            return None;
        }
        let mut decoded = vec![0; size as usize];
        let written = unsafe {
            MultiByteToWideChar(
                CP_ACP,
                MB_ERR_INVALID_CHARS,
                output.as_ptr(),
                length,
                decoded.as_mut_ptr(),
                size,
            )
        };
        (written == size)
            .then(|| String::from_utf16(&decoded).ok())
            .flatten()
    }
}
