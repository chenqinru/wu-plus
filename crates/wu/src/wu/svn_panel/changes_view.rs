use super::*;
use gpui::{Anchor, ListAlignment, ListOffset, ListState};
use serde::Serialize;
use std::path::Path;
use ui::{ContextMenu, ContextMenuEntry, IconPosition, PopoverMenu};

const VIEW_OPTIONS_KEY: &str = "svn-panel-view-options";
pub(super) const CHANGE_ROW_HEIGHT: gpui::Rems = rems(1.75);

#[derive(Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct ViewOptions {
    tree: bool,
    sort: Sort,
    group: Group,
    pub show_ignored: bool,
    pub history_graph: bool,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Sort {
    #[default]
    Path,
    Name,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Group {
    None,
    #[default]
    Status,
    Selection,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Section {
    Conflicts,
    All,
    Tracked,
    Untracked,
    Checked,
    Unchecked,
    Ignored,
    External,
}

impl Section {
    const ORDER: [Self; 8] = [
        Self::Conflicts,
        Self::All,
        Self::Tracked,
        Self::Untracked,
        Self::Checked,
        Self::Unchecked,
        Self::Ignored,
        Self::External,
    ];

    pub fn label(self) -> Option<SharedString> {
        Some(match self {
            Self::Conflicts => t!("Conflicts"),
            Self::All => return None,
            Self::Tracked => t!("Tracked"),
            Self::Untracked => t!("Untracked"),
            Self::Checked => t!("Checked for Commit"),
            Self::Unchecked => t!("Unchecked Changes"),
            Self::Ignored => t!("Ignored"),
            Self::External => t!("External"),
        })
    }

    pub fn test_id(self) -> &'static str {
        match self {
            Self::Conflicts => "conflicts",
            Self::All => "all",
            Self::Tracked => "tracked",
            Self::Untracked => "untracked",
            Self::Checked => "checked",
            Self::Unchecked => "unchecked",
            Self::Ignored => "ignored",
            Self::External => "external",
        }
    }
}

type Changes<'a> = Vec<(usize, &'a Change)>;

pub(super) enum Row {
    Section {
        section: Section,
        paths: Arc<[String]>,
        collapsed: bool,
    },
    Change {
        index: usize,
        path: String,
        depth: usize,
    },
    Directory {
        section: Section,
        path: String,
        depth: usize,
        change: Option<usize>,
        paths: Arc<[String]>,
        collapsed: bool,
    },
}

impl Row {
    fn identity(&self) -> (Option<Section>, Option<&str>) {
        match self {
            Self::Section { section, .. } => (Some(*section), None),
            Self::Change { path, .. } => (None, Some(path)),
            Self::Directory { section, path, .. } => (Some(*section), Some(path)),
        }
    }
}

pub(super) struct ChangeList {
    pub state: ListState,
    pub rows: Vec<Row>,
    dirty: bool,
}

impl Default for ChangeList {
    fn default() -> Self {
        Self {
            state: ListState::new(0, ListAlignment::Top, px(300.)),
            rows: Vec::new(),
            dirty: true,
        }
    }
}

impl ChangeList {
    pub fn invalidate(&mut self) {
        self.dirty = true;
    }

    pub fn scroll_to_top(&self) {
        self.state.scroll_to(ListOffset::default());
    }

    fn replace(&mut self, rows: Vec<Row>, height: Pixels) {
        let top = self.state.logical_scroll_top();
        let common = self
            .rows
            .iter()
            .zip(&rows)
            .take_while(|(old, new)| old.identity() == new.identity())
            .count();
        if common < self.rows.len() || common < rows.len() {
            let anchor = self.rows.get(top.item_ix).map(Row::identity);
            let new_top = if top.item_ix == 0 && top.offset_in_item == px(0.) {
                top
            } else if let Some(index) =
                anchor.and_then(|anchor| rows.iter().position(|row| row.identity() == anchor))
            {
                ListOffset {
                    item_ix: index,
                    ..top
                }
            } else {
                ListOffset {
                    item_ix: top.item_ix.min(rows.len().saturating_sub(1)),
                    offset_in_item: px(0.),
                }
            };
            self.state.splice_with_height_hints(
                common..self.rows.len(),
                std::iter::repeat_n(height, rows.len() - common),
            );
            self.state.scroll_to(new_top);
        }
        self.rows = rows;
        self.dirty = false;
    }
}

