// SPDX-License-Identifier: GPL-3.0-or-later
//! Scenario sourcing: build an [`m1_eval::Engine`] for a loaded project and run
//! it **once**, in a fixed precedence order, to produce a single [`m1_eval::Trace`].
//!
//! This is the join between the LSP's loaded project ([`LoadedProject`]) and the
//! evaluator. It owns no evaluation logic of its own — it picks *where the values
//! come from*, calls [`m1_eval::Engine`], and hands back the trace plus a
//! [`Provenance`] tag so downstream rendering (E4+) can be honest about whether a
//! value is measured, counterfactual, or an offline default.
//!
//! ## Source precedence
//!
//! Given a [`LoadedProject`] and the LSP-local [`EvalConfig`] (E1), the source is
//! resolved in this order (matching the design's Milestone E2):
//!
//! 1. **Scenario file** ([`EvalConfig::scenario`]) — highest fidelity. Parsed by
//!    [`Scenario::from_toml_str`] / [`Scenario::from_json_str`] (dispatched on the
//!    file extension) and run via [`Engine::run`]. Provenance: [`Provenance::Scenario`].
//! 2. **Log file** ([`EvalConfig::log`]) — counterfactual ground truth. Attached
//!    with [`Engine::load_log`] and replayed via [`Engine::run_counterfactual_diff`],
//!    whose `.trace` is the result. Provenance: [`Provenance::Log`]. With no channel
//!    override the counterfactual's downstream cone is empty, so it is the
//!    evaluator's documented no-op replay: the logged ground truth is reproduced
//!    verbatim (still [`Provenance::Log`]). A genuine failure — a missing/unreadable
//!    log, or a real override targeting a channel nothing reads — still fails loud
//!    and is handled like any other source failure (see below).
//! 3. **Offline default** — no scenario, no log. A synthesised
//!    [`RunMode::WholeProject`] scenario with **no inputs** is run, so most channels
//!    read the evaluator's offline-default world (calibration defaults, zero-seeded
//!    inputs, Tier-3 stubs). Provenance: [`Provenance::OfflineDefault`]. The hover
//!    text must say so — an offline-default number is never presented as measured.
//!
//! A failed source produces an empty trace and a warning. Ordinary hover
//! and type hints still work. Only an unconfigured run uses offline defaults.

use crate::eval::config::EvalConfig;
use crate::eval::{Engine, EvalError, RunMode, Scenario, Trace};
use crate::project_store::LoadedProject;
use serde::{Deserialize, de::IgnoredAny};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The requested source for an evaluation, even if the run fails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Provenance {
    Scenario(PathBuf),
    Log(PathBuf),
    /// No file was configured. The server builds a whole-project scenario.
    OfflineDefault,
}

impl Provenance {
    pub(crate) fn resolve(root: &Path, cfg: &EvalConfig) -> Self {
        if let Some(path) = &cfg.scenario {
            Self::Scenario(root.join(path))
        } else if let Some(path) = &cfg.log {
            Self::Log(root.join(path))
        } else {
            Self::OfflineDefault
        }
    }
}

#[derive(Debug, Clone)]
pub struct EvalOutcome {
    /// A failed run leaves this trace empty so no values reach the editor.
    pub trace: Trace,
    pub provenance: Provenance,
    /// The backend shows each issue once when it builds the trace.
    pub issues: Vec<String>,
}

/// The offline-default run's duration bounds, in seconds. The duration is
/// cycle-aware — [`offline_duration_s`] gives the slowest scheduled rate two
/// full periods so every function runs at least twice and stateful operators
/// settle (the last-tick policy reads the converged value) — clamped between
/// these bounds so a rate-less project still gets a short run and a very slow
/// clock (e.g. 1 Hz) cannot make the editor's one-time trace build unbounded.
const OFFLINE_MIN_DURATION_S: f64 = 0.03;
const OFFLINE_MAX_DURATION_S: f64 = 2.0;

/// Evaluate one source. Resolve relative paths against the directory
/// containing `Project.m1prj`.
pub fn evaluate(lp: &LoadedProject, cfg: &EvalConfig) -> EvalOutcome {
    evaluate_with_config(lp, cfg, lp.m1cfg_path.as_deref())
}

