use std::path::{Path, PathBuf};

use file_icons::FileIcons;
use gpui::{
    actions, div, App, ClickEvent, Context, DismissEvent, ElementId, Entity, EventEmitter,
    FocusHandle, Focusable, FontWeight, IntoElement, ParentElement as _,
    Render, Styled as _, Task, WeakEntity, Window, rems, rgb,
};
use project::git_store::Repository;
use ui::{
    Button, ButtonSize, ButtonStyle, Chip, Color, Divider, Icon,
    IconButton, IconName, IconSize, Label, LabelSize, TintColor, Tooltip,
    h_flex, v_flex, prelude::*,
};
use workspace::{ModalView, OpenOptions, Workspace};
use zed_actions::agent::ResolveConflictedFilesWithAgent;

actions!(git_conflicts, [ResolveConflicts]);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConflictedFile {
    pub rel_path: String,
    pub filename: String,
    pub directory: String,
    pub conflict_count: usize,
    pub is_resolved: bool,
}

pub struct ConflictsDialog {
    workspace: WeakEntity<Workspace>,
    repository: Option<Entity<Repository>>,
    work_dir: Option<PathBuf>,
    focus_handle: FocusHandle,
    files: Vec<ConflictedFile>,
    selected_index: Option<usize>,
    loading: bool,
    status_message: Option<(String, bool)>, // (message, is_error)
    _load_task: Option<Task<()>>,
}

impl EventEmitter<DismissEvent> for ConflictsDialog {}
impl ModalView for ConflictsDialog {}

impl Focusable for ConflictsDialog {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl ConflictsDialog {
    pub fn open(
        workspace: WeakEntity<Workspace>,
        repository: Option<Entity<Repository>>,
        work_dir: Option<PathBuf>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let window_handle = window.window_handle();
        cx.defer(move |cx| {
            window_handle
                .update(cx, |_, window, cx| {
                    workspace
                        .update(cx, |workspace, cx| {
                            let weak_workspace = workspace.weak_handle();
                            workspace.toggle_modal(window, cx, move |window, cx| {
                                ConflictsDialog::new(weak_workspace, repository, work_dir, window, cx)
                            });
                        })
                        .ok();
                })
                .ok();
        });
    }

    pub fn new(
        workspace: WeakEntity<Workspace>,
        repository: Option<Entity<Repository>>,
        work_dir: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();

        let resolved_dir = repository
            .as_ref()
            .map(|r| r.read(cx).work_directory_abs_path.to_path_buf())
            .or(work_dir);

        let mut this = Self {
            workspace,
            repository,
            work_dir: resolved_dir,
            focus_handle,
            files: Vec::new(),
            selected_index: None,
            loading: true,
            status_message: None,
            _load_task: None,
        };

        this.load_conflicts(window, cx);
        this
    }

    pub fn load_conflicts(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(dir) = self.work_dir.clone() else {
            self.loading = false;
            return;
        };

        self.loading = true;
        let prev_selected = self.selected_index;

        let task = cx.spawn_in(window, async move |this, cx| {
            let files = cx
                .background_executor()
                .spawn(async move {
                    Self::fetch_conflicted_files(&dir)
                })
                .await;

            this.update(cx, |this, cx| {
                this.loading = false;
                this.files = files;
                if let Some(prev) = prev_selected {
                    if prev < this.files.len() {
                        this.selected_index = Some(prev);
                    } else if !this.files.is_empty() {
                        this.selected_index = Some(0);
                    } else {
                        this.selected_index = None;
                    }
                } else if !this.files.is_empty() {
                    this.selected_index = Some(0);
                } else {
                    this.selected_index = None;
                }
                cx.notify();
            })
            .ok();
        });

        self._load_task = Some(task);
    }

    fn fetch_conflicted_files(dir: &Path) -> Vec<ConflictedFile> {
        let mut paths = Vec::new();

        // 1. git diff --name-only --diff-filter=U
        if let Ok(output) = std::process::Command::new("git")
            .current_dir(dir)
            .args(["diff", "--name-only", "--diff-filter=U"])
            .output()
        {
            if output.status.success() {
                for line in String::from_utf8_lossy(&output.stdout).lines() {
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        paths.push(trimmed.to_string());
                    }
                }
            }
        }

