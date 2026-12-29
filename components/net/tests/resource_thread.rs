/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::io::{BufRead, BufReader, Write};
use std::net::{IpAddr, TcpListener};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use bytes::Bytes;
use content_security_policy::Destination;
use crossbeam_channel::{bounded, unbounded};
use http::Method;
use net::async_runtime::spawn_task;
use net::connector::CACertificates;
use net::protocols::ProtocolRegistry;
use net::resource_thread::new_core_resource_thread;
use net::test::parse_hostsfile;
use net::test_util::{make_frame_body};
use net_traits::CoreResourceMsg::{self, Fetch};
use net_traits::blob_url_store::UrlWithBlobClaim;
use net_traits::request::{BackpressureMode, Referrer, RequestBuilder};
use net_traits::{FetchChannels, FetchResponseMsg, NetworkError};
use profile_traits::mem::ProfilerChan as MemProfilerChan;
use profile_traits::time::ProfilerChan;
use servo_base::generic_channel::{self, GenericCallback};
use servo_base::id::TEST_PIPELINE_ID;
use servo_url::ServoUrl;
use tempfile::TempDir;

use crate::{create_generic_embedder_proxy, make_body, make_server};

fn ip(s: &str) -> IpAddr {
    s.parse().unwrap()
}

#[test]
fn test_exit() {
    let (tx, _rx) = generic_channel::channel().unwrap();
    let (mtx, _mrx) = generic_channel::channel().unwrap();
    let (sender, receiver) = generic_channel::oneshot().unwrap();
    let temporary_directory = TempDir::new().unwrap();
    let (resource_thread, _private_resource_thread) = new_core_resource_thread(
        None,
        ProfilerChan(Some(tx)),
        MemProfilerChan(mtx),
        create_generic_embedder_proxy(),
        temporary_directory.path().to_owned(),
        temporary_directory.path().to_owned(),
        CACertificates::Default,
        false, /* ignore_certificate_errors */
        std::sync::Arc::new(ProtocolRegistry::default()),
    );
    resource_thread.send(CoreResourceMsg::Exit(sender)).unwrap();
    receiver.recv().unwrap();
    // Workaround for https://github.com/servo/servo/issues/32912
    #[cfg(windows)]
    std::thread::sleep(std::time::Duration::from_millis(100));
}

#[test]
fn test_cancel_before_http_response_headers_reports_eof() {
    let timeout = Duration::from_secs(10);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = ServoUrl::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
    let (received, request_at_server) = bounded(1);
    let (release, send_response) = bounded(1);
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(timeout)).unwrap();
        for header in BufReader::new(&stream).lines() {
            if header.unwrap().is_empty() {
                break;
            }
        }
        received.send(()).unwrap();
        send_response.recv_timeout(timeout).unwrap();
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .unwrap();
    });

    let (profiler, _profiler_rx) = generic_channel::channel().unwrap();
    let (memory_profiler, _memory_profiler_rx) = generic_channel::channel().unwrap();
    let (resource_thread, _private_resource_thread) = new_core_resource_thread(
        None,
        ProfilerChan(Some(profiler)),
        MemProfilerChan(memory_profiler),
        create_generic_embedder_proxy(),
        None,
        CACertificates::Default,
        false, /* ignore_certificate_errors */
        std::sync::Arc::new(ProtocolRegistry::default()),
    );
    let request = RequestBuilder::new(
        None,
        UrlWithBlobClaim::new(url.clone(), None),
        Referrer::NoReferrer,
    )
    .origin(url.origin())
    .policy_container(Default::default())
    .pipeline_id(Some(TEST_PIPELINE_ID));
    let request_id = request.id;
    let (sent_eof, received_eof) = bounded(1);
    let callback = GenericCallback::new(move |message| {
        if let Ok(FetchResponseMsg::ProcessResponseEOF(id, result, _)) = message {
            let _ = sent_eof.send((id, result));
        }
    })
    .unwrap();
    resource_thread
        .send(CoreResourceMsg::Fetch(
            request,
            FetchChannels::ResponseMsg(callback),
        ))
        .unwrap();
    request_at_server.recv_timeout(timeout).unwrap();
    resource_thread
        .send(CoreResourceMsg::Cancel(vec![request_id]))
        .unwrap();

    // Wait until the resource thread has handled the cancel before sending response headers.
    let (barrier, processed) = generic_channel::channel().unwrap();
    resource_thread
        .send(CoreResourceMsg::TotalSizeOfInFlightKeepAliveRecords(
            TEST_PIPELINE_ID,
            barrier,
        ))
        .unwrap();
    assert_eq!(processed.try_recv_timeout(timeout).ok(), Some(0));
    release.send(()).unwrap();
    let eof = received_eof.recv_timeout(timeout);
    server.join().unwrap();
    let (exit, exited) = generic_channel::oneshot().unwrap();
    resource_thread.send(CoreResourceMsg::Exit(exit)).unwrap();
    exited.recv().unwrap();

    assert_eq!(eof, Ok((request_id, Err(NetworkError::LoadCancelled))));
}

