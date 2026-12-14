//! The resident daemon: owns the app index and shows the launcher surface on demand.

use std::collections::{HashMap, HashSet};
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use ::image::AnimationDecoder;
use iced::advanced::widget::{Operation, Tree, Widget};
use iced::advanced::{self, Renderer as _};
use iced::futures::StreamExt;
use iced::futures::channel::mpsc::{self, UnboundedReceiver, UnboundedSender};
use iced::widget::text::{LineHeight, Wrapping};
use iced::widget::{
    Space, column, container, image, mouse_area, operation, rich_text, row, span, stack, svg, text,
    text_input,
};
use iced::{
    Alignment, Background, Border, Color, Element, Font, Length, Padding, Radians, Shadow,
    Subscription, Task, Vector, border, font, gradient, keyboard, window,
};
use iced_exwlshell::reexport::{
    Anchor, BlurOption, BlurRegion, KeyboardInteractivity, Layer, LayerSize, Margin,
    NewLayerShellSettings, OutputOption,
};
use iced_exwlshell::settings::{LayerShellSettings, StartMode};
use iced_exwlshell::to_layer_message;

use crate::apps::{self, AppIndex};
use crate::capture::{self, Shot};
use crate::caret::{self, Caret};
use crate::compositor::{self, Compositor, WindowInfo, WindowState};
use crate::config::Config;
use crate::grid::{GRID_GAP, GridMetrics, LIST_PADDING, ROW_HEIGHT, grid_metrics};
use crate::history::History;
use crate::ipc;
use crate::providers::dmenu::{self, Dmenu};
use crate::providers::{
    self, Action, Choice, Context, Effect, Icon, Layout, Notify, Provider, Shortcut,
};
use crate::results::{self, MOVE_TO_MONITOR, MOVE_TO_WORKSPACE, OPEN_FILE, Row, Target};
use crate::screenshot::{self, Kind};
use crate::search::Matcher;
use crate::selector::{self, Selector};
use crate::theme::Palette;
use crate::usage::Usage;

const INPUT_ID: &str = "query";
const TILE_WIDTH: f32 = 176.0;
const TILE_HEIGHT: f32 = 136.0;
const TILE_GAP: f32 = 10.0;
const TILE_ICON: f32 = 48.0;
const CARD_PADDING: f32 = 12.0;
const HINTS_HEIGHT: f32 = 28.0;
/// The line above the tiles that shows what is typed.
const QUERY_HEIGHT: f32 = 36.0;
const QUERY_GAP: f32 = 8.0;
const QUERY_FOCUS_SHIM: f32 = 1.0;
const QUERY_SLIDE: Duration = Duration::from_millis(120);
const QUERY_SIZE: f32 = 22.0;
/// Space between the tiles and the list below them.
const LIST_GAP: f32 = 12.0;
const PANEL_RADIUS: f32 = 22.0;
// Concentric with the panel: its radius less the padding between the two edges.
const TILE_RADIUS: f32 = PANEL_RADIUS - CARD_PADDING;
/// Corner radius of a list row, and of a grid cell and the image in it.
const ROW_RADIUS: f32 = PANEL_RADIUS - LIST_PADDING;
/// Height of the "No results" line that stands in for an empty list.
const EMPTY_HEIGHT: f32 = 42.0;
/// Transparent space around the panel that the shadow is drawn into.
const SHADOW_MARGIN: f32 = 48.0;
/// Distance from the top of the screen to the panel.
const TOP_OFFSET: i32 = 180;
const FADE_IN: Duration = Duration::from_millis(90);
/// The fade starts this far in, so the very first frame is already visible.
const FADE_HEAD_START: Duration = Duration::from_millis(25);
/// Distance the panel rises while fading in.
const FADE_RISE: f32 = 6.0;
const SELECTION_SLIDE: Duration = Duration::from_millis(70);
/// How small the panels start when the launcher opens, and how long they take to settle.
const OPEN_SCALE: f32 = 0.96;
const OPEN_SETTLE: Duration = Duration::from_millis(150);
/// How faint the subject tile's content starts when the result in it changes.
const TILE_FADE_FROM: f32 = 0.3;
const TILE_FADE: Duration = Duration::from_millis(90);
const LIST_FADE: Duration = Duration::from_millis(80);
const ROW_ICON: f32 = 30.0;
const ACTION_ICON: f32 = 28.0;
/// Time given to the compositor to take the launcher off screen before a capture.
const HIDE_SETTLE: Duration = Duration::from_millis(80);
const MAX_PREVIEW_FRAMES: usize = 150;
/// Decoded frames kept per preview; a longer animation loops over what fits.
const MAX_PREVIEW_BYTES: usize = 16 * 1024 * 1024;

const INTER: Font = Font::with_name("Inter");
const INTER_MEDIUM: Font = Font {
    weight: font::Weight::Medium,
    ..INTER
};
const INTER_SEMIBOLD: Font = Font {
    weight: font::Weight::Semibold,
    ..INTER
};

pub fn run() -> Result<(), iced_exwlshell::Error> {
    iced_exwlshell::daemon(
        Flint::boot,
        || "flint".to_string(),
        Flint::update,
        Flint::view,
    )
    .layer_settings(LayerShellSettings {
        start_mode: StartMode::Background,
        ..Default::default()
    })
    .font(include_bytes!("../assets/fonts/Inter-Regular.ttf").as_slice())
    .font(include_bytes!("../assets/fonts/Inter-Medium.ttf").as_slice())
    .font(include_bytes!("../assets/fonts/Inter-SemiBold.ttf").as_slice())
    .default_font(INTER)
    .antialiasing(true)
    .style(|state, _theme| iced::theme::Style {
        background_color: Color::TRANSPARENT,
        text_color: state.palette.text,
    })
    .subscription(Flint::subscription)
    .run()
}

#[to_layer_message(multi)]
#[derive(Debug, Clone)]
enum Message {
    Ipc(ipc::Event),
    ProvidersChanged,
    Indexed(Arc<AppIndex>),
    Query(String),
    Move(Movement),
    Select(usize),
    SelectAction(usize),
    SelectChoice(usize),
    /// Moves the keyboard to this tile.
    Pane(Pane),
    /// Moves the keyboard one tile on (Tab) or back (Shift+Tab).
    Step(bool),
    /// Steps back: closes the list, then leaves the action tile, then hides.
    Back,
    /// Runs the selected row's action with this shortcut, or its first action.
    Activate(Option<Shortcut>),
    Hide,
    LeaveMode,
    WindowOpened,
    WindowClosed(window::Id),
    Frame(Instant),
    PreviewReady(PreviewReady),
    PreviewTick(u64, Instant),
    Screenshot(Kind),
    /// A capture finished: the output it came from and the image.
    Captured(Kind, Result<(String, Arc<Shot>), String>),
    Selector(selector::Event),
    SelectorKey(keyboard::Event),
    Resized(window::Id, iced::Size),
}

#[derive(Clone, Copy, Debug)]
enum Movement {
    Up,
    Down,
    Left,
    Right,
}

#[derive(Clone, Debug)]
struct PreviewReady {
    key: String,
    path: PathBuf,
    generation: u64,
    frames: Vec<image::Handle>,
    delays: Vec<Duration>,
    minimum_delay: Duration,
}

struct AnimatedPreview {
    frames: Vec<image::Handle>,
    delays: Vec<Duration>,
    minimum_delay: Duration,
    started_at: Instant,
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
struct PreviewTickData {
    generation: u64,
    delay: Duration,
}

/// A grid cell's animation: the provider row it belongs to and the file it plays.
type PreviewKey = (String, PathBuf);

static PREVIEW_RECEIVER: Mutex<Option<UnboundedReceiver<PreviewReady>>> = Mutex::new(None);

#[derive(Clone)]
struct PreviewNotify {
    sender: UnboundedSender<PreviewReady>,
}

impl PreviewNotify {
    fn new() -> Self {
        let (sender, receiver) = mpsc::unbounded();
        *PREVIEW_RECEIVER
            .lock()
            .expect("preview receiver lock poisoned") = Some(receiver);
        Self { sender }
    }

    fn send(&self, preview: PreviewReady) {
        let _ = self.sender.unbounded_send(preview);
    }
}

fn preview_changes() -> iced::futures::stream::BoxStream<'static, PreviewReady> {
    PREVIEW_RECEIVER
        .lock()
        .expect("preview receiver lock poisoned")
        .take()
        .map_or_else(
            || iced::futures::stream::empty().boxed(),
            |receiver| receiver.boxed(),
        )
}

fn preview_ticks(
    data: &PreviewTickData,
) -> iced::futures::stream::BoxStream<'static, (u64, Instant)> {
    let generation = data.generation;
    let delay = data.delay;
    let (sender, receiver) = mpsc::unbounded();
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(delay);
            if sender.unbounded_send(Instant::now()).is_err() {
                break;
            }
        }
    });
    receiver.map(move |now| (generation, now)).boxed()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pane {
    Subject,
    Action,
    /// Only while an action waits for its target.
    Target,
}

/// A row that was stepped into, and what to put back on the way out.
struct Level {
    provider: usize,
    key: String,
    title: String,
    query: String,
    /// The [`Row::id`] that was selected, and where it was in case it is gone.
    selected: (String, usize),
    scroll: usize,
    list_open: bool,
}

