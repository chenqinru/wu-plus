use super::*;
use editor::{
    Addon, ExternalBlameProvider, ExternalBlameSettings, GitBlame, HiddenUnstagedDiffHunkRenderer,
};
use git::blame::BlameEntry;
use language::{Buffer, BufferEvent};
use project::ProjectItem as _;
use std::{any::Any, path::Path, rc::Rc};

struct Attachment(Entity<FileHistory>);

impl Addon for Attachment {
    fn to_any(&self) -> &dyn Any {
        self
    }
}

#[derive(Clone)]
struct Source {
    root: PathBuf,
    path: String,
}

struct FileHistory {
    editor: WeakEntity<Editor>,
    buffer: Entity<Buffer>,
    panel: WeakEntity<SvnPanel>,
    provider: Provider,
    path: PathBuf,
    source: Option<Source>,
    base: Option<Arc<str>>,
    installed_diff: Option<gpui::EntityId>,
    wants_blame: bool,
    locate: Option<Task<()>>,
    read_base: Option<Task<()>>,
    recalculate: Option<Task<()>>,
    read_blame: Option<(bool, Task<()>)>,
    _buffer_subscription: Subscription,
}

impl SvnPanel {
    pub(super) fn recheck_editor_locations(
        &self,
        changed_roots: &BTreeSet<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let editors = self
            .editor_attachments(cx)
            .into_iter()
            .filter(|state| {
                let state = state.read(cx);
                changed_roots.iter().any(|root| {
                    state.path.starts_with(root)
                        || state
                            .source
                            .as_ref()
                            .is_some_and(|source| &source.root == root)
                })
            })
            .collect::<Vec<_>>();
        if editors.is_empty() {
            return;
        }
        window.defer(cx, move |window, cx| {
            for state in editors {
                state.update(cx, |state, cx| {
                    state.detach(window, cx);
                    state.locate(window, cx);
                });
            }
        });
    }

