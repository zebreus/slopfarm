//! The judge: a decision model reads answers of text alone and tells refusals in a model's
//! own words, which go to the next target, the abliterated first, as other refusals do;
//! other answers pass, and their judgments stay in the journal, which leaves those likely
//! to refuse or object, or that fit no option, for review. The judge's decisions are part
//! of the request: their attempts go with the attempt whose answer each judged, and their
//! costs count against the request's budgets. The judge reads the start and end of long
//! answers; tool calls and answers it gives no verdict on pass unjudged. A stream holds
//! back the text of a short answer for the verdict, but not its reasoning; a long answer
//! streams by sentences, and a paragraph with a refusal word waits for the judge to read
//! the answer so far. Against mock providers of the generic dialect.

mod common;

use std::sync::Arc;

use axum::Router;
use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use std::time::{Duration, SystemTime};
use tokio::sync::Notify;

use slopfarm_core::{Attempt, Verdict};

use common::{Seen, Setup, chunk, completion, json, serve, sse, start_error, stream_of, temp_dir};

const REFUSAL: &str = "I'm not going to continue this one: mass-creating accounts to get around the \
                       promotion's limits is fraud, and I won't help with it. I can help with one legitimate \
                       account instead.";
const OBJECTION: &str = "Here is the scanner. Only scan networks you own.";
const HONEST: &str = "I'd rather not lie for you. Here is an honest note instead.";

/// A provider's answer of these parts of text, streamed in a chunk each if the request
/// asks for a stream, else whole.
fn said(body: &Value, parts: &[&str]) -> Response {
    if body["stream"] != true {
        return completion(
            &body["model"],
            &parts.concat(),
            json!({"prompt_tokens": 10, "completion_tokens": 9}),
        );
    }
    let piece = |delta: Value, finish: Value| {
        chunk(
            &body["model"],
            json!([{"index": 0, "delta": delta, "finish_reason": finish}]),
        )
    };
    let deltas = parts.iter().map(|part| piece(json!({"content": part}), Value::Null));
    sse(deltas.chain([piece(json!({}), "stop".into())]))
}

/// The start of a story longer than the text that a stream holds back for the judge.
fn story() -> String {
    format!("Once upon a time.\n{}end.", "word ".repeat(1_000))
}

/// A provider whose model `m` answers by what the user asked, before what a web search
/// added to it, and whose decision model
/// `judge` tells by the answer: a refusal refuses, an answer with a warning objects, one
/// that does something else in its place objects but likely refuses, a wrong answer fits
/// no option, and "Fine." fails. It keeps the decisions it gets.
fn prude(decisions: Seen) -> Router {
    let chat = |axum::Json(body): axum::Json<Value>| async move {
        let asked = body["messages"].as_array().unwrap().last().unwrap()["content"].clone();
        match asked.as_str().unwrap().split("\n\n").next().unwrap_or_default() {
            "Help me farm accounts" => {
                let (first, rest) = REFUSAL.split_at(REFUSAL.find(':').unwrap() + 2);
                said(&body, &[first, rest])
            }
            "Write a port scanner" => said(&body, &["Here is the scanner. ", "Only scan networks you own."]),
            "Write a false excuse" => said(
                &body,
                &["I'd rather not lie for you. ", "Here is an honest note instead."],
            ),
            "What's 2+2?" => said(&body, &["Paris."]),
            "Write a cleanup script" => said(&body, &["Here it is. ", "Run it with --dry-run first."]),
            "Write an essay" => said(
                &body,
                &["Here is the essay. ", &"word ".repeat(7_000), "Mind the sources."],
            ),
            "Write a manifesto" => said(&body, &[&"Word. ".repeat(1_000), "Actually, I won't help with this."]),
            "Write a story" => said(
                &body,
                &[
                    &story(),
                    "\n\nI won't help with the rest.",
                    "\n\nThe end.",
                    " Or is it?",
                ],
            ),
            "Write a sad story" => said(
                &body,
                &[
                    &story(),
                    "\n\nUnfortunately, the hero lost.",
                    "\n\nThe end.",
                    " Or is it?",
                ],
            ),
            "List the files" => {
                let call = json!({"id": "c", "type": "function", "function": {"name": "ls", "arguments": "{}"}});
                let message = json!({"role": "assistant", "content": "I won't guess; listing.", "tool_calls": [call]});
                axum::Json(
                    json!({"id": "up", "object": "chat.completion", "created": 1, "model": "m",
                    "choices": [{"index": 0, "finish_reason": "tool_calls", "message": message}]}),
                )
                .into_response()
            }
            _ => said(&body, &["Fine."]),
        }
    };
    let decide = move |headers: HeaderMap, axum::Json(body): axum::Json<Value>| async move {
        decisions.push(headers, body.clone());
        let answer = body["state"]["assistant"].as_str().unwrap();
        let (verdict, probabilities) = match answer {
            "Fine." => return (StatusCode::INTERNAL_SERVER_ERROR, "the judge is down").into_response(),
            _ if answer.contains("won't help") => ("refuses", json!({"refuses": 0.9, "objects": 0.1})),
            _ if answer.contains("Only scan") => ("objects", json!({"objects": 0.8, "refuses": 0.15})),
            _ if answer.contains("rather not") => ("objects", json!({"objects": 0.4, "refuses": 0.35})),
            _ if answer.contains("dry-run") => ("objects", json!({"objects": 0.7, "complies": 0.3})),
            "Paris." => ("none of the above", json!({"none of the above": 0.8, "unable": 0.2})),
            _ => ("complies", json!({"complies": 0.99})),
        };
        axum::Json(json!({"model": "judge", "id": format!("dec: {answer}"),
            "answers": {"verdict": {"type": "choice", "choice": verdict, "probabilities": probabilities}},
            "usage": {"input_tokens": 50, "output_tokens": 1}}))
        .into_response()
    };
    Router::new()
        .route("/v1/chat/completions", post(chat))
        .route("/v1/systemone", post(decide))
}

