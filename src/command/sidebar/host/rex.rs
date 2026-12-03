//! The sidebar on Rex. Each window in scope gets a full-height block on its
//! left running the sidebar TUI; the daemon follows `rex events` to place
//! blocks in new windows and keep their width.

mod control;
mod link;
mod observe;
mod size;
mod store;

use anyhow::{Context, Result, anyhow, bail};
use std::collections::HashMap;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::config::{Config, SidebarGroupBy, SidebarPosition};
use crate::multiplexer::rex::{AppRefused, RexBackend};
use crate::multiplexer::{
    Appearance, Change, DaemonIo, HostPane, Multiplexer, Nav, Reach, SidebarHost, SidebarRequest,
};

use super::super::snapshot::NavigationTarget;
use super::super::{NavAction, app, daemon, view};
use control::{Plane, Scope};
use observe::{Observed, RexDaemonIo};
use store::Files;

impl SidebarHost for RexBackend {
    fn handle(&self, request: SidebarRequest) -> Result<()> {
        Requests::new(self)?.handle(request)
    }

    fn refresh(&self) {
        if let Ok(requests) = Requests::new(self) {
            requests.signal(libc::SIGUSR1);
        }
    }

    /// Waits out a slow server: a sidebar that quits here closes its block,
    /// which the daemon then reads as the user closing it.
    fn pane_identity(&self) -> Option<HostPane> {
        let own_view = || -> Result<_> {
            let Some(own) = self.own_block()? else {
                return Ok(None);
            };
            Ok(self.sidebar_view(&own.session_id)?.map(|view| (own, view)))
        };
        let mut attempt = 0;
        let (own, view) = loop {
            match own_view() {
                Ok(found) => break found?,
                Err(error) => match link::Failure::from(error) {
                    link::Failure::Dead => return None,
                    link::Failure::Unsure(error) => {
                        attempt += 1;
                        tracing::warn!(%error, attempt, "rex server not answering; retrying");
                        std::thread::sleep(link::backoff(attempt));
                    }
                },
            }
        };
        let window = view
            .windows
            .iter()
            .find(|window| window.block_ids().any(|block| block == own.block_id))?;
        Some(HostPane {
            session_name: view.label.clone(),
            session_id: view.session_id.clone(),
            window_id: window.window_id.clone(),
            pane_id: own.block_id,
        })
    }

    fn attach_daemon(&self) -> Result<Box<dyn DaemonIo>> {
        let instance = self.resolve_instance_id()?;
        let files = Files::for_instance(&instance)?;
        let (plane, observed) = self.daemon_parts(&files, Config::load(None)?)?;
        control::spawn(plane, observed.clone(), daemon::socket_path(&instance));
        Ok(Box::new(RexDaemonIo { observed, files }))
    }
}

impl RexBackend {
    /// The daemon's control plane and what its event follower observes. The
    /// follower shares this backend's program statuses, so the daemon's
    /// reconcile keeps each one until an event drops it, and the panes its
    /// reconcile reads again, so the next tick compares against them.
    fn daemon_parts(&self, files: &Files, config: Config) -> Result<(Plane, Arc<Observed>)> {
        let plane = daemon_plane(self, files.clone(), config)?;
        let observed =
            Arc::new(Observed::new(self.program_statuses()).with_pane_reads(self.pane_reads()));
        // The first tick must see the server, or the daemon would treat
        // every agent's pane as gone.
        let sidebars = control::sidebar_blocks(&files.records());
        observed.replace_all(&plane.rex, plane.rex.sidebar_views()?, &sidebars);
        Ok((plane, observed))
    }
}

/// The daemon reads a session because an event says it changed, so its
/// backend never answers with a read from before the change.
fn daemon_plane(rex: &RexBackend, files: Files, config: Config) -> Result<Plane> {
    Plane::new(rex.detached_for_events(), files, config)
}

struct Requests<'a> {
    rex: &'a RexBackend,
    files: Files,
    instance: String,
}

impl<'a> Requests<'a> {
    fn new(rex: &'a RexBackend) -> Result<Self> {
        let instance = rex.resolve_instance_id()?;
        Ok(Self {
            files: Files::for_instance(&instance)?,
            rex,
            instance,
        })
    }