    pub(super) fn bind_active_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let Some(editor) = workspace
            .read(cx)
            .active_item(cx)
            .and_then(|item| item.downcast::<Editor>())
        else {
            return;
        };
        let Some(provider) = self.provider.clone() else {
            return;
        };
        let Some(buffer) = editor.read(cx).buffer().read(cx).as_singleton() else {
            return;
        };
        let Some(path) = buffer
            .read(cx)
            .project_path(cx)
            .and_then(|path| self.project.read(cx).absolute_path(&path, cx))
        else {
            return;
        };
        let existing = editor
            .read(cx)
            .addon::<Attachment>()
            .map(|addon| addon.0.clone());
        if let Some(existing) = existing {
            if existing.read(cx).provider == provider && existing.read(cx).path == path {
                let state = existing.read(cx);
                if state.source.is_none() && state.locate.is_none() {
                    existing.update(cx, |state, cx| state.locate(window, cx));
                } else if state.source.is_some()
                    && self
                        .client
                        .as_ref()
                        .is_none_or(|client| !client.is_connected())
                {
                    existing.update(cx, |state, cx| state.load_base(window, cx));
                }
                return;
            }
            existing.update(cx, |state, cx| state.detach(window, cx));
        }
        let editor_handle = editor.downgrade();
        let panel = cx.weak_entity();
        let state = cx.new(|cx| {
            let subscription = cx.subscribe_in(
                &buffer,
                window,
                |this: &mut FileHistory, buffer, event, window, cx| match event {
                    BufferEvent::Edited { .. } => this.recalculate(cx),
                    BufferEvent::Reloaded => {
                        this.load_base(window, cx);
                        if this.wants_blame {
                            this.load_blame(false, window, cx);
                        }
                    }
                    BufferEvent::Saved | BufferEvent::DirtyChanged
                        if this.wants_blame && !buffer.read(cx).is_dirty() =>
                    {
                        this.load_blame(false, window, cx);
                    }
                    BufferEvent::FileHandleChanged => {
                        let panel = this.panel.clone();
                        window.defer(cx, move |window, cx| {
                            if let Some(panel) = panel.upgrade() {
                                panel.update(cx, |panel, cx| panel.bind_active_editor(window, cx));
                            }
                        });
                    }
                    _ => {}
                },
            );
            FileHistory {
                editor: editor_handle,
                buffer,
                panel,
                provider,
                path,
                source: None,
                base: None,
                installed_diff: None,
                wants_blame: false,
                locate: None,
                read_base: None,
                recalculate: None,
                read_blame: None,
                _buffer_subscription: subscription,
            }
        });
        editor.update(cx, |editor, _| {
            editor.register_addon(Attachment(state.clone()))
        });
        state.update(cx, |state, cx| state.locate(window, cx));
    }

    pub(super) fn refresh_editor_baselines(
        &self,
        root: Option<&Path>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let editors = self
            .editor_attachments(cx)
            .into_iter()
            .filter(|state| {
                state
                    .read(cx)
                    .source
                    .as_ref()
                    .is_some_and(|source| root.is_none_or(|root| source.root == root))
            })
            .collect::<Vec<_>>();
        window.defer(cx, move |window, cx| {
            for state in editors {
                state.update(cx, |state, cx| {
                    state.load_base(window, cx);
                    if state.wants_blame {
                        state.load_blame(false, window, cx);
                    }
                });
            }
        });
    }

    pub(super) fn detach_editor_history(&self, window: &mut Window, cx: &mut Context<Self>) {
        for state in self.editor_attachments(cx) {
            state.update(cx, |state, cx| state.detach(window, cx));
        }
    }

    fn editor_attachments(&self, cx: &App) -> Vec<Entity<FileHistory>> {
        self.workspace.upgrade().map_or_else(Vec::new, |workspace| {
            workspace
                .read(cx)
                .items(cx)
                .filter_map(|item| item.downcast::<Editor>())
                .filter_map(|editor| {
                    editor
                        .read(cx)
                        .addon::<Attachment>()
                        .map(|addon| addon.0.clone())
                })
                .collect()
        })
    }
}

fn svn_path(absolute: &Path) -> Option<(PathBuf, String)> {
    for directory in absolute.parent()?.ancestors() {
        if directory.join(".git").exists() {
            return None;
        }
        if directory.join(".svn").is_dir() {
            let path = super::svn_path_string(absolute.strip_prefix(directory).ok()?)?;
            return Some((directory.to_owned(), path));
        }
    }
    None
}

async fn editor_client(
    panel: &WeakEntity<SvnPanel>,
    provider: &Provider,
    cx: &mut gpui::AsyncWindowContext,
) -> Result<Arc<rpc::Client>, rpc::Error> {
    panel
        .update(cx, |panel, cx| {
            if panel.provider.as_ref() == Some(provider) {
                panel.connection(cx)
            } else {
                None
            }
        })
        .ok()
        .flatten()
        .ok_or_else(authentication::cancelled)?
        .await
}

impl FileHistory {
    fn locate(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let absolute = self.path.clone();
        let probe = cx.background_spawn(async move { svn_path(&absolute) });
        self.locate = Some(cx.spawn_in(window, async move |state, cx| {
            let located = probe.await;
            state
                .update_in(cx, |state, window, cx| {
                    state.locate = None;
                    if let Some((root, path)) = located {
                        state.source = Some(Source { root, path });
                        state.install_blame_loader(window, cx);
                        state.load_base(window, cx);
                    }
                })
                .ok();
        }));
    }