#[test]
fn discarded_speculative_stylesheet_is_fetched_again() {
    let timeout = Duration::from_secs(10);
    let (request_seen, requests) = bounded(2);
    let counter = AtomicUsize::new(0);
    let (server, url) = make_server(move |_, response| {
        let request = counter.fetch_add(1, Ordering::Relaxed) + 1;
        response.headers_mut().insert(
            http::header::CACHE_CONTROL,
            http::HeaderValue::from_static("no-store"),
        );
        *response.body_mut() = make_body(format!("/* request {request} */").into_bytes());
        request_seen.send(request).unwrap();
    });
    let (profiler, _profiler_rx) = generic_channel::channel().unwrap();
    let (memory_profiler, _memory_profiler_rx) = generic_channel::channel().unwrap();
    let (resource_thread, _private_resource_thread) = new_core_resource_thread(
        None,
        ProfilerChan(Some(profiler)),
        MemProfilerChan(memory_profiler),
        create_generic_embedder_proxy(),
        None,
        CACertificates::Default,
        false,
        std::sync::Arc::new(ProtocolRegistry::default()),
    );
    let stylesheet = || {
        RequestBuilder::new(None, url.clone(), Referrer::NoReferrer)
            .destination(Destination::Style)
            .origin(url.origin())
            .policy_container(Default::default())
            .pipeline_id(Some(TEST_PIPELINE_ID))
    };
    let speculative = stylesheet();
    let speculative_id = speculative.id;
    resource_thread
        .send(CoreResourceMsg::Fetch(
            speculative,
            FetchChannels::PrefetchStylesheet,
        ))
        .unwrap();
    assert_eq!(requests.recv_timeout(timeout), Ok(1));
    resource_thread
        .send(CoreResourceMsg::DiscardSpeculativeStylesheets(vec![
            speculative_id,
        ]))
        .unwrap();

    let (sent, received) = unbounded();
    let callback = GenericCallback::new(move |message| {
        let _ = sent.send(message);
    })
    .unwrap();
    let mut actual = stylesheet();
    actual.speculative_stylesheet = Some(speculative_id);
    resource_thread
        .send(CoreResourceMsg::Fetch(
            actual,
            FetchChannels::ResponseMsg(callback),
        ))
        .unwrap();
    let mut body = Vec::new();
    let outcome = loop {
        match received.recv_timeout(timeout).unwrap().unwrap() {
            FetchResponseMsg::ProcessResponseChunk(_, chunk) => body.extend_from_slice(&chunk),
            FetchResponseMsg::ProcessResponseEOF(_, outcome, _) => break outcome,
            _ => {},
        }
    };
    let count = requests.try_recv();
    let (exit, exited) = generic_channel::oneshot().unwrap();
    resource_thread.send(CoreResourceMsg::Exit(exit)).unwrap();
    exited.recv().unwrap();
    server.close();
    assert!(outcome.is_ok(), "{outcome:?}");
    assert_eq!(count, Ok(2));
    assert_eq!(body, b"/* request 2 */");
}

#[test]
fn test_parse_hostsfile() {
    let mock_hosts_file_content = "127.0.0.1 foo.bar.com\n127.0.0.2 servo.test.server";
    let hosts_table = parse_hostsfile(mock_hosts_file_content);
    assert_eq!(2, hosts_table.len());
    assert_eq!(ip("127.0.0.1"), *hosts_table.get("foo.bar.com").unwrap());
    assert_eq!(
        ip("127.0.0.2"),
        *hosts_table.get("servo.test.server").unwrap()
    );
}

#[test]
fn test_parse_malformed_hostsfile() {
    let mock_hosts_file_content =
        "malformed file\n127.0.0.1 foo.bar.com\nservo.test.server 127.0.0.1";
    let hosts_table = parse_hostsfile(mock_hosts_file_content);
    assert_eq!(1, hosts_table.len());
    assert_eq!(ip("127.0.0.1"), *hosts_table.get("foo.bar.com").unwrap());
}

