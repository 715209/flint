//! Helpers for writing persistent Flint extensions.
//!
//! Query handlers should return quickly from cached state. Slow work belongs
//! on the extension's own threads; after updating shared state, call
//! [`Handle::changed`] so Flint asks for the current query again.

use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;

use serde::Serialize;
use serde_json::json;

pub use serde_json::Value;

/// A key that runs an action directly, without picking it first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Shortcut {
    #[serde(rename = "shift+enter")]
    ShiftEnter,
    #[serde(rename = "delete")]
    Delete,
}

/// One thing an item can do. Flint hands `id` back to [`Extension::run_action`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Action {
    pub id: String,
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shortcut: Option<Shortcut>,
}

impl Action {
    pub fn new(id: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            shortcut: None,
        }
    }

    pub fn shortcut(mut self, shortcut: Shortcut) -> Self {
        self.shortcut = Some(shortcut);
        self
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Item {
    pub key: String,
    pub title: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alt_action: Option<String>,
    /// Everything the item can do; the first runs on Enter. When not empty it replaces
    /// `action` and `alt_action`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<Action>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score: Option<f32>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub confirm: bool,
    /// What stepping into the item lists. Each child is an item of its own, with a key
    /// unlike any other in the reply.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<Item>,
}

impl Item {
    pub fn new(key: impl Into<String>, title: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            title: title.into(),
            ..Self::default()
        }
    }

    pub fn detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = detail.into();
        self
    }

    pub fn kind(mut self, kind: impl Into<String>) -> Self {
        self.kind = Some(kind.into());
        self
    }

    pub fn action(mut self, action: impl Into<String>) -> Self {
        self.action = Some(action.into());
        self
    }

    pub fn icon(mut self, icon: impl Into<String>) -> Self {
        self.icon = Some(icon.into());
        self
    }

    pub fn preview(mut self, preview: impl Into<String>) -> Self {
        self.preview = Some(preview.into());
        self
    }

    pub fn alt_action(mut self, alt_action: impl Into<String>) -> Self {
        self.alt_action = Some(alt_action.into());
        self
    }

    /// Adds an action. The first one added runs on Enter.
    pub fn add_action(mut self, action: Action) -> Self {
        self.actions.push(action);
        self
    }

    pub fn score(mut self, score: f32) -> Self {
        self.score = Some(score);
        self
    }

    pub fn confirm(mut self) -> Self {
        self.confirm = true;
        self
    }

    /// Adds a row to what stepping into this item lists.
    pub fn child(mut self, child: Item) -> Self {
        self.children.push(child);
        self
    }
}

/// Something a text action can be aimed at. Flint hands `key` back to
/// [`Extension::run_on_text`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Target {
    pub key: String,
    pub title: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub detail: String,
}

impl Target {
    pub fn new(key: impl Into<String>, title: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            title: title.into(),
            detail: String::new(),
        }
    }

    pub fn detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = detail.into();
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    Hide,
    Stay,
    Enter,
    /// Replaces what is typed in the launcher and keeps it open.
    Query(String),
    /// Closes the launcher and focuses a window of the application with this name (its
    /// app id, or part of it).
    Focus(String),
}

#[derive(Clone)]
pub struct Handle {
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
}

impl Handle {
    pub fn changed(&self) {
        self.send(json!({"type": "changed"}));
    }

    pub fn copy(&self, text: &str, sensitive: bool) {
        self.send(json!({
            "type": "copy",
            "text": text,
            "sensitive": sensitive,
        }));
    }

    /// Types `text` into the window that has the keyboard once the launcher has closed.
    pub fn type_text(&self, text: &str) {
        self.send(json!({"type": "type", "text": text}));
    }

    pub fn copy_file(&self, path: &str, mime: &str) {
        self.send(json!({
            "type": "copy",
            "path": path,
            "mime": mime,
        }));
    }

