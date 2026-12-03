//! Create, reopen and remove remote workspaces whose native Rex sessions live on the node.
//! The laptop owns workspace records; Rex.app connects directly to the remote server.

use crate::bin_name::BIN;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use super::transfer::TRANSFER_LIMIT;
use anyhow::{Context, Result, bail};

use super::RemoteSpec;
use super::cache::{self, ExecutionRecord, WorkspaceRecord, WorkspaceState};
use super::client::{Node, error_code};
use super::portable::Portable;
use super::protocol::{
    self, FileEntry, FileEntryKind, ProvisionPayload, ProvisionRequest, ProvisionResponse,
    RemoveRequest, RemoveResponse, StartRequest, StartResponse, WorkspaceIdentity, code,
};
use crate::cmd::Cmd;
use crate::config::{Config, ConfigLocation};
use crate::multiplexer::Multiplexer;
use crate::prompt::Prompt;
use crate::workflow::{SetupOptions, WorkflowContext};

pub struct CreateRequest<'a> {
    pub branch: &'a str,
    pub handle: &'a str,
    /// The handle came from `--name`, so it is never suffixed.
    pub explicit_name: bool,
    pub base: Option<&'a str>,
    pub prompt: Option<&'a Prompt>,
    pub agent: Option<&'a str>,
    pub location: Option<&'a ConfigLocation>,
    pub options: &'a SetupOptions,
    pub prompt_file_only: bool,
}

