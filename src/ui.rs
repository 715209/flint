//! The resident daemon: owns the app index and shows the launcher surface on demand.

use std::sync::Arc;
use std::time::{Duration, Instant};

use iced::widget::text::{LineHeight, Wrapping};
use iced::widget::{
    Space, column, container, image, mouse_area, operation, rich_text, row, span, stack, svg, text,
    text_input,
};
use iced::{
    Alignment, Background, Border, Color, Element, Font, Length, Padding, Shadow, Subscription,
    Task, Vector, border, font, keyboard, window,
};
use iced_layershell::reexport::{
    Anchor, KeyboardInteractivity, Layer, NewLayerShellSettings, OutputOption,
};
use iced_layershell::settings::{LayerShellSettings, StartMode};
use iced_layershell::to_layer_message;

use crate::apps::{self, AppIndex};
use crate::capture::{self, Shot};
use crate::compositor::{self, Compositor, WindowInfo};
use crate::config::Config;
use crate::history::History;
use crate::ipc;
use crate::providers::dmenu::{self, Dmenu};
use crate::providers::{self, Context, Effect, Icon, Notify, Provider};
use crate::results::{self, Row, Target};
use crate::screenshot::{self, Kind};
use crate::selector::{self, Selector};
use crate::theme::Palette;

const INPUT_ID: &str = "query";
const INPUT_HEIGHT: f32 = 54.0;
const ROW_HEIGHT: f32 = 40.0;
const LIST_PADDING: f32 = 6.0;
const FOOTER_HEIGHT: f32 = 32.0;
/// Transparent space around the panel that the shadow is drawn into.
const SHADOW_MARGIN: f32 = 32.0;
/// Distance from the top of the screen to the panel.
const TOP_OFFSET: i32 = 180;
const FADE_IN: Duration = Duration::from_millis(90);
/// The fade starts this far in, so the very first frame is already visible.
const FADE_HEAD_START: Duration = Duration::from_millis(25);
/// Distance the panel rises while fading in.
const FADE_RISE: f32 = 6.0;
const SELECTION_SLIDE: Duration = Duration::from_millis(70);
/// Time given to the compositor to take the launcher off screen before a capture.
const HIDE_SETTLE: Duration = Duration::from_millis(80);

const INTER: Font = Font::with_name("Inter");
const INTER_SEMIBOLD: Font = Font {
    weight: font::Weight::Semibold,
    ..INTER
};