#[derive(Default)]
struct Directory<'a> {
    change: Option<(usize, &'a Change)>,
    children: BTreeMap<&'a str, Directory<'a>>,
    files: Changes<'a>,
}

impl<'a> Directory<'a> {
    fn insert(&mut self, index: usize, change: &'a Change) {
        let mut parts = change.path.split('/').peekable();
        let mut directory = self;
        while let Some(part) = parts.next() {
            if parts.peek().is_some() || change.is_dir && part != "." {
                directory = directory.children.entry(part).or_default();
            } else {
                directory.files.push((index, change));
                return;
            }
        }
        directory.change = Some((index, change));
    }

    fn committable_paths(&self, paths: &mut Vec<String>, query: &ChangedFilesQuery) {
        paths.extend(
            self.change
                .into_iter()
                .chain(self.files.iter().copied())
                .map(|(_, change)| change)
                .filter(|entry| entry.can_include_in_commit() && query.matches(&entry.path))
                .map(|entry| entry.path.clone()),
        );
        for child in self.children.values() {
            child.committable_paths(paths, query);
        }
    }

    fn matches(&self, query: &ChangedFilesQuery) -> bool {
        self.change
            .into_iter()
            .chain(self.files.iter().copied())
            .any(|(_, change)| query.matches(&change.path))
            || self.children.values().any(|child| child.matches(query))
    }

    fn rows(
        self,
        section: Section,
        parent: &str,
        depth: usize,
        collapsed_directories: &BTreeSet<(Section, String)>,
        query: &ChangedFilesQuery,
        output: &mut Vec<Row>,
    ) {
        for (name, folder) in self.children {
            if !query.is_empty() && !folder.matches(query) {
                continue;
            }
            if folder.children.is_empty()
                && folder.files.is_empty()
                && let Some((index, change)) = folder.change
            {
                output.push(Row::Change {
                    index,
                    path: change.path.clone(),
                    depth,
                });
                continue;
            }
            let path = if parent.is_empty() {
                name.to_owned()
            } else {
                format!("{parent}/{name}")
            };
            let collapsed =
                query.is_empty() && collapsed_directories.contains(&(section, path.clone()));
            let mut paths = Vec::new();
            folder.committable_paths(&mut paths, query);
            output.push(Row::Directory {
                section,
                path: path.clone(),
                depth,
                change: folder
                    .change
                    .filter(|(_, entry)| query.matches(&entry.path))
                    .map(|(index, _)| index),
                paths: paths.into(),
                collapsed,
            });
            if !collapsed {
                folder.rows(
                    section,
                    &path,
                    depth + 1,
                    collapsed_directories,
                    query,
                    output,
                );
            }
        }
        output.extend(
            self.files
                .into_iter()
                .filter(|(_, change)| query.matches(&change.path))
                .map(|(index, change)| Row::Change {
                    index,
                    path: change.path.clone(),
                    depth,
                }),
        );
    }
}

impl ViewOptions {
    pub fn is_tree(self) -> bool {
        self.tree
    }

    pub fn load(cx: &App) -> Self {
        db::kvp::KeyValueStore::global(cx)
            .read_kvp(VIEW_OPTIONS_KEY)
            .ok()
            .flatten()
            .and_then(|value| serde_json::from_str(&value).ok())
            .unwrap_or_default()
    }

