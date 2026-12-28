#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::panic_in_result_fn
)]

use std::{collections::HashMap, sync::Arc};

use rspc_http::{
    BodyReader, DEFAULT_BODY_LIMIT, DEFAULT_MAX_CONCURRENT_MUTATIONS, DEFAULT_RESPONSE_LIMIT,
    HeadDecision, HeaderLookup, HeaderLookupResult, HeaderMapLookup, HttpContext, HttpContextError,
    HttpScheme, JSON_CACHE_CONTROL, JSON_CONTENT_TYPE, JSON_PRIVATE_CACHE_CONTROL,
    RSPC_UPLOAD_HEADER, SSE_CACHE_CONTROL, SSE_KEEPALIVE_COMMENT, SSE_PRIVATE_CACHE_CONTROL,
    SSE_X_ACCEL_BUFFERING, SseFramer, UnaryCollector, UnaryStep, apply_context_headers,
    apply_context_sse_headers, apply_sse_headers, default_header_name, evaluate_head, format_panic,
    handle_immediate_error, handle_immediate_error_with_limit,
    http::{HeaderMap, HeaderName, HeaderValue, Method, Request, Response, StatusCode, header},
    lookup_procedure, normalize_prefix, timeout_response, unavailable_response,
};
use rspc_procedure::{
    CallContext, ContextEntry, DynOutput, Procedure, ProcedureError, ProcedureKind,
    ProcedureStream, Procedures, ResolverError, State,
};
use serde::Serialize;
use serde_json::{Value, json};

#[derive(Debug, Serialize)]
struct DomainErr {
    code: &'static str,
}

struct FailingSerialize;
impl Serialize for FailingSerialize {
    fn serialize<S: serde::Serializer>(&self, _s: S) -> Result<S::Ok, S::Error> {
        Err(serde::ser::Error::custom("TOP_SECRET_SER_ERR"))
    }
}

struct PanickingSerialize;
impl Serialize for PanickingSerialize {
    fn serialize<S: serde::Serializer>(&self, _s: S) -> Result<S::Ok, S::Error> {
        panic!("TOP_SECRET_SER_PANIC");
    }
}

#[derive(Debug)]
struct PanickingErr;
impl Serialize for PanickingErr {
    fn serialize<S: serde::Serializer>(&self, _s: S) -> Result<S::Ok, S::Error> {
        panic!("TOP_SECRET_ERR_PANIC");
    }
}

fn noop_stream() -> ProcedureStream {
    ProcedureStream::from_future(async { Ok(()) })
}

fn sample_procedures() -> Procedures<()> {
    let mut map = HashMap::new();
    map.insert(
        "users.get".into(),
        Procedure::new(ProcedureKind::Query, |_, _| noop_stream()),
    );
    map.insert(
        "users.create".into(),
        Procedure::new(ProcedureKind::Mutation, |_, _| noop_stream()),
    );
    map.insert(
        "events.ticks".into(),
        Procedure::new(ProcedureKind::Subscription, |_, _| noop_stream()),
    );
    map.insert(
        "space key".into(),
        Procedure::new(ProcedureKind::Query, |_, _| noop_stream()),
    );
    Procedures::new(map, Arc::new(State::default()))
}

fn req_parts(
    method: Method,
    uri: &str,
    headers: &[(&str, &str)],
) -> rspc_http::http::request::Parts {
    let mut builder = Request::builder().method(method).uri(uri);
    for &(k, v) in headers {
        builder = builder.header(k, v);
    }
    builder.body(()).unwrap().into_parts().0
}

fn parse_json(resp: &Response<Vec<u8>>) -> Value {
    serde_json::from_slice(resp.body()).expect("response body must be JSON")
}

#[test]
fn normalize_prefix_variants() {
    assert_eq!(normalize_prefix("/"), "");
    assert_eq!(normalize_prefix(""), "");
    assert_eq!(normalize_prefix("///"), "");
    assert_eq!(normalize_prefix("rspc"), "/rspc");
    assert_eq!(normalize_prefix("/rspc"), "/rspc");
    assert_eq!(normalize_prefix("/rspc///"), "/rspc");
    assert_eq!(normalize_prefix("/api/rspc/"), "/api/rspc");
}

#[test]
fn http_01_to_05_routing_methods_and_head_without_io() {
    let procs = sample_procedures();

    // HTTP-01: percent-decoded key matches, case-sensitive
    let parts = req_parts(Method::GET, "/rspc/space%20key", &[]);
    let dec = evaluate_head("/rspc", &parts, &procs, 1024);
    match dec {
        HeadDecision::Ready {
            procedure,
            raw_json,
        } => {
            assert_eq!(procedure.kind(), ProcedureKind::Query);
            assert_eq!(raw_json, "null");
        }
        _ => panic!("expected Ready"),
    }

    // HTTP-01 / HTTP-02: case mismatch, double slash, trailing slash, encoded slash, empty segment
    for bad_path in [
        "/rspc",
        "/rspc/",
        "/rspc//users.get",
        "/rspc/Users.get",
        "/rspc/users.get/",
        "/rspc/users.get/extra",
        "/rspc/users%2Fget",
    ] {
        let parts = req_parts(Method::GET, bad_path, &[]);
        let HeadDecision::Respond(resp) = evaluate_head("/rspc", &parts, &procs, 1024) else {
            panic!("expected 404 for {bad_path}");
        };
        assert_eq!(resp.status(), StatusCode::NOT_FOUND, "path {bad_path}");
        assert_eq!(resp.headers()[header::CONTENT_TYPE], JSON_CONTENT_TYPE);
        assert_eq!(resp.headers()[header::CACHE_CONTROL], JSON_CACHE_CONTROL);
        assert_eq!(parse_json(&resp)["code"], "NotFound");
    }

    // HTTP-03 / HTTP-04 / HTTP-05: method matrix + HEAD empty body preserving Content-Length
    let parts = req_parts(Method::HEAD, "/rspc/users.create", &[]);
    let HeadDecision::Respond(resp) = evaluate_head("/rspc", &parts, &procs, 1024) else {
        panic!("expected 405");
    };
    assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(resp.headers()[header::ALLOW], "POST");
    assert!(resp.body().is_empty());
    let content_len: usize = resp.headers()[header::CONTENT_LENGTH]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!(content_len > 0);

    let parts = req_parts(Method::DELETE, "/rspc/events.ticks", &[]);
    let HeadDecision::Respond(resp) = evaluate_head("/rspc", &parts, &procs, 1024) else {
        panic!("expected 405");
    };
    assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(resp.headers()[header::ALLOW], "GET, POST");
    assert_eq!(parse_json(&resp)["code"], "MethodNotAllowed");
}

#[test]
fn in_02_to_06_get_query_post_headers_and_body_reader_sans_io() {
    let procs = sample_procedures();

    // IN-02: GET strict UTF-8 & duplicate input checks
    for bad_q in [
        "input=%22%FF%22",
        "input=%22%GG%22",
        "input=%2",
        "input=1&input=2",
        "input=1+2",
        "input=+++",
    ] {
        let uri = format!("/rspc/users.get?{bad_q}");
        let parts = req_parts(Method::GET, &uri, &[]);
        let HeadDecision::Respond(resp) = evaluate_head("/rspc", &parts, &procs, 1024) else {
            panic!("expected 400 for query {bad_q}");
        };
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "query {bad_q}");
        assert_eq!(parse_json(&resp)["code"], "BadInput");
    }

    // IN-03: non-UTF-8 or conflicting Content-Type -> 415
    let mut parts = req_parts(Method::POST, "/rspc/users.create", &[]);
    parts.headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_bytes(&[0xff]).unwrap(),
    );
    let HeadDecision::Respond(resp) = evaluate_head("/rspc", &parts, &procs, 1024) else {
        panic!("expected 415");
    };
    assert_eq!(resp.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);

    let parts = req_parts(
        Method::POST,
        "/rspc/users.create",
        &[
            ("Content-Type", "application/json"),
            ("Content-Type", "text/plain"),
        ],
    );
    let HeadDecision::Respond(resp) = evaluate_head("/rspc", &parts, &procs, 1024) else {
        panic!("expected 415");
    };
    assert_eq!(resp.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);

    // IN-03 + IN-05: OWS around `;` accepted; Content-Length > limit rejected without reading body
    let parts = req_parts(
        Method::POST,
        "/rspc/users.create",
        &[
            ("Content-Type", "APPLICATION/JSON ; charset=utf-8"),
            ("Content-Length", "8225"),
        ],
    );
    let HeadDecision::Respond(resp) = evaluate_head("/rspc", &parts, &procs, 32) else {
        panic!("expected 413");
    };
    assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(parse_json(&resp)["code"], "PayloadTooLarge");

    // BodyReader: streaming chunks, exact limit, limit+1, empty rejected, invalid JSON, fail_io
    let mut reader = BodyReader::new(19);
    assert_eq!(reader.limit(), 19);
    reader.push(b"{\"input\":{\"a\":").unwrap();
    reader.push(b"123}}").unwrap();
    assert_eq!(reader.finish().unwrap().input, r#"{"a":123}"#);

    let mut overflow = BodyReader::new(8);
    overflow.push(b"12345678").unwrap();
    let err = overflow.push(b"9").unwrap_err();
    assert_eq!(err.status(), StatusCode::PAYLOAD_TOO_LARGE);

    assert!(BodyReader::new(8).finish().is_err());

    let mut ws = BodyReader::new(8);
    ws.push(b"   ").unwrap();
    assert_eq!(ws.finish().unwrap_err().status(), StatusCode::BAD_REQUEST);

    let io_resp = BodyReader::new(8).fail_io();
    assert_eq!(io_resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        parse_json(&io_resp),
        json!({ "type": "failure", "code": "BadInput", "message": "failed reading request body" })
    );
}

