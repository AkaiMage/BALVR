use app_dirs2::{AppDataType, AppInfo};
use balvr_common::{error, info};
use rand::RngExt;
use serde::{Deserialize, Serialize};
use std::{fs, path::PathBuf};

fn config_path() -> PathBuf {
    app_dirs2::app_root(
        AppDataType::UserConfig,
        &AppInfo {
            name: "BALVR Client",
            author: "BALVR",
        },
    )
    .unwrap()
    .join("session.json")
}

pub fn pipeline_cache_path() -> Option<PathBuf> {
    app_dirs2::app_root(
        AppDataType::UserCache,
        &AppInfo {
            name: "BALVR Client",
            author: "BALVR",
        },
    )
    .ok()
    .map(|dir| dir.join("vk_pipeline_cache.bin"))
}

#[derive(Serialize, Deserialize)]
pub struct Config {
    pub hostname: String,
    pub protocol_id: String,
}

impl Default for Config {
    fn default() -> Self {
        let mut rng = rand::rng();

        Self {
            hostname: format!(
                "{}{}{}{}.client.local.",
                rng.random_range(0..10),
                rng.random_range(0..10),
                rng.random_range(0..10),
                rng.random_range(0..10),
            ),
            protocol_id: balvr_common::protocol_id(),
        }
    }
}

impl Config {
    pub fn load() -> Self {
        if let Ok(config_string) = fs::read_to_string(config_path()) {
            // Failure happens if the Config signature changed between versions.
            // todo: recover data from mismatched Config signature. low priority
            if let Ok(config) = serde_json::from_str(&config_string) {
                return config;
            } else {
                info!("Error parsing BALVR config. Using default");
            }
        } else {
            info!("Error reading BALVR config. Using default");
        }

        let config = Config::default();
        config.store();

        config
    }

    pub fn store(&self) {
        let config_string = serde_json::to_string(self).unwrap();
        if let Err(e) = fs::write(config_path(), config_string) {
            error!("Error writing BALVR config: {e}")
        }
    }
}
