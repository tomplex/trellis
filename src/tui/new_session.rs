// trellis/src/tui/new_session.rs — multi-step wizard for creating a new session

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind};
use ratatui::prelude::*;
use ratatui::widgets::{Block, Borders, List, ListItem, ListState, Paragraph};

use crate::git::{self, BranchSync, GitError};
use crate::manager::{self, Manager, RemoteStart};
use crate::tmux;
use super::job::{Job, JobMsg};
use super::path_complete::PathCompleter;
use super::rename::{input_handle_key, render_input, render_modal_box};
use super::{ScreenAction, ScreenBehavior};
use super::theme;

// ---------------------------------------------------------------------------
// Wizard step
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq)]
enum Step {
    PickRepo,
    PickBranch,
    /// A reviewed branch's local copy has commits origin lacks: keep or reset.
    ConfirmReset,
    PickCloneDir,
    /// New repo: which account or org owns it.
    PickOwner,
    /// New repo: its name.
    EnterName,
    PickAgent,
    PickSubsystem,
}

// ---------------------------------------------------------------------------
use super::SelectedRepo;

/// Agents offered in the wizard: the configured default plus the built-in
/// choices, default first only if it isn't already one of them.
fn agent_choices(default: &str) -> Vec<String> {
    let mut agents: Vec<String> = ["claude", "pi"].iter().map(|a| a.to_string()).collect();
    if !agents.iter().any(|a| a == default) {
        agents.insert(0, default.to_string());
    }
    agents
}

/// The GitHub/remote calls behind the remote entries (repos and branches),
/// swappable so tests don't hit the network.
#[derive(Clone, Copy)]
struct Gh {
    list_repos: fn() -> Result<Vec<String>, GitError>,
    clone: fn(&str, &Path) -> Result<(), GitError>,
    owners: fn() -> Result<Vec<String>, GitError>,
    create_repo: fn(&str) -> Result<(), GitError>,
    remote_branches: fn(&str) -> Result<Vec<String>, GitError>,
    fetch_branch: fn(&str, &str) -> Result<(), GitError>,
    pr_branch: fn(&str, i64) -> Result<String, GitError>,
}

const REAL_GH: Gh = Gh {
    list_repos: git::list_github_repos,
    clone: git::clone_github_repo,
    owners: git::github_owners,
    create_repo: git::create_github_repo,
    remote_branches: git::fetch_remote_branches,
    fetch_branch: git::fetch_branch,
    pr_branch: git::get_pr_branch,
};

/// A remote-only branch to review, named directly or via its PR.
enum RemotePick {
    Branch(String),
    Pr(i64),
}

/// Rows after the matching branches in PickBranch.
enum ExtraRow {
    Pr(i64),
    NewBranch,
}

/// Remote branches that have no local branch of the same name.
fn remote_only_branches(mut remote: Vec<String>, local: &[String]) -> Vec<String> {
    remote.retain(|r| !local.contains(r));
    remote.sort();
    remote.dedup();
    remote
}

/// Fetch the branch (resolving a PR number to its head branch first) so
/// `origin/<branch>` exists locally.
fn fetch_remote_pick(gh: Gh, repo_path: &str, pick: RemotePick) -> Result<(String, BranchSync), String> {
    let branch = match pick {
        RemotePick::Branch(b) => b,
        RemotePick::Pr(n) => (gh.pr_branch)(repo_path, n).map_err(|e| e.to_string())?,
    };
    (gh.fetch_branch)(repo_path, &branch).map_err(|e| e.to_string())?;
    let sync = git::branch_sync(repo_path, &branch).map_err(|e| e.to_string())?;
    Ok((branch, sync))
}

/// Drop remotes that a local repo's origin already covers.
fn remote_only(remotes: Vec<String>, local_slugs: &HashSet<String>) -> Vec<String> {
    remotes
        .into_iter()
        .filter(|r| !local_slugs.contains(&r.to_lowercase()))
        .collect()
}

fn repo_name(slug: &str) -> &str {
    slug.rsplit('/').next().unwrap_or(slug)
}

fn clone_dest(repos_dir: &Path, slug: &str) -> PathBuf {
    repos_dir.join(repo_name(slug))
}

/// Append remote repos after the locals as `(label, slug)` entries and record
/// their slugs. The slug doubles as the entry's "path" so the filter matches it
/// and so it can't be mistaken for a (absolute) local path.
fn merge_remote_entries(
    dirs: &mut Vec<(String, String)>,
    remote_slugs: &mut HashSet<String>,
    remotes: Vec<String>,
) {
    let mut name_counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let local_names = dirs.iter().map(|(_, p)| Path::new(p).file_name().unwrap_or_default().to_string_lossy().to_string());
    for name in local_names.chain(remotes.iter().map(|r| repo_name(r).to_string())) {
        *name_counts.entry(name).or_insert(0) += 1;
    }
    for slug in remotes {
        let name = repo_name(&slug);
        let label = if name_counts.get(name).copied().unwrap_or(0) > 1 {
            format!("{} (remote)", slug)
        } else {
            format!("{} (remote)", name)
        };
        remote_slugs.insert(slug.clone());
        dirs.push((label, slug));
    }
}

/// Reuse an existing checkout at `dest` rather than failing the clone.
fn clone_or_reuse(gh: Gh, slug: &str, dest: &Path) -> Result<SelectedRepo, String> {
    if !dest.join(".git").exists() {
        (gh.clone)(slug, dest).map_err(|e| e.to_string())?;
    }
    Ok(SelectedRepo {
        name: repo_name(slug).to_string(),
        path: dest.to_string_lossy().to_string(),
    })
}

/// Create the repo on GitHub, then clone it like any remote repo.
fn create_and_clone(gh: Gh, slug: &str, dest: &Path) -> Result<SelectedRepo, String> {
    (gh.create_repo)(slug).map_err(|e| e.to_string())?;
    clone_or_reuse(gh, slug, dest)
}

/// GitHub's repo-name charset; `.` and `..` are reserved.
fn validate_repo_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("Enter a repo name.".to_string());
    }
    if name == "." || name == ".." || !name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')) {
        return Err("Repo names may only use letters, digits, '.', '_' and '-'.".to_string());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// NewSessionScreen
// ---------------------------------------------------------------------------

pub struct NewSessionScreen {
    step: Step,

    // Repo step
    dev_dirs: Vec<(String, String)>, // (name, path)
    filtered_dirs: Vec<(String, String)>,
    /// Slugs of `dev_dirs` entries that are GitHub repos not yet cloned.
    remote_slugs: HashSet<String>,
    gh: Gh,
    // Clone-destination step: the remote repo awaiting a dir, and the dirs to offer.
    pending_clone: Option<String>,
    clone_dirs: Vec<String>,
    filtered_clone_dirs: Vec<String>,
    clone_dir_list_state: ListState,
    // New-repo steps: owner choices, the chosen owner, and whether the pending
    // clone should create the repo first.
    owners: Vec<String>,
    filtered_owners: Vec<String>,
    owner_list_state: ListState,
    new_repo_owner: Option<String>,
    creating_repo: bool,
    owners_job: Option<Job<Result<Vec<String>, String>>>,
    fetch_job: Option<Job<Result<Vec<String>, String>>>,
    clone_job: Option<Job<Result<SelectedRepo, String>>>,
    repo_list_state: ListState,
    awaiting_repo_path: bool,
    path_completer: PathCompleter,

    // Branch step
    branches: Vec<String>,
    filtered_branches: Vec<String>,
    branch_list_state: ListState,
    /// Entries of `branches` that exist only on `origin`.
    remote_only_branches: HashSet<String>,
    branch_job: Option<Job<Result<Vec<String>, String>>>,
    /// The branch-step fetch of `origin` succeeded, so creating a session need not fetch again.
    origin_fetched: bool,
    pick_job: Option<Job<Result<(String, BranchSync), String>>>,
    // Reset-confirmation step: commits the local copy of the picked branch has beyond origin.
    local_only: usize,
    reset_list_state: ListState,

    // Agent step
    agents: Vec<String>,
    agent_list_state: ListState,

    // Subsystem step
    subsystems: Vec<String>,
    filtered_subsystems: Vec<String>,
    subsystem_list_state: ListState,

    // Selections
    selected_repo: Option<SelectedRepo>,
    selected_branch: Option<String>,
    /// The selected branch is remote-only, so its worktree roots at `origin/<branch>`.
    selected_remote: bool,
    /// The user agreed to reset the diverged local branch to origin.
    reset_to_origin: bool,
    selected_agent: Option<String>,
    session_name: String,

    // Shared input state
    filter_input: String,
    filter_cursor: usize,

    // Error display
    error: String,
}

impl NewSessionScreen {
    pub fn new(manager: &Manager) -> Self {
        Self::new_with(manager, REAL_GH)
    }