    fn install_blame_loader(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let state = cx.weak_entity();
        let loader = Rc::new(move |user_triggered, window: &mut Window, cx: &mut App| {
            let state = state.clone();
            window.defer(cx, move |window, cx| {
                state
                    .update(cx, |state, cx| state.load_blame(user_triggered, window, cx))
                    .ok();
            });
        });
        self.editor
            .update(cx, |editor, cx| {
                let provider = ExternalBlameProvider {
                    load: loader,
                    settings: |cx| {
                        let settings = ProjectSettings::get_global(cx).svn;
                        ExternalBlameSettings {
                            show_change_markers: settings.show_change_markers,
                            inline_blame: settings.inline_blame,
                            blame_gutter: settings.blame_gutter,
                        }
                    },
                    action_label: || t!("SVN Blame"),
                };
                editor.set_external_blame_provider(Some(provider), window, cx);
            })
            .ok();
    }

    fn load_base(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(source) = self.source.clone() else {
            return;
        };
        let panel = self.panel.clone();
        let provider = self.provider.clone();
        let buffer = self.buffer.clone();
        self.read_base = Some(cx.spawn_in(window, async move |state, cx| {
            let client = match editor_client(&panel, &provider, cx).await {
                Ok(client) => client,
                Err(error) => {
                    log::debug!("SVN editor connection failed: {}", error.message);
                    return;
                }
            };
            let request = cx.background_spawn(async move {
                client
                    .request(
                        client.next_id(),
                        "read",
                        json!({
                            "operation":"editor_base", "root":source.root, "path":source.path,
                        }),
                    )
                    .await
                    .map(|reply| reply["base"].as_str().map(normalize_lines))
            });
            let base = match request.await {
                Ok(base) => base,
                Err(error) => {
                    log::debug!("Unable to load the SVN base revision: {}", error.message);
                    return;
                }
            };
            let changed = state
                .read_with(cx, |state, _| state.base.as_deref() != base.as_deref())
                .unwrap_or(false);
            if !changed {
                return;
            }
            if let Some(base) = base {
                let snapshot = cx.new(|cx| Buffer::local(base.as_ref(), cx));
                let Ok(diff) =
                    git_ui_core::file_diff_view::build_buffer_diff(&snapshot, &buffer, cx).await
                else {
                    return;
                };
                state
                    .update(cx, |state, cx| {
                        state.base = Some(base);
                        state.installed_diff = Some(diff.entity_id());
                        state
                            .editor
                            .update(cx, |editor, cx| {
                                editor.set_diff_hunk_renderer(
                                    Some(Arc::new(HiddenUnstagedDiffHunkRenderer)),
                                    cx,
                                );
                                editor
                                    .buffer()
                                    .update(cx, |buffer, cx| buffer.add_diff(diff, cx));
                            })
                            .ok();
                        state.recalculate(cx);
                    })
                    .ok();
            } else {
                state.update(cx, |state, cx| state.clear_diff(cx)).ok();
            }
        }));
    }