/// Create a workspace on `spec` and open its window. A record left in
/// `provisioning` by an interrupted call for the same handle is resumed.
pub fn create(
    context: &WorkflowContext,
    spec: &RemoteSpec,
    request: CreateRequest,
) -> Result<WorkspaceRecord> {
    let config = &context.config;
    if config.windows.is_some() {
        bail!(
            "remote workspaces currently support one Rex window; configure panes instead of windows"
        );
    }
    if let Some(panes) = &config.panes {
        crate::config::validate_panes_config(panes)?;
    }
    context.ensure_mux_running()?;
    let project_root = crate::util::canon_or_self(&context.main_worktree_root);

    let handle = request.handle.to_string();
    let resume = match cache::claimed(&project_root, &handle, request.branch) {
        Some(record)
            if record.branch == request.branch
                && record.state == WorkspaceState::Provisioning
                && record.remote == spec.name
                && (record.handle == handle
                    || (!request.explicit_name
                        && record.handle
                            == crate::workflow::project_suffixed_handle(context, &handle))) =>
        {
            Some(record)
        }
        Some(record) if record.handle == handle => bail!(
            "'{}' already exists as a remote workspace on '{}'. Use `{BIN} open {}`",
            record.handle,
            record.remote,
            record.handle
        ),
        Some(record) => bail!(
            "Branch '{}' belongs to remote workspace '{}' on '{}'",
            record.branch,
            record.handle,
            record.remote
        ),
        None => None,
    };
    if request.options.window_session_name.is_some() {
        bail!(
            "remote workspace sessions live on the node; --parent-session applies to local workspaces"
        );
    }
    let window_session = None;
    let window_name = match &resume {
        Some(record) => record.window_name.clone(),
        None => crate::multiplexer::util::prefixed(&context.prefix, &handle),
    };
    if let Some(conflict) = local_conflict(
        context,
        request.branch,
        &handle,
        resume.is_none(),
        "\nHint: use --name to pick another name.",
    )? {
        bail!("{conflict}");
    }

    let prompt_text = request.prompt.map(Prompt::read_content).transpose()?;
    if prompt_text.is_some() && !request.prompt_file_only {
        let panes = crate::workflow::resolve_pane_configuration(
            config.panes.as_deref().unwrap_or_default(),
            config,
            request.agent,
        );
        let options = SetupOptions {
            prompt_file_path: Some(PathBuf::from("prompt")),
            ..request.options.clone()
        };
        crate::workflow::validate_prompt_consumption(&panes, request.agent, config, &options)?;
    }

    if spec.isolation == crate::config::RemoteIsolation::None && request.options.run_pane_commands {
        let mut programs = Vec::new();
        for (_, pane) in super::node::execution::pane_plan(config, request.agent) {
            if let Some(resolved) = crate::multiplexer::util::resolve_pane_command_with_config(
                pane.command.as_deref(),
                true,
                None,
                &context.config_source_dir,
                config,
                request.agent,
                "sh",
            ) && let Some(agent) = resolved.selected_agent
                && !programs.contains(&agent.command.program)
            {
                programs.push(agent.command.program);
            }
        }
        super::host::require(spec, &programs)?;
    }

    let mut record = match resume {
        Some(record) => {
            println!(
                "Resuming remote workspace '{}' on '{}'",
                record.handle, record.remote
            );
            record
        }
        None => {
            let (base_sha, base_label) = resolve_base(context, request.branch, request.base)?;
            WorkspaceRecord::new(
                cache::new_id('w'),
                &spec.name,
                cache::project_id_of(&project_root),
                project_root.clone(),
                &handle,
                request.branch,
                base_sha,
                Some(base_label),
                window_name.clone(),
                context.worktree_base_dir()?.join(&handle),
            )
        }
    };

    record.window_session = window_session;
    if record.session_group.is_none()
        && config.session_grouping() == crate::config::SessionGrouping::SourceTab
        && let Some(tab) = context.mux.source_tab_for_grouping()
    {
        let project_name = project_root
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        record.session_group = Some(protocol::SessionGroup {
            key: tab.id.clone(),
            label: tab.grouped_session_label(&project_name, false),
        });
    }
    record.local_config = Some(crate::frozen_config::snapshot_document(
        config,
        request.location,
    )?);
    let node = Node::connect(spec)?;
    super::homecoming::finish_pending(&node, &record.ws_id);
    super::observe::adopt_on(&node);
    record.save()?;
    let (portable, provisioned) = (|| -> Result<(Portable, ProvisionResponse)> {
        let identity = WorkspaceIdentity {
            ws_id: record.ws_id.clone(),
            project_id: record.project_id.clone(),
            handle: record.handle.clone(),
            branch: record.branch.clone(),
            base_sha: record.base_sha.clone(),
        };
        let plan = if request.options.run_file_ops {
            plan_files(&context.config_source_dir, &config.remote_files)?
        } else {
            FilePlan::default()
        };
        let seed_dir = request
            .location
            .map(|location| location.rel_dir.as_path())
            .unwrap_or_else(|| Path::new(""));
        let seed_paths = plan.seed_paths(&context.config_source_dir, seed_dir)?;
        let prepared: ProvisionResponse = node
            .provision(
                &ProvisionRequest {
                    identity: identity.clone(),
                    isolation: spec.isolation,
                    payload: None,
                    seed_paths,
                },
                false,
            )
            .map_err(|err| explain(spec, err))?;
        record.remote_repo = Some(prepared.repo_path.clone());
        if !prepared.has_base {
            println!("Pushing {} to '{}'...", &record.base_sha[..12], spec.name);
            node.push_base(
                &project_root,
                &prepared.repo_path,
                &record.base_sha,
                &record.ws_id,
            )?;
        }

        let portable = super::portable::portable_config(
            config,
            request.location,
            spec.isolation,
            Path::new(&prepared.worktree_path),
        );
        for line in &portable.dropped {
            eprintln!("{BIN}: not applied on '{}': {line}", spec.name);
        }
        for line in &portable.notes {
            tracing::info!(server = %spec.name, "remote config: {line}");
        }
        let files = if request.options.run_file_ops {
            collect_files(
                &context.config_source_dir,
                &plan,
                &spec.name,
                seed_dir,
                &prepared.cached_seeds,
            )?
        } else {
            Files::default()
        };
        let payload = ProvisionPayload {
            config: crate::frozen_config::snapshot_document(
                &portable.config,
                portable.location.as_ref(),
            )?,
            agent: request.agent.map(str::to_string),
            prompt: prompt_text.clone(),
            prompt_file_only: request.prompt_file_only,
            copies: files.copies,
            seeds: files.seeds,
            cached_seeds: files.cached_seeds,
            symlink_patterns: files.patterns,
            ignored: files.ignored,
            run_file_ops: request.options.run_file_ops,
            run_hooks: request.options.run_hooks,
            git_user_name: git_config(&project_root, "user.name"),
            git_user_email: git_config(&project_root, "user.email"),
            secrets: portable.secrets.clone(),
        };
        let mut provision_request = ProvisionRequest {
            identity,
            isolation: spec.isolation,
            payload: Some(payload),
            seed_paths: Vec::new(),
        };
        let result = node.provision(&provision_request, true);
        let provisioned = match result {
            Err(err) if error_code(&err) == Some(code::MISSING_SEED) => {
                // The cache can be removed between prepare and provision. Retry
                // once with full seeds; completed provisioning steps are idempotent.
                let files =
                    collect_files(&context.config_source_dir, &plan, &spec.name, seed_dir, &[])?;
                let payload = provision_request.payload.as_mut().unwrap();
                payload.copies = files.copies;
                payload.seeds = files.seeds;
                payload.cached_seeds.clear();
                payload.ignored = files.ignored;
                node.provision(&provision_request, true)
                    .map_err(|err| explain(spec, err))?
            }
            other => other.map_err(|err| explain(spec, err))?,
        };
        Ok((portable, provisioned))
    })()
    .with_context(|| {
        format!(
            "'{}' is partly set up on '{}'; run this `{BIN} add` again to resume it, \
             or `{BIN} remove {}`",
            record.handle, spec.name, record.handle
        )
    })?;
    record.remote_worktree = Some(provisioned.worktree_path.clone());
    record.state = WorkspaceState::Ready;
    record.layout = super::node::execution::layout(&portable.config, request.agent);
    record.observed();
    record.save()?;

    start_execution(
        &node,
        &mut record,
        prompt_text.is_some(),
        request.options.run_pane_commands,
    )
    .with_context(|| {
        format!(
            "'{}' is set up on '{}' but its agent did not start; run `{BIN} open {}` \
             to start it",
            record.handle, spec.name, record.handle
        )
    })?;

    if let Some(rex) = record.execution.as_ref().and_then(|ex| ex.rex.as_ref()) {
        println!(
            "Agent terminal hosted on Rex at {}; Rex.app lists it there (`{BIN} open {}` \
             shows it)",
            rex.host_label, record.handle
        );
    }
    Ok(record)
}