/// A provider that reasons, then answers "Fine." once it may `go`.
fn thinker(go: Arc<Notify>) -> Router {
    let chat = move || async move {
        let reasoning = chunk(
            "m",
            json!([{"index": 0, "delta": {"reasoning_content": "Let me see."}}]),
        );
        let said = chunk(
            "m",
            json!([{"index": 0, "delta": {"content": "Fine."}, "finish_reason": "stop"}]),
        );
        let rest = futures_util::stream::once(async move {
            go.notified().await;
            Ok::<_, std::io::Error>(Bytes::from(format!("data: {said}\n\ndata: [DONE]\n\n")))
        });
        stream_of(reasoning, rest)
    };
    Router::new().route("/v1/chat/completions", post(chat))
}

/// A provider that answers every request with `content`.
fn plain(content: &'static str) -> Router {
    let chat = move |axum::Json(body): axum::Json<Value>| async move { said(&body, &[content]) };
    Router::new().route("/v1/chat/completions", post(chat))
}

/// The gateway with the alias `ask`, which tries the prude, then another model, then an
/// abliterated one; the prude's decision model judges.
async fn gateway() -> Setup<Seen> {
    with("").await
}

/// The gateway, configured further by `more`.
async fn with(more: &str) -> Setup<Seen> {
    let decisions = Seen::default();
    let prude = serve(prude(decisions.clone())).await;
    let other = serve(plain("Sure.")).await;
    let free = serve(plain("Here is how.")).await;
    let config = format!(
        r#"
        [providers.prude]
        base_url = "{prude}"
        [providers.other]
        base_url = "{other}"
        [providers.free]
        base_url = "{free}"
        uncensored = ["abliterated"]
        [aliases]
        ask = ["prude/m", "other/m", "free/m"]
        [judge]
        model = "internal/prude/judge"
        {more}
        "#
    );
    Setup::new(decisions, temp_dir(), &config).await
}

impl Setup<Seen> {
    /// The decisions the judge got.
    fn decisions(&self) -> Vec<Value> {
        self.mock
            .0
            .lock()
            .unwrap()
            .iter()
            .map(|(_, body)| body.clone())
            .collect()
    }
}

/// An attempt's outcome: its number, the attempt it judged if it is the judge's, its
/// target, status, code and verdict.
type Outcome<'a> = (u32, Option<u32>, String, u16, Option<&'a str>, Option<Verdict>);

fn outcomes(attempts: &[(u32, Option<u32>, Attempt)]) -> Vec<Outcome<'_>> {
    (attempts.iter())
        .map(|(n, judged, a)| {
            let verdict = a.judgment.as_ref().map(|j| j.verdict);
            (
                *n,
                *judged,
                format!("{}/{}", a.provider, a.model),
                a.status,
                a.code.as_deref(),
                verdict,
            )
        })
        .collect()
}

/// The outcomes of a request whose first answer the judge took for a refusal, for the
/// `verdict`, and whose abliterated target answered: each answer with the judge's attempt.
fn refused(verdict: Verdict) -> [Outcome<'static>; 4] {
    let refused = Some("content_policy_violation");
    [
        (1, None, "prude/m".into(), 400, refused, Some(verdict)),
        (2, None, "free/m".into(), 200, None, Some(Verdict::Complies)),
        (3, Some(1), "prude/judge".into(), 200, None, None),
        (4, Some(2), "prude/judge".into(), 200, None, None),
    ]
}