/// What a picked target is remembered under: the action, per provider, and for a file per
/// extension. `None` where the order of the targets means something.
fn aim_scope(row: &Row, action: &str) -> Option<String> {
    match &row.target {
        Target::Provider { key, .. } => {
            let name = row.id.split('/').next().unwrap_or_default();
            let extension = std::path::Path::new(key)
                .extension()
                .filter(|_| name == "files")
                .map(|extension| extension.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            Some(format!("{name}/{action}/{extension}"))
        }
        Target::Text(_) => Some(format!("text/{action}")),
        Target::App(_) | Target::Window(_) => None,
    }
}

/// An action waiting for its target.
struct Aim {
    /// The [`Action::id`] to run once a target is picked.
    action: &'static str,
    choices: Vec<Choice>,
    /// The provider that supplies `choices` anew for what is typed, instead of them
    /// being filtered here.
    supplier: Option<usize>,
    /// Filter typed into the target tile.
    query: String,
    selected: usize,
}

struct Flint {
    config: Config,
    palette: Palette,
    index: Arc<AppIndex>,
    history: History,
    usage: Usage,
    compositor: Option<Arc<dyn Compositor>>,
    search_icon: svg::Handle,
    glyphs: Glyphs,
    _notify: Notify,
    dmenu: Dmenu,
    providers: Vec<Box<dyn Provider>>,
    mode: Option<usize>,
    /// The rows stepped into, outermost first.
    levels: Vec<Level>,
    /// The [`Row::id`] to select once the rows are back.
    reselect: Option<String>,
    caret: Caret,
    preview_notify: PreviewNotify,
    preview_generation: u64,
    preview_loading: HashSet<PreviewKey>,
    /// Animations of the grid cells in view.
    previews: HashMap<PreviewKey, AnimatedPreview>,

    /// The launcher surface, when shown.
    window: Option<window::Id>,
    /// The blur region the compositor was last given.
    blur: BlurOption,
    /// The region selector and its surface, while an area is being picked.
    selector: Option<(window::Id, Selector)>,
    /// Windows as of the moment the launcher was shown.
    windows: Vec<WindowInfo>,
    query: String,
    /// Which tile has the keyboard.
    pane: Pane,
    /// Filter typed into the action tile.
    action_query: String,
    action_selected: usize,
    aim: Option<Aim>,
    /// Whether the list under the tiles is showing.
    list_open: bool,
    just_emptied: bool,
    rows: Vec<Row>,
    selected: usize,
    /// Index of the first visible row.
    scroll: usize,

    now: Instant,
    shown_at: Instant,
    query_reveal: (bool, Instant),
    query_reveal_from: f32,
    /// Where the selection highlight slides from: its y offset and start time.
    slide: Option<(f32, Instant)>,
    /// The [`Row::id`] in the subject tile after the last message, and when it changed.
    subject_fade: (Option<String>, Instant),
    /// Whether the list was open after the last message, and when it last opened.
    list_fade: (bool, Instant),
}

impl Flint {
    fn boot() -> (Self, Task<Message>) {
        let config = Config::load();
        crate::appearance::watch();
        let notify = Notify::new();
        let preview_notify = PreviewNotify::new();
        let dmenu = Dmenu::default();
        let providers = providers::all(notify.clone(), dmenu.clone());
        let now = Instant::now();
        let state = Self {
            palette: Palette::new(&config),
            index: Arc::default(),
            history: History::load(),
            usage: Usage::load(),
            compositor: compositor::detect(),
            search_icon: svg::Handle::from_memory(
                include_bytes!("../assets/icons/search.svg").as_slice(),
            ),
            glyphs: Glyphs::new(),
            _notify: notify,
            dmenu,
            providers,
            mode: None,
            levels: Vec::new(),
            reselect: None,
            caret: Caret::default(),
            preview_notify,
            preview_generation: 0,
            preview_loading: HashSet::new(),
            previews: HashMap::new(),
            window: None,
            selector: None,
            windows: Vec::new(),
            query: String::new(),
            pane: Pane::Subject,
            action_query: String::new(),
            aim: None,
            action_selected: 0,
            list_open: false,
            blur: BlurOption::None,
            just_emptied: false,
            rows: Vec::new(),
            selected: 0,
            scroll: 0,
            now,
            shown_at: now,
            query_reveal: (false, now),
            query_reveal_from: 0.0,
            slide: None,
            subject_fade: (None, now),
            list_fade: (false, now),
            config,
        };
        let task = state.reindex();
        (state, task)
    }

    /// Rescans desktop entries off the UI thread.
    fn reindex(&self) -> Task<Message> {
        let config = self.config.clone();
        let (tx, rx) = iced::futures::channel::oneshot::channel();
        std::thread::spawn(move || {
            let _ = tx.send(Arc::new(AppIndex::scan(&config)));
        });
        Task::perform(rx, |index| Message::Indexed(index.unwrap_or_default()))
    }

    fn subscription(&self) -> Subscription<Message> {
        let mut subscriptions = vec![
            Subscription::run(ipc_commands).map(Message::Ipc),
            Subscription::run(providers::changes).map(|_| Message::ProvidersChanged),
            Subscription::run(preview_changes).map(Message::PreviewReady),
            window::open_events().map(|_| Message::WindowOpened),
            window::close_events().map(Message::WindowClosed),
        ];
        if self.window.is_some() {
            // Not `keyboard::listen`: it skips events a widget captured, and the focused
            // input captures Escape.
            subscriptions.push(iced::event::listen_with(|event, _, _| match event {
                iced::Event::Keyboard(event) => on_key(event),
                _ => None,
            }));
            if self.animating() {
                subscriptions.push(window::frames().map(Message::Frame));
            }
            if let Some(delay) = self
                .previews
                .values()
                .filter(|preview| preview.frames.len() > 1)
                .map(|preview| preview.minimum_delay)
                .min()
            {
                let data = PreviewTickData {
                    generation: self.preview_generation,
                    delay,
                };
                subscriptions.push(
                    Subscription::run_with(data, preview_ticks)
                        .map(|(generation, now)| Message::PreviewTick(generation, now)),
                );
            }
        }
        if self.selector.is_some() {
            subscriptions.push(iced::event::listen_with(|event, _, id| match event {
                iced::Event::Keyboard(event) => Some(Message::SelectorKey(event)),
                iced::Event::Window(
                    window::Event::Opened { size, .. } | window::Event::Resized(size),
                ) => Some(Message::Resized(id, size)),
                _ => None,
            }));
        }
        Subscription::batch(subscriptions)
    }

    fn update(&mut self, message: Message) -> Task<Message> {
        let task = self.handle(message);
        self.sync_query_reveal();
        self.sync_motion();
        let Some(id) = self.window else {
            return task;
        };
        let option = self.blur_option();
        if option == self.blur {
            return task;
        }
        self.blur = option.clone();
        Task::batch([task, Task::done(Message::BlurOptionChange { id, option })])
    }

    fn handle(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Ipc(ipc::Event::Dmenu(session)) => {
                if self.selector.is_some() {
                    let _ = session.reply.send(None);
                    return Task::none();
                }
                self.dmenu.open(session);
                self.show_command(Some(dmenu::NAME), false)
            }
            Message::Ipc(ipc::Event::Command(command)) => match (command, self.window) {
                (ipc::Command::Quit, _) => {
                    self.dmenu.cancel();
                    iced::exit()
                }
                (ipc::Command::Screenshot(kind), _) => self.screenshot(kind),
                // The selector owns the screen until it is answered.
                _ if self.selector.is_some() => Task::none(),
                (ipc::Command::Show(mode), _) => {
                    let reset = self.dmenu.cancel();
                    self.show_command(mode.as_deref(), reset)
                }
                (ipc::Command::Toggle, None) => self.show(None),
                (ipc::Command::Hide | ipc::Command::Toggle, Some(_)) => self.hide(),
                _ => Task::none(),
            },
            Message::ProvidersChanged => {
                if self.window.is_some() {
                    self.refresh();
                }
                Task::none()
            }
            Message::Indexed(index) => {
                apps::set_current(Arc::clone(&index));
                self.index = index;
                if self.window.is_some() {
                    self.refresh();
                }
                Task::none()
            }
            Message::Query(query) if self.pane == Pane::Target => {
                if let Some(aim) = &mut self.aim {
                    self.just_emptied = !aim.query.is_empty() && query.is_empty();
                    aim.query = query;
                    aim.selected = 0;
                }
                self.supply_choices();
                Task::none()
            }
            Message::Query(query) if self.pane == Pane::Action => {
                self.just_emptied = !self.action_query.is_empty() && query.is_empty();
                self.action_query = query;
                self.action_selected = 0;
                Task::none()
            }
            Message::Query(query) => {
                if query == self.query {
                    self.just_emptied = false;
                    return Task::none();
                }
                self.just_emptied = !self.query.is_empty() && query.is_empty();
                self.selected = selection_after_query(&self.query, &query, self.selected);
                self.query = query;
                self.scroll = 0;
                self.slide = None;
                self.refresh();
                Task::none()
            }
            Message::LeaveMode if self.pane == Pane::Target => {
                let typed = self.aim.as_ref().is_some_and(|aim| !aim.query.is_empty());
                if !std::mem::take(&mut self.just_emptied) && !typed {
                    self.leave_target();
                    return operation::focus(INPUT_ID);
                }
                Task::none()
            }
            Message::LeaveMode if self.pane == Pane::Action => {
                if !std::mem::take(&mut self.just_emptied) && self.action_query.is_empty() {
                    self.set_pane(Pane::Subject);
                    return operation::focus(INPUT_ID);
                }
                Task::none()
            }
            Message::LeaveMode if !self.levels.is_empty() => {
                if !std::mem::take(&mut self.just_emptied) && self.query.is_empty() {
                    return self.step_out();
                }
                Task::none()
            }
            Message::LeaveMode => {
                let just_emptied = std::mem::take(&mut self.just_emptied);
                if !just_emptied
                    && self.mode.is_some()
                    && self.query.is_empty()
                    && !self.dmenu.is_pending()
                {
                    self.clear_preview();
                    self.mode = None;
                    self.reset_tiles();
                    self.query.clear();
                    self.selected = 0;
                    self.scroll = 0;
                    self.slide = None;
                    self.refresh();
                }
                Task::none()
            }
            Message::Pane(Pane::Target) => {
                if self.pane != Pane::Target {
                    self.take_aim();
                }
                operation::focus(INPUT_ID)
            }
            Message::Pane(pane) => {
                if pane != self.pane
                    && (pane == Pane::Subject || self.rows.get(self.selected).is_some())
                {
                    self.set_pane(pane);
                }
                operation::focus(INPUT_ID)
            }
            Message::Step(forward) => {
                match (self.pane, forward) {
                    (Pane::Subject, true) if self.rows.get(self.selected).is_some() => {
                        self.set_pane(Pane::Action);
                    }
                    (Pane::Action, true) => self.take_aim(),
                    (Pane::Action, false) => self.set_pane(Pane::Subject),
                    (Pane::Target, false) => self.leave_target(),
                    _ => {}
                }
                operation::focus(INPUT_ID)
            }
            Message::Back if self.pane == Pane::Target => {
                self.leave_target();
                operation::focus(INPUT_ID)
            }
            Message::Back => {
                if self.list_open && !self.list_pinned() {
                    self.list_open = false;
                    Task::none()
                } else if self.pane == Pane::Action {
                    self.set_pane(Pane::Subject);
                    operation::focus(INPUT_ID)
                } else if !self.levels.is_empty() {
                    self.step_out()
                } else {
                    self.hide()
                }
            }
            Message::Move(Movement::Right) if self.caret.at_end() && self.can_step_in() => {
                self.step_in()
            }
            Message::Move(Movement::Left)
                if self.caret.at_start()
                    && self.pane == Pane::Subject
                    && !self.levels.is_empty() =>
            {
                self.step_out()
            }
            Message::Move(Movement::Down) if !self.list_open => {
                self.list_open = true;
                Task::none()
            }
            Message::Move(_) if !self.list_open => Task::none(),
            Message::Move(movement) if self.pane == Pane::Target => {
                let count = self.choices().len();
                let delta = match movement {
                    Movement::Up => -1,
                    Movement::Down => 1,
                    Movement::Left | Movement::Right => return Task::none(),
                };
                if let Some(aim) = self.aim.as_mut().filter(|_| count > 0) {
                    aim.selected =
                        (aim.selected as isize + delta).rem_euclid(count as isize) as usize;
                }
                Task::none()
            }
            Message::Move(movement) if self.pane == Pane::Action => {
                let count = self.actions().len();
                if count > 0 {
                    let delta = match movement {
                        Movement::Up => -1,
                        Movement::Down => 1,
                        Movement::Left | Movement::Right => return Task::none(),
                    };
                    self.action_selected =
                        (self.action_selected as isize + delta).rem_euclid(count as isize) as usize;
                }
                Task::none()
            }
            Message::Move(movement) => {
                if !self.rows.is_empty() {
                    let next = if self.layout() == Layout::Grid {
                        let metrics = grid_metrics(self.config.width, self.config.max_results);
                        let direction = match movement {
                            Movement::Up => GridDirection::Up,
                            Movement::Down => GridDirection::Down,
                            Movement::Left => GridDirection::Left,
                            Movement::Right => GridDirection::Right,
                        };
                        grid_move(self.selected, self.rows.len(), metrics.columns, direction)
                    } else {
                        let delta = match movement {
                            Movement::Up => -1,
                            Movement::Down => 1,
                            Movement::Left | Movement::Right => return Task::none(),
                        };
                        (self.selected as isize + delta).rem_euclid(self.rows.len() as isize)
                            as usize
                    };
                    if next != self.selected {
                        let from = self.highlight_y();
                        self.selected = next;
                        self.keep_selection_visible();
                        self.now = Instant::now();
                        self.slide = self.config.animations.then_some((from, self.now));
                        self.sync_preview();
                    }
                }
                Task::none()
            }
            Message::Select(i) => {
                self.selected = i;
                self.activate(None)
            }
            Message::SelectAction(i) => {
                self.action_selected = i;
                self.activate(None)
            }
            Message::SelectChoice(i) => {
                if let Some(aim) = &mut self.aim {
                    aim.selected = i;
                }
                self.activate(None)
            }
            Message::Activate(shortcut) if self.selector.is_none() => self.activate(shortcut),
            Message::Activate(_) => Task::none(),
            Message::Hide => self.hide(),
            Message::WindowOpened => operation::focus(INPUT_ID),
            Message::WindowClosed(id) => {
                if self.window == Some(id) {
                    self.dmenu.cancel();
                    self.window = None;
                    self.clear_preview();
                }
                if self.selector.as_ref().is_some_and(|(s, _)| *s == id) {
                    self.selector = None;
                }
                Task::none()
            }
            Message::Screenshot(kind) => self.screenshot(kind),
            Message::Captured(kind, Ok((output, shot))) => match kind {
                Kind::Region => self.select_region(output, shot),
                _ => {
                    deliver(shot, true, true, self.config.clone());
                    Task::none()
                }
            },
            Message::Captured(_, Err(e)) => {
                eprintln!("flint: screenshot failed: {e}");
                Task::none()
            }
            Message::Selector(event) => {
                if let Some((_, selector)) = &mut self.selector {
                    selector.update(event);
                }
                Task::none()
            }
            Message::Resized(id, size) => {
                if let Some((surface, selector)) = &mut self.selector
                    && *surface == id
                {
                    selector.update(selector::Event::Resized(size));
                }
                Task::none()
            }
            Message::SelectorKey(event) => {
                let outcome = self.selector.as_ref().and_then(|(_, s)| s.on_key(&event));
                let Some(outcome) = outcome else {
                    return Task::none();
                };
                let Some((id, selector)) = self.selector.take() else {
                    return Task::none();
                };
                if outcome != selector::Outcome::Cancel
                    && let Some(shot) = selector.selected()
                {
                    let copy = outcome == selector::Outcome::Copy;
                    deliver(Arc::new(shot), copy, !copy, self.config.clone());
                }
                Task::done(Message::RemoveWindow(id))
            }
            Message::Frame(now) => {
                self.now = now;
                Task::none()
            }
            Message::PreviewReady(ready) => {
                let key = (ready.key, ready.path);
                if self.preview_generation == ready.generation && self.preview_loading.remove(&key)
                {
                    self.now = Instant::now();
                    self.previews.insert(
                        key,
                        AnimatedPreview {
                            frames: ready.frames,
                            delays: ready.delays,
                            minimum_delay: ready.minimum_delay,
                            started_at: self.now,
                        },
                    );
                }
                Task::none()
            }
            Message::PreviewTick(generation, now) => {
                if self.window.is_some() && self.preview_generation == generation {
                    self.now = now;
                }
                Task::none()
            }
            // Layer-shell actions are consumed by the runtime before reaching here.
            _ => Task::none(),
        }
    }

    fn show(&mut self, mode: Option<usize>) -> Task<Message> {
        self.clear_preview();
        self.config = Config::load();
        self.palette = Palette::new(&self.config);
        self.windows = self
            .compositor
            .as_ref()
            .map(|c| c.windows())
            .unwrap_or_default();
        self.query.clear();
        self.just_emptied = false;
        self.mode = mode;
        self.reset_tiles();
        self.selected = 0;
        self.scroll = 0;
        self.slide = None;
        self.now = Instant::now();
        self.shown_at = self.now - FADE_HEAD_START;
        self.snap_query_reveal();
        for provider in &mut self.providers {
            provider.shown();
        }
        self.refresh();
        // The opening animation covers what is there from the start.
        self.subject_fade = (self.subject_id(), self.now - TILE_FADE);
        self.list_fade = (self.list_open, self.now - LIST_FADE);

        let (width, height) = self.surface_size();
        self.blur = self.blur_option();
        let (id, open) = Message::layershell_open(NewLayerShellSettings {
            size: LayerSize::px(width, height),
            layer: Layer::Overlay,
            anchor: Anchor::Top,
            exclusive_zone: Some(-1),
            margin: Some(Margin {
                top: TOP_OFFSET - SHADOW_MARGIN as i32,
                right: 0,
                bottom: 0,
                left: 0,
            }),
            keyboard_interactivity: KeyboardInteractivity::Exclusive,
            output_option: OutputOption::Active,
            events_transparent: false,
            namespace: Some("flint".into()),
            blur_option: self.blur.clone(),
        });
        self.window = Some(id);
        self.sync_preview();
        open
    }

    fn show_command(&mut self, name: Option<&str>, reset: bool) -> Task<Message> {
        let mode = name.and_then(|name| {
            self.providers
                .iter()
                .position(|provider| provider.mode().is_some_and(|mode| mode.name == name))
        });
        if let Some(name) = name
            && mode.is_none()
        {
            eprintln!("flint: unknown mode {name:?}; showing normal results");
        }
        if self.window.is_some() {
            if name.is_some() || reset {
                self.clear_preview();
                self.mode = mode;
                self.reset_tiles();
                self.query.clear();
                self.just_emptied = false;
                self.selected = 0;
                self.scroll = 0;
                self.slide = None;
                self.refresh();
                return operation::focus(INPUT_ID);
            }
            return Task::none();
        }
        self.show(mode)
    }

    fn hide(&mut self) -> Task<Message> {
        self.dmenu.cancel();
        self.clear_preview();
        let Some(id) = self.window.take() else {
            return Task::none();
        };
        release_freed_memory();
        // Pick up newly installed apps while nobody is waiting.
        Task::batch([Task::done(Message::RemoveWindow(id)), self.reindex()])
    }

    /// Starts a screenshot, closing the launcher first so it is not in the picture.
    fn screenshot(&mut self, kind: Kind) -> Task<Message> {
        if self.selector.is_some() {
            return Task::none();
        }
        let was_open = self.window.is_some();
        if !was_open {
            self.config = Config::load();
            self.palette = Palette::new(&self.config);
        }
        let compositor = self.compositor.clone();
        if kind == Kind::Window {
            let window = match (&compositor, was_open) {
                (Some(_), true) => focused(&self.windows),
                (Some(c), false) => focused(&c.windows()),
                (None, _) => None,
            };
            match (compositor, window) {
                (Some(compositor), Some(id)) => {
                    if let Err(e) = compositor.screenshot_window(id) {
                        eprintln!("flint: failed to screenshot window {id}: {e}");
                    }
                }
                (None, _) => eprintln!("flint: window screenshots need a supported compositor"),
                (_, None) => eprintln!("flint: no window to screenshot"),
            }
            return self.hide();
        }

        let (tx, rx) = iced::futures::channel::oneshot::channel();
        std::thread::spawn(move || {
            if was_open {
                std::thread::sleep(HIDE_SETTLE);
            }
            let output = compositor.and_then(|c| c.focused_output());
            let _ = tx.send(
                capture::output(output.as_deref())
                    .map(|(name, shot)| (name, Arc::new(shot)))
                    .map_err(|e| e.to_string()),
            );
        });
        let captured = Task::perform(rx, move |result| {
            Message::Captured(
                kind,
                result.unwrap_or_else(|_| Err("capture thread died".into())),
            )
        });
        Task::batch([self.hide(), captured])
    }

    /// Opens the region selector over the output the capture came from.
    fn select_region(&mut self, output: String, shot: Arc<Shot>) -> Task<Message> {
        let (id, open) = Message::layershell_open(NewLayerShellSettings {
            size: LayerSize::FILL,
            layer: Layer::Overlay,
            anchor: Anchor::Top | Anchor::Bottom | Anchor::Left | Anchor::Right,
            exclusive_zone: Some(-1),
            margin: None,
            keyboard_interactivity: KeyboardInteractivity::Exclusive,
            output_option: if output.is_empty() {
                OutputOption::Active
            } else {
                OutputOption::OutputName(output)
            },
            events_transparent: false,
            namespace: Some("flint-selector".into()),
            blur_option: BlurOption::None,
        });
        self.selector = Some((id, Selector::new(shot)));
        open
    }

    fn activate(&mut self, shortcut: Option<Shortcut>) -> Task<Message> {
        let Some(row) = self.rows.get(self.selected) else {
            if shortcut.is_some() {
                return Task::none();
            }
            let cx = Context {
                config: &self.config,
                compositor: self.compositor.as_ref(),
            };
            let effect = self
                .mode
                .and_then(|index| self.providers.get_mut(index))
                .and_then(|provider| provider.activate_empty(&self.query, &cx));
            return effect.map_or_else(Task::none, |effect| self.apply_effect(effect));
        };
        let action = match (shortcut, self.pane) {
            (None, Pane::Subject) => row.actions.first(),
            (None, Pane::Action) => self.actions().get(self.action_selected).copied(),
            (None, Pane::Target) => return self.activate_on_target(),
            // While a filter is being typed, Delete edits it.
            (Some(Shortcut::Delete), Pane::Action) if !self.action_query.is_empty() => None,
            (Some(_), Pane::Target) => None,
            (Some(_), _) => row.actions.iter().find(|a| a.shortcut == shortcut),
        };
        let Some(action) = action else {
            return Task::none();
        };
        if action.target.is_some() {
            let action = action.id;
            self.aim_at(action);
            return operation::focus(INPUT_ID);
        }
        // Removing something is not using it.
        let learn = action.shortcut != Some(Shortcut::Delete);
        let picked = shortcut.is_none() && self.pane == Pane::Action;
        let action = action.id;
        let row_id = row.id.clone();
        match row.target.clone() {
            Target::App(i) => {
                let app = &self.index.apps[i];
                let launched = match action {
                    "open" => apps::launch(app, &self.config),
                    action => apps::launch_action(app, action, &self.config),
                };
                match launched {
                    Ok(()) => {
                        self.history.record(&app.id);
                        self.usage.record(&row_id, &self.query);
                        if picked {
                            self.usage.choose(&row_id, action);
                        }
                    }
                    Err(e) => eprintln!("flint: failed to launch {}: {e}", app.id),
                }
            }
            Target::Window(id) => {
                if let Some(compositor) = &self.compositor {
                    let toggle = |state| {
                        compositor
                            .toggle(id, state)
                            .and_then(|()| compositor.focus(id))
                    };
                    let result = match action {
                        "close" => compositor.close(id),
                        "screenshot" => compositor.screenshot_window(id),
                        "fullscreen" => toggle(WindowState::Fullscreen),
                        "maximize" => toggle(WindowState::Maximized),
                        "floating" => toggle(WindowState::Floating),
                        _ => compositor.focus(id),
                    };
                    match result {
                        Ok(()) if action != "close" => self.used_window(id, &row_id),
                        Ok(()) => {}
                        Err(e) => eprintln!("flint: failed to {action} window {id}: {e}"),
                    }
                }
            }
            Target::Provider { provider, key } => {
                let cx = Context {
                    config: &self.config,
                    compositor: self.compositor.as_ref(),
                };
                let Some(provider) = self.providers.get_mut(provider) else {
                    return Task::none();
                };
                let learns = learn && provider.learns();
                let effect = provider.activate(&key, action, &cx);
                if learns {
                    self.usage.record(&row_id, &self.query);
                    // An action that keeps the launcher open works on the row in place
                    // (toggle, confirm, remove); only one that finishes becomes Enter.
                    if picked && matches!(effect, Effect::Hide) {
                        self.usage.choose(&row_id, action);
                    }
                }
                return self.apply_effect(effect);
            }
            Target::Text(text) => {
                let cx = Context {
                    config: &self.config,
                    compositor: self.compositor.as_ref(),
                };
                let effect = crate::text::run(&mut self.providers, &text, action, None, &cx);
                if picked && matches!(effect, Effect::Hide) {
                    self.usage.choose(&row_id, action);
                }
                return self.apply_effect(effect);
            }
        }
        self.hide()
    }

    /// Runs the waiting action on the picked target.
    fn activate_on_target(&mut self) -> Task<Message> {
        let Some(aim) = &self.aim else {
            return Task::none();
        };
        let (action, supplier) = (aim.action, aim.supplier);
        let (Some(target), Some(row)) = (
            self.choices()
                .get(aim.selected)
                .map(|choice| choice.key.clone()),
            self.rows.get(self.selected),
        ) else {
            return Task::none();
        };
        match row.target.clone() {
            Target::App(i) => {
                if action != OPEN_FILE {
                    return Task::none();
                }
                let (app, row_id) = (&self.index.apps[i], row.id.clone());
                match apps::launch_with_file(app, &target, &self.config) {
                    Ok(()) => {
                        self.history.record(&app.id);
                        self.usage.record(&row_id, &self.query);
                        self.usage.choose(&row_id, action);
                        if let Some(provider) = supplier.and_then(|i| self.providers.get_mut(i)) {
                            provider.chose(&target);
                        }
                    }
                    Err(e) => eprintln!("flint: failed to launch {}: {e}", app.id),
                }
                self.hide()
            }
            Target::Window(id) => {
                if let Some(compositor) = &self.compositor {
                    let moved = match (action, target.parse()) {
                        (MOVE_TO_WORKSPACE, Ok(workspace)) => {
                            compositor.move_to_workspace(id, workspace)
                        }
                        (MOVE_TO_MONITOR, _) => compositor
                            .move_to_output(id, &target)
                            .and_then(|()| compositor.focus(id)),
                        _ => return Task::none(),
                    };
                    match moved {
                        Ok(()) => {
                            let row_id = row.id.clone();
                            self.used_window(id, &row_id);
                        }
                        Err(e) => eprintln!("flint: failed to move window {id}: {e}"),
                    }
                }
                self.hide()
            }
            Target::Provider { provider, key } => {
                let cx = Context {
                    config: &self.config,
                    compositor: self.compositor.as_ref(),
                };
                let Some(provider) = self.providers.get_mut(provider) else {
                    return Task::none();
                };
                let (learns, row_id) = (provider.learns(), row.id.clone());
                let scope = aim_scope(row, action);
                let effect = provider.activate_on(&key, action, &target, &cx);
                if learns {
                    self.usage.record(&row_id, &self.query);
                    if matches!(effect, Effect::Hide) {
                        self.usage.choose(&row_id, action);
                        if let Some(scope) = scope {
                            self.usage.aim(&scope, &target);
                        }
                    }
                }
                self.apply_effect(effect)
            }
            Target::Text(text) => {
                let cx = Context {
                    config: &self.config,
                    compositor: self.compositor.as_ref(),
                };
                let (row_id, scope) = (row.id.clone(), aim_scope(row, action));
                let effect =
                    crate::text::run(&mut self.providers, &text, action, Some(&target), &cx);
                if let Some(scope) = scope {
                    self.usage.aim(&scope, &target);
                }
                if matches!(effect, Effect::Hide) {
                    self.usage.choose(&row_id, action);
                }
                self.apply_effect(effect)
            }
        }
    }

    /// Counts acting on a window as use of the window row and of its app.
    fn used_window(&mut self, id: u64, row_id: &str) {
        self.usage.record(row_id, &self.query);
        let app = self
            .windows
            .iter()
            .find(|window| window.id == id)
            .and_then(|window| self.index.by_app_id(&window.app_id));
        if let Some(app) = app {
            self.history.record(&app.id);
        }
    }

    /// Moves to the target tile when the selected action takes a target.
    fn take_aim(&mut self) {
        if let Some(action) = self
            .actions()
            .get(self.action_selected)
            .filter(|action| action.target.is_some())
            .map(|action| action.id)
        {
            self.aim_at(action);
        }
    }

    /// Opens the target tile for `action` of the selected row, listing what it can be aimed at.
    fn aim_at(&mut self, action: &'static str) {
        let Some(row) = self.rows.get(self.selected) else {
            return;
        };
        let mut supplier = None;
        let choices = match row.target.clone() {
            Target::App(_) => {
                let kind = row.actions.iter().find(|a| a.id == action);
                let kind = kind.and_then(|a| a.target).unwrap_or_default();
                let cx = Context {
                    config: &self.config,
                    compositor: self.compositor.as_ref(),
                };
                let supplied = self
                    .providers
                    .iter_mut()
                    .enumerate()
                    .find_map(|(i, provider)| Some((i, provider.choices(kind, "", &cx)?)));
                supplier = supplied.as_ref().map(|(i, _)| *i);
                supplied.map_or_else(Vec::new, |(_, choices)| choices)
            }
            Target::Window(_) => match (&self.compositor, action) {
                (Some(compositor), MOVE_TO_WORKSPACE) => compositor
                    .workspaces()
                    .into_iter()
                    .map(|workspace| Choice {
                        key: workspace.id.to_string(),
                        title: workspace.label,
                        detail: workspace.output,
                    })
                    .collect(),
                (Some(compositor), MOVE_TO_MONITOR) => compositor
                    .outputs()
                    .into_iter()
                    .map(|output| Choice {
                        key: output.name.clone(),
                        title: output.name,
                        detail: output.description,
                    })
                    .collect(),
                _ => Vec::new(),
            },
            Target::Provider { provider, key } => {
                let cx = Context {
                    config: &self.config,
                    compositor: self.compositor.as_ref(),
                };
                self.providers
                    .get_mut(provider)
                    .map_or_else(Vec::new, |provider| provider.targets(&key, action, &cx))
            }
            Target::Text(text) => {
                let cx = Context {
                    config: &self.config,
                    compositor: self.compositor.as_ref(),
                };
                crate::text::targets(&mut self.providers, &text, action, &cx)
            }
        };
        let mut choices = choices;
        // The targets picked before for this kind of row lead, most used first.
        if let Some(scope) = aim_scope(row, action).filter(|_| supplier.is_none()) {
            let used = |choice: &Choice| self.usage.aimed(&scope, &choice.key);
            choices.sort_by(|a, b| used(b).total_cmp(&used(a)));
        }
        self.aim = Some(Aim {
            action,
            choices,
            supplier,
            query: String::new(),
            selected: 0,
        });
        self.pane = Pane::Target;
        self.list_open = true;
        self.just_emptied = false;
    }

    /// Asks the provider that supplies the targets for the ones matching what was typed.
    fn supply_choices(&mut self) {
        let Some(aim) = &mut self.aim else {
            return;
        };
        let kind = self
            .rows
            .get(self.selected)
            .and_then(|row| row.actions.iter().find(|a| a.id == aim.action))
            .and_then(|action| action.target);
        let provider = aim.supplier.and_then(|i| self.providers.get_mut(i));
        if let (Some(kind), Some(provider)) = (kind, provider) {
            let cx = Context {
                config: &self.config,
                compositor: self.compositor.as_ref(),
            };
            aim.choices = provider.choices(kind, &aim.query, &cx).unwrap_or_default();
        }
    }

    /// Back from the target tile to the action it belongs to.
    fn leave_target(&mut self) {
        self.aim = None;
        self.pane = Pane::Action;
        self.just_emptied = false;
    }

    /// What the waiting action can be aimed at, filtered by what was typed, best first.
    fn choices(&self) -> Vec<&Choice> {
        let Some(aim) = &self.aim else {
            return Vec::new();
        };
        let query = aim.query.trim();
        if query.is_empty() || aim.supplier.is_some() {
            return aim.choices.iter().collect();
        }
        let mut matcher = Matcher::new(query);
        let mut matched: Vec<(u32, &Choice)> = aim
            .choices
            .iter()
            .filter_map(|choice| Some((matcher.score(&choice.title)?.score, choice)))
            .collect();
        matched.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
        matched.into_iter().map(|(_, choice)| choice).collect()
    }

    fn apply_effect(&mut self, effect: Effect) -> Task<Message> {
        match effect {
            Effect::Hide => self.hide(),
            Effect::Stay => {
                self.set_pane(Pane::Subject);
                // Running a row can move it up; the selection stays on the row.
                let id = self.rows.get(self.selected).map(|row| row.id.clone());
                self.refresh();
                if let Some(at) = id.and_then(|id| self.rows.iter().position(|row| row.id == id)) {
                    self.selected = at;
                    self.keep_selection_visible();
                }
                operation::focus(INPUT_ID)
            }
            Effect::Enter(name) => {
                if let Some(index) = self
                    .providers
                    .iter()
                    .position(|provider| provider.mode().is_some_and(|mode| mode.name == name))
                {
                    self.clear_preview();
                    self.mode = Some(index);
                    self.reset_tiles();
                    self.query.clear();
                    self.just_emptied = false;
                    self.selected = 0;
                    self.scroll = 0;
                    self.slide = None;
                    self.refresh();
                    return operation::focus(INPUT_ID);
                }
                Task::none()
            }
            Effect::Screenshot(kind) => self.screenshot(kind),
            Effect::Browse => self.step_in(),
            Effect::Query(query) => {
                self.clear_preview();
                self.reset_tiles();
                self.levels.clear();
                self.query = query;
                self.just_emptied = false;
                self.selected = 0;
                self.scroll = 0;
                self.slide = None;
                self.refresh();
                Task::batch([
                    operation::focus(INPUT_ID),
                    operation::move_cursor_to_end(INPUT_ID),
                ])
            }
        }
    }

    /// Whether the Right arrow has a row to step into. A grid uses the arrows to move.
    fn can_step_in(&self) -> bool {
        self.pane == Pane::Subject
            && self.layout() == Layout::List
            && self.rows.get(self.selected).is_some_and(|row| row.enter)
    }

    /// Lists what is inside the selected row, with an empty filter.
    fn step_in(&mut self) -> Task<Message> {
        let Some(row) = self.rows.get(self.selected).filter(|row| row.enter) else {
            return Task::none();
        };
        let Target::Provider { provider, key } = row.target.clone() else {
            return Task::none();
        };
        let level = Level {
            provider,
            key,
            title: row.title.clone(),
            query: std::mem::take(&mut self.query),
            selected: (row.id.clone(), self.selected),
            scroll: self.scroll,
            list_open: self.list_open,
        };
        self.clear_preview();
        self.set_pane(Pane::Subject);
        self.levels.push(level);
        self.list_open = true;
        self.selected = 0;
        self.scroll = 0;
        self.slide = None;
        self.refresh();
        operation::focus(INPUT_ID)
    }

    /// Back to the list the innermost level was entered from, as it was left.
    fn step_out(&mut self) -> Task<Message> {
        if let Some(level) = self.levels.pop() {
            self.clear_preview();
            self.set_pane(Pane::Subject);
            self.restore(level);
            self.refresh();
        }
        Task::batch([
            operation::focus(INPUT_ID),
            operation::move_cursor_to_end(INPUT_ID),
        ])
    }

    /// Puts back what `level` replaced; the caller refreshes the rows.
    fn restore(&mut self, level: Level) {
        self.query = level.query;
        self.selected = level.selected.1;
        self.scroll = level.scroll;
        self.list_open = level.list_open || self.list_pinned();
        self.reselect = Some(level.selected.0);
        self.just_emptied = false;
        self.slide = None;
    }

    fn refresh(&mut self) {
        // A level whose row is gone falls back to the one around it.
        while let Some(level) = self.levels.last() {
            let cx = Context {
                config: &self.config,
                compositor: self.compositor.as_ref(),
            };
            let rows = self.providers.get_mut(level.provider).and_then(|provider| {
                providers::rank_children(
                    level.provider,
                    provider.as_mut(),
                    &level.key,
                    &self.query,
                    &self.usage,
                    &cx,
                )
            });
            if let Some(rows) = rows {
                self.rows = rows;
                self.selected = self.selected.min(self.rows.len().saturating_sub(1));
                self.keep_selection_visible();
                self.sync_preview();
                return;
            }
            if let Some(level) = self.levels.pop() {
                self.restore(level);
            }
        }
        let cx = Context {
            config: &self.config,
            compositor: self.compositor.as_ref(),
        };
        self.rows = if let Some(index) = self.mode {
            self.providers
                .get_mut(index)
                .map_or_else(Vec::new, |provider| {
                    providers::rank_mode(index, provider.as_mut(), &self.query, &self.usage, &cx)
                })
        } else {
            results::rank(
                &self.query,
                &self.index,
                &self.windows,
                &self.history,
                &self.usage,
                &mut self.providers,
                &cx,
            )
        };
        if let Some(at) = self
            .reselect
            .take()
            .and_then(|id| self.rows.iter().position(|row| row.id == id))
        {
            self.selected = at;
        }
        self.selected = self.selected.min(self.rows.len().saturating_sub(1));
        self.keep_selection_visible();
        self.sync_preview();
    }

    /// Back to the subject tile, with the list as the current mode wants it.
    fn reset_tiles(&mut self) {
        self.levels.clear();
        self.set_pane(Pane::Subject);
        self.list_open = self.list_pinned();
    }

    fn set_pane(&mut self, pane: Pane) {
        self.pane = pane;
        self.aim = None;
        self.action_query.clear();
        self.action_selected = 0;
        self.just_emptied = false;
    }

    /// Inside a mode you pick by looking, so its list always shows.
    fn list_pinned(&self) -> bool {
        self.mode.is_some() || !self.levels.is_empty()
    }

    /// The selected row's actions that match what was typed into the action tile, best first.
    fn actions(&self) -> Vec<&Action> {
        let Some(row) = self.rows.get(self.selected) else {
            return Vec::new();
        };
        let query = self.action_query.trim();
        if query.is_empty() {
            return row.actions.iter().collect();
        }
        let mut matcher = Matcher::new(query);
        let mut matched: Vec<(u32, &Action)> = row
            .actions
            .iter()
            .filter_map(|action| Some((matcher.score(action.label)?.score, action)))
            .collect();
        matched.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
        matched.into_iter().map(|(_, action)| action).collect()
    }

    fn keep_selection_visible(&mut self) {
        if self.layout() == Layout::Grid {
            let metrics = grid_metrics(self.config.width, self.config.max_results);
            let selected_row = self.selected / metrics.columns;
            if selected_row < self.scroll {
                self.scroll = selected_row;
            } else if selected_row >= self.scroll + metrics.visible_rows {
                self.scroll = selected_row + 1 - metrics.visible_rows;
            }
        } else {
            let visible = self.config.max_results.max(1);
            if self.selected < self.scroll {
                self.scroll = self.selected;
            } else if self.selected >= self.scroll + visible {
                self.scroll = self.selected + 1 - visible;
            }
        }
    }

    fn layout(&self) -> Layout {
        if !self.levels.is_empty() {
            return Layout::List;
        }
        self.mode
            .and_then(|index| self.providers.get(index))
            .and_then(|provider| provider.mode())
            .map_or(Layout::List, |mode| mode.layout)
    }

    /// The animations the grid cells in view want to play.
    fn visible_previews(&self) -> HashSet<PreviewKey> {
        if self.window.is_none() || self.layout() != Layout::Grid {
            return HashSet::new();
        }
        let metrics = grid_metrics(self.config.width, self.config.max_results);
        self.rows
            .iter()
            .skip(self.scroll * metrics.columns)
            .take(metrics.visible_rows * metrics.columns)
            .filter_map(|row| {
                let Target::Provider { key, .. } = &row.target else {
                    return None;
                };
                let path = row.preview.clone().filter(|path| path.is_absolute())?;
                Some((key.clone(), path))
            })
            .collect()
    }

    fn clear_preview(&mut self) {
        if !self.previews.is_empty() || !self.preview_loading.is_empty() {
            self.preview_generation = self.preview_generation.wrapping_add(1);
        }
        self.previews.clear();
        self.preview_loading.clear();
    }

    /// Decodes the animations that came into view and drops the ones that left it.
    fn sync_preview(&mut self) {
        let wanted = self.visible_previews();
        if wanted.is_empty() {
            self.clear_preview();
            return;
        }
        self.previews.retain(|key, _| wanted.contains(key));
        self.preview_loading.retain(|key| wanted.contains(key));
        let max_edge = (grid_metrics(self.config.width, self.config.max_results).cell_size * 2.0)
            .round()
            .max(1.0) as u32;
        let generation = self.preview_generation;
        for (key, path) in wanted {
            let id = (key, path);
            if self.previews.contains_key(&id) || !self.preview_loading.insert(id.clone()) {
                continue;
            }
            let (key, path) = id;
            let notify = self.preview_notify.clone();
            std::thread::spawn(move || {
                if let Ok(decoded) = decode_preview(&path, max_edge) {
                    notify.send(PreviewReady {
                        key,
                        path,
                        generation,
                        frames: decoded.frames,
                        delays: decoded.delays,
                        minimum_delay: decoded.minimum_delay,
                    });
                }
            });
        }
    }

    fn animating(&self) -> bool {
        self.config.animations
            && (self.now < self.shown_at + FADE_IN.max(OPEN_SETTLE)
                || self.now < self.subject_fade.1 + TILE_FADE
                || self.now < self.list_fade.1 + LIST_FADE
                || self
                    .slide
                    .is_some_and(|(_, start)| self.now < start + SELECTION_SLIDE)
                || self.query_progress() != (if self.query_reveal.0 { 1.0 } else { 0.0 }))
    }

    fn query_visible(&self) -> bool {
        query_is_visible(
            &self.query,
            &self.action_query,
            self.aim.as_ref().map(|aim| aim.query.as_str()),
            self.mode.is_some(),
            !self.levels.is_empty(),
        )
    }

    fn subject_id(&self) -> Option<String> {
        self.rows.get(self.selected).map(|row| row.id.clone())
    }

    /// Starts the subject tile fading when the result in it changes, and the list fading
    /// in when it opens.
    fn sync_motion(&mut self) {
        if self.list_open != self.list_fade.0 {
            self.now = Instant::now();
            self.list_fade = (self.list_open, self.now);
        }
        let subject = self.subject_id();
        if subject != self.subject_fade.0 {
            self.now = Instant::now();
            self.subject_fade = (subject, self.now);
        }
    }

    fn progress_since(&self, start: Instant, duration: Duration) -> f32 {
        if !self.config.animations {
            return 1.0;
        }
        ease_out(self.now.saturating_duration_since(start).as_secs_f32() / duration.as_secs_f32())
    }

    fn open_scale(&self) -> f32 {
        OPEN_SCALE + (1.0 - OPEN_SCALE) * self.progress_since(self.shown_at, OPEN_SETTLE)
    }

    fn subject_alpha(&self) -> f32 {
        TILE_FADE_FROM
            + (1.0 - TILE_FADE_FROM) * self.progress_since(self.subject_fade.1, TILE_FADE)
    }

    fn sync_query_reveal(&mut self) {
        let visible = self.query_visible();
        if visible == self.query_reveal.0 {
            return;
        }
        self.now = Instant::now();
        let from = self.query_progress();
        self.query_reveal = (visible, self.now);
        self.query_reveal_from = from;
    }

    fn snap_query_reveal(&mut self) {
        let visible = self.query_visible();
        self.query_reveal = (visible, self.now);
        self.query_reveal_from = if visible { 1.0 } else { 0.0 };
    }

    fn query_progress(&self) -> f32 {
        query_progress_value(
            self.query_reveal.0,
            self.query_reveal_from,
            self.query_reveal.1,
            self.now,
            self.config.animations,
        )
    }

    fn query_slot_height(&self) -> f32 {
        (QUERY_HEIGHT + QUERY_GAP) * self.query_progress()
    }

    /// Progress of the fade-in, 0 to 1.
    fn fade(&self) -> f32 {
        if !self.config.animations {
            return 1.0;
        }
        ease_out(self.now.duration_since(self.shown_at).as_secs_f32() / FADE_IN.as_secs_f32())
    }

    /// Current y offset of the selection highlight within the list.
    fn highlight_y(&self) -> f32 {
        let target = self.selected.saturating_sub(self.scroll) as f32 * ROW_HEIGHT;
        match self.slide {
            Some((from, start)) => {
                let t = ease_out(
                    self.now.duration_since(start).as_secs_f32() / SELECTION_SLIDE.as_secs_f32(),
                );
                from + (target - from) * t
            }
            None => target,
        }
    }

    /// The surface keeps one size for its whole life so typing never waits on a
    /// compositor resize; the panel inside it shrinks to its content.
    fn surface_size(&self) -> (u32, u32) {
        let rows = self.config.max_results.max(1) as f32;
        let card = QUERY_HEIGHT + QUERY_GAP + TILE_HEIGHT + 2.0 * CARD_PADDING + HINTS_HEIGHT + 2.0;
        let list = 2.0 * LIST_PADDING + rows * ROW_HEIGHT + 2.0;
        (
            (self.config.width + 2.0 * SHADOW_MARGIN) as u32,
            (card + LIST_GAP + list + 2.0 * SHADOW_MARGIN) as u32,
        )
    }

    fn card_size(&self) -> (f32, f32) {
        let hints = if self.config.key_hints {
            HINTS_HEIGHT
        } else {
            0.0
        };
        // The target tile only shows for an action that takes one.
        let takes_target = self
            .actions()
            .get(self.action_selected)
            .is_some_and(|action| action.target.is_some());
        let tiles = if takes_target { 3.0 } else { 2.0 };
        (
            // Never wider than the surface leaves room for.
            (tiles * TILE_WIDTH + (tiles - 1.0) * TILE_GAP + 2.0 * CARD_PADDING)
                .min(self.config.width),
            self.query_slot_height() + TILE_HEIGHT + hints + 2.0 * CARD_PADDING,
        )
    }

    /// Height of the list panel, which follows what it lists.
    fn list_height(&self) -> f32 {
        let visible = self.config.max_results.max(1);
        let content = if self.pane == Pane::Target {
            match self.choices().len() {
                0 => EMPTY_HEIGHT,
                count => count.min(visible) as f32 * ROW_HEIGHT,
            }
        } else if self.pane == Pane::Action {
            match self.actions().len() {
                0 => EMPTY_HEIGHT,
                count => count.min(visible) as f32 * ROW_HEIGHT,
            }
        } else if self.rows.is_empty() {
            EMPTY_HEIGHT
        } else if self.layout() == Layout::Grid {
            let metrics = grid_metrics(self.config.width, self.config.max_results);
            let rows = self
                .rows
                .len()
                .div_ceil(metrics.columns)
                .saturating_sub(self.scroll)
                .clamp(1, metrics.visible_rows) as f32;
            rows * metrics.cell_size + (rows - 1.0) * GRID_GAP
        } else {
            self.rows.len().min(visible) as f32 * ROW_HEIGHT
        };
        content + 2.0 * LIST_PADDING
    }

    /// The area behind the panels, for compositors that blur on request.
    fn blur_option(&self) -> BlurOption {
        if !self.config.blur {
            return BlurOption::None;
        }
        let (width, height) = self.card_size();
        let surface_width = self.config.width + 2.0 * SHADOW_MARGIN;
        let mut regions =
            rounded_regions((surface_width - width) / 2.0, SHADOW_MARGIN, width, height);
        if self.list_open {
            regions.extend(rounded_regions(
                SHADOW_MARGIN,
                SHADOW_MARGIN + height + LIST_GAP,
                self.config.width,
                self.list_height(),
            ));
        }
        BlurOption::Region(regions)
    }

    fn view(&self, window: window::Id) -> Element<'_, Message> {
        if let Some((id, selector)) = &self.selector
            && *id == window
        {
            return selector.view(self.palette).map(Message::Selector);
        }
        let fade = self.fade();
        let p = self.palette.faded(fade);
        let layout = self.layout();
        let selected = self.rows.get(self.selected);
        let actions = self.actions();
        let action = actions.get(self.action_selected).copied();

        let subject_alpha = self.subject_alpha();
        let subject: Element<'_, Message> = match selected {
            Some(row) => column![
                self.tile_icon(row, p, fade * subject_alpha),
                container(
                    rich_text(title_spans(
                        &row.title,
                        &row.highlight,
                        with_opacity(p.accent_text, subject_alpha),
                    ))
                    .on_link_click(|never: std::convert::Infallible| match never {})
                    .size(15)
                    .font(INTER_MEDIUM)
                    .color(with_opacity(p.text, subject_alpha))
                    .wrapping(Wrapping::None),
                )
                .max_width(TILE_WIDTH - 2.0 * CARD_PADDING)
                .clip(true),
                // Also where a provider asks for confirmation.
                container(
                    text(&row.detail)
                        .size(12)
                        .color(with_opacity(p.secondary(), subject_alpha))
                        .wrapping(Wrapping::None),
                )
                .max_width(TILE_WIDTH - 2.0 * CARD_PADDING)
                .clip(true),
            ]
            .spacing(6)
            .align_x(Alignment::Center)
            .into(),
            None if self.query.trim().is_empty() => svg(self.search_icon.clone())
                .width(TILE_ICON * 0.6)
                .height(TILE_ICON * 0.6)
                .opacity(fade)
                .style(move |_, _| svg::Style {
                    color: Some(mix(p.panel, p.text, 0.35)),
                })
                .into(),
            None => text("No results").size(14).color(p.dim(0.45)).into(),
        };
        let verb: Element<'_, Message> = match (selected, action) {
            (Some(_), Some(action)) => column![
                svg(self.glyphs.action(action.label))
                    .width(ACTION_ICON)
                    .height(ACTION_ICON)
                    .opacity(fade)
                    .style(move |_, _| svg::Style {
                        color: Some(mix(p.panel, p.text, 0.6)),
                    }),
                text(action.label).size(17).font(INTER_SEMIBOLD).center(),
            ]
            .spacing(10)
            .align_x(Alignment::Center)
            .into(),
            (Some(_), None) => text("No actions").size(14).color(p.dim(0.45)).into(),
            (None, _) => Space::new().into(),
        };
        let mut tile_row = row![
            self.tile(Pane::Subject, subject, p),
            self.tile(Pane::Action, verb, p),
        ]
        .spacing(TILE_GAP);
        let choices = self.choices();
        if let Some(kind) = selected.and(action).and_then(|action| action.target) {
            let picked = self
                .aim
                .as_ref()
                .map(|aim| choices.get(aim.selected).copied());
            let target: Element<'_, Message> = match picked {
                Some(Some(choice)) => column![
                    text(&choice.title)
                        .size(16)
                        .font(INTER_SEMIBOLD)
                        .wrapping(Wrapping::None),
                    text(&choice.detail)
                        .size(12)
                        .color(p.dim(0.45))
                        .wrapping(Wrapping::None),
                ]
                .spacing(6)
                .align_x(Alignment::Center)
                .into(),
                Some(None) => text("No matches").size(14).color(p.dim(0.45)).into(),
                // Not picked yet: the tile says what goes in it.
                None => text(kind).size(14).color(p.dim(0.35)).into(),
            };
            tile_row = tile_row.push(self.tile(Pane::Target, target, p));
        }
        let query_progress = self.query_progress();
        let query_slot = Element::new(ClippedSlot {
            content: self.query_line(self.palette, fade * query_progress),
            height: self.query_slot_height() + QUERY_FOCUS_SHIM,
            offset_y: -QUERY_HEIGHT * (1.0 - query_progress),
        });
        let mut tiles = column![query_slot, tile_row].spacing(iced::Pixels(-QUERY_FOCUS_SHIM));
        if self.config.key_hints {
            let mut hints = row![].spacing(16).align_y(Alignment::Center);
            if self.pane == Pane::Subject {
                for (shortcut, label) in selected
                    .into_iter()
                    .flat_map(|row| &row.actions)
                    .filter_map(|action| Some((action.shortcut?, action.label)))
                {
                    hints = hints.push(self.hint(shortcut.label(), label, p));
                }
                hints = hints.push(self.hint("Tab", "Actions", p));
                if self.can_step_in() {
                    hints = hints.push(self.hint("→", "Step in", p));
                }
                if !self.levels.is_empty() {
                    hints = hints.push(self.hint("←", "Back", p));
                }
            }
            if !self.list_open {
                hints = hints.push(self.hint("↓", "List", p));
            }
            if let Some(action) = action {
                hints = hints.push(self.hint("↵", action.label, p));
            }
            tiles = tiles.push(
                container(hints)
                    .height(HINTS_HEIGHT + QUERY_FOCUS_SHIM)
                    .align_y(Alignment::End)
                    .center_x(Length::Fill),
            );
        }
        let (card_width, card_height) = self.card_size();
        let mut content = column![
            container(
                container(tiles)
                    .padding(CARD_PADDING)
                    .width(card_width)
                    .height(card_height)
                    .clip(true)
                    .style(move |_| panel_style(p)),
            )
            .style(move |_| panel_shadow(p))
        ]
        .spacing(LIST_GAP)
        .align_x(Alignment::Center);

        if self.list_open {
            let fade = fade * self.progress_since(self.list_fade.1, LIST_FADE);
            let p = self.palette.faded(fade);
            let list: Element<'_, Message> = if self.pane == Pane::Target {
                self.choice_list(&choices, p)
            } else if self.pane == Pane::Action {
                self.action_list(&actions, p)
            } else {
                self.results_view(layout, p, fade)
            };
            content = content.push(
                container(
                    container(list)
                        .padding(LIST_PADDING)
                        .width(self.config.width)
                        .height(self.list_height())
                        .clip(true)
                        .style(move |_| panel_style(p)),
                )
                .style(move |_| panel_shadow(p)),
            );
        }

        Element::new(Scaled {
            content: container(content)
                .padding(Padding::new(SHADOW_MARGIN).top(SHADOW_MARGIN + FADE_RISE * (1.0 - fade)))
                .center_x(Length::Fill)
                .height(Length::Fill)
                .into(),
            scale: self.open_scale(),
        })
    }

    /// What the focused tile is filtered by, large, above the tiles.
    fn query_line(&self, p: Palette, alpha: f32) -> Element<'_, Message> {
        let typed = match self.pane {
            Pane::Subject => self.query.as_str(),
            Pane::Action => self.action_query.as_str(),
            Pane::Target => self.aim.as_ref().map_or("", |aim| aim.query.as_str()),
        };
        let placeholder = match self.pane {
            Pane::Subject => match self.levels.last() {
                Some(level) => std::borrow::Cow::Borrowed(level.title.as_str()),
                None => self
                    .mode
                    .and_then(|index| self.providers.get(index))
                    .and_then(|provider| provider.mode())
                    .map_or(std::borrow::Cow::Borrowed("Search"), |mode| {
                        mode.placeholder.unwrap_or(mode.label)
                    }),
            },
            Pane::Action => std::borrow::Cow::Borrowed("Search actions"),
            Pane::Target => std::borrow::Cow::Borrowed(
                self.actions()
                    .get(self.action_selected)
                    .and_then(|action| action.target)
                    .unwrap_or("Search"),
            ),
        };
        let input = text_input(&placeholder, typed)
            .id(INPUT_ID)
            .on_input(Message::Query)
            .size(QUERY_SIZE)
            .padding(0)
            .style(move |_, _| text_input::Style {
                background: Background::Color(Color::TRANSPARENT),
                border: Border::default(),
                icon: with_opacity(p.text, alpha),
                placeholder: with_opacity(p.tertiary(), alpha),
                value: with_opacity(p.text, alpha),
                selection: Color {
                    a: 0.35 * alpha,
                    ..p.accent
                },
            });
        container(
            row![
                // A click on the glyph would otherwise take focus from the field.
                mouse_area(svg(self.search_icon.clone()).width(20).height(20).style(
                    move |_, _| svg::Style {
                        color: Some(with_opacity(mix(p.panel, p.text, 0.45), alpha)),
                    }
                ),)
                .on_press(Message::Pane(self.pane)),
                caret::watch(input, typed, &self.caret),
            ]
            .spacing(10)
            .align_y(Alignment::Center),
        )
        .height(QUERY_HEIGHT)
        .padding(Padding::from([0, 6]))
        .align_y(Alignment::Center)
        .into()
    }

    /// One tile: lifted off the panel by a faint fill, tinted with the accent when focused.
    fn tile<'a>(
        &'a self,
        pane: Pane,
        body: Element<'a, Message>,
        p: Palette,
    ) -> Element<'a, Message> {
        let focused = self.pane == pane;
        mouse_area(
            container(body)
                .center_x(Length::Fill)
                .center_y(Length::Fill)
                // Narrower when the card cannot fit every tile at full width.
                .width(Length::Fill)
                .max_width(TILE_WIDTH)
                .height(TILE_HEIGHT)
                .padding(CARD_PADDING)
                .style(move |_| container::Style {
                    background: Some(Background::Color(if focused { p.selected } else { p.tile })),
                    border: border::rounded(TILE_RADIUS),
                    ..Default::default()
                }),
        )
        .on_press(Message::Pane(pane))
        .into()
    }

    fn tile_icon<'a>(&'a self, row: &'a Row, p: Palette, fade: f32) -> Element<'a, Message> {
        match &row.icon {
            Icon::Image(handle) => image(handle.clone())
                .width(TILE_ICON)
                .height(TILE_ICON)
                .opacity(fade)
                .into(),
            Icon::Symbol(handle) => svg(handle.clone())
                .width(TILE_ICON)
                .height(TILE_ICON)
                .opacity(fade)
                .style(move |_, _| svg::Style {
                    color: Some(mix(p.panel, p.text, 0.6)),
                })
                .into(),
            Icon::None if self.dmenu.is_pending() => {
                Space::new().width(TILE_ICON).height(TILE_ICON).into()
            }
            Icon::None => container(
                svg(self.glyphs.generic.clone())
                    .width(TILE_ICON * 0.75)
                    .height(TILE_ICON * 0.75)
                    .opacity(fade)
                    .style(move |_, _| svg::Style {
                        color: Some(mix(p.panel, p.text, 0.45)),
                    }),
            )
            .center(TILE_ICON)
            .into(),
        }
    }

    fn action_list<'a>(&'a self, actions: &[&'a Action], p: Palette) -> Element<'a, Message> {
        if actions.is_empty() {
            return container(text("No actions").size(14).color(p.dim(0.45)))
                .padding(Padding::from([12, 12]))
                .into();
        }
        let visible = self.config.max_results.max(1);
        column(
            actions
                .iter()
                .enumerate()
                .skip((self.action_selected + 1).saturating_sub(visible))
                .take(visible)
                .map(|(i, action)| {
                    let selected = i == self.action_selected;
                    let mut content = row![text(action.label).size(15).width(Length::Fill),]
                        .align_y(Alignment::Center);
                    if let Some(shortcut) = action.shortcut {
                        content = content.push(text(shortcut.label()).size(12).color(p.tertiary()));
                    }
                    mouse_area(
                        container(content)
                            .height(ROW_HEIGHT)
                            .width(Length::Fill)
                            .padding(Padding::from([0, 10]))
                            .align_y(Alignment::Center)
                            .style(move |_| container::Style {
                                background: selected.then_some(Background::Color(p.selected)),
                                border: border::rounded(ROW_RADIUS),
                                ..Default::default()
                            }),
                    )
                    .on_press(Message::SelectAction(i))
                    .into()
                }),
        )
        .into()
    }

    fn choice_list<'a>(&'a self, choices: &[&'a Choice], p: Palette) -> Element<'a, Message> {
        if choices.is_empty() {
            return container(text("No matches").size(14).color(p.dim(0.45)))
                .padding(Padding::from([12, 12]))
                .into();
        }
        let selected = self.aim.as_ref().map_or(0, |aim| aim.selected);
        let visible = self.config.max_results.max(1);
        column(
            choices
                .iter()
                .enumerate()
                .skip((selected + 1).saturating_sub(visible))
                .take(visible)
                .map(|(i, choice)| {
                    let selected = i == selected;
                    mouse_area(
                        container(
                            row![
                                text(&choice.title).size(15).width(Length::Fill),
                                text(&choice.detail).size(12).color(p.tertiary()),
                            ]
                            .align_y(Alignment::Center),
                        )
                        .height(ROW_HEIGHT)
                        .width(Length::Fill)
                        .padding(Padding::from([0, 10]))
                        .align_y(Alignment::Center)
                        .style(move |_| container::Style {
                            background: selected.then_some(Background::Color(p.selected)),
                            border: border::rounded(ROW_RADIUS),
                            ..Default::default()
                        }),
                    )
                    .on_press(Message::SelectChoice(i))
                    .into()
                }),
        )
        .into()
    }

    fn results_view(&self, layout: Layout, p: Palette, fade: f32) -> Element<'_, Message> {
        let results: Element<'_, Message> = if self.rows.is_empty() {
            let label = if self.query.trim().is_empty() && self.mode.is_none() {
                "No applications found"
            } else {
                "No results"
            };
            container(text(label).size(14).color(p.dim(0.45)))
                .padding(Padding::from([12, 12]))
                .into()
        } else if layout == Layout::Grid {
            self.grid_view(
                grid_metrics(self.config.width, self.config.max_results),
                p,
                fade,
            )
        } else {
            let visible = self.config.max_results.max(1);
            let highlight = container(
                container(Space::new())
                    .width(Length::Fill)
                    .height(ROW_HEIGHT)
                    .style(move |_| container::Style {
                        background: Some(Background::Color(p.selected)),
                        border: border::rounded(ROW_RADIUS),
                        ..Default::default()
                    }),
            )
            .padding(Padding::ZERO.top(self.highlight_y()))
            // The first layer of a stack decides its size.
            .height(self.rows.len().min(visible) as f32 * ROW_HEIGHT);
            stack![
                highlight,
                column(
                    self.rows
                        .iter()
                        .enumerate()
                        .skip(self.scroll)
                        .take(visible)
                        .map(|(i, row)| self.row(i, row, p, fade)),
                )
            ]
            .into()
        };

        results
    }

    fn grid_view<'a>(
        &'a self,
        metrics: GridMetrics,
        p: Palette,
        fade: f32,
    ) -> Element<'a, Message> {
        let rows = self
            .rows
            .chunks(metrics.columns)
            .enumerate()
            .skip(self.scroll)
            .take(metrics.visible_rows)
            .map(|(row_index, items)| {
                let cells = items.iter().enumerate().map(|(column_index, item)| {
                    let index = row_index * metrics.columns + column_index;
                    self.grid_cell(index, item, p, fade, metrics.cell_size)
                });
                row(cells).spacing(GRID_GAP).into()
            });
        column(rows).spacing(GRID_GAP).into()
    }

    fn grid_cell<'a>(
        &'a self,
        i: usize,
        row: &'a Row,
        p: Palette,
        fade: f32,
        cell_size: f32,
    ) -> Element<'a, Message> {
        let selected = i == self.selected;
        let preview = match (&row.target, &row.preview) {
            (Target::Provider { key, .. }, Some(path)) => self
                .previews
                .get(&(key.clone(), path.clone()))
                .and_then(|preview| {
                    let frame = frame_at_elapsed(
                        self.now.saturating_duration_since(preview.started_at),
                        &preview.delays,
                    );
                    preview.frames.get(frame).cloned()
                }),
            _ => None,
        };
        // An image fills its cell and is rounded and anti-aliased itself; a hairline frame on
        // its edge would only let stray image pixels show beside it.
        let pictured = preview.is_some() || matches!(row.icon, Icon::Image(_));
        let icon: Element<'_, Message> = if let Some(handle) = preview {
            image(handle)
                .width(cell_size)
                .height(cell_size)
                .content_fit(iced::ContentFit::Cover)
                .border_radius(ROW_RADIUS)
                .opacity(fade)
                .into()
        } else {
            match &row.icon {
                Icon::Image(handle) => image(handle.clone())
                    .width(cell_size)
                    .height(cell_size)
                    .content_fit(iced::ContentFit::Cover)
                    .border_radius(ROW_RADIUS)
                    .opacity(fade)
                    .into(),
                Icon::Symbol(handle) => container(
                    svg(handle.clone())
                        .width(48)
                        .height(48)
                        .opacity(fade)
                        .style(move |_, _| svg::Style {
                            color: Some(mix(p.panel, p.text, 0.6)),
                        }),
                )
                .center(cell_size)
                .into(),
                Icon::None => Space::new().width(cell_size).height(cell_size).into(),
            }
        };

        // The frame is its own layer: a container draws its border under its content, so the
        // image would cover it.
        let frame = container(Space::new())
            .width(cell_size)
            .height(cell_size)
            .style(move |_| container::Style {
                border: border::rounded(ROW_RADIUS)
                    .color(if selected { p.accent } else { p.border })
                    .width(match (selected, pictured) {
                        (true, _) => 3.0,
                        (false, true) => 0.0,
                        (false, false) => 1.0,
                    }),
                ..Default::default()
            });
        mouse_area(stack![
            container(icon)
                .width(cell_size)
                .height(cell_size)
                .clip(true)
                .style(move |_| container::Style {
                    background: Some(Background::Color(p.panel)),
                    border: border::rounded(ROW_RADIUS),
                    ..Default::default()
                }),
            frame,
        ])
        .on_press(Message::Select(i))
        .into()
    }

    fn row<'a>(&'a self, i: usize, row: &'a Row, p: Palette, fade: f32) -> Element<'a, Message> {
        let selected = i == self.selected;

        let icon: Element<'_, Message> = match &row.icon {
            Icon::Image(handle) => image(handle.clone())
                .width(ROW_ICON)
                .height(ROW_ICON)
                .opacity(fade)
                .into(),
            Icon::Symbol(handle) => container(
                svg(handle.clone())
                    .width(22)
                    .height(22)
                    .opacity(fade)
                    .style(move |_, _| svg::Style {
                        color: Some(mix(p.panel, p.text, 0.6)),
                    }),
            )
            .center(ROW_ICON)
            .into(),
            Icon::None if self.dmenu.is_pending() => {
                Space::new().width(ROW_ICON).height(ROW_ICON).into()
            }
            Icon::None => container(
                svg(self.glyphs.generic.clone())
                    .width(22)
                    .height(22)
                    .opacity(fade)
                    .style(move |_, _| svg::Style {
                        color: Some(mix(p.panel, p.text, 0.4)),
                    }),
            )
            .center(ROW_ICON)
            .into(),
        };

        let title = rich_text(title_spans(&row.title, &row.highlight, p.accent_text))
            .on_link_click(|never: std::convert::Infallible| match never {})
            .size(15)
            .line_height(LineHeight::Absolute(20.0.into()))
            .wrapping(Wrapping::None);
        let detail = text(&row.detail)
            .size(13)
            .line_height(LineHeight::Absolute(20.0.into()))
            .color(p.secondary())
            .wrapping(Wrapping::None);
        // A run of rows of one kind is labelled once, on its first visible row.
        let repeats = i > self.scroll && self.rows[i - 1].kind == row.kind;
        let kind = text(if repeats { "" } else { row.kind })
            .size(12)
            .color(if selected {
                p.secondary()
            } else {
                p.tertiary()
            });

        let mut content = row![
            icon,
            // Long titles are clipped rather than squeezing the detail out entirely.
            container(title)
                .max_width(self.config.width * 0.6)
                .clip(true),
            container(detail).width(Length::Fill).clip(true),
            kind,
        ]
        .spacing(12)
        .align_y(Alignment::Center);
        if row.enter {
            content =
                content.push(
                    text("›")
                        .size(16)
                        .color(p.dim(if selected { 0.8 } else { 0.4 })),
                );
        }

        mouse_area(
            container(content)
                .height(ROW_HEIGHT)
                .width(Length::Fill)
                .padding(Padding::from([0, 10]))
                .align_y(Alignment::Center),
        )
        .on_press(Message::Select(i))
        .into()
    }

    fn hint<'a>(&self, key: &'a str, label: &'a str, p: Palette) -> Element<'a, Message> {
        row![
            container(text(key).size(11).color(p.secondary()))
                .padding(Padding::from([1, 6]))
                .style(move |_| container::Style {
                    background: Some(Background::Color(p.tile)),
                    border: border::rounded(5),
                    ..Default::default()
                }),
            text(label).size(11).color(p.tertiary()),
        ]
        .spacing(5)
        .align_y(Alignment::Center)
        .into()
    }
}