/// A local worktree using this branch or handle prevents creating a remote
/// workspace with the same identity. Native sessions have their own namespace.
pub(super) fn local_conflict(
    context: &WorkflowContext,
    branch: &str,
    handle: &str,
    worktrees: bool,
    hint: &str,
) -> Result<Option<String>> {
    let dir = Some(context.execution_dir.as_path());
    if worktrees && crate::git::worktree_exists_in(branch, dir)? {
        return Ok(Some(format!(
            "A local worktree for branch '{branch}' already exists"
        )));
    }
    if worktrees && crate::git::find_worktree_in(handle, dir).is_ok() {
        return Ok(Some(format!(
            "A local worktree named '{handle}' already exists.{hint}"
        )));
    }
    Ok(None)
}

/// Start the workspace's execution, or rejoin the running one, and record
/// it. Returns whether a running execution was rejoined.
fn start_execution(
    node: &Node,
    record: &mut WorkspaceRecord,
    use_prompt: bool,
    run_commands: bool,
) -> Result<StartResponse> {
    let started: StartResponse = node
        .call(
            protocol::START_EXECUTION,
            &StartRequest {
                ws_id: record.ws_id.clone(),
                ex_id: cache::new_id('x'),
                use_prompt,
                run_commands,
                terminal: node.spec.terminal,
                session_group: record.session_group.clone(),
            },
            false,
        )
        .map_err(|err| explain(&node.spec, err))?;
    record.execution = Some(ExecutionRecord {
        ex_id: started.ex_id.clone(),
        panes: started.panes.clone(),
        node_bin: node.pin.name.clone(),
        rex: started.rex.clone(),
    });
    record.observed();
    record.save()?;
    super::observe::ensure_background(&node.spec, &record.project_root)?;
    Ok(started)
}

/// The commit a new remote branch starts from and how it was named: the
/// tip of an existing local branch, else `base`, else the current branch.
fn resolve_base(
    context: &WorkflowContext,
    branch: &str,
    base: Option<&str>,
) -> Result<(String, String)> {
    let dir = &context.execution_dir;
    let commit = |name: &str| -> Result<String> {
        Cmd::new("git")
            .workdir(dir)
            .args(&["rev-parse", "--verify", "-q", &format!("{name}^{{commit}}")])
            .run_and_capture_stdout()
            .with_context(|| format!("'{name}' is not a commit"))
    };
    if let Ok(sha) = commit(&format!("refs/heads/{branch}")) {
        return Ok((sha, branch.to_string()));
    }
    let label = match base.filter(|base| !base.trim().is_empty()) {
        Some(base) => base.to_string(),
        None => {
            let current = crate::git::get_current_branch_in(dir)
                .context("Failed to determine the current branch to use as the base")?;
            let current = current.trim().to_string();
            if current.is_empty() {
                bail!(
                    "Cannot determine current branch (detached HEAD). \
                     Use --base to explicitly specify the starting point."
                );
            }
            current
        }
    };
    Ok((commit(&label)?, label))
}

fn git_config(dir: &Path, key: &str) -> Option<String> {
    Cmd::new("git")
        .workdir(dir)
        .args(&["config", "--get", key])
        .run_and_capture_stdout()
        .ok()
        .filter(|value| !value.is_empty())
}

/// Add what the user can do about a node refusal.
pub(super) fn explain(spec: &RemoteSpec, err: anyhow::Error) -> anyhow::Error {
    match error_code(&err) {
        Some(code::UNSUPPORTED_RUNTIME) => err.context(format!(
            "Install docker on '{}' (and add your user to the docker group), or set \
             remotes.{}.isolation: none",
            spec.name, spec.name
        )),
        Some(code::BUSY) => err.context(format!(
            "Another workrex command is working on this workspace on '{}'",
            spec.name
        )),
        _ => err.context(format!("remote '{}'", spec.name)),
    }
}