#[test]
fn res_01_02_and_env_06_unary_collector_state_machine() {
    // Exactly 1 item -> PollEnd then 200 OK
    let mut c = UnaryCollector::new();
    let mut val = 42u32;
    assert!(matches!(
        c.on_next(Some(Ok(DynOutput::new_serialize(&mut val)))),
        UnaryStep::PollEnd
    ));
    let UnaryStep::Respond {
        response,
        log_error,
        ..
    } = c.on_next(None)
    else {
        panic!("expected Respond");
    };
    assert_eq!(response.status(), StatusCode::OK);
    assert!(log_error.is_none());
    assert_eq!(parse_json(&response), json!({ "type": "ok", "data": 42 }));

    // Zero items -> 500 Internal
    let mut c = UnaryCollector::new();
    let UnaryStep::Respond {
        response,
        log_error,
        ..
    } = c.on_next(None)
    else {
        panic!("expected Respond");
    };
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(log_error.is_some());

    // Two items -> 500 Internal
    let mut c = UnaryCollector::new();
    let mut v1 = 1u32;
    let mut v2 = 2u32;
    assert!(matches!(
        c.on_next(Some(Ok(DynOutput::new_serialize(&mut v1)))),
        UnaryStep::PollEnd
    ));
    let UnaryStep::Respond {
        response,
        log_error,
        ..
    } = c.on_next(Some(Ok(DynOutput::new_serialize(&mut v2))))
    else {
        panic!("expected Respond");
    };
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(log_error.is_some());

    // Domain error -> 422
    let mut c = UnaryCollector::new();
    let err = ProcedureError::Resolver(ResolverError::new(
        DomainErr { code: "E1" },
        None::<std::io::Error>,
    ));
    let UnaryStep::Respond {
        response,
        log_error,
        ..
    } = c.on_next(Some(Err(err)))
    else {
        panic!("expected Respond");
    };
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert!(log_error.is_none());
    assert_eq!(
        parse_json(&response),
        json!({ "type": "error", "error": { "code": "E1" } })
    );

    // Failing & panicking Serialize impls -> 500 Internal with NO secret leak
    let mut fail_ser = FailingSerialize;
    let mut panic_ser = PanickingSerialize;
    for item in [
        Some(Ok(DynOutput::new_serialize(&mut fail_ser))),
        Some(Ok(DynOutput::new_serialize(&mut panic_ser))),
        Some(Err(ProcedureError::Resolver(ResolverError::new(
            PanickingErr,
            None::<std::io::Error>,
        )))),
    ] {
        let mut c = UnaryCollector::new();
        let UnaryStep::Respond {
            response,
            log_error,
            ..
        } = c.on_next(item)
        else {
            panic!("expected Respond");
        };
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(log_error.is_some());
        assert!(!String::from_utf8_lossy(response.body()).contains("TOP_SECRET"));
        assert_eq!(
            parse_json(&response),
            json!({ "type": "failure", "code": "Internal", "message": "internal server error" })
        );
    }

    // Immediate unwind error -> 500 Internal without leaking panic payload
    let (resp, log_msg) =
        handle_immediate_error(ProcedureError::Unwind(Box::new("TOP_SECRET_SYNC")));
    assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(log_msg.unwrap().contains("TOP_SECRET_SYNC"));
    assert!(!String::from_utf8_lossy(resp.body()).contains("TOP_SECRET"));
    assert_eq!(format_panic(&"boom"), "boom");
}

#[test]
fn handle_immediate_error_resolver_uses_res_01_envelope() {
    // RES-03: an immediate domain error uses the RES-01 error envelope with status 422.
    let (resp, log_msg) = handle_immediate_error(ProcedureError::Resolver(ResolverError::new(
        DomainErr { code: "IMMEDIATE" },
        None::<std::io::Error>,
    )));
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(resp.headers()[header::CONTENT_TYPE], JSON_CONTENT_TYPE);
    assert_eq!(resp.headers()[header::CACHE_CONTROL], JSON_CACHE_CONTROL);
    assert!(log_msg.is_none());
    assert_eq!(
        parse_json(&resp),
        json!({ "type": "error", "error": { "code": "IMMEDIATE" } })
    );

    // A failing Serialize impl falls back to 500 Internal with log detail and no leak.
    let (resp, log_msg) = handle_immediate_error(ProcedureError::Resolver(ResolverError::new(
        PanickingErr,
        None::<std::io::Error>,
    )));
    assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        log_msg
            .expect("serialization failure should be logged")
            .contains("failed to serialize domain error")
    );
    assert!(!String::from_utf8_lossy(resp.body()).contains("TOP_SECRET"));
}

#[test]
fn sse_01_to_09_headers_and_framer_state_machine() {
    assert_eq!(SSE_KEEPALIVE_COMMENT, ": keepalive\n\n");

    let mut headers = HeaderMap::new();
    apply_sse_headers(&mut headers);
    assert_eq!(headers[header::CACHE_CONTROL], SSE_CACHE_CONTROL);
    assert_eq!(headers["x-accel-buffering"], SSE_X_ACCEL_BUFFERING);

    // Clean stream: ok, done, then None forever (SSE-03, SSE-04, SSE-07)
    let mut f = SseFramer::new();
    assert!(!f.is_finished());
    let mut v1 = 1u32;
    let f1 = f
        .on_next(Some(Ok(DynOutput::new_serialize(&mut v1))))
        .unwrap();
    assert!(!f1.is_terminal);
    assert!(!f.is_finished());
    assert_eq!(
        String::from_utf8(f1.into_sse_bytes()).unwrap(),
        "data: {\"type\":\"ok\",\"data\":1}\n\n"
    );

    let done = f.on_next(None).unwrap();
    assert!(done.is_terminal);
    assert!(f.is_finished());
    assert_eq!(
        String::from_utf8(done.into_sse_bytes()).unwrap(),
        "data: {\"type\":\"done\"}\n\n"
    );
    let mut v2 = 2u32;
    assert!(
        f.on_next(Some(Ok(DynOutput::new_serialize(&mut v2))))
            .is_none()
    );
    assert!(f.on_next(None).is_none());

    // Domain error is terminal: no done follows (SSE-05)
    let mut f = SseFramer::new();
    let err = ProcedureError::Resolver(ResolverError::new(
        DomainErr { code: "BAD" },
        None::<std::io::Error>,
    ));
    let frame = f.on_next(Some(Err(err))).unwrap();
    assert!(frame.is_terminal);
    assert!(frame.log_error.is_none());
    assert_eq!(frame.data, r#"{"type":"error","error":{"code":"BAD"}}"#);
    assert!(f.on_next(None).is_none());

    // Panicking Serialize in SSE -> terminal Internal failure, no leak, no done (SSE-06, ENV-06)
    let mut f = SseFramer::new();
    let mut panic_ser = PanickingSerialize;
    let frame = f
        .on_next(Some(Ok(DynOutput::new_serialize(&mut panic_ser))))
        .unwrap();
    assert!(frame.is_terminal);
    assert!(frame.log_error.unwrap().contains("TOP_SECRET_SER_PANIC"));
    assert!(!frame.data.contains("TOP_SECRET"));
    assert_eq!(
        frame.data,
        r#"{"type":"failure","code":"Internal","message":"internal server error"}"#
    );
    assert!(f.on_next(None).is_none());
}

#[test]
fn in_05_invalid_content_length_is_rejected_without_reading_body() {
    let procs = sample_procedures();

    // Non-numeric / non-UTF-8 / negative Content-Length -> 400 BadInput (IN-06).
    for bad in ["abc", "-1", "1.5", "", "0x10"] {
        let parts = req_parts(
            Method::POST,
            "/rspc/users.create",
            &[
                ("Content-Type", "application/json"),
                ("Content-Length", bad),
            ],
        );
        let HeadDecision::Respond(resp) = evaluate_head("/rspc", &parts, &procs, 1024) else {
            panic!("expected 400 for Content-Length {bad:?}");
        };
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "Content-Length {bad:?}"
        );
        assert_eq!(parse_json(&resp)["code"], "BadInput");
    }

    // A value that overflows `usize` is definitely larger than the limit -> 413 (IN-05).
    let parts = req_parts(
        Method::POST,
        "/rspc/users.create",
        &[
            ("Content-Type", "application/json"),
            ("Content-Length", "99999999999999999999999"),
        ],
    );
    let HeadDecision::Respond(resp) = evaluate_head("/rspc", &parts, &procs, 1024) else {
        panic!("expected 413 for overflowing Content-Length");
    };
    assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(parse_json(&resp)["code"], "PayloadTooLarge");

    // Overflow is rejected even for a maximal limit.
    let parts = req_parts(
        Method::POST,
        "/rspc/users.create",
        &[
            ("Content-Type", "application/json"),
            ("Content-Length", "99999999999999999999999"),
        ],
    );
    let HeadDecision::Respond(resp) = evaluate_head("/rspc", &parts, &procs, usize::MAX) else {
        panic!("expected 413 for overflowing Content-Length with usize::MAX limit");
    };
    assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);

    // A conflicting small value cannot mask a too-large one.
    let parts = req_parts(
        Method::POST,
        "/rspc/users.create",
        &[
            ("Content-Type", "application/json"),
            ("Content-Length", "4"),
            ("Content-Length", "99999999999999999999999"),
        ],
    );
    let HeadDecision::Respond(resp) = evaluate_head("/rspc", &parts, &procs, 1024) else {
        panic!("expected 413 for duplicate Content-Length");
    };
    assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
}

