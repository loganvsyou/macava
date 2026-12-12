//! Optional TOML config file. Every key is optional; command-line flags
//! override whatever the file sets.

use anyhow::{Context, Result};
use serde::Deserialize;
use std::path::{Path, PathBuf};

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub device: Option<String>,
    pub bar_width: Option<u16>,
    pub gap: Option<u16>,
    pub fps: Option<u32>,
    pub low: Option<f32>,
    pub high: Option<f32>,
    pub monstercat: Option<bool>,
    pub colors: Option<Vec<String>>,
    pub truecolor: Option<bool>,
}

/// `$XDG_CONFIG_HOME/macava/config.toml`, else `~/.config/macava/config.toml`.
pub fn default_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("macava").join("config.toml"))
}

/// Load `path`. A missing file is fine only if the path wasn't asked for.
pub fn load(path: &Path, explicit: bool) -> Result<Config> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !explicit => {
            return Ok(Config::default())
        }
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    toml::from_str(&text).with_context(|| format!("invalid config {}", path.display()))
}

/// Write the commented template, refusing to overwrite an existing file.
pub fn write_template(path: &Path) -> Result<()> {
    if path.exists() {
        anyhow::bail!("{} already exists; edit it or delete it first", path.display());
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    std::fs::write(path, TEMPLATE).with_context(|| format!("writing {}", path.display()))?;
    println!("wrote {}", path.display());
    Ok(())
}

pub const TEMPLATE: &str = r##"# macava config. Command-line flags override these values.
# Delete or comment out a line to use the built-in default.

# Audio source. Leave unset (or "system") to visualize everything the Mac
# plays; otherwise part of an input device name from `macava --list`.
# device = "microphone"

# Bar layout, in terminal columns.
bar_width = 2
gap = 1

# Frequency range shown, in Hz.
low = 50
high = 12000

fps = 60

# Blend each bar into its neighbours (toggle at runtime with `m`).
monstercat = false

# Bar gradient from bottom to top: one colour or more, as #rrggbb.
colors = ["#8ec07c", "#b8bb26", "#fabd2f", "#fe8019", "#fb4934"]

# Other gradients to try:
# colors = ["#89b4fa", "#cba6f7", "#f5c2e7"]             # pastel
# colors = ["#00d4ff", "#7b2ff7", "#f107a3"]             # synthwave
# colors = ["#2e3440", "#5e81ac", "#88c0d0", "#eceff4"]  # nord
# colors = ["#ffffff"]                                    # plain

# 24-bit colour. Unset = detect from $COLORTERM. Set true for terminals like
# iTerm2, Ghostty or kitty if colours look banded; false for Terminal.app.
# truecolor = true
"##;
