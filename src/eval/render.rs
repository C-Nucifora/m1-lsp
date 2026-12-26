// SPDX-License-Identifier: GPL-3.0-or-later
//! Rendering a cached [`m1_eval::Trace`] into hover markdown.
//!
//! This is the *view* half of the eval integration: given a channel path, the
//! cached trace, its [`Provenance`], and a [`TickPolicy`], produce the small
//! markdown fragment hover appends after the existing type/symbol information. It
//! owns no evaluation logic — it reads a column out of the trace and formats one
//! number, honestly labelled.
//!
//! ## Honesty
//!
//! An evaluated number is only as trustworthy as where it came from, so the
//! fragment is explicit about that:
//!
//! - A [`Provenance::OfflineDefault`] value is the evaluator's default world (no
//!   scenario, no log) — most channels then read calibration defaults / zero-seeded
//!   inputs / Tier-3 stubs, so the fragment appends `(experimental offline default — no
//!   scenario)`. An offline number is never presented as if it were measured.
//! - A channel flagged [`m1_eval::Trace::is_external`] is externally driven
//!   (scenario-fed or a documented Tier-3 stub) rather than computed; the fragment
//!   appends `(externally driven)` so an input is never mistaken for an output.
//!
//! Both suffixes can apply at once (an offline-default run whose value is also an
//! external stub), in which case both are shown.

use crate::eval::config::TickPolicy;
use crate::eval::engine::Provenance;
use crate::eval::{Trace, Value};
use m1_eval::M1Scalar;

/// Render a single [`Value`] as its bare display text (no surrounding backticks —
/// the caller wraps it). Mirrors the trace's own CSV/JSON scalar rendering so the
/// number a user sees in hover matches an exported trace:
///
/// - numbers print bare (`50`, `-3`, `2.5`); floats use the shortest round-tripping
///   form (an integral float prints as `50`, not `50.0`),
/// - booleans print `true` / `false`,
/// - an enum prints its `member` name (the human-meaningful form, matching the
///   enum-member styling elsewhere in hover),
/// - a string prints verbatim.
pub fn value_markdown(v: &Value) -> String {
    match v {
        Value::Bool(b) => b.to_string(),
        Value::M1(M1Scalar::Integer(x)) => x.to_string(),
        Value::M1(M1Scalar::UnsignedInteger(x)) => x.to_string(),
        Value::M1(M1Scalar::FloatingPoint(x)) => {
            if x.is_finite() {
                x.to_string()
            } else {
                fmt_f64(f64::from(*x))
            }
        }
        Value::M1(M1Scalar::FixedPoint7dps(x)) => x.to_string(),
        Value::Enum { member, .. } => member.clone(),
        Value::Str(s) => s.clone(),
    }
}

/// Format an `f64` compactly: the shortest representation that round-trips, with
/// non-finite values spelled out. Used for trace timestamps and non-finite M1
/// floats; finite M1 scalars retain their original width when formatted.
fn fmt_f64(x: f64) -> String {
    if x.is_nan() {
        "NaN".to_string()
    } else if x.is_infinite() {
        if x > 0.0 { "Infinity" } else { "-Infinity" }.to_string()
    } else {
        format!("{x}")
    }
}

/// Build the hover value fragment for a channel `path`, or `None` when the trace
/// has no column for it (a group/function/table/parameter the run did not produce
/// a value for simply gets no value line — honest, not an error).
///
/// The value is read at the tick chosen by `tick` ([`TickPolicy::Last`] by default
/// — the settled value of a bounded run). The fragment leads with a blank line so
/// it appends cleanly after the existing symbol markdown:
///
/// ```text
///
/// value: `50` (@ t=0.02s)
/// ```
///
/// followed by any honesty suffix (see the module docs): `(experimental offline default — no
/// scenario)` for [`Provenance::OfflineDefault`], and `(externally driven)` when
/// the channel is [`Trace::is_external`]. An empty column (a channel key present
/// but with no recorded ticks) also yields `None`.
pub fn eval_hover_fragment(
    path: &str,
    trace: &Trace,
    provenance: &Provenance,
    tick: TickPolicy,
) -> Option<String> {
    let column = trace.channels.get(path)?;
    let (value, index) = sample(column, trace.time.len(), tick)?;
    let mut frag = value_fragment(value, trace, provenance, Some((index, tick)));
    // `(externally driven)` is a *channel* property — an externally-fed input vs.
    // a computed output — so it only applies to a channel fragment, not an
    // expression one. Both honesty suffixes can apply at once.
    if trace.is_external(path) {
        frag.push_str(" (externally driven)");
    }
    Some(frag)
}