#[derive(Default)]
struct Files {
    copies: Vec<FileEntry>,
    seeds: Vec<FileEntry>,
    cached_seeds: Vec<String>,
    patterns: Vec<String>,
    ignored: Vec<String>,
}

#[derive(Default)]
struct FilePlan {
    sources: Vec<(PathBuf, crate::workflow::file_ops::FileOperationKind)>,
    patterns: Vec<String>,
}

impl FilePlan {
    fn seed_paths(&self, source: &Path, directory: &Path) -> Result<Vec<String>> {
        use crate::workflow::file_ops::FileOperationKind;
        self.sources
            .iter()
            .filter(|(_, kind)| *kind == FileOperationKind::Symlink)
            .map(|(path, _)| {
                Ok(directory
                    .join(path.strip_prefix(source)?)
                    .to_string_lossy()
                    .into_owned())
            })
            .collect()
    }
}

/// Resolve names without traversing or reading the source trees.
fn plan_files(source: &Path, files_config: &crate::config::FileConfig) -> Result<FilePlan> {
    use crate::workflow::file_ops::resolve_file_operations;
    Ok(FilePlan {
        patterns: files_config.symlink.clone().unwrap_or_default(),
        sources: resolve_file_operations(source, Path::new("/"), files_config)?
            .into_iter()
            .map(|operation| (operation.source, operation.kind))
            .collect(),
    })
}

/// Collect only missing seeds, leaving the budget for bytes actually sent.
fn collect_files(
    source: &Path,
    plan: &FilePlan,
    remote: &str,
    seed_dir: &Path,
    cached: &[String],
) -> Result<Files> {
    use crate::workflow::file_ops::FileOperationKind;
    let mut files = Files {
        patterns: plan.patterns.clone(),
        ..Files::default()
    };
    let mut budget = TRANSFER_LIMIT;
    let mut selected = Vec::new();
    for (path, kind) in &plan.sources {
        let relative = path.strip_prefix(source)?.to_path_buf();
        let name = relative.to_string_lossy().into_owned();
        if *kind == FileOperationKind::Symlink
            && cached.contains(&seed_dir.join(&relative).to_string_lossy().into_owned())
        {
            files.cached_seeds.push(name.clone());
            selected.push(name);
            continue;
        }
        let size = tree_size(path, true)?;
        let setting = match kind {
            FileOperationKind::Copy => "remote_files.copy",
            FileOperationKind::Symlink => "remote_files.symlink",
        };
        if size > budget {
            eprintln!(
                "{BIN}: {setting}: not sending {} ({:.1} MB) to '{remote}': over the {} MiB \
                 limit per workspace",
                relative.display(),
                size as f64 / 1_000_000.0,
                TRANSFER_LIMIT >> 20
            );
            continue;
        }
        budget -= size;
        let entries = match kind {
            FileOperationKind::Copy => &mut files.copies,
            FileOperationKind::Symlink => &mut files.seeds,
        };
        collect_tree(path, &relative, true, entries)?;
        selected.push(name);
    }
    let ignored = crate::git::ignored_paths(source, &selected);
    files.ignored = selected
        .into_iter()
        .filter(|path| ignored.contains(path))
        .collect();
    Ok(files)
}

fn tree_size(path: &Path, follow: bool) -> Result<u64> {
    let meta = if follow {
        fs::metadata(path)
    } else {
        fs::symlink_metadata(path)
    }
    .with_context(|| format!("Failed to read {}", path.display()))?;
    if meta.is_dir() {
        let mut total = 0;
        for entry in fs::read_dir(path)? {
            total += tree_size(&entry?.path(), false)?;
        }
        Ok(total)
    } else if meta.is_file() {
        Ok(meta.len())
    } else {
        Ok(0)
    }
}

/// Entries for `path`, following it but preserving symlinks below it the
/// way local copies do; sockets and other special files are skipped.
fn collect_tree(
    path: &Path,
    relative: &Path,
    follow: bool,
    entries: &mut Vec<FileEntry>,
) -> Result<()> {
    let meta = if follow {
        fs::metadata(path)
    } else {
        fs::symlink_metadata(path)
    }
    .with_context(|| format!("Failed to read {}", path.display()))?;
    let name = relative.to_string_lossy().into_owned();
    if meta.file_type().is_symlink() {
        let target = fs::read_link(path)?;
        entries.push(FileEntry {
            path: name,
            kind: FileEntryKind::Symlink {
                target: target.to_string_lossy().into_owned(),
            },
        });
    } else if meta.is_dir() {
        entries.push(FileEntry {
            path: name,
            kind: FileEntryKind::Dir,
        });
        let mut children: Vec<_> = fs::read_dir(path)?.collect::<std::io::Result<_>>()?;
        children.sort_by_key(|child| child.file_name());
        for child in children {
            collect_tree(
                &child.path(),
                &relative.join(child.file_name()),
                false,
                entries,
            )?;
        }
    } else if meta.is_file() {
        entries.push(FileEntry {
            path: name,
            kind: FileEntryKind::File {
                mode: meta.permissions().mode(),
                size: meta.len(),
                source: path.to_path_buf(),
            },
        });
    }
    Ok(())
}

