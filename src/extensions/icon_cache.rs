use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

use iced::widget::image;

use crate::apps;
use crate::config::Config;
use crate::grid::grid_metrics;
use crate::providers::{Icon, Notify};

// Above the 50-item page maximum, so one page of results never evicts itself.
const GRID_CACHE_CAPACITY: usize = 64;

#[derive(Clone)]
pub struct IconCache {
    shared: Arc<Shared>,
    grid: Arc<GridShared>,
    config: Config,
    notify: Notify,
}

struct Shared {
    icons: Mutex<HashMap<String, Option<image::Handle>>>,
    requested: Mutex<HashSet<String>>,
}

struct GridShared {
    icons: Mutex<VecDeque<(GridKey, Option<image::Handle>)>>,
    requested: Mutex<HashSet<GridKey>>,
}

#[derive(Clone, Hash, PartialEq, Eq)]
struct GridKey {
    name: String,
    max_edge: u32,
}

impl IconCache {
    pub fn new(config: Config, notify: Notify) -> Self {
        Self {
            shared: Arc::new(Shared {
                icons: Mutex::new(HashMap::new()),
                requested: Mutex::new(HashSet::new()),
            }),
            grid: Arc::new(GridShared {
                icons: Mutex::new(VecDeque::new()),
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

    pub fn get_grid_thumbnail(&self, name: Option<&str>) -> Icon {
        let Some(name) = name else {
            return Icon::None;
        };
        let cell_size = grid_metrics(self.config.width, self.config.max_results).cell_size;
        let max_edge = (cell_size * 2.0).round().max(1.0) as u32;
        let key = GridKey {
            name: name.to_owned(),
            max_edge,
        };
        let cached = take_grid_icon(
            &mut self
                .grid
                .icons
                .lock()
                .expect("grid thumbnail cache lock poisoned"),
            &key,
        );
        if let Some(icon) = cached {
            return icon.map_or(Icon::None, Icon::Image);
        }
        let mut requested = self
            .grid
            .requested
            .lock()
            .expect("grid thumbnail request lock poisoned");
        if !requested.insert(key.clone()) {
            return Icon::None;
        }
        drop(requested);

        let worker_key = key.clone();
        let worker_name = name.to_owned();
        let grid = self.grid.clone();
        let config = self.config.clone();
        let notify = self.notify.clone();
        let thread = std::thread::Builder::new()
            .name("flint-grid-thumbnail".into())
            .spawn(move || {
                let icon = apps::load_extension_grid_icon(&worker_name, &config, max_edge);
                insert_grid_icon(
                    &mut grid
                        .icons
                        .lock()
                        .expect("grid thumbnail cache lock poisoned"),
                    worker_key.clone(),
                    icon,
                );
                grid.requested
                    .lock()
                    .expect("grid thumbnail request lock poisoned")
                    .remove(&worker_key);
                notify.changed();
            });
        if thread.is_err() {
            self.grid
                .requested
                .lock()
                .expect("grid thumbnail request lock poisoned")
                .remove(&key);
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

fn take_grid_icon(
    icons: &mut VecDeque<(GridKey, Option<image::Handle>)>,
    key: &GridKey,
) -> Option<Option<image::Handle>> {
    let index = icons.iter().position(|(cached, _)| cached == key)?;
    let entry = icons.remove(index)?;
    let icon = entry.1.clone();
    icons.push_back(entry);
    Some(icon)
}

fn insert_grid_icon(
    icons: &mut VecDeque<(GridKey, Option<image::Handle>)>,
    key: GridKey,
    icon: Option<image::Handle>,
) {
    icons.retain(|(cached, _)| cached != &key);
    icons.push_back((key, icon));
    while icons.len() > GRID_CACHE_CAPACITY {
        icons.pop_front();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(index: usize) -> GridKey {
        GridKey {
            name: format!("icon-{index}"),
            max_edge: 300,
        }
    }

    #[test]
    fn grid_thumbnail_cache_is_lru_bounded() {
        let mut icons = VecDeque::new();
        for index in 0..GRID_CACHE_CAPACITY {
            insert_grid_icon(&mut icons, key(index), None);
        }

        assert!(take_grid_icon(&mut icons, &key(0)).is_some());
        insert_grid_icon(&mut icons, key(GRID_CACHE_CAPACITY), None);

        assert_eq!(icons.len(), GRID_CACHE_CAPACITY);
        assert!(icons.iter().any(|(cached, _)| cached == &key(0)));
        assert!(!icons.iter().any(|(cached, _)| cached == &key(1)));
    }
}
