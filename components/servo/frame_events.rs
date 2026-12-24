/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Optional observations for a single WebView. A frame can survive several
//! documents. An intercepted response need not cause activation or a load.
//! No event grants permission to use a resource or to publish a document.

use std::collections::{HashMap, HashSet, VecDeque};

use embedder_traits::request_origin::{self, Observation, RequestOrigin};
use net::embedder::{Interception, InterceptionResult};
use net_traits::request::RequestId;
use servo_base::id::{BrowsingContextId, PipelineId, WebViewId, WorkerId};
use servo_constellation::FrameChange;

macro_rules! local_id {
    ($name:ident) => {
        /// Opaque within one WebView. Values from separate visits cannot be joined.
        #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
        pub struct $name(pub u32);
    };
}

local_id!(FrameId);
local_id!(DocumentId);
local_id!(NavigationId);
local_id!(ResourceId);
local_id!(Worker);

/// A document and its containing frame. The parent of a child is a document.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Document {
    pub frame: FrameId,
    pub id: DocumentId,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Initiator {
    Window(Document),
    Worker(Worker, Document),
    /// The scheduling document is known and is no longer active. It names
    /// no document, so nothing can be granted to its successor by mistake.
    Retired,
    Unknown,
}

/// A navigation is a target. Its initiating script may live elsewhere.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Navigation {
    pub frame: FrameId,
    pub id: NavigationId,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Resource {
    pub id: ResourceId,
    pub hop: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Outcome {
    /// Status supplied by the embedder for this specific hop.
    Response(u16),
    Completed,
    Cancelled,
    /// No final network outcome is implied by passing on interception.
    PassedThrough,
    /// A superseded owner or ambiguous request cannot contribute a result.
    Discarded,
}

/// Sequence counts delivery in this WebView, not time across engine queues.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FrameEvent {
    pub sequence: u32,
    pub kind: Event,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Event {
    Attached {
        frame: FrameId,
        parent: Option<Document>,
    },
    InitialBlank(Document),
    /// A script asked the embedder to navigate an existing window. Either
    /// document can be unknown. This cannot establish approval or a load.
    NavigationIntent {
        initiator: Option<Document>,
        target: Option<Document>,
    },
    Started(Navigation),
    Cancelled(Navigation),
    Activated(Navigation, Document),
    Traversed(Document),
    Fragment(Document),
    Finished {
        document: Document,
        aborted: bool,
    },
    /// The current document was lost without a replacement, for example
    /// when its pipeline exited. The frame may still exist.
    Retired(Document),
    Detached(FrameId),
    /// The network queue ran before the matching navigation or activation.
    /// No outcome can be attributed until the owner is resolved.
    Waiting(Resource),
    Requested {
        resource: Resource,
        initiator: Initiator,
        target: Option<Navigation>,
    },
    Result(Resource, Outcome),
    /// The visit exceeded the observation bound. No further events will follow.
    Truncated,
}

#[derive(Clone, Copy)]
struct Frame {
    id: FrameId,
    parent: Option<PipelineId>,
    current: Option<PipelineId>,
    pending: Option<(PipelineId, Navigation)>,
}

#[derive(Clone, Copy)]
struct Request {
    finished: bool,
    resource: Resource,
    owner: RequestOrigin,
    target: Option<PipelineId>,
}

struct Waiting {
    pipeline: PipelineId,
    key: Interception,
    resource: Resource,
    replies: Vec<InterceptionResult>,
}

const LIMIT: u32 = 4096;

/// Owned by the WebView, including during a top-level navigation. Internal
/// pipeline, request and worker keys never cross the delegate boundary.
pub(crate) struct Observer {
    _subscription: Observation,
    view: WebViewId,
    sequence: u32,
    frames: HashMap<BrowsingContextId, Frame>,
    detached: HashSet<BrowsingContextId>,
    retired: HashSet<PipelineId>,
    documents: HashMap<PipelineId, (BrowsingContextId, Document)>,
    workers: HashMap<WorkerId, Worker>,
    requests: HashMap<RequestId, Request>,
    waiting: Vec<Waiting>,
    events: VecDeque<FrameEvent>,
    pub(crate) notifying: bool,
}

impl Observer {
    pub(crate) fn new(view: WebViewId) -> Self {
        Self {
            _subscription: Observation::start(view),
            view,
            sequence: 0,
            frames: HashMap::new(),
            detached: HashSet::new(),
            retired: HashSet::new(),
            documents: HashMap::new(),
            workers: HashMap::new(),
            requests: HashMap::new(),
            waiting: Vec::new(),
            events: VecDeque::new(),
            notifying: false,
        }
    }

    fn emit(&mut self, kind: Event) {
        if self.sequence >= LIMIT {
            return;
        }
        self.sequence += 1;
        let kind = if self.sequence == LIMIT {
            Event::Truncated
        } else {
            kind
        };
        self.events.push_back(FrameEvent {
            sequence: self.sequence,
            kind,
        });
    }

    pub(crate) fn next_event(&mut self) -> Option<FrameEvent> {
        self.events.pop_front()
    }

    #[cfg(test)]
    fn drain(&mut self) -> Vec<FrameEvent> {
        self.events.drain(..).collect()
    }

    /// A live child of an inactive parent is not an active document.
    fn current(&self, pipeline: PipelineId) -> Option<Document> {
        let mut at = pipeline;
        loop {
            let (context, _) = self.documents.get(&at)?;
            let frame = self.frames.get(context)?;
            if frame.current != Some(at) {
                return None;
            }
            let Some(parent) = frame.parent else { break };
            at = parent;
        }
        Some(self.documents.get(&pipeline)?.1)
    }

    fn attach(
        &mut self,
        context: BrowsingContextId,
        parent: Option<PipelineId>,
    ) -> Option<FrameId> {
        if self.detached.contains(&context) {
            return None;
        }
        if let Some(frame) = self.frames.get(&context) {
            return (frame.parent == parent).then_some(frame.id);
        }
        let parent_document = match parent {
            Some(id) => Some(self.current(id)?),
            None if context == self.view => None,
            None => return None,
        };
        let id = FrameId(self.sequence + 1);
        self.frames.insert(
            context,
            Frame {
                id,
                parent,
                pending: None,
                current: None,
            },
        );
        self.emit(Event::Attached {
            frame: id,
            parent: parent_document,
        });
        Some(id)
    }

    fn cancel(&mut self, context: BrowsingContextId) {
        if let Some((pipeline, nav)) = self
            .frames
            .get_mut(&context)
            .and_then(|frame| frame.pending.take())
        {
            self.emit(Event::Cancelled(nav));
            self.retired.insert(pipeline);
            self.release(pipeline, None);
        }
    }

    fn activate(
        &mut self,
        context: BrowsingContextId,
        pipeline: PipelineId,
        nav: Option<Navigation>,
    ) {
        let frame = self.frames.get_mut(&context).unwrap();
        let document = Document {
            frame: frame.id,
            id: DocumentId(self.sequence + 1),
        };
        frame.pending = None;
        frame.current = Some(pipeline);
        self.documents.insert(pipeline, (context, document));
        self.emit(match nav {
            Some(nav) => Event::Activated(nav, document),
            None => Event::InitialBlank(document),
        });
        self.release(pipeline, Some(false));
    }
    pub(crate) fn update(&mut self, change: FrameChange) {
        if self.sequence == LIMIT {
            return;
        }
        match change {
            FrameChange::NavigationIntent(creator, target) => {
                self.emit(Event::NavigationIntent {
                    initiator: creator.and_then(|id| self.current(id)),
                    target: self.current(target),
                });
            },
            FrameChange::Started(context, pipeline, parent) => {
                if self.retired.contains(&pipeline) {
                    return;
                }
                let Some(frame) = self.attach(context, parent) else {
                    return;
                };
                self.cancel(context);
                let nav = Navigation {
                    frame,
                    id: NavigationId(self.sequence + 1),
                };
                self.frames.get_mut(&context).unwrap().pending = Some((pipeline, nav));
                self.emit(Event::Started(nav));
                self.release(pipeline, Some(true));
            },
            FrameChange::InitialBlank(context, pipeline, parent) => {
                if !self.frames.contains_key(&context)
                    && self.attach(context, Some(parent)).is_some()
                {
                    self.activate(context, pipeline, None);
                }
            },
            FrameChange::Activated(context, pipeline) => {
                let Some(frame) = self.frames.get(&context) else {
                    return;
                };
                let Some((pending, nav)) = frame.pending else {
                    return;
                };
                if pending == pipeline && frame.parent.is_none_or(|p| self.current(p).is_some()) {
                    self.activate(context, pipeline, Some(nav));
                }
            },
            FrameChange::Traversed(context, pipeline) => {
                let Some(&(owner, document)) = self.documents.get(&pipeline) else {
                    return;
                };
                if owner == context
                    && self
                        .frames
                        .get(&context)
                        .is_some_and(|f| f.id == document.frame)
                {
                    self.cancel(context);
                    self.frames.get_mut(&context).unwrap().current = Some(pipeline);
                    self.emit(Event::Traversed(document));
                }
            },
            FrameChange::HistoryState(pipeline) => {
                // A same-document traversal changes history without activating
                // a new pipeline or replacing a pending navigation.
                if let Some(doc) = self.current(pipeline) {
                    self.emit(Event::Traversed(doc));
                }
            },
            FrameChange::Fragment(pipeline) => {
                if let Some(doc) = self.current(pipeline) {
                    self.emit(Event::Fragment(doc));
                }
            },
            FrameChange::Finished(pipeline, aborted) => {
                if let Some(document) = self.current(pipeline) {
                    self.emit(Event::Finished { document, aborted });
                }
            },
            FrameChange::Retired(context, pipeline) => {
                if let Some((owner, document)) = self.documents.remove(&pipeline) {
                    self.retired.insert(pipeline);
                    if owner == context
                        && self
                            .frames
                            .get(&owner)
                            .is_some_and(|f| f.current == Some(pipeline))
                    {
                        self.emit(Event::Retired(document));
                    }
                }
                self.release(pipeline, None);
                if let Some(frame) = self.frames.get_mut(&context) {
                    if frame.current == Some(pipeline) {
                        frame.current = None;
                    }
                    if frame.pending.is_some_and(|(p, _)| p == pipeline) {
                        self.cancel(context);
                    }
                }
            },
            FrameChange::Detached(context) => {
                self.cancel(context);
                if let Some(frame) = self.frames.remove(&context) {
                    self.detached.insert(context);
                    self.emit(Event::Detached(frame.id));
                }
            },
        }
        // A pending descendant can already have replies waiting for activation.
        // Cancel it as soon as its parent leaves the active document tree.
        let abandoned: Vec<_> = self
            .frames
            .iter()
            .filter_map(|(context, frame)| {
                frame.pending?;
                self.current(frame.parent?).is_none().then_some(*context)
            })
            .collect();
        for context in abandoned {
            self.cancel(context);
        }
        // A traversal can later re-activate the very same pipeline. End an
        // outstanding request at the first loss of its owner, not at reply time.
        let expired: Vec<_> = self
            .requests
            .iter()
            .filter_map(|(id, request)| (!self.live(request)).then_some(*id))
            .collect();
        for id in expired {
            if let Some(request) = self.requests.remove(&id)
                && !request.finished
            {
                self.emit(Event::Result(request.resource, Outcome::Discarded));
            }
        }
    }

    fn live(&self, request: &Request) -> bool {
        let owner = match request.owner {
            RequestOrigin::Unknown => request.target.is_some(),
            RequestOrigin::Window(p) | RequestOrigin::Worker(p, _) => self.current(p).is_some(),
        };
        owner
            && request
                .target
                .is_none_or(|p| self.pending(p).is_some() || self.current(p).is_some())
    }

    fn pending(&self, pipeline: PipelineId) -> Option<Navigation> {
        let frame = self
            .frames
            .values()
            .find(|frame| frame.pending.is_some_and(|(p, _)| p == pipeline))?;
        if let Some(parent) = frame.parent {
            self.current(parent)?;
        }
        frame.pending.map(|(_, nav)| nav)
    }

    // The network and constellation receivers are independent. Delay only
    // attribution, never interception, and never guess from a URL or a sibling.
    fn release(&mut self, pipeline: PipelineId, navigation: Option<bool>) {
        if self.waiting.is_empty() {
            return;
        }
        for entry in std::mem::take(&mut self.waiting) {
            if entry.pipeline != pipeline
                || navigation.is_some_and(|nav| nav != entry.key.navigation)
            {
                self.waiting.push(entry);
            } else if navigation.is_none() {
                self.emit(Event::Result(entry.resource, Outcome::Discarded));
            } else {
                self.bind(entry.key, entry.resource);
                for reply in entry.replies {
                    self.outcome(entry.key, reply);
                }
            }
        }
    }

    /// Returns the number the events use for this hop, so an embedder can
    /// join the load it is about to decide to the `Requested` event that
    /// names its initiator. That event can arrive after the load.
    pub(crate) fn requested(&mut self, key: Interception) -> Option<Resource> {
        if self.sequence == LIMIT {
            return None;
        }
        // A redirect can reach this queue before the first hop has been
        // attributed. Keep the chain identity through both waiting and binding.
        let id = self
            .requests
            .get(&key.id)
            .map(|r| r.resource.id)
            .or_else(|| {
                self.waiting
                    .iter()
                    .find(|r| r.key.id == key.id)
                    .map(|r| r.resource.id)
            })
            .unwrap_or(ResourceId(self.sequence + 1));
        let resource = Resource { id, hop: key.hop };
        let owner = request_origin::lookup(self.view, key.id.0);
        let waiting_for = if key.navigation {
            key.pipeline
                .filter(|p| self.pending(*p).is_none() && !self.documents.contains_key(p))
        } else {
            match owner {
                RequestOrigin::Window(p) | RequestOrigin::Worker(p, _)
                    if !self.documents.contains_key(&p) =>
                {
                    Some(p)
                },
                _ => None,
            }
        };
        if let Some(pipeline) = waiting_for.filter(|p| !self.retired.contains(p)) {
            self.emit(Event::Waiting(resource));
            self.waiting.push(Waiting {
                pipeline,
                key,
                resource,
                replies: Vec::new(),
            });
            return Some(resource);
        }
        self.bind(key, resource);
        Some(resource)
    }

    fn inactive(&self, pipeline: PipelineId) -> bool {
        self.retired.contains(&pipeline) || self.documents.contains_key(&pipeline)
    }

    fn bind(&mut self, key: Interception, resource: Resource) {
        let prior = self.requests.get(&key.id).copied();
        let owner = request_origin::lookup(self.view, key.id.0);
        let initiator = match owner {
            RequestOrigin::Window(p) => self.current(p).map(Initiator::Window),
            RequestOrigin::Worker(p, worker) => self.current(p).map(|doc| {
                let id = *self
                    .workers
                    .entry(worker)
                    .or_insert(Worker(self.sequence + 1));
                Initiator::Worker(id, doc)
            }),
            RequestOrigin::Unknown => None,
        }
        .unwrap_or(match owner {
            RequestOrigin::Window(p) | RequestOrigin::Worker(p, _) if self.inactive(p) => {
                Initiator::Retired
            },
            _ => Initiator::Unknown,
        });
        let target = key
            .pipeline
            .filter(|_| key.navigation)
            .and_then(|p| self.pending(p));
        self.emit(Event::Requested {
            resource,
            initiator,
            target,
        });
        let unowned = matches!(initiator, Initiator::Unknown | Initiator::Retired);
        let invalid = (unowned && target.is_none())
            || (key.navigation && target.is_none())
            || match prior {
                None => resource.hop != 0,
                Some(r) => {
                    !r.finished
                        || r.resource.hop.checked_add(1) != Some(resource.hop)
                        || r.owner != owner
                        || r.target != key.pipeline.filter(|_| key.navigation)
                },
            };
        if invalid {
            self.requests.remove(&key.id);
            self.emit(Event::Result(resource, Outcome::Discarded));
            return;
        }
        self.requests.insert(
            key.id,
            Request {
                finished: false,
                resource,
                owner,
                target: key.pipeline.filter(|_| target.is_some()),
            },
        );
    }

    pub(crate) fn outcome(&mut self, key: Interception, result: InterceptionResult) {
        if self.sequence == LIMIT {
            return;
        }
        if let Some(i) = self
            .waiting
            .iter()
            .position(|entry| entry.key.id == key.id && entry.key.hop == key.hop)
        {
            // A hop may have one response and one terminal observation.
            if self.waiting[i].replies.len() < 2 {
                self.waiting[i].replies.push(result);
            } else {
                let entry = self.waiting.remove(i);
                self.emit(Event::Result(entry.resource, Outcome::Discarded));
            }
            return;
        }
        let Some(&request) = self.requests.get(&key.id) else {
            return;
        };
        if request.finished || request.resource.hop != key.hop {
            return;
        }
        let live =
            self.live(&request) && request_origin::lookup(self.view, key.id.0) == request.owner;
        let outcome = if !live {
            Outcome::Discarded
        } else {
            match result {
                InterceptionResult::Response(status) => Outcome::Response(status),
                InterceptionResult::Completed => Outcome::Completed,
                InterceptionResult::Cancelled => Outcome::Cancelled,
                InterceptionResult::PassedThrough => Outcome::PassedThrough,
            }
        };
        match outcome {
            Outcome::Response(_) => {},
            Outcome::Completed | Outcome::PassedThrough => {
                // Keep the chain identity until a redirect or owner loss.
                self.requests.get_mut(&key.id).unwrap().finished = true;
            },
            Outcome::Cancelled | Outcome::Discarded => {
                self.requests.remove(&key.id);
            },
        }
        self.emit(Event::Result(request.resource, outcome));
    }
}

#[cfg(test)]
mod tests {
    use servo_base::id::{PipelineNamespaceId, TEST_BROWSING_CONTEXT_ID, TEST_PIPELINE_ID};

    use super::*;

    fn context(n: u32) -> BrowsingContextId {
        BrowsingContextId {
            namespace_id: PipelineNamespaceId(n),
            ..TEST_BROWSING_CONTEXT_ID
        }
    }

    fn pipeline(n: u32) -> PipelineId {
        PipelineId {
            namespace_id: PipelineNamespaceId(n),
            ..TEST_PIPELINE_ID
        }
    }

    fn visit(n: u32) -> Observer {
        let mut o = Observer::new(WebViewId::mock_for_testing(context(n)));
        o.update(FrameChange::Started(context(n), pipeline(n), None));
        o.update(FrameChange::Activated(context(n), pipeline(n)));
        assert_eq!(o.drain().len(), 3);
        o
    }

    fn request(o: &Observer, owner: RequestOrigin) -> Interception {
        let key = Interception {
            id: RequestId::default(),
            hop: 0,
            pipeline: None,
            navigation: false,
        };
        request_origin::record(o.view, key.id.0, owner);
        key
    }

    fn kinds(o: &mut Observer) -> Vec<Event> {
        o.drain().into_iter().map(|e| e.kind).collect()
    }

    #[test]
    fn redirects_retain_the_request_and_drop_the_earlier_hop() {
        let mut o = visit(201);
        let first = request(&o, RequestOrigin::Window(pipeline(201)));
        o.requested(first);
        o.outcome(first, InterceptionResult::Response(302));
        o.outcome(first, InterceptionResult::Completed);
        let second = Interception { hop: 1, ..first };
        o.requested(second);
        o.outcome(first, InterceptionResult::Response(403));
        o.outcome(second, InterceptionResult::Response(200));
        o.outcome(second, InterceptionResult::Completed);
        let events = kinds(&mut o);
        let [
            Event::Requested { resource: a, .. },
            Event::Result(a1, Outcome::Response(302)),
            Event::Result(a2, Outcome::Completed),
            Event::Requested { resource: b, .. },
            Event::Result(b1, Outcome::Response(200)),
            Event::Result(b2, Outcome::Completed),
        ] = events.as_slice()
        else {
            panic!("{events:?}")
        };
        assert_eq!((a, a), (a1, a2));
        assert_eq!((b, b), (b1, b2));
        assert_eq!(a.id, b.id);
        assert_eq!((a.hop, b.hop), (0, 1));
        let retry = request(&o, RequestOrigin::Window(pipeline(201)));
        o.requested(retry);
        assert!(
            matches!(kinds(&mut o).as_slice(), [Event::Requested{resource:r,..}] if r.id!=b.id && r.hop==0)
        );
    }

    #[test]
    fn a_late_result_cannot_rejoin_a_restored_document() {
        let mut o = visit(202);
        let original = o.current(pipeline(202)).unwrap();
        let key = request(&o, RequestOrigin::Window(pipeline(202)));
        o.requested(key);
        o.update(FrameChange::Started(context(202), pipeline(203), None));
        o.update(FrameChange::Activated(context(202), pipeline(203)));
        o.update(FrameChange::Traversed(context(202), pipeline(202)));
        o.outcome(key, InterceptionResult::Response(200));
        assert_eq!(o.current(pipeline(202)), Some(original));
        let events = kinds(&mut o);
        let results: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                Event::Result(_, result) => Some(*result),
                _ => None,
            })
            .collect();
        assert_eq!(results, [Outcome::Discarded]);
        assert!(events.contains(&Event::Traversed(original)));
    }

    #[test]
    fn detached_frame_cannot_be_reopened_by_late_messages() {
        let mut o = visit(204);
        o.update(FrameChange::InitialBlank(
            context(205),
            pipeline(205),
            pipeline(204),
        ));
        let doc = o.current(pipeline(205)).unwrap();
        o.update(FrameChange::Detached(context(205)));
        assert_eq!(kinds(&mut o).last(), Some(&Event::Detached(doc.frame)));
        o.update(FrameChange::Finished(pipeline(205), false));
        o.update(FrameChange::Started(
            context(205),
            pipeline(206),
            Some(pipeline(204)),
        ));
        o.update(FrameChange::Activated(context(205), pipeline(206)));
        o.update(FrameChange::InitialBlank(
            context(205),
            pipeline(207),
            pipeline(204),
        ));
        assert!(kinds(&mut o).is_empty());
    }

    #[test]
    fn siblings_supersession_and_fragment_have_distinct_lifetimes() {
        let mut o = visit(210);
        let parent = o.current(pipeline(210)).unwrap();
        for n in [211, 212] {
            o.update(FrameChange::InitialBlank(
                context(n),
                pipeline(n),
                pipeline(210),
            ));
        }
        let a = o.current(pipeline(211)).unwrap();
        let b = o.current(pipeline(212)).unwrap();
        assert_ne!(a.frame, b.frame);
        let opened = kinds(&mut o);
        assert_eq!(
            opened,
            [
                Event::Attached {
                    frame: a.frame,
                    parent: Some(parent)
                },
                Event::InitialBlank(a),
                Event::Attached {
                    frame: b.frame,
                    parent: Some(parent)
                },
                Event::InitialBlank(b),
            ]
        );
        for n in [213, 214] {
            o.update(FrameChange::Started(
                context(211),
                pipeline(n),
                Some(pipeline(210)),
            ));
        }
        let events = kinds(&mut o);
        let [
            Event::Started(first),
            Event::Cancelled(cancelled),
            Event::Started(next),
        ] = events.as_slice()
        else {
            panic!("{events:?}")
        };
        assert_eq!(first, cancelled);
        assert_ne!(first.id, next.id);
        assert_eq!(first.frame, next.frame);
        o.update(FrameChange::Activated(context(211), pipeline(213)));
        o.update(FrameChange::Activated(context(211), pipeline(214)));
        o.update(FrameChange::Finished(pipeline(211), false));
        o.update(FrameChange::Finished(pipeline(214), false));
        o.update(FrameChange::Fragment(pipeline(214)));
        let replacement = o.current(pipeline(214)).unwrap();
        assert_ne!(replacement.id, a.id);
        assert_eq!(replacement.frame, a.frame);
        assert_eq!(o.current(pipeline(212)), Some(b));
        assert_eq!(
            kinds(&mut o),
            [
                Event::Activated(*next, replacement),
                Event::Finished {
                    document: replacement,
                    aborted: false
                },
                Event::Fragment(replacement),
            ]
        );
    }

    #[test]
    fn navigation_status_is_local_to_its_target() {
        let webview = WebViewId::mock_for_testing(context(220));
        let mut o = Observer::new(webview);
        o.update(FrameChange::Started(context(220), pipeline(220), None));
        let nav = o.pending(pipeline(220)).unwrap();
        let key = Interception {
            id: RequestId::default(),
            hop: 0,
            pipeline: Some(pipeline(220)),
            navigation: true,
        };
        o.requested(key);
        o.outcome(key, InterceptionResult::Response(403));
        o.update(FrameChange::Activated(context(220), pipeline(220)));
        o.outcome(key, InterceptionResult::Completed);
        let events = kinds(&mut o);
        assert!(matches!(&events[2..],[
            Event::Requested{resource:r,initiator:Initiator::Unknown,target:Some(target)},
            Event::Result(s,Outcome::Response(403)),Event::Activated(activated,_),
            Event::Result(t,Outcome::Completed)
        ] if *target==nav && *activated==nav && r==s && r==t));
        o.update(FrameChange::InitialBlank(
            context(221),
            pipeline(221),
            pipeline(220),
        ));
        o.update(FrameChange::Started(
            context(221),
            pipeline(222),
            Some(pipeline(220)),
        ));
        let child = Interception {
            id: RequestId::default(),
            pipeline: Some(pipeline(222)),
            ..key
        };
        o.requested(child);
        o.outcome(child, InterceptionResult::Response(200));
        let events = kinds(&mut o);
        assert!(matches!(&events[2..],[
            Event::Started(start),Event::Requested{resource:r,target:Some(target),..}, Event::Result(s,Outcome::Response(200))
        ] if *target==*start && target.frame!=nav.frame && r==s));
        o.update(FrameChange::Retired(context(221), pipeline(222)));
        o.outcome(child, InterceptionResult::Completed);
        assert!(matches!(
            kinds(&mut o).as_slice(),
            [Event::Cancelled(_), Event::Result(_, Outcome::Discarded)]
        ));
    }

    #[test]
    fn lost_parent_cancels_children_and_suppresses_late_completions() {
        let mut o = visit(230);
        o.update(FrameChange::InitialBlank(
            context(231),
            pipeline(231),
            pipeline(230),
        ));
        let key = request(&o, RequestOrigin::Window(pipeline(231)));
        o.requested(key);
        o.update(FrameChange::Started(context(230), pipeline(232), None));
        o.update(FrameChange::Activated(context(230), pipeline(232)));
        assert!(matches!(
            kinds(&mut o).last(),
            Some(Event::Result(_, Outcome::Discarded))
        ));
        o.outcome(key, InterceptionResult::Response(200));
        o.update(FrameChange::Finished(pipeline(231), false));
        o.update(FrameChange::InitialBlank(
            context(233),
            pipeline(233),
            pipeline(231),
        ));
        assert!(kinds(&mut o).is_empty());
    }

    #[test]
    fn only_current_owners_can_receive_results_in_reverse_order() {
        let mut o = visit(240);
        let doc = o.current(pipeline(240)).unwrap();
        let worker = WorkerId(RequestId::default().0);
        let a = request(&o, RequestOrigin::Window(pipeline(240)));
        let b = request(&o, RequestOrigin::Worker(pipeline(240), worker));
        let c = request(&o, RequestOrigin::Unknown);
        for key in [a, b, c] {
            o.requested(key);
        }
        for key in [c, b, a] {
            o.outcome(key, InterceptionResult::Response(200));
        }
        let events = kinds(&mut o);
        assert!(matches!(events.as_slice(), [
            Event::Requested{resource:x,initiator:Initiator::Window(p),..},
            Event::Requested{resource:y,initiator:Initiator::Worker(_,q),..},
            Event::Requested{resource:z,initiator:Initiator::Unknown,..},
            Event::Result(u,Outcome::Discarded),
            Event::Result(v,Outcome::Response(200)),
            Event::Result(w,Outcome::Response(200))
        ] if x!=y && y!=z && x==w && y==v && z==u && *p==doc && *q==doc));
        request_origin::record(o.view, a.id.0, RequestOrigin::Window(pipeline(240)));
        o.outcome(a, InterceptionResult::Completed);
        o.outcome(b, InterceptionResult::Cancelled);
        assert!(matches!(
            kinds(&mut o).as_slice(),
            [
                Event::Result(_, Outcome::Discarded),
                Event::Result(_, Outcome::Cancelled)
            ]
        ));
    }

    #[test]
    fn a_load_is_numbered_like_its_events_and_a_retired_owner_is_named() {
        let mut o = visit(245);
        let key = request(&o, RequestOrigin::Window(pipeline(245)));
        let bound = o.requested(key).unwrap();
        assert!(matches!(kinds(&mut o).as_slice(),
            [Event::Requested{resource,initiator:Initiator::Window(_),..}] if *resource == bound));
        // The owner is not yet known, so the load is numbered before its event.
        let early = request(&o, RequestOrigin::Window(pipeline(246)));
        let queued = o.requested(early).unwrap();
        assert_eq!(kinds(&mut o), [Event::Waiting(queued)]);
        o.update(FrameChange::Started(context(245), pipeline(246), None));
        o.update(FrameChange::Activated(context(245), pipeline(246)));
        assert!(kinds(&mut o).iter().any(|e| matches!(e,
            Event::Requested{resource,initiator:Initiator::Window(d),..}
                if *resource == queued && Some(*d) == o.current(pipeline(246)))));
        // The first document was replaced. Its late request names nobody.
        o.update(FrameChange::Retired(context(245), pipeline(245)));
        kinds(&mut o);
        let late = request(&o, RequestOrigin::Window(pipeline(245)));
        let refused = o.requested(late).unwrap();
        assert_eq!(
            kinds(&mut o),
            [
                Event::Requested {
                    resource: refused,
                    initiator: Initiator::Retired,
                    target: None
                },
                Event::Result(refused, Outcome::Discarded),
            ]
        );
        let worker = WorkerId(RequestId::default().0);
        let orphan = request(&o, RequestOrigin::Worker(pipeline(245), worker));
        let refused = o.requested(orphan).unwrap();
        assert!(matches!(kinds(&mut o).as_slice(),
            [Event::Requested{resource,initiator:Initiator::Retired,..}, Event::Result(_, Outcome::Discarded)]
                if *resource == refused));
        let nobody = request(&o, RequestOrigin::Unknown);
        o.requested(nobody);
        assert!(matches!(
            kinds(&mut o).as_slice(),
            [
                Event::Requested {
                    initiator: Initiator::Unknown,
                    ..
                },
                Event::Result(_, Outcome::Discarded)
            ]
        ));
    }

    #[test]
    fn overflow_is_terminal_and_the_next_visit_starts_fresh() {
        let mut o = visit(250);
        for _ in 0..LIMIT {
            o.update(FrameChange::Fragment(pipeline(250)));
        }
        let events = o.drain();
        assert_eq!(events.len(), LIMIT as usize - 3);
        assert_eq!(
            events.last(),
            Some(&FrameEvent {
                sequence: LIMIT,
                kind: Event::Truncated
            })
        );
        assert_eq!(
            events.iter().filter(|e| e.kind == Event::Truncated).count(),
            1
        );
        o.update(FrameChange::InitialBlank(
            context(251),
            pipeline(251),
            pipeline(250),
        ));
        o.requested(request(&o, RequestOrigin::Window(pipeline(250))));
        assert!(o.drain().is_empty());
        assert_eq!(o.frames.len(), 1);
        assert!(o.requests.is_empty());
        drop(o);
        let next = visit(250);
        assert_eq!(next.sequence, 3);
        assert!(next.current(pipeline(251)).is_none());
    }

    #[test]
    fn network_delivery_before_activation_is_joined_only_to_its_own_pipeline() {
        let mut o = visit(260);
        let key = request(&o, RequestOrigin::Window(pipeline(262)));
        o.update(FrameChange::InitialBlank(
            context(261),
            pipeline(261),
            pipeline(260),
        ));
        o.update(FrameChange::Started(
            context(261),
            pipeline(262),
            Some(pipeline(260)),
        ));
        o.drain();
        o.requested(key);
        o.outcome(key, InterceptionResult::Response(200));
        o.outcome(key, InterceptionResult::Completed);
        assert!(!kinds(&mut o).iter().any(|e| matches!(e, Event::Result(..))));
        o.update(FrameChange::Activated(context(261), pipeline(262)));
        let doc = o.current(pipeline(262)).unwrap();
        assert!(matches!(kinds(&mut o).as_slice(),[
            Event::Activated(_,d),
            Event::Requested {resource:r,initiator:Initiator::Window(p),..},
            Event::Result(s,Outcome::Response(200)), Event::Result(t,Outcome::Completed)
        ] if *p==doc && *d==doc && r==s && r==t));
    }

    #[test]
    fn supersession_discards_a_queued_success() {
        let mut o = visit(270);
        let key = request(&o, RequestOrigin::Window(pipeline(271)));
        o.update(FrameChange::Started(context(270), pipeline(271), None));
        o.requested(key);
        o.outcome(key, InterceptionResult::Response(200));
        o.drain();
        o.update(FrameChange::Started(context(270), pipeline(272), None));
        o.update(FrameChange::Activated(context(270), pipeline(272)));
        assert!(matches!(
            kinds(&mut o).as_slice(),
            [
                Event::Cancelled(_),
                Event::Result(_, Outcome::Discarded),
                Event::Started(_),
                Event::Activated(..)
            ]
        ));
        o.outcome(key, InterceptionResult::Completed);
        assert!(kinds(&mut o).is_empty());
    }

    #[test]
    fn scripting_can_run_before_the_navigation_queue_is_drained() {
        let mut o = visit(280);
        let child = context(281);
        let parent = pipeline(280);
        o.update(FrameChange::InitialBlank(child, pipeline(281), parent));
        o.drain();
        let key = request(&o, RequestOrigin::Window(pipeline(282)));
        o.requested(key);
        o.outcome(key, InterceptionResult::Response(200));
        o.outcome(key, InterceptionResult::Completed);
        let queued = kinds(&mut o);
        let [Event::Waiting(resource)] = queued.as_slice() else {
            panic!("{queued:?}")
        };
        o.update(FrameChange::Started(child, pipeline(282), Some(parent)));
        o.update(FrameChange::Activated(child, pipeline(282)));
        assert!(matches!(kinds(&mut o).as_slice(),[
            Event::Started(a),Event::Activated(b,doc),
            Event::Requested {resource:r,initiator:Initiator::Window(owner),..},
            Event::Result(s,Outcome::Response(200)),Event::Result(t,Outcome::Completed)
        ] if a==b && owner==doc && r==resource && r==s && r==t));
        o.update(FrameChange::Retired(child, pipeline(282)));
        let late = request(&o, RequestOrigin::Window(pipeline(282)));
        o.requested(late);
        assert!(matches!(
            kinds(&mut o).last(),
            Some(Event::Result(_, Outcome::Discarded))
        ));
    }

    #[test]
    fn same_document_history_uses_only_the_active_pipeline() {
        let mut o = visit(310);
        let document = o.current(pipeline(310)).unwrap();
        o.update(FrameChange::Started(context(310), pipeline(311), None));
        let nav = o.pending(pipeline(311)).unwrap();
        o.drain();
        o.update(FrameChange::HistoryState(pipeline(311)));
        o.update(FrameChange::HistoryState(pipeline(310)));
        assert_eq!(kinds(&mut o), vec![Event::Traversed(document)]);
        assert_eq!(o.pending(pipeline(311)), Some(nav));
    }

    #[test]
    fn redirects_before_activation_keep_one_resource() {
        let mut o = visit(290);
        let first = request(&o, RequestOrigin::Window(pipeline(291)));
        let next = Interception { hop: 1, ..first };
        for (key, status) in [(first, 302), (next, 200)] {
            o.requested(key);
            o.outcome(key, InterceptionResult::Response(status));
            o.outcome(key, InterceptionResult::Completed);
        }
        o.update(FrameChange::Started(context(290), pipeline(291), None));
        o.update(FrameChange::Activated(context(290), pipeline(291)));
        let events = kinds(&mut o);
        let [
            Event::Waiting(a),
            Event::Waiting(b),
            Event::Started(_),
            Event::Activated(..),
            Event::Requested {
                resource: first, ..
            },
            Event::Result(_, Outcome::Response(302)),
            Event::Result(_, Outcome::Completed),
            Event::Requested { resource: next, .. },
            Event::Result(_, Outcome::Response(200)),
            Event::Result(_, Outcome::Completed),
        ] = events.as_slice()
        else {
            panic!("{events:?}")
        };
        assert_eq!((a, b), (first, next));
        assert_eq!(first.id, next.id);
        assert_eq!((first.hop, next.hop), (0, 1));
    }

    #[test]
    fn history_restore_cannot_revive_a_pending_child_navigation() {
        let mut o = visit(300);
        let child = context(301);
        let parent = pipeline(300);
        o.update(FrameChange::InitialBlank(child, pipeline(301), parent));
        o.update(FrameChange::Started(child, pipeline(302), Some(parent)));
        let nav = o.pending(pipeline(302)).unwrap();
        let key = request(&o, RequestOrigin::Window(pipeline(302)));
        o.requested(key);
        o.outcome(key, InterceptionResult::Response(200));
        o.outcome(key, InterceptionResult::Completed);
        o.update(FrameChange::Started(context(300), pipeline(303), None));
        o.drain();
        o.update(FrameChange::Activated(context(300), pipeline(303)));
        o.update(FrameChange::Traversed(context(300), parent));
        o.update(FrameChange::Activated(child, pipeline(302)));
        assert!(o.current(pipeline(302)).is_none());
        assert!(matches!(kinds(&mut o).as_slice(), [
            Event::Activated(..), Event::Cancelled(cancelled),
            Event::Result(_, Outcome::Discarded), Event::Traversed(_)
        ] if *cancelled == nav));
    }

    #[test]
    fn losing_the_current_document_is_visible_exactly_once() {
        let mut o = visit(320);
        let document = o.current(pipeline(320)).unwrap();
        o.update(FrameChange::Retired(context(320), pipeline(320)));
        o.update(FrameChange::Retired(context(320), pipeline(320)));
        assert!(o.current(pipeline(320)).is_none());
        assert_eq!(kinds(&mut o), vec![Event::Retired(document)]);
        o.update(FrameChange::Started(context(320), pipeline(321), None));
        o.update(FrameChange::Activated(context(320), pipeline(321)));
        o.drain();
        o.update(FrameChange::Retired(context(320), pipeline(320)));
        assert!(kinds(&mut o).is_empty());
        assert_ne!(o.current(pipeline(321)).unwrap(), document);
    }
}
