//! Token and cost accounting plus waits for recoverable plan limits. Keep pricing and retry timing
//! shared rather than deriving different totals or deadlines in individual front ends.

use crate::{provider::ApiError, session::Session};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{fs, path::Path, sync::LazyLock};

const MIN_POLL_S: f64 = 60.0;
const MAX_USAGE_WAIT_S: f64 = 5.0 * 3600.0 + 5.0 * 60.0;
static PRICING: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("pricing.json")).expect("bundled pricing is valid")
});

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Total {
    pub input_tokens: u64,
    pub cached_tokens: u64,
    pub cache_write_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
    pub cost_usd: f64,
    pub unpriced_calls: u64,
    pub calls: u64,
}

pub(crate) fn base_model(model: &str) -> String {
    let model = model
        .split('@')
        .next()
        .unwrap_or_default()
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .split(':')
        .next()
        .unwrap_or_default();
    let lower = model.to_ascii_lowercase();
    if PRICING.get(&lower).is_some() {
        return lower;
    }
    for family in [
        "claude-",
        "gemini-",
        "deepseek-",
        "kimi-",
        "qwen",
        "glm-",
        "minimax-",
        "grok-",
    ] {
        if let Some(index) = lower.find(family) {
            return lower[index..].to_owned();
        }
    }
    PRICING
        .as_object()
        .into_iter()
        .flat_map(|table| table.keys())
        .filter(|key| {
            lower
                .strip_suffix(key.as_str())
                .is_some_and(|prefix| prefix.ends_with('-'))
        })
        .max_by_key(|key| key.len())
        .cloned()
        .unwrap_or_else(|| model.to_owned())
}

fn tokens(raw: &Value, key: &str) -> u64 {
    raw[key].as_u64().unwrap_or_default()
}

fn cached_rate<'a>(cache: &'a Value, model: &str, base: &str) -> Option<&'a Value> {
    [model, base, &base.to_ascii_lowercase()]
        .into_iter()
        .find_map(|key| {
            cache["models"][key]
                .get("pricing")
                .filter(|price| price.is_object())
        })
}

pub(crate) fn rate_cost(rate: &Value, usage: &Total) -> f64 {
    let input = rate["input"].as_f64().unwrap_or_default();
    let regular = usage
        .input_tokens
        .saturating_sub(usage.cached_tokens)
        .saturating_sub(usage.cache_write_tokens);
    regular as f64 * input
        + usage.cached_tokens as f64 * rate["cached_input"].as_f64().unwrap_or_default()
        + usage.cache_write_tokens as f64 * rate["cache_write"].as_f64().unwrap_or(input)
        + usage.output_tokens as f64 * rate["output"].as_f64().unwrap_or_default()
}

/// Price historical tool totals at base API rates, not as one long-context request.
pub struct ReportPrices(Value);

impl ReportPrices {
    pub fn load(home: &Path) -> Self {
        Self(
            fs::read(home.join("models.json"))
                .ok()
                .and_then(|raw| serde_json::from_slice(&raw).ok())
                .unwrap_or_default(),
        )
    }

    fn standard(&self, model: &str) -> Option<&Value> {
        let base = base_model(model);
        PRICING
            .get(model)
            .or_else(|| PRICING.get(&base))
            .or_else(|| cached_rate(&self.0, model, &base))
            .filter(|rate| {
                ["input", "output", "cached_input"]
                    .iter()
                    .all(|field| rate[*field].as_f64().is_some())
            })
    }

    pub fn label(&self, model: &str) -> Option<String> {
        let rate = self.standard(model)?;
        let per_million = |key: &str| {
            let value = rate[key].as_f64().unwrap_or_default() * 1_000_000.0;
            let price = format!("{value:.6}");
            format!("${}", price.trim_end_matches('0').trim_end_matches('.'))
        };
        Some(format!(
            "in {} · cache {} · out {} /1M",
            per_million("input"),
            per_million("cached_input"),
            per_million("output")
        ))
    }

    pub fn apply(&self, model: &str, total: &mut Total) {
        if let Some(rate) = self.standard(model) {
            total.cost_usd = rate_cost(rate, total);
            total.unpriced_calls = 0;
        } else {
            total.unpriced_calls = total.calls;
        }
    }
}

pub(crate) fn price(session: &Session, input_tokens: u64) -> Option<Value> {
    let model = &session.config.model;
    let base = base_model(model);
    let price = session
        .config
        .runtime
        .pricing_per_token
        .clone()
        .or_else(|| PRICING.get(&base).cloned())
        .or_else(|| {
            let cache: Value =
                serde_json::from_slice(&fs::read(session.home().join("models.json")).ok()?).ok()?;
            cached_rate(&cache, model, &base).cloned()
        })?;
    if price["long"].is_object() && input_tokens > price["long_above"].as_u64().unwrap_or(272_000) {
        Some(price["long"].clone())
    } else {
        Some(price)
    }
}

pub(crate) fn record(session: &mut Session, raw: &Value) -> Total {
    let mut current = from_wire(raw);
    let byok = raw["is_byok"] == true;
    let actual = raw["cost_details"]["upstream_inference_cost"]
        .as_f64()
        .filter(|_| byok && session.config.runtime.pricing_per_token.is_none())
        .map(|amount| amount + raw["cost"].as_f64().unwrap_or_default());
    let cost = actual
        .or_else(|| price(session, current.input_tokens).map(|rate| rate_cost(&rate, &current)))
        .or_else(|| {
            if byok {
                None
            } else {
                raw["cost_usd"].as_f64().or_else(|| raw["cost"].as_f64())
            }
        });
    current.cost_usd = cost.unwrap_or_default();
    current.unpriced_calls = u64::from(cost.is_none());
    session.info.usage.add(&current);
    current
}

