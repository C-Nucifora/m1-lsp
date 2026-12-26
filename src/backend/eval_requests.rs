//! Hover and inline hints share a trace when evaluation is enabled.
//! A request can claim warnings and refresh hints only while its document,
//! configuration and trace are still current.
use tower_lsp::jsonrpc::Result;
use tower_lsp::lsp_types::*;

use super::Backend;
use crate::eval::EvalConfig;
use crate::features::{hover, inlay};
use crate::project_store::EvalSnapshot;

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

        // The evaluator reads saved scripts. Unsaved code keeps ordinary
        // symbol information without values calculated from the old file.
        if !eval_cfg.enabled || !self.buffer_matches_disk(&tdp.text_document.uri, &doc.text) {
            return Ok(self.store.with_project(|p| {
                hover::hover(
                    cst.root(),
                    byte,
                    p.map(|lp| lp.project.as_ref()),
                    doc.file_name.as_deref(),
                    &doc.line_index,
                    doc.enc,
                )
            }));
        }

        let snapshot = self.eval_for_script(&tdp.text_document.uri, &eval_cfg);
        let result = hover::hover_with_eval(
            cst.root(),
            byte,
            snapshot.as_ref().map(|run| run.loaded.project.as_ref()),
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
            self.finish_eval(
                &tdp.text_document.uri,
                doc.revision,
                environment,
                &eval_cfg,
                &run,
            )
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
        if !eval_cfg.enabled
            || !eval_cfg.inlay_values
            || !self.buffer_matches_disk(&params.text_document.uri, &doc.text)
        {
            let hints = self.store.with_project(|p| {
                inlay::inlay_hints(
                    cst.root(),
                    params.range,
                    &doc.line_index,
                    doc.enc,
                    p.map(|lp| lp.project.as_ref()),
                    doc.file_name.as_deref(),
                )
            });
            return Ok(Some(hints));
        }

        let snapshot = self.eval_for_script(&params.text_document.uri, &eval_cfg);
        let hints = inlay::inlay_hints_with_eval(
            cst.root(),
            params.range,
            &doc.line_index,
            doc.enc,
            snapshot.as_ref().map(|run| run.loaded.project.as_ref()),
            doc.file_name.as_deref(),
            snapshot.as_ref().map(|run| inlay::EvalInlayContext {
                trace: &run.trace,
                provenance: &run.provenance,
                tick: eval_cfg.tick,
            }),
        );
        if let Some(run) = snapshot {
            self.finish_eval(
                &params.text_document.uri,
                doc.revision,
                environment,
                &eval_cfg,
                &run,
            )
            .await?;
        }
        Ok(Some(hints))
    }

    fn eval_for_script(&self, uri: &Url, config: &EvalConfig) -> Option<EvalSnapshot> {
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
