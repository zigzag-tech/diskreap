//! Which cached models services name.
//!
//! A model is loaded by id (`mlx-community/VoxCPM2-8bit`), so a service's need for it never
//! shows up as a path, and it is often written only as a default in the service's own script.
//! Last use cannot stand in for it: macOS updates a file's access time only now and then (a
//! voice model loaded daily read as unused since the day after its download), and an idle
//! service has unloaded the model. Pruning by age alone deleted all speech models of a
//! running service (xc-mac-studio, 2026-11-13).
//!
//! Read for ids: service definitions and the small config files they name (procs.rs), the
//! scripts and configs those name in turn, and the scripts running processes were started
//! with. A match only ever keeps a model, so an id in a comment costs disk, not data.
//! Not seen: an id in a module the script imports, and repos without an org (`gpt2`), whose
//! names are ordinary words.

use crate::platform;
use crate::procs::{InUse, Refs};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const SOURCE_EXT: &[&str] = &["py", "sh", "js", "mjs", "ts", "json", "toml", "yaml", "yml", "env", "conf", "cfg", "ini"];
const MAX_SOURCE_BYTES: u64 = 1 << 20;

fn id_part(s: &str) -> bool {
    !s.is_empty() && s.bytes().any(|b| b.is_ascii_alphanumeric()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

/// `models--org--name` (any repo kind) or `org/name[/file]` -> `org/name`, lowercase.
fn model_id(s: &str) -> Option<String> {
    let folder = ["models--", "datasets--", "spaces--"].iter().find_map(|p| s.strip_prefix(p));
    let (org, name) = match folder {
        Some(f) => f.split_once("--")?,
        None => s.split_once('/')?,
    };
    let name = name.split('/').next()?;
    (id_part(org) && id_part(name)).then(|| format!("{org}/{name}").to_lowercase())
}

/// ModelScope's `<org>/<name>` directory, with its `___` for `.` undone.
pub fn modelscope_id(dir: &Path) -> Option<String> {
    let name = dir.file_name()?.to_str()?;
    let org = dir.parent()?.file_name()?.to_str()?;
    Some(format!("{org}/{name}").replace("___", "."))
}

impl Refs {
    pub fn scan_models(&mut self, s: &str, src: &str) {
        for tok in s.split(|c: char| !(c.is_ascii_alphanumeric() || "._-/".contains(c))) {
            // A path into a hub names the repo by its folder.
            let folder = tok.split('/').find(|c| c.contains("--") && model_id(c).is_some());
            if let Some(id) = model_id(folder.unwrap_or(tok.trim_end_matches('.'))) {
                self.models.entry(id).or_insert_with(|| src.to_string());
            }
        }
    }

    pub fn model_sources(&mut self, inuse: &InUse) {
        let mut files: BTreeMap<PathBuf, String> = BTreeMap::new();
        for (p, src) in self.paths() {
            files.entry(p.clone()).or_insert_with(|| format!("{} (named by {src})", p.display()));
        }
        for p in inuse.paths() {
            files.entry(p.clone()).or_insert_with(|| format!("{} (a running process)", p.display()));
        }
        for (p, src) in files {
            if !p.extension().and_then(|e| e.to_str()).is_some_and(|e| SOURCE_EXT.contains(&e)) {
                continue;
            }
            if !std::fs::metadata(&p).is_ok_and(|m| m.is_file() && m.len() < MAX_SOURCE_BYTES) {
                continue;
            }
            match platform::read_to_string(&p) {
                Ok(s) => self.scan_models(&s, &src),
                Err(e) if platform::blocked(&e) => {
                    self.models_unknown = Some(format!("unknown: {} could not be read, so every model is kept", p.display()));
                    return;
                }
                Err(_) => {}
            }
        }
    }

    /// Who names this model (`models--org--name` or `org/name`), if anyone.
    pub fn names_model(&self, repo: &str) -> Option<&str> {
        self.models_unknown.as_deref().or_else(|| self.models.get(&model_id(repo)?).map(String::as_str))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_found_however_they_are_written() {
        let mut r = Refs::default();
        r.scan_models(
            "X = env(\"M\", \"mlx-community/VoxCPM2-8bit\")\n<string>Qwen/Qwen3-ASR-1.7B</string>\n--model=unsloth/Q-GGUF/q4.gguf\n\
             /data/hub/models--acme--Voice.v2/snapshots/x\nuses org/end.\n/usr/bin/python3",
            "unit",
        );
        for m in ["models--mlx-community--VoxCPM2-8bit", "models--Qwen--Qwen3-ASR-1.7B", "models--unsloth--Q-GGUF", "models--acme--Voice.v2", "models--org--end"] {
            assert_eq!(r.names_model(m), Some("unit"), "{m}");
        }
        for m in ["models--mlx-community--VoxCPM2-4bit", "models--usr--bin", "models--gpt2"] {
            assert_eq!(r.names_model(m), None, "{m}");
        }
        assert_eq!(modelscope_id(Path::new("/h/models/Qwen/Qwen3-ASR-1___7B")).unwrap(), "Qwen/Qwen3-ASR-1.7B");
    }

    #[test]
    fn an_unreadable_source_keeps_every_model() {
        let mut r = Refs::default();
        r.models_unknown = Some("unknown: x".into());
        assert!(r.names_model("models--any--thing").is_some());
        assert!(r.names_model("models--gpt2").is_some());
    }
}
