//! PhpStorm-style bottom Git Log tool window:
//! 3-pane layout with Branches/Tags tree (left), Commit Log table with graph rail (center),
//! and Changed Files hierarchical tree + Commit Details (right).
//! Double-clicking any file in the Changed Files tree opens a focused single-file
//! `Repository Diff: <filename>` side-by-side split diff tab in the main editor pane.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use editor::{Editor, EditorEvent};
use gpui::{
    Action, Anchor, App, AppContext as _, AsyncWindowContext, ClipboardItem, Context, DismissEvent,
    Entity, EventEmitter, FocusHandle, Focusable, IntoElement, KeyDownEvent, MouseButton,
    MouseDownEvent, Point, Render, ScrollHandle, Subscription, Task, UniformListScrollHandle,
    WeakEntity, Window, actions, anchored, deferred, uniform_list,
};
use notifications::status_toast::StatusToast;
use project::Project;
use project::git_store::{GitStoreEvent, Repository, RepositoryEvent};
use time::{OffsetDateTime, UtcOffset};
use ui::{
    Button, ButtonSize, ButtonStyle, Color, ContextMenu, ContextMenuEntry, Icon, IconButton,
    IconName, IconSize, Label, LabelSize, PopoverMenu, Tooltip, h_flex, prelude::*, v_flex,
};
use workspace::{
    OpenOptions, Workspace,
    dock::{DockPosition, Panel, PanelEvent},
};

use crate::commit_view::CommitView;
use crate::git_log_modals::{
    GitLogPromptModal, GitPromptKind, GitResetModal, build_commit_browser_url,
};

actions!(git_log_panel, [ToggleGitLogPanel, RefreshGitLog]);

#[derive(Clone, Debug, PartialEq, Eq)]
enum BranchFilter {
    All,
    Head,
    Ref(String),
}

