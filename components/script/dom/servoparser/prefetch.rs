/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::{Cell, RefCell};
use std::collections::hash_map::Entry;
use std::ops::Deref;
use std::sync::Arc;

use html5ever::buffer_queue::BufferQueue;
use html5ever::tokenizer::states::RawKind;
use html5ever::tokenizer::{
    Tag, TagKind, Token, TokenSink, TokenSinkResult, Tokenizer as HtmlTokenizer,
};
use html5ever::{Attribute, LocalName, local_name};
use js::jsapi::JSTracer;
use markup5ever::TokenizerResult;
use net_traits::blob_url_store::UrlWithBlobClaim;
use net_traits::policy_container::PolicyContainer;
use net_traits::request::{
    CorsSettings, CredentialsMode, Destination, ParserMetadata, PreloadKey, Referrer,
    RequestBuilder, RequestClient, RequestId,
};
use net_traits::{CoreResourceMsg, FetchChannels, ReferrerPolicy, ResourceThreads};
use rustc_hash::FxHashMap;
use script_bindings::root::Dom;
use servo_base::generic_channel::GenericSend;
use servo_base::id::{PipelineId, WebViewId};
use servo_url::ServoUrl;

use crate::dom::GlobalScope;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::trace::{CustomTraceable, JSTraceable};
use crate::dom::document::Document;
use crate::dom::html::htmlscriptelement::{SCRIPT_JS_MIMES, script_fetch_request};
use crate::dom::html::links::relations::LinkRelations;
use crate::dom::processingoptions::determine_cors_settings_for_token;
use crate::fetch::fetch::create_a_potential_cors_request;
use crate::scripting::fetching_options::ScriptFetchOptions;
use crate::url::ensure_blob_referenced_by_url_is_kept_alive;

#[derive(JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
pub(crate) struct Tokenizer {
    #[ignore_malloc_size_of = "Defined in html5ever"]
    inner: TraceableTokenizer,
}

#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
struct TraceableTokenizer(HtmlTokenizer<PrefetchSink>);

impl Deref for TraceableTokenizer {
    type Target = HtmlTokenizer<PrefetchSink>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[expect(unsafe_code)]
unsafe impl JSTraceable for TraceableTokenizer {
    unsafe fn trace(&self, trc: *mut JSTracer) {
        unsafe { CustomTraceable::trace(&self.0, trc) }
    }
}

#[expect(unsafe_code)]
unsafe impl CustomTraceable for PrefetchSink {
    unsafe fn trace(&self, trc: *mut JSTracer) {
        unsafe { <Self as JSTraceable>::trace(self, trc) }
    }
}

impl Tokenizer {
    pub(crate) fn new(document: &Document) -> Self {
        let global = document.global();
        let options = Default::default();
        Tokenizer {
            inner: TraceableTokenizer(HtmlTokenizer::new(
                PrefetchSink {
                    document: Dom::from_ref(document),
                    pipeline_id: global.pipeline_id(),
                    webview_id: document.webview_id(),
                    base_url: RefCell::new(None),
                    document_url: document.url(),
                    referrer: global.get_referrer(),
                    referrer_policy: document.get_referrer_policy(),
                    resource_threads: document.loader().resource_threads().clone(),
                    // Initially we set prefetching to false, and only set it
                    // true after the first script tag, since that is what will
                    // block the main parser.
                    prefetching: Cell::new(false),
                    saw_external_blocking_script: Cell::new(false),
                    stylesheets: RefCell::new(FxHashMap::default()),
                    request_client: global.request_client(None),
                    global: global.as_traced(),
                },
                options,
            )),
        }
    }

    pub(crate) fn feed(&self, input: &BufferQueue) {
        while let TokenizerResult::Script(PrefetchHandle) = self.inner.feed(input) {}
    }

    pub(crate) fn take_stylesheet(&self, request: &RequestBuilder) -> Option<RequestId> {
        self.inner.sink.take_stylesheet(request)
    }

