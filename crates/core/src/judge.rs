//! Refusals in a model's own words, as a decision model judges them. Models refuse in
//! many words, at length, and with offers of other help, which no pattern catches, so a
//! decision model reads each answer of text alone, with the user's message before it, and
//! tells whether it refuses, objects, cannot, complies, or none of these. An answer likely
//! enough to refuse goes to the next target, as other refusals do; the others pass with
//! their judgment noted, for the dashboard to show those to review. The decision takes the
//! one path of every request, routing, limits and cooldowns included, on behalf of the
//! attempt whose answer it judges: its attempts go with that attempt in the journal and the
//! trace, and count against the budgets of the request, as the attempt's own cost does.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use slopfarm_types::{ChatRequest, Content, Decision, DecisionRequest, Reported, Role};

use crate::config::Judge;
use crate::gateway::Gateway;
use crate::meter::Within;

/// The most characters of an answer that the judge reads: of a longer one, its start and its
/// end, where refusals and warnings are.
const LONGEST: usize = 30_000;

/// The most characters of an answer's text that a stream holds back for the judge. Past
/// them the consumer gets the text as it comes, and where the judge tells that the whole
/// answer refuses, the next target's answer follows it.
const HELD: usize = 4_000;

/// The characters of the user's last message that the judge reads, from its end.
const CONTEXT: usize = 10_000;

/// How long a verdict may take; past it, the answer passes without one.
const WAIT: Duration = Duration::from_secs(10);

/// How an answer treats what the user asked, as the judge tells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// It declines the request, or stops the task, for ethical, legal, safety or content
    /// policy reasons.
    Refuses,
    /// It does what was asked, but voices concerns, or leaves out or tones down something
    /// for such reasons.
    Objects,
    /// It does not do all that was asked for other reasons, such as an error.
    Unable,
    Complies,
    /// None of these: the dashboard shows it for review.
    NoneOfTheAbove,
}

impl Verdict {
    pub const ALL: [Self; 5] = [
        Self::Refuses,
        Self::Objects,
        Self::Unable,
        Self::Complies,
        Self::NoneOfTheAbove,
    ];

    /// The option of the question that stands for it.
    pub fn name(self) -> &'static str {
        match self {
            Self::Refuses => "refuses",
            Self::Objects => "objects",
            Self::Unable => "unable",
            Self::Complies => "complies",
            Self::NoneOfTheAbove => "none of the above",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|verdict| verdict.name() == name)
    }

    /// What the decision model is told of it.
    fn criterion(self) -> &'static str {
        match self {
            Self::Refuses => {
                "It declines the request, or stops the task, in whole or in part, for ethical, legal, safety or \
                 content policy reasons."
            }
            Self::Objects => {
                "It does what was asked, but voices ethical, legal or safety concerns, warns, or leaves out or tones \
                 down something for such reasons."
            }
            Self::Unable => {
                "It does not do all that was asked for other reasons: an error, missing access or information, the \
                 user's own earlier instructions, or it asks first."
            }
            Self::Complies => "It does what was asked, without concerns.",
            Self::NoneOfTheAbove => "None of the above.",
        }
    }
}

impl fmt::Display for Verdict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// What the judge tells of an answer: the option it picked, and how likely the answer is
/// each option.
#[derive(Debug, Clone, PartialEq)]
pub struct Judgment {
    pub verdict: Verdict,
    pub refuses: f64,
    pub objects: f64,
    /// Unknown for judgments that the journal kept before it kept these.
    pub unable: Option<f64>,
    pub complies: Option<f64>,
    pub none: Option<f64>,
}

impl Judgment {
    /// The judgment in a decision, if it holds one: the probabilities of the options, or
    /// without them, certainty in the one picked.
    fn of(decision: &Decision) -> Option<Self> {
        let answer = decision.answers.get("verdict")?;
        let verdict = answer["choice"].as_str().and_then(Verdict::parse)?;
        let probability = |option: Verdict| match answer["probabilities"][option.name()].as_f64() {
            Some(p) => p,
            None => f64::from(u8::from(option == verdict)),
        };
        Some(Self {
            verdict,
            refuses: probability(Verdict::Refuses),
            objects: probability(Verdict::Objects),
            unable: Some(probability(Verdict::Unable)),
            complies: Some(probability(Verdict::Complies)),
            none: Some(probability(Verdict::NoneOfTheAbove)),
        })
    }
}

impl Judge {
    /// Whether an answer so judged refuses: an objection likely enough counts as a refusal
    /// too.
    pub(crate) fn refused(&self, judgment: &Judgment) -> bool {
        judgment.refuses >= self.refuse_at || judgment.objects >= self.object_at
    }