impl BranchFilter {
    fn chip_label(&self, current_branch: Option<&str>) -> String {
        match self {
            BranchFilter::All => "Branch".to_string(),
            BranchFilter::Head => match current_branch {
                Some(b) if !b.is_empty() => format!("Branch: {b}"),
                _ => "Branch: HEAD".to_string(),
            },
            BranchFilter::Ref(name) => format!("Branch: {name}"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GitLogTab {
    Log,
    Console,
    Worktrees,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DateFilter {
    All,
    Last24Hours,
    Last7Days,
    Last30Days,
    Last90Days,
    LastYear,
}

impl DateFilter {
    const ALL_OPTIONS: [DateFilter; 6] = [
        DateFilter::All,
        DateFilter::Last24Hours,
        DateFilter::Last7Days,
        DateFilter::Last30Days,
        DateFilter::Last90Days,
        DateFilter::LastYear,
    ];

    fn label(&self) -> &'static str {
        match self {
            Self::All => "All Time",
            Self::Last24Hours => "Last 24 hours",
            Self::Last7Days => "Last 7 days",
            Self::Last30Days => "Last 30 days",
            Self::Last90Days => "Last 90 days",
            Self::LastYear => "Last year",
        }
    }

    fn git_since_arg(&self) -> Option<&'static str> {
        match self {
            Self::All => None,
            Self::Last24Hours => Some("24 hours ago"),
            Self::Last7Days => Some("7 days ago"),
            Self::Last30Days => Some("30 days ago"),
            Self::Last90Days => Some("90 days ago"),
            Self::LastYear => Some("1 year ago"),
        }
    }

    fn cutoff_timestamp(&self, now_ts: i64) -> Option<i64> {
        let secs = match self {
            Self::All => return None,
            Self::Last24Hours => 86_400,
            Self::Last7Days => 7 * 86_400,
            Self::Last30Days => 30 * 86_400,
            Self::Last90Days => 90 * 86_400,
            Self::LastYear => 365 * 86_400,
        };
        Some(now_ts.saturating_sub(secs))
    }
}

#[derive(Clone, Debug)]
struct CommitQueryOptions {
    branch: BranchFilter,
    author: Option<String>,
    date: DateFilter,
    path: Option<String>,
    grep: Option<String>,
    use_regex: bool,
    match_case: bool,
}

#[derive(Clone, Debug)]
struct GitConsoleEntry {
    timestamp: String,
    command: String,
    output: String,
    is_error: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct WorktreeEntry {
    path: String,
    head: String,
    branch: Option<String>,
    is_bare: bool,
    is_main: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RefKind {
    Local,
    Remote,
    Tag,
}

#[derive(Clone, Debug)]
struct RefEntry {
    short_name: String,
    kind: RefKind,
    upstream: Option<String>,
    is_head: bool,
    ahead: usize,
    behind: usize,
}

#[derive(Clone, Debug, Default)]
struct RefsSnapshot {
    current_branch: Option<String>,
    local_branches: Vec<RefEntry>,
    remote_branches: Vec<RefEntry>,
    tags: Vec<RefEntry>,
}

#[derive(Clone, Debug)]
struct CommitLogEntry {
    sha: String,
    short_sha: String,
    parents: Vec<String>,
    author_name: String,
    timestamp: i64,
    decorations: Vec<CommitDecoration>,
    subject: String,
    lane: usize,
    color_ix: usize,
}

#[derive(Clone, Debug)]
struct CommitDecoration {
    label: String,
    kind: DecorationKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DecorationKind {
    Head,
    LocalBranch,
    RemoteBranch,
    Tag,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChangedFileStatus {
    Added,
    Modified,
    Deleted,
    Renamed,
    Copied,
}

impl ChangedFileStatus {
    fn from_git_code(code: &str) -> Self {
        match code.chars().next().unwrap_or('M') {
            'A' => Self::Added,
            'D' => Self::Deleted,
            'R' => Self::Renamed,
            'C' => Self::Copied,
            _ => Self::Modified,
        }
    }

    fn badge(&self) -> &'static str {
        match self {
            Self::Added => "A",
            Self::Modified => "M",
            Self::Deleted => "D",
            Self::Renamed => "R",
            Self::Copied => "C",
        }
    }

    fn color(&self) -> Color {
        match self {
            Self::Added => Color::Created,
            Self::Modified | Self::Renamed | Self::Copied => Color::Modified,
            Self::Deleted => Color::Deleted,
        }
    }
}

#[derive(Clone, Debug)]
struct ChangedFile {
    path: String,
    status: ChangedFileStatus,
}

#[derive(Clone, Debug)]
struct CommitDetailSnapshot {
    sha: String,
    short_sha: String,
    author_name: String,
    author_email: String,
    timestamp: i64,
    full_message: String,
    branches: Vec<String>,
    files: Vec<ChangedFile>,
}

/// Flattened row for the hierarchical Changed Files tree (with PhpStorm-style
/// single-child directory compaction, e.g. `backend/views`).
#[derive(Clone, Debug)]
enum FileTreeRow {
    Dir {
        key: String,
        label: String,
        depth: usize,
        file_count: usize,
        expanded: bool,
    },
    File {
        path: String,
        name: String,
        depth: usize,
        status: ChangedFileStatus,
    },
}

/// Flattened row for the left Branches & Tags tree.
#[derive(Clone, Debug)]
enum BranchTreeRow {
    Special {
        label: String,
        filter: BranchFilter,
        icon: IconName,
    },
    SectionHeader {
        key: String,
        label: String,
        expanded: bool,
        count: usize,
    },
    Folder {
        key: String,
        label: String,
        depth: usize,
        expanded: bool,
    },
    Branch {
        entry: RefEntry,
        display_name: String,
        depth: usize,
        is_tag: bool,
    },
}

pub struct GitLogPanel {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    focus_handle: FocusHandle,
    active_repository: Option<Entity<Repository>>,
    repo_root: Option<PathBuf>,

    // Search editors
    branch_search_editor: Entity<Editor>,
    commit_search_editor: Entity<Editor>,
    path_filter_editor: Entity<Editor>,

    // Active header tab (Log | Console | Worktrees)
    active_tab: GitLogTab,

    // Search & filter state
    use_regex: bool,
    match_case: bool,
    selected_author: Option<String>,
    available_authors: Vec<String>,
    selected_date: DateFilter,
    selected_path: Option<String>,
    show_path_input: bool,
    top_level_paths: Vec<String>,
    grep_in_git_history: bool,

    // Console & Worktrees tab state
    console_entries: Vec<GitConsoleEntry>,
    console_scroll_handle: ScrollHandle,
    worktrees: Vec<WorktreeEntry>,
    loading_worktrees: bool,
    worktrees_scroll_handle: ScrollHandle,

    // Left pane: branches & tags
    refs: RefsSnapshot,
    selected_filter: BranchFilter,
    collapsed_sections: HashSet<String>,
    collapsed_branch_folders: HashSet<String>,
    branch_scroll_handle: ScrollHandle,

    // Middle pane: commits
    commits: Vec<CommitLogEntry>,
    filtered_commit_indices: Vec<usize>,
    selected_sha: Option<String>,
    loading_commits: bool,
    commits_scroll_handle: UniformListScrollHandle,

    // Right pane: changed files tree + commit details
    commit_detail: Option<CommitDetailSnapshot>,
    loading_detail: bool,
    collapsed_file_dirs: HashSet<String>,
    selected_file_path: Option<String>,
    files_scroll_handle: ScrollHandle,
    detail_scroll_handle: ScrollHandle,

    // Context menu (commit row or changed file row)
    context_menu: Option<(Entity<ContextMenu>, Point<Pixels>, Subscription)>,

    // Async tasks & subscriptions
    _load_refs_task: Option<Task<()>>,
    _load_commits_task: Option<Task<()>>,
    _load_detail_task: Option<Task<()>>,
    _load_worktrees_task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<PanelEvent> for GitLogPanel {}

impl Focusable for GitLogPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Panel for GitLogPanel {
    fn persistent_name() -> &'static str {
        "Git Log"
    }

    fn panel_key() -> &'static str {
        "GitLogPanel"
    }

    fn position(&self, _: &Window, _: &App) -> DockPosition {
        DockPosition::Bottom
    }

    fn position_is_valid(&self, position: DockPosition) -> bool {
        matches!(
            position,
            DockPosition::Bottom | DockPosition::Left | DockPosition::Right
        )
    }

    fn set_position(&mut self, _: DockPosition, _: &mut Window, _: &mut Context<Self>) {}

    fn default_size(&self, _: &Window, _: &App) -> Pixels {
        px(320.)
    }

    fn icon(&self, _: &Window, _: &App) -> Option<IconName> {
        Some(IconName::GitBranch)
    }

    fn icon_tooltip(&self, _: &Window, _: &App) -> Option<&'static str> {
        Some("Git Log")
    }

    fn toggle_action(&self) -> Box<dyn Action> {
        Box::new(ToggleGitLogPanel)
    }

    fn activation_priority(&self) -> u32 {
        90
    }

    fn starts_open(&self, _window: &Window, _cx: &App) -> bool {
        false
    }
}

impl GitLogPanel {
    pub fn register(workspace: &mut Workspace) {
        workspace.register_action(|workspace, _: &ToggleGitLogPanel, window, cx| {
            workspace.toggle_panel_focus::<GitLogPanel>(window, cx);
        });
    }

    pub async fn load(
        workspace: WeakEntity<Workspace>,
        mut cx: AsyncWindowContext,
    ) -> anyhow::Result<Entity<Self>> {
        workspace.update_in(&mut cx, |workspace, window, cx| {
            let project = workspace.project().clone();
            let workspace_weak = workspace.weak_handle();
            cx.new(|cx| Self::new(workspace_weak, project, window, cx))
        })
    }

    fn new(
        workspace: WeakEntity<Workspace>,
        project: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();

        let branch_search_editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("Branch or tag", window, cx);
            editor
        });
        let commit_search_editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("Text or hash", window, cx);
            editor
        });
        let path_filter_editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("Filter by file or folder path (Enter to apply)…", window, cx);
            editor
        });

        let mut subscriptions = Vec::new();
        subscriptions.push(cx.subscribe(
            &branch_search_editor,
            |this, _, event: &EditorEvent, cx| {
                if matches!(event, EditorEvent::BufferEdited) {
                    cx.notify();
                }
                let _ = this;
            },
        ));
        subscriptions.push(cx.subscribe(
            &commit_search_editor,
            |this, _, event: &EditorEvent, cx| {
                if matches!(event, EditorEvent::BufferEdited) {
                    let empty = this.commit_search_editor.read(cx).text(cx).trim().is_empty();
                    if empty && this.grep_in_git_history {
                        this.grep_in_git_history = false;
                        this.load_commits(cx);
                    } else {
                        this.rebuild_commit_filter(cx);
                        cx.notify();
                    }
                }
            },
        ));
        subscriptions.push(cx.subscribe(
            &path_filter_editor,
            |this, _, event: &EditorEvent, cx| {
                if matches!(event, EditorEvent::BufferEdited) {
                    let txt = this.path_filter_editor.read(cx).text(cx).trim().to_string();
                    if txt.is_empty() && this.selected_path.is_some() {
                        this.selected_path = None;
                        this.load_commits(cx);
                    }
                }
            },
        ));

        let git_store = project.read(cx).git_store().clone();
        subscriptions.push(cx.subscribe(
            &git_store,
            |this, _git_store, event: &GitStoreEvent, cx| match event {
                GitStoreEvent::ActiveRepositoryChanged(_)
                | GitStoreEvent::RepositoryAdded
                | GitStoreEvent::RepositoryRemoved(_) => {
                    this.sync_active_repository(cx);
                    this.refresh_all(cx);
                }
                GitStoreEvent::RepositoryUpdated(_, repo_event, is_active) => {
                    if *is_active
                        && matches!(
                            repo_event,
                            RepositoryEvent::HeadChanged
                                | RepositoryEvent::BranchListChanged
                                | RepositoryEvent::TagsChanged
                        )
                    {
                        this.refresh_all(cx);
                    }
                }
                _ => {}
            },
        ));

        subscriptions.push(cx.subscribe(
            &project,
            |this, _project, event: &project::Event, cx| {
                if matches!(
                    event,
                    project::Event::WorktreeAdded(_) | project::Event::WorktreeRemoved(_)
                ) {
                    this.sync_active_repository(cx);
                    this.refresh_all(cx);
                }
            },
        ));

        let mut collapsed_sections = HashSet::new();
        // Remote & Tags start collapsed like PhpStorm Screenshot 1, Local starts expanded.
        collapsed_sections.insert("remote".to_string());
        collapsed_sections.insert("tags".to_string());

        let mut panel = Self {
            workspace,
            project,
            focus_handle,
            active_repository: None,
            repo_root: None,
            branch_search_editor,
            commit_search_editor,
            path_filter_editor,
            active_tab: GitLogTab::Log,
            use_regex: false,
            match_case: false,
            selected_author: None,
            available_authors: Vec::new(),
            selected_date: DateFilter::All,
            selected_path: None,
            show_path_input: false,
            top_level_paths: Vec::new(),
            grep_in_git_history: false,
            console_entries: Vec::new(),
            console_scroll_handle: ScrollHandle::new(),
            worktrees: Vec::new(),
            loading_worktrees: false,
            worktrees_scroll_handle: ScrollHandle::new(),
            refs: RefsSnapshot::default(),
            selected_filter: BranchFilter::Head,
            collapsed_sections,
            collapsed_branch_folders: HashSet::new(),
            branch_scroll_handle: ScrollHandle::new(),
            commits: Vec::new(),
            filtered_commit_indices: Vec::new(),
            selected_sha: None,
            loading_commits: false,
            commits_scroll_handle: UniformListScrollHandle::new(),
            commit_detail: None,
            loading_detail: false,
            collapsed_file_dirs: HashSet::new(),
            selected_file_path: None,
            files_scroll_handle: ScrollHandle::new(),
            detail_scroll_handle: ScrollHandle::new(),
            context_menu: None,
            _load_refs_task: None,
            _load_commits_task: None,
            _load_detail_task: None,
            _load_worktrees_task: None,
            _subscriptions: subscriptions,
        };

        panel.sync_active_repository(cx);
        panel.refresh_all(cx);
        panel
    }

    fn sync_active_repository(&mut self, cx: &mut Context<Self>) {
        let project = self.project.read(cx);
        let active_repo = project
            .active_repository(cx)
            .or_else(|| project.repositories(cx).values().next().cloned());
        let repo_root = active_repo
            .as_ref()
            .map(|r| r.read(cx).work_directory_abs_path.to_path_buf())
            .or_else(|| {
                project
                    .visible_worktrees(cx)
                    .map(|w| w.read(cx).abs_path().to_path_buf())
                    .find(|p| p.join(".git").exists())
            });
        self.active_repository = active_repo;
        self.top_level_paths = repo_root
            .as_deref()
            .map(list_top_level_paths)
            .unwrap_or_default();
        self.repo_root = repo_root;
    }

    fn refresh_all(&mut self, cx: &mut Context<Self>) {
        self.load_refs(cx);
        self.load_commits(cx);
        self.load_worktrees(cx);
    }

    fn log_console(&mut self, command: String, output: String, is_error: bool) {
        let now_offset = UtcOffset::current_local_offset().unwrap_or(UtcOffset::UTC);
        let now = OffsetDateTime::now_utc().to_offset(now_offset);
        let timestamp = format!("{:02}:{:02}:{:02}", now.hour(), now.minute(), now.second());
        self.console_entries.push(GitConsoleEntry {
            timestamp,
            command,
            output,
            is_error,
        });
        if self.console_entries.len() > 200 {
            let drain = self.console_entries.len() - 200;
            self.console_entries.drain(..drain);
        }
    }

    fn load_worktrees(&mut self, cx: &mut Context<Self>) {
        let Some(root) = self.repo_root.clone() else {
            self.worktrees.clear();
            self.loading_worktrees = false;
            return;
        };
        self.loading_worktrees = true;
        let bg = cx.background_spawn(async move {
            let worktrees = fetch_worktrees(&root);
            let authors = fetch_repo_authors(&root);
            (worktrees, authors)
        });
        self._load_worktrees_task = Some(cx.spawn(async move |this, cx| {
            let (worktrees, authors) = bg.await;
            this.update(cx, |this, cx| {
                this.loading_worktrees = false;
                this.worktrees = worktrees;
                if !authors.is_empty() {
                    this.available_authors = authors;
                }
                cx.notify();
            })
            .ok();
        }));
    }

    fn load_refs(&mut self, cx: &mut Context<Self>) {
        let Some(root) = self.repo_root.clone() else {
            self.refs = RefsSnapshot::default();
            cx.notify();
            return;
        };

        let bg = cx.background_spawn(async move { fetch_refs(&root) });
        self._load_refs_task = Some(cx.spawn(async move |this, cx| {
            let snapshot = bg.await;
            this.update(cx, |this, cx| {
                this.refs = snapshot;
                cx.notify();
            })
            .ok();
        }));
    }

    fn load_commits(&mut self, cx: &mut Context<Self>) {
        let Some(root) = self.repo_root.clone() else {
            self.commits.clear();
            self.filtered_commit_indices.clear();
            self.selected_sha = None;
            self.commit_detail = None;
            self.loading_commits = false;
            cx.notify();
            return;
        };

        self.loading_commits = true;
        cx.notify();

        let search_text = self.commit_search_editor.read(cx).text(cx).trim().to_string();
        let query = CommitQueryOptions {
            branch: self.selected_filter.clone(),
            author: self.selected_author.clone(),
            date: self.selected_date,
            path: self.selected_path.clone(),
            grep: if self.grep_in_git_history && !search_text.is_empty() {
                Some(search_text)
            } else {
                None
            },
            use_regex: self.use_regex,
            match_case: self.match_case,
        };
        let limit = if query.author.is_some()
            || query.date != DateFilter::All
            || query.path.is_some()
            || query.grep.is_some()
        {
            800
        } else {
            300
        };
        let bg = cx.background_spawn(async move { fetch_commits(&root, &query, limit) });
        self._load_commits_task = Some(cx.spawn(async move |this, cx| {
            let (commits, cmd_summary) = bg.await;
            this.update(cx, |this, cx| {
                this.loading_commits = false;
                // Merge newly discovered authors into available_authors if needed
                if this.available_authors.is_empty() {
                    let mut seen = HashSet::new();
                    for c in &commits {
                        if seen.insert(c.author_name.clone()) {
                            this.available_authors.push(c.author_name.clone());
                        }
                    }
                    this.available_authors.sort();
                }
                this.log_console(
                    cmd_summary,
                    format!("Loaded {} commit(s)", commits.len()),
                    false,
                );
                this.commits = commits;
                this.rebuild_commit_filter(cx);

                // Keep selection if still present, otherwise select first commit automatically.
                let still_present = this.selected_sha.as_ref().is_some_and(|sha| {
                    this.filtered_commit_indices
                        .iter()
                        .any(|&ix| this.commits[ix].sha == *sha)
                });
                if !still_present {
                    let first_sha = this
                        .filtered_commit_indices
                        .first()
                        .map(|&ix| this.commits[ix].sha.clone());
                    this.select_commit(first_sha, cx);
                } else if let Some(sha) = this.selected_sha.clone() {
                    this.load_commit_detail(sha, cx);
                }
                cx.notify();
            })
            .ok();
        }));
    }

    fn rebuild_commit_filter(&mut self, cx: &App) {
        let query = self.commit_search_editor.read(cx).text(cx).trim().to_string();
        let now_ts = OffsetDateTime::now_utc().unix_timestamp();
        let cutoff = self.selected_date.cutoff_timestamp(now_ts);
        let author_filter = self.selected_author.as_deref();
        let use_regex = self.use_regex;
        let match_case = self.match_case;

        self.filtered_commit_indices = self
            .commits
            .iter()
            .enumerate()
            .filter(|(_, c)| {
                if let Some(min_ts) = cutoff {
                    if c.timestamp < min_ts {
                        return false;
                    }
                }
                if let Some(author) = author_filter {
                    if !c.author_name.eq_ignore_ascii_case(author)
                        && !c.author_name.to_lowercase().contains(&author.to_lowercase())
                    {
                        return false;
                    }
                }
                matches_commit_query(c, &query, use_regex, match_case)
            })
            .map(|(i, _)| i)
            .collect();
    }

    fn has_active_filters(&self, cx: &App) -> bool {
        !self.commit_search_editor.read(cx).text(cx).trim().is_empty()
            || self.selected_author.is_some()
            || self.selected_date != DateFilter::All
            || self.selected_path.is_some()
            || self.use_regex
            || self.match_case
    }

    fn clear_all_filters(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.commit_search_editor
            .update(cx, |ed, cx| ed.set_text("", window, cx));
        self.path_filter_editor
            .update(cx, |ed, cx| ed.set_text("", window, cx));
        let need_reload = self.selected_author.is_some()
            || self.selected_date != DateFilter::All
            || self.selected_path.is_some()
            || self.grep_in_git_history;
        self.selected_author = None;
        self.selected_date = DateFilter::All;
        self.selected_path = None;
        self.show_path_input = false;
        self.use_regex = false;
        self.match_case = false;
        self.grep_in_git_history = false;
        if need_reload {
            self.load_commits(cx);
        } else {
            self.rebuild_commit_filter(cx);
            cx.notify();
        }
    }

    fn apply_path_filter_from_editor(&mut self, cx: &mut Context<Self>) {
        let path = self.path_filter_editor.read(cx).text(cx).trim().to_string();
        let next = if path.is_empty() { None } else { Some(path) };
        if self.selected_path != next {
            self.selected_path = next;
            self.load_commits(cx);
        } else {
            cx.notify();
        }
    }

    fn run_full_history_search(&mut self, cx: &mut Context<Self>) {
        let has_query = !self.commit_search_editor.read(cx).text(cx).trim().is_empty();
        self.grep_in_git_history = has_query;
        self.load_commits(cx);
    }

    fn select_branch_filter(&mut self, filter: BranchFilter, cx: &mut Context<Self>) {
        if self.selected_filter == filter {
            return;
        }
        self.selected_filter = filter;
        self.selected_sha = None;
        self.commit_detail = None;
        self.selected_file_path = None;
        self.load_commits(cx);
    }

    fn select_commit(&mut self, sha: Option<String>, cx: &mut Context<Self>) {
        if self.selected_sha == sha && self.commit_detail.as_ref().map(|d| &d.sha) == sha.as_ref() {
            return;
        }
        self.selected_sha = sha.clone();
        self.selected_file_path = None;
        self.collapsed_file_dirs.clear();
        if let Some(sha) = sha {
            self.load_commit_detail(sha, cx);
        } else {
            self.commit_detail = None;
            self.loading_detail = false;
            cx.notify();
        }
    }

    fn load_commit_detail(&mut self, sha: String, cx: &mut Context<Self>) {
        let Some(root) = self.repo_root.clone() else {
            return;
        };
        self.loading_detail = true;
        cx.notify();

        let requested_sha = sha.clone();
        let bg = cx.background_spawn(async move { fetch_commit_detail(&root, &sha) });
        self._load_detail_task = Some(cx.spawn(async move |this, cx| {
            let detail = bg.await;
            this.update(cx, |this, cx| {
                if this.selected_sha.as_deref() == Some(requested_sha.as_str()) {
                    this.loading_detail = false;
                    this.commit_detail = detail;
                    cx.notify();
                }
            })
            .ok();
        }));
    }

    pub(crate) fn reload_all(&mut self, cx: &mut Context<Self>) {
        self.sync_active_repository(cx);
        self.refresh_all(cx);
    }

    fn show_toast(&self, message: impl Into<String>, is_error: bool, cx: &mut Context<Self>) {
        let msg = message.into();
        if let Some(ws) = self.workspace.upgrade() {
            ws.update(cx, |workspace, cx| {
                let toast = StatusToast::new(msg, cx, |toast, _| {
                    toast.icon(
                        Icon::new(if is_error { IconName::Warning } else { IconName::Check })
                            .size(IconSize::Small)
                            .color(if is_error { Color::Error } else { Color::Success }),
                    )
                });
                workspace.toggle_status_toast(toast, cx);
            });
        }
    }

    fn run_git_log_chain(
        &mut self,
        steps: Vec<Vec<String>>,
        success_msg: String,
        action_label: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(root) = self.repo_root.clone() else {
            return;
        };
        let repo = self.active_repository.clone();
        let workspace = self.workspace.clone();

        cx.spawn_in(window, async move |this, cx| {
            let outcome: Result<(), String> = cx
                .background_executor()
                .spawn(async move {
                    for args in steps {
                        let out = Command::new("git")
                            .current_dir(&root)
                            .args(&args)
                            .output()
                            .map_err(|e| format!("{action_label} failed: {e}"))?;
                        if !out.status.success() {
                            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
                            let combined = match (stderr.is_empty(), stdout.is_empty()) {
                                (false, false) => format!("{stdout}\n{stderr}"),
                                (false, true) => stderr,
                                (true, false) => stdout,
                                (true, true) => format!("{action_label} failed"),
                            };
                            return Err(combined);
                        }
                    }
                    Ok(())
                })
                .await;

            this.update_in(cx, |this, window, cx| {
                if let Some(repo) = repo.clone() {
                    repo.update(cx, |repo, cx| repo.refresh(cx));
                }
                match outcome {
                    Ok(()) => {
                        this.refresh_all(cx);
                        this.show_toast(success_msg, false, cx);
                    }
                    Err(combined) => {
                        if let Some(conflict) =
                            crate::worktree_conflict_modal::parse_worktree_in_use_error(&combined)
                        {
                            if let Some(main_dir) = this.repo_root.clone() {
                                let panel_weak = cx.entity().downgrade();
                                crate::worktree_conflict_modal::WorktreeBranchConflictModal::open(
                                    workspace,
                                    repo,
                                    main_dir,
                                    conflict,
                                    Some(Box::new(move |_window, cx| {
                                        if let Some(p) = panel_weak.upgrade() {
                                            p.update(cx, |p, cx| p.refresh_all(cx));
                                        }
                                    })),
                                    window,
                                    cx,
                                );
                                return;
                            }
                        }
                        let kind = crate::update_project_dialog::detect_pull_error_kind(&combined);
                        if kind == crate::update_project_dialog::PullErrorKind::Conflicts {
                            this.refresh_all(cx);
                            this.show_toast(
                                format!(
                                    "{action_label} hit conflicts — resolve in Conflicts dialog"
                                ),
                                true,
                                cx,
                            );
                            crate::conflicts_dialog::ConflictsDialog::open(
                                workspace,
                                repo,
                                this.repo_root.clone(),
                                window,
                                cx,
                            );
                        } else if crate::update_project_dialog::is_divergent_branches_error(
                            &combined,
                        ) || kind
                            == crate::update_project_dialog::PullErrorKind::DirtyWorkingTree
                        {
                            this.refresh_all(cx);
                            crate::update_project_dialog::UpdateProjectDialog::open_for_divergent(
                                workspace,
                                repo,
                                None,
                                Some(combined),
                                window,
                                cx,
                            );
                        } else {
                            this.refresh_all(cx);
                            this.show_toast(format!("{action_label} failed: {combined}"), true, cx);
                        }
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    fn compare_branch_with_current(
        &mut self,
        target_ref: String,
        current_branch: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(root) = self.repo_root.clone() else {
            return;
        };
        let workspace = self.workspace.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let only_in_target = Command::new("git")
                        .current_dir(&root)
                        .args([
                            "log",
                            "--oneline",
                            &format!("{current_branch}..{target_ref}"),
                        ])
                        .output()
                        .ok()
                        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                        .unwrap_or_default();
                    let only_in_current = Command::new("git")
                        .current_dir(&root)
                        .args([
                            "log",
                            "--oneline",
                            &format!("{target_ref}..{current_branch}"),
                        ])
                        .output()
                        .ok()
                        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                        .unwrap_or_default();
                    let stat = Command::new("git")
                        .current_dir(&root)
                        .args(["diff", "--stat", &current_branch, &target_ref])
                        .output()
                        .ok()
                        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                        .unwrap_or_default();
                    let diff = Command::new("git")
                        .current_dir(&root)
                        .args(["diff", &current_branch, &target_ref])
                        .output()
                        .map_err(|e| format!("git diff failed: {e}"))?;
                    if !diff.status.success() {
                        let err = String::from_utf8_lossy(&diff.stderr).trim().to_string();
                        return Err(if err.is_empty() {
                            "git diff failed".to_string()
                        } else {
                            err
                        });
                    }
                    let diff_body = String::from_utf8_lossy(&diff.stdout);

                    let mut content = String::new();
                    content.push_str(&format!(
                        "# Compare '{target_ref}' with '{current_branch}'\n\n"
                    ));
                    content.push_str(&format!(
                        "## Commits in '{target_ref}' not in '{current_branch}':\n"
                    ));
                    if only_in_target.is_empty() {
                        content.push_str("(none)\n");
                    } else {
                        content.push_str(&only_in_target);
                        content.push('\n');
                    }
                    content.push_str(&format!(
                        "\n## Commits in '{current_branch}' not in '{target_ref}':\n"
                    ));
                    if only_in_current.is_empty() {
                        content.push_str("(none)\n");
                    } else {
                        content.push_str(&only_in_current);
                        content.push('\n');
                    }
                    if !stat.is_empty() {
                        content.push_str("\n## File Summary:\n");
                        content.push_str(&stat);
                        content.push('\n');
                    }
                    content.push_str("\n## Unified Diff:\n");
                    if diff_body.trim().is_empty() {
                        content.push_str("(no differences)\n");
                    } else {
                        content.push_str(&diff_body);
                    }

                    let dir = std::env::temp_dir().join("phpworkbench-git-compare");
                    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
                    let safe_cur = current_branch.replace(['/', '\\', ':', ' '], "_");
                    let safe_tgt = target_ref.replace(['/', '\\', ':', ' '], "_");
                    let path = dir.join(format!("{safe_cur}..{safe_tgt}.diff"));
                    std::fs::write(&path, content.as_bytes()).map_err(|e| e.to_string())?;
                    Ok::<PathBuf, String>(path)
                })
                .await;

            match result {
                Ok(path) => {
                    workspace
                        .update_in(cx, |workspace, window, cx| {
                            workspace
                                .open_abs_path(path, OpenOptions::default(), window, cx)
                                .detach();
                        })
                        .ok();
                }
                Err(err) => {
                    this.update(cx, |this, cx| {
                        this.show_toast(format!("Compare failed: {err}"), true, cx);
                    })
                    .ok();
                }
            }
        })
        .detach();
    }

    fn show_diff_with_working_tree(
        &mut self,
        target_ref: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(repo) = self.active_repository.clone().or_else(|| {
            let project = self.project.read(cx);
            project
                .active_repository(cx)
                .or_else(|| project.repositories(cx).values().next().cloned())
        }) else {
            return;
        };
        let workspace = self.workspace.clone();
        let project = self.project.clone();
        let window_handle = window.window_handle();
        cx.defer(move |cx| {
            window_handle
                .update(cx, |_, window, cx| {
                    workspace
                        .update(cx, |workspace, cx| {
                            crate::branch_diff::BranchDiff::deploy_branch_diff_with_base_ref(
                                workspace,
                                project,
                                repo,
                                target_ref.into(),
                                None,
                                window,
                                cx,
                            );
                        })
                        .ok();
                })
                .ok();
        });
    }

    fn run_git_log_action(
        &mut self,
        args: Vec<String>,
        success_msg: String,
        action_label: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(root) = self.repo_root.clone() else {
            return;
        };
        let repo = self.active_repository.clone();
        let workspace = self.workspace.clone();

        let cmd_str = format!("git {}", args.join(" "));
        cx.spawn_in(window, async move |this, cx| {
            let output = cx
                .background_executor()
                .spawn(async move {
                    Command::new("git")
                        .current_dir(&root)
                        .args(&args)
                        .output()
                })
                .await;

            this.update_in(cx, |this, window, cx| {
                if let Ok(out) = &output {
                    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
                    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                    let combined = match (stdout.is_empty(), stderr.is_empty()) {
                        (true, true) => "(ok)".to_string(),
                        (false, true) => stdout,
                        (true, false) => stderr,
                        (false, false) => format!("{stdout}\n{stderr}"),
                    };
                    this.log_console(cmd_str, combined, !out.status.success());
                } else if let Err(err) = &output {
                    this.log_console(cmd_str, err.to_string(), true);
                }
                if let Some(repo) = repo.clone() {
                    repo.update(cx, |repo, cx| repo.refresh(cx));
                }
                match output {
                    Ok(out) if out.status.success() => {
                        this.refresh_all(cx);
                        this.show_toast(success_msg, false, cx);
                    }
                    Ok(out) => {
                        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
                        let combined = match (stderr.is_empty(), stdout.is_empty()) {
                            (false, false) => format!("{stdout}\n{stderr}"),
                            (false, true) => stderr,
                            (true, false) => stdout,
                            (true, true) => format!("{action_label} failed"),
                        };
                        if let Some(conflict) =
                            crate::worktree_conflict_modal::parse_worktree_in_use_error(&combined)
                        {
                            if let Some(main_dir) = this.repo_root.clone() {
                                let panel_weak = cx.entity().downgrade();
                                crate::worktree_conflict_modal::WorktreeBranchConflictModal::open(
                                    workspace,
                                    repo,
                                    main_dir,
                                    conflict,
                                    Some(Box::new(move |_window, cx| {
                                        if let Some(p) = panel_weak.upgrade() {
                                            p.update(cx, |p, cx| p.refresh_all(cx));
                                        }
                                    })),
                                    window,
                                    cx,
                                );
                                return;
                            }
                        }
                        if crate::update_project_dialog::detect_pull_error_kind(&combined)
                            == crate::update_project_dialog::PullErrorKind::Conflicts
                        {
                            this.refresh_all(cx);
                            this.show_toast(
                                format!("{action_label} hit conflicts — resolve in Conflicts dialog"),
                                true,
                                cx,
                            );
                            crate::conflicts_dialog::ConflictsDialog::open(
                                workspace,
                                repo,
                                this.repo_root.clone(),
                                window,
                                cx,
                            );
                        } else {
                            this.show_toast(format!("{action_label} failed: {combined}"), true, cx);
                        }
                    }
                    Err(err) => {
                        this.show_toast(format!("{action_label} failed: {err}"), true, cx);
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    fn create_patch_file(
        &mut self,
        commit_sha: String,
        short_sha: String,
        file_path: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(root) = self.repo_root.clone() else {
            return;
        };
        let workspace = self.workspace.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let (patch_bytes, file_name) = if let Some(rel) = file_path {
                        let out = Command::new("git")
                            .current_dir(&root)
                            .args(["diff", &format!("{commit_sha}^"), &commit_sha, "--", &rel])
                            .output()
                            .map_err(|e| e.to_string())?;
                        if !out.status.success() {
                            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                            return Err(if err.is_empty() { "git diff failed".into() } else { err });
                        }
                        let base = Path::new(&rel)
                            .file_stem()
                            .map(|s| s.to_string_lossy().into_owned())
                            .unwrap_or_else(|| "file".to_string());
                        (out.stdout, format!("{base}-{short_sha}.patch"))
                    } else {
                        let out = Command::new("git")
                            .current_dir(&root)
                            .args(["format-patch", "-1", "--stdout", &commit_sha])
                            .output()
                            .map_err(|e| e.to_string())?;
                        if !out.status.success() {
                            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                            return Err(if err.is_empty() { "git format-patch failed".into() } else { err });
                        }
                        (out.stdout, format!("{short_sha}.patch"))
                    };
                    let dest = root.join(&file_name);
                    std::fs::write(&dest, patch_bytes).map_err(|e| e.to_string())?;
                    Ok::<(PathBuf, String), String>((dest, file_name))
                })
                .await;

            this.update_in(cx, |this, window, cx| match result {
                Ok((dest, name)) => {
                    this.show_toast(format!("Created patch {name}"), false, cx);
                    if let Some(ws) = workspace.upgrade() {
                        ws.update(cx, |ws, cx| {
                            ws.open_abs_path(dest, OpenOptions::default(), window, cx)
                                .detach_and_log_err(cx);
                        });
                    }
                }
                Err(err) => {
                    this.show_toast(format!("Create patch failed: {err}"), true, cx);
                }
            })
            .ok();
        })
        .detach();
    }

    fn compare_file_revision_with_local(
        &mut self,
        rev_spec: String,
        label_suffix: String,
        rel_path: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(root) = self.repo_root.clone() else {
            return;
        };
        let local_abs = root.join(&rel_path);
        if !local_abs.exists() {
            self.show_toast(format!("Local file '{}' does not exist", rel_path), true, cx);
            return;
        }
        let workspace = self.workspace.clone();
        let file_name = Path::new(&rel_path)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "file".to_string());
        cx.spawn_in(window, async move |this, cx| {
            let extracted = cx
                .background_executor()
                .spawn(async move {
                    let out = Command::new("git")
                        .current_dir(&root)
                        .args(["show", &format!("{rev_spec}:{rel_path}")])
                        .output()
                        .map_err(|e| e.to_string())?;
                    if !out.status.success() {
                        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                        return Err(if err.is_empty() {
                            format!("File did not exist at {rev_spec}")
                        } else {
                            err
                        });
                    }
                    let temp_dir = std::env::temp_dir()
                        .join("phpworkbench-git-rev")
                        .join(&label_suffix);
                    std::fs::create_dir_all(&temp_dir).map_err(|e| e.to_string())?;
                    let rev_file = temp_dir.join(&file_name);
                    std::fs::write(&rev_file, out.stdout).map_err(|e| e.to_string())?;
                    Ok::<PathBuf, String>(rev_file)
                })
                .await;

            this.update_in(cx, |this, window, cx| match extracted {
                Ok(rev_file) => {
                    git_ui_core::file_diff_view::FileDiffView::open(
                        rev_file,
                        local_abs,
                        None,
                        workspace,
                        window,
                        cx,
                    )
                    .detach_and_log_err(cx);
                }
                Err(err) => {
                    this.show_toast(format!("Compare failed: {err}"), true, cx);
                }
            })
            .ok();
        })
        .detach();
    }

    fn open_file_at_revision(
        &mut self,
        commit_sha: String,
        short_sha: String,
        rel_path: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(root) = self.repo_root.clone() else {
            return;
        };
        let workspace = self.workspace.clone();
        let file_name = Path::new(&rel_path)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "file".to_string());
        cx.spawn_in(window, async move |this, cx| {
            let extracted = cx
                .background_executor()
                .spawn(async move {
                    let out = Command::new("git")
                        .current_dir(&root)
                        .args(["show", &format!("{commit_sha}:{rel_path}")])
                        .output()
                        .map_err(|e| e.to_string())?;
                    if !out.status.success() {
                        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                        return Err(if err.is_empty() {
                            "Could not read file at revision".into()
                        } else {
                            err
                        });
                    }
                    let temp_dir = std::env::temp_dir()
                        .join("phpworkbench-git-rev")
                        .join(&short_sha);
                    std::fs::create_dir_all(&temp_dir).map_err(|e| e.to_string())?;
                    let rev_file = temp_dir.join(&file_name);
                    std::fs::write(&rev_file, out.stdout).map_err(|e| e.to_string())?;
                    Ok::<PathBuf, String>(rev_file)
                })
                .await;

            this.update_in(cx, |this, window, cx| match extracted {
                Ok(rev_file) => {
                    if let Some(ws) = workspace.upgrade() {
                        ws.update(cx, |ws, cx| {
                            ws.open_abs_path(rev_file, OpenOptions::default(), window, cx)
                                .detach_and_log_err(cx);
                        });
                    }
                }
                Err(err) => {
                    this.show_toast(format!("Open revision failed: {err}"), true, cx);
                }
            })
            .ok();
        })
        .detach();
    }

    fn apply_file_diff_from_commit(
        &mut self,
        commit_sha: String,
        rel_path: String,
        reverse: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(root) = self.repo_root.clone() else {
            return;
        };
        let repo = self.active_repository.clone();
        let label = if reverse {
            "Revert Selected Changes"
        } else {
            "Cherry-Pick Selected Changes"
        };
        let path_for_msg = rel_path.clone();

        cx.spawn_in(window, async move |this, cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    let (from_rev, to_rev) = if reverse {
                        (commit_sha.clone(), format!("{commit_sha}^"))
                    } else {
                        (format!("{commit_sha}^"), commit_sha.clone())
                    };
                    let diff_out = Command::new("git")
                        .current_dir(&root)
                        .args(["diff", &from_rev, &to_rev, "--", &rel_path])
                        .output()
                        .map_err(|e| e.to_string())?;
                    if !diff_out.status.success() {
                        let err = String::from_utf8_lossy(&diff_out.stderr).trim().to_string();
                        return Err(if err.is_empty() { "git diff failed".into() } else { err });
                    }
                    if diff_out.stdout.is_empty() {
                        return Err("No diff hunks found for this file.".into());
                    }
                    let mut apply = Command::new("git")
                        .current_dir(&root)
                        .args(["apply", "--3way"])
                        .stdin(std::process::Stdio::piped())
                        .stdout(std::process::Stdio::piped())
                        .stderr(std::process::Stdio::piped())
                        .spawn()
                        .map_err(|e| e.to_string())?;
                    if let Some(mut stdin) = apply.stdin.take() {
                        use std::io::Write as _;
                        let _ = stdin.write_all(&diff_out.stdout);
                    }
                    let apply_out = apply.wait_with_output().map_err(|e| e.to_string())?;
                    if apply_out.status.success() {
                        Ok(())
                    } else {
                        let err = String::from_utf8_lossy(&apply_out.stderr).trim().to_string();
                        Err(if err.is_empty() { "git apply failed".into() } else { err })
                    }
                })
                .await;

            this.update_in(cx, |this, _window, cx| {
                if let Some(repo) = repo {
                    repo.update(cx, |repo, cx| repo.refresh(cx));
                }
                match res {
                    Ok(()) => this.show_toast(format!("{label}: {path_for_msg}"), false, cx),
                    Err(err) => this.show_toast(format!("{label} failed: {err}"), true, cx),
                }
            })
            .ok();
        })
        .detach();
    }

    fn open_commit_in_browser(&mut self, sha: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(root) = self.repo_root.clone() else {
            return;
        };
        cx.spawn_in(window, async move |this, cx| {
            let url = cx
                .background_executor()
                .spawn(async move {
                    let out = Command::new("git")
                        .current_dir(&root)
                        .args(["remote", "get-url", "origin"])
                        .output()
                        .ok()?;
                    if !out.status.success() {
                        return None;
                    }
                    let remote = String::from_utf8_lossy(&out.stdout).trim().to_string();
                    build_commit_browser_url(&remote, &sha)
                })
                .await;

            this.update(cx, |this, cx| match url {
                Some(url) => cx.open_url(&url),
                None => this.show_toast(
                    "Could not resolve remote URL for View in Browser",
                    true,
                    cx,
                ),
            })
            .ok();
        })
        .detach();
    }

    fn deploy_commit_context_menu(
        &mut self,
        commit: CommitLogEntry,
        row_ix: usize,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.select_commit(Some(commit.sha.clone()), cx);

        let is_head = commit
            .decorations
            .iter()
            .any(|d| d.kind == DecorationKind::Head);
        let current_branch = self
            .refs
            .current_branch
            .clone()
            .unwrap_or_else(|| "HEAD".to_string());
        let has_child = row_ix > 0;
        let has_parent = row_ix + 1 < self.filtered_commit_indices.len();
        let panel_weak = cx.entity().downgrade();

        let menu = ContextMenu::build(window, cx, move |mut menu, _, _| {
            // Copy Revision Number
            {
                let sha = commit.sha.clone();
                let short = commit.short_sha.clone();
                let pw = panel_weak.clone();
                menu = menu.item(
                    ContextMenuEntry::new("Copy Revision Number")
                        .icon(IconName::Copy)
                        .handler(move |_window, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(sha.clone()));
                            if let Some(p) = pw.upgrade() {
                                p.update(cx, |p, cx| {
                                    p.show_toast(format!("Copied revision {short}"), false, cx);
                                });
                            }
                        }),
                );
            }
            // Create Patch...
            {
                let sha = commit.sha.clone();
                let short = commit.short_sha.clone();
                let pw = panel_weak.clone();
                menu = menu.item(
                    ContextMenuEntry::new("Create Patch…")
                        .icon(IconName::FileDiff)
                        .handler(move |window, cx| {
                            if let Some(p) = pw.upgrade() {
                                p.update(cx, |p, cx| {
                                    p.create_patch_file(sha.clone(), short.clone(), None, window, cx);
                                });
                            }
                        }),
                );
            }
            // Cherry-Pick
            {
                let sha = commit.sha.clone();
                let short = commit.short_sha.clone();
                let pw = panel_weak.clone();
                menu = menu.item(
                    ContextMenuEntry::new("Cherry-Pick")
                        .icon(IconName::GitBranch)
                        .handler(move |window, cx| {
                            if let Some(p) = pw.upgrade() {
                                p.update(cx, |p, cx| {
                                    p.run_git_log_action(
                                        vec!["cherry-pick".into(), sha.clone()],
                                        format!("Cherry-picked {short}"),
                                        "Cherry-Pick",
                                        window,
                                        cx,
                                    );
                                });
                            }
                        }),
                );
            }

            menu = menu.separator();

            // Checkout Revision
            {
                let sha = commit.sha.clone();
                let short = commit.short_sha.clone();
                let pw = panel_weak.clone();
                menu = menu.item(
                    ContextMenuEntry::new("Checkout Revision")
                        .handler(move |window, cx| {
                            if let Some(p) = pw.upgrade() {
                                p.update(cx, |p, cx| {
                                    p.run_git_log_action(
                                        vec!["checkout".into(), sha.clone()],
                                        format!("Checked out revision {short}"),
                                        "Checkout Revision",
                                        window,
                                        cx,
                                    );
                                });
                            }
                        }),
                );
            }
            // Show Full Commit Diff / Compare with Local
            {
                let sha = commit.sha.clone();
                let pw = panel_weak.clone();
                menu = menu.item(
                    ContextMenuEntry::new("Show Commit Diff")
                        .icon(IconName::Diff)
                        .handler(move |window, cx| {
                            if let Some(p) = pw.upgrade() {
                                p.update(cx, |p, cx| {
                                    p.open_full_commit_diff(sha.clone(), window, cx);
                                });
                            }
                        }),
                );
            }

            menu = menu.separator();

            // Reset Current Branch to Here...
            {
                let sha = commit.sha.clone();
                let short = commit.short_sha.clone();
                let subject = commit.subject.clone();
                let branch = current_branch.clone();
                let pw = panel_weak.clone();
                menu = menu.item(
                    ContextMenuEntry::new("Reset Current Branch to Here…")
                        .icon(IconName::Undo)
                        .handler(move |window, cx| {
                            if let Some(p) = pw.upgrade() {
                                p.update(cx, |p, cx| {
                                    if let Some(root) = p.repo_root.clone() {
                                        GitResetModal::open(
                                            p.workspace.clone(),
                                            cx.entity().downgrade(),
                                            p.active_repository.clone(),
                                            root,
                                            branch.clone(),
                                            sha.clone(),
                                            short.clone(),
                                            subject.clone(),
                                            window,
                                            cx,
                                        );
                                    }
                                });
                            }
                        }),
                );
            }
            // Revert Commit
            {
                let sha = commit.sha.clone();
                let short = commit.short_sha.clone();
                let pw = panel_weak.clone();
                menu = menu.item(
                    ContextMenuEntry::new("Revert Commit")
                        .handler(move |window, cx| {
                            if let Some(p) = pw.upgrade() {
                                p.update(cx, |p, cx| {
                                    p.run_git_log_action(
                                        vec!["revert".into(), "--no-edit".into(), sha.clone()],
                                        format!("Reverted commit {short}"),
                                        "Revert Commit",
                                        window,
                                        cx,
                                    );
                                });
                            }
                        }),
                );
            }
            // Undo Commit... (HEAD only)
            {
                let pw = panel_weak.clone();
                menu = menu.item(
                    ContextMenuEntry::new("Undo Commit…")
                        .disabled(!is_head)
                        .handler(move |window, cx| {
                            if let Some(p) = pw.upgrade() {
                                p.update(cx, |p, cx| {
                                    p.run_git_log_action(
                                        vec!["reset".into(), "--soft".into(), "HEAD~1".into()],
                                        "Undid HEAD commit (changes kept staged)".into(),
                                        "Undo Commit",
                                        window,
                                        cx,
                                    );
                                });
                            }
                        }),
                );
            }

            menu = menu.separator();

            // Edit Commit Message... (HEAD only)
            {
                let short = commit.short_sha.clone();
                let subject = commit.subject.clone();
                let pw = panel_weak.clone();
                menu = menu.item(
                    ContextMenuEntry::new("Edit Commit Message…")
                        .icon(IconName::Pencil)
                        .disabled(!is_head)
                        .handler(move |window, cx| {
                            if let Some(p) = pw.upgrade() {
                                p.update(cx, |p, cx| {
                                    if let Some(root) = p.repo_root.clone() {
                                        GitLogPromptModal::open(
                                            p.workspace.clone(),
                                            cx.entity().downgrade(),
                                            p.active_repository.clone(),
                                            root,
                                            GitPromptKind::EditHeadMessage {
                                                short_sha: short.clone(),
                                                initial_message: subject.clone(),
                                            },
                                            window,
                                            cx,
                                        );
                                    }
                                });
                            }
                        }),
                );
            }
            // Drop Commit
            {
                let sha = commit.sha.clone();
                let short = commit.short_sha.clone();
                let pw = panel_weak.clone();
                menu = menu.item(
                    ContextMenuEntry::new("Drop Commit")
                        .icon(IconName::Trash)
                        .handler(move |window, cx| {
                            let prompt = window.prompt(
                                gpui::PromptLevel::Warning,
                                &format!("Drop commit {short}?"),
                                Some("Rewrites branch history using git rebase --onto <sha>^ <sha>."),
                                &["Drop Commit", "Cancel"],
                                cx,
                            );
                            let pw = pw.clone();
                            let sha = sha.clone();
                            let short = short.clone();
                            window.spawn(cx, async move |cx| {
                                if prompt.await.ok() != Some(0) {
                                    return;
                                }
                                cx.update(|window, cx| {
                                    if let Some(p) = pw.upgrade() {
                                        p.update(cx, |p, cx| {
                                            p.run_git_log_action(
                                                vec![
                                                    "rebase".into(),
                                                    "--onto".into(),
                                                    format!("{sha}^"),
                                                    sha.clone(),
                                                ],
                                                format!("Dropped commit {short}"),
                                                "Drop Commit",
                                                window,
                                                cx,
                                            );
                                        });
                                    }
                                })
                                .ok();
                            })
                            .detach();
                        }),
                );
            }
            // Push All up to Here...
            {
                let sha = commit.sha.clone();
                let short = commit.short_sha.clone();
                let branch = current_branch.clone();
                let pw = panel_weak.clone();
                menu = menu.item(
                    ContextMenuEntry::new("Push All up to Here…")
                        .icon(IconName::ExpandUp)
                        .handler(move |window, cx| {
                            if let Some(p) = pw.upgrade() {
                                p.update(cx, |p, cx| {
                                    p.run_git_log_action(
                                        vec![
                                            "push".into(),
                                            "origin".into(),
                                            format!("{sha}:refs/heads/{branch}"),
                                        ],
                                        format!("Pushed commits up to {short} → origin/{branch}"),
                                        "Push All up to Here",
                                        window,
                                        cx,
                                    );
                                });
                            }
                        }),
                );
            }

            menu = menu.separator();

            // Rebase '<current_branch>' onto Selected Commit
            {
                let sha = commit.sha.clone();
                let short = commit.short_sha.clone();
                let branch = current_branch.clone();
                let pw = panel_weak.clone();
                menu = menu.item(
                    ContextMenuEntry::new(format!("Rebase '{branch}' onto Selected Commit"))
                        .handler(move |window, cx| {
                            if let Some(p) = pw.upgrade() {
                                p.update(cx, |p, cx| {
                                    p.run_git_log_action(
                                        vec!["rebase".into(), sha.clone()],
                                        format!("Rebased '{branch}' onto {short}"),
                                        "Rebase",
                                        window,
                                        cx,
                                    );
                                });
                            }
                        }),
                );
            }
            // New Branch...
            {
                let sha = commit.sha.clone();
                let short = commit.short_sha.clone();
                let pw = panel_weak.clone();
                menu = menu.item(
                    ContextMenuEntry::new("New Branch…")
                        .icon(IconName::Plus)
                        .handler(move |window, cx| {
                            if let Some(p) = pw.upgrade() {
                                p.update(cx, |p, cx| {
                                    if let Some(root) = p.repo_root.clone() {
                                        GitLogPromptModal::open(
                                            p.workspace.clone(),
                                            cx.entity().downgrade(),
                                            p.active_repository.clone(),
                                            root,
                                            GitPromptKind::NewBranch {
                                                sha: sha.clone(),
                                                short_sha: short.clone(),
                                            },
                                            window,
                                            cx,
                                        );
                                    }
                                });
                            }
                        }),
                );
            }
            // New Tag...
            {
                let sha = commit.sha.clone();
                let short = commit.short_sha.clone();
                let pw = panel_weak.clone();
                menu = menu.item(
                    ContextMenuEntry::new("New Tag…")
                        .icon(IconName::Bookmark)
                        .handler(move |window, cx| {
                            if let Some(p) = pw.upgrade() {
                                p.update(cx, |p, cx| {
                                    if let Some(root) = p.repo_root.clone() {
                                        GitLogPromptModal::open(
                                            p.workspace.clone(),
                                            cx.entity().downgrade(),
                                            p.active_repository.clone(),
                                            root,
                                            GitPromptKind::NewTag {
                                                sha: sha.clone(),
                                                short_sha: short.clone(),
                                            },
                                            window,
                                            cx,
                                        );
                                    }
                                });
                            }
                        }),
                );
            }

            menu = menu.separator();

            // Go to Child Commit
            {
                let pw = panel_weak.clone();
                menu = menu.item(
                    ContextMenuEntry::new("Go to Child Commit")
                        .icon(IconName::ArrowUp)
                        .disabled(!has_child)
                        .handler(move |_window, cx| {
                            if let Some(p) = pw.upgrade() {
                                p.update(cx, |p, cx| p.move_commit_selection(-1, cx));
                            }
                        }),
                );
            }
            // Go to Parent Commit
            {
                let pw = panel_weak.clone();
                menu = menu.item(
                    ContextMenuEntry::new("Go to Parent Commit")
                        .icon(IconName::ArrowDown)
                        .disabled(!has_parent)
                        .handler(move |_window, cx| {
                            if let Some(p) = pw.upgrade() {
                                p.update(cx, |p, cx| p.move_commit_selection(1, cx));
                            }
                        }),
                );
            }

            menu = menu.separator();

            // View in Browser
            {
                let sha = commit.sha.clone();
                let pw = panel_weak.clone();
                menu = menu.item(
                    ContextMenuEntry::new("View in Browser")
                        .icon(IconName::ArrowUpRight)
                        .handler(move |window, cx| {
                            if let Some(p) = pw.upgrade() {
                                p.update(cx, |p, cx| {
                                    p.open_commit_in_browser(sha.clone(), window, cx);
                                });
                            }
                        }),
                );
            }

            menu
        });

        window.focus(&menu.focus_handle(cx), cx);
        let sub = cx.subscribe(&menu, |this, _, _: &DismissEvent, cx| {
            this.context_menu = None;
            cx.notify();
        });
        self.context_menu = Some((menu, position, sub));
        cx.notify();
    }

    fn deploy_file_context_menu(
        &mut self,
        commit_sha: String,
        file_path: String,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.selected_file_path = Some(file_path.clone());
        let short_sha: String = commit_sha.chars().take(8).collect();
        let panel_weak = cx.entity().downgrade();

        let menu = ContextMenu::build(window, cx, move |mut menu, _, _| {
            // Show Diff
            {
                let sha = commit_sha.clone();
                let path = file_path.clone();
                let pw = panel_weak.clone();
                menu = menu.item(
                    ContextMenuEntry::new("Show Diff")
                        .icon(IconName::Diff)
                        .handler(move |window, cx| {
                            if let Some(p) = pw.upgrade() {
                                p.update(cx, |p, cx| {
                                    p.open_file_diff(sha.clone(), path.clone(), window, cx);
                                });
                            }
                        }),
                );
            }
            // Show Diff in a New Tab
            {
                let sha = commit_sha.clone();
                let path = file_path.clone();
                let pw = panel_weak.clone();
                menu = menu.item(
                    ContextMenuEntry::new("Show Diff in a New Tab")
                        .icon(IconName::Diff)
                        .handler(move |window, cx| {
                            if let Some(p) = pw.upgrade() {
                                p.update(cx, |p, cx| {
                                    let Some(repo) = p.active_repository.clone().or_else(|| {
                                        let proj = p.project.read(cx);
                                        proj.active_repository(cx)
                                            .or_else(|| proj.repositories(cx).values().next().cloned())
                                    }) else {
                                        return;
                                    };
                                    if let Ok(repo_path) = git::repository::RepoPath::new(&path) {
                                        CommitView::open_in_new_tab(
                                            sha.clone(),
                                            repo.downgrade(),
                                            p.workspace.clone(),
                                            Some(repo_path),
                                            window,
                                            cx,
                                        );
                                    }
                                });
                            }
                        }),
                );
            }
            // Compare with Local
            {
                let sha = commit_sha.clone();
                let short = short_sha.clone();
                let path = file_path.clone();
                let pw = panel_weak.clone();
                menu = menu.item(
                    ContextMenuEntry::new("Compare with Local")
                        .handler(move |window, cx| {
                            if let Some(p) = pw.upgrade() {
                                p.update(cx, |p, cx| {
                                    p.compare_file_revision_with_local(
                                        sha.clone(),
                                        short.clone(),
                                        path.clone(),
                                        window,
                                        cx,
                                    );
                                });
                            }
                        }),
                );
            }
            // Compare Before with Local
            {
                let rev = format!("{commit_sha}^");
                let label = format!("{short_sha}-before");
                let path = file_path.clone();
                let pw = panel_weak.clone();
                menu = menu.item(
                    ContextMenuEntry::new("Compare Before with Local")
                        .handler(move |window, cx| {
                            if let Some(p) = pw.upgrade() {
                                p.update(cx, |p, cx| {
                                    p.compare_file_revision_with_local(
                                        rev.clone(),
                                        label.clone(),
                                        path.clone(),
                                        window,
                                        cx,
                                    );
                                });
                            }
                        }),
                );
            }
            // Edit Source
            {
                let path = file_path.clone();
                let pw = panel_weak.clone();
                menu = menu.item(
                    ContextMenuEntry::new("Edit Source")
                        .icon(IconName::Pencil)
                        .handler(move |window, cx| {
                            if let Some(p) = pw.upgrade() {
                                p.update(cx, |p, cx| {
                                    if let Some(root) = p.repo_root.clone() {
                                        let abs = root.join(&path);
                                        if abs.exists() {
                                            if let Some(ws) = p.workspace.upgrade() {
                                                ws.update(cx, |ws, cx| {
                                                    ws.open_abs_path(
                                                        abs,
                                                        OpenOptions::default(),
                                                        window,
                                                        cx,
                                                    )
                                                    .detach_and_log_err(cx);
                                                });
                                            }
                                        } else {
                                            p.show_toast(
                                                format!("Local file '{}' not found", path),
                                                true,
                                                cx,
                                            );
                                        }
                                    }
                                });
                            }
                        }),
                );
            }
            // Open Repository Version
            {
                let sha = commit_sha.clone();
                let short = short_sha.clone();
                let path = file_path.clone();
                let pw = panel_weak.clone();
                menu = menu.item(
                    ContextMenuEntry::new("Open Repository Version")
                        .handler(move |window, cx| {
                            if let Some(p) = pw.upgrade() {
                                p.update(cx, |p, cx| {
                                    p.open_file_at_revision(
                                        sha.clone(),
                                        short.clone(),
                                        path.clone(),
                                        window,
                                        cx,
                                    );
                                });
                            }
                        }),
                );
            }

            menu = menu.separator();

            // Revert Selected Changes
            {
                let sha = commit_sha.clone();
                let path = file_path.clone();
                let pw = panel_weak.clone();
                menu = menu.item(
                    ContextMenuEntry::new("Revert Selected Changes")
                        .icon(IconName::Undo)
                        .handler(move |window, cx| {
                            if let Some(p) = pw.upgrade() {
                                p.update(cx, |p, cx| {
                                    p.apply_file_diff_from_commit(
                                        sha.clone(),
                                        path.clone(),
                                        true,
                                        window,
                                        cx,
                                    );
                                });
                            }
                        }),
                );
            }
            // Cherry-Pick Selected Changes
            {
                let sha = commit_sha.clone();
                let path = file_path.clone();
                let pw = panel_weak.clone();
                menu = menu.item(
                    ContextMenuEntry::new("Cherry-Pick Selected Changes")
                        .handler(move |window, cx| {
                            if let Some(p) = pw.upgrade() {
                                p.update(cx, |p, cx| {
                                    p.apply_file_diff_from_commit(
                                        sha.clone(),
                                        path.clone(),
                                        false,
                                        window,
                                        cx,
                                    );
                                });
                            }
                        }),
                );
            }
            // Create Patch...
            {
                let sha = commit_sha.clone();
                let short = short_sha.clone();
                let path = file_path.clone();
                let pw = panel_weak.clone();
                menu = menu.item(
                    ContextMenuEntry::new("Create Patch…")
                        .icon(IconName::FileDiff)
                        .handler(move |window, cx| {
                            if let Some(p) = pw.upgrade() {
                                p.update(cx, |p, cx| {
                                    p.create_patch_file(
                                        sha.clone(),
                                        short.clone(),
                                        Some(path.clone()),
                                        window,
                                        cx,
                                    );
                                });
                            }
                        }),
                );
            }
            // Get from Revision
            {
                let sha = commit_sha.clone();
                let short = short_sha.clone();
                let path = file_path.clone();
                let pw = panel_weak.clone();
                menu = menu.item(
                    ContextMenuEntry::new("Get from Revision")
                        .icon(IconName::Download)
                        .handler(move |window, cx| {
                            if let Some(p) = pw.upgrade() {
                                p.update(cx, |p, cx| {
                                    p.run_git_log_action(
                                        vec![
                                            "checkout".into(),
                                            sha.clone(),
                                            "--".into(),
                                            path.clone(),
                                        ],
                                        format!("Restored {path} from {short}"),
                                        "Get from Revision",
                                        window,
                                        cx,
                                    );
                                });
                            }
                        }),
                );
            }
            // History Up to Here
            {
                let sha = commit_sha.clone();
                let pw = panel_weak.clone();
                menu = menu.item(
                    ContextMenuEntry::new("History Up to Here")
                        .icon(IconName::Clock)
                        .handler(move |_window, cx| {
                            if let Some(p) = pw.upgrade() {
                                p.update(cx, |p, cx| {
                                    p.selected_filter = BranchFilter::Ref(sha.clone());
                                    p.load_commits(cx);
                                    cx.notify();
                                });
                            }
                        }),
                );
            }
            // Copy File Path
            {
                let path = file_path.clone();
                let pw = panel_weak.clone();
                menu = menu.item(
                    ContextMenuEntry::new("Copy File Path")
                        .icon(IconName::Copy)
                        .handler(move |_window, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(path.clone()));
                            if let Some(p) = pw.upgrade() {
                                p.update(cx, |p, cx| {
                                    p.show_toast(format!("Copied {path}"), false, cx);
                                });
                            }
                        }),
                );
            }

            menu
        });

        window.focus(&menu.focus_handle(cx), cx);
        let sub = cx.subscribe(&menu, |this, _, _: &DismissEvent, cx| {
            this.context_menu = None;
            cx.notify();
        });
        self.context_menu = Some((menu, position, sub));
        cx.notify();
    }

    fn deploy_branch_context_menu(
        &mut self,
        entry: RefEntry,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let panel_weak = cx.entity().downgrade();
        let current_branch = self.refs.current_branch.clone();
        let local_branch_names: HashSet<String> = self
            .refs
            .local_branches
            .iter()
            .map(|b| b.short_name.clone())
            .collect();
        let ref_name = entry.short_name.clone();
        let is_head = entry.is_head;
        let kind = entry.kind;
        let upstream = entry.upstream.clone();
        let cur_label = current_branch
            .clone()
            .unwrap_or_else(|| "HEAD".to_string());

        let menu = ContextMenu::build(window, cx, move |mut menu, _window, _cx| {
            // 1. Checkout
            {
                let name = ref_name.clone();
                let pw = panel_weak.clone();
                let local_names = local_branch_names.clone();
                menu = menu.item(
                    ContextMenuEntry::new("Checkout")
                        .disabled(is_head && kind == RefKind::Local)
                        .handler(move |window, cx| {
                            if let Some(p) = pw.upgrade() {
                                p.update(cx, |p, cx| {
                                    let (args, msg) = match kind {
                                        RefKind::Local => (
                                            vec!["switch".into(), name.clone()],
                                            format!("Checked out '{name}'"),
                                        ),
                                        RefKind::Tag => (
                                            vec!["checkout".into(), format!("refs/tags/{name}")],
                                            format!("Checked out tag '{name}'"),
                                        ),
                                        RefKind::Remote => {
                                            let short = name
                                                .split_once('/')
                                                .map(|(_, rest)| rest.to_string())
                                                .unwrap_or_else(|| name.clone());
                                            if local_names.contains(&short) {
                                                (
                                                    vec!["switch".into(), short.clone()],
                                                    format!("Checked out '{short}'"),
                                                )
                                            } else {
                                                (
                                                    vec![
                                                        "checkout".into(),
                                                        "--track".into(),
                                                        format!("refs/remotes/{name}"),
                                                    ],
                                                    format!("Checked out tracking branch '{short}'"),
                                                )
                                            }
                                        }
                                    };
                                    p.run_git_log_action(args, msg, "Checkout", window, cx);
                                });
                            }
                        }),
                );
            }

            // 2. New Branch from '<ref>'...
            {
                let name = ref_name.clone();
                let pw = panel_weak.clone();
                menu = menu.item(
                    ContextMenuEntry::new(format!("New Branch from '{name}'…")).handler(
                        move |window, cx| {
                            if let Some(p) = pw.upgrade() {
                                p.update(cx, |p, cx| {
                                    if let Some(root) = p.repo_root.clone() {
                                        GitLogPromptModal::open(
                                            p.workspace.clone(),
                                            cx.entity().downgrade(),
                                            p.active_repository.clone(),
                                            root,
                                            GitPromptKind::NewBranch {
                                                sha: name.clone(),
                                                short_sha: name.clone(),
                                            },
                                            window,
                                            cx,
                                        );
                                    }
                                });
                            }
                        },
                    ),
                );
            }

            if kind == RefKind::Local {
                // 3. Checkout and Rebase onto '<current>'
                {
                    let name = ref_name.clone();
                    let cur = cur_label.clone();
                    let pw = panel_weak.clone();
                    let enabled = !is_head && current_branch.is_some();
                    menu = menu.item(
                        ContextMenuEntry::new(format!("Checkout and Rebase onto '{cur}'"))
                            .disabled(!enabled)
                            .handler(move |window, cx| {
                                if !enabled {
                                    return;
                                }
                                if let Some(p) = pw.upgrade() {
                                    p.update(cx, |p, cx| {
                                        p.run_git_log_chain(
                                            vec![
                                                vec!["switch".into(), name.clone()],
                                                vec!["rebase".into(), format!("refs/heads/{cur}")],
                                            ],
                                            format!("Checked out '{name}' and rebased onto '{cur}'"),
                                            "Checkout and Rebase",
                                            window,
                                            cx,
                                        );
                                    });
                                }
                            }),
                    );
                }

                // 4. Checkout and Update
                {
                    let name = ref_name.clone();
                    let pw = panel_weak.clone();
                    let enabled = !is_head && upstream.is_some();
                    menu = menu.item(
                        ContextMenuEntry::new("Checkout and Update")
                            .disabled(!enabled)
                            .handler(move |window, cx| {
                                if !enabled {
                                    return;
                                }
                                if let Some(p) = pw.upgrade() {
                                    p.update(cx, |p, cx| {
                                        p.run_git_log_chain(
                                            vec![
                                                vec!["switch".into(), name.clone()],
                                                vec!["pull".into()],
                                            ],
                                            format!("Checked out and updated '{name}'"),
                                            "Checkout and Update",
                                            window,
                                            cx,
                                        );
                                    });
                                }
                            }),
                    );
                }
            }

            menu = menu.separator();

            // 5. Compare with '<current>'
            {
                let name = ref_name.clone();
                let cur = cur_label.clone();
                let pw = panel_weak.clone();
                let enabled = !(is_head && kind == RefKind::Local) && current_branch.is_some();
                menu = menu.item(
                    ContextMenuEntry::new(format!("Compare with '{cur}'"))
                        .disabled(!enabled)
                        .handler(move |window, cx| {
                            if !enabled {
                                return;
                            }
                            if let Some(p) = pw.upgrade() {
                                p.update(cx, |p, cx| {
                                    p.compare_branch_with_current(
                                        name.clone(),
                                        cur.clone(),
                                        window,
                                        cx,
                                    );
                                });
                            }
                        }),
                );
            }

            // 6. Show Diff with Working Tree
            {
                let name = ref_name.clone();
                let pw = panel_weak.clone();
                menu = menu.item(
                    ContextMenuEntry::new("Show Diff with Working Tree").handler(
                        move |window, cx| {
                            if let Some(p) = pw.upgrade() {
                                p.update(cx, |p, cx| {
                                    p.show_diff_with_working_tree(name.clone(), window, cx);
                                });
                            }
                        },
                    ),
                );
            }

            if kind != RefKind::Tag {
                menu = menu.separator();

                // 7. Rebase '<current>' onto '<name>'
                {
                    let name = ref_name.clone();
                    let cur = cur_label.clone();
                    let pw = panel_weak.clone();
                    let enabled = !(is_head && kind == RefKind::Local) && current_branch.is_some();
                    menu = menu.item(
                        ContextMenuEntry::new(format!("Rebase '{cur}' onto '{name}'"))
                            .disabled(!enabled)
                            .handler(move |window, cx| {
                                if !enabled {
                                    return;
                                }
                                if let Some(p) = pw.upgrade() {
                                    p.update(cx, |p, cx| {
                                        let target_ref = match kind {
                                            RefKind::Local => format!("refs/heads/{name}"),
                                            RefKind::Remote => format!("refs/remotes/{name}"),
                                            RefKind::Tag => format!("refs/tags/{name}"),
                                        };
                                        p.run_git_log_action(
                                            vec!["rebase".into(), target_ref],
                                            format!("Rebased '{cur}' onto '{name}'"),
                                            "Rebase",
                                            window,
                                            cx,
                                        );
                                    });
                                }
                            }),
                    );
                }

                // 8. Merge '<name>' into '<current>'
                {
                    let name = ref_name.clone();
                    let cur = cur_label.clone();
                    let pw = panel_weak.clone();
                    let enabled = !(is_head && kind == RefKind::Local) && current_branch.is_some();
                    menu = menu.item(
                        ContextMenuEntry::new(format!("Merge '{name}' into '{cur}'"))
                            .disabled(!enabled)
                            .handler(move |window, cx| {
                                if !enabled {
                                    return;
                                }
                                if let Some(p) = pw.upgrade() {
                                    p.update(cx, |p, cx| {
                                        let target_ref = match kind {
                                            RefKind::Local => format!("refs/heads/{name}"),
                                            RefKind::Remote => format!("refs/remotes/{name}"),
                                            RefKind::Tag => format!("refs/tags/{name}"),
                                        };
                                        p.run_git_log_action(
                                            vec!["merge".into(), target_ref],
                                            format!("Merged '{name}' into '{cur}'"),
                                            "Merge",
                                            window,
                                            cx,
                                        );
                                    });
                                }
                            }),
                    );
                }

                if kind == RefKind::Remote {
                    if let Some((remote, remote_branch)) = ref_name.split_once('/') {
                        let remote = remote.to_string();
                        let remote_branch = remote_branch.to_string();
                        let cur = cur_label.clone();
                        let pw1 = panel_weak.clone();
                        let r1 = remote.clone();
                        let rb1 = remote_branch.clone();
                        let cur1 = cur.clone();
                        menu = menu.item(
                            ContextMenuEntry::new(format!("Pull into '{cur}' Using Merge"))
                                .disabled(current_branch.is_none())
                                .handler(move |window, cx| {
                                    if let Some(p) = pw1.upgrade() {
                                        p.update(cx, |p, cx| {
                                            p.run_git_log_chain(
                                                vec![vec![
                                                    "pull".into(),
                                                    "--no-rebase".into(),
                                                    r1.clone(),
                                                    format!("refs/heads/{rb1}"),
                                                ]],
                                                format!("Pulled '{r1}/{rb1}' into '{cur1}' (merge)"),
                                                "Pull (Merge)",
                                                window,
                                                cx,
                                            );
                                        });
                                    }
                                }),
                        );
                        let pw2 = panel_weak.clone();
                        menu = menu.item(
                            ContextMenuEntry::new(format!("Pull into '{cur}' Using Rebase"))
                                .disabled(current_branch.is_none())
                                .handler(move |window, cx| {
                                    if let Some(p) = pw2.upgrade() {
                                        p.update(cx, |p, cx| {
                                            p.run_git_log_chain(
                                                vec![vec![
                                                    "pull".into(),
                                                    "--rebase".into(),
                                                    remote.clone(),
                                                    format!("refs/heads/{remote_branch}"),
                                                ]],
                                                format!(
                                                    "Pulled '{remote}/{remote_branch}' into '{cur}' (rebase)"
                                                ),
                                                "Pull (Rebase)",
                                                window,
                                                cx,
                                            );
                                        });
                                    }
                                }),
                        );
                    }
                }
            }

            menu = menu.separator();

            // 9. New Worktree from '<name>'...
            {
                let name = ref_name.clone();
                let pw = panel_weak.clone();
                menu = menu.item(
                    ContextMenuEntry::new(format!("New Worktree from '{name}'…")).handler(
                        move |window, cx| {
                            if let Some(p) = pw.upgrade() {
                                p.update(cx, |p, cx| {
                                    if let Some(root) = p.repo_root.clone() {
                                        let default_path = default_worktree_path(&root, &name);
                                        GitLogPromptModal::open(
                                            p.workspace.clone(),
                                            cx.entity().downgrade(),
                                            p.active_repository.clone(),
                                            root,
                                            GitPromptKind::NewWorktree {
                                                source_ref: name.clone(),
                                                is_head: is_head && kind == RefKind::Local,
                                                default_path,
                                            },
                                            window,
                                            cx,
                                        );
                                    }
                                });
                            }
                        },
                    ),
                );
            }

            if kind == RefKind::Local {
                menu = menu.separator();

                // 10. Update
                {
                    let name = ref_name.clone();
                    let up = upstream.clone();
                    let pw = panel_weak.clone();
                    let enabled = up.is_some();
                    menu = menu.item(
                        ContextMenuEntry::new("Update")
                            .disabled(!enabled)
                            .handler(move |window, cx| {
                                let Some(up_ref) = up.clone() else {
                                    return;
                                };
                                if let Some(p) = pw.upgrade() {
                                    p.update(cx, |p, cx| {
                                        if is_head {
                                            p.run_git_log_chain(
                                                vec![vec!["pull".into()]],
                                                format!("Updated '{name}'"),
                                                "Update Branch",
                                                window,
                                                cx,
                                            );
                                        } else if let Some((remote, remote_branch)) =
                                            up_ref.split_once('/')
                                        {
                                            p.run_git_log_action(
                                                vec![
                                                    "fetch".into(),
                                                    remote.to_string(),
                                                    format!("refs/heads/{remote_branch}:refs/heads/{name}"),
                                                ],
                                                format!("Updated '{name}' from '{up_ref}'"),
                                                "Update Branch",
                                                window,
                                                cx,
                                            );
                                        }
                                    });
                                }
                            }),
                    );
                }

                // 11. Push...
                {
                    let name = ref_name.clone();
                    let up = upstream.clone();
                    let pw = panel_weak.clone();
                    menu = menu.item(ContextMenuEntry::new("Push…").handler(move |window, cx| {
                        if let Some(p) = pw.upgrade() {
                            p.update(cx, |p, cx| {
                                if is_head {
                                    crate::push_dialog::PushDialog::open(
                                        p.workspace.clone(),
                                        p.active_repository.clone(),
                                        window,
                                        cx,
                                    );
                                } else {
                                    let remote = up
                                        .as_deref()
                                        .and_then(|u| u.split_once('/').map(|(r, _)| r))
                                        .unwrap_or("origin")
                                        .to_string();
                                    p.run_git_log_action(
                                        vec![
                                            "push".into(),
                                            "-u".into(),
                                            remote.clone(),
                                            format!("refs/heads/{name}:refs/heads/{name}"),
                                        ],
                                        format!("Pushed '{name}' to '{remote}'"),
                                        "Push Branch",
                                        window,
                                        cx,
                                    );
                                }
                            });
                        }
                    }));
                }

                menu = menu.separator();

                // 12. Rename...
                {
                    let name = ref_name.clone();
                    let pw = panel_weak.clone();
                    menu = menu.item(
                        ContextMenuEntry::new("Rename…").handler(move |window, cx| {
                            if let Some(p) = pw.upgrade() {
                                p.update(cx, |p, cx| {
                                    if let Some(root) = p.repo_root.clone() {
                                        GitLogPromptModal::open(
                                            p.workspace.clone(),
                                            cx.entity().downgrade(),
                                            p.active_repository.clone(),
                                            root,
                                            GitPromptKind::RenameBranch {
                                                old_name: name.clone(),
                                            },
                                            window,
                                            cx,
                                        );
                                    }
                                });
                            }
                        }),
                    );
                }
            } else {
                menu = menu.separator();
            }

            // 13. Delete
            {
                let name = ref_name.clone();
                let pw = panel_weak.clone();
                let can_delete = !(is_head && kind == RefKind::Local);
                menu = menu.item(
                    ContextMenuEntry::new("Delete")
                        .disabled(!can_delete)
                        .handler(move |window, cx| {
                            if !can_delete {
                                return;
                            }
                            let (title, detail, buttons): (String, String, Vec<&str>) = match kind {
                                RefKind::Local => (
                                    format!("Delete branch '{name}'?"),
                                    "Choose Delete for a safe delete (-d) or Force Delete (-D) if unmerged.".to_string(),
                                    vec!["Delete", "Force Delete (-D)", "Cancel"],
                                ),
                                RefKind::Remote => (
                                    format!("Delete remote branch '{name}'?"),
                                    "This removes the branch on the remote server.".to_string(),
                                    vec!["Delete Remote Branch", "Cancel"],
                                ),
                                RefKind::Tag => (
                                    format!("Delete tag '{name}'?"),
                                    "This removes the local tag.".to_string(),
                                    vec!["Delete Tag", "Cancel"],
                                ),
                            };
                            let prompt = window.prompt(
                                gpui::PromptLevel::Warning,
                                &title,
                                Some(&detail),
                                &buttons,
                                cx,
                            );
                            let pw = pw.clone();
                            let name = name.clone();
                            window
                                .spawn(cx, async move |cx| {
                                    let choice = prompt.await.ok();
                                    let args_and_msg: Option<(Vec<String>, String, &'static str)> =
                                        match (kind, choice) {
                                            (RefKind::Local, Some(0)) => Some((
                                                vec!["branch".into(), "-d".into(), name.clone()],
                                                format!("Deleted branch '{name}'"),
                                                "Delete Branch",
                                            )),
                                            (RefKind::Local, Some(1)) => Some((
                                                vec!["branch".into(), "-D".into(), name.clone()],
                                                format!("Force-deleted branch '{name}'"),
                                                "Force Delete Branch",
                                            )),
                                            (RefKind::Remote, Some(0)) => {
                                                name.split_once('/').map(|(remote, branch)| {
                                                    (
                                                        vec![
                                                            "push".into(),
                                                            remote.to_string(),
                                                            "--delete".into(),
                                                            format!("refs/heads/{branch}"),
                                                        ],
                                                        format!("Deleted remote branch '{name}'"),
                                                        "Delete Remote Branch",
                                                    )
                                                })
                                            }
                                            (RefKind::Tag, Some(0)) => Some((
                                                vec!["tag".into(), "-d".into(), name.clone()],
                                                format!("Deleted tag '{name}'"),
                                                "Delete Tag",
                                            )),
                                            _ => None,
                                        };
                                    let Some((args, msg, label)) = args_and_msg else {
                                        return;
                                    };
                                    cx.update(|window, cx| {
                                        if let Some(p) = pw.upgrade() {
                                            p.update(cx, |p, cx| {
                                                p.run_git_log_action(args, msg, label, window, cx);
                                            });
                                        }
                                    })
                                    .ok();
                                })
                                .detach();
                        }),
                );
            }

            menu
        });

        window.focus(&menu.focus_handle(cx), cx);
        let sub = cx.subscribe(&menu, |this, _, _: &DismissEvent, cx| {
            this.context_menu = None;
            cx.notify();
        });
        self.context_menu = Some((menu, position, sub));
        cx.notify();
    }

    fn open_file_diff(
        &mut self,
        commit_sha: String,
        file_path: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(repo) = self.active_repository.clone().or_else(|| {
            let project = self.project.read(cx);
            project
                .active_repository(cx)
                .or_else(|| project.repositories(cx).values().next().cloned())
        }) else {
            return;
        };
        let Ok(repo_path) = git::repository::RepoPath::new(&file_path) else {
            return;
        };
        CommitView::open(
            commit_sha,
            repo.downgrade(),
            self.workspace.clone(),
            None,
            Some(repo_path),
            window,
            cx,
        );
    }

    fn open_full_commit_diff(
        &mut self,
        commit_sha: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(repo) = self.active_repository.clone().or_else(|| {
            let project = self.project.read(cx);
            project
                .active_repository(cx)
                .or_else(|| project.repositories(cx).values().next().cloned())
        }) else {
            return;
        };
        CommitView::open(
            commit_sha,
            repo.downgrade(),
            self.workspace.clone(),
            None,
            None,
            window,
            cx,
        );
    }

    fn move_commit_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let total = self.filtered_commit_indices.len();
        if total == 0 {
            return;
        }
        let current_pos = self
            .selected_sha
            .as_ref()
            .and_then(|sha| {
                self.filtered_commit_indices
                    .iter()
                    .position(|&ix| self.commits[ix].sha == *sha)
            })
            .unwrap_or(0);
        let next_pos = if delta < 0 {
            current_pos.saturating_sub(delta.unsigned_abs())
        } else {
            (current_pos + delta as usize).min(total - 1)
        };
        let next_sha = self.commits[self.filtered_commit_indices[next_pos]]
            .sha
            .clone();
        self.commits_scroll_handle
            .scroll_to_item(next_pos, gpui::ScrollStrategy::Center);
        self.select_commit(Some(next_sha), cx);
    }

    fn build_branch_tree_rows(&self, cx: &App) -> Vec<BranchTreeRow> {
        let query = self.branch_search_editor.read(cx).text(cx).trim().to_lowercase();
        let mut rows = Vec::new();

        if query.is_empty() || "head (current branch)".contains(&query) {
            rows.push(BranchTreeRow::Special {
                label: "HEAD (Current Branch)".to_string(),
                filter: BranchFilter::Head,
                icon: IconName::GitBranch,
            });
        }
        if query.is_empty() || "all branches".contains(&query) {
            rows.push(BranchTreeRow::Special {
                label: "All Branches".to_string(),
                filter: BranchFilter::All,
                icon: IconName::ListTree,
            });
        }

        // Local branches
        let local_filtered: Vec<&RefEntry> = self
            .refs
            .local_branches
            .iter()
            .filter(|b| query.is_empty() || b.short_name.to_lowercase().contains(&query))
            .collect();
        let local_expanded = !query.is_empty() || !self.collapsed_sections.contains("local");
        rows.push(BranchTreeRow::SectionHeader {
            key: "local".to_string(),
            label: "Local".to_string(),
            expanded: local_expanded,
            count: local_filtered.len(),
        });
        if local_expanded {
            append_grouped_refs(
                &local_filtered,
                "local",
                false,
                !query.is_empty(),
                &self.collapsed_branch_folders,
                &mut rows,
            );
        }

        // Remote branches
        let remote_filtered: Vec<&RefEntry> = self
            .refs
            .remote_branches
            .iter()
            .filter(|b| query.is_empty() || b.short_name.to_lowercase().contains(&query))
            .collect();
        let remote_expanded = !query.is_empty() || !self.collapsed_sections.contains("remote");
        rows.push(BranchTreeRow::SectionHeader {
            key: "remote".to_string(),
            label: "Remote".to_string(),
            expanded: remote_expanded,
            count: remote_filtered.len(),
        });
        if remote_expanded {
            append_grouped_refs(
                &remote_filtered,
                "remote",
                false,
                !query.is_empty(),
                &self.collapsed_branch_folders,
                &mut rows,
            );
        }

        // Tags
        let tags_filtered: Vec<&RefEntry> = self
            .refs
            .tags
            .iter()
            .filter(|t| query.is_empty() || t.short_name.to_lowercase().contains(&query))
            .collect();
        let tags_expanded = !query.is_empty() || !self.collapsed_sections.contains("tags");
        rows.push(BranchTreeRow::SectionHeader {
            key: "tags".to_string(),
            label: "Tags".to_string(),
            expanded: tags_expanded,
            count: tags_filtered.len(),
        });
        if tags_expanded {
            for tag in tags_filtered {
                rows.push(BranchTreeRow::Branch {
                    entry: tag.clone(),
                    display_name: tag.short_name.clone(),
                    depth: 1,
                    is_tag: true,
                });
            }
        }

        rows
    }

    fn render_header(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let (panel_bg, border_color, border_selected, tab_active_bg, ghost_hover) = {
            let colors = cx.theme().colors();
            (
                colors.panel_background,
                colors.border,
                colors.border_selected,
                colors.tab_active_background,
                colors.ghost_element_hover,
            )
        };
        let active_tab = self.active_tab;
        let console_count = self.console_entries.len();
        let worktree_count = self.worktrees.len();
        let workspace = self.workspace.clone();

        let render_tab_pill = |id: &'static str,
                               label: String,
                               tab: GitLogTab,
                               cx: &mut Context<Self>| {
            let is_active = active_tab == tab;
            div()
                .id(id)
                .h(px(26.))
                .px_2p5()
                .rounded(px(6.))
                .border_1()
                .border_color(if is_active {
                    border_selected
                } else {
                    gpui::transparent_black()
                })
                .bg(if is_active {
                    tab_active_bg
                } else {
                    gpui::transparent_black()
                })
                .when(!is_active, |this| {
                    this.hover(|s| s.bg(ghost_hover))
                })
                .cursor_pointer()
                .flex()
                .items_center()
                .on_click(cx.listener(move |this, _, _, cx| {
                    if this.active_tab != tab {
                        this.active_tab = tab;
                        if tab == GitLogTab::Worktrees {
                            this.load_worktrees(cx);
                        }
                        cx.notify();
                    }
                }))
                .child(
                    Label::new(label)
                        .size(LabelSize::Small)
                        .weight(if is_active {
                            gpui::FontWeight::MEDIUM
                        } else {
                            gpui::FontWeight::NORMAL
                        })
                        .color(if is_active {
                            Color::Default
                        } else {
                            Color::Muted
                        }),
                )
        };

        let console_label = if console_count > 0 {
            format!("Console ({console_count})")
        } else {
            "Console".to_string()
        };
        let worktrees_label = if worktree_count > 1 {
            format!("Worktrees ({worktree_count})")
        } else {
            "Worktrees".to_string()
        };

        h_flex()
            .w_full()
            .h(px(36.))
            .px_3()
            .gap_2()
            .items_center()
            .justify_between()
            .bg(panel_bg)
            .border_b_1()
            .border_color(border_color)
            .child(
                h_flex()
                    .gap_1p5()
                    .items_center()
                    .child(
                        Label::new("Git")
                            .size(LabelSize::Small)
                            .weight(gpui::FontWeight::SEMIBOLD)
                            .color(Color::Default),
                    )
                    .child(div().w(px(6.)))
                    .child(render_tab_pill("git-tab-log", "Log".to_string(), GitLogTab::Log, cx))
                    .child(render_tab_pill(
                        "git-tab-console",
                        console_label,
                        GitLogTab::Console,
                        cx,
                    ))
                    .child(render_tab_pill(
                        "git-tab-worktrees",
                        worktrees_label,
                        GitLogTab::Worktrees,
                        cx,
                    )),
            )
            .child(
                h_flex()
                    .gap_1()
                    .items_center()
                    .when_some(self.repo_root.as_ref(), |this, root| {
                        let name = root
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("repo")
                            .to_string();
                        this.child(
                            Label::new(name)
                                .size(LabelSize::XSmall)
                                .color(Color::Muted),
                        )
                    })
                    .child(
                        IconButton::new("git-log-refresh", IconName::RotateCw)
                            .icon_size(IconSize::Small)
                            .tooltip(Tooltip::text("Refresh Git Log"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.sync_active_repository(cx);
                                this.refresh_all(cx);
                            })),
                    )
                    .child(
                        IconButton::new("git-log-hide", IconName::Dash)
                            .icon_size(IconSize::Small)
                            .tooltip(Tooltip::text("Hide (Shift+Escape)"))
                            .on_click(move |_, window, cx| {
                                if let Some(ws) = workspace.upgrade() {
                                    ws.update(cx, |ws, cx| {
                                        ws.toggle_dock(DockPosition::Bottom, window, cx);
                                        ws.focus_active_editor(window, cx);
                                    });
                                }
                            }),
                    ),
            )
    }

    fn render_branches_pane(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors();
        let rows = self.build_branch_tree_rows(cx);
        let has_branch_query = !self.branch_search_editor.read(cx).text(cx).trim().is_empty();

        v_flex()
            .w(px(230.))
            .flex_none()
            .h_full()
            .min_h_0()
            .border_r_1()
            .border_color(colors.border)
            .bg(colors.panel_background)
            .child(
                div()
                    .w_full()
                    .px_2()
                    .py_1p5()
                    .border_b_1()
                    .border_color(colors.border)
                    .child(
                        h_flex()
                            .w_full()
                            .h(px(26.))
                            .px_2()
                            .gap_1p5()
                            .items_center()
                            .rounded(px(6.))
                            .bg(colors.background)
                            .border_1()
                            .border_color(colors.border_variant)
                            .child(
                                Icon::new(IconName::MagnifyingGlass)
                                    .size(IconSize::XSmall)
                                    .color(Color::Muted),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(self.branch_search_editor.clone()),
                            )
                            .when(has_branch_query, |this| {
                                this.child(
                                    IconButton::new("git-branch-search-clear", IconName::Close)
                                        .icon_size(IconSize::XSmall)
                                        .tooltip(Tooltip::text("Clear branch filter"))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.branch_search_editor.update(cx, |ed, cx| {
                                                ed.set_text("", window, cx);
                                            });
                                            cx.notify();
                                        })),
                                )
                            }),
                    ),
            )
            .child(
                v_flex()
                    .id("git-log-branches-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.branch_scroll_handle)
                    .py_1()
                    .children(rows.into_iter().enumerate().map(|(ix, row)| {
                        self.render_branch_row(ix, row, cx)
                    })),
            )
    }

    fn render_branch_row(
        &self,
        ix: usize,
        row: BranchTreeRow,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let colors = cx.theme().colors();
        match row {
            BranchTreeRow::Special {
                label,
                filter,
                icon,
            } => {
                let selected = self.selected_filter == filter;
                let filter_click = filter.clone();
                let is_head_row = filter == BranchFilter::Head;
                h_flex()
                    .id(("git-log-special", ix))
                    .w_full()
                    .h(px(24.))
                    .px_2()
                    .gap_1p5()
                    .items_center()
                    .cursor_pointer()
                    .when(selected, |s| s.bg(colors.element_selected))
                    .hover(|s| s.bg(colors.element_hover))
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                            if is_head_row {
                                cx.stop_propagation();
                                if let Some(head_entry) = this
                                    .refs
                                    .local_branches
                                    .iter()
                                    .find(|b| b.is_head)
                                    .cloned()
                                {
                                    this.deploy_branch_context_menu(
                                        head_entry,
                                        event.position,
                                        window,
                                        cx,
                                    );
                                }
                            }
                        }),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.select_branch_filter(filter_click.clone(), cx);
                    }))
                    .child(
                        Icon::new(icon)
                            .size(IconSize::XSmall)
                            .color(if selected {
                                Color::Accent
                            } else {
                                Color::Muted
                            }),
                    )
                    .child(
                        Label::new(label)
                            .size(LabelSize::Small)
                            .color(if selected {
                                Color::Default
                            } else {
                                Color::Muted
                            })
                            .truncate(),
                    )
                    .into_any_element()
            }
            BranchTreeRow::SectionHeader {
                key,
                label,
                expanded,
                count,
            } => {
                let key_click = key.clone();
                h_flex()
                    .id(("git-log-section", ix))
                    .w_full()
                    .h(px(24.))
                    .px_1p5()
                    .gap_1()
                    .items_center()
                    .cursor_pointer()
                    .hover(|s| s.bg(colors.element_hover))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if this.collapsed_sections.contains(&key_click) {
                            this.collapsed_sections.remove(&key_click);
                        } else {
                            this.collapsed_sections.insert(key_click.clone());
                        }
                        cx.notify();
                    }))
                    .child(
                        Icon::new(if expanded {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        })
                        .size(IconSize::XSmall)
                        .color(Color::Muted),
                    )
                    .child(
                        Label::new(label)
                            .size(LabelSize::Small)
                            .weight(gpui::FontWeight::MEDIUM),
                    )
                    .child(
                        Label::new(format!("{count}"))
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    )
                    .into_any_element()
            }
            BranchTreeRow::Folder {
                key,
                label,
                depth,
                expanded,
            } => {
                let key_click = key.clone();
                let indent = px((depth as f32) * 14.0 + 6.0);
                h_flex()
                    .id(("git-log-bfolder", ix))
                    .w_full()
                    .h(px(24.))
                    .pl(indent)
                    .pr_2()
                    .gap_1()
                    .items_center()
                    .cursor_pointer()
                    .hover(|s| s.bg(colors.element_hover))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if this.collapsed_branch_folders.contains(&key_click) {
                            this.collapsed_branch_folders.remove(&key_click);
                        } else {
                            this.collapsed_branch_folders.insert(key_click.clone());
                        }
                        cx.notify();
                    }))
                    .child(
                        Icon::new(if expanded {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        })
                        .size(IconSize::XSmall)
                        .color(Color::Muted),
                    )
                    .child(
                        Icon::new(if expanded {
                            IconName::FolderOpen
                        } else {
                            IconName::Folder
                        })
                        .size(IconSize::XSmall)
                        .color(Color::Muted),
                    )
                    .child(Label::new(label).size(LabelSize::Small).truncate())
                    .into_any_element()
            }
            BranchTreeRow::Branch {
                entry,
                display_name,
                depth,
                is_tag,
            } => {
                let target_filter = BranchFilter::Ref(entry.short_name.clone());
                let selected = self.selected_filter == target_filter
                    || (entry.is_head && self.selected_filter == BranchFilter::Head);
                let indent = px((depth as f32) * 14.0 + 18.0);
                let track_badge = match (entry.ahead, entry.behind) {
                    (0, 0) => None,
                    (a, 0) => Some(format!("↑{a}")),
                    (0, b) => Some(format!("↓{b}")),
                    (a, b) => Some(format!("↑{a} ↓{b}")),
                };

                let entry_for_menu = entry.clone();
                h_flex()
                    .id(("git-log-branch", ix))
                    .w_full()
                    .h(px(24.))
                    .pl(indent)
                    .pr_2()
                    .gap_1p5()
                    .items_center()
                    .cursor_pointer()
                    .when(selected, |s| s.bg(colors.element_selected))
                    .hover(|s| s.bg(colors.element_hover))
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            this.deploy_branch_context_menu(
                                entry_for_menu.clone(),
                                event.position,
                                window,
                                cx,
                            );
                        }),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.select_branch_filter(target_filter.clone(), cx);
                    }))
                    .child(
                        Icon::new(if is_tag {
                            IconName::Bookmark
                        } else {
                            IconName::GitBranch
                        })
                        .size(IconSize::XSmall)
                        .color(if entry.is_head {
                            Color::Created
                        } else if selected {
                            Color::Accent
                        } else {
                            Color::Muted
                        }),
                    )
                    .child(
                        div().flex_1().min_w_0().child(
                            Label::new(display_name)
                                .size(LabelSize::Small)
                                .weight(if entry.is_head {
                                    gpui::FontWeight::SEMIBOLD
                                } else {
                                    gpui::FontWeight::NORMAL
                                })
                                .truncate(),
                        ),
                    )
                    .when_some(track_badge, |this, badge| {
                        this.child(
                            Label::new(badge)
                                .size(LabelSize::XSmall)
                                .color(Color::Accent),
                        )
                    })
                    .into_any_element()
            }
        }
    }

    fn render_commits_pane(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors();
        let count = self.filtered_commit_indices.len();

        let list_content: gpui::AnyElement = if self.repo_root.is_none() {
            v_flex()
                .flex_1()
                .items_center()
                .justify_center()
                .gap_1()
                .child(
                    Label::new("No Git repository found in this project")
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
                .into_any_element()
        } else if self.loading_commits && count == 0 {
            v_flex()
                .flex_1()
                .items_center()
                .justify_center()
                .child(
                    Label::new("Loading commit history…")
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
                .into_any_element()
        } else if count == 0 {
            v_flex()
                .flex_1()
                .items_center()
                .justify_center()
                .child(
                    Label::new("No matching commits")
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
                .into_any_element()
        } else {
            let view = cx.entity();
            uniform_list(
                "git-log-commits-list",
                count,
                move |range, _window, cx| {
                    let panel = view.read(cx);
                    let colors = cx.theme().colors();
                    let mut items = Vec::with_capacity(range.len());
                    for row_ix in range {
                        let commit_ix = panel.filtered_commit_indices[row_ix];
                        let commit = &panel.commits[commit_ix];
                        let is_selected = panel.selected_sha.as_deref() == Some(commit.sha.as_str());
                        let sha_click = commit.sha.clone();
                        let sha_dbl = commit.sha.clone();
                        let commit_for_menu = commit.clone();
                        let dot_color = lane_color(commit.color_ix);
                        let is_merge = commit.parents.len() > 1;
                        let date_str = format_phpstorm_date(commit.timestamp);
                        let lane_offset = px((commit.lane.min(3) as f32) * 8.0);
                        let view_click = view.clone();
                        let view_right_click = view.clone();

                        let row = h_flex()
                            .id(("git-log-commit-row", row_ix))
                            .w_full()
                            .h(px(24.))
                            .px_2()
                            .gap_2()
                            .items_center()
                            .cursor_pointer()
                            .when(is_selected, |s| s.bg(colors.element_selected))
                            .hover(|s| s.bg(colors.element_hover))
                            .on_mouse_down(
                                MouseButton::Right,
                                move |event: &MouseDownEvent, window, cx| {
                                    cx.stop_propagation();
                                    view_right_click.update(cx, |this, cx| {
                                        this.deploy_commit_context_menu(
                                            commit_for_menu.clone(),
                                            row_ix,
                                            event.position,
                                            window,
                                            cx,
                                        );
                                    });
                                },
                            )
                            .on_mouse_down(
                                MouseButton::Left,
                                move |event: &MouseDownEvent, window, cx| {
                                    if event.click_count >= 2 {
                                        view_click.update(cx, |this, cx| {
                                            this.open_full_commit_diff(
                                                sha_dbl.clone(),
                                                window,
                                                cx,
                                            );
                                        });
                                    } else {
                                        view_click.update(cx, |this, cx| {
                                            this.select_commit(Some(sha_click.clone()), cx);
                                        });
                                    }
                                },
                            )
                            // Graph lane rail + dot
                            .child(
                                div()
                                    .w(px(30.))
                                    .h_full()
                                    .flex_none()
                                    .relative()
                                    .child(
                                        // Continuous vertical rail line
                                        div()
                                            .absolute()
                                            .left(px(9.) + lane_offset)
                                            .top_0()
                                            .bottom_0()
                                            .w(px(2.))
                                            .bg(dot_color.opacity(0.45)),
                                    )
                                    .child(
                                        // Commit node dot
                                        div()
                                            .absolute()
                                            .left(px(6.) + lane_offset)
                                            .top(px(8.))
                                            .w(px(8.))
                                            .h(px(8.))
                                            .rounded_full()
                                            .bg(dot_color)
                                            .when(is_merge, |d| {
                                                d.border_1().border_color(colors.background)
                                            }),
                                    ),
                            )
                            // Commit subject + inline ref badges
                            .child(
                                h_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_1()
                                    .items_center()
                                    .overflow_hidden()
                                    .children(commit.decorations.iter().take(3).map(|dec| {
                                        let (bg, fg) = match dec.kind {
                                            DecorationKind::Head => (
                                                colors.element_active,
                                                Color::Created,
                                            ),
                                            DecorationKind::LocalBranch => (
                                                colors.element_background,
                                                Color::Accent,
                                            ),
                                            DecorationKind::RemoteBranch => (
                                                colors.element_background,
                                                Color::Muted,
                                            ),
                                            DecorationKind::Tag => (
                                                colors.element_background,
                                                Color::Warning,
                                            ),
                                        };
                                        div()
                                            .flex_none()
                                            .px_1()
                                            .rounded_sm()
                                            .bg(bg)
                                            .border_1()
                                            .border_color(colors.border_variant)
                                            .child(
                                                Label::new(dec.label.clone())
                                                    .size(LabelSize::XSmall)
                                                    .color(fg),
                                            )
                                    }))
                                    .child(
                                        div().flex_1().min_w_0().child(
                                            Label::new(commit.subject.clone())
                                                .size(LabelSize::Small)
                                                .truncate(),
                                        ),
                                    ),
                            )
                            // Author column
                            .child(
                                div().w(px(105.)).flex_none().overflow_hidden().child(
                                    Label::new(commit.author_name.clone())
                                        .size(LabelSize::Small)
                                        .color(Color::Muted)
                                        .truncate(),
                                ),
                            )
                            // Date column
                            .child(
                                div()
                                    .w(px(118.))
                                    .flex_none()
                                    .flex()
                                    .justify_end()
                                    .child(
                                        Label::new(date_str)
                                            .size(LabelSize::Small)
                                            .color(Color::Muted),
                                    ),
                            );

                        items.push(row);
                    }
                    items
                },
            )
            .flex_1()
            .min_h_0()
            .track_scroll(&self.commits_scroll_handle)
            .into_any_element()
        };

        let has_search_query = !self.commit_search_editor.read(cx).text(cx).trim().is_empty();
        let has_any_filter = self.has_active_filters(cx);
        let branch_filtered = self.selected_filter != BranchFilter::All;
        let branch_chip_label = self
            .selected_filter
            .chip_label(self.refs.current_branch.as_deref());
        let user_label = self
            .selected_author
            .as_ref()
            .map(|a| format!("User: {a}"))
            .unwrap_or_else(|| "User".to_string());
        let user_active = self.selected_author.is_some();
        let date_label = if self.selected_date == DateFilter::All {
            "Date".to_string()
        } else {
            format!("Date: {}", self.selected_date.label())
        };
        let date_active = self.selected_date != DateFilter::All;
        let path_label = self
            .selected_path
            .as_ref()
            .map(|p| format!("Paths: {p}"))
            .unwrap_or_else(|| "Paths".to_string());
        let path_active = self.selected_path.is_some();

        let use_regex = self.use_regex;
        let match_case = self.match_case;
        let show_path_input = self.show_path_input;

        // Branch filter popover
        let panel_weak_branch = cx.entity().downgrade();
        let branch_local_list: Vec<String> = self
            .refs
            .local_branches
            .iter()
            .take(20)
            .map(|b| b.short_name.clone())
            .collect();
        let branch_popover = PopoverMenu::new("git-log-branch-filter")
            .anchor(Anchor::TopLeft)
            .attach(Anchor::BottomLeft)
            .trigger_with_tooltip(
                Button::new("git-log-branch-filter-btn", branch_chip_label)
                    .size(ButtonSize::Compact)
                    .style(if branch_filtered {
                        ButtonStyle::Tinted(ui::TintColor::Accent)
                    } else {
                        ButtonStyle::Subtle
                    })
                    .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::XSmall)),
                Tooltip::text("Filter by Branch"),
            )
            .menu(move |window, cx| {
                let pw = panel_weak_branch.clone();
                let branches = branch_local_list.clone();
                Some(ContextMenu::build(window, cx, move |mut menu, _, _| {
                    let pw_all = pw.clone();
                    menu = menu.entry("All Branches", None, move |_, cx| {
                        if let Some(p) = pw_all.upgrade() {
                            p.update(cx, |p, cx| p.select_branch_filter(BranchFilter::All, cx));
                        }
                    });
                    let pw_head = pw.clone();
                    menu = menu.entry("HEAD (Current Branch)", None, move |_, cx| {
                        if let Some(p) = pw_head.upgrade() {
                            p.update(cx, |p, cx| p.select_branch_filter(BranchFilter::Head, cx));
                        }
                    });
                    if !branches.is_empty() {
                        menu = menu.separator();
                        for name in branches {
                            let pw_b = pw.clone();
                            let branch_name = name.clone();
                            menu = menu.entry(name, None, move |_, cx| {
                                if let Some(p) = pw_b.upgrade() {
                                    p.update(cx, |p, cx| {
                                        p.select_branch_filter(
                                            BranchFilter::Ref(branch_name.clone()),
                                            cx,
                                        );
                                    });
                                }
                            });
                        }
                    }
                    menu
                }))
            });

        // User / Author filter popover
        let panel_weak_user = cx.entity().downgrade();
        let authors_list: Vec<String> = self.available_authors.iter().take(30).cloned().collect();
        let user_popover = PopoverMenu::new("git-log-user-filter")
            .anchor(Anchor::TopLeft)
            .attach(Anchor::BottomLeft)
            .trigger_with_tooltip(
                Button::new("git-log-user-filter-btn", user_label)
                    .size(ButtonSize::Compact)
                    .style(if user_active {
                        ButtonStyle::Tinted(ui::TintColor::Accent)
                    } else {
                        ButtonStyle::Subtle
                    })
                    .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::XSmall)),
                Tooltip::text("Filter by Author"),
            )
            .menu(move |window, cx| {
                let pw = panel_weak_user.clone();
                let authors = authors_list.clone();
                Some(ContextMenu::build(window, cx, move |mut menu, _, _| {
                    let pw_all = pw.clone();
                    menu = menu.entry("All Users", None, move |_, cx| {
                        if let Some(p) = pw_all.upgrade() {
                            p.update(cx, |p, cx| {
                                if p.selected_author.is_some() {
                                    p.selected_author = None;
                                    p.load_commits(cx);
                                }
                            });
                        }
                    });
                    if !authors.is_empty() {
                        menu = menu.separator();
                        for author in authors {
                            let pw_a = pw.clone();
                            let author_val = author.clone();
                            menu = menu.entry(author, None, move |_, cx| {
                                if let Some(p) = pw_a.upgrade() {
                                    p.update(cx, |p, cx| {
                                        p.selected_author = Some(author_val.clone());
                                        p.load_commits(cx);
                                    });
                                }
                            });
                        }
                    }
                    menu
                }))
            });

        // Date filter popover
        let panel_weak_date = cx.entity().downgrade();
        let date_popover = PopoverMenu::new("git-log-date-filter")
            .anchor(Anchor::TopLeft)
            .attach(Anchor::BottomLeft)
            .trigger_with_tooltip(
                Button::new("git-log-date-filter-btn", date_label)
                    .size(ButtonSize::Compact)
                    .style(if date_active {
                        ButtonStyle::Tinted(ui::TintColor::Accent)
                    } else {
                        ButtonStyle::Subtle
                    })
                    .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::XSmall)),
                Tooltip::text("Filter by Date"),
            )
            .menu(move |window, cx| {
                let pw = panel_weak_date.clone();
                Some(ContextMenu::build(window, cx, move |mut menu, _, _| {
                    for opt in DateFilter::ALL_OPTIONS {
                        let pw_d = pw.clone();
                        menu = menu.entry(opt.label(), None, move |_, cx| {
                            if let Some(p) = pw_d.upgrade() {
                                p.update(cx, |p, cx| {
                                    if p.selected_date != opt {
                                        p.selected_date = opt;
                                        p.load_commits(cx);
                                    }
                                });
                            }
                        });
                    }
                    menu
                }))
            });

        // Paths filter popover
        let panel_weak_paths = cx.entity().downgrade();
        let top_paths = self.top_level_paths.clone();
        let paths_popover = PopoverMenu::new("git-log-paths-filter")
            .anchor(Anchor::TopLeft)
            .attach(Anchor::BottomLeft)
            .trigger_with_tooltip(
                Button::new("git-log-paths-filter-btn", path_label)
                    .size(ButtonSize::Compact)
                    .style(if path_active {
                        ButtonStyle::Tinted(ui::TintColor::Accent)
                    } else {
                        ButtonStyle::Subtle
                    })
                    .end_icon(Icon::new(IconName::ChevronDown).size(IconSize::XSmall)),
                Tooltip::text("Filter by Path"),
            )
            .menu(move |window, cx| {
                let pw = panel_weak_paths.clone();
                let paths = top_paths.clone();
                Some(ContextMenu::build(window, cx, move |mut menu, _, _| {
                    let pw_all = pw.clone();
                    menu = menu.entry("All Paths", None, move |window, cx| {
                        if let Some(p) = pw_all.upgrade() {
                            p.update(cx, |p, cx| {
                                p.show_path_input = false;
                                p.path_filter_editor
                                    .update(cx, |ed, cx| ed.set_text("", window, cx));
                                if p.selected_path.is_some() {
                                    p.selected_path = None;
                                    p.load_commits(cx);
                                }
                            });
                        }
                    });
                    let pw_custom = pw.clone();
                    menu = menu.entry("Select Custom Path…", None, move |window, cx| {
                        if let Some(p) = pw_custom.upgrade() {
                            p.update(cx, |p, cx| {
                                p.show_path_input = true;
                                let fh = p.path_filter_editor.read(cx).focus_handle(cx);
                                window.focus(&fh, cx);
                                cx.notify();
                            });
                        }
                    });
                    if !paths.is_empty() {
                        menu = menu.separator();
                        for dir in paths {
                            let pw_dir = pw.clone();
                            let dir_val = dir.clone();
                            menu = menu.entry(dir, None, move |window, cx| {
                                if let Some(p) = pw_dir.upgrade() {
                                    p.update(cx, |p, cx| {
                                        p.selected_path = Some(dir_val.clone());
                                        p.path_filter_editor.update(cx, |ed, cx| {
                                            ed.set_text(dir_val.clone(), window, cx);
                                        });
                                        p.load_commits(cx);
                                    });
                                }
                            });
                        }
                    }
                    menu
                }))
            });

        v_flex()
            .flex_1()
            .min_w(px(340.))
            .h_full()
            .min_h_0()
            .border_r_1()
            .border_color(colors.border)
            .bg(colors.editor_background)
            .child(
                v_flex()
                    .w_full()
                    .border_b_1()
                    .border_color(colors.border)
                    .child(
                        h_flex()
                            .w_full()
                            .px_2()
                            .py_1p5()
                            .gap_1p5()
                            .items_center()
                            .justify_between()
                            // Search input box with inline Regex (.*) and Match Case (Cc)
                            .child(
                                h_flex()
                                    .flex_1()
                                    .min_w(px(160.))
                                    .max_w(px(300.))
                                    .h(px(26.))
                                    .px_2()
                                    .gap_1()
                                    .items_center()
                                    .rounded(px(6.))
                                    .bg(colors.background)
                                    .border_1()
                                    .border_color(colors.border_variant)
                                    .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                                        if event.keystroke.key == "enter" {
                                            cx.stop_propagation();
                                            this.run_full_history_search(cx);
                                        }
                                    }))
                                    .child(
                                        Icon::new(IconName::MagnifyingGlass)
                                            .size(IconSize::XSmall)
                                            .color(Color::Muted),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .child(self.commit_search_editor.clone()),
                                    )
                                    .child(
                                        div()
                                            .id("git-log-regex-toggle")
                                            .px_1()
                                            .h(px(18.))
                                            .rounded(px(4.))
                                            .cursor_pointer()
                                            .flex()
                                            .items_center()
                                            .when(use_regex, |s| s.bg(colors.element_selected))
                                            .when(!use_regex, |s| {
                                                s.hover(|h| h.bg(colors.ghost_element_hover))
                                            })
                                            .tooltip(Tooltip::text("Regex (.*)"))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.use_regex = !this.use_regex;
                                                if this.grep_in_git_history {
                                                    this.load_commits(cx);
                                                } else {
                                                    this.rebuild_commit_filter(cx);
                                                    cx.notify();
                                                }
                                            }))
                                            .child(
                                                Label::new(".*")
                                                    .size(LabelSize::XSmall)
                                                    .color(if use_regex {
                                                        Color::Accent
                                                    } else {
                                                        Color::Muted
                                                    }),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .id("git-log-case-toggle")
                                            .px_1()
                                            .h(px(18.))
                                            .rounded(px(4.))
                                            .cursor_pointer()
                                            .flex()
                                            .items_center()
                                            .when(match_case, |s| s.bg(colors.element_selected))
                                            .when(!match_case, |s| {
                                                s.hover(|h| h.bg(colors.ghost_element_hover))
                                            })
                                            .tooltip(Tooltip::text("Match Case (Cc)"))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.match_case = !this.match_case;
                                                if this.grep_in_git_history {
                                                    this.load_commits(cx);
                                                } else {
                                                    this.rebuild_commit_filter(cx);
                                                    cx.notify();
                                                }
                                            }))
                                            .child(
                                                Label::new("Cc")
                                                    .size(LabelSize::XSmall)
                                                    .color(if match_case {
                                                        Color::Accent
                                                    } else {
                                                        Color::Muted
                                                    }),
                                            ),
                                    )
                                    .when(has_search_query, |this| {
                                        this.child(
                                            IconButton::new(
                                                "git-commit-search-clear",
                                                IconName::Close,
                                            )
                                            .icon_size(IconSize::XSmall)
                                            .tooltip(Tooltip::text("Clear text search"))
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.commit_search_editor.update(cx, |ed, cx| {
                                                    ed.set_text("", window, cx);
                                                });
                                                if this.grep_in_git_history {
                                                    this.grep_in_git_history = false;
                                                    this.load_commits(cx);
                                                } else {
                                                    this.rebuild_commit_filter(cx);
                                                    cx.notify();
                                                }
                                            })),
                                        )
                                    }),
                            )
                            // Filter dropdown chips: Branch, User, Date, Paths
                            .child(
                                h_flex()
                                    .gap_1()
                                    .items_center()
                                    .overflow_x_hidden()
                                    .child(branch_popover)
                                    .when(branch_filtered, |this| {
                                        this.child(
                                            IconButton::new(
                                                "git-branch-chip-clear",
                                                IconName::Close,
                                            )
                                            .icon_size(IconSize::XSmall)
                                            .tooltip(Tooltip::text("Show All Branches"))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.select_branch_filter(BranchFilter::All, cx);
                                            })),
                                        )
                                    })
                                    .child(user_popover)
                                    .child(date_popover)
                                    .child(paths_popover)
                                    .when(has_any_filter, |this| {
                                        this.child(
                                            Button::new("git-clear-all-filters", "Clear")
                                                .size(ButtonSize::Compact)
                                                .style(ButtonStyle::Subtle)
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.clear_all_filters(window, cx);
                                                })),
                                        )
                                    }),
                            )
                            .child(
                                Label::new(format!("{count}"))
                                    .size(LabelSize::XSmall)
                                    .color(Color::Muted),
                            ),
                    )
                    .when(show_path_input || path_active, |this| {
                        this.child(
                            h_flex()
                                .w_full()
                                .px_2()
                                .pb_1p5()
                                .gap_1p5()
                                .items_center()
                                .child(
                                    h_flex()
                                        .flex_1()
                                        .h(px(24.))
                                        .px_2()
                                        .gap_1()
                                        .items_center()
                                        .rounded(px(6.))
                                        .bg(colors.background)
                                        .border_1()
                                        .border_color(colors.border_variant)
                                        .on_key_down(cx.listener(
                                            |this, event: &KeyDownEvent, _, cx| {
                                                if event.keystroke.key == "enter" {
                                                    cx.stop_propagation();
                                                    this.apply_path_filter_from_editor(cx);
                                                }
                                            },
                                        ))
                                        .child(
                                            Icon::new(IconName::Folder)
                                                .size(IconSize::XSmall)
                                                .color(Color::Muted),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .child(self.path_filter_editor.clone()),
                                        ),
                                )
                                .child(
                                    Button::new("git-apply-path-filter", "Apply")
                                        .size(ButtonSize::Compact)
                                        .style(ButtonStyle::Tinted(ui::TintColor::Accent))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.apply_path_filter_from_editor(cx);
                                        })),
                                )
                                .child(
                                    IconButton::new("git-close-path-filter", IconName::Close)
                                        .icon_size(IconSize::XSmall)
                                        .tooltip(Tooltip::text("Clear path filter"))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.show_path_input = false;
                                            this.path_filter_editor
                                                .update(cx, |ed, cx| ed.set_text("", window, cx));
                                            if this.selected_path.is_some() {
                                                this.selected_path = None;
                                                this.load_commits(cx);
                                            } else {
                                                cx.notify();
                                            }
                                        })),
                                ),
                        )
                    }),
            )
            .child(list_content)
    }

    fn render_console_tab(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors();
        let entries = self.console_entries.clone();

        v_flex()
            .flex_1()
            .min_h_0()
            .w_full()
            .bg(colors.editor_background)
            .child(
                h_flex()
                    .w_full()
                    .h(px(30.))
                    .px_3()
                    .justify_between()
                    .items_center()
                    .border_b_1()
                    .border_color(colors.border)
                    .child(
                        Label::new(format!("Git Command Console ({} entries)", entries.len()))
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    )
                    .child(
                        Button::new("git-console-clear", "Clear")
                            .size(ButtonSize::Compact)
                            .style(ButtonStyle::Subtle)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.console_entries.clear();
                                cx.notify();
                            })),
                    ),
            )
            .child(
                v_flex()
                    .id("git-console-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.console_scroll_handle)
                    .p_3()
                    .gap_2()
                    .when(entries.is_empty(), |this| {
                        this.child(
                            Label::new("No Git commands executed yet.")
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        )
                    })
                    .children(entries.into_iter().rev().enumerate().map(|(ix, entry)| {
                        v_flex()
                            .id(("git-console-row", ix))
                            .p_2()
                            .rounded(px(6.))
                            .bg(colors.panel_background)
                            .border_1()
                            .border_color(colors.border)
                            .gap_1()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .child(
                                        Label::new(entry.timestamp)
                                            .size(LabelSize::XSmall)
                                            .color(Color::Muted),
                                    )
                                    .child(
                                        Label::new(entry.command)
                                            .size(LabelSize::Small)
                                            .weight(gpui::FontWeight::MEDIUM)
                                            .color(if entry.is_error {
                                                Color::Error
                                            } else {
                                                Color::Accent
                                            }),
                                    ),
                            )
                            .when(!entry.output.is_empty(), |this| {
                                this.child(
                                    Label::new(entry.output)
                                        .size(LabelSize::XSmall)
                                        .color(if entry.is_error {
                                            Color::Error
                                        } else {
                                            Color::Muted
                                        }),
                                )
                            })
                    })),
            )
    }

    fn render_worktrees_tab(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors();
        let worktrees = self.worktrees.clone();
        let loading = self.loading_worktrees;

        v_flex()
            .flex_1()
            .min_h_0()
            .w_full()
            .bg(colors.editor_background)
            .child(
                h_flex()
                    .w_full()
                    .h(px(30.))
                    .px_3()
                    .justify_between()
                    .items_center()
                    .border_b_1()
                    .border_color(colors.border)
                    .child(
                        Label::new(format!("Git Worktrees ({})", worktrees.len()))
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .child(
                                Button::new("git-worktrees-prune", "Prune")
                                    .size(ButtonSize::Compact)
                                    .style(ButtonStyle::Subtle)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.run_git_log_action(
                                            vec!["worktree".into(), "prune".into()],
                                            "Pruned stale worktrees".into(),
                                            "Prune Worktrees",
                                            window,
                                            cx,
                                        );
                                        this.load_worktrees(cx);
                                    })),
                            )
                            .child(
                                Button::new("git-worktrees-refresh", "Refresh")
                                    .size(ButtonSize::Compact)
                                    .style(ButtonStyle::Subtle)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.load_worktrees(cx);
                                    })),
                            ),
                    ),
            )
            .child(
                v_flex()
                    .id("git-worktrees-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.worktrees_scroll_handle)
                    .p_3()
                    .gap_2()
                    .when(loading && worktrees.is_empty(), |this| {
                        this.child(
                            Label::new("Loading worktrees…")
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        )
                    })
                    .when(!loading && worktrees.is_empty(), |this| {
                        this.child(
                            Label::new("No worktrees found.")
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        )
                    })
                    .children(worktrees.into_iter().enumerate().map(|(ix, wt)| {
                        let wt_path_remove = wt.path.clone();
                        let wt_path_copy = wt.path.clone();
                        let branch_label = wt
                            .branch
                            .clone()
                            .unwrap_or_else(|| {
                                if wt.is_bare {
                                    "(bare)".to_string()
                                } else {
                                    "(detached HEAD)".to_string()
                                }
                            });
                        let short_head: String = wt.head.chars().take(7).collect();
                        h_flex()
                            .id(("git-worktree-row", ix))
                            .w_full()
                            .p_2()
                            .px_3()
                            .rounded(px(6.))
                            .bg(colors.panel_background)
                            .border_1()
                            .border_color(colors.border)
                            .justify_between()
                            .items_center()
                            .gap_2()
                            .child(
                                h_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_2()
                                    .items_center()
                                    .child(
                                        Icon::new(IconName::GitWorktree)
                                            .size(IconSize::Small)
                                            .color(if wt.is_main {
                                                Color::Accent
                                            } else {
                                                Color::Muted
                                            }),
                                    )
                                    .child(
                                        div()
                                            .px_1p5()
                                            .py_0p5()
                                            .rounded(px(4.))
                                            .bg(if wt.is_main {
                                                colors.element_selected
                                            } else {
                                                colors.element_background
                                            })
                                            .child(
                                                Label::new(branch_label)
                                                    .size(LabelSize::XSmall)
                                                    .color(if wt.is_main {
                                                        Color::Default
                                                    } else {
                                                        Color::Accent
                                                    }),
                                            ),
                                    )
                                    .child(
                                        div().flex_1().min_w_0().child(
                                            Label::new(wt.path.clone())
                                                .size(LabelSize::Small)
                                                .truncate(),
                                        ),
                                    )
                                    .when(!short_head.is_empty(), |this| {
                                        this.child(
                                            Label::new(short_head)
                                                .size(LabelSize::XSmall)
                                                .color(Color::Muted),
                                        )
                                    }),
                            )
                            .child(
                                h_flex()
                                    .gap_1()
                                    .child(
                                        Button::new(("git-wt-copy", ix), "Copy Path")
                                            .size(ButtonSize::Compact)
                                            .style(ButtonStyle::Subtle)
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                cx.write_to_clipboard(ClipboardItem::new_string(
                                                    wt_path_copy.clone(),
                                                ));
                                                this.show_toast(
                                                    "Copied worktree path",
                                                    false,
                                                    cx,
                                                );
                                            })),
                                    )
                                    .when(!wt.is_main, |this| {
                                        this.child(
                                            Button::new(("git-wt-remove", ix), "Remove")
                                                .size(ButtonSize::Compact)
                                                .style(ButtonStyle::Tinted(ui::TintColor::Error))
                                                .on_click(cx.listener(move |this, _, window, cx| {
                                                    this.run_git_log_action(
                                                        vec![
                                                            "worktree".into(),
                                                            "remove".into(),
                                                            "--force".into(),
                                                            wt_path_remove.clone(),
                                                        ],
                                                        format!(
                                                            "Removed worktree {wt_path_remove}"
                                                        ),
                                                        "Remove Worktree",
                                                        window,
                                                        cx,
                                                    );
                                                    this.load_worktrees(cx);
                                                })),
                                        )
                                    }),
                            )
                    })),
            )
    }

    fn render_details_and_files_pane(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let panel_bg = cx.theme().colors().panel_background;
        let border_color = cx.theme().colors().border;
        let border_variant = cx.theme().colors().border_variant;

        let (file_count, file_rows, selected_sha_for_actions) =
            if let Some(detail) = &self.commit_detail {
                (
                    detail.files.len(),
                    build_file_tree_rows(&detail.files, &self.collapsed_file_dirs),
                    Some(detail.sha.clone()),
                )
            } else {
                (0, Vec::new(), None)
            };

        let selected_file_for_btn = self.selected_file_path.clone();
        let sha_for_diff_btn = selected_sha_for_actions.clone();
        let rendered_file_rows: Vec<gpui::AnyElement> =
            if let Some(sha) = selected_sha_for_actions.as_deref() {
                file_rows
                    .into_iter()
                    .enumerate()
                    .map(|(ix, row)| self.render_file_tree_row(ix, row, sha, cx))
                    .collect()
            } else {
                Vec::new()
            };

        v_flex()
            .w(px(340.))
            .flex_none()
            .h_full()
            .min_h_0()
            .bg(panel_bg)
            // Top toolbar of right pane
            .child(
                h_flex()
                    .w_full()
                    .h(px(28.))
                    .px_2()
                    .gap_1()
                    .items_center()
                    .justify_between()
                    .border_b_1()
                    .border_color(border_variant)
                    .child(
                        Label::new(if file_count == 1 {
                            "1 file".to_string()
                        } else {
                            format!("{file_count} files")
                        })
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .items_center()
                            .when_some(
                                sha_for_diff_btn.zip(selected_file_for_btn),
                                |this, (sha, path)| {
                                    this.child(
                                        Button::new("git-log-open-file-diff", "Diff")
                                            .size(ButtonSize::Compact)
                                            .style(ButtonStyle::Subtle)
                                            .start_icon(
                                                Icon::new(IconName::Diff)
                                                    .size(IconSize::XSmall)
                                                    .color(Color::Muted),
                                            )
                                            .tooltip(Tooltip::text(
                                                "Show Diff for Selected File (or double-click file)",
                                            ))
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.open_file_diff(
                                                    sha.clone(),
                                                    path.clone(),
                                                    window,
                                                    cx,
                                                );
                                            })),
                                    )
                                },
                            )
                            .child(
                                IconButton::new("git-log-expand-files", IconName::ExpandVertical)
                                    .icon_size(IconSize::XSmall)
                                    .tooltip(Tooltip::text("Expand All Directories"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.collapsed_file_dirs.clear();
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            // Changed files tree (top half)
            .child(
                v_flex()
                    .id("git-log-changed-files")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.files_scroll_handle)
                    .py_1()
                    .map(|this| {
                        if self.loading_detail && rendered_file_rows.is_empty() {
                            this.child(
                                div().p_3().child(
                                    Label::new("Loading changed files…")
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                ),
                            )
                        } else if rendered_file_rows.is_empty() {
                            this.child(
                                div().p_3().child(
                                    Label::new("Select a commit to view changed files")
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                ),
                            )
                        } else {
                            this.children(rendered_file_rows)
                        }
                    }),
            )
            // Commit metadata box (bottom section, exact PhpStorm style)
            .when_some(self.commit_detail.clone(), |this, detail| {
                let date_str = format_phpstorm_detail_date(detail.timestamp);
                let meta_line = format!(
                    "{} {} <{}> on {}",
                    detail.short_sha, detail.author_name, detail.author_email, date_str
                );
                let sha_copy = detail.sha.clone();
                let branches_label = if detail.branches.is_empty() {
                    None
                } else if detail.branches.len() == 1 {
                    Some(format!("In branch: {}", detail.branches[0]))
                } else {
                    let preview: Vec<&str> =
                        detail.branches.iter().take(3).map(String::as_str).collect();
                    let extra = detail.branches.len().saturating_sub(3);
                    if extra > 0 {
                        Some(format!(
                            "In {} branches: {}, +{} more",
                            detail.branches.len(),
                            preview.join(", "),
                            extra
                        ))
                    } else {
                        Some(format!(
                            "In {} branches: {}",
                            detail.branches.len(),
                            preview.join(", ")
                        ))
                    }
                };
                let mut lines = detail.full_message.lines();
                let subject = lines.next().unwrap_or("").to_string();
                let body: String = lines.collect::<Vec<_>>().join("\n").trim().to_string();

                this.child(
                    v_flex()
                        .id("git-log-commit-meta")
                        .flex_none()
                        .max_h(px(145.))
                        .overflow_y_scroll()
                        .track_scroll(&self.detail_scroll_handle)
                        .border_t_1()
                        .border_color(border_color)
                        .p_2p5()
                        .gap_1()
                        .child(
                            h_flex()
                                .justify_between()
                                .items_start()
                                .gap_1()
                                .child(
                                    div().flex_1().min_w_0().child(
                                        Label::new(subject)
                                            .size(LabelSize::Small)
                                            .weight(gpui::FontWeight::SEMIBOLD),
                                    ),
                                )
                                .child(
                                    IconButton::new("git-log-copy-sha", IconName::Copy)
                                        .icon_size(IconSize::XSmall)
                                        .tooltip(Tooltip::text("Copy Full Commit SHA"))
                                        .on_click(move |_, _, cx| {
                                            cx.write_to_clipboard(ClipboardItem::new_string(
                                                sha_copy.clone(),
                                            ));
                                        }),
                                ),
                        )
                        .when(!body.is_empty(), |d| {
                            d.child(
                                Label::new(body)
                                    .size(LabelSize::XSmall)
                                    .color(Color::Muted),
                            )
                        })
                        .child(
                            Label::new(meta_line)
                                .size(LabelSize::XSmall)
                                .color(Color::Muted),
                        )
                        .when_some(branches_label, |d, label| {
                            d.child(
                                h_flex()
                                    .gap_1()
                                    .items_center()
                                    .child(
                                        Icon::new(IconName::GitBranch)
                                            .size(IconSize::XSmall)
                                            .color(Color::Created),
                                    )
                                    .child(
                                        Label::new(label)
                                            .size(LabelSize::XSmall)
                                            .color(Color::Muted)
                                            .truncate(),
                                    ),
                            )
                        }),
                )
            })
    }

    fn render_file_tree_row(
        &self,
        ix: usize,
        row: FileTreeRow,
        commit_sha: &str,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let colors = cx.theme().colors();
        match row {
            FileTreeRow::Dir {
                key,
                label,
                depth,
                file_count,
                expanded,
            } => {
                let indent = px((depth as f32) * 14.0 + 6.0);
                let key_click = key.clone();
                let count_label = if file_count == 1 {
                    "1 file".to_string()
                } else {
                    format!("{file_count} files")
                };
                h_flex()
                    .id(("git-log-fdir", ix))
                    .w_full()
                    .h(px(23.))
                    .pl(indent)
                    .pr_2()
                    .gap_1()
                    .items_center()
                    .cursor_pointer()
                    .hover(|s| s.bg(colors.element_hover))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if this.collapsed_file_dirs.contains(&key_click) {
                            this.collapsed_file_dirs.remove(&key_click);
                        } else {
                            this.collapsed_file_dirs.insert(key_click.clone());
                        }
                        cx.notify();
                    }))
                    .child(
                        Icon::new(if expanded {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        })
                        .size(IconSize::XSmall)
                        .color(Color::Muted),
                    )
                    .child(
                        Icon::new(if expanded {
                            IconName::FolderOpen
                        } else {
                            IconName::Folder
                        })
                        .size(IconSize::XSmall)
                        .color(Color::Muted),
                    )
                    .child(Label::new(label).size(LabelSize::Small).truncate())
                    .child(
                        Label::new(count_label)
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    )
                    .into_any_element()
            }
            FileTreeRow::File {
                path,
                name,
                depth,
                status,
            } => {
                let indent = px((depth as f32) * 14.0 + 20.0);
                let selected = self.selected_file_path.as_deref() == Some(path.as_str());
                let path_click = path.clone();
                let path_dbl = path.clone();
                let path_menu = path.clone();
                let sha_dbl = commit_sha.to_string();
                let sha_menu = commit_sha.to_string();
                let show_tooltip = self.context_menu.is_none();

                h_flex()
                    .id(("git-log-file", ix))
                    .w_full()
                    .h(px(23.))
                    .pl(indent)
                    .pr_2()
                    .gap_1p5()
                    .items_center()
                    .cursor_pointer()
                    .when(selected, |s| s.bg(colors.element_selected))
                    .hover(|s| s.bg(colors.element_hover))
                    .when(show_tooltip, |s| {
                        s.tooltip(Tooltip::text(format!(
                            "{path} (double-click to open diff, right-click for actions)"
                        )))
                    })
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            if !sha_menu.is_empty() {
                                this.deploy_file_context_menu(
                                    sha_menu.clone(),
                                    path_menu.clone(),
                                    event.position,
                                    window,
                                    cx,
                                );
                            }
                        }),
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                            this.selected_file_path = Some(path_click.clone());
                            cx.notify();
                            if event.click_count >= 2 && !sha_dbl.is_empty() {
                                this.open_file_diff(
                                    sha_dbl.clone(),
                                    path_dbl.clone(),
                                    window,
                                    cx,
                                );
                            }
                        }),
                    )
                    .child(
                        Icon::new(IconName::File)
                            .size(IconSize::XSmall)
                            .color(status.color()),
                    )
                    .child(
                        div().flex_1().min_w_0().child(
                            Label::new(name)
                                .size(LabelSize::Small)
                                .color(status.color())
                                .truncate(),
                        ),
                    )
                    .child(
                        Label::new(status.badge())
                            .size(LabelSize::XSmall)
                            .color(status.color()),
                    )
                    .into_any_element()
            }
        }
    }
}