#[derive(Clone, Copy)]
enum GridDirection {
    Up,
    Down,
    Left,
    Right,
}

struct DecodedFrames {
    frames: Vec<image::Handle>,
    delays: Vec<Duration>,
    minimum_delay: Duration,
}

fn grid_move(index: usize, count: usize, columns: usize, direction: GridDirection) -> usize {
    if count == 0 {
        return 0;
    }
    let columns = columns.max(1);
    let index = index.min(count - 1);
    let row = index / columns;
    let column = index % columns;
    let rows = count.div_ceil(columns);
    match direction {
        GridDirection::Left => index.saturating_sub(1),
        GridDirection::Right => (index + 1).min(count - 1),
        GridDirection::Up if row > 0 => {
            let start = (row - 1) * columns;
            let end = (start + columns).min(count);
            start + column.min(end - start - 1)
        }
        GridDirection::Down if row + 1 < rows => {
            let start = (row + 1) * columns;
            let end = (start + columns).min(count);
            start + column.min(end - start - 1)
        }
        _ => index,
    }
}

fn frame_at_elapsed(elapsed: Duration, delays: &[Duration]) -> usize {
    let total = delays.iter().map(Duration::as_nanos).sum::<u128>();
    if total == 0 {
        return 0;
    }
    let mut elapsed = elapsed.as_nanos() % total;
    for (index, delay) in delays.iter().enumerate() {
        let duration = delay.as_nanos();
        if elapsed < duration {
            return index;
        }
        elapsed -= duration;
    }
    delays.len().saturating_sub(1)
}