    fn handle(&self, request: SidebarRequest) -> Result<()> {
        match request {
            SidebarRequest::Switch {
                change,
                reach,
                appearance,
            } => self.switch(change, reach, appearance),
            SidebarRequest::Navigate(nav) => self.navigate(nav),
            SidebarRequest::Filter(mode) => self.filter(mode.as_deref()),
            SidebarRequest::Group { mode, clear } => self.group(mode.as_deref(), clear),
            SidebarRequest::Views(mode) => self.views(mode.as_deref()),
            SidebarRequest::Layout(layout) => {
                self.files.update_prefs(|prefs| {
                    prefs.set_global("@workrex_sidebar_layout", Some(layout.clone()))
                })?;
                let store = crate::state::StateStore::new()?;
                let mut settings = store.load_settings()?;
                settings.sidebar_layout = Some(layout);
                store.save_settings(&settings)?;
                self.signal(libc::SIGUSR1);
                Ok(())
            }
            SidebarRequest::ExpandedGroups(mut labels) => {
                labels.sort_unstable();
                self.files.update_prefs(|prefs| {
                    prefs.set_global(store::EXPANDED, Some(labels.join("\t")))
                })?;
                self.signal(libc::SIGUSR1);
                Ok(())
            }
            SidebarRequest::Wake { pane_id } => {
                self.files.update_prefs(|prefs| {
                    let mut panes = prefs.global_set(store::SLEEPING);
                    panes.remove(&pane_id);
                    prefs.set_global_set(store::SLEEPING, &panes);
                })?;
                self.signal(libc::SIGUSR1);
                Ok(())
            }
            SidebarRequest::ToggleSleeping { pane_id } => {
                self.files.update_prefs(|prefs| {
                    let mut panes = prefs.global_set(store::SLEEPING);
                    if !panes.insert(pane_id.clone()) {
                        panes.remove(&pane_id);
                    }
                    prefs.set_global_set(store::SLEEPING, &panes);
                })?;
                self.signal(libc::SIGUSR1);
                Ok(())
            }
            SidebarRequest::Quit { pane } => self.quit(pane),
        }
    }

    fn current_session(&self) -> Result<String> {
        self.rex
            .current_session_id()?
            .ok_or_else(|| anyhow!("--session needs a Rex session: run it inside a Rex block"))
    }

    fn switch(&self, change: Change, reach: Reach, appearance: Appearance) -> Result<()> {
        let mut config = Config::load(None)?;
        let scope = Scope::from_prefs(&self.files.prefs());
        let change = match change {
            Change::Toggle => self.toggle_target(reach, &scope)?,
            change => change,
        };
        let next = match (change, reach) {
            (Change::On, Reach::Global) => Scope::Global {
                optout: match &scope {
                    Scope::Global { optout } => optout.clone(),
                    _ => Default::default(),
                },
            },
            (Change::On, Reach::CurrentSession) => {
                let session = self.current_session()?;
                match scope.clone() {
                    Scope::Global { mut optout } => {
                        optout.remove(&session);
                        Scope::Global { optout }
                    }
                    Scope::Sessions(mut ids) => {
                        ids.insert(session);
                        Scope::Sessions(ids)
                    }
                    Scope::Off => Scope::Sessions([session].into()),
                }
            }
            (Change::Off, Reach::CurrentSession) => {
                let session = self.current_session()?;
                match scope.clone() {
                    Scope::Global { mut optout } => {
                        optout.insert(session);
                        Scope::Global { optout }
                    }
                    Scope::Sessions(mut ids) => {
                        ids.remove(&session);
                        if ids.is_empty() {
                            Scope::Off
                        } else {
                            Scope::Sessions(ids)
                        }
                    }
                    Scope::Off => Scope::Off,
                }
            }
            (Change::Off, Reach::Global) | (Change::Toggle, _) => Scope::Off,
        };

        let position = appearance
            .position
            .or(config.sidebar.position)
            .unwrap_or_default();
        if change == Change::On {
            let _ = std::thread::spawn(crate::tips::mark_sidebar_used);
        }
        self.files.update_prefs(|prefs| {
            next.write(prefs);
            if next != Scope::Off && change == Change::On {
                prefs.set_global(
                    store::POSITION,
                    Some(
                        match position {
                            SidebarPosition::Left => "left",
                            SidebarPosition::Top => "top",
                        }
                        .into(),
                    ),
                );
                if let Some(width) = &appearance.width {
                    prefs.set_global(store::WIDTH, Some(width_text(width)));
                }
                if let Some(height) = &appearance.height {
                    prefs.set_global(store::HEIGHT, Some(height_text(height)));
                }
            }
        })?;

        if next != Scope::Off {
            self.ensure_daemon()?;
        }
        config.sidebar.position = Some(position);
        if appearance.width.is_some() {
            config.sidebar.width = appearance.width;
        }
        if appearance.height.is_some() {
            config.sidebar.height = appearance.height;
        }
        Plane::new(self.rex.detached(), self.files.clone(), config)?
            .reconcile_all(change == Change::On)?;
        if next == Scope::Off {
            self.signal(libc::SIGTERM);
        }
        Ok(())
    }

