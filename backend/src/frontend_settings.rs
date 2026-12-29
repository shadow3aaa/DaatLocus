//! Translation of `DL.Runtime.FrontendSettings` and its SQLite boundary.

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use std::path::Path;
#[cfg(not(target_family = "wasm"))]
use std::{fs, io::ErrorKind};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ThemeMode {
    #[default]
    System,
    Light,
    Dark,
}

impl ThemeMode {
    fn tag(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }

    fn from_tag(tag: &str) -> Option<Self> {
        match tag {
            "system" => Some(Self::System),
            "light" => Some(Self::Light),
            "dark" => Some(Self::Dark),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrontendSettings {
    pub theme_mode: ThemeMode,
    /// Packed sRGB `0xRRGGBB`, without alpha.
    pub monet_seed: u32,
    pub chat_font_size_dp: u32,
    pub show_user_avatar: bool,
    pub show_agent_avatar: bool,
    pub wrap_code_blocks: bool,
}

impl Default for FrontendSettings {
    fn default() -> Self {
        Self {
            theme_mode: ThemeMode::System,
            monet_seed: 0x3E5D9A,
            chat_font_size_dp: 16,
            show_user_avatar: false,
            show_agent_avatar: true,
            wrap_code_blocks: true,
        }
    }
}

/// Unspecified fields keep their current value. A patch commits as one unit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FrontendSettingsUpdate {
    pub theme_mode: Option<ThemeMode>,
    pub monet_seed: Option<u32>,
    pub chat_font_size_dp: Option<u32>,
    pub show_user_avatar: Option<bool>,
    pub show_agent_avatar: Option<bool>,
    pub wrap_code_blocks: Option<bool>,
}

impl FrontendSettings {
    pub(crate) fn apply(self, patch: FrontendSettingsUpdate) -> Result<Self> {
        Self {
            theme_mode: patch.theme_mode.unwrap_or(self.theme_mode),
            monet_seed: patch.monet_seed.unwrap_or(self.monet_seed),
            chat_font_size_dp: patch.chat_font_size_dp.unwrap_or(self.chat_font_size_dp),
            show_user_avatar: patch.show_user_avatar.unwrap_or(self.show_user_avatar),
            show_agent_avatar: patch.show_agent_avatar.unwrap_or(self.show_agent_avatar),
            wrap_code_blocks: patch.wrap_code_blocks.unwrap_or(self.wrap_code_blocks),
        }
        .validated()
    }

    fn validated(self) -> Result<Self> {
        ensure!(
            self.monet_seed <= 0xFF_FF_FF,
            "The Monet seed must be a 24-bit RGB color"
        );
        ensure!(
            (12..=28).contains(&self.chat_font_size_dp),
            "Chat font size must be between 12 and 28 dp"
        );
        Ok(self)
    }
}

pub(crate) const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS frontend_settings(
        singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
        theme_mode TEXT NOT NULL CHECK(theme_mode IN ('system', 'light', 'dark')),
        monet_seed INTEGER NOT NULL CHECK(monet_seed BETWEEN 0 AND 16777215),
        chat_font_size_dp INTEGER NOT NULL CHECK(chat_font_size_dp BETWEEN 12 AND 28),
        show_user_avatar INTEGER NOT NULL CHECK(show_user_avatar IN (0, 1)),
        show_agent_avatar INTEGER NOT NULL CHECK(show_agent_avatar IN (0, 1)),
        wrap_code_blocks INTEGER NOT NULL CHECK(wrap_code_blocks IN (0, 1))
    ) STRICT;";

pub(crate) fn load(db: &Connection, disk: Option<&Path>) -> Result<FrontendSettings> {
    let Some(dir) = disk else {
        return Ok(FrontendSettings::default());
    };
    let row = db
        .query_row(
            "SELECT theme_mode, monet_seed, chat_font_size_dp, show_user_avatar,
                show_agent_avatar, wrap_code_blocks FROM frontend_settings WHERE singleton = 1",
            [],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )
        .optional()
        .context("Failed to read frontend settings")?;
    if let Some((
        mode,
        monet_seed,
        chat_font_size_dp,
        show_user_avatar,
        show_agent_avatar,
        wrap_code_blocks,
    )) = row
    {
        return FrontendSettings {
            theme_mode: ThemeMode::from_tag(&mode).context("Invalid stored theme mode")?,
            monet_seed,
            chat_font_size_dp,
            show_user_avatar,
            show_agent_avatar,
            wrap_code_blocks,
        }
        .validated();
    }

    // Until the first settings commit, an older app can still edit this file.
    #[cfg(not(target_family = "wasm"))]
    let legacy = match fs::read(dir.join("appearance-mode")) {
        Ok(bytes) => std::str::from_utf8(&bytes)
            .ok()
            .and_then(|text| ThemeMode::from_tag(text.trim_matches([' ', '\t', '\r', '\n']))),
        Err(err) if err.kind() == ErrorKind::NotFound => None,
        Err(err) => return Err(err).context("Failed to read legacy appearance-mode"),
    };
    #[cfg(target_family = "wasm")]
    let legacy = {
        let _ = dir;
        crate::web_vfs::read_config_file("appearance-mode").and_then(|bytes| {
            std::str::from_utf8(&bytes)
                .ok()
                .and_then(|text| ThemeMode::from_tag(text.trim_matches([' ', '\t', '\r', '\n'])))
        })
    };
    let mut settings = FrontendSettings::default();
    if let Some(mode) = legacy {
        settings.theme_mode = mode;
    }
    Ok(settings)
}

pub(crate) fn commit(db: &mut Connection, next: FrontendSettings) -> Result<()> {
    let tx = db.transaction()?;
    tx.execute(
        "INSERT INTO frontend_settings VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(singleton) DO UPDATE SET
            theme_mode = excluded.theme_mode,
            monet_seed = excluded.monet_seed,
            chat_font_size_dp = excluded.chat_font_size_dp,
            show_user_avatar = excluded.show_user_avatar,
            show_agent_avatar = excluded.show_agent_avatar,
            wrap_code_blocks = excluded.wrap_code_blocks",
        params![
            next.theme_mode.tag(),
            next.monet_seed,
            next.chat_font_size_dp,
            next.show_user_avatar,
            next.show_agent_avatar,
            next.wrap_code_blocks,
        ],
    )?;
    tx.commit()?;
    Ok(())
}
