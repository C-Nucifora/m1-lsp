//! Read the optional execution trace from a local evaluator, or expose
//! channel playback from the library already linked into m1-lsp.
use crate::eval::EvalConfig;
use crate::eval::engine::{evaluate_with_config, read_scenario, simulation_models};
use crate::line_index::LineIndex;
use crate::project_store::LoadedProject;
use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::SystemTime;
use tower_lsp::jsonrpc::{Error, Result};
use tower_lsp::lsp_types::Url;

#[derive(Clone, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct RunSpec {
    input: Url,
    config: Option<Url>,
    /// CI only passes a calibration when the suite explicitly selects one.
    #[serde(default)]
    skip_project_config: bool,
    #[serde(default)]
    overrides: BTreeMap<String, Value>,
}

#[derive(PartialEq)]
pub(super) struct CacheKey {
    spec: RunSpec,
    input: PathBuf,
    log: bool,
    config: Option<PathBuf>,
    files: Vec<(PathBuf, u64, SystemTime)>,
}

fn local_file(uri: &Url) -> Result<PathBuf> {
    uri.to_file_path()
        .ok()
        .filter(|p| p.is_file())
        .ok_or_else(|| Error::invalid_params("Choose an existing local file."))
}

impl CacheKey {
    pub(super) fn read(project: &LoadedProject, spec: &RunSpec) -> Result<Self> {
        let input = local_file(&spec.input)?;
        let log = match input
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str()
        {
            "csv" => true,
            "toml" | "json" => false,
            _ => {
                return Err(Error::invalid_params(
                    "Choose a TOML or JSON scenario, or a CSV log.",
                ));
            }
        };
        let config = match &spec.config {
            Some(uri) => Some(local_file(uri)?),
            None if spec.skip_project_config => None,
            None => project.m1cfg_path.clone(),
        };
        if let Some(path) = &config
            && !path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("m1cfg"))
        {
            return Err(Error::invalid_params(
                "The calibration must be an .m1cfg file.",
            ));
        }
        // A new file or project boundary need not change any existing stamp.
        // Check membership on cache hits and again after building a fresh run.
        let use_project_config = spec.config.is_none() && !spec.skip_project_config;
        if !project.source_membership_matches_disk(use_project_config) {
            return Err(Error::content_modified());
        }
        let mut files = Vec::new();
        for path in [&project.m1prj_path, &input]
            .into_iter()
            .chain(project.script_files.iter())
            .chain(project.dbc_paths.iter())
            .chain(config.iter())
        {
            let meta = path.metadata().map_err(|_| Error::content_modified())?;
            files.push((
                path.clone(),
                meta.len(),
                meta.modified().map_err(|_| Error::content_modified())?,
            ));
        }
        Ok(Self {
            spec: spec.clone(),
            input,
            log,
            config,
            files,
        })
    }
}

#[derive(Deserialize, Default)]
pub(super) struct Data {
    pub time: Vec<f64>,
    pub channels: BTreeMap<String, Vec<Value>>,
    #[serde(default)]
    pub channel_sources: BTreeMap<String, Vec<Option<String>>>,
    #[serde(default)]
    pub external: BTreeSet<String>,
    pub debug: Option<Execution>,
    trace_version: Option<u32>,
}

#[derive(Deserialize)]
pub(super) struct Execution {
    pub version: u32,
    pub events: Vec<Event>,
}

#[derive(Deserialize)]
pub(super) struct Event {
    pub tick: usize,
    pub phase: String,
    pub script: String,
    pub offset: usize,
    pub end: usize,
    pub kind: String,
    pub name: String,
    pub value: Value,
    pub inputs: Vec<usize>,
}

pub(super) struct Replay {
    pub key: CacheKey,
    pub data: Data,
    pub scripts: BTreeMap<String, (Url, LineIndex)>,
}

impl Replay {
    pub(super) fn build(project: &LoadedProject, key: CacheKey) -> Result<Self> {
        let mut data = if let Some(bin) = debug_binary() {
            run_cli(&bin, project, &key)?
        } else {
            if !key.spec.overrides.is_empty() || key.spec.config.is_some() {
                return Err(Error::invalid_params(
                    "Calibration and input overrides require m1-eval with --debug-trace. Set M1_EVAL_PATH and restart the server.",
                ));
            }
            let config = EvalConfig {
                enabled: true,
                scenario: (!key.log).then(|| key.input.clone()),
                log: key.log.then(|| key.input.clone()),
                ..EvalConfig::default()
            };
            let result = evaluate_with_config(project, &config, key.config.as_deref());
            if let Some(issue) = result.issues.first() {
                return Err(Error::invalid_params(issue.clone()));
            }
            serde_json::from_str(&result.trace.to_json()).map_err(|_| Error::internal_error())?
        };
        data.validate()?;
        let scripts = if data.debug.is_some() {
            index_scripts(&project.script_files)
        } else {
            BTreeMap::new()
        };
        Ok(Self { key, data, scripts })
    }
}

/// Events use XML-declared basenames. Preserve the actual file URI and
/// leave ambiguous names unmapped even on a case-sensitive filesystem.
pub(super) fn index_scripts(files: &[PathBuf]) -> BTreeMap<String, (Url, LineIndex)> {
    let mut scripts = BTreeMap::new();
    let mut seen = BTreeSet::new();
    for file in files {
        let Some(name) = file.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let name = name.to_ascii_lowercase();
        if !seen.insert(name.clone()) {
            scripts.remove(&name);
            continue;
        }
        if let (Ok(uri), Some(text)) =
            (Url::from_file_path(file), crate::disk_read::read_disk(file))
        {
            scripts.insert(name, (uri, LineIndex::new(&text)));
        }
    }
    scripts
}

