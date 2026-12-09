use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;

#[derive(Debug, Serialize, Deserialize)]
pub struct Config {
    pub browser: BrowserConfig,
    pub monitoring: MonitoringConfig,
    pub timeouts: TimeoutConfig,
    pub backgrounds: BackgroundConfig,
    pub files: FileConfig,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct BrowserConfig {
    pub executable: String,
    /// Extra arguments passed to the browser before the URL.
    #[serde(default = "default_browser_args")]
    pub args: Vec<String>,
    pub url: String,
    pub process_name: String,
}

/// Open Chrome in the existing signed-in "Default" profile (so Google keeps
/// the watch history) and suppress the "Restore pages?" bubble so only the
/// supplied URL is shown.
pub fn default_browser_args() -> Vec<String> {
    vec![
        "--profile-directory=Default".to_string(),
        "--disable-session-crashed-bubble".to_string(),
    ]
}

#[derive(Debug, Serialize, Deserialize)]
pub struct MonitoringConfig {
    pub check_frequency_seconds: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct TimeoutConfig {
    pub blacklist_timeout_minutes: u64,
    pub bathroom_break_minutes: u64,
    pub bathroom_break_interval_hours: u64,
    #[serde(default = "default_grace_retries")]
    pub grace_retries: u32,
    #[serde(default = "default_hard_lock_minutes")]
    pub hard_lock_minutes: u64,
    #[serde(default = "default_retry_reset_minutes")]
    pub retry_reset_minutes: u64,
    /// Minutes away from the browser (closed, machine asleep or off) after
    /// which the browser-use count toward the next break starts over.
    #[serde(default = "default_bathroom_break_reset_minutes")]
    pub bathroom_break_reset_minutes: u64,
}

fn default_bathroom_break_reset_minutes() -> u64 {
    20
}

fn default_grace_retries() -> u32 {
    3
}

fn default_hard_lock_minutes() -> u64 {
    40
}

fn default_retry_reset_minutes() -> u64 {
    20
}

#[derive(Debug, Serialize, Deserialize)]
pub struct BackgroundConfig {
    pub normal: String,
    pub blocked: String,
    pub bathroom_break: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct FileConfig {
    pub blacklist: String,
    pub whitelist: String,
    pub state_file: String,
    #[serde(default = "default_log_file")]
    pub log_file: String,
    #[serde(default = "default_titles_file")]
    pub titles_file: String,
}

fn default_log_file() -> String {
    format!("{}/inappropriate-video-handler/ivh.log", xdg_cache_dir())
}

fn default_titles_file() -> String {
    format!(
        "{}/inappropriate-video-handler/window-titles.txt",
        xdg_cache_dir()
    )
}

impl Default for Config {
    fn default() -> Self {
        Config {
            browser: BrowserConfig {
                executable: "google-chrome-stable".to_string(),
                args: default_browser_args(),
                url: "https://www.youtube.com".to_string(),
                process_name: "chrome".to_string(),
            },
            monitoring: MonitoringConfig {
                check_frequency_seconds: 60,
            },
            timeouts: TimeoutConfig {
                blacklist_timeout_minutes: 1,
                bathroom_break_minutes: 5,
                bathroom_break_interval_hours: 2,
                grace_retries: 3,
                hard_lock_minutes: 40,
                retry_reset_minutes: 20,
                bathroom_break_reset_minutes: 20,
            },
            backgrounds: BackgroundConfig {
                normal: format!(
                    "{}/inappropriate-video-handler/wallpaper/normal.jpg",
                    xdg_config_dir()
                ),
                blocked: format!(
                    "{}/inappropriate-video-handler/wallpaper/blocked.jpg",
                    xdg_config_dir()
                ),
                bathroom_break: format!(
                    "{}/inappropriate-video-handler/wallpaper/bathroom.jpg",
                    xdg_config_dir()
                ),
            },
            files: FileConfig {
                blacklist: format!(
                    "{}/inappropriate-video-handler/BlackList.txt",
                    xdg_config_dir()
                ),
                whitelist: format!(
                    "{}/inappropriate-video-handler/WhiteList.txt",
                    xdg_config_dir()
                ),
                state_file: format!("{}/inappropriate-video-handler/state.json", xdg_cache_dir()),
                log_file: format!("{}/inappropriate-video-handler/ivh.log", xdg_cache_dir()),
                titles_file: format!(
                    "{}/inappropriate-video-handler/window-titles.txt",
                    xdg_cache_dir()
                ),
            },
        }
    }
}

fn xdg_config_dir() -> String {
    std::env::var("XDG_CONFIG_HOME").unwrap_or_else(|_| {
        std::env::var("HOME")
            .map(|h| format!("{}/.config", h))
            .unwrap_or_else(|_| "~/.config".to_string())
    })
}

fn xdg_cache_dir() -> String {
    std::env::var("XDG_CACHE_HOME").unwrap_or_else(|_| {
        std::env::var("HOME")
            .map(|h| format!("{}/.cache", h))
            .unwrap_or_else(|_| "~/.cache".to_string())
    })
}

fn expand_tilde(path: String) -> String {
    if let Some(rest) = path.strip_prefix("~/")
        && let Ok(home) = std::env::var("HOME")
    {
        return format!("{}/{}", home, rest);
    }
    path
}

impl Config {
    pub fn load<P: AsRef<Path>>(path: P) -> Result<Self> {
        let content = fs::read_to_string(path)?;
        let mut config: Config = serde_yaml_ng::from_str(&content)?;
        config.backgrounds.normal = expand_tilde(config.backgrounds.normal);
        config.backgrounds.blocked = expand_tilde(config.backgrounds.blocked);
        config.backgrounds.bathroom_break = expand_tilde(config.backgrounds.bathroom_break);
        config.files.blacklist = expand_tilde(config.files.blacklist);
        config.files.whitelist = expand_tilde(config.files.whitelist);
        config.files.state_file = expand_tilde(config.files.state_file);
        config.files.log_file = expand_tilde(config.files.log_file);
        config.files.titles_file = expand_tilde(config.files.titles_file);
        Ok(config)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::NamedTempFile;

    #[test]
    fn test_config_default() {
        let config = Config::default();

        assert_eq!(config.browser.executable, "google-chrome-stable");
        assert_eq!(config.browser.url, "https://www.youtube.com");
        assert_eq!(config.browser.process_name, "chrome");
        assert_eq!(
            config.browser.args,
            vec![
                "--profile-directory=Default",
                "--disable-session-crashed-bubble"
            ]
        );
        assert_eq!(config.monitoring.check_frequency_seconds, 60);
        assert_eq!(config.timeouts.blacklist_timeout_minutes, 1);
        assert_eq!(config.timeouts.bathroom_break_minutes, 5);
        assert_eq!(config.timeouts.bathroom_break_interval_hours, 2);
        assert_eq!(config.timeouts.bathroom_break_reset_minutes, 20);
        assert_eq!(
            config.backgrounds.normal,
            format!(
                "{}/inappropriate-video-handler/wallpaper/normal.jpg",
                xdg_config_dir()
            )
        );
        assert_eq!(
            config.backgrounds.blocked,
            format!(
                "{}/inappropriate-video-handler/wallpaper/blocked.jpg",
                xdg_config_dir()
            )
        );
        assert_eq!(
            config.backgrounds.bathroom_break,
            format!(
                "{}/inappropriate-video-handler/wallpaper/bathroom.jpg",
                xdg_config_dir()
            )
        );
        assert_eq!(
            config.files.blacklist,
            format!(
                "{}/inappropriate-video-handler/BlackList.txt",
                xdg_config_dir()
            )
        );
        assert_eq!(
            config.files.whitelist,
            format!(
                "{}/inappropriate-video-handler/WhiteList.txt",
                xdg_config_dir()
            )
        );
        assert_eq!(
            config.files.state_file,
            format!("{}/inappropriate-video-handler/state.json", xdg_cache_dir())
        );
        assert_eq!(
            config.files.log_file,
            format!("{}/inappropriate-video-handler/ivh.log", xdg_cache_dir())
        );
        assert_eq!(
            config.files.titles_file,
            format!(
                "{}/inappropriate-video-handler/window-titles.txt",
                xdg_cache_dir()
            )
        );
    }

    #[test]
    fn test_config_load_valid_yaml() {
        let yaml_content = r#"
browser:
  executable: "chromium"
  url: "https://example.com"
  process_name: "chromium"

monitoring:
  check_frequency_seconds: 30

timeouts:
  blacklist_timeout_minutes: 15
  bathroom_break_minutes: 5
  bathroom_break_interval_hours: 2

backgrounds:
  normal: "/test/normal.png"
  blocked: "/test/blocked.png"
  bathroom_break: "/test/break.png"

files:
  blacklist: "test_blacklist.txt"
  whitelist: "test_whitelist.txt"
  state_file: "/test/state.json"
"#;

        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(yaml_content.as_bytes()).unwrap();

        let config = Config::load(temp_file.path()).unwrap();

        assert_eq!(config.browser.executable, "chromium");
        assert_eq!(config.browser.url, "https://example.com");
        assert_eq!(config.browser.process_name, "chromium");
        // `args` omitted from the YAML falls back to the signed-in-profile defaults.
        assert_eq!(config.browser.args, default_browser_args());
        assert_eq!(config.monitoring.check_frequency_seconds, 30);
        assert_eq!(config.timeouts.blacklist_timeout_minutes, 15);
        assert_eq!(config.timeouts.bathroom_break_minutes, 5);
        assert_eq!(config.timeouts.bathroom_break_interval_hours, 2);
        assert_eq!(config.timeouts.bathroom_break_reset_minutes, 20);
        assert_eq!(config.backgrounds.normal, "/test/normal.png");
        assert_eq!(config.backgrounds.blocked, "/test/blocked.png");
        assert_eq!(config.backgrounds.bathroom_break, "/test/break.png");
        assert_eq!(config.files.blacklist, "test_blacklist.txt");
        assert_eq!(config.files.whitelist, "test_whitelist.txt");
        assert_eq!(config.files.state_file, "/test/state.json");
    }

    #[test]
    fn test_config_load_invalid_yaml() {
        let invalid_yaml = "invalid: yaml: content: [";

        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(invalid_yaml.as_bytes()).unwrap();

        let result = Config::load(temp_file.path());
        assert!(result.is_err());
    }

    #[test]
    fn test_config_load_nonexistent_file() {
        let result = Config::load("/nonexistent/path/config.yaml");
        assert!(result.is_err());
    }

    #[test]
    fn test_config_load_incomplete_yaml() {
        let incomplete_yaml = r#"
browser:
  executable: "google-chrome-stable"
"#;

        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(incomplete_yaml.as_bytes()).unwrap();

        let result = Config::load(temp_file.path());
        assert!(result.is_err());
    }

    #[test]
    fn test_config_load_explicit_browser_args() {
        let yaml = r#"
browser:
  executable: "chromium"
  args: ["--profile-directory=Profile 1"]
  url: "https://example.com"
  process_name: "chromium"
monitoring:
  check_frequency_seconds: 30
timeouts:
  blacklist_timeout_minutes: 15
  bathroom_break_minutes: 5
  bathroom_break_interval_hours: 2
backgrounds:
  normal: "/n.png"
  blocked: "/b.png"
  bathroom_break: "/x.png"
files:
  blacklist: "b.txt"
  whitelist: "w.txt"
  state_file: "/s.json"
"#;
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(yaml.as_bytes()).unwrap();
        let config = Config::load(temp_file.path()).unwrap();
        assert_eq!(config.browser.args, vec!["--profile-directory=Profile 1"]);

        // An explicit empty list disables the extra arguments.
        let yaml_empty = yaml.replace(r#"["--profile-directory=Profile 1"]"#, "[]");
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(yaml_empty.as_bytes()).unwrap();
        let config = Config::load(temp_file.path()).unwrap();
        assert!(config.browser.args.is_empty());
    }

    #[test]
    fn test_browser_config_fields() {
        let config = BrowserConfig {
            executable: "test_browser".to_string(),
            args: vec!["--a".to_string()],
            url: "https://test.com".to_string(),
            process_name: "test_process".to_string(),
        };

        assert_eq!(config.executable, "test_browser");
        assert_eq!(config.url, "https://test.com");
        assert_eq!(config.process_name, "test_process");
    }

    #[test]
    fn test_monitoring_config_fields() {
        let config = MonitoringConfig {
            check_frequency_seconds: 120,
        };

        assert_eq!(config.check_frequency_seconds, 120);
    }

    #[test]
    fn test_timeout_config_fields() {
        let config = TimeoutConfig {
            blacklist_timeout_minutes: 20,
            bathroom_break_minutes: 15,
            bathroom_break_interval_hours: 4,
            grace_retries: 3,
            hard_lock_minutes: 40,
            retry_reset_minutes: 20,
            bathroom_break_reset_minutes: 30,
        };

        assert_eq!(config.blacklist_timeout_minutes, 20);
        assert_eq!(config.bathroom_break_minutes, 15);
        assert_eq!(config.bathroom_break_interval_hours, 4);
        assert_eq!(config.bathroom_break_reset_minutes, 30);
    }

    #[test]
    fn test_background_config_fields() {
        let config = BackgroundConfig {
            normal: "/path/normal.jpg".to_string(),
            blocked: "/path/blocked.jpg".to_string(),
            bathroom_break: "/path/break.jpg".to_string(),
        };

        assert_eq!(config.normal, "/path/normal.jpg");
        assert_eq!(config.blocked, "/path/blocked.jpg");
        assert_eq!(config.bathroom_break, "/path/break.jpg");
    }

    #[test]
    fn test_file_config_fields() {
        let config = FileConfig {
            blacklist: "test_blacklist.txt".to_string(),
            whitelist: "test_whitelist.txt".to_string(),
            state_file: "/test/state.json".to_string(),
            log_file: "/test/ivh.log".to_string(),
            titles_file: "/test/window-titles.txt".to_string(),
        };

        assert_eq!(config.blacklist, "test_blacklist.txt");
        assert_eq!(config.whitelist, "test_whitelist.txt");
        assert_eq!(config.state_file, "/test/state.json");
        assert_eq!(config.log_file, "/test/ivh.log");
        assert_eq!(config.titles_file, "/test/window-titles.txt");
    }
}
