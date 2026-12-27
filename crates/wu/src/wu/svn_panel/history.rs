use super::*;
use base64::Engine as _;
use futures::future::WeakShared;
use git_ui::commit_export::{self, ExportPlan};
use git_ui::git_graph::{
    ChangedFilesQuery, ChangedFilesSearch, CommitLogSelection, CommitLogSelectionMode,
    SelectedCommitRows,
};
use gpui::{
    ClickEvent, DefiniteLength, ListAlignment, ListOffset, ListState, ScrollStrategy, SharedString,
    UniformListScrollHandle, list, uniform_list,
};
use std::{collections::VecDeque, ops::Range, path::Path};
use ui::{
    ColumnWidthConfig, CommonAnimationExt as _, ContextMenu, HighlightedLabel,
    RedistributableColumnsState, Table, TableInteractionState, TableResizeBehavior,
    WithScrollbar as _, right_click_menu,
};
use workspace::{Item, ItemNavHistory};

const CACHED_PANEL_REVISIONS: usize = 500;
const CACHED_REVISION_STATS: usize = 32;
const MAX_HISTORY_SEARCH_PAGES: usize = 10;

#[derive(Default)]
pub(super) struct PanelHistory {
    pub visible: bool,
    repositories: BTreeMap<PathBuf, History>,
    filtered: Option<(String, History)>,
    search: Option<(ChangedFilesQuery, History)>,
}

impl PanelHistory {
    pub(super) fn clear(&mut self) {
        self.repositories.clear();
        self.filtered = None;
        self.search = None;
    }

    pub(super) fn reset_view(&mut self, root: Option<&Path>) {
        self.filtered = None;
        self.search = None;
        if let Some(history) = root.and_then(|root| self.repositories.get_mut(root)) {
            history.interactive = false;
            history.trim_cached_pages();
        }
    }

    pub(super) fn remeasure(&self) {
        for history in self
            .repositories
            .values()
            .chain(self.filtered.iter().map(|(_, history)| history))
            .chain(self.search.iter().map(|(_, history)| history))
        {
            history.panel.list.remeasure();
        }
    }

    fn active(&self, root: &Path) -> Option<&History> {
        self.search
            .as_ref()
            .map(|(_, history)| history)
            .or_else(|| self.unsearched(root))
    }

    fn unsearched(&self, root: &Path) -> Option<&History> {
        self.filtered
            .as_ref()
            .map(|(_, history)| history)
            .or_else(|| self.repositories.get(root))
    }

    fn active_mut(&mut self, root: &Path) -> Option<&mut History> {
        if self.search.is_some() {
            self.search.as_mut().map(|(_, history)| history)
        } else {
            self.state_mut(root, self.filtered.is_some())
        }
    }

    fn state_mut(&mut self, root: &Path, filtered: bool) -> Option<&mut History> {
        if filtered {
            self.filtered.as_mut().map(|(_, history)| history)
        } else {
            self.repositories.get_mut(root)
        }
    }
}

#[derive(Default)]
struct History {
    entries: Vec<Revision>,
    selected: Option<u64>,
    next_before: Option<u64>,
    loaded: bool,
    failed: bool,
    search_limited: bool,
    loading: Option<Task<()>>,
    interactive: bool,
    panel: HistoryList,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct HistoryRow {
    revision: u64,
    path: Option<usize>,
}

struct HistoryList {
    list: ListState,
    rows: Vec<HistoryRow>,
    expanded: BTreeSet<u64>,
    focused: Option<HistoryRow>,
}

impl Default for HistoryList {
    fn default() -> Self {
        Self {
            list: ListState::new(0, ListAlignment::Top, px(300.)),
            rows: Vec::new(),
            expanded: BTreeSet::new(),
            focused: None,
        }
    }
}

impl HistoryList {
    fn rebuild(&mut self, entries: &[Revision]) {
        let mut rows = Vec::new();
        for entry in entries {
            let revision = entry.revision;
            rows.push(HistoryRow {
                revision,
                path: None,
            });
            if self.expanded.contains(&revision) {
                rows.extend((0..entry.paths.len()).map(|path| HistoryRow {
                    revision,
                    path: Some(path),
                }));
            }
        }
        let common = self
            .rows
            .iter()
            .zip(&rows)
            .take_while(|(left, right)| left == right)
            .count();
        if common == self.rows.len() && common == rows.len() {
            return;
        }

        let top = self.list.logical_scroll_top();
        let anchor = self.rows.get(top.item_ix).copied();
        let old_len = self.rows.len();
        let suffix = self.rows[common..]
            .iter()
            .rev()
            .zip(rows[common..].iter().rev())
            .take_while(|(left, right)| left == right)
            .count();
        self.rows = rows;
        self.list
            .splice(common..old_len - suffix, self.rows.len() - common - suffix);
        if top.item_ix == 0 && top.offset_in_item == px(0.) {
            self.list.scroll_to(top);
        } else if let Some(index) = anchor.and_then(|row| self.row_index(row)) {
            self.list.scroll_to(ListOffset {
                item_ix: index,
                offset_in_item: if self.rows.get(index).copied() == anchor {
                    top.offset_in_item
                } else {
                    px(0.)
                },
            });
        } else if common == 0 {
            self.list.scroll_to(ListOffset::default());
        }
        self.focused = self
            .focused
            .and_then(|row| self.row_index(row).map(|index| self.rows[index]));
    }

    fn row_index(&self, row: HistoryRow) -> Option<usize> {
        self.rows
            .iter()
            .position(|candidate| *candidate == row)
            .or_else(|| {
                self.rows
                    .iter()
                    .position(|candidate| candidate.revision == row.revision)
            })
    }

    fn near_end(&self) -> bool {
        !self.rows.is_empty()
            && self.list.viewport_bounds().size.height > px(0.)
            && self
                .list
                .item_is_below_viewport(self.rows.len().saturating_sub(5))
                == Some(false)
    }
}

#[derive(Clone, Deserialize)]
pub(super) struct Page {
    revisions: Vec<Revision>,
    next_before: Option<u64>,
}

#[derive(Clone, Deserialize)]
struct Revision {
    revision: u64,
    author: String,
    date: String,
    message: String,
    paths: Vec<ChangedPath>,
}

#[derive(Clone, Deserialize)]
struct ChangedPath {
    path: String,
    kind: String,
    action: String,
}

impl ChangedPath {
    fn display_path(&self, prefix: Option<&str>) -> &str {
        display_history_path(&self.path, prefix)
    }
}

#[derive(Clone)]
struct CommitRangeFile {
    path: ChangedPath,
    revisions: Vec<u64>,
    added: bool,
    deleted: bool,
}

fn svn_export_prefix(copy: &str, repository: &str) -> Option<String> {
    let copy = url::Url::parse(copy).ok()?;
    let repository = url::Url::parse(repository).ok()?;
    if copy.scheme() != repository.scheme()
        || copy.host() != repository.host()
        || copy.port_or_known_default() != repository.port_or_known_default()
    {
        return None;
    }
    let suffix = copy
        .path()
        .trim_end_matches('/')
        .strip_prefix(repository.path().trim_end_matches('/'))?;
    if suffix.is_empty() {
        return Some(String::new());
    }
    let suffix = suffix.strip_prefix('/')?;
    let prefix = percent_encoding::percent_decode_str(suffix)
        .decode_utf8()
        .ok()?;
    commit_export::validate_path(&prefix).ok()?;
    Some(prefix.into_owned())
}

fn svn_export_path(path: &str, prefix: Option<&str>) -> anyhow::Result<String> {
    let relative = path.strip_prefix('/').unwrap_or(path);
    commit_export::validate_path(relative)?;
    let relative = working_copy_relative_path(path, prefix)
        .filter(|path| !path.is_empty())
        .unwrap_or(relative);
    commit_export::validate_path(relative)?;
    Ok(relative.to_owned())
}

pub(super) fn display_history_path<'a>(path: &'a str, prefix: Option<&str>) -> &'a str {
    match working_copy_relative_path(path, prefix) {
        Some("") => ".",
        Some(relative) => relative,
        None => path,
    }
}

fn working_copy_relative_path<'a>(path: &'a str, prefix: Option<&str>) -> Option<&'a str> {
    let relative = path.strip_prefix('/').unwrap_or(path);
    match prefix? {
        "" => Some(relative),
        prefix if relative == prefix => Some(""),
        prefix => relative.strip_prefix(prefix)?.strip_prefix('/'),
    }
}

pub(super) fn history_path_key(path: &str) -> &str {
    let path = path.trim_start_matches('/');
    if path.is_empty() { "." } else { path }
}

fn svn_zip_entries<'a>(
    revisions: impl IntoIterator<Item = &'a Revision>,
    prefix: Option<&str>,
) -> anyhow::Result<Vec<(String, Option<(String, u64)>)>> {
    let mut files = BTreeMap::new();
    let mut directories = BTreeMap::new();
    let mut deleted_directories = BTreeMap::new();
    for revision in revisions {
        for path in &revision.paths {
            let key = path.path.as_str();
            if path.kind == "dir" {
                if matches!(path.action.as_str(), "A" | "R" | "D") {
                    directories
                        .entry(key)
                        .or_insert((revision.revision, path.action.as_str()));
                }
                if path.action == "D" {
                    deleted_directories.entry(key).or_insert(revision.revision);
                }
            } else if matches!(path.action.as_str(), "A" | "M" | "R" | "D") {
                files
                    .entry(key)
                    .and_modify(|(_, _, oldest)| *oldest = path.action.as_str())
                    .or_insert((
                        revision.revision,
                        path.action.as_str(),
                        path.action.as_str(),
                    ));
            }
        }
    }
    let mut entries = Vec::new();
    let mut restored_directories = BTreeMap::new();
    let parents = |path: &'a str| {
        path.match_indices('/')
            .filter(|(index, _)| *index > 0)
            .map(|(index, _)| &path[..index])
    };
    for (path, (revision, newest, oldest)) in files {
        let deleted = newest == "D"
            || parents(path).any(|parent| {
                deleted_directories
                    .get(parent)
                    .is_some_and(|&deleted_at| deleted_at > revision)
            });
        if deleted && oldest == "A" {
            continue;
        }
        if !deleted {
            for ancestor in parents(path).chain(std::iter::once(path)) {
                restored_directories
                    .entry(ancestor)
                    .and_modify(|latest: &mut u64| *latest = (*latest).max(revision))
                    .or_insert(revision);
            }
        }
        entries.push((
            svn_export_path(path, prefix)?,
            (!deleted).then(|| (path.to_owned(), revision)),
        ));
    }
    for (&path, &(revision, action)) in &directories {
        if action != "D" {
            for ancestor in parents(path) {
                restored_directories
                    .entry(ancestor)
                    .and_modify(|latest| *latest = (*latest).max(revision))
                    .or_insert(revision);
            }
        }
    }
    for (path, (revision, action)) in directories {
        if action == "D"
            && restored_directories
                .get(path)
                .is_none_or(|&restored| restored < revision)
        {
            entries.push((format!("{}/", svn_export_path(path, prefix)?), None));
        }
    }
    Ok(entries)
}

type HistoryTask = Task<Result<Page, rpc::Error>>;

struct HistoryFetch {
    connection: Connection,
    params: Value,
    task: Shared<HistoryTask>,
}

impl HistoryFetch {
    async fn load(
        self,
        panel: &WeakEntity<SvnPanel>,
        interactive: impl Fn(&SvnPanel) -> bool,
        cx: &mut gpui::AsyncWindowContext,
    ) -> Result<Page, rpc::Error> {
        match self.task.await {
            Err(error)
                if error.kind == "authentication"
                    && panel
                        .read_with(cx, |panel, _| interactive(panel))
                        .unwrap_or(false) =>
            {
                let client = self.connection.await?;
                let value = authentication::retry(
                    &client,
                    client.next_id(),
                    "read",
                    self.params,
                    error,
                    panel,
                    |panel, _| interactive(panel),
                    cx,
                )
                .await?;
                serde_json::from_value(value).map_err(decode_error)
            }
            result => result,
        }
    }
}

#[derive(Default)]
pub(super) struct Requests(BTreeMap<(PathBuf, String, Option<String>), WeakShared<HistoryTask>>);

impl Requests {
    pub(super) fn clear(&mut self) {
        self.0.clear();
    }

    pub(super) fn invalidate(&mut self, root: &Path) {
        self.0.retain(|(path, _, _), _| path != root);
    }

