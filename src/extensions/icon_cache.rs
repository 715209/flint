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

        let icon = apps::load_extension_icon(name, &self.config);
        self.shared
            .icons
            .lock()
            .expect("extension icon cache lock poisoned")
            .insert(name.to_owned(), icon.clone());
        self.shared
            .requested
            .lock()
            .expect("extension icon request lock poisoned")
            .remove(name);
        self.notify.changed();
        icon
    }
}
