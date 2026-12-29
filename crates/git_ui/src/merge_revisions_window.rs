use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};

use editor::Editor;
use gpui::{
    AnyWindowHandle, App, Bounds, ClickEvent, Context, ElementId, Entity, FocusHandle, Focusable,
    FontWeight, Global, IntoElement, KeyDownEvent, ParentElement as _, Render, ScrollHandle,
    SharedString, Styled as _, Task, TitlebarOptions, WeakEntity, Window, WindowBounds,
    WindowOptions, div, px, rgb, rgba, size,
};
use imara_diff::{Algorithm, Diff, InternedInput, sources::lines};
use project::git_store::Repository;
use ui::{
    Button, ButtonSize, ButtonStyle, Chip, Color, Divider, Icon, IconButton, IconName, IconSize,
    Label, LabelSize, TintColor, Tooltip, h_flex, prelude::*, v_flex,
};
use util::ResultExt as _;
use workspace::{Toast, Workspace, notifications::NotificationId};

use crate::conflicts_dialog::ConflictsDialog;

struct MergeNotification;

/// Tracks open 3-way Merge Revisions windows keyed by canonical absolute file path
/// so each project/file gets its own isolated window and re-clicking focuses it.
pub struct MergeRevisionsWindows(pub HashMap<PathBuf, AnyWindowHandle>);

impl Global for MergeRevisionsWindows {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeChangeKind {
    /// Only Left (ours) changed compared to Base; Right equals Base.
    LeftOnly,
    /// Only Right (theirs) changed compared to Base; Left equals Base.
    RightOnly,
    /// Both Left and Right made the exact same change compared to Base.
    BothSame,
    /// Both Left and Right changed differently compared to Base.
    Conflict,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SideState {
    Pending,
    Accepted,
    Ignored,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeChange {
    pub id: usize,
    pub kind: MergeChangeKind,
    pub base_start: usize,
    pub left_start: usize,
    pub right_start: usize,
    pub base_lines: Vec<String>,
    pub left_lines: Vec<String>,
    pub right_lines: Vec<String>,
    pub result_lines: Vec<String>,
    pub left_state: SideState,
    pub right_state: SideState,
    pub manually_edited: bool,
}

impl MergeChange {
    pub fn is_conflict(&self) -> bool {
        self.kind == MergeChangeKind::Conflict
    }

    pub fn is_resolved(&self) -> bool {
        if self.manually_edited {
            return true;
        }
        match self.kind {
            MergeChangeKind::BothSame => true,
            MergeChangeKind::LeftOnly => self.left_state != SideState::Pending,
            MergeChangeKind::RightOnly => self.right_state != SideState::Pending,
            MergeChangeKind::Conflict => {
                self.left_state != SideState::Pending && self.right_state != SideState::Pending
            }
        }
    }

    pub fn is_unresolved_conflict(&self) -> bool {
        self.is_conflict() && !self.is_resolved()
    }

    pub fn is_unresolved_non_conflict(&self) -> bool {
        !self.is_conflict() && !self.is_resolved()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeSection {
    Unchanged {
        section_id: usize,
        base_start: usize,
        left_start: usize,
        right_start: usize,
        lines: Vec<String>,
    },
    Change(MergeChange),
}

#[derive(Debug, Clone)]
pub struct ThreeWayRevisions {
    pub left_badge: String,
    pub left_label: String,
    pub left_details: String,
    pub right_badge: String,
    pub right_label: String,
    pub right_details: String,
    pub base_text: String,
    pub left_text: String,
    pub right_text: String,
    pub has_trailing_newline: bool,
}

fn split_lines_owned(text: &str) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    text.lines()
        .map(|l| l.strip_suffix('\r').unwrap_or(l).to_string())
        .collect()
}

fn diff_hunks(base: &str, target: &str) -> Vec<(Range<usize>, Range<usize>)> {
    let input = InternedInput::new(lines(base), lines(target));
    let mut diff = Diff::compute(Algorithm::Histogram, &input);
    diff.postprocess_lines(&input);
    diff.hunks()
        .map(|h| {
            (
                h.before.start as usize..h.before.end as usize,
                h.after.start as usize..h.after.end as usize,
            )
        })
        .collect()
}

fn map_base_range_to_side(
    base_range: Range<usize>,
    hunks: &[(Range<usize>, Range<usize>)],
    side_len: usize,
) -> Range<usize> {
    // Compute side start and end indices corresponding to base_range by tracking
    // the cumulative line delta before base_range.start and through base_range.end.
    let mut start_offset: isize = 0;
    let mut start_override: Option<usize> = None;
    let mut end_offset: isize = 0;
    let mut end_override: Option<usize> = None;

    for (b, s) in hunks {
        let delta = s.len() as isize - b.len() as isize;
        // For start:
        if b.end < base_range.start
            || (b.end == base_range.start && !(b.is_empty() && b.start == base_range.start))
        {
            start_offset += delta;
        } else if b.start <= base_range.start && start_override.is_none() {
            if b.start == base_range.start {
                start_override = Some(s.start);
            } else {
                start_override = Some(s.start);
            }
        }
        // For end:
        if b.end < base_range.end
            || (b.end == base_range.end && !(b.is_empty() && b.start == base_range.end && !base_range.is_empty()))
        {
            end_offset += delta;
            if b.end == base_range.end {
                end_override = Some(s.end);
            }
        } else if b.start < base_range.end {
            end_override = Some(s.end);
        } else if b.start == base_range.end && b.is_empty() && base_range.is_empty() {
            end_override = Some(s.end);
        }
    }

    let start = start_override
        .unwrap_or_else(|| (base_range.start as isize + start_offset).max(0) as usize)
        .min(side_len);
    let end = end_override
        .unwrap_or_else(|| (base_range.end as isize + end_offset).max(0) as usize)
        .min(side_len)
        .max(start);

    start..end
}

/// Builds a 3-way aligned sequence of unchanged and changed/conflicting sections from
/// `(base, left, right)` texts using Git's Histogram diff algorithm (`imara-diff`).
pub fn build_three_way_sections(base: &str, left: &str, right: &str) -> Vec<MergeSection> {
    let base_lines = split_lines_owned(base);
    let left_lines = split_lines_owned(left);
    let right_lines = split_lines_owned(right);

    let left_hunks = diff_hunks(base, left);
    let right_hunks = diff_hunks(base, right);

    // Collect tagged hunk intervals on base: (base_range, is_left)
    #[derive(Clone)]
    struct TaggedHunk {
        base: Range<usize>,
        is_left: bool,
    }
    let mut tagged: Vec<TaggedHunk> = Vec::with_capacity(left_hunks.len() + right_hunks.len());
    for (b, _) in &left_hunks {
        tagged.push(TaggedHunk {
            base: b.clone(),
            is_left: true,
        });
    }
    for (b, _) in &right_hunks {
        tagged.push(TaggedHunk {
            base: b.clone(),
            is_left: false,
        });
    }
    tagged.sort_by_key(|h| (h.base.start, h.base.end, if h.is_left { 0 } else { 1 }));

    // Merge overlapping/touching hunks into clusters on base coordinates.
    struct Cluster {
        base: Range<usize>,
        has_left: bool,
        has_right: bool,
    }
    let mut clusters: Vec<Cluster> = Vec::new();
    for h in tagged {
        if let Some(last) = clusters.last_mut() {
            let overlaps = if last.base.is_empty() && h.base.is_empty() {
                h.base.start == last.base.start
            } else if last.base.is_empty() {
                h.base.start <= last.base.end
            } else if h.base.is_empty() {
                h.base.start <= last.base.end
            } else {
                h.base.start < last.base.end
            };
            if overlaps {
                last.base.end = last.base.end.max(h.base.end);
                last.has_left |= h.is_left;
                last.has_right |= !h.is_left;
                continue;
            }
        }
        clusters.push(Cluster {
            base: h.base,
            has_left: h.is_left,
            has_right: !h.is_left,
        });
    }

    let mut sections = Vec::new();
    let mut base_cursor = 0usize;
    let mut left_cursor = 0usize;
    let mut right_cursor = 0usize;
    let mut next_change_id = 0usize;
    let mut next_section_id = 0usize;

    for cluster in clusters {
        if cluster.base.start > base_cursor {
            let lines = base_lines[base_cursor..cluster.base.start].to_vec();
            sections.push(MergeSection::Unchanged {
                section_id: next_section_id,
                base_start: base_cursor,
                left_start: left_cursor,
                right_start: right_cursor,
                lines,
            });
            next_section_id += 1;
        }

        let left_range = map_base_range_to_side(cluster.base.clone(), &left_hunks, left_lines.len());
        let right_range =
            map_base_range_to_side(cluster.base.clone(), &right_hunks, right_lines.len());

        let base_slice = base_lines[cluster.base.clone()].to_vec();
        let left_slice = left_lines[left_range.clone()].to_vec();
        let right_slice = right_lines[right_range.clone()].to_vec();

        let (kind, result_lines, left_state, right_state) =
            match (cluster.has_left, cluster.has_right) {
                (true, true) if left_slice == right_slice => (
                    MergeChangeKind::BothSame,
                    left_slice.clone(),
                    SideState::Accepted,
                    SideState::Accepted,
                ),
                (true, true) => (
                    MergeChangeKind::Conflict,
                    base_slice.clone(),
                    SideState::Pending,
                    SideState::Pending,
                ),
                (true, false) => (
                    MergeChangeKind::LeftOnly,
                    base_slice.clone(),
                    SideState::Pending,
                    SideState::Ignored,
                ),
                (false, true) => (
                    MergeChangeKind::RightOnly,
                    base_slice.clone(),
                    SideState::Ignored,
                    SideState::Pending,
                ),
                (false, false) => unreachable!(),
            };

        sections.push(MergeSection::Change(MergeChange {
            id: next_change_id,
            kind,
            base_start: cluster.base.start,
            left_start: left_range.start,
            right_start: right_range.start,
            base_lines: base_slice,
            left_lines: left_slice,
            right_lines: right_slice,
            result_lines,
            left_state,
            right_state,
            manually_edited: false,
        }));
        next_change_id += 1;

        base_cursor = cluster.base.end;
        left_cursor = left_range.end;
        right_cursor = right_range.end;
    }

    if base_cursor < base_lines.len() {
        sections.push(MergeSection::Unchanged {
            section_id: next_section_id,
            base_start: base_cursor,
            left_start: left_cursor,
            right_start: right_cursor,
            lines: base_lines[base_cursor..].to_vec(),
        });
    }

    sections
}

/// Fallback parser when git stages `:1:`/`:2:`/`:3:` are unavailable: reconstructs
/// `(base, left, right)` from standard `<<<<<<<` / `|||||||` / `=======` / `>>>>>>>` markers.
pub fn parse_conflict_markers(content: &str) -> (String, String, String, Option<String>, Option<String>) {
    let mut base = Vec::new();
    let mut left = Vec::new();
    let mut right = Vec::new();
    let mut left_label = None;
    let mut right_label = None;

    enum State {
        Normal,
        Ours,
        Base,
        Theirs,
    }
    let mut state = State::Normal;

    for raw_line in content.lines() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if let Some(rest) = line.strip_prefix("<<<<<<<") {
            let lbl = rest.trim();
            if left_label.is_none() && !lbl.is_empty() {
                left_label = Some(lbl.to_string());
            }
            state = State::Ours;
        } else if line.starts_with("|||||||") && matches!(state, State::Ours) {
            state = State::Base;
        } else if line.starts_with("=======") && matches!(state, State::Ours | State::Base) {
            state = State::Theirs;
        } else if let Some(rest) = line.strip_prefix(">>>>>>>") {
            if matches!(state, State::Theirs) {
                let lbl = rest.trim();
                if right_label.is_none() && !lbl.is_empty() {
                    right_label = Some(lbl.to_string());
                }
                state = State::Normal;
            } else {
                base.push(line);
                left.push(line);
                right.push(line);
            }
        } else {
            match state {
                State::Normal => {
                    base.push(line);
                    left.push(line);
                    right.push(line);
                }
                State::Ours => left.push(line),
                State::Base => base.push(line),
                State::Theirs => right.push(line),
            }
        }
    }

    let join = |v: Vec<&str>| {
        if v.is_empty() {
            String::new()
        } else {
            format!("{}\n", v.join("\n"))
        }
    };

    (join(base), join(left), join(right), left_label, right_label)
}

pub fn assemble_merged_text(sections: &[MergeSection], trailing_newline: bool) -> String {
    let mut out_lines: Vec<&str> = Vec::new();
    for section in sections {
        match section {
            MergeSection::Unchanged { lines, .. } => {
                for l in lines {
                    out_lines.push(l.as_str());
                }
            }
            MergeSection::Change(change) => {
                for l in &change.result_lines {
                    out_lines.push(l.as_str());
                }
            }
        }
    }
    if out_lines.is_empty() {
        return String::new();
    }
    let mut text = out_lines.join("\n");
    if trailing_newline {
        text.push('\n');
    }
    text
}

fn git_stdout(work_dir: &Path, args: &[&str]) -> Option<String> {
    let out = std::process::Command::new("git")
        .current_dir(work_dir)
        .args(args)
        .output()
        .ok()?;
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        None
    }
}

/// Parses Git's `MERGE_MSG` first line to distinguish a remote pull/merge from a local branch merge.
/// Returns `(display_ref, is_remote)`.
fn parse_merge_msg_source(first_line: &str, default_remote: &str) -> Option<(String, bool)> {
    let start = first_line.find('\'')?;
    let rest = &first_line[start + 1..];
    let end = rest.find('\'')?;
    let branch = rest[..end].trim();
    if branch.is_empty() {
        return None;
    }
    let after = &rest[end + 1..];
    let is_remote_tracking = first_line.contains("remote-tracking branch");
    let is_of_remote = after.trim_start().starts_with("of ");
    if is_remote_tracking {
        return Some((branch.to_string(), true));
    }
    if is_of_remote {
        let display = if branch.contains('/') {
            branch.to_string()
        } else {
            format!("{default_remote}/{branch}")
        };
        return Some((display, true));
    }
    Some((branch.to_string(), false))
}

fn detect_merge_source_label(work_dir: &Path, current_branch: &str) -> (String, String, bool, bool) {
    let git_dir = git_stdout(work_dir, &["rev-parse", "--git-dir"])
        .map(|s| {
            let p = PathBuf::from(s.trim());
            if p.is_absolute() { p } else { work_dir.join(p) }
        })
        .unwrap_or_else(|| work_dir.join(".git"));

    let is_rebase = git_dir.join("rebase-merge").is_dir() || git_dir.join("rebase-apply").is_dir();

    // Check MERGE_HEAD / REBASE_HEAD / CHERRY_PICK_HEAD for commit details.
    let head_ref = ["MERGE_HEAD", "REBASE_HEAD", "CHERRY_PICK_HEAD"]
        .iter()
        .find(|name| git_dir.join(name).is_file())
        .copied();

    let details = head_ref
        .and_then(|r| git_stdout(work_dir, &["log", "-1", "--format=%h  %s  (%an, %cr)", r]))
        .map(|s| s.trim().to_string())
        .unwrap_or_default();

    let default_remote = git_stdout(
        work_dir,
        &["config", "--get", &format!("branch.{current_branch}.remote")],
    )
    .map(|s| s.trim().to_string())
    .filter(|s| !s.is_empty())
    .unwrap_or_else(|| "origin".to_string());

    // Try extracting branch name & remote origin from MERGE_MSG.
    if let Ok(merge_msg) = std::fs::read_to_string(git_dir.join("MERGE_MSG")) {
        if let Some(first_line) = merge_msg.lines().next() {
            if let Some((source_ref, is_remote)) =
                parse_merge_msg_source(first_line, &default_remote)
            {
                return (source_ref, details, is_remote, is_rebase);
            }
        }
    }

    if let Some(r) = head_ref {
        if let Some(named) = git_stdout(work_dir, &["name-rev", "--name-only", "--no-undefined", r]) {
            let trimmed = named.trim();
            if !trimmed.is_empty() && trimmed != "undefined" {
                let is_remote = trimmed.starts_with("remotes/");
                let clean = trimmed.strip_prefix("remotes/").unwrap_or(trimmed);
                return (clean.to_string(), details, is_remote, is_rebase);
            }
        }
        if let Some(sha) = git_stdout(work_dir, &["rev-parse", "--short", r]) {
            let trimmed = sha.trim();
            if !trimmed.is_empty() {
                return (trimmed.to_string(), details, false, is_rebase);
            }
        }
    }

    ("Theirs".to_string(), details, false, is_rebase)
}

pub fn load_three_way_revisions(work_dir: &Path, rel_path: &str) -> ThreeWayRevisions {
    let left_branch = git_stdout(work_dir, &["rev-parse", "--abbrev-ref", "HEAD"])
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "HEAD".to_string());
    let left_details = git_stdout(work_dir, &["log", "-1", "--format=%h  %s  (%an, %cr)", "HEAD"])
        .map(|s| s.trim().to_string())
        .unwrap_or_default();