impl Data {
    pub(super) fn validate(&mut self) -> Result<()> {
        let bad = || {
            Error::invalid_params("The evaluator returned an incompatible trace. Update m1-eval.")
        };
        let n = self.time.len();
        if n == 0 {
            return Err(Error::invalid_params("The simulation contains no ticks."));
        }
        if let Some(debug) = &self.debug
            && (self.trace_version != Some(2)
                || debug.version != 1
                || self.time.windows(2).any(|pair| pair[0] >= pair[1])
                || self.channel_sources.keys().ne(self.channels.keys())
                || debug
                    .events
                    .windows(2)
                    .any(|pair| pair[0].tick > pair[1].tick)
                || debug.events.iter().enumerate().any(|(i, e)| {
                    e.tick >= n || e.offset > e.end || e.inputs.iter().any(|&j| j >= i)
                })
                || self
                    .channel_sources
                    .values()
                    .any(|column| column.len() != n))
        {
            return Err(bad());
        }
        for column in self.channels.values_mut() {
            if column.len() > n || (self.debug.is_some() && column.len() != n) {
                return Err(bad());
            }
            // The embedded runner holds each value after the first write.
            // Its legacy dense columns omit the initial unwritten ticks.
            if column.len() < n {
                column.splice(0..0, std::iter::repeat_n(Value::Null, n - column.len()));
            }
        }
        Ok(())
    }
}

struct DebugBinary {
    path: PathBuf,
    has_capabilities: bool,
}

impl DebugBinary {
    /// Older debug builds parse new scenario fields without applying them.
    /// Probe only for scenarios that actually request virtual hardware.
    fn supports_simulation(&self, models: &[String]) -> bool {
        #[derive(Deserialize)]
        struct Capabilities {
            version: u32,
            features: BTreeSet<String>,
        }
        if !self.has_capabilities {
            return false;
        }
        let Ok(output) = Command::new(&self.path)
            .arg("--capabilities")
            .stdin(Stdio::null())
            .output()
        else {
            return false;
        };
        let Ok(report) = serde_json::from_slice::<Capabilities>(&output.stdout) else {
            return false;
        };
        output.status.success()
            && report.version == 1
            && ["debug_trace", "strict_inputs", "aligned_trace"]
                .iter()
                .all(|feature| report.features.contains(*feature))
            && report.features.iter().any(|f| f.starts_with("simulation."))
            && models
                .iter()
                .all(|model| report.features.contains(&format!("simulation.{model}")))
    }
}

/// Executable selection belongs to the operator's environment. Neither
/// workspace config nor an incoming LSP request can select a program to run.
fn debug_binary() -> Option<DebugBinary> {
    let name = if cfg!(windows) {
        "m1-eval.exe"
    } else {
        "m1-eval"
    };
    let bin = std::env::var_os("M1_EVAL_PATH")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::current_exe()
                .ok()
                .map(|p| p.with_file_name(name))
                .filter(|p| p.is_file())
        })
        .unwrap_or_else(|| PathBuf::from(name));
    let probe = Command::new(&bin)
        .arg("--help")
        .stdin(Stdio::null())
        .output()
        .ok()?;
    let help = String::from_utf8_lossy(&probe.stdout);
    (probe.status.success() && help.contains("--debug-trace") && help.contains("--strict-inputs"))
        .then_some(DebugBinary {
            path: bin,
            has_capabilities: help.contains("--capabilities"),
        })
}

fn run_cli(bin: &DebugBinary, project: &LoadedProject, key: &CacheKey) -> Result<Data> {
    if !key.log {
        let text = read_scenario(&key.input).map_err(Error::invalid_params)?;
        if let Some(models) = simulation_models(&key.input, &text).map_err(Error::invalid_params)?
            && !bin.supports_simulation(&models)
        {
            return Err(Error::invalid_params(
                "This m1-eval cannot confirm support for every requested [simulation] model. Check --capabilities, set M1_EVAL_PATH and restart the server.",
            ));
        }
    }
    let mut cmd = Command::new(&bin.path);
    cmd.stdin(Stdio::null())
        .arg("--project")
        .arg(&project.m1prj_path)
        .arg(if key.log { "--log" } else { "--scenario" })
        .arg(&key.input)
        .args(["--debug-trace", "--strict-inputs"]);
    if let Some(path) = &key.config {
        cmd.arg("--config").arg(path);
    }
    for (name, value) in &key.spec.overrides {
        if name.trim().is_empty()
            || name.contains(['=', '\0', '\n', '\r'])
            || !(value.is_number()
                || value.is_boolean()
                || (!key.log && value.get("series").is_some_and(Value::is_array)))
        {
            return Err(Error::invalid_params(
                "Use a numeric or boolean override, or a scenario series of [time, value] pairs.",
            ));
        }
        cmd.arg(if key.log { "--override" } else { "--set-input" })
            .arg(format!("{name}={value}"));
    }
    let output = cmd
        .output()
        .map_err(|_| Error::invalid_params("Cannot start m1-eval. Check M1_EVAL_PATH."))?;
    // Evaluator stderr can contain raw telemetry, private paths and scripts.
    if !output.status.success() {
        return Err(Error::invalid_params(
            "m1-eval rejected this run. Check the saved files, input names and override values with --strict-inputs.",
        ));
    }
    let data: Data = serde_json::from_slice(&output.stdout)
        .map_err(|_| Error::invalid_params("Cannot decode --debug-trace JSON. Update m1-eval."))?;
    if data.debug.is_none() {
        return Err(Error::invalid_params(
            "m1-eval omitted debug events. Update m1-eval.",
        ));
    }
    Ok(data)
}