/// Show the recorded native session, or ask its node to restart an execution
/// whose configured blocks have closed. An unavailable server leaves ownership
/// intact and returns an error. Merged workspaces finish their pending removal.
pub fn open(context: &WorkflowContext, mut record: WorkspaceRecord, focus: bool) -> Result<()> {
    if record.local_config.is_none() {
        record.local_config = Some(crate::frozen_config::snapshot_document(
            &context.config,
            None,
        )?);
        record.save()?;
    }
    let (config, _) = record.creator_config()?;
    let spec = RemoteSpec::resolve(&config, &record.remote)?;
    if record.cleanup_pending() {
        let node = super::homecoming::connect_for_cleanup(&spec, &record)?;
        return super::homecoming::finish_cleanup(&node, record);
    }
    if record.execution.is_some() {
        super::observe::ensure_background(&spec, &record.project_root)?;
    }
    if super::rex_jump::is_open(&record)? {
        return show_on_rex(&config, &record, focus);
    }
    if record.state != WorkspaceState::Ready {
        bail!(
            "remote workspace '{}' did not finish provisioning; run `{BIN} add --remote {} {}` \
             again to resume it, or `{BIN} remove {}`",
            record.handle,
            record.remote,
            record.branch,
            record.handle
        );
    }
    let node = Node::connect(&spec)
        .with_context(|| format!("Cannot reach '{}' to open '{}'", spec.name, record.handle))?;
    super::homecoming::finish_pending(&node, &record.ws_id);
    super::observe::adopt_on(&node);
    let started = start_execution(&node, &mut record, false, true)?;
    if record.window_pending {
        record.window_pending = false;
        record.save()?;
    }
    if started.reused {
        return show_on_rex(&config, &record, focus);
    }
    if focus && let Err(error) = super::rex_jump::select(&config, &record) {
        eprintln!("warning: {error:#}");
    }
    if started.continued {
        println!(
            "✓ Resumed '{}' on '{}' after the host rebooted; the agent continues its \
             last conversation",
            record.handle, record.remote
        );
    } else if started.after_reboot {
        println!(
            "✓ Restarted '{}' on '{}' after the host rebooted; its agent starts a new \
             conversation",
            record.handle, record.remote
        );
    } else {
        println!(
            "✓ Started remote workspace '{}' on '{}'",
            record.handle, record.remote
        );
    }
    Ok(())
}

/// Select a Rex-hosted workspace's session on Rex.app.
fn show_on_rex(config: &Config, record: &WorkspaceRecord, focus: bool) -> Result<()> {
    if focus {
        super::rex_jump::select(config, record)?;
        println!("✓ Switched to remote workspace '{}' on Rex", record.handle);
    } else {
        println!(
            "✓ Kept existing remote workspace '{}' on Rex",
            record.handle
        );
    }
    Ok(())
}

/// Rex has no detach action; session close would terminate the agent.
pub fn close(_mux: &dyn Multiplexer, record: &WorkspaceRecord) -> Result<()> {
    bail!(
        "Remote workspace '{}' runs in Rex; select another Rex session to leave its agent running, \
        or run `{BIN} remove {}` to end it",
        record.handle,
        record.handle
    )
}

pub struct RemoveOptions {
    pub force: bool,
    pub keep_branch: bool,
    pub run_hooks: bool,
    /// Ask before deleting commits the local base lacks.
    pub confirm_unmerged: bool,
    /// Refuse rather than prompt when deleting commits the local base lacks.
    pub refuse_unmerged: bool,
}

/// Command-scoped connections and cleanup sweep. Failed connections are not
/// cached, so a later target can retry after a transient failure. Explicit
/// targets are excluded from the sweep to avoid duplicate hook attempts.
pub struct RemovalBatch {
    nodes: std::collections::HashMap<String, Node>,
    targets: std::collections::HashSet<String>,
}

impl RemovalBatch {
    pub fn new(targets: impl IntoIterator<Item = String>) -> Self {
        Self {
            nodes: Default::default(),
            targets: targets.into_iter().collect(),
        }
    }