/// Build the hover value fragment for an expression occurrence at
/// `(file_name, byte_offset)`, or `None` when [`Trace::exprs`] holds no column for
/// that site.
///
/// The evaluator records calls in execution order without tick IDs. A site
/// can run twice on one tick and skip the next, so even matching lengths
/// cannot establish a timestamp. Only named selections have a known value.
/// Use the saved script to match the evaluator's byte offsets.
pub fn eval_expr_fragment(
    file_name: &str,
    byte_offset: usize,
    trace: &Trace,
    provenance: &Provenance,
    tick: TickPolicy,
) -> Option<String> {
    let column = trace.exprs.get(&(file_name.to_string(), byte_offset))?;
    let value = match tick {
        TickPolicy::First => column.first()?,
        TickPolicy::Last => column.last()?,
        TickPolicy::Index(_) => return None,
    };
    Some(value_fragment(value, trace, provenance, None))
}

/// Channel columns are dense from the first write through the end of the
/// run. Both evaluator runners fill held samples after every tick. A late
/// first write leaves the leading ticks empty, never backfilled.
pub(crate) fn sample(column: &[Value], ticks: usize, tick: TickPolicy) -> Option<(&Value, usize)> {
    match tick {
        TickPolicy::First => Some((column.first()?, ticks.saturating_sub(column.len()))),
        TickPolicy::Last => Some((column.last()?, ticks.saturating_sub(1))),
        TickPolicy::Index(index) => {
            let first = ticks.checked_sub(column.len())?;
            Some((column.get(index.checked_sub(first)?)?, index))
        }
    }
}

