use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use iced::widget::image;

use crate::apps;
use crate::config::Config;
use crate::providers::{Icon, Notify};

#[derive(Clone)]
pub struct IconCache {
    shared: Arc<Shared>,
    config: Config,
    notify: Notify,
}

struct Shared {
    icons: Mutex<HashMap<String, Option<image::Handle>>>,
    requested: Mutex<HashSet<String>>,
}

impl IconCache {
    pub fn new(config: Config, notify: Notify) -> Self {
        Self {
            shared: Arc::new(Shared {
                icons: Mutex::new(HashMap::new()),
                requested: Mutex::new(HashSet::new()),
            }),
            config,
            notify,
        }
    }

    pub fn get(&self, name: Option<&str>) -> Icon {
        let Some(name) = name else {
            return Icon::None;
        };
        let loaded = self
            .shared
            .icons
            .lock()
            .expect("extension icon cache lock poisoned")
            .get(name)
            .cloned();
        if let Some(icon) = loaded {
            return icon.map_or(Icon::None, Icon::Image);
        }
        self.resolve(Some(name));
        Icon::None
    }

    pub fn resolve(&self, name: Option<&str>) -> Option<image::Handle> {
        let name = name?;
        if let Some(icon) = self
            .shared
            .icons
            .lock()
            .expect("extension icon cache lock poisoned")
            .get(name)
            .cloned()
        {
            return icon;
        }
        let mut requested = self
            .shared
            .requested
            .lock()
            .expect("extension icon request lock poisoned");
        if !requested.insert(name.to_owned()) {
            return None;
        }
        drop(requested);

        let requested_name = name.to_owned();
        let worker_name = requested_name.clone();
        let shared = self.shared.clone();
        let config = self.config.clone();
        let notify = self.notify.clone();
        let thread = std::thread::Builder::new()
            .name("flint-extension-icon".into())
            .spawn(move || {
                let icon = apps::load_extension_icon(&worker_name, &config);
                shared
                    .icons
                    .lock()
                    .expect("extension icon cache lock poisoned")
                    .insert(worker_name.clone(), icon);
                shared
                    .requested
                    .lock()
                    .expect("extension icon request lock poisoned")
                    .remove(&worker_name);
                notify.changed();
            });
        if thread.is_err() {
            self.shared
                .requested
                .lock()
                .expect("extension icon request lock poisoned")
                .remove(&requested_name);
        }
        None
    }
}