impl Render for GitLogPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .key_context("GitLogPanel")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &RefreshGitLog, _, cx| {
                this.sync_active_repository(cx);
                this.refresh_all(cx);
            }))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                match event.keystroke.key.as_str() {
                    "up" => {
                        this.move_commit_selection(-1, cx);
                    }
                    "down" => {
                        this.move_commit_selection(1, cx);
                    }
                    "enter" => {
                        if let (Some(sha), Some(path)) =
                            (this.selected_sha.clone(), this.selected_file_path.clone())
                        {
                            this.open_file_diff(sha, path, window, cx);
                        }
                    }
                    _ => {}
                }
            }))
            .size_full()
            .min_h_0()
            .bg(cx.theme().colors().panel_background)
            .child(self.render_header(cx))
            .child(match self.active_tab {
                GitLogTab::Log => h_flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .child(self.render_branches_pane(cx))
                    .child(self.render_commits_pane(cx))
                    .child(self.render_details_and_files_pane(cx))
                    .into_any_element(),
                GitLogTab::Console => self.render_console_tab(cx).into_any_element(),
                GitLogTab::Worktrees => self.render_worktrees_tab(cx).into_any_element(),
            })
            .children(self.context_menu.as_ref().map(|(menu, position, _)| {
                deferred(
                    anchored()
                        .position(*position)
                        .snap_to_window_with_margin(px(8.))
                        .child(menu.clone()),
                )
                .with_priority(3)
            }))
    }
}