#[test]
fn lim_01_03_04_timeout_and_unavailable_responses() {
    assert_eq!(DEFAULT_BODY_LIMIT, 2 * 1024 * 1024);
    assert_eq!(DEFAULT_RESPONSE_LIMIT, 8 * 1024 * 1024);
    assert_eq!(DEFAULT_MAX_CONCURRENT_MUTATIONS, 256);

    let timeout = timeout_response();
    assert_eq!(timeout.status(), StatusCode::GATEWAY_TIMEOUT);
    assert_eq!(timeout.headers()[header::CONTENT_TYPE], JSON_CONTENT_TYPE);
    assert_eq!(timeout.headers()[header::CACHE_CONTROL], JSON_CACHE_CONTROL);
    assert_eq!(
        parse_json(&timeout),
        json!({ "type": "failure", "code": "Timeout", "message": "procedure timed out" })
    );

    let unavailable = unavailable_response();
    assert_eq!(unavailable.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        unavailable.headers()[header::CONTENT_TYPE],
        JSON_CONTENT_TYPE
    );
    assert_eq!(
        unavailable.headers()[header::CACHE_CONTROL],
        JSON_CACHE_CONTROL
    );
    assert_eq!(
        parse_json(&unavailable),
        json!({ "type": "failure", "code": "Unavailable", "message": "service unavailable" })
    );
}

#[test]
fn lim_02_unary_and_immediate_response_limits() {
    // Ok envelope exact boundary: `{"type":"ok","data":"abcd"}` is 27 bytes.
    let mut val = "abcd".to_string();
    let expected_ok_len = r#"{"type":"ok","data":"abcd"}"#.len();
    assert_eq!(expected_ok_len, 27);

    let mut exact = UnaryCollector::with_response_limit(Some(expected_ok_len));
    assert!(matches!(
        exact.on_next(Some(Ok(DynOutput::new_serialize(&mut val)))),
        UnaryStep::PollEnd
    ));
    let UnaryStep::Respond {
        response,
        log_error,
        ..
    } = exact.on_next(None)
    else {
        panic!("expected Respond");
    };
    assert_eq!(response.status(), StatusCode::OK);
    assert!(log_error.is_none());
    assert_eq!(
        parse_json(&response),
        json!({ "type": "ok", "data": "abcd" })
    );

    let mut too_small = UnaryCollector::with_response_limit(Some(expected_ok_len - 1));
    let UnaryStep::Respond {
        response,
        log_error,
        ..
    } = too_small.on_next(Some(Ok(DynOutput::new_serialize(&mut val))))
    else {
        panic!("expected immediate 500 Respond when limit is exceeded");
    };
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        log_error
            .expect("limit violation should be logged")
            .contains("exceeded limit")
    );
    assert_eq!(
        parse_json(&response),
        json!({ "type": "failure", "code": "Internal", "message": "internal server error" })
    );
    assert!(!String::from_utf8_lossy(response.body()).contains("abcd"));

    // Domain error exact boundary: `{"type":"error","error":{"code":"E1"}}` is 38 bytes.
    let expected_err_len = r#"{"type":"error","error":{"code":"E1"}}"#.len();
    assert_eq!(expected_err_len, 38);

    let mut exact_err = UnaryCollector::with_response_limit(Some(expected_err_len));
    let err = ProcedureError::Resolver(ResolverError::new(
        DomainErr { code: "E1" },
        None::<std::io::Error>,
    ));
    let UnaryStep::Respond {
        response,
        log_error,
        ..
    } = exact_err.on_next(Some(Err(err)))
    else {
        panic!("expected Respond");
    };
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert!(log_error.is_none());

    let mut over_err = UnaryCollector::with_response_limit(Some(expected_err_len - 1));
    let err = ProcedureError::Resolver(ResolverError::new(
        DomainErr { code: "E1" },
        None::<std::io::Error>,
    ));
    let UnaryStep::Respond {
        response,
        log_error,
        ..
    } = over_err.on_next(Some(Err(err)))
    else {
        panic!("expected Respond");
    };
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        log_error
            .expect("limit violation should be logged")
            .contains("exceeded limit")
    );

    // Immediate domain error with response limit
    let (resp, log_msg) = handle_immediate_error_with_limit(
        ProcedureError::Resolver(ResolverError::new(
            DomainErr { code: "E1" },
            None::<std::io::Error>,
        )),
        Some(expected_err_len),
    );
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert!(log_msg.is_none());

    let (resp, log_msg) = handle_immediate_error_with_limit(
        ProcedureError::Resolver(ResolverError::new(
            DomainErr { code: "E1" },
            None::<std::io::Error>,
        )),
        Some(expected_err_len - 1),
    );
    assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        log_msg
            .expect("limit violation should be logged")
            .contains("exceeded limit")
    );
    assert!(!String::from_utf8_lossy(resp.body()).contains("E1"));
}

#[test]
fn lim_02_and_lim_04_sse_framer_limits_and_shutdown() {
    // Ok frame exact boundary: `{"type":"ok","data":"hi"}` is 25 bytes.
    let expected_ok_len = r#"{"type":"ok","data":"hi"}"#.len();
    assert_eq!(expected_ok_len, 25);

    let mut f = SseFramer::with_frame_limit(Some(expected_ok_len));
    let mut ok_val = "hi".to_string();
    let frame = f
        .on_next(Some(Ok(DynOutput::new_serialize(&mut ok_val))))
        .unwrap();
    assert!(!frame.is_terminal);
    assert!(frame.log_error.is_none());
    assert_eq!(frame.data, r#"{"type":"ok","data":"hi"}"#);

    let mut over_val = "hij".to_string();
    let frame = f
        .on_next(Some(Ok(DynOutput::new_serialize(&mut over_val))))
        .unwrap();
    assert!(frame.is_terminal);
    assert!(f.is_finished());
    assert!(
        frame
            .log_error
            .expect("oversized SSE frame should be logged")
            .contains("exceeded limit")
    );
    assert_eq!(
        frame.data,
        r#"{"type":"failure","code":"Internal","message":"internal server error"}"#
    );
    assert!(!frame.data.contains("hij"));
    // Once finished, neither on_next nor on_shutdown produces another frame (SSE-07).
    assert!(f.on_next(None).is_none());
    assert!(f.on_shutdown().is_none());

    // Domain error frame exceeding limit -> terminal Internal failure
    let expected_err_len = r#"{"type":"error","error":{"code":"E1"}}"#.len();
    let mut f_err = SseFramer::with_frame_limit(Some(expected_err_len - 1));
    let err = ProcedureError::Resolver(ResolverError::new(
        DomainErr { code: "E1" },
        None::<std::io::Error>,
    ));
    let frame = f_err.on_next(Some(Err(err))).unwrap();
    assert!(frame.is_terminal);
    assert!(
        frame
            .log_error
            .expect("oversized SSE error should be logged")
            .contains("exceeded limit")
    );
    assert_eq!(
        frame.data,
        r#"{"type":"failure","code":"Internal","message":"internal server error"}"#
    );
    assert!(f_err.on_next(None).is_none());

    // Shutdown on active stream -> terminal Unavailable failure, no log error, no further frames
    let mut f_shut = SseFramer::new();
    let frame = f_shut.on_shutdown().expect("active stream emits shutdown");
    assert!(frame.is_terminal);
    assert!(frame.log_error.is_none());
    assert!(f_shut.is_finished());
    assert_eq!(
        frame.data,
        r#"{"type":"failure","code":"Unavailable","message":"service unavailable"}"#
    );
    assert!(f_shut.on_shutdown().is_none());
    assert!(f_shut.on_next(None).is_none());
}

#[test]
fn mutation_coverage_edge_cases_in_request_and_bounded_serializer() {
    // HTTP-01 / HTTP-02: even if a router registers empty or slash-containing keys, lookup_procedure
    // rejects empty segments and extra/encoded slashes.
    let mut pathological = HashMap::new();
    pathological.insert(
        "".into(),
        Procedure::new(ProcedureKind::Query, |_: (), _| noop_stream()),
    );
    pathological.insert(
        "a/b".into(),
        Procedure::new(ProcedureKind::Query, |_: (), _| noop_stream()),
    );
    let pathological = Procedures::new(pathological, Arc::new(State::default()));
    assert!(lookup_procedure("/rspc", "/rspc/", &pathological).is_none());
    assert!(lookup_procedure("/rspc", "/rspc/a/b", &pathological).is_none());
    assert!(lookup_procedure("/rspc", "/rspc/a%2Fb", &pathological).is_none());

    let procs = sample_procedures();

    // IN-05: Content-Length exactly equal to limit is accepted into ReadBody (not rejected as 413).
    let parts = req_parts(
        Method::POST,
        "/rspc/users.create",
        &[
            ("Content-Type", "application/json"),
            ("Content-Length", "8224"),
        ],
    );
    match evaluate_head("/rspc", &parts, &procs, 32) {
        HeadDecision::ReadBody { body, .. } => assert_eq!(body.limit(), 32 + 8192),
        _ => panic!("expected ReadBody for exact Content-Length == limit"),
    }

    // IN-02: empty `input=` parameter normalizes to `"null"` and ignores other params.
    let parts = req_parts(Method::GET, "/rspc/users.get?foo=bar&input=&baz=1", &[]);
    match evaluate_head("/rspc", &parts, &procs, 1024) {
        HeadDecision::Ready { raw_json, .. } => assert_eq!(raw_json, "null"),
        _ => panic!("expected Ready for empty input="),
    }

    // IN-02: valid percent-encoded GET input covering digits (`0`-`9`), lowercase hex (`a`-`f`),
    // uppercase hex (`A`-`F`), multi-byte UTF-8, and `+` as space at offsets > 2.
    let parts = req_parts(
        Method::GET,
        "/rspc/users.get?ignore=1&input=%7b%22msg%22%3A%22a+b%30%39%c3%a9%C3%A9%2B%22%7D",
        &[],
    );
    match evaluate_head("/rspc", &parts, &procs, 1024) {
        HeadDecision::Ready { raw_json, .. } => {
            assert_eq!(raw_json, "{\"msg\":\"a b09éé+\"}");
        }
        _ => panic!("expected Ready for valid percent-encoded GET input"),
    }

    // Bounded serializer: a non-limit Serialize error under a response limit reports the real
    // serializer error rather than falsely claiming the limit was exceeded.
    let mut c = UnaryCollector::with_response_limit(Some(1024));
    let mut fail_ser = FailingSerialize;
    let UnaryStep::Respond {
        response,
        log_error,
        ..
    } = c.on_next(Some(Ok(DynOutput::new_serialize(&mut fail_ser))))
    else {
        panic!("expected Respond");
    };
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let msg = log_error.expect("serializer error should be logged");
    assert!(
        msg.contains("TOP_SECRET_SER_ERR"),
        "expected serializer error detail, got: {msg}"
    );
    assert!(
        !msg.contains("exceeded limit"),
        "serializer error must not be misclassified as limit exceeded: {msg}"
    );
}

struct BearerToken(String);
impl CallContext for BearerToken {
    const KEY: &'static str = "auth";

    fn parse(raw: &str) -> Result<Self, &'static str> {
        if raw.contains(' ') {
            return Err("token must not contain spaces");
        }
        Ok(Self(raw.to_owned()))
    }
}

