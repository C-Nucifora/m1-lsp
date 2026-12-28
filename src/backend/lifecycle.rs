//! Server + document lifecycle: `initialize`/`initialized`, the document-sync
//! notifications (`didOpen`/`didChange`/`didSave`/`didClose`), watched-file and
//! configuration reloads, and the fallback project discovery. The handlers that
//! own client-capability recording and the in-memory document/project state.
use tower_lsp::jsonrpc::Result;
use tower_lsp::lsp_types::*;

use super::Backend;
use super::capabilities::{client_supports_pull_diagnostics, editor_settings, server_capabilities};
use crate::document::Document;
use crate::line_index::PositionEncoding;

impl Backend {
    pub(super) async fn initialize_impl(
        &self,
        params: InitializeParams,
    ) -> Result<InitializeResult> {
        // Record whether the client supports pull diagnostics (read before the
        // encoding negotiation below moves fields out of `capabilities`). If it
        // does, the server serves diagnostics via the pull handlers ONLY and
        // suppresses the push path — otherwise a pull-capable client that keeps
        // push and pull in separate collections (VS Code) shows everything twice.
        self.client_pull_diagnostics.store(
            client_supports_pull_diagnostics(&params.capabilities),
            std::sync::atomic::Ordering::Relaxed,
        );
        self.progress_support.store(
            params
                .capabilities
                .window
                .as_ref()
                .and_then(|w| w.work_done_progress)
                .unwrap_or(false),
            std::sync::atomic::Ordering::Relaxed,
        );

        // Negotiate position encoding: the client's list is in PREFERENCE
        // order (LSP spec), so pick the first entry we support (UTF-16 or
        // UTF-8). Default to UTF-16 when none is offered/supported.
        let chosen = params
            .capabilities
            .general
            .and_then(|g| g.position_encodings)
            .and_then(|encs| {
                encs.iter().find_map(|e| {
                    if *e == PositionEncodingKind::UTF16 {
                        Some((PositionEncoding::Utf16, PositionEncodingKind::UTF16))
                    } else if *e == PositionEncodingKind::UTF8 {
                        Some((PositionEncoding::Utf8, PositionEncodingKind::UTF8))
                    } else {
                        None
                    }
                })
            })
            .unwrap_or((PositionEncoding::Utf16, PositionEncodingKind::UTF16));
        *self.encoding.write().unwrap() = chosen.0;

        // Record whether the client supports dynamic registration of file
        // watching; we only register the watcher in `initialized` if it does.
        let supports_watch = params
            .capabilities
            .workspace
            .as_ref()
            .and_then(|w| w.did_change_watched_files.as_ref())
            .and_then(|d| d.dynamic_registration)
            .unwrap_or(false);
        self.watch_dynamic
            .store(supports_watch, std::sync::atomic::Ordering::Relaxed);

        // Refresh-support capabilities (#232), read before `capabilities` is
        // partially moved below.
        {
            use std::sync::atomic::Ordering::Relaxed;
            let ws = params.capabilities.workspace.as_ref();
            self.inlay_refresh_support.store(
                ws.and_then(|w| w.inlay_hint.as_ref())
                    .and_then(|c| c.refresh_support)
                    .unwrap_or(false),
                Relaxed,
            );
            self.semtok_refresh_support.store(
                ws.and_then(|w| w.semantic_tokens.as_ref())
                    .and_then(|c| c.refresh_support)
                    .unwrap_or(false),
                Relaxed,
            );
            self.code_lens_refresh_support.store(
                ws.and_then(|w| w.code_lens.as_ref())
                    .and_then(|c| c.refresh_support)
                    .unwrap_or(false),
                Relaxed,
            );
        }

        // Record whether the client supports change annotations, so a multi-file /
        // file-renaming rename can carry a confirmation preview (#151).
        let supports_annotations = params
            .capabilities
            .workspace
            .as_ref()
            .and_then(|w| w.workspace_edit.as_ref())
            .and_then(|we| we.change_annotation_support.as_ref())
            .is_some();
        self.change_annotation_support
            .store(supports_annotations, std::sync::atomic::Ordering::Relaxed);

        // Capture editor settings (the middle config layer, beneath `m1-tools.toml`).
        // The client sends `{ "settings": { lint, format, diagnostics } }`; accept a
        // bare `{ lint, … }` object too.
        if let Some(opts) = params.initialization_options {
            *self.editor_settings.write().unwrap() = Some(editor_settings(opts));
        }

        // Discover the project from root_uri (fall back to first workspace folder).
        let root = params
            .root_uri
            .as_ref()
            .and_then(|u| u.to_file_path().ok())
            .or_else(|| {
                params
                    .workspace_folders
                    .as_ref()
                    .and_then(|fs| fs.first())
                    .and_then(|f| f.uri.to_file_path().ok())
            });
        if let Some(root) = root {
            match self.store.discover_and_load(&root) {
                Ok(true) => { /* loaded */ }
                Ok(false) => { /* project-less mode */ }
                Err(e) => {
                    self.client
                        .log_message(
                            MessageType::WARNING,
                            format!("m1-lsp: project load failed: {e}"),
                        )
                        .await;
                }
            }
            // Resolve the unified config (editor settings + `m1-tools.toml`,
            // legacy `.m1lint.toml` fallback).
            self.apply_config(&root);
        }

        Ok(InitializeResult {
            server_info: Some(ServerInfo {
                name: "m1-lsp".into(),
                version: Some(env!("CARGO_PKG_VERSION").into()),
            }),
            capabilities: server_capabilities(chosen.1),
        })
    }

