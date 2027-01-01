//! Keep disk snapshots separate from unsaved buffers, and isolate nested manifests.
use crate::json_rpc::{json_obj_get, json_str, write_lsp_message};
use crate::lsp::{LspState, publish_diagnostics_notif};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use trout_check::TargetProfile;
use trout_check::paths::{file_uri, path_from_uri};
use trout_core::JsonVal;
use trout_db::TroutDb;

fn manifest(path: &Path) -> Option<PathBuf> {
    path.ancestors()
        .map(|p| p.join("trout.toml"))
        .find(|p| p.is_file())
        .map(|p| p.canonicalize().unwrap_or(p))
}

pub(crate) fn document_uri(uri: &str) -> Option<String> {
    if uri
        .get(..5)
        .is_some_and(|s| s.eq_ignore_ascii_case("file:"))
    {
        path_from_uri(uri).map(|p| file_uri(&p))
    } else {
        // Keep virtual documents (e.g. untitled:) out of filesystem resolution.
        Some(uri.to_owned())
    }
}

#[derive(Default)]
pub(crate) struct Session {
    projects: BTreeMap<Option<PathBuf>, LspState>,
    active: Option<PathBuf>,
    target: Option<TargetProfile>,
}

impl Session {
    pub fn initialize(&mut self, params: &JsonVal) -> Result<(), String> {
        if let Some(options) = json_obj_get(params, "initializationOptions") {
            self.target = crate::requested_target(options)?;
        }
        let uri = json_obj_get(params, "rootUri")
            .and_then(json_str)
            .or_else(|| {
                let JsonVal::Array(ws) = json_obj_get(params, "workspaceFolders")? else {
                    return None;
                };
                json_obj_get(ws.first()?, "uri").and_then(json_str)
            });
        let root = match uri {
            Some(uri) => Some(path_from_uri(uri).ok_or("invalid workspace file URI")?),
            None => json_obj_get(params, "rootPath")
                .and_then(json_str)
                .map(PathBuf::from),
        };
        self.active = root.as_deref().and_then(manifest);
        self.project("");
        Ok(())
    }

    pub fn project(&mut self, uri: &str) -> &mut LspState {
        if !uri.is_empty() {
            self.active = self
                .projects
                .iter()
                .find(|(_, state)| state.open.contains_key(uri))
                .map(|(k, _)| k.clone())
                .unwrap_or_else(|| path_from_uri(uri).as_deref().and_then(manifest));
        }
        self.projects
            .entry(self.active.clone())
            .or_insert_with_key(|key| {
                let mut state = LspState {
                    db: TroutDb::new(),
                    raw_docs: BTreeMap::new(),
                    open: BTreeMap::new(),
                    manifest: key.clone(),
                    target: self.target,
                    error: None,
                };
                state.refresh();
                state
            })
    }

    pub fn configure(&mut self, params: &JsonVal, writer: &mut impl Write) -> Result<(), String> {
        if let Some(settings) = json_obj_get(params, "settings")
            && let Ok(Some(target)) =
                crate::requested_target(json_obj_get(settings, "trout").unwrap_or(settings))
        {
            self.target = Some(target);
            for state in self.projects.values_mut() {
                state.target = self.target;
                state.db.set_target(target);
                state.publish("", writer)?;
            }
        }
        Ok(())
    }

    pub fn rename(&mut self, params: &JsonVal, writer: &mut impl Write) -> Result<(), String> {
        let Some(JsonVal::Array(files)) = json_obj_get(params, "files") else {
            return Ok(());
        };
        for file in files {
            let get = |key| json_obj_get(file, key).and_then(json_str);
            let (Some(old), Some(new)) = (get("oldUri"), get("newUri")) else {
                continue;
            };
            let (Some(from), Some(to)) = (document_uri(old), document_uri(new)) else {
                continue;
            };
            let state = self.project(&from);
            if let Some(client) = state.open.remove(&from) {
                write_lsp_message(writer, &publish_diagnostics_notif(&client, vec![]))?;
                if let Some(text) = state.raw_docs.remove(&from) {
                    let dest = self.project(&to);
                    dest.open.insert(to.clone(), new.to_owned());
                    dest.raw_docs.insert(to, text);
                }
            }
        }
        // A renamed dependency may be part of more than one resolved project.
        for state in self.projects.values_mut() {
            state.refresh();
            state.publish("", writer)?;
        }
        Ok(())
    }
}

impl LspState {
    fn refresh(&mut self) {
        self.raw_docs.retain(|uri, _| self.open.contains_key(uri));
        self.db = TroutDb::new();
        if let Some(target) = self.target {
            self.db.set_target(target);
        }
        self.relink(None);
    }

