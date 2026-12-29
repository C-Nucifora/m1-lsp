//! Real-stdio lifecycle ordering and client round-trip regressions.
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

struct Client {
    child: Child,
    input: ChildStdin,
    output: Receiver<Value>,
    id: u64,
    notifications: Vec<Value>,
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Client {
    fn new(capabilities: Value) -> Self {
        Self::start(capabilities, None)
    }

    fn start(capabilities: Value, evaluator: Option<&std::path::Path>) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_m1-lsp"));
        if let Some(binary) = evaluator {
            command.env("M1_EVAL_PATH", binary);
        }
        let mut child = command
            .arg("--stdio")
            .env("TOKIO_WORKER_THREADS", "2")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, output) = channel();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let mut length = None;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    if line.trim().is_empty() {
                        break;
                    }
                    if let Some(s) = line.strip_prefix("Content-Length:") {
                        length = s.trim().parse::<usize>().ok();
                    }
                }
                let Some(length) = length else {
                    return;
                };
                let mut body = vec![0; length];
                if std::io::Read::read_exact(&mut reader, &mut body).is_err() {
                    return;
                }
                let Ok(message) = serde_json::from_slice(&body) else {
                    return;
                };
                if tx.send(message).is_err() {
                    return;
                }
            }
        });
        let mut client = Self {
            child,
            input,
            output,
            id: 0,
            notifications: Vec::new(),
        };
        let response = client.request(
            "initialize",
            json!({"capabilities":capabilities,"rootUri":null}),
        );
        assert!(response.get("error").is_none(), "{response}");
        client.notify("initialized", json!({}));
        client
    }

    fn send(&mut self, message: Value) {
        let text = message.to_string();
        write!(self.input, "Content-Length: {}\r\n\r\n{}", text.len(), text).unwrap();
        self.input.flush().unwrap();
    }

    fn notify(&mut self, method: &str, params: Value) {
        self.send(json!({"jsonrpc":"2.0","method":method,"params":params}));
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.id += 1;
        let id = self.id;
        self.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}));
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let msg = self
                .output
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|_| panic!("request {method} did not complete"));
            if msg.get("method").is_some() {
                self.notifications.push(msg.clone());
            }
            if msg.get("method").is_some() && msg.get("id").is_some() {
                self.send(json!({"jsonrpc":"2.0","id":msg["id"],"result":null}));
            } else if msg["id"] == id {
                return msg;
            }
        }
    }

    fn open(&mut self, uri: &str, text: &str) {
        self.notify(
            "textDocument/didOpen",
            json!({"textDocument":{"uri":uri,"languageId":"m1scr","version":1,"text":text}}),
        );
    }
}

#[test]
fn notifications_commit_in_wire_order_before_queries() {
    let tmp = tempfile::tempdir().unwrap();
    let uri = tower_lsp::lsp_types::Url::from_file_path(tmp.path().join("Test.m1scr")).unwrap();
    let large: String = (0..2000)
        .map(|i| format!("local item{i} = {i};\n"))
        .collect();
    for mode in ["full", "ranges", "close_reopen", "invalid"] {
        let mut client = Client::new(json!({"textDocument":{"diagnostic":{}}}));
        client.open(uri.as_str(), &large);
        let (expected, count) = match mode {
            "full" => {
                client.notify("textDocument/didChange", json!({"textDocument":{"uri":uri,"version":2},"contentChanges":[{"text":"local latest = 2;\n"}]}));
                ("latest", 1)
            }
            "ranges" | "invalid" => {
                if mode == "invalid" {
                    client.notify("textDocument/didChange", json!({}));
                    client.notify("workspace/didChangeWatchedFiles", json!({"changes":[]}));
                }
                for (version, end, name) in [(2, 11, "latest"), (3, 12, "final")] {
                    client.notify("textDocument/didChange", json!({"textDocument":{"uri":uri,"version":version},"contentChanges":[{"range":{"start":{"line":0,"character":6},"end":{"line":0,"character":end}},"text":name}]}));
                }
                ("final", 2000)
            }
            "close_reopen" => {
                client.notify("textDocument/didClose", json!({"textDocument":{"uri":uri}}));
                client.open(uri.as_str(), "local reopened = 1;\n");
                ("reopened", 1)
            }
            _ => unreachable!(),
        };
        // No settling delay: this request follows the notifications on the wire.
        let result = client.request(
            "textDocument/documentSymbol",
            json!({"textDocument":{"uri":uri}}),
        );
        let symbols = result["result"].as_array().unwrap();
        assert_eq!(symbols.len(), count, "{mode}: {result}");
        assert_eq!(symbols[0]["name"], expected, "{mode}");
        assert_eq!(
            client.request("shutdown", Value::Null)["result"],
            Value::Null
        );
    }
}