// -----------------------------------------------------------------------------
// Tree building & Git command helpers
// -----------------------------------------------------------------------------

fn lane_color(ix: usize) -> gpui::Hsla {
    const PALETTE: [u32; 6] = [
        0x4c9aff, // PhpStorm blue
        0x36b37e, // green
        0xab68ff, // purple
        0xffab00, // amber
        0x00b8d9, // cyan
        0xff5630, // coral
    ];
    gpui::rgb(PALETTE[ix % PALETTE.len()]).into()
}

fn append_grouped_refs(
    entries: &[&RefEntry],
    section_prefix: &str,
    is_tag: bool,
    force_expand: bool,
    collapsed_folders: &HashSet<String>,
    out: &mut Vec<BranchTreeRow>,
) {
    let mut top_level: Vec<&RefEntry> = Vec::new();
    let mut folders: BTreeMap<String, Vec<(&RefEntry, String)>> = BTreeMap::new();

    for entry in entries {
        if let Some((prefix, rest)) = entry.short_name.split_once('/') {
            folders
                .entry(prefix.to_string())
                .or_default()
                .push((entry, rest.to_string()));
        } else {
            top_level.push(entry);
        }
    }

    // Current HEAD branch first, then folders, then remaining top-level branches
    for entry in top_level.iter().filter(|e| e.is_head) {
        out.push(BranchTreeRow::Branch {
            entry: (*entry).clone(),
            display_name: entry.short_name.clone(),
            depth: 1,
            is_tag,
        });
    }

    for (folder, children) in folders {
        let key = format!("{section_prefix}/{folder}");
        let expanded = force_expand || !collapsed_folders.contains(&key);
        out.push(BranchTreeRow::Folder {
            key: key.clone(),
            label: folder,
            depth: 1,
            expanded,
        });
        if expanded {
            for (entry, rest) in children {
                out.push(BranchTreeRow::Branch {
                    entry: entry.clone(),
                    display_name: rest,
                    depth: 2,
                    is_tag,
                });
            }
        }
    }

    for entry in top_level.iter().filter(|e| !e.is_head) {
        out.push(BranchTreeRow::Branch {
            entry: (*entry).clone(),
            display_name: entry.short_name.clone(),
            depth: 1,
            is_tag,
        });
    }
}

