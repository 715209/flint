use std::cmp::Reverse;
use std::sync::{Arc, Mutex};

use crate::ipc::DmenuSession;
use crate::search::Matcher;

use super::{Action, Context, Effect, Icon, Item, Layout, MAX_MODE_ROWS, Mode, Provider};

pub const NAME: &str = "dmenu";
const MAX_PROMPT_CHARS: usize = 32;

#[derive(Clone, Default)]
pub struct Dmenu {
    pending: Arc<Mutex<Option<DmenuSession>>>,
}

impl Dmenu {
    pub fn open(&self, session: DmenuSession) {
        let previous = self.pending.lock().unwrap().replace(session);
        if let Some(previous) = previous {
            let _ = previous.reply.send(None);
        }
    }

    pub fn is_pending(&self) -> bool {
        self.pending.lock().unwrap().is_some()
    }

    pub fn cancel(&self) -> bool {
        self.finish(|_| None)
    }

    fn finish(&self, selection: impl FnOnce(&DmenuSession) -> Option<String>) -> bool {
        let pending = self.pending.lock().unwrap().take();
        if let Some(session) = pending {
            let _ = session.reply.send(selection(&session));
            true
        } else {
            false
        }
    }
}

impl Provider for Dmenu {
    fn name(&self) -> &str {
        "dmenu"
    }

    fn learns(&self) -> bool {
        false
    }

    fn mode(&self) -> Option<Mode<'_>> {
        let pending = self.pending.lock().unwrap();
        let session = pending.as_ref()?;
        let label = match session.request.prompt.as_deref() {
            None => "Select".into(),
            Some(prompt) => {
                let mut chars = prompt.char_indices();
                match chars.nth(MAX_PROMPT_CHARS - 1) {
                    Some((end, _)) if chars.next().is_some() => {
                        format!("{}…", &prompt[..end]).into()
                    }
                    _ => prompt.to_owned().into(),
                }
            }
        };
        Some(Mode {
            name: NAME,
            label,
            layout: Layout::List,
            placeholder: None,
        })
    }

    fn list(&mut self, query: &str, _cx: &Context) -> Vec<Item> {
        let pending = self.pending.lock().unwrap();
        let Some(session) = pending.as_ref() else {
            return Vec::new();
        };
        let lines = &session.request.lines;
        if query.trim().is_empty() {
            return lines
                .iter()
                .take(MAX_MODE_ROWS)
                .enumerate()
                .map(|(index, line)| item(index, line, Vec::new()))
                .collect();
        }

        let mut matcher = Matcher::new(query);
        let mut matches: Vec<_> = lines
            .iter()
            .enumerate()
            .filter_map(|(index, line)| matcher.score(line).map(|matched| (index, matched)))
            .collect();
        let rank =
            |(index, matched): &(usize, crate::search::Match)| (Reverse(matched.score), *index);
        if matches.len() > MAX_MODE_ROWS {
            matches.select_nth_unstable_by_key(MAX_MODE_ROWS, rank);
            matches.truncate(MAX_MODE_ROWS);
        }
        matches.sort_unstable_by_key(rank);
        matches
            .into_iter()
            .map(|(index, matched)| item(index, &lines[index], matched.indices))
            .collect()
    }

    fn activate(&mut self, key: &str, _action: &str, _cx: &Context) -> Effect {
        self.finish(|session| {
            session
                .request
                .lines
                .get(key.parse::<usize>().ok()?)
                .cloned()
        });
        Effect::Hide
    }

    fn activate_empty(&mut self, query: &str, _cx: &Context) -> Option<Effect> {
        self.finish(|_| Some(query.to_owned()))
            .then_some(Effect::Hide)
    }
}

fn item(index: usize, line: &str, highlight: Vec<u32>) -> Item {
    Item {
        key: index.to_string(),
        title: line.into(),
        highlight,
        detail: String::new(),
        kind: "",
        actions: vec![Action::new("default", "Select")],
        enter: false,
        icon: Icon::None,
        preview: None,
        score: 0.0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::ipc::DmenuRequest;
    use std::sync::mpsc;

    fn request(
        lines: impl IntoIterator<Item = String>,
        prompt: Option<&str>,
    ) -> (DmenuSession, mpsc::Receiver<Option<String>>) {
        let (reply, receiver) = mpsc::channel();
        let session = DmenuSession {
            request: Arc::new(DmenuRequest {
                lines: lines.into_iter().collect(),
                prompt: prompt.map(str::to_owned),
            }),
            reply,
        };
        (session, receiver)
    }

    #[test]
    fn mode_caps_long_prompts_on_character_boundaries() {
        let dmenu = Dmenu::default();
        let exact = "雪".repeat(MAX_PROMPT_CHARS);
        let (session, _) = request([], Some(&exact));
        dmenu.open(session);
        assert_eq!(dmenu.mode().unwrap().label, exact);

        let long = format!("{exact}続");
        let (session, _) = request([], Some(&long));
        dmenu.open(session);
        let label = dmenu.mode().unwrap().label;
        assert_eq!(label, format!("{}…", "雪".repeat(MAX_PROMPT_CHARS - 1)));
    }

    #[test]
    fn enter_with_no_match_returns_the_typed_query() {
        let mut dmenu = Dmenu::default();
        let (session, answer) = request(["one".into(), "two".into()], Some("Pick"));
        dmenu.open(session);
        let config = Config::default();
        let cx = Context {
            config: &config,
            compositor: None,
        };
        let query = "  雪  ";
        assert_eq!(dmenu.mode().unwrap().label, "Pick");
        assert!(dmenu.list(query, &cx).is_empty());
        assert!(matches!(
            dmenu.activate_empty(query, &cx),
            Some(Effect::Hide)
        ));
        assert_eq!(answer.try_recv().unwrap().as_deref(), Some(query));
        assert!(!dmenu.cancel());
    }

    #[test]
    fn replacing_a_request_cancels_only_the_first_client() {
        let mut dmenu = Dmenu::default();
        let (first, first_answer) = request(["old".into()], Some("Old"));
        let (second, second_answer) = request(["new".into()], None);
        dmenu.open(first);
        dmenu.open(second);
        assert_eq!(first_answer.try_recv().unwrap(), None);
        assert_eq!(second_answer.try_recv(), Err(mpsc::TryRecvError::Empty));
        assert_eq!(dmenu.mode().unwrap().label, "Select");
        let config = Config::default();
        let cx = Context {
            config: &config,
            compositor: None,
        };
        let rows = dmenu.list("", &cx);
        assert!(matches!(
            dmenu.activate(&rows[0].key, "default", &cx),
            Effect::Hide
        ));
        assert_eq!(second_answer.try_recv().unwrap().as_deref(), Some("new"));
    }

    #[test]
    fn caps_rows_and_ranks_matches_across_all_input() {
        let mut dmenu = Dmenu::default();
        let (session, _) = request(
            (0..100)
                .map(|i| format!("Text Editor Remote {i}"))
                .chain(["Terminal".into()]),
            None,
        );
        dmenu.open(session);
        let config = Config::default();
        let cx = Context {
            config: &config,
            compositor: None,
        };
        let rows = dmenu.list("", &cx);
        assert_eq!(rows.len(), MAX_MODE_ROWS);
        assert_eq!(rows[49].title, "Text Editor Remote 49");
        let rows = dmenu.list("term", &cx);
        assert_eq!(rows.len(), MAX_MODE_ROWS);
        assert_eq!(rows[0].title, "Terminal");
    }
}