    fn new_with(manager: &Manager, gh: Gh) -> Self {
        let repos_dirs = manager.repos_dirs();
        let worktrees_dir = manager.worktrees_dir();

        // Collect (name, abs_path, parent_dir_label) across every configured dir.
        let mut raw: Vec<(String, String, String)> = Vec::new();
        for repos_dir in &repos_dirs {
            if !repos_dir.is_dir() {
                continue;
            }
            let parent_label = repos_dir
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default();
            for path in git::find_repos(repos_dir, &worktrees_dir, git::REPO_SCAN_DEPTH) {
                let name = path.file_name().unwrap_or_default().to_string_lossy().to_string();
                raw.push((name, path.to_string_lossy().to_string(), parent_label.clone()));
            }
        }

        // Count name occurrences for collision detection.
        let mut name_counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        for (name, _, _) in &raw {
            *name_counts.entry(name.clone()).or_insert(0) += 1;
        }

        // Build display labels: plain name unless that name collides, in
        // which case annotate with the parent dir.
        let mut dev_dirs: Vec<(String, String)> = raw
            .into_iter()
            .map(|(name, path, parent)| {
                let label = if name_counts.get(&name).copied().unwrap_or(0) > 1 {
                    format!("{} ({})", name, parent)
                } else {
                    name
                };
                (label, path)
            })
            .collect();
        dev_dirs.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()));

        let filtered_dirs = dev_dirs.clone();
        let mut repo_list_state = ListState::default();
        if !filtered_dirs.is_empty() {
            repo_list_state.select(Some(0));
        }

        let local_paths: Vec<String> = dev_dirs.iter().map(|(_, p)| p.clone()).collect();
        let fetch_job = Job::spawn("Loading GitHub repos", None, move |tx| {
            let result = (gh.list_repos)().map_err(|e| e.to_string()).map(|remotes| {
                let local_slugs = local_paths
                    .iter()
                    .filter_map(|p| git::origin_github_slug(p))
                    .map(|s| s.to_lowercase())
                    .collect();
                remote_only(remotes, &local_slugs)
            });
            let _ = tx.send(JobMsg::Item(result));
            let _ = tx.send(JobMsg::Done);
        });

        Self {
            step: Step::PickRepo,
            dev_dirs,
            filtered_dirs,
            remote_slugs: HashSet::new(),
            gh,
            pending_clone: None,
            clone_dirs: Vec::new(),
            filtered_clone_dirs: Vec::new(),
            clone_dir_list_state: ListState::default(),
            owners: Vec::new(),
            filtered_owners: Vec::new(),
            owner_list_state: ListState::default(),
            new_repo_owner: None,
            creating_repo: false,
            owners_job: None,
            fetch_job: Some(fetch_job),
            clone_job: None,
            repo_list_state,
            awaiting_repo_path: false,
            path_completer: PathCompleter::default(),
            branches: Vec::new(),
            filtered_branches: Vec::new(),
            branch_list_state: ListState::default(),
            remote_only_branches: HashSet::new(),
            branch_job: None,
            pick_job: None,
            local_only: 0,
            reset_list_state: ListState::default(),
            agents: Vec::new(),
            agent_list_state: ListState::default(),
            subsystems: Vec::new(),
            filtered_subsystems: Vec::new(),
            subsystem_list_state: ListState::default(),
            selected_repo: None,
            selected_branch: None,
            selected_remote: false,
            reset_to_origin: false,
            origin_fetched: false,
            selected_agent: None,
            session_name: String::new(),
            filter_input: String::new(),
            filter_cursor: 0,
            error: String::new(),
        }
    }

    /// Open with the repo at `path` highlighted, if listed.
    pub fn with_highlighted_repo(mut self, path: &str) -> Self {
        if let Some(i) = self.filtered_dirs.iter().position(|(_, p)| p == path) {
            self.repo_list_state.select(Some(i));
        }
        self
    }

    // ------------------------------------------------------------------
    // Step transitions
    // ------------------------------------------------------------------

    fn go_to_repo_step(&mut self) {
        self.step = Step::PickRepo;
        self.branch_job = None;
        self.selected_repo = None;
        self.filter_input.clear();
        self.filter_cursor = 0;
        self.error.clear();
        self.awaiting_repo_path = false;
        self.creating_repo = false;
        self.new_repo_owner = None;
        self.filtered_dirs = self.dev_dirs.clone();
        self.repo_list_state = ListState::default();
        if !self.filtered_dirs.is_empty() {
            self.repo_list_state.select(Some(0));
        }
    }

    fn go_to_branch_step(&mut self) {
        self.step = Step::PickBranch;
        self.selected_branch = None;
        let repo = self.selected_repo.clone().unwrap();
        super::wizard_load_branches(
            &repo.path,
            &mut self.branches,
            &mut self.filtered_branches,
            &mut self.branch_list_state,
            &mut self.filter_input,
            &mut self.filter_cursor,
            &mut self.error,
        );
        self.remote_only_branches.clear();
        self.selected_remote = false;
        self.reset_to_origin = false;
        self.origin_fetched = false;
        let gh = self.gh;
        let path = repo.path.clone();
        self.branch_job = Some(Job::spawn("Fetching remote branches", None, move |tx| {
            let _ = tx.send(JobMsg::Item((gh.remote_branches)(&path).map_err(|e| e.to_string())));
            let _ = tx.send(JobMsg::Done);
        }));
    }

    fn advance_after_branch(&mut self, manager: &Manager) -> ScreenAction {
        self.session_name = self.auto_session_name(manager);
        let default_agent = manager.agent_cmd();
        self.agents = agent_choices(&default_agent);
        self.agent_list_state = ListState::default();
        self.agent_list_state
            .select(self.agents.iter().position(|a| *a == default_agent));
        self.go_to_agent_step();
        ScreenAction::None
    }

    fn go_to_reset_step(&mut self, local_only: usize) {
        self.step = Step::ConfirmReset;
        self.local_only = local_only;
        self.reset_list_state = ListState::default();
        self.reset_list_state.select(Some(0)); // keep is the default
        self.filter_input.clear();
        self.filter_cursor = 0;
        self.error.clear();
    }

    fn go_to_agent_step(&mut self) {
        self.step = Step::PickAgent;
        self.filter_input.clear();
        self.filter_cursor = 0;
        self.error.clear();
    }

    fn advance_after_agent(&mut self, manager: &Manager) -> ScreenAction {
        let repo = self.selected_repo.as_ref().unwrap();
        self.subsystems = manager::detect_subsystems(&repo.path);
        if !self.subsystems.is_empty() {
            self.go_to_subsystem_step();
            ScreenAction::None
        } else {
            self.create_session(manager)
        }
    }

    fn go_to_subsystem_step(&mut self) {
        self.step = Step::PickSubsystem;
        self.filter_input.clear();
        self.filter_cursor = 0;
        self.error.clear();
        self.filtered_subsystems = self.subsystems.clone();
        self.subsystem_list_state = ListState::default();
        self.subsystem_list_state.select(Some(0)); // "/ (root)" is always present
    }

    // ------------------------------------------------------------------
    // Auto-naming
    // ------------------------------------------------------------------

    fn auto_session_name(&self, manager: &Manager) -> String {
        let repo = self.selected_repo.as_ref().unwrap();
        let branch = self.selected_branch.as_ref().unwrap();

        let default = git::detect_default_branch(&repo.path).unwrap_or_else(|_| "main".into());
        let base = if branch == &default {
            &repo.name
        } else {
            branch
        };
        let name = tmux::sanitize_session_name(base);
        if manager.get_session_by_name(&name).is_none() {
            return name;
        }
        for i in 2..100 {
            let candidate = format!("{}-{}", name, i);
            if manager.get_session_by_name(&candidate).is_none() {
                return candidate;
            }
        }
        name
    }

    // ------------------------------------------------------------------
    // Session creation
    // ------------------------------------------------------------------

    fn remote_start(&self) -> Option<RemoteStart> {
        self.selected_remote.then_some(RemoteStart { reset: self.reset_to_origin })
    }

    fn create_session(&mut self, manager: &Manager) -> ScreenAction {
        let repo = self.selected_repo.as_ref().unwrap();
        let branch = self.selected_branch.as_ref().unwrap();
        // Determine subdirectory (None if not in subsystem step or root selected)
        let subdirectory: Option<String> = if self.step == Step::PickSubsystem {
            // The selected subsystem index: 0 = root, 1+ = subsystem
            if let Some(idx) = self.subsystem_list_state.selected() {
                if idx == 0 {
                    None // root
                } else {
                    self.filtered_subsystems.get(idx - 1).cloned()
                }
            } else {
                None
            }
        } else {
            None
        };

        let subdir_ref = subdirectory.as_deref();

        match manager.create_session(&repo.path, branch, &self.session_name, subdir_ref, self.selected_agent.as_deref(), self.remote_start(), self.origin_fetched) {
            Ok((_, warning)) => {
                let _ = tmux::switch_client(&self.session_name);
                if let Some(w) = warning {
                    tmux::display_message(&self.session_name, &format!("trellis: {w}"));
                }
                ScreenAction::Quit
            }
            Err(e) => {
                self.error = e;
                ScreenAction::None
            }
        }
    }

    // ------------------------------------------------------------------
    // Background results
    // ------------------------------------------------------------------

    /// Add remote repos to the list, keeping the filter text and highlighted entry.
    fn merge_remotes(&mut self, remotes: Vec<String>) {
        let highlighted = self
            .repo_list_state
            .selected()
            .and_then(|i| self.filtered_dirs.get(i))
            .map(|(_, p)| p.clone());
        merge_remote_entries(&mut self.dev_dirs, &mut self.remote_slugs, remotes);
        self.apply_filter();
        if let Some(i) = highlighted.and_then(|h| self.filtered_dirs.iter().position(|(_, p)| *p == h)) {
            self.repo_list_state.select(Some(i));
        }
    }

    fn apply_fetch_results(&mut self) {
        let Some(job) = self.fetch_job.as_mut() else {
            return;
        };
        let result = job.drain().pop();
        if result.is_none() && !job.finished() {
            return;
        }
        self.fetch_job = None;
        match result {
            Some(Ok(remotes)) => self.merge_remotes(remotes),
            // The wizard works without GitHub; say why the remote entries are missing.
            Some(Err(e)) if self.step == Step::PickRepo => {
                self.error = format!("GitHub repos unavailable: {}", e)
            }
            _ => {}
        }
    }

    fn apply_owners_results(&mut self) {
        let Some(job) = self.owners_job.as_mut() else {
            return;
        };
        let result = job.drain().pop();
        if result.is_none() && !job.finished() {
            return;
        }
        self.owners_job = None;
        match result {
            Some(Ok(owners)) if owners.is_empty() => self.error = "No GitHub account found.".to_string(),
            Some(Ok(owners)) => {
                self.owners = owners;
                if let [only] = self.owners.as_slice() {
                    self.new_repo_owner = Some(only.clone());
                    self.go_to_name_step("");
                } else {
                    self.go_to_owner_step();
                }
            }
            Some(Err(e)) => self.error = format!("GitHub owners unavailable: {}", e),
            None => self.error = "Owner lookup failed.".to_string(),
        }
    }

    fn apply_clone_results(&mut self) {
        let Some(job) = self.clone_job.as_mut() else {
            return;
        };
        let result = job.drain().pop();
        if result.is_none() && !job.finished() {
            return;
        }
        self.clone_job = None;
        match result {
            Some(Ok(repo)) => {
                self.selected_repo = Some(repo);
                self.creating_repo = false;
                self.go_to_branch_step();
            }
            Some(Err(e)) => self.error = e,
            None => self.error = "Clone failed.".to_string(),
        }
    }

    /// Add `origin`-only branches to the list, keeping the filter text and highlighted entry.
    fn merge_remote_branches(&mut self, remote: Vec<String>) {
        let highlighted = self
            .branch_list_state
            .selected()
            .and_then(|i| self.filtered_branches.get(i))
            .cloned();
        let new = remote_only_branches(remote, &self.branches);
        self.remote_only_branches.extend(new.iter().cloned());
        self.branches.extend(new);
        self.apply_filter();
        if let Some(i) = highlighted.and_then(|h| self.filtered_branches.iter().position(|b| *b == h)) {
            self.branch_list_state.select(Some(i));
        }
    }

    fn apply_branch_job_results(&mut self) {
        let Some(job) = self.branch_job.as_mut() else {
            return;
        };
        let result = job.drain().pop();
        if result.is_none() && !job.finished() {
            return;
        }
        self.branch_job = None;
        self.origin_fetched = matches!(result, Some(Ok(_)));
        match result {
            Some(Ok(remote)) if self.step == Step::PickBranch => self.merge_remote_branches(remote),
            // Local branches still work offline; say why the remote ones are missing.
            Some(Err(e)) if self.step == Step::PickBranch => {
                self.error = format!("Remote branches unavailable: {}", e)
            }
            _ => {}
        }
    }

    fn apply_pick_results(&mut self, manager: &Manager) -> ScreenAction {
        let Some(job) = self.pick_job.as_mut() else {
            return ScreenAction::None;
        };
        let result = job.drain().pop();
        if result.is_none() && !job.finished() {
            return ScreenAction::None;
        }
        self.pick_job = None;
        match result {
            Some(Ok((branch, sync))) => {
                self.selected_branch = Some(branch);
                self.selected_remote = true;
                match sync {
                    BranchSync::Diverged { local_only } => {
                        self.go_to_reset_step(local_only);
                        ScreenAction::None
                    }
                    _ => self.advance_after_branch(manager),
                }
            }
            Some(Err(e)) => {
                self.error = e;
                ScreenAction::None
            }
            None => {
                self.error = "Fetch failed.".to_string();
                ScreenAction::None
            }
        }
    }

    fn start_remote_pick(&mut self, pick: RemotePick) -> ScreenAction {
        let gh = self.gh;
        let path = self.selected_repo.as_ref().unwrap().path.clone();
        let label = match &pick {
            RemotePick::Branch(b) => format!("Fetching {}", b),
            RemotePick::Pr(n) => format!("Resolving PR #{}", n),
        };
        self.error.clear();
        self.pick_job = Some(Job::spawn(label, None, move |tx| {
            let _ = tx.send(JobMsg::Item(fetch_remote_pick(gh, &path, pick)));
            let _ = tx.send(JobMsg::Done);
        }));
        ScreenAction::None
    }

    fn start_clone(&mut self, repos_dir: &Path, slug: String) {
        let dest = clone_dest(repos_dir, &slug);
        let gh = self.gh;
        let create = self.creating_repo;
        self.error.clear();
        let label = if create { format!("Creating {}", slug) } else { format!("Cloning {}", slug) };
        self.clone_job = Some(Job::spawn(label, None, move |tx| {
            let result = if create { create_and_clone(gh, &slug, &dest) } else { clone_or_reuse(gh, &slug, &dest) };
            let _ = tx.send(JobMsg::Item(result));
            let _ = tx.send(JobMsg::Done);
        }));
    }

    fn start_owner_lookup(&mut self) {
        let gh = self.gh;
        self.error.clear();
        self.owners_job = Some(Job::spawn("Loading GitHub owners", None, move |tx| {
            let _ = tx.send(JobMsg::Item((gh.owners)().map_err(|e| e.to_string())));
            let _ = tx.send(JobMsg::Done);
        }));
    }

    fn go_to_owner_step(&mut self) {
        self.step = Step::PickOwner;
        self.filtered_owners = self.owners.clone();
        self.owner_list_state = ListState::default();
        self.owner_list_state.select(Some(0));
        self.filter_input.clear();
        self.filter_cursor = 0;
        self.error.clear();
    }

    fn go_to_name_step(&mut self, name: &str) {
        self.step = Step::EnterName;
        self.filter_input = name.to_string();
        self.filter_cursor = name.chars().count();
        self.error.clear();
    }

    fn confirm_owner(&mut self) -> ScreenAction {
        let Some(owner) = self
            .owner_list_state
            .selected()
            .and_then(|i| self.filtered_owners.get(i))
            .cloned()
        else {
            return ScreenAction::None;
        };
        self.new_repo_owner = Some(owner);
        self.go_to_name_step("");
        ScreenAction::None
    }

    /// A listed local or remote repo already has this name (case-insensitive).
    fn repo_name_taken(&self, owner: &str, name: &str) -> bool {
        self.dev_dirs.iter().any(|(_, path)| {
            if self.remote_slugs.contains(path) {
                path.eq_ignore_ascii_case(&format!("{}/{}", owner, name))
            } else {
                Path::new(path).file_name().is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case(name))
            }
        })
    }

    fn confirm_name(&mut self, manager: &Manager) -> ScreenAction {
        let name = self.filter_input.trim().to_string();
        let owner = self.new_repo_owner.clone().unwrap_or_default();
        if let Err(e) = validate_repo_name(&name) {
            self.error = e;
            return ScreenAction::None;
        }
        if self.repo_name_taken(&owner, &name) {
            self.error = format!("A repo named '{}' already exists.", name);
            return ScreenAction::None;
        }
        self.creating_repo = true;
        let slug = format!("{}/{}", owner, name);
        let dirs = manager.repos_dirs();
        if let [only] = dirs.as_slice() {
            self.pending_clone = Some(slug.clone());
            self.start_clone(only, slug);
        } else {
            self.go_to_clone_dir_step(slug, &dirs);
        }
        ScreenAction::None
    }

    /// Back from name entry: to the owner list, or PickRepo when it was skipped.
    fn leave_name_step(&mut self) {
        if self.owners.len() > 1 {
            self.go_to_owner_step();
        } else {
            self.go_to_repo_step();
        }
    }

    // ------------------------------------------------------------------
    // Path entry mode
    // ------------------------------------------------------------------

    fn enter_repo_path_mode(&mut self) {
        self.awaiting_repo_path = true;
        self.filter_input.clear();
        self.filter_cursor = 0;
        self.error.clear();
    }

    fn finish_add_repo(&mut self, _manager: &Manager) -> ScreenAction {
        match super::wizard_validate_repo_path(&self.filter_input) {
            Ok(repo) => {
                self.selected_repo = Some(repo);
                self.awaiting_repo_path = false;
                self.go_to_branch_step();
            }
            Err(e) => {
                self.error = e;
                self.awaiting_repo_path = false;
                self.filter_input.clear();
                self.filter_cursor = 0;
            }
        }
        ScreenAction::None
    }

    // ------------------------------------------------------------------
    // Filtering
    // ------------------------------------------------------------------

    fn apply_filter(&mut self) {
        let query = self.filter_input.clone();
        match self.step {
            Step::PickRepo => {
                let mut scored: Vec<((String, String), i32)> = self
                    .dev_dirs
                    .iter()
                    .filter_map(|(n, p)| {
                        let best = [n.as_str(), p.as_str()]
                            .iter()
                            .filter_map(|c| crate::fuzzy::fuzzy_match_multi(&query, c))
                            .min();
                        best.map(|score| ((n.clone(), p.clone()), score))
                    })
                    .collect();
                // Remotes sort after locals on equal score.
                scored.sort_by(|a, b| {
                    a.1.cmp(&b.1)
                        .then_with(|| self.remote_slugs.contains(&a.0 .1).cmp(&self.remote_slugs.contains(&b.0 .1)))
                        .then_with(|| a.0 .0.to_lowercase().cmp(&b.0 .0.to_lowercase()))
                });
                self.filtered_dirs = scored.into_iter().map(|((n, p), _)| (n, p)).collect();
                self.repo_list_state = ListState::default();
                if !self.filtered_dirs.is_empty() {
                    self.repo_list_state.select(Some(0));
                }
            }
            Step::PickBranch => {
                let mut scored: Vec<(String, i32)> = self
                    .branches
                    .iter()
                    .filter_map(|b| crate::fuzzy::fuzzy_match_multi(&query, b).map(|s| (b.clone(), s)))
                    .collect();
                // Remotes sort after locals on equal score.
                scored.sort_by(|a, b| {
                    a.1.cmp(&b.1)
                        .then_with(|| self.remote_only_branches.contains(&a.0).cmp(&self.remote_only_branches.contains(&b.0)))
                        .then_with(|| a.0.to_lowercase().cmp(&b.0.to_lowercase()))
                });
                self.filtered_branches = scored.into_iter().map(|(b, _)| b).collect();
                self.branch_list_state = ListState::default();
                if !self.filtered_branches.is_empty() {
                    self.branch_list_state.select(Some(0));
                }
            }
            Step::PickCloneDir => {
                // Stable sort keeps the configured order on ties.
                let mut scored: Vec<(String, i32)> = self
                    .clone_dirs
                    .iter()
                    .filter_map(|d| crate::fuzzy::fuzzy_match_multi(&query, d).map(|s| (d.clone(), s)))
                    .collect();
                scored.sort_by_key(|(_, s)| *s);
                self.filtered_clone_dirs = scored.into_iter().map(|(d, _)| d).collect();
                self.clone_dir_list_state = ListState::default();
                if !self.filtered_clone_dirs.is_empty() {
                    self.clone_dir_list_state.select(Some(0));
                }
            }
            Step::PickOwner => {
                let mut scored: Vec<(String, i32)> = self
                    .owners
                    .iter()
                    .filter_map(|o| crate::fuzzy::fuzzy_match_multi(&query, o).map(|s| (o.clone(), s)))
                    .collect();
                scored.sort_by_key(|(_, s)| *s);
                self.filtered_owners = scored.into_iter().map(|(o, _)| o).collect();
                self.owner_list_state = ListState::default();
                if !self.filtered_owners.is_empty() {
                    self.owner_list_state.select(Some(0));
                }
            }
            Step::PickAgent | Step::ConfirmReset | Step::EnterName => {}
            Step::PickSubsystem => {
                let mut scored: Vec<(String, i32)> = self
                    .subsystems
                    .iter()
                    .filter_map(|s| crate::fuzzy::fuzzy_match_multi(&query, s).map(|sc| (s.clone(), sc)))
                    .collect();
                scored.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.to_lowercase().cmp(&b.0.to_lowercase())));
                self.filtered_subsystems = scored.into_iter().map(|(s, _)| s).collect();
                self.subsystem_list_state = ListState::default();
                // Always have root at index 0
                self.subsystem_list_state.select(Some(0));
            }
        }
    }

    // ------------------------------------------------------------------
    // List navigation
    // ------------------------------------------------------------------

    fn list_len(&self) -> usize {
        match self.step {
            Step::PickRepo => self.filtered_dirs.len() + 2, // +2 for "add repo" and "create repo"
            Step::PickBranch => self.filtered_branches.len() + self.extra_rows().len(),
            Step::PickCloneDir => self.filtered_clone_dirs.len(),
            Step::PickOwner => self.filtered_owners.len(),
            Step::EnterName => 0,
            Step::ConfirmReset => 2,
            Step::PickAgent => self.agents.len(),
            Step::PickSubsystem => self.filtered_subsystems.len() + 1, // +1 for root
        }
    }

    /// A digits-only query offers its PR unless a branch has exactly that name.
    fn extra_rows(&self) -> Vec<ExtraRow> {
        let query = &self.filter_input;
        let mut rows = Vec::new();
        if query.is_empty() || self.filtered_branches.contains(query) {
            return rows;
        }
        if let Ok(n) = query.parse::<i64>() {
            if query.chars().all(|c| c.is_ascii_digit()) {
                rows.push(ExtraRow::Pr(n));
            }
        }
        rows.push(ExtraRow::NewBranch);
        rows
    }

    fn selected_index(&self) -> Option<usize> {
        match self.step {
            Step::PickRepo => self.repo_list_state.selected(),
            Step::PickBranch => self.branch_list_state.selected(),
            Step::PickCloneDir => self.clone_dir_list_state.selected(),
            Step::PickOwner => self.owner_list_state.selected(),
            Step::EnterName => None,
            Step::ConfirmReset => self.reset_list_state.selected(),
            Step::PickAgent => self.agent_list_state.selected(),
            Step::PickSubsystem => self.subsystem_list_state.selected(),
        }
    }

    fn select_index(&mut self, idx: usize) {
        match self.step {
            Step::PickRepo => self.repo_list_state.select(Some(idx)),
            Step::PickBranch => self.branch_list_state.select(Some(idx)),
            Step::PickCloneDir => self.clone_dir_list_state.select(Some(idx)),
            Step::PickOwner => self.owner_list_state.select(Some(idx)),
            Step::EnterName => {}
            Step::ConfirmReset => self.reset_list_state.select(Some(idx)),
            Step::PickAgent => self.agent_list_state.select(Some(idx)),
            Step::PickSubsystem => self.subsystem_list_state.select(Some(idx)),
        }
    }

    fn move_selection(&mut self, delta: i32) {
        let len = self.list_len();
        if len == 0 {
            return;
        }
        let current = self.selected_index().unwrap_or(0) as i32;
        let next = (current + delta).rem_euclid(len as i32) as usize;
        self.select_index(next);
    }

    // ------------------------------------------------------------------
    // Confirm selection (Enter on list)
    // ------------------------------------------------------------------

    fn confirm_selection(&mut self, manager: &Manager) -> ScreenAction {
        match self.step {
            Step::PickRepo => self.confirm_repo(manager),
            Step::PickBranch => self.confirm_branch(manager),
            Step::PickCloneDir => self.confirm_clone_dir(),
            Step::PickOwner => self.confirm_owner(),
            Step::EnterName => self.confirm_name(manager),
            Step::ConfirmReset => self.confirm_reset(manager),
            Step::PickAgent => self.confirm_agent(manager),
            Step::PickSubsystem => self.confirm_subsystem(manager),
        }
    }

    fn confirm_repo(&mut self, manager: &Manager) -> ScreenAction {
        let idx = match self.repo_list_state.selected() {
            Some(i) => i,
            None => {
                if !self.filtered_dirs.is_empty() {
                    0
                } else {
                    // No items, maybe "add repo" is the only option
                    self.enter_repo_path_mode();
                    return ScreenAction::None;
                }
            }
        };
        if idx == self.filtered_dirs.len() + 1 {
            self.start_owner_lookup();
            return ScreenAction::None;
        }
        if idx >= self.filtered_dirs.len() {
            // "Add repo" item
            self.enter_repo_path_mode();
            return ScreenAction::None;
        }
        let (name, path) = self.filtered_dirs[idx].clone();
        if self.remote_slugs.contains(&path) {
            let dirs = manager.repos_dirs();
            if let [only] = dirs.as_slice() {
                self.start_clone(only, path);
            } else {
                self.go_to_clone_dir_step(path, &dirs);
            }
            return ScreenAction::None;
        }
        self.selected_repo = Some(SelectedRepo { name, path });
        self.go_to_branch_step();
        ScreenAction::None
    }

    fn go_to_clone_dir_step(&mut self, slug: String, dirs: &[PathBuf]) {
        self.step = Step::PickCloneDir;
        self.pending_clone = Some(slug);
        self.clone_dirs = dirs.iter().map(|d| d.to_string_lossy().to_string()).collect();
        self.filtered_clone_dirs = self.clone_dirs.clone();
        self.clone_dir_list_state = ListState::default();
        self.clone_dir_list_state.select(Some(0));
        self.filter_input.clear();
        self.filter_cursor = 0;
        self.error.clear();
    }

    fn confirm_clone_dir(&mut self) -> ScreenAction {
        let Some(dir) = self
            .clone_dir_list_state
            .selected()
            .and_then(|i| self.filtered_clone_dirs.get(i))
            .cloned()
        else {
            return ScreenAction::None;
        };
        let slug = self.pending_clone.clone().unwrap_or_default();
        // A create stays put so a failure leaves the user on this step.
        if !self.creating_repo {
            self.go_to_repo_step();
        }
        self.start_clone(Path::new(&dir), slug);
        ScreenAction::None
    }

    fn confirm_branch(&mut self, manager: &Manager) -> ScreenAction {
        let idx = self.branch_list_state.selected().unwrap_or(0);
        if let Some(name) = self.filtered_branches.get(idx).cloned() {
            if self.remote_only_branches.contains(&name) {
                return self.start_remote_pick(RemotePick::Branch(name));
            }
            self.selected_branch = Some(name);
        } else {
            match self.extra_rows().get(idx - self.filtered_branches.len()) {
                Some(ExtraRow::Pr(n)) => return self.start_remote_pick(RemotePick::Pr(*n)),
                // Typed text names a new branch off the default branch, unless it's a remote
                // branch the list hasn't loaded yet: that would be created from the default.
                Some(ExtraRow::NewBranch) if self.branch_job.is_some() => {
                    self.error = "Still loading remote branches; try again in a moment.".to_string();
                    return ScreenAction::None;
                }
                Some(ExtraRow::NewBranch) => self.selected_branch = Some(self.filter_input.clone()),
                None => return ScreenAction::None,
            }
        }
        self.advance_after_branch(manager)
    }

    fn confirm_reset(&mut self, manager: &Manager) -> ScreenAction {
        self.reset_to_origin = self.reset_list_state.selected() == Some(1);
        self.advance_after_branch(manager)
    }

    fn confirm_agent(&mut self, manager: &Manager) -> ScreenAction {
        let idx = self.agent_list_state.selected().unwrap_or(0);
        self.selected_agent = self.agents.get(idx).cloned();
        self.advance_after_agent(manager)
    }

    fn confirm_subsystem(&mut self, manager: &Manager) -> ScreenAction {
        // Index 0 = root, 1+ = subsystem entries
        self.create_session(manager)
    }

    // ------------------------------------------------------------------
    // Rendering helpers
    // ------------------------------------------------------------------

    fn title(&self) -> String {
        match self.step {
            Step::PickRepo => "Step 1 - Select Repository".to_string(),
            Step::PickBranch => {
                let repo_name = self.selected_repo.as_ref().map(|r| r.name.as_str()).unwrap_or("?");
                format!("Step 2 - Select Branch ({})", repo_name)
            }
            Step::ConfirmReset => format!(
                "'{}' has {} local-only commit(s) not on origin",
                self.selected_branch.as_deref().unwrap_or("?"),
                self.local_only
            ),
            Step::PickCloneDir => format!(
                "Clone {} into...",
                self.pending_clone.as_deref().unwrap_or("?")
            ),
            Step::PickOwner => "New repo - Select Owner".to_string(),
            Step::EnterName => format!("New repo - Name ({})", self.new_repo_owner.as_deref().unwrap_or("?")),
            Step::PickAgent => {
                let repo_name = self.selected_repo.as_ref().map(|r| r.name.as_str()).unwrap_or("?");
                format!("Step 3 - Agent ({})", repo_name)
            }
            Step::PickSubsystem => {
                let repo_name = self.selected_repo.as_ref().map(|r| r.name.as_str()).unwrap_or("?");
                format!("Step 4 - Working Directory ({})", repo_name)
            }
        }
    }

    fn hint(&self) -> &str {
        if self.awaiting_repo_path {
            return "Enter the full path to a git repo, then press Enter.";
        }
        match self.step {
            Step::PickRepo => "Type to filter. Enter to select. Escape to cancel.",
            Step::PickBranch => "Type to filter, a new branch name, or a PR number. Enter to confirm.",
            Step::PickCloneDir => "Pick the directory to clone into. Enter to confirm. Escape to go back.",
            Step::PickOwner => "Pick the account or org that will own the repo. Enter to confirm. Escape to go back.",
            Step::EnterName => "Name the new private repo. Enter to create and clone it. Escape to go back.",
            Step::ConfirmReset => "Reset discards them from the branch (recoverable via reflog). Enter to confirm. Escape to go back.",
            Step::PickAgent => "Pick the agent to launch. Enter to confirm. Escape to go back.",
            Step::PickSubsystem => "Pick a subsystem to start in, or select root. Enter to confirm.",
        }
    }

    fn placeholder(&self) -> &str {
        if self.awaiting_repo_path {
            return "e.g. /home/you/dev/myproject";
        }
        match self.step {
            Step::PickRepo => "Filter repos...",
            Step::PickBranch => "Filter, new branch, or PR number...",
            Step::PickCloneDir => "Filter directories...",
            Step::PickOwner => "Filter owners...",
            Step::EnterName => "Repo name...",
            Step::PickAgent | Step::ConfirmReset => "",
            Step::PickSubsystem => "Filter...",
        }
    }

    fn build_list_items(&self) -> Vec<ListItem<'_>> {
        match self.step {
            Step::PickRepo => {
                let mut items: Vec<ListItem> = self
                    .filtered_dirs
                    .iter()
                    .map(|(name, path)| {
                        let line = Line::from(vec![
                            Span::styled(name.as_str(), Style::default().fg(theme::TEXT).add_modifier(Modifier::BOLD)),
                            Span::styled("  ", Style::default()),
                            Span::styled(path.as_str(), Style::default().fg(theme::TEXT_DIM)),
                        ]);
                        ListItem::new(line)
                    })
                    .collect();
                items.push(ListItem::new(Span::styled(
                    "+ Add new repo path...",
                    Style::default().fg(theme::GREEN),
                )));
                items.push(ListItem::new(Span::styled(
                    "+ Create new repo...",
                    Style::default().fg(theme::GREEN),
                )));
                items
            }
            Step::PickBranch => {
                let mut items: Vec<ListItem> = self
                    .filtered_branches
                    .iter()
                    .map(|b| {
                        let mut spans = vec![Span::styled(b.as_str(), Style::default().fg(theme::TEXT))];
                        if self.remote_only_branches.contains(b) {
                            spans.push(Span::styled(" (remote)", Style::default().fg(theme::TEXT_DIM)));
                        }
                        ListItem::new(Line::from(spans))
                    })
                    .collect();
                for row in self.extra_rows() {
                    let (label, typed) = match row {
                        ExtraRow::Pr(n) => ("+ PR ".to_string(), format!("#{}", n)),
                        ExtraRow::NewBranch => ("+ New branch: ".to_string(), self.filter_input.clone()),
                    };
                    items.push(ListItem::new(Line::from(vec![
                        Span::styled(label, Style::default().fg(theme::GREEN)),
                        Span::styled(typed, Style::default().fg(theme::GREEN).add_modifier(Modifier::BOLD)),
                    ])));
                }
                items
            }
            Step::PickCloneDir => self
                .filtered_clone_dirs
                .iter()
                .map(|d| ListItem::new(Span::styled(d.as_str(), Style::default().fg(theme::TEXT))))
                .collect(),
            Step::PickOwner => self
                .filtered_owners
                .iter()
                .map(|o| ListItem::new(Span::styled(o.as_str(), Style::default().fg(theme::TEXT))))
                .collect(),
            Step::EnterName => Vec::new(),
            Step::ConfirmReset => {
                let origin = format!("Reset to origin/{}", self.selected_branch.as_deref().unwrap_or("?"));
                ["Keep local branch as is".to_string(), origin]
                    .into_iter()
                    .map(|c| ListItem::new(Span::styled(c, Style::default().fg(theme::TEXT))))
                    .collect()
            }
            Step::PickAgent => self
                .agents
                .iter()
                .map(|a| ListItem::new(Span::styled(a.as_str(), Style::default().fg(theme::TEXT))))
                .collect(),
            Step::PickSubsystem => {
                let mut items: Vec<ListItem> = Vec::new();
                items.push(ListItem::new(Span::styled(
                    "/ (root)",
                    Style::default().fg(theme::TEXT).add_modifier(Modifier::BOLD),
                )));
                for sub in &self.filtered_subsystems {
                    items.push(ListItem::new(Span::styled(
                        sub.as_str(),
                        Style::default().fg(theme::TEXT),
                    )));
                }
                items
            }
        }
    }
}