    let (mut right_branch, right_details, right_is_remote, is_rebase) =
        detect_merge_source_label(work_dir, &left_branch);

    let stage1 = git_stdout(work_dir, &["show", &format!(":1:{rel_path}")]);
    let stage2 = git_stdout(work_dir, &["show", &format!(":2:{rel_path}")]);
    let stage3 = git_stdout(work_dir, &["show", &format!(":3:{rel_path}")]);

    let (base_text, left_text, right_text, left_label_override) =
        if stage2.is_some() || stage3.is_some() {
            (
                stage1.unwrap_or_default(),
                stage2.unwrap_or_default(),
                stage3.unwrap_or_default(),
                None,
            )
        } else {
            let disk = std::fs::read_to_string(work_dir.join(rel_path)).unwrap_or_default();
            let (b, l, r, ll, rl) = parse_conflict_markers(&disk);
            if let Some(rl) = rl {
                if right_branch == "Theirs" {
                    right_branch = rl;
                }
            }
            (b, l, r, ll)
        };

    let has_trailing_newline = left_text.ends_with('\n')
        || right_text.ends_with('\n')
        || base_text.ends_with('\n');

    let left_name = left_label_override.unwrap_or(left_branch);

    let (left_badge, left_label, right_badge, right_label) = if is_rebase {
        (
            "Target".to_string(),
            format!("Changes from {left_name}"),
            "Local".to_string(),
            format!("Rebased commit ({right_branch})"),
        )
    } else if right_is_remote {
        (
            "Local".to_string(),
            format!("Your changes ({left_name})"),
            "Server".to_string(),
            format!("Remote changes ({right_branch})"),
        )
    } else {
        (
            "Local".to_string(),
            format!("Your changes ({left_name})"),
            "Incoming".to_string(),
            format!("Changes from {right_branch}"),
        )
    };

