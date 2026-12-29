//! Hover and inline hints share a trace when evaluation is enabled.
//! A request can claim warnings and refresh hints only while its document,
//! configuration and trace are still current.
use m1_typecheck::Project;
use std::sync::Arc;
use tower_lsp::jsonrpc::Result;
use tower_lsp::lsp_types::*;

use super::Backend;
use crate::eval::EvalConfig;
use crate::features::{hover, inlay};
use crate::project_store::{EvalSnapshot, belongs_to_project};

impl Backend {
    pub(super) async fn hover_impl(&self, params: HoverParams) -> Result<Option<Hover>> {
        let tdp = params.text_document_position_params;
        let state = self.state.lock().await;
        let Some(doc) = self.doc_context(&tdp.text_document.uri) else {
            return Ok(None);
        };
        let environment = state.environment;
        let eval_cfg = self.eval_config.read().unwrap().clone();
        drop(state);
        let byte = doc.byte(tdp.position);
        let cst = doc.parse();

        let uri = &tdp.text_document.uri;
        let snapshot = self.eval_for_script(uri, &doc.text, &eval_cfg);
        let project = self.script_project(uri, snapshot.as_ref());
        let result = hover::hover_with_eval(
            cst.root(),
            byte,
            project.as_deref(),
            doc.file_name.as_deref(),
            &doc.line_index,
            doc.enc,
            snapshot.as_ref().map(|run| hover::EvalContext {
                trace: &run.trace,
                provenance: &run.provenance,
                tick: eval_cfg.tick,
                expr_offsets_valid: true,
            }),
        );
        if let Some(run) = snapshot {
            self.finish_eval(uri, doc.revision, environment, &eval_cfg, &run)
                .await?;
        }
        Ok(result)
    }

    pub(super) async fn inlay_hint_impl(
        &self,
        params: InlayHintParams,
    ) -> Result<Option<Vec<InlayHint>>> {
        let state = self.state.lock().await;
        let Some(doc) = self.doc_context(&params.text_document.uri) else {
            return Ok(None);
        };
        let environment = state.environment;
        let eval_cfg = self.eval_config.read().unwrap().clone();
        drop(state);
        let cst = doc.parse();
        let uri = &params.text_document.uri;
        let snapshot = if eval_cfg.inlay_values {
            self.eval_for_script(uri, &doc.text, &eval_cfg)
        } else {
            None
        };
        let project = self.script_project(uri, snapshot.as_ref());
        let hints = inlay::inlay_hints_with_eval(
            cst.root(),
            params.range,
            &doc.line_index,
            doc.enc,
            project.as_deref(),
            doc.file_name.as_deref(),
            snapshot.as_ref().map(|run| inlay::EvalInlayContext {
                trace: &run.trace,
                provenance: &run.provenance,
                tick: eval_cfg.tick,
            }),
        );
        if let Some(run) = snapshot {
            self.finish_eval(uri, doc.revision, environment, &eval_cfg, &run)
                .await?;
        }
        Ok(Some(hints))
    }

    /// Values must use the same model as their trace. A new script can belong
    /// to this project before the watcher adds it to the evaluator's file list.
    fn script_project(&self, uri: &Url, snapshot: Option<&EvalSnapshot>) -> Option<Arc<Project>> {
        if let Some(run) = snapshot {
            return Some(run.loaded.project.clone());
        }
        let path = uri.to_file_path().ok();
        self.store.with_project(|project| {
            project
                .filter(|lp| {
                    path.as_ref()
                        .is_none_or(|p| belongs_to_project(&lp.root, p))
                })
                .map(|lp| lp.project.clone())
        })
    }

    fn eval_for_script(&self, uri: &Url, text: &str, config: &EvalConfig) -> Option<EvalSnapshot> {
        // The evaluator reads saved scripts. Unsaved code keeps ordinary
        // symbol information without values calculated from the old file.
        if !config.enabled || !self.buffer_matches_disk(uri, text) {
            return None;
        }
        let path = uri.to_file_path().ok()?;
        // A cache miss can require a whole-project run.
        tokio::task::block_in_place(|| {
            self.store
                .eval_snapshot(config, Some(&path), |lp| crate::eval::evaluate(lp, config))
        })
    }

    /// A later cursor move, edit or reload can finish during a slow run.
    /// Discard the obsolete result instead of repainting old values.
    async fn finish_eval(
        &self,
        uri: &Url,
        revision: u64,
        environment: u64,
        config: &EvalConfig,
        snapshot: &EvalSnapshot,
    ) -> Result<()> {
        let state = self.state.lock().await;
        if state.environment != environment
            || self.docs.get(uri).map(|doc| doc.revision) != Some(revision)
            || *self.eval_config.read().unwrap() != *config
        {
            return Err(tower_lsp::jsonrpc::Error::content_modified());
        }
        let Some((issues, refresh_inlays)) = self.store.finish_eval(snapshot, config.tick) else {
            return Err(tower_lsp::jsonrpc::Error::content_modified());
        };
        if refresh_inlays
            && config.inlay_values
            && self
                .inlay_refresh_support
                .load(std::sync::atomic::Ordering::Relaxed)
        {
            self.queue_client_request(super::progress::DeferredRequest::InlayHints);
        }
        drop(state);
        for line in issues {
            self.client
                .show_message(MessageType::WARNING, format!("m1-lsp eval: {line}"))
                .await;
        }
        Ok(())
    }
}