/// Debug replay can intentionally omit a calibration discovered by the editor.
pub(crate) fn evaluate_with_config(
    lp: &LoadedProject,
    cfg: &EvalConfig,
    calibration: Option<&Path>,
) -> EvalOutcome {
    let provenance = Provenance::resolve(&lp.root, cfg);
    let result = match &provenance {
        Provenance::Scenario(path) => run_scenario_file(lp, path, calibration),
        Provenance::Log(path) => run_log_counterfactual(lp, path, &[], calibration),
        Provenance::OfflineDefault => load_engine(lp, calibration).and_then(|engine| {
            engine
                .run(&offline_scenario(lp))
                .map_err(|e| failure("Offline run", &e))
        }),
    };
    let (trace, issues) = match result {
        Ok(trace) if trace.time.is_empty() => (trace, vec!["The trace has no ticks.".into()]),
        Ok(trace) => (trace, Vec::new()),
        Err(issue) => (Trace::new(), vec![issue]),
    };
    EvalOutcome {
        trace,
        provenance,
        issues,
    }
}

// Evaluator messages can contain complete source lines, paths and telemetry
// values. Window notifications may be logged by the client. Only pass along
// known categories and numeric positions.
fn failure(action: &str, error: &EvalError) -> String {
    let cause = match error.root_cause() {
        EvalError::UnsupportedBuiltin { .. } | EvalError::UnsupportedBuiltinBehavior { .. } => {
            "unsupported builtin"
        }
        EvalError::UnsupportedConstruct { .. } => "unsupported construct",
        EvalError::UnresolvedSymbol { .. } => "unresolved symbol",
        EvalError::MissingCalibration { .. } => "missing calibration",
        EvalError::TypeError { .. } => "type error",
        EvalError::MissingInput { .. } => "missing input",
        EvalError::MissingHardwareMetadata { .. } => "missing hardware metadata",
        EvalError::BadCall { .. } => "invalid call",
        EvalError::InScript { .. } => "script error",
    };
    format!("{action} failed ({cause}).")
}

// m1-eval flattens parser errors into a string. Accept only a known location
// format. Never copy the parser's explanatory text or source excerpt.
fn scenario_position(error: &EvalError) -> Option<(usize, usize)> {
    let EvalError::UnsupportedConstruct { kind, .. } = error else {
        return None;
    };
    let (line, column) = if let Some(location) =
        kind.strip_prefix("scenario TOML parse error: TOML parse error at line ")
    {
        location.lines().next()?.split_once(", column ")?
    } else {
        kind.strip_prefix("scenario JSON parse error: ")?
            .rsplit_once(" at line ")?
            .1
            .split_once(" column ")?
    };
    Some((line.parse().ok()?, column.parse().ok()?))
}

/// The pinned evaluator accepts unknown top-level fields. Inspect only model
/// names so an older engine cannot produce a trace with the hardware omitted.
/// The evaluator owns all validation of individual model settings.
pub(crate) fn simulation_models(path: &Path, text: &str) -> Result<Option<Vec<String>>, String> {
    #[derive(Deserialize)]
    struct Header {
        #[serde(default, deserialize_with = "present")]
        simulation: Option<BTreeMap<String, IgnoredAny>>,
    }

    // Distinguish an absent table from an explicit null or malformed value.
    fn present<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
        deserializer: D,
    ) -> Result<Option<T>, D::Error> {
        T::deserialize(deserializer).map(Some)
    }

    let invalid = || "Check the scenario format and the [simulation] settings.".to_string();
    let header: Header = if path
        .extension()
        .is_some_and(|s| s.eq_ignore_ascii_case("toml"))
    {
        toml::from_str(text).map_err(|_| invalid())?
    } else {
        serde_json::from_str(text).map_err(|_| invalid())?
    };
    Ok(header.simulation.map(|models| models.into_keys().collect()))
}

pub(crate) fn read_scenario(path: &Path) -> Result<String, String> {
    std::fs::read_to_string(path)
        .map_err(|_| "The scenario file is unreadable. Check its path and encoding.".to_string())
}

