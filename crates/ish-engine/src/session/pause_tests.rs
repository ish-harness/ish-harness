//! Requests that wait for the user, and the `ask_user` tool in the real run loop.

use super::pause::*;
use super::questions::{AskUserTool, CanAsk, ASK_USER};
use super::tests::{call, response, ScriptModel};
use crate::types::{AgentResult, ToolCall};
use crate::{CoreRunner, RunnerConfig};
use ish_data_plane::events::{PermissionAsk, PermissionOption};
use ish_data_plane::tool_backend::ToolBackend;
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

type OnOpen = Box<dyn Fn(&str) + Send + Sync>;

/// Records both ends of every request and tells a waiting test about each opening.
#[derive(Default)]
struct Log {
    lines: Mutex<Vec<String>>,
    requests: Mutex<Vec<PauseRequest>>,
    refuse: AtomicBool,
    /// Recording an end takes a while.
    slow: AtomicBool,
    /// Ends are not recorded.
    loses: AtomicBool,
    opened: tokio::sync::Notify,
    /// Run inside `opened`, before it returns.
    on_open: Mutex<Option<OnOpen>>,
}

impl PauseObserver for Log {
    fn opened(&self, request: &PauseRequest) -> bool {
        if let Some(hook) = self.on_open.lock().as_ref() {
            hook(&request.id);
        }
        if self.refuse.load(Ordering::SeqCst) {
            return false;
        }
        self.lines.lock().push(format!("open {}", request.id));
        self.requests.lock().push(request.clone());
        self.opened.notify_one();
        true
    }
    fn settled(&self, request: &PauseRequest, how: &Settled) -> Result<(), PauseError> {
        if self.loses.load(Ordering::SeqCst) {
            return Err(PauseError::Unstored);
        }
        if self.slow.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(50));
        }
        let how = serde_json::to_value(how).unwrap();
        self.lines.lock().push(format!(
            "{} {}",
            how["outcome"].as_str().unwrap(),
            request.id
        ));
        Ok(())
    }
    fn mask(&self, text: &str) -> String {
        text.replace("swordfish", "[hidden]")
    }
}

fn pauses() -> (Arc<Pauses>, Arc<Log>) {
    let log = Arc::new(Log::default());
    (Pauses::new(log.clone()), log)
}

fn request(id: &str, ask: Ask) -> PauseRequest {
    PauseRequest {
        id: id.into(),
        tool_call_id: None,
        from: None,
        parent_call: None,
        ask,
        expires_at: None,
    }
}

fn labels(labels: &[&str]) -> Vec<(String, Option<String>)> {
    labels.iter().map(|l| (l.to_string(), None)).collect()
}

fn question(options: &[&str], multiple: bool, allow_text: bool) -> Ask {
    Ask::Question(Question::new("Which?", labels(options), multiple, allow_text).unwrap())
}

fn permission(options: Vec<PermissionOption>) -> Ask {
    Ask::Permission(Box::new(PermissionAsk {
        tool: "write".into(),
        kind: "edit".into(),
        title: "write a.txt".into(),
        arguments: json!({"path": "a.txt"}),
        locations: vec![],
        options,
        diff: None,
        diff_omitted: None,
        masked: false,
        unconfined: None,
    }))
}

fn plan() -> Ask {
    Ask::Plan(PlanAsk {
        revision: 1,
        text: "1. do it".into(),
    })
}

/// Answer a fresh request made of `ask`: how it was settled, or why the answer was refused.
async fn answered(ask: Ask, answer: Value) -> Result<Settled, String> {
    let (pauses, _) = pauses();
    let waiter = pauses.open(request("r", ask)).unwrap();
    if let Err(error) = pauses.answer("r", &answer) {
        assert_eq!(pauses.pending().len(), 1, "a refused answer keeps it open");
        assert!(matches!(error, PauseError::InvalidAnswer { .. }));
        return Err(error.to_string());
    }
    Ok(waiter.wait(None).await)
}

fn selected(ids: &[&str], text: Option<&str>) -> Settled {
    Settled::Answered(Answer::Question {
        selected: ids.iter().map(|id| id.to_string()).collect(),
        text: text.map(str::to_string),
    })
}