fn decode_preview(path: &Path, max_edge: u32) -> ::image::ImageResult<DecodedFrames> {
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
        .ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "unknown preview format")
        })?;
    let reader = BufReader::new(std::fs::File::open(path)?);
    match extension.as_str() {
        "gif" => decode_animation(::image::codecs::gif::GifDecoder::new(reader)?, max_edge),
        "webp" => decode_animation(::image::codecs::webp::WebPDecoder::new(reader)?, max_edge),
        _ => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "unsupported preview format",
        )
        .into()),
    }
}

fn decode_animation<'a, D>(decoder: D, max_edge: u32) -> ::image::ImageResult<DecodedFrames>
where
    D: AnimationDecoder<'a>,
{
    let mut frames = Vec::new();
    let mut delays = Vec::new();
    let mut bytes = 0;
    for frame in decoder.into_frames().take(MAX_PREVIEW_FRAMES) {
        let frame = frame?;
        let (numerator, denominator) = frame.delay().numer_denom_ms();
        let nanos = u64::from(numerator) * 1_000_000 / u64::from(denominator.max(1));
        let delay = Duration::from_nanos(nanos);
        let delay = if delay < Duration::from_millis(20) {
            Duration::from_millis(100)
        } else {
            delay
        };
        let buffer = ::image::imageops::thumbnail(frame.buffer(), max_edge.max(1), max_edge.max(1));
        bytes += buffer.as_raw().len();
        if bytes > MAX_PREVIEW_BYTES && !frames.is_empty() {
            break;
        }
        frames.push(image::Handle::from_rgba(
            buffer.width(),
            buffer.height(),
            buffer.into_raw(),
        ));
        delays.push(delay);
    }
    if frames.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "preview contains no frames",
        )
        .into());
    }
    let minimum_delay = delays
        .iter()
        .copied()
        .min()
        .unwrap_or(Duration::from_millis(100));
    Ok(DecodedFrames {
        frames,
        delays,
        minimum_delay,
    })
}