    fn section(self, entry: &Change, checked: &BTreeSet<String>) -> Section {
        if entry.conflicted() {
            return Section::Conflicts;
        }
        match (entry.item.as_str(), self.group) {
            ("ignored", _) => Section::Ignored,
            ("external", _) => Section::External,
            (_, Group::None) => Section::All,
            ("unversioned", Group::Status) => Section::Untracked,
            (_, Group::Status) => Section::Tracked,
            (_, Group::Selection)
                if entry.can_include_in_commit() && checked.contains(&entry.path) =>
            {
                Section::Checked
            }
            (_, Group::Selection) => Section::Unchecked,
        }
    }

    fn menu(self, menu: ContextMenu, panel: WeakEntity<SvnPanel>) -> ContextMenu {
        let item = |label, enabled, next| {
            let panel = panel.clone();
            ContextMenuEntry::new(label)
                .toggle(IconPosition::End, enabled)
                .handler(move |window, cx| {
                    panel
                        .update(cx, |panel, cx| panel.apply_view_options(next, window, cx))
                        .log_err();
                })
        };
        menu.header(t!("View"))
            .item(item(
                t!("List"),
                !self.tree,
                Self {
                    tree: false,
                    ..self
                },
            ))
            .item(item(t!("Tree"), self.tree, Self { tree: true, ..self }))
            .when(!self.tree, |menu| {
                menu.separator()
                    .header(t!("Sort By"))
                    .item(item(
                        t!("Path"),
                        self.sort == Sort::Path,
                        Self {
                            sort: Sort::Path,
                            ..self
                        },
                    ))
                    .item(item(
                        t!("Name"),
                        self.sort == Sort::Name,
                        Self {
                            sort: Sort::Name,
                            ..self
                        },
                    ))
            })
            .separator()
            .header(t!("Group By"))
            .item(item(
                t!("None"),
                self.group == Group::None,
                Self {
                    group: Group::None,
                    ..self
                },
            ))
            .item(item(
                t!("Tracked & Untracked"),
                self.group == Group::Status,
                Self {
                    group: Group::Status,
                    ..self
                },
            ))
            .item(item(
                t!("Checked & Unchecked"),
                self.group == Group::Selection,
                Self {
                    group: Group::Selection,
                    ..self
                },
            ))
            .separator()
            .item(item(
                t!("Show Ignored Files"),
                self.show_ignored,
                Self {
                    show_ignored: !self.show_ignored,
                    ..self
                },
            ))
    }
}

impl SvnPanel {
    pub(super) fn view_options_menu(&self, cx: &Context<Self>) -> AnyElement {
        let panel = cx.weak_entity();
        let focus = self.focus.clone();
        PopoverMenu::new("svn-view-options")
            .trigger_with_tooltip(
                IconButton::new("svn-view-options-trigger", IconName::Filter)
                    .icon_size(IconSize::Small),
                Tooltip::text(t!("View Options")),
            )
            .menu(move |window, cx| {
                let (panel, focus) = (panel.clone(), focus.clone());
                Some(ContextMenu::build_persistent(
                    window,
                    cx,
                    move |menu, _, cx| {
                        let options = panel
                            .read_with(cx, |panel, _| panel.view_options)
                            .unwrap_or_default();
                        options.menu(menu.context(focus.clone()), panel.clone())
                    },
                ))
            })
            .anchor(Anchor::TopRight)
            .into_any_element()
    }