    pub(super) async fn initialized_impl(&self, _: InitializedParams) {
        // Only register dynamic file watching if the client advertised support
        // for it; registering otherwise fails silently on such clients.
        if self
            .watch_dynamic
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            let watchers = vec![
                FileSystemWatcher {
                    glob_pattern: GlobPattern::String("**/*.m1prj".into()),
                    kind: None,
                },
                FileSystemWatcher {
                    glob_pattern: GlobPattern::String("**/*.m1cfg".into()),
                    kind: None,
                },
                // .m1dbc CAN databases feed the project model (augment_dbc) and
                // are already reload triggers in project_store::is_watched —
                // without this registration the events never arrived (#276).
                FileSystemWatcher {
                    glob_pattern: GlobPattern::String("**/*.m1dbc".into()),
                    kind: None,
                },
                FileSystemWatcher {
                    glob_pattern: GlobPattern::String("**/.m1lint.toml".into()),
                    kind: None,
                },
                FileSystemWatcher {
                    glob_pattern: GlobPattern::String("**/.m1fmt.toml".into()),
                    kind: None,
                },
                FileSystemWatcher {
                    glob_pattern: GlobPattern::String("**/m1-tools.toml".into()),
                    kind: None,
                },
                // Script create/delete changes the workspace script set that
                // cross-file references and rename walk; refresh the cached list.
                FileSystemWatcher {
                    glob_pattern: GlobPattern::String("**/*.m1scr".into()),
                    kind: None,
                },
            ];
            let options =
                match serde_json::to_value(DidChangeWatchedFilesRegistrationOptions { watchers }) {
                    Ok(v) => v,
                    Err(e) => {
                        self.client
                            .log_message(
                                MessageType::ERROR,
                                format!(
                                    "m1-lsp: failed to serialize file-watcher options, \
                                     dynamic file-watching disabled: {e}"
                                ),
                            )
                            .await;
                        return;
                    }
                };
            let reg = Registration {
                id: "m1-lsp-watch-project".into(),
                method: "workspace/didChangeWatchedFiles".into(),
                register_options: Some(options),
            };
            self.queue_client_request(super::progress::DeferredRequest::Watch(
                RegistrationParams {
                    registrations: vec![reg],
                },
            ));
        } else {
            self.client
                .log_message(
                    MessageType::INFO,
                    "m1-lsp: client does not support dynamic file-watching; \
                     .m1prj/.m1cfg auto-reload disabled",
                )
                .await;
        }
        self.client
            .log_message(MessageType::INFO, "m1-lsp ready (v2)")
            .await;
        // Surface the project-scope audit (T041/T050/…) now that the client is
        // ready to receive diagnostics (#139).
        self.publish_project_diagnostics().await;
    }

    pub(super) async fn did_open_impl(&self, params: DidOpenTextDocumentParams) {
        let mut state = self.state.lock().await;
        state.membership += 1;
        let d = params.text_document;
        tokio::task::block_in_place(|| {
            self.docs
                .insert(d.uri.clone(), Document::new(d.text, d.version));
        });
        // A new/updated buffer can change script reads/writes — drop the cached
        // call graph so the next call-hierarchy request rebuilds from live text.
        self.store.invalidate_call_graph();
        // Some clients open a file without ever sending a `rootUri`/workspace
        // folder at `initialize`, leaving the server project-less. Fall back to
        // discovering the project from the opened file itself (#73).
        let discovery = tokio::task::block_in_place(|| self.ensure_project_loaded(&d.uri));
        let reload = self.reload_open_project(&d.uri);
        let changed_model = discovery.is_some() || reload.is_some();
        if changed_model {
            state.environment += 1;
        }
        drop(state);
        crate::concurrency::state_committed();
        if let Some((level, message)) = discovery {
            self.client.log_message(level, message).await;
        }
        if let Some(Err(error)) = reload {
            self.client
                .log_message(
                    MessageType::WARNING,
                    format!("m1-lsp: buffer project reload failed: {error}"),
                )
                .await;
        }
        if changed_model {
            self.publish_all().await;
        } else {
            self.publish(d.uri).await;
        }
    }

    pub(super) async fn did_change_impl(&self, params: DidChangeTextDocumentParams) {
        // INCREMENTAL sync (#270): apply each ranged change in order (per the
        // LSP, every range refers to the state after the previous change);
        // `range: None` remains the full-replacement fallback. Each ranged
        // change reparses incrementally, reusing untouched subtrees.
        let mut state = self.state.lock().await;
        let uri = params.text_document.uri;
        let enc = self.enc();
        if let Some(mut doc) = self.docs.get_mut(&uri) {
            for change in params.content_changes {
                doc.apply_change(change.range, &change.text, enc);
            }
            doc.set_version(params.text_document.version);
        } else if let Some(change) = params.content_changes.into_iter().last() {
            // No open document (shouldn't happen): only a full change can
            // seed one.
            if change.range.is_none() {
                state.membership += 1;
                self.docs.insert(
                    uri.clone(),
                    Document::new(change.text, params.text_document.version),
                );
            }
        }
        // The edited buffer can change script reads/writes — drop the cached
        // call graph (rebuilt on the next call-hierarchy request).
        self.store.invalidate_call_graph();
        let reload = self.reload_open_project(&uri);
        if reload.is_some() {
            state.environment += 1;
        }
        drop(state);
        crate::concurrency::state_committed();
        if let Some(result) = reload {
            if let Err(error) = result {
                self.client
                    .log_message(
                        MessageType::WARNING,
                        format!("m1-lsp: buffer project reload failed: {error}"),
                    )
                    .await;
            }
            self.publish_all().await;
        } else {
            self.publish(uri).await;
        }
    }

    pub(super) async fn did_save_impl(&self, params: DidSaveTextDocumentParams) {
        let mut state = self.state.lock().await;
        if !self.owns_document(&params.text_document.uri) {
            return;
        }
        self.store.invalidate_call_graph();
        state.environment += 1;
        drop(state);
        crate::concurrency::state_committed();
        self.publish_all().await;
    }

    pub(super) async fn did_close_impl(&self, params: DidCloseTextDocumentParams) {
        let mut state = self.state.lock().await;
        state.membership += 1;
        let uri = params.text_document.uri;
        self.docs.remove(&uri);
        self.semtok_prev.remove(&uri);
        self.diag_prev.remove(&uri);
        // The graph would now read this file from disk instead of the buffer.
        self.store.invalidate_call_graph();
        let project_path = self.store.with_project(|p| {
            p.filter(|lp| Url::from_file_path(&lp.m1prj_path).ok().as_ref() == Some(&uri))
                .map(|lp| lp.m1prj_path.clone())
        });
        let reload = project_path.map(|path| self.store.load_from(&path));
        if reload.is_some() {
            state.environment += 1;
        }
        // Queue the clear before a reopen can commit through the same gate.
        if !self
            .client_pull_diagnostics
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            self.client.publish_diagnostics(uri, vec![], None).await;
        }
        drop(state);
        crate::concurrency::state_committed();
        if let Some(result) = reload {
            if let Err(error) = result {
                self.client
                    .log_message(
                        MessageType::WARNING,
                        format!("m1-lsp: closed project reload failed: {error}"),
                    )
                    .await;
            }
            self.publish_all().await;
        }
    }

    pub(super) async fn did_change_watched_files_impl(
        &self,
        mut params: DidChangeWatchedFilesParams,
    ) {
        let mut state = self.state.lock().await;
        let anchor = self.config_root.read().unwrap().clone();
        // Some clients broadcast watcher events to every server. Only a
        // direct ancestor can provide configuration. Descendant project
        // markers change ownership even on creation and removal.
        let root = self
            .store
            .with_project(|p| p.map(|lp| lp.root.clone()))
            .or_else(|| anchor.clone());
        if let Some(root) = &root {
            params.changes.retain(|change| {
                let Ok(path) = change.uri.to_file_path() else {
                    return false;
                };
                match path.file_name().and_then(|name| name.to_str()) {
                    Some("m1-tools.toml" | ".m1lint.toml" | ".m1fmt.toml" | "parameters.m1cfg") => {
                        path.parent()
                            .is_some_and(|dir| anchor.as_ref().unwrap_or(root).starts_with(dir))
                            || self.store.is_watched(&path)
                    }
                    Some(name) if name.eq_ignore_ascii_case(m1_workspace::PROJECT_FILE) => {
                        path.parent() == Some(root.as_path())
                            || (path.starts_with(root) && change.typ != FileChangeType::CHANGED)
                            || (!self.store.project_loaded()
                                && path.parent().is_some_and(|dir| root.starts_with(dir)))
                    }
                    _ => crate::project_store::belongs_to_project(root, &path),
                }
            });
        }
        if params.changes.is_empty() {
            return;
        }
        let touches_project = params.changes.iter().any(|c| {
            c.uri
                .to_file_path()
                .map(|p| {
                    self.store.is_watched(&p)
                        || p.extension().is_some_and(|ext| {
                            ["m1prj", "m1cfg", "m1dbc"]
                                .iter()
                                .any(|suffix| ext.eq_ignore_ascii_case(suffix))
                        })
                })
                .unwrap_or(false)
        });
        // Always re-resolve from the original anchor. A watcher in a
        // parent or unrelated workspace cannot choose our configuration.
        let config_change = params.changes.iter().any(|c| {
            c.uri.to_file_path().is_ok_and(|p| {
                matches!(
                    p.file_name().and_then(|n| n.to_str()),
                    Some(".m1lint.toml" | ".m1fmt.toml" | "m1-tools.toml")
                )
            })
        });
        if config_change {
            self.reapply_config();
        }
        // Script events and nested project markers change script membership.
        // Refresh independently of XML parsing, which may fail for an open buffer.
        let scripts_changed = params.changes.iter().any(|c| {
            c.uri
                .to_file_path()
                .ok()
                .map(|p| {
                    p.extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case(m1_workspace::SCRIPT_EXT))
                        || p.file_name().is_some_and(|name| {
                            name.eq_ignore_ascii_case(m1_workspace::PROJECT_FILE)
                        })
                })
                .unwrap_or(false)
        });
        if scripts_changed {
            self.store.refresh_scripts();
            // Deleted/renamed scripts leave orphaned pull-cache entries behind
            // (#344): did_close only evicts open-doc entries, and the workspace
            // scan re-adds one per *current* project file — so entries for
            // files that no longer exist would otherwise accumulate forever.
            // Correctness never depended on them (reconcile compares freshly
            // computed items), this is purely a leak sweep.
            let gone = |uri: &Url| {
                !self.docs.contains_key(uri)
                    && uri.to_file_path().map(|p| !p.exists()).unwrap_or(false)
            };
            self.diag_prev.retain(|u, _| !gone(u));
            self.semtok_prev.retain(|u, _| !gone(u));
        }
        if !touches_project && !config_change && !scripts_changed {
            return;
        }
        // Reload the project from the known .m1prj path if any, else rediscover.
        let result = if touches_project {
            let reloaded = self
                .store
                .with_project(|p| p.map(|lp| lp.m1prj_path.clone()));
            match reloaded {
                Some(path) => {
                    let open = Url::from_file_path(&path)
                        .ok()
                        .and_then(|uri| self.reload_open_project(&uri));
                    open.unwrap_or_else(|| self.store.load_from(&path))
                }
                None => {
                    // A project may have appeared above this server's own
                    // root. A notification from another project never owns it.
                    match anchor {
                        Some(d) => self.store.discover_and_load(&d),
                        None => Ok(false),
                    }
                }
            }
        } else {
            Ok(false)
        };
        state.environment += 1;
        drop(state);
        crate::concurrency::state_committed();
        if let Err(e) = result {
            self.client
                .log_message(MessageType::WARNING, format!("m1-lsp: reload failed: {e}"))
                .await;
        }
        // Re-publish for all open docs so T001 refreshes.
        let uris: Vec<Url> = self.docs.iter().map(|e| e.key().clone()).collect();
        for uri in uris {
            self.publish(uri).await;
        }
        // A `.m1cfg`/`.m1prj` edit can change cfg coverage or names — re-audit (#139).
        self.publish_project_diagnostics().await;
    }

    pub(super) async fn did_change_configuration_impl(&self, params: DidChangeConfigurationParams) {
        let mut state = self.state.lock().await;
        let settings = editor_settings(params.settings);
        let view_changed = self.update_eval_view(&settings);
        *self.editor_settings.write().unwrap() = Some(settings);
        if view_changed {
            drop(state);
            crate::concurrency::state_committed();
            if self
                .inlay_refresh_support
                .load(std::sync::atomic::Ordering::Relaxed)
            {
                self.queue_client_request(super::progress::DeferredRequest::InlayHints);
            }
            return;
        }

        // A repeated configuration also acts as an explicit reload after
        // editing a scenario or log at the same path.
        self.reapply_config();
        self.store.invalidate_call_graph();
        state.environment += 1;
        drop(state);
        crate::concurrency::state_committed();
        let uris: Vec<Url> = self.docs.iter().map(|e| e.key().clone()).collect();
        for uri in uris {
            self.publish(uri).await;
        }
        // `publish` no-ops for pull-diagnostics clients (VS Code), so the loop
        // above leaves their on-screen diagnostics stale until the next edit
        // (#281). Mirror the watched-files path: nudge pull clients to re-pull
        // (and refresh project-derived views), so a settings change — e.g.
        // newly ignoring a code — takes effect immediately.
        self.publish_project_diagnostics().await;
    }

    /// Apply actual project-buffer contents, including edits accepted by the client.
    fn reload_open_project(&self, uri: &Url) -> Option<std::result::Result<bool, String>> {
        let active = self
            .store
            .with_project(|p| p.and_then(|lp| Url::from_file_path(&lp.m1prj_path).ok()));
        if active.as_ref() != Some(uri) {
            return None;
        }
        let text = self.docs.get(uri)?.text.clone();
        Some(self.store.reload_from_m1prj_text(&text))
    }

    /// Fallback project discovery (#73). `initialize` loads the project from the
    /// client's `rootUri`/workspace folder, but some clients (or certain
    /// single-file open flows) never send one, leaving the store empty — so
    /// hover/definition/rename silently degrade. When a `.m1scr` is opened and no
    /// project is loaded yet, walk up from that file to find `Project.m1prj` and
    /// load it. A no-op once a project is loaded, and harmless when none exists.
    fn ensure_project_loaded(&self, uri: &Url) -> Option<(MessageType, String)> {
        if self.store.project_loaded() {
            return None;
        }
        let dir = uri.to_file_path().ok()?.parent()?.to_path_buf();
        self.apply_config(&dir);
        match self.store.discover_and_load(&dir) {
            Ok(true) => Some((
                MessageType::INFO,
                "m1-lsp: project loaded (didOpen fallback)".into(),
            )),
            Ok(false) => None,
            Err(e) => Some((
                MessageType::WARNING,
                format!("m1-lsp: project load failed (didOpen fallback): {e}"),
            )),
        }
    }
}