    fn share(
        &mut self,
        root: &Path,
        path: &str,
        before: Option<&str>,
        start: impl FnOnce() -> HistoryTask,
    ) -> Shared<HistoryTask> {
        let key = (root.to_owned(), path.to_owned(), before.map(str::to_owned));
        if let Some(request) = self.0.get(&key).and_then(WeakShared::upgrade) {
            return request;
        }
        self.0.retain(|_, request| request.upgrade().is_some());
        let request = start().shared();
        if let Some(weak) = request.downgrade() {
            self.0.insert(key, weak);
        }
        request
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_display_paths_only_strip_the_working_copy_prefix() {
        let repo = "https://example.org/svn/repo";
        let prefix = svn_export_prefix("https://example.org/svn/repo/ghhy/api", repo);
        let shown = |path| display_history_path(path, prefix.as_deref());
        assert_eq!(
            shown("/ghhy/api/app/enum/MessageTemplateEnum.php"),
            "app/enum/MessageTemplateEnum.php"
        );
        assert_eq!(shown("/ghhy/api"), ".");
        assert_eq!(
            shown("/ghhy/admin_code/app/index.php"),
            "/ghhy/admin_code/app/index.php"
        );
        assert_eq!(
            shown("/ghhy/api_backup/app/index.php"),
            "/ghhy/api_backup/app/index.php"
        );
        assert_eq!(shown("/"), "/");
        let repo_checkout = svn_export_prefix(repo, repo);
        assert_eq!(
            display_history_path("/app/index.php", repo_checkout.as_deref()),
            "app/index.php"
        );
        assert_eq!(display_history_path("/", repo_checkout.as_deref()), ".");
        assert_eq!(
            display_history_path("/app/index.php", None),
            "/app/index.php"
        );
    }

    #[gpui::test]
    async fn svn_history_tree_and_search_use_display_paths(cx: &mut gpui::TestAppContext) {
        let app_state = cx.update(workspace::AppState::test);
        let project = project::Project::test(app_state.fs.clone(), [], cx).await;
        let (_, cx) = cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));
        let log = cx.new_window_entity(|window, cx| {
            LogView::new(
                WeakEntity::new_invalid(),
                PathBuf::new(),
                ".".into(),
                "test".into(),
                window,
                cx,
            )
        });
        let changes = [
            ("/ghhy/api", "dir"),
            ("/ghhy/api/app/enum/MessageTemplateEnum.php", "file"),
            ("/ghhy/admin_code/app/index.php", "file"),
            ("/app/enum/MessageTemplateEnum.php", "file"),
        ]
        .map(|(path, kind)| ChangedPath {
            path: path.into(),
            kind: kind.into(),
            action: "M".into(),
        });
        log.update(cx, |log, _| {
            let prefix = Some("ghhy/api");
            let directory = |path: &str, repository_path: &str, depth| LogTreeRow::Directory {
                path: path.to_owned(),
                repository_path: repository_path.to_owned(),
                depth,
            };
            assert_eq!(
                log.path_tree(changes.iter(), prefix, &ChangedFilesQuery::default()),
                [
                    directory("/app", "/app", 0),
                    directory("/app/enum", "/app/enum", 1),
                    LogTreeRow::File { index: 3, depth: 2 },
                    directory("/ghhy", "/ghhy", 0),
                    directory("/ghhy/admin_code", "/ghhy/admin_code", 1),
                    directory("/ghhy/admin_code/app", "/ghhy/admin_code/app", 2),
                    LogTreeRow::File { index: 2, depth: 3 },
                    directory("app", "/ghhy/api/app", 0),
                    directory("app/enum", "/ghhy/api/app/enum", 1),
                    LogTreeRow::File { index: 1, depth: 2 },
                    LogTreeRow::File { index: 0, depth: 0 },
                ]
            );
            log.collapsed_paths.insert("/ghhy/api/app".into());
            let query = ChangedFilesQuery::from_text("app/enum/Message");
            let rows = log.path_tree(changes.iter(), prefix, &query);
            assert!(rows.contains(&LogTreeRow::File { index: 1, depth: 2 }));
            assert!(!rows.contains(&LogTreeRow::File { index: 2, depth: 3 }));
            let shown = changes[1].display_path(prefix);
            let name = "MessageTemplateEnum.php";
            assert_eq!(
                query
                    .label(name.into(), shown, shown.len() - name.len())
                    .highlight_indices(),
                &[0, 1, 2, 3, 4, 5, 6]
            );
            let hidden_prefix = ChangedFilesQuery::from_text("ghhy/api");
            assert!(
                log.path_tree(changes.iter(), prefix, &hidden_prefix)
                    .is_empty()
            );
            assert_eq!(
                changes[1].path,
                "/ghhy/api/app/enum/MessageTemplateEnum.php"
            );
        });
    }

    #[test]
    fn svn_zip_paths_strip_an_encoded_working_copy_prefix_on_segment_boundaries() {
        let repository = "https://example.org/svn/repo/";
        let prefix = svn_export_prefix(
            "https://example.org/svn/repo/tjhy/%E6%B5%8B%E8%AF%95/",
            repository,
        );
        assert_eq!(prefix.as_deref(), Some("tjhy/测试"));
        let applicable = |path| svn_export_path(path, prefix.as_deref());
        assert_eq!(
            applicable("/tjhy/测试/application/Order.php").unwrap(),
            "application/Order.php"
        );
        assert_eq!(
            applicable("/tjhy/测试2/application/Order.php").unwrap(),
            "tjhy/测试2/application/Order.php"
        );
        assert_eq!(
            applicable("/external/asset.bin").unwrap(),
            "external/asset.bin"
        );
        assert!(applicable("/tjhy/测试/../asset.bin").is_err());
        assert!(applicable("//absolute").is_err());
        assert!(applicable("/unsafe\\asset.bin").is_err());
        assert!(svn_export_prefix("https://example.org/svn/repository/tjhy", repository).is_none());
        assert!(svn_export_prefix("https://other.org/svn/repo/tjhy", repository).is_none());
        assert_eq!(
            svn_export_path("/application/Order.php", None).unwrap(),
            "application/Order.php"
        );
    }

    #[gpui::test]
    async fn svn_zip_uses_per_file_revisions_and_skips_final_deletions(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let revision = |revision, paths: &[(&str, &str, &str)]| Revision {
            revision,
            author: String::new(),
            date: String::new(),
            message: String::new(),
            paths: paths
                .iter()
                .map(|&(path, action, kind)| ChangedPath {
                    path: path.into(),
                    action: action.into(),
                    kind: kind.into(),
                })
                .collect(),
        };
        let latest = revision(
            16216,
            &[
                ("/tjhy/application/Order.php", "M", "file"),
                ("/tjhy/obsolete.php", "D", "file"),
                ("/tjhy/cache", "D", "dir"),
                ("/tjhy/recreated", "R", "dir"),
                ("/tjhy/rebuilt", "A", "dir"),
            ],
        );
        let middle = revision(
            16215,
            &[
                ("/tjhy/recreated", "D", "dir"),
                ("/tjhy/rebuilt", "D", "dir"),
            ],
        );
        let oldest = revision(
            16214,
            &[
                ("/tjhy/application/Order.php", "A", "file"),
                ("/tjhy/assets/image.png", "A", "file"),
                ("/tjhy/cache/stale.php", "M", "file"),
                ("/tjhy/cache/temporary.php", "A", "file"),
                ("/tjhy/obsolete.php", "A", "file"),
            ],
        );
        let directory = tempfile::tempdir().unwrap();
        for (selected, files, deleted) in [
            (
                vec![&latest],
                vec!["application/Order.php"],
                vec!["cache/", "obsolete.php"],
            ),
            (
                vec![&latest, &middle, &oldest],
                vec!["application/Order.php", "assets/image.png"],
                vec!["cache/", "cache/stale.php"],
            ),
        ] {
            let entries = svn_zip_entries(selected, Some("tjhy")).unwrap();
            assert!(
                entries
                    .iter()
                    .filter(|(_, source)| source.is_none())
                    .map(|(path, _)| path.as_str())
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .eq(deleted)
            );
            let destination = directory.path().join("selected.zip");
            let count = ExportPlan::new(entries)
                .unwrap()
                .write_zip(
                    destination.clone(),
                    &cx.executor(),
                    async |(path, revision)| {
                        Ok(match (path.as_str(), revision) {
                            ("/tjhy/application/Order.php", 16216) => b"<?php\r\nlatest\n".to_vec(),
                            ("/tjhy/assets/image.png", 16214) => vec![0, 0xff, b'\r', b'\n', 0x80],
                            _ => panic!("unexpected snapshot {path} at r{revision}"),
                        })
                    },
                )
                .await
                .unwrap();
            assert_eq!(count, files.len());
            let zip = async_zip::base::read::mem::ZipFileReader::new(
                smol::fs::read(destination).await.unwrap(),
            )
            .await
            .unwrap();
            assert!(
                zip.file()
                    .entries()
                    .iter()
                    .map(|entry| entry.filename().as_str().unwrap())
                    .eq(files)
            );
            for index in 0..count {
                let mut entry = zip.reader_with_entry(index).await.unwrap();
                let mut bytes = Vec::new();
                entry.read_to_end_checked(&mut bytes).await.unwrap();
                let expected: &[u8] = if index == 0 {
                    b"<?php\r\nlatest\n"
                } else {
                    &[0, 0xff, b'\r', b'\n', 0x80]
                };
                assert_eq!(bytes, expected);
            }
        }
    }

    #[gpui::test]
    async fn svn_zip_blocks_duplicate_export_and_recovers_after_cancel_or_failure(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let app_state = cx.update(workspace::AppState::test);
        let project = project::Project::test(app_state.fs.clone(), [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let panel = workspace.update_in(cx, |_, window, cx| {
            let workspace = cx.weak_entity();
            cx.new(|cx| SvnPanel::new(workspace, project, None, window, cx))
        });
        let dir = tempfile::tempdir().unwrap();
        let log = cx.new_window_entity(|window, cx| {
            let mut log = LogView::new(
                panel.downgrade(),
                dir.path().to_owned(),
                ".".into(),
                "test".into(),
                window,
                cx,
            );
            log.history.entries = vec![Revision {
                revision: 12,
                author: String::new(),
                date: String::new(),
                message: String::new(),
                paths: vec![ChangedPath {
                    path: "/test.php".into(),
                    kind: "file".into(),
                    action: "M".into(),
                }],
            }];
            log.history.selected = Some(12);
            log
        });
        log.update_in(cx, |log, window, cx| {
            log.export_zip(window, cx);
            assert!(log.zip_export_task.is_some());
            log.export_zip(window, cx);
        });
        cx.run_until_parked();
        cx.simulate_new_path_selection(|_| None);
        cx.condition(&log, |log, _| log.zip_export_task.is_none())
            .await;
        assert!(!cx.did_prompt_for_new_path());
        assert!(!cx.has_pending_prompt());

        log.update_in(cx, |log, window, cx| log.export_zip(window, cx));
        cx.run_until_parked();
        let destination = dir.path().join("failed.zip");
        cx.simulate_new_path_selection(|_| Some(destination.clone()));
        cx.condition(&log, |log, _| log.zip_export_task.is_none())
            .await;
        assert!(cx.has_pending_prompt());
        assert!(!destination.exists());
        cx.simulate_prompt_answer("OK");
    }

    #[gpui::test]
    async fn svn_log_range_combines_changes_to_the_same_file(cx: &mut gpui::TestAppContext) {
        let app_state = cx.update(workspace::AppState::test);
        let project = project::Project::test(app_state.fs.clone(), [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));
        let log = cx.new_window_entity(|window, cx| {
            let mut log = LogView::new(
                WeakEntity::new_invalid(),
                PathBuf::new(),
                ".".into(),
                "test".into(),
                window,
                cx,
            );
            log.history.entries = [12, 10, 5, 3]
                .into_iter()
                .map(|revision| Revision {
                    revision,
                    author: "Author".into(),
                    date: String::new(),
                    message: format!("Change {revision}"),
                    paths: std::iter::once(ChangedPath {
                        path: "/project/file.txt".into(),
                        kind: "file".into(),
                        action: "M".into(),
                    })
                    .chain(
                        match revision {
                            5 => Some("A"),
                            12 => Some("D"),
                            _ => None,
                        }
                        .map(|action| ChangedPath {
                            path: "/project/transient.txt".into(),
                            kind: "file".into(),
                            action: action.into(),
                        }),
                    )
                    .collect(),
                })
                .collect();
            log
        });
        workspace.update_in(cx, |workspace, window, cx| {
            workspace.add_item_to_active_pane(Box::new(log.clone()), None, true, window, cx);
        });
        log.update_in(cx, |log, window, cx| {
            log.focus.focus(window, cx);
            log.select_row(2, false, window, cx);
            log.select_row_with_mode(0, CommitLogSelectionMode::Range, false, window, cx);
            assert!(log.selected_rows().iter().eq([0, 1, 2]));
            assert_eq!(log.commit_range_files.len(), 1);
            assert_eq!(log.commit_range_files[0].path.path, "/project/file.txt");
            assert_eq!(log.commit_range_files[0].revisions, [12, 10, 5]);
        });
        cx.simulate_keystrokes("shift-down");
        log.read_with(cx, |log, _| assert!(log.selected_rows().iter().eq([1, 2])));
        log.update_in(cx, |log, window, cx| {
            let mut click = gpui::MouseClickEvent::default();
            click.up.modifiers = gpui::Modifiers::secondary_key();
            let click = ClickEvent::Mouse(click);
            log.click_row(0, &click, window, cx);
            log.click_row(1, &click, window, cx);
            assert!(log.selected_rows().iter().eq([0, 2]));
            assert_eq!(log.commit_range_files.len(), 1);
            assert_eq!(log.commit_range_files[0].revisions, [12, 5]);
            let tree = |log: &LogView, query: &ChangedFilesQuery| {
                log.path_tree(
                    log.commit_range_files.iter().map(|file| &file.path),
                    Some(""),
                    query,
                )
            };
            let empty_query = ChangedFilesQuery::default();
            assert!(matches!(
                tree(log, &empty_query).as_slice(),
                [
                    LogTreeRow::Directory { depth: 0, .. },
                    LogTreeRow::File { index: 0, depth: 1 }
                ]
            ));
            log.collapsed_paths.insert("/project".into());
            assert_eq!(
                tree(log, &empty_query),
                [LogTreeRow::Directory {
                    path: "project".into(),
                    repository_path: "/project".into(),
                    depth: 0
                }]
            );
            assert!(ChangedFilesSearch::popup(&log.changed_files_search, cx).is_none());
            let query = ChangedFilesQuery::from_text("PROJECT/FILE");
            assert!(matches!(
                tree(log, &query).as_slice(),
                [
                    LogTreeRow::Directory { .. },
                    LogTreeRow::File { index: 0, .. }
                ]
            ));
            let query = ChangedFilesQuery::from_text("missing");
            assert!(tree(log, &query).is_empty());
            log.toggle_file_view(cx);
            assert!(!log.tree_view);
            assert!(log.selected_rows().iter().eq([0, 2]));
            assert_eq!(log.commit_range_files[0].revisions, [12, 5]);
            log.select_row(0, false, window, cx);
            assert!(log.selected_rows().iter().eq([0]));
            log.click_row(0, &click, window, cx);
            assert!(log.history.selected.is_none());
            assert!(log.commit_range_files.is_empty());
        });
    }

    #[gpui::test]
    async fn retrying_failed_history_starts_a_provider_connection(cx: &mut gpui::TestAppContext) {
        let app_state = cx.update(workspace::AppState::test);
        let project = project::Project::test(app_state.fs.clone(), [], cx).await;
        let window = cx.add_window(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let panel = window
            .update(cx, |_, window, cx| {
                let workspace = cx.weak_entity();
                cx.new(|cx| SvnPanel::new(workspace, project, None, window, cx))
            })
            .unwrap();
        let executable = std::env::current_exe().unwrap().join("missing-provider");
        let root = PathBuf::from("working-copy");
        panel.update(cx, |panel, _| {
            panel.enabled = true;
            panel.provider = Some(Provider::Bundled(executable));
            panel.selected_root = Some(root.clone());
            panel.history.visible = true;
            panel
                .history
                .repositories
                .entry(root.clone())
                .or_default()
                .failed = true;
        });

        for _ in 0..2 {
            window
                .update(cx, |_, window, cx| {
                    panel.update(cx, |panel, cx| {
                        assert!(panel.client.is_none());
                        assert!(panel.connecting.is_none());
                        panel.load_history(false, window, cx);
                        assert!(panel.connecting.is_some());
                        let history = panel.history.active(&root).unwrap();
                        assert!(history.loading.is_some());
                        assert!(!history.failed);
                    });
                })
                .unwrap();
            cx.run_until_parked();
            panel.read_with(cx, |panel, _| {
                assert!(panel.connecting.is_none());
                let history = panel.history.active(&root).unwrap();
                assert!(history.loading.is_none());
                assert!(history.failed);
            });
        }
    }

    #[gpui::test]
    async fn sidebar_search_filters_cached_revisions_without_changing_normal_history(
        cx: &mut gpui::TestAppContext,
    ) {
        let app_state = cx.update(workspace::AppState::test);
        let project = project::Project::test(app_state.fs.clone(), [], cx).await;
        let window = cx.add_window(|window, cx| Workspace::test_new(project.clone(), window, cx));
        window
            .update(cx, |_, window, cx| {
                let workspace = cx.weak_entity();
                let panel = cx.new(|cx| SvnPanel::new(workspace, project, None, window, cx));
                panel.update(cx, |panel, cx| {
                    let root = PathBuf::from("checkout");
                    panel.selected_root = Some(root.clone());
                    panel.history.visible = true;
                    let history = panel.history.repositories.entry(root.clone()).or_default();
                    history.receive_in_panel(
                        Page {
                            revisions: [(87, "Update README"), (61, "修复用户列表")]
                                .into_iter()
                                .map(|(revision, message)| Revision {
                                    revision,
                                    message: message.to_owned(),
                                    author: String::new(),
                                    date: String::new(),
                                    paths: Vec::new(),
                                })
                                .collect(),
                            next_before: None,
                        },
                        false,
                    );
                    for (query, revision) in [("readme", 87), ("R61", 61), ("用户", 61)] {
                        panel.search_panel_history(
                            ChangedFilesQuery::from_text(query),
                            false,
                            window,
                            cx,
                        );
                        assert!(
                            panel
                                .history
                                .active(&root)
                                .unwrap()
                                .entries
                                .iter()
                                .map(|entry| entry.revision)
                                .eq([revision])
                        );
                    }
                    panel.dismiss_panel_history_search(window, cx);
                    assert_eq!(panel.history.active(&root).unwrap().entries.len(), 2);
                });
            })
            .unwrap();
    }

    #[gpui::test]
    async fn sidebar_history_search_limits_requests_and_reloads_from_head(
        cx: &mut gpui::TestAppContext,
    ) {
        let app_state = cx.update(workspace::AppState::test);
        let project = project::Project::test(app_state.fs.clone(), [], cx).await;
        let window = cx.add_window(|window, cx| Workspace::test_new(project.clone(), window, cx));
        let root = PathBuf::from("checkout");
        let page = |revision, next_before| Page {
            revisions: vec![Revision {
                revision,
                author: String::new(),
                date: String::new(),
                message: "Fix issue".into(),
                paths: Vec::new(),
            }],
            next_before,
        };
        let (panel, requests) = window
            .update(cx, |_, window, cx| {
                let workspace = cx.weak_entity();
                let panel = cx.new(|cx| SvnPanel::new(workspace, project, None, window, cx));
                let requests = panel.update(cx, |panel, cx| {
                    panel.selected_root = Some(root.clone());
                    panel.history.visible = true;
                    panel.connecting = Some(
                        Task::ready(Err(rpc::Error {
                            kind: "test".into(),
                            message: "Unexpected provider request".into(),
                        }))
                        .shared(),
                    );
                    panel
                        .history
                        .repositories
                        .entry(root.clone())
                        .or_default()
                        .receive_in_panel(page(100, Some(99)), false);
                    let requests = (1..=MAX_HISTORY_SEARCH_PAGES)
                        .map(|offset| {
                            let revision = 100 - offset as u64;
                            panel.history_requests.share(
                                &root,
                                ".",
                                Some(&revision.to_string()),
                                || Task::ready(Ok(page(revision, Some(revision - 1)))),
                            )
                        })
                        .collect::<Vec<_>>();
                    panel.search_panel_history(
                        ChangedFilesQuery::from_text("fix"),
                        false,
                        window,
                        cx,
                    );
                    requests
                });
                (panel, requests)
            })
            .unwrap();
        cx.run_until_parked();
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(150));
        cx.run_until_parked();
        let head = window
            .update(cx, |_, window, cx| {
                panel.update(cx, |panel, cx| {
                    let history = panel.history.active(&root).unwrap();
                    assert_eq!(history.entries.len(), MAX_HISTORY_SEARCH_PAGES + 1);
                    assert!(history.search_limited);
                    assert!(!history.failed);
                    assert!(history.loading.is_none());
                    let head = panel
                        .history_requests
                        .share(&root, ".", None, || Task::ready(Ok(page(101, None))));
                    panel.load_history(false, window, cx);
                    let history = panel.history.active(&root).unwrap();
                    assert!(history.entries.is_empty());
                    assert!(!history.search_limited);
                    head
                })
            })
            .unwrap();
        cx.run_until_parked();
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(150));
        cx.run_until_parked();
        panel.read_with(cx, |panel, _| {
            let history = panel.history.active(&root).unwrap();
            assert!(history.entries.iter().map(|entry| entry.revision).eq([101]));
            assert!(!history.search_limited);
            assert!(history.loading.is_none());
            assert_eq!(
                panel.history.unsearched(&root).unwrap().entries[0].revision,
                101
            );
        });
        drop((head, requests));
    }

    #[test]
    fn shares_matching_in_flight_history_until_invalidated() {
        let mut requests = Requests::default();
        let root = Path::new("/checkout");
        let start = || {
            Task::ready(Ok(Page {
                revisions: Vec::new(),
                next_before: None,
            }))
        };
        let first = requests.share(root, ".", None, start);
        let same = requests.share(root, ".", None, start);
        let another_page = requests.share(root, ".", Some("1"), start);
        let another_path = requests.share(root, "file.txt", None, start);
        assert!(first.ptr_eq(&same));
        assert!(!first.ptr_eq(&another_page));
        assert!(!first.ptr_eq(&another_path));

        requests.invalidate(root);
        let refreshed = requests.share(root, ".", None, start);
        assert!(!first.ptr_eq(&refreshed));
    }

    #[test]
    fn switching_working_copies_reuses_history_and_pagination() {
        let first_root = Path::new("first");
        let second_root = Path::new("second");
        let mut panel = PanelHistory::default();
        let first = panel.repositories.entry(first_root.into()).or_default();
        for (revision, append) in [(9, false), (8, true)] {
            first.receive_in_panel(
                Page {
                    revisions: vec![Revision {
                        revision,
                        author: String::new(),
                        date: String::new(),
                        message: String::new(),
                        paths: Vec::new(),
                    }],
                    next_before: Some(revision - 1),
                },
                append,
            );
        }
        first.panel.expanded.insert(8);
        first.panel.focused = Some(HistoryRow {
            revision: 8,
            path: None,
        });
        first.panel.list.scroll_to(ListOffset {
            item_ix: 1,
            offset_in_item: px(4.),
        });
        panel.filtered = Some(("file.txt".into(), History::default()));
        panel.reset_view(Some(first_root));

        assert!(panel.active(second_root).is_none());
        let first = panel
            .active(first_root)
            .expect("cached working copy history");
        assert_eq!(first.entries.len(), 2);
        assert_eq!(first.next_page(), Some(7));
        assert!(first.panel.expanded.contains(&8));
        assert_eq!(first.panel.focused.map(|row| row.revision), Some(8));
        assert_eq!(first.panel.list.logical_scroll_top().item_ix, 1);
        assert!(!first.needs_load(true));
    }

    #[test]
    fn inactive_history_restarts_pagination_at_the_first_discarded_revision() {
        let root = Path::new("checkout");
        let mut panel = PanelHistory::default();
        let history = panel.repositories.entry(root.into()).or_default();
        history.receive_in_panel(
            Page {
                revisions: (1..=CACHED_PANEL_REVISIONS as u64 + 2)
                    .rev()
                    .map(|revision| Revision {
                        revision,
                        author: String::new(),
                        date: String::new(),
                        message: String::new(),
                        paths: Vec::new(),
                    })
                    .collect(),
                next_before: None,
            },
            false,
        );
        history.selected = Some(1);
        history.panel.expanded.insert(1);
        panel.reset_view(Some(root));

        let history = panel.active(root).expect("cached working copy history");
        assert_eq!(history.entries.len(), CACHED_PANEL_REVISIONS);
        assert_eq!(history.next_page(), Some(2));
        assert_eq!(history.selected, None);
        assert!(history.panel.expanded.is_empty());
    }

    #[test]
    fn refreshing_an_overlapping_page_keeps_older_rows_and_preserves_scroll_intent() {
        let page = |revisions: &[u64], next_before| Page {
            revisions: revisions
                .iter()
                .map(|&revision| Revision {
                    revision,
                    author: String::new(),
                    date: String::new(),
                    message: String::new(),
                    paths: Vec::new(),
                })
                .collect(),
            next_before,
        };
        let mut history = History::default();
        history.receive_in_panel(page(&[9, 8, 7], Some(6)), false);
        history.receive_in_panel(page(&[6, 5], None), true);
        history.panel.list.scroll_to(ListOffset {
            item_ix: 3,
            offset_in_item: px(4.),
        });
        history.receive_in_panel(page(&[10, 9, 8], Some(7)), false);

        let top = history.panel.list.logical_scroll_top();
        assert_eq!(
            history.panel.rows.get(top.item_ix).map(|row| row.revision),
            Some(6)
        );
        assert_eq!(top.offset_in_item, px(4.));
        assert_eq!(history.entries.len(), 6);
        assert_eq!(history.next_page(), None);

        history.panel.list.scroll_to(ListOffset::default());
        history.receive_in_panel(page(&[11, 10, 9], Some(8)), false);

        let top = history.panel.list.logical_scroll_top();
        assert_eq!(top.item_ix, 0);
        assert_eq!(top.offset_in_item, px(0.));
        assert_eq!(history.panel.rows.first().map(|row| row.revision), Some(11));
    }

    #[test]
    fn reuses_a_successful_empty_result_until_invalidated() {
        let mut history = History::default();
        assert!(history.needs_load(false));
        history.loading = Some(Task::ready(()));
        assert!(!history.needs_load(true));
        history.loading = None;
        history.failed = true;
        assert!(!history.needs_load(false));
        assert!(history.needs_load(true));
        history.receive(
            Page {
                revisions: Vec::new(),
                next_before: None,
            },
            false,
        );
        assert!(!history.needs_load(true));
        history.invalidate();
        assert!(history.needs_load(false));
    }
}