#[test]
fn test_parse_hostsfile_with_line_comment() {
    let mock_hosts_file_content =
        "# this is a line comment\n127.0.0.1 foo.bar.com\n# anothercomment";
    let hosts_table = parse_hostsfile(mock_hosts_file_content);
    assert_eq!(1, hosts_table.len());
    assert_eq!(ip("127.0.0.1"), *hosts_table.get("foo.bar.com").unwrap());
}

#[test]
fn test_parse_hostsfile_with_end_of_line_comment() {
    let mock_hosts_file_content =
        "127.0.0.1 foo.bar.com # line ending comment\n127.0.0.2 servo.test.server #comment";
    let hosts_table = parse_hostsfile(mock_hosts_file_content);
    assert_eq!(2, hosts_table.len());
    assert_eq!(ip("127.0.0.1"), *hosts_table.get("foo.bar.com").unwrap());
    assert_eq!(
        ip("127.0.0.2"),
        *hosts_table.get("servo.test.server").unwrap()
    );
}

#[test]
fn test_parse_hostsfile_with_2_hostnames_for_1_address() {
    let mock_hosts_file_content = "127.0.0.1 foo.bar.com baz.bar.com";
    let hosts_table = parse_hostsfile(mock_hosts_file_content);
    assert_eq!(2, hosts_table.len());
    assert_eq!(ip("127.0.0.1"), *hosts_table.get("foo.bar.com").unwrap());
    assert_eq!(ip("127.0.0.1"), *hosts_table.get("baz.bar.com").unwrap());
}

#[test]
fn test_parse_hostsfile_with_4_hostnames_for_1_address() {
    let mock_hosts_file_content = "127.0.0.1 moz.foo.com moz.bar.com moz.baz.com moz.moz.com";
    let hosts_table = parse_hostsfile(mock_hosts_file_content);
    assert_eq!(4, hosts_table.len());
    assert_eq!(ip("127.0.0.1"), *hosts_table.get("moz.foo.com").unwrap());
    assert_eq!(ip("127.0.0.1"), *hosts_table.get("moz.bar.com").unwrap());
    assert_eq!(ip("127.0.0.1"), *hosts_table.get("moz.baz.com").unwrap());
    assert_eq!(ip("127.0.0.1"), *hosts_table.get("moz.moz.com").unwrap());
}

#[test]
fn test_parse_hostsfile_with_tabs_instead_spaces() {
    let mock_hosts_file_content = "127.0.0.1\tfoo.bar.com\n127.0.0.2\tservo.test.server";
    let hosts_table = parse_hostsfile(mock_hosts_file_content);
    assert_eq!(2, hosts_table.len());
    assert_eq!(ip("127.0.0.1"), *hosts_table.get("foo.bar.com").unwrap());
    assert_eq!(
        ip("127.0.0.2"),
        *hosts_table.get("servo.test.server").unwrap()
    );
}

#[test]
fn test_parse_hostsfile_with_valid_ipv4_addresses() {
    let mock_hosts_file_content =
        "255.255.255.255 foo.bar.com\n169.0.1.201 servo.test.server\n192.168.5.0 servo.foo.com";
    let hosts_table = parse_hostsfile(mock_hosts_file_content);
    assert_eq!(3, hosts_table.len());
}

#[test]
fn test_parse_hostsfile_with_invalid_ipv4_addresses() {
    let mock_hosts_file_content = "256.255.255.255 foo.bar.com\n169.0.1000.201 servo.test.server \
                                   \n192.168.5.500 servo.foo.com\n192.abc.100.2 test.servo.com";
    let hosts_table = parse_hostsfile(mock_hosts_file_content);
    assert_eq!(0, hosts_table.len());
}

#[test]
fn test_parse_hostsfile_with_valid_ipv6_addresses() {
    let mock_hosts_file_content = "2001:0db8:0000:0000:0000:ff00:0042:8329 foo.bar.com\n\
                                   2001:db8:0:0:0:ff00:42:8329 moz.foo.com\n\
                                   2001:db8::ff00:42:8329 foo.moz.com moz.moz.com\n\
                                   0000:0000:0000:0000:0000:0000:0000:0001 bar.moz.com\n\
                                   ::1 foo.bar.baz baz.foo.com\n\
                                   2001:0DB8:85A3:0042:1000:8A2E:0370:7334 baz.bar.moz\n\
                                   :: unspecified.moz.com";
    let hosts_table = parse_hostsfile(mock_hosts_file_content);
    assert_eq!(9, hosts_table.len());
}