    pub(super) fn history_options_menu(&self, cx: &Context<Self>) -> AnyElement {
        let panel = cx.weak_entity();
        let focus = self.focus.clone();
        PopoverMenu::new("svn-history-options")
            .trigger_with_tooltip(
                IconButton::new("svn-history-options-trigger", IconName::Filter)
                    .icon_size(IconSize::Small),
                Tooltip::text(t!("View Options")),
            )
            .menu(move |window, cx| {
                let (panel, focus) = (panel.clone(), focus.clone());
                Some(ContextMenu::build_persistent(
                    window,
                    cx,
                    move |menu, _, cx| {
                        let options = panel
                            .read_with(cx, |panel, _| panel.view_options)
                            .unwrap_or_default();
                        [(t!("Details"), false), (t!("Graph"), true)]
                            .into_iter()
                            .fold(
                                menu.context(focus.clone()).header(t!("View")),
                                |menu, (label, graph)| {
                                    let panel = panel.clone();
                                    menu.item(
                                        ContextMenuEntry::new(label)
                                            .toggle(
                                                IconPosition::End,
                                                options.history_graph == graph,
                                            )
                                            .handler(move |window, cx| {
                                                panel
                                                    .update(cx, |panel, cx| {
                                                        panel.apply_view_options(
                                                            ViewOptions {
                                                                history_graph: graph,
                                                                ..panel.view_options
                                                            },
                                                            window,
                                                            cx,
                                                        )
                                                    })
                                                    .log_err();
                                            }),
                                    )
                                },
                            )
                    },
                ))
            })
            .anchor(Anchor::TopRight)
            .into_any_element()
    }

    fn apply_view_options(
        &mut self,
        options: ViewOptions,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let previous = self.view_options;
        if previous == options {
            return;
        }
        self.view_options = options;
        if previous.history_graph != options.history_graph {
            self.history.remeasure();
        }
        if previous.group != options.group || previous.tree != options.tree {
            self.active_directory = None;
            self.change_list.scroll_to_top();
        }
        self.change_list.invalidate();
        let db = db::kvp::KeyValueStore::global(cx);
        if let Ok(value) = serde_json::to_string(&options) {
            let prior = self.save_view_options.take();
            self.save_view_options = Some(cx.background_spawn(async move {
                if let Some(prior) = prior {
                    prior.await;
                }
                if let Err(error) = db.write_kvp(VIEW_OPTIONS_KEY.to_owned(), value).await {
                    log::error!("Could not save SVN view options: {error}");
                }
            }));
        }
        if previous.show_ignored != options.show_ignored {
            self.refresh(false, window, cx);
        }
        cx.notify();
    }

    pub(super) fn update_change_rows(&mut self, window: &Window, cx: &App) {
        if self.change_list.dirty {
            let query = self.changed_files_search.read(cx).query(cx);
            let rows = self.change_rows(&query);
            self.change_list
                .replace(rows, CHANGE_ROW_HEIGHT.to_pixels(window.rem_size()));
        }
    }

    pub(super) fn invalidate_selection_rows(&mut self) {
        if self.view_options.group == Group::Selection {
            self.change_list.invalidate();
        }
    }