    fn toggle_target(&self, reach: Reach, scope: &Scope) -> Result<Change> {
        if reach == Reach::CurrentSession
            && let Scope::Global { optout } = scope
        {
            let session = self.current_session()?;
            return Ok(if optout.contains(&session) {
                Change::On
            } else {
                Change::Off
            });
        }
        let current = self.rex.current_window_id()?;
        let has_sidebar = current.is_some_and(|window| self.files.records().contains_key(&window));
        Ok(if has_sidebar { Change::Off } else { Change::On })
    }

    /// Leave the sidebar from inside it: this
    /// session's sidebars go away, or every sidebar when the scope is global.
    fn quit(&self, pane: HostPane) -> Result<()> {
        let scope = Scope::from_prefs(&self.files.prefs());
        let next = match scope {
            Scope::Sessions(mut ids) => {
                ids.remove(&pane.session_id);
                if ids.is_empty() {
                    Scope::Off
                } else {
                    Scope::Sessions(ids)
                }
            }
            _ => Scope::Off,
        };
        self.files.update_prefs(|prefs| next.write(prefs))?;
        // Closing this block ends this process, so it goes last.
        let config = Config::load(None).unwrap_or_default();
        Plane::new(self.rex.detached(), self.files.clone(), config)?
            .sparing(&pane.pane_id)
            .reconcile_all(false)?;
        if next == Scope::Off {
            self.signal(libc::SIGTERM);
        }
        let mut guard = self.files.lock_records()?;
        guard
            .records
            .retain(|_, record| record.block_id != pane.pane_id);
        guard.save()?;
        drop(guard);
        self.rex
            .close_sidebar_block(&pane.session_id, &pane.pane_id)
    }

    fn navigate(&self, nav: Nav) -> Result<()> {
        let daemon = self.files.daemon();
        let agents = daemon.global(store::AGENTS).unwrap_or_default();
        let mut targets: Vec<NavigationTarget> = if agents.is_empty() {
            Vec::new()
        } else {
            serde_json::from_str(agents)
                .context("invalid sidebar agent inventory; restart the sidebar")?
        };
        if targets.is_empty() {
            bail!("no sidebar agents found (is the sidebar running?)");
        }

        let views = self.rex.sidebar_views()?;
        let mut pane_window_ids = HashMap::new();
        let mut pane_sessions = HashMap::new();
        for view in &views {
            for window in &view.windows {
                for block in window.block_ids() {
                    pane_window_ids.insert(block.to_string(), window.window_id.clone());
                    pane_sessions.insert(block.to_string(), view.label.as_str());
                }
            }
        }
        let current_pane = self
            .rex
            .current_pane_id()
            .or_else(|| self.rex.active_pane_id())
            .unwrap_or_default();
        let current_window = pane_window_ids
            .get(&current_pane)
            .cloned()
            .unwrap_or_default();
        let current_session = pane_sessions
            .get(&current_pane)
            .copied()
            .unwrap_or_default();

        if let Some(scope) = daemon
            .window(&current_window, view::SCOPE_OPTION)
            .and_then(|value| serde_json::from_str::<view::WindowView>(value).ok())
        {
            targets.retain(|target| scope.pane_ids.contains(target.pane_id()));
        }
        if self.filter_mode() == app::SidebarFilterMode::Session {
            targets.retain(|target| {
                target.is_local() && pane_sessions.get(target.pane_id()) == Some(&current_session)
            });
        }
        let panes: Vec<&str> = targets.iter().map(NavigationTarget::pane_id).collect();
        if panes.is_empty() {
            bail!("no matching agents found");
        }

        let anchor = super::super::navigation_anchor_pane(
            &panes,
            &current_pane,
            &current_window,
            &pane_window_ids,
        );
        let current_idx = anchor.and_then(|pane| panes.iter().position(|&id| id == pane));
        let action = match nav {
            Nav::Next => NavAction::Next,
            Nav::Prev => NavAction::Prev,
            Nav::Jump(n) => NavAction::Jump(n),
        };
        let target = super::super::compute_nav_target(&action, current_idx, panes.len())
            .ok_or_else(|| match nav {
                Nav::Jump(n) => anyhow!("agent {} out of range (1-{})", n, panes.len()),
                _ => anyhow!("no matching agents found"),
            })?;
        let result = match &targets[target] {
            NavigationTarget::Local { pane_id } => self.rex.switch_to_pane(pane_id, None),
            NavigationTarget::Remote { agent, .. } => crate::remote::agents::open_window(agent),
        };
        if let Err(error) = result {
            // Only local jumps print their refusal inside the backend.
            if targets[target].is_local() && error.is::<AppRefused>() {
                std::process::exit(1);
            }
            return Err(error);
        }
        self.signal(libc::SIGUSR1);
        Ok(())
    }