    /// `workrex remove` of a remote workspace, with the checks a local remove
    /// makes: uncommitted work refuses and unmerged commits ask, unless
    /// `--force`. `--keep-branch` brings the branch to the laptop. Local state
    /// goes only after the node acknowledges, except that `--force` forgets a
    /// workspace whose remote is unconfigured or unreachable. The caller closes
    /// obsolete local attachment state after removal finishes.
    pub fn remove(&mut self, mut record: WorkspaceRecord, options: RemoveOptions) -> Result<()> {
        if record
            .homecoming
            .as_ref()
            .is_some_and(|stage| !stage.cleanup_pending())
        {
            if !options.force {
                bail!(
                    "A merge of '{}' is in progress in {}; finish it with `{BIN} merge {}`, or \
                 pass --force to remove the remote workspace and keep that copy",
                    record.handle,
                    record.local_path.display(),
                    record.handle
                );
            }
            record.homecoming = None;
        }
        let forget = |record: &WorkspaceRecord, reason: anyhow::Error| -> Result<()> {
            record.delete()?;
            forget_agent_state(record);
            eprintln!(
                "{BIN}: forgot remote workspace '{}' without contacting '{}' ({reason:#}); \
             its worktree and agent may remain there (`{BIN} remote gc {}` removes them)",
                record.handle, record.remote, record.remote
            );
            Ok(())
        };
        let config = Config::load(None)?;
        let spec = match RemoteSpec::resolve(&config, &record.remote) {
            Ok(spec) => spec,
            Err(err) if options.force => return forget(&record, err),
            Err(err) => {
                return Err(err.context(format!(
                    "Cannot remove '{}'; pass --force to forget it locally",
                    record.handle
                )));
            }
        };
        let node = match self.nodes.entry(record.remote.clone()) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                let node = match Node::connect(&spec) {
                    Ok(node) => node,
                    Err(err) if options.force => return forget(&record, err),
                    Err(err) => {
                        return Err(err.context(format!(
                "Cannot reach '{}' to remove '{}'; nothing was removed (pass --force to forget \
                 it locally)",
                record.remote, record.handle
            )));
                    }
                };
                super::homecoming::finish_pending_except(&node, |id| self.targets.contains(id));
                super::observe::adopt_on(&node);
                entry.insert(node)
            }
        };
        if record.cleanup_pending() {
            return super::homecoming::finish_cleanup(node, record);
        }

        let mut expect = None;
        if !options.force || options.keep_branch {
            match check_removable(node, &mut record, &options) {
                Ok(Some(snapshot)) => expect = Some(snapshot),
                Ok(None) => {}
                Err(err) if err.is::<Declined>() => {
                    println!("Aborted.");
                    return Ok(());
                }
                Err(err) if options.force => eprintln!("{BIN}: {err:#}"),
                Err(err) => return Err(err),
            }
        }
        if options.force {
            expect = None;
        }
        // Under `expect`, a kept branch is home exactly as the node has it, so
        // the node's copy goes; otherwise the node keeps it.
        let keep_on_node = options.keep_branch && expect.is_none();
        let reply: Result<RemoveResponse> = node.call(
            protocol::REMOVE_WORKSPACE,
            &RemoveRequest {
                ws_id: record.ws_id.clone(),
                keep_branch: keep_on_node,
                run_hooks: options.run_hooks,
                expect,
            },
            true,
        );
        match reply {
            Ok(_) => {}
            Err(err) if error_code(&err) == Some(code::DIVERGED) => {
                bail!(
                    "{}; nothing was removed. Run `{BIN} remove {}` again",
                    super::homecoming::node_message(&err),
                    record.handle
                );
            }
            Err(err) => return Err(explain(&spec, err)),
        }
        if record.local_path.join(".git").exists() {
            println!(
                "The local copy at {} stays a local worktree (`{BIN} remove {}` removes it)",
                record.local_path.display(),
                record.handle
            );
        }
        super::homecoming::forget_fetched(&record);
        record.delete()?;
        forget_agent_state(&record);
        println!(
            "✓ Removed remote workspace '{}' from '{}'",
            record.handle, record.remote
        );
        Ok(())
    }
}

