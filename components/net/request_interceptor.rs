/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use content_security_policy::Destination;
use embedder_traits::{
    DebugPost, GenericEmbedderProxy, ResourceCredentialsMode, WebResourceRequest,
    WebResourceResponseMsg,
};
use log::error;
use net_traits::http_status::HttpStatus;
use net_traits::request::{CacheMode, CredentialsMode, Origin, Request};
use net_traits::response::{Response, ResponseBody};
use net_traits::{NetworkError, ResourceFetchTimingContainer};

use crate::embedder::{Interception, InterceptionResult, NetToEmbedderMsg};
use crate::http_loader::append_a_request_origin_header;

fn debug_post(request: &Request) -> Option<DebugPost> {
    let Origin::Origin(origin) = &request.origin else {
        return None;
    };
    if request.method != http::Method::POST
        || request.redirect_count != 0
        || request.current_url().scheme() != "https"
        || !matches!(
            request.destination,
            Destination::Document | Destination::None
        )
        || *origin != request.current_url().origin()
        || !embedder_traits::debug_request_session::post_origin(origin)
    {
        return None;
    }
    let body = request.body.as_ref()?.debug_snapshot()?.clone();
    let mut request = request.clone();
    append_a_request_origin_header(&mut request);
    let origin = request
        .headers
        .get(http::header::ORIGIN)?
        .to_str()
        .ok()?
        .to_owned();
    Some(DebugPost { body, origin })
}

#[derive(Clone)]
pub struct RequestInterceptor {
    embedder_proxy: GenericEmbedderProxy<NetToEmbedderMsg>,
}

impl RequestInterceptor {
    pub fn new(embedder_proxy: GenericEmbedderProxy<NetToEmbedderMsg>) -> RequestInterceptor {
        RequestInterceptor { embedder_proxy }
    }

    pub(crate) async fn intercept_request(
        &self,
        request: &mut Request,
        response: &mut Option<Response>,
        policy: embedder_traits::PolicyDecision,
        observed_cross_origin_image_csp: bool,
        debug_cross_origin_script: bool,
        timing_info: &ResourceFetchTimingContainer,
    ) {
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let is_for_main_frame = matches!(request.destination, Destination::Document);
        let web_resource_request = WebResourceRequest {
            policy,
            credentials_mode: match request.credentials_mode {
                CredentialsMode::Omit => ResourceCredentialsMode::Omit,
                CredentialsMode::CredentialsSameOrigin => ResourceCredentialsMode::SameOrigin,
                CredentialsMode::Include => ResourceCredentialsMode::Include,
            },
            cache_only: request.cache_mode == CacheMode::OnlyIfCached,
            observed_cross_origin_image_csp,
            debug_cross_origin_script,
            debug_post: debug_post(request),
            internal_data_image: request.is_internal_request
                == net_traits::request::InternalRequest::Yes
                && request.destination == Destination::Image
                && request.url().scheme() == "data",
            method: request.method.clone(),
            url: request.url(),
            headers: request.headers.clone(),
            destination: request.destination,
            referrer_url: request.referrer.to_url().cloned(),
            is_for_main_frame,
            is_redirect: request.redirect_count > 0,
        };

        let observed = request
            .target_webview_id
            .filter(|id| embedder_traits::request_origin::is_observed(*id))
            .map(|id| {
                (
                    id,
                    Interception {
                        id: request.id,
                        hop: request.redirect_count,
                        pipeline: request.pipeline_id,
                        navigation: matches!(
                            request.destination,
                            Destination::Document | Destination::IFrame
                        ),
                    },
                )
            });
        let report = |result| {
            if let Some((id, key)) = observed {
                self.embedder_proxy
                    .send(NetToEmbedderMsg::InterceptionChanged(id, key, result));
            }
        };
        self.embedder_proxy
            .send(NetToEmbedderMsg::WebResourceRequested(
                request.target_webview_id,
                web_resource_request,
                sender,
                observed.map(|(_, key)| key),
            ));

        // TODO: use done_chan and run in CoreResourceThreadPool.
        let mut accumulated_body = Vec::new();
        let mut outcome = InterceptionResult::Cancelled;
        while let Some(message) = receiver.recv().await {
            match message {
                WebResourceResponseMsg::Start(webresource_response) => {
                    report(InterceptionResult::Response(
                        webresource_response.status_code.as_u16(),
                    ));
                    let timing = timing_info.inner().clone();
                    let mut response_override =
                        Response::new(webresource_response.url.into(), timing);
                    response_override.headers = webresource_response.headers;
                    response_override.status = HttpStatus::new(
                        webresource_response.status_code,
                        webresource_response.status_message,
                    );
                    *response = Some(response_override);
                },
                WebResourceResponseMsg::SendBodyData(data) => {
                    accumulated_body.push(data);
                },
                WebResourceResponseMsg::FinishLoad => {
                    if response.is_some() {
                        outcome = InterceptionResult::Completed;
                    }
                    if accumulated_body.is_empty() {
                        break;
                    }
                    let Some(response) = response.as_mut() else {
                        error!("Received unexpected FinishLoad message");
                        break;
                    };
                    *response.body.lock() =
                        ResponseBody::Done(accumulated_body.into_iter().flatten().collect());
                    break;
                },
                WebResourceResponseMsg::CancelLoad => {
                    *response = Some(Response::network_error(NetworkError::LoadCancelled));
                    break;
                },
                WebResourceResponseMsg::DoNotIntercept => {
                    outcome = InterceptionResult::PassedThrough;
                    break;
                },
            }
        }
        report(outcome);
    }
}