#[test]
fn test_parse_hostsfile_with_invalid_ipv6_addresses() {
    let mock_hosts_file_content = "12001:0db8:0000:0000:0000:ff00:0042:8329 foo.bar.com\n\
                                   2001:zdb8:0:0:0:gg00:42:t329 moz.foo.com\n\
                                   2002:0DB8:85A3:0042:1000:8A2E:0370:7334/1289 baz3.bar.moz";
    let hosts_table = parse_hostsfile(mock_hosts_file_content);
    assert_eq!(0, hosts_table.len());
}

#[test]
fn test_parse_hostsfile_with_end_of_line_whitespace() {
    let mock_hosts_file_content = "127.0.0.1 foo.bar.com \n\
                                   2001:db8:0:0:0:ff00:42:8329 moz.foo.com\n \
                                   127.0.0.2 servo.test.server ";
    let hosts_table = parse_hostsfile(mock_hosts_file_content);
    assert_eq!(3, hosts_table.len());
    assert_eq!(ip("127.0.0.1"), *hosts_table.get("foo.bar.com").unwrap());
    assert_eq!(
        ip("2001:db8:0:0:0:ff00:42:8329"),
        *hosts_table.get("moz.foo.com").unwrap()
    );
    assert_eq!(
        ip("127.0.0.2"),
        *hosts_table.get("servo.test.server").unwrap()
    );
}

#[test]
fn test_backpressure_end_to_end() {
    let frames: Vec<Bytes> = vec!["foo", "bar", "baz", "qux"]
        .into_iter()
        .map(|s| Bytes::from(s))
        .collect();
    let (_server, url) =
        make_server(move |_, res| *res.body_mut() = make_frame_body(frames.clone()));
    let initial_bytes = 3 * 3;

    let (tx, _rx) = generic_channel::channel().unwrap();
    let (mtx, _mrx) = generic_channel::channel().unwrap();

    let temporary_directory = TempDir::new().unwrap();
    let temporary_directory_path = temporary_directory.path().to_path_buf();

    let (resource_thread, _private_resource_thread) = new_core_resource_thread(
        None,
        ProfilerChan(Some(tx)),
        MemProfilerChan(mtx),
        create_generic_embedder_proxy(),
        temporary_directory_path.clone(),
        temporary_directory_path,
        CACertificates::Default,
        false, /* ignore_certificate_errors */
        std::sync::Arc::new(ProtocolRegistry::default()),
    );

    let request = RequestBuilder::new(None, url.clone(), Referrer::NoReferrer)
        .method(Method::GET)
        .destination(Destination::Document)
        .origin(url.clone().origin())
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .policy_container(Default::default())
        .backpressure_mode(BackpressureMode::Controlled { initial_bytes });

    let (cbtx, cbrx) = GenericCallback::new_blocking().unwrap();
    resource_thread
        .send(Fetch(request, FetchChannels::ResponseMsg(cbtx)))
        .unwrap();

    let mut bytes_received = 0;
    let mut requesting_more_bytes = false;
    let expecting_remaining_bytes = Arc::new(AtomicBool::new(false));
    let mut resource_thread = Some(resource_thread);
    loop {
        let msg = cbrx.recv();
        match msg.unwrap() {
            FetchResponseMsg::ProcessResponseChunk(request_id, chunk) => {
                bytes_received += chunk.len();
                if requesting_more_bytes {
                    assert!(
                        expecting_remaining_bytes.load(Ordering::Acquire),
                        "Chunk arrived too early!"
                    );
                    continue;
                }
                assert!(bytes_received <= 9);
                if bytes_received != 9 {
                    continue;
                }
                requesting_more_bytes = true;
                let resource_thread = resource_thread.take().unwrap();
                let expecting_remaining_bytes = expecting_remaining_bytes.clone();
                spawn_task(async move {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    expecting_remaining_bytes.store(true, Ordering::Release);
                    resource_thread
                        .send(CoreResourceMsg::SetResponseBackpressure(
                            request_id,
                            u64::MAX,
                        ))
                        .unwrap();
                });
            },
            FetchResponseMsg::ProcessResponseEOF(_, result, _) => {
                assert_eq!(bytes_received, 12);
                assert!(result.is_ok());
                return;
            },
            _ => {},
        }
    }
}
