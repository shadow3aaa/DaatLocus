//! Worker skill catalog discovery. Only YAML metadata and the Bash-readable
//! manifest path enter prompts; skill bodies remain ordinary Bash reads.
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
#[cfg(not(target_family = "wasm"))]
use std::fs::{self, File};
#[cfg(not(target_family = "wasm"))]
use std::io::{BufRead, BufReader};
#[cfg(not(target_family = "wasm"))]
use std::path::Path;
use std::path::PathBuf;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Entry {
    pub name: String,
    pub description: String,
    pub path: String,
}

pub(crate) type Catalog = BTreeMap<String, Entry>;

#[cfg(not(target_family = "wasm"))]
#[derive(Deserialize)]
struct Frontmatter {
    name: Option<String>,
    description: Option<String>,
    #[serde(rename = "disable-model-invocation")]
    disable_model_invocation: Option<bool>,
    metadata: Option<yaml_serde::Value>,
}

#[cfg(not(target_family = "wasm"))]
fn opted_out(frontmatter: &Frontmatter) -> bool {
    if let Some(value) = frontmatter.metadata.as_ref()
        && let Some(value) = value.get("opencode/autoinvoke")
        && let Some(value) = value.as_bool()
    {
        return !value;
    }
    frontmatter.disable_model_invocation == Some(true)
}

#[cfg(not(target_family = "wasm"))]
fn manifests(root: &Path, directory: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    let manifest = directory.join("SKILL.md");
    if let Ok(metadata) = fs::symlink_metadata(&manifest)
        && metadata.is_file()
        && manifest.canonicalize()?.starts_with(root)
    {
        out.push(manifest);
        return Ok(());
    }
    let entries = fs::read_dir(directory)?;
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path)?;
        if metadata.file_type().is_symlink() {
            continue;
        }
        if metadata.is_dir() {
            manifests(root, &path, out)?;
        } else if metadata.is_file()
            && path.file_name().is_some_and(|name| name == "SKILL.md")
            && path.canonicalize()?.starts_with(root)
        {
            out.push(path);
        }
    }
    Ok(())
}

#[cfg(not(target_family = "wasm"))]
fn frontmatter(file: &Path) -> std::io::Result<Option<String>> {
    let mut reader = BufReader::new(File::open(file)?);
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 || line.trim_end_matches(['\r', '\n']) != "---" {
        return Ok(None);
    }
    let mut contents = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            return Ok(None);
        }
        if line.trim_end_matches(['\r', '\n']) == "---" {
            return Ok(Some(contents));
        }
        contents.push_str(&line);
    }
}

/// Sources are ordered lowest to highest precedence; later IDs replace earlier ones.
#[cfg(not(target_family = "wasm"))]
pub(crate) fn scan(sources: &[(PathBuf, String, PathBuf)]) -> Result<Catalog> {
    let mut result = Catalog::new();
    for (source, bash_root, boundary) in sources {
        let boundary = match boundary.canonicalize() {
            Ok(boundary) => boundary,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        let relative = source.strip_prefix(&boundary)?;
        let mut candidate = boundary.clone();
        let mut available = true;
        for component in relative.components() {
            candidate.push(component);
            match fs::symlink_metadata(&candidate) {
                Ok(metadata) if !metadata.file_type().is_symlink() => (),
                Ok(_) => {
                    available = false;
                    break;
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    available = false;
                    break;
                }
                Err(error) => return Err(error.into()),
            }
        }
        if !available {
            continue;
        }
        let root = match source.canonicalize() {
            Ok(root) if root.starts_with(&boundary) => root,
            Ok(_) => continue,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        if !root.is_dir() {
            continue;
        }
        let mut files = Vec::new();
        manifests(&root, &root, &mut files)?;
        files.sort();
        for file in files {
            let yaml = match frontmatter(&file) {
                Ok(Some(yaml)) => yaml,
                Ok(None) => continue,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            let Ok(frontmatter) = yaml_serde::from_str::<Frontmatter>(&yaml) else {
                continue;
            };
            let id = file
                .parent()
                .and_then(Path::file_name)
                .and_then(std::ffi::OsStr::to_str)
                .unwrap_or_default();
            if id.is_empty() || opted_out(&frontmatter) {
                continue;
            }
            let Some(description) = frontmatter
                .description
                .filter(|value| !value.trim().is_empty())
            else {
                continue;
            };
            let relative = file.strip_prefix(&root)?;
            let path = Path::new(bash_root).join(relative);
            result.insert(
                id.to_owned(),
                Entry {
                    name: frontmatter.name.unwrap_or_else(|| id.to_owned()),
                    description,
                    path: path.to_string_lossy().into_owned(),
                },
            );
        }
    }
    Ok(result)
}

#[cfg(target_family = "wasm")]
pub(crate) fn scan(_sources: &[(PathBuf, String, PathBuf)]) -> Result<Catalog> {
    Ok(Catalog::new())
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "change", content = "skill", rename_all = "snake_case")]
pub(crate) enum Change {
    Added(Entry),
    Changed(Entry),
    Removed,
}

pub(crate) type Delta = BTreeMap<String, Change>;

pub(crate) fn diff(previous: &Catalog, current: &Catalog) -> Delta {
    let mut delta = Delta::new();
    for (id, next) in current {
        match previous.get(id) {
            None => {
                delta.insert(id.clone(), Change::Added(next.clone()));
            }
            Some(old) if old != next => {
                delta.insert(id.clone(), Change::Changed(next.clone()));
            }
            Some(_) => (),
        }
    }
    for id in previous.keys() {
        if !current.contains_key(id) {
            delta.insert(id.clone(), Change::Removed);
        }
    }
    delta
}