pub fn from_wire(raw: &Value) -> Total {
    let cached = tokens(raw, "cache_read_input_tokens");
    let written = tokens(raw, "cache_creation_input_tokens");
    Total {
        input_tokens: tokens(raw, "input_tokens")
            .saturating_add(cached)
            .saturating_add(written)
            .max(tokens(raw, "prompt_tokens")),
        cached_tokens: cached
            .max(tokens(&raw["input_tokens_details"], "cached_tokens"))
            .max(tokens(&raw["prompt_tokens_details"], "cached_tokens")),
        cache_write_tokens: written
            .max(tokens(&raw["input_tokens_details"], "cache_write_tokens"))
            .max(tokens(&raw["prompt_tokens_details"], "cache_write_tokens")),
        output_tokens: tokens(raw, "output_tokens").max(tokens(raw, "completion_tokens")),
        reasoning_tokens: tokens(&raw["output_tokens_details"], "reasoning_tokens").max(tokens(
            &raw["completion_tokens_details"],
            "reasoning_tokens",
        )),
        calls: 1,
        ..Total::default()
    }
}

impl Total {
    pub fn add(&mut self, value: &Self) {
        self.input_tokens = self.input_tokens.saturating_add(value.input_tokens);
        self.cached_tokens = self.cached_tokens.saturating_add(value.cached_tokens);
        self.cache_write_tokens = self
            .cache_write_tokens
            .saturating_add(value.cache_write_tokens);
        self.output_tokens = self.output_tokens.saturating_add(value.output_tokens);
        self.reasoning_tokens = self.reasoning_tokens.saturating_add(value.reasoning_tokens);
        self.cost_usd += value.cost_usd;
        self.unpriced_calls = self.unpriced_calls.saturating_add(value.unpriced_calls);
        self.calls = self.calls.saturating_add(value.calls);
    }
}

#[derive(Debug, PartialEq)]
pub struct Wait {
    pub seconds: f64,
    pub scheduled: bool,
}

fn number(value: &Value) -> Option<f64> {
    value.as_f64().or_else(|| value.as_str()?.parse().ok())
}

pub fn plan(
    error: &ApiError,
    now: f64,
    usage_waited: f64,
    total_waited: f64,
    budget: Option<f64>,
) -> Option<Wait> {
    let mut hints = Vec::new();
    hints.extend(error.retry_after);
    for data in [&error.body, &error.body["error"]] {
        hints.extend(number(&data["resets_at"]).map(|t| t - now));
        hints.extend(number(&data["resets_in_seconds"]));
        hints.extend(number(&data["retry_after_ms"]).map(|t| t / 1000.0));
    }
    let hint = hints
        .into_iter()
        .filter(|x| x.is_finite() && *x >= 0.0)
        .reduce(f64::max);
    let seconds = hint.unwrap_or(MIN_POLL_S).max(MIN_POLL_S);
    let remaining = (MAX_USAGE_WAIT_S - usage_waited)
        .min(budget.map_or(f64::INFINITY, |limit| limit - total_waited));
    (seconds <= remaining).then_some(Wait {
        seconds,
        scheduled: hint.is_some(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn byok_adds_router_fee_unless_an_explicit_rate_overrides_it() {
        let dir = tempfile::tempdir().unwrap();
        let cfg =
            crate::config::Config::new(Default::default(), Default::default(), false).unwrap();
        let mut session = Session::create(dir.path(), dir.path().into(), cfg).unwrap();
        let raw = serde_json::json!({"is_byok":true,"cost":0.25,"cost_details":{"upstream_inference_cost":1}});
        assert_eq!(record(&mut session, &raw).cost_usd, 1.25);
        session.config.runtime.pricing_per_token = Some(serde_json::json!({"input":0.1}));
        assert_eq!(record(&mut session, &raw).cost_usd, 0.0);
    }

    #[test]
    fn chooses_server_schedule_and_bounds_unknown_resets() {
        let mut e = ApiError {
            status: 429,
            retry_after: Some(100.0),
            body: json!({"error":{"resets_at":1500}}),
        };
        assert_eq!(
            plan(&e, 1000.0, 0.0, 0.0, None),
            Some(Wait {
                seconds: 500.0,
                scheduled: true
            })
        );
        assert_eq!(plan(&e, 1000.0, 0.0, 20.0, Some(510.0)), None);
        e.retry_after = None;
        e.body = json!({"error":{"resets_at":990,"retry_after_ms":"NaN"}});
        assert_eq!(
            plan(&e, 1000.0, 0.0, 0.0, None),
            Some(Wait {
                seconds: 60.0,
                scheduled: false
            })
        );
        assert_eq!(
            plan(&e, 1000.0, MAX_USAGE_WAIT_S, MAX_USAGE_WAIT_S, None),
            None
        );
        e.body = json!({"error":{"resets_in_seconds": 604800}});
        assert_eq!(plan(&e, 1000.0, 0.0, 0.0, None), None);
    }
}

#[test]
fn picker_prices_use_base_rates_per_million_and_skip_unknowns() {
    let prices = ReportPrices(Value::Null);
    assert_eq!(
        prices.label("gpt-6.2-astra").as_deref(),
        Some("in $8 · cache $0.4 · out $40 /1M")
    );
    assert!(prices.label("unknown-model").is_none());
}
