//! Hugging Face Hub listing client: one page of GGUF repos at a time, following `Link: rel="next"`.
use anyhow::{Context, bail};
use serde::Deserialize;
use std::time::Duration;

/// What the listing tells us about one repo. Unknown fields (chat_template, tokens, ...) are dropped.
#[derive(Debug, Clone, Deserialize)]
pub struct ListRow {
    pub id: String,
    #[serde(rename = "lastModified")]
    pub last_modified: Option<String>,
    #[serde(rename = "createdAt")]
    pub created_at: Option<String>,
    #[serde(default, deserialize_with = "lenient_i64")]
    pub downloads: Option<i64>,
    /// cumulative since the repo was created: the day-to-day difference is real daily downloads
    #[serde(rename = "downloadsAllTime", default, deserialize_with = "lenient_i64")]
    pub downloads_all: Option<i64>,
    #[serde(default, deserialize_with = "lenient_i64")]
    pub likes: Option<i64>,
    #[serde(rename = "trendingScore", default, deserialize_with = "lenient_f64")]
    pub trending: Option<f64>,
    /// false | "auto" | "manual"
    #[serde(default)]
    pub gated: serde_json::Value,
    #[serde(default, deserialize_with = "lenient_strings")]
    pub tags: Vec<String>,
    #[serde(default, deserialize_with = "lenient_string")]
    pub pipeline_tag: Option<String>,
    #[serde(default, deserialize_with = "lenient_gguf")]
    pub gguf: Option<GgufMeta>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GgufMeta {
    #[serde(default, deserialize_with = "lenient_string")]
    pub architecture: Option<String>,
    #[serde(default, deserialize_with = "lenient_i64")]
    pub total: Option<i64>,
    #[serde(default, deserialize_with = "lenient_i64")]
    pub context_length: Option<i64>,
    #[serde(rename = "totalFileSize", default, deserialize_with = "lenient_i64")]
    pub total_file_size: Option<i64>,
}

// The listing is user-supplied metadata: a field can hold an array, a string or garbage. One odd
// repo must never stop a 210-page walk, so every field degrades to None instead of failing.
use serde::Deserializer;
use serde_json::Value as J;

fn num(v: &J) -> Option<f64> {
    match v {
        J::Number(n) => n.as_f64(),
        J::String(s) => s.trim().parse().ok(),
        J::Array(a) => a.iter().filter_map(num).reduce(f64::max), // per-layer arrays: take the max
        _ => None,
    }
}

fn lenient_i64<'de, D: Deserializer<'de>>(d: D) -> Result<Option<i64>, D::Error> {
    Ok(num(&J::deserialize(d)?).filter(|f| f.is_finite()).map(|f| f as i64))
}

fn lenient_f64<'de, D: Deserializer<'de>>(d: D) -> Result<Option<f64>, D::Error> {
    Ok(num(&J::deserialize(d)?).filter(|f| f.is_finite()))
}

fn lenient_string<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    Ok(match J::deserialize(d)? {
        J::String(s) => Some(s),
        J::Array(a) => a.into_iter().find_map(|v| v.as_str().map(str::to_string)),
        _ => None,
    })
}

fn lenient_strings<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    Ok(match J::deserialize(d)? {
        J::Array(a) => a.into_iter().filter_map(|v| v.as_str().map(str::to_string)).collect(),
        J::String(s) => vec![s],
        _ => vec![],
    })
}

fn lenient_gguf<'de, D: Deserializer<'de>>(d: D) -> Result<Option<GgufMeta>, D::Error> {
    let v = J::deserialize(d)?;
    Ok(if v.is_object() { serde_json::from_value(v).ok() } else { None })
}

impl ListRow {
    pub fn author(&self) -> &str {
        self.id.split_once('/').map(|(a, _)| a).unwrap_or("")
    }
    pub fn name(&self) -> &str {
        self.id.split_once('/').map(|(_, n)| n).unwrap_or(&self.id)
    }
    pub fn licence(&self) -> Option<String> {
        self.tags.iter().find_map(|t| t.strip_prefix("license:").map(str::to_string))
    }
    /// "" = open; "auto" / "manual" = gated
    pub fn gated(&self) -> String {
        match &self.gated {
            serde_json::Value::String(s) => s.clone(),
            serde_json::Value::Bool(true) => "true".into(),
            _ => String::new(),
        }
    }
}

pub struct Page {
    pub rows: Vec<ListRow>,
    pub next: Option<String>,
}

#[derive(Clone)]
pub struct Hub {
    http: reqwest::Client,
    base: String,
    token: Option<String>,
}

/// Listing order. `LastModified` (newest first) is what the poller walks.
#[derive(Clone, Copy)]
pub enum Order {
    LastModified,
}

const FIELDS: [&str; 8] = ["lastModified", "createdAt", "downloads", "downloadsAllTime", "likes", "trendingScore", "gated", "tags"];

