//! What GitHub says is left of the token's rate limits, as its last answer
//! for each resource reported it.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, PoisonError},
};

use reqwest::header::HeaderMap;

/// One resource's rate limit as an answer reported it (`x-ratelimit-*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Quota {
    /// Points or requests an hour.
    pub limit: u64,
    pub remaining: u64,
    pub used: u64,
    /// When the window resets, in seconds since the Unix epoch.
    pub reset: u64,
}

/// The token's rate limits by resource (`graphql`, `core`, …), from the
/// answers that reported each. Clones share one record, so every clone of
/// a [`crate::Client`] feeds the same numbers. Answers can arrive out of
/// order, so within one window (the same `reset`) the least `remaining`
/// and most `used` reported are kept; a later window replaces an earlier
/// one, and an answer from an earlier window is ignored.
#[derive(Debug, Clone, Default)]
pub struct Budget(Arc<Mutex<HashMap<String, Quota>>>);

impl Budget {
    /// Records what `headers` report, if they name a resource and carry
    /// every number. Others are ignored.
    pub(crate) fn record(&self, headers: &HeaderMap) {
        if let Some((resource, quota)) = read(headers) {
            self.note(&resource, quota);
        }
    }

    /// Records `quota` for `resource`, as an answer reporting it would.
    pub fn note(&self, resource: &str, quota: Quota) {
        let mut quotas = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let merged = match quotas.get(resource) {
            Some(held) if held.reset > quota.reset => return,
            Some(held) if held.reset == quota.reset => Quota {
                remaining: held.remaining.min(quota.remaining),
                used: held.used.max(quota.used),
                ..quota
            },
            _ => quota,
        };
        quotas.insert(resource.to_owned(), merged);
    }

    /// `resource`'s rate limit as reported, if one has been. `None` means
    /// no limit is known, as before the first answer or from a server
    /// that sends no rate-limit headers: don't back off for it, since
    /// treating it as nothing left would stop every request.
    #[must_use]
    pub fn quota(&self, resource: &str) -> Option<Quota> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(resource)
            .copied()
    }
}

/// The resource and quota `headers` report.
fn read(headers: &HeaderMap) -> Option<(String, Quota)> {
    let text = |name: &str| headers.get(name)?.to_str().ok();
    let number = |name: &str| text(name)?.parse().ok();
    let quota = Quota {
        limit: number("x-ratelimit-limit")?,
        remaining: number("x-ratelimit-remaining")?,
        used: number("x-ratelimit-used")?,
        reset: number("x-ratelimit-reset")?,
    };
    Some((text("x-ratelimit-resource")?.to_owned(), quota))
}

#[cfg(test)]
mod tests {
    use reqwest::header::HeaderValue;

    use super::*;

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.insert(*name, HeaderValue::from_str(value).unwrap());
        }
        map
    }

    const GRAPHQL: &[(&str, &str)] = &[
        ("x-ratelimit-resource", "graphql"),
        ("x-ratelimit-limit", "5000"),
        ("x-ratelimit-remaining", "4990"),
        ("x-ratelimit-used", "10"),
        ("x-ratelimit-reset", "1800000000"),
    ];

    #[test]
    fn each_resource_keeps_its_windows_lowest_report_across_clones() {
        let budget = Budget::default();
        let clone = budget.clone();
        clone.record(&headers(GRAPHQL));
        let core = [
            ("x-ratelimit-resource", "core"),
            ("x-ratelimit-limit", "5000"),
            ("x-ratelimit-remaining", "4999"),
            ("x-ratelimit-used", "1"),
            ("x-ratelimit-reset", "1800000100"),
        ];
        budget.record(&headers(&core));
        let mut later = GRAPHQL.to_vec();
        later[2] = ("x-ratelimit-remaining", "4980");
        later[3] = ("x-ratelimit-used", "20");
        budget.record(&headers(&later));
        // An answer sent before that one, arriving after it.
        budget.record(&headers(GRAPHQL));
        let held = Quota {
            limit: 5000,
            remaining: 4980,
            used: 20,
            reset: 1_800_000_000,
        };
        assert_eq!(clone.quota("graphql"), Some(held));
        // One from the window before is ignored; the next window replaces.
        let mut earlier = GRAPHQL.to_vec();
        earlier[2] = ("x-ratelimit-remaining", "1");
        earlier[4] = ("x-ratelimit-reset", "1799996400");
        budget.record(&headers(&earlier));
        assert_eq!(clone.quota("graphql"), Some(held));
        let mut next = GRAPHQL.to_vec();
        next[2] = ("x-ratelimit-remaining", "4999");
        next[3] = ("x-ratelimit-used", "1");
        next[4] = ("x-ratelimit-reset", "1800003600");
        budget.record(&headers(&next));
        assert_eq!(
            clone.quota("graphql"),
            Some(Quota {
                limit: 5000,
                remaining: 4999,
                used: 1,
                reset: 1_800_003_600
            })
        );
        assert_eq!(clone.quota("core").map(|q| q.remaining), Some(4999));
        assert_eq!(clone.quota("search"), None);
    }

    #[test]
    fn an_answer_without_every_number_or_its_resource_is_ignored() {
        let budget = Budget::default();
        budget.record(&headers(&GRAPHQL[1..]));
        budget.record(&headers(&GRAPHQL[..4]));
        let mut garbled = GRAPHQL.to_vec();
        garbled[2] = ("x-ratelimit-remaining", "lots");
        budget.record(&headers(&garbled));
        assert_eq!(budget.quota("graphql"), None);
    }
}
