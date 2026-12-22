//! LLM transport, timeout, stream termination, and DeepSeek provider tests.

use cordis_rs::Context;
use std::sync::Arc;

#[tokio::test]
async fn llm_resilience_timeout_yields_retryable_error_chunk() {
    use cordis_rs::core_services::{LlmRequest, RetryPolicy, StreamChunk};
    use cordis_rs::plugin_ports::{TIMEOUT_PREFIX, with_llm_retry, with_llm_timeout};
    use futures::StreamExt;
    use std::sync::Arc;
    use std::time::Duration;

    // A handler that never yields a chunk.
    let hanging: cordis_rs::services::llm::StreamHandler =
        Arc::new(|_request| Box::pin(futures::stream::pending::<StreamChunk>()));
    let timed = with_llm_timeout(hanging, Duration::from_millis(5));
    let mut stream = timed(LlmRequest {
        model: "m".to_string(),
        messages: Vec::new(),
    });
    let first = stream.next().await.unwrap();
    match first {
        StreamChunk::Error(reason) => assert!(reason.starts_with(TIMEOUT_PREFIX)),
        other => panic!("expected timeout error, got {other:?}"),
    }

    // Retry decorator replays a failing handler up to the policy limit.
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = attempts.clone();
    let flaky: cordis_rs::services::llm::StreamHandler = Arc::new(move |_request| {
        let counter = counter.clone();
        let n = counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if n < 2 {
            Box::pin(futures::stream::iter(vec![StreamChunk::Error(
                "HTTP 504 gateway timeout".to_string(),
            )]))
        } else {
            // A well-formed provider yields Done after its text
            // (swarm review R8-ST01).
            Box::pin(futures::stream::iter(vec![
                StreamChunk::Text("ok".to_string()),
                StreamChunk::Done,
            ]))
        }
    });
    let policy = RetryPolicy {
        max_retries: 3,
        initial_delay_ms: 1,
        max_delay_ms: 1,
        ..Default::default()
    };
    let retried = with_llm_retry(flaky, policy);
    let chunks: Vec<_> = retried(LlmRequest {
        model: "m".to_string(),
        messages: Vec::new(),
    })
    .collect()
    .await;
    assert!(
        chunks
            .iter()
            .any(|chunk| matches!(chunk, StreamChunk::Text(text) if text == "ok"))
    );
    assert!(attempts.load(std::sync::atomic::Ordering::SeqCst) >= 3);
}

#[test]
fn llm_transport_fake_records_wire_request_without_secrets() {
    use cordis_rs::plugin_ports::{
        FakeTransport, HttpRequest, HttpResponse, LlmTransport, handler_from_transport,
    };
    use futures::StreamExt;

    let transport = FakeTransport::new();
    transport.push_response(HttpResponse::ok("hello"));
    let headers = vec![
        ("user-agent".to_string(), "deepseek-harness/1.0".to_string()),
        ("authorization".to_string(), "Bearer test-key".to_string()),
    ];
    let handler = handler_from_transport(
        std::sync::Arc::new(transport.clone()),
        "http://127.0.0.1:1234/chat/completions",
        headers,
    );
    let chunks: Vec<_> = futures::executor::block_on(async {
        handler(cordis_rs::core_services::LlmRequest {
            model: "m".to_string(),
            messages: Vec::new(),
        })
        .collect()
        .await
    });
    assert!(chunks.iter().any(|chunk| matches!(
        chunk,
        cordis_rs::core_services::StreamChunk::Text(text) if text == "hello"
    )));

    let requests = transport.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "POST");
    assert!(
        requests[0]
            .headers
            .iter()
            .any(|(key, _)| key == "user-agent")
    );
    assert!(requests[0].url.contains("127.0.0.1"));
    let _ = HttpRequest::post("x", "y"); // ensure public constructor stays usable
    let _: &dyn LlmTransport = &transport;
}

#[tokio::test]
async fn llm_transport_stream_ends_with_done_and_succeeds() {
    use cordis_rs::core_services::{LlmProvider, LlmRequest, provide_llm};
    use cordis_rs::plugin_ports::{FakeTransport, HttpResponse, handler_from_transport};

    let ctx = Context::root("llm-transport-done");
    let llm = provide_llm(&ctx).await.unwrap();
    let transport = FakeTransport::new();
    transport.push_response(HttpResponse::ok("hello"));
    let handler = handler_from_transport(
        Arc::new(transport),
        "http://127.0.0.1:1234/chat/completions",
        Vec::new(),
    );
    llm.register(LlmProvider::new("transport", "m", handler));

    let response = llm
        .stream(
            Some("transport"),
            LlmRequest {
                model: "m".to_string(),
                messages: Vec::new(),
            },
        )
        .await
        .expect("a 200 transport response must end with Done and succeed");
    assert_eq!(response.text, "hello");
    assert_eq!(response.model, "m");
}

