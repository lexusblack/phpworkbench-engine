//! PhpStorm-style modals and helpers invoked from `GitLogPanel` context menus:
//! - `GitResetModal`: Reset Current Branch to Here… (Soft / Mixed / Hard)
//! - `GitLogPromptModal`: New Branch…, New Tag…, Edit Commit Message…
//! - `build_commit_browser_url`: converts GitHub / GitLab (incl. self-hosted) / Bitbucket remote URLs to commit web URLs

use std::path::PathBuf;
use std::process::Command;

use editor::Editor;
use gpui::{
    App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, FontWeight,
    SharedString, WeakEntity, Window, div, px, rems,
};
use notifications::status_toast::StatusToast;
use project::git_store::Repository;
use ui::{
    Button, ButtonStyle, Color, Headline, HeadlineSize, Icon, IconName, IconSize, Label,
    LabelSize, TintColor, prelude::*,
};
use workspace::{ModalView, Workspace};

use crate::git_log_panel::GitLogPanel;

/// Converts a git remote URL (SSH or HTTPS) and commit SHA into a browser commit URL.
/// Supports GitHub, Bitbucket, and GitLab (including self-hosted GitLab instances).
pub fn build_commit_browser_url(remote_url: &str, sha: &str) -> Option<String> {
    let trimmed = remote_url.trim().trim_end_matches('/');
    if trimmed.is_empty() || sha.trim().is_empty() {
        return None;
    }

    let (host, repo_path) = if let Some(rest) = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
    {
        // Strip optional userinfo (`user@host/...`)
        let without_auth = match rest.split_once('@') {
            Some((_, after_at)) if rest.find('/').is_none_or(|slash| rest.find('@').unwrap() < slash) => {
                after_at
            }
            _ => rest,
        };
        let (host, path) = without_auth.split_once('/')?;
        (host.to_string(), path.to_string())
    } else if let Some(rest) = trimmed.strip_prefix("ssh://") {
        let without_auth = rest.split_once('@').map(|(_, r)| r).unwrap_or(rest);
        let (host_port, path) = without_auth.split_once('/')?;
        let host = host_port.split(':').next().unwrap_or(host_port);
        (host.to_string(), path.to_string())
    } else if let Some((left, path)) = trimmed.split_once(':') {
        // SCP-like SSH syntax: git@git.newsystems.pl:lexusblack/newsystems.git
        let host = left.split_once('@').map(|(_, h)| h).unwrap_or(left);
        (host.to_string(), path.to_string())
    } else {
        return None;
    };

    let clean_path = repo_path
        .trim_start_matches('/')
        .trim_end_matches(".git")
        .trim_end_matches('/');
    if host.is_empty() || clean_path.is_empty() {
        return None;
    }

    let lower_host = host.to_ascii_lowercase();
    let sha = sha.trim();
    if lower_host.contains("github.com") {
        Some(format!("https://{host}/{clean_path}/commit/{sha}"))
    } else if lower_host.contains("bitbucket.org") {
        Some(format!("https://{host}/{clean_path}/commits/{sha}"))
    } else {
        // GitLab.com and self-hosted GitLab instances (e.g. git.newsystems.pl)
        Some(format!("https://{host}/{clean_path}/-/commit/{sha}"))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum GitResetMode {
    Soft,
    #[default]
    Mixed,
    Hard,
}

impl GitResetMode {
    fn flag(self) -> &'static str {
        match self {
            Self::Soft => "--soft",
            Self::Mixed => "--mixed",
            Self::Hard => "--hard",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Soft => "Soft",
            Self::Mixed => "Mixed",
            Self::Hard => "Hard",
        }
    }

    fn description(self) -> &'static str {
        match self {
            Self::Soft => "Files won't change; differences staged for commit (git reset --soft)",
            Self::Mixed => "Files won't change; differences kept unstaged in working tree (git reset --mixed)",
            Self::Hard => "WARNING: Discards ALL local uncommitted and committed changes after this commit",
        }
    }
}

pub struct GitResetModal {
    workspace: WeakEntity<Workspace>,
    log_panel: WeakEntity<GitLogPanel>,
    repository: Option<Entity<Repository>>,
    repo_root: PathBuf,
    branch_name: String,
    target_sha: String,
    short_sha: String,
    commit_subject: String,
    mode: GitResetMode,
    focus_handle: FocusHandle,
    busy: bool,
    error: Option<SharedString>,
}

impl EventEmitter<DismissEvent> for GitResetModal {}
impl ModalView for GitResetModal {}

