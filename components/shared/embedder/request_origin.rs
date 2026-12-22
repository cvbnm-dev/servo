/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Opt-in diagnostics for an embedder running script and networking in one process.
//! The request UUID already crosses the network boundary. Keep the scheduling
//! global here so no URL, header or page-supplied identifier is needed for the join.
//! These observations confer no permission to fetch or to use a response.

use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use servo_base::id::{PipelineId, WebViewId, WorkerId};
use uuid::Uuid;

/// A worker can share its creator's pipeline. Keep its own identity as well.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RequestOrigin {
    Window(PipelineId),
    Worker(PipelineId, WorkerId),
    Unknown,
}

// A fixed budget for the lifetime of an observed view, including completed
// requests. Never evict an entry and then assign a late reply to a new owner.
const MAX_REQUESTS_PER_VIEW: usize = 256;

#[derive(Default)]
struct Visit {
    observers: usize,
    requests: HashMap<Uuid, RequestOrigin>,
}

static VISITS: Mutex<BTreeMap<WebViewId, Visit>> = Mutex::new(BTreeMap::new());
static OBSERVING: AtomicBool = AtomicBool::new(false);

/// Hold this guard while receiving observations for a WebView. The last
/// guard for that view discards its complete request history.
#[must_use]
pub struct Observation(WebViewId);

impl Observation {
    pub fn start(id: WebViewId) -> Self {
        if let Ok(mut visits) = VISITS.lock() {
            visits.entry(id).or_default().observers += 1;
            OBSERVING.store(true, Ordering::Release);
        }
        Self(id)
    }
}

impl Drop for Observation {
    fn drop(&mut self) {
        let Ok(mut visits) = VISITS.lock() else {
            return;
        };
        if let Some(visit) = visits.get_mut(&self.0) {
            visit.observers -= 1;
            if visit.observers == 0 {
                visits.remove(&self.0);
                OBSERVING.store(!visits.is_empty(), Ordering::Release);
            }
        }
    }
}

/// With no subscribed WebViews, the normal path takes no lock.
pub fn is_observed(id: WebViewId) -> bool {
    OBSERVING.load(Ordering::Acquire) && VISITS.lock().is_ok_and(|visits| visits.contains_key(&id))
}

/// Record the scheduling global once, before sending the fetch to networking.
/// A repeated scheduling ID is ambiguous even if both calls name the same
/// pipeline. A redirect can still look up the original scheduling record.
pub fn record(id: WebViewId, request: Uuid, origin: RequestOrigin) {
    if !OBSERVING.load(Ordering::Acquire) {
        return;
    }
    let Ok(mut visits) = VISITS.lock() else {
        return;
    };
    let Some(visit) = visits.get_mut(&id) else {
        return;
    };
    if let Some(previous) = visit.requests.get_mut(&request) {
        *previous = RequestOrigin::Unknown;
    } else if visit.requests.len() < MAX_REQUESTS_PER_VIEW {
        visit.requests.insert(request, origin);
    }
}

/// Read the initiator at scheduling time. The consumer must separately
/// check whether that document is still active when handling the result.
pub fn lookup(id: WebViewId, request: Uuid) -> RequestOrigin {
    if !OBSERVING.load(Ordering::Acquire) {
        return RequestOrigin::Unknown;
    }
    VISITS
        .lock()
        .ok()
        .and_then(|visits| visits.get(&id)?.requests.get(&request).copied())
        .unwrap_or(RequestOrigin::Unknown)
}

#[cfg(test)]
mod tests {
    use servo_base::id::{
        BrowsingContextId, PipelineNamespaceId, TEST_BROWSING_CONTEXT_ID, TEST_PIPELINE_ID,
    };

    use super::RequestOrigin::{Unknown, Window, Worker};
    use super::*;

    // Independent view IDs keep parallel tests from sharing registrations.
    fn view(n: u32) -> WebViewId {
        WebViewId::mock_for_testing(BrowsingContextId {
            namespace_id: PipelineNamespaceId(n),
            ..TEST_BROWSING_CONTEXT_ID
        })
    }

    #[test]
    fn only_overlapping_guards_share_a_visit() {
        let id = view(101);
        let request = Uuid::from_u128(1);
        let origin = Window(TEST_PIPELINE_ID);
        assert!(!is_observed(id));
        record(id, request, origin);
        let first = Observation::start(id);
        assert!(is_observed(id));
        assert_eq!(lookup(id, request), Unknown);
        record(id, request, origin);
        let second = Observation::start(id);
        drop(first);
        assert!(is_observed(id));
        assert_eq!(lookup(id, request), origin);
        drop(second);
        assert!(!is_observed(id));
        let _next = Observation::start(id);
        assert_eq!(lookup(id, request), Unknown);
    }

    #[test]
    fn worker_and_window_sharing_a_pipeline_keep_distinct_owners() {
        let id = view(102);
        let other = view(103);
        let first = Observation::start(id);
        assert!(!is_observed(other));
        let _second = Observation::start(other);
        let a = Uuid::from_u128(2);
        let b = Uuid::from_u128(3);
        let window = Window(TEST_PIPELINE_ID);
        let worker = Worker(TEST_PIPELINE_ID, WorkerId(Uuid::from_u128(4)));
        record(id, a, window);
        record(id, b, worker);
        assert_eq!(lookup(other, a), Unknown);
        record(other, a, worker);
        std::thread::spawn(move || {
            assert_eq!(lookup(id, b), worker);
            assert_eq!(lookup(other, a), worker);
            assert_eq!(lookup(id, a), window);
            assert_eq!(lookup(id, a), window);
        })
        .join()
        .unwrap();
        drop(first);
        assert_eq!(lookup(id, a), Unknown);
        assert_eq!(lookup(other, a), worker);
    }

    #[test]
    fn overflow_and_reused_ids_cannot_claim_an_owner() {
        let id = view(104);
        let _guard = Observation::start(id);
        let origin = Window(TEST_PIPELINE_ID);
        for i in 1..=MAX_REQUESTS_PER_VIEW {
            record(id, Uuid::from_u128(i as u128), origin);
        }
        let last = Uuid::from_u128(MAX_REQUESTS_PER_VIEW as u128);
        let excess = Uuid::from_u128(MAX_REQUESTS_PER_VIEW as u128 + 1);
        record(id, excess, origin);
        assert_eq!(lookup(id, excess), Unknown);
        assert_eq!(lookup(id, last), origin);
        let first = Uuid::from_u128(1);
        assert_eq!(lookup(id, first), origin);
        record(id, first, Worker(TEST_PIPELINE_ID, WorkerId(excess)));
        assert_eq!(lookup(id, first), Unknown);
        record(id, first, origin);
        assert_eq!(lookup(id, first), Unknown);
    }
}
