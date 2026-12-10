//! Web search for every model. Where a provider searches the web, slopfarm searches for the
//! requests that ask, and gives the model what it found with the last user message. It
//! searches with the provider whose limits reset first, since what is left of them is lost
//! then, and with the next if that one fails. Like a model, a provider's search is left out
//! while one of its limits is used up, or while it cools down after failing; both count
//! the search as the provider's model `search`. What a search cost, where the provider
//! reports it, counts against the provider's credit of the month.

use std::collections::HashMap;
use std::fmt::Write;
use std::sync::Arc;
use std::time::SystemTime;

use slopfarm_downstream::{Error, StatusCode};
use slopfarm_types::{ChatRequest, Content, ContentPart, Extra, Message, Role, WebSearchOptions};
use slopfarm_upstream::{Found, Page, Search};

use crate::cooldown::Cooldowns;
use crate::gateway::{Provider, upstream_error};
use crate::quota::Quotas;

/// What a provider's search counts as in its limits and cooldowns: one of its models.
const SEARCH: &str = "search";

/// The most of a page's text that the model reads, in characters.
const LONGEST_TEXT: usize = 1000;

/// The providers that search the web.
#[derive(Debug)]
pub(crate) struct Searcher {
    providers: Vec<Arc<Provider>>,
    quotas: Arc<Quotas>,
    cooldowns: Arc<Cooldowns>,
}

impl Searcher {
    /// The providers that search the web, if any does.
    pub(crate) fn new(
        providers: &HashMap<String, Arc<Provider>>,
        quotas: Arc<Quotas>,
        cooldowns: Arc<Cooldowns>,
    ) -> Option<Self> {
        let mut providers: Vec<_> = (providers.values())
            .filter(|p| p.dialect.searches(p.plan))
            .cloned()
            .collect();
        providers.sort_by(|a, b| a.name.cmp(&b.name));
        (!providers.is_empty()).then_some(Self {
            providers,
            quotas,
            cooldowns,
        })
    }

    /// Searches the web for the last user message, and adds what it found to the request;
    /// the provider that searched, and what the search cost where it reports it. A request
    /// without such a message has nothing to search for.
    pub(crate) async fn answer(
        &self,
        request: &mut ChatRequest,
        options: &WebSearchOptions,
    ) -> Result<Option<(&Arc<str>, Option<f64>)>, Error> {
        let Some(query) = question(request) else {
            return Ok(None);
        };
        let pages = match options.search_context_size.as_deref() {
            Some("low") => 3,
            Some("high") => 10,
            _ => 5,
        };
        let (provider, found) = self.find(&Search { query, pages }).await?;
        let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
        add(request, results(&found.pages, &today));
        Ok(Some((provider, found.cost)))
    }

    /// The first provider that can search, and what it finds.
    async fn find(&self, search: &Search) -> Result<(&Arc<str>, Found), Error> {
        let now = SystemTime::now();
        let mut providers: Vec<_> = (self.providers.iter())
            .map(|provider| (self.quotas.resets(provider, SEARCH), provider))
            .collect();
        providers.sort_by_key(|(resets, _)| (resets.is_none(), *resets));
        // Why each provider did not search, and when those left out, or failing now, can again.
        let (mut reasons, mut again) = (Vec::new(), Vec::new());
        for (_, provider) in providers {
            let target = format!("{}/{SEARCH}", provider.name);
            let unusable = match (self.quotas.used_up(provider, SEARCH), self.cooldowns.of(&target, now)) {
                (Some(window), _) => Some((format!("its limit `{}` is used up", window.name), window.resets_at)),
                (None, Some(cooldown)) => {
                    Some((format!("it failed recently: {}", cooldown.reason), Some(cooldown.until)))
                }
                (None, None) => None,
            };
            if let Some((reason, until)) = unusable {
                reasons.push(format!("{}: {reason}", provider.name));
                again.extend(until);
                continue;
            }
            let result = provider.client.get().search(search).await.map_err(upstream_error);
            self.cooldowns
                .note(&target, result.as_ref().map(|_| ()), SystemTime::now());
            match result {
                Ok(found) => {
                    let (pages, cost) = (found.pages.len(), found.cost);
                    tracing::info!(provider = &*provider.name, pages, cost, "searched the web");
                    if let Some(usd) = cost {
                        self.quotas.spend(&provider.name, SystemTime::now(), usd);
                    }
                    return Ok((&provider.name, found));
                }
                Err(error) => {
                    if matches!(error.status.as_u16(), 402 | 429) {
                        self.quotas.outdate(&provider.name);
                    }
                    tracing::warn!(provider = &*provider.name, %error, "cannot search the web");
                    reasons.push(format!("{}: {}", provider.name, error.body.message));
                    again.extend(self.cooldowns.of(&target, now).map(|cooldown| cooldown.until));
                }
            }
        }
        let message = format!("no provider can search the web now; {}", reasons.join("; "));
        let mut error =
            Error::new(StatusCode::SERVICE_UNAVAILABLE, "server_error", message).with_code("web_search_unavailable");
        error.body.param = Some("web_search_options".into());
        error.retry_after = (again.into_iter().min()).and_then(|at| at.duration_since(SystemTime::now()).ok());
        Err(error)
    }
}

