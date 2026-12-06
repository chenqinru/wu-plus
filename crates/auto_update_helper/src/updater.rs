use std::{
    collections::HashSet,
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result};

#[cfg(target_os = "windows")]
use std::{
    ffi::OsString,
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        fs::{MetadataExt, OpenOptionsExt},
    },
};
#[cfg(target_os = "windows")]
use windows::{
    Win32::{
        Foundation::{
            CloseHandle, ERROR_INVALID_PARAMETER, ERROR_MORE_DATA, HWND, LPARAM, WAIT_FAILED,
            WAIT_OBJECT_0, WAIT_TIMEOUT, WPARAM,
        },
        Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT,
        System::RestartManager::{
            CCH_RM_SESSION_KEY, RmEndSession, RmGetList, RmRegisterResources, RmShutdown,
            RmStartSession,
        },
        System::Threading::{
            OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
            PROCESS_SYNCHRONIZE, QueryFullProcessImageNameW, WaitForSingleObject,
        },
        UI::WindowsAndMessaging::PostMessageW,
    },
    core::{PCWSTR, PWSTR},
};

#[cfg(target_os = "windows")]
use crate::windows_impl::WM_JOB_UPDATED;

const SVN_PROVIDER: &str = "wu-plus-subversion-provider.exe";
const SVN_CLIENT_DIR: &str = "subversion";
const STAGING_DIR: &str = "install";
const BACKUP_DIR: &str = "old";
const APPLIED_MARKER: &str = "old-applied";
const FILE_RETRY_TIMEOUT: Duration = Duration::from_secs(5);
const FILE_RETRY_INTERVAL: Duration = Duration::from_millis(50);
#[cfg(target_os = "windows")]
const UPDATE_LOCK: &str = "tools/auto_update.lock";

pub(crate) enum Job {
    CreateDirectory(&'static str),
    CreateDirectoryIfStaged {
        path: &'static str,
        staged: &'static str,
    },
    Move {
        source: &'static str,
        destination: &'static str,
        required: bool,
    },
    ReplaceSvnClient,
}

enum FileChange {
    CreateDirectory(PathBuf),
    RemoveDirectory(PathBuf),
    Move {
        source: PathBuf,
        destination: PathBuf,
    },
}

fn move_path(source: &Path, destination: &Path) -> Result<()> {
    anyhow::ensure!(
        !destination.try_exists()?,
        "Cannot overwrite {} during update",
        destination.display()
    );
    fs::rename(source, destination).with_context(|| {
        format!(
            "Failed to move {} to {}",
            source.display(),
            destination.display()
        )
    })
}

impl FileChange {
    fn run(&self) -> Result<()> {
        match self {
            Self::CreateDirectory(path) => {
                fs::create_dir(path).with_context(|| format!("Failed to create {}", path.display()))
            }
            Self::RemoveDirectory(path) => {
                fs::remove_dir(path).with_context(|| format!("Failed to remove {}", path.display()))
            }
            Self::Move {
                source,
                destination,
            } => move_path(source, destination),
        }
    }

    fn reverse(self) -> Self {
        match self {
            Self::CreateDirectory(path) => Self::RemoveDirectory(path),
            Self::RemoveDirectory(path) => Self::CreateDirectory(path),
            Self::Move {
                source,
                destination,
            } => Self::Move {
                source: destination,
                destination: source,
            },
        }
    }

    fn apply(self, undo: &mut Vec<Self>) -> Result<()> {
        retry_file_change(|| self.run())?;
        undo.push(self.reverse());
        Ok(())
    }
}

fn retry_file_change(mut operation: impl FnMut() -> Result<()>) -> Result<()> {
    let started = Instant::now();
    loop {
        match operation() {
            Ok(()) => return Ok(()),
            Err(error) => {
                let retryable = error.downcast_ref::<io::Error>().is_some_and(|error| {
                    matches!(
                        error.kind(),
                        io::ErrorKind::PermissionDenied
                            | io::ErrorKind::WouldBlock
                            | io::ErrorKind::ResourceBusy
                    ) || cfg!(windows) && matches!(error.raw_os_error(), Some(32 | 33))
                });
                if !retryable || started.elapsed() >= FILE_RETRY_TIMEOUT {
                    return Err(error);
                }
                std::thread::sleep(FILE_RETRY_INTERVAL);
            }
        }
    }
}

impl Job {
    const fn move_file(source: &'static str, destination: &'static str) -> Self {
        Self::Move {
            source,
            destination,
            required: true,
        }
    }