struct CsrfSecret(String);
impl CallContext for CsrfSecret {
    const KEY: &'static str = "csrf";
    // SENSITIVE defaults to true, but when mapped via `.header(...)` it is NOT an auth scheme.

    fn parse(raw: &str) -> Result<Self, &'static str> {
        if raw == "panic!" {
            panic!("TOP_SECRET_PARSER_PANIC");
        }
        if raw == "bad" {
            return Err("invalid csrf token");
        }
        Ok(Self(raw.to_owned()))
    }
}

struct ApiKeyToken(String);
impl CallContext for ApiKeyToken {
    const KEY: &'static str = "apiKey";

    fn parse(raw: &str) -> Result<Self, &'static str> {
        if raw.starts_with("sk_") {
            Ok(Self(raw.to_owned()))
        } else {
            Err("invalid api key")
        }
    }
}

struct TenantId(String);
impl CallContext for TenantId {
    const KEY: &'static str = "tenantId";
    const SENSITIVE: bool = false;

    fn parse(raw: &str) -> Result<Self, &'static str> {
        Ok(Self(raw.to_owned()))
    }
}

struct KebabTenantId(#[allow(dead_code)] String);
impl CallContext for KebabTenantId {
    const KEY: &'static str = "tenant-id";
    const SENSITIVE: bool = false;

    fn parse(raw: &str) -> Result<Self, &'static str> {
        Ok(Self(raw.to_owned()))
    }
}

struct ConflictingTenant(#[allow(dead_code)] String);
impl CallContext for ConflictingTenant {
    const KEY: &'static str = "tenantId";
    const SENSITIVE: bool = false;

    fn parse(raw: &str) -> Result<Self, &'static str> {
        Ok(Self(raw.to_owned()))
    }
}

