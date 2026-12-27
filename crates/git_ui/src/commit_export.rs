use std::{collections::BTreeMap, path::PathBuf};

use anyhow::{Context as _, Result, ensure};
use async_zip::{Compression, ZipEntryBuilder, base::write::ZipFileWriter};
use futures::AsyncWriteExt as _;
use gpui::{
    App, AsyncWindowContext, BackgroundExecutor, ClickEvent, ClipboardItem, DismissEvent,
    EventEmitter, FocusHandle, Focusable, PromptButton, PromptLevel, Task, WeakEntity, Window,
};
use i18n::t;
use ui::{IconButton, IconName, IconSize, Tooltip, prelude::*};
use workspace::{ModalView, Workspace};

pub fn button(
    disabled: bool,
    exporting: bool,
    export: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> IconButton {
    let (icon, tooltip) = if exporting {
        (IconName::LoadCircle, t!("Exporting ZIP…"))
    } else {
        (IconName::Download, t!("Export Changed Files as ZIP"))
    };
    IconButton::new("export-changed-files-zip", icon)
        .icon_size(IconSize::Small)
        .tooltip(Tooltip::text(tooltip))
        .disabled(disabled || exporting)
        .on_click(export)
}

pub fn filename(project: &str, revisions: &str) -> String {
    let project: String = project
        .trim_matches([' ', '.'])
        .chars()
        .take(100)
        .map(|character| {
            if character.is_control() || "<>:\"/\\|?*".contains(character) {
                '_'
            } else {
                character
            }
        })
        .collect();
    let project = if project.is_empty() {
        "project"
    } else {
        &project
    };
    format!("{project}-{revisions}.zip")
}

pub fn validate_path(path: &str) -> Result<()> {
    ensure!(
        path.split('/').all(|component| {
            !component.is_empty()
                && !component.ends_with([' ', '.'])
                && !component.contains(['\\', ':'])
                && !component.chars().any(char::is_control)
        }),
        "{}",
        t!("Unsafe ZIP entry path: {path}", path = format!("{path:?}")),
    );
    Ok(())
}

pub struct ExportPlan<Revision> {
    files: BTreeMap<String, Revision>,
    deleted: Vec<String>,
}

impl<Revision> ExportPlan<Revision> {
    pub fn new(entries: impl IntoIterator<Item = (String, Option<Revision>)>) -> Result<Self> {
        let mut files = BTreeMap::new();
        let mut deleted = Vec::new();
        for (path, revision) in entries {
            if let Some(revision) = revision {
                validate_path(&path)?;
                ensure!(
                    !files.contains_key(&path),
                    "{}",
                    t!(
                        "Multiple files map to the ZIP path {path}.",
                        path = path.as_str()
                    ),
                );
                files.insert(path, revision);
            } else {
                validate_path(path.strip_suffix('/').unwrap_or(&path))?;
                deleted.push(path);
            }
        }
        for path in files.keys() {
            for (index, _) in path.match_indices('/') {
                ensure!(
                    !files.contains_key(&path[..index]),
                    "{}",
                    t!(
                        "ZIP path {path} conflicts with a file at its parent path.",
                        path = path.as_str()
                    ),
                );
            }
        }
        deleted.sort_unstable();
        deleted.dedup();
        for path in &deleted {
            ensure!(
                !files.contains_key(path.strip_suffix('/').unwrap_or(path)),
                "{}",
                t!(
                    "Multiple files map to the ZIP path {path}.",
                    path = path.as_str()
                ),
            );
        }
        Ok(Self { files, deleted })
    }

    pub async fn write_zip(
        self,
        destination: PathBuf,
        executor: &BackgroundExecutor,
        mut read: impl AsyncFnMut(Revision) -> Result<Vec<u8>>,
    ) -> Result<usize> {
        let count = self.files.len();
        if count == 0 {
            return Ok(0);
        }
        let parent = destination
            .parent()
            .context("missing ZIP destination directory")?
            .to_owned();
        let (temp_path, mut writer) = executor
            .spawn(async move {
                let temporary = tempfile::Builder::new()
                    .prefix(".wu-export-")
                    .tempfile_in(parent)?;
                let (file, path) = temporary.into_parts();
                Ok::<_, anyhow::Error>((path, ZipFileWriter::new(smol::fs::File::from(file))))
            })
            .await?;
        for (path, revision) in self.files {
            let context = || t!("Could not export {path}", path = path.as_str());
            let bytes = read(revision).await.with_context(context)?;
            writer = executor
                .spawn(async move {
                    let entry = ZipEntryBuilder::new(path.into(), Compression::Deflate)
                        .unix_permissions(0o644);
                    writer.write_entry_whole(entry, &bytes).await?;
                    Ok::<_, anyhow::Error>(writer)
                })
                .await?;
        }
        executor
            .spawn(async move {
                let mut file = writer.close().await?;
                file.flush().await?;
                file.sync_all().await?;
                drop(file);
                temp_path.persist(destination)?;
                Ok::<_, anyhow::Error>(())
            })
            .await?;
        Ok(count)
    }

    #[cfg(test)]
    pub(crate) fn deleted_paths(&self) -> &[String] {
        &self.deleted
    }
}

pub fn start<Revision: 'static>(
    plan: Result<ExportPlan<Revision>>,
    directory: PathBuf,
    filename: String,
    workspace: WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut App,
    mut read: impl AsyncFnMut(Revision, &mut AsyncWindowContext) -> Result<Vec<u8>> + 'static,
) -> Task<()> {
    window.spawn(cx, async move |cx| {
        let result = async {
            let mut plan = plan?;
            let deleted = std::mem::take(&mut plan.deleted);
            if plan.files.is_empty() {
                return show_report(
                    t!("No files to export. No ZIP was created."),
                    deleted,
                    None,
                    &workspace,
                    cx,
                );
            }
            let destination = cx
                .update(|_, cx| cx.prompt_for_new_path(&directory, Some(&filename)))?
                .await??;
            let Some(destination) = destination else {
                return Ok(());
            };
            let executor = cx.background_executor().clone();
            let count = plan
                .write_zip(destination.clone(), &executor, async |revision| {
                    read(revision, cx).await
                })
                .await?;
            let message = if count == 1 {
                t!("Exported 1 file to ZIP.")
            } else {
                t!("Exported {count} files to ZIP.", count = count)
            };
            show_report(message, deleted, Some(destination), &workspace, cx)
        }
        .await;
        if let Err(error) = result {
            let prompt = cx.prompt(
                PromptLevel::Critical,
                &t!("Could not export changed files as ZIP"),
                Some(&format!("{error:#}")),
                &[PromptButton::Ok(t!("OK"))],
            );
            cx.spawn(async move |_| {
                prompt.await.ok();
            })
            .detach();
        }
    })
}

