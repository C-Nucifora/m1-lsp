# m1-lsp

A [Language Server Protocol](https://microsoft.github.io/language-server-protocol/)
server for the MoTeC M1 script language (`.m1scr`). It is the integration
layer at the top of the M1 toolchain: parsing through
[m1-core](https://github.com/C-Nucifora/m1-core), live lint and type
diagnostics through [m1-lint](https://github.com/C-Nucifora/m1-lint) and
[m1-typecheck](https://github.com/C-Nucifora/m1-typecheck), and formatting
through [m1-fmt](https://github.com/C-Nucifora/m1-fmt).

It speaks plain LSP over stdio and works with any LSP client. Ready-made
integrations exist for VS Code
([m1-vscode](https://github.com/nedlane/m1-vscode)) and Neovim
([nvim-m1](https://github.com/C-Nucifora/nvim-m1)) — both bundle the server,
so most users never install it directly.

## Features

- **Diagnostics** — syntax errors, lint findings, and project-aware type
  diagnostics, live on open/change/save. Project-scope audit findings are
  published against the `Project.m1prj` itself, so the editor matches what the
  CLIs report.
- **Project awareness** — the nearest `Project.m1prj`, `parameters.m1cfg`,
  and `.m1dbc` files are discovered and loaded automatically, giving symbols
  their real types and units; the model reloads when those files change.
- **Navigation and insight** — hover (types, units, enum members, library
  signatures), go-to-definition, references and document highlights with
  read/write classification, document symbols, call hierarchy over the
  cross-script channel data-flow graph, folding, and semantic tokens.
- **Editing support** — completion (project symbols, locals, library
  methods), signature help, inlay type hints, local rename, code-action
  quick-fixes (including a whole-file "fix all auto-fixable lint issues"),
  whole-document and range formatting via `m1-fmt`, and a call-rate code lens
  per script.

Channel references are resolved through each script's group scope, so the
same channel written group-relative in one script and read full-path in
another collapses onto one entity — navigation follows the project's real
data flow, not textual spellings.

Each server resolves navigation and diagnostics within its own project. A
nested `Project.m1prj` starts a separate project. Saving a script refreshes
inferred return types and channel writes for callers in the same project.

Workspace symbol search accepts a path fragment and filters. For example,
`tag:"Cooling Fan" security:"Master Calibration"` finds matching components
and `rate:100Hz Fan` finds scheduled fan scripts. Rates also accept plain
numbers or `Startup`. Use JSON string escaping for quotes in a tag.

## Install

Prebuilt binaries for Linux x64, Windows x64, and Apple-Silicon macOS are
attached to each [release](https://github.com/C-Nucifora/m1-lsp/releases)
(the editor integrations consume these automatically). Or build from source:

```sh
cargo install --git https://github.com/C-Nucifora/m1-lsp.git --tag <latest>
```

Intel-Mac binaries are not published (GitHub no longer reliably provides
Intel-Mac CI runners) — build from source there and point your editor at the
binary.

Run with no arguments to start the server over stdio (how editors launch it).
`m1-lsp --scaffold-config` prints a starter `m1-tools.toml`; see the
[m1-tools configuration docs](https://github.com/C-Nucifora/m1-tools#configuration)
for how that file is shared across the toolchain. A minimal hand-rolled
Neovim setup (no plugin) lives in [`editors/nvim/`](editors/nvim/).

## Inspect a simulation tick

To see channel values on hover, enable evaluation and select an
[m1-eval scenario](https://github.com/C-Nucifora/m1-eval/blob/main/docs/cli.md).
For example, an LSP client can send the following as `initializationOptions`.
The same settings go in `params.settings` on `workspace/didChangeConfiguration`.
Include any other editor settings you want to keep.

```json
{
  "eval": {
    "enabled": true,
    "scenario": "scenarios/bench.toml",
    "tick": 2,
    "inlay_values": true
  }
}
```

At 100 Hz, tick 2 is 20 ms into the run. Hover shows the channel's value
and time. Set `inlay_values` to `false` to hide inline values while keeping
hover. Both evaluation and inline values default to off.

- Use an integer starting at 0 to inspect the same tick across channels.
  A channel stays blank until its first write. For an out-of-range tick,
  the server warns with the available range and hides values.
- `"first"` and `"last"` select each channel's first or last recorded
  sample. The default is `"last"`. Only these named selectors support
  expression values. Calls have no recorded tick IDs, so expression hovers
  omit the time.
- Replace `scenario` with `"log": "logs/run.csv"` to inspect logged
  channels. Paths are relative to the directory containing `Project.m1prj`
  or absolute. A TOML or JSON scenario takes precedence over a log.
- With neither file selected, the server labels its experimental offline
  defaults. If a selected file fails, the server warns and shows no values.
  Save edits before inspecting a run. Evaluation uses files on disk and
  hides values in a script with unsaved changes. Each project owns its
  scripts, including when one project is nested inside another.

Clients can check `capabilities.experimental.m1EvalTick` in the initialize
result before sending an integer. Older servers accept the named selectors.
Changing only the tick or inline display reuses the trace and requests an
inlay refresh when supported. The next hover or inlay request checks the
source file's size and modification time. A change rebuilds the trace
and refreshes visible inlays. Resend the same configuration to force a
reload if an edit preserved both.

## Replay a saved simulation

Clients can check `capabilities.experimental.m1TraceDebugger` and send the
custom `m1/debugTrace` request over the existing local stdio connection.
Use file URIs for the project and input. Ticks and source lines are zero-based.

```json
{
  "project": "file:///example/Project.m1prj",
  "run": { "input": "file:///example/scenario.toml" },
  "tick": 0,
  "watches": ["Root.Fan.Requested"],
  "breakpoints": [{ "condition": "Root.Fan.Temperature >= 95" }],
  "advance": "next"
}
```

The result contains the selected tick and time, watch samples, the first
difference for each changed channel and the calculations at this tick.
Pass a calculation ID as `inspect` to follow its dependencies across ticks.
Set `advance` to `next` or `previous` to find the next matching breakpoint.
A breakpoint can include `uri` and `line`, a channel condition, or both.
Conditions compare a channel to a JSON scalar using `==`, `!=`, `>`, `>=`,
`<` or `<=`. Ordering requires numbers. Missing samples never trigger a stop.

Use `baseline` with the same shape as `run` to compare two runs on identical
time axes. Both accept an optional `config` file URI and `overrides` object
keyed by channel path. Overrides are temporary numbers or booleans. A
scenario also accepts `{"series":[[0,20],[0.1,100]]}` as an override value.

The server uses the project's calibration by default. To replay a CI case
that omitted its calibration, set `"skipProjectConfig": true` on both
`run` and any `baseline`. An explicit `config` always takes precedence.

For source breakpoints, input overrides, explicit `config` files and
calculations, install an `m1-eval` build supporting `--debug-trace`
and `--strict-inputs` next to the server or on
`PATH`. The server checks `M1_EVAL_PATH` first. Otherwise, the embedded
evaluator still supports channel playback, conditions and comparisons.
The debugger checks `m1-eval --capabilities` for each model requested by
`[simulation]`. If support is missing, it stops before running the scenario.
Hover and inlay hints use the embedded evaluator and hide values for these
scenarios. The embedded evaluator also skips runs if it would cross into a
nested project or follow linked sources. Use the debugger with a recent
`m1-eval` for projects that contain other revisions.

The debugger uses saved files. Close the session with `{"project":"file:///example/Project.m1prj","close":true}`
to discard cached runs. Traces can contain private project values and
script excerpts. Keep protocol logs private.

## Development

`m1-lsp` depends on every other crate in the toolchain (via versioned git-tag
dependencies, so it builds from a standalone clone) — a clean build here is
the toolchain's end-to-end integration check. It never imports tree-sitter
directly; all CST access goes through `m1-core`.

The CI gate is `cargo test`, `cargo clippy --all-targets -- -D warnings`, and
`cargo fmt --all -- --check`. A corpus smoke test analyses every `.m1scr`
under `$M1_CORPUS_PATH` (falling back to a sibling `m1-example/` checkout)
and asserts the server never panics; it skips if no corpus is present.

## License

GPL-3.0-or-later — see [LICENSE](LICENSE).

## Trademark

Independent, community-built open-source tooling for the MoTeC® M1 script
language. Not affiliated with, authorised, or endorsed by MoTeC Pty Ltd.
"MoTeC" and "M1" are trademarks of MoTeC Pty Ltd.
