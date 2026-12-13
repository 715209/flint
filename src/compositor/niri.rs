//! niri backend: follows the IPC event stream on a background thread.

use std::collections::HashMap;
use std::ffi::OsString;
use std::io;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::Duration;

use niri_ipc::socket::{SOCKET_PATH_ENV, Socket};
use niri_ipc::{
    Action, Event, Output, Reply, Request, Response, Timestamp, Window, Workspace,
    WorkspaceReferenceArg,
};

use super::{Compositor, OutputInfo, WindowInfo, WindowState, WorkspaceInfo};

const BACKOFF_MIN: Duration = Duration::from_millis(250);
const BACKOFF_MAX: Duration = Duration::from_secs(5);

type Snapshot = Arc<Mutex<Vec<WindowInfo>>>;

#[derive(Debug)]
pub struct Niri {
    socket_path: OsString,
    snapshot: Snapshot,
}

impl Niri {
    /// Starts following niri. Returns `None` when not running under niri
    /// (`$NIRI_SOCKET` unset). Reconnects on its own if niri restarts.
    pub fn connect() -> Option<Self> {
        let socket_path = std::env::var_os(SOCKET_PATH_ENV)?;
        let snapshot = Snapshot::default();

        let thread = thread::Builder::new().name("niri-events".into()).spawn({
            let socket_path = socket_path.clone();
            let snapshot = Arc::clone(&snapshot);
            move || follow(&socket_path, &snapshot)
        });
        thread.ok()?;

        Some(Self {
            socket_path,
            snapshot,
        })
    }
}

impl Compositor for Niri {
    fn windows(&self) -> Vec<WindowInfo> {
        lock(&self.snapshot).clone()
    }

    fn focus(&self, id: u64) -> io::Result<()> {
        let mut socket = Socket::connect_to(&self.socket_path)?;
        let reply = socket.send(Request::Action(Action::FocusWindow { id }))?;
        reply.map(drop).map_err(io::Error::other)
    }

    fn close(&self, id: u64) -> io::Result<()> {
        let mut socket = Socket::connect_to(&self.socket_path)?;
        let reply = socket.send(Request::Action(Action::CloseWindow { id: Some(id) }))?;
        reply.map(drop).map_err(io::Error::other)
    }

    fn workspaces(&self) -> Vec<WorkspaceInfo> {
        let Ok(mut socket) = Socket::connect_to(&self.socket_path) else {
            return Vec::new();
        };
        match socket.send(Request::Workspaces) {
            Ok(Ok(Response::Workspaces(workspaces))) => workspace_infos(workspaces),
            _ => Vec::new(),
        }
    }

    fn move_to_workspace(&self, window: u64, workspace: u64) -> io::Result<()> {
        let mut socket = Socket::connect_to(&self.socket_path)?;
        let reply = socket.send(Request::Action(Action::MoveWindowToWorkspace {
            window_id: Some(window),
            reference: WorkspaceReferenceArg::Id(workspace),
            focus: true,
        }))?;
        reply.map(drop).map_err(io::Error::other)
    }

    fn outputs(&self) -> Vec<OutputInfo> {
        let Ok(mut socket) = Socket::connect_to(&self.socket_path) else {
            return Vec::new();
        };
        match socket.send(Request::Outputs) {
            Ok(Ok(Response::Outputs(outputs))) => output_infos(outputs.into_values()),
            _ => Vec::new(),
        }
    }

    fn move_to_output(&self, window: u64, output: &str) -> io::Result<()> {
        let mut socket = Socket::connect_to(&self.socket_path)?;
        let reply = socket.send(Request::Action(Action::MoveWindowToMonitor {
            id: Some(window),
            output: output.to_owned(),
        }))?;
        reply.map(drop).map_err(io::Error::other)
    }