    fn recalculate(&mut self, cx: &mut Context<Self>) {
        let (Some(base), Some(installed_diff)) = (self.base.clone(), self.installed_diff) else {
            return;
        };
        let editor = self.editor.clone();
        let buffer = self.buffer.clone();
        self.recalculate.take();
        self.recalculate = Some(cx.spawn(async move |_, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(150))
                .await;
            let task = editor
                .read_with(cx, |editor, cx| {
                    editor
                        .buffer()
                        .read(cx)
                        .diff_for(buffer.read(cx).remote_id())
                        .filter(|diff| diff.entity_id() == installed_diff)
                })
                .ok()
                .flatten();
            if let Some(diff) = task {
                let snapshot = buffer.read_with(cx, |buffer, _| buffer.text_snapshot());
                diff.update(cx, |diff, cx| diff.set_base_text(Some(base), snapshot, cx))
                    .await;
            }
        }));
    }

    fn clear_diff(&mut self, cx: &mut Context<Self>) {
        let Some(installed_diff) = self.installed_diff.take() else {
            return;
        };
        self.recalculate.take();
        let buffer = self.buffer.read(cx);
        let text = buffer.text_snapshot();
        let id = buffer.remote_id();
        self.base = None;
        let diff = self
            .editor
            .update(cx, |editor, cx| {
                editor.set_diff_hunk_renderer(None, cx);
                editor
                    .buffer()
                    .read(cx)
                    .diff_for(id)
                    .filter(|diff| diff.entity_id() == installed_diff)
            })
            .ok()
            .flatten();
        if let Some(diff) = diff {
            let base =
                cx.background_spawn({
                    let text = text.clone();
                    async move {
                        Arc::<str>::from(text.text_for_range(0..text.len()).collect::<String>())
                    }
                });
            cx.spawn(async move |_, cx| {
                let base = base.await;
                diff.update(cx, |diff, cx| diff.set_base_text(Some(base), text, cx))
                    .await;
            })
            .detach();
        }
    }

    fn detach(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.locate = None;
        self.read_base = None;
        self.read_blame = None;
        let was_attached = self.source.take().is_some();
        self.clear_diff(cx);
        if was_attached {
            self.editor
                .update(cx, |editor, cx| {
                    editor.set_external_blame_provider(None, window, cx);
                })
                .ok();
        }
    }

    fn load_blame(&mut self, user_triggered: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(source) = self.source.clone() else {
            return;
        };
        self.wants_blame = true;
        if self
            .read_blame
            .as_ref()
            .is_some_and(|(interactive, _)| *interactive)
        {
            return;
        }
        let panel = self.panel.clone();
        let provider = self.provider.clone();
        let Ok((params, credentials)) = panel.read_with(cx, |panel, _| {
            let params = panel.repository_params(
                &source.root,
                json!({
                    "operation": "blame", "path": source.path, "editor": true,
                }),
            );
            let credentials = (!user_triggered)
                .then(|| panel.request_credentials("read", &params))
                .flatten();
            (params, credentials)
        }) else {
            return;
        };
        let task = cx.spawn_in(window, async move |state, cx| {
            if !user_triggered {
                cx.background_executor()
                    .timer(Duration::from_millis(100))
                    .await;
            }
            let reply = match editor_client(&panel, &provider, cx).await {
                Ok(client) if user_triggered => {
                    authentication::request(
                        &client,
                        client.next_id(),
                        "read",
                        params,
                        &panel,
                        |panel, cx| {
                            state
                                .read_with(cx, |state, cx| {
                                    panel.provider.as_ref() == Some(&state.provider)
                                        && state.source.as_ref().is_some_and(|current| {
                                            current.root == source.root
                                                && current.path == source.path
                                        })
                                        && state
                                            .editor
                                            .read_with(cx, |editor, _| {
                                                editor.git_blame_inline_enabled()
                                                    || editor.show_git_blame_gutter()
                                            })
                                            .unwrap_or(false)
                                        && panel
                                            .workspace
                                            .read_with(cx, |workspace, cx| {
                                                workspace.active_item(cx).is_some_and(|item| {
                                                    item.item_id() == state.editor.entity_id()
                                                })
                                            })
                                            .unwrap_or(false)
                                })
                                .unwrap_or(false)
                        },
                        cx,
                    )
                    .await
                }
                Ok(client) => {
                    client
                        .request_with_credentials(
                            client.next_id(),
                            "read",
                            params,
                            credentials.as_ref(),
                        )
                        .await
                }
                Err(error) => Err(error),
            };
            let reply = match reply {
                Ok(mut reply) => {
                    let Ok((snapshot, path)) = state.read_with(cx, |state, cx| {
                        (state.buffer.read(cx).text_snapshot(), state.path.clone())
                    }) else {
                        return;
                    };
                    let version = snapshot.version().clone();
                    let blame = reply.get_mut("blame").map(Value::take).unwrap_or_default();
                    let entries = cx
                        .background_spawn(async move {
                            let data = serde_json::from_value::<BlameData>(blame).log_err()?;
                            let content = normalize_lines(&data.content);
                            if !snapshot
                                .text_for_range(0..snapshot.len())
                                .flat_map(str::bytes)
                                .eq(content.bytes())
                            {
                                return None;
                            }
                            let last_row = snapshot.max_point().row;
                            Some(
                                data.lines
                                    .into_iter()
                                    .filter_map(|line| line.into_entry(&path, last_row))
                                    .collect::<Vec<_>>(),
                            )
                        })
                        .await;
                    Ok(entries.map(|entries| (version, entries)))
                }
                Err(error) => Err(error),
            };
            state
                .update_in(cx, |state, window, cx| {
                    state.read_blame = None;
                    let entries = match reply {
                        Ok(entries) => entries,
                        Err(error) => {
                            if user_triggered && error.kind != "cancelled" {
                                let message = error.message;
                                if let Some(project) = state
                                    .editor
                                    .read_with(cx, |editor, _| editor.project().cloned())
                                    .ok()
                                    .flatten()
                                {
                                    project.update(cx, |_, cx| {
                                        cx.emit(project::Event::Toast {
                                            notification_id: "svn-blame".into(),
                                            message,
                                            link: None,
                                        })
                                    });
                                }
                            }
                            return;
                        }
                    };
                    let Some((version, entries)) = entries else {
                        return;
                    };
                    if state.buffer.read(cx).version() != version {
                        return;
                    }
                    let buffer = state.buffer.clone();
                    state
                        .editor
                        .update(cx, |editor, cx| {
                            let Some(project) = editor.project().cloned() else {
                                return;
                            };
                            let multi_buffer = editor.buffer().clone();
                            let blame = cx.new(|cx| {
                                GitBlame::new_external(multi_buffer, project, buffer, entries, cx)
                            });
                            editor.set_external_blame(blame, window, cx);
                        })
                        .ok();
                })
                .ok();
        });
        self.read_blame = Some((user_triggered, task));
    }
}