#[derive(Default)]
struct FileTreeNode {
    dirs: BTreeMap<String, FileTreeNode>,
    files: Vec<(String, ChangedFile)>,
}

impl FileTreeNode {
    fn total_files(&self) -> usize {
        self.files.len() + self.dirs.values().map(Self::total_files).sum::<usize>()
    }

    fn insert(&mut self, full_path: &str, file: ChangedFile) {
        let parts: Vec<&str> = full_path.split('/').filter(|s| !s.is_empty()).collect();
        if parts.is_empty() {
            return;
        }
        let mut cursor = self;
        for dir_part in &parts[..parts.len() - 1] {
            cursor = cursor.dirs.entry((*dir_part).to_string()).or_default();
        }
        cursor
            .files
            .push((parts[parts.len() - 1].to_string(), file));
    }

    fn flatten(
        &self,
        parent_key: &str,
        depth: usize,
        collapsed: &HashSet<String>,
        out: &mut Vec<FileTreeRow>,
    ) {
        for (dir_name, child) in &self.dirs {
            // Compact single-child directory chains like PhpStorm (`backend/views`)
            let mut label = dir_name.clone();
            let mut key = if parent_key.is_empty() {
                dir_name.clone()
            } else {
                format!("{parent_key}/{dir_name}")
            };
            let mut cur = child;
            while cur.files.is_empty() && cur.dirs.len() == 1 {
                let (next_name, next_node) = cur.dirs.iter().next().unwrap();
                label.push('/');
                label.push_str(next_name);
                key.push('/');
                key.push_str(next_name);
                cur = next_node;
            }

            let expanded = !collapsed.contains(&key);
            out.push(FileTreeRow::Dir {
                key: key.clone(),
                label,
                depth,
                file_count: cur.total_files(),
                expanded,
            });
            if expanded {
                cur.flatten(&key, depth + 1, collapsed, out);
            }
        }

        let mut sorted_files = self.files.clone();
        sorted_files.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()));
        for (name, file) in sorted_files {
            out.push(FileTreeRow::File {
                path: file.path,
                name,
                depth,
                status: file.status,
            });
        }
    }
}