    ThreeWayRevisions {
        left_badge,
        left_label,
        left_details,
        right_badge,
        right_label,
        right_details,
        base_text,
        left_text,
        right_text,
        has_trailing_newline,
    }
}

pub struct MergeRevisionsWindow {
    work_dir: PathBuf,
    rel_path: String,
    abs_path: PathBuf,
    workspace: WeakEntity<Workspace>,
    repository: Option<Entity<Repository>>,
    conflicts_dialog: Option<WeakEntity<ConflictsDialog>>,
    focus_handle: FocusHandle,
    scroll_handle: ScrollHandle,
    loading: bool,
    applying: bool,
    revisions: Option<ThreeWayRevisions>,
    sections: Vec<MergeSection>,
    undo_stack: Vec<Vec<MergeSection>>,
    active_change_id: Option<usize>,
    show_details: bool,
    show_all_context: bool,
    expanded_unchanged: HashSet<usize>,
    /// Inline multiline GPUI Editor for editing a single Result hunk in place.
    editing_hunk: Option<(usize, Entity<Editor>)>,
    /// Optional full-file multiline GPUI Editor mode for arbitrary edits across the whole Result.
    full_result_editor: Option<Entity<Editor>>,
    confirm_unresolved_apply: bool,
    status_error: Option<String>,
    _load_task: Option<Task<()>>,
}

impl Focusable for MergeRevisionsWindow {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl MergeRevisionsWindow {
    pub fn open(
        work_dir: PathBuf,
        rel_path: String,
        workspace: WeakEntity<Workspace>,
        repository: Option<Entity<Repository>>,
        conflicts_dialog: Option<WeakEntity<ConflictsDialog>>,
        cx: &mut App,
    ) {
        let abs_path = work_dir.join(&rel_path);
        if !cx.has_global::<MergeRevisionsWindows>() {
            cx.set_global(MergeRevisionsWindows(HashMap::new()));
        }

        let existing = cx.global::<MergeRevisionsWindows>().0.get(&abs_path).copied();
        if let Some(handle) = existing.and_then(|any| any.downcast::<MergeRevisionsWindow>()) {
            let focused = handle.update(cx, |view, window, cx| {
                if conflicts_dialog.is_some() {
                    view.conflicts_dialog = conflicts_dialog.clone();
                }
                window.activate_window();
                cx.notify();
            });
            if focused.is_ok() {
                return;
            }
            cx.global_mut::<MergeRevisionsWindows>().0.remove(&abs_path);
        }

        let title = format!("Merge Revisions for {}", abs_path.display());
        let window_bounds = WindowBounds::Windowed(Bounds::centered(
            None,
            size(px(1320.), px(820.)),
            cx,
        ));
        let abs_key = abs_path.clone();
        let title_for_window = title.clone();
        let handle = cx
            .open_window(
                WindowOptions {
                    titlebar: Some(TitlebarOptions {
                        title: Some(SharedString::from(title)),
                        ..Default::default()
                    }),
                    window_bounds: Some(window_bounds),
                    ..Default::default()
                },
                move |window, cx| {
                    window.set_window_title(&title_for_window);
                    let view = cx.new(|cx| {
                        MergeRevisionsWindow::new(
                            work_dir,
                            rel_path,
                            workspace,
                            repository,
                            conflicts_dialog,
                            window,
                            cx,
                        )
                    });
                    window.activate_window();
                    view.focus_handle(cx).focus(window, cx);
                    view
                },
            )
            .log_err();

        if let Some(handle) = handle {
            cx.global_mut::<MergeRevisionsWindows>()
                .0
                .insert(abs_key, handle.into());
        }
    }

    fn new(
        work_dir: PathBuf,
        rel_path: String,
        workspace: WeakEntity<Workspace>,
        repository: Option<Entity<Repository>>,
        conflicts_dialog: Option<WeakEntity<ConflictsDialog>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let abs_path = work_dir.join(&rel_path);
        let focus_handle = cx.focus_handle();

        let mut this = Self {
            work_dir,
            rel_path,
            abs_path,
            workspace,
            repository,
            conflicts_dialog,
            focus_handle,
            scroll_handle: ScrollHandle::new(),
            loading: true,
            applying: false,
            revisions: None,
            sections: Vec::new(),
            undo_stack: Vec::new(),
            active_change_id: None,
            show_details: false,
            show_all_context: false,
            expanded_unchanged: HashSet::new(),
            editing_hunk: None,
            full_result_editor: None,
            confirm_unresolved_apply: false,
            status_error: None,
            _load_task: None,
        };

        this.reload_revisions(window, cx);
        this
    }

    fn reload_revisions(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let work_dir = self.work_dir.clone();
        let rel_path = self.rel_path.clone();
        self.loading = true;
        self.status_error = None;

        let task = cx.spawn_in(window, async move |this, cx| {
            let (revisions, sections) = cx
                .background_executor()
                .spawn(async move {
                    let rev = load_three_way_revisions(&work_dir, &rel_path);
                    let secs =
                        build_three_way_sections(&rev.base_text, &rev.left_text, &rev.right_text);
                    (rev, secs)
                })
                .await;

            this.update(cx, |this, cx| {
                let first_conflict = sections.iter().find_map(|s| match s {
                    MergeSection::Change(c) if c.is_unresolved_conflict() => Some(c.id),
                    _ => None,
                });
                let first_change = sections.iter().find_map(|s| match s {
                    MergeSection::Change(c) => Some(c.id),
                    _ => None,
                });
                this.revisions = Some(revisions);
                this.sections = sections;
                this.active_change_id = first_conflict.or(first_change);
                this.loading = false;
                cx.notify();
            })
            .ok();
        });

        self._load_task = Some(task);
    }

    fn push_undo(&mut self) {
        self.undo_stack.push(self.sections.clone());
        if self.undo_stack.len() > 50 {
            self.undo_stack.remove(0);
        }
        self.confirm_unresolved_apply = false;
    }

    fn undo(&mut self, cx: &mut Context<Self>) {
        if let Some(prev) = self.undo_stack.pop() {
            self.editing_hunk = None;
            self.full_result_editor = None;
            self.sections = prev;
            self.confirm_unresolved_apply = false;
            cx.notify();
        }
    }

    fn counts(&self) -> (usize, usize) {
        let mut unresolved_changes = 0usize;
        let mut unresolved_conflicts = 0usize;
        for section in &self.sections {
            if let MergeSection::Change(c) = section {
                if c.is_unresolved_conflict() {
                    unresolved_conflicts += 1;
                } else if c.is_unresolved_non_conflict() {
                    unresolved_changes += 1;
                }
            }
        }
        (unresolved_changes, unresolved_conflicts)
    }

    fn change_ids(&self) -> Vec<usize> {
        self.sections
            .iter()
            .filter_map(|s| match s {
                MergeSection::Change(c) => Some(c.id),
                _ => None,
            })
            .collect()
    }

    fn jump_change(&mut self, forward: bool, only_unresolved: bool, cx: &mut Context<Self>) {
        let ids: Vec<usize> = self
            .sections
            .iter()
            .filter_map(|s| match s {
                MergeSection::Change(c) if !only_unresolved || !c.is_resolved() => Some(c.id),
                _ => None,
            })
            .collect();
        if ids.is_empty() {
            return;
        }
        let next_id = match self.active_change_id {
            Some(cur) => {
                if forward {
                    ids.iter()
                        .copied()
                        .find(|&id| id > cur)
                        .unwrap_or(ids[0])
                } else {
                    ids.iter()
                        .rev()
                        .copied()
                        .find(|&id| id < cur)
                        .unwrap_or(*ids.last().unwrap())
                }
            }
            None => ids[0],
        };
        self.active_change_id = Some(next_id);
        cx.notify();
    }

    fn accept_left_hunk(&mut self, id: usize, append: bool, cx: &mut Context<Self>) {
        self.commit_active_inline_edit(cx);
        self.push_undo();
        for section in &mut self.sections {
            if let MergeSection::Change(c) = section {
                if c.id == id {
                    if append && c.right_state == SideState::Accepted {
                        c.result_lines.extend(c.left_lines.clone());
                        c.left_state = SideState::Accepted;
                    } else {
                        c.result_lines = c.left_lines.clone();
                        c.left_state = SideState::Accepted;
                        if c.kind == MergeChangeKind::Conflict {
                            c.right_state = SideState::Ignored;
                        }
                    }
                    c.manually_edited = false;
                    self.active_change_id = Some(id);
                    break;
                }
            }
        }
        cx.notify();
    }

    fn accept_right_hunk(&mut self, id: usize, append: bool, cx: &mut Context<Self>) {
        self.commit_active_inline_edit(cx);
        self.push_undo();
        for section in &mut self.sections {
            if let MergeSection::Change(c) = section {
                if c.id == id {
                    if append && c.left_state == SideState::Accepted {
                        c.result_lines.extend(c.right_lines.clone());
                        c.right_state = SideState::Accepted;
                    } else {
                        c.result_lines = c.right_lines.clone();
                        c.right_state = SideState::Accepted;
                        if c.kind == MergeChangeKind::Conflict {
                            c.left_state = SideState::Ignored;
                        }
                    }
                    c.manually_edited = false;
                    self.active_change_id = Some(id);
                    break;
                }
            }
        }
        cx.notify();
    }

    fn accept_both_hunk(&mut self, id: usize, cx: &mut Context<Self>) {
        self.commit_active_inline_edit(cx);
        self.push_undo();
        for section in &mut self.sections {
            if let MergeSection::Change(c) = section {
                if c.id == id {
                    let mut combined = c.left_lines.clone();
                    combined.extend(c.right_lines.clone());
                    c.result_lines = combined;
                    c.left_state = SideState::Accepted;
                    c.right_state = SideState::Accepted;
                    c.manually_edited = false;
                    self.active_change_id = Some(id);
                    break;
                }
            }
        }
        cx.notify();
    }

    fn ignore_left_hunk(&mut self, id: usize, cx: &mut Context<Self>) {
        self.commit_active_inline_edit(cx);
        self.push_undo();
        for section in &mut self.sections {
            if let MergeSection::Change(c) = section {
                if c.id == id {
                    c.left_state = SideState::Ignored;
                    if c.kind == MergeChangeKind::LeftOnly {
                        c.result_lines = c.base_lines.clone();
                    } else if c.right_state == SideState::Ignored {
                        c.result_lines = c.base_lines.clone();
                    }
                    self.active_change_id = Some(id);
                    break;
                }
            }
        }
        cx.notify();
    }

    fn ignore_right_hunk(&mut self, id: usize, cx: &mut Context<Self>) {
        self.commit_active_inline_edit(cx);
        self.push_undo();
        for section in &mut self.sections {
            if let MergeSection::Change(c) = section {
                if c.id == id {
                    c.right_state = SideState::Ignored;
                    if c.kind == MergeChangeKind::RightOnly {
                        c.result_lines = c.base_lines.clone();
                    } else if c.left_state == SideState::Ignored {
                        c.result_lines = c.base_lines.clone();
                    }
                    self.active_change_id = Some(id);
                    break;
                }
            }
        }
        cx.notify();
    }

