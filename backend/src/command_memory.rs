//! SQLite and pure lexical translation of `DL.CommandMemory.verified`.
//! Command memory is scoped to a Project folder or an unbound Session.

use crate::kernel::{Actor, ProjectId, SessionBinding};
use anyhow::{Result, bail};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};

pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS command_memory(
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    scope_kind TEXT NOT NULL CHECK(scope_kind IN ('session','project')),
    scope_id INTEGER NOT NULL,
    rule_kind TEXT NOT NULL CHECK(rule_kind IN ('prefix','exact')),
    rule_payload TEXT NOT NULL,
    UNIQUE(scope_kind, scope_id, rule_kind, rule_payload)
);
CREATE INDEX IF NOT EXISTS command_memory_scope
    ON command_memory(scope_kind, scope_id, id);";

/// `DL.CommandMemory.MemoryScope`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryScope {
    Session(Actor),
    Project(ProjectId),
}

/// `DL.CommandMemory.scopeOfBinding`.
pub fn scope_of_binding(core: Actor, binding: SessionBinding) -> MemoryScope {
    match binding {
        SessionBinding::Folder(id) => MemoryScope::Project(id),
        SessionBinding::Unbound => MemoryScope::Session(core),
    }
}

/// `DL.CommandMemory.Rule`: either a simple argv token prefix or an exact
/// trimmed command string.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "RuleWire", into = "RuleWire")]
pub enum CommandRule {
    Prefix(Vec<String>),
    Exact(String),
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum RuleWire {
    Prefix { tokens: Vec<String> },
    Exact { command: String },
}

impl From<RuleWire> for CommandRule {
    fn from(wire: RuleWire) -> Self {
        match wire {
            RuleWire::Prefix { tokens } => Self::Prefix(tokens),
            RuleWire::Exact { command } => Self::Exact(command),
        }
    }
}

impl From<CommandRule> for RuleWire {
    fn from(rule: CommandRule) -> Self {
        match rule {
            CommandRule::Prefix(tokens) => Self::Prefix { tokens },
            CommandRule::Exact(command) => Self::Exact { command },
        }
    }
}

/// `DL.CommandMemory.QuoteMode`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuoteMode {
    Unquoted,
    Single,
    Double,
}

const SHELL_WRAPPERS: &[&str] = &[
    "bash",
    "sh",
    "dl-bash",
    "zsh",
    "fish",
    "cmd",
    "powershell",
    "pwsh",
    "sudo",
    "su",
    "doas",
    "eval",
    "exec",
    "xargs",
    "env",
    "nohup",
    "timeout",
];

const INTERPRETER_HEADS: &[&str] = &["python", "python3", "node", "perl", "ruby"];

const INLINE_EVAL_FLAGS: &[&str] = &["-c", "-e"];

const MULTI_VERB_HEADS: &[&str] = &[
    "git", "cargo", "npm", "pnpm", "yarn", "bun", "docker", "kubectl", "gh", "go", "uv", "pip",
    "poetry", "lake", "rustup",
];

/// `DL.CommandMemory.isForbiddenChar`.
fn is_forbidden_char(c: char) -> bool {
    matches!(
        c,
        '>' | '<' | '$' | '`' | '(' | ')' | '{' | '}' | '\n' | '\r' | '\0'
    )
}

/// `DL.CommandMemory.isSpace`.
fn is_space(c: char) -> bool {
    matches!(c, ' ' | '\t')
}

/// `DL.CommandMemory.trimCommand`.
pub fn trim_command(cmd: &str) -> &str {
    cmd.trim_matches([' ', '\t', '\r', '\n'])
}

fn finish_token(cur: &mut String, toks: &mut Vec<String>) {
    if !cur.is_empty() {
        toks.push(std::mem::take(cur));
    }
}

fn finish_segment(cur: &mut String, toks: &mut Vec<String>, segs: &mut Vec<Vec<String>>) -> bool {
    finish_token(cur, toks);
    if toks.is_empty() {
        false
    } else {
        segs.push(std::mem::take(toks));
        true
    }
}