impl History {
    fn trim_cached_pages(&mut self) {
        if self.entries.len() <= CACHED_PANEL_REVISIONS {
            return;
        }
        self.loading = None;
        self.entries.truncate(CACHED_PANEL_REVISIONS);
        self.next_before = self
            .entries
            .last()
            .and_then(|entry| entry.revision.checked_sub(1))
            .filter(|revision| *revision > 0);
        let retained = |revision: &u64| {
            self.entries
                .binary_search_by(|entry| revision.cmp(&entry.revision))
                .is_ok()
        };
        self.selected = self.selected.filter(retained);
        self.panel.expanded.retain(retained);
        self.panel.rebuild(&self.entries);
    }

    fn invalidate(&mut self) {
        self.loaded = false;
        self.failed = false;
        self.loading = None;
    }

    fn needs_load(&self, retry_failed: bool) -> bool {
        !self.loaded && self.loading.is_none() && (!self.failed || retry_failed)
    }

    fn next_page(&self) -> Option<u64> {
        self.next_before
            .filter(|_| self.loaded && self.loading.is_none())
    }

    fn receive_in_panel(&mut self, mut page: Page, append: bool) {
        if !append
            && page.next_before.is_some()
            && let Some(last) = page.revisions.last()
            && let Ok(overlap) = self
                .entries
                .binary_search_by(|entry| last.revision.cmp(&entry.revision))
            && let Some(older) = self.entries.get(overlap + 1..)
            && !older.is_empty()
        {
            page.revisions.extend(older.iter().cloned());
            page.next_before = self.next_before;
        }
        self.receive(page, append);
        if !append {
            self.panel.expanded.retain(|revision| {
                self.entries
                    .binary_search_by(|entry| revision.cmp(&entry.revision))
                    .is_ok()
            });
        }
        self.panel.rebuild(&self.entries);
    }

    fn can_auto_paginate(&self) -> bool {
        !self.failed && self.next_page().is_some() && self.panel.near_end()
    }

    fn receive(&mut self, page: Page, append: bool) {
        if append {
            self.entries.extend(page.revisions);
        } else {
            self.entries = page.revisions;
            self.selected = self
                .selected
                .filter(|selected| self.entries.iter().any(|entry| entry.revision == *selected));
        }
        self.next_before = page.next_before;
        self.loaded = true;
        self.failed = false;
    }
}

impl SvnPanel {
    pub(super) fn dismiss_panel_history_search(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.history.search = None;
        self.history_search
            .update(cx, |search, cx| search.dismiss(window, cx));
    }

    pub(super) fn update_panel_history_search(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let query = self.history_search.read(cx).query(cx);
        if query.is_empty() || !self.history.visible {
            self.history.search = None;
        } else if self
            .history
            .search
            .as_ref()
            .is_none_or(|(current, _)| *current != query)
        {
            self.search_panel_history(query, false, window, cx);
        }
    }