/// The checks before removing `record`: refuses uncommitted work, asks
/// about commits its base lacks, and with `--keep-branch` brings the
/// branch to the laptop. Returns the snapshot the removal must still match,
/// or None when the node has no worktree left.
fn check_removable(
    node: &Node,
    record: &mut WorkspaceRecord,
    options: &RemoveOptions,
) -> Result<Option<super::git::Snapshot>> {
    let export = match super::homecoming::export(node, record, false) {
        Ok(export) => export,
        Err(err) if matches!(error_code(&err), Some(code::NOT_FOUND | code::NO_WORKTREE)) => {
            return Ok(None);
        }
        Err(err) if error_code(&err) == Some(code::CONFLICT) => bail!(
            "Cannot remove '{}': {}. Use --force to override.",
            record.handle,
            super::homecoming::node_message(&err)
        ),
        Err(err) => return Err(err),
    };
    let dirty = locally_unignored(record, &export.changes);
    // A cut-short listing may hide changes the laptop does not ignore.
    if !dirty.is_empty() || export.truncated {
        let mut listing: String = dirty.iter().map(|path| format!("\n  - {path}")).collect();
        if export.truncated {
            listing.push_str("\n  - ...");
        }
        bail!(
            "Remote workspace '{}' on '{}' has uncommitted changes:{listing}\nCannot remove it; \
             use --force to override.",
            record.handle,
            record.remote
        );
    }
    let head = &export.snapshot.head;
    if options.keep_branch {
        node.fetch_export(
            &record.project_root,
            &export.repo_path,
            &record.ws_id,
            &export.snapshot,
        )?;
        keep_branch_locally(record, head)?;
    } else if options.confirm_unmerged || options.refuse_unmerged {
        let base = record.base_branch();
        if !is_ancestor(&record.project_root, head, &base) {
            if options.refuse_unmerged {
                bail!("has commits not merged into its base; run `{BIN} rm --force`");
            }
            println!("The following branches have commits not merged into their base:");
            println!("  - {} (base: {base})", record.branch);
            println!(
                "\nThis will delete the remote worktree on '{}', its agent and branch.",
                record.remote
            );
            let prompt = "Are you sure you want to continue?";
            if !crate::ui::confirm::confirm(prompt, crate::ui::confirm::ConfirmDefault::No)? {
                return Err(Declined.into());
            }
        }
    }
    Ok(Some(export.snapshot))
}

/// The user declined to remove a workspace whose commits its base lacks.
#[derive(Debug)]
struct Declined;

impl std::fmt::Display for Declined {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("declined to remove unmerged commits")
    }
}

impl std::error::Error for Declined {}

/// `changes` without the paths the laptop's ignore rules (global excludes
/// included) leave out, as a local worktree's status would.
fn locally_unignored(record: &WorkspaceRecord, changes: &super::git::Changes) -> Vec<String> {
    let ignored = if changes.untracked.is_empty() {
        Default::default()
    } else {
        locally_ignored(&record.project_root, &changes.untracked).unwrap_or_else(|err| {
            tracing::debug!("git check-ignore failed: {err:#}");
            Default::default()
        })
    };
    let dirty: std::collections::BTreeSet<&String> = changes
        .staged
        .iter()
        .chain(&changes.unstaged)
        .chain(
            changes
                .untracked
                .iter()
                .filter(|path| !ignored.contains(*path)),
        )
        .collect();
    dirty.into_iter().cloned().collect()
}