impl Focusable for GitResetModal {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl GitResetModal {
    #[allow(clippy::too_many_arguments)]
    pub fn open(
        workspace: WeakEntity<Workspace>,
        log_panel: WeakEntity<GitLogPanel>,
        repository: Option<Entity<Repository>>,
        repo_root: PathBuf,
        branch_name: String,
        target_sha: String,
        short_sha: String,
        commit_subject: String,
        window: &mut Window,
        cx: &mut App,
    ) {
        let window_handle = window.window_handle();
        cx.defer(move |cx| {
            window_handle
                .update(cx, |_, window, cx| {
                    workspace
                        .update(cx, |workspace, cx| {
                            let ws = workspace.weak_handle();
                            workspace.toggle_modal(window, cx, move |window, cx| {
                                let focus_handle = cx.focus_handle();
                                window.focus(&focus_handle, cx);
                                GitResetModal {
                                    workspace: ws,
                                    log_panel,
                                    repository,
                                    repo_root,
                                    branch_name,
                                    target_sha,
                                    short_sha,
                                    commit_subject,
                                    mode: GitResetMode::Mixed,
                                    focus_handle,
                                    busy: false,
                                    error: None,
                                }
                            });
                        })
                        .ok();
                })
                .ok();
        });
    }

    fn execute(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.busy = true;
        self.error = None;
        cx.notify();

        let root = self.repo_root.clone();
        let flag = self.mode.flag();
        let mode_label = self.mode.label();
        let sha = self.target_sha.clone();
        let short_sha = self.short_sha.clone();
        let branch = self.branch_name.clone();
        let repo = self.repository.clone();
        let log_panel = self.log_panel.clone();
        let workspace = self.workspace.clone();

        cx.spawn_in(window, async move |this, cx| {
            let output = cx
                .background_executor()
                .spawn(async move {
                    Command::new("git")
                        .current_dir(&root)
                        .args(["reset", flag, &sha])
                        .output()
                })
                .await;

            this.update_in(cx, |this, _window, cx| {
                this.busy = false;
                match output {
                    Ok(out) if out.status.success() => {
                        if let Some(repo) = repo {
                            repo.update(cx, |repo, cx| repo.refresh(cx));
                        }
                        if let Some(panel) = log_panel.upgrade() {
                            panel.update(cx, |panel, cx| panel.reload_all(cx));
                        }
                        let msg = format!("Reset {branch} to {short_sha} ({mode_label})");
                        workspace
                            .update(cx, |workspace, cx| {
                                let toast = StatusToast::new(msg, cx, |toast, _| {
                                    toast.icon(
                                        Icon::new(IconName::Check)
                                            .size(IconSize::Small)
                                            .color(Color::Success),
                                    )
                                });
                                workspace.toggle_status_toast(toast, cx);
                            })
                            .ok();
                        cx.emit(DismissEvent);
                    }
                    Ok(out) => {
                        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                        this.error = Some(
                            if err.is_empty() {
                                "git reset failed".to_string()
                            } else {
                                err
                            }
                            .into(),
                        );
                    }
                    Err(err) => {
                        this.error = Some(format!("Failed to run git reset: {err}").into());
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn cancel(&mut self, _: &menu::Cancel, _window: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }

    fn confirm(&mut self, _: &menu::Confirm, window: &mut Window, cx: &mut Context<Self>) {
        self.execute(window, cx);
    }
}

impl Render for GitResetModal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors().clone();
        let busy = self.busy;

        let option_row = |mode: GitResetMode, cx: &mut Context<Self>| {
            let selected = self.mode == mode;
            let is_hard = mode == GitResetMode::Hard;
            h_flex()
                .id(("git-reset-mode", mode as usize))
                .w_full()
                .items_start()
                .gap_2p5()
                .p_2p5()
                .rounded_md()
                .border_1()
                .cursor_pointer()
                .border_color(if selected {
                    colors.border_focused
                } else {
                    colors.border_variant
                })
                .bg(if selected {
                    colors.element_selected.opacity(0.6)
                } else {
                    colors.surface_background
                })
                .hover(|s| s.bg(colors.element_hover))
                .on_click(cx.listener(move |this, _, _window, cx| {
                    this.mode = mode;
                    cx.notify();
                }))
                .child(
                    div()
                        .mt(px(2.))
                        .w(px(14.))
                        .h(px(14.))
                        .flex_none()
                        .rounded_full()
                        .border_1()
                        .border_color(if selected {
                            colors.border_focused
                        } else {
                            colors.border
                        })
                        .flex()
                        .items_center()
                        .justify_center()
                        .when(selected, |d| {
                            d.child(
                                div()
                                    .w(px(8.))
                                    .h(px(8.))
                                    .rounded_full()
                                    .bg(colors.text_accent),
                            )
                        }),
                )
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_0p5()
                        .child(
                            Label::new(mode.label())
                                .size(LabelSize::Small)
                                .weight(FontWeight::SEMIBOLD)
                                .color(if is_hard { Color::Warning } else { Color::Default }),
                        )
                        .child(
                            Label::new(mode.description())
                                .size(LabelSize::XSmall)
                                .color(if is_hard { Color::Error } else { Color::Muted }),
                        ),
                )
        };

        v_flex()
            .id("git-reset-modal")
            .key_context("GitResetModal")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(Self::confirm))
            .w(rems(36.))
            .elevation_3(cx)
            .rounded_lg()
            .border_1()
            .border_color(colors.border)
            .bg(colors.elevated_surface_background)
            .overflow_hidden()
            .child(
                v_flex()
                    .gap_1()
                    .p_3()
                    .border_b_1()
                    .border_color(colors.border_variant)
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                Icon::new(IconName::Undo)
                                    .size(IconSize::Small)
                                    .color(Color::Warning),
                            )
                            .child(
                                Headline::new(format!("Git Reset '{}'", self.branch_name))
                                    .size(HeadlineSize::Small),
                            ),
                    )
                    .child(
                        Label::new(format!("{} — {}", self.short_sha, self.commit_subject))
                            .size(LabelSize::Small)
                            .color(Color::Muted)
                            .truncate(),
                    ),
            )
            .child(
                v_flex()
                    .p_3()
                    .gap_2()
                    .child(option_row(GitResetMode::Soft, cx))
                    .child(option_row(GitResetMode::Mixed, cx))
                    .child(option_row(GitResetMode::Hard, cx))
                    .when_some(self.error.clone(), |this, err| {
                        this.child(Label::new(err).size(LabelSize::Small).color(Color::Error))
                    }),
            )
            .child(
                h_flex()
                    .w_full()
                    .justify_end()
                    .gap_2()
                    .p_3()
                    .border_t_1()
                    .border_color(colors.border_variant)
                    .child(
                        Button::new("git-reset-cancel", "Cancel")
                            .style(ButtonStyle::Outlined)
                            .on_click(cx.listener(|_this, _, _window, cx| {
                                cx.emit(DismissEvent);
                            })),
                    )
                    .child(
                        Button::new("git-reset-confirm", format!("Reset ({})", self.mode.label()))
                            .style(if self.mode == GitResetMode::Hard {
                                ButtonStyle::Tinted(TintColor::Error)
                            } else {
                                ButtonStyle::Tinted(TintColor::Accent)
                            })
                            .loading(busy)
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.execute(window, cx);
                            })),
                    ),
            )
    }
}