impl ScreenBehavior for NewSessionScreen {
    fn render(&self, f: &mut Frame, area: Rect, _manager: &Manager) {
        let title = self.title();
        let inner = render_modal_box(f, area, &title, 80, 28);

        // Layout: hint (1) + gap (1) + input (1) + gap (1) + list (variable) + error (1)
        let chunks = Layout::vertical([
            Constraint::Length(1), // hint
            Constraint::Length(1), // spacer
            Constraint::Length(1), // filter input
            Constraint::Length(1), // spacer
            Constraint::Min(4),   // list
            Constraint::Length(1), // error
        ])
        .split(inner);

        // Hint
        let hint = Paragraph::new(Span::styled(self.hint(), Style::default().fg(theme::TEXT_DIM)))
            .alignment(Alignment::Center);
        f.render_widget(hint, chunks[0]);

        // Filter input
        if self.filter_input.is_empty() && !self.awaiting_repo_path {
            // Show placeholder
            let ph = Paragraph::new(Span::styled(
                self.placeholder(),
                Style::default().fg(Color::Rgb(0x66, 0x66, 0x66)),
            ));
            f.render_widget(ph, chunks[2]);
            // Still show cursor at position 0
            let cursor_area = Rect { x: chunks[2].x, y: chunks[2].y, width: chunks[2].width, height: 1 };
            render_input(f, cursor_area, "", 0);
        } else {
            render_input(f, chunks[2], &self.filter_input, self.filter_cursor);
        }

        // List (only show when not in path entry mode, or always show for context)
        if !self.awaiting_repo_path {
            let items = self.build_list_items();
            let list_state = match self.step {
                Step::PickRepo => &self.repo_list_state,
                Step::PickBranch => &self.branch_list_state,
                Step::PickCloneDir => &self.clone_dir_list_state,
                Step::PickOwner | Step::EnterName => &self.owner_list_state,
                Step::ConfirmReset => &self.reset_list_state,
                Step::PickAgent => &self.agent_list_state,
                Step::PickSubsystem => &self.subsystem_list_state,
            };

            let list = List::new(items)
                .block(
                    Block::default()
                        .borders(Borders::ALL)
                        .border_style(Style::default().fg(theme::ACCENT))
                        .style(Style::default().bg(theme::BG)),
                )
                .highlight_style(
                    Style::default()
                        .bg(theme::CURSOR_BG)
                        .add_modifier(Modifier::BOLD),
                )
                .highlight_symbol("> ");

            let mut state = list_state.clone();
            f.render_stateful_widget(list, chunks[4], &mut state);
        }

        if self.awaiting_repo_path {
            self.path_completer.render(f, chunks[4]);
        }

        // Error, else background-work indicator
        if !self.error.is_empty() {
            let err = Paragraph::new(Span::styled(&self.error[..], theme::style_error()))
                .alignment(Alignment::Center);
            f.render_widget(err, chunks[5]);
        } else if let Some(line) = self
            .clone_job
            .as_ref()
            .map(|j| j.indicator_line())
            .or_else(|| self.owners_job.as_ref().map(|j| j.indicator_line()))
            .or_else(|| self.pick_job.as_ref().map(|j| j.indicator_line()))
            .or_else(|| self.fetch_job.as_ref().map(|j| j.indicator_line()))
            .or_else(|| self.branch_job.as_ref().map(|j| j.indicator_line()))
        {
            f.render_widget(Paragraph::new(line).alignment(Alignment::Center), chunks[5]);
        }
    }