fn build_file_tree_rows(
    files: &[ChangedFile],
    collapsed_dirs: &HashSet<String>,
) -> Vec<FileTreeRow> {
    let mut root = FileTreeNode::default();
    for file in files {
        root.insert(&file.path, file.clone());
    }
    let mut rows = Vec::new();
    root.flatten("", 0, collapsed_dirs, &mut rows);
    rows
}

fn parse_ahead_behind(track: &str) -> (usize, usize) {
    let mut ahead = 0;
    let mut behind = 0;
    for part in track.split(',') {
        let trimmed = part.trim();
        if let Some(n) = trimmed.strip_prefix("ahead ") {
            ahead = n.trim().parse().unwrap_or(0);
        } else if let Some(n) = trimmed.strip_prefix("behind ") {
            behind = n.trim().parse().unwrap_or(0);
        }
    }
    (ahead, behind)
}

fn default_worktree_path(repo_root: &Path, ref_name: &str) -> String {
    let repo_name = repo_root
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("repo");
    let slug: String = ref_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let slug = slug.trim_matches('-');
    let dir_name = if slug.is_empty() {
        format!("{repo_name}-worktree")
    } else {
        format!("{repo_name}-{slug}")
    };
    repo_root
        .parent()
        .map(|p| p.join(&dir_name))
        .unwrap_or_else(|| repo_root.join(&dir_name))
        .to_string_lossy()
        .to_string()
}

