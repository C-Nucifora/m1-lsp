use super::DebugRequest;
use super::run::{CacheKey, Data, Replay, index_scripts};
use crate::line_index::PositionEncoding;
use crate::project_store::ProjectStore;
use serde_json::{Value, json};
use tower_lsp::lsp_types::Url;

fn fixture() -> (tempfile::TempDir, Replay, Value) {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("Project.m1prj");
    let input = temp.path().join("input.json");
    let script = temp.path().join("FAN UPDATE.M1SCR");
    let code = b"// \xB0\nFan = 1;\n";
    std::fs::write(&path, "<Project/>").unwrap();
    std::fs::write(&script, code).unwrap();
    std::fs::write(&input, "{}").unwrap();
    let store = ProjectStore::new();
    store.load_from(&path).unwrap();
    let uri = Url::from_file_path(script).unwrap();
    let spec = json!({"input":Url::from_file_path(input).unwrap()});
    let key = CacheKey::read(
        &store.snapshot().unwrap(),
        &serde_json::from_value(spec.clone()).unwrap(),
    )
    .unwrap();
    let mut data: Data = serde_json::from_value(json!({
        "trace_version":2,
        "time":[0.0,0.1,0.2],
        "channels":{"Root.Fan":[null,1,0]},
        "channel_sources":{"Root.Fan":[null,"computed","computed"]},
        "debug":{"version":1,"events":[
            {"tick":0,"phase":"startup","script":"Fan Update.m1scr","offset":12,"end":13,"kind":"expression","name":"Number","value":1,"inputs":[]},
            {"tick":1,"phase":"periodic","script":"Fan Update.m1scr","offset":6,"end":9,"kind":"write","name":"Root.Fan","value":1,"inputs":[0]}
        ]}
    })).unwrap();
    data.validate().unwrap();
    let scripts = index_scripts(&store.snapshot().unwrap().script_files);
    let params = json!({"project":Url::from_file_path(path).unwrap(),"run":spec,"tick":0,"watches":["Root.Fan"],
        "breakpoints":[{"uri":uri,"line":1,"condition":"Root.Fan == 1.0"}],"advance":"next"});
    (temp, Replay { key, data, scripts }, params)
}

fn request(params: Value) -> DebugRequest {
    serde_json::from_value(params).unwrap()
}

#[test]
fn source_and_condition_match_the_same_tick_in_both_directions() {
    let (_temp, replay, mut params) = fixture();
    let view = |p| {
        replay
            .view(&request(p), None, PositionEncoding::Utf16)
            .unwrap()
    };
    let result = view(params.clone());
    assert_eq!(result["tick"], 1);
    assert_eq!(result["events"][0]["expression"], "Fan");
    assert_eq!(
        result["events"][0]["location"]["uri"],
        params["breakpoints"][0]["uri"]
    );
    assert_eq!(result["events"][0]["location"]["range"]["start"]["line"], 1);
    assert_eq!(result["watches"][0]["samples"], json!([null, 1, 0]));
    params["tick"] = json!(2);
    params["advance"] = json!("previous");
    assert_eq!(view(params.clone())["tick"], 1);
    params["breakpoints"][0]["condition"] = json!("Root.Fan != 1");
    assert_eq!(
        view(params)["tick"],
        2,
        "unwritten samples cannot stop playback"
    );
}

#[test]
fn repeated_script_names_never_resolve_to_the_wrong_file() {
    let (temp, mut replay, params) = fixture();
    let second = temp.path().join("scripts/Fan Update.m1scr");
    std::fs::create_dir(second.parent().unwrap()).unwrap();
    std::fs::write(&second, "Fan = 2;").unwrap();
    replay.scripts = index_scripts(&[temp.path().join("FAN UPDATE.M1SCR"), second]);
    assert!(replay.scripts.is_empty());
    assert!(
        replay
            .view(&request(params), None, PositionEncoding::Utf16)
            .is_err()
    );
}