/// A panel's rounded rectangle as strips, since a blur region is made of whole-pixel
/// rectangles. They cannot be anti-aliased, so the shape stops one pixel inside the panel
/// and its stepped edge stays under the panel's border.
fn rounded_regions(x: f32, y: f32, width: f32, height: f32) -> Vec<BlurRegion> {
    let (x, y) = (x.round() as i32 + 1, y.round() as i32 + 1);
    let (width, height) = (width.round() as i32 - 2, height.round() as i32 - 2);
    let radius = (PANEL_RADIUS as i32 - 1)
        .min(width / 2)
        .min(height / 2)
        .max(0);
    let mut regions = Vec::with_capacity(2 * radius as usize + 1);
    for line in 0..radius {
        let rise = radius as f32 - line as f32 - 0.5;
        let inset = (radius as f32 - ((radius * radius) as f32 - rise * rise).sqrt()).ceil() as i32;
        for y in [y + line, y + height - 1 - line] {
            regions.push(BlurRegion {
                x: x + inset,
                y,
                width: width - 2 * inset,
                height: 1,
            });
        }
    }
    regions.push(BlurRegion {
        x,
        y: y + radius,
        width,
        height: height - 2 * radius,
    });
    regions
}

/// A panel: lit slightly from above, edged with a faint rim, and seated by a tight shadow
/// under the wide one from [`panel_shadow`].
fn panel_style(p: Palette) -> container::Style {
    let top = Color {
        a: p.panel.a,
        ..mix(p.panel, Color::WHITE, 0.05)
    };
    container::Style {
        background: Some(Background::Gradient(
            gradient::Linear::new(Radians(std::f32::consts::PI))
                .add_stop(0.0, top)
                .add_stop(0.35, p.panel)
                .into(),
        )),
        border: border::rounded(PANEL_RADIUS).color(p.border).width(p.rim),
        shadow: Shadow {
            color: p.shadow_near,
            offset: Vector::new(0.0, 1.0),
            blur_radius: 4.0,
        },
        text_color: Some(p.text),
        ..Default::default()
    }
}