    fn reset_hunk(&mut self, id: usize, cx: &mut Context<Self>) {
        self.commit_active_inline_edit(cx);
        self.push_undo();
        for section in &mut self.sections {
            if let MergeSection::Change(c) = section {
                if c.id == id {
                    c.result_lines = c.base_lines.clone();
                    c.manually_edited = false;
                    match c.kind {
                        MergeChangeKind::Conflict => {
                            c.left_state = SideState::Pending;
                            c.right_state = SideState::Pending;
                        }
                        MergeChangeKind::LeftOnly => {
                            c.left_state = SideState::Pending;
                            c.right_state = SideState::Ignored;
                        }
                        MergeChangeKind::RightOnly => {
                            c.left_state = SideState::Ignored;
                            c.right_state = SideState::Pending;
                        }
                        MergeChangeKind::BothSame => {
                            c.result_lines = c.left_lines.clone();
                            c.left_state = SideState::Accepted;
                            c.right_state = SideState::Accepted;
                        }
                    }
                    self.active_change_id = Some(id);
                    break;
                }
            }
        }
        cx.notify();
    }

    fn apply_non_conflicting(&mut self, apply_left: bool, apply_right: bool, cx: &mut Context<Self>) {
        self.commit_active_inline_edit(cx);
        let mut any = false;
        for section in &self.sections {
            if let MergeSection::Change(c) = section {
                if (apply_left && c.kind == MergeChangeKind::LeftOnly && !c.is_resolved())
                    || (apply_right && c.kind == MergeChangeKind::RightOnly && !c.is_resolved())
                {
                    any = true;
                    break;
                }
            }
        }
        if !any {
            return;
        }
        self.push_undo();
        for section in &mut self.sections {
            if let MergeSection::Change(c) = section {
                if apply_left && c.kind == MergeChangeKind::LeftOnly && !c.is_resolved() {
                    c.result_lines = c.left_lines.clone();
                    c.left_state = SideState::Accepted;
                } else if apply_right && c.kind == MergeChangeKind::RightOnly && !c.is_resolved() {
                    c.result_lines = c.right_lines.clone();
                    c.right_state = SideState::Accepted;
                }
            }
        }
        cx.notify();
    }

    fn accept_all_left(&mut self, cx: &mut Context<Self>) {
        self.commit_active_inline_edit(cx);
        self.full_result_editor = None;
        self.push_undo();
        for section in &mut self.sections {
            if let MergeSection::Change(c) = section {
                c.result_lines = c.left_lines.clone();
                c.left_state = SideState::Accepted;
                c.right_state = SideState::Ignored;
                c.manually_edited = false;
            }
        }
        cx.notify();
    }

    fn accept_all_right(&mut self, cx: &mut Context<Self>) {
        self.commit_active_inline_edit(cx);
        self.full_result_editor = None;
        self.push_undo();
        for section in &mut self.sections {
            if let MergeSection::Change(c) = section {
                c.result_lines = c.right_lines.clone();
                c.right_state = SideState::Accepted;
                c.left_state = SideState::Ignored;
                c.manually_edited = false;
            }
        }
        cx.notify();
    }

    fn start_inline_edit(&mut self, id: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.commit_active_inline_edit(cx);
        let initial_text = self
            .sections
            .iter()
            .find_map(|s| match s {
                MergeSection::Change(c) if c.id == id => Some(c.result_lines.join("\n")),
                _ => None,
            })
            .unwrap_or_default();

        let editor = cx.new(|cx| {
            let mut ed = Editor::auto_height(2, 24, window, cx);
            ed.set_text(initial_text, window, cx);
            ed
        });
        editor.focus_handle(cx).focus(window, cx);
        self.editing_hunk = Some((id, editor));
        self.active_change_id = Some(id);
        cx.notify();
    }

    fn commit_active_inline_edit(&mut self, cx: &mut Context<Self>) {
        let Some((id, editor)) = self.editing_hunk.take() else {
            return;
        };
        let text = editor.read(cx).text(cx);
        let new_lines = if text.is_empty() {
            Vec::new()
        } else {
            text.split('\n')
                .map(|l| l.strip_suffix('\r').unwrap_or(l).to_string())
                .collect()
        };
        self.push_undo();
        for section in &mut self.sections {
            if let MergeSection::Change(c) = section {
                if c.id == id {
                    c.result_lines = new_lines;
                    c.manually_edited = true;
                    break;
                }
            }
        }
        cx.notify();
    }

    fn cancel_inline_edit(&mut self, cx: &mut Context<Self>) {
        if self.editing_hunk.take().is_some() {
            cx.notify();
        }
    }

    fn toggle_full_result_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.full_result_editor.is_some() {
            self.full_result_editor = None;
            cx.notify();
            return;
        }
        self.commit_active_inline_edit(cx);
        let trailing = self
            .revisions
            .as_ref()
            .map(|r| r.has_trailing_newline)
            .unwrap_or(true);
        let merged = assemble_merged_text(&self.sections, trailing);
        let editor = cx.new(|cx| {
            let mut ed = Editor::multi_line(window, cx);
            ed.set_text(merged, window, cx);
            ed
        });
        editor.focus_handle(cx).focus(window, cx);
        self.full_result_editor = Some(editor);
        cx.notify();
    }