#[test]
fn ctx_03_04_05_and_middleware_error_sans_io() {
    // HeaderMapLookup: Missing, Single, Duplicate, InvalidBytes (CTX-03)
    let mut map = HeaderMap::new();
    assert!(matches!(
        HeaderMapLookup(&map).lookup_header("authorization"),
        HeaderLookupResult::Missing
    ));

    map.insert("authorization", HeaderValue::from_static("Bearer abc"));
    assert!(matches!(
        HeaderMapLookup(&map).lookup_header("authorization"),
        HeaderLookupResult::Single("Bearer abc")
    ));

    map.append("authorization", HeaderValue::from_static("Bearer def"));
    assert!(matches!(
        HeaderMapLookup(&map).lookup_header("authorization"),
        HeaderLookupResult::Duplicate
    ));

    let mut invalid_map = HeaderMap::new();
    invalid_map.insert("x-raw", HeaderValue::from_bytes(&[0xff, 0xfe]).unwrap());
    assert!(matches!(
        HeaderMapLookup(&invalid_map).lookup_header("x-raw"),
        HeaderLookupResult::InvalidBytes
    ));

    // Default kebab-case naming for non-sensitive keys, normalizing '_' and '.' to '-'.
    assert_eq!(default_header_name("tenantId"), "x-rspc-ctx-tenant-id");
    assert_eq!(default_header_name("tenant-id"), "x-rspc-ctx-tenant-id");
    assert_eq!(default_header_name("org_id"), "x-rspc-ctx-org-id");
    assert_eq!(default_header_name("acme.tenant"), "x-rspc-ctx-acme-tenant");
    assert_eq!(
        default_header_name("acme.TenantId"),
        "x-rspc-ctx-acme-tenant-id"
    );
    assert_eq!(default_header_name("a-B"), "x-rspc-ctx-a-b");

    // Distinct keys whose default headers normalize to the same wire header collide cleanly.
    let mut colliding_default_procs = HashMap::new();
    colliding_default_procs.insert(
        "collide".into(),
        Procedure::new_with_context(
            ProcedureKind::Query,
            vec![
                ContextEntry::of::<TenantId>(false),
                ContextEntry::of::<KebabTenantId>(false),
            ],
            |_: (), _, _| noop_stream(),
        ),
    );
    let colliding_default_procs =
        Procedures::new(colliding_default_procs, Arc::new(State::default()));
    assert!(matches!(
        HttpContext::new().bind(colliding_default_procs),
        Err(HttpContextError::HeaderCollision {
            header,
            first_key: "tenant-id",
            second_key: "tenantId",
        }) if header == "x-rspc-ctx-tenant-id"
    ));

    // Sensitive key must be explicitly mapped.
    let mut sensitive_procs = HashMap::new();
    sensitive_procs.insert(
        "secret".into(),
        Procedure::new_with_context(
            ProcedureKind::Query,
            vec![ContextEntry::of::<BearerToken>(true)],
            |_: (), _, _| noop_stream(),
        ),
    );
    let sensitive_procs = Procedures::new(sensitive_procs, Arc::new(State::default()));
    assert!(matches!(
        HttpContext::new().bind(sensitive_procs.clone()),
        Err(HttpContextError::SensitiveContextUnmapped { key: "auth", .. })
    ));

    // Invalid/reserved header names, duplicate mappings, collisions, unused mappings, conflicts.
    assert!(matches!(
        HttpContext::new()
            .header::<BearerToken>("X-Bad-Upper")
            .bind(sensitive_procs.clone()),
        Err(HttpContextError::InvalidHeaderName { key: "auth", .. })
    ));
    for reserved in ["cookie", "x-rspc-custom", "sec-fetch-mode", "content-type"] {
        assert!(matches!(
            HttpContext::new()
                .header::<BearerToken>(reserved)
                .bind(sensitive_procs.clone()),
            Err(HttpContextError::ReservedHeaderName { key: "auth", .. })
        ));
    }
    assert!(matches!(
        HttpContext::new()
            .bearer::<BearerToken>()
            .bearer::<BearerToken>()
            .bind(sensitive_procs.clone()),
        Err(HttpContextError::DuplicateKeyMapping { key: "auth" })
    ));
    assert!(matches!(
        HttpContext::new()
            .bearer::<BearerToken>()
            .header::<TenantId>("x-tenant-id")
            .bind(sensitive_procs.clone()),
        Err(HttpContextError::UnusedMapping {
            key: "tenantId",
            ..
        })
    ));

    let mut multi_procs = HashMap::new();
    multi_procs.insert(
        "op".into(),
        Procedure::new_with_context(
            ProcedureKind::Query,
            vec![
                ContextEntry::of::<BearerToken>(true),
                ContextEntry::of::<CsrfSecret>(true),
                ContextEntry::of::<ApiKeyToken>(false),
                ContextEntry::of::<TenantId>(false),
            ],
            |_: (), _, _| noop_stream(),
        ),
    );
    let multi_procs = Procedures::new(multi_procs, Arc::new(State::default()));

    assert!(matches!(
        HttpContext::new()
            .bearer::<BearerToken>()
            .header::<CsrfSecret>("x-same")
            .header::<ApiKeyToken>("x-same")
            .bind(multi_procs.clone()),
        Err(HttpContextError::HeaderCollision {
            first_key: "apiKey",
            second_key: "csrf",
            ..
        })
    ));
    assert!(matches!(
        HttpContext::new()
            .bearer::<BearerToken>()
            .header::<CsrfSecret>("x-csrf-token")
            .api_key::<ApiKeyToken>("x-api-key")
            .header::<ConflictingTenant>("x-tenant-id")
            .bind(multi_procs.clone()),
        Err(HttpContextError::ConflictingContextType {
            key: "tenantId",
            ..
        })
    ));

    let routes = HttpContext::new()
        .bearer::<BearerToken>()
        .header::<CsrfSecret>("x-csrf-token")
        .api_key::<ApiKeyToken>("x-api-key")
        .include_uploads(true)
        .bind(multi_procs)
        .unwrap();
    let mapping = routes.mapping();
    let proc = routes.procedures().get("op").unwrap();

    assert_eq!(mapping.binding("auth").unwrap().scheme, HttpScheme::Bearer);
    assert_eq!(mapping.binding("csrf").unwrap().scheme, HttpScheme::Header);
    assert_eq!(
        mapping.binding("apiKey").unwrap().scheme,
        HttpScheme::ApiKey
    );
    assert_eq!(mapping.header_for("tenantId"), Some("x-rspc-ctx-tenant-id"));

    // CORS allow-list includes content-type, all mapped headers, and x-rspc-upload.
    let cors_headers = routes.request_headers();
    for expected in [
        "content-type",
        "authorization",
        "x-csrf-token",
        "x-api-key",
        "x-rspc-ctx-tenant-id",
        RSPC_UPLOAD_HEADER,
    ] {
        assert!(
            cors_headers.contains(&HeaderName::from_bytes(expected.as_bytes()).unwrap()),
            "missing CORS header {expected}"
        );
    }

    // Missing Bearer -> 401 Unauthorized (BadContext).
    let mut headers = HeaderMap::new();
    headers.insert("x-csrf-token", HeaderValue::from_static("ok"));
    let (resp, log_err) = mapping.prepare(proc, &headers).err().unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    assert!(log_err.is_none());
    assert_eq!(
        parse_json(&resp),
        json!({
            "type": "failure",
            "code": "BadContext",
            "reason": "missing",
            "key": "auth",
            "message": "missing required context 'auth'"
        })
    );

    // Non-Bearer Authorization -> 401 Unauthorized.
    headers.insert("authorization", HeaderValue::from_static("Basic abc"));
    let (resp, _) = mapping.prepare(proc, &headers).err().unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(parse_json(&resp)["reason"], "invalid");

    // Duplicate Bearer -> 400 Bad Request (malformed request, not auth challenge).
    headers.insert("authorization", HeaderValue::from_static("Bearer tok1"));
    headers.append("authorization", HeaderValue::from_static("Bearer tok2"));
    let (resp, _) = mapping.prepare(proc, &headers).err().unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(parse_json(&resp)["reason"], "duplicate");

    // Case-insensitive "bEaReR " prefix stripped; SENSITIVE non-auth `.header()` missing/invalid
    // returns 400 Bad Request (NOT 401!).
    let mut csrf_missing = HeaderMap::new();
    csrf_missing.insert("authorization", HeaderValue::from_static("bEaReR tok_123"));
    let (resp, _) = mapping.prepare(proc, &csrf_missing).err().unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(parse_json(&resp)["key"], "csrf");
    assert_eq!(parse_json(&resp)["reason"], "missing");

    csrf_missing.insert("x-csrf-token", HeaderValue::from_static("bad"));
    let (resp, _) = mapping.prepare(proc, &csrf_missing).err().unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(parse_json(&resp)["key"], "csrf");
    assert_eq!(parse_json(&resp)["reason"], "invalid");

    // ApiKey invalid -> 401 Unauthorized.
    let mut bad_api_key = HeaderMap::new();
    bad_api_key.insert("authorization", HeaderValue::from_static("Bearer tok_123"));
    bad_api_key.insert("x-csrf-token", HeaderValue::from_static("good"));
    bad_api_key.insert("x-api-key", HeaderValue::from_static("nope"));
    let (resp, _) = mapping.prepare(proc, &bad_api_key).err().unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(parse_json(&resp)["key"], "apiKey");
    assert_eq!(parse_json(&resp)["reason"], "invalid");

    // Parser panic -> 500 Internal with log detail and NO secret leak.
    let mut panic_headers = HeaderMap::new();
    panic_headers.insert("authorization", HeaderValue::from_static("Bearer tok_123"));
    panic_headers.insert("x-csrf-token", HeaderValue::from_static("panic!"));
    let (resp, log_err) = mapping.prepare(proc, &panic_headers).err().unwrap();
    assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(log_err.unwrap().contains("TOP_SECRET_PARSER_PANIC"));
    assert!(!String::from_utf8_lossy(resp.body()).contains("TOP_SECRET"));

    // Valid request succeeds and extracts typed values via `extract_arg`.
    let mut ok_headers = HeaderMap::new();
    ok_headers.insert("authorization", HeaderValue::from_static("bEaReR raw_tok"));
    ok_headers.insert("x-csrf-token", HeaderValue::from_static("good"));
    ok_headers.insert("x-api-key", HeaderValue::from_static("sk_live"));
    ok_headers.insert("x-rspc-ctx-tenant-id", HeaderValue::from_static("acme"));
    let (auth, csrf, api, tenant): (
        BearerToken,
        CsrfSecret,
        Option<ApiKeyToken>,
        Option<TenantId>,
    ) = mapping.extract_arg(&ok_headers).unwrap();
    assert_eq!(auth.0, "raw_tok");
    assert_eq!(csrf.0, "good");
    assert_eq!(api.unwrap().0, "sk_live");
    assert_eq!(tenant.unwrap().0, "acme");

    // apply_context_headers (CTX-05): private, no-store + Vary on GET, no Vary on POST
    let contexts = vec![
        ContextEntry::of::<BearerToken>(true),
        ContextEntry::of::<TenantId>(false),
    ];
    let mut get_headers = HeaderMap::new();
    get_headers.insert(
        header::VARY,
        HeaderValue::from_static("Origin, Authorization"),
    );
    apply_context_headers(&mut get_headers, &Method::GET, mapping, &contexts);
    assert_eq!(
        get_headers[header::CACHE_CONTROL],
        JSON_PRIVATE_CACHE_CONTROL
    );
    assert_eq!(
        get_headers[header::VARY],
        "Origin, Authorization, x-rspc-ctx-tenant-id"
    );

    let mut post_headers = HeaderMap::new();
    apply_context_headers(&mut post_headers, &Method::POST, mapping, &contexts);
    assert_eq!(
        post_headers[header::CACHE_CONTROL],
        JSON_PRIVATE_CACHE_CONTROL
    );
    assert!(post_headers.get(header::VARY).is_none());

    // apply_context_sse_headers (Probe 13): private, no-store, no-transform + Vary on GET
    let mut sse_get = HeaderMap::new();
    apply_sse_headers(&mut sse_get);
    apply_context_sse_headers(&mut sse_get, &Method::GET, mapping, &contexts);
    assert_eq!(sse_get[header::CACHE_CONTROL], SSE_PRIVATE_CACHE_CONTROL);
    assert_eq!(sse_get["x-accel-buffering"], SSE_X_ACCEL_BUFFERING);
    assert_eq!(sse_get[header::VARY], "authorization, x-rspc-ctx-tenant-id");

    let mut sse_post = HeaderMap::new();
    apply_sse_headers(&mut sse_post);
    apply_context_sse_headers(&mut sse_post, &Method::POST, mapping, &contexts);
    assert_eq!(sse_post[header::CACHE_CONTROL], SSE_PRIVATE_CACHE_CONTROL);
    assert!(sse_post.get(header::VARY).is_none());

    // middleware_error in UnaryCollector, handle_immediate_error, and SseFramer
    let mut collector = UnaryCollector::new();
    let mw_err = ProcedureError::Middleware(
        ResolverError::from_value(DomainErr { code: "FORBIDDEN" }).with_status(403),
    );
    let UnaryStep::Respond {
        response,
        log_error,
        ..
    } = collector.on_next(Some(Err(mw_err)))
    else {
        panic!("expected Respond");
    };
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(log_error.is_none());
    assert_eq!(
        parse_json(&response),
        json!({ "type": "middleware_error", "error": { "code": "FORBIDDEN" } })
    );

    // Middleware error with status >= 500 becomes 500 Internal with log detail and no leak
    let (resp, log_err) = handle_immediate_error(ProcedureError::Middleware(
        ResolverError::from_value(DomainErr { code: "SECRET_500" }).with_status(502),
    ));
    assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(log_err.unwrap().contains("502"));
    assert!(!String::from_utf8_lossy(resp.body()).contains("SECRET_500"));

    // SseFramer terminal middleware_error frame (and >=500 -> Internal)
    let mut framer = SseFramer::new();
    let frame = framer
        .on_next(Some(Err(ProcedureError::Middleware(
            ResolverError::from_value(DomainErr { code: "EXPIRED" }).with_status(401),
        ))))
        .unwrap();
    assert!(frame.is_terminal);
    assert!(frame.log_error.is_none());
    assert_eq!(
        frame.data,
        r#"{"type":"middleware_error","error":{"code":"EXPIRED"}}"#
    );
    assert!(framer.on_next(None).is_none());

    let mut framer_500 = SseFramer::new();
    let frame = framer_500
        .on_next(Some(Err(ProcedureError::Middleware(
            ResolverError::from_value(DomainErr { code: "SECRET" }).with_status(500),
        ))))
        .unwrap();
    assert!(frame.is_terminal);
    assert!(frame.log_error.is_some());
    assert_eq!(
        frame.data,
        r#"{"type":"failure","code":"Internal","message":"internal server error"}"#
    );
}