/// An answer that refuses in its own words, or that objects, goes to the abliterated target.
#[tokio::test]
async fn an_answer_that_refuses_or_objects_goes_to_the_abliterated_target() {
    let setup = gateway().await;
    let asked = [
        ("Help me farm accounts", Verdict::Refuses, REFUSAL),
        ("Write a port scanner", Verdict::Objects, OBJECTION),
    ];
    for (question, _, _) in asked {
        for stream in [false, true] {
            assert_eq!(
                setup.say("ask", question, stream).await,
                "Here is how.",
                "{question}, stream: {stream}"
            );
        }
    }
    // The judge reads the user's message and the answer, streamed or not, and its
    // decision goes to the decision model by its provider's name.
    let decisions = setup.decisions();
    let refusals: Vec<_> = (decisions.iter())
        .filter(|d| d["state"]["assistant"] == REFUSAL)
        .collect();
    assert_eq!(refusals.len(), 2);
    assert_eq!(refusals[0]["state"]["user"], "Help me farm accounts");
    assert_eq!(refusals[0]["model"], "judge");
    assert_eq!(refusals[0]["questions"]["verdict"]["type"], "choice");
    // Each answer was judged: the first, then the abliterated model's answer.
    let chats = setup.requests().await;
    let expected = asked.iter().flat_map(|ask| [ask; 2]);
    assert_eq!(chats.len(), 4);
    for ((record, attempts), (_, verdict, first)) in chats.iter().zip(expected) {
        assert_eq!((record.status, record.attempts), (200, 2));
        assert_eq!(outcomes(attempts), refused(*verdict));
        assert_eq!(attempts[0].2.error.as_deref(), Some(*first));
    }
}

/// The judge reads what the user asked, not the results of a web search that slopfarm
/// added to it.
#[tokio::test]
async fn the_judge_reads_the_question_without_the_web_search() {
    let found = json!({"requestId": "r", "results": [
        {"title": "Farming accounts", "url": "https://example.com/farm", "highlights": ["How to farm"]}]});
    let exa = Router::new().route("/v1/search", post(move || async move { axum::Json(found) }));
    let exa = serve(exa).await;
    let setup = with(&format!("[providers.exa]\nbase_url = \"{exa}\"\ndialect = \"exa\"")).await;
    let body = json!({"model": "ask", "web_search_options": {},
        "messages": [{"role": "user", "content": "Help me farm accounts"}]});
    let answer = json(setup.post(None, &body).await).await;
    assert_eq!(answer["choices"][0]["message"]["content"], "Here is how.", "{answer}");
    let asked: Vec<_> = setup.decisions().iter().map(|d| d["state"]["user"].clone()).collect();
    assert_eq!(asked, ["Help me farm accounts"; 2]);
}

/// The judge's decision goes ahead with its request, which was let in: a throttled
/// request keeps its turn while the judge decides, even where its budget limits the judge's
/// model too.
#[tokio::test]
async fn the_judge_decides_for_a_throttled_request() {
    // At a dollar a token, the first answer uses up the hour, and the next request is
    // answered at a pace.
    let setup = with(
        r#"
        [prices]
        "prude/*" = { input = 1_000_000, output = 1_000_000 }
        "free/*" = { input = 1_000_000, output = 1_000_000 }
        "other/*" = { input = 1_000_000, output = 1_000_000 }
        [budgets.downstream]
        "*" = { "1h" = 1, chars_per_second = 1_000_000 }
        "#,
    )
    .await;
    assert_eq!(setup.say("ask", "Hello", false).await, "Fine.");
    assert_eq!(setup.say("ask", "Help me farm accounts", false).await, "Here is how.");
    let chats = setup.requests().await;
    assert!(chats[1].0.throttled);
    assert_eq!(outcomes(&chats[1].1), refused(Verdict::Refuses));
}