        // 2. Fallback: git status --porcelain for UU, AA, UD, etc.
        if paths.is_empty() {
            if let Ok(output) = std::process::Command::new("git")
                .current_dir(dir)
                .args(["status", "--porcelain"])
                .output()
            {
                if output.status.success() {
                    for line in String::from_utf8_lossy(&output.stdout).lines() {
                        if line.len() >= 3 {
                            let prefix = &line[..2];
                            if matches!(prefix, "UU" | "AA" | "DD" | "AU" | "UD" | "UA" | "DU") {
                                let path = line[3..].trim().to_string();
                                if !path.is_empty() && !paths.contains(&path) {
                                    paths.push(path);
                                }
                            }
                        }
                    }
                }
            }
        }

        let mut result = Vec::new();
        for rel_path in paths {
            let full_path = dir.join(&rel_path);
            let mut conflict_count = 0;
            if let Ok(content) = std::fs::read_to_string(&full_path) {
                conflict_count = content.lines().filter(|l| l.starts_with("<<<<<<<")).count();
            }

            let path_obj = Path::new(&rel_path);
            let filename = path_obj
                .file_name()
                .map(|f| f.to_string_lossy().to_string())
                .unwrap_or_else(|| rel_path.clone());
            let directory = path_obj
                .parent()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_default();

            result.push(ConflictedFile {
                rel_path,
                filename,
                directory,
                conflict_count,
                is_resolved: conflict_count == 0,
            });
        }

        result
    }

    pub fn accept_yours(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ix) = self.selected_index else { return };
        let Some(file) = self.files.get(ix).cloned() else { return };
        let Some(dir) = self.work_dir.clone() else { return };
        let repo_handle = self.repository.clone();

        self.loading = true;
        let rel_path = file.rel_path.clone();

        cx.spawn_in(window, async move |this, cx| {
            let _ = cx.background_executor().spawn(async move {
                let out1 = std::process::Command::new("git")
                    .current_dir(&dir)
                    .args(["checkout", "--ours", "--", &rel_path])
                    .output();
                let out2 = std::process::Command::new("git")
                    .current_dir(&dir)
                    .args(["add", "--", &rel_path])
                    .output();
                (out1, out2)
            }).await;

            this.update_in(cx, |this, window, cx| {
                if let Some(repo) = repo_handle {
                    repo.update(cx, |repo, cx| repo.refresh(cx));
                }
                this.status_message = Some((format!("Accepted yours for {}", file.filename), false));
                this.load_conflicts(window, cx);
            }).ok();
        }).detach();
    }

    pub fn accept_theirs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ix) = self.selected_index else { return };
        let Some(file) = self.files.get(ix).cloned() else { return };
        let Some(dir) = self.work_dir.clone() else { return };
        let repo_handle = self.repository.clone();

        self.loading = true;
        let rel_path = file.rel_path.clone();

        cx.spawn_in(window, async move |this, cx| {
            let _ = cx.background_executor().spawn(async move {
                let out1 = std::process::Command::new("git")
                    .current_dir(&dir)
                    .args(["checkout", "--theirs", "--", &rel_path])
                    .output();
                let out2 = std::process::Command::new("git")
                    .current_dir(&dir)
                    .args(["add", "--", &rel_path])
                    .output();
                (out1, out2)
            }).await;

            this.update_in(cx, |this, window, cx| {
                if let Some(repo) = repo_handle {
                    repo.update(cx, |repo, cx| repo.refresh(cx));
                }
                this.status_message = Some((format!("Accepted theirs for {}", file.filename), false));
                this.load_conflicts(window, cx);
            }).ok();
        }).detach();
    }

    pub fn accept_all_yours(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(dir) = self.work_dir.clone() else { return };
        let files = self.files.clone();
        if files.is_empty() { return; }
        let repo_handle = self.repository.clone();

        self.loading = true;

        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().spawn(async move {
                for file in &files {
                    let _ = std::process::Command::new("git")
                        .current_dir(&dir)
                        .args(["checkout", "--ours", "--", &file.rel_path])
                        .output();
                    let _ = std::process::Command::new("git")
                        .current_dir(&dir)
                        .args(["add", "--", &file.rel_path])
                        .output();
                }
            }).await;

            this.update_in(cx, |this, window, cx| {
                if let Some(repo) = repo_handle {
                    repo.update(cx, |repo, cx| repo.refresh(cx));
                }
                this.status_message = Some(("Accepted yours for all conflicted files".to_string(), false));
                this.load_conflicts(window, cx);
            }).ok();
        }).detach();
    }

    pub fn accept_all_theirs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(dir) = self.work_dir.clone() else { return };
        let files = self.files.clone();
        if files.is_empty() { return; }
        let repo_handle = self.repository.clone();

        self.loading = true;

        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().spawn(async move {
                for file in &files {
                    let _ = std::process::Command::new("git")
                        .current_dir(&dir)
                        .args(["checkout", "--theirs", "--", &file.rel_path])
                        .output();
                    let _ = std::process::Command::new("git")
                        .current_dir(&dir)
                        .args(["add", "--", &file.rel_path])
                        .output();
                }
            }).await;

            this.update_in(cx, |this, window, cx| {
                if let Some(repo) = repo_handle {
                    repo.update(cx, |repo, cx| repo.refresh(cx));
                }
                this.status_message = Some(("Accepted theirs for all conflicted files".to_string(), false));
                this.load_conflicts(window, cx);
            }).ok();
        }).detach();
    }

    pub fn merge_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ix) = self.selected_index else { return };
        let Some(file) = self.files.get(ix).cloned() else { return };
        let Some(dir) = self.work_dir.clone() else { return };
        let abs_path = dir.join(&file.rel_path);

        let workspace = self.workspace.clone();

        // Close the dialog and open the file in the workspace editor
        cx.emit(DismissEvent);

        workspace
            .update(cx, |workspace, cx| {
                workspace
                    .open_abs_path(abs_path, OpenOptions::default(), window, cx)
                    .detach_and_log_err(cx);
            })
            .ok();
    }

    pub fn resolve_with_ai(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let paths: Vec<String> = self.files.iter().map(|f| f.rel_path.clone()).collect();
        if paths.is_empty() { return; }

        cx.emit(DismissEvent);
        window.dispatch_action(
            Box::new(ResolveConflictedFilesWithAgent {
                conflicted_file_paths: paths,
            }),
            cx,
        );
    }

    fn close(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }
}