#[test]
fn replay_checks_script_and_database_membership_before_the_watcher_runs() {
    let (temp, replay, params) = fixture();
    let root = temp.path();
    let store = ProjectStore::new();
    store.load_from(&root.join("Project.m1prj")).unwrap();
    let project = store.snapshot().unwrap();
    let spec = request(params).run.unwrap();
    let key = || CacheKey::read(&project, &spec);
    let folder = root.join("Other");
    std::fs::create_dir(&folder).unwrap();
    let marker = folder.join("Project.M1PRJ");
    for name in ["Extra.M1Scr", "Bus.M1Dbc"] {
        let path = folder.join(name);
        std::fs::write(&marker, "<Project/>").unwrap();
        std::fs::write(&path, "").unwrap();
        assert!(key().unwrap() == replay.key, "ignore child sources");
        std::fs::remove_file(&marker).unwrap();
        assert!(key().is_err(), "the parent now owns {name}");
        std::fs::remove_file(&path).unwrap();
        assert!(key().unwrap() == replay.key);
    }
}

#[test]
fn ci_runs_only_track_calibrations_selected_by_the_suite() {
    let (temp, _, params) = fixture();
    let config = temp.path().join("parameters.m1cfg");
    let store = ProjectStore::new();
    store.load_from(&temp.path().join("Project.m1prj")).unwrap();
    let initial = store.snapshot().unwrap();
    let spec = request(params.clone()).run.unwrap();
    std::fs::write(&config, "<Configuration/>").unwrap();
    assert!(
        CacheKey::read(&initial, &spec).is_err(),
        "new default calibration"
    );
    store.load_from(&temp.path().join("Project.m1prj")).unwrap();
    let project = store.snapshot().unwrap();
    assert_eq!(project.m1cfg_path.as_ref(), Some(&config));
    let mut run = params["run"].clone();
    let key = |run: &Value| CacheKey::read(&project, &serde_json::from_value(run.clone()).unwrap());
    let interactive = key(&run).unwrap();
    run["skipProjectConfig"] = json!(true);
    let uncalibrated = key(&run).unwrap();
    assert!(interactive != uncalibrated);
    std::fs::remove_file(&config).unwrap();
    assert!(key(&run).unwrap() == uncalibrated);
    assert!(key(&params["run"]).is_err());
    run["config"] = json!(Url::from_file_path(config).unwrap());
    assert!(key(&run).is_err(), "an explicit config takes precedence");
}

#[test]
fn inspect_tracks_prior_state_and_comparison_requires_matching_times() {
    let (_temp, replay, mut params) = fixture();
    let (_other, mut baseline, _) = fixture();
    baseline.data.channels.get_mut("Root.Fan").unwrap()[1] = json!(0);
    params["inspect"] = json!(1);
    let p = request(params);
    let view = replay
        .view(&p, Some(&baseline), PositionEncoding::Utf16)
        .unwrap();
    assert_eq!(view["events"][0]["tick"], 0);
    assert_eq!(view["events"][1]["inputs"], json!([0]));
    assert_eq!(
        view["differences"],
        json!([{"name":"Root.Fan","tick":1,"before":0,"after":1}])
    );
    baseline.data.time[1] = 0.15;
    assert!(
        replay
            .view(&p, Some(&baseline), PositionEncoding::Utf16)
            .is_err()
    );
}

#[test]
fn aligned_events_need_increasing_times_and_matching_source_columns() {
    let (_temp, mut replay, _) = fixture();
    for t in [0.0, -0.1] {
        replay.data.time[1] = t;
        assert!(replay.data.validate().is_err());
    }
    replay.data.time[1] = 0.1;
    let column = replay.data.channel_sources.remove("Root.Fan").unwrap();
    assert!(replay.data.validate().is_err());
    replay
        .data
        .channel_sources
        .insert("Root.Other".into(), column);
    assert!(replay.data.validate().is_err());
}

#[test]
fn reject_bad_edges_and_malformed_conditions_without_executing_text() {
    let (_temp, mut replay, mut params) = fixture();
    for expression in [
        "Root.Fan",
        "Root.Unknown == 1",
        "Root.Fan > true",
        "Root.Fan == 1 + 2",
    ] {
        params["breakpoints"][0]["condition"] = json!(expression);
        assert!(
            replay
                .view(&request(params.clone()), None, PositionEncoding::Utf8)
                .is_err()
        );
    }
    replay.data.debug.as_mut().unwrap().events[1].inputs = vec![1];
    assert!(replay.data.validate().is_err());
    replay.data.debug = None;
    replay.data.channels.get_mut("Root.Fan").unwrap().remove(0);
    replay.data.validate().unwrap();
    assert_eq!(
        replay.data.channels["Root.Fan"],
        vec![Value::Null, json!(1), json!(0)]
    );
}
