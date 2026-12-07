use super::{APP, LegacyMcpRoute, MCP_FILE, Secret, SecretEdit, secret};
use anyhow::{Context, Result};
use dl_backend::{Backend, McpConfig, McpConfigStore};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::PathBuf, sync::Mutex};

pub(crate) struct Storage {
    path: Option<PathBuf>,
    memory: Mutex<Option<McpConfig>>,
}

#[derive(Deserialize, Serialize)]
struct Saved {
    route: McpConfig,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    credential: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum OnDisk {
    Current(Saved),
    Legacy(LegacyMcpRoute),
}

impl Storage {
    pub(crate) fn new(dir: Option<PathBuf>) -> Self {
        Self {
            path: dir.map(|dir| dir.join(MCP_FILE)),
            memory: Mutex::new(None),
        }
    }
}

fn read(path: &std::path::Path) -> Result<Option<OnDisk>> {
    match std::fs::read(path) {
        Ok(bytes) => {
            Ok(Some(serde_json::from_slice(&bytes).map_err(|_| {
                anyhow::anyhow!("Invalid MCP configuration file")
            })?))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

impl McpConfigStore for Storage {
    fn load(&self) -> Result<Option<McpConfig>> {
        let Some(path) = &self.path else {
            return Ok(self.memory.lock().unwrap().clone());
        };
        match read(path)? {
            None => Ok(None),
            Some(OnDisk::Legacy(LegacyMcpRoute::Stdio { program, args })) => {
                Ok(Some(McpConfig::Stdio {
                    program,
                    args,
                    env: Default::default(),
                }))
            }
            Some(OnDisk::Legacy(LegacyMcpRoute::Http { endpoint, token })) => {
                Ok(Some(McpConfig::Http {
                    endpoint,
                    bearer: if token {
                        secret(APP, Secret::Mcp)?
                    } else {
                        None
                    },
                    headers: Default::default(),
                }))
            }
            Some(OnDisk::Current(mut saved)) => {
                if let Some(id) = saved.credential {
                    credential::read(&id, &mut saved.route)?;
                }
                Ok(Some(saved.route))
            }
        }
    }

    fn save(&self, config: Option<&McpConfig>) -> Result<()> {
        use std::io::Write as _;

        let Some(path) = &self.path else {
            *self.memory.lock().unwrap() = config.cloned();
            return Ok(());
        };
        let previous = read(path).ok().flatten();
        if let Some(config) = config {
            let dir = path
                .parent()
                .context("MCP configuration directory is missing")?;
            let mut file = tempfile::Builder::new()
                .prefix("mcp-")
                .rand_bytes(24)
                .tempfile_in(dir)?;
            let mut route = config.clone();
            let id = file
                .path()
                .file_name()
                .and_then(|name| name.to_str())
                .context("Invalid MCP credential ID")?;
            let credential = credential::write(id, &mut route)?;
            let saved = Saved { route, credential };
            let result = (|| -> Result<()> {
                serde_json::to_writer_pretty(&mut file, &saved)?;
                file.flush()?;
                file.as_file().sync_all()?;
                file.persist(path).map_err(|error| error.error)?;
                Ok(())
            })();
            if let Err(error) = result {
                if let Some(id) = saved.credential {
                    credential::remove(&id);
                }
                return Err(error);
            }
        } else if let Err(error) = std::fs::remove_file(path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            return Err(error.into());
        }
        match previous {
            Some(OnDisk::Current(Saved {
                credential: Some(id),
                ..
            })) => credential::remove(&id),
            Some(OnDisk::Legacy(LegacyMcpRoute::Http { token: true, .. })) => {
                let _ = super::put_secret(APP, Secret::Mcp, None);
            }
            _ => (),
        }
        Ok(())
    }
}

#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
mod credential {
    use super::*;

    #[derive(Default, Deserialize, Serialize)]
    struct Fields {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bearer: Option<String>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        values: BTreeMap<String, String>,
    }

    fn entry(id: &str) -> Result<keyring::Entry> {
        Ok(keyring::Entry::new(super::super::KEYCHAIN, id)?)
    }

    pub(super) fn write(id: &str, config: &mut McpConfig) -> Result<Option<String>> {
        let fields = match config {
            McpConfig::Http {
                bearer, headers, ..
            } => Fields {
                bearer: bearer.take(),
                values: std::mem::take(headers),
            },
            McpConfig::Stdio { env, .. } => Fields {
                values: std::mem::take(env),
                ..Default::default()
            },
        };
        if fields.bearer.is_none() && fields.values.is_empty() {
            return Ok(None);
        }
        entry(id)?.set_password(&serde_json::to_string(&fields)?)?;
        Ok(Some(id.into()))
    }

    pub(super) fn read(id: &str, config: &mut McpConfig) -> Result<()> {
        let fields: Fields = serde_json::from_str(&entry(id)?.get_password()?)?;
        match config {
            McpConfig::Http {
                bearer, headers, ..
            } => {
                *bearer = fields.bearer;
                *headers = fields.values;
            }
            McpConfig::Stdio { env, .. } => *env = fields.values,
        }
        Ok(())
    }

    pub(super) fn remove(id: &str) {
        let _ = entry(id).and_then(|entry| Ok(entry.delete_credential()?));
    }
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
mod credential {
    use super::*;

    // Android stores the complete config in the application's private files directory.
    pub(super) fn write(_: &str, _: &mut McpConfig) -> Result<Option<String>> {
        Ok(None)
    }
    pub(super) fn read(_: &str, _: &mut McpConfig) -> Result<()> {
        anyhow::bail!("MCP credentials belong to another platform's keychain")
    }
    pub(super) fn remove(_: &str) {}
}

pub(crate) fn set(
    backend: &mut Backend,
    mut config: McpConfig,
    token: SecretEdit,
    values: Option<BTreeMap<String, String>>,
) -> Result<()> {
    backend.edit_mcp_config(|old| {
        match (&mut config, old) {
            (
                McpConfig::Http {
                    endpoint,
                    bearer,
                    headers,
                },
                old,
            ) => {
                let existing = match old {
                    Some(McpConfig::Http {
                        endpoint: saved,
                        bearer,
                        headers,
                    }) if saved == endpoint => Some((bearer, headers)),
                    _ => None,
                };
                *bearer = match token {
                    SecretEdit::Keep => existing.and_then(|(bearer, _)| bearer.clone()),
                    SecretEdit::Set(value) => Some(value),
                    SecretEdit::Clear => None,
                };
                *headers = values
                    .or_else(|| existing.map(|(_, headers)| headers.clone()))
                    .unwrap_or_default();
            }
            (McpConfig::Stdio { program, env, .. }, old) => {
                *env = values
                    .or_else(|| match old {
                        Some(McpConfig::Stdio {
                            program: saved,
                            env,
                            ..
                        }) if saved == program => Some(env.clone()),
                        _ => None,
                    })
                    .unwrap_or_default();
            }
        }
        config
    })
}