    fn send(&self, message: Value) {
        let mut writer = match self.writer.lock() {
            Ok(writer) => writer,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Err(error) = serde_json::to_writer(&mut *writer, &message) {
            eprintln!("flint-extension: cannot write protocol output: {error}");
            return;
        }
        if let Err(error) = writer.write_all(b"\n").and_then(|()| writer.flush()) {
            eprintln!("flint-extension: cannot write protocol output: {error}");
        }
    }
}

pub trait Extension: Send + 'static {
    fn init(&mut self, _settings: &Value, _handle: Handle) {}
    fn query(&mut self, query: &str, mode: bool) -> Vec<Item>;
    fn activate(&mut self, _key: &str) -> Effect {
        Effect::Hide
    }
    fn activate_alt(&mut self, _key: &str) -> Effect {
        Effect::Stay
    }
    /// Runs one of an item's `actions`, by its id.
    fn run_action(&mut self, _key: &str, _action: &str) -> Effect {
        Effect::Stay
    }
    /// What a `[[text_action]]` with a `target` can be aimed at for `text`. Answer from
    /// cached state.
    fn text_targets(&mut self, _action: &str, _text: &str) -> Vec<Target> {
        Vec::new()
    }
    /// Runs a `[[text_action]]` from the manifest on what the user typed, with the key of
    /// the picked target when the action takes one.
    fn run_on_text(&mut self, _action: &str, _text: &str, _target: Option<&str>) -> Effect {
        Effect::Stay
    }
    fn shown(&mut self) {}
}

/// Opens `url` with `xdg-open` and waits for it to exit, so call it off the query thread.
pub fn open_url(url: &str) {
    let child = Command::new("xdg-open")
        .arg(url)
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    if let Err(error) = child.and_then(|mut child| child.wait()) {
        eprintln!("flint-extension: xdg-open failed: {error}");
    }
}

pub fn run<E: Extension>(ext: E) {
    run_with(ext, BufReader::new(io::stdin()), io::stdout());
}

pub fn run_with<E: Extension>(
    ext: E,
    input: impl BufRead + Send + 'static,
    output: impl Write + Send + 'static,
) {
    let (sender, receiver) = mpsc::channel();
    let reader = thread::spawn(move || read_messages(input, sender));
    let handle = Handle {
        writer: Arc::new(Mutex::new(Box::new(output))),
    };
    let mut ext = ext;

    while let Ok(message) = receiver.recv() {
        if matches!(message, Message::Query { .. }) {
            let mut batch = vec![message];
            batch.extend(receiver.try_iter());
            let latest_query = batch
                .iter()
                .rposition(|message| matches!(message, Message::Query { .. }))
                .expect("query batch contains a query");
            for (index, message) in batch.into_iter().enumerate() {
                if matches!(message, Message::Query { .. }) && index != latest_query {
                    continue;
                }
                dispatch(&mut ext, &handle, message);
            }
        } else {
            dispatch(&mut ext, &handle, message);
        }
    }

    let _ = reader.join();
}

enum Message {
    Init(Value),
    Query {
        id: u64,
        query: String,
        mode: bool,
    },
    Activate {
        key: String,
        alt: bool,
        action: Option<String>,
    },
    TextTargets {
        id: u64,
        action: String,
        text: String,
    },
    TextAction {
        action: String,
        text: String,
        target: Option<String>,
    },
    Shown,
}

fn read_messages(mut input: impl BufRead, sender: mpsc::Sender<Message>) {
    let mut line = String::new();
    loop {
        line.clear();
        match input.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {
                if let Some(message) = parse_message(&line)
                    && sender.send(message).is_err()
                {
                    break;
                }
            }
            Err(error) => {
                eprintln!("flint-extension: cannot read protocol input: {error}");
                break;
            }
        }
    }
}