fn show_report(
    message: SharedString,
    deleted: Vec<String>,
    destination: Option<PathBuf>,
    workspace: &WeakEntity<Workspace>,
    cx: &mut AsyncWindowContext,
) -> Result<()> {
    workspace.update_in(cx, |workspace, window, cx| {
        if let Some(report) = workspace.active_modal::<ZipExportReport>(cx) {
            report.update(cx, |report, cx| {
                report.message = message;
                report.deleted = deleted;
                report.destination = destination;
                cx.notify();
            });
        } else {
            workspace.toggle_modal(window, cx, |_, cx| ZipExportReport {
                message,
                deleted,
                destination,
                focus: cx.focus_handle(),
            });
        }
    })
}

struct ZipExportReport {
    message: SharedString,
    deleted: Vec<String>,
    destination: Option<PathBuf>,
    focus: FocusHandle,
}

impl Render for ZipExportReport {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .key_context("menu")
            .track_focus(&self.focus)
            .on_action(cx.listener(|_, _: &menu::Cancel, _, cx| cx.emit(DismissEvent)))
            .on_action(cx.listener(|_, _: &menu::Confirm, _, cx| cx.emit(DismissEvent)))
            .elevation_3(cx)
            .w(rems(36.))
            .max_w_full()
            .p_4()
            .gap_2()
            .child(Label::new(self.message.clone()))
            .when_some(self.destination.as_ref(), |view, destination| {
                view.child(
                    Label::new(t!(
                        "Saved to {path}",
                        path = destination.display().to_string()
                    ))
                    .color(Color::Muted),
                )
            })
            .when(!self.deleted.is_empty(), |view| {
                view.child(
                    Label::new(t!(
                        "Skipped deleted paths. Remove them manually on the server:"
                    ))
                    .color(Color::Muted),
                )
                .child(
                    v_flex()
                        .id("deleted-paths")
                        .max_h(rems(16.))
                        .overflow_y_scroll()
                        .overflow_x_scroll()
                        .children(self.deleted.iter().map(|path| {
                            div()
                                .text_sm()
                                .whitespace_nowrap()
                                .child(SharedString::from(path.clone()))
                        })),
                )
            })
            .child(
                h_flex()
                    .justify_end()
                    .gap_2()
                    .when(!self.deleted.is_empty(), |buttons| {
                        buttons.child(div().debug_selector(|| "copy-deleted-paths".into()).child(
                            Button::new("copy-deleted-paths", t!("Copy Paths")).on_click(
                                cx.listener(|report, _, _, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                        report.deleted.join("\n"),
                                    ));
                                }),
                            ),
                        ))
                    })
                    .when(self.destination.is_some(), |buttons| {
                        buttons.child(
                            div().debug_selector(|| "reveal-exported-zip".into()).child(
                                Button::new("reveal-exported-zip", t!("Reveal in File Manager"))
                                    .on_click(cx.listener(|report, _, _, cx| {
                                        if let Some(destination) = &report.destination {
                                            cx.reveal_path(destination);
                                        }
                                    })),
                            ),
                        )
                    })
                    .child(
                        Button::new("close-zip-export-report", t!("OK"))
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))),
                    ),
            )
    }
}