/// `DL.CommandMemory.splitSimpleSegments` (`scanChars`).
/// Total lexical splitter for simple shell command segments separated by
/// unquoted `;`, `|`, `&&`, or `||`. Returns `None` on unclosed quotes,
/// variable/command expansions, redirections, subshells, background `&`,
/// backslashes, newlines, or empty pipeline segments.
pub fn split_simple_segments(cmd: &str) -> Option<Vec<Vec<String>>> {
    let mut chars = trim_command(cmd).chars().peekable();
    let mut mode = QuoteMode::Unquoted;
    let mut cur = String::new();
    let mut toks = Vec::new();
    let mut segs = Vec::new();

    while let Some(c) = chars.next() {
        match mode {
            QuoteMode::Single => {
                if matches!(c, '\0' | '\n' | '\r') {
                    return None;
                } else if c == '\'' {
                    mode = QuoteMode::Unquoted;
                } else {
                    cur.push(c);
                }
            }
            QuoteMode::Double => {
                if matches!(c, '\0' | '\n' | '\r' | '$' | '`' | '\\') {
                    return None;
                } else if c == '"' {
                    mode = QuoteMode::Unquoted;
                } else {
                    cur.push(c);
                }
            }
            QuoteMode::Unquoted => match c {
                '\'' => mode = QuoteMode::Single,
                '"' => mode = QuoteMode::Double,
                '\\' => return None,
                '&' => {
                    if chars.peek() == Some(&'&') {
                        chars.next();
                        if !finish_segment(&mut cur, &mut toks, &mut segs) {
                            return None;
                        }
                    } else {
                        return None;
                    }
                }
                '|' => {
                    if chars.peek() == Some(&'|') {
                        chars.next();
                    }
                    if !finish_segment(&mut cur, &mut toks, &mut segs) {
                        return None;
                    }
                }
                ';' => {
                    if !finish_segment(&mut cur, &mut toks, &mut segs) {
                        return None;
                    }
                }
                other => {
                    if is_forbidden_char(other) {
                        return None;
                    } else if is_space(other) {
                        finish_token(&mut cur, &mut toks);
                    } else {
                        cur.push(other);
                    }
                }
            },
        }
    }

    if mode != QuoteMode::Unquoted {
        return None;
    }
    finish_segment(&mut cur, &mut toks, &mut segs).then_some(segs)
}

/// `DL.CommandMemory.forbiddenPrefix`.
pub fn forbidden_prefix(tokens: &[String]) -> bool {
    let Some((head, tail)) = tokens.split_first() else {
        return true;
    };
    SHELL_WRAPPERS.contains(&head.as_str())
        || (INTERPRETER_HEADS.contains(&head.as_str())
            && (tail.is_empty() || tail.iter().any(|t| INLINE_EVAL_FLAGS.contains(&t.as_str()))))
}

/// `DL.Thread.fits`: `0 < utf8ByteSize <= bound`.
fn fits(bound: usize, text: &str) -> bool {
    !text.is_empty() && text.len() <= bound
}

/// `DL.CommandMemory.validRule`.
pub fn valid_rule(rule: &CommandRule) -> bool {
    match rule {
        CommandRule::Prefix(tokens) => {
            !tokens.is_empty()
                && tokens.len() <= 8
                && tokens.iter().all(|t| fits(256, t))
                && !forbidden_prefix(tokens)
        }
        CommandRule::Exact(command) => fits(16_384, trim_command(command)),
    }
}

/// `DL.CommandMemory.normalizeRule`.
pub fn normalize_rule(rule: &CommandRule) -> CommandRule {
    match rule {
        CommandRule::Prefix(tokens) => CommandRule::Prefix(tokens.clone()),
        CommandRule::Exact(command) => CommandRule::Exact(trim_command(command).to_owned()),
    }
}

fn segment_matches_rule(seg: &[String], rule: &CommandRule) -> bool {
    match rule {
        CommandRule::Prefix(prefix) => !prefix.is_empty() && seg.starts_with(prefix),
        CommandRule::Exact(_) => false,
    }
}

