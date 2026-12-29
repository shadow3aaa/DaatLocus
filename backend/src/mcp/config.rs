//! DL.AgentMcp.Configuration: app-wide configuration and credential-free status.
use super::{McpHttpOptions, McpStdioOptions, Stdio, http};
use crate::{Actor, store::Store};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeMap, ffi::OsString, path::PathBuf};

#[derive(Clone, Deserialize, Serialize)]
#[serde(tag = "transport", rename_all = "snake_case", deny_unknown_fields)]
pub enum McpConfig {
    Stdio {
        program: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        env: BTreeMap<String, String>,
    },
    Http {
        endpoint: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bearer: Option<String>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        headers: BTreeMap<String, String>,
    },
}

pub trait McpConfigStore: Send {
    fn load(&self) -> Result<Option<McpConfig>>;
    fn save(&self, config: Option<&McpConfig>) -> Result<()>;
}

#[derive(Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "transport", rename_all = "snake_case")]
pub enum McpConfigView {
    Stdio {
        program: String,
        args: Vec<String>,
        has_env: bool,
    },
    Http {
        endpoint: String,
        has_bearer: bool,
        has_headers: bool,
    },
}

#[cfg(not(target_family = "wasm"))]
pub(super) fn program(program: PathBuf, args: Vec<OsString>) -> Result<McpStdioOptions> {
    ensure!(
        program.is_absolute(),
        "MCP executable path must be absolute"
    );
    let program = program
        .canonicalize()
        .context("MCP executable is unavailable on the host")?;
    ensure!(program.is_file(), "MCP executable is not a file");
    Ok(McpStdioOptions { program, args })
}

#[cfg(target_family = "wasm")]
pub(super) fn program(_program: PathBuf, _args: Vec<OsString>) -> Result<McpStdioOptions> {
    anyhow::bail!("MCP stdio transport is unavailable in the browser; use Streamable HTTP")
}

impl McpConfig {
    fn connection(&self) -> Result<Connection> {
        match self {
            Self::Stdio {
                program: executable,
                args,
                env,
            } => {
                ensure!(
                    args.iter().all(|arg| !arg.contains('\0')),
                    "Invalid MCP argument"
                );
                ensure!(
                    env.iter().all(|(name, value)| {
                        !name.is_empty() && !name.contains(['\0', '=']) && !value.contains('\0')
                    }),
                    "Invalid MCP environment entry"
                );
                Ok(Connection::Stdio(
                    program(executable.into(), args.iter().map(Into::into).collect())?,
                    env.clone(),
                ))
            }
            Self::Http {
                endpoint,
                bearer,
                headers,
            } => Ok(Connection::Http(http::Route::with_headers(
                McpHttpOptions {
                    endpoint: endpoint.clone(),
                    bearer: bearer.clone(),
                },
                headers,
            )?)),
        }
    }

    pub fn view(&self) -> McpConfigView {
        match self {
            Self::Stdio { program, args, env } => McpConfigView::Stdio {
                program: program.clone(),
                args: args.clone(),
                has_env: !env.is_empty(),
            },
            Self::Http {
                endpoint,
                bearer,
                headers,
            } => McpConfigView::Http {
                endpoint: endpoint.clone(),
                has_bearer: bearer.is_some(),
                has_headers: !headers.is_empty(),
            },
        }
    }
}

enum Connection {
    Stdio(McpStdioOptions, BTreeMap<String, String>),
    Http(http::Route),
}

impl Stdio {
    pub(crate) fn set_settings(&mut self, settings: Box<dyn McpConfigStore>) -> Result<()> {
        let configured = settings.load();
        self.settings = Some(settings);
        self.configured = configured?;
        Ok(())
    }

    pub(crate) fn has_settings(&self) -> bool {
        self.settings.is_some()
    }

    pub(crate) fn configured(&self) -> Option<&McpConfig> {
        self.configured.as_ref()
    }

    pub(crate) fn clear_peers(&mut self) {
        self.peers.clear();
        self.attached.clear();
    }

