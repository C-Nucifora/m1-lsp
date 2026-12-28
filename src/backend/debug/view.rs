//! Cursor movement and conditions never evaluate arbitrary script text.
use super::run::{Data, Event, Replay};
use super::{Advance, Breakpoint, DebugRequest};
use crate::line_index::PositionEncoding;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use tower_lsp::jsonrpc::{Error, Result};
use tower_lsp::lsp_types::{Location, Range};

struct Condition<'a> {
    values: &'a [Value],
    operator: &'a str,
    expected: Value,
}

impl<'a> Condition<'a> {
    fn parse(data: &'a Data, text: &'a str) -> Result<Self> {
        let invalid =
            || Error::invalid_params("Use a channel comparison such as Root.Fan.Requested == 1.");
        let at = text.find(['<', '>', '!', '=']).ok_or_else(invalid)?;
        let (channel, tail) = text.split_at(at);
        let op = ["==", "!=", ">=", "<=", ">", "<"]
            .into_iter()
            .find(|op| tail.starts_with(op))
            .ok_or_else(invalid)?;
        let expected: Value =
            serde_json::from_str(tail[op.len()..].trim()).map_err(|_| invalid())?;
        if !(expected.is_number()
            || (matches!(op, "==" | "!=") && (expected.is_boolean() || expected.is_string())))
        {
            return Err(invalid());
        }
        let values = data.channels.get(channel.trim()).ok_or_else(|| {
            Error::invalid_params("Unknown breakpoint channel. Use a channel from this trace.")
        })?;
        Ok(Self {
            values,
            operator: op,
            expected,
        })
    }

    fn matches(&self, tick: usize) -> bool {
        let actual = &self.values[tick];
        if actual.is_null() {
            return false;
        }
        if let (Some(a), Some(b)) = (actual.as_f64(), self.expected.as_f64()) {
            return match self.operator {
                "==" => a == b,
                "!=" => a != b,
                ">" => a > b,
                ">=" => a >= b,
                "<" => a < b,
                "<=" => a <= b,
                _ => false,
            };
        }
        match self.operator {
            "==" => actual == &self.expected,
            "!=" => actual != &self.expected,
            _ => false,
        }
    }
}

struct Stop<'a> {
    source: Option<(&'a str, u32)>,
    condition: Option<Condition<'a>>,
}

impl Replay {
    fn events(&self) -> &[Event] {
        self.data.debug.as_ref().map_or(&[], |d| &d.events)
    }

    /// The evaluator orders events by execution tick. Seeking one tick
    /// should not walk every calculation in a long recording.
    fn at_tick(&self, tick: usize) -> std::ops::Range<usize> {
        let events = self.events();
        events.partition_point(|e| e.tick < tick)..events.partition_point(|e| e.tick <= tick)
    }

    fn source(&self, event: &Event, enc: PositionEncoding) -> Option<Location> {
        let (uri, index) = self.scripts.get(&event.script.to_ascii_lowercase())?;
        let text = index.shared_text();
        text.get(event.offset..event.end)?;
        Some(Location::new(
            uri.clone(),
            Range::new(
                index.position(event.offset, enc),
                index.position(event.end, enc),
            ),
        ))
    }

    fn stop<'a>(&'a self, point: &'a Breakpoint) -> Result<Stop<'a>> {
        let condition = point
            .condition
            .as_deref()
            .map(|s| Condition::parse(&self.data, s))
            .transpose()?;
        let source = match (&point.uri, point.line) {
            (None, None) if condition.is_some() => None,
            (Some(uri), Some(line)) => {
                if self.data.debug.is_none() {
                    return Err(Error::invalid_params(
                        "Source breakpoints require m1-eval with --debug-trace. Use a channel condition instead.",
                    ));
                }
                let Some((name, _)) = self.scripts.iter().find(|(_, (source, _))| source == uri)
                else {
                    return Err(Error::invalid_params(
                        "A breakpoint must identify a unique script in this project.",
                    ));
                };
                Some((name.as_str(), line))
            }
            _ => {
                return Err(Error::invalid_params(
                    "Choose a source line or a channel condition.",
                ));
            }
        };
        Ok(Stop { source, condition })
    }