#[test]
fn a_question_is_checked_when_it_is_made() {
    let long = |n: usize| "é".repeat(n);
    let made = Question::new(" Which? ", labels(&["a", "b"]), true, false).unwrap();
    let ids: Vec<&str> = made.options.iter().map(|o| o.id.as_str()).collect();
    assert_eq!((made.question.as_str(), ids), ("Which?", vec!["o1", "o2"]));
    // Without options the answer is text, whatever was asked for.
    assert!(
        Question::new("Why?", vec![], false, false)
            .unwrap()
            .allow_text
    );
    assert!(Question::new(&long(MAX_QUESTION_CHARS), vec![], false, true).is_ok());

    let many: Vec<String> = (0..=MAX_OPTIONS).map(|n| n.to_string()).collect();
    let many: Vec<&str> = many.iter().map(String::as_str).collect();
    let long_label = long(MAX_LABEL_CHARS + 1);
    for (text, options, multiple, says) in [
        ("  ", vec![], false, "empty"),
        (&*long(MAX_QUESTION_CHARS + 1), vec![], false, "longer than"),
        ("q", vec![], true, "needs options"),
        ("q", many, false, "at most 10"),
        ("q", vec!["a", " "], false, "label is empty"),
        ("q", vec!["a", "a "], false, "two options"),
        ("q", vec![long_label.as_str()], false, "longer than"),
    ] {
        let error = Question::new(text, labels(&options), multiple, true).unwrap_err();
        assert!(error.contains(says), "{error}");
    }
    let described = vec![("a".to_string(), Some(long(MAX_DESCRIPTION_CHARS + 1)))];
    assert!(Question::new("q", described, false, true).is_err());
}

