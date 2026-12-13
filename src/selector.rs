//! The region selector: a frozen capture of one output, shown full screen, on which the
//! user drags out the area to keep.

use std::sync::Arc;

use iced::widget::{Space, container, image, mouse_area, pin, row, stack, text};
use iced::{
    Alignment, Background, Color, ContentFit, Element, Length, Padding, Point, Rectangle, Size,
    border, keyboard, mouse,
};

use crate::capture::Shot;
use crate::theme::Palette;

/// Corner handles are grabbed within this distance.
const GRAB: f32 = 10.0;
const HANDLE: f32 = 8.0;
const TOOLBAR_HEIGHT: f32 = 32.0;
const LABEL_HEIGHT: f32 = 22.0;
const GAP: f32 = 8.0;

#[derive(Debug, Clone)]
pub enum Event {
    Moved(Point),
    Pressed,
    Released,
    /// The surface got its size, in logical pixels.
    Resized(Size),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Copy,
    Save,
    Cancel,
}

#[derive(Debug, Clone, Copy)]
enum Drag {
    /// Stretching the selection between a fixed corner and the cursor.
    Corner(Point),
    /// Moving the selection; the offset from its top-left corner to the cursor.
    Move(iced::Vector),
}

pub struct Selector {
    shot: Arc<Shot>,
    handle: image::Handle,
    /// Size of the surface in logical pixels; zero until the compositor configures it.
    size: Size,
    cursor: Option<Point>,
    selection: Option<Rectangle>,
    drag: Option<Drag>,
}

impl Selector {
    pub fn new(shot: Arc<Shot>) -> Self {
        Self {
            handle: image::Handle::from_rgba(shot.width, shot.height, shot.rgba.clone()),
            shot,
            size: Size::ZERO,
            cursor: None,
            selection: None,
            drag: None,
        }
    }

    pub fn update(&mut self, event: Event) {
        match event {
            Event::Resized(size) => self.size = size,
            Event::Moved(point) => {
                self.cursor = Some(point);
                match self.drag {
                    Some(Drag::Corner(anchor)) => self.selection = Some(span(anchor, point)),
                    Some(Drag::Move(offset)) => {
                        if let Some(sel) = &mut self.selection {
                            sel.x = (point.x - offset.x)
                                .clamp(0.0, (self.size.width - sel.width).max(0.0));
                            sel.y = (point.y - offset.y)
                                .clamp(0.0, (self.size.height - sel.height).max(0.0));
                        }
                    }
                    None => {}
                }
            }
            Event::Pressed => {
                let Some(point) = self.cursor else { return };
                self.drag = Some(match self.selection {
                    Some(sel) => match grabbed_corner(sel, point) {
                        Some(opposite) => Drag::Corner(opposite),
                        None if sel.contains(point) => Drag::Move(point - sel.position()),
                        None => Drag::Corner(point),
                    },
                    None => Drag::Corner(point),
                });
                if let Some(Drag::Corner(anchor)) = self.drag {
                    self.selection = Some(span(anchor, point));
                }
            }
            Event::Released => {
                self.drag = None;
                // A click without a drag clears the selection.
                if self
                    .selection
                    .is_some_and(|s| s.width < 2.0 || s.height < 2.0)
                {
                    self.selection = None;
                }
            }
        }
    }

    /// What a key press asks for, if anything.
    pub fn on_key(&self, event: &keyboard::Event) -> Option<Outcome> {
        use keyboard::key::Named;
        let keyboard::Event::KeyPressed { key, modifiers, .. } = event else {
            return None;
        };
        match key.as_ref() {
            keyboard::Key::Named(Named::Escape) => Some(Outcome::Cancel),
            // Not gated on the drag: a release outside the surface never arrives.
            _ if self.selection.is_none() => None,
            keyboard::Key::Named(Named::Enter) => Some(Outcome::Copy),
            keyboard::Key::Character("c") if modifiers.control() => Some(Outcome::Copy),
            keyboard::Key::Character("s") => Some(Outcome::Save),
            _ => None,
        }
    }

    /// The selected part of the capture.
    pub fn selected(&self) -> Option<Shot> {
        let (x, y, width, height) = self.pixels()?;
        Some(self.shot.crop(x, y, width, height))
    }

    /// The selection in image pixels: x, y, width, height.
    fn pixels(&self) -> Option<(u32, u32, u32, u32)> {
        let sel = self.selection?;
        if self.size.width <= 0.0 || self.size.height <= 0.0 {
            return None;
        }
        let sx = self.shot.width as f32 / self.size.width;
        let sy = self.shot.height as f32 / self.size.height;
        let left = (sel.x * sx).round().clamp(0.0, self.shot.width as f32);
        let top = (sel.y * sy).round().clamp(0.0, self.shot.height as f32);
        let right = ((sel.x + sel.width) * sx)
            .round()
            .clamp(left, self.shot.width as f32);
        let bottom = ((sel.y + sel.height) * sy)
            .round()
            .clamp(top, self.shot.height as f32);
        let (width, height) = ((right - left) as u32, (bottom - top) as u32);
        (width > 0 && height > 0).then_some((left as u32, top as u32, width, height))
    }