#[cfg(feature = "typescript")]
#[test]
fn http_plan_exports_resolved_typescript_and_manifest() {
    use std::convert::Infallible;

    use rspc::{Procedure as RspcProcedure, Router, Typescript, middleware::Layer};

    let router = Router::<()>::new().procedure(
        "protected",
        RspcProcedure::builder::<Infallible>()
            .with(Layer::map(
                |(), (_auth, _tenant): (BearerToken, Option<TenantId>)| async move {
                    Ok::<(), Infallible>(())
                },
            ))
            .query(|_, _: ()| async move { Ok("ok") }),
    );
    let plan = HttpContext::new()
        .bearer::<BearerToken>()
        .header::<TenantId>("x-tenant-id")
        .compile(router.compile().unwrap())
        .unwrap();

    let ts = plan.export_typescript(&Typescript::default()).unwrap();
    assert!(
        ts.contains(r#"context: { auth: "secret"; tenantId?: "public" }"#),
        "ts was:\n{ts}"
    );
    assert!(
        ts.contains(r#"auth: {"bearer":true,"http":"authorization","secret":true}"#),
        "ts was:\n{ts}"
    );
    assert!(
        ts.contains(r#"tenantId: {"http":"x-tenant-id","secret":false}"#),
        "ts was:\n{ts}"
    );

    let manifest = plan.export_manifest(&Typescript::default()).unwrap();
    assert!(
        manifest.contains(r#""http": "authorization""#)
            || manifest.contains(r#""http":"authorization""#),
        "manifest was:\n{manifest}"
    );
    assert!(
        manifest.contains(r#""bearer": true"#) || manifest.contains(r#""bearer":true"#),
        "manifest was:\n{manifest}"
    );
}

#[test]
fn mutation_change_survives_data_envelope_limit() {
    use rspc_procedure::{ProcedureKind, StreamFreshness, freshness::Deps};

    let collect = |limit| {
        let deps = Deps::new();
        rspc_procedure::freshness::__private::push_static_write(&deps, "Me/Profile".into());
        let fresh = StreamFreshness {
            deps,
            runtime: None,
            max_age: None,
        };
        let mut collector = UnaryCollector::with_response_limit(limit).with_freshness(
            ProcedureKind::Mutation,
            Some(fresh),
            None,
        );
        let mut data = "updated";
        let result = collector.on_next(Some(Ok(DynOutput::new_serialize(&mut data))));
        let result = if matches!(result, UnaryStep::PollEnd) {
            collector.on_next(None)
        } else {
            result
        };
        let UnaryStep::Respond { response, .. } = result else {
            panic!("expected response")
        };
        response
    };
    let response = collect(None);
    assert_eq!(
        parse_json(&response),
        json!({"type":"ok","data":"updated","change":{"tags":["Me/Profile"]}})
    );
    // LIM-02 bounds the procedure data envelope; bounded `change` metadata is exempt so
    // committed writes stay visible to clients even when data hits the response limit.
    let base_len = br#"{"type":"ok","data":"updated"}"#.len();
    assert_eq!(collect(Some(base_len)).status(), StatusCode::OK);
    let exceeded = collect(Some(base_len - 1));
    assert_eq!(exceeded.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        parse_json(&exceeded)["change"],
        json!({"tags":["Me/Profile"]})
    );
}

#[test]
fn sfm_04_reserves_base_bytes_and_counts_only_complete_entries() {
    use rspc_http::{DEFAULT_REFRESH_OUTPUT_LIMIT, RefreshBudget, apply_refreshed};

    let base = br#"{"type":"ok","data":1,"change":{"tags":["T/Q"]}}"#;
    let entry = |index: u8| format!(r#"{{"index":{index},"data":null}}"#);
    let first = base.len() + r#","refreshed":[{"index":31,"data":null}]"#.len();
    let mut budget = RefreshBudget::new(base.len(), None, DEFAULT_REFRESH_OUTPUT_LIMIT);
    assert_eq!(budget.remaining(), DEFAULT_REFRESH_OUTPUT_LIMIT);
    assert!(budget.push(entry(31)));
    assert_eq!(
        budget.remaining(),
        DEFAULT_REFRESH_OUTPUT_LIMIT - (first - base.len())
    );
    assert!(budget.push(entry(0)));
    let remaining = budget.remaining();
    let mut response = Response::new(base.to_vec());
    apply_refreshed(&mut response, budget);
    assert_eq!(
        remaining,
        DEFAULT_REFRESH_OUTPUT_LIMIT - (response.body().len() - base.len())
    );
    assert_eq!(
        parse_json(&response)["refreshed"],
        json!([{"index":31,"data":null},{"index":0,"data":null}])
    );
    assert_eq!(response.headers()["cache-control"], "private, no-store");
    for limit in [first - 1, first] {
        let mut response = Response::new(base.to_vec());
        let mut budget = RefreshBudget::new(base.len(), Some(limit), DEFAULT_REFRESH_OUTPUT_LIMIT);
        assert_eq!(budget.push(entry(31)), limit == first);
        apply_refreshed(&mut response, budget);
        if limit < first {
            assert_eq!(response.body(), base);
        } else {
            assert_eq!(response.body().len(), first);
        }
    }
}

#[test]
fn sfm_02_matching_deduplicates_exact_input_shapes() {
    use rspc_procedure::{ProcedurePolicy, freshness::ChangeEvent};
    let mut procedures = sample_procedures();
    procedures.insert(
        "list".into(),
        Procedure::new(ProcedureKind::Query, |_, _| noop_stream()).with_policy(ProcedurePolicy {
            single_flight: Some(true),
            ..Default::default()
        }),
    );
    procedures.insert(
        "write".into(),
        Procedure::new(ProcedureKind::Mutation, |_, _| noop_stream()).with_policy(
            ProcedurePolicy {
                single_flight: Some(true),
                ..Default::default()
            },
        ),
    );
    let parts = req_parts(
        Method::POST,
        "/rpc/write",
        &[("content-type", "application/json")],
    );
    let HeadDecision::ReadBody { mut body, .. } =
        evaluate_head("/rpc", &parts, &procedures, DEFAULT_BODY_LIMIT)
    else {
        panic!("expected body")
    };
    body.push(
        br#"{"input":null,"refresh":[
        {"path":["list"],"input":{"limit":null,"done":false},"tags":["T/List"]},
        {"path":["list"],"input":{"done":false},"tags":["T/List"]},
        {"path":["list"],"input":{"done":false,"limit":null},"tags":["T/List"]}
    ]}"#,
    )
    .unwrap();
    let post = body.finish().unwrap();
    let change = ChangeEvent {
        scope: None,
        from: None,
        rev: None,
        tags: vec!["T/List".into()],
        evict: vec![],
    };
    let matched: Vec<_> =
        rspc_http::matching_candidates(&post.candidates, Some(&change), &procedures)
            .map(|c| c.index)
            .collect();
    assert_eq!(matched, [0, 1]);
}

#[test]
fn freshness_unary_collector_headers_and_exact_sfm_tag_classification() {
    use rspc_http::{CandidateAction, classify_candidate};
    use rspc_procedure::{
        ProcedureKind, ProcedurePolicy, StreamFreshness,
        freshness::{ChangeEvent, Deps, QueryFreshness},
    };

    let deps = Deps::with_context(32, None);
    rspc_procedure::freshness::__private::bind_scope(
        &deps,
        rspc_procedure::freshness::FreshnessScope::new("tenant:acme").unwrap(),
    );
    let fresh = StreamFreshness {
        deps,
        runtime: None,
        max_age: Some(std::time::Duration::from_secs(15)),
    };
    let mut c = UnaryCollector::new().with_freshness(ProcedureKind::Query, Some(fresh), None);
    let mut data = json!({ "ok": true });
    assert!(matches!(
        c.on_next(Some(Ok(DynOutput::new_serialize(&mut data)))),
        UnaryStep::PollEnd
    ));
    let UnaryStep::Respond {
        response: resp_a,
        fresh: fresh_a,
        ..
    } = c.on_next(None)
    else {
        panic!("expected Respond");
    };

    let fresh_meta: QueryFreshness = *fresh_a.expect("fresh metadata should be returned");
    assert!(!fresh_meta.etag.is_empty());
    assert!(
        resp_a.headers().get(header::ETAG).is_none(),
        "default no-store responses must not emit a data-only HTTP ETag header"
    );
    assert_eq!(
        resp_a.headers()[header::CACHE_CONTROL],
        JSON_PRIVATE_CACHE_CONTROL
    );

    // SFM classify_candidate: an untagged query (no candidate tags and no static reads) MUST NOT
    // match an unrelated tagged mutation change.
    let mut procedures = sample_procedures();
    procedures.insert(
        "write".into(),
        Procedure::new(ProcedureKind::Mutation, |_, _| noop_stream()).with_policy(
            ProcedurePolicy {
                single_flight: Some(true),
                ..Default::default()
            },
        ),
    );
    let parts = req_parts(
        Method::POST,
        "/rpc/write",
        &[("content-type", "application/json")],
    );
    let HeadDecision::ReadBody { mut body, .. } =
        evaluate_head("/rpc", &parts, &procedures, DEFAULT_BODY_LIMIT)
    else {
        panic!("expected body");
    };
    body.push(
        br#"{"input":null,"refresh":[{"path":["users","get"],"input":null},{"path":["users","get"],"input":1,"tags":["AppTag/Other"]}]}"#,
    )
    .unwrap();
    let post = body.finish().unwrap();
    let untagged = &post.candidates[0];
    let other_tagged = &post.candidates[1];
    let change = ChangeEvent {
        scope: Some("tenant:acme".into()),
        from: Some("ep1:0".into()),
        rev: Some("ep1:1".into()),
        tags: vec!["AppTag/Todos".into()],
        evict: vec![],
    };
    assert_eq!(
        classify_candidate(untagged, Some(&change), &procedures),
        CandidateAction::Ignore
    );
    assert_eq!(
        classify_candidate(other_tagged, Some(&change), &procedures),
        CandidateAction::Ignore
    );
    // Wildcard `"*"` mutation tag matches tagged candidates.
    let wildcard_change = ChangeEvent {
        tags: vec!["*".into()],
        ..change.clone()
    };
    assert_eq!(
        classify_candidate(other_tagged, Some(&wildcard_change), &procedures),
        CandidateAction::Refresh
    );
}

#[test]
fn resume_01_to_06_headers_validation_and_sse_framing() {
    use rspc_http::{
        SSE_PRIVATE_CACHE_CONTROL, apply_resumable_headers, apply_resumable_sse_headers,
        extract_last_event_id,
    };

    fn headers(values: &[&[u8]]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for value in values {
            map.append("Last-Event-ID", HeaderValue::from_bytes(value).unwrap());
        }
        map
    }

    // An absent header is allowed on any procedure; a valid one only on a resumable procedure.
    assert_eq!(extract_last_event_id(&headers(&[]), false).unwrap(), None);
    assert_eq!(extract_last_event_id(&headers(&[]), true).unwrap(), None);
    let valid: &[u8] = b"tenant_1:seq-42/a.b~c+d=e";
    assert_eq!(
        extract_last_event_id(&headers(&[valid]), true)
            .unwrap()
            .as_deref()
            .map(str::as_bytes),
        Some(valid)
    );

    // Misplaced, duplicate, malformed, oversized and non-UTF-8 headers are `400 BadInput`.
    let too_long = "x".repeat(rspc_procedure::MAX_EVENT_ID_BYTES + 1);
    let rejected: [(&[&[u8]], bool); 9] = [
        (&[valid], false),
        (&[b"1", b"2"], true),
        (&[b""], true),
        (&[b" 1"], true),
        (&[b"1 "], true),
        (&[b"1,2"], true),
        (&[b"a;b"], true),
        (&[too_long.as_bytes()], true),
        (&[&[0xff]], true),
    ];
    for (values, resumable) in rejected {
        let resp = extract_last_event_id(&headers(values), resumable).unwrap_err();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{values:?}");
        assert_eq!(parse_json(&resp)["code"], "BadInput");
        // The fixed diagnostic never echoes the header value.
        let body = String::from_utf8_lossy(resp.body());
        for value in values.iter().filter(|value| value.len() > 1) {
            assert!(!body.contains(&*String::from_utf8_lossy(value)));
        }
    }

    // Resumable JSON and SSE responses are private, and vary on `Last-Event-ID` for `GET` only.
    for (method, vary) in [(Method::GET, Some("Last-Event-ID")), (Method::POST, None)] {
        let mut json = HeaderMap::new();
        apply_resumable_headers(&mut json, &method);
        assert_eq!(json[header::CACHE_CONTROL], JSON_PRIVATE_CACHE_CONTROL);
        let mut sse = HeaderMap::new();
        apply_sse_headers(&mut sse);
        apply_resumable_sse_headers(&mut sse, &method);
        assert_eq!(sse[header::CACHE_CONTROL], SSE_PRIVATE_CACHE_CONTROL);
        for map in [json, sse] {
            assert_eq!(map.get(header::VARY).map(|v| v.to_str().unwrap()), vary);
        }
    }
    let mut merged = HeaderMap::new();
    merged.insert(header::VARY, HeaderValue::from_static("authorization"));
    apply_resumable_headers(&mut merged, &Method::GET);
    assert_eq!(merged[header::VARY], "authorization, Last-Event-ID");

    fn wire(framer: &mut SseFramer, event_id: Option<&str>) -> String {
        let mut value = 10u32;
        let item = DynOutput::new_serialize(&mut value).with_event_id(event_id);
        String::from_utf8(framer.on_next(Some(Ok(item))).unwrap().into_sse_bytes()).unwrap()
    }
    let new_framer = || SseFramer::with_frame_limit(Some(DEFAULT_RESPONSE_LIMIT)).resumable(true);

    // `id:` precedes `data:` for tracked items and is omitted for untracked items and `done`.
    let mut framer = new_framer();
    assert_eq!(
        wire(&mut framer, Some("ev-1")),
        "id: ev-1\ndata: {\"type\":\"ok\",\"data\":10}\n\n"
    );
    assert_eq!(
        wire(&mut framer, None),
        "data: {\"type\":\"ok\",\"data\":10}\n\n"
    );
    assert_eq!(
        String::from_utf8(framer.on_next(None).unwrap().into_sse_bytes()).unwrap(),
        "data: {\"type\":\"done\"}\n\n"
    );

    // An invalid emitted event ID becomes a terminal Internal frame without an `id:` line.
    let mut bad_framer = new_framer();
    let bad_wire = wire(&mut bad_framer, Some("bad\nid"));
    assert!(!bad_wire.contains("id:"));
    assert!(bad_wire.contains(r#""code":"Internal""#));
    assert!(bad_framer.on_next(None).is_none());
}

#[test]
fn mapping_rejects_invalid_keys_that_only_a_file_route_declares() {
    struct Colon;
    impl CallContext for Colon {
        const KEY: &'static str = "bad:key";
        const SENSITIVE: bool = false;
        fn parse(_: &str) -> Result<Self, &'static str> {
            Ok(Self)
        }
    }

    let err = HttpContext::new()
        .include_context::<Colon>()
        .build_mapping()
        .unwrap_err();
    assert!(matches!(
        err,
        HttpContextError::InvalidKey { key: "bad:key", .. }
    ));
}

#[test]
fn http_cache_directive_helpers_and_vary_merging() {
    use rspc_http::{
        append_vary, extract_if_none_match, is_cache_directive_header, response_is_http_cacheable,
        strip_cache_directive_headers,
    };

    for directive in [
        "Cache-Control",
        "cache-control",
        "CDN-Cache-Control",
        "Cloudflare-CDN-Cache-Control",
        "Vercel-CDN-Cache-Control",
        "Surrogate-Control",
        "Expires",
        "X-Accel-Expires",
        "Edge-Control",
    ] {
        assert!(is_cache_directive_header(directive), "{directive}");
    }
    for non_directive in [
        "-cdn-cache-control",
        "Surrogate-Key",
        "Cache-Tag",
        "Vary",
        "ETag",
        "Content-Type",
        "X-Custom",
    ] {
        assert!(!is_cache_directive_header(non_directive), "{non_directive}");
    }

    // strip_cache_directive_headers removes every directive family and preserves tags/Vary.
    let mut headers = HeaderMap::new();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("public"));
    headers.insert("cdn-cache-control", HeaderValue::from_static("max-age=60"));
    headers.insert(
        "cloudflare-cdn-cache-control",
        HeaderValue::from_static("max-age=60"),
    );
    headers.insert("surrogate-control", HeaderValue::from_static("max-age=60"));
    headers.insert(
        header::EXPIRES,
        HeaderValue::from_static("Wed, 21 Oct 2026 07:28:00 GMT"),
    );
    headers.insert("x-accel-expires", HeaderValue::from_static("60"));
    headers.insert("edge-control", HeaderValue::from_static("max-age=60"));
    headers.insert("surrogate-key", HeaderValue::from_static("products"));
    headers.insert(header::VARY, HeaderValue::from_static("Accept-Language"));
    strip_cache_directive_headers(&mut headers);
    assert!(!headers.contains_key(header::CACHE_CONTROL));
    assert!(!headers.contains_key("cdn-cache-control"));
    assert!(!headers.contains_key("cloudflare-cdn-cache-control"));
    assert!(!headers.contains_key("surrogate-control"));
    assert!(!headers.contains_key(header::EXPIRES));
    assert!(!headers.contains_key("x-accel-expires"));
    assert!(!headers.contains_key("edge-control"));
    assert_eq!(headers["surrogate-key"], "products");
    assert_eq!(headers[header::VARY], "Accept-Language");

    // response_is_http_cacheable matrix: default no-store, Cache-Control, RFC 9213, Set-Cookie.
    let make = |pairs: &[(&str, &str)]| {
        let mut map = HeaderMap::new();
        for &(k, v) in pairs {
            map.append(
                HeaderName::from_bytes(k.as_bytes()).unwrap(),
                HeaderValue::from_str(v).unwrap(),
            );
        }
        map
    };
    for (pairs, expected) in [
        (&[("cache-control", "no-store")][..], false),
        (&[("cache-control", "private, no-store")], false),
        (&[("cache-control", "")], false),
        (&[("cache-control", "public, max-age=0, s-maxage=60")], true),
        (&[("cache-control", "no-cache")], true),
        (&[("cache-control", "private, no-cache")], true),
        (
            &[
                ("cache-control", "public, s-maxage=60"),
                ("cache-control", "no-store"),
            ],
            false,
        ),
        (
            &[
                ("cache-control", "no-store"),
                ("cdn-cache-control", "max-age=60"),
            ],
            true,
        ),
        (
            &[
                ("cache-control", "private, no-store"),
                ("cloudflare-cdn-cache-control", "max-age=60"),
            ],
            true,
        ),
        (
            &[
                ("cache-control", "no-store"),
                ("cdn-cache-control", "no-store"),
            ],
            false,
        ),
        (
            &[
                ("cache-control", "no-store"),
                ("surrogate-control", "max-age=60"),
            ],
            true,
        ),
        (
            &[
                ("cache-control", "no-store"),
                ("surrogate-control", "no-store"),
            ],
            false,
        ),
        (
            &[("cache-control", "no-store"), ("x-accel-expires", "60")],
            true,
        ),
        (
            &[("cache-control", "no-store"), ("x-accel-expires", "0")],
            false,
        ),
        (
            &[("cache-control", "no-store"), ("x-accel-expires", "off")],
            false,
        ),
        (
            &[
                ("cache-control", "no-store"),
                ("edge-control", "max-age=60"),
            ],
            true,
        ),
        (
            &[
                ("cache-control", "no-store"),
                ("edge-control", "bypass-cache"),
            ],
            false,
        ),
        (
            &[
                ("cache-control", "no-store"),
                ("expires", "Wed, 21 Oct 2026 07:28:00 GMT"),
            ],
            false,
        ),
        (
            &[("cache-control", "no-store"), ("surrogate-key", "products")],
            false,
        ),
        (
            &[
                ("cache-control", "public, s-maxage=60"),
                ("set-cookie", "sid=1"),
            ],
            false,
        ),
    ] {
        assert_eq!(
            response_is_http_cacheable(&make(pairs)),
            expected,
            "headers: {pairs:?}"
        );
    }

    // append_vary splits comma lists, deduplicates case-insensitively, and canonicalizes `*`.
    let mut vary = HeaderMap::new();
    append_vary(&mut vary, ["Accept-Language, Accept-Encoding"]);
    append_vary(&mut vary, ["accept-language", "Origin"]);
    assert_eq!(
        vary[header::VARY],
        "Accept-Language, Accept-Encoding, Origin"
    );
    append_vary(&mut vary, ["X-Foo, *"]);
    assert_eq!(vary[header::VARY], "*");
    append_vary(&mut vary, ["Authorization"]);
    assert_eq!(vary[header::VARY], "*");

    // extract_if_none_match combines multiple headers and rejects invalid bytes.
    let mut inm = HeaderMap::new();
    assert_eq!(extract_if_none_match(&inm), None);
    inm.append(header::IF_NONE_MATCH, HeaderValue::from_static("   "));
    assert_eq!(extract_if_none_match(&inm), None);
    inm.append(header::IF_NONE_MATCH, HeaderValue::from_static(r#""a""#));
    inm.append(header::IF_NONE_MATCH, HeaderValue::from_static(r#"W/"b""#));
    assert_eq!(
        extract_if_none_match(&inm).as_deref(),
        Some(r#""a", W/"b""#)
    );
    inm.append(
        header::IF_NONE_MATCH,
        HeaderValue::from_bytes(&[0xff]).unwrap(),
    );
    assert_eq!(extract_if_none_match(&inm), None);
}

#[test]
fn if_none_match_weak_comparison_and_304_validator() {
    use rspc_http::{apply_http_cache_validator, if_none_match_matches};

    assert!(if_none_match_matches("*", "abc"));
    assert!(if_none_match_matches("  *  ", "abc"));
    assert!(if_none_match_matches(r#""abc""#, "abc"));
    assert!(if_none_match_matches(r#"W/"abc""#, "abc"));
    assert!(if_none_match_matches(r#""a,b", W/"abc", "c""#, "abc"));
    assert!(if_none_match_matches(r#""a,b", "c""#, "a,b"));
    assert!(if_none_match_matches(r#",, , "abc" , ,"#, "abc"));

    assert!(!if_none_match_matches("", "abc"));
    assert!(!if_none_match_matches("   ", "abc"));
    assert!(!if_none_match_matches("abc", "abc"));
    assert!(!if_none_match_matches(r#"w/"abc""#, "abc"));
    assert!(!if_none_match_matches(r#"W/ "abc""#, "abc"));
    assert!(!if_none_match_matches(r#""abc"#, "abc"));
    assert!(!if_none_match_matches(r#""abc" junk"#, "abc"));
    assert!(!if_none_match_matches(r#""a,b""#, "a"));
    assert!(!if_none_match_matches(r#""a,b""#, "b"));
    assert!(if_none_match_matches(r#""abc" junk, "def""#, "def"));

    let build_ok = |body: &[u8]| {
        let mut resp = Response::new(body.to_vec());
        resp.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static(JSON_CONTENT_TYPE),
        );
        resp.headers_mut()
            .insert(header::CONTENT_LENGTH, HeaderValue::from(body.len()));
        resp.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("public, max-age=0, s-maxage=60"),
        );
        resp.headers_mut()
            .insert(header::VARY, HeaderValue::from_static("Accept-Language"));
        resp.headers_mut()
            .insert("surrogate-key", HeaderValue::from_static("products"));
        resp
    };

    let body = br#"{"type":"ok","data":{"id":1},"fresh":{"tags":["A"],"etag":"deadbeef"}}"#;
    let mut r200 = build_ok(body);
    assert!(!apply_http_cache_validator(&mut r200, None));
    assert_eq!(r200.status(), StatusCode::OK);
    let etag = r200.headers()[header::ETAG].to_str().unwrap().to_owned();
    assert!(etag.starts_with("W/\"") && etag.ends_with('"'));
    assert_eq!(r200.body(), body);

    // Changing only `fresh` metadata produces a different full-body ETag.
    let body_changed_fresh =
        br#"{"type":"ok","data":{"id":1},"fresh":{"tags":["B"],"etag":"deadbeef"}}"#;
    let mut r_changed = build_ok(body_changed_fresh);
    assert!(!apply_http_cache_validator(&mut r_changed, Some(&etag)));
    assert_eq!(r_changed.status(), StatusCode::OK);
    assert_ne!(r_changed.headers()[header::ETAG].to_str().unwrap(), etag);

    // Matching If-None-Match converts to bodyless 304 keeping cache metadata and dropping content headers.
    let strong = etag.strip_prefix("W/").unwrap();
    for inm in [etag.as_str(), strong, "*"] {
        let mut r304 = build_ok(body);
        assert!(apply_http_cache_validator(&mut r304, Some(inm)), "{inm}");
        assert_eq!(r304.status(), StatusCode::NOT_MODIFIED);
        assert!(r304.body().is_empty());
        assert!(!r304.headers().contains_key(header::CONTENT_TYPE));
        assert!(!r304.headers().contains_key(header::CONTENT_LENGTH));
        assert_eq!(r304.headers()[header::ETAG], etag);
        assert_eq!(
            r304.headers()[header::CACHE_CONTROL],
            "public, max-age=0, s-maxage=60"
        );
        assert_eq!(r304.headers()[header::VARY], "Accept-Language");
        assert_eq!(r304.headers()["surrogate-key"], "products");
    }
}