#[tokio::test]
async fn an_answer_to_a_question_is_checked_in_the_core() {
    let ok = answered(
        question(&["a", "b"], false, false),
        json!({"selected": ["o2"]}),
    )
    .await;
    assert_eq!(ok.unwrap(), selected(&["o2"], None));
    let both = json!({"selected": ["o2", "o1"], "text": "and more"});
    let ok = answered(question(&["a", "b"], true, true), both).await;
    assert_eq!(ok.unwrap(), selected(&["o2", "o1"], Some("and more")));
    let ok = answered(question(&[], false, false), json!({"text": "so"})).await;
    assert_eq!(ok.unwrap(), selected(&[], Some("so")));

    let long = "x".repeat(MAX_ANSWER_BYTES + 1);
    for (multiple, free, answer, says) in [
        (false, true, json!({"selected": ["o3"]}), "no option 'o3'"),
        (false, true, json!({"selected": ["a"]}), "no option 'a'"),
        (true, true, json!({"selected": ["o1", "o1"]}), "twice"),
        (false, true, json!({"selected": ["o1", "o2"]}), "only one"),
        (false, false, json!({"text": "own"}), "takes no text"),
        (false, true, json!({}), "empty"),
        (false, true, json!({"text": " \n"}), "empty"),
        (false, true, json!({"text": long}), "longer than"),
        (false, true, json!({"option": "1"}), "unknown field"),
        (false, true, json!("1"), "invalid type"),
    ] {
        let error = answered(question(&["a", "b"], multiple, free), answer)
            .await
            .unwrap_err();
        assert!(error.contains(says), "{error}");
        assert!(error.contains(r#""selected":["o1","o2"]"#), "{error}");
    }
}

#[tokio::test]
async fn a_plan_is_approved_in_a_mode_rejected_or_sent_back_with_changes() {
    let decided = |decision| Settled::Answered(Answer::Plan(decision));
    for (answer, decision) in [
        (
            json!({"decision": "approved", "mode": "auto"}),
            PlanDecision::Approved {
                mode: StartMode::Auto,
            },
        ),
        (
            json!({"decision": "approved", "mode": "ask"}),
            PlanDecision::Approved {
                mode: StartMode::Ask,
            },
        ),
        (
            json!({"decision": "rejected"}),
            PlanDecision::Rejected { text: None },
        ),
        (
            json!({"decision": "rejected", "text": "no"}),
            PlanDecision::Rejected {
                text: Some("no".into()),
            },
        ),
        (
            json!({"decision": "changes_requested", "text": "test first"}),
            PlanDecision::Changes {
                text: "test first".into(),
            },
        ),
    ] {
        assert_eq!(answered(plan(), answer).await.unwrap(), decided(decision));
    }
    for answer in [
        json!({"decision": "approved"}),
        json!({"decision": "approved", "mode": "readonly"}),
        json!({"decision": "approved", "mode": "auto", "text": "but"}),
        json!({"decision": "rejected", "mode": "auto"}),
        json!({"decision": "changes_requested"}),
        json!({"decision": "changes_requested", "text": " "}),
        json!({"decision": "changes_requested", "text": "x".repeat(MAX_ANSWER_BYTES + 1)}),
        json!({"decision": "later"}),
        json!({"selected": ["o1"]}),
    ] {
        let error = answered(plan(), answer.clone()).await.expect_err("refused");
        assert!(error.contains("approve"), "{answer}: {error}");
    }
    let (pauses, log) = pauses();
    for text in ["", &"x".repeat(MAX_PLAN_BYTES + 1)] {
        let ask = Ask::Plan(PlanAsk {
            revision: 1,
            text: text.into(),
        });
        assert!(pauses.open(request("r", ask)).is_err());
    }
    assert!(log.lines.lock().is_empty());
}

#[tokio::test]
async fn a_permission_request_takes_one_of_its_options_and_counts_in_no_limit() {
    let options = PermissionOption::once_options();
    let ask = permission(options);
    let how = answered(ask.clone(), json!({"option_id": "allow_once"})).await;
    let option_id = "allow_once".to_string();
    assert_eq!(
        how.unwrap(),
        Settled::Answered(Answer::Permission { option_id })
    );
    let error = answered(ask, json!({"option_id": "allow"})).await;
    assert!(error.unwrap_err().contains("reject_once"));
    let none = permission(vec![]);
    assert!(pauses().0.open(request("r", none)).is_err());
    // As many as calls run at once; they take no place from a question either.
    let asked = |n: usize| request(&n.to_string(), permission(PermissionOption::once_options()));
    let (pauses, _) = pauses();
    let open: Result<Vec<Waiter>, PauseError> =
        (0..=MAX_OPEN).map(|n| pauses.open(asked(n))).collect();
    assert_eq!(open.unwrap().len(), MAX_OPEN + 1);
    let (pauses, _) = self::pauses();
    let _waiters: Vec<Waiter> = (0..MAX_OPEN)
        .map(|n| pauses.open(asked(n)).unwrap())
        .collect();
    assert!(pauses.open(request("q", plan())).is_ok());
    let (pauses, _) = self::pauses();
    let _waiters: Vec<Waiter> = (0..MAX_OPEN)
        .map(|n| pauses.open(request(&n.to_string(), plan())).unwrap())
        .collect();
    assert!(pauses.open(asked(MAX_OPEN)).is_ok());
}

#[tokio::test]
async fn every_way_to_end_a_request_is_recorded_once_before_the_call_goes_on() {
    let (pauses, log) = pauses();
    let ask = || question(&[], false, true);
    let open = |id: &str| pauses.open(request(id, ask())).unwrap();
    let (a, b, c, d) = (open("a"), open("b"), open("c"), open("d"));
    let ids: Vec<String> = pauses.pending().into_iter().map(|r| r.id).collect();
    assert_eq!(ids, ["a", "b", "c", "d"]);
    pauses.decline("b").unwrap();
    let late = c.wait(Some(Duration::ZERO)).await;
    assert_eq!(late, Settled::TimedOut);
    drop(d);
    assert_eq!(b.wait(None).await, Settled::Declined);
    pauses.withdraw_all(Withdrawal::Cancelled);
    assert_eq!(a.wait(None).await, Settled::Cancelled);
    // What ended stays ended.
    for id in ["a", "b", "c", "d", "none"] {
        let error = pauses.answer(id, &json!({"text": "late"})).unwrap_err();
        assert_eq!(error, PauseError::Unknown(id.into()));
    }
    assert_eq!(
        log.lines.lock()[4..],
        ["declined b", "timed_out c", "cancelled d", "cancelled a"]
    );
    // A cancel leaves the session usable; a close does not.
    let e = open("e");
    pauses.withdraw_all(Withdrawal::Closed);
    assert_eq!(e.wait(None).await, Settled::Closed);
    let late = pauses.open(request("f", ask())).err();
    assert_eq!(late, Some(PauseError::Closed));
}

#[tokio::test]
async fn open_requests_are_limited() {
    let (pauses, _) = pauses();
    let open = |n: usize| pauses.open(request(&n.to_string(), plan()));
    let mut waiters: Vec<Waiter> = (0..MAX_OPEN).map(|n| open(n).unwrap()).collect();
    assert_eq!(open(99).err(), Some(PauseError::TooMany));
    waiters.pop();
    assert!(open(99).is_ok());
    let twice = open(0).err();
    assert!(matches!(twice, Some(PauseError::InvalidRequest(_))));
}

#[tokio::test]
async fn an_answer_counts_only_when_the_request_and_it_are_stored() {
    let (pauses, log) = pauses();
    log.refuse.store(true, Ordering::SeqCst);
    let refused = pauses.open(request("a", plan())).err();
    assert_eq!(refused, Some(PauseError::Unstored));
    assert!(pauses.pending().is_empty());
    assert!(log.lines.lock().is_empty());

    // An answer that comes while the request is stored waits for that: it is told of no success
    // the store does not have.
    for stored in [false, true] {
        let (pauses, log) = self::pauses();
        log.refuse.store(!stored, Ordering::SeqCst);
        let (tell, told) = std::sync::mpsc::channel();
        let (inner, seen) = (Arc::downgrade(&pauses), log.clone());
        *log.on_open.lock() = Some(Box::new(move |id| {
            let (pauses, id) = (inner.upgrade().unwrap(), id.to_string());
            let (tell, seen) = (tell.clone(), seen.clone());
            std::thread::spawn(move || {
                let answer = pauses.answer(&id, &json!({"decision": "rejected"}));
                tell.send((answer, seen.lines.lock().clone())).unwrap();
            });
            std::thread::sleep(Duration::from_millis(50));
        }));
        let waiter = pauses.open(request("b", plan()));
        let (answer, lines) = told.recv_timeout(Duration::from_secs(20)).unwrap();
        if stored {
            assert_eq!((answer, lines.len()), (Ok(()), 2), "{lines:?}");
            let how = waiter.unwrap().wait(None).await;
            assert!(matches!(how, Settled::Answered(_)));
        } else {
            assert_eq!(answer, Err(PauseError::Unknown("b".into())));
        }
    }

    // One the store does not take is not given.
    let (pauses, log) = self::pauses();
    log.loses.store(true, Ordering::SeqCst);
    let waiter = pauses.open(request("c", plan())).unwrap();
    let approved = json!({"decision": "approved", "mode": "auto"});
    assert_eq!(pauses.answer("c", &approved), Err(PauseError::Unstored));
    assert_eq!(waiter.wait(None).await, Settled::Closed);
}

#[tokio::test]
async fn a_request_taken_back_while_it_is_stored_ends_after_it_began() {
    let (pauses, log) = pauses();
    let inner = Arc::downgrade(&pauses);
    *log.on_open.lock() = Some(Box::new(move |_| {
        inner.upgrade().unwrap().withdraw_all(Withdrawal::Cancelled);
    }));
    let waiter = pauses.open(request("a", plan())).unwrap();
    assert_eq!(waiter.wait(None).await, Settled::Cancelled);
    assert_eq!(*log.lines.lock(), ["open a", "cancelled a"]);
}

#[tokio::test]
async fn no_text_of_a_request_or_an_answer_shows_a_secret() {
    const SECRET: &str = "swordfish";
    let (pauses, log) = pauses();
    let says = |what: &str| format!("{what} {SECRET}");
    let options = vec![(says("label"), Some(says("description")))];
    let question = Question::new(&says("question"), options, false, true).unwrap();
    let ask_plan = Ask::Plan(PlanAsk {
        revision: 1,
        text: says("plan"),
    });
    let permission = Ask::Permission(Box::new(PermissionAsk {
        tool: "bash".into(),
        kind: "execute".into(),
        title: says("title"),
        arguments: json!({"command": [says("argument")]}),
        locations: vec![json!({"path": says("path")})],
        options: PermissionOption::once_options(),
        diff: Some(ish_data_plane::events::PermissionDiff {
            path: says("file"),
            old_text: Some(says("old")),
            new_text: says("new"),
        }),
        diff_omitted: None,
        masked: false,
        unconfined: Some(ish_data_plane::events::UnconfinedAsk {
            reason: says("reason"),
        }),
    }));
    let answers = [
        (
            Ask::Question(question),
            json!({"selected": ["o1"], "text": says("answer")}),
        ),
        (
            ask_plan.clone(),
            json!({"decision": "changes_requested", "text": says("changes")}),
        ),
        (
            ask_plan,
            json!({"decision": "rejected", "text": says("rejection")}),
        ),
        (permission, json!({"option_id": "allow_once"})),
    ];
    let mut shown = String::new();
    for (n, (ask, answer)) in answers.into_iter().enumerate() {
        let id = n.to_string();
        let waiter = pauses.open(request(&id, ask)).unwrap();
        shown += &json!(pauses.pending()).to_string();
        pauses.answer(&id, &answer).unwrap();
        shown += &json!(waiter.wait(None).await).to_string();
    }
    shown += &json!(*log.requests.lock()).to_string();
    for part in [
        "label",
        "description",
        "question",
        "plan",
        "title",
        "argument",
        "path",
        "file",
        "old",
        "new",
        "reason",
        "answer",
        "changes",
        "rejection",
    ] {
        assert!(
            shown.contains(&format!("{part} [hidden]")),
            "{part}: {shown}"
        );
    }
    assert!(!shown.contains(SECRET), "{shown}");
    assert!(
        shown.contains(r#""masked":true"#),
        "said of the permission: {shown}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_request_waits_without_limit_unless_one_is_set() {
    let (pauses, log) = pauses();
    let limit = Duration::from_secs(60);
    let waiter = pauses.open(request("a", plan())).unwrap();
    let how = tokio::time::timeout(2 * limit, waiter.wait(Some(limit))).await;
    assert_eq!(how, Ok(Settled::TimedOut));
    assert_eq!(*log.lines.lock(), ["open a", "timed_out a"]);

    let waiter = pauses
        .open(request("b", question(&[], false, true)))
        .unwrap();
    let waiting = tokio::spawn(waiter.wait(None));
    tokio::time::sleep(Duration::from_secs(30 * 24 * 3600)).await;
    assert!(!waiting.is_finished());
    pauses.decline("b").unwrap();
    assert_eq!(waiting.await.unwrap(), Settled::Declined);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_answer_racing_a_cancel_settles_the_request_once() {
    for _ in 0..200 {
        let (pauses, log) = pauses();
        let waiter = pauses.open(request("r", plan())).unwrap();
        let other = pauses.clone();
        let answer =
            std::thread::spawn(move || other.answer("r", &json!({"decision": "rejected"})).is_ok());
        pauses.withdraw_all(Withdrawal::Cancelled);
        let how = waiter.wait(None).await;
        let won = answer.join().unwrap();
        assert_eq!(won, matches!(how, Settled::Answered(_)), "{how:?}");
        assert_eq!(log.lines.lock().len(), 2, "{:?}", log.lines.lock());
    }
}

#[tokio::test]
async fn the_answer_is_recorded_before_the_waiting_call_goes_on() {
    let (pauses, log) = pauses();
    log.slow.store(true, Ordering::SeqCst);
    let ask = question(&[], false, true);
    let waiter = pauses.open(request("r", ask)).unwrap();
    let answer = std::thread::spawn(move || pauses.decline("r"));
    assert_eq!(waiter.wait(None).await, Settled::Declined);
    assert_eq!(*log.lines.lock(), ["open r", "declined r"]);
    answer.join().unwrap().unwrap();
}

// ----- the tool -----

struct Asked {
    pauses: Arc<Pauses>,
    log: Arc<Log>,
    client: Arc<AtomicBool>,
    model: Arc<ScriptModel>,
    cancel: CancellationToken,
}

impl Asked {
    fn new(script: Vec<crate::types::ModelResponse>) -> Self {
        let (pauses, log) = pauses();
        Self {
            pauses,
            log,
            client: Arc::new(AtomicBool::new(true)),
            model: ScriptModel::new(script),
            cancel: CancellationToken::new(),
        }
    }

    fn tool(&self, limit: Option<Duration>) -> Arc<dyn ToolBackend> {
        let client = self.client.clone();
        let can_ask: CanAsk = Arc::new(move || client.load(Ordering::SeqCst));
        Arc::new(AskUserTool::new(
            self.pauses.clone(),
            can_ask,
            Arc::new(move || limit),
        ))
    }

    fn start(
        &self,
        tools: Vec<Arc<dyn ToolBackend>>,
    ) -> tokio::task::JoinHandle<Result<AgentResult, String>> {
        let runner = CoreRunner::with_config(
            self.model.clone(),
            tools,
            8,
            Default::default(),
            RunnerConfig::default(),
        );
        let cancel = self.cancel.clone();
        tokio::spawn(async move {
            runner
                .run_with_source_data_cancellable(
                    "ask".into(),
                    None,
                    "go".into(),
                    Default::default(),
                    Some(cancel),
                )
                .await
        })
    }

    /// The first `count` requests, once they are all open.
    async fn opened(&self, count: usize) -> Vec<PauseRequest> {
        while self.log.requests.lock().len() < count {
            tokio::time::timeout(Duration::from_secs(10), self.log.opened.notified())
                .await
                .expect("the question was asked");
        }
        self.log.requests.lock().clone()
    }
}

/// The one who could answer leaves between the check and the question: nothing waits for them.
#[tokio::test]
async fn a_question_opened_as_the_last_client_leaves_does_not_wait() {
    let (pauses, _log) = pauses();
    let checks = AtomicUsize::new(0);
    let can_ask: CanAsk = Arc::new(move || checks.fetch_add(1, Ordering::SeqCst) == 0);
    let tool = AskUserTool::new(pauses.clone(), can_ask, Arc::new(|| None));
    let asked = tool.call(json!({"question": "Which?"}));
    let answer = tokio::time::timeout(Duration::from_secs(10), asked).await;
    assert!(answer.unwrap().unwrap_err().contains("cancelled"));
    assert!(pauses.pending().is_empty());
}

fn ask(id: &str, arguments: Value) -> ToolCall {
    call(id, ASK_USER, arguments)
}

fn results(result: &AgentResult) -> Vec<String> {
    let tools = result.history.iter().filter(|m| m.role == "tool");
    tools.map(|m| m.text()).collect()
}

#[tokio::test]
async fn two_questions_of_one_reply_wait_together_and_take_answers_in_any_order() {
    let asked = Asked::new(vec![response(
        None,
        vec![
            ask(
                "c1",
                json!({"question": "Colour?", "options": [{"label": "red"}, {"label": "blue"}]}),
            ),
            ask("c2", json!({"question": "Name?"})),
        ],
    )]);
    let run = asked.start(vec![asked.tool(None)]);
    let open = asked.opened(2).await;
    let id = |call: &str| {
        let found = open
            .iter()
            .find(|r| r.tool_call_id.as_deref() == Some(call));
        found.expect("asked under its call").id.clone()
    };
    assert!(open.iter().all(|request| request.from.is_none()));
    let text = json!({"text": "Ada"});
    asked.pauses.answer(&id("c2"), &text).unwrap();
    let choice = json!({"selected": ["o2"], "text": "dark"});
    asked.pauses.answer(&id("c1"), &choice).unwrap();
    let result = run.await.unwrap().unwrap();
    assert_eq!(
        results(&result),
        [
            "The user chose:\n- blue\nThe user wrote:\ndark",
            "The user wrote:\nAda"
        ]
    );
}

#[tokio::test]
async fn a_subagent_asks_the_user_nothing() {
    let task = json!({"subagent_name": "scout", "prompt": "look"});
    let asked = Asked::new(vec![
        response(None, vec![call("p1", "task", task)]),
        response(None, vec![ask("s1", json!({"question": "Where?"}))]),
        response(Some("found"), vec![]),
    ]);
    let tool = asked.tool(None);
    let model: Arc<dyn crate::ModelBackend> = asked.model.clone();
    let dispatch = crate::subagents::build_dispatch_tool(
        &json!([{"name": "scout", "tools": [ASK_USER]}]),
        &model,
        std::slice::from_ref(&tool),
        &RunnerConfig::default(),
        1,
        vec!["agent".into()],
        3,
        false,
        0,
    )
    .unwrap()
    .unwrap();
    let run = asked.start(vec![tool, dispatch]);
    let result = tokio::time::timeout(Duration::from_secs(20), run).await;
    let result = result.expect("nobody is waited for").unwrap().unwrap();
    assert!(results(&result)[0].contains("found"));
    assert!(asked.log.requests.lock().is_empty());
    let seen = asked.model.seen.lock();
    assert!(seen[0].tools.contains(&ASK_USER.into()));
    assert!(
        !seen[1].tools.contains(&ASK_USER.into()),
        "{seen:?}",
        seen = seen[1].tools
    );
}

#[tokio::test]
async fn a_cancelled_run_takes_its_question_back() {
    let asked = Asked::new(vec![response(
        None,
        vec![ask("c1", json!({"question": "Sure?"}))],
    )]);
    let run = asked.start(vec![asked.tool(None)]);
    let id = asked.opened(1).await.remove(0).id;
    asked.cancel.cancel();
    let result = tokio::time::timeout(Duration::from_secs(10), run)
        .await
        .expect("the run ends at once")
        .unwrap();
    if let Ok(result) = result {
        assert_eq!(json!(result)["stop_reason"], "cancelled");
    }
    let lines = asked.log.lines.lock().clone();
    assert_eq!(lines, [format!("open {id}"), format!("cancelled {id}")]);
    assert!(asked.pauses.pending().is_empty());
}

#[tokio::test]
async fn with_nobody_to_answer_the_tool_is_not_offered() {
    let asked = Asked::new(vec![response(
        None,
        vec![ask("c1", json!({"question": "Hello?"}))],
    )]);
    asked.client.store(false, Ordering::SeqCst);
    let tool = asked.tool(None);
    let result = asked.start(vec![tool.clone()]).await.unwrap().unwrap();
    assert!(!asked.model.seen.lock()[0].tools.contains(&ASK_USER.into()));
    // A call the model writes all the same reaches nobody.
    assert!(results(&result)[0].starts_with("Unknown tool 'ask_user'"));
    // The client left between the offer and the call.
    let answer = tool.call(json!({"question": "Hello?"})).await.unwrap();
    assert!(answer.starts_with("Nobody can answer"), "{answer}");
    assert!(asked.log.requests.lock().is_empty());

    asked.client.store(true, Ordering::SeqCst);
    asked.start(vec![tool]).await.unwrap().unwrap();
    let seen = asked.model.seen.lock();
    assert!(seen.last().unwrap().tools.contains(&ASK_USER.into()));
}

#[tokio::test(start_paused = true)]
async fn the_model_is_told_how_a_question_ended() {
    let asked = Asked::new(vec![]);
    let tool = asked.tool(Some(Duration::from_secs(5)));
    let late = tool.call(json!({"question": "Now?"}));
    let late = tokio::time::timeout(Duration::from_secs(10), late).await;
    let late = late.expect("the limit holds").unwrap();
    assert!(late.contains("No answer within ") && late.contains("Go on"));

    type End = fn(&Pauses, &str);
    let ends: [(End, bool, &str); 3] = [
        (|p, id| p.decline(id).unwrap(), true, "chose not to answer"),
        (
            |p, _| p.withdraw_all(Withdrawal::Cancelled),
            false,
            "was cancelled",
        ),
        (
            |p, _| p.withdraw_all(Withdrawal::Closed),
            false,
            "session closed",
        ),
    ];
    for (count, (end, goes_on, says)) in ends.into_iter().enumerate() {
        let tool = asked.tool(None);
        let waiting = tokio::spawn(async move { tool.call(json!({"question": "Now?"})).await });
        // The one that ran out of time came first.
        let id = asked.opened(count + 2).await.pop().unwrap().id;
        end(&asked.pauses, &id);
        let ended = waiting.await.unwrap();
        assert_eq!(ended.is_ok(), goes_on, "{ended:?}");
        let text = ended.unwrap_or_else(|error| error);
        assert!(text.contains(says), "{text}");
        assert_eq!(text.contains("Go on"), goes_on, "{text}");
    }
}

#[tokio::test]
async fn arguments_the_tool_does_not_take_are_refused_before_anyone_is_asked() {
    let asked = Asked::new(vec![]);
    let tool = asked.tool(None);
    for arguments in [
        json!({}),
        json!({"question": ""}),
        json!({"question": "q", "colour": "red"}),
        json!({"question": "q", "options": [{"label": "a", "id": "7"}]}),
        json!({"question": "q", "options": ["a"]}),
        json!({"question": "q", "multiple": true}),
    ] {
        let error = tool.call(arguments.clone()).await.expect_err("refused");
        assert!(error.contains("Invalid arguments"), "{arguments}: {error}");
    }
    assert!(asked.log.requests.lock().is_empty());
    assert!(tool.read_only() && tool.parallel_safe());
    assert!(tool.description().contains("Never ask for passwords"));
}

/// A client sees which subagent asks, whatever it asks for; the session's own agent has no name there.
#[test]
fn the_event_of_a_request_names_the_subagent_that_asks() {
    for ask in [
        question(&["a"], false, false),
        plan(),
        permission(PermissionOption::once_options()),
    ] {
        let mut request = request("r", ask);
        assert!(request.payload().get("from").is_none());
        request.from = Some("helper".into());
        assert_eq!(request.payload()["from"], "helper");
    }
}