    fn toggle(&self, window: u64, state: WindowState) -> io::Result<()> {
        let id = Some(window);
        let action = match state {
            WindowState::Fullscreen => Action::FullscreenWindow { id },
            WindowState::Maximized => Action::MaximizeWindowToEdges { id },
            WindowState::Floating => Action::ToggleWindowFloating { id },
        };
        let mut socket = Socket::connect_to(&self.socket_path)?;
        let reply = socket.send(Request::Action(action))?;
        reply.map(drop).map_err(io::Error::other)
    }

    fn focused_output(&self) -> Option<String> {
        let mut socket = Socket::connect_to(&self.socket_path).ok()?;
        match socket.send(Request::FocusedOutput) {
            Ok(Ok(Response::FocusedOutput(output))) => output.map(|o| o.name),
            _ => None,
        }
    }

    fn screenshot_window(&self, id: u64) -> io::Result<()> {
        let mut socket = Socket::connect_to(&self.socket_path)?;
        let reply = socket.send(Request::Action(Action::ScreenshotWindow {
            id: Some(id),
            write_to_disk: true,
            show_pointer: false,
            path: None,
        }))?;
        reply.map(drop).map_err(io::Error::other)
    }
}

/// Grouped by output, in the order niri stacks them.
fn workspace_infos(mut workspaces: Vec<Workspace>) -> Vec<WorkspaceInfo> {
    workspaces.sort_by(|a, b| (&a.output, a.idx).cmp(&(&b.output, b.idx)));
    workspaces
        .into_iter()
        .map(|ws| WorkspaceInfo {
            id: ws.id,
            label: workspace_label(&ws),
            output: ws.output.unwrap_or_default(),
        })
        .collect()
}

/// The outputs that are on, by name.
fn output_infos(outputs: impl Iterator<Item = Output>) -> Vec<OutputInfo> {
    let mut outputs: Vec<OutputInfo> = outputs
        .filter(|output| output.logical.is_some())
        .map(|output| OutputInfo {
            description: format!("{} {}", output.make, output.model)
                .trim()
                .to_owned(),
            name: output.name,
        })
        .collect();
    outputs.sort_by(|a, b| a.name.cmp(&b.name));
    outputs
}

fn workspace_label(ws: &Workspace) -> String {
    match &ws.name {
        Some(name) => name.clone(),
        None => format!("Workspace {}", ws.idx),
    }
}

fn lock(snapshot: &Snapshot) -> std::sync::MutexGuard<'_, Vec<WindowInfo>> {
    snapshot.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Runs for the life of the process: follows the event stream, reconnecting with backoff.
fn follow(socket_path: &OsString, snapshot: &Snapshot) {
    let mut backoff = BACKOFF_MIN;
    loop {
        if let Ok(mut read_event) = event_stream(socket_path) {
            backoff = BACKOFF_MIN;
            let mut state = State::default();
            loop {
                match read_event() {
                    Ok(event) => {
                        if state.apply(event) {
                            *lock(snapshot) = state.snapshot();
                        }
                    }
                    // An event this niri-ipc version cannot parse (newer niri): skip it.
                    Err(err) if err.kind() == io::ErrorKind::InvalidData => {}
                    Err(_) => break,
                }
            }
            // The ids are meaningless once niri is gone.
            lock(snapshot).clear();
        }
        thread::sleep(backoff);
        backoff = (backoff * 2).min(BACKOFF_MAX);
    }
}

fn event_stream(socket_path: &OsString) -> io::Result<impl FnMut() -> io::Result<Event>> {
    let mut socket = Socket::connect_to(socket_path)?;
    let reply: Reply = socket.send(Request::EventStream)?;
    match reply {
        Ok(Response::Handled) => Ok(socket.read_events()),
        Ok(_) => Err(io::Error::other("unexpected reply to EventStream")),
        Err(msg) => Err(io::Error::other(msg)),
    }
}