fn fetch_refs(repo_root: &Path) -> RefsSnapshot {
    let mut snapshot = RefsSnapshot::default();
    let output = Command::new("git")
        .current_dir(repo_root)
        .args([
            "for-each-ref",
            "--sort=-committerdate",
            "--format=%(HEAD)%00%(refname)%00%(refname:short)%00%(upstream:track,nobracket)%00%(upstream:short)",
            "refs/heads",
            "refs/remotes",
            "refs/tags",
        ])
        .output();

    let Ok(output) = output else {
        return snapshot;
    };
    if !output.status.success() {
        return snapshot;
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    for line in stdout.lines() {
        let parts: Vec<&str> = line.split('\0').collect();
        if parts.len() < 4 {
            continue;
        }
        let is_head = parts[0].trim() == "*";
        let full_ref = parts[1].to_string();
        let short_name = parts[2].to_string();
        if short_name.ends_with("/HEAD") {
            continue;
        }
        let (ahead, behind) = parse_ahead_behind(parts[3]);
        let upstream = parts
            .get(4)
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        if is_head {
            snapshot.current_branch = Some(short_name.clone());
        }
        if full_ref.starts_with("refs/heads/") {
            snapshot.local_branches.push(RefEntry {
                short_name,
                kind: RefKind::Local,
                upstream,
                is_head,
                ahead,
                behind,
            });
        } else if full_ref.starts_with("refs/remotes/") {
            snapshot.remote_branches.push(RefEntry {
                short_name,
                kind: RefKind::Remote,
                upstream: None,
                is_head,
                ahead,
                behind,
            });
        } else if full_ref.starts_with("refs/tags/") {
            snapshot.tags.push(RefEntry {
                short_name,
                kind: RefKind::Tag,
                upstream: None,
                is_head,
                ahead,
                behind,
            });
        }
    }

    snapshot
}

fn parse_decorations(raw: &str) -> Vec<CommitDecoration> {
    let mut out = Vec::new();
    for part in raw.split(',') {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(target) = trimmed.strip_prefix("HEAD -> ") {
            out.push(CommitDecoration {
                label: target.trim().to_string(),
                kind: DecorationKind::Head,
            });
        } else if trimmed == "HEAD" {
            out.push(CommitDecoration {
                label: "HEAD".to_string(),
                kind: DecorationKind::Head,
            });
        } else if let Some(tag) = trimmed.strip_prefix("tag: ") {
            out.push(CommitDecoration {
                label: tag.trim().to_string(),
                kind: DecorationKind::Tag,
            });
        } else if trimmed.contains('/') {
            if !trimmed.ends_with("/HEAD") {
                out.push(CommitDecoration {
                    label: trimmed.to_string(),
                    kind: DecorationKind::RemoteBranch,
                });
            }
        } else {
            out.push(CommitDecoration {
                label: trimmed.to_string(),
                kind: DecorationKind::LocalBranch,
            });
        }
    }
    out
}

fn matches_commit_query(
    commit: &CommitLogEntry,
    query: &str,
    use_regex: bool,
    match_case: bool,
) -> bool {
    let q = query.trim();
    if q.is_empty() {
        return true;
    }

    if use_regex {
        let builder = regex::RegexBuilder::new(q)
            .case_insensitive(!match_case)
            .build();
        if let Ok(re) = builder {
            return re.is_match(&commit.subject)
                || re.is_match(&commit.author_name)
                || re.is_match(&commit.sha)
                || re.is_match(&commit.short_sha)
                || commit.decorations.iter().any(|d| re.is_match(&d.label));
        }
        // Invalid regex falls back to literal substring so typing mid-pattern doesn't crash
    }

    if match_case {
        commit.subject.contains(q)
            || commit.author_name.contains(q)
            || commit.sha.starts_with(q)
            || commit.short_sha.contains(q)
            || commit.decorations.iter().any(|d| d.label.contains(q))
    } else {
        let q_lower = q.to_lowercase();
        commit.subject.to_lowercase().contains(&q_lower)
            || commit.author_name.to_lowercase().contains(&q_lower)
            || commit.sha.to_lowercase().starts_with(&q_lower)
            || commit.short_sha.to_lowercase().contains(&q_lower)
            || commit
                .decorations
                .iter()
                .any(|d| d.label.to_lowercase().contains(&q_lower))
    }
}

fn list_top_level_paths(repo_root: &Path) -> Vec<String> {
    let Ok(rd) = std::fs::read_dir(repo_root) else {
        return Vec::new();
    };
    let mut names: Vec<String> = rd
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            if name.starts_with('.') || name == "node_modules" || name == "vendor" || name == "target" {
                return None;
            }
            if e.file_type().ok().is_some_and(|t| t.is_dir()) {
                Some(name)
            } else {
                None
            }
        })
        .collect();
    names.sort();
    names.truncate(20);
    names
}