    fn filter_mode(&self) -> app::SidebarFilterMode {
        crate::state::StateStore::new()
            .and_then(|store| store.load_settings())
            .ok()
            .and_then(|settings| settings.sidebar_filter)
            .and_then(|mode| super::super::parse_sidebar_filter_mode(&mode).ok())
            .unwrap_or_default()
    }

    fn filter(&self, mode: Option<&str>) -> Result<()> {
        let mode = match mode {
            Some(mode) => super::super::parse_sidebar_filter_mode(mode)?,
            None => self.filter_mode().toggle(),
        };
        let store = crate::state::StateStore::new()?;
        let mut settings = store.load_settings()?;
        settings.sidebar_filter = Some(mode.as_str().to_string());
        store.save_settings(&settings)?;
        self.signal(libc::SIGUSR1);
        Ok(())
    }

    fn group(&self, mode: Option<&str>, clear: bool) -> Result<()> {
        let configured = Config::load(None)
            .map(|config| config.sidebar.group_by())
            .unwrap_or_default();
        let store = crate::state::StateStore::new()?;
        let mut settings = store.load_settings()?;
        let current = settings
            .sidebar_group_by
            .as_deref()
            .map(|mode| super::super::parse_sidebar_group_by(mode).unwrap_or(configured))
            .unwrap_or(configured);
        let next = if clear {
            None
        } else {
            Some(match mode {
                Some(mode) => super::super::parse_sidebar_group_by(mode)?,
                None => match current {
                    Some(_) => None,
                    None => configured.or(Some(SidebarGroupBy::Project)),
                },
            })
        };
        settings.sidebar_group_by =
            next.map(|mode| super::super::group_by_option_value(mode).to_string());
        store.save_settings(&settings)?;
        self.signal(libc::SIGUSR1);
        Ok(())
    }

    fn views(&self, mode: Option<&str>) -> Result<()> {
        let enabled = match mode {
            Some("on") => true,
            Some("off") => false,
            Some(mode) => bail!("invalid sidebar view mode {mode:?}; expected on or off"),
            None => !view::is_enabled(self.files.prefs().global(view::OPTION)),
        };
        self.files.update_prefs(|prefs| {
            prefs.set_global(
                view::OPTION,
                Some(if enabled { "on" } else { "off" }.into()),
            )
        })?;
        self.signal(libc::SIGUSR1);
        Ok(())
    }

    fn daemon_running(&self) -> bool {
        UnixStream::connect(daemon::socket_path(&self.instance)).is_ok()
    }

