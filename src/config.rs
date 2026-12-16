// Application configuration: load/save TOML, defaults, paths.

use log::{error, warn};
use serde::{Deserialize, Serialize};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::Storage::FileSystem::{
    FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE, FindCloseChangeNotification,
    FindFirstChangeNotificationW, FindNextChangeNotification,
};
use windows::Win32::System::Threading::WaitForSingleObject;
use windows::core::PCWSTR;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub ad_block_banner: bool,
    pub ad_block_popup: bool,
    pub auto_start: bool,
    pub check_update: bool,
    pub auto_install_updates: bool,
    pub poll_interval_ms: u64,
    pub startup_delay_ms: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            ad_block_banner: true,
            ad_block_popup: true,
            auto_start: false,
            check_update: true,
            auto_install_updates: false,
            poll_interval_ms: 1000,
            startup_delay_ms: 1000,
        }
    }
}

pub fn config_dir() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("cleankakao")
}

fn config_path() -> PathBuf {
    config_dir().join("config.toml")
}

pub struct ConfigChanges(HANDLE);

impl ConfigChanges {
    pub fn watch(directory: &Path) -> Option<Self> {
        let path: Vec<u16> = directory.as_os_str().encode_wide().chain([0]).collect();
        // SAFETY: The directory path is a null-terminated UTF-16 buffer valid for the call.
        unsafe {
            FindFirstChangeNotificationW(
                PCWSTR(path.as_ptr()),
                false,
                FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_LAST_WRITE,
            )
        }
        .ok()
        .map(Self)
    }

    pub fn wait(&self, timeout_ms: u32) -> Option<bool> {
        // SAFETY: The worker exclusively owns this notification handle while waiting.
        match unsafe { WaitForSingleObject(self.0, timeout_ms) } {
            WAIT_TIMEOUT => Some(false),
            WAIT_OBJECT_0 => {
                // Rearm before reloading so writes during the read are also noticed.
                // SAFETY: This is the same live handle returned by the watch call.
                unsafe { FindNextChangeNotification(self.0) }.ok()?;
                Some(true)
            }
            _ => None,
        }
    }
}

impl Drop for ConfigChanges {
    fn drop(&mut self) {
        // SAFETY: This guard closes its owned notification handle exactly once.
        let _ = unsafe { FindCloseChangeNotification(self.0) };
    }
}

impl Config {
    pub fn load() -> Self {
        let path = config_path();
        Self::load_from_path(&path)
    }

    pub fn load_from_path(path: &Path) -> Self {
        if !path.exists() {
            let cfg = Self::default();
            if let Err(e) = cfg.save_to_path(path) {
                warn!(
                    "failed to write default config to {}: {}",
                    path.display(),
                    e
                );
            }
            return cfg;
        }

        match std::fs::read_to_string(&path) {
            Ok(contents) => match toml::from_str::<Config>(&contents) {
                Ok(cfg) => cfg,
                Err(e) => {
                    error!(
                        "failed to parse config {}: {} — using defaults",
                        path.display(),
                        e
                    );
                    Self::default()
                }
            },
            Err(e) => {
                error!(
                    "failed to read config {}: {} — using defaults",
                    path.display(),
                    e
                );
                Self::default()
            }
        }
    }

    pub fn save(&self) -> std::io::Result<()> {
        let path = config_path();
        self.save_to_path(&path)
    }

    pub fn save_to_path(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }

        let contents = toml::to_string_pretty(self)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        std::fs::write(path, contents)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directory_notification_detects_an_existing_config_write() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.toml");
        Config::default().save_to_path(&path).unwrap();
        let watch = ConfigChanges::watch(directory.path()).unwrap();
        assert_eq!(watch.wait(0), Some(false));

        let edited = Config {
            auto_start: true,
            ..Config::default()
        };
        edited.save_to_path(&path).unwrap();
        assert_eq!(watch.wait(2_000), Some(true));
        assert!(Config::load_from_path(&path).auto_start);
    }
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn missing_config_writes_defaults() {
        let (_dir, path) = temp_config_path("missing");

        let loaded = Config::load_from_path(&path);

        assert_eq!(loaded, Config::default());
        assert!(path.exists());
        assert_eq!(Config::load_from_path(&path), Config::default());
    }

    #[test]
    fn partial_config_uses_defaults_for_missing_fields() {
        let (_dir, path) = temp_config_path("partial");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"
ad_block_banner = false
auto_start = true
"#,
        )
        .unwrap();

        let loaded = Config::load_from_path(&path);

        assert!(!loaded.ad_block_banner);
        assert!(loaded.ad_block_popup);
        assert!(loaded.auto_start);
        assert!(loaded.check_update);
        assert!(!loaded.auto_install_updates);
        assert_eq!(loaded.poll_interval_ms, 1000);
        assert_eq!(loaded.startup_delay_ms, 1000);
    }

    #[test]
    fn invalid_config_falls_back_to_defaults() {
        let (_dir, path) = temp_config_path("invalid");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "ad_block_banner = nope").unwrap();

        assert_eq!(Config::load_from_path(&path), Config::default());
    }

    #[test]
    fn save_to_path_round_trips() {
        let (_dir, path) = temp_config_path("roundtrip");
        let cfg = Config {
            ad_block_banner: false,
            ad_block_popup: false,
            auto_start: true,
            check_update: false,
            auto_install_updates: true,
            poll_interval_ms: 2500,
            startup_delay_ms: 1500,
        };

        cfg.save_to_path(&path).unwrap();

        assert_eq!(Config::load_from_path(&path), cfg);
    }

    fn temp_config_path(label: &str) -> (TempDir, PathBuf) {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "cleankakao-config-test-{}-{label}-{unique}",
            std::process::id()
        ));
        let path = dir.join("config.toml");
        (TempDir(dir), path)
    }

    struct TempDir(PathBuf);

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}