/// Load and run a configured TOML or JSON scenario.
fn run_scenario_file(
    lp: &LoadedProject,
    path: &Path,
    calibration: Option<&Path>,
) -> Result<Trace, String> {
    let text = read_scenario(path)?;
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    let scenario = match ext.as_deref() {
        Some("toml") => Scenario::from_toml_str(&text),
        Some("json") => Scenario::from_json_str(&text),
        _ => return Err("The scenario has an unsupported extension. Choose TOML or JSON.".into()),
    }
    .map_err(|error| match scenario_position(&error) {
        Some((line, column)) => {
            format!("The scenario failed to parse at line {line}, column {column}.")
        }
        None => "The scenario failed to parse. Check the format and field values.".into(),
    })?;
    if simulation_models(path, &text)?.is_some() {
        return Err(
            "The embedded evaluator cannot apply [simulation]. Use the trace debugger with a compatible m1-eval. Set M1_EVAL_PATH and restart the server.".into(),
        );
    }
    load_engine(lp, calibration)?
        .run(&scenario)
        .map_err(|e| failure("The scenario run", &e))
}

fn log_error(error: EvalError) -> String {
    let detail = match &error {
        EvalError::MissingInput { .. } => {
            return "The log file is unreadable. Check its path.".into();
        }
        EvalError::UnsupportedConstruct { kind, .. } if kind.starts_with("binary `.ld`") => {
            return "This build lacks the ld feature. Choose a CSV log.".into();
        }
        EvalError::UnsupportedConstruct { kind, .. } if kind.starts_with("log file extension") => {
            return "The log has an unsupported extension. Choose a CSV log.".into();
        }
        EvalError::TypeError { detail } | EvalError::UnsupportedConstruct { kind: detail, .. } => {
            detail
        }
        _ => return failure("Loading the log", &error),
    };
    if let Some(row) = detail
        .strip_prefix("CSV row ")
        .and_then(|s| s.split_once(' '))
        .and_then(|(n, _)| n.parse::<usize>().ok())
    {
        return format!("The log has invalid CSV data at row {row}.");
    }
    "The log failed to parse. Check the header and numeric data.".into()
}

/// Load the engine, attach a configured log, apply any channel overrides, and
/// return the counterfactual replay's trace. With no overrides this is the
/// evaluator's no-op replay (the logged ground truth reproduced verbatim). A
/// missing/unreadable log, an `.ld` log without the `ld` feature, a malformed
/// override spec, or a real override targeting a channel nothing reads is returned
/// as a one-line issue.
fn run_log_counterfactual(
    lp: &LoadedProject,
    path: &Path,
    overrides: &[String],
    calibration: Option<&Path>,
) -> Result<Trace, String> {
    let mut engine = load_engine(lp, calibration)?;
    engine.load_log(path).map_err(log_error)?;
    for spec in overrides {
        engine
            .override_channel(spec)
            .map_err(|e| failure("Applying the override", &e))?;
    }
    engine
        .run_counterfactual_diff()
        .map(|cf| cf.trace)
        .map_err(|e| failure("Replaying the log", &e))
}

