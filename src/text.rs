//! What the user typed, offered as a subject of its own.

use iced::widget::svg;

use crate::extensions::intern;
use crate::providers::{Action, Choice, Context, Effect, Icon, Provider};
use crate::results::{Row, Target};
use crate::usage::Usage;

/// What the row's usage is remembered under: one row, whatever its text.
const ROW_ID: &str = "text";
const COPY: &str = "copy";

/// The row for `text`: Copy, then every text action the providers offer.
pub fn row(text: &str, providers: &[Box<dyn Provider>], usage: &Usage) -> Row {
    let mut actions = vec![Action::new(COPY, "Copy")];
    let mut leads = false;
    for provider in providers {
        let name = provider.name();
        let default = provider.text_default();
        for action in provider.text_actions() {
            let at = if !leads && default == Some(action.id) {
                leads = true;
                0
            } else {
                actions.len()
            };
            let action = Action {
                // Ids only have to be unique within their provider.
                id: intern(format!("{name}/{}", action.id)),
                ..action
            };
            actions.insert(at, action);
        }
    }
    // The action picked last time is the one Enter runs.
    if let Some(at) = usage
        .chosen(ROW_ID)
        .and_then(|chosen| actions.iter().position(|action| action.id == chosen))
    {
        actions[..=at].rotate_right(1);
    }
    Row {
        id: ROW_ID.into(),
        target: Target::Text(text.into()),
        title: text.into(),
        highlight: Vec::new(),
        detail: String::new(),
        kind: "Text",
        actions,
        enter: false,
        icon: Icon::Symbol(svg::Handle::from_memory(
            include_bytes!("../assets/icons/text.svg").as_slice(),
        )),
        preview: None,
    }
}

/// What `action` of the text row can be aimed at.
pub fn targets(
    providers: &mut [Box<dyn Provider>],
    text: &str,
    action: &str,
    cx: &Context<'_>,
) -> Vec<Choice> {
    owner(providers, action).map_or_else(Vec::new, |(provider, action)| {
        provider.text_targets(action, text, cx)
    })
}

/// Runs `action` of the text row on `text`, aimed at `target` when it takes one.
pub fn run(
    providers: &mut [Box<dyn Provider>],
    text: &str,
    action: &str,
    target: Option<&str>,
    cx: &Context<'_>,
) -> Effect {
    if action == COPY {
        crate::clipboard::copy_text(text.to_owned(), false);
        return Effect::Hide;
    }
    owner(providers, action).map_or(Effect::Stay, |(provider, action)| {
        provider.act_on_text(action, text, target, cx)
    })
}

/// The provider a row action belongs to, and the action's id there.
fn owner<'a, 'b>(
    providers: &'a mut [Box<dyn Provider>],
    action: &'b str,
) -> Option<(&'a mut Box<dyn Provider>, &'b str)> {
    let (name, action) = action.split_once('/')?;
    let provider = providers
        .iter_mut()
        .find(|provider| provider.name() == name)?;
    Some((provider, action))
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::config::Config;
    use crate::providers::Item;

    type Calls = Arc<Mutex<Vec<String>>>;

    struct Acts {
        name: &'static str,
        calls: Calls,
    }

    impl Provider for Acts {
        fn name(&self) -> &'static str {
            self.name
        }

        fn search(&mut self, _query: &str, _cx: &Context) -> Vec<Item> {
            Vec::new()
        }

        fn activate(&mut self, _key: &str, _action: &str, _cx: &Context) -> Effect {
            Effect::Stay
        }

        fn text_actions(&self) -> Vec<Action> {
            vec![
                Action::new("go", "Go"),
                Action::new("to", "Send to…").target("Place"),
            ]
        }

        fn text_default(&self) -> Option<&str> {
            (self.name == "two").then_some("go")
        }

        fn text_targets(&mut self, action: &str, text: &str, _cx: &Context) -> Vec<Choice> {
            vec![Choice {
                key: format!("{}:{action}:{text}", self.name),
                title: "There".into(),
                detail: String::new(),
            }]
        }

        fn act_on_text(
            &mut self,
            action: &str,
            text: &str,
            target: Option<&str>,
            _cx: &Context,
        ) -> Effect {
            self.calls
                .lock()
                .unwrap()
                .push(format!("{} {action} {text} {target:?}", self.name));
            Effect::Hide
        }
    }

    struct Silent;

    impl Provider for Silent {
        fn name(&self) -> &'static str {
            "silent"
        }

        fn search(&mut self, _query: &str, _cx: &Context) -> Vec<Item> {
            Vec::new()
        }

        fn activate(&mut self, _key: &str, _action: &str, _cx: &Context) -> Effect {
            Effect::Stay
        }
    }

    fn providers(calls: &Calls) -> Vec<Box<dyn Provider>> {
        vec![
            Box::new(Silent),
            Box::new(Acts {
                name: "one",
                calls: calls.clone(),
            }),
            Box::new(Acts {
                name: "two",
                calls: calls.clone(),
            }),
        ]
    }

    #[test]
    fn offers_the_default_then_copy_then_what_each_provider_can_do_with_text() {
        let providers = providers(&Calls::default());
        let mut usage = Usage::default();
        let ids = |usage: &Usage| -> Vec<&str> {
            row("hi", &providers, usage)
                .actions
                .iter()
                .map(|action| action.id)
                .collect()
        };
        assert_eq!(
            ids(&usage),
            ["two/go", "copy", "one/go", "one/to", "two/to"]
        );

        let row = row("hi", &providers, &usage);
        assert_eq!(row.title, "hi");
        assert_eq!(row.actions[0].target, None);
        assert_eq!(row.actions[3].label, "Send to…");
        assert_eq!(row.actions[3].target, Some("Place"));

        // Remembered for the row, whatever the text was.
        usage.choose(&row.id, "one/to");
        assert_eq!(
            ids(&usage),
            ["one/to", "two/go", "copy", "one/go", "two/to"]
        );
    }

    #[test]
    fn sends_an_action_and_its_target_to_the_provider_that_offered_it() {
        let calls = Calls::default();
        let mut providers = providers(&calls);
        let config = Config::default();
        let cx = Context {
            config: &config,
            compositor: None,
        };

        let choices = targets(&mut providers, "hi", "two/to", &cx);
        assert_eq!(choices[0].key, "two:to:hi");
        assert!(targets(&mut providers, "hi", "copy", &cx).is_empty());
        assert!(targets(&mut providers, "hi", "silent/to", &cx).is_empty());

        assert!(matches!(
            run(&mut providers, "hi", "one/go", None, &cx),
            Effect::Hide
        ));
        assert!(matches!(
            run(&mut providers, "hi", "two/to", Some("there"), &cx),
            Effect::Hide
        ));
        assert!(matches!(
            run(&mut providers, "hi", "gone/go", None, &cx),
            Effect::Stay
        ));
        assert_eq!(
            *calls.lock().unwrap(),
            ["one go hi None", "two to hi Some(\"there\")"]
        );
    }
}