#[cfg(test)]
mod watched_files_sweep_tests {
    use crate::backend::Backend;
    use tower_lsp::{LanguageServer, LspService, lsp_types::*};

    // #344: a script deleted from disk must not leave its pull-cache entries
    // (diag_prev/semtok_prev) behind forever — the workspace scan re-adds one
    // per current project file, and did_close only evicts open-doc entries, so
    // without the watched-files sweep the maps grow monotonically across
    // deletes/renames. Open documents and still-existing files are kept.
    #[tokio::test(flavor = "multi_thread")]
    async fn scripts_changed_sweeps_caches_of_deleted_files() {
        let (service, _socket) = LspService::new(Backend::new);
        let backend = service.inner();

        let tmp = tempfile::tempdir().unwrap();
        let kept_path = tmp.path().join("Kept.m1scr");
        std::fs::write(&kept_path, "x = 1;\n").unwrap();
        let kept = Url::from_file_path(&kept_path).unwrap();
        let deleted = Url::from_file_path(tmp.path().join("Deleted.m1scr")).unwrap();

        // Seed caches as a workspace scan would: one entry per project file.
        backend
            .diag_prev
            .insert(kept.clone(), ("1".to_owned(), vec![]));
        backend
            .diag_prev
            .insert(deleted.clone(), ("2".to_owned(), vec![]));
        backend
            .semtok_prev
            .insert(deleted.clone(), ("3".to_owned(), vec![]));

        // The watcher reports the script deletion.
        backend
            .did_change_watched_files(DidChangeWatchedFilesParams {
                changes: vec![FileEvent {
                    uri: deleted.clone(),
                    typ: FileChangeType::DELETED,
                }],
            })
            .await;

        assert!(
            !backend.diag_prev.contains_key(&deleted),
            "deleted file's diag_prev entry must be swept"
        );
        assert!(
            !backend.semtok_prev.contains_key(&deleted),
            "deleted file's semtok_prev entry must be swept"
        );
        assert!(
            backend.diag_prev.contains_key(&kept),
            "an on-disk file's entry survives the sweep"
        );
    }
}