    fn search_panel_history(
        &mut self,
        query: ChangedFilesQuery,
        refresh: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(root) = self.selected_root.clone() else {
            return;
        };
        let filtered = self.history.filtered.is_some();
        let path = self
            .history
            .filtered
            .as_ref()
            .map_or_else(|| ".".to_owned(), |(path, _)| path.clone());
        let matches = |entry: &Revision, query: &ChangedFilesQuery| {
            query.matches(&entry.message) || query.matches(&format!("r{}", entry.revision))
        };
        let mut result = History::default();
        let mut before = None;
        if refresh && let Some(history) = self.history.state_mut(&root, filtered) {
            history.invalidate();
        }
        if let Some(history) = self
            .history
            .unsearched(&root)
            .filter(|history| !refresh && history.loaded)
        {
            let revisions = history
                .entries
                .iter()
                .filter(|entry| matches(entry, &query))
                .cloned()
                .collect();
            result.receive_in_panel(
                Page {
                    revisions,
                    next_before: None,
                },
                false,
            );
            before = history.next_before;
        }
        if before.is_some() || !result.loaded {
            let query = query.clone();
            result.loading = Some(cx.spawn_in(window, async move |panel, cx| {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(150))
                    .await;
                for page_index in 0..MAX_HISTORY_SEARCH_PAGES {
                    let revision = before.map(|revision| revision.to_string());
                    let fetch = panel.update(cx, |panel, cx| {
                        panel.request_history(&root, &path, revision.as_deref(), cx)
                    });
                    let page = match fetch {
                        Ok(Some(fetch)) => {
                            fetch
                                .load(
                                    &panel,
                                    |panel| {
                                        panel.history.visible
                                            && panel.selected_root.as_ref() == Some(&root)
                                            && panel
                                                .history
                                                .search
                                                .as_ref()
                                                .is_some_and(|(current, _)| *current == query)
                                    },
                                    cx,
                                )
                                .await
                        }
                        Ok(None) => Err(rpc::Error {
                            kind: "unavailable".into(),
                            message: t!("Failed to load commit history").to_string(),
                        }),
                        Err(_) => return,
                    };
                    let applied = panel.update(cx, |panel, cx| {
                        if panel.selected_root.as_ref() != Some(&root)
                            || panel
                                .history
                                .search
                                .as_ref()
                                .is_none_or(|(current, _)| *current != query)
                        {
                            return false;
                        }
                        if refresh
                            && page_index == 0
                            && let Ok(page) = &page
                        {
                            let cached = if filtered {
                                panel.history.state_mut(&root, true)
                            } else {
                                Some(panel.history.repositories.entry(root.clone()).or_default())
                            };
                            if let Some(cached) = cached {
                                cached.receive_in_panel(page.clone(), false);
                            }
                        }
                        let Some((_, history)) = panel.history.search.as_mut() else {
                            return false;
                        };
                        match page {
                            Ok(mut page) => {
                                before = page.next_before.take();
                                page.revisions.retain(|entry| matches(entry, &query));
                                history.receive_in_panel(page, true);
                                if before.is_none() || page_index + 1 == MAX_HISTORY_SEARCH_PAGES {
                                    history.search_limited = before.is_some();
                                    history.loading = None;
                                }
                            }
                            Err(error) => {
                                before = None;
                                history.loading = None;
                                history.failed = error.kind != "cancelled";
                                if history.failed {
                                    let url = panel.repo().map(|repo| repo.copy.url.clone());
                                    panel.record_error(&error, url);
                                }
                            }
                        }
                        cx.notify();
                        true
                    });
                    if !applied.unwrap_or(false) || before.is_none() {
                        break;
                    }
                }
            }));
        }
        self.history.search = Some((query, result));
    }

    pub(super) fn preload_history(
        &mut self,
        retry_failed: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(root) = self.selected_root.as_deref() else {
            return;
        };
        let interactive = retry_failed && self.history.visible;
        if let Some(history) = self.history.repositories.get_mut(root) {
            history.interactive |= interactive;
            if !history.needs_load(retry_failed) {
                return;
            }
        }
        self.load_panel_history(None, None, false, interactive, window, cx);
    }

    pub(super) fn load_history(
        &mut self,
        append: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.load_visible_history(append, true, window, cx);
    }

    fn load_visible_history(
        &mut self,
        append: bool,
        interactive: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some((query, _)) = &self.history.search {
            if !append {
                self.search_panel_history(query.clone(), true, window, cx);
                cx.notify();
            }
            return;
        }
        let before = if append {
            let Some(history) = self
                .selected_root
                .as_deref()
                .and_then(|root| self.history.active(root))
            else {
                return;
            };
            let Some(revision) = history.next_page() else {
                return;
            };
            Some(revision.to_string())
        } else {
            None
        };
        let path = self.history.filtered.as_ref().map(|(path, _)| path.clone());
        self.load_panel_history(path, before.as_deref(), append, interactive, window, cx);
    }

    pub(super) fn open_filtered_history(
        &mut self,
        path: String,
        before: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dismiss_panel_history_search(window, cx);
        self.history.filtered = Some((path.clone(), History::default()));
        self.history.visible = true;
        self.load_panel_history(Some(path), before, false, true, window, cx);
    }

    fn load_panel_history(
        &mut self,
        path: Option<String>,
        before: Option<&str>,
        append: bool,
        interactive: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.busy || (!interactive && !self.has_provider_connection()) {
            return;
        }
        let Some(root) = self.selected_root.clone() else {
            return;
        };
        let Some(fetch) = self.request_history(&root, path.as_deref().unwrap_or("."), before, cx)
        else {
            cx.notify();
            return;
        };
        let filtered = path.is_some();
        let history = if filtered {
            let Some(history) = self.history.state_mut(&root, true) else {
                return;
            };
            history
        } else {
            self.history.repositories.entry(root.clone()).or_default()
        };
        history.failed = false;
        history.interactive = interactive;
        history.loading = Some(cx.spawn_in(window, async move |this, cx| {
            let result = fetch
                .load(
                    &this,
                    |panel| {
                        panel.selected_root.as_ref() == Some(&root)
                            && panel.history.visible
                            && filtered == panel.history.filtered.is_some()
                            && panel
                                .history
                                .unsearched(&root)
                                .is_some_and(|history| history.interactive)
                    },
                    cx,
                )
                .await;
            this.update_in(cx, |this, _, cx| {
                let selected = this.selected_root.as_ref() == Some(&root);
                if filtered && !selected {
                    return;
                }
                let active =
                    selected && this.history.visible && filtered == this.history.filtered.is_some();
                let Some(history) = this.history.state_mut(&root, filtered) else {
                    return;
                };
                history.loading = None;
                match result {
                    Ok(page) => history.receive_in_panel(page, append),
                    Err(error) => {
                        history.failed = true;
                        if error.kind != "cancelled" {
                            log::debug!("SVN history for {}: {}", root.display(), error.message);
                            if active && history.interactive {
                                let url = this.repo().map(|repo| repo.copy.url.clone());
                                this.record_error(&error, url);
                            }
                        }
                    }
                }
                if active {
                    cx.notify();
                }
            })
            .log_err();
        }));
        cx.notify();
    }

    fn request_history(
        &mut self,
        root: &Path,
        path: &str,
        before: Option<&str>,
        cx: &mut Context<Self>,
    ) -> Option<HistoryFetch> {
        let connection = self.connection(cx)?;
        let before = before.filter(|revision| *revision != "HEAD");
        let params = self.repository_params(
            root,
            json!({"operation":"history", "path":path, "before":before}),
        );
        let credentials = self.request_credentials("read", &params);
        let task = self.history_requests.share(root, path, before, || {
            let connection = connection.clone();
            let params = params.clone();
            cx.background_spawn(async move {
                let client = connection.await?;
                let value = client
                    .request_with_credentials(
                        client.next_id(),
                        "read",
                        params,
                        credentials.as_ref(),
                    )
                    .await?;
                serde_json::from_value(value).map_err(decode_error)
            })
        });
        Some(HistoryFetch {
            connection,
            params,
            task,
        })
    }

    pub(super) fn discard_history_for(&mut self, root: &Path) {
        self.history_requests.invalidate(root);
        self.history.repositories.remove(root);
        if self.selected_root.as_deref() == Some(root) {
            self.history.filtered = None;
            if self.history.visible {
                self.change_list.scroll_to_top();
            }
        }
    }

    pub(super) fn invalidate_repository_history(&mut self, root: &Path) {
        self.history_requests.invalidate(root);
        if let Some(history) = self.history.repositories.get_mut(root) {
            history.invalidate();
        }
    }

    pub(super) fn reconcile_repository_history(&mut self, repos: &[Repo]) {
        self.history.repositories.retain(|root, _| {
            let present = repos.iter().any(|repo| &repo.copy.root == root);
            if !present {
                self.history_requests.invalidate(root);
            }
            present
        });
        for repo in repos {
            self.reconcile_working_copy_history(&repo.copy);
        }
    }

    pub(super) fn reconcile_working_copy_history(&mut self, copy: &Copy) {
        let Some(previous) = self.repos.iter().find(|repo| repo.copy.root == copy.root) else {
            return;
        };
        if copy.url != previous.copy.url || copy.repository_url != previous.copy.repository_url {
            self.discard_history_for(&copy.root);
        } else if copy.revision != previous.copy.revision {
            self.invalidate_repository_history(&copy.root);
        }
    }

    pub(super) fn invalidate_history_after_write(
        &mut self,
        root: &Path,
        switched: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.selected_root.as_deref() == Some(root) {
            self.dismiss_panel_history_search(window, cx);
        }
        // The following status scan preloads the repository history using the updated working copy.
        if switched {
            self.discard_history_for(root);
        } else {
            self.invalidate_repository_history(root);
            if self.selected_root.as_deref() == Some(root)
                && self.history.visible
                && let Some((path, _)) = &self.history.filtered
            {
                self.load_panel_history(Some(path.clone()), None, false, false, window, cx);
            }
        }
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let logs = workspace
            .read(cx)
            .items_of_type::<LogView>(cx)
            .filter_map(|log| {
                let view = log.read(cx);
                (view.root == root).then(|| (log.clone(), view.path.clone()))
            })
            .collect::<Vec<_>>();
        for (log, path) in logs {
            if self.has_provider_connection()
                && let Some(task) = self.request_history(root, &path, None, cx)
            {
                log.update(cx, |log, cx| log.load(task, false, false, window, cx));
            }
        }
    }

    pub(super) fn open_log(&mut self, path: &str, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(root), Some(workspace)) = (self.selected_root.clone(), self.workspace.upgrade())
        else {
            return;
        };
        let path = path.to_owned();
        let panel = cx.weak_entity();
        let name = root
            .file_name()
            .unwrap_or(root.as_os_str())
            .to_string_lossy()
            .into_owned();
        let existing = workspace.read(cx).items_of_type::<LogView>(cx).find(|log| {
            let log = log.read(cx);
            log.root == root && log.path == path
        });
        if let Some(existing) = existing {
            workspace.update(cx, |workspace, cx| {
                workspace.activate_item(&existing, true, true, window, cx);
            });
            return;
        }
        let Some(task) = self.request_history(&root, &path, None, cx) else {
            return;
        };
        workspace.update(cx, |workspace, cx| {
            let log = cx.new(|cx| LogView::new(panel, root, path, name, window, cx));
            log.update(cx, |log, cx| log.load(task, false, true, window, cx));
            let search = log.read(cx).search.focus_handle(cx);
            workspace.add_item_to_active_pane(Box::new(log), None, true, window, cx);
            search.focus(window, cx);
        });
    }

    pub(super) fn history_path_prefix(&self, root: &Path) -> Option<String> {
        let copy = &self.repos.iter().find(|repo| repo.copy.root == root)?.copy;
        svn_export_prefix(&copy.url, &copy.repository_url)
    }

    fn open_revision(
        &mut self,
        root: PathBuf,
        revision: u64,
        target: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.enabled || self.busy || self.client.is_none() {
            return;
        }
        let target_key = target.as_deref().map(history_path_key);
        if let Some(complete) =
            preview::reveal_revision(&self.workspace, &root, revision, target_key, window, cx)
        {
            if !matches!(
                &self.preview_request,
                Some(PreviewRequest::Revision { root: pending_root, revision: pending_revision, focused: false, .. })
                    if *pending_root == root && *pending_revision == revision
            ) {
                self.cancel_preview_request();
                if !complete {
                    self.request_revision_review(root, revision, None, false, true, window, cx);
                }
            }
            return;
        }
        if let Some(PreviewRequest::Revision {
            root: pending_root,
            revision: pending_revision,
            target: pending_target,
            focused,
            background,
            ..
        }) = &mut self.preview_request
            && *pending_root == root
            && *pending_revision == revision
        {
            if !*focused && target.is_none() {
                *pending_target = target;
                *background = false;
                return;
            }
            if *focused && pending_target.as_deref() == target_key {
                return;
            }
        }
        self.request_revision_review(root, revision, target, true, false, window, cx);
    }

    fn open_revision_file_range(
        &mut self,
        root: PathBuf,
        file: &CommitRangeFile,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(client) = self.client.clone().filter(|_| self.enabled && !self.busy) else {
            return;
        };
        let (Some(&oldest), Some(&newest)) = (file.revisions.last(), file.revisions.first()) else {
            return;
        };
        let Some(from) = oldest.checked_sub(1) else {
            return;
        };
        let url = self
            .repos
            .iter()
            .find(|repo| repo.copy.root == root)
            .map(|repo| repo.copy.url.clone());
        let params = self.repository_params(
            &root,
            json!({
                "operation": "revision_file_range",
                "path": file.path.path,
                "from": from,
                "to": newest,
                "added": file.added,
                "deleted": file.deleted,
            }),
        );
        self.request_preview(client, Some(root), params, Output::Diff, url, window, cx);
    }

    pub(super) fn request_revision_review(
        &mut self,
        root: PathBuf,
        revision: u64,
        target: Option<String>,
        focus_file: bool,
        background: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(client) = self.client.clone() else {
            return;
        };
        let url = self
            .repos
            .iter()
            .find(|repo| repo.copy.root == root)
            .map(|repo| repo.copy.url.clone());
        let params = self.repository_params(
            &root,
            json!({
                "operation":"revision_review",
                "revision":revision,
                "include_files":true,
                "path":target,
                "focus_path":target.as_ref().filter(|_| focus_file),
                "background":background,
            }),
        );
        self.request_preview(
            client,
            Some(root),
            params,
            Output::RevisionReview { revision },
            url,
            window,
            cx,
        );
    }

    pub(super) fn history_tabs(&self, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.theme().colors();
        let border = colors.border;
        let hover = colors.element_hover;
        let inactive = colors.editor_background.opacity(0.6);
        let count = self.repo().map_or(0, Repo::change_count);
        let tab = |history: bool, name: SharedString| {
            let active = self.history.visible == history;
            h_flex()
                .id(if history {
                    "svn-history-tab"
                } else {
                    "svn-changes-tab"
                })
                .h_full()
                .flex_1()
                .gap_1()
                .min_w_0()
                .justify_center()
                .cursor_pointer()
                .border_b_1()
                .when(!active, |tab| {
                    tab.bg(inactive).border_color(border.opacity(0.6))
                })
                .hover(move |style| style.bg(hover))
                .child(Label::new(name).color(if active { Color::Default } else { Color::Muted }))
                .when(!history && count > 0, |tab| {
                    tab.child(
                        Label::new(format!("({count})"))
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                })
                .on_click(cx.listener(move |this, _, window, cx| {
                    if this.busy
                        || (this.history.visible == history && this.history.filtered.is_none())
                    {
                        return;
                    }
                    this.change_list.scroll_to_top();
                    this.dismiss_panel_history_search(window, cx);
                    this.history.reset_view(this.selected_root.as_deref());
                    this.history.visible = history;
                    if history {
                        this.history_search
                            .read(cx)
                            .focus_handle()
                            .clone()
                            .focus(window, cx);
                        this.preload_history(true, window, cx);
                    } else {
                        this.changed_files_search
                            .read(cx)
                            .focus_handle()
                            .clone()
                            .focus(window, cx);
                    }
                    cx.notify();
                }))
        };
        h_flex()
            .h(ui::Tab::container_height(cx))
            .w_full()
            .child(tab(false, t!("Changes")))
            .child(
                ui::Divider::vertical()
                    .color(ui::DividerColor::BorderFaded)
                    .h_full(),
            )
            .child(tab(true, t!("History")))
            .into_any_element()
    }

    pub(super) fn history_keys(
        &mut self,
        event: &gpui::KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.busy
            || !self.history.visible
            || !(self.focus.is_focused(window)
                || self
                    .history_search
                    .read(cx)
                    .focus_handle()
                    .is_focused(window))
            || event.keystroke.modifiers != gpui::Modifiers::default()
        {
            return;
        }
        let Some(root) = self.selected_root.clone() else {
            return;
        };
        let Some(history) = self.history.active_mut(&root) else {
            return;
        };
        let key = event.keystroke.key.as_ref();
        let current = history
            .panel
            .focused
            .and_then(|row| history.panel.row_index(row));
        let row = current
            .and_then(|index| history.panel.rows.get(index))
            .copied();
        let selected = match (key, row) {
            ("pageup" | "pagedown", _) => {
                let height = history.panel.list.viewport_bounds().size.height;
                history
                    .panel
                    .list
                    .scroll_by(if key == "pageup" { -height } else { height });
                cx.stop_propagation();
                cx.notify();
                return;
            }
            ("up", _) => current.unwrap_or(0).saturating_sub(1),
            ("down", _) => current.map_or(0, |index| index + 1),
            ("right", Some(row))
                if row.path.is_none() && !history.panel.expanded.contains(&row.revision) =>
            {
                history.panel.expanded.insert(row.revision);
                history.panel.rebuild(&history.entries);
                current.unwrap_or(0)
            }
            ("right", _) => current.map_or(0, |index| index + 1),
            ("left", Some(row)) if history.panel.expanded.remove(&row.revision) => {
                history.panel.rebuild(&history.entries);
                history
                    .panel
                    .row_index(HistoryRow {
                        revision: row.revision,
                        path: None,
                    })
                    .unwrap_or(0)
            }
            ("left", _) => current.unwrap_or(0).saturating_sub(1),
            ("enter", _) => {
                if let Some(row) = row.or_else(|| history.panel.rows.first().copied()) {
                    self.activate_history_row(row, window, cx);
                }
                cx.stop_propagation();
                return;
            }
            _ => return,
        };
        let index = selected.min(history.panel.rows.len().saturating_sub(1));
        if let Some(row) = history.panel.rows.get(index).copied() {
            history.panel.focused = Some(row);
            history.panel.list.scroll_to_reveal_item(index);
            cx.notify();
        }
        cx.stop_propagation();
    }

    fn activate_history_row(
        &mut self,
        row: HistoryRow,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(root) = self.selected_root.clone() else {
            return;
        };
        let Some(history) = self.history.active_mut(&root) else {
            return;
        };
        history.panel.focused = Some(row);
        if let Some(path_index) = row.path {
            let path = history
                .entries
                .iter()
                .find(|entry| entry.revision == row.revision)
                .and_then(|entry| entry.paths.get(path_index))
                .filter(|change| {
                    change.kind != "dir" && matches!(change.action.as_str(), "A" | "D" | "M" | "R")
                })
                .map(|change| change.path.clone());
            if let Some(path) = path {
                self.open_revision(root, row.revision, Some(path), window, cx);
            }
        } else {
            if !history.panel.expanded.remove(&row.revision) {
                history.panel.expanded.insert(row.revision);
            }
            history.panel.rebuild(&history.entries);
        }
        cx.notify();
    }

    pub(super) fn render_history(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(root) = self.selected_root.as_ref() else {
            return gpui::Empty.into_any_element();
        };
        let history = self.history.active(root);
        let searching = self.history.search.is_some();
        let Some(history) = history.filter(|history| !history.entries.is_empty()) else {
            let failed = history.is_some_and(|history| history.failed);
            let loading = history.is_some_and(|history| history.loading.is_some())
                || (self.scanning && history.is_none_or(|history| history.needs_load(false)));
            let limited = history.is_some_and(|history| history.search_limited);
            let message = if limited {
                t!("No matching revisions in the scanned history")
            } else if loading && searching {
                t!("Searching…")
            } else if loading {
                t!("Loading Commit History…")
            } else if failed {
                t!("Failed to load commit history")
            } else if searching {
                t!("No matching revisions")
            } else {
                t!("No commits yet")
            };
            return panel_ui::panel_placeholder(message, loading)
                .when(failed && !loading, |placeholder| {
                    placeholder.child(
                        Button::new("svn-retry-empty-history", t!("Retry"))
                            .disabled(self.busy)
                            .on_click(cx.listener(|panel, _, window, cx| {
                                panel.load_history(false, window, cx)
                            })),
                    )
                })
                .when(limited, |placeholder| {
                    placeholder.child(self.history_search_limit(cx))
                })
                .into_any_element();
        };
        let list_state = history.panel.list.clone();
        let root = root.clone();
        let path = self.history.filtered.as_ref().map(|(path, _)| path.clone());
        let panel = cx.weak_entity();
        v_flex()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .when_some(
                path.as_ref().filter(|path| path.as_str() != "."),
                |panel, path| {
                    panel.child(
                        div().px_2().py_1().child(
                            Label::new(path.clone())
                                .size(LabelSize::Small)
                                .color(Color::Muted)
                                .truncate_middle(),
                        ),
                    )
                },
            )
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .child(
                        list(list_state.clone(), cx.processor(Self::render_history_row))
                            .size_full(),
                    )
                    .when(
                        !searching
                            && !self.busy
                            && !history.failed
                            && history.next_page().is_some(),
                        {
                            let list_state = list_state.clone();
                            move |element| {
                                element.on_children_prepainted(move |_, window, cx| {
                                    if list_state.item_is_below_viewport(
                                        list_state.item_count().saturating_sub(5),
                                    ) != Some(false)
                                    {
                                        return;
                                    }
                                    let panel = panel.clone();
                                    let root = root.clone();
                                    let path = path.clone();
                                    window.defer(cx, move |window, cx| {
                                        panel
                                            .update(cx, |panel, cx| {
                                                if !panel.busy
                                                    && panel.history.search.is_none()
                                                    && panel.history.visible
                                                    && panel.selected_root.as_ref() == Some(&root)
                                                    && panel
                                                        .history
                                                        .filtered
                                                        .as_ref()
                                                        .map(|(path, _)| path)
                                                        == path.as_ref()
                                                    && panel
                                                        .history
                                                        .active(&root)
                                                        .is_some_and(History::can_auto_paginate)
                                                {
                                                    panel.load_visible_history(
                                                        true, false, window, cx,
                                                    );
                                                }
                                            })
                                            .log_err();
                                    });
                                })
                            }
                        },
                    )
                    .vertical_scrollbar_for(&list_state, window, cx),
            )
            .when(
                (searching || history.next_before.is_some())
                    && (history.loading.is_some() || history.failed),
                |panel| {
                    let loading = history.loading.is_some();
                    panel.child(
                        h_flex()
                            .gap_2()
                            .px_2()
                            .py_1()
                            .child(
                                Label::new(if searching && loading {
                                    t!("Searching…")
                                } else if loading {
                                    t!("Loading Commit History…")
                                } else {
                                    t!("Failed to load commit history")
                                })
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                            )
                            .when(!loading, |row| {
                                row.child(
                                    Button::new("svn-retry-history", t!("Retry"))
                                        .disabled(
                                            self.busy
                                                || !searching && history.next_page().is_none(),
                                        )
                                        .on_click(cx.listener(move |panel, _, window, cx| {
                                            panel.load_history(!searching, window, cx)
                                        })),
                                )
                            }),
                    )
                },
            )
            .when(history.search_limited, |panel| {
                panel.child(self.history_search_limit(cx))
            })
            .into_any_element()
    }

    fn history_search_limit(&self, cx: &Context<Self>) -> impl IntoElement {
        v_flex()
            .px_2()
            .py_1()
            .gap_1()
            .child(
                Label::new(t!(
                    "Search reached the sidebar limit. Open SVN Log to continue."
                ))
                .size(LabelSize::Small)
                .color(Color::Muted),
            )
            .child(
                Button::new("svn-search-open-log", t!("Open SVN Log"))
                    .disabled(self.busy)
                    .on_click(cx.listener(|panel, _, window, cx| {
                        let path = panel
                            .history
                            .filtered
                            .as_ref()
                            .map(|(path, _)| path.clone());
                        panel.open_log(path.as_deref().unwrap_or("."), window, cx);
                    })),
            )
    }

    fn render_history_row(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(history) = self
            .selected_root
            .as_deref()
            .and_then(|root| self.history.active(root))
        else {
            return gpui::Empty.into_any_element();
        };
        let Some(row) = history.panel.rows.get(index).copied() else {
            return gpui::Empty.into_any_element();
        };
        let revision = row.revision;
        let Ok(entry_index) = history
            .entries
            .binary_search_by(|entry| revision.cmp(&entry.revision))
        else {
            return gpui::Empty.into_any_element();
        };
        let entry = &history.entries[entry_index];
        let colors = cx.theme().colors();
        let hover = colors.element_hover;
        let selected = colors.element_selected;
        let focus = colors.panel_focused_border;
        let focused = history.panel.focused == Some(row)
            && (self.focus.is_focused(window)
                || self
                    .history_search
                    .read(cx)
                    .focus_handle()
                    .is_focused(window));
        if let Some(path_index) = row.path {
            let Some(changed) = entry.paths.get(path_index) else {
                return gpui::Empty.into_any_element();
            };
            let action = &changed.action;
            let prefix = self
                .repo()
                .and_then(|repo| svn_export_prefix(&repo.copy.url, &repo.copy.repository_url));
            let display_path = display_history_path(&changed.path, prefix.as_deref());
            let diffable =
                changed.kind != "dir" && matches!(action.as_str(), "A" | "D" | "M" | "R");
            return h_flex()
                .id(format!("svn-history-change-{revision}-{path_index}"))
                .h(rems(1.75))
                .w_full()
                .min_w_0()
                .gap_1p5()
                .pl_6()
                .pr_2()
                .border_1()
                .border_color(if focused {
                    focus
                } else {
                    gpui::transparent_black()
                })
                .when(focused, |row| row.bg(selected))
                .when(diffable && !self.busy, |element| {
                    element
                        .cursor_pointer()
                        .hover(move |row| row.bg(hover))
                        .on_click(cx.listener(move |panel, _, window, cx| {
                            panel
                                .history_search
                                .read(cx)
                                .focus_handle()
                                .clone()
                                .focus(window, cx);
                            panel.activate_history_row(row, window, cx);
                        }))
                })
                .tooltip(Tooltip::text(changed.path.clone()))
                .child(if changed.kind == "dir" {
                    Icon::new(IconName::Folder)
                        .size(IconSize::Small)
                        .color(Color::Muted)
                } else {
                    panel_ui::status_icon(action)
                })
                .child(panel_ui::path_label(display_path, action == "D"))
                .into_any_element();
        }
        let first = entry_index == 0;
        let last = entry_index + 1 == history.entries.len();
        let expanded = history.panel.expanded.contains(&revision);
        let graph = self.view_options.history_graph;
        let query = self
            .history
            .search
            .as_ref()
            .map(|(query, _)| query)
            .cloned()
            .unwrap_or_default();
        let accent = colors.text_accent;
        let background = colors.panel_background;
        let now = time::OffsetDateTime::now_utc();
        let dot = || {
            Label::new("•")
                .size(LabelSize::Small)
                .color(Color::Muted)
                .alpha(0.5)
                .flex_none()
        };
        let subject: SharedString = entry
            .message
            .lines()
            .next()
            .unwrap_or_default()
            .to_owned()
            .into();
        let age = time::OffsetDateTime::parse(
            &entry.date,
            &time::format_description::well_known::Rfc3339,
        )
        .map(|date| {
            time_format::format_local_timestamp(date, now, time_format::TimestampFormat::Relative)
        })
        .unwrap_or_default();
        let id = format!("r{revision}");
        let tooltip = [
            id.as_str(),
            entry.author.as_str(),
            entry.date.as_str(),
            entry.message.as_str(),
        ]
        .join("\n");
        v_flex()
            .id(("svn-revision", revision as usize))
            .w_full()
            .min_w_0()
            .px_2()
            .when(!graph, |row| row.py_1().gap_0p5())
            .cursor_pointer()
            .border_1()
            .border_color(if focused {
                focus
            } else {
                gpui::transparent_black()
            })
            .hover(move |row| row.bg(hover))
            .when(expanded || focused, |row| row.bg(selected))
            .when_else(
                graph,
                |row| {
                    row.child(
                        h_flex()
                            .h(rems(1.75))
                            .w_full()
                            .gap_1p5()
                            .child(
                                div()
                                    .relative()
                                    .w(rems(0.9))
                                    .h_full()
                                    .flex_none()
                                    .child(
                                        div()
                                            .absolute()
                                            .left(rems(0.4))
                                            .top(if first { rems(0.875) } else { rems(0.) })
                                            .bottom(if last || expanded {
                                                rems(0.875)
                                            } else {
                                                rems(0.)
                                            })
                                            .w(px(1.))
                                            .bg(accent.opacity(0.65)),
                                    )
                                    .child(
                                        div()
                                            .absolute()
                                            .top(rems(0.625))
                                            .left(rems(0.18))
                                            .size(rems(0.5))
                                            .rounded_full()
                                            .border_1()
                                            .border_color(accent)
                                            .bg(background),
                                    ),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(query.label(subject.clone(), &subject, 0).truncate()),
                            )
                            .child(
                                query
                                    .label(id.clone().into(), &id, 0)
                                    .color(Color::Muted)
                                    .flex_none(),
                            ),
                    )
                },
                |row| {
                    row.child(
                        query
                            .label(subject.clone(), &subject, 0)
                            .size(LabelSize::Default)
                            .truncate(),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .min_w_0()
                            .gap_1p5()
                            .child(
                                Icon::new(IconName::Person)
                                    .size(IconSize::Small)
                                    .color(Color::Muted),
                            )
                            .when(!entry.author.is_empty(), |row| {
                                row.child(
                                    Label::new(entry.author.clone())
                                        .size(LabelSize::Small)
                                        .color(Color::Muted)
                                        .truncate(),
                                )
                                .child(dot())
                            })
                            .when(!age.is_empty(), |row| {
                                row.child(
                                    Label::new(age)
                                        .size(LabelSize::Small)
                                        .color(Color::Muted)
                                        .flex_none(),
                                )
                                .child(dot())
                            })
                            .child(
                                query
                                    .label(id.clone().into(), &id, 0)
                                    .color(Color::Muted)
                                    .flex_none(),
                            ),
                    )
                },
            )
            .tooltip(Tooltip::text(tooltip))
            .on_click(cx.listener(move |panel, _, window, cx| {
                panel
                    .history_search
                    .read(cx)
                    .focus_handle()
                    .clone()
                    .focus(window, cx);
                panel.activate_history_row(row, window, cx);
            }))
            .into_any_element()
    }
}