#[test]
fn deepseek_transport_handler_sends_messages_and_redacts_key() {
    use cordis_rs::plugin_ports::{
        DeepSeekConfig, FakeTransport, HttpResponse, handler_with_transport,
    };
    use futures::StreamExt;

    let transport = FakeTransport::new();
    transport.push_response(HttpResponse::ok("answer"));
    let handler = handler_with_transport(
        &DeepSeekConfig::default(),
        "super-secret-key",
        std::sync::Arc::new(transport.clone()),
    );
    let request = cordis_rs::core_services::LlmRequest {
        model: "deepseek-chat".to_string(),
        messages: vec![cordis_rs::core_services::ChatMessage::user("hello")],
    };
    let chunks: Vec<_> = futures::executor::block_on(async { handler(request).collect().await });
    assert!(chunks.iter().any(|chunk| matches!(
        chunk,
        cordis_rs::core_services::StreamChunk::Text(text) if text == "answer"
    )));

    let requests = transport.requests();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].url.ends_with("/chat/completions"));
    assert!(requests[0].body.contains("hello"));
    assert!(
        requests[0]
            .headers
            .iter()
            .any(|(key, value)| { key == "authorization" && value == "Bearer super-secret-key" })
    );
    // Debug output must never contain the key.
    let debug = format!("{:?}", requests);
    assert!(!debug.contains("super-secret-key"));
    assert!(debug.contains("<redacted>"));
}

#[tokio::test]
async fn llm_timeout_yields_exactly_one_error_then_terminates() {
    use cordis_rs::plugin_ports::{TIMEOUT_PREFIX, with_llm_timeout};
    use futures::StreamExt;
    use std::time::Duration;

    let hanging: cordis_rs::services::llm::StreamHandler = std::sync::Arc::new(|_request| {
        Box::pin(futures::stream::pending::<
            cordis_rs::core_services::StreamChunk,
        >())
    });
    let timed = with_llm_timeout(hanging, Duration::from_millis(5));
    let chunks: Vec<_> = timed(cordis_rs::core_services::LlmRequest {
        model: "m".to_string(),
        messages: Vec::new(),
    })
    .take(5)
    .collect()
    .await;

    assert_eq!(
        chunks.len(),
        1,
        "timeout stream must terminate after one error"
    );
    match &chunks[0] {
        cordis_rs::core_services::StreamChunk::Error(reason) => {
            assert!(reason.starts_with(TIMEOUT_PREFIX))
        }
        other => panic!("expected timeout error, got {other:?}"),
    }
}

#[tokio::test]
async fn llm_timeout_error_carries_504_contract_code() {
    use cordis_rs::plugin_ports::with_llm_timeout;
    use futures::StreamExt;
    use std::time::Duration;

    let hanging: cordis_rs::services::llm::StreamHandler = std::sync::Arc::new(|_request| {
        Box::pin(futures::stream::pending::<
            cordis_rs::core_services::StreamChunk,
        >())
    });
    let timed = with_llm_timeout(hanging, Duration::from_millis(5));
    let mut stream = timed(cordis_rs::core_services::LlmRequest {
        model: "m".to_string(),
        messages: Vec::new(),
    });
    let chunk = stream.next().await.unwrap();
    // LlmService::stream converts StreamChunk::Error(msg) to Error::Other(msg);
    // the 504 code must survive that conversion for RetryPolicy::error_code.
    let reason = match chunk {
        cordis_rs::core_services::StreamChunk::Error(reason) => reason,
        other => panic!("expected error chunk, got {other:?}"),
    };
    let error = cordis_rs::Error::Other(reason);
    assert!(error.to_string().contains("504"));
}

#[tokio::test]
async fn llm_stream_without_done_is_an_error_not_partial_success() {
    let ctx = Context::root("llm-no-done");
    let llm = cordis_rs::core_services::provide_llm(&ctx).await.unwrap();
    let handler: cordis_rs::services::llm::StreamHandler = std::sync::Arc::new(|_request| {
        Box::pin(futures::stream::once(async {
            cordis_rs::core_services::StreamChunk::Text("partial".to_string())
        }))
    });
    llm.register(cordis_rs::core_services::LlmProvider::new(
        "no-done", "m", handler,
    ));
    let error = llm
        .stream(
            Some("no-done"),
            cordis_rs::core_services::LlmRequest {
                model: "m".to_string(),
                messages: Vec::new(),
            },
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("without Done"));
}

#[tokio::test]
async fn disposing_default_provider_clears_stale_default_name() {
    use cordis_rs::core_services::{LlmService, echo_provider};

    let service = LlmService::default();
    let disposer = service.register(echo_provider("primary"));
    assert!(service.resolve(None).is_some());

    // Disposing the default must not leave a dangling default name
    // (swarm review R5-LL01).
    disposer.dispose().await.unwrap();
    assert!(service.resolve(None).is_none());

    // A newly registered provider becomes the default again.
    let _second = service.register(echo_provider("secondary"));
    assert_eq!(
        service.resolve(None).map(|p| p.name().to_string()),
        Some("secondary".to_string())
    );
}