    const fn move_if_exists(source: &'static str, destination: &'static str) -> Self {
        Self::Move {
            source,
            destination,
            required: false,
        }
    }

    fn apply(&self, app_dir: &Path, undo: &mut Vec<FileChange>) -> Result<()> {
        let change = match *self {
            Self::CreateDirectory(path) => FileChange::CreateDirectory(app_dir.join(path)),
            Self::CreateDirectoryIfStaged { path, staged } => {
                let path = app_dir.join(path);
                if !app_dir.join(staged).try_exists()? || path.is_dir() {
                    return Ok(());
                }
                FileChange::CreateDirectory(path)
            }
            Self::Move {
                source,
                destination,
                required,
            } => {
                let source = app_dir.join(source);
                let destination = app_dir.join(destination);
                if !required && !source.try_exists()? {
                    return Ok(());
                }
                FileChange::Move {
                    source,
                    destination,
                }
            }
            Self::ReplaceSvnClient => return replace_svn_client(app_dir, undo),
        };
        change.apply(undo)
    }
}

#[derive(Default)]
struct DirectoryContents {
    directories: Vec<PathBuf>,
    files: Vec<PathBuf>,
}

impl DirectoryContents {
    fn read(root: &Path) -> Result<Self> {
        let mut contents = Self::default();
        match fs::symlink_metadata(root) {
            Ok(metadata) if metadata.is_dir() && !is_link(&metadata) => {
                contents.read_directory(root, Path::new(""))?;
            }
            Ok(_) => anyhow::bail!("Expected a regular update directory at {}", root.display()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        Ok(contents)
    }

    fn read_directory(&mut self, root: &Path, relative: &Path) -> Result<()> {
        for entry in fs::read_dir(root.join(relative))? {
            let entry = entry?;
            let path = relative.join(entry.file_name());
            let metadata = fs::symlink_metadata(entry.path())?;
            anyhow::ensure!(
                !is_link(&metadata),
                "Unexpected link in the SVN runtime at {}",
                entry.path().display()
            );
            if metadata.is_dir() {
                self.directories.push(path.clone());
                self.read_directory(root, &path)?;
            } else if metadata.is_file() {
                self.files.push(path);
            } else {
                anyhow::bail!("Unexpected update entry at {}", entry.path().display());
            }
        }
        Ok(())
    }
}

fn is_link(metadata: &fs::Metadata) -> bool {
    #[cfg(target_os = "windows")]
    {
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
    }
    #[cfg(not(target_os = "windows"))]
    metadata.file_type().is_symlink()
}

fn replace_svn_client(app_dir: &Path, undo: &mut Vec<FileChange>) -> Result<()> {
    let live = app_dir.join(SVN_CLIENT_DIR);
    let staged = app_dir.join(STAGING_DIR).join(SVN_CLIENT_DIR);
    let backup = app_dir.join(BACKUP_DIR).join(SVN_CLIENT_DIR);
    let previous = DirectoryContents::read(&live)?;
    let next = DirectoryContents::read(&staged)?;

    // Windows can block renaming a directory while its descendants are open.
    // Keep existing directories and move the contents with the same undo log as the application.
    if !live.try_exists()? {
        FileChange::CreateDirectory(live.clone()).apply(undo)?;
    }
    FileChange::CreateDirectory(backup.clone()).apply(undo)?;
    for directory in &previous.directories {
        FileChange::CreateDirectory(backup.join(directory)).apply(undo)?;
    }
    for file in previous.files {
        FileChange::Move {
            source: live.join(&file),
            destination: backup.join(file),
        }
        .apply(undo)?;
    }
    let staged_files: HashSet<_> = next.files.iter().map(PathBuf::as_path).collect();
    for directory in previous.directories.into_iter().rev() {
        if directory
            .ancestors()
            .any(|parent| staged_files.contains(parent))
        {
            FileChange::RemoveDirectory(live.join(directory)).apply(undo)?;
        }
    }
    for directory in next.directories {
        let directory = live.join(directory);
        if !directory.is_dir() {
            FileChange::CreateDirectory(directory).apply(undo)?;
        }
    }
    for file in next.files {
        FileChange::Move {
            source: staged.join(&file),
            destination: live.join(file),
        }
        .apply(undo)?;
    }
    Ok(())
}

pub(crate) static JOBS: &[Job] = &[
    Job::CreateDirectory(BACKUP_DIR),
    Job::move_file("Wu.exe", "old/Wu.exe"),
    Job::CreateDirectory("old/bin"),
    Job::move_file("bin/wu-plus.exe", "old/bin/wu-plus.exe"),
    Job::move_file("bin/wu-plus", "old/bin/wu-plus"),
    Job::move_if_exists("OpenConsole.exe", "old/OpenConsole.exe"),
    Job::CreateDirectory("old/x64"),
    Job::CreateDirectory("old/arm64"),
    Job::move_if_exists("x64/OpenConsole.exe", "old/x64/OpenConsole.exe"),
    Job::move_if_exists("arm64/OpenConsole.exe", "old/arm64/OpenConsole.exe"),
    Job::move_file("conpty.dll", "old/conpty.dll"),
    Job::move_if_exists(SVN_PROVIDER, "old/wu-plus-subversion-provider.exe"),
    Job::move_file("install/Wu.exe", "Wu.exe"),
    Job::move_file("install/bin/wu-plus.exe", "bin/wu-plus.exe"),
    Job::move_file("install/bin/wu-plus", "bin/wu-plus"),
    Job::CreateDirectoryIfStaged {
        path: "x64",
        staged: "install/x64",
    },
    Job::CreateDirectoryIfStaged {
        path: "arm64",
        staged: "install/arm64",
    },
    Job::move_if_exists("install/x64/OpenConsole.exe", "x64/OpenConsole.exe"),
    Job::move_if_exists("install/arm64/OpenConsole.exe", "arm64/OpenConsole.exe"),
    Job::move_file("install/wu-plus-subversion-provider.exe", SVN_PROVIDER),
    Job::ReplaceSvnClient,
    Job::move_file("install/conpty.dll", "conpty.dll"),
];

fn apply_update_files(app_dir: &Path, mut job_updated: impl FnMut()) -> Result<()> {
    // The marker is outside the backup: a partial cleanup must leave proof
    // that the remaining files belong to an already applied update.
    remove_applied_backup(app_dir).context("Could not clear the previous update backup")?;

    let staged = app_dir.join(STAGING_DIR);
    for component in [
        staged.join(SVN_PROVIDER),
        staged.join(SVN_CLIENT_DIR).join("svn.exe"),
    ] {
        anyhow::ensure!(
            component.is_file(),
            "Missing update file {}",
            component.display()
        );
    }

    let mut undo = Vec::new();
    let result: Result<()> = (|| {
        for job in JOBS {
            job.apply(app_dir, &mut undo)?;
            job_updated();
        }
        fs::File::create_new(app_dir.join(APPLIED_MARKER))
            .context("Could not record the applied update")?;
        Ok(())
    })();

    if let Err(error) = result {
        let mut rollback_errors = Vec::new();
        for operation in undo.into_iter().rev() {
            if let Err(error) = retry_file_change(|| operation.run()) {
                rollback_errors.push(format!("{error:#}"));
            }
        }
        if !rollback_errors.is_empty() {
            return Err(error.context(format!(
                "Autoupdate rollback incomplete; any remaining backup is in {}: {}",
                app_dir.join(BACKUP_DIR).display(),
                rollback_errors.join("; ")
            )));
        }
        return Err(error.context("Autoupdate could not be applied"));
    }

    for name in ["updates", STAGING_DIR] {
        let directory = app_dir.join(name);
        if let Err(error) = fs::remove_dir_all(&directory)
            && error.kind() != io::ErrorKind::NotFound
        {
            log::warn!(
                "Failed to remove {} after update: {error}",
                directory.display()
            );
        }
    }
    if let Err(error) = remove_applied_backup(app_dir) {
        log::warn!("Failed to remove the previous installation after update: {error:#}");
    }
    Ok(())
}

fn remove_applied_backup(app_dir: &Path) -> Result<()> {
    let marker = app_dir.join(APPLIED_MARKER);
    if marker.try_exists()? {
        let backup = app_dir.join(BACKUP_DIR);
        if let Err(error) = fs::remove_dir_all(&backup)
            && error.kind() != io::ErrorKind::NotFound
        {
            return Err(error).with_context(|| format!("Could not remove {}", backup.display()));
        }
        fs::remove_file(&marker)
            .with_context(|| format!("Could not remove {}", marker.display()))?;
    }
    Ok(())
}

/// Attempts to use Windows Restart Manager to release file handles held by other processes
/// (e.g., Explorer.exe) on the files we need to move during the update.
///
/// This is a best-effort operation - if it fails, we'll still try the update and rely on
/// the retry logic.
#[cfg(target_os = "windows")]
fn release_file_handles(app_dir: &Path) -> Result<()> {
    let mut files_to_release = [
        "Wu.exe",
        "bin/wu-plus.exe",
        "bin/wu-plus",
        "conpty.dll",
        "OpenConsole.exe",
        "x64/OpenConsole.exe",
        "arm64/OpenConsole.exe",
        SVN_PROVIDER,
    ]
    .map(|path| app_dir.join(path))
    .to_vec();

    let svn_client = app_dir.join(SVN_CLIENT_DIR);
    files_to_release.extend(
        DirectoryContents::read(&svn_client)?
            .files
            .into_iter()
            .map(|file| svn_client.join(file)),
    );

    log::info!("Attempting to release file handles using Restart Manager...");

    let mut session: u32 = 0;
    let mut session_key = [0u16; CCH_RM_SESSION_KEY as usize + 1];

    // Start a Restart Manager session
    let err = unsafe {
        RmStartSession(
            &mut session,
            Some(0),
            PWSTR::from_raw(session_key.as_mut_ptr()),
        )
    };
    if err.is_err() {
        anyhow::bail!("RmStartSession failed: {err:?}");
    }

    // Ensure we end the session when done
    let _session_guard = scopeguard::guard(session, |s| {
        let error = unsafe { RmEndSession(s) };
        if error.is_err() {
            log::warn!("RmEndSession failed: {error:?}");
        }
    });

    // Convert paths to wide strings for Windows API
    let wide_paths: Vec<Vec<u16>> = files_to_release
        .iter()
        .filter(|p| p.exists())
        .map(|p| {
            p.as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect()
        })
        .collect();

    if wide_paths.is_empty() {
        log::info!("No files to release handles for");
        return Ok(());
    }

    let pcwstr_paths: Vec<PCWSTR> = wide_paths
        .iter()
        .map(|p| PCWSTR::from_raw(p.as_ptr()))
        .collect();

    // Register the files we want to modify
    let err = unsafe { RmRegisterResources(session, Some(&pcwstr_paths), None, None) };
    if err.is_err() {
        anyhow::bail!("RmRegisterResources failed: {err:?}");
    }

    // Check if any processes are using these files
    let mut needed: u32 = 0;
    let mut count: u32 = 0;
    let mut reboot_reasons: u32 = 0;
    let error = unsafe { RmGetList(session, &mut needed, &mut count, None, &mut reboot_reasons) };
    if error.is_err() && error != ERROR_MORE_DATA {
        anyhow::bail!("RmGetList failed: {error:?}");
    }

    if needed == 0 {
        log::info!("No processes are holding handles to the files");
        return Ok(());
    }

    log::info!(
        "{} process(es) are holding handles to the files, requesting release...",
        needed
    );

    // Request processes to release their handles
    // RmShutdown with flags=0 asks applications to release handles gracefully
    // For Explorer, this typically releases icon cache handles without closing Explorer
    let err = unsafe { RmShutdown(session, 0, None) };
    if err.is_err() {
        anyhow::bail!("RmShutdown failed: {:?}", err);
    }

    log::info!("Successfully requested handle release");
    Ok(())
}

#[cfg(target_os = "windows")]
#[allow(clippy::disallowed_methods, reason = "doesn't run in the main binary")]
fn zed_launch_command(app_dir: &Path, launch_arguments: &[OsString]) -> std::process::Command {
    let mut command = std::process::Command::new(app_dir.join("Wu.exe"));
    command.args(launch_arguments);
    command
}

#[cfg(target_os = "windows")]
pub(crate) fn wait_for_application_exit(app_dir: &Path, pid: u32) -> Result<()> {
    let process = match unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            false,
            pid,
        )
    } {
        Ok(process) => process,
        Err(error) if error.code() == ERROR_INVALID_PARAMETER.to_hresult() => return Ok(()),
        Err(error) => return Err(error).context("Could not open the exiting Wu Plus process"),
    };
    let _process_guard = scopeguard::guard(process, |process| {
        if let Err(error) = unsafe { CloseHandle(process) } {
            log::warn!("Could not close the Wu Plus process handle: {error}");
        }
    });
    let mut image = vec![0u16; 32_768];
    let mut size = image.len() as u32;
    if let Err(error) = unsafe {
        QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            PWSTR::from_raw(image.as_mut_ptr()),
            &mut size,
        )
    } {
        if unsafe { WaitForSingleObject(process, 0) } == WAIT_OBJECT_0 {
            return Ok(());
        }
        return Err(error).context("Could not identify the exiting Wu Plus process");
    }
    image.truncate(size as usize);
    let image = PathBuf::from(OsString::from_wide(&image));
    if fs::canonicalize(image)? != fs::canonicalize(app_dir.join("Wu.exe"))? {
        // The process ID may have been reused after Wu Plus exited.
        return Ok(());
    }
    match unsafe { WaitForSingleObject(process, 30_000) } {
        WAIT_OBJECT_0 => Ok(()),
        WAIT_TIMEOUT => anyhow::bail!("Wu Plus did not exit before the update timeout"),
        WAIT_FAILED => {
            Err(io::Error::last_os_error()).context("Could not wait for Wu Plus to exit")
        }
        status => anyhow::bail!("Unexpected result while waiting for Wu Plus to exit: {status:?}"),
    }
}