struct LogView {
    panel: WeakEntity<SvnPanel>,
    root: PathBuf,
    path: String,
    title: SharedString,
    focus: FocusHandle,
    nav_history: Option<ItemNavHistory>,
    history: History,
    commit_selection: CommitLogSelection<u64>,
    commit_range_files: Vec<CommitRangeFile>,
    zip_export_task: Option<Task<()>>,
    search: Entity<Editor>,
    query: String,
    matches: Vec<usize>,
    case_sensitive: bool,
    error: Option<String>,
    table: Entity<TableInteractionState>,
    columns: Entity<RedistributableColumnsState>,
    details_scroll: ScrollHandle,
    range_scroll: UniformListScrollHandle,
    changed_files_search: Entity<ChangedFilesSearch>,
    tree_view: bool,
    collapsed_paths: BTreeSet<String>,
    stats: VecDeque<(u64, Option<DiffStat>)>,
    stats_error: Option<String>,
    stats_request: Option<(Arc<rpc::Client>, u64, Task<()>)>,
    _search_event: Subscription,
    _columns_observation: Subscription,
}

impl LogView {
    fn new(
        panel: WeakEntity<SvnPanel>,
        root: PathBuf,
        path: String,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let search = cx.new(|cx| {
            let mut search = Editor::single_line(window, cx);
            search.set_placeholder_text(t!("Search SVN revisions…").as_ref(), window, cx);
            search
        });
        let subscription = cx.subscribe(&search, |this, search, event, cx| {
            if !matches!(event, editor::EditorEvent::BufferEdited) {
                return;
            }
            let query = search.read(cx).text(cx).trim().to_owned();
            if this.query != query {
                this.query = query;
                this.update_matches(cx);
                cx.notify();
            }
        });
        let table = cx.new(|cx| TableInteractionState::new(cx));
        let columns = cx.new(|_| {
            RedistributableColumnsState::new(
                4,
                [0.59, 0.18, 0.14, 0.09]
                    .map(DefiniteLength::Fraction)
                    .to_vec(),
                vec![TableResizeBehavior::Resizable; 4],
            )
        });
        let columns_observation = cx.observe(&columns, |_, _, cx| cx.notify());
        let title = if path == "." {
            format!("{} · {name}", t!("SVN Log"))
        } else {
            format!("{} · {path}", t!("SVN Log"))
        };
        Self {
            panel,
            root,
            path,
            title: title.into(),
            focus: cx.focus_handle(),
            nav_history: None,
            history: History::default(),
            commit_selection: CommitLogSelection::default(),
            commit_range_files: Vec::new(),
            zip_export_task: None,
            search,
            query: String::new(),
            matches: Vec::new(),
            case_sensitive: false,
            error: None,
            table,
            columns,
            details_scroll: ScrollHandle::new(),
            range_scroll: UniformListScrollHandle::new(),
            changed_files_search: ChangedFilesSearch::new(window, cx, |this| {
                this.details_scroll.set_offset(gpui::point(px(0.), px(0.)));
                this.range_scroll.scroll_to_item(0, ScrollStrategy::Top);
            }),
            tree_view: true,
            collapsed_paths: BTreeSet::new(),
            stats: VecDeque::new(),
            stats_error: None,
            stats_request: None,
            _search_event: subscription,
            _columns_observation: columns_observation,
        }
    }

