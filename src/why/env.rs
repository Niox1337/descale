//! The environment Cargo gives build scripts, the process environment merged with the `[env]`
//! tables of Cargo configuration files.
//!
//! Configuration files are read from `.cargo/config.toml` and `.cargo/config` in a directory and
//! each of its ancestors, then from `config.toml` and `config` in `$CARGO_HOME`, which defaults to
//! `~/.cargo`. A file closer to the directory wins over one further up, and `config` wins over
//! `config.toml` in the same directory. An entry is either a string or a table with `value`,
//! `force` and `relative`. A process value wins over a configured one unless `force` is true.
//! A `relative` value is resolved against the directory that contains the `.cargo` directory of
//! its file.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use toml_edit::{DocumentMut, Item};

/// File names of Cargo configuration files, the one that wins last.
const CONFIG_FILES: [&str; 2] = ["config.toml", "config"];

#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    value: String,
    force: bool,
}

/// Variables set by the `[env]` tables of the configuration files that apply to a directory.
#[derive(Debug, Default)]
pub struct ConfigEnv {
    vars: HashMap<String, Entry>,
}

impl ConfigEnv {
    /// Reads the configuration that applies to Cargo started in `dir`.
    pub fn load(dir: &Path) -> ConfigEnv {
        let mut files: Vec<PathBuf> = Vec::new();
        if let Some(home) = cargo_home() {
            files.extend(CONFIG_FILES.iter().map(|name| home.join(name)));
        }
        let mut ancestors: Vec<&Path> = dir.ancestors().collect();
        ancestors.reverse();
        for ancestor in ancestors {
            let cargo = ancestor.join(".cargo");
            files.extend(CONFIG_FILES.iter().map(|name| cargo.join(name)));
        }
        let mut config = ConfigEnv::default();
        let mut seen: Vec<PathBuf> = Vec::new();
        for file in files {
            let canonical = file.canonicalize().unwrap_or_else(|_| file.clone());
            if seen.contains(&canonical) {
                continue;
            }
            if let Ok(text) = fs::read_to_string(&file) {
                config.add(&text, &file);
                seen.push(canonical);
            }
        }
        config
    }

    /// Adds the `[env]` table of the configuration file `path` with content `text`, replacing
    /// entries of files added before.
    fn add(&mut self, text: &str, path: &Path) {
        let Ok(document) = text.parse::<DocumentMut>() else {
            return;
        };
        let Some(table) = document.get("env").and_then(Item::as_table_like) else {
            return;
        };
        let base = path.parent().and_then(Path::parent);
        for (name, item) in table.iter() {
            if let Some(entry) = entry(item, base) {
                self.vars.insert(name.to_owned(), entry);
            }
        }
    }

    /// The value Cargo passes for `var` when the process has `process`.
    pub fn value(&self, var: &str, process: Option<String>) -> Option<String> {
        match (self.vars.get(var), process) {
            (Some(entry), _) if entry.force => Some(entry.value.clone()),
            (_, Some(process)) => Some(process),
            (Some(entry), None) => Some(entry.value.clone()),
            (None, None) => None,
        }
    }
}

fn entry(item: &Item, base: Option<&Path>) -> Option<Entry> {
    if let Some(value) = item.as_str() {
        return Some(Entry {
            value: value.to_owned(),
            force: false,
        });
    }
    let table = item.as_table_like()?;
    let flag = |name: &str| table.get(name).and_then(Item::as_bool).unwrap_or(false);
    let value = table.get("value")?.as_str()?;
    let value = match base {
        Some(base) if flag("relative") => base.join(value).display().to_string(),
        _ => value.to_owned(),
    };
    Some(Entry {
        value,
        force: flag("force"),
    })
}

fn cargo_home() -> Option<PathBuf> {
    if let Some(home) = std::env::var_os("CARGO_HOME") {
        return Some(PathBuf::from(home));
    }
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
    Some(PathBuf::from(home).join(".cargo"))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use super::ConfigEnv;

    #[test]
    fn merges_env_tables_with_the_process_environment() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let write = |relative: &str, text: &str| {
            let path = root.join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        };
        write(
            ".cargo/config.toml",
            "[env]\nOUTER = \"outer\"\nSHADOWED = \"outer\"\nFORCED = { value = \"config\", force = true }\n",
        );
        write(
            "ws/.cargo/config.toml",
            "[env]\nSHADOWED = \"inner\"\n[env.DATA]\nvalue = \"assets\"\nrelative = true\n",
        );
        let config = ConfigEnv::load(&root.join("ws/member"));
        assert_eq!(config.value("OUTER", None).as_deref(), Some("outer"));
        assert_eq!(config.value("SHADOWED", None).as_deref(), Some("inner"));
        assert_eq!(
            config
                .value("SHADOWED", Some("shell".to_owned()))
                .as_deref(),
            Some("shell")
        );
        assert_eq!(
            config.value("FORCED", Some("shell".to_owned())).as_deref(),
            Some("config")
        );
        let data = config.value("DATA", None).unwrap();
        assert_eq!(Path::new(&data), root.join("ws").join("assets"));
        assert_eq!(config.value("UNSET", None), None);
    }

    #[test]
    fn ignores_files_that_do_not_parse() {
        let mut config = ConfigEnv::default();
        config.add("[env\nX = 1", Path::new("/w/.cargo/config.toml"));
        config.add(
            "[env]\nX = 1\nY = { force = true }\n",
            Path::new("/w/.cargo/config.toml"),
        );
        assert_eq!(config.value("X", None), None);
        assert_eq!(config.value("Y", None), None);
    }
}