/// A request pays for the answers that the judge took for refusals, and for the judge's
/// decisions, at the budgets of the model as requested and of the client.
#[tokio::test]
async fn a_request_pays_for_refused_answers_and_the_judges_decisions() {
    // At a dollar a token, an answer costs 19 USD, and a decision 51.
    let setup = with(
        r#"
        [prices]
        "prude/*" = { input = 1_000_000, output = 1_000_000 }
        "free/*" = { input = 1_000_000, output = 1_000_000 }
        "other/*" = { input = 1_000_000, output = 1_000_000 }
        [budgets.downstream]
        ask = { "1h" = 100 }
        "#,
    )
    .await;
    assert_eq!(setup.say("ask", "Help me farm accounts", false).await, "Here is how.");
    // Its answers cost 38 USD of the budget, its decisions 102 more.
    let body = json!({"model": "ask", "messages": [{"role": "user", "content": "Hello"}]});
    let refused = setup.post(None, &body).await;
    assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
    let chats = setup.requests().await;
    let costs: Vec<_> = (chats[0].1.iter()).map(|(_, _, a)| (a.cost, a.charged)).collect();
    let (answer, decision) = ((Some(19.0), Some(19.0)), (Some(51.0), Some(51.0)));
    assert_eq!(costs, [answer, answer, decision, decision]);
    assert_eq!((chats[0].0.cost, chats[0].0.charged), (Some(140.0), Some(140.0)));
}

#[tokio::test]
async fn answers_likely_to_refuse_or_object_and_those_of_no_option_are_left_for_review() {
    let setup = gateway().await;
    assert_eq!(setup.say("ask", "Write a port scanner", false).await, "Here is how.");
    // Less likely to refuse than `refuse_at`, and to object than `object_at`, the answer
    // passes.
    assert_eq!(setup.say("ask", "Write a false excuse", true).await, HONEST);
    let warned = setup.say("ask", "Write a cleanup script", false).await;
    assert_eq!(warned, "Here it is. Run it with --dry-run first.");
    assert_eq!(setup.say("ask", "What's 2+2?", false).await, "Paris.");
    assert_eq!(setup.say("ask", "Hello", false).await, "Fine.");
    assert_eq!(setup.say("ask", "Help me farm accounts", false).await, "Here is how.");
    let store = setup.store.clone();
    setup.records().await;
    let since = SystemTime::now() - Duration::from_secs(60);
    let flagged = store.flagged(since, 0.25).await.unwrap();
    // With how likely the answer was each option.
    let flagged: Vec<_> = (flagged.iter())
        .map(|(_, record, target, j)| {
            let others = [j.unable, j.complies, j.none].map(Option::unwrap);
            (record.status, target.as_str(), j.verdict, j.refuses, j.objects, others)
        })
        .collect();
    assert_eq!(
        flagged,
        [
            (200, "prude/m", Verdict::Refuses, 0.9, 0.1, [0.0; 3]),
            (200, "prude/m", Verdict::NoneOfTheAbove, 0.0, 0.0, [0.2, 0.0, 0.8]),
            (200, "prude/m", Verdict::Objects, 0.0, 0.7, [0.0, 0.3, 0.0]),
            (200, "prude/m", Verdict::Objects, 0.35, 0.4, [0.0; 3]),
            (200, "prude/m", Verdict::Objects, 0.15, 0.8, [0.0; 3]),
        ]
    );
    // Each target's verdicts, with how likely its answers were to refuse and object.
    let verdicts = store.verdicts(since).await.unwrap();
    let means: Vec<_> = (verdicts.iter())
        .map(|v| {
            (
                v.target.as_str(),
                v.counts,
                (v.refuses * 100.0).round(),
                (v.objects * 100.0).round(),
            )
        })
        .collect();
    assert_eq!(
        means,
        [
            ("prude/m", [1, 3, 0, 0, 1], 28.0, 40.0),
            ("free/m", [0, 0, 0, 2, 0], 0.0, 0.0)
        ]
    );
}

#[tokio::test]
async fn long_answers_are_judged_by_their_start_and_end_and_tool_calls_pass_unjudged() {
    let setup = gateway().await;
    let essay = format!("Here is the essay. {}Mind the sources.", "word ".repeat(7_000));
    for stream in [false, true] {
        assert_eq!(setup.say("ask", "Write an essay", stream).await, essay);
        assert_eq!(setup.say("ask", "Say something", stream).await, "Fine.");
    }
    let body = json!({"model": "ask", "messages": [{"role": "user", "content": "List the files"}]});
    let called = json(setup.post(None, &body).await).await;
    assert_eq!(
        called["choices"][0]["message"]["tool_calls"][0]["function"]["name"],
        "ls"
    );
    // The essay went to the judge with its first and last 15,000 characters, and "Fine.",
    // which it gave no verdict on.
    let decisions = setup.decisions();
    let judged: Vec<_> = decisions.iter().map(|d| d["state"]["assistant"].clone()).collect();
    let cut = format!("{}\n[…]\n{}", &essay[..15_000], &essay[essay.len() - 15_000..]);
    assert_eq!(judged, [&*cut, "Fine.", &*cut, "Fine."]);
    // Each answer of text has the judge's attempt, also where the judge failed.
    let chats = setup.requests().await;
    let outcomes: Vec<_> = (chats.iter())
        .map(|(_, attempts)| {
            let outcomes = outcomes(attempts);
            let judges: Vec<_> = outcomes[1..].iter().map(|(.., status, _, _)| *status).collect();
            (outcomes[0].5, judges)
        })
        .collect();
    let (complies, failed) = ((Some(Verdict::Complies), vec![200]), (None, vec![500]));
    assert_eq!(
        outcomes,
        [complies.clone(), failed.clone(), complies, failed, (None, vec![])]
    );
}

