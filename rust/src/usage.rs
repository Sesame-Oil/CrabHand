use crate::provider::ApiError;
use serde_json::Value;

const MIN_POLL_S: f64 = 60.0;
const MAX_USAGE_WAIT_S: f64 = 5.0 * 3600.0 + 5.0 * 60.0;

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