    pub fn view(&self, p: Palette) -> Element<'_, Event> {
        let frozen = image(self.handle.clone())
            .width(Length::Fill)
            .height(Length::Fill)
            .content_fit(ContentFit::Fill);
        let dim = Color::from_rgba(0.0, 0.0, 0.0, 0.45);
        let Size { width, height } = self.size;

        let mut layers = stack![frozen];
        match self.selection {
            None => {
                layers = layers.push(shade(Rectangle::with_size(self.size), dim));
                layers = layers.push(
                    container(self.bar(vec![("Drag", "Select area"), ("Esc", "Cancel")], p))
                        .center(Length::Fill),
                );
            }
            Some(sel) => {
                let (right, bottom) = (sel.x + sel.width, sel.y + sel.height);
                for rect in [
                    Rectangle::new(Point::ORIGIN, Size::new(width, sel.y)),
                    Rectangle::new(Point::new(0.0, bottom), Size::new(width, height - bottom)),
                    Rectangle::new(Point::new(0.0, sel.y), Size::new(sel.x, sel.height)),
                    Rectangle::new(
                        Point::new(right, sel.y),
                        Size::new(width - right, sel.height),
                    ),
                ] {
                    layers = layers.push(shade(rect, dim));
                }
                layers = layers.push(
                    pin(
                        container(Space::new().width(sel.width).height(sel.height)).style(
                            move |_| container::Style {
                                border: border::width(1).color(p.accent),
                                ..Default::default()
                            },
                        ),
                    )
                    .position(sel.position()),
                );
                for corner in corners(sel) {
                    layers = layers.push(
                        pin(container(Space::new().width(HANDLE).height(HANDLE)).style(
                            move |_| container::Style {
                                background: Some(Background::Color(Color::WHITE)),
                                border: border::width(1).color(p.accent),
                                ..Default::default()
                            },
                        ))
                        .position(Point::new(corner.x - HANDLE / 2.0, corner.y - HANDLE / 2.0)),
                    );
                }

                let (_, _, w, h) = self.pixels().unwrap_or_default();
                let label = container(
                    text(format!("{w} × {h}"))
                        .size(12)
                        .font(iced::Font::MONOSPACE)
                        .color(p.text),
                )
                .height(LABEL_HEIGHT)
                .padding(Padding::from([0, 6]))
                .align_y(Alignment::Center)
                .style(move |_| container::Style {
                    background: Some(Background::Color(p.panel)),
                    border: border::rounded(4),
                    ..Default::default()
                });
                // Outside the selection when there is room, inside it otherwise.
                let label_y = if sel.y >= LABEL_HEIGHT + GAP {
                    sel.y - LABEL_HEIGHT - GAP
                } else {
                    sel.y + GAP
                };
                layers = layers.push(pin(label).position(Point::new(sel.x.max(0.0), label_y)));

                if self.drag.is_none() {
                    let toolbar =
                        self.bar(vec![("↵", "Copy"), ("S", "Save"), ("Esc", "Cancel")], p);
                    let toolbar_y = if bottom + GAP + TOOLBAR_HEIGHT <= height {
                        bottom + GAP
                    } else {
                        (bottom - GAP - TOOLBAR_HEIGHT).max(0.0)
                    };
                    let toolbar_x = sel.x.min((width - 260.0).max(0.0));
                    layers = layers.push(pin(toolbar).position(Point::new(toolbar_x, toolbar_y)));
                }
            }
        }

        mouse_area(layers)
            .on_move(Event::Moved)
            .on_press(Event::Pressed)
            .on_release(Event::Released)
            .interaction(mouse::Interaction::Crosshair)
            .into()
    }

    /// A row of key hints on a panel; the first one is the primary action.
    fn bar<'a>(&self, hints: Vec<(&'a str, &'a str)>, p: Palette) -> Element<'a, Event> {
        let hints = hints.into_iter().enumerate().map(|(i, (key, label))| {
            let (key_color, label_color) = if i == 0 {
                (p.accent_text, p.accent_text)
            } else {
                (p.dim(0.6), p.dim(0.8))
            };
            row![
                container(text(key).size(12).color(key_color))
                    .padding(Padding::from([0, 5]))
                    .style(move |_| container::Style {
                        border: border::rounded(4).color(key_color).width(1),
                        ..Default::default()
                    }),
                text(label).size(13).color(label_color),
            ]
            .spacing(6)
            .align_y(Alignment::Center)
            .into()
        });
        container(row(hints).spacing(16).align_y(Alignment::Center))
            .height(TOOLBAR_HEIGHT)
            .padding(Padding::from([0, 12]))
            .align_y(Alignment::Center)
            .style(move |_| container::Style {
                background: Some(Background::Color(p.panel)),
                border: border::rounded(8).color(p.border).width(1),
                ..Default::default()
            })
            .into()
    }
}