    fn tick(&mut self, manager: &mut Manager) -> ScreenAction {
        self.apply_fetch_results();
        self.apply_owners_results();
        self.apply_clone_results();
        self.apply_branch_job_results();
        self.apply_pick_results(manager)
    }

    fn handle_event(&mut self, event: &Event, manager: &mut Manager) -> ScreenAction {
        if self.clone_job.is_some() || self.pick_job.is_some() || self.owners_job.is_some() {
            return ScreenAction::None;
        }
        if let Event::Key(KeyEvent { code, kind: KeyEventKind::Press, modifiers, .. }) = event {
            if !matches!(code, KeyCode::Tab | KeyCode::BackTab) {
                self.path_completer.reset();
            }
            match code {
                KeyCode::Esc => {
                    if self.awaiting_repo_path {
                        // Cancel path entry, return to repo list
                        self.awaiting_repo_path = false;
                        self.filter_input.clear();
                        self.filter_cursor = 0;
                        self.error.clear();
                        self.filtered_dirs = self.dev_dirs.clone();
                        self.repo_list_state = ListState::default();
                        if !self.filtered_dirs.is_empty() {
                            self.repo_list_state.select(Some(0));
                        }
                        return ScreenAction::None;
                    }
                    match self.step {
                        Step::PickRepo => return ScreenAction::Pop,
                        Step::PickBranch => {
                            self.go_to_repo_step();
                            return ScreenAction::None;
                        }
                        Step::PickCloneDir => {
                            if self.creating_repo {
                                let name = repo_name(self.pending_clone.as_deref().unwrap_or("")).to_string();
                                self.go_to_name_step(&name);
                            } else {
                                self.go_to_repo_step();
                            }
                            return ScreenAction::None;
                        }
                        Step::PickOwner => {
                            self.go_to_repo_step();
                            return ScreenAction::None;
                        }
                        Step::EnterName => {
                            self.leave_name_step();
                            return ScreenAction::None;
                        }
                        Step::PickAgent | Step::ConfirmReset => {
                            self.go_to_branch_step();
                            return ScreenAction::None;
                        }
                        Step::PickSubsystem => {
                            self.go_to_agent_step();
                            return ScreenAction::None;
                        }
                    }
                }
                KeyCode::Enter => {
                    if self.awaiting_repo_path {
                        return self.finish_add_repo(manager);
                    }
                    return self.confirm_selection(manager);
                }
                KeyCode::Up => {
                    if !self.awaiting_repo_path {
                        self.move_selection(-1);
                    }
                    return ScreenAction::None;
                }
                KeyCode::Down => {
                    if !self.awaiting_repo_path {
                        self.move_selection(1);
                    }
                    return ScreenAction::None;
                }
                KeyCode::Tab => {
                    if self.awaiting_repo_path {
                        self.path_completer.complete(&mut self.filter_input, &mut self.filter_cursor, false);
                    } else {
                        self.move_selection(1);
                    }
                    return ScreenAction::None;
                }
                KeyCode::BackTab => {
                    if self.awaiting_repo_path {
                        self.path_completer.complete(&mut self.filter_input, &mut self.filter_cursor, true);
                    } else {
                        self.move_selection(-1);
                    }
                    return ScreenAction::None;
                }
                KeyCode::Char(c @ ('j' | 'n' | 'k' | 'p')) if modifiers.contains(crossterm::event::KeyModifiers::CONTROL) => {
                    // Vim/Emacs-style nav while filter input has focus. Other Ctrl
                    // chords (Ctrl+U, Ctrl+W) fall through to the input handler.
                    if !self.awaiting_repo_path {
                        match c {
                            'j' | 'n' => self.move_selection(1),
                            'k' | 'p' => self.move_selection(-1),
                            _ => {}
                        }
                    }
                    return ScreenAction::None;
                }
                _ => {
                    // Text input for filter
                    input_handle_key(&mut self.filter_input, &mut self.filter_cursor, *code, *modifiers);
                    if !self.awaiting_repo_path {
                        self.apply_filter();
                    }
                    self.error.clear();
                }
            }
        }
        ScreenAction::None
    }