    fn request(&mut self, append: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.history.loading.is_some() {
            return;
        }
        let before = append
            .then_some(self.history.next_before)
            .flatten()
            .map(|revision| revision.to_string());
        let Ok(Some(task)) = self.panel.update(cx, |panel, cx| {
            panel.request_history(&self.root, &self.path, before.as_deref(), cx)
        }) else {
            return;
        };
        self.load(task, append, true, window, cx);
    }

    fn load(
        &mut self,
        fetch: HistoryFetch,
        append: bool,
        interactive: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.error = None;
        let panel = self.panel.clone();
        self.history.loading = Some(cx.spawn_in(window, async move |this, cx| {
            let result = fetch.load(&panel, |_| interactive, cx).await;
            this.update_in(cx, |this, window, cx| {
                this.history.loading = None;
                match result {
                    Ok(page) => {
                        this.history.receive(page, append);
                        if !append {
                            let entries = &this.history.entries;
                            this.commit_selection
                                .retain(&mut this.history.selected, |revision| {
                                    Self::revision_row_in(entries, revision).is_some()
                                });
                            this.rebuild_commit_range();
                            if this.selected_rows().count() == 1 {
                                this.load_stats(window, cx);
                            } else {
                                this.cancel_stats();
                            }
                        }
                        this.update_matches(cx);
                    }
                    Err(error) if error.kind == "cancelled" => {}
                    Err(error) => this.error = Some(error.message),
                }
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }

    fn update_matches(&mut self, cx: &App) {
        self.matches.clear();
        if self.query.is_empty() {
            return;
        }
        let query = if self.case_sensitive {
            self.query.clone()
        } else {
            self.query.to_lowercase()
        };
        let contains = |text: &str| {
            if self.case_sensitive {
                text.contains(&query)
            } else {
                text.to_lowercase().contains(&query)
            }
        };
        let prefix = self.path_prefix(cx);
        self.matches
            .extend(
                self.history
                    .entries
                    .iter()
                    .enumerate()
                    .filter_map(|(index, entry)| {
                        (contains(&format!("r{}", entry.revision))
                            || contains(&entry.message)
                            || contains(&entry.author)
                            || entry
                                .paths
                                .iter()
                                .any(|path| contains(path.display_path(prefix.as_deref()))))
                        .then_some(index)
                    }),
            );
    }

    fn selected_row(&self) -> Option<usize> {
        let selected = self.history.selected?;
        self.revision_row(selected)
    }

    fn revision_row(&self, revision: u64) -> Option<usize> {
        Self::revision_row_in(&self.history.entries, revision)
    }

    fn revision_row_in(entries: &[Revision], revision: u64) -> Option<usize> {
        entries
            .binary_search_by(|entry| revision.cmp(&entry.revision))
            .ok()
    }

    fn selected_rows(&self) -> SelectedCommitRows {
        self.commit_selection
            .rows(self.history.selected, |revision| {
                self.revision_row(revision)
            })
    }

    fn rebuild_commit_range(&mut self) {
        self.commit_range_files.clear();
        let rows = self.selected_rows();
        if rows.count() > 1 {
            let mut files = BTreeMap::new();
            for entry in rows
                .iter()
                .filter_map(|index| self.history.entries.get(index))
            {
                for path in entry.paths.iter().filter(|path| path.kind != "dir") {
                    let file = files.entry(&path.path).or_insert_with(|| CommitRangeFile {
                        path: path.clone(),
                        revisions: Vec::new(),
                        added: false,
                        deleted: path.action == "D",
                    });
                    file.revisions.push(entry.revision);
                    file.added = path.action == "A";
                }
            }
            self.commit_range_files = files
                .into_values()
                .filter(|file| !(file.added && file.deleted))
                .map(|mut file| {
                    if file.revisions.len() > 1 {
                        file.path.action = match (file.added, file.deleted) {
                            (true, false) => "A",
                            (false, true) => "D",
                            _ => "M",
                        }
                        .into();
                    }
                    file
                })
                .collect();
        }
    }

    fn select_row(
        &mut self,
        index: usize,
        scroll: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.select_row_with_mode(index, CommitLogSelectionMode::Single, scroll, window, cx);
    }

    fn select_row_with_mode(
        &mut self,
        index: usize,
        mode: CommitLogSelectionMode,
        scroll: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(entry) = self.history.entries.get(index) else {
            return;
        };
        let (selection, primary) = self.commit_selection.select(
            self.history.selected,
            entry.revision,
            mode,
            |revision| self.revision_row(revision),
            |index| self.history.entries.get(index).map(|entry| entry.revision),
        );
        if self.history.selected != primary || self.commit_selection != selection {
            self.history.selected = primary;
            self.commit_selection = selection;
            self.rebuild_commit_range();
            self.range_scroll.scroll_to_item(0, ScrollStrategy::Top);
            self.collapsed_paths.clear();
            self.details_scroll.set_offset(gpui::point(px(0.), px(0.)));
        }
        if self.selected_rows().count() == 1 {
            self.load_stats(window, cx);
        } else {
            self.cancel_stats();
        }
        if scroll {
            self.table
                .read(cx)
                .scroll_handle
                .scroll_to_item(index, ScrollStrategy::Center);
        }
        cx.notify();
    }

    fn click_row(
        &mut self,
        index: usize,
        event: &ClickEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focus.focus(window, cx);
        let mode = CommitLogSelectionMode::from_modifiers(event.modifiers());
        self.select_row_with_mode(index, mode, false, window, cx);
        if event.click_count() > 1 && mode == CommitLogSelectionMode::Single {
            self.open_selected_revision(window, cx);
        }
    }

    fn move_match(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let matches = &self.matches;
        let Some((first, last)) = matches.first().zip(matches.last()) else {
            return;
        };
        let selected = self.selected_row();
        let next = if forward {
            matches
                .iter()
                .find(|&&row| selected.is_none_or(|selected| row > selected))
                .unwrap_or(first)
        } else {
            matches
                .iter()
                .rev()
                .find(|&&row| selected.is_none_or(|selected| row < selected))
                .unwrap_or(last)
        };
        self.select_row(*next, true, window, cx);
    }

    fn cancel_stats(&mut self) {
        if let Some((client, id, _)) = self.stats_request.take() {
            client.cancel(id);
        }
    }

    fn cached_stats(&self, revision: u64) -> Option<Option<DiffStat>> {
        self.stats
            .iter()
            .find(|(cached, _)| *cached == revision)
            .map(|(_, stats)| *stats)
    }

    fn close_details(&mut self, cx: &mut Context<Self>) {
        self.history.selected = None;
        self.commit_selection = CommitLogSelection::default();
        self.commit_range_files.clear();
        self.cancel_stats();
        cx.notify();
    }

    fn load_stats(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(revision) = self.history.selected else {
            return;
        };
        self.cancel_stats();
        self.stats_error = None;
        if let Some(index) = self.stats.iter().position(|(key, _)| *key == revision)
            && let Some(entry) = self.stats.remove(index)
        {
            self.stats.push_front(entry);
            return;
        }
        let Ok(Some((client, params, credentials))) = self.panel.read_with(cx, |panel, _| {
            let client = panel.client.clone()?;
            let params = panel.repository_params(
                &self.root,
                json!({"operation":"revision_review","revision":revision}),
            );
            let credentials = panel.request_credentials("read", &params);
            Some((client, params, credentials))
        }) else {
            return;
        };
        let id = client.next_id();
        let task = cx.background_spawn({
            let client = client.clone();
            async move {
                let result = client
                    .request_with_credentials(id, "read", params, credentials.as_ref())
                    .await?;
                serde_json::from_value::<Option<DiffStat>>(result["stats"].clone())
                    .map_err(decode_error)
            }
        });
        self.stats_request = Some((
            client,
            id,
            cx.spawn_in(window, async move |this, cx| {
                let result = task.await;
                this.update(cx, |this, cx| {
                    if this.history.selected != Some(revision)
                        || !this
                            .stats_request
                            .as_ref()
                            .is_some_and(|(_, pending, _)| *pending == id)
                    {
                        return;
                    }
                    this.stats_request = None;
                    match result {
                        Ok(stats) => {
                            this.stats.push_front((revision, stats));
                            this.stats.truncate(CACHED_REVISION_STATS);
                        }
                        Err(error) => this.stats_error = Some(error.message),
                    }
                    cx.notify();
                })
                .log_err();
            }),
        ));
    }

    fn open_selected_revision(&self, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_rows().count() == 1
            && let Some(revision) = self.history.selected
        {
            self.open_commit(revision, None, window, cx);
        }
    }

    fn open_commit(&self, revision: u64, file: Option<String>, window: &mut Window, cx: &mut App) {
        let panel = self.panel.clone();
        let root = self.root.clone();
        // Pane activation deactivates the current item, which may be this log.
        window.defer(cx, move |window, cx| {
            panel
                .update(cx, |panel, cx| {
                    panel.open_revision(root, revision, file, window, cx);
                })
                .log_err();
        });
    }

    fn revision_menu(
        revision: u64,
        message: String,
        root: PathBuf,
        panel: WeakEntity<SvnPanel>,
        available: bool,
        window: &mut Window,
        cx: &mut App,
    ) -> Entity<ContextMenu> {
        let number = format!("r{revision}");
        ContextMenu::build(window, cx, |menu, _, _| {
            menu.item(
                ui::ContextMenuEntry::new(t!("View Commit"))
                    .disabled(!available)
                    .handler(move |window, cx| {
                        panel
                            .update(cx, |panel, cx| {
                                panel.open_revision(root.clone(), revision, None, window, cx);
                            })
                            .log_err();
                    }),
            )
            .separator()
            .entry(format!("{} {number}", t!("Copy")), None, move |_, cx| {
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(number.clone()));
            })
            .item(
                ui::ContextMenuEntry::new(format!("{} {}", t!("Copy"), t!("Commit Message")))
                    .disabled(message.is_empty())
                    .handler(move |_, cx| {
                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(message.clone()));
                    }),
            )
        })
    }

    fn can_open_revision(&self, cx: &App) -> bool {
        self.panel
            .read_with(cx, |panel, _| !panel.busy && panel.client.is_some())
            .unwrap_or(false)
    }

    fn key_down(
        &mut self,
        event: &gpui::KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.changed_files_search.read(cx).is_editing(window, cx) {
            return;
        }
        let search_focused = self.search.focus_handle(cx).is_focused(window);
        match event.keystroke.key.as_ref() {
            "enter" if search_focused && !self.query.is_empty() => {
                self.move_match(!event.keystroke.modifiers.shift, window, cx);
            }
            "enter" if !search_focused => self.open_selected_revision(window, cx),
            "escape" if self.history.selected.is_some() => {
                self.close_details(cx);
            }
            key @ ("up" | "down" | "home" | "end") if !search_focused => {
                let Some(last) = self.history.entries.len().checked_sub(1) else {
                    return;
                };
                let index = match (key, self.selected_row()) {
                    ("up", Some(index)) => index.saturating_sub(1),
                    ("down", Some(index)) => (index + 1).min(last),
                    ("end" | "up", None) | ("end", Some(_)) => last,
                    _ => 0,
                };
                let mode = if event.keystroke.modifiers.shift {
                    CommitLogSelectionMode::Range
                } else {
                    CommitLogSelectionMode::Single
                };
                self.select_row_with_mode(index, mode, true, window, cx);
            }
            _ => return,
        }
        cx.stop_propagation();
    }

    fn toggle_file_view(&mut self, cx: &mut Context<Self>) {
        self.tree_view = !self.tree_view;
        self.details_scroll.set_offset(gpui::point(px(0.), px(0.)));
        self.range_scroll.scroll_to_item(0, ScrollStrategy::Top);
        cx.notify();
    }

    fn file_view_toggle(&self, cx: &Context<Self>) -> IconButton {
        IconButton::new("svn-log-toggle-files-view", IconName::ListTree)
            .icon_size(IconSize::Small)
            .toggle_state(self.tree_view)
            .tooltip(Tooltip::text(if self.tree_view {
                t!("Show Flat View")
            } else {
                t!("Show Tree View")
            }))
            .on_click(cx.listener(|this, _, _, cx| {
                this.toggle_file_view(cx);
            }))
    }

    fn zip_export_button(&self, cx: &Context<Self>) -> IconButton {
        commit_export::button(
            false,
            self.zip_export_task.is_some(),
            cx.listener(|log, _, window, cx| log.export_zip(window, cx)),
        )
    }

    fn export_zip(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.zip_export_task.is_some() {
            return;
        }
        let selected = self.selected_rows();
        let selected = selected
            .iter()
            .filter_map(|index| self.history.entries.get(index))
            .collect::<Vec<_>>();
        let (Some(newest), Some(oldest)) = (selected.first(), selected.last()) else {
            return;
        };
        let revision_name = if oldest.revision == newest.revision {
            format!("r{}", newest.revision)
        } else {
            format!("r{}-r{}", oldest.revision, newest.revision)
        };
        let Ok((copy, workspace)) = self.panel.read_with(cx, |panel, _| {
            let copy = panel
                .repos
                .iter()
                .find(|repo| repo.copy.root == self.root)
                .map(|repo| repo.copy.clone());
            (copy, panel.workspace.clone())
        }) else {
            return;
        };
        let prefix = copy
            .as_ref()
            .and_then(|copy| svn_export_prefix(&copy.url, &copy.repository_url));
        let plan = svn_zip_entries(selected, prefix.as_deref()).and_then(ExportPlan::new);
        let root = self.root.clone();
        let filename = commit_export::filename(
            root.file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default(),
            &revision_name,
        );
        let panel = self.panel.clone();
        let export = commit_export::start(
            plan,
            root,
            filename,
            workspace,
            window,
            cx,
            async move |(path, revision), cx| {
                let copy = copy.as_ref().ok_or_else(|| {
                    anyhow::anyhow!("{}", t!("The SVN working copy is unavailable."))
                })?;
                Self::read_zip_snapshot(&panel, copy, path, revision, cx).await
            },
        );
        self.zip_export_task = Some(cx.spawn(async move |this, cx| {
            export.await;
            this.update(cx, |this, cx| {
                this.zip_export_task = None;
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    async fn read_zip_snapshot(
        panel: &WeakEntity<SvnPanel>,
        copy: &Copy,
        path: String,
        revision: u64,
        cx: &mut gpui::AsyncWindowContext,
    ) -> anyhow::Result<Vec<u8>> {
        let params = json!({
            "root": copy.root,
            "expected_url": copy.url,
            "operation": "revision_file_bytes",
            "path": path,
            "revision": revision,
        });
        let connection = panel
            .update(cx, |panel, cx| panel.connection(cx))?
            .ok_or_else(|| anyhow::anyhow!("{}", t!("The SVN provider connection was closed.")))?;
        let client = connection
            .await
            .map_err(|error| anyhow::anyhow!(error.message))?;
        let result = authentication::request(
            &client,
            client.next_id(),
            "read",
            params,
            panel,
            |panel, _| {
                panel
                    .repos
                    .iter()
                    .any(|repo| repo.copy.root == copy.root && repo.copy.url == copy.url)
            },
            cx,
        )
        .await
        .map_err(|error| anyhow::anyhow!(error.message))?;
        cx.background_spawn(async move {
            if let Some(warning) = result["warning"].as_str() {
                log::warn!("SVN export: {warning}");
            }
            let encoded = result["content"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("{}", t!("Invalid SVN provider reply.")))?;
            Ok(base64::engine::general_purpose::STANDARD.decode(encoded)?)
        })
        .await
    }

    fn commit_range_details(
        &self,
        count: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let query = self.changed_files_search.read(cx).query(cx);
        let prefix = self.path_prefix(cx);
        let paths = self.commit_range_files.iter().map(|file| &file.path);
        let matching_files = paths
            .clone()
            .enumerate()
            .filter_map(|(index, file)| {
                query
                    .matches(file.display_path(prefix.as_deref()))
                    .then_some(index)
            })
            .collect::<Vec<_>>();
        let tree = self
            .tree_view
            .then(|| self.path_tree(paths, prefix.as_deref(), &query));
        let count_rows = tree.as_ref().map_or(matching_files.len(), Vec::len);
        let no_matches =
            !query.is_empty() && matching_files.is_empty() && !self.commit_range_files.is_empty();
        ChangedFilesSearch::scope(v_flex(), &self.changed_files_search, cx)
            .min_w_0()
            .size_full()
            .border_l_1()
            .border_color(cx.theme().colors().border_variant)
            .child(git_ui::git_graph::commit_range_header(
                count,
                Some(self.commit_range_files.len()),
                ChangedFilesSearch::button(&self.changed_files_search),
                self.file_view_toggle(cx),
                self.zip_export_button(cx),
                cx.listener(|this, _, _, cx| {
                    this.close_details(cx);
                }),
            ))
            .child(ui::Divider::horizontal())
            .children(ChangedFilesSearch::popup(&self.changed_files_search, cx))
            .when(no_matches, |panel| panel.child(query.no_matches()))
            .when(self.commit_range_files.is_empty(), |panel| {
                panel.child(
                    Label::new(t!("No changed files"))
                        .color(Color::Muted)
                        .mx_2(),
                )
            })
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .child(
                        uniform_list(
                            "svn-log-commit-range-files",
                            count_rows,
                            cx.processor(move |this, rows, _, cx| {
                                this.commit_range_file_rows(
                                    rows,
                                    tree.as_deref(),
                                    &matching_files,
                                    prefix.as_deref(),
                                    &query,
                                    cx,
                                )
                            }),
                        )
                        .size_full()
                        .track_scroll(&self.range_scroll),
                    )
                    .vertical_scrollbar_for(&self.range_scroll, window, cx),
            )
            .into_any_element()
    }

    fn commit_range_file_rows(
        &self,
        rows: Range<usize>,
        tree: Option<&[LogTreeRow]>,
        matching_files: &[usize],
        prefix: Option<&str>,
        query: &ChangedFilesQuery,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        rows.filter_map(|index| {
            let (file_index, depth) = if let Some(tree) = tree {
                match tree.get(index)? {
                    LogTreeRow::Directory {
                        path,
                        repository_path,
                        depth,
                    } => {
                        return Some(self.directory_row(path, repository_path, *depth, query, cx));
                    }
                    LogTreeRow::File { index, depth } => (*index, *depth),
                }
            } else {
                (*matching_files.get(index)?, 0)
            };
            let flat = tree.is_none();
            let file = self.commit_range_files.get(file_index)?;
            let display_path = file.path.display_path(prefix);
            if let [revision] = file.revisions.as_slice() {
                return Some(self.changed_path_row(
                    &file.path,
                    display_path,
                    depth,
                    flat,
                    *revision,
                    query,
                    cx,
                ));
            }
            let panel = self.panel.clone();
            let root = self.root.clone();
            let row = Self::changed_path_item(
                ("svn-range-file", index).into(),
                &file.path,
                display_path,
                depth,
                flat,
                query,
            )
            .on_click({
                let panel = panel.clone();
                let root = root.clone();
                let file = file.clone();
                move |_, window, cx| {
                    panel
                        .update(cx, |panel, cx| {
                            panel.open_revision_file_range(root.clone(), &file, window, cx);
                        })
                        .log_err();
                }
            });
            let file = file.clone();
            let copy_path = display_path.to_owned();
            Some(
                right_click_menu(("svn-range-file-menu", index))
                    .menu(move |window, cx| {
                        ContextMenu::build(window, cx, |mut menu, _, _| {
                            for &revision in &file.revisions {
                                let panel = panel.clone();
                                let root = root.clone();
                                let path = file.path.path.clone();
                                menu =
                                    menu.entry(format!("r{revision}"), None, move |window, cx| {
                                        panel
                                            .update(cx, |panel, cx| {
                                                panel.open_revision(
                                                    root.clone(),
                                                    revision,
                                                    Some(path.clone()),
                                                    window,
                                                    cx,
                                                );
                                            })
                                            .log_err();
                                    });
                            }
                            let copy_path = copy_path.clone();
                            menu.separator().entry(t!("Copy Path"), None, move |_, cx| {
                                cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                                    copy_path.clone(),
                                ));
                            })
                        })
                    })
                    .trigger(move |_, _, _| row)
                    .into_any_element(),
            )
        })
        .collect()
    }

    fn details(&self, entry: &Revision, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let revision = entry.revision;
        let number = format!("r{revision}");
        let colors = cx.theme().colors();
        let border = colors.border_variant;
        let author_background = colors.element_background;
        let files = entry.paths.iter().filter(|path| path.kind != "dir").count();
        let query = self.changed_files_search.read(cx).query(cx);
        let changed_paths = self.changed_paths(entry, &query, cx);
        ChangedFilesSearch::scope(v_flex(), &self.changed_files_search, cx)
            .min_w_0()
            .size_full()
            .border_l_1()
            .border_color(border)
            .child(
                v_flex()
                    .relative()
                    .flex_none()
                    .w_full()
                    .p_2()
                    .gap_2()
                    .child(
                        div().absolute().top_2().right_2().child(
                            IconButton::new("svn-log-close-details", IconName::Close)
                                .icon_size(IconSize::Small)
                                .tooltip(Tooltip::text(t!("Close")))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.close_details(cx);
                                })),
                        ),
                    )
                    .child(
                        v_flex()
                            .w_full()
                            .py_1()
                            .items_center()
                            .child(
                                h_flex()
                                    .size(rems(2.25))
                                    .rounded_full()
                                    .justify_center()
                                    .bg(author_background)
                                    .child(
                                        Icon::new(IconName::Person)
                                            .size(IconSize::Small)
                                            .color(Color::Muted),
                                    ),
                            )
                            .child(Label::new(entry.author.clone()).mt_1p5().truncate())
                            .child(
                                Label::new(revision_date(entry, cx))
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                            ),
                    )
                    .child(
                        h_flex().child(
                            Button::new("svn-log-copy-revision", number.clone())
                                .start_icon(
                                    Icon::new(IconName::Hash)
                                        .size(IconSize::Small)
                                        .color(Color::Muted),
                                )
                                .label_size(LabelSize::Small)
                                .color(Color::Muted)
                                .tooltip(Tooltip::text(t!("Copy")))
                                .on_click(move |_, _, cx| {
                                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                                        number.clone(),
                                    ));
                                }),
                        ),
                    ),
            )
            .child(ui::Divider::horizontal())
            .child(
                div()
                    .id("svn-log-message")
                    .w_full()
                    .max_h(rems(12.))
                    .overflow_y_scroll()
                    .p_2()
                    .child(Label::new(entry.message.clone())),
            )
            .child(ui::Divider::horizontal())
            .child(
                h_flex()
                    .flex_none()
                    .p_2()
                    .pr_3()
                    .pb_1()
                    .gap_1()
                    .justify_between()
                    .child(
                        h_flex()
                            .gap_1()
                            .child(
                                Label::new(if files == 1 {
                                    t!("1 Changed File")
                                } else {
                                    t!("{count} Changed Files", count = files)
                                })
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                            )
                            .child(ui::Divider::vertical())
                            .child(ChangedFilesSearch::button(&self.changed_files_search))
                            .child(self.file_view_toggle(cx))
                            .child(self.zip_export_button(cx)),
                    )
                    .when_some(self.cached_stats(revision).flatten(), |row, stats| {
                        row.child(ui::DiffStat::new(
                            "svn-revision-stat",
                            stats.added,
                            stats.deleted,
                        ))
                    })
                    .when(self.stats_request.is_some(), |row| {
                        row.child(
                            Icon::new(IconName::LoadCircle)
                                .size(IconSize::Small)
                                .color(Color::Muted)
                                .with_rotate_animation(2),
                        )
                    })
                    .when(
                        self.cached_stats(revision)
                            .is_some_and(|stats| stats.is_none()),
                        |row| row.child(Label::new("—").size(LabelSize::Small).color(Color::Muted)),
                    )
                    .when_some(self.stats_error.clone(), |row, error| {
                        row.child(
                            IconButton::new("svn-log-retry-stats", IconName::RotateCw)
                                .icon_size(IconSize::Small)
                                .tooltip(Tooltip::text(error))
                                .on_click(
                                    cx.listener(|this, _, window, cx| this.load_stats(window, cx)),
                                ),
                        )
                    }),
            )
            .children(ChangedFilesSearch::popup(&self.changed_files_search, cx))
            .when(!query.is_empty() && changed_paths.is_empty(), |panel| {
                panel.child(query.no_matches())
            })
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .child(
                        v_flex()
                            .id("svn-log-changed-files")
                            .size_full()
                            .min_h_0()
                            .track_scroll(&self.details_scroll)
                            .overflow_y_scroll()
                            .children(changed_paths),
                    )
                    .vertical_scrollbar_for(&self.details_scroll, window, cx),
            )
            .child(ui::Divider::horizontal())
            .child(
                h_flex().p_1p5().w_full().child(
                    Button::new("svn-log-view-commit", t!("View Commit"))
                        .full_width()
                        .start_icon(
                            Icon::new(IconName::GitCommit)
                                .size(IconSize::Small)
                                .color(Color::Muted),
                        )
                        .style(ButtonStyle::OutlinedGhost)
                        .disabled(!self.can_open_revision(cx))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.open_selected_revision(window, cx)
                        })),
                ),
            )
            .into_any_element()
    }

    fn path_prefix(&self, cx: &App) -> Option<String> {
        self.panel
            .read_with(cx, |panel, _| panel.history_path_prefix(&self.root))
            .ok()
            .flatten()
    }

    fn changed_paths(
        &self,
        entry: &Revision,
        query: &ChangedFilesQuery,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let prefix = self.path_prefix(cx);
        let prefix = prefix.as_deref();
        if self.tree_view {
            self.path_tree(entry.paths.iter(), prefix, query)
                .into_iter()
                .filter_map(|row| match row {
                    LogTreeRow::Directory {
                        path,
                        repository_path,
                        depth,
                    } => Some(self.directory_row(&path, &repository_path, depth, query, cx)),
                    LogTreeRow::File { index, depth } => {
                        let change = entry.paths.get(index)?;
                        Some(self.changed_path_row(
                            change,
                            change.display_path(prefix),
                            depth,
                            false,
                            entry.revision,
                            query,
                            cx,
                        ))
                    }
                })
                .collect()
        } else {
            entry
                .paths
                .iter()
                .filter_map(|change| {
                    let path = change.display_path(prefix);
                    (query.is_empty() || query.matches(path)).then(|| {
                        self.changed_path_row(change, path, 0, true, entry.revision, query, cx)
                    })
                })
                .collect()
        }
    }

    fn path_tree<'a>(
        &self,
        paths: impl Iterator<Item = &'a ChangedPath>,
        prefix: Option<&str>,
        query: &ChangedFilesQuery,
    ) -> Vec<LogTreeRow> {
        let mut tree = LogDirectory::default();
        for (index, path) in paths.enumerate() {
            let display_path = path.display_path(prefix);
            if query.matches(display_path) {
                tree.insert(path, display_path, index);
            }
        }
        let mut rows = Vec::new();
        let expanded = BTreeSet::new();
        let collapsed = if query.is_empty() {
            &self.collapsed_paths
        } else {
            &expanded
        };
        tree.flatten("", 0, collapsed, &mut rows);
        rows
    }

    fn directory_row(
        &self,
        path: &str,
        repository_path: &str,
        depth: usize,
        query: &ChangedFilesQuery,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let expanded = !query.is_empty() || !self.collapsed_paths.contains(repository_path);
        let name = if path.starts_with('/') && depth == 0 {
            path
        } else {
            path.rsplit('/').next().unwrap_or(path)
        };
        let label = query.label(name.to_owned().into(), path, path.len() - name.len());
        let repository_path = repository_path.to_owned();
        let row = ui::ListItem::new(format!("svn-log-directory-{repository_path}"))
            .spacing(ui::ListItemSpacing::Sparse)
            .indent_level(depth)
            .indent_step_size(px(20.))
            .start_slot(
                Icon::new(if expanded {
                    IconName::FolderOpen
                } else {
                    IconName::Folder
                })
                .size(IconSize::Small)
                .color(Color::Muted),
            )
            .child(label.color(Color::Muted).truncate())
            .tooltip(Tooltip::text(repository_path.clone()))
            .when(query.is_empty(), |row| {
                let path = repository_path.clone();
                row.on_click(cx.listener(move |this, _, _, cx| {
                    if expanded {
                        this.collapsed_paths.insert(path.clone());
                    } else {
                        this.collapsed_paths.remove(&path);
                    }
                    cx.notify();
                }))
            });
        let copy_path = path.to_owned();
        right_click_menu(format!("svn-log-directory-menu-{repository_path}"))
            .menu(move |window, cx| {
                let copy_path = copy_path.clone();
                ContextMenu::build(window, cx, |menu, _, _| {
                    menu.entry(t!("Copy Path"), None, move |_, cx| {
                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(copy_path.clone()));
                    })
                })
            })
            .trigger(move |_, _, _| row)
            .into_any_element()
    }

    fn changed_path_row(
        &self,
        change: &ChangedPath,
        display_path: &str,
        depth: usize,
        flat: bool,
        revision: u64,
        query: &ChangedFilesQuery,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let path = change.path.clone();
        let openable =
            change.kind != "dir" && matches!(change.action.as_str(), "A" | "D" | "M" | "R");
        let row = Self::changed_path_item(
            format!("svn-log-change-{revision}-{path}").into(),
            change,
            display_path,
            depth,
            flat,
            query,
        )
        .when(openable, |row| {
            let path = path.clone();
            row.on_click(cx.listener(move |this, _, window, cx| {
                this.open_commit(revision, Some(path.clone()), window, cx);
            }))
        });
        let log = cx.weak_entity();
        let copy_path = display_path.to_owned();
        right_click_menu(format!("svn-log-change-menu-{revision}-{path}"))
            .menu(move |window, cx| {
                let copy_path = copy_path.clone();
                let path = path.clone();
                let log = log.clone();
                ContextMenu::build(window, cx, |menu, _, _| {
                    menu.when(openable, |menu| {
                        menu.entry(t!("View Diff"), None, move |window, cx| {
                            log.update(cx, |log, cx| {
                                log.open_commit(revision, Some(path.clone()), window, cx);
                            })
                            .log_err();
                        })
                    })
                    .entry(t!("Copy Path"), None, move |_, cx| {
                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(copy_path.clone()));
                    })
                })
            })
            .trigger(move |_, _, _| row)
            .into_any_element()
    }

    fn changed_path_item(
        id: gpui::ElementId,
        change: &ChangedPath,
        display_path: &str,
        depth: usize,
        flat: bool,
        query: &ChangedFilesQuery,
    ) -> ui::ListItem {
        let (parent, name) = match display_path.rsplit_once('/') {
            Some(("", "")) => ("", display_path),
            Some(("", name)) => ("/", name),
            Some(parts) => parts,
            None => ("", display_path),
        };
        ui::ListItem::new(id)
            .spacing(ui::ListItemSpacing::Sparse)
            .indent_level(depth)
            .indent_step_size(px(20.))
            .tooltip(Tooltip::text(change.path.clone()))
            .start_slot(if change.kind == "dir" {
                Icon::new(IconName::Folder)
                    .size(IconSize::Small)
                    .color(Color::Muted)
            } else {
                panel_ui::status_icon(&change.action)
            })
            .child(
                h_flex()
                    .min_w_0()
                    .gap_1p5()
                    .child(
                        query
                            .label(
                                name.to_owned().into(),
                                display_path,
                                display_path.len() - name.len(),
                            )
                            .truncate()
                            .when(change.action == "D", |label| label.strikethrough()),
                    )
                    .when(flat && !parent.is_empty(), |row| {
                        row.child(
                            query
                                .label(parent.to_owned().into(), display_path, 0)
                                .color(Color::Muted)
                                .truncate_middle(),
                        )
                    }),
            )
    }

    fn search_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors();
        let matches = &self.matches;
        let selection = self
            .selected_row()
            .and_then(|index| matches.binary_search(&index).ok())
            .map_or(0, |position| position + 1);
        let no_matches = matches.is_empty();
        let search_focus = self.search.focus_handle(cx);
        let loading = self.history.loading.is_some();
        h_flex()
            .w_full()
            .flex_none()
            .p_1p5()
            .gap_1p5()
            .border_b_1()
            .border_color(colors.border_variant)
            .child(
                h_flex()
                    .h_8()
                    .flex_1()
                    .min_w_0()
                    .px_1p5()
                    .gap_1()
                    .border_1()
                    .border_color(colors.border_variant)
                    .rounded_md()
                    .bg(colors.toolbar_background)
                    .track_focus(&search_focus)
                    .child(div().flex_1().min_w_0().child(self.search.clone()))
                    .child(
                        IconButton::new("svn-log-case-sensitive", IconName::CaseSensitive)
                            .shape(ui::IconButtonShape::Square)
                            .toggle_state(self.case_sensitive)
                            .tooltip(Tooltip::text(t!("Match Case Sensitivity")))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.case_sensitive = !this.case_sensitive;
                                this.update_matches(cx);
                                this.search.focus_handle(cx).focus(window, cx);
                                cx.notify();
                            })),
                    ),
            )
            .child(
                h_flex()
                    .min_w(rems(8.))
                    .gap_1()
                    .child(
                        IconButton::new("svn-log-previous-match", IconName::ChevronLeft)
                            .icon_size(IconSize::Small)
                            .disabled(no_matches)
                            .tooltip(Tooltip::text(t!("Select Previous Match")))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.move_match(false, window, cx)
                            })),
                    )
                    .child(
                        IconButton::new("svn-log-next-match", IconName::ChevronRight)
                            .icon_size(IconSize::Small)
                            .disabled(no_matches)
                            .tooltip(Tooltip::text(t!("Select Next Match")))
                            .on_click(
                                cx.listener(|this, _, window, cx| {
                                    this.move_match(true, window, cx)
                                }),
                            ),
                    )
                    .child(Label::new(format!("{selection}/{}", matches.len())).color(
                        if no_matches {
                            Color::Disabled
                        } else {
                            Color::Muted
                        },
                    )),
            )
            .child(
                IconButton::new("svn-log-refresh", IconName::RotateCw)
                    .icon_size(IconSize::Small)
                    .disabled(loading)
                    .tooltip(Tooltip::text(t!("Refresh")))
                    .on_click(cx.listener(|this, _, window, cx| this.request(false, window, cx))),
            )
    }

    fn table_rows(
        &mut self,
        range: std::ops::Range<usize>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<Vec<AnyElement>> {
        range
            .map(|index| {
                let entry = &self.history.entries[index];
                let selected = self.history.selected == Some(entry.revision);
                let color = if selected {
                    Color::Default
                } else {
                    Color::Muted
                };
                let subject: SharedString = entry
                    .message
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .to_owned()
                    .into();
                let ranges = if self.query.is_empty() {
                    Vec::new()
                } else if self.case_sensitive {
                    subject
                        .match_indices(&self.query)
                        .map(|(start, matched)| start..start + matched.len())
                        .collect::<Vec<_>>()
                } else {
                    let lowercase = subject.to_lowercase();
                    let query = self.query.to_lowercase();
                    // Match offsets can be reused only when case conversion preserves the byte positions.
                    if subject
                        .chars()
                        .map(char::len_utf8)
                        .eq(lowercase.chars().map(char::len_utf8))
                    {
                        lowercase
                            .match_indices(&query)
                            .map(|(start, matched)| start..start + matched.len())
                            .collect::<Vec<_>>()
                    } else {
                        Vec::new()
                    }
                };
                let cell =
                    |label: String| Label::new(label).color(color).truncate().into_any_element();
                vec![
                    HighlightedLabel::from_ranges(subject, ranges)
                        .color(color)
                        .truncate()
                        .into_any_element(),
                    cell(revision_date(entry, cx)),
                    cell(entry.author.clone()),
                    cell(format!("r{}", entry.revision)),
                ]
            })
            .collect()
    }
}

