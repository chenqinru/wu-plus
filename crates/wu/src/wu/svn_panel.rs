mod authentication;
mod branch_picker;
mod changes_view;
mod commit_message;
mod conflicts;
mod editor_support;
mod form;
mod history;
mod panel_ui;
pub(super) mod preview;
mod rpc;

use editor::Editor;
use extension_host::ExtensionStore;
use futures::{FutureExt as _, future::Shared};
use git::status::{GitSummary, TrackedSummary};
use git_ui::git_graph::{ChangedFilesQuery, ChangedFilesSearch};
use gpui::{
    Action, App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable,
    PromptLevel, ScrollHandle, Subscription, Task, TaskExt as _, WeakEntity, Window, actions, px,
};
use i18n::{n, t};
use notifications::status_toast::StatusToast;
use project::project_settings::ProjectSettings;
use serde::Deserialize;
use serde_json::{Value, json};
use settings::{Settings, SettingsStore};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use ui::{Checkbox, Tooltip, prelude::*};
use util::ResultExt as _;
use workspace::{
    OpenOptions, OpenVisible, Panel, Workspace,
    dock::{DockPosition, PanelEvent},
};
use zeroize::Zeroizing;

actions!(svn, [TogglePanel]);

#[derive(Clone, Deserialize)]
struct Copy {
    root: PathBuf,
    url: String,
    repository_url: String,
    revision: String,
}

#[derive(Clone, Deserialize)]
struct Change {
    path: String,
    #[serde(default)]
    is_dir: bool,
    item: String,
    props: String,
    tree_conflicted: bool,
    file_external: bool,
    copied: bool,
    switched: bool,
    locked: bool,
    lock: Option<FileLock>,
    changelist: Option<String>,
    moved_from: Option<String>,
    moved_to: Option<String>,
    remote_item: Option<String>,
    remote_props: Option<String>,
    #[serde(default)]
    diff_stat: Option<DiffStat>,
}

#[derive(Clone, Deserialize)]
struct FileLock {
    owner: Option<String>,
    comment: Option<String>,
    held_here: bool,
}

#[derive(Clone, Copy, Default, Deserialize)]
struct DiffStat {
    added: usize,
    deleted: usize,
}

impl Change {
    fn can_unlock(&self) -> bool {
        self.locked && self.lock.as_ref().is_none_or(|lock| lock.held_here)
    }

    fn conflicted(&self) -> bool {
        self.tree_conflicted || self.item == "conflicted" || self.props == "conflicted"
    }

    fn can_view_diff(&self) -> bool {
        if self.file_external {
            return false;
        }
        self.conflicted()
            || self.committable()
            || self.item == "missing"
            || self.item == "unversioned" && !self.is_dir
    }

    fn label(&self) -> &'static str {
        if self.conflicted() {
            return "C";
        }
        match self.item.as_str() {
            "unversioned" => "?",
            "added" => "A",
            "deleted" => "D",
            "replaced" => "R",
            "missing" => "!",
            "ignored" => "I",
            "external" => "X",
            "modified" => "M",
            "normal" if self.props == "modified" => "P",
            _ => "·",
        }
    }

    fn committable(&self) -> bool {
        !self.conflicted()
            && !self.file_external
            && (matches!(
                self.item.as_str(),
                "added" | "deleted" | "modified" | "replaced"
            ) || self.item == "normal" && self.props == "modified")
    }

    fn needs_commit_registration(&self) -> bool {
        !self.is_dir
            && !self.conflicted()
            && !self.file_external
            && matches!(self.item.as_str(), "unversioned" | "missing")
    }

    fn can_include_in_commit(&self) -> bool {
        self.committable() || self.needs_commit_registration()
    }
}

#[derive(Deserialize)]
struct Discovery {
    copies: Vec<Copy>,
    warnings: Vec<String>,
}

#[derive(Deserialize)]
struct Status {
    copy: Copy,
    entries: Vec<Change>,
}

struct Repo {
    copy: Copy,
    entries: Vec<Change>,
    error: Option<String>,
}

impl Repo {
    fn change_count(&self) -> usize {
        self.entries
            .iter()
            .filter(|entry| entry.can_view_diff() || entry.item == "unversioned")
            .count()
    }
}

fn project_statuses(repos: &[Repo]) -> BTreeMap<PathBuf, GitSummary> {
    let roots = repos
        .iter()
        .map(|repo| repo.copy.root.as_path())
        .collect::<BTreeSet<_>>();
    let mut statuses = BTreeMap::<PathBuf, GitSummary>::new();
    for repo in repos {
        let root = &repo.copy.root;
        for change in &repo.entries {
            let status = match change.label() {
                "C" => GitSummary::CONFLICT,
                "?" => GitSummary::UNTRACKED,
                "A" => GitSummary {
                    index: TrackedSummary::ADDED,
                    count: 1,
                    ..GitSummary::UNCHANGED
                },
                "D" | "!" => GitSummary {
                    worktree: TrackedSummary::DELETED,
                    count: 1,
                    ..GitSummary::UNCHANGED
                },
                "M" | "R" | "P" => GitSummary {
                    worktree: TrackedSummary::MODIFIED,
                    count: 1,
                    ..GitSummary::UNCHANGED
                },
                _ => continue,
            };
            let path = if change.path == "." {
                root.clone()
            } else {
                root.join(&change.path)
            };
            // An outer checkout may report a nested checkout as unversioned.
            if path != *root
                && path
                    .ancestors()
                    .take_while(|path| *path != root)
                    .any(|path| roots.contains(path))
            {
                continue;
            }
            for path in path.ancestors().take_while(|path| path.starts_with(root)) {
                *statuses.entry(path.to_path_buf()).or_default() += status;
            }
        }
    }
    statuses
}

#[derive(Clone, PartialEq, Eq)]
enum Provider {
    Bundled(PathBuf),
    Development(PathBuf),
}

impl Provider {
    fn discover(store: Option<&ExtensionStore>, cx: &App) -> Option<Self> {
        if let Some(executable) = rpc::bundled_executable(cx) {
            return Some(Self::Bundled(executable));
        }
        let store = store?;
        store
            .dev_extensions()
            .any(|extension| extension.id.as_ref() == EXTENSION_ID)
            .then(|| Self::Development(store.installed_dir.join(EXTENSION_ID)))
    }

    fn executable(&self) -> Result<PathBuf, rpc::Error> {
        match self {
            Self::Bundled(executable) => Ok(executable.clone()),
            Self::Development(directory) => rpc::development_executable(directory),
        }
    }
}

const EXTENSION_ID: &str = "wu-plus-subversion";

pub(super) const SETTINGS_EXTENSION: extensions_ui::SettingsExtension =
    extensions_ui::SettingsExtension {
        id: EXTENSION_ID,
        name: "Subversion",
        search_alias: "SVN",
        description: i18n::n!(
            "Subversion working copies, changes, history, and repository operations."
        ),
        authors: "Wu Plus contributors",
        settings_path: "svn.enabled",
        is_available: |store, cx| Provider::discover(Some(store), cx).is_some(),
    };

fn svn_path_string(path: &Path) -> Option<String> {
    let path = path.to_str()?;
    Some(if cfg!(windows) {
        path.replace('\\', "/")
    } else {
        path.to_owned()
    })
}

fn svn_install_hint() -> SharedString {
    #[cfg(target_os = "macos")]
    return t!("Install Subversion 1.14 or newer (brew install subversion).");
    #[cfg(target_os = "linux")]
    return t!(
        "Install Subversion 1.14 or newer using your package manager (for example, sudo apt install subversion)."
    );
    #[cfg(target_os = "windows")]
    return t!(
        "Install a Subversion 1.14 or newer command-line client (such as SlikSVN) and make sure svn.exe is on PATH."
    );
}

fn has_svn_working_copy(roots: &[PathBuf]) -> bool {
    let mut directories = Vec::new();
    for root in roots {
        let root = root.canonicalize().unwrap_or_else(|_| root.clone());
        if root
            .ancestors()
            .any(|directory| directory.join(".svn").is_dir())
        {
            return true;
        }
        if root.is_dir() {
            directories.push(root);
        }
    }

    let mut visited = BTreeSet::new();
    while let Some(directory) = directories.pop() {
        if !visited.insert(directory.clone()) {
            continue;
        }
        // Let the provider handle very large scans and report its discovery limit.
        if visited.len() > 75_000 || directory.join(".svn").is_dir() {
            return true;
        }
        if let Ok(entries) = directory.read_dir() {
            for entry in entries.flatten() {
                if entry.file_type().is_ok_and(|kind| kind.is_dir())
                    && !matches!(
                        entry.file_name().to_str(),
                        Some(".git" | ".hg" | ".svn" | "node_modules")
                    )
                {
                    directories.push(entry.path());
                }
            }
        }
    }
    false
}

