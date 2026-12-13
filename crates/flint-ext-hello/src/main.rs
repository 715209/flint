use flint_extension::{Action, Effect, Extension, Handle, Item, Value, run};

struct Hello {
    handle: Option<Handle>,
}

impl Extension for Hello {
    fn init(&mut self, _settings: &Value, handle: Handle) {
        self.handle = Some(handle);
    }

    fn query(&mut self, query: &str, mode: bool) -> Vec<Item> {
        if mode {
            let rows = vec![
                Item::new("copy-mode-greeting", "Copy greeting")
                    .detail("Copy text to the clipboard")
                    .kind("Greeting")
                    .add_action(Action::new("copy", "Copy")),
                Item::new("stay", "Stay in Hello")
                    .detail("Keep the launcher open")
                    .kind("Hello"),
            ];
            if query.is_empty() {
                return rows;
            }
            let query = query.to_lowercase();
            return rows
                .into_iter()
                .filter(|item| item.title.to_lowercase().contains(&query))
                .collect();
        }

        if !query.to_lowercase().contains("hello") {
            return Vec::new();
        }
        vec![
            Item::new("hello-result", "Hello from an extension")
                .detail("A live result from the example process")
                .kind("Example")
                .add_action(Action::new("open", "Open"))
                .score(180.0),
            Item::new("copy-search-greeting", "Copy greeting")
                .detail("Copy text to the clipboard")
                .kind("Greeting")
                .add_action(Action::new("copy", "Copy")),
        ]
    }

    // Rows without actions arrive here.
    fn activate(&mut self, _key: &str) -> Effect {
        Effect::Stay
    }

    fn run_action(&mut self, _key: &str, action: &str) -> Effect {
        if action == "copy"
            && let Some(handle) = &self.handle
        {
            handle.copy("Hello from Flint!", false);
        }
        Effect::Stay
    }
}

fn main() {
    run(Hello { handle: None });
}