fn matches_segments(rules: &[CommandRule], segs: &[Vec<String>]) -> bool {
    !segs.is_empty()
        && segs
            .iter()
            .all(|seg| rules.iter().any(|rule| segment_matches_rule(seg, rule)))
}

/// `DL.CommandMemory.matchesCommand`.
pub fn matches_command(rules: &[CommandRule], cmd: &str) -> bool {
    let trimmed = trim_command(cmd);
    if rules
        .iter()
        .any(|rule| matches!(rule, CommandRule::Exact(exact) if exact == trimmed))
    {
        return true;
    }
    match split_simple_segments(trimmed) {
        Some(segs) => matches_segments(rules, &segs),
        None => false,
    }
}

/// `DL.CommandMemory.deriveOwnerRule`.
pub fn derive_owner_rule(cmd: &str) -> Option<CommandRule> {
    let trimmed = trim_command(cmd);
    if let Some(segs) = split_simple_segments(trimmed)
        && let [seg] = segs.as_slice()
        && let [prog, rest @ ..] = seg.as_slice()
    {
        let candidate = match rest.first() {
            Some(sub) if MULTI_VERB_HEADS.contains(&prog.as_str()) && !sub.starts_with('-') => {
                vec![prog.clone(), sub.clone()]
            }
            _ => vec![prog.clone()],
        };
        let prefix_rule = CommandRule::Prefix(candidate);
        if valid_rule(&prefix_rule) && matches_command(std::slice::from_ref(&prefix_rule), trimmed)
        {
            return Some(prefix_rule);
        }
    }
    let exact_rule = CommandRule::Exact(trimmed.to_owned());
    valid_rule(&exact_rule).then_some(exact_rule)
}

fn encode_scope(scope: MemoryScope) -> (&'static str, u64) {
    match scope {
        MemoryScope::Session(core) => ("session", core),
        MemoryScope::Project(id) => ("project", id),
    }
}

fn encode_rule(rule: &CommandRule) -> Result<(&'static str, String)> {
    Ok(match rule {
        CommandRule::Prefix(tokens) => ("prefix", serde_json::to_string(tokens)?),
        CommandRule::Exact(command) => ("exact", command.clone()),
    })
}

fn decode_rule(kind: &str, payload: String) -> Result<CommandRule> {
    match kind {
        "prefix" => Ok(CommandRule::Prefix(serde_json::from_str(&payload)?)),
        "exact" => Ok(CommandRule::Exact(payload)),
        other => bail!("Unknown command memory rule kind: {other}"),
    }
}

/// `DL.CommandMemory.rulesFor`.
pub fn list_rules_db(db: &Connection, scope: MemoryScope) -> Result<Vec<CommandRule>> {
    let (scope_kind, scope_id) = encode_scope(scope);
    let mut stmt = db.prepare_cached(
        "SELECT rule_kind, rule_payload
         FROM command_memory
         WHERE scope_kind = ?1 AND scope_id = ?2
         ORDER BY id ASC",
    )?;
    let rows = stmt.query_map(params![scope_kind, scope_id], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    rows.map(|row| {
        let (kind, payload) = row?;
        decode_rule(&kind, payload)
    })
    .collect()
}

/// `DL.CommandMemory.matchesScope`.
pub fn matches_db(db: &Connection, scope: MemoryScope, cmd: &str) -> Result<bool> {
    let rules = list_rules_db(db, scope)?;
    Ok(matches_command(&rules, cmd))
}

/// `DL.CommandMemory.remember`.
pub fn remember_db(db: &Connection, scope: MemoryScope, rule: &CommandRule) -> Result<()> {
    let norm = normalize_rule(rule);
    if !valid_rule(&norm) {
        return Ok(());
    }
    let (scope_kind, scope_id) = encode_scope(scope);
    let (rule_kind, rule_payload) = encode_rule(&norm)?;
    db.execute(
        "INSERT INTO command_memory(scope_kind, scope_id, rule_kind, rule_payload)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(scope_kind, scope_id, rule_kind, rule_payload) DO NOTHING",
        params![scope_kind, scope_id, rule_kind, rule_payload],
    )?;
    Ok(())
}