type Connection = Shared<Task<Result<Arc<rpc::Client>, rpc::Error>>>;

#[derive(Clone, serde::Serialize)]
struct Credentials {
    username: String,
    #[serde(serialize_with = "serialize_password")]
    password: Option<Arc<Zeroizing<String>>>,
}

fn serialize_password<S>(
    password: &Option<Arc<Zeroizing<String>>>,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    serde::Serialize::serialize(
        &password.as_ref().map(|password| password.as_str()),
        serializer,
    )
}

struct RepositoryCredentials {
    url: String,
    credentials: Credentials,
}

#[derive(Clone, Copy)]
enum Output {
    Text,
    Diff,
    RevisionReview { revision: u64 },
    WorktreeDiff,
    Blame,
    Change,
    Commit,
    Checkout,
    Conflict,
    RemoteStatus,
    MergePreview,
}

enum PreviewRequest {
    Diff(u64),
    Revision {
        id: Option<u64>,
        root: PathBuf,
        revision: u64,
        target: Option<String>,
        focused: bool,
        background: bool,
    },
    Worktree {
        id: Option<u64>,
        revision: u64,
        target: Option<String>,
        focused: bool,
        background: bool,
    },
    File(Task<()>),
}

pub(super) struct SvnPanel {
    workspace: WeakEntity<Workspace>,
    connecting: Option<Connection>,
    connection_task: Option<Task<()>>,
    project: Entity<project::Project>,
    focus: FocusHandle,
    position: DockPosition,
    change_list: changes_view::ChangeList,
    changed_files_search: Entity<ChangedFilesSearch>,
    repositories_scroll: ScrollHandle,
    history: history::PanelHistory,
    history_search: Entity<ChangedFilesSearch>,
    history_requests: history::Requests,
    commit_editor: Entity<Editor>,
    commit_has_text: bool,
    commit_drafts: BTreeMap<PathBuf, String>,
    commit_draft_key: Option<String>,
    pending_commit_draft_save: Option<Task<()>>,
    commit_draft_write: Option<Task<()>>,
    commit_generation: Option<commit_message::Generation>,
    commit_editor_expanded: bool,
    provider: Option<Provider>,
    client: Option<Arc<rpc::Client>>,
    repos: Vec<Repo>,
    selected_root: Option<PathBuf>,
    checkout_root: Option<PathBuf>,
    selected_paths: BTreeSet<String>,
    repository_selections: BTreeMap<PathBuf, BTreeSet<String>>,
    active_path: Option<String>,
    credentials: BTreeMap<PathBuf, RepositoryCredentials>,
    enabled: bool,
    active: bool,
    busy: bool,
    confirmation_pending: bool,
    scanning: bool,
    revision: u64,
    operation_id: Option<u64>,
    cancellation_requested: bool,
    view_options: changes_view::ViewOptions,
    save_view_options: Option<Task<()>>,
    collapsed_groups: BTreeSet<changes_view::Section>,
    collapsed_directories: BTreeSet<(changes_view::Section, String)>,
    active_directory: Option<(changes_view::Section, String)>,
    repositories_collapsed: bool,
    preview_generation: u64,
    preview_request: Option<PreviewRequest>,
    preview_tab: Option<(WeakEntity<workspace::Pane>, gpui::EntityId)>,
    pending_refresh: Option<bool>,
    scan_error: Option<String>,
    last_output: Option<String>,
    error_kind: Option<String>,
    certificate_target: Option<String>,
    _events: Vec<Subscription>,
    refresh: Option<Task<()>>,
    operation: Option<Task<()>>,
    deferred_refresh: Option<Task<()>>,
}

impl SvnPanel {
    pub(super) fn load(
        workspace: WeakEntity<Workspace>,
        mut cx: gpui::AsyncWindowContext,
    ) -> Task<anyhow::Result<Entity<Self>>> {
        let workspace_handle = workspace.clone();
        let result = workspace.update_in(&mut cx, |workspace, window, cx| {
            let project = workspace.project().clone();
            let store = ExtensionStore::try_global(cx);
            cx.new(|cx| Self::new(workspace_handle, project, store, window, cx))
        });
        Task::ready(result)
    }

    fn new(
        workspace: WeakEntity<Workspace>,
        project: Entity<project::Project>,
        store: Option<Entity<ExtensionStore>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let commit_editor = cx.new(|cx| {
            let mut editor = Editor::auto_height(6, 6, window, cx);
            editor.set_soft_wrap();
            editor.set_show_gutter(false, cx);
            editor.set_show_wrap_guides(false, cx);
            editor.set_show_indent_guides(false, cx);
            editor.set_placeholder_text(t!("Commit Message").as_ref(), window, cx);
            editor
        });
        let commit_buffer = commit_editor.read(cx).buffer().read(cx).as_singleton();
        let settings_store = store.clone();
        let mut subscriptions = vec![
            cx.on_app_quit(|panel, cx| {
                let write = panel.flush_commit_drafts(cx);
                async move {
                    if let Some(write) = write {
                        write.await;
                    }
                }
            }),
            cx.on_release(|panel, cx| {
                if let Some(write) = panel.flush_commit_drafts(cx) {
                    write.detach();
                }
            }),
            cx.observe_global_in::<SettingsStore>(window, move |this, window, cx| {
                let provider = this.resolve_provider(settings_store.as_ref(), cx);
                this.sync_provider(provider, window, cx);
            }),
            cx.subscribe_in(&project, window, |this, _, event, window, cx| match event {
                project::Event::WorktreeAdded(_)
                | project::Event::WorktreeRemoved(_)
                | project::Event::WorktreePathsChanged { .. } => {
                    this.schedule_refresh(true, window, cx)
                }
                project::Event::WorktreeUpdatedEntries(id, changes) => {
                    let changed =
                        this.project
                            .read(cx)
                            .worktree_for_id(*id, cx)
                            .is_some_and(|tree| {
                                let worktree = tree.read(cx);
                                changes.iter().any(|(path, _, change)| {
                                    if *change == project::PathChange::Loaded {
                                        return false;
                                    }
                                    let relative_path = path.as_std_path();
                                    if relative_path
                                        .components()
                                        .any(|part| part.as_os_str() == ".svn")
                                    {
                                        return false;
                                    }
                                    if this.repos.is_empty() {
                                        return worktree
                                            .entry_for_path(path)
                                            .is_some_and(|entry| entry.is_dir());
                                    }
                                    let path = worktree.abs_path().join(relative_path);
                                    this.repos.iter().any(|repo| {
                                        path.starts_with(&repo.copy.root)
                                            || repo.copy.root.starts_with(&path)
                                    })
                                })
                            });
                    if changed {
                        this.schedule_refresh(false, window, cx);
                    }
                }
                _ => {}
            }),
        ];
        if let Some(buffer) = commit_buffer {
            subscriptions.push(cx.subscribe(&buffer, |panel, buffer, event, cx| {
                if matches!(event, language::BufferEvent::Edited { .. }) {
                    panel.save_commit_draft(cx);
                    let has_text = buffer
                        .read(cx)
                        .text_snapshot()
                        .as_rope()
                        .chunks()
                        .any(|chunk| !chunk.trim().is_empty());
                    if panel.commit_has_text != has_text {
                        panel.commit_has_text = has_text;
                        cx.notify();
                    }
                }
            }));
        }
        if let Some(store) = &store {
            subscriptions.push(
                cx.subscribe_in(store, window, |this, store, event, window, cx| {
                    if matches!(
                        event,
                        extension_host::Event::ExtensionsUpdated
                            | extension_host::Event::ExtensionInstalled(_)
                            | extension_host::Event::ExtensionUninstalled(_)
                    ) {
                        let provider = this.resolve_provider(Some(&store), cx);
                        this.sync_provider(provider, window, cx);
                    }
                }),
            );
        }
        if let Some(workspace) = workspace.upgrade() {
            subscriptions.push(cx.subscribe_in(
                &workspace,
                window,
                |this, _, event, window, cx| {
                    if matches!(event, workspace::Event::ActiveItemChanged) {
                        this.bind_active_editor(window, cx);
                    }
                },
            ));
        }
        let mut this = Self {
            workspace,
            connecting: None,
            connection_task: None,
            project,
            focus: cx.focus_handle(),
            position: DockPosition::Left,
            change_list: changes_view::ChangeList::default(),
            changed_files_search: ChangedFilesSearch::new(window, cx, |panel| {
                panel.change_list.invalidate();
                panel.change_list.scroll_to_top();
            }),
            repositories_scroll: ScrollHandle::new(),
            history: history::PanelHistory::default(),
            history_search: ChangedFilesSearch::new_with_placeholder(
                window,
                cx,
                t!("Search SVN revisions…"),
                Self::update_panel_history_search,
            ),
            history_requests: history::Requests::default(),
            commit_editor,
            commit_has_text: false,
            commit_drafts: BTreeMap::new(),
            commit_draft_key: None,
            pending_commit_draft_save: None,
            commit_draft_write: None,
            commit_generation: None,
            commit_editor_expanded: false,
            provider: None,
            client: None,
            repos: Vec::new(),
            selected_root: None,
            checkout_root: None,
            selected_paths: BTreeSet::new(),
            repository_selections: BTreeMap::new(),
            active_path: None,
            credentials: BTreeMap::new(),
            enabled: false,
            active: false,
            busy: false,
            confirmation_pending: false,
            scanning: false,
            revision: 0,
            operation_id: None,
            cancellation_requested: false,
            view_options: changes_view::ViewOptions::load(cx),
            save_view_options: None,
            collapsed_groups: BTreeSet::new(),
            collapsed_directories: BTreeSet::new(),
            active_directory: None,
            repositories_collapsed: false,
            preview_generation: 0,
            preview_request: None,
            preview_tab: None,
            pending_refresh: None,
            scan_error: None,
            last_output: None,
            error_kind: None,
            certificate_target: None,
            _events: subscriptions,
            refresh: None,
            operation: None,
            deferred_refresh: None,
        };
        let provider = this.resolve_provider(store.as_ref(), cx);
        this.sync_provider(provider, window, cx);
        this
    }