    fn apply_changes(&mut self, force: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.applying {
            return;
        }
        self.commit_active_inline_edit(cx);

        let (_, unresolved_conflicts) = self.counts();
        if !force && self.full_result_editor.is_none() && unresolved_conflicts > 0 {
            self.confirm_unresolved_apply = true;
            cx.notify();
            return;
        }

        let final_text = if let Some(editor) = &self.full_result_editor {
            editor.read(cx).text(cx)
        } else {
            let trailing = self
                .revisions
                .as_ref()
                .map(|r| r.has_trailing_newline)
                .unwrap_or(true);
            assemble_merged_text(&self.sections, trailing)
        };

        let work_dir = self.work_dir.clone();
        let rel_path = self.rel_path.clone();
        let abs_path = self.abs_path.clone();
        let workspace = self.workspace.clone();
        let repo_handle = self.repository.clone();
        let conflicts_dialog = self.conflicts_dialog.clone();

        self.applying = true;
        self.status_error = None;
        cx.notify();

        cx.spawn_in(window, async move |this, cx| {
            let write_and_stage: Result<(), String> = cx
                .background_executor()
                .spawn(async move {
                    std::fs::write(&abs_path, final_text.as_bytes())
                        .map_err(|e| format!("Failed to write {}: {e}", abs_path.display()))?;

                    let output = std::process::Command::new("git")
                        .current_dir(&work_dir)
                        .args(["add", "--", &rel_path])
                        .output()
                        .map_err(|e| format!("Failed to run git add: {e}"))?;

                    if !output.status.success() {
                        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
                        return Err(if stderr.is_empty() {
                            "git add failed".to_string()
                        } else {
                            stderr
                        });
                    }
                    Ok(())
                })
                .await;

            this.update_in(cx, |this, window, cx| {
                this.applying = false;
                match write_and_stage {
                    Ok(()) => {
                        if let Some(repo) = repo_handle {
                            repo.update(cx, |repo, cx| repo.refresh(cx));
                        }
                        if let Some(dialog) = conflicts_dialog.and_then(|d| d.upgrade()) {
                            dialog.update(cx, |dialog, cx| {
                                dialog.load_conflicts(window, cx);
                            });
                        }
                        let filename = Path::new(&this.rel_path)
                            .file_name()
                            .map(|f| f.to_string_lossy().to_string())
                            .unwrap_or_else(|| this.rel_path.clone());
                        if let Some(ws) = workspace.upgrade() {
                            ws.update(cx, |ws, cx| {
                                ws.show_toast(
                                    Toast::new(
                                        NotificationId::unique::<MergeNotification>(),
                                        format!("Applied merge changes for {filename}"),
                                    )
                                    .autohide(),
                                    cx,
                                );
                            });
                        }
                        this.close_window(window, cx);
                    }
                    Err(err) => {
                        this.status_error = Some(err);
                        cx.notify();
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    fn close_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if cx.has_global::<MergeRevisionsWindows>() {
            cx.global_mut::<MergeRevisionsWindows>()
                .0
                .remove(&self.abs_path);
        }
        window.remove_window();
    }

    fn render_code_lines(
        lines: &[String],
        start_line: usize,
        min_rows: usize,
        bg_tint: Option<gpui::Hsla>,
        text_color: Color,
        cx: &App,
    ) -> gpui::AnyElement {
        let row_count = lines.len().max(min_rows).max(1);
        let mut col = v_flex().w_full().min_w_0();
        if let Some(bg) = bg_tint {
            col = col.bg(bg);
        }
        let line_num_bg = cx.theme().colors().editor_gutter_background;
        let border_subtle = cx.theme().colors().border_variant.opacity(0.35);

        for i in 0..row_count {
            let line_opt = lines.get(i);
            let line_num = if line_opt.is_some() {
                format!("{}", start_line + i + 1)
            } else {
                String::new()
            };
            let code_text = line_opt.map(|s| s.as_str()).unwrap_or("");
            let is_placeholder = line_opt.is_none();

            col = col.child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .h(px(20.))
                    .items_center()
                    .when(is_placeholder, |this| {
                        this.bg(cx.theme().colors().surface_background.opacity(0.35))
                    })
                    .child(
                        div()
                            .w(px(44.))
                            .h_full()
                            .flex_none()
                            .px_1p5()
                            .flex()
                            .items_center()
                            .justify_end()
                            .bg(line_num_bg.opacity(0.65))
                            .border_r_1()
                            .border_color(border_subtle)
                            .child(
                                Label::new(line_num)
                                    .size(LabelSize::XSmall)
                                    .color(Color::Muted),
                            ),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .px_2()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .child(
                                Label::new(if code_text.is_empty() {
                                    " ".to_string()
                                } else {
                                    code_text.replace('\t', "    ")
                                })
                                .size(LabelSize::Small)
                                .color(text_color),
                            ),
                    ),
            );
        }

        col.into_any_element()
    }
}

impl Render for MergeRevisionsWindow {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors();
        let (unresolved_changes, unresolved_conflicts) = self.counts();
        let total_changes = self.change_ids().len();
        let has_undo = !self.undo_stack.is_empty();
        let is_full_edit = self.full_result_editor.is_some();

        let left_badge = self
            .revisions
            .as_ref()
            .map(|r| r.left_badge.clone())
            .unwrap_or_else(|| "Local".to_string());
        let left_label = self
            .revisions
            .as_ref()
            .map(|r| r.left_label.clone())
            .unwrap_or_else(|| "Your changes (Local)".to_string());
        let right_badge = self
            .revisions
            .as_ref()
            .map(|r| r.right_badge.clone())
            .unwrap_or_else(|| "Server".to_string());
        let right_label = self
            .revisions
            .as_ref()
            .map(|r| r.right_label.clone())
            .unwrap_or_else(|| "Remote changes (Server)".to_string());
        let left_details = self
            .revisions
            .as_ref()
            .map(|r| r.left_details.clone())
            .unwrap_or_default();
        let right_details = self
            .revisions
            .as_ref()
            .map(|r| r.right_details.clone())
            .unwrap_or_default();

        let summary_text = if self.loading {
            "Loading revisions…".to_string()
        } else if unresolved_conflicts == 0 && unresolved_changes == 0 {
            "All conflicts resolved".to_string()
        } else {
            let changes_str = match unresolved_changes {
                0 => "No changes".to_string(),
                1 => "1 change".to_string(),
                n => format!("{n} changes"),
            };
            let conflicts_str = match unresolved_conflicts {
                0 => "0 conflicts".to_string(),
                1 => "1 conflict".to_string(),
                n => format!("{n} conflicts"),
            };
            format!("{changes_str}, {conflicts_str}")
        };

        let summary_color = if unresolved_conflicts > 0 {
            Color::Error
        } else if unresolved_changes > 0 {
            Color::Accent
        } else {
            Color::Success
        };

        // Precompute running Result line numbers per section so Result gutter stays accurate.
        let mut result_starts: Vec<usize> = Vec::with_capacity(self.sections.len());
        let mut r_cursor = 0usize;
        for section in &self.sections {
            result_starts.push(r_cursor);
            match section {
                MergeSection::Unchanged { lines, .. } => r_cursor += lines.len(),
                MergeSection::Change(c) => r_cursor += c.result_lines.len(),
            }
        }

        let active_change_id = self.active_change_id;
        let show_all_context = self.show_all_context;
        let expanded_unchanged = self.expanded_unchanged.clone();
        let editing_hunk_id = self.editing_hunk.as_ref().map(|(id, _)| *id);
        let editing_editor = self.editing_hunk.as_ref().map(|(_, ed)| ed.clone());

        let has_unresolved_left = self.sections.iter().any(|s| {
            matches!(
                s,
                MergeSection::Change(c) if c.kind == MergeChangeKind::LeftOnly && !c.is_resolved()
            )
        });
        let has_unresolved_right = self.sections.iter().any(|s| {
            matches!(
                s,
                MergeSection::Change(c) if c.kind == MergeChangeKind::RightOnly && !c.is_resolved()
            )
        });

        v_flex()
            .id("merge-revisions-window")
            .key_context("MergeRevisionsWindow")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(colors.editor_background)
            .text_color(colors.text)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                let key = event.keystroke.key.as_str();
                if key == "escape" {
                    if this.editing_hunk.is_some() {
                        this.cancel_inline_edit(cx);
                        cx.stop_propagation();
                    } else if this.confirm_unresolved_apply {
                        this.confirm_unresolved_apply = false;
                        cx.notify();
                        cx.stop_propagation();
                    }
                } else if event.keystroke.modifiers.platform && key == "z" && this.editing_hunk.is_none() && this.full_result_editor.is_none() {
                    this.undo(cx);
                    cx.stop_propagation();
                } else if event.keystroke.modifiers.platform && key == "enter" {
                    this.apply_changes(false, window, cx);
                    cx.stop_propagation();
                } else if event.keystroke.modifiers.alt && key == "down" {
                    this.jump_change(true, false, cx);
                    cx.stop_propagation();
                } else if event.keystroke.modifiers.alt && key == "up" {
                    this.jump_change(false, false, cx);
                    cx.stop_propagation();
                }
            }))
            // 1. Top Toolbar (PhpStorm Merge Revisions style)
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .px_3()
                    .py_1p5()
                    .gap_2()
                    .bg(colors.tab_bar_background)
                    .border_b_1()
                    .border_color(colors.border)
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1p5()
                            .child(
                                IconButton::new("merge-prev-change", IconName::ArrowUp)
                                    .icon_size(IconSize::Small)
                                    .disabled(total_changes == 0)
                                    .tooltip(Tooltip::text("Previous Change / Conflict (⌥↑)"))
                                    .on_click(cx.listener(|this, _, _window, cx| {
                                        this.jump_change(false, false, cx);
                                    })),
                            )
                            .child(
                                IconButton::new("merge-next-change", IconName::ArrowDown)
                                    .icon_size(IconSize::Small)
                                    .disabled(total_changes == 0)
                                    .tooltip(Tooltip::text("Next Change / Conflict (⌥↓)"))
                                    .on_click(cx.listener(|this, _, _window, cx| {
                                        this.jump_change(true, false, cx);
                                    })),
                            )
                            .child(Divider::vertical())
                            .child(
                                Label::new("Apply non-conflicting changes:")
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                            )
                            .child(
                                Button::new("apply-non-conflicting-all", "All")
                                    .size(ButtonSize::Compact)
                                    .style(ButtonStyle::Subtle)
                                    .disabled(!(has_unresolved_left || has_unresolved_right))
                                    .tooltip(Tooltip::text("Apply all non-conflicting changes from both Left and Right"))
                                    .on_click(cx.listener(|this, _, _window, cx| {
                                        this.apply_non_conflicting(true, true, cx);
                                    })),
                            )
                            .child(
                                Button::new("apply-non-conflicting-left", "Left")
                                    .size(ButtonSize::Compact)
                                    .style(ButtonStyle::Subtle)
                                    .disabled(!has_unresolved_left)
                                    .tooltip(Tooltip::text("Apply non-conflicting changes from Left"))
                                    .on_click(cx.listener(|this, _, _window, cx| {
                                        this.apply_non_conflicting(true, false, cx);
                                    })),
                            )
                            .child(
                                Button::new("apply-non-conflicting-right", "Right")
                                    .size(ButtonSize::Compact)
                                    .style(ButtonStyle::Subtle)
                                    .disabled(!has_unresolved_right)
                                    .tooltip(Tooltip::text("Apply non-conflicting changes from Right"))
                                    .on_click(cx.listener(|this, _, _window, cx| {
                                        this.apply_non_conflicting(false, true, cx);
                                    })),
                            )
                            .child(Divider::vertical())
                            .child(
                                Button::new("merge-undo", "Undo")
                                    .size(ButtonSize::Compact)
                                    .style(ButtonStyle::Subtle)
                                    .start_icon(Some(Icon::new(IconName::Undo).size(IconSize::XSmall)))
                                    .disabled(!has_undo)
                                    .tooltip(Tooltip::text("Undo last merge action (⌘Z)"))
                                    .on_click(cx.listener(|this, _, _window, cx| {
                                        this.undo(cx);
                                    })),
                            )
                            .child(
                                Button::new(
                                    "merge-toggle-context",
                                    if show_all_context { "Collapse Unchanged" } else { "Show Full File" },
                                )
                                .size(ButtonSize::Compact)
                                .style(ButtonStyle::Subtle)
                                .on_click(cx.listener(|this, _, _window, cx| {
                                    this.show_all_context = !this.show_all_context;
                                    cx.notify();
                                })),
                            )
                            .child(
                                Button::new(
                                    "merge-toggle-full-edit",
                                    if is_full_edit { "Back to 3-Way View" } else { "Edit Full Result" },
                                )
                                .size(ButtonSize::Compact)
                                .style(if is_full_edit {
                                    ButtonStyle::Tinted(TintColor::Accent)
                                } else {
                                    ButtonStyle::Subtle
                                })
                                .start_icon(Some(Icon::new(IconName::Pencil).size(IconSize::XSmall)))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.toggle_full_result_editor(window, cx);
                                })),
                            ),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(
                                Chip::new(summary_text)
                                    .label_color(summary_color),
                            ),
                    ),
            )
            // 2. Column Headers (Left | Gutter | Result | Gutter | Right)
            .when(!is_full_edit, |this| {
                this.child(
                    h_flex()
                        .w_full()
                        .items_center()
                        .bg(colors.surface_background)
                        .border_b_1()
                        .border_color(colors.border)
                        // Left header
                        .child(
                            h_flex()
                                .flex_1()
                                .min_w_0()
                                .items_center()
                                .justify_between()
                                .gap_1p5()
                                .px_3()
                                .py_1()
                                .child(
                                    h_flex()
                                        .min_w_0()
                                        .items_center()
                                        .gap_1p5()
                                        .child(
                                            Chip::new(left_badge.clone())
                                                .label_color(Color::Success),
                                        )
                                        .child(
                                            Label::new(left_label.clone())
                                                .size(LabelSize::Small)
                                                .weight(FontWeight::SEMIBOLD)
                                                .color(Color::Default)
                                                .truncate(),
                                        ),
                                )
                                .when(!left_details.is_empty(), |this| {
                                    this.child(
                                        Button::new("toggle-left-details", if self.show_details { "Hide details" } else { "Show details" })
                                            .size(ButtonSize::Compact)
                                            .style(ButtonStyle::Transparent)
                                            .label_size(LabelSize::XSmall)
                                            .on_click(cx.listener(|this, _, _window, cx| {
                                                this.show_details = !this.show_details;
                                                cx.notify();
                                            })),
                                    )
                                }),
                        )
                        // Left gutter spacer
                        .child(
                            div()
                                .w(px(46.))
                                .h_full()
                                .flex_none()
                                .border_x_1()
                                .border_color(colors.border_variant),
                        )
                        // Center Result header
                        .child(
                            h_flex()
                                .flex_1()
                                .min_w_0()
                                .items_center()
                                .gap_1p5()
                                .px_3()
                                .py_1()
                                .child(
                                    Label::new("Result")
                                        .size(LabelSize::Small)
                                        .weight(FontWeight::SEMIBOLD)
                                        .color(Color::Accent),
                                )
                                .child(
                                    Label::new(self.rel_path.clone())
                                        .size(LabelSize::XSmall)
                                        .color(Color::Muted)
                                        .truncate(),
                                ),
                        )
                        // Right gutter spacer
                        .child(
                            div()
                                .w(px(46.))
                                .h_full()
                                .flex_none()
                                .border_x_1()
                                .border_color(colors.border_variant),
                        )
                        // Right header
                        .child(
                            h_flex()
                                .flex_1()
                                .min_w_0()
                                .items_center()
                                .justify_between()
                                .gap_1p5()
                                .px_3()
                                .py_1()
                                .child(
                                    h_flex()
                                        .min_w_0()
                                        .items_center()
                                        .gap_1p5()
                                        .child(
                                            Chip::new(right_badge.clone())
                                                .label_color(Color::Warning),
                                        )
                                        .child(
                                            Label::new(right_label.clone())
                                                .size(LabelSize::Small)
                                                .weight(FontWeight::SEMIBOLD)
                                                .color(Color::Default)
                                                .truncate(),
                                        ),
                                )
                                .when(!right_details.is_empty(), |this| {
                                    this.child(
                                        Button::new("toggle-right-details", if self.show_details { "Hide details" } else { "Show details" })
                                            .size(ButtonSize::Compact)
                                            .style(ButtonStyle::Transparent)
                                            .label_size(LabelSize::XSmall)
                                            .on_click(cx.listener(|this, _, _window, cx| {
                                                this.show_details = !this.show_details;
                                                cx.notify();
                                            })),
                                    )
                                }),
                        ),
                )
            })
            // Optional Commit Details strip
            .when(self.show_details && !is_full_edit, |this| {
                this.child(
                    h_flex()
                        .w_full()
                        .bg(colors.surface_background.opacity(0.7))
                        .border_b_1()
                        .border_color(colors.border_variant)
                        .child(
                            div().flex_1().min_w_0().px_3().py_1().child(
                                Label::new(left_details.clone())
                                    .size(LabelSize::XSmall)
                                    .color(Color::Muted)
                                    .truncate(),
                            ),
                        )
                        .child(div().w(px(46.)).flex_none())
                        .child(div().flex_1().min_w_0().px_3().py_1().child(
                            Label::new("Merged output (written & staged on Apply Changes)")
                                .size(LabelSize::XSmall)
                                .color(Color::Muted),
                        ))
                        .child(div().w(px(46.)).flex_none())
                        .child(
                            div().flex_1().min_w_0().px_3().py_1().child(
                                Label::new(right_details.clone())
                                    .size(LabelSize::XSmall)
                                    .color(Color::Muted)
                                    .truncate(),
                            ),
                        ),
                )
            })
            // 3. Main Body: either Full Result Editor OR 3-Way Synchronized View
            .child(if let Some(full_editor) = &self.full_result_editor {
                v_flex()
                    .flex_1()
                    .w_full()
                    .min_h_0()
                    .p_2()
                    .bg(colors.editor_background)
                    .child(full_editor.clone())
                    .into_any_element()
            } else if self.loading {
                div()
                    .flex_1()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        Label::new("Loading 3-way merge revisions…")
                            .size(LabelSize::Default)
                            .color(Color::Muted),
                    )
                    .into_any_element()
            } else {
                let mut rows_container = v_flex()
                    .id("merge-revisions-scroll-body")
                    .track_scroll(&self.scroll_handle)
                    .flex_1()
                    .w_full()
                    .min_h_0()
                    .overflow_y_scroll()
                    .font_buffer(cx);

                let total_sections = self.sections.len();
                for (sec_idx, section) in self.sections.iter().enumerate() {
                    let r_start = result_starts[sec_idx];
                    match section {
                        MergeSection::Unchanged {
                            section_id,
                            left_start,
                            right_start,
                            lines,
                            ..
                        } => {
                            if lines.is_empty() {
                                continue;
                            }
                            let should_collapse = !show_all_context
                                && !expanded_unchanged.contains(section_id)
                                && lines.len() > 28
                                && total_sections > 1;

                            if should_collapse {
                                let head_n = if sec_idx == 0 { 0 } else { 8 };
                                let tail_n = if sec_idx + 1 == total_sections { 0 } else { 8 };
                                let hidden = lines.len().saturating_sub(head_n + tail_n);

                                if head_n > 0 {
                                    let slice = &lines[..head_n];
                                    rows_container = rows_container.child(
                                        h_flex()
                                            .w_full()
                                            .items_stretch()
                                            .child(div().flex_1().min_w_0().child(Self::render_code_lines(slice, *left_start, slice.len(), None, Color::Default, cx)))
                                            .child(div().w(px(46.)).flex_none().border_x_1().border_color(colors.border_variant.opacity(0.5)))
                                            .child(div().flex_1().min_w_0().child(Self::render_code_lines(slice, r_start, slice.len(), None, Color::Default, cx)))
                                            .child(div().w(px(46.)).flex_none().border_x_1().border_color(colors.border_variant.opacity(0.5)))
                                            .child(div().flex_1().min_w_0().child(Self::render_code_lines(slice, *right_start, slice.len(), None, Color::Default, cx))),
                                    );
                                }

                                if hidden > 0 {
                                    let sid = *section_id;
                                    rows_container = rows_container.child(
                                        h_flex()
                                            .id(ElementId::Name(format!("expand-unchanged-{sid}").into()))
                                            .w_full()
                                            .h(px(24.))
                                            .items_center()
                                            .justify_center()
                                            .gap_1p5()
                                            .cursor_pointer()
                                            .bg(colors.surface_background.opacity(0.65))
                                            .hover(|s| s.bg(colors.element_hover))
                                            .border_y_1()
                                            .border_color(colors.border_variant.opacity(0.5))
                                            .on_click(cx.listener(move |this, _, _window, cx| {
                                                this.expanded_unchanged.insert(sid);
                                                cx.notify();
                                            }))
                                            .child(Icon::new(IconName::ChevronDown).size(IconSize::XSmall).color(Color::Muted))
                                            .child(
                                                Label::new(format!("⋯ {hidden} unchanged lines (click to expand) ⋯"))
                                                    .size(LabelSize::XSmall)
                                                    .color(Color::Muted),
                                            ),
                                    );
                                }

                                if tail_n > 0 {
                                    let offset = lines.len() - tail_n;
                                    let slice = &lines[offset..];
                                    rows_container = rows_container.child(
                                        h_flex()
                                            .w_full()
                                            .items_stretch()
                                            .child(div().flex_1().min_w_0().child(Self::render_code_lines(slice, left_start + offset, slice.len(), None, Color::Default, cx)))
                                            .child(div().w(px(46.)).flex_none().border_x_1().border_color(colors.border_variant.opacity(0.5)))
                                            .child(div().flex_1().min_w_0().child(Self::render_code_lines(slice, r_start + offset, slice.len(), None, Color::Default, cx)))
                                            .child(div().w(px(46.)).flex_none().border_x_1().border_color(colors.border_variant.opacity(0.5)))
                                            .child(div().flex_1().min_w_0().child(Self::render_code_lines(slice, right_start + offset, slice.len(), None, Color::Default, cx))),
                                    );
                                }
                            } else {
                                rows_container = rows_container.child(
                                    h_flex()
                                        .w_full()
                                        .items_stretch()
                                        .child(div().flex_1().min_w_0().child(Self::render_code_lines(lines, *left_start, lines.len(), None, Color::Default, cx)))
                                        .child(div().w(px(46.)).flex_none().border_x_1().border_color(colors.border_variant.opacity(0.5)))
                                        .child(div().flex_1().min_w_0().child(Self::render_code_lines(lines, r_start, lines.len(), None, Color::Default, cx)))
                                        .child(div().w(px(46.)).flex_none().border_x_1().border_color(colors.border_variant.opacity(0.5)))
                                        .child(div().flex_1().min_w_0().child(Self::render_code_lines(lines, *right_start, lines.len(), None, Color::Default, cx))),
                                );
                            }
                        }
                        MergeSection::Change(change) => {
                            let id = change.id;
                            let is_active = active_change_id == Some(id);
                            let is_resolved = change.is_resolved();
                            let is_conflict = change.is_conflict();
                            let is_editing = editing_hunk_id == Some(id);

                            let (band_bg, border_col): (gpui::Hsla, gpui::Hsla) = if is_resolved {
                                (
                                    rgba(0x22c55e18).into(),
                                    if is_active {
                                        rgb(0x22c55e).into()
                                    } else {
                                        rgba(0x22c55e44).into()
                                    },
                                )
                            } else if is_conflict {
                                (
                                    rgba(0xef444428).into(),
                                    if is_active {
                                        rgb(0xef4444).into()
                                    } else {
                                        rgba(0xef444466).into()
                                    },
                                )
                            } else {
                                (
                                    rgba(0x3b82f624).into(),
                                    if is_active {
                                        rgb(0x3b82f6).into()
                                    } else {
                                        rgba(0x3b82f655).into()
                                    },
                                )
                            };

                            let left_tint = if change.kind == MergeChangeKind::RightOnly {
                                None
                            } else {
                                Some(band_bg)
                            };
                            let right_tint = if change.kind == MergeChangeKind::LeftOnly {
                                None
                            } else {
                                Some(band_bg)
                            };
                            let result_tint = Some(band_bg);

                            let max_rows = change
                                .left_lines
                                .len()
                                .max(change.right_lines.len())
                                .max(change.result_lines.len())
                                .max(1);

                            let show_left_accept = change.left_state == SideState::Pending;
                            let show_left_append = is_conflict
                                && change.right_state == SideState::Accepted
                                && change.left_state != SideState::Accepted;
                            let show_right_accept = change.right_state == SideState::Pending;
                            let show_right_append = is_conflict
                                && change.left_state == SideState::Accepted
                                && change.right_state != SideState::Accepted;

                            // Center cell: either inline GPUI Editor or aligned lines + mini action strip
                            let center_cell = if is_editing {
                                if let Some(ed) = editing_editor.clone() {
                                    v_flex()
                                        .w_full()
                                        .min_w_0()
                                        .p_1p5()
                                        .gap_1()
                                        .bg(colors.editor_background)
                                        .border_1()
                                        .border_color(colors.border_focused)
                                        .child(ed)
                                        .child(
                                            h_flex()
                                                .justify_end()
                                                .gap_1()
                                                .child(
                                                    Button::new(format!("cancel-edit-{id}"), "Cancel")
                                                        .size(ButtonSize::Compact)
                                                        .style(ButtonStyle::Subtle)
                                                        .on_click(cx.listener(|this, _, _window, cx| {
                                                            this.cancel_inline_edit(cx);
                                                        })),
                                                )
                                                .child(
                                                    Button::new(format!("save-edit-{id}"), "Done")
                                                        .size(ButtonSize::Compact)
                                                        .style(ButtonStyle::Filled)
                                                        .on_click(cx.listener(|this, _, _window, cx| {
                                                            this.commit_active_inline_edit(cx);
                                                        })),
                                                ),
                                        )
                                        .into_any_element()
                                } else {
                                    Self::render_code_lines(
                                        &change.result_lines,
                                        r_start,
                                        max_rows,
                                        result_tint,
                                        Color::Default,
                                        cx,
                                    )
                                }
                            } else {
                                let status_badge = if change.manually_edited {
                                    ("Edited", Color::Accent)
                                } else if is_resolved {
                                    ("Resolved", Color::Success)
                                } else if is_conflict {
                                    ("Conflict", Color::Error)
                                } else {
                                    ("Change", Color::Accent)
                                };

                                v_flex()
                                    .w_full()
                                    .min_w_0()
                                    .child(
                                        // Mini header bar inside Result block for quick Both / Edit / Undo
                                        h_flex()
                                            .w_full()
                                            .items_center()
                                            .justify_between()
                                            .px_2()
                                            .py_0p5()
                                            .bg(band_bg)
                                            .border_b_1()
                                            .border_color(border_col)
                                            .child(
                                                Label::new(status_badge.0)
                                                    .size(LabelSize::XSmall)
                                                    .weight(FontWeight::SEMIBOLD)
                                                    .color(status_badge.1),
                                            )
                                            .child(
                                                h_flex()
                                                    .items_center()
                                                    .gap_1()
                                                    .when(is_conflict && !is_resolved, |this| {
                                                        this.child(
                                                            Button::new(format!("accept-both-{id}"), "Both")
                                                                .size(ButtonSize::Compact)
                                                                .style(ButtonStyle::Subtle)
                                                                .label_size(LabelSize::XSmall)
                                                                .tooltip(Tooltip::text("Keep both Left and Right changes"))
                                                                .on_click(cx.listener(move |this, _, _window, cx| {
                                                                    this.accept_both_hunk(id, cx);
                                                                })),
                                                        )
                                                    })
                                                    .child(
                                                        Button::new(format!("edit-hunk-{id}"), "Edit")
                                                            .size(ButtonSize::Compact)
                                                            .style(ButtonStyle::Subtle)
                                                            .label_size(LabelSize::XSmall)
                                                            .tooltip(Tooltip::text("Edit merged result directly"))
                                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                                this.start_inline_edit(id, window, cx);
                                                            })),
                                                    )
                                                    .when(is_resolved && change.kind != MergeChangeKind::BothSame, |this| {
                                                        this.child(
                                                            IconButton::new(format!("reset-hunk-{id}"), IconName::Undo)
                                                                .icon_size(IconSize::XSmall)
                                                                .tooltip(Tooltip::text("Reset this hunk"))
                                                                .on_click(cx.listener(move |this, _, _window, cx| {
                                                                    this.reset_hunk(id, cx);
                                                                })),
                                                        )
                                                    }),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .id(ElementId::Name(format!("result-hunk-body-{id}").into()))
                                            .w_full()
                                            .cursor_text()
                                            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                                                this.active_change_id = Some(id);
                                                if event.click_count() >= 2 {
                                                    this.start_inline_edit(id, window, cx);
                                                } else {
                                                    cx.notify();
                                                }
                                            }))
                                            .child(Self::render_code_lines(
                                                &change.result_lines,
                                                r_start,
                                                max_rows,
                                                result_tint,
                                                Color::Default,
                                                cx,
                                            )),
                                    )
                                    .into_any_element()
                            };

                            let left_gutter_h = (change.left_lines.len() as f32) * 20.0;
                            let center_gutter_h = 22.0 + (change.result_lines.len() as f32) * 20.0;
                            let right_gutter_h = (change.right_lines.len() as f32) * 20.0;
                            let gutter_bg_base = cx.theme().colors().editor_gutter_background;

                            rows_container = rows_container.child(
                                h_flex()
                                    .id(ElementId::Name(format!("merge-change-row-{id}").into()))
                                    .w_full()
                                    .items_stretch()
                                    .border_y_1()
                                    .border_color(border_col)
                                    // Left column
                                    .child(
                                        div().flex_1().min_w_0().child(Self::render_code_lines(
                                            &change.left_lines,
                                            change.left_start,
                                            max_rows,
                                            left_tint,
                                            Color::Default,
                                            cx,
                                        )),
                                    )
                                    // Left action gutter (» / ×) with smooth JetBrains Bezier connector ribbon
                                    .child(
                                        v_flex()
                                            .relative()
                                            .w(px(46.))
                                            .flex_none()
                                            .items_center()
                                            .pt_1()
                                            .gap_1()
                                            .bg(gutter_bg_base)
                                            .border_x_1()
                                            .border_color(border_col)
                                            .overflow_hidden()
                                            .child(render_merge_bezier_connector(
                                                left_gutter_h,
                                                center_gutter_h,
                                                band_bg,
                                                border_col,
                                            ))
                                            .when(show_left_accept, |this| {
                                                this.child(
                                                    Button::new(format!("accept-left-{id}"), "»")
                                                        .size(ButtonSize::Compact)
                                                        .style(ButtonStyle::Tinted(TintColor::Accent))
                                                        .tooltip(Tooltip::text("Accept Left (apply to Result)"))
                                                        .on_click(cx.listener(move |this, _, _window, cx| {
                                                            this.accept_left_hunk(id, false, cx);
                                                        })),
                                                )
                                                .child(
                                                    Button::new(format!("ignore-left-{id}"), "×")
                                                        .size(ButtonSize::Compact)
                                                        .style(ButtonStyle::Subtle)
                                                        .tooltip(Tooltip::text("Ignore Left changes"))
                                                        .on_click(cx.listener(move |this, _, _window, cx| {
                                                            this.ignore_left_hunk(id, cx);
                                                        })),
                                                )
                                            })
                                            .when(show_left_append, |this| {
                                                this.child(
                                                    Button::new(format!("append-left-{id}"), "+»")
                                                        .size(ButtonSize::Compact)
                                                        .style(ButtonStyle::Subtle)
                                                        .tooltip(Tooltip::text("Also append Left changes to Result"))
                                                        .on_click(cx.listener(move |this, _, _window, cx| {
                                                            this.accept_left_hunk(id, true, cx);
                                                        })),
                                                )
                                            }),
                                    )
                                    // Center Result column
                                    .child(div().flex_1().min_w_0().child(center_cell))
                                    // Right action gutter (« / ×) with smooth JetBrains Bezier connector ribbon
                                    .child(
                                        v_flex()
                                            .relative()
                                            .w(px(46.))
                                            .flex_none()
                                            .items_center()
                                            .pt_1()
                                            .gap_1()
                                            .bg(gutter_bg_base)
                                            .border_x_1()
                                            .border_color(border_col)
                                            .overflow_hidden()
                                            .child(render_merge_bezier_connector(
                                                center_gutter_h,
                                                right_gutter_h,
                                                band_bg,
                                                border_col,
                                            ))
                                            .when(show_right_accept, |this| {
                                                this.child(
                                                    Button::new(format!("accept-right-{id}"), "«")
                                                        .size(ButtonSize::Compact)
                                                        .style(ButtonStyle::Tinted(TintColor::Accent))
                                                        .tooltip(Tooltip::text("Accept Right (apply to Result)"))
                                                        .on_click(cx.listener(move |this, _, _window, cx| {
                                                            this.accept_right_hunk(id, false, cx);
                                                        })),
                                                )
                                                .child(
                                                    Button::new(format!("ignore-right-{id}"), "×")
                                                        .size(ButtonSize::Compact)
                                                        .style(ButtonStyle::Subtle)
                                                        .tooltip(Tooltip::text("Ignore Right changes"))
                                                        .on_click(cx.listener(move |this, _, _window, cx| {
                                                            this.ignore_right_hunk(id, cx);
                                                        })),
                                                )
                                            })
                                            .when(show_right_append, |this| {
                                                this.child(
                                                    Button::new(format!("append-right-{id}"), "«+")
                                                        .size(ButtonSize::Compact)
                                                        .style(ButtonStyle::Subtle)
                                                        .tooltip(Tooltip::text("Also append Right changes to Result"))
                                                        .on_click(cx.listener(move |this, _, _window, cx| {
                                                            this.accept_right_hunk(id, true, cx);
                                                        })),
                                                )
                                            }),
                                    )
                                    // Right column
                                    .child(
                                        div().flex_1().min_w_0().child(Self::render_code_lines(
                                            &change.right_lines,
                                            change.right_start,
                                            max_rows,
                                            right_tint,
                                            Color::Default,
                                            cx,
                                        )),
                                    ),
                            );
                        }
                    }
                }

                rows_container.into_any_element()
            })
            // Optional Warning / Error banner before footer
            .when(self.confirm_unresolved_apply, |this| {
                this.child(
                    h_flex()
                        .w_full()
                        .items_center()
                        .justify_between()
                        .px_3()
                        .py_1p5()
                        .bg(rgba(0xf59e0b22))
                        .border_t_1()
                        .border_color(rgb(0xf59e0b))
                        .child(
                            h_flex()
                                .items_center()
                                .gap_2()
                                .child(Icon::new(IconName::Warning).size(IconSize::Small).color(Color::Warning))
                                .child(
                                    Label::new(format!(
                                        "{unresolved_conflicts} conflict{} still unresolved. Resolve remaining conflicts or apply as-is?",
                                        if unresolved_conflicts == 1 { "" } else { "s" }
                                    ))
                                    .size(LabelSize::Small)
                                    .color(Color::Warning),
                                ),
                        )
                        .child(
                            h_flex()
                                .items_center()
                                .gap_1p5()
                                .child(
                                    Button::new("goto-next-conflict-btn", "Next Unresolved")
                                        .size(ButtonSize::Compact)
                                        .style(ButtonStyle::Subtle)
                                        .on_click(cx.listener(|this, _, _window, cx| {
                                            this.confirm_unresolved_apply = false;
                                            this.jump_change(true, true, cx);
                                        })),
                                )
                                .child(
                                    Button::new("force-apply-changes-btn", "Apply Anyway")
                                        .size(ButtonSize::Compact)
                                        .style(ButtonStyle::Tinted(TintColor::Warning))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.apply_changes(true, window, cx);
                                        })),
                                ),
                        ),
                )
            })
            .when_some(self.status_error.clone(), |this, err| {
                this.child(
                    h_flex()
                        .w_full()
                        .items_center()
                        .gap_2()
                        .px_3()
                        .py_1p5()
                        .bg(rgba(0xef444422))
                        .border_t_1()
                        .border_color(rgb(0xef4444))
                        .child(Icon::new(IconName::Warning).size(IconSize::Small).color(Color::Error))
                        .child(Label::new(err).size(LabelSize::Small).color(Color::Error)),
                )
            })
            // 4. Bottom Action Bar (exact PhpStorm layout: Accept Left | Accept Right ... Cancel | Apply Changes)
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .px_3()
                    .py_2()
                    .bg(colors.surface_background)
                    .border_t_1()
                    .border_color(colors.border)
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(
                                Button::new(
                                    "merge-accept-left-all",
                                    format!("Accept Left ({left_badge})"),
                                )
                                .style(ButtonStyle::Outlined)
                                .disabled(self.loading || self.applying)
                                .tooltip(Tooltip::text(format!(
                                    "Use {left_label} for all changes and conflicts"
                                )))
                                .on_click(cx.listener(|this, _, _window, cx| {
                                    this.accept_all_left(cx);
                                })),
                            )
                            .child(
                                Button::new(
                                    "merge-accept-right-all",
                                    format!("Accept Right ({right_badge})"),
                                )
                                .style(ButtonStyle::Outlined)
                                .disabled(self.loading || self.applying)
                                .tooltip(Tooltip::text(format!(
                                    "Use {right_label} for all changes and conflicts"
                                )))
                                .on_click(cx.listener(|this, _, _window, cx| {
                                    this.accept_all_right(cx);
                                })),
                            ),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(
                                Button::new("merge-cancel-btn", "Cancel")
                                    .style(ButtonStyle::Outlined)
                                    .disabled(self.applying)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.close_window(window, cx);
                                    })),
                            )
                            .child(
                                Button::new(
                                    "merge-apply-changes-btn",
                                    if self.applying { "Applying…" } else { "Apply Changes" },
                                )
                                .style(ButtonStyle::Filled)
                                .disabled(self.loading || self.applying)
                                .tooltip(Tooltip::text("Save merged Result to disk and mark file resolved (⌘⏎)"))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.apply_changes(false, window, cx);
                                })),
                            ),
                    ),
            )
    }
}