/// The wide, soft shadow of a panel, drawn by a container around it since a container
/// carries only one shadow.
fn panel_shadow(p: Palette) -> container::Style {
    container::Style {
        border: border::rounded(PANEL_RADIUS),
        shadow: Shadow {
            color: p.shadow,
            offset: Vector::new(0.0, 16.0),
            blur_radius: 40.0,
        },
        ..Default::default()
    }
}

fn mix(a: Color, b: Color, t: f32) -> Color {
    Color::from_rgb(
        a.r + (b.r - a.r) * t,
        a.g + (b.g - a.g) * t,
        a.b + (b.b - a.b) * t,
    )
}

fn ease_out(t: f32) -> f32 {
    1.0 - (1.0 - t.clamp(0.0, 1.0)).powi(3)
}

fn with_opacity(mut color: Color, opacity: f32) -> Color {
    color.a *= opacity;
    color
}

struct ClippedSlot<'a, Message> {
    content: Element<'a, Message>,
    height: f32,
    offset_y: f32,
}

impl<'a, Message: 'a> Widget<Message, iced::Theme, iced::Renderer> for ClippedSlot<'a, Message> {
    fn size(&self) -> iced::Size<Length> {
        iced::Size::new(Length::Fill, Length::Fixed(self.height))
    }

    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(self.content.as_widget())]
    }

    fn diff(&self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_ref(&self.content));
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &iced::Renderer,
        limits: &advanced::layout::Limits,
    ) -> advanced::layout::Node {
        let child =
            self.content
                .as_widget_mut()
                .layout(&mut tree.children[0], renderer, &limits.loose());
        let child = child.move_to((0.0, self.offset_y));
        let size = limits.resolve(Length::Fill, Length::Fixed(self.height), child.size());

        advanced::layout::Node::with_children(size, vec![child])
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: advanced::Layout<'_>,
        renderer: &iced::Renderer,
        operation: &mut dyn Operation,
    ) {
        self.content.as_widget_mut().operate(
            &mut tree.children[0],
            layout.children().next().unwrap(),
            renderer,
            operation,
        );
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &iced::Event,
        layout: advanced::Layout<'_>,
        cursor: advanced::mouse::Cursor,
        renderer: &iced::Renderer,
        clipboard: &mut dyn advanced::Clipboard,
        shell: &mut advanced::Shell<'_, Message>,
        viewport: &iced::Rectangle,
    ) {
        let cursor = if cursor.is_over(layout.bounds()) {
            cursor
        } else {
            advanced::mouse::Cursor::Unavailable
        };
        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            layout.children().next().unwrap(),
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: advanced::Layout<'_>,
        cursor: advanced::mouse::Cursor,
        viewport: &iced::Rectangle,
        renderer: &iced::Renderer,
    ) -> advanced::mouse::Interaction {
        if !cursor.is_over(layout.bounds()) {
            return advanced::mouse::Interaction::None;
        }
        self.content.as_widget().mouse_interaction(
            &tree.children[0],
            layout.children().next().unwrap(),
            cursor,
            viewport,
            renderer,
        )
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut iced::Renderer,
        theme: &iced::Theme,
        style: &advanced::renderer::Style,
        layout: advanced::Layout<'_>,
        cursor: advanced::mouse::Cursor,
        viewport: &iced::Rectangle,
    ) {
        let bounds = layout.bounds();
        let Some(viewport) = bounds.intersection(viewport) else {
            return;
        };

        renderer.with_layer(viewport, |renderer| {
            self.content.as_widget().draw(
                &tree.children[0],
                renderer,
                theme,
                style,
                layout.children().next().unwrap(),
                cursor,
                &viewport,
            );
        });
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: advanced::Layout<'b>,
        renderer: &iced::Renderer,
        viewport: &iced::Rectangle,
        translation: iced::Vector,
    ) -> Option<advanced::overlay::Element<'b, Message, iced::Theme, iced::Renderer>> {
        self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            layout.children().next().unwrap(),
            renderer,
            viewport,
            translation,
        )
    }
}