#[cfg(test)]
mod did_close_tests {
    use crate::backend::Backend;
    use tower_lsp::{LanguageServer, LspService, lsp_types::*};

    // Regression guard: `did_close` must remove the closed document's entry from
    // `diag_prev`. Before the fix the handler cleared `docs` and `semtok_prev` but
    // left `diag_prev` alone, leaking a stale cache entry on every close. Each
    // close/reopen cycle accumulated an orphaned entry that was never reclaimed.
    //
    // The handler calls `publish_diagnostics` which hits the client socket; that
    // path uses `block_in_place` internally, so the test requires the multi-thread
    // runtime.
    #[tokio::test(flavor = "multi_thread")]
    async fn did_close_removes_diag_prev_entry() {
        let (service, _socket) = LspService::new(Backend::new);
        let backend = service.inner();

        let uri = Url::parse("file:///test.m1scr").unwrap();

        // Seed diag_prev as if a pull-diagnostic poll had previously run.
        backend
            .diag_prev
            .insert(uri.clone(), ("result-1".to_owned(), vec![]));
        assert!(
            backend.diag_prev.contains_key(&uri),
            "precondition: diag_prev must contain the URI before close"
        );

        backend
            .did_close(DidCloseTextDocumentParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
            })
            .await;

        assert!(
            !backend.diag_prev.contains_key(&uri),
            "did_close must remove the URI from diag_prev to prevent a cache leak"
        );
    }
}