fn shade<'a>(rect: Rectangle, color: Color) -> Element<'a, Event> {
    pin(container(
        Space::new()
            .width(rect.width.max(0.0))
            .height(rect.height.max(0.0)),
    )
    .style(move |_| container::Style {
        background: Some(Background::Color(color)),
        ..Default::default()
    }))
    .position(rect.position())
    .into()
}

/// The rectangle between two opposite corners.
fn span(a: Point, b: Point) -> Rectangle {
    Rectangle {
        x: a.x.min(b.x),
        y: a.y.min(b.y),
        width: (a.x - b.x).abs(),
        height: (a.y - b.y).abs(),
    }
}

fn corners(r: Rectangle) -> [Point; 4] {
    [
        Point::new(r.x, r.y),
        Point::new(r.x + r.width, r.y),
        Point::new(r.x, r.y + r.height),
        Point::new(r.x + r.width, r.y + r.height),
    ]
}

/// When `point` is on a corner handle, the corner diagonally opposite it.
fn grabbed_corner(r: Rectangle, point: Point) -> Option<Point> {
    let corners = corners(r);
    (0..4)
        .find(|&i| corners[i].distance(point) <= GRAB)
        .map(|i| corners[3 - i])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn selector(width: u32, height: u32, logical: Size) -> Selector {
        let mut s = Selector::new(Arc::new(Shot {
            width,
            height,
            rgba: vec![0; (width * height * 4) as usize],
        }));
        s.update(Event::Resized(logical));
        s
    }

    fn drag(s: &mut Selector, from: (f32, f32), to: (f32, f32)) {
        s.update(Event::Moved(Point::new(from.0, from.1)));
        s.update(Event::Pressed);
        s.update(Event::Moved(Point::new(to.0, to.1)));
        s.update(Event::Released);
    }

    #[test]
    fn drag_in_any_direction_selects_the_same_pixels() {
        let mut s = selector(200, 100, Size::new(200.0, 100.0));
        drag(&mut s, (10.0, 20.0), (60.0, 50.0));
        assert_eq!(s.pixels(), Some((10, 20, 50, 30)));
        drag(&mut s, (160.0, 90.0), (110.0, 60.0));
        assert_eq!(s.pixels(), Some((110, 60, 50, 30)));
    }

    #[test]
    fn selection_scales_to_physical_pixels() {
        let mut s = selector(400, 200, Size::new(200.0, 100.0));
        drag(&mut s, (10.0, 20.0), (60.0, 50.0));
        assert_eq!(s.pixels(), Some((20, 40, 100, 60)));
        assert_eq!(
            s.selected().map(|shot| (shot.width, shot.height)),
            Some((100, 60))
        );
    }

    #[test]
    fn click_clears_and_keys_need_a_selection() {
        let enter = keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(keyboard::key::Named::Enter),
            modified_key: keyboard::Key::Named(keyboard::key::Named::Enter),
            physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Enter),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::default(),
            text: None,
            repeat: false,
        };
        let mut s = selector(200, 100, Size::new(200.0, 100.0));
        assert_eq!(s.on_key(&enter), None);
        drag(&mut s, (10.0, 10.0), (60.0, 60.0));
        assert_eq!(s.on_key(&enter), Some(Outcome::Copy));
        drag(&mut s, (150.0, 80.0), (150.0, 80.0));
        assert_eq!(s.pixels(), None);
        assert_eq!(s.on_key(&enter), None);
    }

    #[test]
    fn corner_resizes_and_inside_moves_within_bounds() {
        let mut s = selector(200, 100, Size::new(200.0, 100.0));
        drag(&mut s, (10.0, 10.0), (60.0, 60.0));
        // Bottom-right corner out to (100, 80): the top-left corner stays.
        drag(&mut s, (62.0, 58.0), (100.0, 80.0));
        assert_eq!(s.pixels(), Some((10, 10, 90, 70)));
        // Dragging the inside far right stops at the edge.
        drag(&mut s, (50.0, 40.0), (500.0, 40.0));
        assert_eq!(s.pixels(), Some((110, 10, 90, 70)));
    }
}