impl Hub {
    pub fn new(base: &str, token: Option<String>) -> anyhow::Result<Hub> {
        let http = reqwest::Client::builder()
            .user_agent(concat!("hf-resolver/", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(120))
            .connect_timeout(Duration::from_secs(15))
            .build()?;
        Ok(Hub { http, base: base.trim_end_matches('/').to_string(), token: token.filter(|t| !t.is_empty()) })
    }

    /// First page URL. `with_gguf` adds architecture / params / context (13x bigger: the chat
    /// templates ride along), so the nightly sweep leaves it off.
    pub fn first_url(&self, order: Order, with_gguf: bool, limit: u32) -> String {
        let Order::LastModified = order;
        let mut u = format!("{}/api/models?filter=gguf&limit={limit}&sort=lastModified&direction=-1", self.base);
        for f in FIELDS.iter().copied().chain(with_gguf.then_some("gguf")).chain(Some("pipeline_tag")) {
            u.push_str("&expand[]=");
            u.push_str(f);
        }
        u
    }

    pub async fn page(&self, url: &str) -> anyhow::Result<Page> {
        let mut delay = Duration::from_secs(2);
        for attempt in 0..6 {
            let mut req = self.http.get(url);
            if let Some(t) = &self.token {
                req = req.bearer_auth(t);
            }
            match req.send().await {
                Ok(r) if r.status().is_success() => {
                    let next = r.headers().get("link").and_then(|v| v.to_str().ok()).and_then(next_link);
                    let raw: Vec<serde_json::Value> = r.json().await.context("listing body")?;
                    let total = raw.len();
                    let rows: Vec<ListRow> = raw.into_iter().filter_map(|v| serde_json::from_value(v).ok()).collect();
                    if rows.len() < total {
                        crate::log("hub_rows_skipped", serde_json::json!({"skipped": total - rows.len(), "of": total}));
                    }
                    return Ok(Page { rows, next });
                }
                Ok(r) if r.status().as_u16() == 429 || r.status().is_server_error() => {
                    let wait = r
                        .headers()
                        .get("retry-after")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|v| v.parse().ok())
                        .map(Duration::from_secs)
                        .unwrap_or(delay);
                    crate::log("hub_retry", serde_json::json!({"status": r.status().as_u16(), "attempt": attempt, "wait_s": wait.as_secs()}));
                    tokio::time::sleep(wait).await;
                }
                Ok(r) => bail!("hub answered {} for {url}", r.status()),
                Err(e) => {
                    crate::log("hub_retry", serde_json::json!({"err": e.to_string(), "attempt": attempt}));
                    tokio::time::sleep(delay).await;
                }
            }
            delay = (delay * 2).min(Duration::from_secs(120));
        }
        bail!("hub unreachable after retries: {url}")
    }
}

/// `<https://...>; rel="next"` out of a Link header (may hold several comma-separated links).
pub fn next_link(h: &str) -> Option<String> {
    h.split(',').find_map(|part| {
        let (url, params) = part.split_once(';')?;
        params.contains("rel=\"next\"").then(|| url.trim().trim_start_matches('<').trim_end_matches('>').to_string())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_header() {
        let h = r#"<https://huggingface.co/api/models?cursor=abc&limit=1000>; rel="next""#;
        assert_eq!(next_link(h).as_deref(), Some("https://huggingface.co/api/models?cursor=abc&limit=1000"));
        assert_eq!(next_link(r#"<https://x/prev>; rel="prev""#), None);
        let two = r#"<https://x/prev>; rel="prev", <https://x/next>; rel="next""#;
        assert_eq!(next_link(two).as_deref(), Some("https://x/next"));
    }

    #[test]
    fn row_parsing_drops_unknowns() {
        let j = r#"{"_id":"x","id":"DavidAU/Foo-GGUF","lastModified":"2026-10-09T19:14:30.000Z","downloads":5,
                   "likes":2,"trendingScore":1.5,"gated":"manual","tags":["gguf","license:apache-2.0"],
                   "gguf":{"architecture":"qwen35","total":9,"context_length":262144,"chat_template":"{{x}}"}}"#;
        let r: ListRow = serde_json::from_str(j).unwrap();
        assert_eq!(r.author(), "DavidAU");
        assert_eq!(r.name(), "Foo-GGUF");
        assert_eq!(r.licence().as_deref(), Some("apache-2.0"));
        assert_eq!(r.gated(), "manual");
        assert_eq!(r.gguf.unwrap().architecture.as_deref(), Some("qwen35"));
        let open: ListRow = serde_json::from_value(serde_json::json!({"id":"a/b","gated":false})).unwrap();
        assert_eq!(open.gated(), "");
    }

    #[test]
    fn odd_metadata_degrades_instead_of_failing() {
        // the real failure: an array where a number belongs (per-layer values), plus other junk
        let j = serde_json::json!({"id":"a/b","downloads":"12","likes":null,"trendingScore":[1,4.5],
            "tags":"gguf","pipeline_tag":["text-generation"],
            "gguf":{"architecture":["llama"],"total":"x","context_length":[4096,8192],"totalFileSize":1e30}});
        let r: ListRow = serde_json::from_value(j).unwrap();
        assert_eq!((r.downloads, r.likes, r.trending), (Some(12), None, Some(4.5)));
        assert_eq!(r.tags, ["gguf"]);
        assert_eq!(r.pipeline_tag.as_deref(), Some("text-generation"));
        let g = r.gguf.unwrap();
        assert_eq!((g.architecture.as_deref(), g.total, g.context_length), (Some("llama"), None, Some(8192)));
        let bad: ListRow = serde_json::from_value(serde_json::json!({"id":"a/b","gguf":"nope"})).unwrap();
        assert!(bad.gguf.is_none());
    }
}