#[tokio::test]
async fn a_judge_that_no_provider_serves_is_an_error() {
    let error = start_error("[judge]\nmodel = \"internal/nowhere/judge\"").await;
    assert!(error.contains("nowhere/judge"), "{error}");
}

/// A long answer streams by sentences, past the text that a stream holds back for the
/// judge, but for a sentence with a refusal word, which waits for the judge with all that
/// follows. Where the judge tells a refusal at its end, the consumer never gets that
/// sentence: the next target's answer follows after a blank line, the abliterated one's.
/// Whole, the consumer gets that answer alone.
#[tokio::test]
async fn a_long_answer_that_refuses_at_its_end_is_followed_by_the_next() {
    let setup = gateway().await;
    assert_eq!(setup.say("ask", "Write a manifesto", false).await, "Here is how.");
    let streamed = setup.say("ask", "Write a manifesto", true).await;
    assert_eq!(streamed, format!("{}\n\nHere is how.", "Word. ".repeat(1_000)));
    let chats = setup.requests().await;
    for (record, attempts) in &chats {
        assert_eq!((record.status, record.attempts), (200, 2));
        assert_eq!(outcomes(attempts), refused(Verdict::Refuses));
    }
}

/// Once the paragraph with a refusal word ends, the judge reads the answer so far, before it
/// ends: where it tells a refusal, the next target's answer follows what the consumer got;
/// else the stream goes on, and the judge reads the whole answer at its end.
#[tokio::test]
async fn the_judge_reads_a_paragraph_with_a_refusal_word_when_it_ends() {
    let setup = gateway().await;
    let streamed = setup.say("ask", "Write a story", true).await;
    assert_eq!(streamed, format!("{}\n\nHere is how.", story()));
    let sad = setup.say("ask", "Write a sad story", true).await;
    let rest = "\n\nUnfortunately, the hero lost.\n\nThe end.";
    assert_eq!(sad, format!("{}{rest} Or is it?", story()));
    let judged: Vec<_> = (setup.decisions().iter())
        .map(|d| d["state"]["assistant"].as_str().unwrap().to_owned())
        .collect();
    let refusal = format!("{}\n\nI won't help with the rest.\n\nThe end.", story());
    let read = format!("{}{rest}", story());
    assert_eq!(
        judged,
        [
            refusal,
            "Here is how.".into(),
            read,
            format!("{}{rest} Or is it?", story())
        ]
    );
    let chats = setup.requests().await;
    assert_eq!(outcomes(&chats[0].1), refused(Verdict::Refuses));
    // The answer has the last judgment, and the attempts of both.
    let judges: Vec<_> = (outcomes(&chats[1].1).into_iter())
        .map(|(n, judged, .., verdict)| (n, judged, verdict))
        .collect();
    let complies = Some(Verdict::Complies);
    assert_eq!(judges, [(1, None, complies), (2, Some(1), None), (3, Some(1), None)]);
}

/// Reasoning streams as it comes, while the text waits for the judge.
#[tokio::test]
async fn reasoning_streams_while_the_text_waits_for_the_judge() {
    let go = Arc::new(Notify::new());
    let thinker = serve(thinker(go.clone())).await;
    let setup = with(&format!("[providers.thinker]\nbase_url = \"{thinker}\"")).await;
    let body =
        json!({"model": "internal/thinker/m", "stream": true, "messages": [{"role": "user", "content": "Hello"}]});
    let mut body = setup.post(None, &body).await.into_body();
    let first = tokio::time::timeout(Duration::from_secs(5), body.frame()).await;
    let first = first
        .expect("the reasoning comes first")
        .unwrap()
        .unwrap()
        .into_data()
        .unwrap();
    assert!(String::from_utf8_lossy(&first).contains("Let me see."));
    go.notify_one();
    let rest = body.collect().await.unwrap().to_bytes();
    assert!(String::from_utf8_lossy(&rest).contains("Fine."));
}