impl EventEmitter<DismissEvent> for ZipExportReport {}
impl Focusable for ZipExportReport {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}
impl ModalView for ZipExportReport {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_unsafe_or_conflicting_zip_paths() {
        for path in [
            "",
            "/absolute",
            "a/../target",
            "a/./file",
            "a//file",
            "a\\file",
            "C:/file",
            "a/.. /file",
            "a/\0file",
        ] {
            assert!(validate_path(path).is_err(), "{path:?}");
        }
        assert!(validate_path("application/控制器/Order.php").is_ok());
        assert!(ExportPlan::new([("foo".into(), Some(1)), ("foo".into(), Some(2))]).is_err());
        assert!(ExportPlan::new([("foo".into(), Some(1)), ("foo/bar".into(), Some(2))]).is_err());
        assert!(ExportPlan::new([("foo".into(), Some(1)), ("foo/".into(), None)]).is_err());
        assert!(ExportPlan::new([("foo/".into(), Some(1))]).is_err());
        assert!(ExportPlan::<u64>::new([("../".into(), None)]).is_err());
        let deleted = ExportPlan::<u64>::new([("cache/".into(), None)]).unwrap();
        assert_eq!(deleted.deleted, ["cache/"]);
        assert_eq!(filename("项目", "r16215-r16216"), "项目-r16215-r16216.zip");
    }

    #[gpui::test]
    async fn zip_report_shows_destination_and_copies_deleted_paths(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let app_state = cx.update(workspace::AppState::test);
        let project = project::Project::test(app_state.fs.clone(), [], cx).await;
        let (multi_workspace, cx) = cx
            .add_window_view(|window, cx| workspace::MultiWorkspace::test_new(project, window, cx));
        let workspace = multi_workspace.read_with(cx, |multi, _| multi.workspace().clone());
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("release.zip");
        let report = workspace.update_in(cx, |_, window, cx| {
            start(
                ExportPlan::new([
                    ("index.php".into(), Some(())),
                    ("obsolete.php".into(), None),
                    ("cache/".into(), None),
                ]),
                dir.path().to_owned(),
                "release.zip".into(),
                cx.weak_entity(),
                window,
                cx,
                async |_, _| Ok(b"<?php".to_vec()),
            )
        });
        cx.run_until_parked();
        cx.simulate_new_path_selection(|_| Some(destination.clone()));
        report.await;
        cx.run_until_parked();
        assert!(destination.is_file());
        workspace.read_with(cx, |workspace, cx| {
            let report = workspace
                .active_modal::<ZipExportReport>(cx)
                .unwrap()
                .read(cx);
            assert_eq!(report.destination.as_ref(), Some(&destination));
            assert_eq!(report.deleted, ["cache/", "obsolete.php"]);
        });
        assert!(cx.debug_bounds("reveal-exported-zip").is_some());
        let copy = cx.debug_bounds("copy-deleted-paths").unwrap();
        cx.simulate_click(copy.center(), gpui::Modifiers::none());
        assert_eq!(
            cx.read_from_clipboard().unwrap().text().as_deref(),
            Some("cache/\nobsolete.php")
        );

        let deletion_only = workspace.update_in(cx, |_, window, cx| {
            start(
                ExportPlan::<()>::new([("cache/".into(), None)]),
                dir.path().to_owned(),
                "empty.zip".into(),
                cx.weak_entity(),
                window,
                cx,
                async |_, _| panic!("deleted paths should never be read"),
            )
        });
        deletion_only.await;
        cx.run_until_parked();
        assert!(!cx.did_prompt_for_new_path());
        assert!(cx.debug_bounds("reveal-exported-zip").is_none());
        assert!(cx.debug_bounds("copy-deleted-paths").is_some());
    }

    #[gpui::test]
    async fn failed_or_deletion_only_export_leaves_the_destination_intact(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.executor().allow_parking();
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("existing.zip");
        smol::fs::write(&destination, b"original").await.unwrap();
        let plan = ExportPlan::new([
            ("a.txt".into(), Some(1)),
            ("b.dat".into(), Some(2)),
            ("old.php".into(), None),
        ])
        .unwrap();
        let result = plan
            .write_zip(destination.clone(), &cx.executor(), async |revision| {
                anyhow::ensure!(revision == 1, "snapshot missing");
                Ok(vec![0, 0xff])
            })
            .await;
        assert!(result.is_err());
        assert_eq!(smol::fs::read(&destination).await.unwrap(), b"original");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);

        let plan = ExportPlan::new([("old.php".into(), None::<u64>)]).unwrap();
        assert_eq!(plan.deleted, ["old.php"]);
        let empty_destination = dir.path().join("empty.zip");
        let count = plan
            .write_zip(empty_destination.clone(), &cx.executor(), async |_| {
                panic!("deleted files should not be read")
            })
            .await
            .unwrap();
        assert_eq!(count, 0);
        assert!(!empty_destination.exists());
    }
}