/// Paints a smooth JetBrains-style cubic Bezier connector ribbon across a 3-way merge gutter,
/// smoothly bridging the left side's height to the right side's height behind the action buttons.
fn render_merge_bezier_connector(
    left_height: f32,
    right_height: f32,
    fill_color: gpui::Hsla,
    stroke_color: gpui::Hsla,
) -> gpui::AnyElement {
    gpui::canvas(
        |_, _, _| {},
        move |bounds, _, window, _| {
            let w = bounds.size.width;
            let h = bounds.size.height;
            if w <= px(0.) || h <= px(0.) {
                return;
            }
            let x0 = bounds.origin.x;
            let x1 = x0 + w;
            let y_top = bounds.origin.y;
            let ly1 = y_top + px(left_height.max(1.5)).min(h);
            let ry1 = y_top + px(right_height.max(1.5)).min(h);
            let cx_a = x0 + w * 0.45;
            let cx_b = x0 + w * 0.55;

            let mut fill = gpui::PathBuilder::fill();
            fill.move_to(gpui::point(x0, y_top));
            fill.line_to(gpui::point(x1, y_top));
            fill.line_to(gpui::point(x1, ry1));
            fill.cubic_bezier_to(
                gpui::point(x0, ly1),
                gpui::point(cx_b, ry1),
                gpui::point(cx_a, ly1),
            );
            fill.close();
            if let Ok(path) = fill.build() {
                window.paint_path(path, fill_color);
            }

            let mut bot_stroke = gpui::PathBuilder::stroke(px(1.));
            bot_stroke.move_to(gpui::point(x0, ly1));
            bot_stroke.cubic_bezier_to(
                gpui::point(x1, ry1),
                gpui::point(cx_a, ly1),
                gpui::point(cx_b, ry1),
            );
            if let Ok(path) = bot_stroke.build() {
                window.paint_path(path, stroke_color);
            }
        },
    )
    .absolute()
    .inset_0()
    .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn three_way_separates_non_conflicting_and_conflicting_hunks() {
        let base = "line1\nline2\nline3\nline4\nline5\n";
        let left = "line1-left\nline2\nline3-left\nline4\nline5\n";
        let right = "line1\nline2\nline3-right\nline4\nline5-right\n";

        let sections = build_three_way_sections(base, left, right);
        let changes: Vec<&MergeChange> = sections
            .iter()
            .filter_map(|s| match s {
                MergeSection::Change(c) => Some(c),
                _ => None,
            })
            .collect();

        assert_eq!(changes.len(), 3);
        assert_eq!(changes[0].kind, MergeChangeKind::LeftOnly);
        assert_eq!(changes[0].left_lines, vec!["line1-left"]);
        assert_eq!(changes[1].kind, MergeChangeKind::Conflict);
        assert_eq!(changes[1].left_lines, vec!["line3-left"]);
        assert_eq!(changes[1].right_lines, vec!["line3-right"]);
        assert_eq!(changes[2].kind, MergeChangeKind::RightOnly);
        assert_eq!(changes[2].right_lines, vec!["line5-right"]);
    }

    #[test]
    fn three_way_auto_resolves_identical_both_side_changes() {
        let base = "a\nb\nc\n";
        let left = "a\nB_NEW\nc\n";
        let right = "a\nB_NEW\nc\n";

        let sections = build_three_way_sections(base, left, right);
        let changes: Vec<&MergeChange> = sections
            .iter()
            .filter_map(|s| match s {
                MergeSection::Change(c) => Some(c),
                _ => None,
            })
            .collect();
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].kind, MergeChangeKind::BothSame);
        assert!(changes[0].is_resolved());
        assert_eq!(assemble_merged_text(&sections, true), "a\nB_NEW\nc\n");
    }

    #[test]
    fn three_way_detects_conflict_on_same_point_insertions() {
        let base = "header\nfooter\n";
        let left = "header\nfrom_left\nfooter\n";
        let right = "header\nfrom_right\nfooter\n";

        let sections = build_three_way_sections(base, left, right);
        let conflicts: Vec<&MergeChange> = sections
            .iter()
            .filter_map(|s| match s {
                MergeSection::Change(c) if c.is_conflict() => Some(c),
                _ => None,
            })
            .collect();
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].left_lines, vec!["from_left"]);
        assert_eq!(conflicts[0].right_lines, vec!["from_right"]);
    }

    #[test]
    fn parse_conflict_markers_reconstructs_three_sides() {
        let raw = "before\n<<<<<<< HEAD\nours1\n=======\ntheirs1\n>>>>>>> feature-x\nafter\n";
        let (base, left, right, ll, rl) = parse_conflict_markers(raw);
        assert_eq!(base, "before\nafter\n");
        assert_eq!(left, "before\nours1\nafter\n");
        assert_eq!(right, "before\ntheirs1\nafter\n");
        assert_eq!(ll.as_deref(), Some("HEAD"));
        assert_eq!(rl.as_deref(), Some("feature-x"));
    }

    #[test]
    fn parses_merge_msg_local_vs_remote_sources() {
        assert_eq!(
            parse_merge_msg_source(
                "Merge branch 'Branch_5_0' of git.newsystems.pl:lexusblack/newsystems into Branch_5_0",
                "origin",
            ),
            Some(("origin/Branch_5_0".to_string(), true))
        );
        assert_eq!(
            parse_merge_msg_source(
                "Merge remote-tracking branch 'origin/Branch_5_0' into Branch_5_0",
                "origin",
            ),
            Some(("origin/Branch_5_0".to_string(), true))
        );
        assert_eq!(
            parse_merge_msg_source("Merge branch 'feature-x' into Branch_5_0", "origin"),
            Some(("feature-x".to_string(), false))
        );
    }
}
