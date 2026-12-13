//! Tells the launcher where the text cursor was when a key went down.
//!
//! The text field moves its cursor before the launcher hears of the key, and keeps the
//! cursor to itself. This wrapper looks first, so an arrow key can mean "step in" or
//! "step back" only when the cursor had nowhere left to go.

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

use iced::advanced::widget::{Operation, Tree, tree};
use iced::advanced::{Clipboard, Layout, Shell, Widget, layout, mouse, renderer};
use iced::widget::text_input::{self, TextInput, Value, cursor};
use iced::{Element, Event, Length, Rectangle, Size, Theme, keyboard};

const AT_START: u8 = 1;
const AT_END: u8 = 2;

type Paragraph = <iced::Renderer as iced::advanced::text::Renderer>::Paragraph;

/// Where the cursor was just before the latest key press.
#[derive(Clone, Default)]
pub struct Caret(Arc<AtomicU8>);

impl Caret {
    pub fn at_start(&self) -> bool {
        self.0.load(Ordering::Relaxed) & AT_START != 0
    }

    pub fn at_end(&self) -> bool {
        self.0.load(Ordering::Relaxed) & AT_END != 0
    }

    fn set(&self, edges: u8) {
        self.0.store(edges, Ordering::Relaxed);
    }
}

/// Which ends of a text of `len` chars the cursor sits at. A selection sits at neither,
/// since an arrow key collapses it first.
fn edges(cursor: cursor::State, len: usize) -> u8 {
    match cursor {
        cursor::State::Index(at) => {
            (if at == 0 { AT_START } else { 0 }) | (if at >= len { AT_END } else { 0 })
        }
        cursor::State::Selection { .. } => 0,
    }
}

pub struct Watched<'a, Message: Clone> {
    input: TextInput<'a, Message>,
    value: Value,
    caret: Caret,
}

/// Wraps `input`, which shows `value`, so `caret` follows its cursor.
pub fn watch<'a, Message: Clone>(
    input: TextInput<'a, Message>,
    value: &str,
    caret: &Caret,
) -> Watched<'a, Message> {
    Watched {
        input,
        value: Value::new(value),
        caret: caret.clone(),
    }
}

impl<Message: Clone> Watched<'_, Message> {
    fn inner(&self) -> &dyn Widget<Message, Theme, iced::Renderer> {
        &self.input
    }
}

impl<Message: Clone> Widget<Message, Theme, iced::Renderer> for Watched<'_, Message> {
    fn tag(&self) -> tree::Tag {
        self.inner().tag()
    }

    fn state(&self) -> tree::State {
        self.inner().state()
    }

    fn diff(&self, tree: &mut Tree) {
        self.inner().diff(tree);
    }

    fn size(&self) -> Size<Length> {
        self.inner().size()
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &iced::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        Widget::layout(&mut self.input, tree, renderer, limits)
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &iced::Renderer,
        operation: &mut dyn Operation,
    ) {
        Widget::operate(&mut self.input, tree, layout, renderer, operation);
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &iced::Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        if let Event::Keyboard(keyboard::Event::KeyPressed {
            repeat, modifiers, ..
        }) = event
        {
            // A held key runs through the text and stops at its end, without stepping on;
            // with a modifier the arrows select or jump by word.
            self.caret.set(if *repeat || !modifiers.is_empty() {
                0
            } else {
                let state = tree.state.downcast_ref::<text_input::State<Paragraph>>();
                edges(state.cursor().state(&self.value), self.value.len())
            });
        }
        Widget::update(
            &mut self.input,
            tree,
            event,
            layout,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut iced::Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        self.inner()
            .draw(tree, renderer, theme, style, layout, cursor, viewport);
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &iced::Renderer,
    ) -> mouse::Interaction {
        self.inner()
            .mouse_interaction(tree, layout, cursor, viewport, renderer)
    }
}

impl<'a, Message: Clone + 'a> From<Watched<'a, Message>> for Element<'a, Message> {
    fn from(watched: Watched<'a, Message>) -> Self {
        Element::new(watched)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_edges() {
        assert_eq!(edges(cursor::State::Index(0), 0), AT_START | AT_END);
        assert_eq!(edges(cursor::State::Index(0), 3), AT_START);
        assert_eq!(edges(cursor::State::Index(2), 3), 0);
        assert_eq!(edges(cursor::State::Index(3), 3), AT_END);
        assert_eq!(edges(cursor::State::Selection { start: 0, end: 3 }, 3), 0);
    }
}