impl Render for ConflictsDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let has_selection = self.selected_index.is_some();
        let conflicts_count = self.files.len();

        v_flex()
            .id("conflicts-dialog")
            .key_context("ConflictsDialog")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &menu::Cancel, window, cx| {
                this.close(window, cx);
            }))
            .w(rems(48.))
            .elevation_3(cx)
            .rounded_xl()
            .border_1()
            .border_color(cx.theme().colors().border)
            .bg(cx.theme().colors().elevated_surface_background)
            .overflow_hidden()
            // Header
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .px_3()
                    .py_2p5()
                    .border_b_1()
                    .border_color(cx.theme().colors().border_variant)
                    .bg(cx.theme().colors().surface_background)
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2p5()
                            // Traffic lights
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_1p5()
                                    .child(div().w_2p5().h_2p5().rounded_full().bg(rgb(0xff5f56)))
                                    .child(div().w_2p5().h_2p5().rounded_full().bg(rgb(0xffbd2e)))
                                    .child(div().w_2p5().h_2p5().rounded_full().bg(rgb(0x27c93f))),
                            )
                            .child(
                                Icon::new(IconName::GitMergeConflict)
                                    .size(IconSize::Small)
                                    .color(Color::Warning),
                            )
                            .child(
                                Label::new("Conflicts")
                                    .size(LabelSize::Default)
                                    .weight(FontWeight::SEMIBOLD)
                                    .color(Color::Default),
                            )
                            .child(
                                Chip::new(if conflicts_count == 0 {
                                    "No conflicts".to_string()
                                } else {
                                    format!("{} file{}", conflicts_count, if conflicts_count == 1 { "" } else { "s" })
                                })
                                .label_color(if conflicts_count == 0 { Color::Success } else { Color::Warning }),
                            ),
                    )
                    .child(
                        IconButton::new("close-conflicts", IconName::Close)
                            .icon_size(IconSize::Small)
                            .tooltip(Tooltip::text("Close"))
                            .on_click(cx.listener(|this, _, window, cx| this.close(window, cx))),
                    ),
            )
            // Body (2 Columns: File List on Left, Actions on Right)
            .child(
                h_flex()
                    .w_full()
                    .h(rems(24.))
                    // Left Column: Files list
                    .child(
                        v_flex()
                            .flex_1()
                            .h_full()
                            .border_r_1()
                            .border_color(cx.theme().colors().border_variant)
                            .bg(cx.theme().colors().editor_background)
                            // Files Header
                            .child(
                                h_flex()
                                    .w_full()
                                    .items_center()
                                    .justify_between()
                                    .px_3()
                                    .py_1p5()
                                    .border_b_1()
                                    .border_color(cx.theme().colors().border_variant)
                                    .bg(cx.theme().colors().tab_bar_background)
                                    .child(
                                        Label::new("Files Merged with Conflicts")
                                            .size(LabelSize::Small)
                                            .weight(FontWeight::MEDIUM)
                                            .color(Color::Muted),
                                    )
                                    .child(
                                        IconButton::new("refresh-conflicts", IconName::ArrowCircle)
                                            .icon_size(IconSize::XSmall)
                                            .tooltip(Tooltip::text("Refresh Conflicts"))
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.load_conflicts(window, cx);
                                            })),
                                    ),
                            )
                            // Files Rows
                            .child(
                                v_flex()
                                    .id("conflicts-files-list")
                                    .flex_1()
                                    .w_full()
                                    .overflow_y_scroll()
                                    .when(self.loading, |this| {
                                        this.child(
                                            div().p_4().items_center().justify_center().child(
                                                Label::new("Loading conflicted files…")
                                                    .size(LabelSize::Small)
                                                    .color(Color::Muted),
                                            )
                                        )
                                    })
                                    .when(!self.loading && self.files.is_empty(), |this| {
                                        this.child(
                                            div().p_6().items_center().justify_center().gap_2().child(
                                                Icon::new(IconName::Check)
                                                    .size(IconSize::Medium)
                                                    .color(Color::Success),
                                            ).child(
                                                Label::new("All conflicts have been resolved!")
                                                    .size(LabelSize::Default)
                                                    .weight(FontWeight::MEDIUM)
                                                    .color(Color::Success),
                                            ).child(
                                                Label::new("You can now stage changes and commit.")
                                                    .size(LabelSize::Small)
                                                    .color(Color::Muted),
                                            )
                                        )
                                    })
                                    .when(!self.loading && !self.files.is_empty(), |this| {
                                        let selected_ix = self.selected_index;
                                        this.children(self.files.iter().enumerate().map(|(ix, file)| {
                                            let is_selected = selected_ix == Some(ix);
                                            let file_icon = FileIcons::get_icon(Path::new(&file.rel_path), cx)
                                                .map(Icon::from_path)
                                                .unwrap_or_else(|| Icon::new(IconName::FileCode));

                                            h_flex()
                                                .id(ElementId::Name(format!("conflict-file-{}", ix).into()))
                                                .w_full()
                                                .items_center()
                                                .justify_between()
                                                .px_3()
                                                .py_1p5()
                                                .gap_2()
                                                .cursor_pointer()
                                                .bg(if is_selected {
                                                    cx.theme().colors().element_selected
                                                } else {
                                                    cx.theme().colors().ghost_element_background
                                                })
                                                .hover(|s| s.bg(cx.theme().colors().element_hover))
                                                .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                                                    this.selected_index = Some(ix);
                                                    if event.click_count() == 2 {
                                                        this.merge_selected(window, cx);
                                                    } else {
                                                        cx.notify();
                                                    }
                                                }))
                                                .child(
                                                    h_flex()
                                                        .items_center()
                                                        .gap_2()
                                                        .min_w_0()
                                                        .child(file_icon.size(IconSize::Small))
                                                        .child(
                                                            Label::new(file.filename.clone())
                                                                .size(LabelSize::Small)
                                                                .weight(if is_selected { FontWeight::SEMIBOLD } else { FontWeight::NORMAL })
                                                                .color(Color::Default),
                                                        )
                                                        .when(!file.directory.is_empty(), |this| {
                                                            this.child(
                                                                Label::new(file.directory.clone())
                                                                    .size(LabelSize::XSmall)
                                                                    .color(Color::Muted),
                                                            )
                                                        }),
                                                )
                                                .child(
                                                    if file.is_resolved {
                                                        Label::new("Resolved")
                                                            .size(LabelSize::XSmall)
                                                            .color(Color::Success)
                                                            .into_any_element()
                                                    } else if file.conflict_count > 0 {
                                                        Chip::new(format!("{} conflict{}", file.conflict_count, if file.conflict_count == 1 { "" } else { "s" }))
                                                            .label_color(Color::Warning)
                                                            .into_any_element()
                                                    } else {
                                                        Label::new("Unmerged")
                                                            .size(LabelSize::XSmall)
                                                            .color(Color::Warning)
                                                            .into_any_element()
                                                    }
                                                )
                                        }))
                                    }),
                            ),
                    )
                    // Right Column: Action Buttons (PhpStorm style)
                    .child(
                        v_flex()
                            .w(rems(15.))
                            .h_full()
                            .p_3()
                            .gap_2()
                            .bg(cx.theme().colors().surface_background)
                            .child(
                                Label::new("Conflict Resolution")
                                    .size(LabelSize::Small)
                                    .weight(FontWeight::SEMIBOLD)
                                    .color(Color::Muted),
                            )
                            // Accept Yours
                            .child(
                                Button::new("accept-yours-btn", "Accept Yours")
                                    .style(ButtonStyle::Filled)
                                    .full_width()
                                    .disabled(!has_selection || self.loading)
                                    .tooltip(Tooltip::text("Keep your local version and mark file as resolved (git checkout --ours)"))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.accept_yours(window, cx);
                                    })),
                            )
                            // Accept Theirs
                            .child(
                                Button::new("accept-theirs-btn", "Accept Theirs")
                                    .style(ButtonStyle::Filled)
                                    .full_width()
                                    .disabled(!has_selection || self.loading)
                                    .tooltip(Tooltip::text("Keep remote/server version and mark file as resolved (git checkout --theirs)"))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.accept_theirs(window, cx);
                                    })),
                            )
                            // Merge... (Interactive In-Editor)
                            .child(
                                Button::new("merge-selected-btn", "Merge…")
                                    .style(ButtonStyle::Tinted(TintColor::Accent))
                                    .full_width()
                                    .disabled(!has_selection || self.loading)
                                    .start_icon(Some(Icon::new(IconName::Pencil)))
                                    .tooltip(Tooltip::text("Switch to in-editor hunk-by-hunk resolution"))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.merge_selected(window, cx);
                                    })),
                            )
                            .child(Divider::horizontal().my_1())
                            // Resolve with AI
                            .child(
                                Button::new("resolve-ai-btn", "Resolve with AI")
                                    .style(ButtonStyle::Subtle)
                                    .full_width()
                                    .disabled(self.files.is_empty() || self.loading)
                                    .start_icon(Some(Icon::new(IconName::ZedAssistant)))
                                    .tooltip(Tooltip::text("Use AI agent to automatically analyze and combine conflicting changes"))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.resolve_with_ai(window, cx);
                                    })),
                            )
                            .child(Divider::horizontal().my_1())
                            // Batch operations
                            .child(
                                Button::new("accept-all-yours-btn", "Accept All Yours")
                                    .style(ButtonStyle::Subtle)
                                    .full_width()
                                    .disabled(self.files.is_empty() || self.loading)
                                    .tooltip(Tooltip::text("Accept your local version for ALL conflicted files"))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.accept_all_yours(window, cx);
                                    })),
                            )
                            .child(
                                Button::new("accept-all-theirs-btn", "Accept All Theirs")
                                    .style(ButtonStyle::Subtle)
                                    .full_width()
                                    .disabled(self.files.is_empty() || self.loading)
                                    .tooltip(Tooltip::text("Accept remote version for ALL conflicted files"))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.accept_all_theirs(window, cx);
                                    })),
                            ),
                    ),
            )
            // Footer: Tip & Close
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .px_3()
                    .py_2()
                    .border_t_1()
                    .border_color(cx.theme().colors().border_variant)
                    .bg(cx.theme().colors().surface_background)
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1p5()
                            .child(
                                Icon::new(IconName::Info)
                                    .size(IconSize::Small)
                                    .color(Color::Muted),
                            )
                            .child(
                                Label::new("Tip: Click 'Merge…' to switch to in-editor resolution, or resolve whole files with 'Accept Yours / Theirs'.")
                                    .size(LabelSize::XSmall)
                                    .color(Color::Muted),
                            ),
                    )
                    .child(
                        Button::new("conflicts-dialog-close", if conflicts_count == 0 { "Done" } else { "Close" })
                            .style(if conflicts_count == 0 { ButtonStyle::Filled } else { ButtonStyle::Outlined })
                            .size(ButtonSize::Compact)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.close(window, cx);
                            })),
                    ),
            )
    }
}