#[test]
fn delayed_progress_acknowledgements_cannot_wedge_the_input_queue() {
    let mut client = Client::new(json!({"window":{"workDoneProgress":true}}));
    let mut remaining: std::collections::BTreeSet<u64> = (100..116).collect();
    for id in 100..116 {
        client.send(json!({"jsonrpc":"2.0","id":id,"method":"workspace/diagnostic","params":{"previousResultIds":[]}}));
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut creates = Vec::new();
    while creates.len() < 16 {
        let msg = client
            .output
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("progress requests");
        if msg["method"] == "window/workDoneProgress/create" {
            creates.push(msg);
        } else if msg.get("method").is_some() && msg.get("id").is_some() {
            client.send(json!({"jsonrpc":"2.0","id":msg["id"],"result":null}));
        } else if let Some(id) = msg["id"].as_u64() {
            remaining.remove(&id);
        }
    }
    for _ in 0..130 {
        client.notify("$/unused", json!({}));
    }
    for msg in creates {
        client.send(json!({"jsonrpc":"2.0","id":msg["id"],"result":null}));
    }
    client.notify("$/cancelRequest", json!({"id":100}));
    let deadline = Instant::now() + Duration::from_secs(8);
    while !remaining.is_empty() {
        let msg = client
            .output
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap_or_else(|_| panic!("acknowledgement queue stalled; pending {remaining:?}"));
        if msg.get("method").is_some() && msg.get("id").is_some() {
            client.send(json!({"jsonrpc":"2.0","id":msg["id"],"result":null}));
        } else if let Some(id) = msg["id"].as_u64() {
            remaining.remove(&id);
        }
    }
    let healthy = client.request("workspace/symbol", json!({"query":""}));
    assert!(healthy.get("error").is_none(), "{healthy}");
}

fn next_publication(client: &mut Client, uri: &str, empty: bool) -> Value {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let msg = client
            .output
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("diagnostic publication");
        if msg["method"] == "textDocument/publishDiagnostics"
            && msg["params"]["uri"] == uri
            && msg["params"]["diagnostics"].as_array().unwrap().is_empty() == empty
        {
            return msg["params"].clone();
        }
        if msg.get("method").is_some() && msg.get("id").is_some() {
            client.send(json!({"jsonrpc":"2.0","id":msg["id"],"result":null}));
        }
    }
}

