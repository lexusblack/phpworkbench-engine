use std::path::{Path, PathBuf};
use std::process::Command;

use gpui::{
    App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, FontWeight,
    IntoElement, KeyDownEvent, ParentElement as _, Render, Styled as _, Task, WeakEntity, Window,
    px, rems, rgb, rgba,
};
use project::git_store::Repository;
use ui::{
    Button, ButtonSize, ButtonStyle, Checkbox, Chip, Color, Icon, IconButton, IconName, IconSize,
    Label, LabelSize, ToggleState, Tooltip, h_flex, prelude::*, v_flex,
};
use workspace::{ModalView, Toast, Workspace, notifications::NotificationId};

struct WorktreeConflictNotification;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeBranchConflict {
    pub branch: String,
    pub worktree_path: PathBuf,
}

/// Parses Git's error when attempting to checkout/switch to a branch already checked out
/// in another worktree:
/// - `fatal: 'php83' is already used by worktree at '/Users/admin/.codex/worktrees/php83/newsystems'`
/// - `fatal: 'php83' is already checked out at '/Users/admin/.codex/worktrees/php83/newsystems'`
pub fn parse_worktree_in_use_error(err_text: &str) -> Option<WorktreeBranchConflict> {
    let markers = [
        " is already used by worktree at ",
        " is already checked out at ",
    ];
    for line in err_text.lines() {
        let trimmed = line.trim();
        for marker in markers {
            let Some((lhs, rhs)) = trimmed.split_once(marker) else {
                continue;
            };
            let branch = lhs
                .strip_prefix("fatal:")
                .or_else(|| lhs.strip_prefix("error:"))
                .unwrap_or(lhs)
                .trim()
                .trim_matches('\'')
                .trim_matches('"')
                .trim()
                .to_string();
            let path_str = rhs
                .trim()
                .trim_end_matches('.')
                .trim_matches('\'')
                .trim_matches('"')
                .trim();
            if !branch.is_empty() && !path_str.is_empty() {
                return Some(WorktreeBranchConflict {
                    branch,
                    worktree_path: PathBuf::from(path_str),
                });
            }
        }
    }
    None
}

#[derive(Debug, Clone, Default)]
struct WorktreeInspection {
    exists_on_disk: bool,
    dirty_files: Vec<String>,
    unpushed_commits: Vec<String>,
    has_upstream: bool,
    remote_name: String,
}

fn git_cmd_stdout(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .ok()?;
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        None
    }
}

fn inspect_worktree(main_repo: &Path, worktree_path: &Path, branch: &str) -> WorktreeInspection {
    let exists_on_disk = worktree_path.is_dir();
    let mut info = WorktreeInspection {
        exists_on_disk,
        dirty_files: Vec::new(),
        unpushed_commits: Vec::new(),
        has_upstream: false,
        remote_name: "origin".to_string(),
    };

    if !exists_on_disk {
        return info;
    }

    if let Some(status) = git_cmd_stdout(worktree_path, &["status", "--porcelain"]) {
        info.dirty_files = status
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect();
    }

    // Resolve configured remote for this branch, defaulting to origin (or first remote).
    if let Some(remote) = git_cmd_stdout(
        worktree_path,
        &["config", "--get", &format!("branch.{branch}.remote")],
    ) {
        let r = remote.trim();
        if !r.is_empty() {
            info.remote_name = r.to_string();
        }
    } else if let Some(remotes) = git_cmd_stdout(main_repo, &["remote"]) {
        if let Some(first) = remotes.lines().map(str::trim).find(|l| !l.is_empty()) {
            info.remote_name = first.to_string();
        }
    }

    if let Some(upstream) = git_cmd_stdout(
        worktree_path,
        &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"],
    ) {
        if !upstream.trim().is_empty() {
            info.has_upstream = true;
            if let Some(log) = git_cmd_stdout(
                worktree_path,
                &["log", "--oneline", "@{u}..HEAD", "-n", "10"],
            ) {
                info.unpushed_commits = log
                    .lines()
                    .map(|l| l.trim().to_string())
                    .filter(|l| !l.is_empty())
                    .collect();
            }
        }
    } else if let Some(log) = git_cmd_stdout(worktree_path, &["log", "--oneline", "-n", "5"]) {
        info.unpushed_commits = log
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect();
    }

    info
}