fn value_fragment(
    value: &Value,
    trace: &Trace,
    provenance: &Provenance,
    position: Option<(usize, TickPolicy)>,
) -> String {
    let mut frag = format!("\n\nvalue: `{}`", value_markdown(value));
    if let Some((time_idx, tick)) = position
        && let Some(t) = trace.time.get(time_idx)
    {
        frag.push_str(&format!(" (@ t={}s)", fmt_f64(*t)));
        if let TickPolicy::Index(index) = tick {
            frag.push_str(&format!(" (tick {index})"));
        }
    }
    if *provenance == Provenance::OfflineDefault {
        // Conspicuous, honest labelling: this number is experimental — it came
        // from the synthesised offline world, not a configured run — and any
        // default-substituted inputs are counted so the reader knows how much
        // of it was guessed (the full per-channel report is on the trace).
        frag.push_str(" (experimental offline default — no scenario)");
        if !trace.defaulted.is_empty() {
            frag.push_str(&format!(
                " ({} input{} defaulted)",
                trace.defaulted.len(),
                if trace.defaulted.len() == 1 { "" } else { "s" }
            ));
        }
    }
    frag
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// A trace with a single channel column over a two-tick axis.
    fn trace_with(path: &str, col: Vec<Value>) -> Trace {
        let mut tr = Trace::new();
        for (i, v) in col.into_iter().enumerate() {
            tr.push_tick(i as f64 * 0.01);
            tr.record_channel(path, v);
        }
        tr
    }

    /// A trace with a single expression column at `(file, offset)` over a
    /// matching-length time axis.
    fn trace_with_expr(file: &str, offset: usize, col: Vec<Value>) -> Trace {
        let mut tr = Trace::new();
        for (i, v) in col.into_iter().enumerate() {
            tr.push_tick(i as f64 * 0.01);
            tr.record_expr((file.to_string(), offset), v);
        }
        tr
    }

    // ---- value_markdown ----

    #[test]
    fn integral_float_renders_without_trailing_decimal() {
        assert_eq!(value_markdown(&Value::m1_float(50.0)), "50");
    }

    #[test]
    fn fractional_float_renders_compactly() {
        assert_eq!(value_markdown(&Value::m1_float(2.5)), "2.5");
    }

    #[test]
    fn m1_float_rendering_preserves_the_short_f32_representation() {
        assert_eq!(value_markdown(&Value::m1_float(0.1)), "0.1");
        assert_eq!(value_markdown(&Value::m1_float(-0.1)), "-0.1");
        assert_eq!(value_markdown(&Value::m1_float(f32::INFINITY)), "Infinity");
        assert_eq!(
            value_markdown(&Value::m1_float(f32::NEG_INFINITY)),
            "-Infinity"
        );
        assert_eq!(value_markdown(&Value::m1_float(f32::NAN)), "NaN");
    }

    #[test]
    fn int_uint_bool_render_plainly() {
        assert_eq!(value_markdown(&Value::m1_integer(-3)), "-3");
        assert_eq!(value_markdown(&Value::m1_unsigned(7)), "7");
        assert_eq!(value_markdown(&Value::Bool(true)), "true");
        assert_eq!(value_markdown(&Value::Bool(false)), "false");
    }

    #[test]
    fn enum_renders_member_name_not_id() {
        let v = Value::Enum {
            id: 3,
            member: "Driving".into(),
        };
        assert_eq!(value_markdown(&v), "Driving");
    }

    #[test]
    fn string_renders_verbatim() {
        assert_eq!(value_markdown(&Value::Str("hello".into())), "hello");
    }

    // ---- eval_hover_fragment ----

    #[test]
    fn scenario_channel_shows_value_and_time() {
        let tr = trace_with("Root.Demo.Output", vec![Value::m1_float(50.0); 3]);
        let frag = eval_hover_fragment(
            "Root.Demo.Output",
            &tr,
            &Provenance::Scenario(PathBuf::from("s.toml")),
            TickPolicy::Last,
        )
        .expect("a channel with a column yields a fragment");
        assert!(frag.contains("value: `50`"), "got: {frag}");
        // Last tick of a 3-tick run at 0.01s spacing is t=0.02s.
        assert!(frag.contains("(@ t=0.02s)"), "got: {frag}");
        // A configured scenario carries no honesty suffix.
        assert!(!frag.contains("offline default"), "got: {frag}");
        assert!(!frag.contains("externally driven"), "got: {frag}");
        // Leads with a blank line so it appends after the symbol markdown.
        assert!(frag.starts_with("\n\n"), "got: {frag:?}");
    }

    #[test]
    fn offline_default_value_is_labelled() {
        let tr = trace_with("Root.Demo.Output", vec![Value::m1_float(50.0)]);
        let frag = eval_hover_fragment(
            "Root.Demo.Output",
            &tr,
            &Provenance::OfflineDefault,
            TickPolicy::Last,
        )
        .expect("fragment present");
        assert!(frag.contains("value: `50`"), "got: {frag}");
        assert!(
            frag.contains("(experimental offline default — no scenario)"),
            "offline default must be labelled: {frag}"
        );
    }

    #[test]
    fn external_channel_is_labelled() {
        let mut tr = trace_with("Root.Demo.CanIn", vec![Value::m1_integer(1)]);
        tr.mark_external("Root.Demo.CanIn");
        let frag = eval_hover_fragment(
            "Root.Demo.CanIn",
            &tr,
            &Provenance::Scenario(PathBuf::from("s.toml")),
            TickPolicy::Last,
        )
        .expect("fragment present");
        assert!(
            frag.contains("(externally driven)"),
            "external channel must be labelled: {frag}"
        );
    }

    #[test]
    fn offline_and_external_show_both_suffixes() {
        let mut tr = trace_with("Root.Demo.CanIn", vec![Value::m1_integer(1)]);
        tr.mark_external("Root.Demo.CanIn");
        let frag = eval_hover_fragment(
            "Root.Demo.CanIn",
            &tr,
            &Provenance::OfflineDefault,
            TickPolicy::Last,
        )
        .unwrap();
        assert!(
            frag.contains("(experimental offline default — no scenario)"),
            "got: {frag}"
        );
        assert!(frag.contains("(externally driven)"), "got: {frag}");
    }

    #[test]
    fn missing_channel_yields_none() {
        let tr = trace_with("Root.Demo.Output", vec![Value::m1_float(50.0)]);
        assert!(
            eval_hover_fragment(
                "Root.Demo.Nope",
                &tr,
                &Provenance::OfflineDefault,
                TickPolicy::Last
            )
            .is_none(),
            "a path with no column gets no value line"
        );
    }

    #[test]
    fn empty_column_yields_none() {
        // A channel key present but with no recorded ticks renders nothing.
        let mut tr = Trace::new();
        tr.channels.insert("Root.Demo.Output".into(), Vec::new());
        assert!(
            eval_hover_fragment(
                "Root.Demo.Output",
                &tr,
                &Provenance::OfflineDefault,
                TickPolicy::Last
            )
            .is_none()
        );
    }

    #[test]
    fn first_tick_policy_reads_first_value_and_time() {
        let tr = trace_with(
            "Root.Demo.Output",
            vec![
                Value::m1_float(10.0),
                Value::m1_float(20.0),
                Value::m1_float(30.0),
            ],
        );
        let frag = eval_hover_fragment(
            "Root.Demo.Output",
            &tr,
            &Provenance::Scenario(PathBuf::from("s.toml")),
            TickPolicy::First,
        )
        .unwrap();
        assert!(frag.contains("value: `10`"), "first tick value: {frag}");
        assert!(frag.contains("(@ t=0s)"), "first tick time: {frag}");
    }

    #[test]
    fn numeric_ticks_do_not_backfill_a_late_channel() {
        let mut trace = Trace::new();
        let channel = "Root.Demo.Output";
        trace.push_tick(0.0);
        trace.push_tick(0.01);
        trace.record_channel(channel, Value::m1_integer(12));
        trace.push_tick(0.02);
        trace.record_channel(channel, Value::m1_integer(17));
        let source = Provenance::Scenario("bench.toml".into());
        let hover = |tick| eval_hover_fragment(channel, &trace, &source, tick);
        assert!(hover(TickPolicy::Index(0)).is_none());
        assert!(hover(TickPolicy::First).unwrap().contains("@ t=0.01s"));
        assert!(
            hover(TickPolicy::Index(1))
                .unwrap()
                .contains("`12` (@ t=0.01s) (tick 1)")
        );
        assert!(
            hover(TickPolicy::Index(2))
                .unwrap()
                .contains("`17` (@ t=0.02s) (tick 2)")
        );
        assert!(hover(TickPolicy::Index(3)).is_none());
    }

    // ---- eval_expr_fragment (E5) ----

    #[test]
    fn expression_occurrences_do_not_claim_tick_times() {
        let tr = trace_with_expr("demo.m1scr", 42, vec![Value::m1_integer(7); 3]);
        let source = Provenance::Scenario("s.toml".into());
        let hover = |tick| eval_expr_fragment("demo.m1scr", 42, &tr, &source, tick);
        for tick in [TickPolicy::First, TickPolicy::Last] {
            let frag = hover(tick).expect("a recorded (script, offset) yields a fragment");
            assert!(frag.contains("value: `7`"), "got: {frag}");
            assert!(!frag.contains("@ t="), "expression time is unknown: {frag}");
            assert!(frag.starts_with("\n\n"), "got: {frag:?}");
        }
        // Even one sample per tick on average cannot prove when a site ran.
        assert!(hover(TickPolicy::Index(1)).is_none());
    }

    #[test]
    fn absent_expr_site_yields_none() {
        // A sparse miss — the run never recorded this site — is honest, not an
        // error: no value line at all.
        let tr = trace_with_expr("demo.m1scr", 42, vec![Value::m1_integer(7)]);
        assert!(
            eval_expr_fragment(
                "demo.m1scr",
                99,
                &tr,
                &Provenance::Scenario(PathBuf::from("s.toml")),
                TickPolicy::Last
            )
            .is_none(),
            "an offset with no recorded expr column gets no value line"
        );
        // A different file name with the same offset is also a miss.
        assert!(
            eval_expr_fragment(
                "other.m1scr",
                42,
                &tr,
                &Provenance::Scenario(PathBuf::from("s.toml")),
                TickPolicy::Last
            )
            .is_none(),
            "the key is (script, offset) — a different script does not match"
        );
    }

    #[test]
    fn offline_default_expr_is_labelled() {
        let tr = trace_with_expr("demo.m1scr", 42, vec![Value::m1_float(2.5)]);
        let frag = eval_expr_fragment(
            "demo.m1scr",
            42,
            &tr,
            &Provenance::OfflineDefault,
            TickPolicy::Last,
        )
        .expect("fragment present");
        assert!(frag.contains("value: `2.5`"), "got: {frag}");
        assert!(
            frag.contains("(experimental offline default — no scenario)"),
            "offline-default expr value must be labelled: {frag}"
        );
    }

    #[test]
    fn expr_fragment_never_shows_externally_driven() {
        // `(externally driven)` is a channel-only concept; even if a channel of the
        // same trace is external, an expression fragment never carries the suffix.
        let mut tr = trace_with_expr("demo.m1scr", 42, vec![Value::m1_integer(1)]);
        tr.mark_external("Root.Demo.CanIn");
        let frag = eval_expr_fragment(
            "demo.m1scr",
            42,
            &tr,
            &Provenance::Scenario(PathBuf::from("s.toml")),
            TickPolicy::Last,
        )
        .unwrap();
        assert!(
            !frag.contains("externally driven"),
            "expr fragment must not carry the channel-only suffix: {frag}"
        );
    }

    #[test]
    fn empty_expr_column_yields_none() {
        let mut tr = Trace::new();
        tr.exprs.insert(("demo.m1scr".to_string(), 42), Vec::new());
        assert!(
            eval_expr_fragment(
                "demo.m1scr",
                42,
                &tr,
                &Provenance::OfflineDefault,
                TickPolicy::Last
            )
            .is_none()
        );
    }
}
