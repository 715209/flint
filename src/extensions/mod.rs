mod host;
mod icon_cache;
pub mod manifest;
mod provider;

use crate::config::Config;
use crate::providers::{Notify, Provider};

use self::icon_cache::IconCache;
use self::provider::ExtensionProvider;
pub(crate) use self::provider::intern;

pub fn load(notify: Notify, config: &Config) -> Vec<Box<dyn Provider>> {
    let icons = IconCache::new(config.clone(), notify.clone());
    manifest::discover(&manifest::discovery_dirs(), &config.extensions)
        .into_iter()
        .map(|manifest| {
            Box::new(ExtensionProvider::new(
                manifest,
                notify.clone(),
                icons.clone(),
            )) as Box<dyn Provider>
        })
        .collect()
}