    fn cursor(
        &self,
        request: &DebugRequest,
        enc: PositionEncoding,
    ) -> Result<(usize, Option<&'static str>)> {
        let n = self.data.time.len();
        let tick = request.tick;
        if tick >= n {
            return Err(Error::invalid_params(format!(
                "Choose a tick between 0 and {}.",
                n - 1
            )));
        }
        let Some(direction) = request.advance else {
            return Ok((tick, None));
        };
        let stops = request
            .breakpoints
            .iter()
            .map(|point| self.stop(point))
            .collect::<Result<Vec<_>>>()?;
        if stops.is_empty() {
            return Err(Error::invalid_params(
                "Add a source breakpoint or a channel condition before continuing.",
            ));
        }
        let test = |t: &usize| {
            stops.iter().any(|stop| {
                stop.condition
                    .as_ref()
                    .is_none_or(|condition| condition.matches(*t))
                    && stop.source.is_none_or(|(name, line)| {
                        self.events()[self.at_tick(*t)].iter().any(|event| {
                            event.script.eq_ignore_ascii_case(name)
                                && self
                                    .source(event, enc)
                                    .is_some_and(|loc| loc.range.start.line == line)
                        })
                    })
            })
        };
        let hit = match direction {
            Advance::Next => (tick + 1..n).find(test),
            Advance::Previous => (0..tick).rev().find(test),
        };
        Ok(match hit {
            Some(t) => (t, Some("Breakpoint reached.")),
            None => (tick, Some("No matching breakpoint in that direction.")),
        })
    }

    fn calculations(
        &self,
        tick: usize,
        inspect: Option<usize>,
        enc: PositionEncoding,
    ) -> Result<Vec<Value>> {
        let events = self.events();
        let ids: Vec<usize> = if let Some(index) = inspect {
            if events.get(index).is_none_or(|e| e.tick != tick) {
                return Err(Error::invalid_params(
                    "Choose a calculation from the current tick.",
                ));
            }
            // Inputs can refer to an earlier tick's state. Traverse iteratively
            // so long chains do not consume the language server's call stack.
            let mut pending = vec![index];
            let mut ids = BTreeSet::new();
            while let Some(i) = pending.pop() {
                if ids.insert(i) {
                    pending.extend(&events[i].inputs);
                }
            }
            ids.into_iter().collect()
        } else {
            self.at_tick(tick).collect()
        };
        Ok(ids.into_iter().map(|i| {
            let e = &events[i];
            let location = self.source(e, enc);
            let expression = self.scripts.get(&e.script.to_ascii_lowercase()).and_then(|(_, index)|
                index.shared_text().get(e.offset..e.end).map(str::to_owned));
            json!({"id": i, "tick": e.tick, "phase": e.phase, "kind": e.kind, "name": e.name,
                "value": e.value, "inputs": e.inputs, "script": e.script, "location": location, "expression": expression})
        }).collect())
    }

    pub(super) fn view(
        &self,
        request: &DebugRequest,
        baseline: Option<&Replay>,
        enc: PositionEncoding,
    ) -> Result<Value> {
        let (tick, notice) = self.cursor(request, enc)?;
        let data = &self.data;
        let other = baseline.map(|b| &b.data);
        if other.is_some_and(|b| b.time != data.time) {
            return Err(Error::invalid_params(
                "Compare runs with the same tick times and duration.",
            ));
        }
        let mut names: BTreeSet<_> = data.channels.keys().collect();
        let mut differences = vec![];
        if let Some(b) = other {
            names.extend(b.channels.keys());
            for name in &names {
                let current = data.channels.get(*name);
                let previous = b.channels.get(*name);
                if let Some(first) = (0..data.time.len())
                    .find(|&t| current.map(|v| &v[t]) != previous.map(|v| &v[t]))
                {
                    differences.push(json!({"name": name, "tick": first, "before": previous.map(|v| &v[first]), "after":current.map(|v| &v[first])}));
                }
            }
        }
        let mut watches = Vec::new();
        for name in &request.watches {
            let samples = data.channels.get(name);
            let before = other.and_then(|d| d.channels.get(name));
            let origin = data
                .channel_sources
                .get(name)
                .and_then(|v| v[tick].as_deref())
                .or_else(|| data.external.contains(name).then_some("external"));
            watches.push(
                json!({"name": name, "samples": samples, "baseline": before, "origin": origin}),
            );
        }
        Ok(json!({
            "tick":tick, "time":data.time[tick], "ticks":data.time.len(), "notice":notice,
            "execution":data.debug.is_some(), "channels":names, "inputs":data.external,
            "watches":watches, "differences":differences, "events":self.calculations(tick, request.inspect, enc)?,
        }))
    }
}