/// Window and workspace state rebuilt from the event stream.
///
/// niri-ipc's own `EventStreamState` is not used because it panics when events refer to a
/// window or workspace it has not seen, which niri does not rule out.
#[derive(Debug, Default)]
struct State {
    workspaces: HashMap<u64, Workspace>,
    windows: HashMap<u64, Window>,
    /// The window that has or last had focus. Survives focus moving to no window, which is
    /// what happens when the launcher's own layer surface takes the keyboard.
    last_focused: Option<u64>,
    /// Order in which we saw windows gain focus; breaks ties between equal or missing
    /// focus timestamps.
    focus_order: HashMap<u64, u64>,
    focus_counter: u64,
}

impl State {
    /// Applies an event. Returns whether the snapshot may have changed.
    fn apply(&mut self, event: Event) -> bool {
        match event {
            Event::WorkspacesChanged { workspaces } => {
                self.workspaces = workspaces.into_iter().map(|ws| (ws.id, ws)).collect();
            }
            Event::WindowsChanged { windows } => {
                self.windows = windows.into_iter().map(|win| (win.id, win)).collect();
                self.focus_order
                    .retain(|id, _| self.windows.contains_key(id));
                let focused = self.windows.values().find(|win| win.is_focused);
                if let Some(id) = focused.map(|win| win.id) {
                    self.note_focus(id);
                } else if self
                    .last_focused
                    .is_some_and(|id| !self.windows.contains_key(&id))
                {
                    self.last_focused = None;
                }
            }
            Event::WindowOpenedOrChanged { window } => {
                let id = window.id;
                let is_focused = window.is_focused;
                self.windows.insert(id, window);
                if is_focused {
                    self.set_focused(Some(id));
                }
            }
            Event::WindowClosed { id } => {
                self.windows.remove(&id);
                self.focus_order.remove(&id);
                if self.last_focused == Some(id) {
                    self.last_focused = None;
                }
            }
            Event::WindowFocusChanged { id } => self.set_focused(id),
            Event::WindowFocusTimestampChanged {
                id,
                focus_timestamp,
            } => match self.windows.get_mut(&id) {
                Some(win) => win.focus_timestamp = focus_timestamp,
                None => return false,
            },
            _ => return false,
        }
        true
    }

    fn set_focused(&mut self, id: Option<u64>) {
        for win in self.windows.values_mut() {
            win.is_focused = Some(win.id) == id;
        }
        if let Some(id) = id {
            self.note_focus(id);
        }
    }

    fn note_focus(&mut self, id: u64) {
        if self.last_focused != Some(id) || !self.focus_order.contains_key(&id) {
            self.focus_counter += 1;
            self.focus_order.insert(id, self.focus_counter);
        }
        self.last_focused = Some(id);
    }

    /// Windows, most recently focused first.
    fn snapshot(&self) -> Vec<WindowInfo> {
        let mut windows: Vec<&Window> = self.windows.values().collect();
        windows.sort_by_key(|win| {
            let timestamp = win
                .focus_timestamp
                .map(|Timestamp { secs, nanos }| (secs, nanos));
            std::cmp::Reverse((
                self.last_focused == Some(win.id),
                timestamp,
                self.focus_order.get(&win.id).copied(),
                win.id,
            ))
        });
        windows
            .into_iter()
            .map(|win| WindowInfo {
                id: win.id,
                title: win.title.clone().unwrap_or_default(),
                app_id: win.app_id.clone().unwrap_or_default(),
                workspace: self.workspace_label(win.workspace_id),
                is_focused: win.is_focused,
            })
            .collect()
    }