    /// Resolve a dangling qualifier against the current buffers without publishing
    /// speculative declarations, proof badges, or diagnostics into the editor.
    pub(crate) fn completion_overlay(&self, uri: &str, pos: (usize, usize)) -> Option<TroutDb> {
        let src = self.raw_docs.get(uri)?;
        let end = crate::positions::lsp_pos_to_offset(src, pos.0, pos.1);
        let before = src.get(..end)?.strip_suffix("::")?;
        let start = before
            .rfind(|c: char| !c.is_alphanumeric() && c != '_' && c != ':')
            .map_or(0, |i| i + before[i..].chars().next().unwrap().len_utf8());
        let mut text = src.clone();
        if before[..start].trim_end().ends_with("use") {
            text.replace_range(end - 2..end, "");
        } else {
            text.replace_range(start..end, "0");
        }
        let mut db = TroutDb::new();
        if let Some(manifest) = &self.manifest {
            let overlays = self
                .open
                .keys()
                .filter_map(|key| {
                    let path = path_from_uri(key)?;
                    Some((
                        path.canonicalize().unwrap_or(path),
                        if key == uri {
                            text.as_str()
                        } else {
                            self.raw_docs.get(key)?.as_str()
                        },
                    ))
                })
                .collect();
            db.set_resolved_project(
                trout_check::manifest::resolve_project_with_sources(
                    manifest,
                    &Default::default(),
                    &overlays,
                )
                .ok()?,
            );
        } else {
            db.set_files(self.raw_docs.iter().map(|(key, src)| {
                (
                    key.clone(),
                    if key == uri {
                        text.clone()
                    } else {
                        src.clone()
                    },
                )
            }))
            .ok()?;
        }
        Some(db)
    }

    fn relink(&mut self, changed: Option<&str>) {
        self.error = if let Some(manifest) = &self.manifest {
            let sources = self
                .open
                .keys()
                .filter_map(|uri| {
                    let path = path_from_uri(uri)?;
                    Some((
                        path.canonicalize().unwrap_or(path),
                        self.raw_docs.get(uri)?.as_str(),
                    ))
                })
                .collect();
            let loaded = trout_check::manifest::resolve_project_with_sources(
                manifest,
                &Default::default(),
                &sources,
            );
            loaded
                .map(|project| {
                    self.raw_docs.retain(|uri, _| self.open.contains_key(uri));
                    for (path, src, ast) in &project.files {
                        if ast.std_module.is_none() {
                            self.raw_docs
                                .entry(file_uri(path))
                                .or_insert_with(|| src.clone());
                        }
                    }
                    self.db.set_resolved_project(project);
                })
                .map_err(|e| e.to_string())
        } else if let Some(uri) = changed
            && self.error.is_none()
        {
            self.db.set_file(uri, &self.raw_docs[uri])
        } else {
            self.db
                .set_files(self.raw_docs.iter().map(|(u, t)| (u.clone(), t.clone())))
        }
        .err();
        // set_files is transactional. Never expose the previous proof or symbols
        // if the editor just submitted an incomplete or unparseable buffer.
        if self.error.is_some() {
            let mut fresh = TroutDb::new();
            fresh.policy = self.db.policy.clone();
            fresh.trust_modules = self.db.trust_modules.clone();
            fresh.package_policy = self.db.package_policy.clone();
            self.db = fresh;
            if let Some(target) = self.target {
                self.db.set_target(target);
            }
        }
    }

    pub fn sync(
        &mut self,
        method: &str,
        uri: &str,
        client: &str,
        params: &JsonVal,
        writer: &mut impl Write,
    ) -> Result<(), String> {
        let text = match method {
            "textDocument/didOpen" => json_obj_get(params, "textDocument")
                .and_then(|td| json_obj_get(td, "text"))
                .and_then(json_str),
            "textDocument/didChange" => {
                let Some(JsonVal::Array(changes)) = json_obj_get(params, "contentChanges") else {
                    return Ok(());
                };
                changes
                    .last()
                    .and_then(|c| json_obj_get(c, "text"))
                    .and_then(json_str)
            }
            "textDocument/didSave" => json_obj_get(params, "text").and_then(json_str),
            "textDocument/didClose" => {
                if let Some(original) = self.open.remove(uri) {
                    write_lsp_message(writer, &publish_diagnostics_notif(&original, vec![]))?;
                }
                self.refresh();
                return self.publish("", writer);
            }
            _ => return Ok(()),
        };
        if let Some(text) = text {
            self.open
                .entry(uri.to_owned())
                .or_insert_with(|| client.to_owned());
            self.raw_docs.insert(uri.to_owned(), text.to_owned());
        } else if method != "textDocument/didSave" {
            return Ok(());
        }
        if method == "textDocument/didSave" {
            self.refresh();
        } else {
            self.relink(Some(uri));
        }
        self.publish(uri, writer)
    }
}