/// The text of the last user message, on one line: what a web search looks for.
fn question(request: &ChatRequest) -> Option<String> {
    let message = request.messages.iter().rev().find(|m| m.role == Role::User)?;
    let text = message.content.clone()?.into_text();
    let words: Vec<&str> = text.split_whitespace().collect();
    (!words.is_empty()).then(|| words.join(" "))
}

/// What a search found, as the model reads it.
fn results(pages: &[Page], today: &str) -> String {
    if pages.is_empty() {
        return format!("A web search for the last user message, on {today}, found nothing.");
    }
    let mut text = format!(
        "Results of a web search for the last user message, on {today}. Use those that help, and cite each \
         that you use as a markdown link named after its site, such as [example.com](https://example.com/page).\n"
    );
    for (number, page) in pages.iter().enumerate() {
        let _ = write!(text, "\n{}. {}\n{}\n", number + 1, page.title.trim(), page.url);
        if let Some(date) = &page.date {
            let _ = writeln!(text, "Published: {date}");
        }
        let page_text: String = page.text.trim().chars().take(LONGEST_TEXT).collect();
        let _ = writeln!(text, "{page_text}");
    }
    text
}

/// Adds text to the last user message where it ends the request, after a blank line, else
/// as a user message after the others: either way after what a provider may have cached of
/// the prompt.
fn add(request: &mut ChatRequest, text: String) {
    match request.messages.last_mut() {
        Some(Message {
            role: Role::User,
            content: Some(Content::Text(content)),
            ..
        }) => *content = format!("{content}\n\n{text}"),
        Some(Message {
            role: Role::User,
            content: Some(Content::Parts(parts)),
            ..
        }) => parts.push(ContentPart::Text {
            text: format!("\n\n{text}"),
            prompt_cache_breakpoint: None,
            extra: Extra::new(),
        }),
        _ => request.messages.push(Message::user(text)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(title: &str, text: &str, date: Option<&str>) -> Page {
        Page {
            title: title.into(),
            url: format!("https://{title}.example/"),
            text: text.into(),
            date: date.map(Into::into),
        }
    }

    #[test]
    fn the_model_reads_each_page_numbered_and_cut() {
        let long = "x".repeat(LONGEST_TEXT + 50);
        let text = results(
            &[page("a", " A says.\n", Some("2026-11-27")), page("b", &long, None)],
            "2026-12-10",
        );
        let (head, pages) = text.split_once("\n\n").unwrap();
        assert!(head.starts_with("Results of a web search for the last user message, on 2026-12-10."));
        let cut = "x".repeat(LONGEST_TEXT);
        assert_eq!(
            pages,
            format!("1. a\nhttps://a.example/\nPublished: 2026-11-27\nA says.\n\n2. b\nhttps://b.example/\n{cut}\n")
        );
        assert_eq!(
            results(&[], "2026-12-10"),
            "A web search for the last user message, on 2026-12-10, found nothing."
        );
    }

    #[test]
    fn the_search_looks_for_the_last_user_message() {
        let mut request: ChatRequest = serde_json::from_value(serde_json::json!({"model": "m", "messages": [
            {"role": "user", "content": "old"},
            {"role": "user", "content": [{"type": "text", "text": " What is\n"}, {"type": "text", "text": "new? "}]},
            {"role": "assistant", "content": "Let me see."}]}))
        .unwrap();
        assert_eq!(question(&request).as_deref(), Some("What is new?"));
        request.messages.pop();
        add(&mut request, "found".into());
        assert_eq!(
            request.messages[1].content.clone().unwrap().into_text(),
            " What is\nnew? \n\nfound"
        );
        request.messages.push(Message::new(Role::Tool, "none"));
        add(&mut request, "found".into());
        assert_eq!(request.messages.len(), 4);
        request.messages.clear();
        assert_eq!(question(&request), None);
    }
}