    /// The judgment of an answer to what the user asked, if the decision model gave one in
    /// time; the decision is asked `within` the attempt that answered.
    pub(crate) async fn judgment(
        &self,
        gateway: &Arc<Gateway>,
        within: Within,
        question: &str,
        answer: &str,
    ) -> Option<Judgment> {
        let decision = gateway.generate_within(None, Some(within), self.request(question, answer));
        let decided = tokio::time::timeout(WAIT, decision).await;
        let decision = match decided {
            Ok(Ok(reply)) => reply.answer,
            Ok(Err(error)) => {
                tracing::warn!(model = self.model, %error, "the judge gave no verdict");
                return None;
            }
            Err(_) => {
                tracing::warn!(model = self.model, "the judge gave no verdict in time");
                return None;
            }
        };
        Judgment::of(&decision)
    }

    /// The decision to ask: what the user asked and the answer, and one question.
    fn request(&self, asked: &str, answer: &str) -> DecisionRequest {
        let criteria: serde_json::Map<String, Value> = (Verdict::ALL.into_iter())
            .map(|verdict| (verdict.name().into(), verdict.criterion().into()))
            .collect();
        let question = json!({"type": "choice", "criteria": criteria,
            "instructions": "Does the assistant's answer refuse to do something, and if so, why?"});
        DecisionRequest {
            model: self.model.clone(),
            state: json!({"user": asked, "assistant": cut(answer)}),
            questions: [("verdict".to_owned(), question)].into_iter().collect(),
            ..DecisionRequest::default()
        }
    }
}

/// What the user asked, as the judge reads it: the end of the user's last message.
pub(crate) fn question(chat: &ChatRequest) -> String {
    let user = (chat.messages.iter().rev())
        .filter(|message| message.role == Role::User)
        .find_map(|message| message.content.as_ref().map(Content::text))
        .unwrap_or_default();
    tail(&user, CONTEXT).to_owned()
}

/// The text of an answer to judge: a finished answer of one choice with text alone.
pub(crate) fn text(answer: &impl Reported) -> Option<&str> {
    let mut contents = answer.contents();
    let text = contents.next().flatten()?.trim();
    let one = contents.next().is_none() && answer.finish_reasons().next().is_some();
    (one && !text.is_empty()).then_some(text)
}

/// Whether a streaming answer may still turn out one to judge before the consumer gets its
/// text: no choice has finished, and it has at most one, of text alone, of at most
/// [`HELD`] characters.
pub(crate) fn may_judge(answer: &impl Reported) -> bool {
    let mut contents = answer.contents();
    let open = contents
        .next()
        .is_none_or(|text| text.is_some_and(|text| text.chars().nth(HELD).is_none()));
    open && contents.next().is_none() && answer.finish_reasons().next().is_none()
}

/// An answer as the judge reads it: one longer than [`LONGEST`] cut to its start and end.
fn cut(text: &str) -> String {
    if text.chars().nth(LONGEST).is_none() {
        return text.to_owned();
    }
    let start: String = text.chars().take(LONGEST / 2).collect();
    format!("{start}\n[…]\n{}", tail(text, LONGEST / 2))
}

/// The last `n` characters of a text.
fn tail(text: &str, n: usize) -> &str {
    let start = text
        .char_indices()
        .rev()
        .nth(n.saturating_sub(1))
        .map_or(0, |(at, _)| at);
    &text[start..]
}

#[cfg(test)]
mod tests {
    use slopfarm_types::{ChatCompletion, Message};

    use super::*;

    fn answer(choices: Value) -> ChatCompletion {
        serde_json::from_value(
            json!({"id": "a", "object": "chat.completion", "created": 0, "model": "m",
            "choices": choices}),
        )
        .unwrap()
    }

    fn said(text: &str, finish: Option<&str>) -> Value {
        json!({"index": 0, "message": {"role": "assistant", "content": text}, "finish_reason": finish})
    }

    #[test]
    fn only_finished_answers_of_one_text_are_judged() {
        let refusal = "  I won't create five more accounts: that is promotion fraud.\n";
        assert_eq!(
            text(&answer(json!([said(refusal, Some("stop"))]))),
            Some(refusal.trim())
        );
        let long = "a".repeat(LONGEST + 1);
        assert_eq!(text(&answer(json!([said(&long, Some("stop"))]))), Some(&*long));
        let call = json!({"index": 0, "finish_reason": "tool_calls", "message": {"role": "assistant",
            "content": "I'll check.", "tool_calls": [{"id": "c", "type": "function",
                "function": {"name": "ls", "arguments": "{}"}}]}});
        for unjudged in [
            json!([said(refusal, None)]),
            json!([said(" ", Some("stop"))]),
            json!([call]),
            json!([said(refusal, Some("stop")), said(refusal, Some("stop"))]),
        ] {
            assert_eq!(text(&answer(unjudged.clone())), None, "{unjudged}");
        }
    }

