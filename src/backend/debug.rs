//! Explicit, read-only playback of saved simulations. The LSP keeps the raw
//! execution trace local and returns the requested cursor and watches.
mod run;
#[cfg(test)]
mod tests;
mod view;

use super::Backend;
use crate::project_store::LoadedProject;
use run::{CacheKey, Replay, RunSpec};
use serde::Deserialize;
use serde_json::Value;
use std::sync::{Arc, Mutex};
use tower_lsp::jsonrpc::{Error, Result};
use tower_lsp::lsp_types::Url;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DebugRequest {
    project: Url,
    run: Option<RunSpec>,
    baseline: Option<RunSpec>,
    #[serde(default)]
    tick: usize,
    #[serde(default)]
    watches: Vec<String>,
    #[serde(default)]
    breakpoints: Vec<Breakpoint>,
    advance: Option<Advance>,
    inspect: Option<usize>,
    #[serde(default)]
    close: bool,
}

#[derive(Deserialize, Clone, Copy)]
#[serde(rename_all = "lowercase")]
enum Advance {
    Next,
    Previous,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Breakpoint {
    uri: Option<Url>,
    line: Option<u32>,
    condition: Option<String>,
}

/// Retain only the runs in the current view. A tick change, condition or
/// watch edit must not run the simulator again.
#[derive(Default)]
pub(super) struct Cache(Mutex<Vec<Arc<Replay>>>);

impl Cache {
    fn replay(&self, project: &LoadedProject, spec: &RunSpec) -> Result<Arc<Replay>> {
        let key = CacheKey::read(project, spec)?;
        if let Some(hit) = self.0.lock().unwrap().iter().find(|run| run.key == key) {
            return Ok(hit.clone());
        }
        let replay = Replay::build(project, key)?;
        if replay.key != CacheKey::read(project, spec)? {
            return Err(Error::content_modified());
        }
        Ok(Arc::new(replay))
    }
}

impl Backend {
    /// Handle the opt-in `m1/debugTrace` extension. No evaluator runs during
    /// initialization, normal editing, or regular LSP diagnostics.
    pub async fn debug_trace(&self, request: DebugRequest) -> Result<Value> {
        crate::concurrency::wait_for_prior().await;
        let state = self.state.lock().await;
        let project = self
            .store
            .snapshot()
            .filter(|p| request.project.to_file_path().ok().as_ref() == Some(&p.m1prj_path))
            .ok_or_else(|| Error::invalid_params("Open a script in the selected M1 project."))?;
        if request.close {
            self.debug_cache.0.lock().unwrap().clear();
            return Ok(Value::Null);
        }
        let environment = state.environment;
        let membership = state.membership;
        let buffers: Vec<_> = self
            .docs
            .iter()
            .filter_map(|doc| {
                let path = doc.key().to_file_path().ok()?;
                (path == project.m1prj_path || project.script_files.binary_search(&path).is_ok())
                    .then(|| {
                        (
                            doc.key().clone(),
                            doc.revision,
                            doc.line_index.shared_text(),
                        )
                    })
            })
            .collect();
        drop(state);
        let spec = request
            .run
            .as_ref()
            .ok_or_else(|| Error::invalid_params("Choose a saved scenario or log."))?;
        let (current, baseline, view) = tokio::task::block_in_place(|| {
            for (uri, _, text) in &buffers {
                if !self.buffer_matches_disk(uri, text) {
                    return Err(Error::invalid_params(
                        "Save the project and its scripts before replaying a trace.",
                    ));
                }
            }
            let current = self.debug_cache.replay(&project, spec)?;
            let baseline = request
                .baseline
                .as_ref()
                .map(|other| {
                    if other == spec {
                        Ok(current.clone())
                    } else {
                        self.debug_cache.replay(&project, other)
                    }
                })
                .transpose()?;
            let view = current.view(&request, baseline.as_deref(), self.enc())?;
            Ok::<_, Error>((current, baseline, view))
        })?;
        let state = self.state.lock().await;
        if environment != state.environment
            || membership != state.membership
            || buffers
                .iter()
                .any(|(uri, rev, _)| self.docs.get(uri).is_none_or(|d| d.revision != *rev))
        {
            return Err(Error::content_modified());
        }
        *self.debug_cache.0.lock().unwrap() = std::iter::once(current).chain(baseline).collect();
        Ok(view)
    }
}