    fn resolve_provider(
        &self,
        store: Option<&Entity<ExtensionStore>>,
        cx: &App,
    ) -> Option<Provider> {
        if !self.project.read(cx).is_local() || !ProjectSettings::get_global(cx).svn.enabled {
            return None;
        }
        Provider::discover(store.map(|store| store.read(cx)), cx)
    }

    fn sync_provider(
        &mut self,
        provider: Option<Provider>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if provider == self.provider {
            return;
        }
        if let (Some(client), Some(id)) = (&self.client, self.operation_id.take()) {
            client.cancel(id);
        }
        self.clear_preview(window, cx);
        if provider.is_none() {
            preview::close_worktree_diff(&self.workspace, window, cx);
        }
        self.cancel_commit_generation(cx);
        self.pending_refresh = None;
        self.revision += 1;
        self.enabled = provider.is_some();
        self.provider = provider;
        self.client = None;
        self.connecting = None;
        self.connection_task = None;
        self.refresh = None;
        self.operation = None;
        self.deferred_refresh = None;
        self.busy = false;
        self.scanning = false;
        self.credentials.clear();
        self.history_requests.clear();
        self.checkout_root = None;
        if !self.repos.is_empty() {
            self.repos.clear();
            self.change_list.invalidate();
            self.publish_project_statuses(BTreeMap::new(), cx);
        }
        self.set_current(None, window, cx);
        self.history.clear();
        self.repository_selections.clear();
        self.scan_error = None;
        self.error_kind = None;
        self.certificate_target = None;
        self.refresh(true, window, cx);
        cx.notify();
        let panel = cx.weak_entity();
        window.defer(cx, move |window, cx| {
            if let Some(panel) = panel.upgrade() {
                panel.update(cx, |this, cx| {
                    this.detach_editor_history(window, cx);
                    this.bind_active_editor(window, cx);
                });
            }
        });
    }

    fn has_provider_connection(&self) -> bool {
        self.client
            .as_ref()
            .is_some_and(|client| client.is_connected())
    }

    fn connection(&mut self, cx: &mut Context<Self>) -> Option<Connection> {
        if let Some(client) = &self.client
            && client.is_connected()
        {
            return Some(Task::ready(Ok(client.clone())).shared());
        }
        if self.client.take().is_some() {
            self.history_requests.clear();
        }
        if let Some(connection) = &self.connecting {
            return Some(connection.clone());
        }
        let provider = self.provider.clone()?;
        let executor = cx.background_executor().clone();
        let connection = cx
            .background_spawn(async move {
                rpc::Client::connect(&provider.executable()?, executor).await
            })
            .shared();
        self.connecting = Some(connection.clone());
        let connecting = connection.clone();
        self.connection_task = Some(cx.spawn(async move |this, cx| {
            let outcome = connecting.clone().await;
            let notification = this
                .update(cx, |this, cx| {
                    if !this
                        .connecting
                        .as_ref()
                        .is_some_and(|current| current.ptr_eq(&connecting))
                    {
                        return None;
                    }
                    this.connecting = None;
                    this.client = outcome.ok().filter(|client| client.is_connected());
                    cx.notify();
                    this.client
                        .as_ref()
                        .map(|client| (Arc::downgrade(client), client.disconnected()))
                })
                .log_err()
                .flatten();
            // The completed shared future retains its client until the last clone is dropped.
            drop(connecting);
            let Some((previous, disconnected)) = notification else {
                return;
            };
            if disconnected.await.is_err() {
                log::debug!("The SVN provider shutdown notifier was dropped.");
            }
            this.update(cx, |this, cx| {
                if this
                    .client
                    .as_ref()
                    .is_some_and(|client| std::ptr::eq(Arc::as_ptr(client), previous.as_ptr()))
                {
                    this.client = None;
                    this.history_requests.clear();
                    cx.notify();
                }
            })
            .log_err();
        }));
        Some(connection)
    }