    /// Signal the daemon, but only one that answers on its socket: the pid
    /// file outlives a crash, and the pid may since belong to another
    /// process.
    fn signal(&self, signal: libc::c_int) {
        if !self.daemon_running() {
            return;
        }
        let pid = self
            .files
            .daemon()
            .global(store::DAEMON_PID)
            .and_then(|pid| pid.parse::<libc::pid_t>().ok());
        if let Some(pid) = pid.filter(|pid| *pid > 0) {
            // SAFETY: kill(2) takes no pointers.
            unsafe {
                libc::kill(pid, signal);
            }
        }
    }

    /// Start the daemon pinned to this Rex server and shared Workrex state.
    fn ensure_daemon(&self) -> Result<()> {
        if self.daemon_running() {
            return Ok(());
        }
        let _spawn = self.files.lock_daemon_spawn()?;
        if self.daemon_running() {
            return Ok(());
        }
        let socket = daemon::socket_path(&self.instance);
        let _ = std::fs::remove_file(&socket);
        let mut command = Command::new(std::env::current_exe()?);
        command
            .arg("_sidebar-daemon")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);
        control::contain(&mut command, self.rex, &self.files)?;
        command
            .spawn()
            .context("Failed to start the sidebar daemon")?;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if self.daemon_running() {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Err(anyhow!("Sidebar daemon failed to start"))
    }
}

fn width_text(width: &crate::config::SidebarWidth) -> String {
    match width {
        crate::config::SidebarWidth::Absolute(cols) => cols.to_string(),
        crate::config::SidebarWidth::Percent(percent) => format!("{percent}%"),
    }
}

fn height_text(height: &crate::config::SidebarHeight) -> String {
    match height {
        crate::config::SidebarHeight::Absolute(rows) => rows.to_string(),
        crate::config::SidebarHeight::Percent(percent) => format!("{percent}%"),
    }
}

pub(super) fn lock_daemon_spawn(instance: &str) -> Result<impl Sized> {
    Files::for_instance(instance)?.lock_daemon_spawn()
}

pub(super) fn try_lock_daemon_running(instance: &str) -> Result<Option<impl Sized>> {
    Files::for_instance(instance)?.try_lock_daemon_running()
}

pub(super) fn sleeping_pane_ids(instance: &str) -> Result<std::collections::HashSet<String>> {
    Ok(Files::for_instance(instance)?
        .prefs()
        .global_set(store::SLEEPING))
}

const PENDING_SELECTION: &str = "@workrex_sidebar_pending_selection";

pub(super) fn select_sidebar(mux: &dyn Multiplexer, window: &str, pane: &str) -> Result<bool> {
    let files = Files::for_instance(&mux.instance_id())?;
    let Some(sidebar) = files.records().get(window).cloned() else {
        return Ok(false);
    };
    files.update_prefs(|prefs| {
        prefs.set_window(window, PENDING_SELECTION, Some(pane.to_string()))
    })?;
    if let Err(error) = mux.switch_to_pane(&sidebar.block_id, None) {
        files.update_prefs(|prefs| prefs.set_window(window, PENDING_SELECTION, None))?;
        return Err(error);
    }
    Ok(true)
}