#[test]
fn project_pushes_clear_on_failed_reload_and_deletion() {
    let tmp = tempfile::tempdir().unwrap();
    let prj = tmp.path().join("Project.m1prj");
    let xml = r#"<Project><Component Classname="BuiltIn.GroupCompound" Name="Root"/><Component Classname="BuiltIn.Parameter" Name="Root.Missing"><Props Type="u32"/></Component></Project>"#;
    std::fs::write(&prj, xml).unwrap();
    std::fs::write(
        tmp.path().join("parameters.m1cfg"),
        "<Configuration><Group Name=\"\"/></Configuration>",
    )
    .unwrap();
    let uri = tower_lsp::lsp_types::Url::from_file_path(&prj).unwrap();
    let script = tower_lsp::lsp_types::Url::from_file_path(tmp.path().join("Test.m1scr")).unwrap();
    let mut client = Client::new(json!({}));
    client.open(script.as_str(), "local x = 1;\n");
    assert!(
        !next_publication(&mut client, uri.as_str(), false)["diagnostics"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    for action in ["corrupt", "restore", "delete"] {
        let change = match action {
            "corrupt" => {
                std::fs::write(&prj, "<bad").unwrap();
                2
            }
            "restore" => {
                std::fs::write(&prj, xml).unwrap();
                1
            }
            "delete" => {
                std::fs::remove_file(&prj).unwrap();
                3
            }
            _ => unreachable!(),
        };
        client.notify(
            "workspace/didChangeWatchedFiles",
            json!({"changes":[{"uri":uri,"type":change}]}),
        );
        let report = next_publication(&mut client, uri.as_str(), action != "restore");
        assert_eq!(
            report["diagnostics"].as_array().unwrap().is_empty(),
            action != "restore",
            "{action}: {report}"
        );
    }
}

#[test]
fn pull_sessions_never_receive_close_pushes() {
    let tmp = tempfile::tempdir().unwrap();
    let uri = tower_lsp::lsp_types::Url::from_file_path(tmp.path().join("Test.m1scr")).unwrap();
    let mut client = Client::new(json!({"textDocument":{"diagnostic":{}}}));
    client.open(uri.as_str(), "local bad = ;\n");
    client.notify("textDocument/didClose", json!({"textDocument":{"uri":uri}}));
    client.request("workspace/symbol", json!({"query":""}));
    while let Ok(msg) = client.output.recv_timeout(Duration::from_millis(100)) {
        if msg.get("method").is_some() && msg.get("id").is_some() {
            client.send(json!({"jsonrpc":"2.0","id":msg["id"],"result":null}));
        }
        client.notifications.push(msg);
    }
    assert!(
        client
            .notifications
            .iter()
            .all(|m| m["method"] != "textDocument/publishDiagnostics"),
        "{:?}",
        client.notifications
    );
}

#[test]
fn rename_model_changes_only_after_client_applies_project_edits() {
    let tmp = tempfile::tempdir().unwrap();
    let prj = tmp.path().join("Project.m1prj");
    let xml = r#"<Project><Component Classname="BuiltIn.GroupCompound" Name="Root"/><Component Classname="BuiltIn.Channel" Name="Root.Speed"><Props Type="f32"/></Component></Project>"#;
    std::fs::write(&prj, xml).unwrap();
    let project_uri = tower_lsp::lsp_types::Url::from_file_path(&prj).unwrap();
    let uri = tower_lsp::lsp_types::Url::from_file_path(tmp.path().join("Test.m1scr")).unwrap();
    let mut client = Client::new(json!({"textDocument":{"diagnostic":{}}}));
    client.open(uri.as_str(), "Root.Speed = 1;\n");
    let edit = client.request("textDocument/rename", json!({"textDocument":{"uri":uri},"position":{"line":0,"character":6},"newName":"Velocity"}));
    assert!(
        edit.get("error").is_none() && !edit["result"].is_null(),
        "{edit}"
    );
    let symbols = client.request("workspace/symbol", json!({"query":"Speed"}));
    assert_eq!(
        symbols["result"][0]["name"], "Root.Speed",
        "unapplied edit changed the model: {symbols}"
    );
    client.open(project_uri.as_str(), xml);
    client.notify("textDocument/didChange", json!({"textDocument":{"uri":project_uri,"version":2},"contentChanges":[{"text":xml.replace("Root.Speed", "Root.Velocity") }]}));
    let symbols = client.request("workspace/symbol", json!({"query":"Velocity"}));
    assert_eq!(
        symbols["result"][0]["name"], "Root.Velocity",
        "accepted edit did not refresh the model: {symbols}"
    );
    let added = tmp.path().join("Added.m1scr");
    std::fs::write(&added, "local x = 1;\n").unwrap();
    client.notify("workspace/didChangeWatchedFiles", json!({"changes":[{"uri":tower_lsp::lsp_types::Url::from_file_path(added).unwrap(),"type":1}]}));
    let symbols = client.request("workspace/symbol", json!({"query":"Velocity"}));
    assert_eq!(
        symbols["result"][0]["name"], "Root.Velocity",
        "script discovery must preserve the unsaved project"
    );
    // Closing the unsaved buffer restores the actual on-disk project.
    client.notify(
        "textDocument/didClose",
        json!({"textDocument":{"uri":project_uri}}),
    );
    let symbols = client.request("workspace/symbol", json!({"query":"Speed"}));
    assert_eq!(symbols["result"][0]["name"], "Root.Speed");
}

#[test]
fn open_project_rediscovers_auxiliary_files() {
    let tmp = tempfile::tempdir().unwrap();
    let prj = tmp.path().join("Project.m1prj");
    let xml = r#"<Project><Component Classname="BuiltIn.GroupCompound" Name="Root"/><Component Classname="BuiltIn.Parameter" Name="Root.Missing"><Props Type="u32"/></Component></Project>"#;
    std::fs::write(&prj, xml).unwrap();
    let uri = tower_lsp::lsp_types::Url::from_file_path(&prj).unwrap();
    let mut client = Client::new(json!({"textDocument":{"diagnostic":{}}}));
    client.open(uri.as_str(), xml);
    let coverage = |client: &mut Client| {
        let report = client.request("workspace/diagnostic", json!({"previousResultIds":[]}));
        report["result"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|file| {
                file["items"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|d| d["code"] == "T041")
            })
    };
    assert!(!coverage(&mut client));
    for (name, present) in [
        ("parameters.m1cfg", true),
        ("parameters.m1cfg", false),
        ("replacement.m1cfg", true),
    ] {
        let cfg = tmp.path().join(name);
        if present {
            std::fs::write(&cfg, r#"<Configuration><Group Name=""/></Configuration>"#).unwrap();
        } else {
            std::fs::remove_file(&cfg).unwrap();
        }
        client.notify("workspace/didChangeWatchedFiles", json!({"changes":[{"uri":tower_lsp::lsp_types::Url::from_file_path(&cfg).unwrap(),"type":if present {1} else {3}}]}));
        assert_eq!(coverage(&mut client), present, "{name} present={present}");
    }
    let dbc = tmp.path().join("added.m1dbc");
    for present in [true, false] {
        if present {
            std::fs::write(&dbc, r#"<DBC><ComponentStream><List><Component Classname="BuiltIn.CAN.DBC" Name="AddedBus"/></List></ComponentStream></DBC>"#).unwrap();
        } else {
            std::fs::remove_file(&dbc).unwrap();
        }
        client.notify("workspace/didChangeWatchedFiles", json!({"changes":[{"uri":tower_lsp::lsp_types::Url::from_file_path(&dbc).unwrap(),"type":if present {1} else {3}}]}));
        let symbols = client.request("workspace/symbol", json!({"query":"AddedBus"}));
        assert_eq!(
            !symbols["result"].as_array().unwrap().is_empty(),
            present,
            "{symbols}"
        );
    }
}

#[test]
fn invalid_project_buffer_keeps_script_membership_current() {
    let tmp = tempfile::tempdir().unwrap();
    let prj = tmp.path().join("Project.m1prj");
    let xml = r#"<Project><Component Classname="BuiltIn.GroupCompound" Name="Root"/></Project>"#;
    std::fs::write(&prj, xml).unwrap();
    let uri = tower_lsp::lsp_types::Url::from_file_path(&prj).unwrap();
    let mut client = Client::new(json!({"textDocument":{"diagnostic":{}}}));
    client.open(uri.as_str(), &xml.replace("Root", "Unsaved"));
    client.notify(
        "textDocument/didChange",
        json!({"textDocument":{"uri":uri,"version":2},"contentChanges":[{"text":"<bad"}]}),
    );
    let added = tmp.path().join("Added.m1scr");
    let added_uri = tower_lsp::lsp_types::Url::from_file_path(&added).unwrap();
    for present in [true, false] {
        if present {
            std::fs::write(&added, "local broken = ;\n").unwrap();
        } else {
            std::fs::remove_file(&added).unwrap();
        }
        client.notify(
            "workspace/didChangeWatchedFiles",
            json!({"changes":[{"uri":added_uri,"type":if present {1} else {3}}]}),
        );
        let report = client.request("workspace/diagnostic", json!({"previousResultIds":[]}));
        assert_eq!(
            report["result"]["items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|file| file["uri"] == added_uri.as_str()),
            present,
            "{report}"
        );
        let symbols = client.request("workspace/symbol", json!({"query":"Unsaved"}));
        assert_eq!(
            symbols["result"][0]["name"], "Unsaved",
            "must retain last valid unsaved model"
        );
    }
}

#[test]
fn eval_keeps_project_info_for_a_new_script_until_discovery_catches_up() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let xml = r#"<Project>
        <Component Classname="BuiltIn.GroupCompound" Name="Root.Demo"/>
        <Component Classname="BuiltIn.Channel" Name="Root.Demo.Speed"><Props Type="f32"/></Component>
    </Project>"#;
    std::fs::write(root.join("Project.m1prj"), xml).unwrap();
    let uri = |p: &std::path::Path| tower_lsp::lsp_types::Url::from_file_path(p).unwrap();
    let mut client = Client::new(json!({"textDocument":{"diagnostic":{}}}));
    client.open(uri(&root.join("Main.m1scr")).as_str(), "");
    client.notify(
        "workspace/didChangeConfiguration",
        json!({"settings":{"eval":{"enabled":true,"inlay_values":true}}}),
    );
    // Complete discovery before creating the file. No watcher event follows.
    let symbols = client.request("workspace/symbol", json!({"query":"Speed"}));
    assert_eq!(symbols["result"][0]["name"], "Root.Demo.Speed", "{symbols}");

    let folder = root.join("Scripts");
    std::fs::create_dir(&folder).unwrap();
    let script = folder.join("New.m1scr");
    let text = "local speed = Demo.Speed;\n";
    std::fs::write(&script, text).unwrap();
    let file = uri(&script);
    client.open(file.as_str(), text);
    let inspect = |client: &mut Client| {
        let hover = client.request(
            "textDocument/hover",
            json!({"textDocument":{"uri":file},"position":{"line":0,"character":20}}),
        );
        let hints = client.request(
            "textDocument/inlayHint",
            json!({"textDocument":{"uri":file},"range":{
                "start":{"line":0,"character":0},"end":{"line":1,"character":0}
            }}),
        );
        assert!(hover.get("error").is_none() && hints.get("error").is_none());
        (hover["result"].clone(), hints["result"].clone())
    };
    let (hover, hints) = inspect(&mut client);
    let markdown = hover["contents"]["value"].as_str().unwrap_or_default();
    assert!(
        markdown.contains("channel") && !markdown.contains("value:"),
        "{hover} {hints}"
    );
    assert_eq!(hints[0]["label"], ": Float", "{hints}");
    assert_eq!(hints.as_array().unwrap().len(), 1, "{hints}");

    // An undiscovered nested project must not inherit the parent model.
    std::fs::write(folder.join("Project.m1prj"), xml).unwrap();
    let (hover, hints) = inspect(&mut client);
    assert!(
        !hover["contents"]["value"]
            .as_str()
            .unwrap_or_default()
            .contains("channel"),
        "{hover}"
    );
    assert!(hints.is_null() || hints == json!([]), "{hints}");
}

#[test]
fn invalid_project_buffer_still_observes_nested_project_boundaries() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("Project.m1prj");
    let xml = r#"<Project><Component Classname="BuiltIn.GroupCompound" Name="Root"/><Component Classname="BuiltIn.Channel" Name="Root.Signal"><Props Type="f32"/></Component></Project>"#;
    std::fs::write(&project, xml).unwrap();
    let nested = tmp.path().join("nested");
    std::fs::create_dir(&nested).unwrap();
    for folder in [tmp.path(), nested.as_path()] {
        std::fs::write(folder.join("Main.m1scr"), "Signal = 1;\n").unwrap();
    }
    let uri = |file: &std::path::Path| tower_lsp::lsp_types::Url::from_file_path(file).unwrap();
    let own = uri(&tmp.path().join("Main.m1scr"));
    let child = uri(&nested.join("Main.m1scr"));
    let marker = nested.join("Project.m1prj");
    let mut client = Client::new(json!({"textDocument":{"diagnostic":{}}}));
    client.open(own.as_str(), "Signal = 1;\n");
    client.open(uri(&project).as_str(), "<broken");
    client.request("workspace/symbol", json!({"query":"Signal"}));
    for nested_exists in [true, false] {
        if nested_exists {
            std::fs::write(&marker, xml).unwrap();
        } else {
            std::fs::remove_file(&marker).unwrap();
        }
        client.notify(
            "workspace/didChangeWatchedFiles",
            json!({"changes":[{"uri":uri(&marker),"type":if nested_exists {1} else {3}}]}),
        );
        let references = client.request("textDocument/references", json!({"textDocument":{"uri":own},"position":{"line":0,"character":2},"context":{"includeDeclaration":false}}));
        let files: Vec<_> = references["result"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["uri"].as_str().unwrap())
            .collect();
        assert!(files.contains(&own.as_str()));
        assert_eq!(
            files.contains(&child.as_str()),
            !nested_exists,
            "{references}"
        );
    }
}

#[test]
fn ancestor_config_events_preserve_the_child_resolution_root() {
    let tmp = tempfile::tempdir().unwrap();
    let child = tmp.path().join("child");
    std::fs::create_dir(&child).unwrap();
    std::fs::write(
        child.join("Project.m1prj"),
        r#"<Project><Component Classname="BuiltIn.GroupCompound" Name="Root"/></Project>"#,
    )
    .unwrap();
    let parent_config = tmp.path().join("m1-tools.toml");
    let child_config = child.join("m1-tools.toml");
    std::fs::write(&parent_config, "[lint]\nmax_line_length = 20\n").unwrap();
    std::fs::write(&child_config, "[lint]\nmax_line_length = 120\n").unwrap();
    let uri = tower_lsp::lsp_types::Url::from_file_path(child.join("Main.m1scr")).unwrap();
    let mut client = Client::new(json!({"textDocument":{"diagnostic":{}}}));
    client.open(uri.as_str(), &format!("// {}\n", "x".repeat(95)));
    let too_long = |client: &mut Client| {
        let report = client.request(
            "textDocument/diagnostic",
            json!({"textDocument":{"uri":uri}}),
        );
        report["result"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["code"] == "L001")
    };
    assert!(!too_long(&mut client));
    client.notify("workspace/didChangeWatchedFiles", json!({"changes":[{"uri":tower_lsp::lsp_types::Url::from_file_path(&parent_config).unwrap(),"type":2}]}));
    assert!(
        !too_long(&mut client),
        "ancestor event must not override child config"
    );
    std::fs::remove_file(&child_config).unwrap();
    client.notify("workspace/didChangeWatchedFiles", json!({"changes":[{"uri":tower_lsp::lsp_types::Url::from_file_path(&child_config).unwrap(),"type":3}]}));
    assert!(
        too_long(&mut client),
        "removing child override restores inherited config"
    );
}

#[test]
fn refreshes_resume_after_optional_request_saturation() {
    let mut client = Client::new(
        json!({"window":{"workDoneProgress":true},"textDocument":{"diagnostic":{}},"workspace":{"diagnostics":{"refreshSupport":true},"inlayHint":{"refreshSupport":true},"semanticTokens":{"refreshSupport":true},"codeLens":{"refreshSupport":true}}}),
    );
    let methods = [
        "workspace/diagnostic/refresh",
        "workspace/inlayHint/refresh",
        "workspace/semanticTokens/refresh",
        "workspace/codeLens/refresh",
    ];
    // Drain the initial refreshes before filling the permit budget.
    let mut expected: std::collections::BTreeSet<_> = methods.into_iter().collect();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !expected.is_empty() {
        let msg = client
            .output
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("initial refresh");
        if let Some(method) = msg["method"].as_str() {
            expected.remove(method);
        }
        if msg.get("method").is_some() && msg.get("id").is_some() {
            client.send(json!({"jsonrpc":"2.0","id":msg["id"],"result":null}));
        }
    }
    let mut remaining: std::collections::BTreeSet<u64> = (100..116).collect();
    for id in &remaining {
        client.send(json!({"jsonrpc":"2.0","id":id,"method":"workspace/diagnostic","params":{"previousResultIds":[]}}));
    }
    let mut creates = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(8);
    while creates.len() < 16 || !remaining.is_empty() {
        let msg = client
            .output
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("progress timeout fallback");
        if msg["method"] == "window/workDoneProgress/create" {
            creates.push(msg);
        } else if let Some(id) = msg["id"].as_u64() {
            remaining.remove(&id);
        }
    }
    // Repeated mutations must coalesce while all permits remain held.
    for _ in 0..20 {
        client.notify("workspace/didChangeConfiguration", json!({"settings":{}}));
    }
    client.request("workspace/symbol", json!({"query":""}));
    for msg in creates {
        client.send(json!({"jsonrpc":"2.0","id":msg["id"],"result":null}));
    }
    let mut expected: std::collections::BTreeSet<_> = methods.into_iter().collect();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !expected.is_empty() {
        let msg = client
            .output
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap_or_else(|_| panic!("lost refreshes: {expected:?}"));
        if let Some(method) = msg["method"].as_str() {
            expected.remove(method);
        }
        if msg.get("method").is_some() && msg.get("id").is_some() {
            client.send(json!({"jsonrpc":"2.0","id":msg["id"],"result":null}));
        }
    }
}

#[test]
fn rename_rejects_closed_or_reopened_source_while_progress_is_pending() {
    for reopen in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let uri = tower_lsp::lsp_types::Url::from_file_path(tmp.path().join("Test.m1scr")).unwrap();
        let mut client = Client::new(
            json!({"window":{"workDoneProgress":true},"textDocument":{"diagnostic":{}}}),
        );
        client.open(uri.as_str(), "local old = 1;\nold = 2;\n");
        client.request(
            "textDocument/documentSymbol",
            json!({"textDocument":{"uri":uri}}),
        );
        let id = 900;
        client.send(json!({"jsonrpc":"2.0","id":id,"method":"textDocument/rename","params":{"textDocument":{"uri":uri},"position":{"line":0,"character":7},"newName":"changed"}}));
        let progress = loop {
            let msg = client.output.recv_timeout(Duration::from_secs(5)).unwrap();
            if msg["method"] == "window/workDoneProgress/create" {
                break msg;
            }
        };
        client.notify("textDocument/didClose", json!({"textDocument":{"uri":uri}}));
        if reopen {
            client.open(uri.as_str(), "local fresh = 3;\n");
        }
        // Query completion proves close and reopen committed before releasing rename.
        client.request(
            "textDocument/documentSymbol",
            json!({"textDocument":{"uri":uri}}),
        );
        client.send(json!({"jsonrpc":"2.0","id":progress["id"],"result":null}));
        loop {
            let msg = client.output.recv_timeout(Duration::from_secs(5)).unwrap();
            if msg["id"] == id {
                assert_eq!(msg["error"]["code"], -32801, "{msg}");
                break;
            }
        }
    }
}

#[test]
fn projectless_servers_ignore_broadcast_reloads_and_parent_servers_ignore_child_scripts() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let child = root.join("nested");
    std::fs::create_dir(&child).unwrap();
    let uri = |path: &std::path::Path| tower_lsp::lsp_types::Url::from_file_path(path).unwrap();
    let mut client = Client::new(json!({"textDocument":{"diagnostic":{}}}));
    let script = "Signal = 1;\n";
    let xml = r#"<Project><Component Classname="BuiltIn.Channel" Name="Root.Signal"><Props Type="f32"/></Component></Project>"#;
    std::fs::write(child.join("Project.m1prj"), xml).unwrap();
    std::fs::write(child.join("Child.m1scr"), script).unwrap();
    let own = uri(&root.join("Main.m1scr"));
    let nested = uri(&child.join("Child.m1scr"));
    client.open(own.as_str(), script);
    client.notify(
        "workspace/didChangeWatchedFiles",
        json!({"changes":[{"uri":uri(&child.join("Project.m1prj")),"type":2}]}),
    );
    assert!(client.request("workspace/symbol", json!({"query":""}))["result"].is_null());

    std::fs::write(root.join("Project.m1prj"), xml).unwrap();
    client.notify(
        "workspace/didChangeWatchedFiles",
        json!({"changes":[{"uri":uri(&root.join("Project.m1prj")),"type":1}]}),
    );
    client.open(nested.as_str(), "if (\nSignal = 1;\n");
    for method in [
        "definition",
        "references",
        "hover",
        "codeLens",
        "completion",
    ] {
        let result = client.request(
            &format!("textDocument/{method}"),
            json!({
                "textDocument":{"uri":nested},"position":{"line":1,"character":2},
                "context":{"includeDeclaration":true,"triggerKind":1}
            }),
        );
        assert!(
            result.get("error").is_none() && result["result"].is_null(),
            "{method}: {result}"
        );
    }
    let report = client.request(
        "textDocument/diagnostic",
        json!({"textDocument":{"uri":nested}}),
    );
    assert_eq!(report["result"]["items"], json!([]));
    let definition = client.request(
        "textDocument/definition",
        json!({"textDocument":{"uri":own},"position":{"line":0,"character":2}}),
    );
    assert_eq!(
        definition["result"]["uri"],
        json!(uri(&root.join("Project.m1prj")))
    );
}

#[test]
fn callers_get_fresh_inferred_return_types_after_save_or_watcher_events() {
    let tmp = tempfile::tempdir().unwrap();
    let xml = r#"<Project>
        <Component Classname="BuiltIn.GroupCompound" Name="Root.Demo"/>
        <Component Classname="BuiltIn.Channel" Name="Root.Demo.Count"><Props Type="u32"/></Component>
        <Component Classname="BuiltIn.FuncUser" Name="Root.Demo.Compute"/>
        <Component Classname="BuiltIn.FuncUser" Name="Root.Demo.Caller"/>
    </Project>"#;
    let path = tmp.path().join("Project.m1prj");
    let compute = tmp.path().join("Demo.Compute.m1scr");
    let caller = tmp.path().join("Demo.Caller.m1scr");
    let uri = |p: &std::path::Path| tower_lsp::lsp_types::Url::from_file_path(p).unwrap();
    let text = "local r = Demo.Compute();\nDemo.Count = r;\n";
    std::fs::write(&path, xml.replace("Count", "Unedited")).unwrap();
    std::fs::write(&compute, "Out = 1;\n").unwrap();
    std::fs::write(&caller, text).unwrap();
    let mut client = Client::new(json!({"textDocument":{"diagnostic":{}}}));
    client.open(uri(&caller).as_str(), text);
    client.open(uri(&path).as_str(), xml);
    let mismatch = |client: &mut Client| {
        let report = client.request(
            "textDocument/diagnostic",
            json!({"textDocument":{"uri":uri(&caller)}}),
        );
        report["result"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["code"] == "T030")
    };
    assert!(!mismatch(&mut client));
    std::fs::write(&compute, "Out = 1.5;\n").unwrap();
    client.notify(
        "textDocument/didSave",
        json!({"textDocument":{"uri":uri(&compute)}}),
    );
    assert!(mismatch(&mut client));
    std::fs::write(&compute, "Out = 1;\n").unwrap();
    client.notify(
        "workspace/didChangeWatchedFiles",
        json!({"changes":[{"uri":uri(&compute),"type":2}]}),
    );
    assert!(!mismatch(&mut client));
}

#[test]
fn trace_extension_plays_saved_channels_and_rejects_foreign_or_unsaved_sources() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let uri = |name| tower_lsp::lsp_types::Url::from_file_path(root.join(name)).unwrap();
    let xml = r#"<Project>
        <Component Classname="BuiltIn.GroupCompound" Name="Root.Fan"/>
        <Component Classname="BuiltIn.Channel" Name="Root.Fan.Speed"><Props Type="f32"/></Component>
        <Component Classname="BuiltIn.Channel" Name="Root.Fan.Output"><Props Type="f32"/></Component>
        <Component Classname="BuiltIn.Parameter" Name="Root.Fan.Gain"><Props Type="f32"/></Component>
        <Component Classname="BuiltIn.FuncUser" Filename="Fan.Update.m1scr" Name="Root.Fan.Update"/>
    </Project>"#;
    let script = "Output = Speed * Gain;\n";
    std::fs::write(root.join("PROJECT.M1PRJ"), xml).unwrap();
    std::fs::write(
        root.join("parameters.m1cfg"),
        r#"<Configuration><Group Name=""><Parameter Name="Fan.Gain">
        <Cell Type="f32"><![CDATA[2.0]]></Cell>
        </Parameter></Group></Configuration>"#,
    )
    .unwrap();
    std::fs::create_dir(root.join("Scripts")).unwrap();
    std::fs::write(root.join("Scripts/Fan.Update.m1scr"), script).unwrap();
    std::fs::write(
        root.join("input.toml"),
        r#"mode = "function"
target = "Fan.Update"
duration_s = 0.03
base_rate_hz = 100.0
[[inputs]]
channel = "Root.Fan.Speed"
const = 20.0
"#,
    )
    .unwrap();
    // Force the embedded path, even when an unrelated CLI is installed on PATH.
    let mut client = Client::start(json!({}), Some(&root.join("missing-evaluator")));
    client.open(uri("Scripts/Fan.Update.m1scr").as_str(), script);
    let params = json!({
        "project":uri("PROJECT.M1PRJ"), "run":{"input":uri("input.toml")},
        "watches":["Root.Fan.Output"], "breakpoints":[{"condition":"Root.Fan.Output == 40"}],
        "advance":"next"
    });
    let response = client.request("m1/debugTrace", params.clone());
    assert_eq!(response["result"]["tick"], 1, "{response}");
    assert_eq!(response["result"]["execution"], false);
    assert_eq!(
        response["result"]["watches"][0]["samples"][1].as_f64(),
        Some(40.0)
    );
    // No watcher event has arrived. None of the stamped files changed, but
    // the existing script now belongs to a different project.
    let marker = root.join("Scripts/PROJECT.M1PRJ");
    std::fs::write(&marker, "<Project/>").unwrap();
    let stale = client.request("m1/debugTrace", params.clone());
    assert_eq!(stale["error"]["code"], -32801, "{stale}");
    std::fs::remove_file(marker).unwrap();

    let mut compare = params.clone();
    compare["baseline"] = json!({"input":uri("input.toml"),"skipProjectConfig":true});
    let response = client.request("m1/debugTrace", compare);
    let watch = &response["result"]["watches"][0];
    assert_eq!(watch["samples"][1].as_f64(), Some(40.0), "{response}");
    assert_eq!(watch["baseline"][1].as_f64(), Some(0.0), "{response}");
    let mut wrong = params.clone();
    wrong["project"] = json!(uri("unrelated/Project.m1prj"));
    assert!(client.request("m1/debugTrace", wrong)["error"].is_object());
    let mut unsupported = params.clone();
    unsupported["run"]["overrides"] = json!({"Root.Fan.Speed":12.0});
    assert!(
        client.request("m1/debugTrace", unsupported)["error"]["message"]
            .as_str()
            .unwrap()
            .contains("--debug-trace")
    );
    client.notify(
        "textDocument/didChange",
        json!({
            "textDocument":{"uri":uri("Scripts/Fan.Update.m1scr"),"version":2},
            "contentChanges":[{"text":"Output = 0;"}]
        }),
    );
    assert!(client.request("m1/debugTrace", params)["error"].is_object());
}
