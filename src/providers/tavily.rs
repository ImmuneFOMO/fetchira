use serde_json::{json, Value};

use super::{check, fmt_hits, s, Capability, Hit, Input, LiveBalance, Outcome};
use crate::error::{Error, Result};

pub async fn call(
    base: &str,
    key: &str,
    client: &reqwest::Client,
    cap: Capability,
    input: &Input,
) -> Result<Outcome> {
    match cap {
        Capability::Search => search(base, key, client, input, "basic").await,
        Capability::DeepResearch => research(base, key, client, input).await,
        Capability::Read => extract(base, key, client, input).await,
        _ => Err(Error::Unsupported("tavily")),
    }
}

async fn search(
    base: &str,
    key: &str,
    client: &reqwest::Client,
    input: &Input,
    depth: &str,
) -> Result<Outcome> {
    let resp = crate::httptrace::send_traced(
        client
            .post(format!("{base}/search"))
            .bearer_auth(key)
            .json(&body(input, depth, false)?),
    )
    .await?;
    let v: Value = check("tavily", resp)
        .await
        .map_err(plan_limit)?
        .json()
        .await?;
    let hits = v["results"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|o| Hit {
                    title: s(o, "title"),
                    url: s(o, "url"),
                    snippet: s(o, "content"),
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    Ok(Outcome::new(fmt_hits(&hits), 1))
}

async fn research(
    base: &str,
    key: &str,
    client: &reqwest::Client,
    input: &Input,
) -> Result<Outcome> {
    let resp = crate::httptrace::send_traced(
        client
            .post(format!("{base}/search"))
            .bearer_auth(key)
            .json(&body(input, "advanced", true)?),
    )
    .await?;
    let v: Value = check("tavily", resp)
        .await
        .map_err(plan_limit)?
        .json()
        .await?;
    let answer = v["answer"].as_str().unwrap_or_default().to_string();
    Ok(Outcome::new(answer, 2))
}

// Tavily reports a spent plan (432) or pay-as-you-go cap (433) instead of a 402.
fn plan_limit(e: Error) -> Error {
    match e {
        Error::Provider {
            status: 432 | 433,
            body,
            ..
        } => Error::QuotaExceeded(format!("tavily: {body}")),
        e => e,
    }
}

// Tavily has no academic topic, so that hint rides in the query.
fn body(input: &Input, depth: &str, include_answer: bool) -> Result<Value> {
    let mut b = serde_json::Map::new();
    let mut q = input.need_query()?.to_string();
    if input.topic.as_deref() == Some("news") {
        b.insert("topic".into(), json!("news"));
    } else {
        q.push_str(super::niche::topic_hint(input));
    }
    b.insert("query".into(), json!(q));
    b.insert("max_results".into(), json!(input.results()));
    b.insert("search_depth".into(), json!(depth));
    if include_answer {
        b.insert("include_answer".into(), json!(true));
    }
    if let Some(date) = input
        .recency
        .as_deref()
        .and_then(super::niche::recency_date)
    {
        b.insert("start_date".into(), json!(date));
    }
    if let Some(domains) = &input.domains {
        let (inc, exc) = super::niche::split_domains(domains);
        if !inc.is_empty() {
            b.insert("include_domains".into(), json!(inc));
        }
        if !exc.is_empty() {
            b.insert("exclude_domains".into(), json!(exc));
        }
    }
    Ok(Value::Object(b))
}

async fn extract(
    base: &str,
    key: &str,
    client: &reqwest::Client,
    input: &Input,
) -> Result<Outcome> {
    let resp = crate::httptrace::send_traced(
        client
            .post(format!("{base}/extract"))
            .bearer_auth(key)
            .json(&json!({ "urls": [input.need_url()?] })),
    )
    .await?;
    let v: Value = check("tavily", resp)
        .await
        .map_err(plan_limit)?
        .json()
        .await?;
    let text = v["results"]
        .as_array()
        .and_then(|a| a.first())
        .map(|r| s(r, "raw_content"))
        .filter(|t| !t.is_empty())
        .ok_or(Error::BadResponse("tavily"))?;
    Ok(Outcome::new(text, 1))
}

/// `GET /usage` is free and reports both account and per-key credits.
pub async fn balance(base: &str, key: &str, client: &reqwest::Client) -> Result<LiveBalance> {
    let resp = client
        .get(format!("{base}/usage"))
        .bearer_auth(key)
        .send()
        .await?;
    parse_balance(&check("tavily", resp).await?.json().await?)
}

fn parse_balance(v: &Value) -> Result<LiveBalance> {
    let a = &v["account"];
    let n = |field: &str| a[field].as_i64();
    let plan = n("plan_limit").ok_or(Error::BadResponse("tavily"))?;
    let used = n("plan_usage").ok_or(Error::BadResponse("tavily"))?;
    // Paygo credits keep serving once the plan is spent; 432 comes only after both run out.
    let paygo = n("paygo_limit").unwrap_or(0);
    let paygo_left = paygo.saturating_sub(n("paygo_usage").unwrap_or(0)).max(0);
    let k = &v["key"];
    // A per-key cap 432s while the account still has credits.
    let key_left = k["limit"]
        .as_i64()
        .map(|l| l.saturating_sub(k["usage"].as_i64().unwrap_or(0)));
    let plan_left = plan.saturating_sub(used).max(0);
    let remaining = (plan_left + paygo_left)
        .min(key_left.unwrap_or(i64::MAX))
        .max(0);
    Ok(LiveBalance {
        remaining,
        total: plan + paygo,
        usd: None,
        // Billed per use past the plan, so it is no free allowance to spend before the reset.
        paid: (remaining - plan_left).max(0),
        reset_at: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_limits_are_spent_quota() {
        let spent = |status| Error::Provider {
            provider: "tavily",
            status,
            body: "limit".into(),
        };
        assert!(matches!(plan_limit(spent(432)), Error::QuotaExceeded(_)));
        assert!(matches!(plan_limit(spent(433)), Error::QuotaExceeded(_)));
        assert!(matches!(
            plan_limit(spent(500)),
            Error::Provider { status: 500, .. }
        ));
    }

    #[test]
    fn niche_maps_native_params() {
        let input = Input {
            query: Some("crispr trials".into()),
            topic: Some("news".into()),
            recency: Some("week".into()),
            domains: Some(vec!["nature.com".into(), "-reddit.com".into()]),
            ..Default::default()
        };
        let b = body(&input, "advanced", true).unwrap();
        assert_eq!(b["topic"], "news");
        assert_eq!(
            b["start_date"].as_str(),
            super::super::niche::recency_date("week").as_deref()
        );
        assert_eq!(b["include_domains"], json!(["nature.com"]));
        assert_eq!(b["exclude_domains"], json!(["reddit.com"]));
        assert_eq!(b["include_answer"], true);
    }

    #[test]
    fn recency_filters_every_topic() {
        let input = Input {
            query: Some("rust release notes".into()),
            recency: Some("2025-06-01".into()),
            ..Default::default()
        };
        assert_eq!(
            body(&input, "basic", false).unwrap()["start_date"],
            "2025-06-01"
        );
        let academic = Input {
            topic: Some("academic".into()),
            recency: Some("week".into()),
            ..input
        };
        assert!(body(&academic, "advanced", true).unwrap()["start_date"].is_string());
    }

    #[test]
    fn academic_folds_into_the_query() {
        let input = Input {
            query: Some("crispr".into()),
            topic: Some("academic".into()),
            ..Default::default()
        };
        let b = body(&input, "advanced", true).unwrap();
        assert_eq!(b["query"], "crispr (peer-reviewed OR research paper)");
        assert!(b.get("topic").is_none());
        let news = Input {
            topic: Some("news".into()),
            ..input
        };
        assert_eq!(body(&news, "basic", false).unwrap()["query"], "crispr");
    }

    #[test]
    fn plain_search_body_unchanged() {
        let input = Input {
            query: Some("hello".into()),
            ..Default::default()
        };
        let b = body(&input, "basic", false).unwrap();
        assert_eq!(b["search_depth"], "basic");
        assert!(b.get("topic").is_none());
        assert!(b.get("start_date").is_none());
        assert!(b.get("include_domains").is_none());
        assert!(b.get("include_answer").is_none());
    }

    #[test]
    fn parses_usage() {
        let b = parse_balance(&json!({
            "key": {"usage": 20},
            "account": {"current_plan": "Researcher", "plan_usage": 20, "plan_limit": 1000},
        }))
        .unwrap();
        assert_eq!(b.remaining, 980);
        assert_eq!(b.total, 1000);
        let capped = parse_balance(&json!({
            "key": {"usage": 90, "limit": 100},
            "account": {"plan_usage": 20, "plan_limit": 1000},
        }))
        .unwrap();
        assert_eq!((capped.remaining, capped.total), (10, 1000));
        let paygo = parse_balance(&json!({
            "key": {"usage": 1020},
            "account": {"plan_usage": 1000, "plan_limit": 1000, "paygo_usage": 25, "paygo_limit": 100},
        }))
        .unwrap();
        assert_eq!((paygo.remaining, paygo.total, paygo.paid), (75, 1100, 75));
        let both = parse_balance(&json!({
            "key": {"usage": 600},
            "account": {"plan_usage": 600, "plan_limit": 1000, "paygo_usage": 0, "paygo_limit": 100},
        }))
        .unwrap();
        assert_eq!((both.remaining, both.paid), (500, 100));
        assert_eq!(capped.paid, 0);
        let capped_plan = parse_balance(&json!({
            "key": {"usage": 0, "limit": 300},
            "account": {"plan_usage": 0, "plan_limit": 1000, "paygo_usage": 0, "paygo_limit": 500},
        }))
        .unwrap();
        assert_eq!((capped_plan.remaining, capped_plan.paid), (300, 0));
        assert!(parse_balance(&json!({"account": {"plan_limit": 1000}})).is_err());
    }
}