/// Draws its content scaled about the middle of its top edge; everything else passes
/// straight through.
struct Scaled<'a, Message> {
    content: Element<'a, Message>,
    scale: f32,
}

impl<'a, Message: 'a> Widget<Message, iced::Theme, iced::Renderer> for Scaled<'a, Message> {
    fn tag(&self) -> advanced::widget::tree::Tag {
        self.content.as_widget().tag()
    }

    fn state(&self) -> advanced::widget::tree::State {
        self.content.as_widget().state()
    }

    fn size(&self) -> iced::Size<Length> {
        self.content.as_widget().size()
    }

    fn children(&self) -> Vec<Tree> {
        self.content.as_widget().children()
    }

    fn diff(&self, tree: &mut Tree) {
        self.content.as_widget().diff(tree);
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &iced::Renderer,
        limits: &advanced::layout::Limits,
    ) -> advanced::layout::Node {
        self.content.as_widget_mut().layout(tree, renderer, limits)
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: advanced::Layout<'_>,
        renderer: &iced::Renderer,
        operation: &mut dyn Operation,
    ) {
        self.content
            .as_widget_mut()
            .operate(tree, layout, renderer, operation);
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &iced::Event,
        layout: advanced::Layout<'_>,
        cursor: advanced::mouse::Cursor,
        renderer: &iced::Renderer,
        clipboard: &mut dyn advanced::Clipboard,
        shell: &mut advanced::Shell<'_, Message>,
        viewport: &iced::Rectangle,
    ) {
        self.content.as_widget_mut().update(
            tree, event, layout, cursor, renderer, clipboard, shell, viewport,
        );
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: advanced::Layout<'_>,
        cursor: advanced::mouse::Cursor,
        viewport: &iced::Rectangle,
        renderer: &iced::Renderer,
    ) -> advanced::mouse::Interaction {
        self.content
            .as_widget()
            .mouse_interaction(tree, layout, cursor, viewport, renderer)
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut iced::Renderer,
        theme: &iced::Theme,
        style: &advanced::renderer::Style,
        layout: advanced::Layout<'_>,
        cursor: advanced::mouse::Cursor,
        viewport: &iced::Rectangle,
    ) {
        if self.scale >= 1.0 {
            return self
                .content
                .as_widget()
                .draw(tree, renderer, theme, style, layout, cursor, viewport);
        }
        let bounds = layout.bounds();
        let anchor = Vector::new(bounds.center_x(), bounds.y + SHADOW_MARGIN);
        let transformation = iced::Transformation::translate(anchor.x, anchor.y)
            * iced::Transformation::scale(self.scale)
            * iced::Transformation::translate(-anchor.x, -anchor.y);
        renderer.with_layer(*viewport, |renderer| {
            renderer.with_transformation(transformation, |renderer| {
                self.content
                    .as_widget()
                    .draw(tree, renderer, theme, style, layout, cursor, viewport);
            });
        });
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: advanced::Layout<'b>,
        renderer: &iced::Renderer,
        viewport: &iced::Rectangle,
        translation: iced::Vector,
    ) -> Option<advanced::overlay::Element<'b, Message, iced::Theme, iced::Renderer>> {
        self.content
            .as_widget_mut()
            .overlay(tree, layout, renderer, viewport, translation)
    }
}

/// The glyphs flint draws itself: one per kind of action, and one for a result that has
/// no icon.
struct Glyphs {
    generic: svg::Handle,
    actions: [svg::Handle; 10],
}