#[tokio::test]
async fn llm_retry_rejects_stream_ending_without_done() {
    use cordis_rs::core_services::{LlmRequest, RetryPolicy, StreamChunk};
    use cordis_rs::plugin_ports::with_llm_retry;
    use futures::StreamExt;

    // A provider that yields only Text and then ends (no Done).
    let truncated: cordis_rs::services::llm::StreamHandler = Arc::new(|_request| {
        Box::pin(futures::stream::iter(vec![StreamChunk::Text(
            "partial".to_string(),
        )]))
    });
    let retried = with_llm_retry(truncated, RetryPolicy::default());
    let chunks: Vec<_> = retried(LlmRequest {
        model: "m".to_string(),
        messages: Vec::new(),
    })
    .collect()
    .await;

    assert!(
        chunks.iter().any(
            |chunk| matches!(chunk, StreamChunk::Error(reason) if reason.contains("without Done"))
        ),
        "truncated stream must fail closed, got {chunks:?}"
    );
    assert!(
        !chunks
            .iter()
            .any(|chunk| matches!(chunk, StreamChunk::Text(text) if text == "partial")),
        "partial text must not be reported as a complete response"
    );
}

#[tokio::test]
async fn llm_total_timeout_fires_even_with_regular_chunks() {
    use cordis_rs::core_services::{LlmRequest, StreamChunk};
    use cordis_rs::plugin_ports::{TIMEOUT_PREFIX, with_llm_total_timeout};
    use futures::StreamExt;
    use std::sync::Arc;
    use std::time::Duration;

    // Each gap (10ms) is shorter than the total (40ms), so a per-chunk budget
    // would never fire; only the total deadline can stop this stream.
    let steady: cordis_rs::services::llm::StreamHandler = Arc::new(|_request| {
        Box::pin(futures::stream::unfold(0u32, |n| async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            Some((StreamChunk::Text("x".to_string()), n + 1))
        }))
    });
    let timed = with_llm_total_timeout(steady, Duration::from_millis(40));
    let chunks: Vec<_> = timed(LlmRequest {
        model: "m".to_string(),
        messages: Vec::new(),
    })
    .collect()
    .await;

    let errors: Vec<_> = chunks
        .iter()
        .filter_map(|chunk| match chunk {
            StreamChunk::Error(reason) if reason.starts_with(TIMEOUT_PREFIX) => Some(reason),
            _ => None,
        })
        .collect();
    assert_eq!(
        errors.len(),
        1,
        "exactly one timeout error expected: {chunks:?}"
    );
    assert!(
        errors[0].contains("after 40ms"),
        "total budget must be reported: {errors:?}"
    );
    assert!(
        chunks
            .last()
            .is_some_and(|c| matches!(c, StreamChunk::Error(_)))
    );
}

#[tokio::test]
async fn llm_default_is_owned_by_provider_id_not_name() {
    use cordis_rs::core_services::{LlmProvider, LlmService};
    use std::sync::Arc;

    let service = LlmService::default();
    let handler = |model: &'static str| {
        Arc::new(move |_request| {
            let model = model;
            Box::pin(futures::stream::iter(vec![
                cordis_rs::core_services::StreamChunk::Text(model.to_string()),
            ]))
                as std::pin::Pin<
                    Box<dyn futures::Stream<Item = cordis_rs::core_services::StreamChunk> + Send>,
                >
        })
    };

    let p1 = service.register(LlmProvider::new("same", "first", handler("first")));
    assert!(service.set_default("same"));
    let p2 = service.register(LlmProvider::new("same", "second", handler("second")));

    // set_default("same") resolves to the first matching provider id, so p1
    // owns the default. Disposing the newer same-named registration must not
    // clear it (swarm review R13-OW02).
    p2.dispose().await.unwrap();
    let resolved = service.resolve(None).expect("default p1 must survive");
    assert_eq!(resolved.name(), "same");

    // Disposing the owner clears the default.
    p1.dispose().await.unwrap();
    assert!(service.resolve(None).is_none());
}

#[test]
fn llm_resolve_none_on_empty_registry_is_none() {
    use cordis_rs::core_services::LlmService;

    // With no provider and no default, resolve(None) must return None rather
    // than panicking (swarm review R17-DUAL2-06).
    let service = LlmService::default();
    assert!(service.resolve(None).is_none());
    assert!(service.resolve(Some("missing")).is_none());
}

#[tokio::test]
async fn llm_names_reflect_each_registration_including_duplicates() {
    use cordis_rs::core_services::{LlmService, echo_provider};

    let llm = LlmService::default();
    let first = llm.register(echo_provider("dup"));
    let second = llm.register(echo_provider("dup"));
    // Duplicate names are intentional: default ownership is by provider id
    // (R13-OW02), so `names()` reports one entry per registration
    // (swarm review R20-ID05).
    assert_eq!(llm.names(), ["dup", "dup"]);
    assert_eq!(llm.resolve(Some("dup")).unwrap().name(), "dup");
    second.dispose().await.unwrap();
    assert_eq!(llm.names(), ["dup"]);
    first.dispose().await.unwrap();
}