#[derive(Clone, Debug)]
pub enum GitPromptKind {
    NewBranch {
        sha: String,
        short_sha: String,
    },
    NewTag {
        sha: String,
        short_sha: String,
    },
    EditHeadMessage {
        short_sha: String,
        initial_message: String,
    },
    RenameBranch {
        old_name: String,
    },
    NewWorktree {
        source_ref: String,
        is_head: bool,
        default_path: String,
    },
}

pub struct GitLogPromptModal {
    workspace: WeakEntity<Workspace>,
    log_panel: WeakEntity<GitLogPanel>,
    repository: Option<Entity<Repository>>,
    repo_root: PathBuf,
    kind: GitPromptKind,
    input_editor: Entity<Editor>,
    focus_handle: FocusHandle,
    busy: bool,
    error: Option<SharedString>,
}

impl EventEmitter<DismissEvent> for GitLogPromptModal {}
impl ModalView for GitLogPromptModal {}

impl Focusable for GitLogPromptModal {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl GitLogPromptModal {
    pub fn open(
        workspace: WeakEntity<Workspace>,
        log_panel: WeakEntity<GitLogPanel>,
        repository: Option<Entity<Repository>>,
        repo_root: PathBuf,
        kind: GitPromptKind,
        window: &mut Window,
        cx: &mut App,
    ) {
        let window_handle = window.window_handle();
        cx.defer(move |cx| {
            window_handle
                .update(cx, |_, window, cx| {
                    workspace
                        .update(cx, |workspace, cx| {
                            let ws = workspace.weak_handle();
                            workspace.toggle_modal(window, cx, move |window, cx| {
                                GitLogPromptModal::new(
                                    ws,
                                    log_panel,
                                    repository,
                                    repo_root,
                                    kind,
                                    window,
                                    cx,
                                )
                            });
                        })
                        .ok();
                })
                .ok();
        });
    }