    pub(crate) fn replace_config(&mut self, s: &Store, config: Option<McpConfig>) -> Result<()> {
        let connection = config.as_ref().map(McpConfig::connection).transpose()?;
        self.settings
            .as_ref()
            .context("MCP configuration storage is unavailable")?
            .save(config.as_ref())?;
        self.configured = config;
        self.refresh(s, connection);
        Ok(())
    }

    fn refresh(&mut self, s: &Store, connection: Option<Connection>) {
        for core in std::mem::take(&mut self.attached) {
            if self.disconnect(s, core).is_err() {
                self.peers.remove(&core);
            }
        }
        if let Some(connection) = &connection {
            self.attach(s, connection);
        }
    }

    fn attach(&mut self, s: &Store, connection: &Connection) {
        self.attached.retain(|core| s.active_session(*core));
        for &core in s.kernel.session_records.keys() {
            if !s.active_session(core) || !self.attached.insert(core) {
                continue;
            }
            let result = match connection {
                Connection::Stdio(options, env) => self.connect_program(
                    s,
                    core,
                    McpStdioOptions {
                        program: options.program.clone(),
                        args: options.args.clone(),
                    },
                    env.clone(),
                ),
                Connection::Http(route) => self.connect_route(s, core, route.clone()),
            };
            if let Err(error) = result {
                eprintln!("DL MCP session {core}: {error:#}");
            }
        }
    }

    pub(crate) fn ensure_configured(&mut self, s: &Store) {
        if !s.foreground
            || !s.kernel.online()
            || !s
                .kernel
                .session_records
                .keys()
                .any(|core| s.active_session(*core) && !self.attached.contains(core))
        {
            return;
        }
        if let Some(config) = &self.configured {
            match config.connection() {
                Ok(connection) => self.attach(s, &connection),
                Err(error) => {
                    self.attached.extend(
                        s.kernel
                            .session_records
                            .keys()
                            .copied()
                            .filter(|core| s.active_session(*core)),
                    );
                    eprintln!("DL MCP: {error:#}");
                }
            }
        }
    }

    fn config_status(&self, s: &Store, core: Actor) -> Value {
        let Some(config) = &self.configured else {
            return json!({"status":"not_configured"});
        };
        let (status, count) = if let Some(catalog) = self.catalog(s, core) {
            ("ready", Some(catalog.tools.len()))
        } else if self
            .peers
            .get(&core)
            .is_some_and(|p| !p.dead && !p.wire.closed())
        {
            ("connecting", None)
        } else {
            ("offline", None)
        };
        let mut view = serde_json::to_value(config.view()).expect("MCP view is serializable");
        view.as_object_mut().unwrap().remove("args");
        json!({"status":status,"scope":"app","config":view,"tools":count})
    }

    pub(crate) fn config_command(
        &mut self,
        s: &Store,
        core: Actor,
        argv: &[String],
        input: Option<&str>,
    ) -> Result<Value> {
        match argv {
            [op] if op == "status" => Ok(self.config_status(s, core)),
            [op, dash] if op == "add" && dash == "-" => {
                let raw = input.context("Provide MCP configuration JSON on stdin")?;
                let value = serde_json::from_str::<crate::agent_tool::StrictValue>(raw)
                    .map_err(|_| anyhow::anyhow!("Invalid MCP configuration JSON"))?
                    .0;
                let config = serde_json::from_value(value)
                    .map_err(|_| anyhow::anyhow!("Invalid MCP configuration; run mcp --help"))?;
                self.replace_config(s, Some(config))?;
                Ok(self.config_status(s, core))
            }
            [op] if op == "remove" => {
                self.replace_config(s, None)?;
                Ok(self.config_status(s, core))
            }
            [op] if op == "reconnect" => {
                let connection = self
                    .configured
                    .as_ref()
                    .context("No MCP server is configured")?
                    .connection()?;
                self.refresh(s, Some(connection));
                Ok(self.config_status(s, core))
            }
            _ => anyhow::bail!("Unknown MCP command; run mcp --help"),
        }
    }
}