fn locally_ignored(repo: &Path, paths: &[String]) -> Result<std::collections::HashSet<String>> {
    let mut child = crate::git::unattended_git(Some(repo))?
        .args(["check-ignore", "--no-index", "-z", "--stdin"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .context("Failed to run git check-ignore")?;
    let input: Vec<u8> = paths
        .iter()
        .flat_map(|path| path.bytes().chain([0]))
        .collect();
    let mut stdin = child
        .stdin
        .take()
        .context("git check-ignore has no stdin")?;
    std::thread::spawn(move || std::io::Write::write_all(&mut stdin, &input));
    let output = child.wait_with_output()?;
    Ok(output
        .stdout
        .split(|b| *b == 0)
        .filter(|path| !path.is_empty())
        .map(|path| String::from_utf8_lossy(path).into_owned())
        .collect())
}

/// Whether commit `commit` exists here and is reachable from `rev`.
fn is_ancestor(repo: &Path, commit: &str, rev: &str) -> bool {
    crate::git::unattended_git(Some(repo))
        .and_then(|mut git| {
            Ok(git
                .args(["merge-base", "--is-ancestor", commit, rev])
                .stderr(std::process::Stdio::null())
                .status()?)
        })
        .is_ok_and(|status| status.success())
}

/// Point local branch `record.branch` at `head`, fetched from the node:
/// creates it, or fast-forwards it when no worktree has it checked out.
fn keep_branch_locally(record: &WorkspaceRecord, head: &str) -> Result<()> {
    let repo = &record.project_root;
    let local_ref = format!("refs/heads/{}", record.branch);
    let tip = super::git::run(repo, &["rev-parse", "--verify", "-q", &local_ref]).ok();
    match tip.as_deref() {
        Some(tip) if tip == head => {}
        Some(tip) if is_ancestor(repo, tip, head) => {
            if crate::git::worktree_exists_in(&record.branch, Some(repo))? {
                bail!(
                    "Branch '{}' is checked out locally and behind '{}' on '{}'; nothing was \
                     removed",
                    record.branch,
                    record.handle,
                    record.remote
                );
            }
            super::git::run(repo, &["update-ref", &local_ref, head, tip])?;
        }
        Some(_) => bail!(
            "Local branch '{}' has diverged from '{}' on '{}'; nothing was removed. Rename it, \
             or pass --force to keep only the remote branch",
            record.branch,
            record.handle,
            record.remote
        ),
        None => {
            super::git::run(repo, &["update-ref", &local_ref, head, ""])?;
        }
    }
    println!("✓ Kept branch '{}' locally", record.branch);
    Ok(())
}

pub(super) fn forget_locally(record: &WorkspaceRecord) -> Result<()> {
    record.delete()?;
    forget_agent_state(record);
    Ok(())
}

/// Remove persisted agent state for this exact remote workspace, so a later
/// server restart cannot resurrect its old rows.
pub(crate) fn forget_agent_state(record: &WorkspaceRecord) {
    let result = crate::state::StateStore::new()
        .and_then(|store| store.delete_remote_attachments(&record.remote, &record.ws_id));
    if let Err(err) = result {
        tracing::warn!(handle = %record.handle, "failed to forget remote agent state: {err:#}");
    }
}

#[cfg(test)]
mod transfer_tests {
    use super::*;
    use crate::workflow::file_ops::FileOperationKind::{Copy, Symlink};

    #[test]
    fn remote_plan_has_no_implicit_local_files() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("CLAUDE.local.md"), "local instructions").unwrap();
        let mut config = crate::config::Config::default();
        config.files.symlink = Some(vec!["[invalid-glob".into()]);
        let plan = plan_files(dir.path(), &config.remote_files).unwrap();
        assert!(plan.sources.is_empty());
        assert!(plan.patterns.is_empty());
        assert!(
            plan.seed_paths(dir.path(), Path::new(""))
                .unwrap()
                .is_empty()
        );
        config.remote_files.copy = Some(vec!["CLAUDE.local.md".into()]);
        let plan = plan_files(dir.path(), &config.remote_files).unwrap();
        assert_eq!(plan.sources, [(dir.path().join("CLAUDE.local.md"), Copy)]);
        assert!(plan.patterns.is_empty());
    }

    #[test]
    fn cached_sources_are_not_read_and_copies_still_transfer() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("copy"), "new").unwrap();
        // An absent local tree proves cache hits do not stat or walk it.
        let plan = FilePlan {
            sources: vec![
                (dir.path().join("absent"), Symlink),
                (dir.path().join("copy"), Copy),
            ],
            patterns: vec!["absent".into()],
        };
        let cached = plan.seed_paths(dir.path(), Path::new("subdir")).unwrap();
        assert_eq!(cached, ["subdir/absent"]);
        let files = collect_files(dir.path(), &plan, "test", Path::new("subdir"), &cached).unwrap();
        assert!(files.seeds.is_empty());
        assert_eq!(files.cached_seeds, ["absent"]);
        assert_eq!(files.copies.len(), 1);
        // A response from an old node, or another config directory, is not a hit.
        assert!(collect_files(dir.path(), &plan, "test", Path::new(""), &cached).is_err());
        assert!(collect_files(dir.path(), &plan, "test", Path::new("subdir"), &[]).is_err());
    }

    #[test]
    #[ignore = "35 MiB transfer measurement; run explicitly with --nocapture"]
    fn measure_cold_and_warm_seed_payloads() {
        let dir = tempfile::tempdir().unwrap();
        let block = vec![0x5a; 64 * 1024];
        let mut plan = FilePlan::default();
        for (name, count) in [("history", 80), ("tests/venv", 480)] {
            let path = dir.path().join(name);
            fs::create_dir_all(&path).unwrap();
            for index in 0..count {
                fs::write(path.join(format!("file-{index}")), &block).unwrap();
            }
            plan.sources.push((path, Symlink));
            plan.patterns.push(name.into());
        }
        let cached = plan.seed_paths(dir.path(), Path::new("")).unwrap();
        for (label, cache) in [("cold", &[][..]), ("warm", cached.as_slice())] {
            let start = std::time::Instant::now();
            let files = collect_files(dir.path(), &plan, "fixture", Path::new(""), cache).unwrap();
            #[derive(serde::Serialize)]
            struct Transfer<'a> {
                seeds: &'a [FileEntry],
                cached_seeds: &'a [String],
            }
            let payload = serde_json::to_vec(&Transfer {
                seeds: &files.seeds,
                cached_seeds: &files.cached_seeds,
            })
            .unwrap();
            eprintln!("{label}: {} bytes, {:?}", payload.len(), start.elapsed());
            if label == "warm" {
                assert!(payload.len() < 100);
            } else {
                assert!(payload.len() > 46_000_000);
            }
        }
    }
}
