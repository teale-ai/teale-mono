//! Opt-in busy check for a backend that other clients share (`[llama]
//! busy_metrics_url`).
//!
//! A request the node passes on while a shared server (such as vLLM)
//! already has requests waiting sits in that server's queue, and the
//! gateway gives up on its first token long before it arrives. The node
//! cannot see that load through `/slots` (vLLM has none), so when the
//! operator names the server's Prometheus page, the node reads the waiting
//! gauge there just before it passes an admitted request on and answers
//! queue-full at once while the gauge is above zero, so the gateway moves
//! on to another device. A page that cannot be read in time, is not 200 or
//! lacks the gauge does not stop a request (fail open).

use std::sync::Mutex;
use std::time::{Duration, Instant};

use tracing::{info, warn};

/// vLLM's gauge of requests waiting to be scheduled.
pub const DEFAULT_WAITING_METRIC: &str = "vllm:num_requests_waiting";

/// The whole read of the page (connect, answer and body) must fit in this.
const READ_LIMIT: Duration = Duration::from_millis(500);

/// At most one WARN per this interval about a page that could not be used.
const WARN_INTERVAL: Duration = Duration::from_secs(60);

pub struct BusyCheck {
    url: String,
    metric: String,
    /// Its own client: no API key, no redirects, the 500 ms limit.
    client: reqwest::Client,
    last_warn: Mutex<Option<Instant>>,
}

impl BusyCheck {
    /// None when `metrics_url` is unset or empty: no check, no request.
    pub fn new(
        metrics_url: Option<&str>,
        waiting_metric: Option<&str>,
    ) -> anyhow::Result<Option<Self>> {
        let Some(url) = metrics_url.map(str::trim).filter(|url| !url.is_empty()) else {
            return Ok(None);
        };
        let parsed = url::Url::parse(url)
            .map_err(|e| anyhow::anyhow!("[llama] busy_metrics_url {url:?} is not a URL: {e}"))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            anyhow::bail!("[llama] busy_metrics_url {url:?} is not an http(s) URL");
        }
        let metric = waiting_metric
            .map(str::trim)
            .filter(|metric| !metric.is_empty())
            .unwrap_or(DEFAULT_WAITING_METRIC)
            .to_string();
        let client = reqwest::Client::builder()
            .timeout(READ_LIMIT)
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        info!(
            "busy check on: a request is answered queue-full while {} > 0 at {}",
            metric, url
        );
        Ok(Some(Self {
            url: url.to_string(),
            metric,
            client,
            last_warn: Mutex::new(None),
        }))
    }

    /// True when the page says the backend has requests waiting. Any
    /// failure to tell is false (fail open), with a throttled WARN.
    pub async fn backend_has_waiting(&self) -> bool {
        match tokio::time::timeout(READ_LIMIT, self.waiting()).await {
            Ok(Ok(waiting)) => waiting > 0.0,
            Ok(Err(why)) => {
                self.warn_throttled(&why);
                false
            }
            Err(_) => {
                self.warn_throttled(&format!("no answer within {}ms", READ_LIMIT.as_millis()));
                false
            }
        }
    }

    async fn waiting(&self) -> Result<f64, String> {
        let response = self
            .client
            .get(&self.url)
            .send()
            .await
            .map_err(|e| format!("read failed: {e}"))?;
        if response.status() != reqwest::StatusCode::OK {
            return Err(format!("HTTP {}", response.status()));
        }
        let page = response
            .text()
            .await
            .map_err(|e| format!("read failed: {e}"))?;
        sum_of_samples(&page, &self.metric).ok_or_else(|| format!("no {} sample", self.metric))
    }

    fn warn_throttled(&self, why: &str) {
        let mut last = self.last_warn.lock().unwrap_or_else(|p| p.into_inner());
        let now = Instant::now();
        if last.is_some_and(|at| now.duration_since(at) < WARN_INTERVAL) {
            return;
        }
        *last = Some(now);
        warn!(
            "busy check: {} at {}; requests are passed on unchecked (at most one such WARN a minute)",
            why, self.url
        );
    }
}