    fn is_modal(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fuzzy::fuzzy_match_multi;
    use crate::git::GitError;

    #[test]
    fn remote_only_drops_repos_that_match_a_local_origin_case_insensitively() {
        let locals: HashSet<String> = ["faradayio/aviary".to_string()].into();
        let remotes = vec!["FaradayIO/Aviary".to_string(), "faradayio/other".to_string()];
        let kept = remote_only(remotes, &locals);
        assert_eq!(kept, vec!["faradayio/other".to_string()]);
    }

    #[test]
    fn clone_dest_is_repos_dir_joined_with_repo_name() {
        let dest = clone_dest(Path::new("/dev"), "faradayio/aviary");
        assert_eq!(dest, Path::new("/dev/aviary"));
    }

    fn entries() -> (Vec<(String, String)>, HashSet<String>) {
        let mut dirs = vec![
            ("zeta".to_string(), "/dev/zeta".to_string()),
            ("aviary".to_string(), "/dev/aviary".to_string()),
        ];
        let mut slugs = HashSet::new();
        merge_remote_entries(
            &mut dirs,
            &mut slugs,
            vec!["o/alpha".to_string(), "o/aviary".to_string(), "p/alpha".to_string()],
        );
        (dirs, slugs)
    }

    #[test]
    fn merged_remotes_follow_locals_and_are_tagged_and_selectable() {
        let (dirs, slugs) = entries();
        assert_eq!(slugs.len(), 3);
        let first_remote = dirs.iter().position(|(_, p)| slugs.contains(p)).unwrap();
        assert!(dirs[..first_remote].iter().all(|(_, p)| !slugs.contains(p)));
        assert!(dirs[first_remote..].iter().all(|(_, p)| slugs.contains(p)));
        for (label, path) in &dirs[first_remote..] {
            assert!(label.ends_with("(remote)"), "{label}");
            assert!(path.contains('/') && !path.starts_with('/'), "{path}");
        }
    }

    #[test]
    fn colliding_remote_names_fall_back_to_owner_qualified_labels() {
        let (dirs, _) = entries();
        let labels: Vec<&str> = dirs.iter().map(|(l, _)| l.as_str()).collect();
        let unique: HashSet<&str> = labels.iter().copied().collect();
        assert_eq!(unique.len(), labels.len(), "labels must be distinguishable: {labels:?}");
    }

    fn gh_ok_listing() -> Gh {
        Gh {
            list_repos: || Ok(vec!["o/remote-one".to_string()]),
            clone: |_, dest| {
                std::fs::create_dir_all(dest.join(".git")).map_err(|e| GitError(e.to_string()))
            },
            owners: || Ok(vec!["me".to_string()]),
            create_repo: |_| Ok(()),
            remote_branches: |_| Ok(Vec::new()),
            fetch_branch: |_, _| Ok(()),
            pr_branch: |_, n| Ok(format!("pr-{n}")),
        }
    }

    fn screen_with(gh: Gh) -> (NewSessionScreen, Manager, tempfile::TempDir) {
        let tmp = tempfile::tempdir().unwrap();
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::db::init_schema(&conn);
        let manager = Manager::new(conn);
        manager.set_config("repos_dir", tmp.path().to_str().unwrap());
        (NewSessionScreen::new_with(&manager, gh), manager, tmp)
    }

    fn settle(screen: &mut NewSessionScreen, manager: &mut Manager, done: impl Fn(&NewSessionScreen) -> bool) {
        while !done(screen) {
            screen.tick(manager);
            std::thread::yield_now();
        }
    }

    fn press_enter(screen: &mut NewSessionScreen, manager: &mut Manager) {
        let ev = Event::Key(KeyEvent::new(KeyCode::Enter, crossterm::event::KeyModifiers::NONE));
        screen.handle_event(&ev, manager);
    }

    #[test]
    fn fetched_remotes_merge_into_the_visible_list_and_picking_one_clones_then_advances() {
        let (mut screen, mut manager, tmp) = screen_with(gh_ok_listing());
        assert!(screen.filtered_dirs.is_empty(), "list opens local-only");

        settle(&mut screen, &mut manager, |s| s.fetch_job.is_none());
        assert_eq!(screen.filtered_dirs.len(), 1);
        assert!(screen.remote_slugs.contains(&screen.filtered_dirs[0].1));

        press_enter(&mut screen, &mut manager);
        assert!(screen.clone_job.is_some(), "remote pick must start a clone, not advance");
        assert_eq!(screen.step, Step::PickRepo);

        settle(&mut screen, &mut manager, |s| s.clone_job.is_none());
        assert_eq!(screen.step, Step::PickBranch);
        let repo = screen.selected_repo.as_ref().unwrap();
        assert_eq!(Path::new(&repo.path), tmp.path().join("remote-one"));
    }

    fn two_dir_screen() -> (NewSessionScreen, Manager, tempfile::TempDir, tempfile::TempDir) {
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::db::init_schema(&conn);
        let mut manager = Manager::new(conn);
        manager.set_config("repos_dir", &format!("{}\n{}", a.path().display(), b.path().display()));
        let mut screen = NewSessionScreen::new_with(&manager, gh_ok_listing());
        settle(&mut screen, &mut manager, |s| s.fetch_job.is_none());
        (screen, manager, a, b)
    }

    #[test]
    fn remote_pick_with_several_repos_dirs_asks_where_to_clone_defaulting_to_the_first() {
        let (mut screen, mut manager, _a, _b) = two_dir_screen();
        press_enter(&mut screen, &mut manager);
        assert_eq!(screen.step, Step::PickCloneDir);
        assert!(screen.clone_job.is_none(), "must not clone before a dir is chosen");
        assert_eq!(screen.clone_dir_list_state.selected(), Some(0));
        assert_eq!(screen.filtered_clone_dirs, manager.repos_dirs().iter().map(|d| d.to_string_lossy().to_string()).collect::<Vec<_>>());
    }

    #[test]
    fn chosen_repos_dir_determines_the_clone_destination() {
        let (mut screen, mut manager, _a, b) = two_dir_screen();
        press_enter(&mut screen, &mut manager);
        screen.move_selection(1);
        press_enter(&mut screen, &mut manager);
        assert_eq!(screen.step, Step::PickRepo);
        settle(&mut screen, &mut manager, |s| s.clone_job.is_none());
        assert_eq!(screen.step, Step::PickBranch);
        assert_eq!(Path::new(&screen.selected_repo.as_ref().unwrap().path), b.path().join("remote-one"));
    }

    #[test]
    fn esc_on_the_destination_step_returns_to_pick_repo_without_cloning() {
        let (mut screen, mut manager, a, _b) = two_dir_screen();
        press_enter(&mut screen, &mut manager);
        let ev = Event::Key(KeyEvent::new(KeyCode::Esc, crossterm::event::KeyModifiers::NONE));
        screen.handle_event(&ev, &mut manager);
        assert_eq!(screen.step, Step::PickRepo);
        assert!(screen.clone_job.is_none());
        assert!(!a.path().join("remote-one").exists());
    }

    #[test]
    fn failed_listing_leaves_the_local_list_with_a_notice_and_failed_clone_stays_on_pick_repo() {
        let gh = Gh {
            list_repos: || Err(GitError("not logged in".into())),
            clone: |_, _| Err(GitError("boom".into())),
            ..gh_ok_listing()
        };
        let (mut screen, mut manager, _tmp) = screen_with(gh);
        settle(&mut screen, &mut manager, |s| s.fetch_job.is_none());
        assert!(screen.filtered_dirs.is_empty());
        assert!(screen.error.contains("not logged in"));

        screen.merge_remotes(vec!["o/x".to_string()]);
        screen.error.clear();
        press_enter(&mut screen, &mut manager);
        settle(&mut screen, &mut manager, |s| s.clone_job.is_none());
        assert_eq!(screen.step, Step::PickRepo);
        assert!(screen.error.contains("boom"));
    }

    static CREATED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

    fn gh_creating() -> Gh {
        Gh {
            create_repo: |slug| {
                CREATED.lock().unwrap().push(slug.to_string());
                Ok(())
            },
            ..gh_ok_listing()
        }
    }

    fn press(screen: &mut NewSessionScreen, manager: &mut Manager, code: KeyCode) {
        let ev = Event::Key(KeyEvent::new(code, crossterm::event::KeyModifiers::NONE));
        screen.handle_event(&ev, manager);
    }

    /// Select the "+ Create new repo..." row and wait for the owner lookup to land.
    fn start_create(screen: &mut NewSessionScreen, manager: &mut Manager) {
        settle(screen, manager, |s| s.fetch_job.is_none());
        screen.select_index(screen.list_len() - 1);
        press_enter(screen, manager);
        assert!(screen.owners_job.is_some(), "lookup runs on a job");
        settle(screen, manager, |s| s.owners_job.is_none());
    }

    #[test]
    fn repo_names_accepted_are_nonempty_github_charset_and_never_dot_entries() {
        let candidates = ["", ".", "..", "a", "a.b", "a_b-c", "A1", "a b", "a/b", "a\u{e9}", "-", "...", "a!", " "];
        for name in candidates {
            if validate_repo_name(name).is_ok() {
                assert!(!name.is_empty() && name != "." && name != "..", "{name:?}");
                assert!(name.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c)), "{name:?}");
            }
        }
        assert!(validate_repo_name("fine-name_1.x").is_ok());
        for bad in ["", ".", "..", "a b", "a/b"] {
            assert!(validate_repo_name(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn with_a_single_owner_the_owner_step_is_skipped() {
        let (mut screen, mut manager, _tmp) = screen_with(gh_creating());
        start_create(&mut screen, &mut manager);
        assert_eq!(screen.step, Step::EnterName);
        assert_eq!(screen.new_repo_owner.as_deref(), Some("me"));
    }

    #[test]
    fn creating_a_repo_picks_owner_then_name_then_creates_and_clones_into_pick_branch() {
        let gh = Gh { owners: || Ok(vec!["me".into(), "acme".into()]), ..gh_creating() };
        let (mut screen, mut manager, tmp) = screen_with(gh);
        start_create(&mut screen, &mut manager);
        assert_eq!(screen.step, Step::PickOwner);
        assert_eq!(screen.filtered_owners, ["me", "acme"], "login first");
        assert_eq!(screen.owner_list_state.selected(), Some(0));
        screen.move_selection(1);
        press_enter(&mut screen, &mut manager);
        assert_eq!(screen.step, Step::EnterName);

        type_str(&mut screen, &mut manager, "wiring-new");
        press_enter(&mut screen, &mut manager);
        assert!(screen.clone_job.is_some(), "create+clone runs on a job");
        settle(&mut screen, &mut manager, |s| s.clone_job.is_none());

        assert!(CREATED.lock().unwrap().contains(&"acme/wiring-new".to_string()));
        assert_eq!(screen.step, Step::PickBranch);
        let repo = screen.selected_repo.as_ref().unwrap();
        assert_eq!(repo.name, "wiring-new");
        assert_eq!(Path::new(&repo.path), tmp.path().join("wiring-new"));
    }

    #[test]
    fn several_repos_dirs_ask_for_the_destination_and_escape_returns_to_the_name() {
        let (mut screen, mut manager, a, b) = two_dir_screen();
        screen.select_index(screen.list_len() - 1);
        press_enter(&mut screen, &mut manager);
        settle(&mut screen, &mut manager, |s| s.owners_job.is_none());
        type_str(&mut screen, &mut manager, "dest-new");
        press_enter(&mut screen, &mut manager);
        assert_eq!(screen.step, Step::PickCloneDir);
        assert!(screen.clone_job.is_none());

        press(&mut screen, &mut manager, KeyCode::Esc);
        assert_eq!(screen.step, Step::EnterName);
        assert_eq!(screen.filter_input, "dest-new");

        press_enter(&mut screen, &mut manager);
        screen.move_selection(1);
        press_enter(&mut screen, &mut manager);
        settle(&mut screen, &mut manager, |s| s.clone_job.is_none());
        assert_eq!(screen.step, Step::PickBranch);
        assert_eq!(Path::new(&screen.selected_repo.as_ref().unwrap().path), b.path().join("dest-new"));
        assert!(!a.path().join("dest-new").exists());
    }

    #[test]
    fn invalid_or_duplicate_names_are_rejected_before_anything_is_created() {
        let (mut screen, mut manager, tmp) = screen_with(Gh {
            owners: || Ok(vec!["o".into()]),
            ..gh_creating()
        });
        std::fs::create_dir_all(tmp.path().join("LocalRepo/.git")).unwrap();
        screen.dev_dirs = vec![("LocalRepo".into(), tmp.path().join("LocalRepo").to_string_lossy().to_string())];
        settle(&mut screen, &mut manager, |s| s.fetch_job.is_none());
        screen.filtered_dirs = screen.dev_dirs.clone();
        screen.select_index(screen.list_len() - 1);
        press_enter(&mut screen, &mut manager);
        settle(&mut screen, &mut manager, |s| s.owners_job.is_none());
        assert_eq!(screen.step, Step::EnterName);

        for name in ["", "bad name", "..", "localrepo", "remote-one", "Remote-One"] {
            screen.go_to_name_step(name);
            press_enter(&mut screen, &mut manager);
            assert_eq!(screen.step, Step::EnterName, "{name:?}");
            assert!(!screen.error.is_empty(), "{name:?}");
            assert!(screen.clone_job.is_none(), "{name:?}");
        }
        assert!(CREATED.lock().unwrap().iter().all(|s| !s.starts_with("o/")));
    }

    #[test]
    fn failed_create_stays_on_the_name_step_with_the_error() {
        let gh = Gh { create_repo: |_| Err(GitError("name already exists".into())), ..gh_ok_listing() };
        let (mut screen, mut manager, tmp) = screen_with(gh);
        start_create(&mut screen, &mut manager);
        type_str(&mut screen, &mut manager, "taken");
        press_enter(&mut screen, &mut manager);
        settle(&mut screen, &mut manager, |s| s.clone_job.is_none());
        assert_eq!(screen.step, Step::EnterName);
        assert!(screen.error.contains("name already exists"));
        assert_eq!(screen.filter_input, "taken");
        assert!(!tmp.path().join("taken").exists(), "no clone after a failed create");
    }

    #[test]
    fn failed_create_with_several_dirs_stays_on_the_destination_step() {
        let gh = Gh { create_repo: |_| Err(GitError("no permission".into())), ..gh_ok_listing() };
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::db::init_schema(&conn);
        let mut manager = Manager::new(conn);
        manager.set_config("repos_dir", &format!("{}\n{}", a.path().display(), b.path().display()));
        let mut screen = NewSessionScreen::new_with(&manager, gh);
        start_create(&mut screen, &mut manager);
        type_str(&mut screen, &mut manager, "denied");
        press_enter(&mut screen, &mut manager);
        press_enter(&mut screen, &mut manager);
        settle(&mut screen, &mut manager, |s| s.clone_job.is_none());
        assert_eq!(screen.step, Step::PickCloneDir);
        assert!(screen.error.contains("no permission"));
    }

    #[test]
    fn escape_walks_back_through_the_new_repo_steps() {
        let gh = Gh { owners: || Ok(vec!["me".into(), "acme".into()]), ..gh_creating() };
        let (mut screen, mut manager, _tmp) = screen_with(gh);
        start_create(&mut screen, &mut manager);
        press_enter(&mut screen, &mut manager);
        assert_eq!(screen.step, Step::EnterName);
        press(&mut screen, &mut manager, KeyCode::Esc);
        assert_eq!(screen.step, Step::PickOwner);
        press(&mut screen, &mut manager, KeyCode::Esc);
        assert_eq!(screen.step, Step::PickRepo);

        let (mut screen, mut manager, _tmp) = screen_with(gh_creating());
        start_create(&mut screen, &mut manager);
        assert_eq!(screen.step, Step::EnterName);
        press(&mut screen, &mut manager, KeyCode::Esc);
        assert_eq!(screen.step, Step::PickRepo);
        assert!(!screen.creating_repo);
    }

    static FETCHED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

    /// `main` and `local-one` are also local; only `feat/their-work` is remote-only.
    fn gh_with_remote_branches() -> Gh {
        Gh {
            remote_branches: |_| {
                Ok(["main", "local-one", "feat/their-work"].iter().map(|b| b.to_string()).collect())
            },
            fetch_branch: |_, b| {
                FETCHED.lock().unwrap().push(b.to_string());
                Ok(())
            },
            pr_branch: |_, n| Ok(format!("pr-{n}-head")),
            ..gh_ok_listing()
        }
    }

    fn type_str(screen: &mut NewSessionScreen, manager: &mut Manager, text: &str) {
        for c in text.chars() {
            let ev = Event::Key(KeyEvent::new(KeyCode::Char(c), crossterm::event::KeyModifiers::NONE));
            screen.handle_event(&ev, manager);
        }
    }

    /// A wizard on PickBranch for a real repo `proj` with local branches `main` and `local-one`.
    fn branch_screen(gh: Gh) -> (NewSessionScreen, Manager, tempfile::TempDir) {
        let (_, mut manager, tmp) = screen_with(gh);
        let repo = tmp.path().join("proj");
        std::fs::create_dir_all(&repo).unwrap();
        crate::git::tests::init_repo(&repo);
        crate::git::tests::git_out(&repo, &["branch", "local-one"]);
        let mut screen = NewSessionScreen::new_with(&manager, gh);
        settle(&mut screen, &mut manager, |s| s.fetch_job.is_none());
        let proj = screen.filtered_dirs.iter().position(|(_, p)| p.ends_with("proj")).unwrap();
        screen.repo_list_state.select(Some(proj));
        press_enter(&mut screen, &mut manager);
        assert_eq!(screen.step, Step::PickBranch);
        (screen, manager, tmp)
    }

    #[test]
    fn remote_only_branches_exclude_local_names_and_duplicates() {
        let local = vec!["main".to_string(), "dev".to_string()];
        let remote = ["main", "feat/a", "dev", "feat/a", "feat/b"].iter().map(|b| b.to_string()).collect();
        let only = remote_only_branches(remote, &local);
        assert!(only.iter().all(|b| !local.contains(b)));
        let unique: HashSet<&String> = only.iter().collect();
        assert_eq!(unique.len(), only.len());
        assert!(only.contains(&"feat/a".to_string()) && only.contains(&"feat/b".to_string()));
    }

    #[test]
    fn branch_list_shows_locals_at_once_then_merges_tagged_remote_only_branches() {
        let (mut screen, mut manager, _tmp) = branch_screen(gh_with_remote_branches());
        assert!(screen.remote_only_branches.is_empty(), "locals show before the fetch lands");
        let locals = screen.branches.clone();
        assert!(locals.contains(&"local-one".to_string()));

        settle(&mut screen, &mut manager, |s| s.branch_job.is_none());
        assert!(screen.branches.contains(&"feat/their-work".to_string()));
        for b in &screen.branches {
            assert_ne!(
                screen.remote_only_branches.contains(b),
                locals.contains(b),
                "{b} must be exactly one of local / remote-only"
            );
        }
        let unique: HashSet<&String> = screen.branches.iter().collect();
        assert_eq!(unique.len(), screen.branches.len());
    }

    #[test]
    fn pr_row_is_offered_only_for_all_digit_queries_without_an_exact_branch() {
        let (mut screen, _manager, _tmp) = branch_screen(gh_with_remote_branches());
        let has_pr = |s: &NewSessionScreen| s.extra_rows().iter().any(|r| matches!(r, ExtraRow::Pr(_)));
        for (query, expected) in [("123", true), ("12a", false), ("feat", false), ("-1", false), ("", false)] {
            screen.filter_input = query.to_string();
            screen.apply_filter();
            assert_eq!(has_pr(&screen), expected, "query {query:?}");
        }
        screen.branches.push("123".to_string());
        screen.filter_input = "123".to_string();
        screen.apply_filter();
        assert!(!has_pr(&screen), "a branch literally named 123 wins");
    }

    #[test]
    fn picking_a_remote_only_branch_fetches_it_and_roots_the_worktree_at_origin() {
        let (mut screen, mut manager, _tmp) = branch_screen(gh_with_remote_branches());
        settle(&mut screen, &mut manager, |s| s.branch_job.is_none());
        type_str(&mut screen, &mut manager, "their-work");
        press_enter(&mut screen, &mut manager);
        assert!(screen.pick_job.is_some(), "remote pick must fetch before advancing");
        assert_eq!(screen.step, Step::PickBranch);

        settle(&mut screen, &mut manager, |s| s.pick_job.is_none());
        assert_eq!(screen.step, Step::PickAgent);
        assert_eq!(screen.selected_branch.as_deref(), Some("feat/their-work"));
        assert!(screen.remote_start().is_some_and(|r| !r.reset));
        assert!(FETCHED.lock().unwrap().contains(&"feat/their-work".to_string()));
    }

    #[test]
    fn picking_a_pr_row_resolves_its_head_branch_then_behaves_like_a_remote_pick() {
        let (mut screen, mut manager, _tmp) = branch_screen(gh_with_remote_branches());
        settle(&mut screen, &mut manager, |s| s.branch_job.is_none());
        type_str(&mut screen, &mut manager, "4242");
        press_enter(&mut screen, &mut manager);
        settle(&mut screen, &mut manager, |s| s.pick_job.is_none());

        assert_eq!(screen.step, Step::PickAgent);
        assert_eq!(screen.selected_branch.as_deref(), Some("pr-4242-head"));
        assert!(screen.remote_start().is_some_and(|r| !r.reset));
        assert!(FETCHED.lock().unwrap().contains(&"pr-4242-head".to_string()));
    }

    #[test]
    fn a_typed_name_waits_for_the_remote_branch_list_instead_of_creating_a_new_branch() {
        let (mut screen, mut manager, _tmp) = branch_screen(gh_with_remote_branches());
        assert!(screen.branch_job.is_some());
        type_str(&mut screen, &mut manager, "feat/their-work");
        press_enter(&mut screen, &mut manager);
        assert_eq!(screen.step, Step::PickBranch);
        assert!(screen.selected_branch.is_none());
        assert!(!screen.error.is_empty());

        settle(&mut screen, &mut manager, |s| s.branch_job.is_none());
        press_enter(&mut screen, &mut manager);
        assert!(screen.pick_job.is_some(), "the loaded remote branch is fetched as a review");
    }

    #[test]
    fn local_and_typed_new_branches_keep_the_default_branch_start_point() {
        let (mut screen, mut manager, _tmp) = branch_screen(gh_with_remote_branches());
        settle(&mut screen, &mut manager, |s| s.branch_job.is_none());
        type_str(&mut screen, &mut manager, "local-one");
        press_enter(&mut screen, &mut manager);
        assert_eq!(screen.step, Step::PickAgent);
        assert_eq!(screen.selected_branch.as_deref(), Some("local-one"));
        assert!(screen.remote_start().is_none());

        screen.go_to_branch_step();
        settle(&mut screen, &mut manager, |s| s.branch_job.is_none());
        type_str(&mut screen, &mut manager, "brand-new");
        press_enter(&mut screen, &mut manager);
        assert!(screen.pick_job.is_none(), "a new branch needs no fetch");
        assert_eq!(screen.step, Step::PickAgent);
        assert_eq!(screen.selected_branch.as_deref(), Some("brand-new"));
        assert!(screen.remote_start().is_none());
    }

    #[test]
    fn failed_fetch_or_pr_lookup_stays_on_pick_branch_with_the_error() {
        let gh = Gh {
            fetch_branch: |_, _| Err(GitError("fetch boom".into())),
            ..gh_with_remote_branches()
        };
        let (mut screen, mut manager, _tmp) = branch_screen(gh);
        settle(&mut screen, &mut manager, |s| s.branch_job.is_none());
        type_str(&mut screen, &mut manager, "their-work");
        press_enter(&mut screen, &mut manager);
        settle(&mut screen, &mut manager, |s| s.pick_job.is_none());
        assert_eq!(screen.step, Step::PickBranch);
        assert!(screen.error.contains("fetch boom"));
        assert_eq!(screen.selected_branch, None);

        let gh = Gh {
            pr_branch: |_, _| Err(GitError("no such PR".into())),
            ..gh_with_remote_branches()
        };
        let (mut screen, mut manager, _tmp) = branch_screen(gh);
        settle(&mut screen, &mut manager, |s| s.branch_job.is_none());
        type_str(&mut screen, &mut manager, "7");
        press_enter(&mut screen, &mut manager);
        settle(&mut screen, &mut manager, |s| s.pick_job.is_none());
        assert_eq!(screen.step, Step::PickBranch);
        assert!(screen.error.contains("no such PR"));
        assert_eq!(screen.selected_branch, None);
    }

    /// A real repo whose local `feat/div` has a commit origin lacks; the PR row resolves to it.
    fn diverged_pr_screen() -> (NewSessionScreen, Manager, tempfile::TempDir) {
        use crate::git::tests::{git_out, repo_with_remote_branch};
        let tmp = tempfile::tempdir().unwrap();
        let (repo, _) = repo_with_remote_branch(tmp.path());
        git_out(&repo, &["checkout", "-q", "-b", "feat/r", "main"]);
        git_out(&repo, &["commit", "--allow-empty", "-qm", "local-only"]);
        git_out(&repo, &["checkout", "-q", "main"]);

        let gh = Gh { pr_branch: |_, _| Ok("feat/r".to_string()), ..gh_with_remote_branches() };
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::db::init_schema(&conn);
        let mut manager = Manager::new(conn);
        manager.set_config("repos_dir", tmp.path().to_str().unwrap());
        let mut screen = NewSessionScreen::new_with(&manager, gh);
        settle(&mut screen, &mut manager, |s| s.fetch_job.is_none());
        let idx = screen.filtered_dirs.iter().position(|(n, _)| n == "repo").unwrap();
        screen.repo_list_state.select(Some(idx));
        press_enter(&mut screen, &mut manager);
        settle(&mut screen, &mut manager, |s| s.branch_job.is_none());
        type_str(&mut screen, &mut manager, "99");
        press_enter(&mut screen, &mut manager);
        settle(&mut screen, &mut manager, |s| s.pick_job.is_none());
        (screen, manager, tmp)
    }

    #[test]
    fn a_diverged_local_copy_asks_before_review_and_defaults_to_keeping_it() {
        let (mut screen, mut manager, _tmp) = diverged_pr_screen();
        assert_eq!(screen.step, Step::ConfirmReset);
        assert_eq!(screen.local_only, 1);
        assert_eq!(screen.reset_list_state.selected(), Some(0), "reset must not be preselected");

        press_enter(&mut screen, &mut manager);
        assert_eq!(screen.step, Step::PickAgent);
        assert!(screen.remote_start().is_some_and(|r| !r.reset));
    }

    #[test]
    fn confirming_reset_sets_the_flag_and_escape_goes_back_without_it() {
        let (mut screen, mut manager, _tmp) = diverged_pr_screen();
        screen.move_selection(1);
        press_enter(&mut screen, &mut manager);
        assert_eq!(screen.step, Step::PickAgent);
        assert!(screen.remote_start().is_some_and(|r| r.reset));

        let (mut screen, mut manager, _tmp) = diverged_pr_screen();
        let esc = Event::Key(KeyEvent::new(KeyCode::Esc, crossterm::event::KeyModifiers::NONE));
        screen.handle_event(&esc, &mut manager);
        assert_eq!(screen.step, Step::PickBranch);
        assert!(screen.remote_start().is_none());
    }

    #[test]
    fn origin_counts_as_fetched_only_once_the_branch_step_fetch_succeeds() {
        let (mut screen, mut manager, _tmp) = branch_screen(gh_with_remote_branches());
        assert!(!screen.origin_fetched, "false while the fetch is in flight");
        settle(&mut screen, &mut manager, |s| s.branch_job.is_none());
        assert!(screen.origin_fetched);

        let gh = Gh { remote_branches: |_| Err(GitError("offline".into())), ..gh_with_remote_branches() };
        let (mut screen, mut manager, _tmp) = branch_screen(gh);
        settle(&mut screen, &mut manager, |s| s.branch_job.is_none());
        assert!(!screen.origin_fetched, "a failed fetch must keep the blocking fallback");
    }

    #[test]
    fn failed_remote_branch_refresh_keeps_the_local_list_with_a_notice() {
        let gh = Gh {
            remote_branches: |_| Err(GitError("offline".into())),
            ..gh_with_remote_branches()
        };
        let (mut screen, mut manager, _tmp) = branch_screen(gh);
        settle(&mut screen, &mut manager, |s| s.branch_job.is_none());
        assert!(screen.error.contains("offline"));
        assert!(screen.remote_only_branches.is_empty());
        assert!(screen.branches.contains(&"local-one".to_string()));
    }

    #[test]
    fn highlighting_a_repo_selects_it_without_filtering_the_list() {
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::db::init_schema(&conn);
        let manager = Manager::new(conn);
        manager.set_config("repos_dir", &format!("{}\n{}", a.path().display(), b.path().display()));
        for (dir, name) in [(&a, "alpha"), (&b, "zulu")] {
            let repo = dir.path().join(name);
            std::fs::create_dir_all(&repo).unwrap();
            crate::git::tests::init_repo(&repo);
        }
        let screen = NewSessionScreen::new_with(&manager, gh_ok_listing());
        let zulu = screen.filtered_dirs.iter().position(|(n, _)| n == "zulu").unwrap();
        let zulu_path = screen.filtered_dirs[zulu].1.clone();
        let total = screen.filtered_dirs.len();
        assert_ne!(zulu, 0);

        let screen = screen.with_highlighted_repo(&zulu_path);
        assert_eq!(screen.step, Step::PickRepo);
        assert_eq!(screen.repo_list_state.selected(), Some(zulu));
        assert_eq!(screen.filtered_dirs.len(), total);
    }

    #[test]
    fn agent_choices_always_include_the_default_exactly_once() {
        for default in ["claude", "pi", "omp"] {
            let agents = agent_choices(default);
            assert_eq!(agents.iter().filter(|a| *a == default).count(), 1);
            assert!(agents.contains(&"claude".to_string()) && agents.contains(&"pi".to_string()));
        }
    }

    /// Helper that mirrors what the picker's filter does post-change.
    fn rank(query: &str, items: &[&str]) -> Vec<String> {
        let mut scored: Vec<(String, i32)> = items
            .iter()
            .filter_map(|s| fuzzy_match_multi(query, s).map(|score| (s.to_string(), score)))
            .collect();
        scored.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.to_lowercase().cmp(&b.0.to_lowercase())));
        scored.into_iter().map(|(s, _)| s).collect()
    }

    #[test]
    fn filter_ranks_subsequence_above_substring_only() {
        let items = ["feat", "feature", "unrelated"];
        let ranked = rank("ft", &items);
        assert_eq!(ranked, vec!["feat".to_string(), "feature".to_string()]);
    }

    #[test]
    fn filter_alphabetic_tiebreak_when_scores_equal() {
        // Both candidates have the query char 'a' at position 0 -> identical
        // score (0) from fuzzy_match -> alphabetical tiebreak picks "aaa" first.
        let items = ["aaa", "abc"];
        let ranked = rank("a", &items);
        assert_eq!(ranked, vec!["aaa".to_string(), "abc".to_string()]);
    }
}