/// The pinned evaluator walks nested projects and follows source links. Verify
/// that it would read only editor-owned sources before starting any run.
/// Remove this check once the embedded engine supports strict discovery.
fn embedded_scope_matches(lp: &LoadedProject) -> std::io::Result<bool> {
    let mut pending = vec![lp.root.clone()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            let path = entry.path();
            if kind.is_dir() {
                pending.push(path);
                continue;
            }
            if dir != lp.root
                && entry
                    .file_name()
                    .eq_ignore_ascii_case(m1_workspace::PROJECT_FILE)
            {
                return Ok(false);
            }
            if kind.is_symlink() && path.is_dir() {
                return Ok(false);
            }
            let Some(ext) = path.extension() else {
                continue;
            };
            let owned = if ext.eq_ignore_ascii_case(m1_workspace::SCRIPT_EXT) {
                &lp.script_files
            } else if ext.eq_ignore_ascii_case(m1_workspace::DBC_EXT) {
                &lp.dbc_paths
            } else {
                continue;
            };
            if !kind.is_file() || owned.binary_search(&path).is_err() {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// Build an [`Engine`] from the project's `.m1prj` and optional calibration.
fn load_engine(lp: &LoadedProject, calibration: Option<&Path>) -> Result<Engine, String> {
    if !embedded_scope_matches(lp).map_err(|_| "Cannot verify project sources.".to_string())? {
        return Err(
            "The embedded evaluator cannot isolate this project's sources. Check for nested projects and linked files, or use the debugger with m1-eval --strict-inputs.".into(),
        );
    }
    Engine::load(&lp.m1prj_path, calibration)
        .map_err(|e| failure("Loading the project for evaluation", &e))
}

/// The synthesised offline-default scenario: run every scheduled function at its
/// own rate (`WholeProject`), with no externally-supplied inputs, over a short
/// cycle-aware grid. Channels with no schedule simply do not appear — honest,
/// since the offline default computes only what the project itself drives.
///
/// The base is the auto sentinel (`0.0`): the evaluator derives the exact
/// common grid (the lcm of the project's scheduled rates) itself, so a 200 or
/// 500 Hz project is scheduled exactly — the old hardcoded 100 Hz base is
/// rejected outright by m1-eval ≥ 0.3.0 for such projects. The duration gives
/// the slowest rate two full cycles (bounded). `allow_default_inputs` is the
/// evaluator's explicit opt-in for this offline world. The trace records
/// every substituted input. Hover shows the count.
fn offline_scenario(lp: &LoadedProject) -> Scenario {
    let slowest = lp
        .project
        .symbols()
        .iter()
        .filter_map(|sym| sym.call_rate_hz)
        .fold(None::<f64>, |acc, r| Some(acc.map_or(r, |m| m.min(r))));
    Scenario {
        mode: RunMode::WholeProject,
        initial_state: Vec::new(),
        inputs: Vec::new(),
        io: Vec::new(),
        // Offline editor evaluation has no external serial or CAN scenario.
        serial: Default::default(),
        can: Default::default(),
        duration_s: offline_duration_s(slowest),
        // Auto (0.0): the evaluator derives the exact lcm grid of the declared
        // rates. A project with NO periodic rate has nothing to derive from
        // (the evaluator fails loud on auto-with-empty-schedule), so a nominal
        // 100 Hz grid keeps the run valid — there is nothing rate-gated to
        // misrepresent, and startup functions still run once.
        base_rate_hz: if slowest.is_some() { 0.0 } else { 100.0 },
        overrides: Vec::new(),
        allow_default_inputs: true,
    }
}

/// Two full periods of the slowest scheduled rate, clamped to
/// `[OFFLINE_MIN_DURATION_S, OFFLINE_MAX_DURATION_S]`. `None` (a project with
/// no periodically-scheduled function) gets the minimum bound.
fn offline_duration_s(slowest_rate_hz: Option<f64>) -> f64 {
    match slowest_rate_hz {
        Some(r) if r > 0.0 => (2.0 / r).clamp(OFFLINE_MIN_DURATION_S, OFFLINE_MAX_DURATION_S),
        _ => OFFLINE_MIN_DURATION_S,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eval::config::EvalConfig;
    use crate::project_store::ProjectStore;
    use std::path::{Path, PathBuf};

    /// Path to the in-tree mini fixture (a self-contained, synthetic project —
    /// no proprietary content). It mirrors m1-eval's own `mini`: one `Demo.Update`
    /// function scaling `Speed * Gain` into `Output`.
    fn mini_dir() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mini")
    }

    /// Load the mini fixture through the real [`ProjectStore`] and run `f` against
    /// the resulting [`LoadedProject`] — the same path the backend uses, so the
    /// engine sees exactly the `m1prj`/`m1cfg` the store discovered.
    fn with_mini<R>(f: impl FnOnce(&LoadedProject) -> R) -> R {
        // Each case owns its scenario files. Sharing the source fixture lets
        // one case remove a scenario while another engine enumerates it.
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("Scripts")).unwrap();
        for relative in [
            "Project.m1prj",
            "parameters.m1cfg",
            "Scripts/Demo.Update.m1scr",
        ] {
            std::fs::copy(mini_dir().join(relative), tmp.path().join(relative)).unwrap();
        }
        let store = ProjectStore::new();
        assert!(
            store.discover_and_load(tmp.path()).unwrap(),
            "mini fixture must load"
        );
        store.with_project(|p| f(p.expect("mini project loaded")))
    }

    /// Cycle-aware offline duration: two full periods of the slowest scheduled
    /// rate, clamped so a rate-less project still runs briefly and a very slow
    /// clock cannot make the one-time editor build unbounded.
    #[test]
    fn offline_duration_is_cycle_aware_and_bounded() {
        assert_eq!(offline_duration_s(None), 0.03, "no periodic rate: minimum");
        assert_eq!(
            offline_duration_s(Some(100.0)),
            0.03,
            "fast rate: clamped up to min"
        );
        assert_eq!(offline_duration_s(Some(10.0)), 0.2, "10 Hz: two periods");
        assert_eq!(offline_duration_s(Some(2.0)), 1.0, "2 Hz: two periods");
        assert_eq!(offline_duration_s(Some(0.5)), 2.0, "0.5 Hz: capped");
        assert_eq!(
            offline_duration_s(Some(0.0)),
            0.03,
            "degenerate rate: minimum"
        );
    }

    #[test]
    fn offline_scenario_has_no_external_virtual_inputs() {
        with_mini(|lp| {
            let scenario = offline_scenario(lp);
            assert!(scenario.initial_state.is_empty());
            assert!(scenario.serial.rx.is_empty());
            assert!(scenario.can.rx.is_empty());
        });
    }

    /// A scenario file → a trace whose `Output` column carries the computed value,
    /// tagged with `Provenance::Scenario`. Mirrors m1-eval's own function-mode run.
    #[test]
    fn scenario_path_yields_channel_column() {
        let tmp = tempfile::tempdir().unwrap();
        let scenario = tmp.path().join("idle.toml");
        std::fs::write(
            &scenario,
            "mode = \"function\"\ntarget = \"Demo.Update\"\n\
             duration_s = 0.03\nbase_rate_hz = 100.0\n\
             [[inputs]]\nchannel = \"Root.Demo.Speed\"\nconst = 20.0\n",
        )
        .unwrap();
        let cfg = EvalConfig {
            enabled: true,
            scenario: Some(scenario.clone()),
            ..EvalConfig::default()
        };
        with_mini(|lp| {
            let out = evaluate(lp, &cfg);
            assert_eq!(out.provenance, Provenance::Scenario(scenario.clone()));
            assert!(
                out.issues.is_empty(),
                "clean scenario run: {:?}",
                out.issues
            );
            let col = out
                .trace
                .channels
                .get("Root.Demo.Output")
                .expect("Output column present");
            // 0.03 s at 100 Hz = 3 ticks; Output = 20 * 2.5 (Gain) = 50 each.
            assert_eq!(col, &vec![crate::eval::Value::m1_float(50.0); 3]);
            let replay = evaluate_with_config(lp, &cfg, None);
            assert!(replay.issues.is_empty(), "{:?}", replay.issues);
            assert_eq!(
                replay.trace.channels["Root.Demo.Output"],
                vec![crate::eval::Value::m1_float(0.0); 3]
            );
        });
    }

    /// A scenario path **relative** to the workspace root resolves against it.
    #[test]
    fn relative_scenario_path_resolves_under_root() {
        with_mini(|lp| {
            // Write the scenario inside the project root so a relative path finds it.
            let scen_rel = PathBuf::from("idle.toml");
            std::fs::write(
                lp.root.join(&scen_rel),
                "mode = \"function\"\ntarget = \"Demo.Update\"\n\
                 duration_s = 0.03\nbase_rate_hz = 100.0\n\
                 [[inputs]]\nchannel = \"Root.Demo.Speed\"\nconst = 20.0\n",
            )
            .unwrap();
            let cfg = EvalConfig {
                enabled: true,
                scenario: Some(scen_rel),
                ..EvalConfig::default()
            };
            let out = evaluate(lp, &cfg);
            assert!(
                matches!(out.provenance, Provenance::Scenario(_)),
                "relative scenario resolved: {:?}",
                out.provenance
            );
            assert!(out.trace.channels.contains_key("Root.Demo.Output"));
        });
    }

    /// No scenario and no log → the synthesised offline-default whole-project run,
    /// tagged `Provenance::OfflineDefault`, with no issues.
    #[test]
    fn no_source_is_offline_default() {
        let cfg = EvalConfig::default();
        with_mini(|lp| {
            let out = evaluate(lp, &cfg);
            assert_eq!(out.provenance, Provenance::OfflineDefault);
            assert!(out.issues.is_empty(), "offline run: {:?}", out.issues);
            assert!(!out.trace.time.is_empty());
        });
    }

    /// A missing source must never show values from another run.
    #[test]
    fn missing_scenario_reports_issue_without_values() {
        let cfg = EvalConfig {
            enabled: true,
            scenario: Some(PathBuf::from("/no/such/scenario.toml")),
            ..EvalConfig::default()
        };
        with_mini(|lp| {
            let out = evaluate(lp, &cfg);
            assert!(matches!(out.provenance, Provenance::Scenario(_)));
            assert!(out.trace.time.is_empty() && out.trace.channels.is_empty());
            assert_eq!(
                out.issues.len(),
                1,
                "exactly one fail-loud line: {:?}",
                out.issues
            );
            assert!(
                out.issues[0].contains("scenario") && out.issues[0].contains("unreadable"),
                "issue names the unreadable scenario: {:?}",
                out.issues
            );
        });
    }

    #[test]
    fn source_warnings_omit_paths_and_input_text() {
        let tmp = tempfile::tempdir().unwrap();
        let cases = [
            (
                "toml",
                "mode = \"function\"\nprivate_value = invalid\n",
                "at line 2, column ",
            ),
            (
                "json",
                "{\n\"mode\": \"private_value\",\n\"target\": }",
                "at line 3, column ",
            ),
            (
                "csv",
                "time,private_value\n0,10\n0.01,private_value\n",
                "at row 3",
            ),
            (
                "toml",
                "mode = \"function\"\ntarget = \"private_value\"\nduration_s = 0.04\nbase_rate_hz = 100.0\n",
                "unresolved symbol",
            ),
        ];
        with_mini(|lp| {
            for (ext, input, expected) in cases {
                let path = tmp.path().join(format!("private_value.{ext}"));
                std::fs::write(&path, input).unwrap();
                let mut cfg = EvalConfig {
                    enabled: true,
                    ..EvalConfig::default()
                };
                if ext == "csv" {
                    cfg.log = Some(path);
                } else {
                    cfg.scenario = Some(path);
                }
                let out = evaluate(lp, &cfg);
                assert!(out.trace.time.is_empty() && out.trace.channels.is_empty());
                assert_eq!(out.issues.len(), 1, "{:?}", out.issues);
                let notice = &out.issues[0];
                assert!(notice.contains(expected), "{notice}");
                assert!(!notice.contains("private_value"), "{notice}");
                assert_eq!(notice.lines().count(), 1);
            }
        });
    }

    #[test]
    fn wrong_extension_scenario_reports_issue_without_values() {
        let tmp = tempfile::tempdir().unwrap();
        let scenario = tmp.path().join("idle.yaml");
        std::fs::write(&scenario, "mode: function").unwrap();
        let cfg = EvalConfig {
            enabled: true,
            scenario: Some(scenario),
            ..EvalConfig::default()
        };
        with_mini(|lp| {
            let out = evaluate(lp, &cfg);
            assert!(out.trace.time.is_empty() && out.trace.channels.is_empty());
            assert_eq!(out.issues.len(), 1, "{:?}", out.issues);
            assert!(
                out.issues[0].contains("unsupported extension"),
                "{:?}",
                out.issues
            );
        });
    }

    #[test]
    fn ld_log_without_feature_reports_issue_without_values() {
        let tmp = tempfile::tempdir().unwrap();
        let log = tmp.path().join("run.ld");
        std::fs::write(&log, b"not really a binary ld file").unwrap();
        let cfg = EvalConfig {
            enabled: true,
            log: Some(log),
            ..EvalConfig::default()
        };
        with_mini(|lp| {
            let out = evaluate(lp, &cfg);
            assert!(matches!(out.provenance, Provenance::Log(_)));
            assert!(out.trace.time.is_empty() && out.trace.channels.is_empty());
            assert_eq!(out.issues.len(), 1, "{:?}", out.issues);
            assert!(
                out.issues[0].contains("ld") && out.issues[0].contains("feature"),
                "issue names the missing ld feature: {:?}",
                out.issues
            );
        });
    }

    #[test]
    fn missing_log_reports_issue_without_values() {
        let cfg = EvalConfig {
            enabled: true,
            log: Some(PathBuf::from("/no/such/run.csv")),
            ..EvalConfig::default()
        };
        with_mini(|lp| {
            let out = evaluate(lp, &cfg);
            assert!(out.trace.time.is_empty() && out.trace.channels.is_empty());
            assert_eq!(out.issues.len(), 1, "{:?}", out.issues);
            assert!(out.issues[0].contains("log"), "{:?}", out.issues);
        });
    }

    /// A configured `.csv` log with **no** override reproduces the log verbatim: an
    /// empty override set is the evaluator's documented no-op invariant (`--log`
    /// with no `--override`), so the counterfactual has an empty downstream cone and
    /// simply replays the logged ground truth. The run therefore succeeds with
    /// [`Provenance::Log`] and no issue — the logged (measured) channels are carried
    /// straight through. (This is the E1 state until `EvalConfig` grows an override
    /// field; with an override, the cone recomputes — see
    /// `log_with_override_yields_log_provenance_trace`.)
    #[test]
    fn log_without_override_reproduces_log_verbatim() {
        let tmp = tempfile::tempdir().unwrap();
        let log = tmp.path().join("run.csv");
        std::fs::write(
            &log,
            "time,Root.Demo.Speed,Root.Demo.Output\n0,20,50\n0.01,20,50\n",
        )
        .unwrap();
        let cfg = EvalConfig {
            enabled: true,
            log: Some(log.clone()),
            ..EvalConfig::default()
        };
        with_mini(|lp| {
            let out = evaluate(lp, &cfg);
            assert_eq!(
                out.provenance,
                Provenance::Log(log.clone()),
                "a log with no override is the no-op counterfactual: replay the log"
            );
            assert!(
                out.issues.is_empty(),
                "the no-op replay does not fail loud: {:?}",
                out.issues
            );
            assert!(
                out.trace.channels.contains_key("Root.Demo.Output"),
                "the replayed trace carries the logged channels verbatim: {:?}",
                out.trace.channels.keys().collect::<Vec<_>>()
            );
        });
    }

    /// The log branch *with* an override recomputes the override's downstream cone
    /// and yields a `Provenance::Log` trace. This exercises the successful log path
    /// the public `evaluate` cannot yet reach (no override field on `EvalConfig`),
    /// proving the plumbing is correct for when one is added.
    #[test]
    fn log_with_override_yields_log_provenance_trace() {
        let tmp = tempfile::tempdir().unwrap();
        let log = tmp.path().join("run.csv");
        std::fs::write(
            &log,
            "time,Root.Demo.Speed,Root.Demo.Output\n0,20,50\n0.01,20,50\n",
        )
        .unwrap();
        with_mini(|lp| {
            // Override Speed so the Demo.Update cone (which reads Speed) recomputes.
            let trace = run_log_counterfactual(
                lp,
                &log,
                &["Root.Demo.Speed=40".to_string()],
                lp.m1cfg_path.as_deref(),
            )
            .expect("log counterfactual with an override succeeds");
            assert!(
                trace.channels.contains_key("Root.Demo.Output"),
                "the recomputed cone carries Output: {:?}",
                trace.channels.keys().collect::<Vec<_>>()
            );
        });
    }

    /// A failed scenario takes precedence even when a log is configured.
    #[test]
    fn scenario_checked_before_log() {
        let cfg = EvalConfig {
            enabled: true,
            scenario: Some(PathBuf::from("/no/such/scenario.toml")),
            log: Some(PathBuf::from("/no/such/run.csv")),
            ..EvalConfig::default()
        };
        with_mini(|lp| {
            let out = evaluate(lp, &cfg);
            assert!(out.trace.time.is_empty() && out.trace.channels.is_empty());
            // Only the scenario issue — the log is never reached.
            assert_eq!(out.issues.len(), 1, "{:?}", out.issues);
            assert!(out.issues[0].contains("scenario"), "{:?}", out.issues);
        });
    }
}