    fn change_rows(&self, query: &ChangedFilesQuery) -> Vec<Row> {
        let Some(repo) = self.repo() else {
            return Vec::new();
        };
        let options = self.view_options;
        let mut grouped: BTreeMap<Section, Changes<'_>> = BTreeMap::new();
        for (index, entry) in repo.entries.iter().enumerate() {
            if entry.item != "ignored" || options.show_ignored {
                grouped
                    .entry(options.section(entry, &self.selected_paths))
                    .or_default()
                    .push((index, entry));
            }
        }

        let mut rows = Vec::new();
        for section in Section::ORDER {
            let Some(mut entries) = grouped.remove(&section) else {
                continue;
            };
            if !query.is_empty() && !entries.iter().any(|(_, entry)| query.matches(&entry.path)) {
                continue;
            }
            let collapsed = query.is_empty() && self.collapsed_groups.contains(&section);
            if section != Section::All {
                let paths = entries
                    .iter()
                    .filter(|(_, entry)| {
                        entry.can_include_in_commit() && query.matches(&entry.path)
                    })
                    .map(|(_, entry)| entry.path.clone())
                    .collect::<Vec<_>>();
                rows.push(Row::Section {
                    section,
                    paths: paths.into(),
                    collapsed,
                });
            }
            if collapsed {
                continue;
            }
            if options.tree {
                let mut tree = Directory::default();
                for (index, entry) in entries {
                    tree.insert(index, entry);
                }
                tree.rows(
                    section,
                    "",
                    0,
                    &self.collapsed_directories,
                    query,
                    &mut rows,
                );
            } else {
                if options.sort == Sort::Name {
                    entries.sort_by(|(_, left), (_, right)| {
                        Path::new(&left.path)
                            .file_name()
                            .cmp(&Path::new(&right.path).file_name())
                            .then_with(|| left.path.cmp(&right.path))
                    });
                }
                rows.extend(
                    entries
                        .into_iter()
                        .filter(|(_, change)| query.matches(&change.path))
                        .map(|(index, change)| Row::Change {
                            index,
                            path: change.path.clone(),
                            depth: 0,
                        }),
                );
            }
        }
        rows
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_reveals_matching_changes_in_collapsed_directories() -> anyhow::Result<()> {
        let change = |path| {
            serde_json::from_value::<Change>(json!({
                "path": path, "item": "modified", "props": "none", "tree_conflicted": false,
                "file_external": false, "copied": false, "switched": false, "locked": false,
            }))
        };
        let matching = change("src/main.rs")?;
        let other = change("src/utils.rs")?;
        let collapsed = BTreeSet::from([(Section::Tracked, "src".to_owned())]);
        let mut tree = Directory::default();
        tree.insert(0, &matching);
        tree.insert(1, &other);

        let mut rows = Vec::new();
        tree.rows(
            Section::Tracked,
            "",
            0,
            &collapsed,
            &ChangedFilesQuery::from_text("SRC/MAIN"),
            &mut rows,
        );
        assert!(matches!(rows.as_slice(), [
            Row::Directory { collapsed: false, paths, .. },
            Row::Change { index: 0, .. }
        ] if paths.as_ref() == ["src/main.rs"]));
        assert!(collapsed.contains(&(Section::Tracked, "src".to_owned())));
        Ok(())
    }

    #[gpui::test]
    async fn searched_groups_and_directories_only_check_matching_changes(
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
                    panel.repos = vec![Repo {
                        copy: Copy {
                            root,
                            url: String::new(),
                            repository_url: String::new(),
                            revision: "1".into(),
                        },
                        entries: [("src", true), ("src/main.rs", false), ("src/lib.rs", false)]
                            .map(|(path, is_dir)| {
                                serde_json::from_value(json!({
                            "path": path, "is_dir": is_dir, "item": "modified", "props": "none",
                            "tree_conflicted": false, "file_external": false, "copied": false,
                            "switched": false, "locked": false,
                        })).unwrap()
                            })
                            .into(),
                        error: None,
                    }];
                    panel.view_options.tree = true;
                    panel.view_options.group = Group::Status;
                    let query = ChangedFilesQuery::from_text("main");
                    let rows = panel.change_rows(&query);
                    assert!(matches!(rows.as_slice(), [
                    Row::Section { section: Section::Tracked, paths: group, .. },
                    Row::Directory { change: None, paths: directory, .. },
                    Row::Change { index: 1, .. }
                ] if group.as_ref() == ["src/main.rs"] && directory.as_ref() == ["src/main.rs"]));
                    let [
                        Row::Section { paths: group, .. },
                        Row::Directory {
                            paths: directory, ..
                        },
                        _,
                    ] = rows.as_slice()
                    else {
                        unreachable!()
                    };
                    panel.select_paths(group.iter().cloned(), true, cx);
                    assert!(panel.commit_selection().iter().eq(["src/main.rs"]));
                    panel.selected_paths.insert("src/lib.rs".into());
                    panel.select_paths(directory.iter().cloned(), false, cx);
                    assert!(panel.commit_selection().iter().eq(["src/lib.rs"]));
                    panel.view_options.tree = false;
                    assert!(matches!(panel.change_rows(&query).as_slice(), [
                    Row::Section { paths, .. }, Row::Change { index: 1, .. }
                ] if paths.as_ref() == ["src/main.rs"]));
                });
            })
            .unwrap();
    }
}