/// Sum of the samples of `metric` over all its label sets in a Prometheus
/// text page; None when the page has no sample of it. Comment lines are
/// skipped, label values may hold quotes, braces and commas, and a sample
/// may end in a timestamp. Only the exact name counts (vLLM also has
/// `vllm:num_requests_waiting_by_reason`).
pub fn sum_of_samples(page: &str, metric: &str) -> Option<f64> {
    let mut sum = None;
    for line in page.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some(rest) = line.strip_prefix(metric) else {
            continue;
        };
        let rest = match rest.chars().next() {
            Some('{') => match skip_label_set(rest) {
                Some(after) => after,
                None => continue,
            },
            Some(c) if c == ' ' || c == '\t' => rest,
            _ => continue,
        };
        let Some(value) = rest.split_whitespace().next() else {
            continue;
        };
        if let Some(value) = parse_value(value) {
            sum = Some(sum.unwrap_or(0.0) + value);
        }
    }
    sum
}

/// `rest` starts at `{`; the text after the matching `}`.
fn skip_label_set(rest: &str) -> Option<&str> {
    let mut in_quotes = false;
    let mut escaped = false;
    for (index, c) in rest.char_indices().skip(1) {
        match c {
            _ if escaped => escaped = false,
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            '}' if !in_quotes => return Some(&rest[index + 1..]),
            _ => {}
        }
    }
    None
}

fn parse_value(value: &str) -> Option<f64> {
    match value {
        "+Inf" => Some(f64::INFINITY),
        "-Inf" => Some(f64::NEG_INFINITY),
        "NaN" => None,
        _ => value.parse::<f64>().ok().filter(|v| v.is_finite()),
    }
}

#[cfg(test)]
mod tests {
    use super::sum_of_samples;

    const METRIC: &str = "vllm:num_requests_waiting";

    #[test]
    fn sums_every_label_set_of_the_exact_metric() {
        let page = concat!(
            "# HELP vllm:num_requests_waiting Number of requests waiting to be processed.\n",
            "# TYPE vllm:num_requests_waiting gauge\n",
            "vllm:num_requests_waiting{engine=\"0\",model_name=\"m\"} 1.0\n",
            "vllm:num_requests_waiting{engine=\"1\",model_name=\"a \\\"b\\\" } c, d\"} 2.5 1766500000000\n",
            "vllm:num_requests_waiting_by_reason{engine=\"0\",reason=\"capacity\"} 7.0\n",
            "vllm:num_requests_running{engine=\"0\",model_name=\"m\"} 4.0\n",
        );
        assert_eq!(sum_of_samples(page, METRIC), Some(3.5));
    }

    #[test]
    fn reads_a_sample_without_labels_and_crlf_line_ends() {
        let page = "# TYPE vllm:num_requests_waiting gauge\r\nvllm:num_requests_waiting 2\r\n";
        assert_eq!(sum_of_samples(page, METRIC), Some(2.0));
        assert_eq!(
            sum_of_samples("vllm:num_requests_waiting{} 0.0\n", METRIC),
            Some(0.0)
        );
    }

    #[test]
    fn a_page_without_the_metric_has_no_sum() {
        let page = concat!(
            "# HELP vllm:num_requests_waiting Number of requests waiting to be processed.\n",
            "vllm:num_requests_waiting_by_reason{reason=\"capacity\"} 3.0\n",
            "vllm:num_requests_waiting{engine=\"0\" 1.0\n",
            "vllm:num_requests_waiting{engine=\"0\"} not-a-number\n",
        );
        assert_eq!(sum_of_samples(page, METRIC), None);
        assert_eq!(sum_of_samples("", METRIC), None);
        assert_eq!(sum_of_samples("<html>404</html>", METRIC), None);
    }

    #[test]
    fn a_custom_metric_name_is_matched_exactly() {
        let page = "queue_waiting{a=\"1\"} 1\nqueue_waiting_total 9\n";
        assert_eq!(sum_of_samples(page, "queue_waiting"), Some(1.0));
    }
}
