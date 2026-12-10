//! Web search, which some providers offer beside their models or instead of them, in one
//! shape for every provider. Each provider has an API of its own; see `docs/providers.md`.

use serde::Deserialize;
use serde_json::{Value, json};
use slopfarm_types::ErrorBody;

use crate::quota::BaseResp;
use crate::stream::parse;
use crate::{Dialect, Error};

/// The longest query that a search sends, in characters: Firecrawl takes 500.
const LONGEST_QUERY: usize = 400;

/// A web search.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Search {
    /// What to look for.
    pub query: String,
    /// How many pages to find at most.
    pub pages: usize,
}

/// What a search found.
#[derive(Debug, Clone, PartialEq)]
pub struct Found {
    pub pages: Vec<Page>,
    /// What the search cost in USD, where the provider reports it: Exa does.
    pub cost: Option<f64>,
}

/// A page that a search found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Page {
    pub title: String,
    pub url: String,
    /// What the page says about the query: a snippet, or passages of it.
    pub text: String,
    /// When the page was published, as the provider writes it.
    pub date: Option<String>,
}

impl Dialect {
    /// The path of the provider's search API below its base URL, if it has one.
    fn search_path(self) -> Option<&'static str> {
        match self {
            Self::Exa | Self::Tavily | Self::Firecrawl => Some("/search"),
            Self::MiniMax => Some("/coding_plan/search"),
            _ => None,
        }
    }

    /// Whether the provider searches the web with a key, which is on a `plan` or not:
    /// MiniMax only with a plan's key, though its models do not search.
    pub fn searches(self, plan: bool) -> bool {
        self.search_path().is_some() && (plan || self != Self::MiniMax)
    }

    /// The path of the search API, and a search as the provider spells it.
    pub(crate) fn spell_search(self, search: &Search) -> Option<(&'static str, Value)> {
        let path = self.search_path()?;
        let query: String = search.query.chars().take(LONGEST_QUERY).collect();
        let pages = search.pages;
        let body = match self {
            // Passages of each page cost nothing more.
            Self::Exa => json!({"query": query, "numResults": pages, "contents": {"highlights": true}}),
            Self::Tavily => json!({"query": query, "max_results": pages, "include_published_date": true}),
            Self::Firecrawl => json!({"query": query, "limit": pages}),
            // MiniMax finds about 8 pages, whatever the search asks.
            _ => json!({"q": query}),
        };
        Some((path, body))
    }

    /// What the answer to a search found: the pages it names, at most as many as the
    /// search asked for, and what it cost.
    pub(crate) fn read_found(self, body: &[u8], search: &Search) -> Result<Found, Error> {
        let mut cost = None;
        let pages: Vec<Page> = match self {
            Self::Exa => {
                let ExaAnswer { results, cost_dollars } = parse(body)?;
                cost = cost_dollars.map(|cost| cost.total);
                (results.into_iter())
                    .map(|page| Page {
                        title: page.title.unwrap_or_default(),
                        url: page.url,
                        text: page.highlights.join(" [...] "),
                        date: page.published_date,
                    })
                    .collect()
            }
            Self::Tavily => {
                let TavilyAnswer { results } = parse(body)?;
                (results.into_iter())
                    .map(|page| Page {
                        title: page.title,
                        url: page.url,
                        text: page.content,
                        date: page.published_date,
                    })
                    .collect()
            }
            Self::Firecrawl => {
                let FirecrawlAnswer { data } = parse(body)?;
                (data.web.into_iter())
                    .map(|page| Page {
                        title: page.title,
                        url: page.url,
                        text: page.description,
                        date: None,
                    })
                    .collect()
            }
            Self::MiniMax => {
                let MiniMaxAnswer { organic, base_resp } = parse(body)?;
                if base_resp.status_code != 0 {
                    let message = base_resp.status_msg;
                    return Err(Error::Reported(Box::new(ErrorBody::new("api_error", message))));
                }
                (organic.into_iter())
                    .map(|page| Page {
                        title: page.title,
                        url: page.link,
                        text: page.snippet,
                        date: Some(page.date).filter(|date| !date.is_empty()),
                    })
                    .collect()
            }
            _ => Vec::new(),
        };
        let pages = pages.into_iter().take(search.pages).collect();
        Ok(Found { pages, cost })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExaAnswer {
    results: Vec<ExaPage>,
    cost_dollars: Option<ExaCost>,
}

#[derive(Deserialize)]
struct ExaCost {
    total: f64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExaPage {
    title: Option<String>,
    url: String,
    published_date: Option<String>,
    #[serde(default)]
    highlights: Vec<String>,
}

#[derive(Deserialize)]
struct TavilyAnswer {
    results: Vec<TavilyPage>,
}

#[derive(Deserialize)]
struct TavilyPage {
    title: String,
    url: String,
    content: String,
    published_date: Option<String>,
}

#[derive(Deserialize)]
struct FirecrawlAnswer {
    data: FirecrawlPages,
}

#[derive(Deserialize)]
struct FirecrawlPages {
    #[serde(default)]
    web: Vec<FirecrawlPage>,
}

#[derive(Deserialize)]
struct FirecrawlPage {
    title: String,
    url: String,
    #[serde(default)]
    description: String,
}

#[derive(Deserialize)]
struct MiniMaxAnswer {
    #[serde(default)]
    organic: Vec<MiniMaxPage>,
    base_resp: BaseResp,
}

#[derive(Deserialize)]
struct MiniMaxPage {
    title: String,
    link: String,
    #[serde(default)]
    snippet: String,
    #[serde(default)]
    date: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn search(query: &str) -> Search {
        Search {
            query: query.into(),
            pages: 2,
        }
    }

    #[test]
    fn each_provider_spells_a_search() {
        let long = "a".repeat(600);
        let spelled = |dialect: Dialect| dialect.spell_search(&search(&long)).unwrap();
        let query: String = "a".repeat(400);
        assert_eq!(
            spelled(Dialect::Exa),
            (
                "/search",
                json!({"query": query, "numResults": 2, "contents": {"highlights": true}})
            )
        );
        assert_eq!(
            spelled(Dialect::Tavily),
            (
                "/search",
                json!({"query": query, "max_results": 2, "include_published_date": true})
            )
        );
        assert_eq!(
            spelled(Dialect::Firecrawl),
            ("/search", json!({"query": query, "limit": 2}))
        );
        assert_eq!(spelled(Dialect::MiniMax), ("/coding_plan/search", json!({"q": query})));
        assert_eq!(Dialect::OpenRouter.spell_search(&search("x")), None);
        assert!(Dialect::Tavily.searches(false) && !Dialect::OpenRouter.searches(true));
        assert!(Dialect::MiniMax.searches(true) && !Dialect::MiniMax.searches(false));
    }

    /// Answers as seen live on 2026-12-10, shortened.
    #[test]
    fn found_pages_come_in_one_shape() {
        let found = |dialect: Dialect, body: Value| dialect.read_found(body.to_string().as_bytes(), &search("q"));
        let read = |dialect, body| found(dialect, body).unwrap().pages;
        let page = |title: &str, url: &str, text: &str, date: Option<&str>| Page {
            title: title.into(),
            url: url.into(),
            text: text.into(),
            date: date.map(Into::into),
        };
        let exa = json!({"requestId": "b2", "costDollars": {"total": 0.007}, "results": [
            {"id": "u", "title": "Announcing Rust 1.100.1", "url": "https://blog.rust-lang.org/a",
             "publishedDate": "2026-11-27T00:00:00.000Z", "highlights": ["The Rust team", "has published"]},
            {"id": "v", "title": null, "url": "https://github.com/rust-lang/rust/releases"},
            {"id": "w", "title": "Third", "url": "https://x"}]});
        let pages = vec![
            page(
                "Announcing Rust 1.100.1",
                "https://blog.rust-lang.org/a",
                "The Rust team [...] has published",
                Some("2026-11-27T00:00:00.000Z"),
            ),
            page("", "https://github.com/rust-lang/rust/releases", "", None),
        ];
        assert_eq!(
            found(Dialect::Exa, exa).unwrap(),
            Found {
                pages,
                cost: Some(0.007)
            }
        );
        // Credits are no cost in USD.
        let tavily = json!({"query": "q", "answer": null, "usage": {"credits": 1}, "results": [
            {"title": "Latest Rust", "url": "https://a", "content": "1.100.0", "score": 0.84, "published_date": null}]});
        let pages = vec![page("Latest Rust", "https://a", "1.100.0", None)];
        assert_eq!(found(Dialect::Tavily, tavily).unwrap(), Found { pages, cost: None });
        let firecrawl = json!({"success": true, "creditsUsed": 2, "data": {"web": [
            {"title": "Rust Versions", "url": "https://releases.rs/", "position": 2, "description": "Stable: 1.100.1"}]}});
        assert_eq!(
            read(Dialect::Firecrawl, firecrawl),
            [page("Rust Versions", "https://releases.rs/", "Stable: 1.100.1", None)]
        );
        let minimax = json!({"base_resp": {"status_code": 0, "status_msg": "success"}, "related_searches": [], "organic": [
            {"title": "Announcing Rust 1.100.1", "link": "https://blog.rust-lang.org/b", "snippet": "A point release", "date": "Nov 27, 2026"},
            {"title": "Rust", "link": "https://www.rust-lang.org/", "snippet": "Version 1.100.1", "date": ""}]});
        assert_eq!(
            read(Dialect::MiniMax, minimax),
            [
                page(
                    "Announcing Rust 1.100.1",
                    "https://blog.rust-lang.org/b",
                    "A point release",
                    Some("Nov 27, 2026")
                ),
                page("Rust", "https://www.rust-lang.org/", "Version 1.100.1", None),
            ]
        );
        let refused = json!({"base_resp": {"status_code": 1004, "status_msg": "login fail"}});
        let error = found(Dialect::MiniMax, refused).unwrap_err();
        assert!(error.to_string().contains("login fail"), "{error}");
    }
}