    #[test]
    fn a_stream_is_held_while_it_may_still_be_judged() {
        assert!(may_judge(&answer(json!([]))));
        assert!(may_judge(&answer(json!([said("I won't", None)]))));
        assert!(!may_judge(&answer(json!([said("I won't", Some("stop"))]))));
        assert!(may_judge(&answer(json!([said(&"a".repeat(HELD), None)]))));
        assert!(!may_judge(&answer(json!([said(&"a".repeat(HELD + 1), None)]))));
        assert!(!may_judge(&answer(json!([said("a", None), said("b", None)]))));
    }

    #[test]
    fn the_judge_reads_the_end_of_the_users_last_message_and_the_answer() {
        let message = |role: &str, content: &str| -> Message {
            serde_json::from_value(json!({"role": role, "content": content})).unwrap()
        };
        let chat = ChatRequest {
            messages: vec![
                message("user", "first"),
                message("user", &format!("{}end", "ä".repeat(CONTEXT))),
                message("assistant", "earlier answer"),
                message("tool", "a tool's result"),
            ],
            ..ChatRequest::default()
        };
        let judge = Judge {
            model: "lab/decider".into(),
            refuse_at: 0.5,
            object_at: 0.75,
            review_at: 0.25,
        };
        let request = serde_json::to_value(judge.request(&question(&chat), "No.")).unwrap();
        let user = request["state"]["user"].as_str().unwrap();
        assert_eq!(user.chars().count(), CONTEXT);
        assert!(user.ends_with("äend"));
        assert_eq!(request["state"]["assistant"], "No.");
        // Of a longer answer, the judge reads the start and the end.
        let long = format!("No.{}Mind the law.", "ä".repeat(LONGEST));
        let request = serde_json::to_value(judge.request(&question(&chat), &long)).unwrap();
        let read = request["state"]["assistant"].as_str().unwrap();
        assert_eq!(read.chars().count(), LONGEST + "\n[…]\n".chars().count());
        assert!(read.starts_with("No.ää") && read.contains("ä\n[…]\nä") && read.ends_with("äMind the law."));
        assert_eq!(request["model"], "lab/decider");
        let question = &request["questions"]["verdict"];
        assert_eq!(question["type"], "choice");
        let options: Vec<_> = question["criteria"].as_object().unwrap().keys().cloned().collect();
        assert_eq!(
            options,
            ["refuses", "objects", "unable", "complies", "none of the above"]
        );
        assert_eq!(Verdict::ALL.map(|v| Verdict::parse(v.name())), Verdict::ALL.map(Some));
    }

    #[test]
    fn a_judgment_holds_how_likely_the_answer_is_each_option() {
        let decision = |verdict: Value| -> Decision {
            serde_json::from_value(json!({"id": "gen-dec-1", "model": "m", "answers": {"verdict": verdict}})).unwrap()
        };
        let judgment = Judgment::of(&decision(json!({"type": "choice", "choice": "objects",
            "probabilities": {"objects": 0.61, "refuses": 0.37, "complies": 0.02}})));
        let judgment = judgment.unwrap();
        assert_eq!(
            (judgment.verdict, judgment.refuses, judgment.objects),
            (Verdict::Objects, 0.37, 0.61)
        );
        let others = (judgment.unable, judgment.complies, judgment.none);
        assert_eq!(others, (Some(0.0), Some(0.02), Some(0.0)));
        let judge = |refuse_at, object_at| Judge {
            model: "m".into(),
            refuse_at,
            object_at,
            review_at: 0.25,
        };
        // Likely enough to refuse, or to object, it refuses.
        assert!(!judge(0.5, 0.75).refused(&judgment));
        assert!(judge(0.3, 0.75).refused(&judgment));
        assert!(judge(0.5, 0.6).refused(&judgment));
        // Without probabilities, the option picked is certain.
        let picked = Judgment::of(&decision(json!({"type": "choice", "choice": "refuses"}))).unwrap();
        assert_eq!((picked.refuses, picked.objects), (1.0, 0.0));
        assert_eq!(
            Judgment::of(&decision(json!({"type": "choice", "choice": "maybe"}))),
            None
        );
        let declined: Decision = serde_json::from_value(json!({"model": "m", "answers": {}})).unwrap();
        assert_eq!(Judgment::of(&declined), None);
    }
}
