//! Usage parsing and dollar estimates for Claude API responses.

use serde_json::Value;

/// Tokens and server tool calls reported by one Claude API response.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Usage {
    pub model: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_5m: u64,
    pub cache_write_1h: u64,
    pub web_searches: u64,
}

impl Usage {
    /// Applies a `usage` object. Streaming responses report usage in
    /// `message_start` and again (cumulatively) in `message_delta`, so fields
    /// present here replace earlier values rather than add to them.
    pub fn apply(&mut self, u: &Value) {
        let n = |k: &str| u.get(k).and_then(Value::as_u64);
        if let Some(v) = n("input_tokens") {
            self.input_tokens = v;
        }
        if let Some(v) = n("output_tokens") {
            self.output_tokens = v;
        }
        if let Some(v) = n("cache_read_input_tokens") {
            self.cache_read_tokens = v;
        }
        match u.get("cache_creation") {
            Some(c) if c.is_object() => {
                self.cache_write_5m = c
                    .get("ephemeral_5m_input_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                self.cache_write_1h = c
                    .get("ephemeral_1h_input_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
            }
            _ => {
                if let Some(v) = n("cache_creation_input_tokens") {
                    self.cache_write_5m = v;
                    self.cache_write_1h = 0;
                }
            }
        }
        if let Some(v) = u
            .get("server_tool_use")
            .and_then(|s| s.get("web_search_requests"))
            .and_then(Value::as_u64)
        {
            self.web_searches = v;
        }
    }

    /// Reads one server-sent event's JSON payload.
    pub fn apply_event(&mut self, ev: &Value) {
        match ev.get("type").and_then(Value::as_str) {
            Some("message_start") => {
                if let Some(m) = ev.get("message") {
                    self.apply_message(m);
                }
            }
            Some("message_delta") => {
                if let Some(u) = ev.get("usage") {
                    self.apply(u);
                }
            }
            _ => {}
        }
    }

    /// Reads a whole (non-streaming) message.
    pub fn apply_message(&mut self, m: &Value) {
        if let Some(model) = m.get("model").and_then(Value::as_str) {
            self.model = model.to_string();
        }
        if let Some(u) = m.get("usage") {
            self.apply(u);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.input_tokens == 0
            && self.output_tokens == 0
            && self.cache_read_tokens == 0
            && self.cache_write_5m == 0
            && self.cache_write_1h == 0
    }
}

/// Dollars per million tokens: (input, output, cache read).
/// Cache writes cost 1.25x input (5 minutes) or 2x input (1 hour).
fn price(model: &str) -> (f64, f64, f64) {
    const TABLE: &[(&str, (f64, f64, f64))] = &[
        ("claude-fable-5-2", (8.0, 40.0, 0.20)),
        ("claude-mythos-5-2", (8.0, 40.0, 0.20)),
        ("claude-fable-5-1", (10.0, 50.0, 1.00)),
        ("claude-fable-5", (10.0, 50.0, 1.00)),
        ("claude-opus-5-5", (4.0, 20.0, 0.20)),
        ("claude-opus-5", (5.0, 25.0, 0.50)),
        ("claude-opus-4", (5.0, 25.0, 0.50)),
        ("claude-sonnet-5-5", (2.0, 10.0, 0.10)),
        ("claude-sonnet-5", (2.0, 10.0, 0.20)),
        ("claude-sonnet-4", (3.0, 15.0, 0.30)),
        ("claude-haiku-5-5", (0.10, 0.50, 0.01)),
        ("claude-haiku-4", (1.0, 5.0, 0.10)),
    ];
    TABLE
        .iter()
        .find(|(prefix, _)| model.starts_with(prefix))
        .map(|(_, p)| *p)
        // Unknown models are priced like the dearest one, so budgets err safe.
        .unwrap_or((10.0, 50.0, 1.00))
}

/// Dollars per web search.
const WEB_SEARCH_USD: f64 = 10.0 / 1000.0;

/// Estimated dollars for one response at standard API rates.
pub fn cost_usd(u: &Usage) -> f64 {
    let (inp, out, read) = price(&u.model);
    let m = 1_000_000.0;
    (u.input_tokens as f64 * inp
        + u.output_tokens as f64 * out
        + u.cache_read_tokens as f64 * read
        + u.cache_write_5m as f64 * inp * 1.25
        + u.cache_write_1h as f64 * inp * 2.0)
        / m
        + u.web_searches as f64 * WEB_SEARCH_USD
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn streaming_usage_replaces_not_adds() {
        let mut u = Usage::default();
        u.apply_event(&json!({"type":"message_start","message":{"model":"claude-opus-5-5",
            "usage":{"input_tokens":12,"output_tokens":1,"cache_read_input_tokens":51969,
            "cache_creation_input_tokens":291,"cache_creation":{"ephemeral_5m_input_tokens":291,"ephemeral_1h_input_tokens":0}}}}));
        u.apply_event(&json!({"type":"content_block_delta","index":0}));
        u.apply_event(&json!({"type":"message_delta","usage":{"output_tokens":91,
            "server_tool_use":{"web_search_requests":2}}}));
        assert_eq!(u.model, "claude-opus-5-5");
        assert_eq!(u.input_tokens, 12);
        assert_eq!(u.output_tokens, 91);
        assert_eq!(u.cache_read_tokens, 51969);
        assert_eq!(u.cache_write_5m, 291);
        assert_eq!(u.web_searches, 2);
        let c = cost_usd(&u);
        let want = (12.0 * 4.0 + 91.0 * 20.0 + 51969.0 * 0.2 + 291.0 * 5.0) / 1e6 + 0.02;
        assert!((c - want).abs() < 1e-9, "{c} vs {want}");
    }

    #[test]
    fn unknown_models_are_priced_high() {
        let u = Usage {
            model: "claude-something-new".into(),
            output_tokens: 1_000_000,
            ..Default::default()
        };
        assert_eq!(cost_usd(&u), 50.0);
    }
}