fn fetch_repo_authors(repo_root: &Path) -> Vec<String> {
    let Ok(output) = Command::new("git")
        .current_dir(repo_root)
        .args(["shortlog", "-sn", "--all", "--no-merges"])
        .output()
    else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut seen = HashSet::new();
    let mut authors = Vec::new();
    for line in stdout.lines() {
        if let Some((_, name)) = line.trim().split_once('\t') {
            let clean = name.trim().to_string();
            if !clean.is_empty() && seen.insert(clean.clone()) {
                authors.push(clean);
            }
        }
    }
    authors
}

fn parse_worktree_list_porcelain(raw: &str) -> Vec<WorktreeEntry> {
    let mut out = Vec::new();
    let mut cur_path: Option<String> = None;
    let mut cur_head = String::new();
    let mut cur_branch: Option<String> = None;
    let mut cur_bare = false;

    let flush = |out: &mut Vec<WorktreeEntry>,
                 path: &mut Option<String>,
                 head: &mut String,
                 branch: &mut Option<String>,
                 bare: &mut bool| {
        if let Some(p) = path.take() {
            let is_main = out.is_empty();
            out.push(WorktreeEntry {
                path: p,
                head: std::mem::take(head),
                branch: branch.take(),
                is_bare: *bare,
                is_main,
            });
            *bare = false;
        }
    };

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            flush(&mut out, &mut cur_path, &mut cur_head, &mut cur_branch, &mut cur_bare);
        } else if let Some(p) = trimmed.strip_prefix("worktree ") {
            flush(&mut out, &mut cur_path, &mut cur_head, &mut cur_branch, &mut cur_bare);
            cur_path = Some(p.trim().to_string());
        } else if let Some(h) = trimmed.strip_prefix("HEAD ") {
            cur_head = h.trim().to_string();
        } else if let Some(b) = trimmed.strip_prefix("branch ") {
            let b_clean = b
                .trim()
                .strip_prefix("refs/heads/")
                .unwrap_or(b.trim())
                .to_string();
            cur_branch = Some(b_clean);
        } else if trimmed == "bare" {
            cur_bare = true;
        }
    }
    flush(&mut out, &mut cur_path, &mut cur_head, &mut cur_branch, &mut cur_bare);
    out
}

fn fetch_worktrees(repo_root: &Path) -> Vec<WorktreeEntry> {
    let Ok(output) = Command::new("git")
        .current_dir(repo_root)
        .args(["worktree", "list", "--porcelain"])
        .output()
    else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    parse_worktree_list_porcelain(&String::from_utf8_lossy(&output.stdout))
}

fn fetch_commits(
    repo_root: &Path,
    query: &CommitQueryOptions,
    limit: usize,
) -> (Vec<CommitLogEntry>, String) {
    let mut args: Vec<String> = vec![
        "log".into(),
        "-n".into(),
        limit.to_string(),
        "--format=%H%x00%h%x00%P%x00%an%x00%ae%x00%at%x00%D%x00%s".into(),
    ];

    if let Some(author) = &query.author {
        args.push(format!("--author={author}"));
    }
    if let Some(since) = query.date.git_since_arg() {
        args.push(format!("--since={since}"));
    }
    if let Some(grep) = &query.grep {
        if query.use_regex {
            args.push("--extended-regexp".into());
        } else {
            args.push("--fixed-strings".into());
        }
        if !query.match_case {
            args.push("-i".into());
        }
        args.push(format!("--grep={grep}"));
    }

    match &query.branch {
        BranchFilter::All => {
            args.push("--all".into());
        }
        BranchFilter::Head => {
            args.push("HEAD".into());
        }
        BranchFilter::Ref(name) => {
            args.push(name.clone());
        }
    }

    if let Some(path) = &query.path {
        if !path.is_empty() {
            args.push("--".into());
            args.push(path.clone());
        }
    }

    let summary_args: Vec<&str> = args
        .iter()
        .map(String::as_str)
        .filter(|a| !a.starts_with("--format="))
        .collect();
    let cmd_summary = format!("git {}", summary_args.join(" "));

    let mut cmd = Command::new("git");
    cmd.current_dir(repo_root).args(&args);

    let Ok(output) = cmd.output() else {
        return (Vec::new(), cmd_summary);
    };
    if !output.status.success() {
        return (Vec::new(), cmd_summary);
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut active_lanes: Vec<String> = Vec::new();
    let mut entries = Vec::new();

    for line in stdout.lines() {
        let parts: Vec<&str> = line.split('\0').collect();
        if parts.len() < 8 {
            continue;
        }
        let sha = parts[0].to_string();
        let short_sha = parts[1].to_string();
        let parents: Vec<String> = parts[2]
            .split_whitespace()
            .map(str::to_string)
            .collect();
        let author_name = parts[3].to_string();
        let timestamp = parts[5].parse::<i64>().unwrap_or(0);
        let decorations = parse_decorations(parts[6]);
        let subject = parts[7].to_string();

        // Simple deterministic graph lane assignment for clean visual rails
        let lane = if let Some(pos) = active_lanes.iter().position(|s| s == &sha) {
            if let Some(first_parent) = parents.first() {
                active_lanes[pos] = first_parent.clone();
            } else {
                active_lanes.remove(pos);
            }
            pos
        } else {
            let pos = active_lanes.len().min(3);
            if let Some(first_parent) = parents.first() {
                if pos < active_lanes.len() {
                    active_lanes[pos] = first_parent.clone();
                } else {
                    active_lanes.push(first_parent.clone());
                }
            }
            pos
        };
        for extra_parent in parents.iter().skip(1) {
            if !active_lanes.iter().any(|s| s == extra_parent) && active_lanes.len() < 4 {
                active_lanes.push(extra_parent.clone());
            }
        }
        // Deduplicate lanes pointing to the same parent
        let mut deduped: Vec<String> = Vec::with_capacity(active_lanes.len());
        for s in active_lanes.drain(..) {
            if !deduped.contains(&s) {
                deduped.push(s);
            }
        }
        active_lanes = deduped;

        entries.push(CommitLogEntry {
            sha,
            short_sha,
            parents,
            author_name,
            timestamp,
            decorations,
            subject,
            lane,
            color_ix: lane,
        });
    }

    (entries, cmd_summary)
}

fn fetch_commit_detail(repo_root: &Path, sha: &str) -> Option<CommitDetailSnapshot> {
    let show_out = Command::new("git")
        .current_dir(repo_root)
        .args([
            "show",
            "--no-patch",
            "--format=%H%x00%h%x00%an%x00%ae%x00%at%x00%B",
            sha,
        ])
        .output()
        .ok()?;
    if !show_out.status.success() {
        return None;
    }
    let show_text = String::from_utf8_lossy(&show_out.stdout);
    let parts: Vec<&str> = show_text.splitn(6, '\0').collect();
    if parts.len() < 6 {
        return None;
    }

    let diff_out = Command::new("git")
        .current_dir(repo_root)
        .args([
            "diff-tree",
            "--no-commit-id",
            "--name-status",
            "-r",
            "--root",
            "-m",
            "--first-parent",
            sha,
        ])
        .output()
        .ok()?;

    let mut files = Vec::new();
    let mut seen_paths = HashSet::new();
    if diff_out.status.success() {
        let diff_text = String::from_utf8_lossy(&diff_out.stdout);
        for line in diff_text.lines() {
            let cols: Vec<&str> = line.split('\t').collect();
            if cols.len() >= 2 {
                let status = ChangedFileStatus::from_git_code(cols[0]);
                let path = if matches!(
                    status,
                    ChangedFileStatus::Renamed | ChangedFileStatus::Copied
                ) && cols.len() >= 3
                {
                    cols[2].to_string()
                } else {
                    cols[1].to_string()
                };
                if seen_paths.insert(path.clone()) {
                    files.push(ChangedFile { path, status });
                }
            }
        }
    }

    let branches_out = Command::new("git")
        .current_dir(repo_root)
        .args(["branch", "-a", "--contains", sha])
        .output()
        .ok();
    let branches = branches_out
        .filter(|o| o.status.success())
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .map(|l| l.trim().trim_start_matches("* ").to_string())
                .filter(|l| !l.is_empty() && !l.contains("->"))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    Some(CommitDetailSnapshot {
        sha: parts[0].trim().to_string(),
        short_sha: parts[1].trim().to_string(),
        author_name: parts[2].trim().to_string(),
        author_email: parts[3].trim().to_string(),
        timestamp: parts[4].trim().parse::<i64>().unwrap_or(0),
        full_message: parts[5].trim().to_string(),
        branches,
        files,
    })
}

fn local_datetime(timestamp: i64) -> Option<OffsetDateTime> {
    let utc = OffsetDateTime::from_unix_timestamp(timestamp).ok()?;
    let offset = UtcOffset::current_local_offset().unwrap_or(UtcOffset::UTC);
    Some(utc.to_offset(offset))
}

fn format_phpstorm_date(timestamp: i64) -> String {
    let Some(dt) = local_datetime(timestamp) else {
        return String::new();
    };
    let now_offset = UtcOffset::current_local_offset().unwrap_or(UtcOffset::UTC);
    let now = OffsetDateTime::now_utc().to_offset(now_offset);
    let today = now.date();
    let date = dt.date();

    if date == today {
        format!("Today {:02}:{:02}", dt.hour(), dt.minute())
    } else if date.next_day() == Some(today) {
        format!("Yesterday {:02}:{:02}", dt.hour(), dt.minute())
    } else {
        format!(
            "{:02}/{:02}/{:04}, {:02}:{:02}",
            dt.day(),
            u8::from(dt.month()),
            dt.year(),
            dt.hour(),
            dt.minute()
        )
    }
}

fn format_phpstorm_detail_date(timestamp: i64) -> String {
    let Some(dt) = local_datetime(timestamp) else {
        return String::new();
    };
    format!(
        "{:02}/{:02}/{:04} at {:02}:{:02}",
        dt.day(),
        u8::from(dt.month()),
        dt.year(),
        dt.hour(),
        dt.minute()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compacts_single_child_directories_like_phpstorm() {
        let files = vec![
            ChangedFile {
                path: "backend/views/event/_new_tabGear.php".into(),
                status: ChangedFileStatus::Modified,
            },
            ChangedFile {
                path: "backend/views/incomes-warehouse/_form_v3.php".into(),
                status: ChangedFileStatus::Modified,
            },
            ChangedFile {
                path: "scripts/deploy.sh".into(),
                status: ChangedFileStatus::Added,
            },
        ];
        let rows = build_file_tree_rows(&files, &HashSet::new());
        assert!(matches!(
            &rows[0],
            FileTreeRow::Dir { label, file_count: 2, depth: 0, .. } if label == "backend/views"
        ));
        assert!(matches!(
            &rows[1],
            FileTreeRow::Dir { label, file_count: 1, depth: 1, .. } if label == "event"
        ));
        assert!(matches!(
            &rows[2],
            FileTreeRow::File { name, depth: 2, .. } if name == "_new_tabGear.php"
        ));
    }

    #[test]
    fn parses_ahead_behind_and_decorations() {
        assert_eq!(parse_ahead_behind("ahead 2, behind 9"), (2, 9));
        assert_eq!(parse_ahead_behind("behind 4"), (0, 4));
        assert_eq!(parse_ahead_behind(""), (0, 0));

        let decs = parse_decorations("HEAD -> Branch_5_0, origin/Branch_5_0, tag: v1.0");
        assert_eq!(decs.len(), 3);
        assert_eq!(decs[0].label, "Branch_5_0");
        assert_eq!(decs[0].kind, DecorationKind::Head);
        assert_eq!(decs[1].kind, DecorationKind::RemoteBranch);
        assert_eq!(decs[2].label, "v1.0");
        assert_eq!(decs[2].kind, DecorationKind::Tag);
    }

    #[test]
    fn matches_commit_query_supports_case_and_regex() {
        let entry = CommitLogEntry {
            sha: "abcdef1234567890".into(),
            short_sha: "abcdef1".into(),
            parents: vec![],
            author_name: "Oleksii".into(),
            timestamp: 1_700_000_000,
            decorations: vec![CommitDecoration {
                label: "php83".into(),
                kind: DecorationKind::Head,
            }],
            subject: "Fix Yii2 Calendar Tab".into(),
            lane: 0,
            color_ix: 0,
        };

        assert!(matches_commit_query(&entry, "calendar", false, false));
        assert!(!matches_commit_query(&entry, "calendar", false, true));
        assert!(matches_commit_query(&entry, "Calendar", false, true));
        assert!(matches_commit_query(&entry, "abcdef", false, false));
        assert!(matches_commit_query(&entry, "Yii[0-9]+\\s+Cal", true, true));
        assert!(!matches_commit_query(&entry, "yii[0-9]+\\s+cal", true, true));
        assert!(matches_commit_query(&entry, "yii[0-9]+\\s+cal", true, false));
        // Invalid regex falls back safely without panicking
        assert!(!matches_commit_query(&entry, "[unclosed", true, false));
    }

    #[test]
    fn parses_worktree_list_porcelain_and_date_filters() {
        let porcelain = "\
worktree /Users/admin/PhpstormProjects/newsystems
HEAD 111111122222223333333
branch refs/heads/php83

worktree /Users/admin/.codex/worktrees/dev/newsystems
HEAD aaaaaaabbbbbbbccccccc
branch refs/heads/dev
";
        let list = parse_worktree_list_porcelain(porcelain);
        assert_eq!(list.len(), 2);
        assert!(list[0].is_main);
        assert_eq!(list[0].branch.as_deref(), Some("php83"));
        assert!(!list[1].is_main);
        assert_eq!(list[1].branch.as_deref(), Some("dev"));

        assert_eq!(DateFilter::All.git_since_arg(), None);
        assert_eq!(DateFilter::Last7Days.git_since_arg(), Some("7 days ago"));
        assert_eq!(DateFilter::Last24Hours.cutoff_timestamp(100_000), Some(13_600));
    }
}