fn run_git_checked(dir: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .map_err(|e| format!("Failed to run git {}: {e}", args.join(" ")))?;
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if out.status.success() {
        Ok(if stdout.is_empty() { stderr } else { stdout })
    } else {
        let combined = match (stdout.is_empty(), stderr.is_empty()) {
            (false, false) => format!("{stdout}\n{stderr}"),
            (false, true) => stdout,
            (true, false) => stderr,
            (true, true) => format!("git {} exited with {}", args.join(" "), out.status),
        };
        Err(combined)
    }
}

pub struct WorktreeBranchConflictModal {
    workspace: WeakEntity<Workspace>,
    repository: Option<Entity<Repository>>,
    main_repo_dir: PathBuf,
    conflict: WorktreeBranchConflict,
    focus_handle: FocusHandle,
    loading: bool,
    busy_message: Option<String>,
    error_message: Option<String>,
    inspection: WorktreeInspection,
    commit_dirty_before_push: bool,
    on_switched: Option<Box<dyn Fn(&mut Window, &mut App) + 'static>>,
    _inspect_task: Option<Task<()>>,
}

impl EventEmitter<DismissEvent> for WorktreeBranchConflictModal {}
impl ModalView for WorktreeBranchConflictModal {}

impl Focusable for WorktreeBranchConflictModal {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl WorktreeBranchConflictModal {
    pub fn open(
        workspace: WeakEntity<Workspace>,
        repository: Option<Entity<Repository>>,
        main_repo_dir: PathBuf,
        conflict: WorktreeBranchConflict,
        on_switched: Option<Box<dyn Fn(&mut Window, &mut App) + 'static>>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let window_handle = window.window_handle();
        cx.defer(move |cx| {
            window_handle
                .update(cx, |_, window, cx| {
                    workspace
                        .update(cx, |workspace, cx| {
                            let ws_weak = workspace.weak_handle();
                            let on_switched_cell = std::cell::RefCell::new(on_switched);
                            workspace.toggle_modal(window, cx, move |window, cx| {
                                WorktreeBranchConflictModal::new(
                                    ws_weak,
                                    repository,
                                    main_repo_dir,
                                    conflict,
                                    on_switched_cell.borrow_mut().take(),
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

    pub fn open_in_active_window(
        workspace: Entity<Workspace>,
        repository: Option<Entity<Repository>>,
        main_repo_dir: PathBuf,
        conflict: WorktreeBranchConflict,
        cx: &mut App,
    ) {
        let ws_weak = workspace.downgrade();
        if let Some(window_handle) = cx.active_window() {
            cx.defer(move |cx| {
                window_handle
                    .update(cx, |_, window, cx| {
                        ws_weak
                            .update(cx, |workspace, cx| {
                                let ws_inner = workspace.weak_handle();
                                workspace.toggle_modal(window, cx, move |window, cx| {
                                    WorktreeBranchConflictModal::new(
                                        ws_inner,
                                        repository,
                                        main_repo_dir,
                                        conflict,
                                        None,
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
    }

    fn new(
        workspace: WeakEntity<Workspace>,
        repository: Option<Entity<Repository>>,
        main_repo_dir: PathBuf,
        conflict: WorktreeBranchConflict,
        on_switched: Option<Box<dyn Fn(&mut Window, &mut App) + 'static>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        focus_handle.focus(window, cx);

        let main_dir = main_repo_dir.clone();
        let wt_path = conflict.worktree_path.clone();
        let branch = conflict.branch.clone();

        let task = cx.spawn_in(window, async move |this, cx| {
            let inspection = cx
                .background_executor()
                .spawn(async move { inspect_worktree(&main_dir, &wt_path, &branch) })
                .await;

            this.update(cx, |this, cx| {
                this.loading = false;
                this.commit_dirty_before_push = !inspection.dirty_files.is_empty();
                this.inspection = inspection;
                cx.notify();
            })
            .ok();
        });

        Self {
            workspace,
            repository,
            main_repo_dir,
            conflict,
            focus_handle,
            loading: true,
            busy_message: None,
            error_message: None,
            inspection: WorktreeInspection::default(),
            commit_dirty_before_push: false,
            on_switched,
            _inspect_task: Some(task),
        }
    }

    fn execute(&mut self, push_first: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy_message.is_some() {
            return;
        }

        let main_dir = self.main_repo_dir.clone();
        let wt_path = self.conflict.worktree_path.clone();
        let branch = self.conflict.branch.clone();
        let remote = if self.inspection.remote_name.is_empty() {
            "origin".to_string()
        } else {
            self.inspection.remote_name.clone()
        };
        let exists_on_disk = self.inspection.exists_on_disk;
        let commit_dirty =
            push_first && self.commit_dirty_before_push && !self.inspection.dirty_files.is_empty();
        let repo_handle = self.repository.clone();
        let workspace = self.workspace.clone();

        self.error_message = None;
        self.busy_message = Some(if push_first {
            format!("Pushing '{branch}' to '{remote}' & removing worktree…")
        } else {
            format!("Removing worktree & switching to '{branch}'…")
        });
        cx.notify();

        cx.spawn_in(window, async move |this, cx| {
            let result: Result<String, String> = cx
                .background_executor()
                .spawn(async move {
                    if push_first && exists_on_disk {
                        if commit_dirty {
                            run_git_checked(&wt_path, &["add", "-A"])?;
                            // Only commit if something is actually staged.
                            let diff_out = Command::new("git")
                                .current_dir(&wt_path)
                                .args(["diff", "--cached", "--quiet"])
                                .status();
                            if matches!(diff_out, Ok(st) if !st.success()) {
                                run_git_checked(
                                    &wt_path,
                                    &["commit", "-m", &format!("WIP: save worktree changes on {branch}")],
                                )?;
                            }
                        }

                        let refspec = format!("refs/heads/{branch}:refs/heads/{branch}");
                        run_git_checked(&wt_path, &["push", "-u", &remote, &refspec])
                            .map_err(|e| format!("Push failed (worktree was NOT deleted):\n{e}"))?;
                    }

                    // Remove worktree (or prune if its directory is already gone).
                    let wt_str = wt_path.to_string_lossy().to_string();
                    if exists_on_disk {
                        if let Err(err) =
                            run_git_checked(&main_dir, &["worktree", "remove", "--force", &wt_str])
                        {
                            // If git says it's not a registered worktree anymore, prune and proceed.
                            let _ = run_git_checked(&main_dir, &["worktree", "prune"]);
                            if wt_path.is_dir() {
                                return Err(format!("Failed to remove worktree:\n{err}"));
                            }
                        }
                    } else {
                        run_git_checked(&main_dir, &["worktree", "prune"])?;
                    }

                    // Switch to the branch in the main repository.
                    run_git_checked(&main_dir, &["switch", &branch])
                        .or_else(|_| run_git_checked(&main_dir, &["checkout", &branch]))?;

                    if push_first && exists_on_disk {
                        Ok(format!(
                            "Pushed '{branch}' to '{remote}', removed worktree, and switched to '{branch}'"
                        ))
                    } else {
                        Ok(format!("Removed worktree and switched to '{branch}'"))
                    }
                })
                .await;

            this.update_in(cx, |this, window, cx| {
                this.busy_message = None;
                match result {
                    Ok(success_msg) => {
                        if let Some(repo) = repo_handle {
                            repo.update(cx, |repo, cx| repo.refresh(cx));
                        }
                        if let Some(cb) = this.on_switched.take() {
                            cb(window, cx);
                        }
                        if let Some(ws) = workspace.upgrade() {
                            ws.update(cx, |ws, cx| {
                                ws.show_toast(
                                    Toast::new(
                                        NotificationId::unique::<WorktreeConflictNotification>(),
                                        success_msg,
                                    )
                                    .autohide(),
                                    cx,
                                );
                            });
                        }
                        cx.emit(DismissEvent);
                    }
                    Err(err) => {
                        this.error_message = Some(err);
                        cx.notify();
                    }
                }
            })
            .ok();
        })
        .detach();
    }
}

impl Render for WorktreeBranchConflictModal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors();
        let branch = self.conflict.branch.clone();
        let wt_display = self.conflict.worktree_path.display().to_string();
        let busy = self.busy_message.is_some();
        let dirty_count = self.inspection.dirty_files.len();
        let unpushed_count = self.inspection.unpushed_commits.len();
        let exists = self.inspection.exists_on_disk;
        let remote = self.inspection.remote_name.clone();

        v_flex()
            .id("worktree-branch-conflict-modal")
            .key_context("WorktreeBranchConflictModal")
            .track_focus(&self.focus_handle)
            .w(rems(38.))
            .elevation_3(cx)
            .rounded_xl()
            .border_1()
            .border_color(colors.border)
            .bg(colors.elevated_surface_background)
            .overflow_hidden()
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _window, cx| {
                if event.keystroke.key.as_str() == "escape" && this.busy_message.is_none() {
                    cx.emit(DismissEvent);
                    cx.stop_propagation();
                }
            }))
            // Header
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .px_4()
                    .py_2p5()
                    .bg(colors.surface_background)
                    .border_b_1()
                    .border_color(colors.border_variant)
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(
                                Icon::new(IconName::GitWorktree)
                                    .size(IconSize::Small)
                                    .color(Color::Warning),
                            )
                            .child(
                                Label::new(format!("Branch '{branch}' Is Used by Another Worktree"))
                                    .size(LabelSize::Default)
                                    .weight(FontWeight::SEMIBOLD)
                                    .color(Color::Default),
                            ),
                    )
                    .child(
                        IconButton::new("close-wt-conflict-modal", IconName::Close)
                            .icon_size(IconSize::Small)
                            .disabled(busy)
                            .on_click(cx.listener(|_this, _, _window, cx| {
                                cx.emit(DismissEvent);
                            })),
                    ),
            )
            // Body
            .child(
                v_flex()
                    .w_full()
                    .p_4()
                    .gap_3()
                    .child(
                        v_flex()
                            .gap_1()
                            .child(
                                Label::new(format!(
                                    "Cannot switch to '{branch}' because it is currently checked out in another Git worktree:"
                                ))
                                .size(LabelSize::Small)
                                .color(Color::Default),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .px_2p5()
                                    .py_1p5()
                                    .rounded_md()
                                    .bg(colors.editor_background)
                                    .border_1()
                                    .border_color(colors.border_variant)
                                    .font_buffer(cx)
                                    .child(
                                        Label::new(wt_display)
                                            .size(LabelSize::XSmall)
                                            .color(Color::Accent),
                                    ),
                            ),
                    )
                    // Status summary
                    .child(if self.loading {
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(
                                Label::new("Inspecting worktree status…")
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                            )
                            .into_any_element()
                    } else if !exists {
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(
                                Chip::new("Directory missing on disk — safe to prune & switch")
                                    .label_color(Color::Success),
                            )
                            .into_any_element()
                    } else {
                        v_flex()
                            .gap_2()
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        Chip::new(if dirty_count == 0 {
                                            "Clean working tree".to_string()
                                        } else {
                                            format!(
                                                "{dirty_count} uncommitted file{}",
                                                if dirty_count == 1 { "" } else { "s" }
                                            )
                                        })
                                        .label_color(if dirty_count == 0 {
                                            Color::Success
                                        } else {
                                            Color::Warning
                                        }),
                                    )
                                    .child(
                                        Chip::new(if !self.inspection.has_upstream {
                                            format!("No upstream (will push to {remote}/{branch})")
                                        } else if unpushed_count == 0 {
                                            "Up to date with remote".to_string()
                                        } else {
                                            format!(
                                                "{unpushed_count} unpushed commit{}",
                                                if unpushed_count == 1 { "" } else { "s" }
                                            )
                                        })
                                        .label_color(if unpushed_count > 0 || !self.inspection.has_upstream {
                                            Color::Accent
                                        } else {
                                            Color::Success
                                        }),
                                    ),
                            )
                            .when(dirty_count > 0, |this| {
                                let preview: Vec<String> = self
                                    .inspection
                                    .dirty_files
                                    .iter()
                                    .take(5)
                                    .cloned()
                                    .collect();
                                let more = dirty_count.saturating_sub(preview.len());
                                this.child(
                                    v_flex()
                                        .w_full()
                                        .p_2()
                                        .gap_0p5()
                                        .rounded_md()
                                        .bg(colors.editor_background)
                                        .border_1()
                                        .border_color(colors.border_variant)
                                        .font_buffer(cx)
                                        .children(preview.into_iter().map(|line| {
                                            Label::new(line)
                                                .size(LabelSize::XSmall)
                                                .color(Color::Warning)
                                        }))
                                        .when(more > 0, |this| {
                                            this.child(
                                                Label::new(format!("… and {more} more file(s)"))
                                                    .size(LabelSize::XSmall)
                                                    .color(Color::Muted),
                                            )
                                        }),
                                )
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            Checkbox::new(
                                                "commit-dirty-before-push",
                                                if self.commit_dirty_before_push {
                                                    ToggleState::Selected
                                                } else {
                                                    ToggleState::Unselected
                                                },
                                            )
                                            .disabled(busy)
                                            .on_click(cx.listener(|this, _, _window, cx| {
                                                this.commit_dirty_before_push =
                                                    !this.commit_dirty_before_push;
                                                cx.notify();
                                            })),
                                        )
                                        .child(
                                            Label::new(
                                                "Stage & commit uncommitted changes (WIP) before pushing",
                                            )
                                            .size(LabelSize::Small)
                                            .color(Color::Default),
                                        ),
                                )
                            })
                            .into_any_element()
                    })
                    // Busy progress banner
                    .when_some(self.busy_message.clone(), |this, msg| {
                        this.child(
                            h_flex()
                                .w_full()
                                .items_center()
                                .gap_2()
                                .px_2p5()
                                .py_1p5()
                                .rounded_md()
                                .bg(rgba(0x3b82f61f))
                                .border_1()
                                .border_color(rgb(0x3b82f6))
                                .child(
                                    Icon::new(IconName::ArrowCircle)
                                        .size(IconSize::Small)
                                        .color(Color::Accent),
                                )
                                .child(Label::new(msg).size(LabelSize::Small).color(Color::Accent)),
                        )
                    })
                    // Error banner
                    .when_some(self.error_message.clone(), |this, err| {
                        this.child(
                            v_flex()
                                .w_full()
                                .px_2p5()
                                .py_1p5()
                                .gap_1()
                                .rounded_md()
                                .bg(rgba(0xef444422))
                                .border_1()
                                .border_color(rgb(0xef4444))
                                .child(
                                    Label::new(err)
                                        .size(LabelSize::XSmall)
                                        .color(Color::Error),
                                ),
                        )
                    }),
            )
            // Footer Actions
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .px_4()
                    .py_2p5()
                    .bg(colors.surface_background)
                    .border_t_1()
                    .border_color(colors.border_variant)
                    .child(
                        Button::new("wt-conflict-cancel", "Cancel")
                            .style(ButtonStyle::Outlined)
                            .size(ButtonSize::Compact)
                            .disabled(busy)
                            .on_click(cx.listener(|_this, _, _window, cx| {
                                cx.emit(DismissEvent);
                            })),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(
                                Button::new(
                                    "wt-conflict-remove-only",
                                    if exists {
                                        "Remove Worktree & Switch"
                                    } else {
                                        "Prune & Switch"
                                    },
                                )
                                .style(ButtonStyle::Outlined)
                                .size(ButtonSize::Compact)
                                .disabled(busy || self.loading)
                                .tooltip(Tooltip::text(
                                    "Remove the worktree without pushing and switch to this branch",
                                ))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.execute(false, window, cx);
                                })),
                            )
                            .when(exists, |this| {
                                this.child(
                                    Button::new(
                                        "wt-conflict-push-remove",
                                        "Push, Remove Worktree & Switch",
                                    )
                                    .style(ButtonStyle::Filled)
                                    .size(ButtonSize::Compact)
                                    .disabled(busy || self.loading)
                                    .tooltip(Tooltip::text(format!(
                                        "Push '{branch}' to '{remote}', remove the worktree, and switch to '{branch}'"
                                    )))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.execute(true, window, cx);
                                    })),
                                )
                            }),
                    ),
            )
            .min_h(px(180.))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_modern_and_legacy_worktree_in_use_errors() {
        let modern = "Git command failed:\nfatal: 'php83' is already used by worktree at '/Users/admin/.codex/worktrees/php83/newsystems'\n";
        let parsed = parse_worktree_in_use_error(modern).expect("should parse modern git message");
        assert_eq!(parsed.branch, "php83");
        assert_eq!(
            parsed.worktree_path,
            PathBuf::from("/Users/admin/.codex/worktrees/php83/newsystems")
        );

        let legacy = "fatal: 'feature/foo' is already checked out at '/tmp/wt/foo'";
        let parsed2 = parse_worktree_in_use_error(legacy).expect("should parse legacy git message");
        assert_eq!(parsed2.branch, "feature/foo");
        assert_eq!(parsed2.worktree_path, PathBuf::from("/tmp/wt/foo"));

        assert_eq!(parse_worktree_in_use_error("fatal: invalid reference: foo"), None);
    }
}