pub fn run() -> Result<(), iced_layershell::Error> {
    iced_layershell::daemon(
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
    Move(isize),
    Select(usize),
    Activate,
    Remove,
    Hide,
    LeaveMode,
    WindowOpened,
    WindowClosed(window::Id),
    Frame(Instant),
    Screenshot(Kind),
    /// A capture finished: the output it came from and the image.
    Captured(Kind, Result<(String, Arc<Shot>), String>),
    Selector(selector::Event),
    SelectorKey(keyboard::Event),
    Resized(window::Id, iced::Size),
}

struct Flint {
    config: Config,
    palette: Palette,
    index: Arc<AppIndex>,
    history: History,
    compositor: Option<Arc<dyn Compositor>>,
    search_icon: svg::Handle,
    _notify: Notify,
    dmenu: Dmenu,
    providers: Vec<Box<dyn Provider>>,
    mode: Option<usize>,

    /// The launcher surface, when shown.
    window: Option<window::Id>,
    /// The region selector and its surface, while an area is being picked.
    selector: Option<(window::Id, Selector)>,
    /// Windows as of the moment the launcher was shown.
    windows: Vec<WindowInfo>,
    query: String,
    just_emptied: bool,
    rows: Vec<Row>,
    selected: usize,
    /// Index of the first visible row.
    scroll: usize,

    now: Instant,
    shown_at: Instant,
    /// Where the selection highlight slides from: its y offset and start time.
    slide: Option<(f32, Instant)>,
}

impl Flint {
    fn boot() -> (Self, Task<Message>) {
        let config = Config::load();
        let notify = Notify::new();
        let dmenu = Dmenu::default();
        let providers = providers::all(notify.clone(), dmenu.clone());
        let state = Self {
            palette: Palette::new(&config),
            index: Arc::default(),
            history: History::load(),
            compositor: compositor::detect(),
            search_icon: svg::Handle::from_memory(
                include_bytes!("../assets/icons/search.svg").as_slice(),
            ),
            _notify: notify,
            dmenu,
            providers,
            mode: None,
            window: None,
            selector: None,
            windows: Vec::new(),
            query: String::new(),
            just_emptied: false,
            rows: Vec::new(),
            selected: 0,
            scroll: 0,
            now: Instant::now(),
            shown_at: Instant::now(),
            slide: None,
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
                self.index = index;
                if self.window.is_some() {
                    self.refresh();
                }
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
            Message::LeaveMode => {
                let just_emptied = std::mem::take(&mut self.just_emptied);
                if !just_emptied
                    && self.mode.is_some()
                    && self.query.is_empty()
                    && !self.dmenu.is_pending()
                {
                    self.mode = None;
                    self.query.clear();
                    self.selected = 0;
                    self.scroll = 0;
                    self.slide = None;
                    self.refresh();
                }
                Task::none()
            }
            Message::Move(delta) => {
                if !self.rows.is_empty() {
                    let len = self.rows.len() as isize;
                    let from = self.highlight_y();
                    self.selected = (self.selected as isize + delta).rem_euclid(len) as usize;
                    self.keep_selection_visible();
                    self.now = Instant::now();
                    self.slide = self.config.animations.then_some((from, self.now));
                }
                Task::none()
            }
            Message::Select(i) => {
                self.selected = i;
                self.activate()
            }
            Message::Activate if self.selector.is_none() => self.activate(),
            Message::Activate => Task::none(),
            Message::Remove if self.selector.is_none() => {
                self.remove_selected();
                Task::none()
            }
            Message::Remove => Task::none(),
            Message::Hide => self.hide(),
            Message::WindowOpened => operation::focus(INPUT_ID),
            Message::WindowClosed(id) => {
                if self.window == Some(id) {
                    self.dmenu.cancel();
                    self.window = None;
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
            // Layer-shell actions are consumed by the runtime before reaching here.
            _ => Task::none(),
        }
    }

    fn show(&mut self, mode: Option<usize>) -> Task<Message> {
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
        self.selected = 0;
        self.scroll = 0;
        self.slide = None;
        self.now = Instant::now();
        self.shown_at = self.now - FADE_HEAD_START;
        for provider in &mut self.providers {
            provider.shown();
        }
        self.refresh();

        let (id, open) = Message::layershell_open(NewLayerShellSettings {
            size: Some(self.surface_size()),
            layer: Layer::Overlay,
            anchor: Anchor::Top,
            exclusive_zone: Some(-1),
            margin: Some((TOP_OFFSET - SHADOW_MARGIN as i32, 0, 0, 0)),
            keyboard_interactivity: KeyboardInteractivity::Exclusive,
            output_option: OutputOption::Active,
            events_transparent: false,
            namespace: Some("flint".into()),
        });
        self.window = Some(id);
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
                self.mode = mode;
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
            size: None,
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
        });
        self.selector = Some((id, Selector::new(shot)));
        open
    }

    fn activate(&mut self) -> Task<Message> {
        let Some(target) = self.rows.get(self.selected).map(|row| row.target.clone()) else {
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
        match target {
            Target::App(i) => {
                let app = &self.index.apps[i];
                match apps::launch(app, &self.config) {
                    Ok(()) => self.history.record(&app.id),
                    Err(e) => eprintln!("flint: failed to launch {}: {e}", app.id),
                }
            }
            Target::Window(id) => {
                if let Some(compositor) = &self.compositor
                    && let Err(e) = compositor.focus(id)
                {
                    eprintln!("flint: failed to focus window {id}: {e}");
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
                let effect = provider.activate(&key, &cx);
                return self.apply_effect(effect);
            }
        }
        self.hide()
    }

    fn remove_selected(&mut self) {
        let Some(Target::Provider { provider, key }) =
            self.rows.get(self.selected).map(|row| row.target.clone())
        else {
            return;
        };
        if self
            .providers
            .get_mut(provider)
            .is_some_and(|provider| provider.remove(&key))
        {
            self.refresh();
        }
    }

    fn apply_effect(&mut self, effect: Effect) -> Task<Message> {
        match effect {
            Effect::Hide => self.hide(),
            Effect::Stay => {
                self.refresh();
                Task::none()
            }
            Effect::Enter(name) => {
                if let Some(index) = self
                    .providers
                    .iter()
                    .position(|provider| provider.mode().is_some_and(|mode| mode.name == name))
                {
                    self.mode = Some(index);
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
        }
    }

    fn refresh(&mut self) {
        let cx = Context {
            config: &self.config,
            compositor: self.compositor.as_ref(),
        };
        self.rows = if let Some(index) = self.mode {
            self.providers
                .get_mut(index)
                .map_or_else(Vec::new, |provider| {
                    providers::rank_mode(index, provider.as_mut(), &self.query, &cx)
                })
        } else {
            results::rank(
                &self.query,
                &self.index,
                &self.windows,
                &self.history,
                &mut self.providers,
                &cx,
            )
        };
        self.selected = self.selected.min(self.rows.len().saturating_sub(1));
        self.keep_selection_visible();
    }

    fn keep_selection_visible(&mut self) {
        let visible = self.config.max_results.max(1);
        if self.selected < self.scroll {
            self.scroll = self.selected;
        } else if self.selected >= self.scroll + visible {
            self.scroll = self.selected + 1 - visible;
        }
    }

    fn animating(&self) -> bool {
        self.config.animations
            && (self.now < self.shown_at + FADE_IN
                || self
                    .slide
                    .is_some_and(|(_, start)| self.now < start + SELECTION_SLIDE))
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
        let panel = INPUT_HEIGHT + 2.0 * LIST_PADDING + rows * ROW_HEIGHT + FOOTER_HEIGHT + 4.0;
        (
            (self.config.width + 2.0 * SHADOW_MARGIN) as u32,
            (panel + 2.0 * SHADOW_MARGIN) as u32,
        )
    }

    fn view(&self, window: window::Id) -> Element<'_, Message> {
        if let Some((id, selector)) = &self.selector
            && *id == window
        {
            return selector.view(self.palette).map(Message::Selector);
        }
        let fade = self.fade();
        let p = self.palette.faded(fade);

        let mut input = row![
            svg(self.search_icon.clone())
                .width(20)
                .height(20)
                .opacity(fade)
                .style(move |_, _| svg::Style {
                    // Blended by hand: the svg color filter ignores alpha.
                    color: Some(mix(p.panel, p.text, 0.5))
                }),
        ]
        .spacing(10)
        .align_y(Alignment::Center)
        .height(INPUT_HEIGHT)
        .padding(Padding::from([0, 16]));
        if let Some(label) = self
            .mode
            .and_then(|index| self.providers.get(index))
            .and_then(|provider| provider.mode())
            .map(|mode| mode.label)
        {
            input = input.push(
                container(text(label).size(13).color(p.accent))
                    .padding(Padding::from([2, 8]))
                    .style(move |_| container::Style {
                        border: border::rounded(6).color(p.accent).width(1),
                        ..Default::default()
                    }),
            );
        }
        input = input.push(
            text_input(
                if self.mode.is_some() {
                    "Filter"
                } else {
                    "Search"
                },
                &self.query,
            )
            .id(INPUT_ID)
            .on_input(Message::Query)
            .size(20)
            .padding(0)
            .style(move |_, _| text_input::Style {
                background: Background::Color(Color::TRANSPARENT),
                border: Border::default(),
                icon: p.text,
                placeholder: p.dim(0.35),
                value: p.text,
                selection: Color {
                    a: 0.35,
                    ..p.accent
                },
            }),
        );

        let visible = self.config.max_results.max(1);
        let list: Element<'_, Message> = if self.rows.is_empty() {
            let label = if self.query.trim().is_empty() && self.mode.is_none() {
                "No applications found"
            } else {
                "No results"
            };
            container(text(label).size(14).color(p.dim(0.45)))
                .padding(Padding::from([12, 12]))
                .into()
        } else {
            let highlight = container(
                container(Space::new())
                    .width(Length::Fill)
                    .height(ROW_HEIGHT)
                    .style(move |_| container::Style {
                        background: Some(Background::Color(p.selected)),
                        border: border::rounded(7),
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

        let action = self.rows.get(self.selected).map_or_else(
            || {
                if self.dmenu.is_pending() {
                    "Select"
                } else {
                    "Open"
                }
            },
            |row| row.action,
        );
        let can_remove = self.rows.get(self.selected).is_some_and(|row| {
            if let Target::Provider { provider, key } = &row.target {
                self.providers
                    .get(*provider)
                    .is_some_and(|provider| provider.can_remove(key))
            } else {
                false
            }
        });
        let mut footer_hints = row![Space::new().width(Length::Fill)];
        if can_remove {
            footer_hints = footer_hints.push(self.hint("Del", "Remove", p));
        }
        let footer = container(
            footer_hints
                .push(self.hint("↵", action, p))
                .push(self.hint("Esc", "Close", p))
                .spacing(16)
                .align_y(Alignment::Center),
        )
        .height(FOOTER_HEIGHT)
        .padding(Padding::from([0, 14]))
        .align_y(Alignment::Center);

        let panel = container(column![
            input,
            divider(p.divider),
            container(list).padding(LIST_PADDING).width(Length::Fill),
            divider(p.divider),
            footer,
        ])
        .width(self.config.width)
        .clip(true)
        .style(move |_| container::Style {
            background: Some(Background::Color(p.panel)),
            border: border::rounded(12).color(p.border).width(1),
            shadow: Shadow {
                color: p.shadow,
                offset: Vector::new(0.0, 8.0),
                blur_radius: 24.0,
            },
            text_color: Some(p.text),
            ..Default::default()
        });

        container(panel)
            .padding(Padding::new(SHADOW_MARGIN).top(SHADOW_MARGIN + FADE_RISE * (1.0 - fade)))
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
    }

    fn row<'a>(&'a self, i: usize, row: &'a Row, p: Palette, fade: f32) -> Element<'a, Message> {
        let selected = i == self.selected;

        let icon: Element<'_, Message> = match &row.icon {
            Icon::Image(handle) => image(handle.clone())
                .width(26)
                .height(26)
                .opacity(fade)
                .into(),
            Icon::Symbol(handle) => container(
                svg(handle.clone())
                    .width(20)
                    .height(20)
                    .opacity(fade)
                    .style(move |_, _| svg::Style {
                        color: Some(mix(p.panel, p.text, 0.6)),
                    }),
            )
            .center(26)
            .into(),
            Icon::None => Space::new().width(26).height(26).into(),
        };

        let title = rich_text(title_spans(&row.title, &row.highlight, p.accent_text))
            .on_link_click(|never: std::convert::Infallible| match never {})
            .size(14)
            .line_height(LineHeight::Absolute(20.0.into()))
            .wrapping(Wrapping::None);
        let detail = text(&row.detail)
            .size(13)
            .line_height(LineHeight::Absolute(20.0.into()))
            .color(p.dim(0.45))
            .wrapping(Wrapping::None);
        let kind = text(row.kind)
            .size(12)
            .color(p.dim(if selected { 0.8 } else { 0.4 }));

        let content = row![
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
            container(text(key).size(12).color(p.dim(0.45)))
                .padding(Padding::from([0, 5]))
                .style(move |_| container::Style {
                    border: border::rounded(4).color(p.dim(0.35)).width(1),
                    ..Default::default()
                }),
            text(label).size(12).color(p.dim(0.55)),
        ]
        .spacing(5)
        .align_y(Alignment::Center)
        .into()
    }
}

fn divider<'a>(color: Color) -> Element<'a, Message> {
    container(Space::new().width(Length::Fill).height(1))
        .style(move |_| container::Style {
            background: Some(Background::Color(color)),
            ..Default::default()
        })
        .into()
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
        keyboard::Key::Named(Named::Enter) if !repeat => Some(Message::Activate),
        keyboard::Key::Named(Named::Delete) if !repeat => Some(Message::Remove),
        keyboard::Key::Named(Named::Escape) => Some(Message::Hide),
        keyboard::Key::Named(Named::Backspace) => Some(Message::LeaveMode),
        keyboard::Key::Named(Named::ArrowDown) => Some(Message::Move(1)),
        keyboard::Key::Named(Named::ArrowUp) => Some(Message::Move(-1)),
        keyboard::Key::Named(Named::Tab) if modifiers.shift() => Some(Message::Move(-1)),
        keyboard::Key::Named(Named::Tab) => Some(Message::Move(1)),
        keyboard::Key::Character("n" | "j") if modifiers.control() => Some(Message::Move(1)),
        keyboard::Key::Character("p" | "k") if modifiers.control() => Some(Message::Move(-1)),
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
    use super::*;

    fn enter_event(repeat: bool) -> keyboard::Event {
        use keyboard::key::{Code, Named, Physical};

        keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(Named::Enter),
            modified_key: keyboard::Key::Named(Named::Enter),
            physical_key: Physical::Code(Code::Enter),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::default(),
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
            Some(Message::Activate)
        ));
        assert!(on_key(enter_event(true)).is_none());
    }

    #[test]
    fn delete_removes_once_per_key_press() {
        assert!(matches!(on_key(delete_event(false)), Some(Message::Remove)));
        assert!(on_key(delete_event(true)).is_none());
    }

    #[test]
    fn unchanged_query_keeps_selection_but_changed_query_resets_it() {
        assert_eq!(selection_after_query("clipboard", "clipboard", 2), 2);
        assert_eq!(selection_after_query("clipboard", "clip", 2), 0);
    }
}
