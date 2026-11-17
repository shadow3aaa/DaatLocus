//! Portable provider credentials. File locations and external-client bindings stay local.
use crate::{
    config::{Config, ProviderConfig, resolve_env_reference},
    providers::{CodexOAuthTokens, OpenCodeOAuthTokens},
};
use miette::{IntoDiagnostic, Result, miette};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use zeroize::Zeroizing;

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Credential {
    provider: String,
    slot: String,
    tokens: Tokens,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Tokens {
    Codex {
        tokens: CodexOAuthTokens,
        #[serde(default)]
        external_refresh: bool,
    },
    OpenCode {
        tokens: OpenCodeOAuthTokens,
    },
}

fn path(provider: &ProviderConfig) -> Option<PathBuf> {
    match provider {
        ProviderConfig::Codex {
            api_key: None,
            auth_file,
            ..
        } => Some(PathBuf::from(resolve_env_reference(auth_file))),
        ProviderConfig::OpenCodeConsoleOauth { auth_file, .. }
        | ProviderConfig::OpenCodeGoOauth { auth_file, .. } => Some(if auth_file.is_empty() {
            crate::providers::opencode_auth_file_path()
        } else {
            PathBuf::from(resolve_env_reference(auth_file))
        }),
        _ => None,
    }
}

pub(super) fn capture(config: &Config) -> Result<Vec<Credential>> {
    let mut credentials = Vec::new();
    let mut providers = config.providers.iter().collect::<Vec<_>>();
    providers.sort_by_key(|(name, _)| *name);
    let mut slots = std::collections::HashMap::new();
    for (name, provider) in providers {
        let Some(path) = path(provider).filter(|path| !path.as_os_str().is_empty()) else {
            continue;
        };
        let slot = slots
            .entry(path.clone())
            .or_insert_with(|| name.clone())
            .clone();
        let bytes = match std::fs::read(path) {
            Ok(bytes) => Zeroizing::new(bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return Err(miette!("Cannot read provider OAuth credentials")),
        };
        let tokens = match provider {
            ProviderConfig::Codex { .. } => {
                let (tokens, external_refresh) = crate::providers::codex_oauth_snapshot(&bytes)?;
                Tokens::Codex {
                    tokens,
                    external_refresh,
                }
            }
            _ => Tokens::OpenCode {
                tokens: serde_json::from_slice(&bytes)
                    .map_err(|_| miette!("Invalid OpenCode OAuth credentials"))?,
            },
        };
        credentials.push(Credential {
            provider: name.clone(),
            slot,
            tokens,
        });
    }
    Ok(credentials)
}

pub(super) fn validate(credentials: &[Credential], config: &Config) -> Result<()> {
    let mut names = std::collections::HashSet::new();
    for credential in credentials {
        if !names.insert(&credential.provider) {
            return Err(miette!("Duplicate provider OAuth credentials"));
        }
        if !credentials.iter().any(|other| {
            other.provider == credential.slot
                && other.slot == credential.slot
                && other.tokens == credential.tokens
        }) {
            return Err(miette!("Inconsistent shared OAuth credentials"));
        }
        let valid = match (
            &credential.tokens,
            config.providers.get(&credential.provider),
        ) {
            (Tokens::Codex { tokens, .. }, Some(ProviderConfig::Codex { api_key: None, .. })) => {
                !tokens.access_token.trim().is_empty()
            }
            (
                Tokens::OpenCode { tokens },
                Some(
                    ProviderConfig::OpenCodeConsoleOauth { .. }
                    | ProviderConfig::OpenCodeGoOauth { .. },
                ),
            ) => !tokens.access_token.trim().is_empty(),
            _ => false,
        };
        if !valid {
            return Err(miette!("OAuth credentials do not match their provider"));
        }
    }
    Ok(())
}

pub(super) fn materialize(
    credentials: &[Credential],
    config: &mut Config,
    directory: &Path,
    keep_local: bool,
) {
    for credential in credentials {
        if config
            .providers
            .get(&credential.provider)
            .and_then(path)
            .is_some_and(|path| {
                if keep_local && path.is_file() {
                    return true;
                }
                let Some(profile) = directory.parent().and_then(Path::parent) else {
                    return false;
                };
                let within_profile = std::fs::canonicalize(&path)
                    .ok()
                    .zip(std::fs::canonicalize(profile).ok())
                    .is_some_and(|(path, profile)| path.starts_with(profile));
                matches!(
                    credential.tokens,
                    Tokens::Codex {
                        external_refresh: true,
                        ..
                    }
                ) && within_profile
                    && std::fs::read(path)
                        .ok()
                        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
                        .is_some_and(|value| {
                            value
                                .get("imported_from")
                                .is_some_and(|value| value.is_string())
                        })
            })
        {
            continue;
        }
        let destination = directory.join("oauth").join(format!(
            "{}.json",
            crate::stage::digest(credential.slot.as_bytes())
        ));
        if let Some(
            ProviderConfig::Codex { auth_file, .. }
            | ProviderConfig::OpenCodeConsoleOauth { auth_file, .. }
            | ProviderConfig::OpenCodeGoOauth { auth_file, .. },
        ) = config.providers.get_mut(&credential.provider)
        {
            *auth_file = destination.to_string_lossy().into_owned();
        }
    }
}

pub(super) fn persist(credentials: &[Credential], config: &Config, overwrite: bool) -> Result<()> {
    for credential in credentials {
        let destination = path(&config.providers[&credential.provider])
            .ok_or_else(|| miette!("OAuth provider is unavailable"))?;
        if !overwrite && destination.is_file() {
            continue;
        }
        let directory = destination
            .parent()
            .ok_or_else(|| miette!("OAuth credential path is unavailable"))?;
        std::fs::create_dir_all(directory).into_diagnostic()?;
        crate::actors::permissions::protect_private_path(directory)?;
        let value = match &credential.tokens {
            Tokens::Codex {
                tokens,
                external_refresh,
            } => crate::providers::codex_oauth_storage(tokens, *external_refresh, &destination)?,
            Tokens::OpenCode { tokens } => serde_json::to_value(tokens)
                .map_err(|_| miette!("Cannot encode OAuth credentials"))?,
        };
        let bytes = Zeroizing::new(
            serde_json::to_vec(&value).map_err(|_| miette!("Cannot encode OAuth credentials"))?,
        );
        crate::persistence::write_bytes_atomic_sync(
            &destination,
            &bytes,
            crate::persistence::PersistenceFileMode::Private,
        )
        .into_diagnostic()?;
    }
    Ok(())
}
