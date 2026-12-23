use serde_json::{json, Value};

use super::{check, fmt_hits, iso_ms, niche, s, Capability, Hit, Input, LiveBalance, Outcome};
use crate::error::{Error, Result};

pub async fn call(
    base: &str,
    key: &str,
    client: &reqwest::Client,
    cap: Capability,
    input: &Input,
) -> Result<Outcome> {
    match cap {
        Capability::Search => search(base, key, client, input).await,
        Capability::Read => scrape(base, key, client, input).await,
        _ => Err(Error::Unsupported("firecrawl")),
    }
}

async fn search(base: &str, key: &str, client: &reqwest::Client, input: &Input) -> Result<Outcome> {
    let mut body = json!({ "query": search_query(input)?, "limit": input.results() });
    if let Some(tbs) = input.recency.as_deref().and_then(niche::recency_tbs) {
        body["tbs"] = json!(tbs);
    }
    let resp = crate::httptrace::send_traced(
        client
            .post(format!("{base}/v2/search"))
            .bearer_auth(key)
            .json(&body),
    )
    .await?;
    let v: Value = check("firecrawl", resp).await?.json().await?;
    let hits = v["data"]["web"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|o| Hit {
                    title: s(o, "title"),
                    url: s(o, "url"),
                    snippet: s(o, "description"),
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    // firecrawl bills 2 credits per 10 results (2 minimum).
    Ok(Outcome::new(
        fmt_hits(&hits),
        (input.results().div_ceil(10) * 2) as i64,
    ))
}

// firecrawl search takes no domains param, so bake site:/-site: (and a topic hint) into the query.
fn search_query(input: &Input) -> Result<String> {
    Ok(input.need_query()?.to_string() + niche::topic_hint(input) + &niche::sites(input))
}

async fn scrape(base: &str, key: &str, client: &reqwest::Client, input: &Input) -> Result<Outcome> {
    match input.mode.as_deref() {
        None => scrape_markdown(base, key, client, input).await,
        Some("extract") => extract(base, key, client, input).await,
        Some("crawl") => crawl(base, key, client, input).await,
        Some(other) => Err(Error::Provider {
            provider: "firecrawl",
            status: 400,
            body: format!("unknown mode '{other}'; valid modes: extract, crawl"),
        }),
    }
}

async fn scrape_markdown(
    base: &str,
    key: &str,
    client: &reqwest::Client,
    input: &Input,
) -> Result<Outcome> {
    let resp = crate::httptrace::send_traced(
        client
            .post(format!("{base}/v2/scrape"))
            .bearer_auth(key)
            .json(&json!({ "url": input.need_url()?, "formats": ["markdown"] })),
    )
    .await?;
    let v: Value = check("firecrawl", resp).await?.json().await?;
    // A dead host still answers 200, with the reason under `code` and `error`.
    if let Some(code) = v["code"].as_str() {
        return Err(Error::Provider {
            provider: "firecrawl",
            status: 0,
            body: format!("{code}: {}", s(&v, "error")),
        });
    }
    let text = v["data"]["markdown"]
        .as_str()
        .filter(|t| !t.is_empty())
        .ok_or(Error::BadResponse("firecrawl"))?
        .to_string();
    let cost = v["data"]["metadata"]["creditsUsed"].as_i64().unwrap_or(1);
    Ok(Outcome::new(text, cost))
}

// v2 scrape extracts synchronously; the legacy /extract only hands back an async job id.
async fn extract(
    base: &str,
    key: &str,
    client: &reqwest::Client,
    input: &Input,
) -> Result<Outcome> {
    let resp = crate::httptrace::send_traced(
        client
            .post(format!("{base}/v2/scrape"))
            .bearer_auth(key)
            .json(&extract_body(input)?),
    )
    .await?;
    let v: Value = check("firecrawl", resp).await?.json().await?;
    let data = &v["data"]["json"];
    if data.is_null() {
        return Err(Error::BadResponse("firecrawl: missing extracted JSON"));
    }
    let cost = v["data"]["metadata"]["creditsUsed"].as_i64().unwrap_or(1);
    Ok(Outcome::new(data.to_string(), cost))
}

fn extract_body(input: &Input) -> Result<Value> {
    Ok(json!({
        "url": input.need_url()?,
        "formats": [{
            "type": "json",
            "prompt": input.query.as_deref().unwrap_or("Extract the main content of the page as structured data."),
        }],
    }))
}

// crawl is async on firecrawl's side; kick it off and hand back the job id to poll.
async fn crawl(base: &str, key: &str, client: &reqwest::Client, input: &Input) -> Result<Outcome> {
    let resp = crate::httptrace::send_traced(
        client
            .post(format!("{base}/v2/crawl"))
            .bearer_auth(key)
            .json(&json!({ "url": input.need_url()? })),
    )
    .await?;
    let v: Value = check("firecrawl", resp).await?.json().await?;
    let text = match v["id"].as_str() {
        Some(id) => format!("crawl started, job id: {id}"),
        None => v.to_string(),
    };
    Ok(Outcome::new(text, 1))
}

/// `GET /v2/team/credit-usage` → monthly credit balance. Free read, reflects paid plans + top-ups.
pub async fn balance(base: &str, key: &str, client: &reqwest::Client) -> Result<LiveBalance> {
    let resp = client
        .get(format!("{base}/v2/team/credit-usage"))
        .bearer_auth(key)
        .send()
        .await?;
    parse_balance(&check("firecrawl", resp).await?.json().await?)
}

// remainingCredits includes top-ups, which carry over; planCredits is only the monthly base.
fn parse_balance(v: &Value) -> Result<LiveBalance> {
    let d = &v["data"];
    // Snake case is the retired v1 payload.
    let remaining = d["remainingCredits"]
        .as_i64()
        .or_else(|| d["remaining_credits"].as_i64())
        .ok_or(Error::BadResponse("firecrawl"))?;
    let total = d["planCredits"]
        .as_i64()
        .or_else(|| d["plan_credits"].as_i64())
        .unwrap_or(0);
    Ok(LiveBalance {
        remaining,
        total: total.max(remaining),
        usd: None,
        paid: if total > 0 {
            (remaining - total).max(0)
        } else {
            0
        },
        reset_at: d["billingPeriodEnd"].as_str().and_then(iso_ms),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn niche_maps_recency_and_domains() {
        let input = Input {
            query: Some("crispr".into()),
            recency: Some("week".into()),
            domains: Some(vec![
                "nature.com".into(),
                "science.org".into(),
                "-reddit.com".into(),
            ]),
            topic: Some("academic".into()),
            ..Default::default()
        };
        assert_eq!(
            search_query(&input).unwrap(),
            "crispr (peer-reviewed OR research paper) site:nature.com OR site:science.org -site:reddit.com"
        );
        assert_eq!(
            niche::recency_tbs(input.recency.as_deref().unwrap()).as_deref(),
            Some("qdr:w")
        );
    }

    #[test]
    fn plain_query_untouched() {
        let input = Input {
            query: Some("crispr".into()),
            ..Default::default()
        };
        assert_eq!(search_query(&input).unwrap(), "crispr");
    }

    #[test]
    fn extract_body_uses_url_and_query_prompt() {
        let input = Input {
            url: Some("https://example.com".into()),
            query: Some("list the pricing tiers".into()),
            mode: Some("extract".into()),
            ..Default::default()
        };
        let body = extract_body(&input).unwrap();
        assert_eq!(body["url"], "https://example.com");
        assert_eq!(body["formats"][0]["type"], "json");
        assert_eq!(body["formats"][0]["prompt"], "list the pricing tiers");
    }

    #[tokio::test]
    async fn extract_returns_data_and_rejects_async_or_missing_results() {
        use wiremock::{
            matchers::{method, path},
            Mock, MockServer, ResponseTemplate,
        };
        let server = MockServer::start().await;
        let client = reqwest::Client::new();
        let input = Input {
            url: Some("https://example.com".into()),
            mode: Some("extract".into()),
            ..Input::default()
        };
        for (body, expected) in [
            (
                json!({"success":true,"data":{"json":{"title":"Example"}}}),
                Some("{\"title\":\"Example\"}"),
            ),
            (json!({"success":true,"id":"pending-job"}), None),
        ] {
            server.reset().await;
            Mock::given(method("POST"))
                .and(path("/v2/scrape"))
                .respond_with(ResponseTemplate::new(200).set_body_json(body))
                .expect(1)
                .mount(&server)
                .await;
            let result = call(&server.uri(), "test-key", &client, Capability::Read, &input).await;
            match expected {
                Some(text) => assert_eq!(result.unwrap().text, text),
                None => assert!(result.is_err()),
            }
        }
    }

    #[test]
    fn parses_credit_usage() {
        let b = parse_balance(&json!({
            "success": true,
            "data": {"remainingCredits": 1357, "planCredits": 1000, "billingPeriodEnd": null},
        }))
        .unwrap();
        assert_eq!(b.remaining, 1357);
        assert_eq!(b.total, 1357);
        assert_eq!(b.paid, 357);
        assert_eq!(b.reset_at, None);
        let plan = parse_balance(&json!({"data": {"remainingCredits": 400, "planCredits": 1000}}))
            .unwrap();
        assert_eq!((plan.total, plan.paid), (1000, 0));
        let unknown = parse_balance(&json!({"data": {"remainingCredits": 400}})).unwrap();
        assert_eq!(unknown.paid, 0);
        assert!(parse_balance(&json!({"success": true, "data": {}})).is_err());
    }
}
