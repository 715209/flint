use iced::widget::svg;

use crate::screenshot::Kind;
use crate::search::Matcher;

use super::{Action, Context, Effect, Icon, Item, Provider};

pub struct Screenshots;

impl Provider for Screenshots {
    fn name(&self) -> &str {
        "screenshot"
    }

    fn search(&mut self, query: &str, _cx: &Context) -> Vec<Item> {
        if query.trim().is_empty() {
            return Vec::new();
        }
        let mut matcher = Matcher::new(query);
        Kind::ALL
            .into_iter()
            .filter_map(|kind| {
                let matched = matcher.score(kind.title())?;
                Some(Item {
                    key: kind.as_str().into(),
                    title: kind.title().into(),
                    highlight: matched.indices,
                    detail: kind.detail().into(),
                    kind: "Command",
                    actions: vec![Action::new("default", "Run")],
                    enter: false,
                    icon: Icon::Symbol(svg::Handle::from_memory(
                        include_bytes!("../../assets/icons/region.svg").as_slice(),
                    )),
                    preview: None,
                    score: matched.score as f32,
                })
            })
            .collect()
    }

    fn activate(&mut self, key: &str, _action: &str, _cx: &Context) -> Effect {
        Kind::parse(key).map_or(Effect::Hide, Effect::Screenshot)
    }
}