#[cfg(target_os = "windows")]
pub(crate) fn perform_update(
    app_dir: &Path,
    hwnd: Option<isize>,
    launch: bool,
    launch_arguments: &[OsString],
) -> Result<()> {
    let hwnd = hwnd.map(|ptr| HWND(ptr as _));

    // Setup also opens this file exclusively before it can write the staging
    // directory. A handle lock works across processes and Windows sessions.
    let update_lock = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(0)
        .open(app_dir.join(UPDATE_LOCK))
        .context("Could not lock the Wu Plus installation for update")?;

    // Try to release file handles before starting the update
    if let Err(e) = release_file_handles(app_dir) {
        log::warn!("Restart Manager failed (will continue anyway): {}", e);
    }

    apply_update_files(app_dir, || {
        if let Some(hwnd) = hwnd
            && let Err(error) =
                unsafe { PostMessageW(Some(hwnd), WM_JOB_UPDATED, WPARAM(0), LPARAM(0)) }
        {
            log::warn!("Could not report updater progress: {error}");
        }
    })?;
    drop(update_lock);

    if launch {
        #[allow(clippy::disallowed_methods, reason = "doesn't run in the main binary")]
        let _child = zed_launch_command(app_dir, launch_arguments)
            .spawn()
            .context("Failed to launch Wu after update")?;
    }
    log::info!("Update completed successfully");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arrange_installation(app_dir: &Path, with_old_svn: bool) -> Result<()> {
        for name in [
            "bin",
            "x64",
            "install/bin",
            "install/x64",
            "install/subversion",
        ] {
            fs::create_dir_all(app_dir.join(name))?;
        }
        for name in [
            "Wu.exe",
            "bin/wu-plus.exe",
            "bin/wu-plus",
            "conpty.dll",
            "x64/OpenConsole.exe",
        ] {
            fs::write(app_dir.join(name), "old")?;
            fs::write(app_dir.join(STAGING_DIR).join(name), "new")?;
        }
        fs::write(app_dir.join("x64/keep.txt"), "old")?;
        if with_old_svn {
            fs::create_dir(app_dir.join(SVN_CLIENT_DIR))?;
            fs::write(app_dir.join(SVN_PROVIDER), "old")?;
            fs::write(app_dir.join("subversion/svn.exe"), "old")?;
            fs::write(app_dir.join("subversion/obsolete.dll"), "old")?;
        }
        fs::write(app_dir.join(STAGING_DIR).join(SVN_PROVIDER), "new")?;
        fs::write(app_dir.join("install/subversion/svn.exe"), "new")?;
        Ok(())
    }

    #[test]
    fn replaces_provider_and_entire_client_directory() -> Result<()> {
        for with_old_svn in [true, false] {
            let directory = tempfile::tempdir()?;
            let app_dir = directory.path();
            arrange_installation(app_dir, with_old_svn)?;
            let mut completed = 0;
            apply_update_files(app_dir, || completed += 1)?;
            assert_eq!(completed, JOBS.len());
            assert_eq!(fs::read_to_string(app_dir.join("Wu.exe"))?, "new");
            assert_eq!(fs::read_to_string(app_dir.join(SVN_PROVIDER))?, "new");
            assert_eq!(
                fs::read_to_string(app_dir.join("subversion/svn.exe"))?,
                "new"
            );
            assert!(!app_dir.join("subversion/obsolete.dll").try_exists()?);
            assert_eq!(fs::read_to_string(app_dir.join("x64/keep.txt"))?, "old");
            assert!(!app_dir.join(STAGING_DIR).try_exists()?);
            assert!(!app_dir.join(BACKUP_DIR).try_exists()?);
        }
        Ok(())
    }

    #[test]
    fn replaces_svn_files_across_nested_path_type_changes() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let app_dir = directory.path();
        arrange_installation(app_dir, true)?;
        fs::create_dir_all(app_dir.join("subversion/component/nested"))?;
        fs::write(app_dir.join("subversion/component/nested/old.dll"), "old")?;
        fs::write(app_dir.join("install/subversion/component"), "new file")?;
        fs::create_dir(app_dir.join("install/subversion/obsolete.dll"))?;
        fs::write(
            app_dir.join("install/subversion/obsolete.dll/library.dll"),
            "new library",
        )?;

        fs::remove_file(app_dir.join("install/conpty.dll"))?;
        assert!(apply_update_files(app_dir, || {}).is_err());
        assert_eq!(
            fs::read_to_string(app_dir.join("subversion/component/nested/old.dll"))?,
            "old"
        );
        assert_eq!(
            fs::read_to_string(app_dir.join("subversion/obsolete.dll"))?,
            "old"
        );

        fs::write(app_dir.join("install/conpty.dll"), "new")?;
        apply_update_files(app_dir, || {})?;
        assert_eq!(
            fs::read_to_string(app_dir.join("subversion/component"))?,
            "new file"
        );
        assert_eq!(
            fs::read_to_string(app_dir.join("subversion/obsolete.dll/library.dll"))?,
            "new library"
        );
        Ok(())
    }

    #[test]
    fn restores_svn_when_a_later_move_fails() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let app_dir = directory.path();
        arrange_installation(app_dir, true)?;
        fs::remove_file(app_dir.join("install/conpty.dll"))?;
        assert!(apply_update_files(app_dir, || {}).is_err());
        assert_eq!(fs::read_to_string(app_dir.join("Wu.exe"))?, "old");
        assert_eq!(fs::read_to_string(app_dir.join("conpty.dll"))?, "old");
        assert_eq!(fs::read_to_string(app_dir.join(SVN_PROVIDER))?, "old");
        assert_eq!(
            fs::read_to_string(app_dir.join("subversion/svn.exe"))?,
            "old"
        );
        assert_eq!(
            fs::read_to_string(app_dir.join("subversion/obsolete.dll"))?,
            "old"
        );
        assert_eq!(fs::read_to_string(app_dir.join("x64/keep.txt"))?, "old");
        assert_eq!(
            fs::read_to_string(app_dir.join(STAGING_DIR).join(SVN_PROVIDER))?,
            "new"
        );
        assert_eq!(
            fs::read_to_string(app_dir.join("install/subversion/svn.exe"))?,
            "new"
        );
        assert!(!app_dir.join(BACKUP_DIR).try_exists()?);

        fs::write(app_dir.join("install/conpty.dll"), "new")?;
        apply_update_files(app_dir, || {})?;
        assert_eq!(fs::read_to_string(app_dir.join(SVN_PROVIDER))?, "new");
        Ok(())
    }

    #[test]
    fn only_discards_a_backup_marked_as_applied() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let app_dir = directory.path();
        arrange_installation(app_dir, true)?;
        fs::create_dir(app_dir.join(BACKUP_DIR))?;
        fs::write(app_dir.join("old/Wu.exe"), "backup")?;

        assert!(apply_update_files(app_dir, || {}).is_err());
        assert_eq!(fs::read_to_string(app_dir.join("old/Wu.exe"))?, "backup");
        assert_eq!(fs::read_to_string(app_dir.join("Wu.exe"))?, "old");

        fs::File::create_new(app_dir.join(APPLIED_MARKER))?;
        apply_update_files(app_dir, || {})?;
        assert!(!app_dir.join(APPLIED_MARKER).try_exists()?);
        assert!(!app_dir.join(BACKUP_DIR).try_exists()?);
        assert_eq!(fs::read_to_string(app_dir.join("Wu.exe"))?, "new");
        Ok(())
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn leaves_staged_files_alone_while_setup_owns_the_lock() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let app_dir = directory.path();
        arrange_installation(app_dir, true)?;
        fs::create_dir(app_dir.join("tools"))?;
        let _setup_lock = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .share_mode(0)
            .open(app_dir.join(UPDATE_LOCK))?;

        let result = perform_update(app_dir, None, false, &[]);
        assert!(result.is_err_and(|error| {
            error.to_string() == "Could not lock the Wu Plus installation for update"
        }));
        assert_eq!(fs::read_to_string(app_dir.join(SVN_PROVIDER))?, "old");
        assert_eq!(
            fs::read_to_string(app_dir.join(STAGING_DIR).join(SVN_PROVIDER))?,
            "new"
        );
        assert!(!app_dir.join(BACKUP_DIR).try_exists()?);
        Ok(())
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn updates_with_the_svn_client_directory_open() -> Result<()> {
        use windows::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_READ, FILE_SHARE_WRITE,
        };

        let directory = tempfile::tempdir()?;
        let app_dir = directory.path();
        arrange_installation(app_dir, true)?;
        let _held_directory = fs::OpenOptions::new()
            .read(true)
            .share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE).0)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0)
            .open(app_dir.join(SVN_CLIENT_DIR))?;

        apply_update_files(app_dir, || {})?;
        assert_eq!(
            fs::read_to_string(app_dir.join("subversion/svn.exe"))?,
            "new"
        );
        Ok(())
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn rollback_retries_a_temporarily_locked_svn_backup() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let app_dir = directory.path();
        arrange_installation(app_dir, true)?;
        fs::remove_file(app_dir.join("install/conpty.dll"))?;

        let mut completed = 0;
        let mut backup_lock = None;
        let result = apply_update_files(app_dir, || {
            completed += 1;
            if completed == JOBS.len() - 1 {
                backup_lock = Some(
                    fs::OpenOptions::new()
                        .read(true)
                        .share_mode(0)
                        .open(app_dir.join("old/subversion/svn.exe"))
                        .map(|file| {
                            std::thread::spawn(move || {
                                std::thread::sleep(Duration::from_millis(200));
                                drop(file);
                            })
                        }),
                );
            }
        });
        backup_lock
            .context("The SVN client replacement did not run")??
            .join()
            .map_err(|_| anyhow::anyhow!("Could not release the SVN backup lock"))?;
        let Err(error) = result else {
            anyhow::bail!("The update succeeded without the staged conpty.dll");
        };
        assert_eq!(error.to_string(), "Autoupdate could not be applied");
        assert_eq!(
            fs::read_to_string(app_dir.join("subversion/svn.exe"))?,
            "old"
        );
        Ok(())
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn test_zed_launch_command_preserves_arguments() {
        let arguments = vec![
            OsString::from("--user-data-dir"),
            OsString::from(r"C:\Wu Data"),
        ];
        let command = zed_launch_command(Path::new(r"C:\Program Files\Wu"), &arguments);

        assert_eq!(
            command.get_program(),
            Path::new(r"C:\Program Files\Wu\Wu.exe").as_os_str()
        );
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            arguments
                .iter()
                .map(OsString::as_os_str)
                .collect::<Vec<_>>()
        );
    }
}
