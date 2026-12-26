use std::collections::HashMap;
use std::time::{Duration, Instant};

use reqwest::header::HeaderMap;
use tokio::sync::Mutex;

#[derive(Debug, Clone)]
struct BucketState {
    remaining: u32,
    reset_at: Instant,
}

#[derive(Debug, Default)]
pub struct RouteRateLimiter {
    route_to_bucket: Mutex<HashMap<String, String>>,
    buckets: Mutex<HashMap<String, BucketState>>,
    global_reset: Mutex<Option<Instant>>,
}

impl RouteRateLimiter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn route_key(path: &str) -> String {
        let clean = path.split('?').next().unwrap_or(path);
        let parts: Vec<&str> = clean.split('/').collect();
        let mut normalized = Vec::with_capacity(parts.len());
        for (i, part) in parts.iter().enumerate() {
            let is_major = i > 0 && matches!(parts[i - 1], "channels" | "guilds" | "webhooks");
            if !is_major && !part.is_empty() && part.chars().all(|c| c.is_ascii_digit()) {
                normalized.push(":id");
            } else {
                normalized.push(*part);
            }
        }
        normalized.join("/")
    }

    pub async fn wait_before_request(&self, route: &str) {
        let global_delay = {
            let guard = self.global_reset.lock().await;
            guard.and_then(|until| until.checked_duration_since(Instant::now()))
        };
        if let Some(delay) = global_delay {
            tokio::time::sleep(delay).await;
        }

        let bucket_delay = {
            let map = self.route_to_bucket.lock().await;
            if let Some(bucket_id) = map.get(route) {
                let buckets = self.buckets.lock().await;
                buckets.get(bucket_id).and_then(|state| {
                    if state.remaining == 0 {
                        state.reset_at.checked_duration_since(Instant::now())
                    } else {
                        None
                    }
                })
            } else {
                None
            }
        };

        if let Some(delay) = bucket_delay {
            tokio::time::sleep(delay.min(Duration::from_secs(60))).await;
        }
    }

    pub async fn record_headers(&self, route: &str, headers: &HeaderMap) {
        if let Some(is_global) = headers
            .get("x-ratelimit-global")
            .and_then(|v| v.to_str().ok())
            .filter(|v| v.eq_ignore_ascii_case("true"))
        {
            let _ = is_global;
            if let Some(retry) = parse_retry_after(headers) {
                let mut g = self.global_reset.lock().await;
                *g = Some(Instant::now() + retry);
            }
        }

        let bucket = headers
            .get("x-ratelimit-bucket")
            .and_then(|v| v.to_str().ok())
            .map(ToString::to_string)
            .unwrap_or_else(|| route.to_string());

        let remaining = headers
            .get("x-ratelimit-remaining")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u32>().ok());

        let reset_after = headers
            .get("x-ratelimit-reset-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<f64>().ok())
            .map(|secs| {
                Duration::from_secs_f64((secs + 0.15).clamp(0.0, 60.0))
            });

        if let (Some(rem), Some(delay)) = (remaining, reset_after) {
            {
                let mut map = self.route_to_bucket.lock().await;
                map.insert(route.to_string(), bucket.clone());
            }
            let mut buckets = self.buckets.lock().await;
            buckets.insert(
                bucket,
                BucketState {
                    remaining: rem,
                    reset_at: Instant::now() + delay,
                },
            );
        }
    }
}

pub fn parse_retry_after(headers: &HeaderMap) -> Option<Duration> {
    headers
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<f64>().ok())
        .map(|secs| Duration::from_secs_f64((secs + 0.5).clamp(0.5, 120.0)))
}
