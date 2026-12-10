//! Optional configuration file: `~/.config/wlgif/config.toml`
//! (honoring `$XDG_CONFIG_HOME`). Currently supports overriding the default
//! output directory. A missing file or key simply falls back to the defaults;
//! a malformed file is reported on stderr and ignored so a bad config never
//! blocks a capture.
//!
//! Resolution order for the capture directory:
//!   1. `output_dir` in the config file
//!   2. `$XDG_PICTURES_DIR`
//!   3. `~/Pictures`

use serde::Deserialize;
use std::path::{Path, PathBuf};

/// Keys the user may set. `#[serde(default)]` makes every field optional, so
/// a partial config (or none at all) works, and new options can be added
/// without breaking existing files.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Directory captures are written to when no explicit `-o` is given.
    /// `~/...` is expanded; relative paths resolve against `$HOME`.
    pub output_dir: Option<String>,
}

/// Where the config file lives: `$XDG_CONFIG_HOME/wlgif/config.toml`,
/// defaulting to `~/.config/wlgif/config.toml`.
pub fn config_path() -> PathBuf {
    let base = std::env::var("XDG_CONFIG_HOME")
        .ok()
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var("HOME")
                .ok()
                .map(|h| Path::new(&h).join(".config"))
        })
        .unwrap_or_else(|| PathBuf::from(".config"));
    base.join("wlgif").join("config.toml")
}

/// Load the config file if present. Missing file yields the defaults; a
/// malformed file is reported and also yields the defaults.
pub fn load() -> Config {
    let path = config_path();
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Config::default();
    };
    match toml::from_str::<Config>(&text) {
        Ok(cfg) => cfg,
        Err(e) => {
            eprintln!("wlgif: ignoring invalid config {}: {e}", path.display());
            Config::default()
        }
    }
}

/// Expand a `~/...` or relative path against `$HOME`; absolute paths pass
/// through unchanged.
fn expand(p: &str) -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_default();
    if let Some(rest) = p.strip_prefix("~/") {
        return Path::new(&home).join(rest);
    }
    let pb = PathBuf::from(p);
    if pb.is_absolute() {
        pb
    } else {
        Path::new(&home).join(pb)
    }
}

/// The XDG pictures directory: `$XDG_PICTURES_DIR` if set, else `~/Pictures`
/// (the XDG name is the literal `Pictures`, never localized).
pub fn pictures_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("XDG_PICTURES_DIR")
        && !dir.is_empty()
    {
        return PathBuf::from(dir);
    }
    std::env::var("HOME")
        .map(|home| Path::new(&home).join("Pictures"))
        .unwrap_or_else(|_| PathBuf::from("Pictures"))
}

/// The directory captures go to: config `output_dir` wins, then
/// `$XDG_PICTURES_DIR`, then `~/Pictures`.
pub fn output_dir() -> PathBuf {
    if let Some(dir) = load()
        .output_dir
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        return expand(dir);
    }
    pictures_dir()
}

/// A fresh default capture path: `<output_dir>/output_<YYYYmmdd_HHMMSS>.<ext>`.
/// Call this at *capture start* (not app start) so back-to-back captures each
/// land in their own file instead of overwriting one name.
pub fn default_output(ext: &str) -> PathBuf {
    output_dir().join(format!("output_{ts}.{ext}", ts = timestamp_now()))
}

/// Create the parent directory of `path` (and any missing ancestors) so a
/// capture into a not-yet-existing folder still succeeds. A bare filename
/// (no parent) is a no-op.
pub fn ensure_output_parent(path: &Path) -> std::io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    Ok(())
}

fn timestamp_now() -> String {
    use time::format_description;
    let fmt = format_description::parse_borrowed::<3>("[year][month][day]_[hour][minute][second]")
        .expect("static format string is valid");
    let now = time::OffsetDateTime::now_local().unwrap_or_else(|_| time::OffsetDateTime::now_utc());
    now.format(&fmt).unwrap_or_else(|_| "unknown".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_output_dir_from_toml() {
        let cfg: Config = toml::from_str(r#"output_dir = "~/Videos/demos""#).unwrap();
        assert_eq!(cfg.output_dir.as_deref(), Some("~/Videos/demos"));
    }

    #[test]
    fn empty_config_yields_defaults() {
        let cfg: Config = toml::from_str("").unwrap();
        assert_eq!(cfg.output_dir, None);
    }

    #[test]
    fn env_dependent_path_resolution() {
        // expand() and output_dir() read process env; a scratch HOME +
        // XDG_CONFIG_HOME is set for the whole test so nothing races it.
        let home = std::env::temp_dir().join("wlgif-cfg-test-home");
        let _ = std::fs::create_dir_all(&home);
        let xdg = std::env::temp_dir().join("wlgif-cfg-test-xdg");
        let _ = std::fs::create_dir_all(xdg.join("wlgif"));
        std::fs::write(
            xdg.join("wlgif").join("config.toml"),
            "output_dir = \"captures\"\n",
        )
        .unwrap();
        // Edition 2024 makes env mutation unsafe; this test owns the vars
        // for its whole run, so the block is safe.
        unsafe {
            std::env::set_var("HOME", &home);
            std::env::set_var("XDG_CONFIG_HOME", &xdg);
            std::env::remove_var("XDG_PICTURES_DIR");
        }

        assert_eq!(expand("~/a/b"), home.join("a/b"));
        assert_eq!(expand("c/d"), home.join("c/d"));
        assert_eq!(expand("/abs/path"), PathBuf::from("/abs/path"));

        // A relative config dir resolves against $HOME and beats ~/Pictures.
        assert_eq!(output_dir(), home.join("captures"));
        // default_output lands a timestamped name in that directory.
        let p = default_output("gif");
        assert_eq!(p.parent().unwrap(), home.join("captures"));
        assert!(
            p.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("output_")
        );
        assert!(p.to_string_lossy().ends_with(".gif"));

        unsafe {
            std::env::remove_var("HOME");
            std::env::remove_var("XDG_CONFIG_HOME");
        }
    }
}