    fn new(
        workspace: WeakEntity<Workspace>,
        log_panel: WeakEntity<GitLogPanel>,
        repository: Option<Entity<Repository>>,
        repo_root: PathBuf,
        kind: GitPromptKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        let (initial, placeholder) = match &kind {
            GitPromptKind::NewBranch { .. } => (String::new(), "feature/my-branch"),
            GitPromptKind::NewTag { .. } => (String::new(), "v1.0.0"),
            GitPromptKind::EditHeadMessage {
                initial_message, ..
            } => (initial_message.clone(), "Commit message"),
            GitPromptKind::RenameBranch { old_name } => (old_name.clone(), "new-branch-name"),
            GitPromptKind::NewWorktree { default_path, .. } => {
                (default_path.clone(), "/path/to/new-worktree")
            }
        };
        let input_editor = cx.new(|cx| {
            let mut ed = Editor::single_line(window, cx);
            if !initial.is_empty() {
                ed.set_text(initial, window, cx);
            }
            ed.set_placeholder_text(placeholder, window, cx);
            ed
        });
        let ed_focus = input_editor.read(cx).focus_handle(cx);
        window.focus(&ed_focus, cx);

        Self {
            workspace,
            log_panel,
            repository,
            repo_root,
            kind,
            input_editor,
            focus_handle,
            busy: false,
            error: None,
        }
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let val = self.input_editor.read(cx).text(cx).trim().to_string();
        if val.is_empty() {
            self.error = Some("Value cannot be empty.".into());
            cx.notify();
            return;
        }

        self.busy = true;
        self.error = None;
        cx.notify();

        let root = self.repo_root.clone();
        let kind = self.kind.clone();
        let repo = self.repository.clone();
        let log_panel = self.log_panel.clone();
        let workspace = self.workspace.clone();

        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let (args, ok_msg): (Vec<String>, String) = match kind {
                        GitPromptKind::NewBranch { sha, short_sha } => (
                            vec!["checkout".into(), "-b".into(), val.clone(), sha],
                            format!("Created & checked out branch '{val}' at {short_sha}"),
                        ),
                        GitPromptKind::NewTag { sha, short_sha } => (
                            vec!["tag".into(), val.clone(), sha],
                            format!("Created tag '{val}' at {short_sha}"),
                        ),
                        GitPromptKind::EditHeadMessage { .. } => (
                            vec!["commit".into(), "--amend".into(), "-m".into(), val.clone()],
                            "Updated HEAD commit message".to_string(),
                        ),
                        GitPromptKind::RenameBranch { old_name } => (
                            vec!["branch".into(), "-m".into(), old_name.clone(), val.clone()],
                            format!("Renamed branch '{old_name}' to '{val}'"),
                        ),
                        GitPromptKind::NewWorktree {
                            source_ref,
                            is_head,
                            ..
                        } => {
                            let mut cmd_args = vec!["worktree".into(), "add".into()];
                            if is_head {
                                cmd_args.push("--detach".into());
                            }
                            cmd_args.push(val.clone());
                            cmd_args.push(source_ref.clone());
                            (
                                cmd_args,
                                format!("Created worktree at {val} from '{source_ref}'"),
                            )
                        }
                    };
                    let out = Command::new("git")
                        .current_dir(&root)
                        .args(&args)
                        .output()
                        .map_err(|e| format!("Failed to run git: {e}"))?;
                    if out.status.success() {
                        Ok(ok_msg)
                    } else {
                        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                        Err(if err.is_empty() {
                            "git command failed".to_string()
                        } else {
                            err
                        })
                    }
                })
                .await;