impl Drop for LogView {
    fn drop(&mut self) {
        self.cancel_stats();
    }
}

#[derive(Debug, PartialEq, Eq)]
enum LogTreeRow {
    Directory {
        path: String,
        repository_path: String,
        depth: usize,
    },
    File {
        index: usize,
        depth: usize,
    },
}

#[derive(Default)]
struct LogDirectory<'a> {
    children: BTreeMap<(&'a str, &'a str), LogDirectory<'a>>,
    files: BTreeMap<(&'a str, &'a str), usize>,
}

impl<'a> LogDirectory<'a> {
    fn insert(&mut self, change: &'a ChangedPath, display_path: &'a str, index: usize) {
        let path = display_path.trim_start_matches('/');
        if path.is_empty() || path == "." {
            self.files.insert((display_path, &change.path), index);
            return;
        }
        let mut node = self;
        let mut end = change.path.len() - path.len();
        let mut parts = path.split('/').peekable();
        while let Some(name) = parts.next() {
            end += name.len();
            if parts.peek().is_some() || change.kind == "dir" {
                let repository_path = &change.path[..end];
                let display_component = if display_path.starts_with('/') && end == name.len() + 1 {
                    &change.path[..end]
                } else {
                    name
                };
                node = node
                    .children
                    .entry((display_component, repository_path))
                    .or_default();
            } else {
                node.files.insert((name, &change.path), index);
            }
            end += 1;
        }
    }