    pub(crate) fn discard_stylesheets(&self) {
        self.inner.sink.discard_stylesheets();
    }
}

#[derive(JSTraceable)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
struct PrefetchSink {
    document: Dom<Document>,
    #[no_trace]
    pipeline_id: PipelineId,
    #[no_trace]
    webview_id: WebViewId,
    #[no_trace]
    document_url: ServoUrl,
    #[no_trace]
    base_url: RefCell<Option<ServoUrl>>,
    #[no_trace]
    referrer: Referrer,
    #[no_trace]
    referrer_policy: ReferrerPolicy,
    #[no_trace]
    resource_threads: ResourceThreads,
    prefetching: Cell<bool>,
    saw_external_blocking_script: Cell<bool>,
    #[no_trace]
    request_client: RequestClient,
    global: Dom<GlobalScope>,
    #[no_trace]
    stylesheets: RefCell<FxHashMap<PreloadKey, SpeculativeStylesheet>>,
}

struct SpeculativeStylesheet {
    id: RequestId,
    integrity: String,
    policy: Arc<PolicyContainer>,
    referrer: Referrer,
    referrer_policy: ReferrerPolicy,
}

/// The prefetch tokenizer produces trivial results
#[derive(Clone, Copy, JSTraceable)]
struct PrefetchHandle;

impl TokenSink for PrefetchSink {
    type Handle = PrefetchHandle;
    fn process_token(&self, token: Token, _line_number: u64) -> TokenSinkResult<PrefetchHandle> {
        let tag = match token {
            Token::TagToken(ref tag) => tag,
            _ => return TokenSinkResult::Continue,
        };
        match (tag.kind, &tag.name) {
            (TagKind::StartTag, &local_name!("script")) => {
                let src = self.get_url(tag, local_name!("src"));
                let deferred = self.get_attr(tag, local_name!("defer")).is_some();
                let asynchronous = self.get_attr(tag, local_name!("async")).is_some();
                if src.is_some() &&
                    !deferred &&
                    !asynchronous &&
                    self.get_attr(tag, local_name!("type"))
                        .is_none_or(|attribute| {
                            attribute.value.is_empty() ||
                                SCRIPT_JS_MIMES.iter().any(|mime| {
                                    attribute.value.trim_ascii().eq_ignore_ascii_case(mime)
                                })
                        })
                {
                    self.saw_external_blocking_script.set(true);
                }
                // This scanner discards the response. Deferred scripts can wait
                // for the main parser, which fetches them with the document's
                // final policy and can use the response even with no-store.
                if !self.prefetching.get() || (deferred && !asynchronous) {
                    return TokenSinkResult::RawData(RawKind::ScriptData);
                }
                if let Some(url) = src {
                    debug!("Prefetch script {}", url);
                    let cors_setting = self.get_cors_settings(tag, local_name!("crossorigin"));
                    let integrity_metadata = self
                        .get_attr(tag, local_name!("integrity"))
                        .map(|attr| String::from(&attr.value))
                        .unwrap_or_default();
                    let cryptographic_nonce = self
                        .get_attr(tag, local_name!("nonce"))
                        .map(|attr| String::from(&attr.value))
                        .unwrap_or_default();
                    let request = script_fetch_request(
                        self.webview_id,
                        ensure_blob_referenced_by_url_is_kept_alive(&self.global, url),
                        cors_setting,
                        ScriptFetchOptions {
                            referrer_policy: self.referrer_policy,
                            integrity_metadata,
                            cryptographic_nonce,
                            fetch_priority: Default::default(),
                            credentials_mode: CredentialsMode::CredentialsSameOrigin,
                            parser_metadata: ParserMetadata::ParserInserted,
                            render_blocking: false,
                        },
                        self.referrer.clone(),
                    )
                    .client(self.request_client.clone())
                    .pipeline_id(Some(self.pipeline_id));
                    let _ = self
                        .resource_threads
                        .send(CoreResourceMsg::Fetch(request, FetchChannels::Prefetch));
                }
                TokenSinkResult::RawData(RawKind::ScriptData)
            },
            (TagKind::StartTag, &local_name!("img")) if self.prefetching.get() => {
                // Lazy images are fetched on viewport proximity.
                if let Some(loading) = self.get_attr(tag, local_name!("loading")) &&
                    loading.value.eq_ignore_ascii_case("lazy")
                {
                    return TokenSinkResult::Continue;
                }
                if let Some(url) = self.get_url(tag, local_name!("src")) {
                    debug!("Prefetch {} {}", tag.name, url);
                    let request = create_a_potential_cors_request(
                        Some(self.webview_id),
                        url,
                        Destination::Image,
                        self.get_cors_settings(tag, local_name!("crossorigin")),
                        None,
                        self.referrer.clone(),
                    )
                    .client(self.request_client.clone())
                    .pipeline_id(Some(self.pipeline_id))
                    .referrer_policy(self.get_referrer_policy(tag, local_name!("referrerpolicy")));

                    let _ = self
                        .resource_threads
                        .send(CoreResourceMsg::Fetch(request, FetchChannels::Prefetch));
                }
                TokenSinkResult::Continue
            },
            (TagKind::StartTag, &local_name!("link"))
                if self.saw_external_blocking_script.get() =>
            {
                // Only speculate when a preceding script may be awaiting a
                // network response. An inline script does not provide that
                // overlap, and the main parser fetches the stylesheet itself.
                if let Some(rel) = self.get_attr(tag, local_name!("rel")) &&
                    is_speculative_stylesheet(&rel.value) &&
                    let Some(url) = self.get_url(tag, local_name!("href"))
                {
                    debug!("Prefetch {} {}", tag.name, url);
                    let cors_setting = self.get_cors_settings(tag, local_name!("crossorigin"));
                    let referrer_policy = self
                        .get_attr(tag, local_name!("referrerpolicy"))
                        .map(|attr| ReferrerPolicy::from(&*attr.value))
                        .unwrap_or_else(|| self.document.get_referrer_policy());
                    let integrity_metadata = self
                        .get_attr(tag, local_name!("integrity"))
                        .map(|attr| String::from(&attr.value))
                        .unwrap_or_default();

                    // https://html.spec.whatwg.org/multipage/#default-fetch-and-process-the-linked-resource
                    let global = self.document.global();
                    let request = create_a_potential_cors_request(
                        Some(self.webview_id),
                        url,
                        Destination::Style,
                        cors_setting,
                        None,
                        global.get_referrer(),
                    )
                    .client(global.request_client(None))
                    .pipeline_id(Some(self.pipeline_id))
                    .referrer_policy(referrer_policy)
                    .integrity_metadata(integrity_metadata);

                    self.prefetch_stylesheet(request);
                }
                TokenSinkResult::Continue
            },
            (TagKind::EndTag, &local_name!("script")) => {
                // After the first script tag, the main parser is blocked, so it's worth prefetching.
                self.prefetching.set(true);
                TokenSinkResult::Script(PrefetchHandle)
            },
            (TagKind::StartTag, &local_name!("base")) => {
                if let Some(url) = self.get_url(tag, local_name!("href")) &&
                    self.base_url.borrow().is_none()
                {
                    debug!("Setting base {}", url);
                    *self.base_url.borrow_mut() = Some(url);
                }
                TokenSinkResult::Continue
            },
            _ => TokenSinkResult::Continue,
        }
    }
}

fn is_speculative_stylesheet(rel: &str) -> bool {
    let relations = LinkRelations::from_keywords(rel);
    // Leave alternate sheets, noreferrer links, and explicit resource hints
    // to the main parser's corresponding processing paths.
    relations.contains(LinkRelations::STYLESHEET) &&
        !relations.intersects(
            LinkRelations::ALTERNATE |
                LinkRelations::NO_REFERRER |
                LinkRelations::PREFETCH |
                LinkRelations::PRELOAD |
                LinkRelations::MODULE_PRELOAD,
        )
}

impl PrefetchSink {
    fn prefetch_stylesheet(&self, request: RequestBuilder) {
        let key = PreloadKey::new(&request);
        if !matches!(key.url.scheme(), "http" | "https") ||
            key.url.origin() != self.document_url.origin()
        {
            let _ = self
                .resource_threads
                .send(CoreResourceMsg::Fetch(request, FetchChannels::Prefetch));
            return;
        }
        if let Entry::Vacant(entry) = self.stylesheets.borrow_mut().entry(key) {
            let client = request
                .client
                .as_ref()
                .expect("stylesheet has a document client");
            entry.insert(SpeculativeStylesheet {
                id: request.id,
                integrity: request.integrity_metadata.clone(),
                policy: client.policy_container.clone(),
                referrer: request.referrer.clone(),
                referrer_policy: request.referrer_policy,
            });
            let _ = self.resource_threads.send(CoreResourceMsg::Fetch(
                request,
                FetchChannels::PrefetchStylesheet,
            ));
        }
    }