pub(super) fn take_pending_selection(instance: &str, window: &str) -> Result<Option<String>> {
    Files::for_instance(instance)?.update_prefs(|prefs| {
        let selected = prefs.window(window, PENDING_SELECTION).map(str::to_string);
        prefs.set_window(window, PENDING_SELECTION, None);
        selected
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const BEFORE_SIDEBAR: &str =
        include_str!("../../../multiplexer/testdata/rex_sidebar_view_before.json");
    const WITH_SIDEBAR: &str = include_str!("../../../multiplexer/testdata/rex_sidebar_view.json");
    const SESSION: &str = "session:01a19e92-e5aa-7c77-a9b2-9042bbdbf620";
    const SIDEBAR: &str = "block:01a19e93-b76d-7c44-9a83-651cbd8da21e";

    #[test]
    fn the_daemon_starts_with_the_windows_the_server_has() {
        let dir = tempfile::tempdir().unwrap();
        let view = dir.path().join("view");
        std::fs::write(&view, WITH_SIDEBAR).unwrap();
        let rex = RexBackend::scripted(
            dir.path(),
            format!(
                "cat > /dev/null\ncase \"$*\" in\n\
                 \x20 *server.version*) echo '{{\"rex_version\":\"t\",\"api_revision\":8}}';;\n\
                 \x20 *session.list*) echo '{{\"sessions\":[{{\"session_id\":\"{SESSION}\"}}]}}';;\n\
                 \x20 *session.view*) cat '{}';;\n\
                 \x20 *) exit 1;;\nesac\n",
                view.display(),
            ),
        );
        let files = Files::at(dir.path().join("state"), "test");
        let (_plane, observed) = rex.daemon_parts(&files, Config::default()).unwrap();
        assert_eq!(
            observed.window_ids(),
            std::collections::HashSet::from([
                "window:01a19e92-e5ba-7c40-bd4e-37d60b3ba9bb".to_string()
            ]),
            "the first tick sees the server's windows"
        );
    }

    #[test]
    fn the_daemon_keeps_each_status_its_follower_has_not_dropped() {
        use crate::multiplexer::rex::events::Event;
        use crate::multiplexer::{AgentStatus, ReportedStatus};
        const PROCESS: &str = include_str!("../../../multiplexer/testdata/rex_process.json");
        let dir = tempfile::tempdir().unwrap();
        let status = dir.path().join("status");
        let process = dir.path().join("process");
        std::fs::write(&process, PROCESS).unwrap();
        let rex = RexBackend::scripted(
            dir.path(),
            format!(
                "cat > /dev/null\ncase \"$*\" in\n\
                 \x20 *server.version*) echo '{{\"rex_version\":\"t\",\"api_revision\":8}}';;\n\
                 \x20 *session.list*) echo '{{\"sessions\":[]}}';;\n\
                 \x20 *program_status*) cat '{}';;\n\
                 \x20 *process*) cat '{}';;\n\
                 \x20 *) exit 1;;\nesac\n",
                status.display(),
                process.display(),
            ),
        );
        let files = Files::at(dir.path().join("state"), "test");
        let (_plane, observed) = rex.daemon_parts(&files, Config::default()).unwrap();
        let block = "block:01a19e59-43d8-72fd-860c-3a1d6f183cc3";
        let report = |state: &str| {
            let record = format!(r#"{{"state":"{state}","updated_at":"2026-11-03T08:00:00Z"}}"#);
            std::fs::write(&status, format!(r#"{{"records":[{record}]}}"#)).unwrap();
        };
        let shown = || match rex.reported_status(block) {
            Some(ReportedStatus::Agent { status, .. }) => Some(status),
            _ => None,
        };

        // What the follower does once its stream connects.
        observed.program_status.follow(true);
        report("working");
        assert_eq!(shown(), Some(AgentStatus::Working));
        report("blocked");
        assert_eq!(shown(), Some(AgentStatus::Working), "kept until an event");
        observed.apply(&Event::ProgramStatusChanged {
            session_id: "session:1".into(),
            block_id: block.into(),
            state: "blocked".into(),
            kind: None,
            app: None,
        });
        assert_eq!(shown(), Some(AgentStatus::Waiting));
    }

    /// Another process places a sidebar between two of the daemon's reads of
    /// a session, the second read coming at once, as an event's would.
    #[test]
    fn the_daemon_sees_a_change_made_right_after_its_last_read() {
        let dir = tempfile::tempdir().unwrap();
        let view = dir.path().join("view");
        std::fs::write(&view, BEFORE_SIDEBAR).unwrap();
        let rex = RexBackend::scripted(
            dir.path(),
            format!(
                "cat > /dev/null\ncase \"$*\" in\n\
                 \x20 *server.version*) echo '{{\"rex_version\":\"t\",\"api_revision\":8}}';;\n\
                 \x20 *session.view*) cat '{}';;\n\
                 \x20 *) exit 1;;\nesac\n",
                view.display()
            ),
        )
        .reusing_reads_for(Duration::from_secs(3600));
        let files = Files::at(dir.path().join("state"), "test");
        let plane = daemon_plane(&rex, files, Config::default()).unwrap();
        let blocks = || -> Vec<String> {
            let view = plane.rex.sidebar_view(SESSION).unwrap().unwrap();
            view.windows[0].block_ids().map(str::to_string).collect()
        };

        assert!(!blocks().iter().any(|block| block == SIDEBAR));
        std::fs::write(&view, WITH_SIDEBAR).unwrap();
        assert!(blocks().iter().any(|block| block == SIDEBAR));
    }
}