    fn workspace_label(&self, id: Option<u64>) -> String {
        id.and_then(|id| self.workspaces.get(&id))
            .map(workspace_label)
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use niri_ipc::WindowLayout;

    use super::*;

    fn window(id: u64, workspace_id: u64, focused_at: Option<u64>) -> Window {
        Window {
            id,
            title: Some(format!("title {id}")),
            app_id: Some(format!("app{id}")),
            pid: None,
            workspace_id: Some(workspace_id),
            is_focused: false,
            is_floating: false,
            is_urgent: false,
            layout: WindowLayout {
                pos_in_scrolling_layout: None,
                tile_size: (0.0, 0.0),
                window_size: (0, 0),
                tile_pos_in_workspace_view: None,
                window_offset_in_tile: (0.0, 0.0),
            },
            focus_timestamp: focused_at.map(|secs| Timestamp { secs, nanos: 0 }),
        }
    }

    fn workspace(id: u64, idx: u8, name: Option<&str>) -> Workspace {
        Workspace {
            id,
            idx,
            name: name.map(str::to_owned),
            output: Some("DP-1".into()),
            is_urgent: false,
            is_active: false,
            is_focused: false,
            active_window_id: None,
        }
    }

    fn state(windows: Vec<Window>) -> State {
        let mut state = State::default();
        state.apply(Event::WorkspacesChanged {
            workspaces: vec![workspace(10, 1, None), workspace(20, 2, Some("chat"))],
        });
        state.apply(Event::WindowsChanged { windows });
        state
    }

    fn ids(state: &State) -> Vec<u64> {
        state.snapshot().iter().map(|win| win.id).collect()
    }

    fn focus(state: &mut State, id: u64, at: u64) {
        state.apply(Event::WindowFocusChanged { id: Some(id) });
        state.apply(Event::WindowFocusTimestampChanged {
            id,
            focus_timestamp: Some(Timestamp { secs: at, nanos: 0 }),
        });
    }

    #[test]
    fn orders_by_focus_timestamp_with_never_focused_last() {
        let state = state(vec![
            window(1, 10, Some(5)),
            window(2, 10, None),
            window(3, 20, Some(9)),
            window(4, 10, Some(7)),
        ]);
        assert_eq!(ids(&state), [3, 4, 1, 2]);
    }

    #[test]
    fn focus_changes_move_windows_to_the_front() {
        let mut state = state(vec![window(1, 10, Some(1)), window(2, 10, Some(2))]);
        focus(&mut state, 1, 3);
        assert_eq!(ids(&state), [1, 2]);
        focus(&mut state, 2, 4);
        assert_eq!(ids(&state), [2, 1]);
        assert_eq!(
            state
                .snapshot()
                .iter()
                .map(|w| w.is_focused)
                .collect::<Vec<_>>(),
            [true, false]
        );
    }

    #[test]
    fn focused_window_leads_before_its_timestamp_arrives() {
        let mut state = state(vec![window(1, 10, Some(1)), window(2, 10, Some(2))]);
        state.apply(Event::WindowFocusChanged { id: Some(1) });
        assert_eq!(ids(&state), [1, 2]);
    }

    #[test]
    fn last_focused_window_stays_first_when_focus_leaves_all_windows() {
        let mut state = state(vec![window(1, 10, Some(1)), window(2, 10, Some(2))]);
        state.apply(Event::WindowFocusChanged { id: Some(1) });
        state.apply(Event::WindowFocusChanged { id: None });
        assert_eq!(ids(&state), [1, 2]);
        assert!(state.snapshot().iter().all(|win| !win.is_focused));
    }

    #[test]
    fn falls_back_to_observed_focus_order_without_timestamps() {
        let mut state = state(vec![
            window(1, 10, None),
            window(2, 10, None),
            window(3, 10, None),
        ]);
        for id in [2, 1, 3, 2] {
            state.apply(Event::WindowFocusChanged { id: Some(id) });
        }
        assert_eq!(ids(&state), [2, 3, 1]);
    }

    #[test]
    fn opened_focused_window_takes_focus_and_closing_removes_it() {
        let mut state = state(vec![window(1, 10, Some(1))]);
        state.apply(Event::WindowFocusChanged { id: Some(1) });

        let mut opened = window(2, 20, Some(2));
        opened.is_focused = true;
        state.apply(Event::WindowOpenedOrChanged { window: opened });
        let snapshot = state.snapshot();
        assert_eq!(ids(&state), [2, 1]);
        assert!(snapshot[0].is_focused && !snapshot[1].is_focused);

        assert!(state.apply(Event::WindowClosed { id: 2 }));
        assert_eq!(ids(&state), [1]);
    }

    #[test]
    fn changed_window_replaces_its_fields() {
        let mut state = state(vec![window(1, 10, Some(1))]);
        let mut changed = window(1, 20, Some(1));
        changed.title = None;
        state.apply(Event::WindowOpenedOrChanged { window: changed });
        let snapshot = state.snapshot();
        assert_eq!(snapshot[0].title, "");
        assert_eq!(snapshot[0].app_id, "app1");
        assert_eq!(snapshot[0].workspace, "chat");
    }

    #[test]
    fn workspace_label_is_name_or_index() {
        let mut state = state(vec![window(1, 10, Some(2)), window(2, 20, Some(1))]);
        let labels = |state: &State| {
            state
                .snapshot()
                .into_iter()
                .map(|win| win.workspace)
                .collect::<Vec<_>>()
        };
        assert_eq!(labels(&state), ["Workspace 1", "chat"]);

        state.apply(Event::WorkspacesChanged {
            workspaces: vec![workspace(10, 3, None), workspace(20, 2, None)],
        });
        assert_eq!(labels(&state), ["Workspace 3", "Workspace 2"]);
    }

    #[test]
    fn events_about_unknown_windows_and_workspaces_are_harmless() {
        let mut state = state(vec![window(1, 99, Some(1))]);
        assert_eq!(state.snapshot()[0].workspace, "");
        state.apply(Event::WindowClosed { id: 42 });
        state.apply(Event::WindowFocusChanged { id: Some(42) });
        assert!(!state.apply(Event::WindowFocusTimestampChanged {
            id: 42,
            focus_timestamp: None,
        }));
        assert!(!state.apply(Event::WorkspaceActivated {
            id: 42,
            focused: true,
        }));
        assert_eq!(ids(&state), [1]);
    }

    #[test]
    fn full_resync_drops_stale_windows() {
        let mut state = state(vec![window(1, 10, Some(1)), window(2, 10, Some(2))]);
        state.apply(Event::WindowFocusChanged { id: Some(1) });
        state.apply(Event::WindowsChanged {
            windows: vec![window(2, 10, Some(2)), window(3, 10, Some(3))],
        });
        assert_eq!(ids(&state), [3, 2]);
    }

    #[test]
    fn outputs_that_are_on_are_listed_by_name() {
        let output = |name: &str, on: bool| Output {
            name: name.into(),
            make: "Dell".into(),
            model: "U2720Q".into(),
            serial: None,
            physical_size: None,
            modes: Vec::new(),
            current_mode: None,
            is_custom_mode: false,
            vrr_supported: false,
            vrr_enabled: false,
            logical: on.then_some(niri_ipc::LogicalOutput {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                scale: 1.0,
                transform: niri_ipc::Transform::Normal,
            }),
        };
        let infos = output_infos(
            vec![
                output("DP-2", true),
                output("HDMI-1", false),
                output("DP-1", true),
            ]
            .into_iter(),
        );
        assert_eq!(
            infos,
            [
                OutputInfo {
                    name: "DP-1".into(),
                    description: "Dell U2720Q".into(),
                },
                OutputInfo {
                    name: "DP-2".into(),
                    description: "Dell U2720Q".into(),
                },
            ]
        );
    }

    #[test]
    fn workspaces_are_listed_per_output_in_stacking_order() {
        let on = |output: &str, mut ws: Workspace| {
            ws.output = Some(output.into());
            ws
        };
        let infos = workspace_infos(vec![
            on("DP-2", workspace(4, 1, None)),
            on("DP-1", workspace(2, 2, Some("chat"))),
            on("DP-1", workspace(1, 1, None)),
        ]);
        assert_eq!(
            infos,
            [
                WorkspaceInfo {
                    id: 1,
                    label: "Workspace 1".into(),
                    output: "DP-1".into(),
                },
                WorkspaceInfo {
                    id: 2,
                    label: "chat".into(),
                    output: "DP-1".into(),
                },
                WorkspaceInfo {
                    id: 4,
                    label: "Workspace 1".into(),
                    output: "DP-2".into(),
                },
            ]
        );
    }
}