impl Glyphs {
    fn new() -> Self {
        let load = |bytes: &'static [u8]| svg::Handle::from_memory(bytes);
        Self {
            generic: load(include_bytes!("../assets/icons/generic.svg")),
            actions: [
                load(include_bytes!("../assets/icons/action-run.svg")),
                load(include_bytes!("../assets/icons/action-open.svg")),
                load(include_bytes!("../assets/icons/action-copy.svg")),
                load(include_bytes!("../assets/icons/action-paste.svg")),
                load(include_bytes!("../assets/icons/action-remove.svg")),
                load(include_bytes!("../assets/icons/action-close.svg")),
                load(include_bytes!("../assets/icons/action-save.svg")),
                load(include_bytes!("../assets/icons/action-window.svg")),
                load(include_bytes!("../assets/icons/action-capture.svg")),
                load(include_bytes!("../assets/icons/action-swap.svg")),
            ],
        }
    }

    fn action(&self, label: &str) -> svg::Handle {
        self.actions[action_glyph(label)].clone()
    }
}

/// Which of [`Glyphs::actions`] stands for an action, going by the words of its label.
fn action_glyph(label: &str) -> usize {
    let label = label.to_lowercase();
    let has = |words: &[&str]| {
        label
            .split(|c: char| !c.is_alphanumeric())
            .any(|word| words.contains(&word))
    };
    if has(&["copy"]) {
        2
    } else if has(&["paste", "type", "place"]) {
        3
    } else if has(&["delete", "forget", "remove", "unpair"]) {
        4
    } else if has(&["close", "cancel", "disconnect", "quit", "stop"]) {
        5
    } else if has(&["save", "download"]) {
        6
    } else if has(&["screenshot", "capture"]) {
        8
    } else if has(&["swap", "toggle", "switch"]) {
        9
    } else if has(&["focus", "move", "send", "window"]) {
        7
    } else if has(&["open", "show", "search", "go", "browse"]) {
        1
    } else {
        0
    }
}

fn query_is_visible(
    query: &str,
    action_query: &str,
    aim_query: Option<&str>,
    mode: bool,
    has_levels: bool,
) -> bool {
    !query.is_empty()
        || !action_query.is_empty()
        || aim_query.is_some_and(|query| !query.is_empty())
        || mode
        || has_levels
}

fn query_progress_value(
    visible: bool,
    from: f32,
    changed_at: Instant,
    now: Instant,
    animations: bool,
) -> f32 {
    let target = if visible { 1.0 } else { 0.0 };
    if !animations {
        return target;
    }

    let progress =
        now.saturating_duration_since(changed_at).as_secs_f32() / QUERY_SLIDE.as_secs_f32();
    let from = from.clamp(0.0, 1.0);
    from + (target - from) * ease_out(progress)
}

/// Splits `title` into spans, drawing the chars at `highlight` in the accent color.
fn title_spans(
    title: &str,
    highlight: &[u32],
    accent: Color,
) -> Vec<text::Span<'static, std::convert::Infallible>> {
    let mut spans = Vec::new();
    let mut run = String::new();
    let mut run_highlighted = false;
    let mut next = highlight.iter().copied().peekable();
    for (i, c) in title.chars().enumerate() {
        let highlighted = next.next_if_eq(&(i as u32)).is_some();
        if highlighted != run_highlighted && !run.is_empty() {
            spans.push(make_span(std::mem::take(&mut run), run_highlighted, accent));
        }
        run_highlighted = highlighted;
        run.push(c);
    }
    if !run.is_empty() {
        spans.push(make_span(run, run_highlighted, accent));
    }
    spans
}

fn make_span(
    s: String,
    highlighted: bool,
    accent: Color,
) -> text::Span<'static, std::convert::Infallible> {
    if highlighted {
        span(s).color(accent).font(INTER_SEMIBOLD)
    } else {
        span(s)
    }
}

fn release_freed_memory() {
    #[cfg(target_env = "gnu")]
    std::thread::spawn(|| {
        std::thread::sleep(std::time::Duration::from_millis(500));
        // glibc keeps freed renderer memory in per-thread arenas.
        unsafe {
            libc::malloc_trim(0);
        }
    });
}

fn on_key(event: keyboard::Event) -> Option<Message> {
    use keyboard::key::Named;
    let keyboard::Event::KeyPressed {
        key,
        modifiers,
        repeat,
        ..
    } = event
    else {
        return None;
    };
    match key.as_ref() {
        keyboard::Key::Named(Named::Enter) if !repeat && modifiers.shift() => {
            Some(Message::Activate(Some(Shortcut::ShiftEnter)))
        }
        keyboard::Key::Named(Named::Enter) if !repeat => Some(Message::Activate(None)),
        keyboard::Key::Named(Named::Delete) if !repeat => {
            Some(Message::Activate(Some(Shortcut::Delete)))
        }
        keyboard::Key::Named(Named::Escape) => Some(Message::Back),
        keyboard::Key::Named(Named::Backspace) => Some(Message::LeaveMode),
        keyboard::Key::Named(Named::ArrowDown) => Some(Message::Move(Movement::Down)),
        keyboard::Key::Named(Named::ArrowUp) => Some(Message::Move(Movement::Up)),
        keyboard::Key::Named(Named::ArrowLeft) => Some(Message::Move(Movement::Left)),
        keyboard::Key::Named(Named::ArrowRight) => Some(Message::Move(Movement::Right)),
        keyboard::Key::Named(Named::Tab) => Some(Message::Step(!modifiers.shift())),
        keyboard::Key::Character("n" | "j") if modifiers.control() => {
            Some(Message::Move(Movement::Down))
        }
        keyboard::Key::Character("p" | "k") if modifiers.control() => {
            Some(Message::Move(Movement::Up))
        }
        _ => None,
    }
}

fn focused(windows: &[WindowInfo]) -> Option<u64> {
    windows.iter().find(|w| w.is_focused).map(|w| w.id)
}

/// Encodes the image off the UI thread, then copies and/or saves it.
fn deliver(shot: Arc<Shot>, copy: bool, save: bool, config: Config) {
    std::thread::spawn(move || {
        let png = match screenshot::encode_png(&shot) {
            Ok(png) => png,
            Err(e) => return eprintln!("flint: cannot encode screenshot: {e}"),
        };
        if save {
            match screenshot::save(&png, &config) {
                Ok(path) => eprintln!("flint: saved {}", path.display()),
                Err(e) => eprintln!("flint: cannot save screenshot: {e}"),
            }
        }
        if copy {
            screenshot::copy(png);
        }
    });
}

/// Commands arriving on the control socket.
fn ipc_commands() -> impl iced::futures::Stream<Item = ipc::Event> {
    let (tx, rx) = iced::futures::channel::mpsc::unbounded();
    match ipc::bind() {
        Ok(listener) => {
            std::thread::spawn(move || {
                ipc::serve(listener, |command| {
                    let _ = tx.unbounded_send(command);
                })
            });
        }
        Err(e) => {
            eprintln!("flint: cannot bind {}: {e}", ipc::socket_path().display());
            std::process::exit(1);
        }
    }
    rx
}

fn selection_after_query(current: &str, next: &str, selected: usize) -> usize {
    if current == next { selected } else { 0 }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use ::image::{Delay, Frame, Rgba, RgbaImage};

    use super::*;

    #[test]
    fn action_glyphs_go_by_the_words_of_the_label() {
        assert_eq!(action_glyph("Open"), 1);
        assert_eq!(action_glyph("Copy link"), 2);
        assert_eq!(action_glyph("Type into Window"), 3);
        assert_eq!(action_glyph("Toggle Fullscreen"), 9);
        assert_eq!(action_glyph("Send to…"), 7);
        assert_eq!(action_glyph("Run"), 0);
        // "Copy" is a word in the label, not a substring of one.
        assert_eq!(action_glyph("Photocopy"), 0);
    }

    #[test]
    fn query_visibility_tracks_queries_modes_and_levels() {
        assert!(!query_is_visible("", "", None, false, false));
        assert!(query_is_visible("f", "", None, false, false));
        assert!(query_is_visible("", "f", None, false, false));
        assert!(query_is_visible("", "", Some("f"), false, false));
        assert!(query_is_visible("", "", None, true, false));
        assert!(query_is_visible("", "", None, false, true));
    }

    #[test]
    fn query_progress_snaps_when_animations_are_disabled() {
        let now = Instant::now();

        assert_eq!(query_progress_value(true, 0.0, now, now, false), 1.0);
        assert_eq!(query_progress_value(false, 1.0, now, now, false), 0.0);
    }

    #[test]
    fn query_progress_reverses_from_its_current_value() {
        let start = Instant::now();
        let reversal = start + Duration::from_millis(40);
        let current = query_progress_value(true, 0.0, start, reversal, true);

        assert_eq!(
            query_progress_value(false, current, reversal, reversal, true),
            current
        );
        assert_eq!(
            query_progress_value(false, current, reversal, reversal + QUERY_SLIDE, true),
            0.0
        );
    }

    fn enter_event(repeat: bool) -> keyboard::Event {
        enter_event_with(repeat, keyboard::Modifiers::default())
    }

    fn enter_event_with(repeat: bool, modifiers: keyboard::Modifiers) -> keyboard::Event {
        use keyboard::key::{Code, Named, Physical};

        keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(Named::Enter),
            modified_key: keyboard::Key::Named(Named::Enter),
            physical_key: Physical::Code(Code::Enter),
            location: keyboard::Location::Standard,
            modifiers,
            text: None,
            repeat,
        }
    }

    fn delete_event(repeat: bool) -> keyboard::Event {
        use keyboard::key::{Code, Named, Physical};

        keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(Named::Delete),
            modified_key: keyboard::Key::Named(Named::Delete),
            physical_key: Physical::Code(Code::Delete),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::default(),
            text: None,
            repeat,
        }
    }

    #[test]
    fn repeated_enter_does_not_activate() {
        assert!(matches!(
            on_key(enter_event(false)),
            Some(Message::Activate(None))
        ));
        assert!(on_key(enter_event(true)).is_none());
    }

    #[test]
    fn shift_enter_activates_alt_once() {
        assert!(matches!(
            on_key(enter_event_with(false, keyboard::Modifiers::SHIFT)),
            Some(Message::Activate(Some(Shortcut::ShiftEnter)))
        ));
        assert!(on_key(enter_event_with(true, keyboard::Modifiers::SHIFT)).is_none());
    }

    #[test]
    fn delete_removes_once_per_key_press() {
        assert!(matches!(
            on_key(delete_event(false)),
            Some(Message::Activate(Some(Shortcut::Delete)))
        ));
        assert!(on_key(delete_event(true)).is_none());
    }

    #[test]
    fn unchanged_query_keeps_selection_but_changed_query_resets_it() {
        assert_eq!(selection_after_query("clipboard", "clipboard", 2), 2);
        assert_eq!(selection_after_query("clipboard", "clip", 2), 0);
    }

    #[test]
    fn grid_metrics_derive_four_default_columns_and_two_visible_rows() {
        let metrics = grid_metrics(640.0, 8);
        assert_eq!(metrics.columns, 4);
        assert_eq!(metrics.visible_rows, 2);
        assert!(metrics.cell_size > 0.0);
    }

    #[test]
    fn grid_navigation_clamps_and_preserves_columns_when_possible() {
        assert_eq!(grid_move(0, 11, 4, GridDirection::Left), 0);
        assert_eq!(grid_move(3, 11, 4, GridDirection::Right), 4);
        assert_eq!(grid_move(6, 11, 4, GridDirection::Down), 10);
        assert_eq!(grid_move(10, 11, 4, GridDirection::Up), 6);
        assert_eq!(grid_move(3, 11, 4, GridDirection::Up), 3);
        assert_eq!(grid_move(8, 11, 4, GridDirection::Down), 8);
    }

    #[test]
    fn frame_selection_uses_elapsed_time_modulo_total_duration() {
        let delays = [
            Duration::from_millis(100),
            Duration::from_millis(200),
            Duration::from_millis(300),
        ];
        assert_eq!(frame_at_elapsed(Duration::ZERO, &delays), 0);
        assert_eq!(frame_at_elapsed(Duration::from_millis(100), &delays), 1);
        assert_eq!(frame_at_elapsed(Duration::from_millis(300), &delays), 2);
        assert_eq!(frame_at_elapsed(Duration::from_millis(600), &delays), 0);
        assert_eq!(frame_at_elapsed(Duration::from_millis(650), &delays), 0);
    }

    #[test]
    fn generated_three_frame_gif_decodes_with_browser_delay_clamp() {
        let source = [10, 40, 60].into_iter().enumerate().map(|(index, delay)| {
            let color = [index as u8 * 70, 0, 255, 255];
            Frame::from_parts(
                RgbaImage::from_pixel(2, 2, Rgba(color)),
                0,
                0,
                Delay::from_saturating_duration(Duration::from_millis(delay)),
            )
        });
        let mut encoded = Cursor::new(Vec::new());
        {
            let mut encoder = ::image::codecs::gif::GifEncoder::new(&mut encoded);
            encoder.encode_frames(source).unwrap();
        }
        let decoder = ::image::codecs::gif::GifDecoder::new(BufReader::new(Cursor::new(
            encoded.into_inner(),
        )))
        .unwrap();
        let decoded = decode_animation(decoder, 8).unwrap();
        assert_eq!(decoded.frames.len(), 3);
        assert_eq!(
            decoded.delays,
            [
                Duration::from_millis(100),
                Duration::from_millis(40),
                Duration::from_millis(60),
            ]
        );
        assert_eq!(decoded.minimum_delay, Duration::from_millis(40));
    }
}