            this.update_in(cx, |this, _window, cx| {
                this.busy = false;
                match result {
                    Ok(msg) => {
                        if let Some(repo) = repo {
                            repo.update(cx, |repo, cx| repo.refresh(cx));
                        }
                        if let Some(panel) = log_panel.upgrade() {
                            panel.update(cx, |panel, cx| panel.reload_all(cx));
                        }
                        workspace
                            .update(cx, |workspace, cx| {
                                let toast = StatusToast::new(msg, cx, |toast, _| {
                                    toast.icon(
                                        Icon::new(IconName::Check)
                                            .size(IconSize::Small)
                                            .color(Color::Success),
                                    )
                                });
                                workspace.toggle_status_toast(toast, cx);
                            })
                            .ok();
                        cx.emit(DismissEvent);
                    }
                    Err(err) => {
                        this.error = Some(err.into());
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn cancel(&mut self, _: &menu::Cancel, _window: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }

    fn confirm(&mut self, _: &menu::Confirm, window: &mut Window, cx: &mut Context<Self>) {
        self.submit(window, cx);
    }
}

impl Render for GitLogPromptModal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors().clone();
        let busy = self.busy;
        let (title, subtitle, field_label, btn_label) = match &self.kind {
            GitPromptKind::NewBranch { short_sha, .. } => (
                "Create New Branch",
                format!("Branching from {short_sha}"),
                "New branch name:",
                "Create",
            ),
            GitPromptKind::NewTag { short_sha, .. } => (
                "Create New Tag",
                format!("Tagging commit {short_sha}"),
                "Tag name:",
                "Create Tag",
            ),
            GitPromptKind::EditHeadMessage { short_sha, .. } => (
                "Edit Commit Message",
                format!("Amending HEAD commit {short_sha}"),
                "Commit message:",
                "Save",
            ),
            GitPromptKind::RenameBranch { old_name } => (
                "Rename Branch",
                format!("Renaming local branch '{old_name}'"),
                "New branch name:",
                "Rename",
            ),
            GitPromptKind::NewWorktree { source_ref, .. } => (
                "New Worktree",
                format!("Creating git worktree from '{source_ref}'"),
                "Worktree directory path:",
                "Create Worktree",
            ),
        };

        v_flex()
            .id("git-log-prompt-modal")
            .key_context("GitLogPromptModal")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(Self::confirm))
            .w(rems(32.))
            .elevation_3(cx)
            .rounded_lg()
            .border_1()
            .border_color(colors.border)
            .bg(colors.elevated_surface_background)
            .overflow_hidden()
            .child(
                v_flex()
                    .gap_1()
                    .p_3()
                    .border_b_1()
                    .border_color(colors.border_variant)
                    .child(Headline::new(title).size(HeadlineSize::Small))
                    .child(Label::new(subtitle).size(LabelSize::Small).color(Color::Muted)),
            )
            .child(
                v_flex()
                    .p_3()
                    .gap_2()
                    .child(Label::new(field_label).size(LabelSize::Small).color(Color::Muted))
                    .child(
                        div()
                            .w_full()
                            .rounded_md()
                            .border_1()
                            .border_color(colors.border_focused)
                            .bg(colors.editor_background)
                            .px_2()
                            .py_1()
                            .child(self.input_editor.clone()),
                    )
                    .when_some(self.error.clone(), |this, err| {
                        this.child(Label::new(err).size(LabelSize::Small).color(Color::Error))
                    }),
            )
            .child(
                h_flex()
                    .w_full()
                    .justify_end()
                    .gap_2()
                    .p_3()
                    .border_t_1()
                    .border_color(colors.border_variant)
                    .child(
                        Button::new("git-log-prompt-cancel", "Cancel")
                            .style(ButtonStyle::Outlined)
                            .on_click(cx.listener(|_this, _, _window, cx| {
                                cx.emit(DismissEvent);
                            })),
                    )
                    .child(
                        Button::new("git-log-prompt-submit", btn_label)
                            .style(ButtonStyle::Tinted(TintColor::Accent))
                            .loading(busy)
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit(window, cx);
                            })),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_commit_urls_for_github_gitlab_and_bitbucket() {
        assert_eq!(
            build_commit_browser_url("git@git.newsystems.pl:lexusblack/newsystems.git", "dc47fb20"),
            Some("https://git.newsystems.pl/lexusblack/newsystems/-/commit/dc47fb20".to_string())
        );
        assert_eq!(
            build_commit_browser_url("https://github.com/lexusblack/phpworkbench.git", "abc123"),
            Some("https://github.com/lexusblack/phpworkbench/commit/abc123".to_string())
        );
        assert_eq!(
            build_commit_browser_url("git@bitbucket.org:team/app.git", "def456"),
            Some("https://bitbucket.org/team/app/commits/def456".to_string())
        );
        assert_eq!(
            build_commit_browser_url("ssh://git@gitlab.example.com:2222/org/sub/repo.git", "112233"),
            Some("https://gitlab.example.com/org/sub/repo/-/commit/112233".to_string())
        );
    }
}