    fn flatten(
        &self,
        prefix: &str,
        depth: usize,
        collapsed: &BTreeSet<String>,
        rows: &mut Vec<LogTreeRow>,
    ) {
        for (&(name, repository_path), directory) in &self.children {
            let path = if prefix.is_empty() {
                name.to_owned()
            } else {
                format!("{prefix}/{name}")
            };
            let expanded = !collapsed.contains(repository_path);
            rows.push(LogTreeRow::Directory {
                path: path.clone(),
                repository_path: repository_path.to_owned(),
                depth,
            });
            if expanded {
                directory.flatten(&path, depth + 1, collapsed, rows);
            }
        }
        rows.extend(
            self.files
                .values()
                .map(|&index| LogTreeRow::File { index, depth }),
        );
    }
}

fn revision_date(entry: &Revision, cx: &App) -> String {
    use project::project_settings::ProjectSettings;
    use settings::{GitGraphDateFormat, Settings as _};
    use std::sync::OnceLock;
    use time::{OffsetDateTime, UtcOffset, format_description::BorrowedFormatItem};

    static DEFAULT: OnceLock<Vec<BorrowedFormatItem<'static>>> = OnceLock::new();
    static ISO: OnceLock<Vec<BorrowedFormatItem<'static>>> = OnceLock::new();
    let (format, description) = match ProjectSettings::get_global(cx).git.graph_date_format {
        GitGraphDateFormat::Default => {
            (&DEFAULT, "[day] [month repr:short] [year] [hour]:[minute]")
        }
        GitGraphDateFormat::Iso => (&ISO, "[year]-[month]-[day] [hour]:[minute]:[second]"),
    };
    let format =
        format.get_or_init(|| time::format_description::parse(description).unwrap_or_default());
    OffsetDateTime::parse(&entry.date, &time::format_description::well_known::Rfc3339)
        .ok()
        .and_then(|date| {
            date.to_offset(UtcOffset::current_local_offset().unwrap_or(UtcOffset::UTC))
                .format(format)
                .ok()
        })
        .unwrap_or_default()
}

impl EventEmitter<()> for LogView {}

impl Focusable for LogView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Item for LogView {
    type Event = ();

    fn set_nav_history(&mut self, history: ItemNavHistory, _: &mut Window, _: &mut Context<Self>) {
        self.nav_history = Some(history);
    }

    fn deactivated(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(history) = &mut self.nav_history {
            history.push::<()>(None, None, cx);
        }
    }

    fn tab_content_text(&self, _: usize, _: &App) -> SharedString {
        self.title.clone()
    }

    fn tab_icon(&self, _: &Window, _: &App) -> Option<Icon> {
        Some(Icon::new(IconName::Subversion))
    }
}

impl Render for LogView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors();
        let hover = colors.element_hover;
        let background = colors.editor_background;
        let border = colors.border_variant;
        let selected = if self.focus.contains_focused(window, cx) {
            colors.element_selected
        } else {
            hover
        };
        let loading = self.history.loading.is_some();
        let row_height = window.text_style().line_height_in_pixels(window.rem_size()) + px(4.);
        let scale = window.scale_factor();
        let row_height = (row_height * scale).round() / scale;
        let selected_row = self.selected_row();
        let selected_rows = self.selected_rows();
        let selected_count = selected_rows.count();
        let log = cx.weak_entity();
        let table = Table::new(4)
            .interactable(&self.table)
            .width_config(ColumnWidthConfig::redistributable(self.columns.clone()))
            .hide_row_borders()
            .hide_row_hover()
            .header(
                [t!("Description"), t!("Date"), t!("Author"), t!("Commit")]
                    .into_iter()
                    .map(|label: SharedString| Label::new(label).color(Color::Muted))
                    .collect(),
            )
            .map_row(move |(index, row), _, _| {
                let active = selected_rows.contains(&index);
                let log = log.clone();
                let menu_log = log.clone();
                let row = row
                    .h(row_height)
                    .cursor_pointer()
                    .when(active, |row| row.bg(selected))
                    .when(!active, |row| {
                        row.hover(move |row| row.bg(hover.opacity(0.6)))
                    })
                    .on_click(move |event, window, cx| {
                        log.update(cx, |log, cx| {
                            log.click_row(index, event, window, cx);
                        })
                        .log_err();
                    });
                right_click_menu(("svn-log-revision-menu", index))
                    .maybe_menu(move |window, cx| {
                        let log = menu_log.upgrade()?;
                        let (revision, message, root, panel, available) = {
                            let log = log.read(cx);
                            let entry = log.history.entries.get(index)?;
                            (
                                entry.revision,
                                entry.message.clone(),
                                log.root.clone(),
                                log.panel.clone(),
                                log.can_open_revision(cx),
                            )
                        };
                        Some(LogView::revision_menu(
                            revision, message, root, panel, available, window, cx,
                        ))
                    })
                    .trigger(move |menu_open, _, _| row.when(menu_open, |row| row.bg(selected)))
                    .into_any_element()
            })
            .uniform_list(
                "svn-log-revisions",
                self.history.entries.len(),
                cx.processor(Self::table_rows),
            );
        let detail = selected_row.map(|index| {
            let details = if selected_count > 1 {
                self.commit_range_details(selected_count, window, cx)
            } else {
                self.details(&self.history.entries[index], window, cx)
            };
            div()
                .w(rems(20.))
                .max_w(gpui::relative(0.45))
                .h_full()
                .flex_none()
                .child(details)
        });
        v_flex()
            .size_full()
            .bg(background)
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::key_down))
            .child(self.search_bar(cx))
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .child(
                        v_flex()
                            .relative()
                            .h_full()
                            .min_w_0()
                            .min_h_0()
                            .flex_1()
                            .map(|body| {
                                if self.history.entries.is_empty() {
                                    let message = if let Some(error) = &self.error {
                                        t!("Error loading: {error}", error = error.as_str())
                                    } else if loading {
                                        t!("Loading")
                                    } else {
                                        t!("No commits found")
                                    };
                                    body.child(panel_ui::panel_placeholder(message, loading))
                                } else {
                                    body.when_some(self.error.clone(), |body, error| {
                                        body.child(
                                            h_flex()
                                                .id("svn-log-error")
                                                .px_2()
                                                .py_1()
                                                .tooltip(Tooltip::text(error))
                                                .child(
                                                    Label::new(t!("Failed to load commit history"))
                                                        .color(Color::Error),
                                                ),
                                        )
                                    })
                                    .child(div().flex_1().min_h_0().child(table))
                                }
                            })
                            .when(self.history.next_before.is_some(), |list| {
                                list.child(
                                    h_flex()
                                        .px_2()
                                        .py_1()
                                        .border_t_1()
                                        .border_color(border)
                                        .child(
                                            Button::new(
                                                "svn-log-more",
                                                t!("Load Earlier Revisions"),
                                            )
                                            .disabled(loading)
                                            .on_click(
                                                cx.listener(|this, _, window, cx| {
                                                    this.request(true, window, cx)
                                                }),
                                            ),
                                        ),
                                )
                            }),
                    )
                    .children(detail),
            )
    }
}
