//! The events that tell of a change of a session's folders and of its rules, on every system.

use super::tests::{
    asking, call, collect, host_with, response, text, FixedTool, ScriptModel, TestFactory,
};
use super::*;
use serde_json::json;

#[tokio::test]
async fn a_change_of_folders_and_of_rules_is_told() {
    let dir = tempfile::tempdir().unwrap();
    let root = ish_data_plane::paths::canonicalize(dir.path()).unwrap();
    let folder = |name: &str| {
        let path = root.join(name);
        std::fs::create_dir(&path).unwrap();
        path.to_str().unwrap().to_string()
    };
    let (main, extra) = (folder("main"), folder("extra"));
    let ask = || response(None, vec![call("c1", "deploy", json!({}))]);
    let done = || response(Some("done"), vec![]);
    let model = ScriptModel::new(vec![ask(), done(), ask(), done()]);
    let app = FixedTool::new("deploy", false, "deployed");
    let (host, _) = host_with(TestFactory::new(model, vec![app.clone()]));
    let options = SessionOptions {
        mode: Some("ask".into()),
        cwd: Some(main),
        settings: asking(),
        ..SessionOptions::default()
    };
    let session = host.start_session(options).await.unwrap();
    let told = |after: u64, kind: &str| {
        let events = host.stored_events(session.id(), after).unwrap();
        let of_kind = events.into_iter().filter(|event| event.kind == kind);
        of_kind.map(|event| event.payload).collect::<Vec<_>>()
    };

    for add in [true, false] {
        let before = session.last_sequence();
        let view = match add {
            true => session.add_folder(&extra).await,
            false => session.remove_folder(&extra).await,
        };
        let view = serde_json::to_value(view.unwrap()).unwrap();
        assert_eq!(view["folders"].as_array().unwrap().len(), usize::from(add));
        let [change] = &told(before, "folders_changed")[..] else {
            panic!("one change of the folders");
        };
        assert_eq!(change["folders"], view["folders"]);
    }

    let before = session.last_sequence();
    let mut turn = session.prompt(text("go")).await.unwrap();
    let mut asked = 0;
    while let Some(event) = turn.next().await {
        if event.kind == "permission_requested" {
            asked += 1;
            let id = event.payload_str("request_id").unwrap();
            session.answer_permission(id, "allow_session").unwrap();
        }
    }
    assert_eq!(asked, 1);
    let [added] = &told(before, "rules_changed")[..] else {
        panic!("one rule is kept");
    };
    assert_eq!(added["change"], "added");

    // The rule is in force: the same call is not asked about again.
    let again = collect(session.prompt(text("go")).await.unwrap()).await;
    assert!(again
        .iter()
        .all(|event| event.kind != "permission_requested"));
    assert_eq!(app.calls.load(std::sync::atomic::Ordering::SeqCst), 2);

    let before = session.last_sequence();
    let rule = added["rule"]["rule_id"].as_str().unwrap();
    session.remove_rule(rule).unwrap();
    let [removed] = &told(before, "rules_changed")[..] else {
        panic!("one rule is removed");
    };
    assert_eq!(
        (&removed["change"], &removed["rule"]["rule_id"]),
        (&json!("removed"), &added["rule"]["rule_id"])
    );
}