    fn take_stylesheet(&self, request: &RequestBuilder) -> Option<RequestId> {
        let key = PreloadKey::new(request);
        let client = request.client.as_ref()?;
        if client.preloaded_resources.contains_key(&key) {
            return None;
        }
        let referrer_policy = match request.referrer_policy {
            ReferrerPolicy::EmptyString => client.policy_container.get_referrer_policy(),
            policy => policy,
        };
        let mut stylesheets = self.stylesheets.borrow_mut();
        let candidate = stylesheets.get(&key)?;
        // The scanner runs ahead of markup and scripts that can change the
        // document policy or referrer. Only the same request may use its result.
        if !Arc::ptr_eq(&client.policy_container, &candidate.policy) ||
            candidate.referrer != request.referrer ||
            candidate.referrer_policy != referrer_policy ||
            candidate.integrity != request.integrity_metadata
        {
            return None;
        }
        stylesheets.remove(&key).map(|candidate| candidate.id)
    }

    fn discard_stylesheets(&self) {
        let ids: Vec<_> = self
            .stylesheets
            .borrow_mut()
            .drain()
            .map(|(_, value)| value.id)
            .collect();
        if !ids.is_empty() {
            let _ = self
                .resource_threads
                .send(CoreResourceMsg::DiscardSpeculativeStylesheets(ids));
        }
    }

    fn get_attr<'a>(&'a self, tag: &'a Tag, name: LocalName) -> Option<&'a Attribute> {
        tag.attrs.iter().find(|attr| attr.name.local == name)
    }

    fn get_url(&self, tag: &Tag, name: LocalName) -> Option<ServoUrl> {
        let attr = self.get_attr(tag, name)?;
        let base_url = self.base_url.borrow();
        let base = base_url.as_ref().unwrap_or(&self.document_url);
        ServoUrl::parse_with_base(Some(base), &attr.value).ok()
    }

    fn get_referrer_policy(&self, tag: &Tag, name: LocalName) -> ReferrerPolicy {
        self.get_attr(tag, name)
            .map(|attr| ReferrerPolicy::from(&*attr.value))
            .unwrap_or(self.referrer_policy)
    }

    fn get_cors_settings(&self, tag: &Tag, name: LocalName) -> Option<CorsSettings> {
        let attr = self.get_attr(tag, name)?;
        determine_cors_settings_for_token(&attr.value)
    }
}

impl Drop for PrefetchSink {
    fn drop(&mut self) {
        self.discard_stylesheets();
    }
}