fn parse_message(line: &str) -> Option<Message> {
    let value: Value = match serde_json::from_str(line) {
        Ok(value) => value,
        Err(error) => {
            eprintln!("flint-extension: invalid input: {error}");
            return None;
        }
    };
    let Some(kind) = value.get("type").and_then(Value::as_str) else {
        eprintln!("flint-extension: message has no string type");
        return None;
    };
    let text = |field: &str| {
        value
            .get(field)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    match kind {
        "init" => Some(Message::Init(
            value.get("settings").cloned().unwrap_or_else(|| json!({})),
        )),
        "query" => {
            let Some(id) = value.get("id").and_then(Value::as_u64) else {
                eprintln!("flint-extension: query has no unsigned integer id");
                return None;
            };
            let query = value
                .get("query")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let mode = value.get("mode").and_then(Value::as_bool).unwrap_or(false);
            Some(Message::Query { id, query, mode })
        }
        "activate" => Some(Message::Activate {
            key: value
                .get("key")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            alt: value.get("alt").and_then(Value::as_bool).unwrap_or(false),
            action: value
                .get("action")
                .and_then(Value::as_str)
                .map(str::to_owned),
        }),
        "text_targets" => Some(Message::TextTargets {
            id: value.get("id").and_then(Value::as_u64).unwrap_or_default(),
            action: text("action"),
            text: text("text"),
        }),
        "text_action" => Some(Message::TextAction {
            action: text("action"),
            text: text("text"),
            target: value
                .get("target")
                .and_then(Value::as_str)
                .map(str::to_owned),
        }),
        "shown" => Some(Message::Shown),
        _ => {
            eprintln!("flint-extension: unknown message type {kind}");
            None
        }
    }
}

fn dispatch<E: Extension>(ext: &mut E, handle: &Handle, message: Message) {
    match message {
        Message::Init(settings) => ext.init(&settings, handle.clone()),
        Message::Query { id, query, mode } => {
            let items = ext.query(&query, mode);
            handle.send(json!({
                "type": "results",
                "id": id,
                "items": items,
            }));
        }
        Message::Activate { key, alt, action } => {
            let effect = match action.as_deref() {
                _ if alt => ext.activate_alt(&key),
                Some(action) => ext.run_action(&key, action),
                None => ext.activate(&key),
            };
            handle.send(done(effect));
        }
        Message::TextTargets { id, action, text } => {
            let items = ext.text_targets(&action, &text);
            handle.send(json!({
                "type": "targets",
                "id": id,
                "items": items,
            }));
        }
        Message::TextAction {
            action,
            text,
            target,
        } => {
            let effect = ext.run_on_text(&action, &text, target.as_deref());
            handle.send(done(effect));
        }
        Message::Shown => ext.shown(),
    }
}

fn done(effect: Effect) -> Value {
    match effect {
        Effect::Hide => json!({"type": "done", "effect": "hide"}),
        Effect::Stay => json!({"type": "done", "effect": "stay"}),
        Effect::Enter => json!({"type": "done", "effect": "enter"}),
        Effect::Query(query) => json!({"type": "done", "effect": "query", "query": query}),
        Effect::Focus(app) => json!({"type": "done", "effect": "focus", "app": app}),
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Read};
    use std::sync::{Condvar, Mutex};

    use super::*;

    #[derive(Clone, Default)]
    struct SharedWriter(Arc<Mutex<Vec<u8>>>);

    impl Write for SharedWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn output(writer: &SharedWriter) -> Vec<Value> {
        String::from_utf8(writer.0.lock().unwrap().clone())
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[derive(Clone)]
    struct EventExtension {
        events: Arc<Mutex<Vec<String>>>,
        eof: Option<Arc<(Mutex<bool>, Condvar)>>,
    }

    impl Extension for EventExtension {
        fn init(&mut self, settings: &Value, _handle: Handle) {
            if let Some(eof) = &self.eof {
                let (lock, condition) = &**eof;
                let guard = lock.lock().unwrap();
                let _guard = condition.wait_while(guard, |eof| !*eof).unwrap();
            }
            self.events.lock().unwrap().push(format!(
                "init:{}",
                settings["target"].as_str().unwrap_or("")
            ));
        }

        fn query(&mut self, query: &str, mode: bool) -> Vec<Item> {
            self.events
                .lock()
                .unwrap()
                .push(format!("query:{query}:{mode}"));
            vec![Item::new(query, query)]
        }

        fn activate(&mut self, key: &str) -> Effect {
            self.events.lock().unwrap().push(format!("activate:{key}"));
            match key {
                "stay" => Effect::Stay,
                "enter" => Effect::Enter,
                _ => Effect::Hide,
            }
        }

        fn activate_alt(&mut self, key: &str) -> Effect {
            self.events
                .lock()
                .unwrap()
                .push(format!("activate-alt:{key}"));
            Effect::Stay
        }

        fn run_action(&mut self, key: &str, action: &str) -> Effect {
            self.events
                .lock()
                .unwrap()
                .push(format!("action:{key}:{action}"));
            Effect::Hide
        }

        fn shown(&mut self) {
            self.events.lock().unwrap().push("shown".into());
        }
    }

    struct EofReader {
        input: Cursor<Vec<u8>>,
        eof: Arc<(Mutex<bool>, Condvar)>,
    }

    impl Read for EofReader {
        fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
            let read = self.input.read(bytes)?;
            if read == 0 {
                self.signal_eof();
            }
            Ok(read)
        }
    }

    impl BufRead for EofReader {
        fn fill_buf(&mut self) -> io::Result<&[u8]> {
            let signal = self.eof.clone();
            let bytes = self.input.fill_buf()?;
            if bytes.is_empty() {
                let (lock, condition) = &*signal;
                *lock.lock().unwrap() = true;
                condition.notify_all();
            }
            Ok(bytes)
        }

        fn consume(&mut self, amount: usize) {
            self.input.consume(amount);
        }
    }

    impl EofReader {
        fn signal_eof(&self) {
            let (lock, condition) = &*self.eof;
            *lock.lock().unwrap() = true;
            condition.notify_all();
        }
    }

    fn input(contents: &str) -> Cursor<Vec<u8>> {
        Cursor::new(contents.as_bytes().to_vec())
    }

    #[test]
    fn init_precedes_query_and_query_serializes_results() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let writer = SharedWriter::default();
        run_with(
            EventExtension {
                events: events.clone(),
                eof: None,
            },
            input(
                "{\"type\":\"init\",\"settings\":{\"target\":\"en\"}}\n\
                 {\"type\":\"query\",\"id\":7,\"query\":\"hello\",\"mode\":false}\n",
            ),
            writer.clone(),
        );

        assert_eq!(*events.lock().unwrap(), ["init:en", "query:hello:false"]);
        let messages = output(&writer);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["type"], "results");
        assert_eq!(messages[0]["id"], 7);
        assert_eq!(messages[0]["items"][0]["key"], "hello");
    }

    #[test]
    fn queries_in_a_queued_batch_keep_only_the_latest_and_preserve_other_events() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let eof = Arc::new((Mutex::new(false), Condvar::new()));
        let writer = SharedWriter::default();
        let reader = EofReader {
            input: input(
                "{\"type\":\"init\"}\n\
                 {\"type\":\"query\",\"id\":1,\"query\":\"old\",\"mode\":false}\n\
                 {\"type\":\"activate\",\"key\":\"stay\"}\n\
                 {\"type\":\"query\",\"id\":2,\"query\":\"new\",\"mode\":true}\n\
                 {\"type\":\"shown\"}\n",
            ),
            eof: eof.clone(),
        };
        run_with(
            EventExtension {
                events: events.clone(),
                eof: Some(eof),
            },
            reader,
            writer.clone(),
        );

        assert_eq!(
            *events.lock().unwrap(),
            ["init:", "activate:stay", "query:new:true", "shown"]
        );
        let messages = output(&writer);
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0]["type"], "done");
        assert_eq!(messages[0]["effect"], "stay");
        assert_eq!(messages[1]["type"], "results");
        assert_eq!(messages[1]["id"], 2);
    }

    #[test]
    fn activation_effects_are_always_returned() {
        let writer = SharedWriter::default();
        run_with(
            EventExtension {
                events: Arc::new(Mutex::new(Vec::new())),
                eof: None,
            },
            input(
                "{\"type\":\"activate\",\"key\":\"hide\"}\n\
                 {\"type\":\"activate\",\"key\":\"stay\"}\n\
                 {\"type\":\"activate\",\"key\":\"enter\"}\n",
            ),
            writer.clone(),
        );

        let messages = output(&writer);
        assert_eq!(
            messages
                .iter()
                .map(|message| message["effect"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["hide", "stay", "enter"]
        );
    }

    #[test]
    fn alternate_activation_dispatches_and_returns_done() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let writer = SharedWriter::default();
        run_with(
            EventExtension {
                events: events.clone(),
                eof: None,
            },
            input("{\"type\":\"activate\",\"key\":\"copy\",\"alt\":true}\n"),
            writer.clone(),
        );

        assert_eq!(*events.lock().unwrap(), ["activate-alt:copy"]);
        assert_eq!(output(&writer), [json!({"type":"done","effect":"stay"})]);
    }

    #[test]
    fn named_action_dispatches_to_run_action() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let writer = SharedWriter::default();
        run_with(
            EventExtension {
                events: events.clone(),
                eof: None,
            },
            input("{\"type\":\"activate\",\"key\":\"gif\",\"action\":\"copy-file\"}\n"),
            writer.clone(),
        );

        assert_eq!(*events.lock().unwrap(), ["action:gif:copy-file"]);
        assert_eq!(output(&writer), [json!({"type":"done","effect":"hide"})]);
    }

    #[test]
    fn children_serialize_only_when_there_are_any() {
        let plain = serde_json::to_value(Item::new("a", "A")).unwrap();
        assert!(plain.get("children").is_none());
        let parent = Item::new("device", "Headphones").child(Item::new("device/off", "Disconnect"));
        assert_eq!(
            serde_json::to_value(parent).unwrap(),
            json!({
                "key": "device",
                "title": "Headphones",
                "children": [{"key": "device/off", "title": "Disconnect"}],
            })
        );
    }

    #[test]
    fn actions_serialize_with_shortcuts() {
        let item = Item::new("gif", "Cat")
            .add_action(Action::new("copy-link", "Copy link"))
            .add_action(Action::new("copy-file", "Copy GIF").shortcut(Shortcut::ShiftEnter));
        assert_eq!(
            serde_json::to_value(item).unwrap()["actions"],
            json!([
                {"id": "copy-link", "label": "Copy link"},
                {"id": "copy-file", "label": "Copy GIF", "shortcut": "shift+enter"},
            ])
        );
    }

    struct TextExtension;

    impl Extension for TextExtension {
        fn query(&mut self, _query: &str, _mode: bool) -> Vec<Item> {
            Vec::new()
        }

        fn text_targets(&mut self, action: &str, text: &str) -> Vec<Target> {
            vec![Target::new("nl", format!("{action} {text}")).detail("Dutch")]
        }

        fn run_on_text(&mut self, action: &str, text: &str, target: Option<&str>) -> Effect {
            match target {
                Some(target) => Effect::Query(format!("{action}:{target} {text}")),
                None => Effect::Hide,
            }
        }
    }

    #[test]
    fn text_actions_list_targets_and_run_with_and_without_one() {
        let writer = SharedWriter::default();
        run_with(
            TextExtension,
            input(
                "{\"type\":\"text_targets\",\"id\":4,\"action\":\"tr\",\"text\":\"hi\"}\n\
                 {\"type\":\"text_action\",\"action\":\"tr\",\"text\":\"hi\",\"target\":\"nl\"}\n\
                 {\"type\":\"text_action\",\"action\":\"tr\",\"text\":\"hi\"}\n",
            ),
            writer.clone(),
        );

        assert_eq!(
            output(&writer),
            [
                json!({"type":"targets","id":4,"items":[
                    {"key":"nl","title":"tr hi","detail":"Dutch"}
                ]}),
                json!({"type":"done","effect":"query","query":"tr:nl hi"}),
                json!({"type":"done","effect":"hide"}),
            ]
        );
    }

    #[test]
    fn extensions_without_text_actions_answer_with_nothing_to_aim_at() {
        let writer = SharedWriter::default();
        run_with(
            HandleExtension,
            input(
                "{\"type\":\"text_targets\",\"id\":1,\"action\":\"x\",\"text\":\"hi\"}\n\
                 {\"type\":\"text_action\",\"action\":\"x\",\"text\":\"hi\"}\n",
            ),
            writer.clone(),
        );
        assert_eq!(
            output(&writer),
            [
                json!({"type":"targets","id":1,"items":[]}),
                json!({"type":"done","effect":"stay"}),
            ]
        );
    }

    struct HandleExtension;

    impl Extension for HandleExtension {
        fn query(&mut self, _query: &str, _mode: bool) -> Vec<Item> {
            Vec::new()
        }

        fn init(&mut self, _settings: &Value, handle: Handle) {
            handle.changed();
            handle.copy("text", true);
            handle.copy_file("/tmp/preview.gif", "image/gif");
            handle.type_text("typed");
        }
    }

    #[test]
    fn handle_writes_changed_copy_and_type_messages() {
        let writer = SharedWriter::default();
        run_with(
            HandleExtension,
            input("{\"type\":\"init\"}\n"),
            writer.clone(),
        );

        let messages = output(&writer);
        assert_eq!(messages[0]["type"], "changed");
        assert_eq!(messages[1]["type"], "copy");
        assert_eq!(messages[1]["text"], "text");
        assert_eq!(messages[1]["sensitive"], true);
        assert_eq!(messages[2]["path"], "/tmp/preview.gif");
        assert_eq!(messages[2]["mime"], "image/gif");
        assert_eq!(messages[3]["type"], "type");
        assert_eq!(messages[3]["text"], "typed");
    }

    #[test]
    fn invalid_unknown_and_missing_id_messages_are_ignored() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let writer = SharedWriter::default();
        run_with(
            EventExtension {
                events: events.clone(),
                eof: None,
            },
            input(
                "not json\n\
                 {\"type\":\"unknown\"}\n\
                 {\"type\":\"query\",\"query\":\"missing-id\"}\n\
                 {\"type\":\"query\",\"id\":3,\"query\":\"valid\",\"mode\":false}\n",
            ),
            writer.clone(),
        );

        assert_eq!(*events.lock().unwrap(), ["query:valid:false"]);
        let messages = output(&writer);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["id"], 3);
    }

    struct BrokenWriter;

    impl Write for BrokenWriter {
        fn write(&mut self, _bytes: &[u8]) -> io::Result<usize> {
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed"))
        }

        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed"))
        }
    }

    #[test]
    fn broken_output_does_not_panic() {
        run_with(
            EventExtension {
                events: Arc::new(Mutex::new(Vec::new())),
                eof: None,
            },
            input("{\"type\":\"activate\",\"key\":\"hide\"}\n"),
            BrokenWriter,
        );
    }
}