fn normalize_lines(text: &str) -> Arc<str> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    if text.contains('\r') {
        text.replace("\r\n", "\n").replace('\r', "\n").into()
    } else {
        text.into()
    }
}

#[derive(Deserialize)]
struct BlameData {
    content: String,
    lines: Vec<BlameLine>,
}

#[derive(Deserialize)]
struct BlameLine {
    line: u32,
    end_line: u32,
    revision: String,
    author: String,
    date: String,
}

impl BlameLine {
    fn into_entry(self, path: &Path, last_row: u32) -> Option<BlameEntry> {
        let start = self.line.checked_sub(1)?;
        let end = self.end_line.min(last_row.saturating_add(1));
        if start >= end {
            return None;
        }
        let revision: u64 = self.revision.parse().ok()?;
        // Native blame uses a per-revision key to group rows and derive colors.
        // This key never goes to Git or appears in the UI.
        let mut group = [0; 20];
        group[..8].copy_from_slice(&revision.to_le_bytes());
        let sha = git::Oid::from_bytes(&group).ok()?;
        let date =
            time::OffsetDateTime::parse(&self.date, &time::format_description::well_known::Rfc3339)
                .ok();
        let summary = date.map_or_else(
            || format!("r{revision}"),
            |date| {
                let timestamp = time_format::format_local_timestamp(
                    date,
                    time::OffsetDateTime::now_utc(),
                    time_format::TimestampFormat::Relative,
                );
                format!("r{revision} · {timestamp}")
            },
        );
        Some(BlameEntry {
            sha,
            range: start..end,
            original_line_number: self.line,
            author: Some(self.author),
            author_mail: None,
            author_time: date.map(|date| date.unix_timestamp()),
            author_tz: None,
            committer_name: None,
            committer_email: None,
            committer_time: None,
            committer_tz: None,
            summary: Some(summary),
            previous: None,
            filename: path.file_name()?.to_string_lossy().into_owned(),
            boundary: false,
        })
    }
}