    fn schedule_refresh(&mut self, discover: bool, window: &mut Window, cx: &mut Context<Self>) {
        if !self.enabled {
            return;
        }
        let discover = discover || self.repos.is_empty() || self.pending_refresh == Some(true);
        self.pending_refresh = Some(discover);
        if self.busy || self.scanning {
            return;
        }
        self.deferred_refresh = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(450))
                .await;
            this.update_in(cx, |this, window, cx| {
                if let Some(discover) = this.pending_refresh {
                    this.refresh(discover, window, cx);
                }
            })
            .log_err();
        }));
    }

    fn refresh(&mut self, discover: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy || self.scanning {
            self.pending_refresh = Some(discover || self.pending_refresh == Some(true));
            return;
        }
        if self.provider.is_none() {
            return;
        }
        let current_roots = self
            .project
            .read(cx)
            .visible_worktrees(cx)
            .map(|tree| tree.read(cx).abs_path().to_path_buf())
            .collect::<Vec<_>>();
        let existing = self
            .repos
            .iter()
            .map(|repo| repo.copy.clone())
            .collect::<Vec<_>>();
        let discover = discover || existing.is_empty() || self.pending_refresh == Some(true);
        self.pending_refresh = None;
        self.deferred_refresh = None;
        let ignored = self.view_options.show_ignored;
        let needs_probe = !self.active && self.client.is_none() && self.connecting.is_none();
        let probe = needs_probe.then(|| {
            let roots = current_roots.clone();
            cx.background_spawn(async move { has_svn_working_copy(&roots) })
        });
        self.revision += 1;
        let revision = self.revision;
        self.scanning = true;
        self.scan_error = None;
        self.refresh = Some(cx.spawn_in(window, async move |this, cx| {
            if let Some(probe) = probe
                && !probe.await
            {
                this.update_in(cx, |this, window, cx| {
                    if revision == this.revision {
                        this.scanning = false;
                        if this.active || this.pending_refresh.is_some() {
                            this.schedule_refresh(true, window, cx);
                        }
                        cx.notify();
                    }
                })
                .log_err();
                return;
            }
            let Ok(Some(connection)) = this.update(cx, |this, cx| {
                if revision != this.revision {
                    return None;
                }
                this.connection(cx)
            }) else {
                return;
            };
            let scan = cx.background_spawn(async move {
                let client = connection.await?;
                let (copies, warnings) = if discover {
                    let reply = client
                        .request(client.next_id(), "discover", json!({"roots":current_roots}))
                        .await?;
                    let result =
                        serde_json::from_value::<Discovery>(reply).map_err(decode_error)?;
                    (result.copies, result.warnings)
                } else {
                    (existing, Vec::new())
                };
                let mut repos = Vec::with_capacity(copies.len());
                for copy in copies {
                    let result = client
                        .request(
                            client.next_id(),
                            "status",
                            json!({"root":copy.root,"ignored":ignored,"diff_stats":true}),
                        )
                        .await
                        .and_then(|value| {
                            serde_json::from_value::<Status>(value).map_err(decode_error)
                        });
                    repos.push(match result {
                        Ok(Status { copy, entries }) => Repo {
                            copy,
                            entries,
                            error: None,
                        },
                        Err(error) if !client.is_connected() => return Err(error),
                        Err(error) => Repo {
                            copy,
                            entries: Vec::new(),
                            error: Some(error.message),
                        },
                    });
                }
                let statuses = project_statuses(&repos);
                Ok::<_, rpc::Error>((repos, warnings, statuses))
            });
            let result = scan.await;
            this.update_in(cx, |this, window, cx| {
                if revision != this.revision {
                    return;
                }
                this.scanning = false;
                match result {
                    Ok((repos, warnings, statuses)) => {
                        if discover {
                            let previous = this
                                .repos
                                .iter()
                                .map(|repo| &repo.copy.root)
                                .collect::<BTreeSet<_>>();
                            let current = repos
                                .iter()
                                .map(|repo| &repo.copy.root)
                                .collect::<BTreeSet<_>>();
                            let changed_roots = previous
                                .symmetric_difference(&current)
                                .map(|root| (**root).clone())
                                .collect();
                            this.recheck_editor_locations(&changed_roots, window, cx);
                        }
                        this.credentials.retain(|root, stored| {
                            repos
                                .iter()
                                .any(|repo| &repo.copy.root == root && repo.copy.url == stored.url)
                        });
                        this.reconcile_repository_history(&repos);
                        this.repos = repos;
                        this.change_list.invalidate();
                        this.publish_project_statuses(statuses, cx);
                        let contains =
                            |path: &PathBuf| this.repos.iter().any(|repo| &repo.copy.root == path);
                        let current = if this.checkout_root.as_ref().is_some_and(contains) {
                            this.checkout_root.take()
                        } else {
                            this.selected_root
                                .as_ref()
                                .filter(|root| contains(root))
                                .cloned()
                                .or_else(|| this.repos.first().map(|repo| repo.copy.root.clone()))
                        };
                        let selected_repository_changed = current != this.selected_root;
                        if selected_repository_changed {
                            this.set_current(current, window, cx);
                        }
                        this.preload_history(false, window, cx);
                        this.prune_selection();
                        if this.pending_refresh.is_none()
                            && this.preview_request.is_none()
                            && preview::worktree_is_active(&this.workspace, cx)
                        {
                            let target = this.repo().and_then(|repo| {
                                repo.entries.iter().find_map(|entry| {
                                    (this.active_path.as_ref() == Some(&entry.path)
                                        && entry.can_view_diff()
                                        && !entry.conflicted())
                                    .then(|| entry.moved_to.as_ref().unwrap_or(&entry.path).clone())
                                })
                            });
                            this.show_worktree_diff(target, window, cx);
                        }
                        if this.repos.is_empty()
                            && let Some(warning) = warnings.first()
                        {
                            this.scan_error = Some(warning.clone());
                        }
                        for warning in warnings {
                            log::warn!("SVN discovery: {warning}");
                        }
                    }
                    Err(error) => {
                        if this
                            .client
                            .as_ref()
                            .is_some_and(|client| !client.is_connected())
                        {
                            this.client = None;
                        }
                        this.history_requests.clear();
                        this.scan_error = Some(match error.kind.as_str() {
                            "svn_unavailable" => svn_install_hint().to_string(),
                            _ => error.message,
                        });
                    }
                }
                if let Some(discover) = this.pending_refresh {
                    this.schedule_refresh(discover, window, cx);
                }
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }

    fn publish_project_statuses(&self, statuses: BTreeMap<PathBuf, GitSummary>, cx: &mut App) {
        if let Some(panel) = self
            .workspace
            .read_with(cx, |workspace, cx| {
                workspace.panel::<project_panel::ProjectPanel>(cx)
            })
            .ok()
            .flatten()
        {
            panel.update(cx, |panel, cx| panel.set_external_statuses(statuses, cx));
        }
    }

    fn prune_selection(&mut self) {
        if let Some(repo) = self
            .repos
            .iter()
            .find(|repo| Some(&repo.copy.root) == self.selected_root.as_ref())
        {
            self.selected_paths
                .retain(|path| repo.entries.iter().any(|entry| &entry.path == path));
            if self
                .active_path
                .as_ref()
                .is_some_and(|path| !repo.entries.iter().any(|entry| &entry.path == path))
            {
                self.active_path = None;
            }
        }
    }

    fn set_current(&mut self, root: Option<PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_root == root {
            return;
        }
        self.clear_preview(window, cx);
        self.cancel_commit_generation(cx);
        self.save_commit_draft(cx);
        if let Some(previous) = &self.selected_root {
            self.repository_selections
                .insert(previous.clone(), std::mem::take(&mut self.selected_paths));
        }
        self.dismiss_panel_history_search(window, cx);
        self.history.reset_view(self.selected_root.as_deref());
        self.selected_root = root;
        self.reveal_selected_repository();
        let draft = self
            .selected_root
            .as_ref()
            .and_then(|root| self.commit_drafts.get(root))
            .cloned()
            .unwrap_or_default();
        self.commit_editor
            .update(cx, |editor, cx| editor.set_text(draft, window, cx));
        self.active_path = None;
        self.active_directory = None;
        self.collapsed_directories.clear();
        self.selected_paths = self
            .selected_root
            .as_ref()
            .and_then(|root| self.repository_selections.remove(root))
            .unwrap_or_default();
        self.prune_selection();
        self.change_list.invalidate();
        self.change_list.scroll_to_top();
        self.last_output = None;
    }

    fn switch_repository(&mut self, root: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy
            || self.selected_root.as_ref() == Some(&root)
            || !self.repos.iter().any(|repo| repo.copy.root == root)
        {
            return;
        }
        let showing_diff = preview::worktree_is_active(&self.workspace, cx);
        self.checkout_root = None;
        self.set_current(Some(root), window, cx);
        self.error_kind = None;
        self.certificate_target = None;
        self.preload_history(false, window, cx);
        if !self.history.visible && showing_diff {
            self.show_worktree_diff(None, window, cx);
        }
        cx.notify();
    }

    fn cancel_preview_request(&mut self) {
        self.preview_generation += 1;
        match self.preview_request.take() {
            Some(
                PreviewRequest::Diff(id)
                | PreviewRequest::Worktree { id: Some(id), .. }
                | PreviewRequest::Revision { id: Some(id), .. },
            ) => {
                if let Some(client) = &self.client {
                    client.cancel(id);
                }
            }
            Some(PreviewRequest::File(task)) => drop(task),
            Some(
                PreviewRequest::Worktree { id: None, .. }
                | PreviewRequest::Revision { id: None, .. },
            )
            | None => {}
        }
    }

    fn clear_preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel_preview_request();
        if let Some((pane, id)) = self.preview_tab.take()
            && let Some(pane) = pane.upgrade()
        {
            pane.update(cx, |pane, cx| {
                if pane.is_active_preview_item(id)
                    && pane.preview_item().is_some_and(|item| !item.is_dirty(cx))
                {
                    pane.close_item_by_id(id, workspace::SaveIntent::Close, window, cx)
                        .detach_and_log_err(cx);
                }
            });
        }
    }

    fn request_preview(
        &mut self,
        client: Arc<rpc::Client>,
        root: Option<PathBuf>,
        mut params: Value,
        output: Output,
        certificate_target: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(arguments) = params.as_object_mut() else {
            return;
        };
        let operation = arguments
            .get("operation")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let action = authentication::operation_label(operation.as_deref());
        self.cancel_preview_request();
        let generation = self.preview_generation;
        let id = client.next_id();
        let background = arguments
            .remove("background")
            .and_then(|value| value.as_bool())
            .unwrap_or(false);
        let focus_path = arguments
            .get("focus_path")
            .and_then(Value::as_str)
            .map(str::to_owned);
        self.preview_request = Some(match output {
            Output::WorktreeDiff => PreviewRequest::Worktree {
                id: Some(id),
                revision: self.revision,
                focused: focus_path.is_some(),
                target: focus_path,
                background,
            },
            Output::RevisionReview { revision } => {
                let Some(root) = root.clone() else {
                    self.show_status(t!("The SVN working copy is unavailable."), true, cx);
                    return;
                };
                PreviewRequest::Revision {
                    id: Some(id),
                    root,
                    revision,
                    target: arguments.remove("path").and_then(|path| {
                        path.as_str()
                            .map(history::history_path_key)
                            .map(str::to_owned)
                    }),
                    focused: focus_path.is_some(),
                    background,
                }
            }
            _ => PreviewRequest::Diff(id),
        });
        let credentials = if background {
            self.request_credentials("read", &params)
        } else {
            None
        };
        cx.spawn_in(window, async move |panel, cx| {
            let result = if background {
                client
                    .request_with_credentials(id, "read", params, credentials.as_ref())
                    .await
            } else {
                authentication::request(
                    &client,
                    id,
                    "read",
                    params,
                    &panel,
                    |panel, _| panel.preview_generation == generation,
                    cx,
                )
                .await
            };
            panel
                .update_in(cx, |this, window, cx| {
                    if this.preview_generation != generation {
                        return;
                    }
                    match result {
                        Ok(mut result) => {
                            if background
                                && let Some(warning) = result
                                    .as_object_mut()
                                    .and_then(|result| result.remove("warning"))
                                && let Some(warning) = warning.as_str()
                            {
                                log::warn!("SVN preview refresh: {warning}");
                            }
                            if let Some(
                                PreviewRequest::Worktree { id, .. }
                                | PreviewRequest::Revision { id, .. },
                            ) = &mut this.preview_request
                            {
                                *id = None;
                            } else {
                                this.preview_request = None;
                            }
                            if let Err(error) =
                                this.finish(output, operation.as_deref(), root, result, window, cx)
                            {
                                this.preview_request = None;
                                if background {
                                    log::debug!("SVN preview refresh: {}", error.message);
                                } else {
                                    this.set_error(action, error, certificate_target, cx);
                                }
                                cx.notify();
                            }
                        }
                        Err(error) => {
                            this.preview_request = None;
                            if error.kind != "cancelled" {
                                if background {
                                    log::debug!("SVN preview refresh: {}", error.message);
                                } else {
                                    this.set_error(action, error, certificate_target, cx);
                                }
                            }
                            cx.notify();
                        }
                    }
                })
                .log_err();
        })
        .detach();
    }

    fn repo(&self) -> Option<&Repo> {
        self.repos
            .iter()
            .find(|repo| Some(&repo.copy.root) == self.selected_root.as_ref())
    }

    fn focused_path(&self) -> String {
        self.active_path
            .clone()
            .or_else(|| self.selected_paths.first().cloned())
            .unwrap_or_else(|| ".".into())
    }

    fn show_status(&self, text: impl Into<SharedString>, error: bool, cx: &mut App) {
        self.status_toast(text, error, |toast| toast, cx);
    }

    fn status_toast(
        &self,
        text: impl Into<SharedString>,
        error: bool,
        configure: impl FnOnce(StatusToast) -> StatusToast + 'static,
        cx: &mut App,
    ) {
        let text = text.into();
        let text = util::truncate_and_trailoff(text.lines().next().unwrap_or_default(), 110);
        let workspace = self.workspace.clone();
        cx.defer(move |cx| {
            let Some(workspace) = workspace.upgrade() else {
                return;
            };
            workspace.update(cx, |workspace, cx| {
                let toast = StatusToast::new(text, cx, |toast, _| {
                    configure(
                        toast
                            .icon(
                                Icon::new(if error {
                                    IconName::XCircle
                                } else {
                                    IconName::Subversion
                                })
                                .size(IconSize::Small)
                                .color(if error {
                                    Color::Error
                                } else {
                                    Color::Muted
                                }),
                            )
                            .dismiss_button(!error),
                    )
                });
                workspace.toggle_status_toast(toast, cx);
            });
        });
    }

    fn show_output_status(
        &self,
        text: impl Into<SharedString>,
        output: String,
        error: bool,
        cx: &mut App,
    ) {
        let workspace = self.workspace.clone();
        self.status_toast(
            text,
            error,
            move |toast| {
                toast.action(t!("View Log"), move |window, cx| {
                    Self::open_output(&workspace, &output, window, cx);
                })
            },
            cx,
        );
    }

    fn open_output(
        workspace: &WeakEntity<Workspace>,
        output: &str,
        window: &mut Window,
        cx: &mut App,
    ) {
        workspace
            .update(cx, |workspace, cx| {
                git_ui_core::notifications::open_command_output(
                    t!("SVN Output"),
                    workspace,
                    output,
                    window,
                    cx,
                );
            })
            .log_err();
    }

    fn record_error(&mut self, error: &rpc::Error, certificate_target: Option<String>) {
        self.last_output = Some(error.message.clone());
        self.error_kind = Some(error.kind.clone());
        self.certificate_target = certificate_target;
    }

    fn set_error(
        &mut self,
        action: SharedString,
        error: rpc::Error,
        certificate_target: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.record_error(&error, certificate_target);
        let message = if error.kind == "uncertain" {
            t!("{operation} outcome is unknown", operation = action)
        } else {
            t!("{operation} failed", operation = action)
        };
        if let Some(target) = self.certificate_recovery().map(str::to_owned) {
            let panel = cx.weak_entity();
            self.status_toast(
                message,
                true,
                move |toast| {
                    toast.action(t!("Verify SVN Server Certificate"), move |window, cx| {
                        panel
                            .update(cx, |panel, cx| {
                                if panel.certificate_recovery() == Some(target.as_str()) {
                                    panel.certificate(window, cx);
                                }
                            })
                            .log_err();
                    })
                },
                cx,
            );
        } else {
            self.show_output_status(message, error.message, true, cx);
        }
    }

    fn certificate_recovery(&self) -> Option<&str> {
        self.certificate_target.as_deref().filter(|target| {
            self.error_kind.as_deref() == Some("certificate") && target.starts_with("https://")
        })
    }

    fn needs_credentials(&self) -> bool {
        self.error_kind.as_deref() == Some("authentication") && self.repo().is_some()
    }

    fn open_file(&mut self, path: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(root) = self.selected_root.clone() else {
            return;
        };
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        self.cancel_preview_request();
        let generation = self.preview_generation;
        let absolute_path = root.join(&path);
        let task = workspace.update(cx, |workspace, cx| {
            workspace.open_abs_path(
                absolute_path,
                OpenOptions {
                    visible: Some(OpenVisible::None),
                    focus: Some(true),
                    ..Default::default()
                },
                window,
                cx,
            )
        });
        self.preview_request = Some(PreviewRequest::File(cx.spawn_in(
            window,
            async move |this, cx| {
                if let Err(error) = task.await {
                    this.update(cx, |this, cx| {
                        if this.preview_generation == generation {
                            this.set_error(
                                t!("Open File"),
                                rpc::Error {
                                    kind: "io".into(),
                                    message: format!("{error:#}"),
                                },
                                None,
                                cx,
                            );
                            cx.notify();
                        }
                    })
                    .log_err();
                }
            },
        )));
    }

    fn repository_params(&self, root: &std::path::Path, mut params: Value) -> Value {
        params["root"] = json!(root);
        if let Some(repo) = self.repos.iter().find(|repo| repo.copy.root == root) {
            params["expected_url"] = json!(repo.copy.url);
        }
        params
    }

    fn run(
        &mut self,
        method: &'static str,
        mut params: Value,
        output: Output,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.busy || (self.confirmation_pending && method == "write") {
            return;
        }
        let Some(client) = self.client.clone() else {
            return;
        };
        let checkout = matches!(output, Output::Checkout);
        let operation = params["operation"].as_str().map(str::to_owned);
        let action = match (method, operation.as_deref(), output) {
            ("status", _, _) => t!("Check Remote Status"),
            (_, _, Output::MergePreview) => t!("Preview Merge"),
            (_, Some("set_property"), _) if params["value"].is_null() => {
                form::Kind::RemoveProperty.label()
            }
            _ => authentication::operation_label(operation.as_deref()),
        };
        let switched = method == "write" && operation.as_deref() == Some("switch");
        let history_changed = method == "write"
            && matches!(
                params["operation"].as_str(),
                Some("commit" | "copy_branch" | "switch" | "update")
            );
        let discover = params["with_externals"].as_bool().unwrap_or(false);
        let writes = method == "write" && params["dry_run"].as_bool() != Some(true);
        let root = self.selected_root.clone();
        if !checkout && root.is_none() {
            return;
        }
        if !checkout && let Some(root) = &root {
            params = self.repository_params(root, params);
        }
        if writes
            && !checkout
            && !matches!(
                params["operation"].as_str(),
                Some("cleanup" | "lock" | "unlock" | "changelist")
            )
            && self.dirty(cx)
        {
            self.show_status(
                t!("Save open SVN files before running this operation."),
                true,
                cx,
            );
            cx.notify();
            return;
        }
        let certificate_target = params
            .get("url")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| {
                params
                    .get("source")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .or_else(|| self.repo().map(|repo| repo.copy.url.clone()));
        if matches!(
            output,
            Output::Diff | Output::WorktreeDiff | Output::Conflict
        ) {
            self.request_preview(client, root, params, output, certificate_target, window, cx);
            return;
        }
        if method == "write" {
            self.cancel_commit_generation(cx);
        }
        self.busy = true;
        self.cancellation_requested = false;
        self.error_kind = None;
        self.certificate_target = None;
        self.revision += 1;
        if self.scanning {
            self.pending_refresh = Some(true);
        }
        self.scanning = false;
        self.refresh = None;
        self.deferred_refresh = None;
        let revision = self.revision;
        let submitted_message = if matches!(output, Output::Commit) {
            params["message"].as_str().map(str::to_owned)
        } else {
            None
        };
        let id = client.next_id();
        self.operation_id = Some(id);
        self.operation = Some(cx.spawn_in(window, async move |this, cx| {
            let result = authentication::request(
                &client,
                id,
                method,
                params,
                &this,
                |panel, _| panel.operation_id == Some(id) && !panel.cancellation_requested,
                cx,
            )
            .await;
            this.update_in(cx, |this, window, cx| {
                if revision != this.revision {
                    return;
                }
                this.busy = false;
                this.operation_id = None;
                match result {
                    Ok(result) => {
                        if checkout && let Some(destination) = result["destination"].as_str() {
                            this.discard_history_for(Path::new(destination));
                        }
                        if let Some(message) = submitted_message
                            && this.selected_root == root
                            && this.commit_editor.read(cx).text(cx) == message
                        {
                            this.commit_editor.update(cx, |editor, cx| {
                                editor.set_text(String::new(), window, cx)
                            });
                        }
                        if history_changed && let Some(root) = &root {
                            if switched
                                && this.credentials.get(root).is_some_and(|stored| {
                                    Some(stored.url.as_str()) != result["working_copy_url"].as_str()
                                })
                            {
                                this.credentials.remove(root);
                            }
                            this.invalidate_history_after_write(root, switched, window, cx);
                        }
                        if history_changed {
                            this.refresh_editor_baselines(root.as_deref(), window, cx);
                        }
                        if let Err(error) =
                            this.finish(output, operation.as_deref(), root, result, window, cx)
                        {
                            this.set_error(action, error, certificate_target, cx);
                        }
                    }
                    Err(error) if error.kind == "cancelled" => {}
                    Err(mut error) => {
                        if error.kind == "transport" {
                            if this
                                .client
                                .as_ref()
                                .is_none_or(|current| Arc::ptr_eq(current, &client))
                            {
                                this.client = None;
                                this.history_requests.clear();
                            }
                            if writes {
                                error.kind = "uncertain".into();
                            }
                        }
                        this.set_error(action, error, certificate_target, cx);
                    }
                }
                if method == "write" && !matches!(output, Output::Checkout) {
                    this.refresh(discover, window, cx);
                } else if let Some(discover) = this.pending_refresh {
                    this.schedule_refresh(discover, window, cx);
                }
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }

    fn finish(
        &mut self,
        output: Output,
        operation: Option<&str>,
        root: Option<PathBuf>,
        result: Value,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), rpc::Error> {
        let value = result["text"].as_str().unwrap_or_default().to_owned();
        let mut warning = result["warning"].as_str().map(str::to_owned);
        match output {
            Output::Text => {
                preview::text(self.workspace.clone(), t!("SVN Output"), value, window, cx)
            }
            Output::MergePreview => {
                if let Some(workspace) = self.workspace.upgrade()
                    && let Some(form) = workspace.read(cx).active_modal::<form::Form>(cx)
                {
                    form.update(cx, |form, cx| form.show_preview(value, window, cx));
                }
            }
            Output::Diff => {
                let diff =
                    serde_json::from_value::<preview::DiffResult>(result).map_err(decode_error)?;
                let scope = preview::Scope::new(self.preview_generation, cx);
                preview::show_diff(
                    self.workspace.clone(),
                    scope,
                    root,
                    diff,
                    operation == Some("revision_file_range"),
                    window,
                    cx,
                );
            }
            Output::RevisionReview { revision } => {
                let review = serde_json::from_value(result).map_err(decode_error)?;
                if let Some(root) = root {
                    preview::revision_diff(
                        self.workspace.clone(),
                        preview::Scope::new(self.preview_generation, cx),
                        root,
                        revision,
                        review,
                        window,
                        cx,
                    );
                }
            }
            Output::WorktreeDiff => {
                let diff = serde_json::from_value(result).map_err(decode_error)?;
                if let Some(root) = root {
                    let scope = preview::Scope::new(self.preview_generation, cx);
                    preview::worktree_diff(self.workspace.clone(), scope, root, diff, window, cx);
                }
            }
            Output::Blame => match serde_json::from_value(result["blame"].clone())
                .map_err(decode_error)?
            {
                Some(blame) => preview::blame(self.workspace.clone(), blame, window, cx),
                None => preview::text(self.workspace.clone(), t!("SVN Blame"), value, window, cx),
            },
            Output::Conflict => {
                if let Some(root) = root {
                    if let (Some(kind), Some(message)) = (
                        result["tree_preview_error"]["kind"].as_str(),
                        result["tree_preview_error"]["message"].as_str(),
                    ) {
                        let url = self.repo().map(|repo| repo.copy.url.clone());
                        self.set_error(
                            t!("Resolve SVN Conflict"),
                            rpc::Error {
                                kind: kind.into(),
                                message: message.into(),
                            },
                            url,
                            cx,
                        );
                    }
                    let path = result["path"]
                        .as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| self.focused_path());
                    conflicts::open(
                        self.workspace.clone(),
                        cx.weak_entity(),
                        preview::Scope::new(self.preview_generation, cx),
                        root,
                        path,
                        result,
                        window,
                        cx,
                    );
                }
            }
            Output::Change | Output::Commit => {
                let status = match operation {
                    Some("update" | "switch" | "merge") if svn_reported_conflicts(&value) => {
                        let message = t!(
                            "{operation} completed with conflicts",
                            operation = authentication::operation_label(operation)
                        );
                        let workspace = self.workspace.clone();
                        self.last_output = Some(svn_output(value, warning.take()));
                        self.status_toast(
                            message,
                            false,
                            move |toast| {
                                toast
                                    .icon(
                                        Icon::new(IconName::Warning)
                                            .size(IconSize::Small)
                                            .color(Color::Warning),
                                    )
                                    .auto_dismiss(false)
                                    .action(t!("Open SVN Panel"), move |window, cx| {
                                        let panel = workspace
                                            .update(cx, |workspace, cx| {
                                                workspace.focus_panel::<SvnPanel>(window, cx)
                                            })
                                            .log_err()
                                            .flatten();
                                        if let Some(panel) = panel {
                                            panel.update(cx, |panel, cx| {
                                                if panel.history.visible {
                                                    panel.history.visible = false;
                                                    panel.change_list.scroll_to_top();
                                                    cx.notify();
                                                }
                                                if let Some(root) = &root {
                                                    panel.switch_repository(
                                                        root.clone(),
                                                        window,
                                                        cx,
                                                    );
                                                }
                                            });
                                        }
                                    })
                            },
                            cx,
                        );
                        return Ok(());
                    }
                    Some("update")
                        if value.lines().all(|line| {
                            line.is_empty()
                                || line.starts_with("Updating ")
                                || line.starts_with("At revision ")
                        }) && value.lines().any(|line| line.starts_with("At revision ")) =>
                    {
                        Some(t!("SVN working copy is already at the target revision"))
                    }
                    Some("update") => Some(t!("SVN update complete")),
                    Some("switch") => Some(t!("SVN switch complete")),
                    Some("copy_branch") => Some(t!("SVN branch or tag created")),
                    Some("merge") => Some(t!("SVN merge complete")),
                    Some("lock") => Some(t!("SVN lock acquired")),
                    Some("unlock") => Some(t!("SVN lock released")),
                    _ => None,
                };
                self.show_operation_result(status, value, warning.take(), cx);
            }
            Output::Checkout => {
                if let Some(path) = result["destination"].as_str() {
                    let destination = PathBuf::from(path);
                    let name = destination
                        .file_name()
                        .unwrap_or(destination.as_os_str())
                        .to_string_lossy();
                    let title = t!("SVN Checkout: {name}", name = name);
                    self.show_operation_result(
                        Some(t!("Checkout complete")),
                        value,
                        warning.take(),
                        cx,
                    );
                    let workspace = self.workspace.clone();
                    let checkout_root = destination.clone();
                    window
                        .spawn(cx, async move |cx| {
                            git_ui::clone::open_checked_out_repository(
                                workspace,
                                destination,
                                title,
                                Arc::new(move |workspace, window, cx| {
                                    if let Some(panel) = workspace.panel::<SvnPanel>(cx) {
                                        panel.update(cx, |panel, cx| {
                                            panel.checkout_root = Some(checkout_root.clone());
                                            panel.refresh(true, window, cx);
                                        });
                                    }
                                }),
                                cx,
                            )
                            .await;
                        })
                        .detach();
                }
            }
            Output::RemoteStatus => {
                let Status { copy, entries } =
                    serde_json::from_value(result).map_err(decode_error)?;
                let changed = entries
                    .iter()
                    .filter(|entry| entry.remote_item.is_some() || entry.remote_props.is_some())
                    .count();
                self.reconcile_working_copy_history(&copy);
                if let Some(repo) = self
                    .repos
                    .iter_mut()
                    .find(|repo| Some(&repo.copy.root) == root.as_ref())
                {
                    *repo = Repo {
                        copy,
                        entries,
                        error: None,
                    };
                    self.change_list.invalidate();
                }
                self.preload_history(false, window, cx);
                self.prune_selection();
                let status = if changed == 0 {
                    t!("No remote SVN changes")
                } else {
                    t!("Remote SVN changes: {count}", count = changed)
                };
                self.show_operation_result(Some(status), value, warning.take(), cx);
            }
        }
        if warning.is_some() {
            self.show_operation_result(None, String::new(), warning, cx);
        }
        Ok(())
    }

    fn show_operation_result(
        &mut self,
        status: Option<SharedString>,
        output: String,
        warning: Option<String>,
        cx: &mut App,
    ) {
        let status = match (status, warning.is_some()) {
            (Some(status), true) => Some(t!("{status} (with a warning)", status = status)),
            (None, true) => Some(t!("SVN operation completed with a warning")),
            (status, false) => status,
        };
        let output = svn_output(output, warning);
        self.last_output = (!output.is_empty()).then(|| output.clone());
        if let Some(status) = status {
            if output.is_empty() {
                self.show_status(status, false, cx);
            } else {
                self.show_output_status(status, output, false, cx);
            }
        }
    }

    fn update_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy || self.confirmation_pending || self.repos.is_empty() {
            return;
        }
        let Some(client) = self.client.clone() else {
            return;
        };
        if self
            .repos
            .iter()
            .any(|repo| self.dirty_in(&repo.copy.root, cx))
        {
            self.show_status(
                t!("Save open SVN files before running this operation."),
                true,
                cx,
            );
            cx.notify();
            return;
        }
        let requests = self
            .repos
            .iter()
            .map(|repo| {
                let root = &repo.copy.root;
                (
                    root.clone(),
                    self.repository_params(root, json!({"operation":"update"})),
                )
            })
            .collect::<Vec<_>>();
        // The window task exposes each current request ID to the cancel button.
        self.cancel_commit_generation(cx);
        self.busy = true;
        self.cancellation_requested = false;
        self.scanning = false;
        self.error_kind = None;
        self.certificate_target = None;
        self.revision += 1;
        self.refresh = None;
        self.deferred_refresh = None;
        let revision = self.revision;
        let total = requests.len();
        self.operation = Some(cx.spawn_in(window, async move |this, cx| {
            let mut report = Vec::new();
            let mut failed = 0;
            let mut uncertain = 0;
            let mut conflicted = 0;
            let mut warned = 0;
            let mut cancelled = false;
            let mut updated_roots = Vec::new();
            for (root, params) in requests {
                let id = client.next_id();
                let continue_batch = this.update(cx, |this, cx| {
                    if this.revision != revision || this.cancellation_requested { return false; }
                    this.operation_id = Some(id);
                    cx.notify();
                    true
                }).unwrap_or(false);
                if !continue_batch {
                    break;
                }
                match authentication::request(
                    &client, id, "write", params, &this,
                    |panel, _| panel.operation_id == Some(id) && !panel.cancellation_requested, cx,
                ).await {
                    Ok(result) => {
                        let output = result["text"].as_str().unwrap_or_default();
                        let warning = result["warning"].as_str().map(str::to_owned);
                        conflicted += usize::from(svn_reported_conflicts(output));
                        warned += usize::from(warning.is_some());
                        report.push(format!(
                            "{}\n{}", root.display(), svn_output(output.to_owned(), warning)
                        ));
                        updated_roots.push(root);
                    }
                    Err(error) if error.kind == "cancelled" => {
                        cancelled = true;
                        break;
                    }
                    Err(error) => {
                        if error.kind == "transport" {
                            this.update(cx, |panel, _| {
                                if panel
                                    .client
                                    .as_ref()
                                    .is_none_or(|current| Arc::ptr_eq(current, &client))
                                {
                                    panel.client = None;
                                    panel.history_requests.clear();
                                }
                            }).log_err();
                        }
                        report.push(format!("{}\n{}", root.display(), error.message));
                        if matches!(error.kind.as_str(), "uncertain" | "transport") {
                            uncertain += 1;
                            break;
                        }
                        failed += 1;
                    }
                }
            }
            this.update_in(cx, |this, window, cx| {
                if this.revision != revision { return; }
                this.busy = false;
                this.operation_id = None;
                let completed = updated_roots.len();
                for root in updated_roots {
                    this.invalidate_repository_history(&root);
                }
                if !report.is_empty() {
                    let skipped = total - completed - failed - uncertain;
                    let summary = t!(
                        "Working copies: {completed} completed, {failed} failed, {uncertain} unverified, {skipped} skipped. Conflicts in {conflicted}, warnings in {warned}.",
                        completed = completed,
                        failed = failed,
                        uncertain = uncertain,
                        skipped = skipped,
                        conflicted = conflicted,
                        warned = warned,
                    );
                    let output = format!("{summary}\n\n{}", report.join("\n\n"));
                    this.last_output = Some(output.clone());
                    let message = if uncertain > 0 {
                        t!("SVN update stopped with an unknown outcome")
                    } else if cancelled || skipped > 0 {
                        t!("SVN update cancelled after processing {processed} of {total} working copies", processed = completed + failed, total = total)
                    } else if failed > 0 {
                        t!("SVN update: {completed} completed, {failed} failed", completed = completed, failed = failed)
                    } else if conflicted > 0 {
                        t!("SVN update completed with conflicts in {count} working copies", count = conflicted)
                    } else if warned > 0 {
                        t!("SVN update complete (with a warning)")
                    } else {
                        t!("SVN update complete")
                    };
                    this.show_output_status(message, output, failed > 0 || uncertain > 0, cx);
                }
                this.refresh_editor_baselines(None, window, cx);
                this.refresh(false, window, cx);
            }).log_err();
        }));
        cx.notify();
    }

    fn select_change(&mut self, path: String, checked: bool, cx: &mut Context<Self>) {
        let linked = self
            .repo()
            .and_then(|repo| repo.entries.iter().find(|entry| entry.path == path))
            .and_then(|entry| entry.moved_from.clone().or_else(|| entry.moved_to.clone()));
        let mut changed = false;
        for path in std::iter::once(&path).chain(linked.as_ref()) {
            let updated = if checked {
                self.selected_paths.insert(path.clone())
            } else {
                self.selected_paths.remove(path)
            };
            changed |= updated;
        }
        if changed {
            self.invalidate_selection_rows();
            self.cancel_commit_generation(cx);
        }
        self.active_path = Some(path);
        self.active_directory = None;
        cx.notify();
    }
}

fn svn_output(mut output: String, warning: Option<String>) -> String {
    if let Some(warning) = warning {
        if !output.is_empty() {
            output.push_str("\n\n");
        }
        output.push_str(&t!("Warning: {warning}", warning = warning));
    }
    output
}

fn svn_reported_conflicts(output: &str) -> bool {
    output.lines().any(|line| line == "Summary of conflicts:")
}

fn decode_error(error: serde_json::Error) -> rpc::Error {
    rpc::Error {
        kind: "protocol".into(),
        message: format!("{}\n{error}", t!("Invalid SVN provider reply.")),
    }
}

impl Focusable for SvnPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}
impl EventEmitter<PanelEvent> for SvnPanel {}

impl Panel for SvnPanel {
    fn persistent_name() -> &'static str {
        "SVN Panel"
    }
    fn panel_key() -> &'static str {
        "svn-panel"
    }
    fn position(&self, _: &Window, _: &App) -> DockPosition {
        self.position
    }
    fn position_is_valid(&self, pos: DockPosition) -> bool {
        matches!(pos, DockPosition::Left | DockPosition::Right)
    }
    fn set_position(&mut self, pos: DockPosition, _: &mut Window, cx: &mut Context<Self>) {
        self.position = pos;
        cx.notify();
    }
    fn default_size(&self, _: &Window, _: &App) -> Pixels {
        px(360.)
    }
    fn icon(&self, _: &Window, _: &App) -> Option<IconName> {
        self.enabled.then_some(IconName::Subversion)
    }
    fn icon_tooltip(&self, _: &Window, _: &App) -> Option<&'static str> {
        Some(n!("SVN Panel"))
    }
    fn icon_label(&self, _: &Window, _: &App) -> Option<String> {
        let count = self.repos.iter().map(Repo::change_count).sum::<usize>();
        (count > 0).then(|| count.to_string())
    }
    fn toggle_action(&self) -> Box<dyn Action> {
        Box::new(TogglePanel)
    }
    fn set_active(&mut self, active: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.active == active {
            return;
        }
        self.active = active;
        if !active && self.repos.is_empty() && !self.busy {
            self.client = None;
        }
        if active && !self.scanning {
            if self.client.is_none() || self.repos.is_empty() {
                self.refresh(true, window, cx);
            } else if let Some(discover) = self.pending_refresh {
                self.schedule_refresh(discover, window, cx);
            }
        }
    }
    fn enabled(&self, _: &App) -> bool {
        self.enabled
    }
    fn activation_priority(&self) -> u32 {
        5
    }
}

impl SvnPanel {
    fn dirty(&self, cx: &App) -> bool {
        let Some(root) = self.selected_root.as_ref() else {
            return false;
        };
        self.dirty_in(root, cx)
    }

    fn dirty_in(&self, root: &std::path::Path, cx: &App) -> bool {
        let Some(workspace) = self.workspace.upgrade() else {
            return false;
        };
        let project = self.project.read(cx);
        workspace.read(cx).items(cx).any(|item| {
            item.is_dirty(cx)
                && item
                    .project_path(cx)
                    .and_then(|path| project.absolute_path(&path, cx))
                    .is_some_and(|path| path.starts_with(root))
        })
    }

    fn read_path(&self, cx: &App) -> String {
        if self.active_path.is_some() || !self.selected_paths.is_empty() {
            return self.focused_path();
        }
        self.selected_root
            .as_ref()
            .and_then(|root| {
                let workspace = self.workspace.upgrade()?;
                let item = workspace.read(cx).active_item(cx)?;
                let path = self
                    .project
                    .read(cx)
                    .absolute_path(&item.project_path(cx)?, cx)?;
                svn_path_string(path.strip_prefix(root).ok()?)
            })
            .unwrap_or_else(|| ".".into())
    }

    fn confirm(
        &mut self,
        title: SharedString,
        detail: String,
        method: &'static str,
        params: Value,
        output: Output,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let selected = self.selected_root.clone();
        let working_copy_url = self.repo().map(|repo| repo.copy.url.clone());
        self.confirm_once(
            title.as_ref(),
            &detail,
            window,
            cx,
            move |this, window, cx| {
                if selected == this.selected_root
                    && this.repo().map(|repo| &repo.copy.url) == working_copy_url.as_ref()
                {
                    this.run(method, params, output, window, cx);
                }
            },
        );
    }

    fn confirm_all_updates(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let copies = self
            .repos
            .iter()
            .map(|repo| (repo.copy.root.clone(), repo.copy.url.clone()))
            .collect::<Vec<_>>();
        let detail = copies
            .iter()
            .map(|(path, _)| path.display().to_string())
            .collect::<Vec<_>>()
            .join("\n");
        self.confirm_once(
            &t!("Update All SVN Working Copies"),
            &detail,
            window,
            cx,
            move |this, window, cx| {
                if this
                    .repos
                    .iter()
                    .map(|repo| (&repo.copy.root, &repo.copy.url))
                    .eq(copies.iter().map(|(root, url)| (root, url)))
                {
                    this.update_all(window, cx);
                }
            },
        );
    }

    fn confirm_once(
        &mut self,
        title: &str,
        detail: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
        apply: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) {
        if self.busy || self.confirmation_pending {
            return;
        }
        self.confirmation_pending = true;
        cx.notify();
        let answer = window.prompt(
            PromptLevel::Warning,
            title,
            Some(detail),
            &[t!("Continue").as_ref(), t!("Cancel").as_ref()],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            let confirmed = answer.await.ok() == Some(0);
            this.update_in(cx, |this, window, cx| {
                this.confirmation_pending = false;
                cx.notify();
                if confirmed {
                    apply(this, window, cx);
                }
            })
            .ok();
        })
        .detach();
    }

    fn simple_write(
        &mut self,
        operation: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if matches!(operation, "update" | "cleanup") {
            self.write_paths(operation, Vec::new(), window, cx);
            return;
        }
        self.write_paths(
            operation,
            self.path_operation_targets(operation, cx),
            window,
            cx,
        );
    }

    fn path_operation_targets(&self, operation: &str, cx: &App) -> Vec<String> {
        let path = self.read_path(cx);
        let mut paths = self.selected_paths.iter().cloned().collect::<Vec<_>>();
        if paths.is_empty() && path != "." {
            paths.push(path);
        }
        if let Some(repo) = self.repo() {
            paths.retain(|path| {
                let entry = repo.entries.iter().find(|entry| &entry.path == path);
                match operation {
                    "add" => entry.is_some_and(|entry| entry.item == "unversioned"),
                    "delete" => entry.is_none_or(|entry| {
                        !entry.file_external
                            && !entry.conflicted()
                            && !matches!(
                                entry.item.as_str(),
                                "unversioned" | "ignored" | "external" | "deleted"
                            )
                    }),
                    "revert" | "revert_tree" => entry.is_none_or(|entry| {
                        entry.committable() || entry.conflicted() || entry.item == "missing"
                    }),
                    "unlock" => entry.is_none_or(Change::can_unlock),
                    "changelist" => entry.is_none_or(|entry| entry.changelist.is_some()),
                    _ => true,
                }
            });
        }
        paths
    }

    fn write_paths(
        &mut self,
        operation: &'static str,
        paths: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(repo) = self.repo() else { return };
        if paths.is_empty() && !matches!(operation, "update" | "cleanup") {
            self.show_status(t!("Select at least one path."), true, cx);
            cx.notify();
            return;
        }
        let params =
            json!({"operation":operation,"paths":paths,"recursive":operation=="revert_tree"});
        let title = match operation {
            "update" => t!("SVN Update"),
            "delete" => t!("SVN Delete"),
            "revert" | "revert_tree" => t!("SVN Revert"),
            "cleanup" => t!("SVN Cleanup"),
            "unlock" => t!("SVN Unlock"),
            _ => {
                self.run("write", params, Output::Change, window, cx);
                return;
            }
        };
        let mut params = params;
        if operation == "revert_tree" {
            params["operation"] = json!("revert");
        }
        let detail = format!("{}\n{}", repo.copy.root.display(), paths.join("\n"));
        self.confirm(title, detail, "write", params, Output::Change, window, cx);
    }

    fn certificate(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(target) = self.certificate_recovery().map(str::to_owned) else {
            return;
        };
        self.interactive_task(
            "--verify-certificate",
            t!("Verify SVN Server Certificate"),
            vec![target],
            false,
            window,
            cx,
        );
    }

    fn interactive_resolve(&mut self, path: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(root) = self.selected_root.as_ref().and_then(|root| root.to_str()) else {
            return;
        };
        if self.dirty(cx) {
            self.show_status(
                t!("Save open SVN files before running this operation."),
                true,
                cx,
            );
            cx.notify();
            return;
        }
        self.interactive_task(
            "--resolve-interactively",
            t!("Resolve SVN Conflict"),
            vec![root.to_owned(), path],
            true,
            window,
            cx,
        );
    }

    fn interactive_task(
        &mut self,
        operation: &'static str,
        title: SharedString,
        args: Vec<String>,
        refresh: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use task::{RevealStrategy, Shell, SpawnInTerminal, TaskId};
        use terminal_view::terminal_panel::TerminalPanel;
        let (Some(provider), Some(workspace)) = (&self.provider, self.workspace.upgrade()) else {
            return;
        };
        let Some(terminal) = workspace.read(cx).panel::<TerminalPanel>(cx) else {
            return;
        };
        let cwd = self.selected_root.clone();
        let provider = provider.clone();
        let executable = cx.background_spawn({
            let provider = provider.clone();
            async move { provider.executable() }
        });
        cx.spawn_in(window, async move |this, cx| {
            let binary = executable.await;
            let task = this.update_in(cx, |this, window, cx| {
                if this.provider.as_ref() != Some(&provider) || this.selected_root != cwd {
                    return None;
                }
                let binary = match binary {
                    Ok(binary) => binary,
                    Err(error) => {
                        this.set_error(title, error, None, cx);
                        return None;
                    }
                };
                let terminal_task = SpawnInTerminal {
                    id: TaskId(format!("wu-plus-subversion:{operation}")),
                    full_label: title.to_string(),
                    label: title.to_string(),
                    cwd,
                    reveal: RevealStrategy::Always,
                    use_new_terminal: true,
                    shell: Shell::WithArguments {
                        program: binary.to_string_lossy().into_owned(),
                        args: std::iter::once(operation.to_owned()).chain(args).collect(),
                        title_override: None,
                    },
                    ..Default::default()
                };
                Some(terminal.update(cx, |panel, cx| panel.spawn_task(&terminal_task, window, cx)))
            })?;
            let Some(task) = task else { return Ok(()) };
            let terminal = task.await?;
            if refresh {
                terminal
                    .read_with(cx, |terminal, cx| terminal.wait_for_completed_task(cx))?
                    .await;
                this.update_in(cx, |this, window, cx| this.refresh(false, window, cx))?;
            }
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }
}
